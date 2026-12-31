use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use futures_util::StreamExt;
use openresponsor_config::BootstrapConfig;
use openresponsor_core::{
    new_id, now, ApiKey, AuthType, Credential, ErrorClass, Pricing, Provider, RequestLog,
    TokenUsage, UsageRecord,
};
use openresponsor_protocol::{
    error_body, error_response, estimate_input_tokens, estimate_non_stream_usage,
    is_streaming_request, prepare_chat_request, request_model, SseParser, UsageAccumulator,
};
use openresponsor_provider::{
    include_stream_usage, ByteStream, ChatOutcome, ProviderClient, ProviderError, UpstreamTimeouts,
};
use openresponsor_router::HealthTracker;
use openresponsor_secrets::{hash_secret, Vault};
use openresponsor_store::Store;
use openresponsor_usage::compute_cost;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::{debug, error, warn};
use uuid::Uuid;

#[derive(Clone)]
pub struct GatewayState {
    inner: Arc<GatewayInner>,
}

struct GatewayInner {
    config: BootstrapConfig,
    store: Store,
    vault: Arc<Vault>,
    provider: ProviderClient,
    health: HealthTracker,
}

impl GatewayState {
    pub fn new(
        config: BootstrapConfig,
        store: Store,
        vault: Arc<Vault>,
    ) -> Result<Self, ProviderError> {
        let timeouts = UpstreamTimeouts {
            connect: std::time::Duration::from_secs(config.server.connect_timeout_secs),
            read: std::time::Duration::from_secs(config.server.upstream_read_timeout_secs),
            total: std::time::Duration::from_secs(config.server.upstream_total_timeout_secs),
        };
        let provider = ProviderClient::new(timeouts)?;
        Ok(Self {
            inner: Arc::new(GatewayInner {
                config,
                store,
                vault,
                provider,
                health: HealthTracker::new(),
            }),
        })
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/readyz", get(readyz))
            .route("/v1/models", get(list_models))
            .route("/v1/chat/completions", post(chat_completions))
            .layer(DefaultBodyLimit::max(
                self.inner.config.server.request_body_limit_bytes,
            ))
            .layer(middleware::from_fn(request_id_middleware))
            .with_state(self.clone())
    }
}

