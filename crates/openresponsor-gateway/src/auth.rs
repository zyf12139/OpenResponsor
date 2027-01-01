use std::net::{IpAddr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::header::AUTHORIZATION;
use axum::http::{Extensions, HeaderMap};
use openresponsor_core::{now, ApiKey, ErrorClass};
use openresponsor_secrets::{constant_time_eq, hash_secret};
use tracing::error;

use crate::errors::{ApiFailure, IngressProtocol};
use crate::GatewayState;

#[derive(Debug, Clone)]
pub(crate) struct AuthContext {
    pub api_key_id: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    pub api_key: Option<ApiKey>,
}

pub(crate) fn extract_client_token(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let trimmed = value.trim();
        if let Some((scheme, rest)) = trimmed.split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") {
                let token = rest.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
    }
    if let Some(value) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let token = value.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

pub(crate) fn peer_ip(extensions: &Extensions) -> Option<String> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string())
}

fn is_loopback_ip(client_ip: Option<&str>) -> bool {
    client_ip
        .and_then(|ip| ip.parse::<IpAddr>().ok())
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub(crate) async fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    client_ip: Option<&str>,
    required_scope: &str,
    protocol: IngressProtocol,
) -> Result<AuthContext, ApiFailure> {
    let Some(token) = extract_client_token(headers) else {
        if state.inner.config.security.allow_anonymous_localhost && is_loopback_ip(client_ip) {
            return Ok(AuthContext {
                api_key_id: None,
                allowed_models: None,
                api_key: None,
            });
        }
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::Auth,
            "Missing API key. Provide 'Authorization: Bearer <key>' or 'x-api-key'.",
        ));
    };

    let hash = hash_secret(&token);
    let key = match state.inner.store.find_api_key_by_hash(&hash).await {
        Ok(Some(key)) => key,
        Ok(None) => {
            return Err(ApiFailure::from_class(
                protocol,
                ErrorClass::Auth,
                "Invalid API key.",
            ));
        }
        Err(err) => {
            error!("failed to verify API key: {err}");
            return Err(ApiFailure::internal(protocol, "Failed to verify API key."));
        }
    };

    validate_api_key(&key, required_scope, protocol)?;

    let store = state.inner.store.clone();
    let key_id = key.id.clone();
    tokio::spawn(async move {
        let _ = store.touch_api_key(&key_id).await;
    });

    Ok(AuthContext {
        api_key_id: Some(key.id.clone()),
        allowed_models: key.allowed_models.clone(),
        api_key: Some(key),
    })
}

pub(crate) fn extract_admin_token(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get("x-admin-token").and_then(|v| v.to_str().ok()) {
        let token = value.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    if let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let trimmed = value.trim();
        if let Some((scheme, rest)) = trimmed.split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") {
                let token = rest.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
    }
    None
}

/// Authenticate a control-plane (admin API / metrics) request using the admin token.
pub(crate) async fn require_admin(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<(), ApiFailure> {
    let protocol = IngressProtocol::OpenAiChat;
    let Some(token) = extract_admin_token(headers) else {
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::Auth,
            "Missing admin token. Provide 'Authorization: Bearer <admin-token>' or 'x-admin-token'.",
        ));
    };
    let stored = match state.inner.store.get_setting("admin_token_hash").await {
        Ok(Some(hash)) => hash,
        Ok(None) => {
            return Err(ApiFailure::internal(
                protocol,
                "Admin token is not configured; run `openresponsor init` first.",
            ));
        }
        Err(err) => {
            error!("failed to load admin token hash: {err}");
            return Err(ApiFailure::internal(
                protocol,
                "Failed to verify admin token.",
            ));
        }
    };
    if !constant_time_eq(&hash_secret(&token), &stored) {
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::Auth,
            "Invalid admin token.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_api_key(
    key: &ApiKey,
    required_scope: &str,
    protocol: IngressProtocol,
) -> Result<(), ApiFailure> {
    if !key.enabled {
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::Auth,
            "API key has been revoked.",
        ));
    }
    if let Some(expires_at) = key.expires_at {
        if expires_at <= now() {
            return Err(ApiFailure::from_class(
                protocol,
                ErrorClass::Auth,
                "API key has expired.",
            ));
        }
    }
    if !key.scopes.is_empty()
        && !key
            .scopes
            .iter()
            .any(|scope| scope == required_scope || scope == "*")
    {
        return Err(ApiFailure::custom(
            protocol,
            403,
            "permission_error",
            "insufficient_scope",
            format!("API key does not have the '{required_scope}' scope."),
        ));
    }
    Ok(())
}

/// Wildcard-aware check against an API key's allowed model list.
///
/// Patterns may be `*`, an exact canonical model id, a provider name, or `provider/*`.
pub(crate) fn is_model_allowed(
    allowed_models: Option<&[String]>,
    model_id: &str,
    provider_name: &str,
) -> bool {
    let Some(allowed) = allowed_models else {
        return true;
    };
    let provider_wildcard = format!("{provider_name}/*");
    allowed.iter().any(|pattern| {
        pattern == "*"
            || pattern == model_id
            || pattern == provider_name
            || pattern == &provider_wildcard
    })
}

/// Whether the allowed list names a public model alias (e.g. a virtual model) directly.
pub(crate) fn allowed_matches_name(allowed_models: Option<&[String]>, name: &str) -> bool {
    match allowed_models {
        None => true,
        Some(allowed) => allowed
            .iter()
            .any(|pattern| pattern == "*" || pattern == name),
    }
}
