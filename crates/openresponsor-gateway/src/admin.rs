use std::collections::{BTreeMap, HashMap};

use axum::body::to_bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::HeaderValue;
use axum::response::Response;
use chrono::{DateTime, Utc};
use openresponsor_app::{
    AddModelInput, AddProviderInput, AddRouteTargetInput, AddVirtualModelInput, App, AppError,
    CreateKeyInput, RegisterToolInput, SecretInput, UpdateModelInput, UpdateProviderInput,
    UpdateToolInput, UpdateVirtualModelInput,
};
use openresponsor_core::{
    json_exceeds_nesting_depth, new_id, now, sanitize_credential_error, ApiKey, AuditLog, AuthType,
    Budget, ContinuationStatus, Credential, ErrorClass, ParameterPolicy, Provider, ProviderKind,
    RegisteredTool, RouteTargetConditions, RoutingConstraints, RoutingStrategy, ToolRun,
    ToolRunStatus, MAX_JSON_NESTING_DEPTH,
};
use openresponsor_provider::ProviderError;
use openresponsor_secrets::{constant_time_eq, hash_secret};
use openresponsor_store::RequestLogFilter;
use serde_json::{json, Value};
use tracing::warn;

use crate::auth::{peer_ip, require_admin};
use crate::errors::{ApiFailure, IngressProtocol};
use crate::proxy::continuation_view;
use crate::{json_response, GatewayState};

const PROTOCOL: IngressProtocol = IngressProtocol::OpenAiChat;

fn app(state: &GatewayState) -> App {
    App::from_parts(
        state.inner.config.clone(),
        state.inner.store.clone(),
        Some(state.inner.vault.as_ref().clone()),
    )
}

fn bad_request(message: impl AsRef<str>) -> ApiFailure {
    ApiFailure::from_class(PROTOCOL, ErrorClass::BadRequest, message)
}

fn app_failure(err: AppError) -> ApiFailure {
    match err {
        AppError::NotFound(message) => {
            ApiFailure::from_class(PROTOCOL, ErrorClass::NotFound, message)
        }
        AppError::AlreadyExists(message) => ApiFailure::custom(
            PROTOCOL,
            409,
            "invalid_request_error",
            "already_exists",
            message,
        ),
        AppError::InvalidInput(message) => bad_request(message),
        AppError::Provider(ProviderError::Upstream { status, message }) => ApiFailure::custom(
            PROTOCOL,
            502,
            "server_error",
            "upstream_error",
            sanitize_credential_error(&format!("upstream HTTP {status}: {message}")),
        ),
        AppError::Provider(err) => ApiFailure::custom(
            PROTOCOL,
            502,
            "server_error",
            "upstream_error",
            err.to_string(),
        ),
        other => ApiFailure::internal(PROTOCOL, other.to_string()),
    }
}

async fn read_json(state: &GatewayState, body: axum::body::Body) -> Result<Value, ApiFailure> {
    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| bad_request("Request body is too large or invalid."))?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    let value = serde_json::from_slice(&bytes)
        .map_err(|err| bad_request(format!("Invalid JSON request body: {err}")))?;
    if json_exceeds_nesting_depth(&value, MAX_JSON_NESTING_DEPTH) {
        return Err(bad_request(format!(
            "JSON request body exceeds the maximum nesting depth of {MAX_JSON_NESTING_DEPTH}."
        )));
    }
    Ok(value)
}

async fn write_audit(
    state: &GatewayState,
    client_ip: Option<&str>,
    action: &str,
    resource_type: &str,
    resource_id: Option<String>,
    after: Option<Value>,
) {
    let log = AuditLog {
        id: new_id(),
        created_at: now(),
        actor: "admin".to_string(),
        action: action.to_string(),
        resource_type: resource_type.to_string(),
        resource_id,
        before: None,
        after,
        ip: client_ip.map(ToString::to_string),
    };
    if let Err(err) = state.inner.store.insert_audit_log(&log).await {
        warn!(action, "failed to write audit log: {err}");
    }
}

fn credential_view(credential: &Credential) -> Value {
    json!({
        "id": credential.id,
        "label": credential.label,
        "priority": credential.priority,
        "enabled": credential.enabled,
        "expires_at": credential.expires_at,
        "last_used_at": credential.last_used_at,
        "last_error": credential
            .last_error
            .as_deref()
            .map(sanitize_credential_error),
        "created_at": credential.created_at,
    })
}

fn redact_provider_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let normalized = name.to_ascii_lowercase();
            let value = if normalized.contains("authorization")
                || normalized.contains("api-key")
                || normalized.contains("apikey")
                || normalized.contains("token")
                || normalized.contains("secret")
                || normalized.contains("password")
                || normalized == "cookie"
                || normalized == "set-cookie"
            {
                "[REDACTED]".to_string()
            } else {
                value.clone()
            };
            (name.clone(), value)
        })
        .collect()
}

fn provider_view(provider: &Provider, credentials: &[Credential]) -> Value {
    json!({
        "id": provider.id,
        "name": provider.name,
        "kind": provider.kind.as_str(),
        "display_name": provider.display_name,
        "base_url": provider.base_url,
        "auth_type": provider.auth_type.as_str(),
        "auth_header": provider.auth_header,
        "headers": redact_provider_headers(&provider.settings.headers),
        "api_version": provider.settings.api_version,
        "azure_resource": provider.settings.azure_resource,
        "deployment_management": if provider.kind == ProviderKind::AzureOpenAi {
            json!({
                "supported": true,
                "discovery_supported": false,
                "source": "local_models",
                "endpoint_scope": "deployment",
            })
        } else {
            Value::Null
        },
        "enabled": provider.enabled,
        "created_at": provider.created_at,
        "updated_at": provider.updated_at,
        "credentials": credentials.iter().map(credential_view).collect::<Vec<_>>(),
    })
}

fn key_view(key: &ApiKey) -> Value {
    json!({
        "id": key.id,
        "name": key.name,
        "key_prefix": key.key_prefix,
        "scopes": key.scopes,
        "allowed_models": key.allowed_models,
        "rpm_limit": key.rpm_limit,
        "tpm_limit": key.tpm_limit,
        "concurrency_limit": key.concurrency_limit,
        "budget": key.budget,
        "parameter_policy": key.parameter_policy,
        "expires_at": key.expires_at,
        "enabled": key.enabled,
        "last_used_at": key.last_used_at,
        "created_at": key.created_at,
        "updated_at": key.updated_at,
    })
}

fn route_target_view(target: &openresponsor_core::RouteTarget) -> Value {
    json!({
        "id": target.id,
        "virtual_model_id": target.virtual_model_id,
        "model_id": target.model_id,
        "priority": target.priority,
        "weight": target.weight,
        "enabled": target.enabled,
        "constraints": target.constraints,
        "conditions": target.conditions,
        "created_at": target.created_at,
        "updated_at": target.updated_at,
    })
}

fn parse_constraints(body: &Value) -> Result<Option<RoutingConstraints>, ApiFailure> {
    let Some(value) = body.get("constraints").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let constraints: RoutingConstraints = serde_json::from_value(value.clone())
        .map_err(|err| bad_request(format!("Invalid 'constraints': {err}")))?;
    constraints
        .validate()
        .map_err(|err| bad_request(format!("Invalid 'constraints': {err}")))?;
    Ok(Some(constraints))
}