pub async fn serve(
    listener: TcpListener,
    state: GatewayState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let app = state
        .router()
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

#[derive(Clone)]
struct RequestId(String);

async fn request_id_middleware(mut request: Request, next: Next) -> Response {
    let request_id = Uuid::now_v7().to_string();
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

fn json_response(status: u16, body: &Value) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

async fn healthz() -> Response {
    json_response(200, &json!({ "status": "ok" }))
}

async fn readyz(State(state): State<GatewayState>) -> Response {
    match state.inner.store.ping().await {
        Ok(()) => json_response(200, &json!({ "status": "ready" })),
        Err(err) => {
            warn!("readiness check failed: {err}");
            json_response(503, &json!({ "status": "unavailable" }))
        }
    }
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AuthContext {
    api_key_id: Option<String>,
    allowed_models: Option<Vec<String>>,
}

#[derive(Debug)]
struct ApiFailure {
    status: u16,
    body: Value,
    error_code: String,
}

impl ApiFailure {
    fn from_class(class: ErrorClass, message: impl AsRef<str>) -> Self {
        let (status, body) = error_response(class, message);
        let error_code = body
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_string();
        Self {
            status,
            body,
            error_code,
        }
    }

    fn custom(status: u16, error_type: &str, code: &str, message: impl AsRef<str>) -> Self {
        Self {
            status,
            body: error_body(message, error_type, Some(code)),
            error_code: code.to_string(),
        }
    }

    fn internal(message: impl AsRef<str>) -> Self {
        Self::from_class(ErrorClass::Internal, message)
    }

    fn into_response(self) -> Response {
        json_response(self.status, &self.body)
    }
}

fn extract_client_token(headers: &HeaderMap) -> Option<String> {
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

fn peer_ip(extensions: &axum::http::Extensions) -> Option<String> {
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

async fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    client_ip: Option<&str>,
    required_scope: &str,
) -> Result<AuthContext, ApiFailure> {
    let Some(token) = extract_client_token(headers) else {
        if state.inner.config.security.allow_anonymous_localhost && is_loopback_ip(client_ip) {
            return Ok(AuthContext {
                api_key_id: None,
                allowed_models: None,
            });
        }
        return Err(ApiFailure::from_class(
            ErrorClass::Auth,
            "Missing API key. Provide 'Authorization: Bearer <key>' or 'x-api-key'.",
        ));
    };

    let hash = hash_secret(&token);
    let key = match state.inner.store.find_api_key_by_hash(&hash).await {
        Ok(Some(key)) => key,
        Ok(None) => {
            return Err(ApiFailure::from_class(ErrorClass::Auth, "Invalid API key."));
        }
        Err(err) => {
            error!("failed to verify API key: {err}");
            return Err(ApiFailure::internal("Failed to verify API key."));
        }
    };

    validate_api_key(&key, required_scope)?;

    let store = state.inner.store.clone();
    let key_id = key.id.clone();
    tokio::spawn(async move {
        let _ = store.touch_api_key(&key_id).await;
    });

    Ok(AuthContext {
        api_key_id: Some(key.id),
        allowed_models: key.allowed_models,
    })
}

fn validate_api_key(key: &ApiKey, required_scope: &str) -> Result<(), ApiFailure> {
    if !key.enabled {
        return Err(ApiFailure::from_class(
            ErrorClass::Auth,
            "API key has been revoked.",
        ));
    }
    if let Some(expires_at) = key.expires_at {
        if expires_at <= now() {
            return Err(ApiFailure::from_class(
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
            403,
            "permission_error",
            "insufficient_scope",
            format!("API key does not have the '{required_scope}' scope."),
        ));
    }
    Ok(())
}

fn is_model_allowed(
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

// ---------------------------------------------------------------------------
// /v1/models
// ---------------------------------------------------------------------------

async fn list_models(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _body) = request.into_parts();
    let client_ip = peer_ip(&parts.extensions);
    let auth = match authenticate(&state, &parts.headers, client_ip.as_deref(), "models").await {
        Ok(auth) => auth,
        Err(failure) => return failure.into_response(),
    };

    let providers = match state.inner.store.list_providers().await {
        Ok(providers) => providers,
        Err(err) => {
            error!("failed to list providers: {err}");
            return ApiFailure::internal("Failed to load providers.").into_response();
        }
    };
    let provider_map: HashMap<String, Provider> = providers
        .into_iter()
        .map(|provider| (provider.id.clone(), provider))
        .collect();

    let models = match state.inner.store.list_models(None).await {
        Ok(models) => models,
        Err(err) => {
            error!("failed to list models: {err}");
            return ApiFailure::internal("Failed to load models.").into_response();
        }
    };

    let mut data = Vec::new();
    for model in models {
        if !model.enabled {
            continue;
        }
        let Some(provider) = provider_map.get(&model.provider_id) else {
            continue;
        };
        if !provider.enabled {
            continue;
        }
        if !is_model_allowed(auth.allowed_models.as_deref(), &model.id, &provider.name) {
            continue;
        }
        data.push(json!({
            "id": model.id,
            "object": "model",
            "created": model.created_at.timestamp(),
            "owned_by": provider.name,
            "context_window": model.context_window,
            "capabilities": model.capabilities,
            "source": model.source,
        }));
    }

    json_response(200, &json!({ "object": "list", "data": data }))
}

// ---------------------------------------------------------------------------
// /v1/chat/completions
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LogContext {
    request_id: String,
    api_key_id: Option<String>,
    requested_model: Option<String>,
    resolved_model: Option<String>,
    model_id: Option<String>,
    provider_id: Option<String>,
    provider_name: Option<String>,
    credential_id: Option<String>,
    endpoint: &'static str,
    stream: bool,
    client_ip: Option<String>,
    user_agent: Option<String>,
    bytes_in: i64,
    started: Instant,
}

fn make_usage_record(
    ctx: &LogContext,
    usage: &TokenUsage,
    cost: Option<(i64, String)>,
    status: i32,
    error_class: Option<String>,
    upstream_status: Option<i32>,
    ttft_ms: Option<i64>,
) -> UsageRecord {
    let (cost_micros, currency) = match cost {
        Some((micros, currency)) => (Some(micros), Some(currency)),
        None => (None, None),
    };
    let latency_ms = ctx.started.elapsed().as_millis() as i64;
    UsageRecord {
        id: new_id(),
        request_id: ctx.request_id.clone(),
        created_at: now(),
        api_key_id: ctx.api_key_id.clone(),
        virtual_model: ctx.requested_model.clone(),
        model_id: ctx.model_id.clone(),
        provider_id: ctx.provider_id.clone(),
        credential_id: ctx.credential_id.clone(),
        endpoint: ctx.endpoint.to_string(),
        stream: ctx.stream,
        status,
        error_class,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        cost_micros,
        currency,
        latency_ms,
        ttft_ms,
        upstream_status,
        usage_estimated: usage.estimated,
    }
}

fn make_request_log(
    ctx: &LogContext,
    status: i32,
    error_code: Option<String>,
    bytes_out: i64,
    ttft_ms: Option<i64>,
    metadata: Value,
) -> RequestLog {
    let latency_ms = ctx.started.elapsed().as_millis() as i64;
    RequestLog {
        request_id: ctx.request_id.clone(),
        created_at: now(),
        method: "POST".to_string(),
        path: ctx.endpoint.to_string(),
        api_key_id: ctx.api_key_id.clone(),
        model: ctx.requested_model.clone(),
        resolved_model: ctx.resolved_model.clone(),
        provider_id: ctx.provider_id.clone(),
        credential_id: ctx.credential_id.clone(),
        status,
        error_code,
        latency_ms,
        ttft_ms,
        bytes_in: ctx.bytes_in,
        bytes_out,
        client_ip: ctx.client_ip.clone(),
        user_agent: ctx.user_agent.clone(),
        metadata,
    }
}

fn apply_trace_headers(response: &mut Response, model_id: &str, provider_name: &str) {
    if let Ok(value) = HeaderValue::from_str(model_id) {
        response
            .headers_mut()
            .insert("x-openresponsor-model", value);
    }
    if let Ok(value) = HeaderValue::from_str(provider_name) {
        response
            .headers_mut()
            .insert("x-openresponsor-provider", value);
    }
}

async fn record_failure(
    state: &GatewayState,
    ctx: &LogContext,
    status: u16,
    class: ErrorClass,
    error_code: &str,
    upstream_status: Option<i32>,
) {
    let usage = TokenUsage::default();
    let usage_record = make_usage_record(
        ctx,
        &usage,
        None,
        status as i32,
        Some(class.as_str().to_string()),
        upstream_status,
        None,
    );
    let log = make_request_log(
        ctx,
        status as i32,
        Some(error_code.to_string()),
        0,
        None,
        json!({}),
    );
    if let Err(err) = state
        .inner
        .store
        .insert_usage_and_log(&usage_record, &log)
        .await
    {
        warn!(request_id = %ctx.request_id, "failed to persist failed request: {err}");
    }
}

async fn chat_completions(State(state): State<GatewayState>, request: Request) -> Response {
    let started = Instant::now();
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .map(|id| id.0.clone())
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    let (parts, body) = request.into_parts();
    let client_ip = peer_ip(&parts.extensions);
    let user_agent = parts
        .headers
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);

    let auth = match authenticate(&state, &parts.headers, client_ip.as_deref(), "chat").await {
        Ok(auth) => auth,
        Err(failure) => {
            debug!(request_id = %request_id, code = %failure.error_code, "authentication failed");
            return failure.into_response();
        }
    };

    let mut ctx = LogContext {
        request_id: request_id.clone(),
        api_key_id: auth.api_key_id.clone(),
        requested_model: None,
        resolved_model: None,
        model_id: None,
        provider_id: None,
        provider_name: None,
        credential_id: None,
        endpoint: "/v1/chat/completions",
        stream: false,
        client_ip,
        user_agent,
        bytes_in: 0,
        started,
    };

    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let failure = ApiFailure::from_class(
                ErrorClass::BadRequest,
                format!("Request body is invalid or exceeds the {limit} byte limit."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::BadRequest,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    ctx.bytes_in = bytes.len() as i64;

    let body_json: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => {
            let failure = ApiFailure::from_class(
                ErrorClass::BadRequest,
                format!("Invalid JSON request body: {err}."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::BadRequest,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let streaming = is_streaming_request(&body_json);
    ctx.stream = streaming;

    let Some(requested_model) = request_model(&body_json).map(ToString::to_string) else {
        let failure = ApiFailure::from_class(
            ErrorClass::BadRequest,
            "Request body must include a string 'model' field.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::BadRequest,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };
    ctx.requested_model = Some(requested_model.clone());

    if requested_model.trim().is_empty() {
        let failure = ApiFailure::from_class(
            ErrorClass::BadRequest,
            "Request body 'model' field must not be empty.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::BadRequest,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    if !body_json
        .get("messages")
        .map(Value::is_array)
        .unwrap_or(false)
    {
        let failure = ApiFailure::from_class(
            ErrorClass::BadRequest,
            "Request body must include a 'messages' array.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::BadRequest,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    let model = match state.inner.store.get_model(&requested_model).await {
        Ok(Some(model)) if model.enabled => model,
        Ok(Some(_)) => {
            let failure = ApiFailure::from_class(
                ErrorClass::NotFound,
                format!("The requested model '{requested_model}' is disabled."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::NotFound,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
        Ok(None) => {
            let failure = ApiFailure::from_class(
                ErrorClass::NotFound,
                format!("The requested model '{requested_model}' does not exist."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::NotFound,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
        Err(err) => {
            error!("failed to load model {requested_model}: {err}");
            let failure = ApiFailure::internal("Failed to load the requested model.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::Internal,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let provider = match state
        .inner
        .store
        .get_provider_by_id(&model.provider_id)
        .await
    {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            let failure = ApiFailure::internal("Provider for the requested model was not found.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::Internal,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
        Err(err) => {
            error!("failed to load provider: {err}");
            let failure = ApiFailure::internal("Failed to load the provider.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::Internal,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    ctx.resolved_model = Some(model.id.clone());
    ctx.model_id = Some(model.id.clone());
    ctx.provider_id = Some(provider.id.clone());
    ctx.provider_name = Some(provider.name.clone());

    if !provider.enabled {
        let failure = ApiFailure::custom(
            503,
            "server_error",
            "provider_disabled",
            "The provider for the requested model is disabled.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::Upstream,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    if !is_model_allowed(auth.allowed_models.as_deref(), &model.id, &provider.name) {
        let failure = ApiFailure::custom(
            403,
            "permission_error",
            "model_not_allowed",
            format!("This API key is not allowed to use model '{}'.", model.id),
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::Auth,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    let credentials = match state
        .inner
        .store
        .list_enabled_credentials(&provider.id)
        .await
    {
        Ok(credentials) => credentials,
        Err(err) => {
            error!("failed to load credentials: {err}");
            let failure = ApiFailure::internal("Failed to load provider credentials.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::Internal,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    // Providers with auth_type = none (e.g. local Ollama) are attempted once without credentials.
    let attempts: Vec<Option<Credential>> = if provider.auth_type == AuthType::None {
        vec![None]
    } else {
        let ordered_credentials = state.inner.health.order_credentials(&credentials, now());
        if ordered_credentials.is_empty() {
            let failure = ApiFailure::custom(
                503,
                "server_error",
                "no_available_credential",
                "No enabled credential is configured for this provider.",
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                ErrorClass::Upstream,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
        ordered_credentials.into_iter().map(Some).collect()
    };

    let prepared = prepare_chat_request(
        &body_json,
        &model.upstream_model_id,
        streaming,
        include_stream_usage(&provider) && streaming,
    );

    let attempt_count = attempts.len();
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;

    for (index, maybe_credential) in attempts.into_iter().enumerate() {
        ctx.credential_id = maybe_credential
            .as_ref()
            .map(|credential| credential.id.clone());
        let secret = match &maybe_credential {
            Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                Ok(secret) => Some(secret),
                Err(err) => {
                    error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                    let _ = state
                        .inner
                        .store
                        .update_credential_status(
                            &credential.id,
                            Some("failed to decrypt credential"),
                            false,
                        )
                        .await;
                    continue;
                }
            },
            None => None,
        };

        let outcome = match state
            .inner
            .provider
            .chat(&provider, secret.as_deref(), &prepared, streaming)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                error!(request_id = %request_id, "failed to build upstream request: {err}");
                let failure = ApiFailure::internal("Failed to build the upstream request.");
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    ErrorClass::Internal,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };

        match outcome {
            ChatOutcome::Success {
                status,
                content_type,
                body,
            } => {
                if let Some(credential) = &maybe_credential {
                    state.inner.health.record_success(&credential.id);
                    let _ = state
                        .inner
                        .store
                        .update_credential_status(&credential.id, None, true)
                        .await;
                }

                let response_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let usage = estimate_non_stream_usage(&prepared, &response_json);
                let cost = compute_cost(model.pricing.as_ref(), &usage);
                let bytes_out = body.len() as i64;

                let usage_record = make_usage_record(
                    &ctx,
                    &usage,
                    cost,
                    status as i32,
                    None,
                    Some(status as i32),
                    None,
                );
                let log = make_request_log(
                    &ctx,
                    status as i32,
                    None,
                    bytes_out,
                    None,
                    json!({ "attempts": index + 1 }),
                );
                if let Err(err) = state
                    .inner
                    .store
                    .insert_usage_and_log(&usage_record, &log)
                    .await
                {
                    warn!(request_id = %request_id, "failed to persist usage: {err}");
                }

                let mut response = Response::new(Body::from(body));
                *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                let content_type = content_type.unwrap_or_else(|| "application/json".to_string());
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_str(&content_type)
                        .unwrap_or(HeaderValue::from_static("application/json")),
                );
                apply_trace_headers(&mut response, &model.id, &provider.name);
                return response;
            }
            ChatOutcome::Stream {
                status,
                content_type,
                stream,
            } => {
                if let Some(credential) = &maybe_credential {
                    state.inner.health.record_success(&credential.id);
                    let _ = state
                        .inner
                        .store
                        .update_credential_status(&credential.id, None, true)
                        .await;
                }

                let input_estimate = estimate_input_tokens(&prepared);
                return stream_response(
                    state.clone(),
                    ctx.clone(),
                    model.pricing.clone(),
                    status,
                    content_type,
                    stream,
                    input_estimate,
                );
            }
            ChatOutcome::HttpError {
                status,
                body,
                class,
                retry_after,
            } => {
                let body_text: String = String::from_utf8_lossy(&body).chars().take(300).collect();
                let message = format!("upstream HTTP {status}: {}", body_text.trim());
                if class.retryable_with_another_credential() {
                    if let Some(credential) = &maybe_credential {
                        state.inner.health.record_failure(
                            &credential.id,
                            class,
                            retry_after,
                            now(),
                        );
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, Some(&message), false)
                            .await;
                    }
                    last_failure = Some((class, message, Some(status as i32)));
                    continue;
                }

                // Non-retryable client errors are passed through unchanged.
                let bytes_out = body.len() as i64;
                let usage = TokenUsage::default();
                let usage_record = make_usage_record(
                    &ctx,
                    &usage,
                    None,
                    status as i32,
                    Some(class.as_str().to_string()),
                    Some(status as i32),
                    None,
                );
                let log = make_request_log(
                    &ctx,
                    status as i32,
                    Some(class_error_code(class).to_string()),
                    bytes_out,
                    None,
                    json!({ "attempts": index + 1 }),
                );
                if let Err(err) = state
                    .inner
                    .store
                    .insert_usage_and_log(&usage_record, &log)
                    .await
                {
                    warn!(request_id = %request_id, "failed to persist upstream error: {err}");
                }

                let is_json = serde_json::from_slice::<Value>(&body).is_ok();
                let mut response = Response::new(Body::from(body));
                *response.status_mut() =
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static(if is_json {
                        "application/json"
                    } else {
                        "text/plain"
                    }),
                );
                apply_trace_headers(&mut response, &model.id, &provider.name);
                return response;
            }
            ChatOutcome::Transport { class, message } => {
                if let Some(credential) = &maybe_credential {
                    state
                        .inner
                        .health
                        .record_failure(&credential.id, class, None, now());
                    let _ = state
                        .inner
                        .store
                        .update_credential_status(&credential.id, Some(&message), false)
                        .await;
                }
                last_failure = Some((class, message, None));
                continue;
            }
        }
    }

    let Some((class, message, upstream_status)) = last_failure else {
        let failure = ApiFailure::internal("No usable provider credential could be decrypted.");
        record_failure(
            &state,
            &ctx,
            failure.status,
            ErrorClass::Internal,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };

    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials: {message}"),
        )
    } else {
        ApiFailure::from_class(
            class,
            format!("Upstream request failed after {attempt_count} attempt(s): {message}"),
        )
    };
    record_failure(
        &state,
        &ctx,
        failure.status,
        class,
        &failure.error_code,
        upstream_status,
    )
    .await;
    failure.into_response()
}

fn class_error_code(class: ErrorClass) -> &'static str {
    match class {
        ErrorClass::Auth => "invalid_api_key",
        ErrorClass::RateLimit => "rate_limit_exceeded",
        ErrorClass::Timeout => "upstream_timeout",
        ErrorClass::BadRequest => "invalid_request",
        ErrorClass::NotFound => "model_not_found",
        ErrorClass::ContextLength => "context_length_exceeded",
        ErrorClass::Upstream => "upstream_error",
        ErrorClass::Cancelled => "client_cancelled",
        ErrorClass::Internal => "internal_error",
        ErrorClass::Other => "error",
    }
}

// ---------------------------------------------------------------------------
// Streaming response and accounting
// ---------------------------------------------------------------------------

struct StreamGuard {
    handle: tokio::runtime::Handle,
    store: Store,
    ctx: LogContext,
    pricing: Option<Pricing>,
    upstream_status: Option<i32>,
    parser: SseParser,
    accumulator: UsageAccumulator,
    usage_parsing: bool,
    bytes_out: i64,
    ttft_ms: Option<i64>,
    status: i32,
    error_class: Option<ErrorClass>,
    error_code: Option<String>,
    finished: bool,
}

impl StreamGuard {
    fn new(
        store: Store,
        ctx: LogContext,
        pricing: Option<Pricing>,
        upstream_status: Option<i32>,
        input_estimate: i64,
    ) -> Self {
        let handle = tokio::runtime::Handle::current();
        let status = upstream_status.unwrap_or(200);
        Self {
            handle,
            store,
            ctx,
            pricing,
            upstream_status,
            parser: SseParser::new(),
            accumulator: UsageAccumulator::new(input_estimate),
            usage_parsing: true,
            bytes_out: 0,
            ttft_ms: None,
            status,
            error_class: None,
            error_code: None,
            finished: false,
        }
    }

    fn ingest(&mut self, chunk: &[u8]) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.ctx.started.elapsed().as_millis() as i64);
        }
        self.bytes_out += chunk.len() as i64;
        if !self.usage_parsing {
            return;
        }
        match self.parser.feed(chunk) {
            Ok(events) => {
                for event in events {
                    self.accumulator.consume_event(&event);
                }
            }
            Err(err) => {
                debug!(request_id = %self.ctx.request_id, "SSE usage parsing stopped: {err}");
                self.usage_parsing = false;
            }
        }
    }

    fn flush_parser(&mut self) {
        if !self.usage_parsing {
            return;
        }
        match self.parser.finish() {
            Ok(events) => {
                for event in events {
                    self.accumulator.consume_event(&event);
                }
            }
            Err(err) => {
                debug!(request_id = %self.ctx.request_id, "SSE parser flush failed: {err}");
            }
        }
    }

    fn snapshot(&self) -> (UsageRecord, RequestLog) {
        let usage = self.accumulator.clone().finalize();
        let cost = compute_cost(self.pricing.as_ref(), &usage);
        let usage_record = make_usage_record(
            &self.ctx,
            &usage,
            cost,
            self.status,
            self.error_class.map(|class| class.as_str().to_string()),
            self.upstream_status,
            self.ttft_ms,
        );
        let log = make_request_log(
            &self.ctx,
            self.status,
            self.error_code.clone(),
            self.bytes_out,
            self.ttft_ms,
            json!({}),
        );
        (usage_record, log)
    }

    fn cancel(&mut self) {
        self.status = 499;
        self.error_class = Some(ErrorClass::Cancelled);
        self.error_code = Some("client_closed".to_string());
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.cancel();
        let (usage_record, log) = self.snapshot();
        let store = self.store.clone();
        self.handle.spawn(async move {
            if let Err(err) = store.insert_usage_and_log(&usage_record, &log).await {
                warn!(request_id = %usage_record.request_id, "failed to persist cancelled stream: {err}");
            }
        });
    }
}

fn stream_response(
    state: GatewayState,
    ctx: LogContext,
    pricing: Option<Pricing>,
    upstream_status: u16,
    content_type: Option<String>,
    upstream: ByteStream,
    input_estimate: i64,
) -> Response {
    let model_id = ctx.resolved_model.clone().unwrap_or_default();
    let provider_name = ctx.provider_name.clone().unwrap_or_default();
    let store = state.inner.store.clone();
    let body_stream = async_stream::stream! {
        let mut upstream = upstream;
        let mut guard = StreamGuard::new(
            store,
            ctx,
            pricing,
            Some(upstream_status as i32),
            input_estimate,
        );
        while let Some(item) = upstream.next().await {
            match item {
                Ok(chunk) => {
                    guard.ingest(&chunk);
                    yield Ok::<Bytes, std::io::Error>(chunk);
                }
                Err(err) => {
                    warn!(request_id = %guard.ctx.request_id, "upstream stream error: {err}");
                    guard.status = 502;
                    guard.error_class = Some(ErrorClass::Upstream);
                    guard.error_code = Some("upstream_stream_error".to_string());
                    break;
                }
            }
        }
        if guard.error_class.is_none() {
            guard.flush_parser();
        }
        let (usage_record, log) = guard.snapshot();
        guard.finished = true;
        let store = guard.store.clone();
        if let Err(err) = store.insert_usage_and_log(&usage_record, &log).await {
            warn!(request_id = %guard.ctx.request_id, "failed to persist stream usage: {err}");
        }
    };

    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::from_u16(upstream_status).unwrap_or(StatusCode::OK);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_str(content_type.as_deref().unwrap_or("text/event-stream"))
            .unwrap_or(HeaderValue::from_static("text/event-stream")),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(value) = HeaderValue::from_str(&model_id) {
        response
            .headers_mut()
            .insert("x-openresponsor-model", value);
    }
    if let Ok(value) = HeaderValue::from_str(&provider_name) {
        response
            .headers_mut()
            .insert("x-openresponsor-provider", value);
    }
    response
}
