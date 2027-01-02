use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use openresponsor_core::{ErrorClass, Pricing, TokenUsage};
use openresponsor_protocol::{SseParser, SseTranslator};
use openresponsor_provider::ByteStream;
use openresponsor_router::TpmReservation;
use openresponsor_store::Store;
use openresponsor_usage::compute_cost;
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;
use tracing::{debug, warn};

use crate::metrics::Metrics;
use crate::proxy::{
    build_response_state, make_request_log, make_usage_record, register_tool_runs, LogContext,
    ResponseStateContext,
};
use crate::GatewayState;

pub(crate) struct StreamLimits {
    concurrency_permit: Option<OwnedSemaphorePermit>,
    tpm_reservation: Option<TpmReservation>,
    metrics: Arc<Metrics>,
    response_state_context: Option<ResponseStateContext>,
}

pub(crate) struct StreamGuard {
    handle: tokio::runtime::Handle,
    store: Store,
    ctx: LogContext,
    pricing: Option<Pricing>,
    upstream_status: Option<i32>,
    translator: Box<dyn SseTranslator>,
    passthrough: bool,
    parser: SseParser,
    parsing: bool,
    bytes_out: i64,
    ttft_ms: Option<i64>,
    status: i32,
    error_class: Option<ErrorClass>,
    error_code: Option<String>,
    response_state_context: Option<ResponseStateContext>,
    finished: bool,
    _concurrency_permit: Option<OwnedSemaphorePermit>,
    tpm_reservation: Option<TpmReservation>,
    metrics: Arc<Metrics>,
    stream_active: bool,
}

impl StreamGuard {
    pub fn new(
        store: Store,
        ctx: LogContext,
        pricing: Option<Pricing>,
        upstream_status: Option<i32>,
        translator: Box<dyn SseTranslator>,
        passthrough: bool,
        limits: StreamLimits,
    ) -> Self {
        let handle = tokio::runtime::Handle::current();
        let status = upstream_status.unwrap_or(200);
        limits.metrics.stream_started();
        Self {
            handle,
            store,
            ctx,
            pricing,
            upstream_status,
            translator,
            passthrough,
            parser: SseParser::new(),
            parsing: true,
            bytes_out: 0,
            ttft_ms: None,
            status,
            error_class: None,
            error_code: None,
            response_state_context: limits.response_state_context,
            finished: false,
            _concurrency_permit: limits.concurrency_permit,
            tpm_reservation: limits.tpm_reservation,
            metrics: limits.metrics,
            stream_active: true,
        }
    }

    fn settle_accounting(&mut self) {
        if self.stream_active {
            self.stream_active = false;
            self.metrics.stream_finished();
        }
        if let Some(reservation) = self.tpm_reservation.take() {
            let usage = self.usage();
            reservation.settle(usage.total().max(0) as u64);
        }
    }

    fn process_events(
        &mut self,
        events: Vec<openresponsor_protocol::SseEvent>,
        out: &mut Vec<Bytes>,
    ) {
        for event in events {
            let frames = self.translator.on_event(&event);
            if !self.passthrough {
                for frame in frames {
                    self.bytes_out += frame.len() as i64;
                    out.push(Bytes::from(frame));
                }
            }
        }
    }

    /// Feed raw upstream bytes and return downstream bytes to forward.
    pub fn ingest(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.ctx.started.elapsed().as_millis() as i64);
        }
        let mut out = Vec::new();
        if self.parsing {
            match self.parser.feed(chunk) {
                Ok(events) => self.process_events(events, &mut out),
                Err(err) => {
                    debug!(request_id = %self.ctx.request_id, "SSE parsing stopped: {err}");
                    self.parsing = false;
                }
            }
        }
        if self.passthrough {
            self.bytes_out += chunk.len() as i64;
            out.push(Bytes::copy_from_slice(chunk));
        }
        out
    }

    /// Flush parser/translator state at end of stream.
    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.parsing {
            match self.parser.finish() {
                Ok(events) => self.process_events(events, &mut out),
                Err(err) => {
                    debug!(request_id = %self.ctx.request_id, "SSE parser flush failed: {err}");
                }
            }
            self.parsing = false;
        }
        let frames = self.translator.finish();
        if !self.passthrough {
            for frame in frames {
                self.bytes_out += frame.len() as i64;
                out.push(Bytes::from(frame));
            }
        }
        out
    }

    pub fn set_error(&mut self, status: i32, class: ErrorClass, code: &str) {
        self.status = status;
        self.error_class = Some(class);
        self.error_code = Some(code.to_string());
    }

    fn usage(&self) -> TokenUsage {
        self.translator.usage().unwrap_or_default()
    }

    fn completed_response(&self) -> Option<serde_json::Value> {
        self.translator.completed_response()
    }

    fn snapshot(
        &self,
    ) -> (
        openresponsor_core::UsageRecord,
        openresponsor_core::RequestLog,
    ) {
        let usage = self.usage();
        let cost = compute_cost(self.pricing.as_ref(), &usage);
        self.metrics.record_usage(
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_input_tokens,
            cost.as_ref().map(|(micros, _)| *micros),
        );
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
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.error_class.is_none() {
            self.status = 499;
            self.error_class = Some(ErrorClass::Cancelled);
            self.error_code = Some("client_closed".to_string());
        }
        let (usage_record, log) = self.snapshot();
        self.settle_accounting();
        let store = self.store.clone();
        self.handle.spawn(async move {
            if let Err(err) = store.insert_usage_and_log(&usage_record, &log).await {
                warn!(
                    request_id = %usage_record.request_id,
                    "failed to persist aborted stream: {err}"
                );
            }
        });
    }
}