fn parse_route_target_conditions(
    body: &Value,
) -> Result<Option<RouteTargetConditions>, ApiFailure> {
    let Some(value) = body.get("conditions").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let conditions: RouteTargetConditions = serde_json::from_value(value.clone())
        .map_err(|err| bad_request(format!("Invalid 'conditions': {err}")))?;
    conditions
        .validate()
        .map_err(|err| bad_request(format!("Invalid 'conditions': {err}")))?;
    Ok(Some(conditions))
}

fn parse_parameter_policy(body: &Value) -> Result<Option<ParameterPolicy>, ApiFailure> {
    let Some(value) = body
        .get("parameter_policy")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let policy: ParameterPolicy = serde_json::from_value(value.clone())
        .map_err(|err| bad_request(format!("Invalid 'parameter_policy': {err}")))?;
    policy
        .validate()
        .map_err(|err| bad_request(format!("Invalid 'parameter_policy': {err}")))?;
    Ok(Some(policy))
}

fn opt_string(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn require_string(body: &Value, key: &str) -> Result<String, ApiFailure> {
    body.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| bad_request(format!("Missing required string field '{key}'.")))
}

fn opt_u32(body: &Value, key: &str) -> Result<Option<u32>, ApiFailure> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| bad_request(format!("'{key}' must be a non-negative integer."))),
    }
}

fn opt_i32(body: &Value, key: &str) -> Result<Option<i32>, ApiFailure> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| bad_request(format!("'{key}' must be an integer."))),
    }
}

fn opt_u64(body: &Value, key: &str) -> Result<Option<u64>, ApiFailure> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| bad_request(format!("'{key}' must be a non-negative integer."))),
    }
}

fn opt_f64(body: &Value, key: &str) -> Result<Option<f64>, ApiFailure> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or_else(|| bad_request(format!("'{key}' must be a number."))),
    }
}

fn opt_bool(body: &Value, key: &str) -> Result<Option<bool>, ApiFailure> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| bad_request(format!("'{key}' must be a boolean."))),
    }
}

fn parse_budget(value: Option<&Value>) -> Result<Budget, ApiFailure> {
    let Some(value) = value else {
        return Ok(Budget::default());
    };
    if value.is_null() {
        return Ok(Budget::default());
    }
    let daily = value.get("daily_cost_micros");
    let monthly = value.get("monthly_cost_micros");
    let parse = |item: Option<&Value>, name: &str| -> Result<Option<i64>, ApiFailure> {
        match item {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .filter(|amount| *amount >= 0)
                .map(Some)
                .ok_or_else(|| bad_request(format!("'{name}' must be a non-negative integer."))),
        }
    };
    Ok(Budget {
        daily_cost_micros: parse(daily, "daily_cost_micros")?,
        monthly_cost_micros: parse(monthly, "monthly_cost_micros")?,
    })
}

fn parse_expires_at(value: Option<&Value>) -> Result<Option<DateTime<Utc>>, ApiFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| bad_request("'expires_at' must be an RFC3339 string or null."))?;
            DateTime::parse_from_rfc3339(text)
                .map(|parsed| Some(parsed.with_timezone(&Utc)))
                .map_err(|err| bad_request(format!("invalid 'expires_at': {err}")))
        }
    }
}

fn parse_limit(query: &HashMap<String, String>, default: i64, max: i64) -> i64 {
    query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .map(|value| value.clamp(1, max))
        .unwrap_or(default)
}

