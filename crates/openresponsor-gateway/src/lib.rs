mod admin;
mod auth;
mod errors;
mod metrics;
mod proxy;
mod streaming;
mod web;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, patch, post};
use axum::Router;
use openresponsor_config::BootstrapConfig;
use openresponsor_provider::{ProviderClient, ProviderError, UpstreamTimeouts};
use openresponsor_router::{HealthTracker, RateLimiter, RoutingState};
use openresponsor_secrets::Vault;
use openresponsor_store::Store;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::warn;
use uuid::Uuid;

use crate::metrics::Metrics;

#[derive(Clone)]
pub struct GatewayState {
    pub(crate) inner: Arc<GatewayInner>,
}

pub(crate) struct GatewayInner {
    pub(crate) config: BootstrapConfig,
    pub(crate) store: Store,
    pub(crate) vault: Arc<Vault>,
    pub(crate) provider: ProviderClient,
    pub(crate) health: HealthTracker,
    pub(crate) routing: RoutingState,
    pub(crate) limiter: Arc<RateLimiter>,
    pub(crate) metrics: Arc<Metrics>,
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
                routing: RoutingState::default(),
                limiter: Arc::new(RateLimiter::new()),
                metrics: Arc::new(Metrics::new()),
            }),
        })
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/readyz", get(readyz))
            .route("/", get(web::index))
            .route("/assets/app.js", get(web::app_js))
            .route("/assets/styles.css", get(web::styles_css))
            .route("/metrics", get(admin::metrics))
            .route("/v1/models", get(proxy::list_models))
            .route("/v1/chat/completions", post(proxy::chat_completions))
            .route("/v1/responses", post(proxy::responses))
            .route("/v1/embeddings", post(proxy::embeddings))
            .route("/v1/images/generations", post(proxy::image_generations))
            .route("/v1/images/edits", post(proxy::image_edits))
            .route("/v1/images/variations", post(proxy::image_variations))
            .route(
                "/v1/audio/transcriptions",
                post(proxy::audio_transcriptions),
            )
            .route("/v1/audio/speech", post(proxy::audio_speech))
            .route("/v1/messages", post(proxy::anthropic_messages))
            .route("/api/v1/overview", get(admin::overview))
            .route(
                "/api/v1/providers",
                get(admin::list_providers).post(admin::create_provider),
            )
            .route(
                "/api/v1/providers/{name}",
                patch(admin::update_provider).delete(admin::delete_provider),
            )
            .route(
                "/api/v1/providers/{name}/credentials",
                post(admin::add_credential),
            )
            .route(
                "/api/v1/providers/{name}/credentials/{id}",
                patch(admin::update_credential).delete(admin::delete_credential),
            )
            .route("/api/v1/providers/{name}/test", post(admin::test_provider))
            .route("/api/v1/providers/{name}/sync", post(admin::sync_provider))
            .route(
                "/api/v1/models",
                get(admin::list_models).post(admin::create_model),
            )
            .route(
                "/api/v1/models/{*id}",
                patch(admin::update_model).delete(admin::delete_model),
            )
            .route(
                "/api/v1/model-catalog/apply",
                post(admin::apply_model_catalog),
            )
            .route(
                "/api/v1/model-catalog/probe",
                post(admin::probe_model_catalog),
            )
            .route(
                "/api/v1/virtual-models",
                get(admin::list_virtual_models).post(admin::create_virtual_model),
            )
            .route(
                "/api/v1/virtual-models/{name}",
                patch(admin::update_virtual_model).delete(admin::delete_virtual_model),
            )
            .route(
                "/api/v1/virtual-models/{name}/targets",
                post(admin::add_route_target),
            )
            .route(
                "/api/v1/virtual-models/{name}/targets/{*model}",
                delete(admin::remove_route_target),
            )
            .route(
                "/api/v1/route-targets/{id}",
                patch(admin::update_route_target),
            )
            .route(
                "/api/v1/keys",
                get(admin::list_keys).post(admin::create_key),
            )
            .route("/api/v1/keys/{id}", patch(admin::update_key))
            .route("/api/v1/keys/{id}/revoke", post(admin::revoke_key))
            .route("/api/v1/logs", get(admin::list_logs))
            .route("/api/v1/usage", get(admin::usage))
            .route("/api/v1/audit", get(admin::list_audit))
            .route("/api/v1/status", get(admin::status))
            .route("/api/v1/maintenance/prune", post(admin::prune))
            .route("/api/v1/export", get(admin::export))
            .route("/api/v1/import", post(admin::import))
            .layer(DefaultBodyLimit::max(
                self.inner.config.server.request_body_limit_bytes,
            ))
            .layer(middleware::from_fn(request_id_middleware))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                metrics_middleware,
            ))
            .with_state(self.clone())
    }
}

async fn metrics_middleware(
    State(state): State<GatewayState>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    state.inner.metrics.request_started();
    let response = next.run(request).await;
    state.inner.metrics.request_finished(
        response.status().as_u16(),
        started.elapsed().as_millis() as u64,
    );
    response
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
pub(crate) struct RequestId(pub(crate) String);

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

pub(crate) fn json_response(status: u16, body: &Value) -> Response {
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