pub(crate) struct StreamResponseParams {
    pub pricing: Option<Pricing>,
    pub upstream_status: u16,
    pub content_type: Option<String>,
    pub upstream: ByteStream,
    pub translator: Box<dyn SseTranslator>,
    pub passthrough: bool,
    pub concurrency_permit: Option<OwnedSemaphorePermit>,
    pub tpm_reservation: Option<TpmReservation>,
    pub response_state_context: Option<ResponseStateContext>,
}

pub(crate) fn stream_response(
    state: GatewayState,
    ctx: LogContext,
    params: StreamResponseParams,
) -> Response {
    let StreamResponseParams {
        pricing,
        upstream_status,
        content_type,
        upstream,
        translator,
        passthrough,
        concurrency_permit,
        tpm_reservation,
        response_state_context,
    } = params;
    let model_id = ctx.resolved_model.clone().unwrap_or_default();
    let provider_name = ctx.provider_name.clone().unwrap_or_default();
    let store = state.inner.store.clone();
    let metrics = Arc::clone(&state.inner.metrics);

    let body_stream = async_stream::stream! {
        let mut upstream = upstream;
        let mut guard = StreamGuard::new(
            store,
            ctx,
            pricing,
            Some(upstream_status as i32),
            translator,
            passthrough,
            StreamLimits {
                concurrency_permit,
                tpm_reservation,
                metrics,
                response_state_context,
            },
        );
        while let Some(item) = upstream.next().await {
            match item {
                Ok(chunk) => {
                    for bytes in guard.ingest(&chunk) {
                        yield Ok::<Bytes, std::io::Error>(bytes);
                    }
                }
                Err(err) => {
                    warn!(request_id = %guard.ctx.request_id, "upstream stream error: {err}");
                    guard.set_error(502, ErrorClass::Upstream, "upstream_stream_error");
                    break;
                }
            }
        }
        let completed_response = if guard.error_class.is_none() {
            let frames = guard.finish();
            let completed_response = guard.completed_response();
            for bytes in frames {
                yield Ok::<Bytes, std::io::Error>(bytes);
            }
            completed_response
        } else {
            None
        };
        if let (Some(context), Some(response)) =
            (guard.response_state_context.as_ref(), completed_response)
        {
            let mut response = response;
            if let Err(err) = register_tool_runs(&guard.store, context, &mut response).await {
                warn!(
                    request_id = %guard.ctx.request_id,
                    "failed to register Responses tool approval state: {err}"
                );
            }
            match build_response_state(context, &response) {
                Ok(response_state) => {
                    if let Err(err) = guard.store.insert_response_state(&response_state).await {
                        warn!(
                            request_id = %guard.ctx.request_id,
                            "failed to persist completed Responses state: {err}"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        request_id = %guard.ctx.request_id,
                        "failed to build completed Responses state: {err}"
                    );
                }
            }
        }
        let (usage_record, log) = guard.snapshot();
        guard.settle_accounting();
        guard.finished = true;
        let store = guard.store.clone();
        if let Err(err) = store.insert_usage_and_log(&usage_record, &log).await {
            warn!(request_id = %guard.ctx.request_id, "failed to persist stream usage: {err}");
        }
    };

    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::from_u16(upstream_status).unwrap_or(StatusCode::OK);
    let content_type = if passthrough {
        content_type.unwrap_or_else(|| "text/event-stream".to_string())
    } else {
        "text/event-stream".to_string()
    };
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_str(&content_type)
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