fn parse_offset(query: &HashMap<String, String>) -> i64 {
    query
        .get("offset")
        .and_then(|value| value.parse::<i64>().ok())
        .map(|value| value.max(0))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Overview
// ---------------------------------------------------------------------------

pub(crate) async fn overview(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    let providers = match app.list_providers().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let models = match app.list_models(None).await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let virtual_models = match app.list_virtual_models().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let keys = match app.list_keys().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let usage = match app.usage_summary().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let (by_model, by_api_key) = match app.usage_breakdowns().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    json_response(
        200,
        &json!({
            "status": "ok",
            "counts": {
                "providers": providers.len(),
                "models": models.len(),
                "virtual_models": virtual_models.len(),
                "api_keys": keys.len(),
            },
            "usage": usage,
            "usage_by_model": by_model,
            "usage_by_api_key": by_api_key,
        }),
    )
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

pub(crate) async fn list_providers(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    let providers = match app.list_providers().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let mut data = Vec::new();
    for provider in providers {
        let credentials = match state
            .inner
            .store
            .list_credentials_by_provider(&provider.id)
            .await
        {
            Ok(value) => value,
            Err(err) => {
                return app_failure(AppError::Store(err)).into_response();
            }
        };
        data.push(provider_view(&provider, &credentials));
    }
    json_response(200, &json!({ "data": data }))
}

pub(crate) async fn create_provider(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let name = match require_string(&payload, "name") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let base_url = match require_string(&payload, "base_url") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let kind = match payload.get("kind").and_then(Value::as_str) {
        Some(value) => match value.parse::<ProviderKind>() {
            Ok(kind) => kind,
            Err(err) => return bad_request(err).into_response(),
        },
        None => ProviderKind::OpenAiCompatible,
    };
    let auth_type = match payload.get("auth_type").and_then(Value::as_str) {
        Some(value) => match value.parse::<AuthType>() {
            Ok(auth_type) => auth_type,
            Err(err) => return bad_request(err).into_response(),
        },
        None => openresponsor_app::default_auth_type(kind),
    };
    let headers: BTreeMap<String, String> = match payload.get("headers").cloned() {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(value) => match serde_json::from_value(value) {
            Ok(headers) => headers,
            Err(err) => return bad_request(format!("invalid headers: {err}")).into_response(),
        },
    };
    let api_version = opt_string(&payload, "api_version");
    let azure_resource = opt_string(&payload, "azure_resource");
    let secret_input = match payload.get("credential") {
        None | Some(Value::Null) => None,
        Some(credential) => {
            let label = credential
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let priority = match opt_i32(credential, "priority") {
                Ok(Some(priority)) => priority,
                Ok(None) => 1,
                Err(failure) => return failure.into_response(),
            };
            match credential.get("secret").and_then(Value::as_str) {
                Some(secret) if !secret.is_empty() => Some(SecretInput {
                    label,
                    secret: secret.to_string(),
                    priority,
                }),
                Some(_) => {
                    return bad_request("credential.secret must not be empty.").into_response()
                }
                None => {
                    return bad_request(
                        "credential.secret is required when credential is provided.",
                    )
                    .into_response()
                }
            }
        }
    };
    let provider = match app
        .add_provider(
            AddProviderInput {
                name: name.clone(),
                kind,
                display_name: opt_string(&payload, "display_name"),
                base_url,
                auth_type,
                auth_header: opt_string(&payload, "auth_header"),
                headers,
                api_version,
                azure_resource,
            },
            secret_input,
        )
        .await
    {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    let credentials = match state
        .inner
        .store
        .list_credentials_by_provider(&provider.id)
        .await
    {
        Ok(value) => value,
        Err(err) => return app_failure(AppError::Store(err)).into_response(),
    };
    let view = provider_view(&provider, &credentials);
    write_audit(
        &state,
        client_ip.as_deref(),
        "provider.create",
        "provider",
        Some(name),
        Some(view.clone()),
    )
    .await;
    json_response(201, &view)
}

pub(crate) async fn delete_provider(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    if let Err(err) = app.remove_provider(&name).await {
        return app_failure(err).into_response();
    }
    write_audit(
        &state,
        client_ip.as_deref(),
        "provider.delete",
        "provider",
        Some(name.clone()),
        None,
    )
    .await;
    json_response(200, &json!({ "deleted": name }))
}

pub(crate) async fn update_provider(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let enabled = match opt_bool(&payload, "enabled") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let auth_type = match payload.get("auth_type").and_then(Value::as_str) {
        None => None,
        Some(value) => match value.parse::<AuthType>() {
            Ok(value) => Some(value),
            Err(err) => return bad_request(err).into_response(),
        },
    };
    let headers = match payload.get("headers") {
        None => None,
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(value) => Some(value),
            Err(err) => return bad_request(format!("invalid headers: {err}")).into_response(),
        },
    };
    if enabled.is_none()
        && payload.get("display_name").is_none()
        && payload.get("base_url").is_none()
        && auth_type.is_none()
        && payload.get("auth_header").is_none()
        && headers.is_none()
        && payload.get("api_version").is_none()
        && payload.get("azure_resource").is_none()
    {
        return bad_request("provide at least one provider configuration field.").into_response();
    }
    let app = app(&state);
    let provider = match app
        .update_provider(
            &name,
            UpdateProviderInput {
                display_name: opt_string(&payload, "display_name"),
                base_url: opt_string(&payload, "base_url"),
                auth_type,
                auth_header: opt_string(&payload, "auth_header"),
                headers,
                api_version: opt_string(&payload, "api_version"),
                azure_resource: opt_string(&payload, "azure_resource"),
                enabled,
            },
        )
        .await
    {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    let credentials = match state
        .inner
        .store
        .list_credentials_by_provider(&provider.id)
        .await
    {
        Ok(value) => value,
        Err(err) => return app_failure(AppError::Store(err)).into_response(),
    };
    let view = provider_view(&provider, &credentials);
    write_audit(
        &state,
        client_ip.as_deref(),
        "provider.update",
        "provider",
        Some(name),
        Some(view.clone()),
    )
    .await;
    json_response(200, &view)
}

pub(crate) async fn add_credential(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let provider = match app.get_provider(&name).await {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    let label = match require_string(&payload, "label") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let secret = match require_string(&payload, "secret") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let priority = match opt_i32(&payload, "priority") {
        Ok(Some(priority)) => priority,
        Ok(None) => 100,
        Err(failure) => return failure.into_response(),
    };
    match app
        .add_credential(&provider, &label, &secret, priority)
        .await
    {
        Ok(credential) => {
            let view = credential_view(&credential);
            write_audit(
                &state,
                client_ip.as_deref(),
                "credential.create",
                "credential",
                Some(format!("{name}/{label}")),
                Some(view.clone()),
            )
            .await;
            json_response(201, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn update_credential(
    State(state): State<GatewayState>,
    Path((name, credential_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let priority = match payload.get("priority") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64().and_then(|value| i32::try_from(value).ok()) {
            Some(value) => Some(value),
            None => return bad_request("'priority' must be an integer.").into_response(),
        },
    };
    let enabled = match opt_bool(&payload, "enabled") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let expires_at = if payload.get("expires_at").is_some() {
        match parse_expires_at(payload.get("expires_at")) {
            Ok(value) => Some(value),
            Err(failure) => return failure.into_response(),
        }
    } else {
        None
    };
    if priority.is_none() && enabled.is_none() && expires_at.is_none() {
        return bad_request("provide at least one credential control field.").into_response();
    }
    let app = app(&state);
    match app
        .update_credential(&name, &credential_id, priority, enabled, expires_at)
        .await
    {
        Ok(credential) => {
            let view = credential_view(&credential);
            write_audit(
                &state,
                client_ip.as_deref(),
                "credential.update",
                "credential",
                Some(format!("{name}/{credential_id}")),
                Some(view.clone()),
            )
            .await;
            json_response(200, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn delete_credential(
    State(state): State<GatewayState>,
    Path((name, credential_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    match app.remove_credential(&name, &credential_id).await {
        Ok(()) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "credential.delete",
                "credential",
                Some(format!("{name}/{credential_id}")),
                None,
            )
            .await;
            json_response(200, &json!({ "deleted": credential_id, "provider": name }))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn status(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    if let Err(err) = state.inner.store.ping().await {
        return app_failure(AppError::Store(err)).into_response();
    }
    let migration_status = match state.inner.store.migration_status().await {
        Ok(status) => status,
        Err(err) => return app_failure(AppError::Store(err)).into_response(),
    };
    let retention_cleanup = state.retention_cleanup_status().await;
    json_response(
        200,
        &json!({
            "status": "ok",
            "version": openresponsor_core::VERSION,
            "build": {
                "profile": openresponsor_core::BUILD_PROFILE,
                "commit": openresponsor_core::BUILD_COMMIT,
                "timestamp": openresponsor_core::BUILD_TIMESTAMP,
            },
            "schema": migration_status,
            "listen": state.inner.config.server.listen,
            "allow_remote": state.inner.config.server.allow_remote,
            "web_enabled": state.inner.config.web.enabled,
            "metrics_enabled": state.inner.config.metrics.enabled,
            "allow_anonymous_localhost": state.inner.config.security.allow_anonymous_localhost,
            "request_body_limit_bytes": state.inner.config.server.request_body_limit_bytes,
            "logging_retention_days": state.inner.config.logging.retention_days,
            "retention_cleanup": {
                "enabled": retention_cleanup.enabled,
                "interval_secs": retention_cleanup.interval_secs,
                "retention_days": retention_cleanup.retention_days,
                "run_on_start": retention_cleanup.run_on_start,
                "last_run_at": retention_cleanup.last_run_at,
                "last_run_retention_days": retention_cleanup.last_run_retention_days,
                "last_deleted": retention_cleanup.last_deleted,
                "last_error": retention_cleanup.last_error,
            },
            "admin_token_configured": true,
        }),
    )
}

pub(crate) async fn test_provider(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    match app.test_provider(&name).await {
        Ok(models) => json_response(
            200,
            &json!({ "provider": name, "ok": true, "models": models }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn sync_provider(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    match app.sync_models(Some(&name)).await {
        Ok(results) => {
            let value = serde_json::to_value(
                results
                    .iter()
                    .map(|result| {
                        json!({
                            "provider": result.provider,
                            "discovered": result.discovered,
                            "stored": result.stored,
                            "error": result.error,
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap_or(Value::Null);
            write_audit(
                &state,
                client_ip.as_deref(),
                "provider.sync",
                "provider",
                Some(name),
                Some(value.clone()),
            )
            .await;
            json_response(200, &json!({ "results": value }))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

pub(crate) async fn list_models(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    match app.list_models(None).await {
        Ok(models) => json_response(200, &json!({ "data": models })),
        Err(err) => app_failure(err).into_response(),
    }
}

fn deployment_view(model: &openresponsor_core::Model) -> Value {
    json!({
        "deployment_name": model.upstream_model_id,
        "model_id": model.id,
        "display_name": model.display_name,
        "capabilities": model.capabilities,
        "context_window": model.context_window,
        "max_output_tokens": model.max_output_tokens,
        "enabled": model.enabled,
        "source": model.source,
        "created_at": model.created_at,
        "updated_at": model.updated_at,
    })
}

pub(crate) async fn list_deployments(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    let provider = match app.get_provider(&name).await {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    if provider.kind != ProviderKind::AzureOpenAi {
        return bad_request("deployment management only supports azure_openai providers")
            .into_response();
    }
    match app.list_models(Some(&name)).await {
        Ok(models) => json_response(
            200,
            &json!({
                "provider": name,
                "discovery_supported": false,
                "data": models.iter().map(deployment_view).collect::<Vec<_>>(),
            }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn create_deployment(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let provider = match app.get_provider(&name).await {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    if provider.kind != ProviderKind::AzureOpenAi {
        return bad_request("deployment management only supports azure_openai providers")
            .into_response();
    }
    let deployment_name = payload
        .get("deployment_name")
        .or_else(|| payload.get("upstream_id"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| bad_request("Missing required string field 'deployment_name'."));
    let deployment_name = match deployment_name {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let model = match app
        .add_model(AddModelInput {
            provider_name: name.clone(),
            upstream_model_id: deployment_name,
            display_name: opt_string(&payload, "display_name"),
            context_window: match opt_u32(&payload, "context_window") {
                Ok(value) => value,
                Err(failure) => return failure.into_response(),
            },
            max_output_tokens: match opt_u32(&payload, "max_output_tokens") {
                Ok(value) => value,
                Err(failure) => return failure.into_response(),
            },
            input_price_per_million: None,
            output_price_per_million: None,
            cached_input_price_per_million: None,
            currency: None,
        })
        .await
    {
        Ok(model) => model,
        Err(err) => return app_failure(err).into_response(),
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "azure_deployment.create",
        "model",
        Some(model.id.clone()),
        Some(deployment_view(&model)),
    )
    .await;
    json_response(201, &deployment_view(&model))
}

pub(crate) async fn update_deployment(
    State(state): State<GatewayState>,
    Path((name, deployment_name)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let provider = match app.get_provider(&name).await {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    if provider.kind != ProviderKind::AzureOpenAi {
        return bad_request("deployment management only supports azure_openai providers")
            .into_response();
    }
    let model_id = format!("{name}/{deployment_name}");
    let model = match app
        .update_model(UpdateModelInput {
            model_id: model_id.clone(),
            display_name: opt_string(&payload, "display_name"),
            enabled: match opt_bool(&payload, "enabled") {
                Ok(value) => value,
                Err(failure) => return failure.into_response(),
            },
            tools: None,
            vision: None,
            streaming: None,
            images: None,
            image_edit: None,
            image_variation: None,
            audio: None,
            context_window: match opt_u32(&payload, "context_window") {
                Ok(value) => value,
                Err(failure) => return failure.into_response(),
            },
            max_output_tokens: match opt_u32(&payload, "max_output_tokens") {
                Ok(value) => value,
                Err(failure) => return failure.into_response(),
            },
            input_price_per_million: None,
            output_price_per_million: None,
            cached_input_price_per_million: None,
            currency: None,
        })
        .await
    {
        Ok(model) => model,
        Err(err) => return app_failure(err).into_response(),
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "azure_deployment.update",
        "model",
        Some(model_id),
        Some(deployment_view(&model)),
    )
    .await;
    json_response(200, &deployment_view(&model))
}

pub(crate) async fn delete_deployment(
    State(state): State<GatewayState>,
    Path((name, deployment_name)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    let provider = match app.get_provider(&name).await {
        Ok(provider) => provider,
        Err(err) => return app_failure(err).into_response(),
    };
    if provider.kind != ProviderKind::AzureOpenAi {
        return bad_request("deployment management only supports azure_openai providers")
            .into_response();
    }
    let model_id = format!("{name}/{deployment_name}");
    match app.remove_model(&model_id).await {
        Ok(()) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "azure_deployment.delete",
                "model",
                Some(model_id),
                None,
            )
            .await;
            json_response(200, &json!({"deleted": deployment_name, "provider": name}))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn create_model(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let provider_name = match require_string(&payload, "provider") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let upstream_id = match require_string(&payload, "upstream_id") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let input_price = match opt_f64(&payload, "input_price") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let output_price = match opt_f64(&payload, "output_price") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let cached_price = match opt_f64(&payload, "cached_input_price") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let context_window = match opt_u32(&payload, "context_window") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let max_output_tokens = match opt_u32(&payload, "max_output_tokens") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let model = match app
        .add_model(AddModelInput {
            provider_name,
            upstream_model_id: upstream_id,
            display_name: opt_string(&payload, "display_name"),
            context_window,
            max_output_tokens,
            input_price_per_million: input_price,
            output_price_per_million: output_price,
            cached_input_price_per_million: cached_price,
            currency: opt_string(&payload, "currency"),
        })
        .await
    {
        Ok(model) => model,
        Err(err) => return app_failure(err).into_response(),
    };
    let tools = match opt_bool(&payload, "tools") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let vision = match opt_bool(&payload, "vision") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let streaming = match opt_bool(&payload, "streaming") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let images = match opt_bool(&payload, "images") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let image_edit = match opt_bool(&payload, "image_edit") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let image_variation = match opt_bool(&payload, "image_variation") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let audio = match opt_bool(&payload, "audio") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let model = if tools.is_some()
        || vision.is_some()
        || streaming.is_some()
        || images.is_some()
        || image_edit.is_some()
        || image_variation.is_some()
        || audio.is_some()
    {
        match app
            .update_model(UpdateModelInput {
                model_id: model.id.clone(),
                display_name: None,
                enabled: None,
                tools,
                vision,
                streaming,
                images,
                image_edit,
                image_variation,
                audio,
                context_window: None,
                max_output_tokens: None,
                input_price_per_million: None,
                output_price_per_million: None,
                cached_input_price_per_million: None,
                currency: None,
            })
            .await
        {
            Ok(updated) => updated,
            Err(err) => return app_failure(err).into_response(),
        }
    } else {
        model
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "model.create",
        "model",
        Some(model.id.clone()),
        Some(json!(model)),
    )
    .await;
    json_response(201, &json!(model))
}

pub(crate) async fn update_model(
    State(state): State<GatewayState>,
    Path(model_id): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let input = UpdateModelInput {
        model_id: model_id.clone(),
        display_name: opt_string(&payload, "display_name"),
        enabled: match opt_bool(&payload, "enabled") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        tools: match opt_bool(&payload, "tools") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        vision: match opt_bool(&payload, "vision") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        streaming: match opt_bool(&payload, "streaming") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        images: match opt_bool(&payload, "images") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        image_edit: match opt_bool(&payload, "image_edit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        image_variation: match opt_bool(&payload, "image_variation") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        audio: match opt_bool(&payload, "audio") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        context_window: match opt_u32(&payload, "context_window") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        max_output_tokens: match opt_u32(&payload, "max_output_tokens") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        input_price_per_million: match opt_f64(&payload, "input_price") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        output_price_per_million: match opt_f64(&payload, "output_price") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        cached_input_price_per_million: match opt_f64(&payload, "cached_input_price") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        currency: opt_string(&payload, "currency"),
    };
    match app.update_model(input).await {
        Ok(model) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "model.update",
                "model",
                Some(model.id.clone()),
                Some(json!(model)),
            )
            .await;
            json_response(200, &json!(model))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn delete_model(
    State(state): State<GatewayState>,
    Path(model_id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    if let Err(err) = app.remove_model(&model_id).await {
        return app_failure(err).into_response();
    }
    write_audit(
        &state,
        client_ip.as_deref(),
        "model.delete",
        "model",
        Some(model_id.clone()),
        None,
    )
    .await;
    json_response(200, &json!({ "deleted": model_id }))
}

pub(crate) async fn apply_model_catalog(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let provider = opt_string(&payload, "provider");
    let app = app(&state);
    match app.apply_model_catalog(provider.as_deref()).await {
        Ok(result) => {
            let value = serde_json::to_value(&result).unwrap_or(Value::Null);
            write_audit(
                &state,
                client_ip.as_deref(),
                "model_catalog.apply",
                "model_catalog",
                provider,
                Some(value.clone()),
            )
            .await;
            json_response(200, &value)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn probe_model_catalog(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let provider = opt_string(&payload, "provider");
    let app = app(&state);
    match app.probe_model_catalog(provider.as_deref()).await {
        Ok(results) => json_response(
            200,
            &json!({
                "catalog_version": openresponsor_core::MODEL_CATALOG_VERSION,
                "results": results,
            }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Registered tools and approval runs
// ---------------------------------------------------------------------------

fn registered_tool_view(tool: &RegisteredTool) -> Value {
    json!({
        "id": tool.id,
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
        "enabled": tool.enabled,
        "callback_configured": tool.callback_token_hash.is_some(),
        "created_at": tool.created_at,
        "updated_at": tool.updated_at,
    })
}

fn tool_run_view(run: &ToolRun) -> Value {
    json!({
        "id": run.id,
        "response_id": run.response_id,
        "api_key_id": run.api_key_id,
        "tool_id": run.tool_id,
        "call_id": run.call_id,
        "tool_name": run.tool_name,
        "arguments": run.arguments,
        "status": run.status,
        "output": run.output,
        "rejection_reason": run.rejection_reason,
        "expires_at": run.expires_at,
        "created_at": run.created_at,
        "updated_at": run.updated_at,
    })
}

fn tool_run_audit_view(run: &ToolRun) -> Value {
    json!({
        "id": run.id,
        "response_id": run.response_id,
        "tool_id": run.tool_id,
        "call_id": run.call_id,
        "tool_name": run.tool_name,
        "status": run.status,
        "expires_at": run.expires_at,
    })
}

async fn get_tool_run_or_failure(state: &GatewayState, id: &str) -> Result<ToolRun, ApiFailure> {
    state.inner.store.expire_tool_runs().await.map_err(|err| {
        warn!("failed to expire tool runs: {err}");
        ApiFailure::internal(PROTOCOL, "Failed to update tool approval state.")
    })?;
    state
        .inner
        .store
        .get_tool_run(id)
        .await
        .map_err(|err| {
            warn!("failed to load tool run {id}: {err}");
            ApiFailure::internal(PROTOCOL, "Failed to load tool approval state.")
        })?
        .ok_or_else(|| {
            ApiFailure::from_class(PROTOCOL, ErrorClass::NotFound, format!("tool run '{id}'"))
        })
}

async fn authorize_tool_output(
    state: &GatewayState,
    headers: &axum::http::HeaderMap,
    run: &ToolRun,
) -> Result<(), ApiFailure> {
    let admin_failure = match require_admin(state, headers).await {
        Ok(()) => return Ok(()),
        Err(failure) => failure,
    };
    let Some(token) = headers
        .get("x-tool-callback-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(admin_failure);
    };
    let tool = state
        .inner
        .store
        .get_registered_tool(&run.tool_id)
        .await
        .map_err(|err| {
            warn!("failed to load registered tool {}: {err}", run.tool_id);
            ApiFailure::internal(PROTOCOL, "Failed to verify tool callback.")
        })?
        .ok_or_else(|| {
            ApiFailure::from_class(PROTOCOL, ErrorClass::NotFound, "Registered tool not found.")
        })?;
    let Some(expected_hash) = tool.callback_token_hash else {
        return Err(ApiFailure::from_class(
            PROTOCOL,
            ErrorClass::Auth,
            "This tool does not have a callback token configured.",
        ));
    };
    if !constant_time_eq(&hash_secret(token), &expected_hash) {
        return Err(ApiFailure::from_class(
            PROTOCOL,
            ErrorClass::Auth,
            "Invalid tool callback token.",
        ));
    }
    Ok(())
}

pub(crate) async fn list_tools(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    match app(&state).list_tools().await {
        Ok(tools) => json_response(
            200,
            &json!({ "data": tools.iter().map(registered_tool_view).collect::<Vec<_>>() }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn create_tool(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let name = match require_string(&payload, "name") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let parameters = payload
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    match app(&state)
        .register_tool(RegisterToolInput {
            name,
            description: opt_string(&payload, "description"),
            parameters,
            callback_token: opt_string(&payload, "callback_token"),
        })
        .await
    {
        Ok(tool) => {
            let view = registered_tool_view(&tool);
            write_audit(
                &state,
                client_ip.as_deref(),
                "tool.create",
                "registered_tool",
                Some(tool.id.clone()),
                Some(json!({
                    "name": tool.name,
                    "enabled": tool.enabled,
                    "callback_configured": tool.callback_token_hash.is_some(),
                })),
            )
            .await;
            json_response(201, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn update_tool(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let callback_token = if payload.get("callback_token").is_some() {
        Some(
            payload
                .get("callback_token")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        )
    } else {
        None
    };
    let enabled = match opt_bool(&payload, "enabled") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    match app(&state)
        .update_tool(
            &name,
            UpdateToolInput {
                description: opt_string(&payload, "description"),
                parameters: payload.get("parameters").cloned(),
                callback_token,
                enabled,
            },
        )
        .await
    {
        Ok(tool) => {
            let view = registered_tool_view(&tool);
            write_audit(
                &state,
                client_ip.as_deref(),
                "tool.update",
                "registered_tool",
                Some(tool.id.clone()),
                Some(json!({
                    "name": tool.name,
                    "enabled": tool.enabled,
                    "callback_configured": tool.callback_token_hash.is_some(),
                })),
            )
            .await;
            json_response(200, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn delete_tool(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let tool = match app(&state).get_tool(&name).await {
        Ok(tool) => tool,
        Err(err) => return app_failure(err).into_response(),
    };
    match app(&state).remove_tool(&name).await {
        Ok(()) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "tool.delete",
                "registered_tool",
                Some(tool.id),
                Some(json!({ "name": name })),
            )
            .await;
            json_response(200, &json!({ "deleted": name }))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn list_tool_runs(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let response_id = query.get("response_id").map(String::as_str);
    let status = match query.get("status") {
        Some(value) => match value.parse::<ToolRunStatus>() {
            Ok(status) => Some(status),
            Err(err) => return bad_request(err).into_response(),
        },
        None => None,
    };
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    match app(&state)
        .list_tool_runs(response_id, status, limit, offset)
        .await
    {
        Ok(runs) => json_response(
            200,
            &json!({ "data": runs.iter().map(tool_run_view).collect::<Vec<_>>() }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn get_tool_run(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => json_response(200, &tool_run_view(&run)),
        Err(failure) => failure.into_response(),
    }
}

pub(crate) async fn approve_tool_run(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    let approved = match state.inner.store.approve_tool_run(&id).await {
        Ok(value) => value,
        Err(err) => {
            warn!("failed to approve tool run {id}: {err}");
            return ApiFailure::internal(PROTOCOL, "Failed to approve tool run.").into_response();
        }
    };
    if !approved {
        return bad_request(format!(
            "tool run '{}' cannot be approved from status '{}'",
            id, run.status
        ))
        .into_response();
    }
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "tool_run.approve",
        "tool_run",
        Some(id),
        Some(tool_run_audit_view(&run)),
    )
    .await;
    json_response(200, &tool_run_view(&run))
}

pub(crate) async fn reject_tool_run(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    let reason = opt_string(&payload, "reason");
    let rejected = match state
        .inner
        .store
        .reject_tool_run(&id, reason.as_deref())
        .await
    {
        Ok(value) => value,
        Err(err) => {
            warn!("failed to reject tool run {id}: {err}");
            return ApiFailure::internal(PROTOCOL, "Failed to reject tool run.").into_response();
        }
    };
    if !rejected {
        return bad_request(format!(
            "tool run '{}' cannot be rejected from status '{}'",
            id, run.status
        ))
        .into_response();
    }
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "tool_run.reject",
        "tool_run",
        Some(id),
        Some(tool_run_audit_view(&run)),
    )
    .await;
    json_response(200, &tool_run_view(&run))
}

pub(crate) async fn submit_tool_run_output(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if parts.headers.get("x-tool-callback-token").is_none() {
        if let Err(failure) = require_admin(&state, &parts.headers).await {
            return failure.into_response();
        }
    }
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    if let Err(failure) = authorize_tool_output(&state, &parts.headers, &run).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let Some(output) = payload.get("output").cloned() else {
        return bad_request("Missing required field 'output'.").into_response();
    };
    if run.status == ToolRunStatus::OutputSubmitted {
        if run.output.as_ref() == Some(&output) {
            return json_response(200, &tool_run_view(&run));
        }
        return bad_request(format!("tool run '{}' already has a different output", id))
            .into_response();
    }
    if run.status != ToolRunStatus::Approved {
        return bad_request(format!(
            "tool run '{}' must be approved before output submission",
            id
        ))
        .into_response();
    }
    let submitted = match state.inner.store.submit_tool_run_output(&id, &output).await {
        Ok(value) => value,
        Err(err) => {
            warn!("failed to submit output for tool run {id}: {err}");
            return ApiFailure::internal(PROTOCOL, "Failed to submit tool output.").into_response();
        }
    };
    if !submitted {
        return bad_request(format!("tool run '{id}' is expired or no longer approved"))
            .into_response();
    }
    let run = match get_tool_run_or_failure(&state, &id).await {
        Ok(run) => run,
        Err(failure) => return failure.into_response(),
    };
    write_audit(
        &state,
        client_ip.as_deref(),
        "tool_run.output",
        "tool_run",
        Some(id),
        Some(tool_run_audit_view(&run)),
    )
    .await;
    json_response(200, &tool_run_view(&run))
}

pub(crate) async fn list_continuations(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let status = match query.get("status") {
        Some(value) => match value.parse::<ContinuationStatus>() {
            Ok(status) => Some(status),
            Err(err) => return bad_request(err).into_response(),
        },
        None => None,
    };
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    if let Err(err) = state.inner.store.expire_continuation_jobs().await {
        warn!("failed to expire continuation jobs: {err}");
        return ApiFailure::internal(PROTOCOL, "Failed to update response continuation state.")
            .into_response();
    }
    match state
        .inner
        .store
        .list_continuation_jobs(status, limit, offset)
        .await
    {
        Ok(jobs) => json_response(
            200,
            &json!({ "data": jobs.iter().map(continuation_view).collect::<Vec<_>>() }),
        ),
        Err(err) => {
            warn!("failed to list response continuations: {err}");
            ApiFailure::internal(PROTOCOL, "Failed to list response continuations.").into_response()
        }
    }
}

pub(crate) async fn get_continuation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    if let Err(err) = state.inner.store.expire_continuation_jobs().await {
        warn!("failed to expire continuation jobs: {err}");
        return ApiFailure::internal(PROTOCOL, "Failed to update response continuation state.")
            .into_response();
    }
    match state.inner.store.get_continuation_job(&id).await {
        Ok(Some(job)) => json_response(200, &continuation_view(&job)),
        Ok(None) => {
            ApiFailure::from_class(PROTOCOL, ErrorClass::NotFound, "Continuation not found.")
                .into_response()
        }
        Err(err) => {
            warn!("failed to load response continuation {id}: {err}");
            ApiFailure::internal(PROTOCOL, "Failed to load response continuation.").into_response()
        }
    }
}

pub(crate) async fn cancel_continuation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    match state.inner.store.cancel_continuation_job(&id).await {
        Ok(true) => match state.inner.store.get_continuation_job(&id).await {
            Ok(Some(job)) => {
                write_audit(
                    &state,
                    peer_ip(&parts.extensions).as_deref(),
                    "response.continuation.cancel",
                    "response_continuation",
                    Some(id),
                    Some(continuation_view(&job)),
                )
                .await;
                json_response(200, &continuation_view(&job))
            }
            Ok(None) => ApiFailure::internal(PROTOCOL, "Failed to load cancelled continuation.")
                .into_response(),
            Err(err) => {
                warn!("failed to load cancelled continuation: {err}");
                ApiFailure::internal(PROTOCOL, "Failed to load cancelled continuation.")
                    .into_response()
            }
        },
        Ok(false) => {
            bad_request(format!("Continuation '{id}' cannot be cancelled.")).into_response()
        }
        Err(err) => {
            warn!("failed to cancel response continuation {id}: {err}");
            ApiFailure::internal(PROTOCOL, "Failed to cancel response continuation.")
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Virtual models and route targets
// ---------------------------------------------------------------------------

pub(crate) async fn list_virtual_models(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    let virtual_models = match app.list_virtual_models().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    let mut data = Vec::new();
    for virtual_model in virtual_models {
        let targets = match app.list_route_targets(&virtual_model.id).await {
            Ok(value) => value,
            Err(err) => return app_failure(err).into_response(),
        };
        data.push(json!({
            "id": virtual_model.id,
            "display_name": virtual_model.display_name,
            "description": virtual_model.description,
            "strategy": virtual_model.strategy.as_str(),
            "enabled": virtual_model.enabled,
            "constraints": virtual_model.constraints,
            "parameter_policy": virtual_model.parameter_policy,
            "metadata": virtual_model.metadata,
            "created_at": virtual_model.created_at,
            "updated_at": virtual_model.updated_at,
            "targets": targets.iter().map(route_target_view).collect::<Vec<_>>(),
        }));
    }
    json_response(200, &json!({ "data": data }))
}

pub(crate) async fn create_virtual_model(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let name = match require_string(&payload, "name") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let strategy = match payload.get("strategy").and_then(Value::as_str) {
        Some(value) => match value.parse::<RoutingStrategy>() {
            Ok(strategy) => strategy,
            Err(err) => return bad_request(err).into_response(),
        },
        None => RoutingStrategy::Failover,
    };
    let constraints = match parse_constraints(&payload) {
        Ok(value) => value.unwrap_or_default(),
        Err(failure) => return failure.into_response(),
    };
    let parameter_policy = match parse_parameter_policy(&payload) {
        Ok(value) => value.unwrap_or_default(),
        Err(failure) => return failure.into_response(),
    };
    match app
        .add_virtual_model(AddVirtualModelInput {
            name,
            display_name: opt_string(&payload, "display_name"),
            description: opt_string(&payload, "description"),
            strategy,
            constraints,
            parameter_policy,
        })
        .await
    {
        Ok(virtual_model) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "virtual_model.create",
                "virtual_model",
                Some(virtual_model.id.clone()),
                Some(json!(virtual_model)),
            )
            .await;
            json_response(201, &json!(virtual_model))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn delete_virtual_model(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    if let Err(err) = app.remove_virtual_model(&name).await {
        return app_failure(err).into_response();
    }
    write_audit(
        &state,
        client_ip.as_deref(),
        "virtual_model.delete",
        "virtual_model",
        Some(name.clone()),
        None,
    )
    .await;
    json_response(200, &json!({ "deleted": name }))
}

pub(crate) async fn update_virtual_model(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let strategy = match payload.get("strategy") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str() {
            Some(value) => match value.parse::<RoutingStrategy>() {
                Ok(strategy) => Some(strategy),
                Err(err) => return bad_request(err).into_response(),
            },
            None => return bad_request("'strategy' must be a string.").into_response(),
        },
    };
    let enabled = match opt_bool(&payload, "enabled") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let constraints = match parse_constraints(&payload) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let parameter_policy = match parse_parameter_policy(&payload) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    match app
        .update_virtual_model(UpdateVirtualModelInput {
            name,
            display_name: opt_string(&payload, "display_name"),
            description: opt_string(&payload, "description"),
            strategy,
            enabled,
            constraints,
            parameter_policy,
        })
        .await
    {
        Ok(virtual_model) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "virtual_model.update",
                "virtual_model",
                Some(virtual_model.id.clone()),
                Some(json!(virtual_model)),
            )
            .await;
            json_response(200, &json!(virtual_model))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn add_route_target(
    State(state): State<GatewayState>,
    Path(virtual_model): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let model_id = match require_string(&payload, "model") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let priority = match opt_i32(&payload, "priority") {
        Ok(Some(priority)) => priority,
        Ok(None) => 1,
        Err(failure) => return failure.into_response(),
    };
    let weight = match opt_u32(&payload, "weight") {
        Ok(Some(weight)) => weight,
        Ok(None) => 1,
        Err(failure) => return failure.into_response(),
    };
    let constraints = match parse_constraints(&payload) {
        Ok(value) => value.unwrap_or_default(),
        Err(failure) => return failure.into_response(),
    };
    let conditions = match parse_route_target_conditions(&payload) {
        Ok(value) => value.unwrap_or_default(),
        Err(failure) => return failure.into_response(),
    };
    match app
        .add_route_target(AddRouteTargetInput {
            virtual_model,
            model_id,
            priority,
            weight,
            constraints,
            conditions,
        })
        .await
    {
        Ok(target) => {
            let view = route_target_view(&target);
            write_audit(
                &state,
                client_ip.as_deref(),
                "route_target.create",
                "route_target",
                Some(target.id.clone()),
                Some(view.clone()),
            )
            .await;
            json_response(201, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn remove_route_target(
    State(state): State<GatewayState>,
    Path((virtual_model, model_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    if let Err(err) = app.remove_route_target(&virtual_model, &model_id).await {
        return app_failure(err).into_response();
    }
    write_audit(
        &state,
        client_ip.as_deref(),
        "route_target.delete",
        "route_target",
        Some(format!("{virtual_model}/{model_id}")),
        None,
    )
    .await;
    json_response(
        200,
        &json!({ "deleted": model_id, "virtual_model": virtual_model }),
    )
}

pub(crate) async fn update_route_target(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let priority = match opt_i32(&payload, "priority") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let weight = match opt_u32(&payload, "weight") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let enabled = match opt_bool(&payload, "enabled") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let constraints = match parse_constraints(&payload) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let conditions = match parse_route_target_conditions(&payload) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    match app
        .update_route_target(&id, priority, weight, enabled, constraints, conditions)
        .await
    {
        Ok(target) => {
            let view = route_target_view(&target);
            write_audit(
                &state,
                client_ip.as_deref(),
                "route_target.update",
                "route_target",
                Some(target.id.clone()),
                Some(view.clone()),
            )
            .await;
            json_response(200, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// API keys
// ---------------------------------------------------------------------------

pub(crate) async fn list_keys(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    match app.list_keys().await {
        Ok(keys) => {
            let data: Vec<Value> = keys.iter().map(key_view).collect();
            json_response(200, &json!({ "data": data }))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn create_key(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let name = match require_string(&payload, "name") {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let budget = match parse_budget(payload.get("budget")) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let expires_at = match parse_expires_at(payload.get("expires_at")) {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let allowed_models = match payload.get("allowed_models") {
        None | Some(Value::Null) => None,
        Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
            Ok(models) => Some(models),
            Err(err) => {
                return bad_request(format!("invalid allowed_models: {err}")).into_response()
            }
        },
    };
    let scopes = match payload.get("scopes") {
        None | Some(Value::Null) => None,
        Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
            Ok(scopes) => Some(scopes),
            Err(err) => return bad_request(format!("invalid scopes: {err}")).into_response(),
        },
    };
    let parameter_policy = match parse_parameter_policy(&payload) {
        Ok(value) => value.unwrap_or_default(),
        Err(failure) => return failure.into_response(),
    };
    let input = CreateKeyInput {
        name,
        allowed_models,
        rpm_limit: match opt_u32(&payload, "rpm_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        tpm_limit: match opt_u64(&payload, "tpm_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        concurrency_limit: match opt_u32(&payload, "concurrency_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        },
        budget,
        parameter_policy,
        expires_at,
        scopes,
    };
    match app.create_key(input).await {
        Ok(created) => {
            let view = key_view(&created.api_key);
            write_audit(
                &state,
                client_ip.as_deref(),
                "api_key.create",
                "api_key",
                Some(created.api_key.id.clone()),
                Some(view.clone()),
            )
            .await;
            json_response(201, &json!({ "key": view, "api_key": created.plaintext }))
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn update_key(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    let mut key = match app.get_key(&id).await {
        Ok(key) => key,
        Err(err) => return app_failure(err).into_response(),
    };
    if let Some(name) = payload.get("name").and_then(Value::as_str) {
        if name.trim().is_empty() {
            return bad_request("'name' must not be empty.").into_response();
        }
        key.name = name.trim().to_string();
    }
    if let Some(value) = payload.get("allowed_models") {
        if value.is_null() {
            key.allowed_models = None;
        } else {
            match serde_json::from_value::<Vec<String>>(value.clone()) {
                Ok(models) => key.allowed_models = Some(models),
                Err(err) => {
                    return bad_request(format!("invalid allowed_models: {err}")).into_response()
                }
            }
        }
    }
    if payload.get("rpm_limit").is_some() {
        key.rpm_limit = match opt_u32(&payload, "rpm_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    }
    if payload.get("tpm_limit").is_some() {
        key.tpm_limit = match opt_u64(&payload, "tpm_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    }
    if payload.get("concurrency_limit").is_some() {
        key.concurrency_limit = match opt_u32(&payload, "concurrency_limit") {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    }
    if let Some(value) = payload.get("budget") {
        key.budget = match parse_budget(Some(value)) {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    }
    if payload.get("parameter_policy").is_some() {
        key.parameter_policy = match parse_parameter_policy(&payload) {
            Ok(value) => value.unwrap_or_default(),
            Err(failure) => return failure.into_response(),
        };
    }
    if payload.get("expires_at").is_some() {
        key.expires_at = match parse_expires_at(payload.get("expires_at")) {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    }
    if let Some(value) = payload.get("enabled") {
        match value.as_bool() {
            Some(enabled) => key.enabled = enabled,
            None => return bad_request("'enabled' must be a boolean.").into_response(),
        }
    }
    if let Some(value) = payload.get("scopes") {
        if value.is_null() {
            key.scopes = Vec::new();
        } else {
            match serde_json::from_value::<Vec<String>>(value.clone()) {
                Ok(scopes) => key.scopes = scopes,
                Err(err) => return bad_request(format!("invalid scopes: {err}")).into_response(),
            }
        }
    }
    match app.update_key(&key).await {
        Ok(updated) => {
            let view = key_view(&updated);
            write_audit(
                &state,
                client_ip.as_deref(),
                "api_key.update",
                "api_key",
                Some(updated.id.clone()),
                Some(view.clone()),
            )
            .await;
            json_response(200, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn revoke_key(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let app = app(&state);
    match app.revoke_key(&id).await {
        Ok(key) => {
            let view = key_view(&key);
            write_audit(
                &state,
                client_ip.as_deref(),
                "api_key.revoke",
                "api_key",
                Some(key.id.clone()),
                Some(view.clone()),
            )
            .await;
            json_response(200, &view)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Logs, usage, audit, maintenance
// ---------------------------------------------------------------------------

pub(crate) async fn list_logs(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let since = match query.get("since").filter(|value| !value.is_empty()) {
        Some(value) => match DateTime::parse_from_rfc3339(value) {
            Ok(parsed) => Some(parsed.with_timezone(&Utc)),
            Err(err) => return bad_request(format!("invalid 'since': {err}")).into_response(),
        },
        None => None,
    };
    let status = match query.get("status").filter(|value| !value.is_empty()) {
        Some(value) => match value.parse::<i32>() {
            Ok(status) => Some(status),
            Err(_) => return bad_request("'status' must be an integer.").into_response(),
        },
        None => None,
    };
    let filter = RequestLogFilter {
        api_key_id: query.get("api_key_id").filter(|v| !v.is_empty()).cloned(),
        model: query.get("model").filter(|v| !v.is_empty()).cloned(),
        status,
        since,
        limit: parse_limit(&query, 50, 500),
        offset: parse_offset(&query),
    };
    let app = app(&state);
    match app.list_request_logs(&filter).await {
        Ok(logs) => json_response(
            200,
            &json!({ "data": logs, "limit": filter.limit, "offset": filter.offset }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn usage(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let app = app(&state);
    let since = match query.get("since").filter(|value| !value.is_empty()) {
        Some(value) => match DateTime::parse_from_rfc3339(value) {
            Ok(parsed) => Some(parsed.with_timezone(&Utc)),
            Err(err) => return bad_request(format!("invalid 'since': {err}")).into_response(),
        },
        None => None,
    };
    let summary = if let Some(since) = since {
        match state.inner.store.usage_summary_since(Some(since)).await {
            Ok(value) => value,
            Err(err) => return app_failure(AppError::Store(err)).into_response(),
        }
    } else {
        match app.usage_summary().await {
            Ok(value) => value,
            Err(err) => return app_failure(err).into_response(),
        }
    };
    let (by_model, by_api_key) = match app.usage_breakdowns().await {
        Ok(value) => value,
        Err(err) => return app_failure(err).into_response(),
    };
    json_response(
        200,
        &json!({
            "summary": summary,
            "by_model": by_model,
            "by_api_key": by_api_key,
        }),
    )
}

pub(crate) async fn list_audit(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let limit = parse_limit(&query, 100, 500);
    let offset = parse_offset(&query);
    let app = app(&state);
    match app.list_audit_logs(limit, offset).await {
        Ok(logs) => json_response(
            200,
            &json!({ "data": logs, "limit": limit, "offset": offset }),
        ),
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn prune(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let days = match opt_u32(&payload, "days") {
        Ok(Some(days)) => days,
        Ok(None) => state.inner.config.logging.retention_days,
        Err(failure) => return failure.into_response(),
    };
    let app = app(&state);
    match app.prune_observability(days).await {
        Ok(stats) => {
            state.record_retention_cleanup(days, Ok(stats)).await;
            write_audit(
                &state,
                client_ip.as_deref(),
                "maintenance.prune",
                "observability",
                None,
                Some(json!({ "days": days, "request_logs_deleted": stats.request_logs_deleted, "usage_records_deleted": stats.usage_records_deleted, "response_states_deleted": stats.response_states_deleted })),
            )
            .await;
            json_response(
                200,
                &json!({
                    "days": days,
                    "request_logs_deleted": stats.request_logs_deleted,
                    "usage_records_deleted": stats.usage_records_deleted,
                    "response_states_deleted": stats.response_states_deleted,
                }),
            )
        }
        Err(err) => {
            state
                .record_retention_cleanup(days, Err(err.to_string()))
                .await;
            app_failure(err).into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Export / import
// ---------------------------------------------------------------------------

pub(crate) async fn export(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let include_secrets = query
        .get("include_secrets")
        .map(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    let app = app(&state);
    match app.export_control_plane(include_secrets).await {
        Ok(bundle) => {
            write_audit(
                &state,
                client_ip.as_deref(),
                "control_plane.export",
                "control_plane",
                None,
                Some(json!({ "include_secrets": include_secrets })),
            )
            .await;
            json_response(200, &bundle)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

pub(crate) async fn import(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let client_ip = peer_ip(&parts.extensions);
    let payload = match read_json(&state, body).await {
        Ok(value) => value,
        Err(failure) => return failure.into_response(),
    };
    let mut app = app(&state);
    match app.import_control_plane(&payload).await {
        Ok(summary) => {
            let value = serde_json::to_value(&summary).unwrap_or(Value::Null);
            write_audit(
                &state,
                client_ip.as_deref(),
                "control_plane.import",
                "control_plane",
                None,
                Some(value.clone()),
            )
            .await;
            json_response(200, &value)
        }
        Err(err) => app_failure(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

pub(crate) async fn metrics(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if !state.inner.config.metrics.enabled {
        let mut response = ApiFailure::from_class(
            PROTOCOL,
            ErrorClass::NotFound,
            "Metrics endpoint is disabled; set metrics.enabled = true in config.toml.",
        )
        .into_response();
        *response.status_mut() = axum::http::StatusCode::NOT_FOUND;
        return response;
    }
    if let Err(failure) = require_admin(&state, &parts.headers).await {
        return failure.into_response();
    }
    let text = state.inner.metrics.render(&state.inner.routing);
    let mut response = Response::new(axum::body::Body::from(text));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}
