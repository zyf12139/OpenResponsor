use std::collections::HashMap;
use std::time::Instant;

use axum::body::{to_bytes, Body};
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Datelike, TimeZone, Utc};
use openresponsor_core::{
    json_exceeds_nesting_depth, new_id, now, AuditLog, AuthType, ContinuationJob,
    ContinuationStatus, Credential, ErrorClass, Model, ParameterPolicy, Provider, RequestLog,
    RouteTarget, RouteTargetConditions, RoutingConstraints, TokenUsage, ToolRun, ToolRunStatus,
    UsageRecord, MAX_JSON_NESTING_DEPTH,
};
use openresponsor_protocol::{
    anthropic, audio, convert, embeddings, images, openai, speech, AnthropicPassthroughTracker,
    AnthropicToOpenAiStream, OpenAiPassthroughTracker, OpenAiToAnthropicStream, ResponsesStream,
    SseTranslator,
};
use openresponsor_provider::{
    include_stream_usage, AudioOutcome, ChatOutcome, EmbeddingOutcome, ImageOutcome, ProviderError,
    SpeechOutcome,
};
use openresponsor_router::RouteCandidate;
use openresponsor_store::{ResponseState, Store};
use openresponsor_usage::compute_cost;
use serde_json::{json, Value};
use tokio::sync::OwnedSemaphorePermit;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::auth::{
    allowed_matches_name, authenticate, extract_client_token, is_model_allowed, peer_ip,
    AuthContext,
};
use crate::errors::{ApiFailure, IngressProtocol};
use crate::streaming::{stream_response, StreamResponseParams};
use crate::{json_response, GatewayState, RequestId};

// ---------------------------------------------------------------------------
// Request/response logging helpers (also used by streaming.rs)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct LogContext {
    pub request_id: String,
    pub api_key_id: Option<String>,
    pub requested_model: Option<String>,
    pub resolved_model: Option<String>,
    pub model_id: Option<String>,
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    pub credential_id: Option<String>,
    pub endpoint: &'static str,
    pub stream: bool,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub bytes_in: i64,
    pub started: Instant,
}

#[derive(Clone)]
pub(crate) struct ResponseStateContext {
    pub api_key_id: String,
    pub model: String,
    pub previous_response_id: Option<String>,
    pub conversation_id: Option<String>,
    pub messages: Value,
    pub expires_at: DateTime<Utc>,
}

pub(crate) fn build_response_state(
    context: &ResponseStateContext,
    response: &Value,
) -> Result<ResponseState, String> {
    let id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "completed Responses response is missing an id".to_string())?;
    let status = response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
        .to_string();
    let mut messages = context
        .messages
        .as_array()
        .cloned()
        .ok_or_else(|| "normalized Responses messages must be an array".to_string())?;
    if let Some(assistant_messages) =
        openresponsor_protocol::responses::response_to_chat_messages(response).as_array()
    {
        messages.extend(assistant_messages.iter().cloned());
    }
    let messages = openresponsor_protocol::responses::sanitize_messages_for_response_state(
        &Value::Array(messages),
    );
    Ok(ResponseState {
        id: id.to_string(),
        api_key_id: context.api_key_id.clone(),
        created_at: response
            .get("created_at")
            .and_then(Value::as_i64)
            .and_then(|timestamp| Utc.timestamp_opt(timestamp, 0).single())
            .unwrap_or_else(now),
        model: context.model.clone(),
        status,
        previous_response_id: context.previous_response_id.clone(),
        conversation_id: context.conversation_id.clone(),
        output: response.clone(),
        messages,
        expires_at: context.expires_at,
    })
}

const TOOL_RUN_TTL_MINUTES: i64 = 15;

fn tool_run_view(run: &ToolRun) -> Value {
    json!({
        "id": run.id,
        "call_id": run.call_id,
        "tool_name": run.tool_name,
        "status": run.status,
        "expires_at": run.expires_at,
    })
}

/// Create approval records for registered tools without ever executing them.
pub(crate) async fn register_tool_runs(
    store: &Store,
    context: &ResponseStateContext,
    response: &mut Value,
) -> Result<Vec<ToolRun>, String> {
    let Some(output) = response.get("output").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let response_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Responses response is missing an id".to_string())?;
    let mut runs = Vec::new();
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let Some(call_id) = item.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(tool_name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(tool) = store
            .get_registered_tool_by_name(tool_name)
            .await
            .map_err(|err| err.to_string())?
        else {
            continue;
        };
        if !tool.enabled {
            continue;
        }
        let arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .map(|value| {
                serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()))
            })
            .unwrap_or_else(|| json!({}));
        let run = ToolRun {
            id: new_id(),
            response_id: response_id.to_string(),
            api_key_id: context.api_key_id.clone(),
            tool_id: tool.id,
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            arguments,
            status: ToolRunStatus::PendingApproval,
            output: None,
            rejection_reason: None,
            expires_at: now() + chrono::Duration::minutes(TOOL_RUN_TTL_MINUTES),
            created_at: now(),
            updated_at: now(),
        };
        if store
            .insert_tool_run(&run)
            .await
            .map_err(|err| err.to_string())?
        {
            runs.push(run);
        } else if let Some(existing) = store
            .get_tool_run_for_call(response_id, &context.api_key_id, call_id)
            .await
            .map_err(|err| err.to_string())?
        {
            runs.push(existing);
        }
    }
    if !runs.is_empty() {
        if let Some(action) = response
            .get_mut("required_action")
            .and_then(Value::as_object_mut)
        {
            action.insert("approval_required".to_string(), json!(true));
            action.insert(
                "tool_runs".to_string(),
                Value::Array(runs.iter().map(tool_run_view).collect()),
            );
        }
    }
    Ok(runs)
}

fn response_tool_output_value(content: &Value) -> Value {
    content
        .as_str()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_else(|| content.clone())
}

async fn consume_tool_output_messages(
    store: &Store,
    response_id: &str,
    api_key_id: &str,
    messages: &[Value],
) -> Result<(), String> {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(call_id) = message.get("tool_call_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(run) = store
            .get_tool_run_for_call(response_id, api_key_id, call_id)
            .await
            .map_err(|err| err.to_string())?
        else {
            continue;
        };
        let output = response_tool_output_value(
            message
                .get("content")
                .unwrap_or(&Value::String(String::new())),
        );
        match run.status {
            ToolRunStatus::Approved => {
                if !store
                    .submit_tool_run_output(&run.id, &output)
                    .await
                    .map_err(|err| err.to_string())?
                {
                    return Err(format!(
                        "tool run '{}' is expired or no longer approved",
                        run.id
                    ));
                }
            }
            ToolRunStatus::OutputSubmitted => {
                if run.output.as_ref() != Some(&output) {
                    return Err(format!(
                        "tool run '{}' already has a different output",
                        run.id
                    ));
                }
            }
            ToolRunStatus::PendingApproval => {
                return Err(format!(
                    "tool call '{call_id}' requires approval before output can be submitted"
                ));
            }
            ToolRunStatus::Rejected => {
                return Err(format!("tool call '{call_id}' was rejected"));
            }
            ToolRunStatus::Expired => {
                return Err(format!("tool call '{call_id}' has expired"));
            }
        }
    }
    Ok(())
}

async fn append_submitted_tool_outputs(
    store: &Store,
    response_id: &str,
    api_key_id: &str,
    messages: &mut Vec<Value>,
) -> Result<(), String> {
    let runs = store
        .list_tool_runs_for_key(response_id, api_key_id, ToolRunStatus::OutputSubmitted)
        .await
        .map_err(|err| err.to_string())?;
    let existing: std::collections::HashSet<String> = messages
        .iter()
        .filter_map(|message| {
            (message.get("role").and_then(Value::as_str) == Some("tool"))
                .then(|| message.get("tool_call_id").and_then(Value::as_str))
                .flatten()
                .map(ToString::to_string)
        })
        .collect();
    for run in runs {
        if existing.contains(&run.call_id) {
            continue;
        }
        let Some(output) = run.output else {
            continue;
        };
        let content = if let Some(text) = output.as_str() {
            text.to_string()
        } else {
            serde_json::to_string(&output).map_err(|err| err.to_string())?
        };
        messages.push(json!({
            "role": "tool",
            "tool_call_id": run.call_id,
            "content": content,
        }));
    }
    Ok(())
}

const CONTINUATION_TTL_MINUTES: i64 = 15;

pub(crate) fn continuation_view(job: &ContinuationJob) -> Value {
    json!({
        "id": job.id,
        "object": "response.continuation",
        "response_id": job.response_id,
        "status": job.status,
        "result_response_id": job.result_response_id,
        "error": job.error_code.as_ref().map(|code| json!({
            "code": code,
            "message": job.error_message,
        })),
        "expires_at": job.expires_at,
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "started_at": job.started_at,
        "completed_at": job.completed_at,
    })
}

async fn record_continuation_audit(
    state: &GatewayState,
    actor: String,
    action: &str,
    job: &ContinuationJob,
) {
    let log = AuditLog {
        id: new_id(),
        created_at: now(),
        actor,
        action: action.to_string(),
        resource_type: "response_continuation".to_string(),
        resource_id: Some(job.id.clone()),
        before: None,
        after: Some(json!({
            "response_id": job.response_id,
            "api_key_id": job.api_key_id,
            "status": job.status,
            "result_response_id": job.result_response_id,
            "error_code": job.error_code,
        })),
        ip: None,
    };
    if let Err(err) = state.inner.store.insert_audit_log(&log).await {
        warn!("failed to write continuation audit log: {err}");
    }
}

fn continuation_failure(message: impl Into<String>) -> ApiFailure {
    let message = message.into();
    ApiFailure::custom(
        IngressProtocol::OpenAiResponses,
        400,
        "invalid_request_error",
        "continuation_invalid",
        message,
    )
}

async fn load_client_continuation(
    state: &GatewayState,
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
    id: &str,
) -> Result<(String, ContinuationJob), ApiFailure> {
    let client_ip = peer_ip(extensions);
    let auth = authenticate(
        state,
        headers,
        client_ip.as_deref(),
        "chat",
        IngressProtocol::OpenAiResponses,
    )
    .await?;
    let Some(api_key_id) = auth.api_key_id else {
        return Err(ApiFailure::custom(
            IngressProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "continuation_invalid",
            "Response continuations require an API key.",
        ));
    };
    state
        .inner
        .store
        .expire_continuation_jobs()
        .await
        .map_err(|err| {
            warn!("failed to expire continuation jobs: {err}");
            ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to update response continuation state.",
            )
        })?;
    let job = state
        .inner
        .store
        .get_continuation_job(id)
        .await
        .map_err(|err| {
            warn!("failed to load continuation job {id}: {err}");
            ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to load response continuation state.",
            )
        })?
        .filter(|job| job.api_key_id == api_key_id)
        .ok_or_else(|| {
            ApiFailure::custom(
                IngressProtocol::OpenAiResponses,
                404,
                "invalid_request_error",
                "continuation_not_found",
                "Response continuation not found for this API key.",
            )
        })?;
    Ok((api_key_id, job))
}

pub(crate) async fn enqueue_response_continuation(
    State(state): State<GatewayState>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    let client_ip = peer_ip(&parts.extensions);
    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        IngressProtocol::OpenAiResponses,
    )
    .await
    {
        Ok(auth) => auth,
        Err(failure) => return failure.into_response(),
    };
    let Some(api_key_id) = auth.api_key_id else {
        return continuation_failure("Response continuations require an API key.").into_response();
    };
    let Some(client_token) = extract_client_token(&parts.headers) else {
        return ApiFailure::from_class(
            IngressProtocol::OpenAiResponses,
            ErrorClass::Auth,
            "Missing API key. Provide 'Authorization: Bearer <key>' or 'x-api-key'.",
        )
        .into_response();
    };
    if let Err(err) = state.inner.store.expire_continuation_jobs().await {
        warn!("failed to expire continuation jobs: {err}");
        return ApiFailure::internal(
            IngressProtocol::OpenAiResponses,
            "Failed to update response continuation state.",
        )
        .into_response();
    }
    if let Ok(Some(existing)) = state
        .inner
        .store
        .get_continuation_job_for_key(&response_id, &api_key_id)
        .await
    {
        let status = if existing.status == ContinuationStatus::Pending
            || existing.status == ContinuationStatus::Running
        {
            202
        } else {
            200
        };
        return json_response(status, &continuation_view(&existing));
    }
    let previous = match state
        .inner
        .store
        .get_response_state(&response_id, &api_key_id)
        .await
    {
        Ok(Some(previous)) => previous,
        Ok(None) => {
            return ApiFailure::custom(
                IngressProtocol::OpenAiResponses,
                404,
                "invalid_request_error",
                "response_not_found",
                "Response not found for this API key.",
            )
            .into_response()
        }
        Err(err) => {
            warn!("failed to load response state {response_id}: {err}");
            return ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to load Responses response state.",
            )
            .into_response();
        }
    };
    if previous.status != "incomplete"
        || previous
            .output
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            != Some("tool_calls")
    {
        return continuation_failure(
            "Only Responses waiting for approved tool outputs can be continued asynchronously.",
        )
        .into_response();
    }
    if let Err(err) = state.inner.store.expire_tool_runs().await {
        warn!("failed to expire tool runs before continuation enqueue: {err}");
        return ApiFailure::internal(
            IngressProtocol::OpenAiResponses,
            "Failed to update tool approval state.",
        )
        .into_response();
    }
    match state
        .inner
        .store
        .list_tool_runs_for_key(&response_id, &api_key_id, ToolRunStatus::OutputSubmitted)
        .await
    {
        Ok(runs) if runs.is_empty() => {
            return continuation_failure("No approved tool output is available for this response.")
                .into_response()
        }
        Err(err) => {
            warn!("failed to load submitted tool outputs for {response_id}: {err}");
            return ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to load submitted tool output.",
            )
            .into_response();
        }
        Ok(_) => {}
    }

    let api_key_encrypted = match state.inner.vault.encrypt(&client_token) {
        Ok(value) => value,
        Err(err) => {
            warn!("failed to encrypt continuation API key: {err}");
            return ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to protect continuation credentials.",
            )
            .into_response();
        }
    };
    let created_at = now();
    let max_expiry = created_at + chrono::Duration::minutes(CONTINUATION_TTL_MINUTES);
    let job = ContinuationJob {
        id: new_id(),
        response_id: response_id.clone(),
        api_key_id: api_key_id.clone(),
        api_key_encrypted,
        status: ContinuationStatus::Pending,
        result_response_id: None,
        error_code: None,
        error_message: None,
        expires_at: if previous.expires_at < max_expiry {
            previous.expires_at
        } else {
            max_expiry
        },
        created_at,
        updated_at: created_at,
        started_at: None,
        completed_at: None,
    };
    match state.inner.store.insert_continuation_job(&job).await {
        Ok(true) => {
            record_continuation_audit(
                &state,
                format!("api_key:{api_key_id}"),
                "response.continuation.enqueue",
                &job,
            )
            .await;
            spawn_continuation_job(state, job.id.clone());
            json_response(202, &continuation_view(&job))
        }
        Ok(false) => match state
            .inner
            .store
            .get_continuation_job_for_key(&response_id, &api_key_id)
            .await
        {
            Ok(Some(existing)) => {
                let status = if existing.status == ContinuationStatus::Pending
                    || existing.status == ContinuationStatus::Running
                {
                    202
                } else {
                    200
                };
                json_response(status, &continuation_view(&existing))
            }
            Ok(None) => ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to create response continuation.",
            )
            .into_response(),
            Err(err) => {
                warn!("failed to load idempotent continuation job: {err}");
                ApiFailure::internal(
                    IngressProtocol::OpenAiResponses,
                    "Failed to load response continuation state.",
                )
                .into_response()
            }
        },
        Err(err) => {
            warn!("failed to create continuation job: {err}");
            ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to create response continuation.",
            )
            .into_response()
        }
    }
}

pub(crate) async fn get_response_continuation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    match load_client_continuation(&state, &parts.headers, &parts.extensions, &id).await {
        Ok((_, job)) => json_response(200, &continuation_view(&job)),
        Err(failure) => failure.into_response(),
    }
}

pub(crate) async fn cancel_response_continuation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    let (api_key_id, job) =
        match load_client_continuation(&state, &parts.headers, &parts.extensions, &id).await {
            Ok(value) => value,
            Err(failure) => return failure.into_response(),
        };
    if job.status == ContinuationStatus::Cancelled {
        return json_response(200, &continuation_view(&job));
    }
    if job.status != ContinuationStatus::Pending && job.status != ContinuationStatus::Running {
        return continuation_failure(format!(
            "Continuation '{}' cannot be cancelled from status '{}'.",
            id, job.status
        ))
        .into_response();
    }
    match state.inner.store.cancel_continuation_job(&id).await {
        Ok(true) => {
            let job = match state.inner.store.get_continuation_job(&id).await {
                Ok(Some(job)) => job,
                Ok(None) => {
                    return ApiFailure::internal(
                        IngressProtocol::OpenAiResponses,
                        "Failed to load cancelled response continuation.",
                    )
                    .into_response()
                }
                Err(err) => {
                    warn!("failed to load cancelled continuation {id}: {err}");
                    return ApiFailure::internal(
                        IngressProtocol::OpenAiResponses,
                        "Failed to load response continuation state.",
                    )
                    .into_response();
                }
            };
            record_continuation_audit(
                &state,
                format!("api_key:{api_key_id}"),
                "response.continuation.cancel",
                &job,
            )
            .await;
            json_response(200, &continuation_view(&job))
        }
        Ok(false) => continuation_failure(format!(
            "Continuation '{}' changed state before it could be cancelled.",
            id
        ))
        .into_response(),
        Err(err) => {
            warn!("failed to cancel continuation {id}: {err}");
            ApiFailure::internal(
                IngressProtocol::OpenAiResponses,
                "Failed to cancel response continuation.",
            )
            .into_response()
        }
    }
}

pub(crate) fn spawn_continuation_job(state: GatewayState, id: String) {
    tokio::spawn(async move {
        process_continuation_job(state, &id).await;
    });
}

pub(crate) async fn run_pending_continuations(state: GatewayState) {
    if let Err(err) = state.inner.store.expire_continuation_jobs().await {
        warn!("failed to expire response continuation jobs: {err}");
        return;
    }
    match state
        .inner
        .store
        .list_continuation_jobs(Some(ContinuationStatus::Pending), 50, 0)
        .await
    {
        Ok(jobs) => {
            for job in jobs {
                spawn_continuation_job(state.clone(), job.id);
            }
        }
        Err(err) => warn!("failed to load pending response continuations: {err}"),
    }
}

async fn process_continuation_job(state: GatewayState, id: &str) {
    let claimed = match state.inner.store.claim_continuation_job(id).await {
        Ok(claimed) => claimed,
        Err(err) => {
            warn!("failed to claim response continuation {id}: {err}");
            return;
        }
    };
    if !claimed {
        return;
    }
    let Some(job) = (match state.inner.store.get_continuation_job(id).await {
        Ok(job) => job,
        Err(err) => {
            warn!("failed to load claimed response continuation {id}: {err}");
            return;
        }
    }) else {
        return;
    };
    let actor = format!("api_key:{}", job.api_key_id);
    let token = match state.inner.vault.decrypt(&job.api_key_encrypted) {
        Ok(token) => token,
        Err(err) => {
            warn!("failed to decrypt response continuation {id} credentials: {err}");
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "credential_decryption_failed",
                    "Continuation credentials could not be decrypted.",
                )
                .await;
            if let Ok(Some(updated)) = state.inner.store.get_continuation_job(id).await {
                record_continuation_audit(&state, actor, "response.continuation.failed", &updated)
                    .await;
            }
            return;
        }
    };
    let previous = match state
        .inner
        .store
        .get_response_state(&job.response_id, &job.api_key_id)
        .await
    {
        Ok(Some(previous)) => previous,
        Ok(None) => {
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "response_not_found",
                    "The saved Responses response no longer exists.",
                )
                .await;
            if let Ok(Some(updated)) = state.inner.store.get_continuation_job(id).await {
                record_continuation_audit(&state, actor, "response.continuation.failed", &updated)
                    .await;
            }
            return;
        }
        Err(err) => {
            warn!(
                "failed to load response state {} for continuation {id}: {err}",
                job.response_id
            );
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "response_state_failed",
                    "The saved Responses state could not be loaded.",
                )
                .await;
            return;
        }
    };
    let request_body = json!({
        "model": previous.model,
        "previous_response_id": job.response_id,
        "input": [],
        "store": true,
        "stream": false,
    });
    let request_bytes = match serde_json::to_vec(&request_body) {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!("failed to encode response continuation {id}: {err}");
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "request_encode_failed",
                    "Continuation request encoding failed.",
                )
                .await;
            return;
        }
    };
    let request = match Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(request_bytes))
    {
        Ok(request) => request,
        Err(err) => {
            warn!("failed to build response continuation {id}: {err}");
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "request_build_failed",
                    "Continuation request construction failed.",
                )
                .await;
            return;
        }
    };
    let response = responses(State(state.clone()), request).await;
    let status = response.status();
    let body = match to_bytes(
        response.into_body(),
        state.inner.config.server.request_body_limit_bytes,
    )
    .await
    {
        Ok(body) => body,
        Err(err) => {
            warn!("failed to read response continuation {id} response: {err}");
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "response_read_failed",
                    "Continuation response could not be read.",
                )
                .await;
            return;
        }
    };
    if !status.is_success() {
        let (code, message) = continuation_error_summary(status, &body);
        let _ = state
            .inner
            .store
            .fail_continuation_job(id, &code, &message)
            .await;
        if let Ok(Some(updated)) = state.inner.store.get_continuation_job(id).await {
            record_continuation_audit(&state, actor, "response.continuation.failed", &updated)
                .await;
        }
        return;
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            warn!("response continuation {id} returned invalid JSON: {err}");
            let _ = state
                .inner
                .store
                .fail_continuation_job(
                    id,
                    "invalid_response",
                    "Continuation returned invalid JSON.",
                )
                .await;
            return;
        }
    };
    let Some(result_response_id) = value.get("id").and_then(Value::as_str) else {
        let _ = state
            .inner
            .store
            .fail_continuation_job(
                id,
                "invalid_response",
                "Continuation response did not include a response id.",
            )
            .await;
        return;
    };
    if state
        .inner
        .store
        .complete_continuation_job(id, result_response_id)
        .await
        .unwrap_or(false)
    {
        if let Ok(Some(updated)) = state.inner.store.get_continuation_job(id).await {
            record_continuation_audit(&state, actor, "response.continuation.completed", &updated)
                .await;
        }
    }
}

fn continuation_error_summary(status: StatusCode, body: &[u8]) -> (String, String) {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let error = value.get("error").unwrap_or(&value);
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("continuation_failed")
            .to_string();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Continuation request failed.")
            .chars()
            .take(512)
            .collect();
        return (code, message);
    }
    (
        "continuation_failed".to_string(),
        format!("Continuation request failed with HTTP {status}."),
    )
}

pub(crate) fn make_usage_record(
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

pub(crate) fn make_request_log(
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

fn parse_json_request(bytes: &[u8]) -> Result<Value, String> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|err| format!("Invalid JSON request body: {err}."))?;
    if json_exceeds_nesting_depth(&value, MAX_JSON_NESTING_DEPTH) {
        return Err(format!(
            "JSON request body exceeds the maximum nesting depth of {MAX_JSON_NESTING_DEPTH}."
        ));
    }
    Ok(value)
}

fn safe_upstream_failure_detail(class: ErrorClass, upstream_status: Option<i32>) -> String {
    upstream_status
        .map(|status| format!("upstream HTTP {status}"))
        .unwrap_or_else(|| class.as_str().to_string())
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

// ---------------------------------------------------------------------------
// /v1/models
// ---------------------------------------------------------------------------

pub(crate) async fn list_models(State(state): State<GatewayState>, request: Request) -> Response {
    let (parts, _body) = request.into_parts();
    let client_ip = peer_ip(&parts.extensions);
    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "models",
        IngressProtocol::OpenAiChat,
    )
    .await
    {
        Ok(auth) => auth,
        Err(failure) => return failure.into_response(),
    };

    let providers = match state.inner.store.list_providers().await {
        Ok(providers) => providers,
        Err(err) => {
            error!("failed to list providers: {err}");
            return ApiFailure::internal(IngressProtocol::OpenAiChat, "Failed to load providers.")
                .into_response();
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
            return ApiFailure::internal(IngressProtocol::OpenAiChat, "Failed to load models.")
                .into_response();
        }
    };
    let model_map: HashMap<String, Model> = models
        .iter()
        .map(|model| (model.id.clone(), model.clone()))
        .collect();

    let mut data = Vec::new();
    for model in &models {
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
        data.push(model_json(model, provider));
    }

    if let (Ok(virtual_models), Ok(targets)) = (
        state.inner.store.list_virtual_models().await,
        state.inner.store.list_all_route_targets().await,
    ) {
        let mut targets_by_virtual: HashMap<String, Vec<RouteTarget>> = HashMap::new();
        for target in targets.into_iter().filter(|target| target.enabled) {
            if let Some(model) = model_map.get(&target.model_id) {
                if let Some(provider) = provider_map.get(&model.provider_id) {
                    if model.enabled && provider.enabled {
                        targets_by_virtual
                            .entry(target.virtual_model_id.clone())
                            .or_default()
                            .push(target);
                    }
                }
            }
        }
        for virtual_model in virtual_models.into_iter().filter(|vm| vm.enabled) {
            let Some(vm_targets) = targets_by_virtual.get(&virtual_model.id) else {
                continue;
            };
            if vm_targets.is_empty() {
                continue;
            }
            let allowed = allowed_matches_name(auth.allowed_models.as_deref(), &virtual_model.id)
                || vm_targets.iter().any(|target| {
                    model_map
                        .get(&target.model_id)
                        .and_then(|model| provider_map.get(&model.provider_id))
                        .map(|provider| {
                            is_model_allowed(
                                auth.allowed_models.as_deref(),
                                &target.model_id,
                                &provider.name,
                            )
                        })
                        .unwrap_or(false)
                });
            if !allowed {
                continue;
            }
            let target_list: Vec<Value> = vm_targets
                .iter()
                .map(|target| {
                    json!({
                        "model": target.model_id,
                        "priority": target.priority,
                        "weight": target.weight,
                    })
                })
                .collect();
            let mut entry = json!({
                "id": virtual_model.id,
                "object": "model",
                "created": virtual_model.created_at.timestamp(),
                "owned_by": "openresponsor",
                "is_virtual": true,
                "strategy": virtual_model.strategy.as_str(),
                "targets": target_list,
            });
            if let Some(display_name) = &virtual_model.display_name {
                entry["display_name"] = json!(display_name);
            }
            if let Some(description) = &virtual_model.description {
                entry["description"] = json!(description);
            }
            data.push(entry);
        }
    }

    crate::json_response(200, &json!({ "object": "list", "data": data }))
}

fn model_json(model: &Model, provider: &Provider) -> Value {
    json!({
        "id": model.id,
        "object": "model",
        "created": model.created_at.timestamp(),
        "owned_by": provider.name,
        "context_window": model.context_window,
        "capabilities": model.capabilities,
        "source": model.source,
    })
}

// ---------------------------------------------------------------------------
// Chat proxy (OpenAI + Anthropic ingress)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpstreamProtocol {
    OpenAiChat,
    AnthropicMessages,
}

impl UpstreamProtocol {
    fn for_provider(provider: &Provider) -> Self {
        if provider.kind.is_anthropic() {
            Self::AnthropicMessages
        } else {
            Self::OpenAiChat
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Requirements {
    chat: bool,
    streaming: bool,
    tools: bool,
    vision: bool,
    embeddings: bool,
    images: bool,
    image_edit: bool,
    image_variation: bool,
    audio: bool,
}

struct Candidate {
    model: Model,
    provider: Provider,
    /// Circuit-breaker key: route target id for virtual models, model id for direct requests.
    route_id: String,
}

struct Resolution {
    candidates: Vec<Candidate>,
    #[allow(dead_code)]
    is_virtual: bool,
}

fn message_has_image(message: &Value) -> bool {
    match message.get("content") {
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("image_url") | Some("image") | Some("input_image")
            )
        }),
        _ => false,
    }
}

fn detect_requirements(body: &Value) -> Requirements {
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| !tools.is_empty())
        .unwrap_or(false);
    let vision = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| messages.iter().any(message_has_image))
        .unwrap_or(false);
    Requirements {
        chat: true,
        streaming,
        tools,
        vision,
        embeddings: false,
        images: false,
        image_edit: false,
        image_variation: false,
        audio: false,
    }
}

fn capability_violation(model: &Model, requirements: &Requirements) -> Option<&'static str> {
    if requirements.chat && !model.capabilities.chat {
        return Some("chat");
    }
    if requirements.streaming && !model.capabilities.streaming {
        return Some("streaming");
    }
    if requirements.tools && !model.capabilities.tools {
        return Some("tools");
    }
    if requirements.vision && !model.capabilities.vision {
        return Some("vision");
    }
    if requirements.embeddings && !model.capabilities.embeddings {
        return Some("embeddings");
    }
    if requirements.images && !model.capabilities.images {
        return Some("images");
    }
    if requirements.image_edit && !model.capabilities.image_edit {
        return Some("image edit");
    }
    if requirements.image_variation && !model.capabilities.image_variation {
        return Some("image variation");
    }
    if requirements.audio && !model.capabilities.audio {
        return Some("audio transcription");
    }
    None
}

fn route_constraint_violation(
    constraints: &RoutingConstraints,
    model: &Model,
    provider: &Provider,
) -> Option<String> {
    if let Some(minimum) = constraints.min_context_window {
        if model.context_window.unwrap_or(0) < minimum {
            return Some(format!(
                "context window is below the required {minimum} tokens"
            ));
        }
    }
    if let Some(allowed) = &constraints.provider_allow {
        if !allowed
            .iter()
            .any(|name| name == &provider.name || name == &provider.id)
        {
            return Some(format!(
                "provider '{}' is not in the allow list",
                provider.name
            ));
        }
    }
    if constraints
        .provider_deny
        .iter()
        .any(|name| name == &provider.name || name == &provider.id)
    {
        return Some(format!("provider '{}' is denied", provider.name));
    }
    None
}

#[derive(Debug, Clone, Default)]
struct RouteConditionContext {
    user: Option<String>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    top_p: Option<f64>,
}

fn route_condition_input_failure(
    protocol: IngressProtocol,
    message: impl AsRef<str>,
) -> ApiFailure {
    ApiFailure::custom(
        protocol,
        400,
        "invalid_request_error",
        "invalid_route_condition_input",
        message,
    )
}

fn parse_route_condition_context(
    protocol: IngressProtocol,
    raw: &Value,
    targets: &[(RouteTarget, Model, Provider)],
) -> Result<RouteConditionContext, ApiFailure> {
    let uses_user = targets
        .iter()
        .any(|(target, _, _)| target.conditions.uses_user());
    let uses_max_tokens = targets
        .iter()
        .any(|(target, _, _)| target.conditions.uses_max_tokens());
    let uses_temperature = targets
        .iter()
        .any(|(target, _, _)| target.conditions.uses_temperature());
    let uses_top_p = targets
        .iter()
        .any(|(target, _, _)| target.conditions.uses_top_p());

    let user = if uses_user {
        match raw.get("user") {
            None => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| {
                        route_condition_input_failure(
                            protocol,
                            "Request field 'user' must be a string.",
                        )
                    })?
                    .to_string(),
            ),
        }
    } else {
        None
    };
    if user.as_ref().is_some_and(|value| value.len() > 256) {
        return Err(route_condition_input_failure(
            protocol,
            "Request field 'user' must be at most 256 bytes.",
        ));
    }

    let max_tokens = if uses_max_tokens {
        let fields = ["max_tokens", "max_completion_tokens", "max_output_tokens"];
        let mut value = None;
        for field in fields {
            let Some(raw_value) = raw.get(field) else {
                continue;
            };
            let parsed = raw_value.as_u64().ok_or_else(|| {
                route_condition_input_failure(
                    protocol,
                    format!("Request field '{field}' must be a non-negative integer."),
                )
            })?;
            let parsed = u32::try_from(parsed).map_err(|_| {
                route_condition_input_failure(
                    protocol,
                    format!("Request field '{field}' is too large."),
                )
            })?;
            if parsed == 0 {
                return Err(route_condition_input_failure(
                    protocol,
                    format!("Request field '{field}' must be greater than 0."),
                ));
            }
            if let Some(previous) = value {
                if previous != parsed {
                    return Err(route_condition_input_failure(
                        protocol,
                        "Request contains conflicting output token fields.",
                    ));
                }
            } else {
                value = Some(parsed);
            }
        }
        value
    } else {
        None
    };

    let parse_number = |field: &str| -> Result<Option<f64>, ApiFailure> {
        match raw.get(field) {
            None => Ok(None),
            Some(value) => {
                let parsed = value.as_f64().ok_or_else(|| {
                    route_condition_input_failure(
                        protocol,
                        format!("Request field '{field}' must be a finite number."),
                    )
                })?;
                if !parsed.is_finite() {
                    return Err(route_condition_input_failure(
                        protocol,
                        format!("Request field '{field}' must be a finite number."),
                    ));
                }
                let (minimum, maximum) = if field == "temperature" {
                    (0.0, 2.0)
                } else {
                    (0.0, 1.0)
                };
                if parsed < minimum || parsed > maximum {
                    return Err(route_condition_input_failure(
                        protocol,
                        format!("Request field '{field}' must be between {minimum} and {maximum}."),
                    ));
                }
                Ok(Some(parsed))
            }
        }
    };

    Ok(RouteConditionContext {
        user,
        max_tokens,
        temperature: if uses_temperature {
            parse_number("temperature")?
        } else {
            None
        },
        top_p: if uses_top_p {
            parse_number("top_p")?
        } else {
            None
        },
    })
}

fn route_target_condition_violation(
    conditions: &RouteTargetConditions,
    context: &RouteConditionContext,
    model: &Model,
) -> Option<String> {
    if let Some(expected) = &conditions.user {
        if context.user.as_deref() != Some(expected.as_str()) {
            return Some("request user does not match the route target condition".to_string());
        }
    }
    if conditions.uses_max_tokens() {
        let Some(value) = context.max_tokens else {
            return Some("request max_tokens is missing".to_string());
        };
        if conditions
            .max_tokens_min
            .is_some_and(|minimum| value < minimum)
        {
            return Some("request max_tokens is below the route target minimum".to_string());
        }
        if conditions
            .max_tokens_max
            .is_some_and(|maximum| value > maximum)
        {
            return Some("request max_tokens exceeds the route target maximum".to_string());
        }
    }
    if conditions.uses_temperature() {
        let Some(value) = context.temperature else {
            return Some("request temperature is missing".to_string());
        };
        if conditions
            .temperature_min
            .is_some_and(|minimum| value < minimum)
        {
            return Some("request temperature is below the route target minimum".to_string());
        }
        if conditions
            .temperature_max
            .is_some_and(|maximum| value > maximum)
        {
            return Some("request temperature exceeds the route target maximum".to_string());
        }
    }
    if conditions.uses_top_p() {
        let Some(value) = context.top_p else {
            return Some("request top_p is missing".to_string());
        };
        if conditions.top_p_min.is_some_and(|minimum| value < minimum) {
            return Some("request top_p is below the route target minimum".to_string());
        }
        if conditions.top_p_max.is_some_and(|maximum| value > maximum) {
            return Some("request top_p exceeds the route target maximum".to_string());
        }
    }
    if let Some(minimum) = conditions.context_window_min {
        if model.context_window.unwrap_or(0) < minimum {
            return Some("model context window is below the route target minimum".to_string());
        }
    }
    if let Some(maximum) = conditions.context_window_max {
        if model.context_window.unwrap_or(u32::MAX) > maximum {
            return Some("model context window exceeds the route target maximum".to_string());
        }
    }
    None
}

fn parameter_policy_violation(policy: &ParameterPolicy, raw: &Value) -> Option<String> {
    if let Some(maximum) = policy.max_tokens {
        for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
            if let Some(value) = raw.get(field).and_then(Value::as_u64) {
                if value > u64::from(maximum) {
                    return Some(format!("{field} must be at most {maximum} tokens"));
                }
            }
        }
    }
    if let Some(value) = raw.get("temperature").and_then(Value::as_f64) {
        if policy
            .temperature_min
            .is_some_and(|minimum| value < minimum)
        {
            return Some(format!(
                "temperature must be at least {}",
                policy.temperature_min.unwrap_or_default()
            ));
        }
        if policy
            .temperature_max
            .is_some_and(|maximum| value > maximum)
        {
            return Some(format!(
                "temperature must be at most {}",
                policy.temperature_max.unwrap_or_default()
            ));
        }
    }
    if let Some(value) = raw.get("top_p").and_then(Value::as_f64) {
        if policy.top_p_min.is_some_and(|minimum| value < minimum) {
            return Some(format!(
                "top_p must be at least {}",
                policy.top_p_min.unwrap_or_default()
            ));
        }
        if policy.top_p_max.is_some_and(|maximum| value > maximum) {
            return Some(format!(
                "top_p must be at most {}",
                policy.top_p_max.unwrap_or_default()
            ));
        }
    }
    None
}

fn parameter_policy_failure(
    protocol: IngressProtocol,
    scope: &str,
    policy: &ParameterPolicy,
    raw: &Value,
) -> Option<ApiFailure> {
    parameter_policy_violation(policy, raw).map(|violation| {
        ApiFailure::custom(
            protocol,
            400,
            "invalid_request_error",
            "parameter_policy_violation",
            format!("{scope} parameter policy violation: {violation}."),
        )
    })
}

async fn resolve_candidates(
    state: &GatewayState,
    protocol: IngressProtocol,
    requested: &str,
    requirements: &Requirements,
    auth: &AuthContext,
    raw: &Value,
) -> Result<Resolution, ApiFailure> {
    if let Some(api_key) = &auth.api_key {
        if let Some(failure) =
            parameter_policy_failure(protocol, "API key", &api_key.parameter_policy, raw)
        {
            return Err(failure);
        }
    }
    if let Some(virtual_model) = state
        .inner
        .store
        .get_virtual_model(requested)
        .await
        .map_err(|err| {
            error!("failed to load virtual model {requested}: {err}");
            ApiFailure::internal(protocol, "Failed to load the requested model.")
        })?
    {
        if let Some(failure) = parameter_policy_failure(
            protocol,
            "Virtual model",
            &virtual_model.parameter_policy,
            raw,
        ) {
            return Err(failure);
        }
        if !virtual_model.enabled {
            return Err(ApiFailure::from_class(
                protocol,
                ErrorClass::NotFound,
                format!("The requested model '{requested}' is disabled."),
            ));
        }
        let targets = state
            .inner
            .store
            .list_route_targets(&virtual_model.id)
            .await
            .map_err(|err| {
                error!("failed to load route targets: {err}");
                ApiFailure::internal(protocol, "Failed to load route targets.")
            })?;
        let mut enabled_targets: Vec<(RouteTarget, Model, Provider)> = Vec::new();
        for target in targets.into_iter().filter(|target| target.enabled) {
            let Some(model) = state
                .inner
                .store
                .get_model(&target.model_id)
                .await
                .map_err(|err| {
                    error!("failed to load model {}: {err}", target.model_id);
                    ApiFailure::internal(protocol, "Failed to load a route target model.")
                })?
            else {
                continue;
            };
            if !model.enabled {
                continue;
            }
            let Some(provider) = state
                .inner
                .store
                .get_provider_by_id(&model.provider_id)
                .await
                .map_err(|err| {
                    error!("failed to load provider: {err}");
                    ApiFailure::internal(protocol, "Failed to load a route target provider.")
                })?
            else {
                continue;
            };
            if !provider.enabled {
                continue;
            }
            enabled_targets.push((target, model, provider));
        }
        if enabled_targets.is_empty() {
            return Err(ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "Virtual model has no enabled route targets.",
            ));
        }
        let requested_allowed = allowed_matches_name(auth.allowed_models.as_deref(), requested);
        let allowed: Vec<_> = enabled_targets
            .into_iter()
            .filter(|(_, model, provider)| {
                requested_allowed
                    || is_model_allowed(auth.allowed_models.as_deref(), &model.id, &provider.name)
            })
            .collect();
        if allowed.is_empty() {
            return Err(ApiFailure::custom(
                protocol,
                403,
                "permission_error",
                "model_not_allowed",
                format!("This API key is not allowed to use model '{requested}'."),
            ));
        }
        let capable: Vec<_> = allowed
            .into_iter()
            .filter(|(_, model, _)| capability_violation(model, requirements).is_none())
            .collect();
        if capable.is_empty() {
            return Err(ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "capability_not_supported",
                format!(
                    "No route target for virtual model '{requested}' supports the requested capabilities."
                ),
            ));
        }
        let constrained: Vec<_> = capable
            .into_iter()
            .filter(|(target, model, provider)| {
                route_constraint_violation(&virtual_model.constraints, model, provider).is_none()
                    && route_constraint_violation(&target.constraints, model, provider).is_none()
            })
            .collect();
        if constrained.is_empty() {
            return Err(ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "routing_constraints_no_match",
                format!("No route target for virtual model '{requested}' satisfies its routing constraints."),
            ));
        }
        let condition_context = parse_route_condition_context(protocol, raw, &constrained)?;
        let condition_matched: Vec<_> = constrained
            .into_iter()
            .filter(|(target, model, _)| {
                route_target_condition_violation(&target.conditions, &condition_context, model)
                    .is_none()
            })
            .collect();
        if condition_matched.is_empty() {
            return Err(ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "dynamic_route_conditions_no_match",
                format!(
                    "No route target for virtual model '{requested}' satisfies its dynamic routing conditions."
                ),
            ));
        }
        let mut by_target: HashMap<String, (Model, Provider)> = HashMap::new();
        let mut routing_candidates = Vec::new();
        for (target, model, provider) in condition_matched {
            routing_candidates.push(RouteCandidate {
                id: target.id.clone(),
                priority: target.priority,
                weight: target.weight,
            });
            by_target.insert(target.id, (model, provider));
        }
        let ordered = state.inner.routing.order_candidates(
            &virtual_model.id,
            virtual_model.strategy,
            routing_candidates,
            now(),
        );
        let candidates = ordered
            .into_iter()
            .filter_map(|routing_candidate| {
                by_target
                    .remove(&routing_candidate.id)
                    .map(|(model, provider)| Candidate {
                        model,
                        provider,
                        route_id: routing_candidate.id,
                    })
            })
            .collect();
        return Ok(Resolution {
            candidates,
            is_virtual: true,
        });
    }

    let Some(model) = state
        .inner
        .store
        .get_model(requested)
        .await
        .map_err(|err| {
            error!("failed to load model {requested}: {err}");
            ApiFailure::internal(protocol, "Failed to load the requested model.")
        })?
    else {
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::NotFound,
            format!("The requested model '{requested}' does not exist."),
        ));
    };
    if !model.enabled {
        return Err(ApiFailure::from_class(
            protocol,
            ErrorClass::NotFound,
            format!("The requested model '{requested}' is disabled."),
        ));
    }
    let provider = state
        .inner
        .store
        .get_provider_by_id(&model.provider_id)
        .await
        .map_err(|err| {
            error!("failed to load provider: {err}");
            ApiFailure::internal(protocol, "Failed to load the provider.")
        })?
        .ok_or_else(|| {
            ApiFailure::internal(protocol, "Provider for the requested model was not found.")
        })?;
    if !provider.enabled {
        return Err(ApiFailure::custom(
            protocol,
            503,
            "server_error",
            "provider_disabled",
            "The provider for the requested model is disabled.",
        ));
    }
    if !is_model_allowed(auth.allowed_models.as_deref(), &model.id, &provider.name) {
        return Err(ApiFailure::custom(
            protocol,
            403,
            "permission_error",
            "model_not_allowed",
            format!("This API key is not allowed to use model '{}'.", model.id),
        ));
    }
    if let Some(capability) = capability_violation(&model, requirements) {
        return Err(ApiFailure::custom(
            protocol,
            400,
            "invalid_request_error",
            "capability_not_supported",
            format!(
                "Model '{}' does not support {capability} requests.",
                model.id
            ),
        ));
    }
    let route_id = model.id.clone();
    Ok(Resolution {
        candidates: vec![Candidate {
            model,
            provider,
            route_id,
        }],
        is_virtual: false,
    })
}

fn prepare_upstream_request(
    ingress: IngressProtocol,
    upstream: UpstreamProtocol,
    raw: &Value,
    candidate: &Candidate,
    streaming: bool,
) -> Result<Value, String> {
    match (ingress, upstream) {
        (
            IngressProtocol::OpenAiEmbeddings
            | IngressProtocol::OpenAiImages
            | IngressProtocol::OpenAiImageEdits
            | IngressProtocol::OpenAiImageVariations
            | IngressProtocol::OpenAiAudioTranscriptions
            | IngressProtocol::OpenAiAudioSpeech,
            _,
        ) => Err("Specialized requests use their dedicated upstream path.".to_string()),
        (
            IngressProtocol::OpenAiChat | IngressProtocol::OpenAiResponses,
            UpstreamProtocol::OpenAiChat,
        ) => Ok(openai::prepare_chat_request(
            raw,
            &candidate.model.upstream_model_id,
            streaming,
            include_stream_usage(&candidate.provider) && streaming,
        )),
        (
            IngressProtocol::OpenAiChat | IngressProtocol::OpenAiResponses,
            UpstreamProtocol::AnthropicMessages,
        ) => {
            if raw.get("reasoning").is_some_and(|value| !value.is_null())
                || raw
                    .get("reasoning_summary")
                    .is_some_and(|value| !value.is_null())
            {
                return Err(
                    "Responses reasoning fields are not supported when routing to an Anthropic provider"
                        .to_string(),
                );
            }
            convert::openai_to_anthropic_request(raw, &candidate.model.upstream_model_id)
                .map_err(|err| err.to_string())
        }
        (IngressProtocol::AnthropicMessages, UpstreamProtocol::AnthropicMessages) => {
            let mut body = raw.clone();
            let Some(object) = body.as_object_mut() else {
                return Err("request body must be an object".to_string());
            };
            object.insert(
                "model".to_string(),
                Value::String(candidate.model.upstream_model_id.clone()),
            );
            if streaming {
                object.insert("stream".to_string(), Value::Bool(true));
            }
            if !object.contains_key("max_tokens") {
                object.insert("max_tokens".to_string(), json!(4096));
            }
            Ok(body)
        }
        (IngressProtocol::AnthropicMessages, UpstreamProtocol::OpenAiChat) => {
            let mut body =
                convert::anthropic_to_openai_request(raw, &candidate.model.upstream_model_id)
                    .map_err(|err| err.to_string())?;
            if streaming {
                if let Some(object) = body.as_object_mut() {
                    object.insert("stream".to_string(), json!(true));
                    if include_stream_usage(&candidate.provider) {
                        match object
                            .entry("stream_options".to_string())
                            .or_insert_with(|| json!({}))
                        {
                            Value::Object(options) => {
                                options.insert("include_usage".to_string(), json!(true));
                            }
                            other => *other = json!({"include_usage": true}),
                        }
                    }
                }
            }
            Ok(body)
        }
    }
}

fn estimate_input_tokens_for(upstream: UpstreamProtocol, prepared: &Value) -> i64 {
    match upstream {
        UpstreamProtocol::OpenAiChat => openai::estimate_input_tokens(prepared),
        UpstreamProtocol::AnthropicMessages => anthropic::estimate_input_tokens(prepared),
    }
}

fn class_error_code(class: ErrorClass) -> &'static str {
    match class {
        ErrorClass::Auth => "invalid_api_key",
        ErrorClass::RateLimit => "rate_limit_exceeded",
        ErrorClass::Quota => "budget_exceeded",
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

fn start_of_utc_day(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(
        timestamp.year(),
        timestamp.month(),
        timestamp.day(),
        0,
        0,
        0,
    )
    .single()
    .unwrap_or(timestamp)
}

fn start_of_utc_month(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(timestamp.year(), timestamp.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(timestamp)
}

/// Approximate token reservation used for tokens-per-minute limiting before the response is
/// known: estimated input tokens plus the user-requested output token cap (when provided).
fn estimate_reserved_tokens(body: &Value) -> u64 {
    let mut text = String::new();
    for key in ["messages", "system", "tools"] {
        if let Some(value) = body.get(key) {
            if let Ok(serialized) = serde_json::to_string(value) {
                text.push_str(&serialized);
            }
        }
    }
    let input = text.chars().count().div_ceil(4) as u64;
    let requested_output = body
        .get("max_tokens")
        .or_else(|| body.get("max_completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    input + requested_output
}

/// Acquire concurrency and RPM slots for an authenticated API key.
/// Returns the optional concurrency permit and `None` when a limit was exceeded (failure logged).
async fn enforce_key_limits(
    state: &GatewayState,
    protocol: IngressProtocol,
    auth: &AuthContext,
    ctx: &LogContext,
) -> Result<Option<OwnedSemaphorePermit>, ApiFailure> {
    let Some(api_key) = &auth.api_key else {
        return Ok(None);
    };
    let permit = if let Some(limit) = api_key.concurrency_limit {
        match state.inner.limiter.acquire_concurrency(&api_key.id, limit) {
            Some(permit) => Some(permit),
            None => {
                state.inner.metrics.record_rate_limited("concurrency");
                let failure = ApiFailure::custom(
                    protocol,
                    429,
                    "rate_limit_error",
                    "concurrency_limit_exceeded",
                    format!(
                        "Concurrency limit of {limit} request(s) is exceeded for this API key."
                    ),
                )
                .with_retry_after(1);
                record_failure(
                    state,
                    ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return Err(failure);
            }
        }
    } else {
        None
    };
    if let Some(limit) = api_key.rpm_limit {
        if let Err(retry_after) = state.inner.limiter.check_rpm(&api_key.id, limit) {
            state.inner.metrics.record_rate_limited("rpm");
            let retry_secs = retry_after.as_secs().max(1);
            let failure = ApiFailure::custom(
                protocol,
                429,
                "rate_limit_error",
                "rate_limit_exceeded",
                format!(
                    "Rate limit exceeded: at most {limit} requests per minute for this API key."
                ),
            )
            .with_retry_after(retry_secs);
            record_failure(
                state,
                ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return Err(failure);
        }
    }
    Ok(permit)
}

/// Enforce the optional daily/monthly cost budget of an API key.
async fn enforce_budget(
    state: &GatewayState,
    protocol: IngressProtocol,
    auth: &AuthContext,
    ctx: &LogContext,
) -> Result<(), ApiFailure> {
    let Some(api_key) = &auth.api_key else {
        return Ok(());
    };
    if api_key.budget.is_unlimited() {
        return Ok(());
    }
    let current = now();
    let checks: [(Option<i64>, DateTime<Utc>, &str); 2] = [
        (
            api_key.budget.daily_cost_micros,
            start_of_utc_day(current),
            "daily",
        ),
        (
            api_key.budget.monthly_cost_micros,
            start_of_utc_month(current),
            "monthly",
        ),
    ];
    for (limit, since, window) in checks {
        let Some(limit) = limit else {
            continue;
        };
        let used = match state
            .inner
            .store
            .sum_cost_micros_for_key_since(&api_key.id, since)
            .await
        {
            Ok(value) => value,
            Err(err) => {
                error!("failed to compute budget usage: {err}");
                return Err(ApiFailure::internal(
                    protocol,
                    "Failed to compute API key budget usage.",
                ));
            }
        };
        if used >= limit {
            state.inner.metrics.record_rate_limited("budget");
            let failure = ApiFailure::from_class(
                protocol,
                ErrorClass::Quota,
                format!("API key {window} cost budget exceeded ({used} of {limit} micros used)."),
            );
            record_failure(
                state,
                ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return Err(failure);
        }
    }
    Ok(())
}

pub(crate) async fn chat_completions(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    handle_proxy(state, IngressProtocol::OpenAiChat, request).await
}

pub(crate) async fn responses(State(state): State<GatewayState>, request: Request) -> Response {
    handle_proxy(state, IngressProtocol::OpenAiResponses, request).await
}

pub(crate) async fn get_response(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    response_state_request(state, id, request, false).await
}

pub(crate) async fn delete_response(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    response_state_request(state, id, request, true).await
}

async fn response_state_request(
    state: GatewayState,
    id: String,
    request: Request,
    delete: bool,
) -> Response {
    let protocol = IngressProtocol::OpenAiResponses;
    let (parts, _) = request.into_parts();
    let client_ip = peer_ip(&parts.extensions);
    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
        Ok(auth) => auth,
        Err(failure) => return failure.into_response(),
    };
    let Some(api_key_id) = auth.api_key_id.as_deref() else {
        return ApiFailure::custom(
            protocol,
            404,
            "invalid_request_error",
            "response_not_found",
            "Response not found for this API key.",
        )
        .into_response();
    };
    if delete {
        match state
            .inner
            .store
            .delete_response_state(&id, api_key_id)
            .await
        {
            Ok(true) => json_response(
                200,
                &json!({
                    "id": id,
                    "object": "response.deleted",
                    "deleted": true,
                }),
            ),
            Ok(false) => ApiFailure::custom(
                protocol,
                404,
                "invalid_request_error",
                "response_not_found",
                "Response not found for this API key.",
            )
            .into_response(),
            Err(err) => {
                error!("failed to delete response state {id}: {err}");
                ApiFailure::internal(protocol, "Failed to delete response state.").into_response()
            }
        }
    } else {
        match state.inner.store.get_response_state(&id, api_key_id).await {
            Ok(Some(state)) => json_response(200, &state.output),
            Ok(None) => ApiFailure::custom(
                protocol,
                404,
                "invalid_request_error",
                "response_not_found",
                "Response not found for this API key.",
            )
            .into_response(),
            Err(err) => {
                error!("failed to load response state {id}: {err}");
                ApiFailure::internal(protocol, "Failed to load response state.").into_response()
            }
        }
    }
}

pub(crate) async fn anthropic_messages(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    handle_proxy(state, IngressProtocol::AnthropicMessages, request).await
}

pub(crate) async fn embeddings(State(state): State<GatewayState>, request: Request) -> Response {
    handle_embeddings(state, request).await
}

pub(crate) async fn image_generations(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    handle_images(state, request).await
}

pub(crate) async fn image_edits(State(state): State<GatewayState>, request: Request) -> Response {
    handle_image_multipart(state, request, ImageMultipartOperation::Edit).await
}

pub(crate) async fn image_variations(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    handle_image_multipart(state, request, ImageMultipartOperation::Variation).await
}

#[derive(Debug, Clone, Copy)]
enum ImageMultipartOperation {
    Edit,
    Variation,
}

impl ImageMultipartOperation {
    fn protocol(self) -> IngressProtocol {
        match self {
            Self::Edit => IngressProtocol::OpenAiImageEdits,
            Self::Variation => IngressProtocol::OpenAiImageVariations,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Variation => "variation",
        }
    }

    fn field_error(self) -> &'static str {
        match self {
            Self::Edit => "Images edit",
            Self::Variation => "Images variation",
        }
    }
}

fn is_supported_image_upload(filename: &str, content_type: Option<&str>) -> bool {
    let content_type = content_type
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    if let Some(content_type) = content_type {
        return matches!(
            content_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/avif"
        );
    }
    let filename = filename.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".avif"]
        .iter()
        .any(|suffix| filename.ends_with(suffix))
}

fn image_multipart_upload_error(
    protocol: IngressProtocol,
    field: &str,
    filename: &str,
    content_type: Option<&str>,
) -> ApiFailure {
    let description = if content_type.is_some() {
        format!("The '{field}' upload '{filename}' must use a supported image content type.")
    } else {
        format!("The '{field}' upload '{filename}' must have a supported image filename.")
    };
    ApiFailure::custom(
        protocol,
        400,
        "invalid_request_error",
        "invalid_file",
        description,
    )
}

async fn image_multipart_failure(
    state: &GatewayState,
    ctx: &LogContext,
    failure: ApiFailure,
) -> Response {
    record_failure(
        state,
        ctx,
        failure.status,
        failure.class,
        &failure.error_code,
        None,
    )
    .await;
    failure.into_response()
}

async fn handle_image_multipart(
    state: GatewayState,
    request: Request,
    operation: ImageMultipartOperation,
) -> Response {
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
    let content_length = parts
        .headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let protocol = operation.protocol();
    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: content_length,
        started,
    };
    let _concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let mut multipart =
        match Multipart::from_request(Request::from_parts(parts, body), &state).await {
            Ok(multipart) => multipart,
            Err(err) => {
                return image_multipart_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_multipart",
                        format!("Invalid multipart form data: {err}."),
                    ),
                )
                .await;
            }
        };

    let mut fields = serde_json::Map::new();
    let mut image: Option<(String, Option<String>, bytes::Bytes)> = None;
    let mut mask: Option<(String, Option<String>, bytes::Bytes)> = None;
    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(err) => {
            return image_multipart_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_multipart",
                    format!("Invalid multipart form data: {err}."),
                ),
            )
            .await;
        }
    } {
        let Some(name) = field.name().map(ToString::to_string) else {
            return image_multipart_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_multipart",
                    "Multipart fields must have names.",
                ),
            )
            .await;
        };
        match name.as_str() {
            "image" | "mask" => {
                if name == "mask" && matches!(operation, ImageMultipartOperation::Variation) {
                    return image_multipart_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "unsupported_field",
                            "The Images variation API does not support a 'mask' field.",
                        ),
                    )
                    .await;
                }
                let destination = if name == "image" {
                    &mut image
                } else {
                    &mut mask
                };
                if destination.is_some() {
                    return image_multipart_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            format!("The multipart form contains duplicate '{name}' fields."),
                        ),
                    )
                    .await;
                }
                let filename = field
                    .file_name()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("{name}.png"));
                let content_type = field.content_type().map(ToString::to_string);
                if !is_supported_image_upload(&filename, content_type.as_deref()) {
                    return image_multipart_failure(
                        &state,
                        &ctx,
                        image_multipart_upload_error(
                            protocol,
                            &name,
                            &filename,
                            content_type.as_deref(),
                        ),
                    )
                    .await;
                }
                let bytes = match field.bytes().await {
                    Ok(bytes) if !bytes.is_empty() => bytes,
                    Ok(_) => {
                        return image_multipart_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_file",
                                format!("The uploaded '{name}' image must not be empty."),
                            ),
                        )
                        .await;
                    }
                    Err(err) => {
                        return image_multipart_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_file",
                                format!("Failed to read the uploaded '{name}' image: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                *destination = Some((filename, content_type, bytes));
            }
            "model" | "prompt" | "n" | "size" | "response_format" | "user" => {
                if fields.contains_key(&name) {
                    return image_multipart_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            format!("The multipart form contains duplicate '{name}' fields."),
                        ),
                    )
                    .await;
                }
                let value = match field.text().await {
                    Ok(value) => value,
                    Err(err) => {
                        return image_multipart_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_multipart",
                                format!("Invalid '{name}' field: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                fields.insert(name, Value::String(value));
            }
            other => {
                return image_multipart_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "unsupported_field",
                        format!(
                            "unsupported {} API field '{other}'",
                            operation.field_error()
                        ),
                    ),
                )
                .await;
            }
        }
    }

    let Some((image_filename, image_content_type, image_bytes)) = image else {
        return image_multipart_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "missing_file",
                "The multipart form must include a non-empty 'image' field.",
            ),
        )
        .await;
    };
    let (mask_filename, mask_content_type, mask_bytes) = match mask {
        Some((filename, content_type, bytes)) => (Some(filename), content_type, Some(bytes)),
        None => (None, None, None),
    };

    let request_fields = Value::Object(fields);
    let Some(requested_model) = request_fields
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        return image_multipart_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "missing_model",
                "The multipart form must include a string 'model' field.",
            ),
        )
        .await;
    };
    if requested_model.trim().is_empty() {
        return image_multipart_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_model",
                "The multipart form 'model' field must not be empty.",
            ),
        )
        .await;
    }
    ctx.requested_model = Some(requested_model.clone());

    let validated = match operation {
        ImageMultipartOperation::Edit => {
            images::prepare_image_edit_request(&request_fields, &requested_model)
        }
        ImageMultipartOperation::Variation => {
            images::prepare_image_variation_request(&request_fields, &requested_model)
        }
    };
    let validated = match validated {
        Ok(value) => value,
        Err(err) => {
            return image_multipart_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                ),
            )
            .await;
        }
    };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }
    let mask_len = mask_bytes.as_ref().map(|bytes| bytes.len()).unwrap_or(0);
    let reserved_tokens =
        images::estimate_image_multipart_tokens(&validated, image_bytes.len(), mask_len).max(0)
            as u64;
    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, reserved_tokens)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    return image_multipart_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            429,
                            "rate_limit_error",
                            "rate_limit_exceeded",
                            format!(
                                "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                            ),
                        )
                        .with_retry_after(retry_after.as_secs().max(1)),
                    )
                    .await;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = match operation {
        ImageMultipartOperation::Edit => Requirements {
            image_edit: true,
            ..Requirements::default()
        },
        ImageMultipartOperation::Variation => Requirements {
            image_variation: true,
            ..Requirements::default()
        },
    };
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &validated,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => return image_multipart_failure(&state, &ctx, failure).await,
    };
    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;
        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                return image_multipart_failure(
                    &state,
                    &ctx,
                    ApiFailure::internal(protocol, "Failed to load provider credentials."),
                )
                .await;
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                return image_multipart_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        503,
                        "server_error",
                        "no_available_credential",
                        "No enabled credential is configured for this provider.",
                    ),
                )
                .await;
            }
            ordered.into_iter().map(Some).collect()
        };
        let prepared = match operation {
            ImageMultipartOperation::Edit => {
                images::prepare_image_edit_request(&validated, &candidate.model.upstream_model_id)
            }
            ImageMultipartOperation::Variation => images::prepare_image_variation_request(
                &validated,
                &candidate.model.upstream_model_id,
            ),
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                return image_multipart_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        err.to_string(),
                    ),
                )
                .await;
            }
        };
        let input_estimate =
            images::estimate_image_multipart_tokens(&prepared, image_bytes.len(), mask_len);
        let response_format = prepared
            .get("response_format")
            .and_then(Value::as_str)
            .unwrap_or("url")
            .to_string();
        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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
            let outcome = match operation {
                ImageMultipartOperation::Edit => {
                    state
                        .inner
                        .provider
                        .image_edit(
                            &candidate.provider,
                            secret.as_deref(),
                            &prepared,
                            &image_filename,
                            image_content_type.as_deref(),
                            &image_bytes,
                            mask_filename.as_deref(),
                            mask_content_type.as_deref(),
                            mask_bytes.as_deref(),
                        )
                        .await
                }
                ImageMultipartOperation::Variation => {
                    state
                        .inner
                        .provider
                        .image_variation(
                            &candidate.provider,
                            secret.as_deref(),
                            &prepared,
                            &image_filename,
                            image_content_type.as_deref(),
                            &image_bytes,
                        )
                        .await
                }
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    let failure = match err {
                        ProviderError::InvalidConfig(message)
                        | ProviderError::Unsupported(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        ProviderError::InvalidResponse(message) => ApiFailure::custom(
                            protocol,
                            502,
                            "server_error",
                            "upstream_error",
                            message,
                        ),
                        _ => ApiFailure::internal(
                            protocol,
                            "Failed to build the upstream image multipart request.",
                        ),
                    };
                    return image_multipart_failure(&state, &ctx, failure).await;
                }
            };
            match outcome {
                ImageOutcome::Success {
                    status,
                    content_type,
                    body,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }
                    let usage = TokenUsage {
                        input_tokens: input_estimate,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                        reasoning_tokens: 0,
                        estimated: true,
                    };
                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        body.len() as i64,
                        None,
                        json!({
                            "operation": operation.name(),
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                            "response_format": response_format,
                            "image_bytes": image_bytes.len(),
                            "mask_bytes": mask_len,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist image multipart usage: {err}");
                    }
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(
                            content_type.as_deref().unwrap_or("application/json"),
                        )
                        .unwrap_or(HeaderValue::from_static("application/json")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ImageOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let message =
                        format!("upstream HTTP {status} during image {}", operation.name());
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }
                    state.inner.routing.record_success(&candidate.route_id);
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
                        body.len() as i64,
                        None,
                        json!({
                            "operation": operation.name(),
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist image multipart error: {err}");
                    }
                    let is_json = serde_json::from_slice::<Value>(&body).is_ok();
                    let mut response = Response::new(axum::body::Body::from(body));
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
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ImageOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
                        state
                            .inner
                            .health
                            .record_failure(&credential.id, class, None, now());
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(
                                &credential.id,
                                Some("upstream transport failure"),
                                false,
                            )
                            .await;
                    }
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                }
            }
        }
    }
    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        return image_multipart_failure(&state, &ctx, failure).await;
    };
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!(
                "Provider rejected all configured credentials during image {}.",
                operation.name()
            ),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!(
                "Upstream image {} request failed after {total_attempts} attempt(s).",
                operation.name()
            ),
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
    let mut response = failure.into_response();
    if let (Some(model_id), Some(provider_name)) = (&ctx.resolved_model, &ctx.provider_name) {
        apply_trace_headers(&mut response, model_id, provider_name);
    }
    response
}

pub(crate) async fn audio_transcriptions(
    State(state): State<GatewayState>,
    request: Request,
) -> Response {
    handle_audio_transcriptions(state, request).await
}

pub(crate) async fn audio_speech(State(state): State<GatewayState>, request: Request) -> Response {
    handle_audio_speech(state, request).await
}

async fn handle_proxy(
    state: GatewayState,
    protocol: IngressProtocol,
    request: Request,
) -> Response {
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

    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: 0,
        started,
    };

    let mut concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let failure = ApiFailure::from_class(
                protocol,
                ErrorClass::BadRequest,
                format!("Request body is invalid or exceeds the {limit} byte limit."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    ctx.bytes_in = bytes.len() as i64;

    let request_json: Value = match parse_json_request(&bytes) {
        Ok(value) => value,
        Err(message) => {
            let failure = ApiFailure::from_class(protocol, ErrorClass::BadRequest, message);
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let state_request = if protocol == IngressProtocol::OpenAiResponses {
        match openresponsor_protocol::responses::parse_response_state_request(&request_json) {
            Ok(value) => value,
            Err(err) => {
                let failure = ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        }
    } else {
        openresponsor_protocol::responses::ResponsesStateRequest::default()
    };

    if protocol == IngressProtocol::OpenAiResponses
        && (state_request.store
            || state_request.previous_response_id.is_some()
            || state_request.conversation.is_some())
        && auth.api_key_id.is_none()
    {
        let failure = ApiFailure::custom(
            protocol,
            400,
            "invalid_request_error",
            "invalid_request",
            "Responses state requires an API key; anonymous requests cannot persist or resume response state.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    let previous_state = if let Some(previous_response_id) = &state_request.previous_response_id {
        let Some(api_key_id) = auth.api_key_id.as_deref() else {
            let failure = ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_request",
                "Responses state requires an API key.",
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        };
        match state
            .inner
            .store
            .get_response_state(previous_response_id, api_key_id)
            .await
        {
            Ok(Some(previous)) => Some(previous),
            Ok(None) => {
                let failure = ApiFailure::custom(
                    protocol,
                    404,
                    "invalid_request_error",
                    "response_not_found",
                    "Response not found for this API key.",
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
            Err(err) => {
                error!("failed to load Responses state: {err}");
                let failure =
                    ApiFailure::internal(protocol, "Failed to load Responses response state.");
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        }
    } else {
        None
    };

    if let (Some(conversation), Some(previous)) = (&state_request.conversation, &previous_state) {
        if previous.conversation_id.as_deref() != Some(conversation.as_str()) {
            let failure = ApiFailure::custom(
                protocol,
                404,
                "invalid_request_error",
                "response_not_found",
                "Response not found for this API key and conversation.",
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    }
    if state_request.conversation.is_some() && !state_request.store && previous_state.is_none() {
        let failure = ApiFailure::custom(
            protocol,
            400,
            "invalid_request_error",
            "invalid_request",
            "'conversation' requires 'store' to be true when no previous response is supplied.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    let mut body_json = if protocol == IngressProtocol::OpenAiResponses {
        match openresponsor_protocol::responses::responses_to_chat_request(&request_json) {
            Ok(value) => value,
            Err(err) => {
                let failure = ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        }
    } else {
        request_json.clone()
    };

    if let Some(previous) = &previous_state {
        let Some(mut current_messages) =
            body_json.get("messages").and_then(Value::as_array).cloned()
        else {
            let failure =
                ApiFailure::internal(protocol, "Failed to normalize Responses message state.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        };
        if protocol == IngressProtocol::OpenAiResponses {
            if let Some(api_key_id) = auth.api_key_id.as_deref() {
                if current_messages.is_empty() {
                    if let Err(message) = append_submitted_tool_outputs(
                        &state.inner.store,
                        &previous.id,
                        api_key_id,
                        &mut current_messages,
                    )
                    .await
                    {
                        let failure = ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "tool_output_invalid",
                            message,
                        );
                        record_failure(
                            &state,
                            &ctx,
                            failure.status,
                            failure.class,
                            &failure.error_code,
                            None,
                        )
                        .await;
                        return failure.into_response();
                    }
                    if current_messages.is_empty()
                        && previous.output.get("status").and_then(Value::as_str)
                            == Some("incomplete")
                        && previous
                            .output
                            .pointer("/incomplete_details/reason")
                            .and_then(Value::as_str)
                            == Some("tool_calls")
                    {
                        let failure = ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "tool_output_required",
                            "No approved tool output is available for this response.",
                        );
                        record_failure(
                            &state,
                            &ctx,
                            failure.status,
                            failure.class,
                            &failure.error_code,
                            None,
                        )
                        .await;
                        return failure.into_response();
                    }
                } else if let Err(message) = consume_tool_output_messages(
                    &state.inner.store,
                    &previous.id,
                    api_key_id,
                    &current_messages,
                )
                .await
                {
                    let failure = ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "tool_output_invalid",
                        message,
                    );
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            }
        }
        let previous_messages =
            openresponsor_protocol::responses::sanitize_messages_for_response_state(
                &previous.messages,
            );
        let Some(mut merged_messages) = previous_messages.as_array().cloned() else {
            let failure =
                ApiFailure::internal(protocol, "Stored Responses message state is invalid.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        };
        merged_messages.extend(current_messages);
        body_json["messages"] = Value::Array(merged_messages);
    }

    let streaming = body_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    ctx.stream = streaming;

    let Some(requested_model) = body_json
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body must include a string 'model' field.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };
    if requested_model.trim().is_empty() {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body 'model' field must not be empty.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }
    ctx.requested_model = Some(requested_model.clone());

    if !body_json
        .get("messages")
        .map(Value::is_array)
        .unwrap_or(false)
    {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body must include a 'messages' array.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }

    let response_state_context = if protocol == IngressProtocol::OpenAiResponses
        && state_request.store
    {
        let Some(api_key_id) = auth.api_key_id.clone() else {
            let failure = ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_request",
                "Responses state requires an API key.",
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        };
        let Some(messages) = body_json.get("messages").cloned() else {
            let failure =
                ApiFailure::internal(protocol, "Failed to normalize Responses message state.");
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        };
        let messages =
            openresponsor_protocol::responses::sanitize_messages_for_response_state(&messages);
        Some(ResponseStateContext {
            api_key_id,
            model: requested_model.clone(),
            previous_response_id: state_request.previous_response_id.clone(),
            conversation_id: state_request.conversation.clone().or_else(|| {
                previous_state
                    .as_ref()
                    .and_then(|state| state.conversation_id.clone())
            }),
            messages,
            expires_at: now()
                + chrono::Duration::days(state.inner.config.logging.retention_days.max(1) as i64),
        })
    } else {
        None
    };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }

    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            let estimate = estimate_reserved_tokens(&body_json);
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, estimate)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    let failure = ApiFailure::custom(
                        protocol,
                        429,
                        "rate_limit_error",
                        "rate_limit_exceeded",
                        format!(
                            "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                        ),
                    )
                    .with_retry_after(retry_after.as_secs().max(1));
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = detect_requirements(&body_json);
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &request_json,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => {
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;

        let upstream_protocol = UpstreamProtocol::for_provider(&candidate.provider);

        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                let failure =
                    ApiFailure::internal(protocol, "Failed to load provider credentials.");
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                let failure = ApiFailure::custom(
                    protocol,
                    503,
                    "server_error",
                    "no_available_credential",
                    "No enabled credential is configured for this provider.",
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
            ordered.into_iter().map(Some).collect()
        };

        let prepared = match prepare_upstream_request(
            protocol,
            upstream_protocol,
            &body_json,
            &candidate,
            streaming,
        ) {
            Ok(prepared) => prepared,
            Err(message) => {
                let failure = ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    message,
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let input_estimate = estimate_input_tokens_for(upstream_protocol, &prepared);

        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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

            let outcome = match upstream_protocol {
                UpstreamProtocol::OpenAiChat => {
                    state
                        .inner
                        .provider
                        .chat(&candidate.provider, secret.as_deref(), &prepared, streaming)
                        .await
                }
                UpstreamProtocol::AnthropicMessages => {
                    state
                        .inner
                        .provider
                        .messages(&candidate.provider, secret.as_deref(), &prepared, streaming)
                        .await
                }
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    error!(request_id = %request_id, "failed to build upstream request: {err}");
                    let failure = match err {
                        ProviderError::InvalidConfig(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        _ => {
                            ApiFailure::internal(protocol, "Failed to build the upstream request.")
                        }
                    };
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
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
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }

                    let parsed_upstream: Option<Value> = serde_json::from_slice(&body).ok();
                    let usage = match (upstream_protocol, &parsed_upstream) {
                        (UpstreamProtocol::OpenAiChat, Some(value)) => {
                            openai::estimate_non_stream_usage(&prepared, value)
                        }
                        (UpstreamProtocol::AnthropicMessages, Some(value)) => {
                            anthropic::estimate_non_stream_usage(&prepared, value)
                        }
                        (UpstreamProtocol::OpenAiChat, None) => TokenUsage {
                            input_tokens: input_estimate,
                            output_tokens: 0,
                            cached_input_tokens: 0,
                            reasoning_tokens: 0,
                            estimated: true,
                        },
                        (UpstreamProtocol::AnthropicMessages, None) => TokenUsage {
                            input_tokens: input_estimate,
                            output_tokens: 0,
                            cached_input_tokens: 0,
                            reasoning_tokens: 0,
                            estimated: true,
                        },
                    };

                    let same_protocol = matches!(
                        (protocol, upstream_protocol),
                        (IngressProtocol::OpenAiChat, UpstreamProtocol::OpenAiChat)
                            | (
                                IngressProtocol::AnthropicMessages,
                                UpstreamProtocol::AnthropicMessages
                            )
                    );
                    let mut output_body = if same_protocol {
                        body.to_vec()
                    } else {
                        let Some(upstream_json) = &parsed_upstream else {
                            let failure = ApiFailure::from_class(
                                protocol,
                                ErrorClass::Upstream,
                                "Upstream returned an invalid JSON response.",
                            );
                            record_failure(
                                &state,
                                &ctx,
                                failure.status,
                                failure.class,
                                &failure.error_code,
                                Some(status as i32),
                            )
                            .await;
                            return failure.into_response();
                        };
                        let converted = match (protocol, upstream_protocol) {
                            (IngressProtocol::OpenAiChat, UpstreamProtocol::AnthropicMessages) => {
                                convert::anthropic_response_to_openai(
                                    upstream_json,
                                    &candidate.model.id,
                                )
                            }
                            (IngressProtocol::AnthropicMessages, UpstreamProtocol::OpenAiChat) => {
                                convert::openai_response_to_anthropic(
                                    upstream_json,
                                    &candidate.model.id,
                                )
                            }
                            (IngressProtocol::OpenAiResponses, UpstreamProtocol::OpenAiChat) => {
                                openresponsor_protocol::responses::chat_response_to_responses_with_request(
                                    upstream_json,
                                    &requested_model,
                                    &usage,
                                    Some(&request_json),
                                )
                            }
                            (
                                IngressProtocol::OpenAiResponses,
                                UpstreamProtocol::AnthropicMessages,
                            ) => {
                                let chat_response = convert::anthropic_response_to_openai(
                                    upstream_json,
                                    &candidate.model.id,
                                );
                                openresponsor_protocol::responses::chat_response_to_responses_with_request(
                                    &chat_response,
                                    &requested_model,
                                    &usage,
                                    Some(&request_json),
                                )
                            }
                            _ => unreachable!("unsupported protocol conversion"),
                        };
                        serde_json::to_vec(&converted).unwrap_or_else(|_| b"{}".to_vec())
                    };

                    if let Some(response_state_context) = &response_state_context {
                        let mut response_value = match serde_json::from_slice::<Value>(&output_body)
                        {
                            Ok(value) => value,
                            Err(err) => {
                                error!("failed to normalize Responses state output: {err}");
                                let failure = ApiFailure::internal(
                                    protocol,
                                    "Failed to normalize the Responses response state.",
                                );
                                record_failure(
                                    &state,
                                    &ctx,
                                    failure.status,
                                    failure.class,
                                    &failure.error_code,
                                    Some(status as i32),
                                )
                                .await;
                                return failure.into_response();
                            }
                        };
                        if let Err(message) = register_tool_runs(
                            &state.inner.store,
                            response_state_context,
                            &mut response_value,
                        )
                        .await
                        {
                            error!("failed to register Responses tool approval state: {message}");
                            let failure = ApiFailure::internal(
                                protocol,
                                "Failed to register the Responses tool approval state.",
                            );
                            record_failure(
                                &state,
                                &ctx,
                                failure.status,
                                failure.class,
                                &failure.error_code,
                                Some(status as i32),
                            )
                            .await;
                            return failure.into_response();
                        }
                        output_body = match serde_json::to_vec(&response_value) {
                            Ok(body) => body,
                            Err(err) => {
                                error!(
                                    "failed to serialize Responses response state output: {err}"
                                );
                                let failure = ApiFailure::internal(
                                    protocol,
                                    "Failed to serialize the Responses response.",
                                );
                                record_failure(
                                    &state,
                                    &ctx,
                                    failure.status,
                                    failure.class,
                                    &failure.error_code,
                                    Some(status as i32),
                                )
                                .await;
                                return failure.into_response();
                            }
                        };
                        let response_state =
                            match build_response_state(response_state_context, &response_value) {
                                Ok(state) => state,
                                Err(message) => {
                                    error!("failed to build Responses state: {message}");
                                    let failure = ApiFailure::internal(
                                        protocol,
                                        "Failed to build the Responses response state.",
                                    );
                                    record_failure(
                                        &state,
                                        &ctx,
                                        failure.status,
                                        failure.class,
                                        &failure.error_code,
                                        Some(status as i32),
                                    )
                                    .await;
                                    return failure.into_response();
                                }
                            };
                        if let Err(err) = state
                            .inner
                            .store
                            .insert_response_state(&response_state)
                            .await
                        {
                            error!("failed to persist Responses state: {err}");
                            let failure = ApiFailure::internal(
                                protocol,
                                "Failed to persist the Responses response state.",
                            );
                            record_failure(
                                &state,
                                &ctx,
                                failure.status,
                                failure.class,
                                &failure.error_code,
                                Some(status as i32),
                            )
                            .await;
                            return failure.into_response();
                        }
                    }

                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        output_body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist usage: {err}");
                    }

                    let mut response = Response::new(axum::body::Body::from(output_body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(
                            content_type.as_deref().unwrap_or("application/json"),
                        )
                        .unwrap_or(HeaderValue::from_static("application/json")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ChatOutcome::Stream {
                    status,
                    content_type,
                    stream,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }

                    let (translator, passthrough): (Box<dyn SseTranslator>, bool) =
                        match (protocol, upstream_protocol) {
                            (IngressProtocol::OpenAiChat, UpstreamProtocol::OpenAiChat) => (
                                Box::new(OpenAiPassthroughTracker::new(input_estimate)),
                                true,
                            ),
                            (
                                IngressProtocol::AnthropicMessages,
                                UpstreamProtocol::AnthropicMessages,
                            ) => (
                                Box::new(AnthropicPassthroughTracker::new(input_estimate)),
                                true,
                            ),
                            (IngressProtocol::OpenAiResponses, UpstreamProtocol::OpenAiChat) => (
                                Box::new(ResponsesStream::for_openai_with_request(
                                    input_estimate,
                                    &candidate.model.id,
                                    Some(&request_json),
                                )),
                                false,
                            ),
                            (
                                IngressProtocol::OpenAiResponses,
                                UpstreamProtocol::AnthropicMessages,
                            ) => (
                                Box::new(ResponsesStream::for_anthropic_with_request(
                                    input_estimate,
                                    &candidate.model.id,
                                    Some(&request_json),
                                )),
                                false,
                            ),
                            (IngressProtocol::OpenAiChat, UpstreamProtocol::AnthropicMessages) => (
                                Box::new(AnthropicToOpenAiStream::new(
                                    input_estimate,
                                    &candidate.model.id,
                                )),
                                false,
                            ),
                            (IngressProtocol::AnthropicMessages, UpstreamProtocol::OpenAiChat) => (
                                Box::new(OpenAiToAnthropicStream::new(
                                    input_estimate,
                                    &candidate.model.id,
                                )),
                                false,
                            ),
                            (IngressProtocol::OpenAiEmbeddings, _) => {
                                unreachable!("embeddings requests do not stream")
                            }
                            (IngressProtocol::OpenAiImages, _) => {
                                unreachable!("image generation requests do not stream")
                            }
                            (IngressProtocol::OpenAiImageEdits, _) => {
                                unreachable!("image edit requests do not stream")
                            }
                            (IngressProtocol::OpenAiImageVariations, _) => {
                                unreachable!("image variation requests do not stream")
                            }
                            (IngressProtocol::OpenAiAudioTranscriptions, _) => {
                                unreachable!("audio transcription requests do not stream")
                            }
                            (IngressProtocol::OpenAiAudioSpeech, _) => {
                                unreachable!("audio speech requests do not stream")
                            }
                        };
                    return stream_response(
                        state.clone(),
                        ctx.clone(),
                        StreamResponseParams {
                            pricing: candidate.model.pricing.clone(),
                            upstream_status: status,
                            content_type,
                            upstream: stream,
                            translator,
                            passthrough,
                            concurrency_permit: concurrency_permit.take(),
                            tpm_reservation: tpm_reservation.take(),
                            response_state_context: response_state_context.clone(),
                        },
                    );
                }
                ChatOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let body_text: String =
                        String::from_utf8_lossy(&body).chars().take(300).collect();
                    let message = format!("upstream HTTP {status}: {}", body_text.trim());
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }

                    // Non-retryable client errors.
                    state.inner.routing.record_success(&candidate.route_id);
                    let pass_through_error = matches!(
                        (protocol, upstream_protocol),
                        (
                            IngressProtocol::OpenAiChat | IngressProtocol::OpenAiResponses,
                            UpstreamProtocol::OpenAiChat
                        ) | (
                            IngressProtocol::AnthropicMessages,
                            UpstreamProtocol::AnthropicMessages
                        )
                    );
                    if pass_through_error {
                        // Same protocol: pass the upstream error through unchanged.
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
                            body.len() as i64,
                            None,
                            json!({
                                "attempts": total_attempts,
                                "candidates": total_candidates,
                            }),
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
                        let mut response = Response::new(axum::body::Body::from(body));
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
                        apply_trace_headers(
                            &mut response,
                            &candidate.model.id,
                            &candidate.provider.name,
                        );
                        return response;
                    }

                    let failure = ApiFailure::from_class(
                        protocol,
                        class,
                        format!("Upstream request failed: {}", body_text.trim()),
                    );
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        class,
                        &failure.error_code,
                        Some(status as i32),
                    )
                    .await;
                    let mut response = failure.into_response();
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ChatOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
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
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                    continue;
                }
            }
        }
    }

    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };

    let detail = safe_upstream_failure_detail(class, upstream_status);
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials ({detail})."),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!("Upstream request failed after {total_attempts} attempt(s) ({detail})."),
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
    let mut response = failure.into_response();
    if let Some(model_id) = &ctx.resolved_model {
        if let Some(provider_name) = &ctx.provider_name {
            apply_trace_headers(&mut response, model_id, provider_name);
        }
    }
    response
}

async fn handle_embeddings(state: GatewayState, request: Request) -> Response {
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
    let protocol = IngressProtocol::OpenAiEmbeddings;

    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: 0,
        started,
    };
    let _concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let failure = ApiFailure::from_class(
                protocol,
                ErrorClass::BadRequest,
                format!("Request body is invalid or exceeds the {limit} byte limit."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    ctx.bytes_in = bytes.len() as i64;

    let request_json: Value = match parse_json_request(&bytes) {
        Ok(value) => value,
        Err(message) => {
            let failure = ApiFailure::from_class(protocol, ErrorClass::BadRequest, message);
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    let Some(requested_model) = request_json
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body must include a string 'model' field.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };
    if requested_model.trim().is_empty() {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body 'model' field must not be empty.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }
    ctx.requested_model = Some(requested_model.clone());

    let validated = match embeddings::prepare_embeddings_request(&request_json, &requested_model) {
        Ok(value) => value,
        Err(err) => {
            let failure = ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_request",
                err.to_string(),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }

    let reserved_tokens = embeddings::estimate_embedding_tokens(&validated).max(0) as u64;
    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, reserved_tokens)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    let failure = ApiFailure::custom(
                        protocol,
                        429,
                        "rate_limit_error",
                        "rate_limit_exceeded",
                        format!(
                            "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                        ),
                    )
                    .with_retry_after(retry_after.as_secs().max(1));
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = Requirements {
        embeddings: true,
        ..Requirements::default()
    };
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &request_json,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => {
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;

        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                let failure =
                    ApiFailure::internal(protocol, "Failed to load provider credentials.");
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                let failure = ApiFailure::custom(
                    protocol,
                    503,
                    "server_error",
                    "no_available_credential",
                    "No enabled credential is configured for this provider.",
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
            ordered.into_iter().map(Some).collect()
        };

        let prepared = match embeddings::prepare_embeddings_request(
            &validated,
            &candidate.model.upstream_model_id,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                let failure = ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let input_estimate = embeddings::estimate_embedding_tokens(&prepared);

        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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
                .embeddings(&candidate.provider, secret.as_deref(), &prepared)
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    error!(request_id = %request_id, "failed to build upstream embeddings request: {err}");
                    let failure = match err {
                        ProviderError::InvalidConfig(message)
                        | ProviderError::Unsupported(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        ProviderError::InvalidResponse(message) => ApiFailure::custom(
                            protocol,
                            502,
                            "server_error",
                            "upstream_error",
                            message,
                        ),
                        _ => ApiFailure::internal(
                            protocol,
                            "Failed to build the upstream embeddings request.",
                        ),
                    };
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            };

            match outcome {
                EmbeddingOutcome::Success {
                    status,
                    content_type,
                    body,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }
                    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
                    let usage = parsed
                        .as_ref()
                        .map(|value| {
                            embeddings::embedding_usage_from_response(value, input_estimate)
                        })
                        .unwrap_or(TokenUsage {
                            input_tokens: input_estimate,
                            output_tokens: 0,
                            cached_input_tokens: 0,
                            reasoning_tokens: 0,
                            estimated: true,
                        });
                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist embeddings usage: {err}");
                    }
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(
                            content_type.as_deref().unwrap_or("application/json"),
                        )
                        .unwrap_or(HeaderValue::from_static("application/json")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                EmbeddingOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let body_text: String =
                        String::from_utf8_lossy(&body).chars().take(300).collect();
                    let message = format!("upstream HTTP {status}: {}", body_text.trim());
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }

                    state.inner.routing.record_success(&candidate.route_id);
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist embeddings error: {err}");
                    }
                    let is_json = serde_json::from_slice::<Value>(&body).is_ok();
                    let mut response = Response::new(axum::body::Body::from(body));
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
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                EmbeddingOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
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
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                    continue;
                }
            }
        }
    }

    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };

    let detail = safe_upstream_failure_detail(class, upstream_status);
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials ({detail})."),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!("Upstream request failed after {total_attempts} attempt(s) ({detail})."),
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
    let mut response = failure.into_response();
    if let Some(model_id) = &ctx.resolved_model {
        if let Some(provider_name) = &ctx.provider_name {
            apply_trace_headers(&mut response, model_id, provider_name);
        }
    }
    response
}

async fn handle_images(state: GatewayState, request: Request) -> Response {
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
    let protocol = IngressProtocol::OpenAiImages;

    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: 0,
        started,
    };
    let _concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let failure = ApiFailure::from_class(
                protocol,
                ErrorClass::BadRequest,
                format!("Request body is invalid or exceeds the {limit} byte limit."),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    ctx.bytes_in = bytes.len() as i64;

    let request_json: Value = match parse_json_request(&bytes) {
        Ok(value) => value,
        Err(message) => {
            let failure = ApiFailure::from_class(protocol, ErrorClass::BadRequest, message);
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };
    let Some(requested_model) = request_json
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body must include a string 'model' field.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };
    if requested_model.trim().is_empty() {
        let failure = ApiFailure::from_class(
            protocol,
            ErrorClass::BadRequest,
            "Request body 'model' field must not be empty.",
        );
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    }
    ctx.requested_model = Some(requested_model.clone());

    let validated = match images::prepare_image_generation_request(&request_json, &requested_model)
    {
        Ok(value) => value,
        Err(err) => {
            let failure = ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_request",
                err.to_string(),
            );
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }

    let reserved_tokens = images::estimate_image_prompt_tokens(&validated).max(0) as u64;
    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, reserved_tokens)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    let failure = ApiFailure::custom(
                        protocol,
                        429,
                        "rate_limit_error",
                        "rate_limit_exceeded",
                        format!(
                            "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                        ),
                    )
                    .with_retry_after(retry_after.as_secs().max(1));
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = Requirements {
        images: true,
        ..Requirements::default()
    };
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &validated,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => {
            record_failure(
                &state,
                &ctx,
                failure.status,
                failure.class,
                &failure.error_code,
                None,
            )
            .await;
            return failure.into_response();
        }
    };

    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;

        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                let failure =
                    ApiFailure::internal(protocol, "Failed to load provider credentials.");
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                let failure = ApiFailure::custom(
                    protocol,
                    503,
                    "server_error",
                    "no_available_credential",
                    "No enabled credential is configured for this provider.",
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
            ordered.into_iter().map(Some).collect()
        };

        let prepared = match images::prepare_image_generation_request(
            &validated,
            &candidate.model.upstream_model_id,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                let failure = ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                );
                record_failure(
                    &state,
                    &ctx,
                    failure.status,
                    failure.class,
                    &failure.error_code,
                    None,
                )
                .await;
                return failure.into_response();
            }
        };
        let prompt_estimate = images::estimate_image_prompt_tokens(&prepared);

        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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
                .image_generation(&candidate.provider, secret.as_deref(), &prepared)
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    error!(request_id = %request_id, "failed to build upstream image request: {err}");
                    let failure = match err {
                        ProviderError::InvalidConfig(message)
                        | ProviderError::Unsupported(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        ProviderError::InvalidResponse(message) => ApiFailure::custom(
                            protocol,
                            502,
                            "server_error",
                            "upstream_error",
                            message,
                        ),
                        _ => ApiFailure::internal(
                            protocol,
                            "Failed to build the upstream image request.",
                        ),
                    };
                    record_failure(
                        &state,
                        &ctx,
                        failure.status,
                        failure.class,
                        &failure.error_code,
                        None,
                    )
                    .await;
                    return failure.into_response();
                }
            };

            match outcome {
                ImageOutcome::Success {
                    status,
                    content_type,
                    body,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }
                    let usage = TokenUsage {
                        input_tokens: prompt_estimate,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                        reasoning_tokens: 0,
                        estimated: true,
                    };
                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist image usage: {err}");
                    }
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(
                            content_type.as_deref().unwrap_or("application/json"),
                        )
                        .unwrap_or(HeaderValue::from_static("application/json")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ImageOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let body_text: String =
                        String::from_utf8_lossy(&body).chars().take(300).collect();
                    let message = format!("upstream HTTP {status}: {}", body_text.trim());
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }

                    state.inner.routing.record_success(&candidate.route_id);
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist image error: {err}");
                    }
                    let is_json = serde_json::from_slice::<Value>(&body).is_ok();
                    let mut response = Response::new(axum::body::Body::from(body));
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
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                ImageOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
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
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                    continue;
                }
            }
        }
    }

    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        record_failure(
            &state,
            &ctx,
            failure.status,
            failure.class,
            &failure.error_code,
            None,
        )
        .await;
        return failure.into_response();
    };

    let detail = safe_upstream_failure_detail(class, upstream_status);
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials ({detail})."),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!("Upstream request failed after {total_attempts} attempt(s) ({detail})."),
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
    let mut response = failure.into_response();
    if let Some(model_id) = &ctx.resolved_model {
        if let Some(provider_name) = &ctx.provider_name {
            apply_trace_headers(&mut response, model_id, provider_name);
        }
    }
    response
}

async fn audio_failure(state: &GatewayState, ctx: &LogContext, failure: ApiFailure) -> Response {
    record_failure(
        state,
        ctx,
        failure.status,
        failure.class,
        &failure.error_code,
        None,
    )
    .await;
    failure.into_response()
}

fn summarize_speech_error(body: &[u8]) -> String {
    match std::str::from_utf8(body) {
        Ok(text) => text.trim().chars().take(300).collect(),
        Err(_) => format!("binary upstream error body ({} bytes)", body.len()),
    }
}

async fn handle_audio_transcriptions(state: GatewayState, request: Request) -> Response {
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
    let content_length = parts
        .headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let protocol = IngressProtocol::OpenAiAudioTranscriptions;

    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: content_length,
        started,
    };
    let _concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let mut multipart =
        match Multipart::from_request(Request::from_parts(parts, body), &state).await {
            Ok(multipart) => multipart,
            Err(err) => {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_multipart",
                        format!("Invalid multipart form data: {err}."),
                    ),
                )
                .await;
            }
        };

    let mut fields = serde_json::Map::new();
    let mut repeated_granularities = Vec::new();
    let mut file: Option<(String, Option<String>, bytes::Bytes)> = None;
    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(err) => {
            return audio_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_multipart",
                    format!("Invalid multipart form data: {err}."),
                ),
            )
            .await;
        }
    } {
        let Some(name) = field.name().map(ToString::to_string) else {
            return audio_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_multipart",
                    "Multipart fields must have names.",
                ),
            )
            .await;
        };
        match name.as_str() {
            "file" => {
                if file.is_some() {
                    return audio_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            "The multipart form must contain only one 'file' field.",
                        ),
                    )
                    .await;
                }
                let filename = field
                    .file_name()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "audio.bin".to_string());
                let content_type = field.content_type().map(ToString::to_string);
                let bytes = match field.bytes().await {
                    Ok(bytes) if !bytes.is_empty() => bytes,
                    Ok(_) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_file",
                                "The uploaded audio file must not be empty.",
                            ),
                        )
                        .await;
                    }
                    Err(err) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_file",
                                format!("Failed to read the uploaded audio file: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                file = Some((filename, content_type, bytes));
            }
            "timestamp_granularities[]" => {
                if fields.contains_key("timestamp_granularities") {
                    return audio_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            "Use either 'timestamp_granularities' or 'timestamp_granularities[]', not both.",
                        ),
                    )
                    .await;
                }
                let value = match field.text().await {
                    Ok(value) if !value.trim().is_empty() => value,
                    Ok(_) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_multipart",
                                "Timestamp granularity fields must not be empty.",
                            ),
                        )
                        .await;
                    }
                    Err(err) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_multipart",
                                format!("Invalid timestamp granularity field: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                repeated_granularities.push(Value::String(value));
            }
            "timestamp_granularities" => {
                if fields.contains_key("timestamp_granularities")
                    || !repeated_granularities.is_empty()
                {
                    return audio_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            "The multipart form contains duplicate 'timestamp_granularities' fields.",
                        ),
                    )
                    .await;
                }
                let value = match field.text().await {
                    Ok(value) => value,
                    Err(err) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_multipart",
                                format!("Invalid timestamp granularity field: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                let value = serde_json::from_str::<Value>(&value)
                    .unwrap_or_else(|_| Value::Array(vec![Value::String(value)]));
                fields.insert("timestamp_granularities".to_string(), value);
            }
            "model" | "language" | "prompt" | "response_format" | "temperature" => {
                if fields.contains_key(&name) {
                    return audio_failure(
                        &state,
                        &ctx,
                        ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_multipart",
                            format!("The multipart form contains duplicate '{name}' fields."),
                        ),
                    )
                    .await;
                }
                let value = match field.text().await {
                    Ok(value) => value,
                    Err(err) => {
                        return audio_failure(
                            &state,
                            &ctx,
                            ApiFailure::custom(
                                protocol,
                                400,
                                "invalid_request_error",
                                "invalid_multipart",
                                format!("Invalid '{name}' field: {err}."),
                            ),
                        )
                        .await;
                    }
                };
                fields.insert(name, Value::String(value));
            }
            other => {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "unsupported_field",
                        format!("unsupported Audio Transcriptions API field '{other}'"),
                    ),
                )
                .await;
            }
        }
    }
    if !repeated_granularities.is_empty() {
        fields.insert(
            "timestamp_granularities".to_string(),
            Value::Array(repeated_granularities),
        );
    }
    let Some((filename, file_content_type, file_bytes)) = file else {
        return audio_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "missing_file",
                "The multipart form must include a non-empty 'file' field.",
            ),
        )
        .await;
    };

    let request_fields = Value::Object(fields);
    let Some(requested_model) = request_fields
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        return audio_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "missing_model",
                "The multipart form must include a string 'model' field.",
            ),
        )
        .await;
    };
    if requested_model.trim().is_empty() {
        return audio_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_model",
                "The multipart form 'model' field must not be empty.",
            ),
        )
        .await;
    }
    ctx.requested_model = Some(requested_model.clone());

    let validated =
        match audio::prepare_audio_transcription_request(&request_fields, &requested_model) {
            Ok(value) => value,
            Err(err) => {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        err.to_string(),
                    ),
                )
                .await;
            }
        };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }

    let reserved_tokens =
        audio::estimate_audio_transcription_tokens(&validated, file_bytes.len()).max(0) as u64;
    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, reserved_tokens)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    let failure = ApiFailure::custom(
                        protocol,
                        429,
                        "rate_limit_error",
                        "rate_limit_exceeded",
                        format!(
                            "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                        ),
                    )
                    .with_retry_after(retry_after.as_secs().max(1));
                    return audio_failure(&state, &ctx, failure).await;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = Requirements {
        audio: true,
        ..Requirements::default()
    };
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &validated,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => return audio_failure(&state, &ctx, failure).await,
    };

    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;

        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::internal(protocol, "Failed to load provider credentials."),
                )
                .await;
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        503,
                        "server_error",
                        "no_available_credential",
                        "No enabled credential is configured for this provider.",
                    ),
                )
                .await;
            }
            ordered.into_iter().map(Some).collect()
        };

        let prepared = match audio::prepare_audio_transcription_request(
            &validated,
            &candidate.model.upstream_model_id,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        err.to_string(),
                    ),
                )
                .await;
            }
        };
        let input_estimate =
            audio::estimate_audio_transcription_tokens(&prepared, file_bytes.len());
        let response_format = prepared
            .get("response_format")
            .and_then(Value::as_str)
            .unwrap_or("json")
            .to_string();

        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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
                .audio_transcription(
                    &candidate.provider,
                    secret.as_deref(),
                    &prepared,
                    &filename,
                    file_content_type.as_deref(),
                    &file_bytes,
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    error!(request_id = %request_id, "failed to build upstream audio request: {err}");
                    let failure = match err {
                        ProviderError::InvalidConfig(message)
                        | ProviderError::Unsupported(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        ProviderError::InvalidResponse(message) => ApiFailure::custom(
                            protocol,
                            502,
                            "server_error",
                            "upstream_error",
                            message,
                        ),
                        _ => ApiFailure::internal(
                            protocol,
                            "Failed to build the upstream audio transcription request.",
                        ),
                    };
                    return audio_failure(&state, &ctx, failure).await;
                }
            };

            match outcome {
                AudioOutcome::Success {
                    status,
                    content_type,
                    body,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }
                    let usage = TokenUsage {
                        input_tokens: input_estimate,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                        reasoning_tokens: 0,
                        estimated: true,
                    };
                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                            "response_format": response_format,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist audio usage: {err}");
                    }
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(
                            content_type.as_deref().unwrap_or("application/json"),
                        )
                        .unwrap_or(HeaderValue::from_static("application/json")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                AudioOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let body_text: String =
                        String::from_utf8_lossy(&body).chars().take(300).collect();
                    let message = format!("upstream HTTP {status}: {}", body_text.trim());
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }

                    state.inner.routing.record_success(&candidate.route_id);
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist audio error: {err}");
                    }
                    let is_json = serde_json::from_slice::<Value>(&body).is_ok();
                    let mut response = Response::new(axum::body::Body::from(body));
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
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                AudioOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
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
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                    continue;
                }
            }
        }
    }

    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        return audio_failure(&state, &ctx, failure).await;
    };

    let detail = safe_upstream_failure_detail(class, upstream_status);
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials ({detail})."),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!("Upstream request failed after {total_attempts} attempt(s) ({detail})."),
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
    let mut response = failure.into_response();
    if let Some(model_id) = &ctx.resolved_model {
        if let Some(provider_name) = &ctx.provider_name {
            apply_trace_headers(&mut response, model_id, provider_name);
        }
    }
    response
}

async fn handle_audio_speech(state: GatewayState, request: Request) -> Response {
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
    let protocol = IngressProtocol::OpenAiAudioSpeech;

    let auth = match authenticate(
        &state,
        &parts.headers,
        client_ip.as_deref(),
        "chat",
        protocol,
    )
    .await
    {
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
        endpoint: protocol.endpoint(),
        stream: false,
        client_ip,
        user_agent,
        bytes_in: 0,
        started,
    };
    let _concurrency_permit = match enforce_key_limits(&state, protocol, &auth, &ctx).await {
        Ok(permit) => permit,
        Err(failure) => return failure.into_response(),
    };

    let limit = state.inner.config.server.request_body_limit_bytes;
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return audio_failure(
                &state,
                &ctx,
                ApiFailure::from_class(
                    protocol,
                    ErrorClass::BadRequest,
                    format!("Request body is invalid or exceeds the {limit} byte limit."),
                ),
            )
            .await;
        }
    };
    ctx.bytes_in = bytes.len() as i64;

    let request_json: Value = match parse_json_request(&bytes) {
        Ok(value) => value,
        Err(message) => {
            return audio_failure(
                &state,
                &ctx,
                ApiFailure::from_class(protocol, ErrorClass::BadRequest, message),
            )
            .await;
        }
    };
    let Some(requested_model) = request_json
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        return audio_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "missing_model",
                "Request body must include a string 'model' field.",
            ),
        )
        .await;
    };
    if requested_model.trim().is_empty() {
        return audio_failure(
            &state,
            &ctx,
            ApiFailure::custom(
                protocol,
                400,
                "invalid_request_error",
                "invalid_model",
                "Request body 'model' field must not be empty.",
            ),
        )
        .await;
    }
    ctx.requested_model = Some(requested_model.clone());

    let validated = match speech::prepare_audio_speech_request(&request_json, &requested_model) {
        Ok(value) => value,
        Err(err) => {
            return audio_failure(
                &state,
                &ctx,
                ApiFailure::custom(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    err.to_string(),
                ),
            )
            .await;
        }
    };

    if let Err(failure) = enforce_budget(&state, protocol, &auth, &ctx).await {
        return failure.into_response();
    }

    let reserved_tokens = speech::estimate_audio_speech_tokens(&validated).max(0) as u64;
    let mut tpm_reservation = if let Some(api_key) = &auth.api_key {
        if let Some(limit) = api_key.tpm_limit {
            match state
                .inner
                .limiter
                .reserve_tpm(&api_key.id, limit, reserved_tokens)
            {
                Ok(reservation) => Some(reservation),
                Err(retry_after) => {
                    state.inner.metrics.record_rate_limited("tpm");
                    let failure = ApiFailure::custom(
                        protocol,
                        429,
                        "rate_limit_error",
                        "rate_limit_exceeded",
                        format!(
                            "Token rate limit exceeded: at most {limit} tokens per minute for this API key."
                        ),
                    )
                    .with_retry_after(retry_after.as_secs().max(1));
                    return audio_failure(&state, &ctx, failure).await;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let requirements = Requirements {
        audio: true,
        ..Requirements::default()
    };
    let resolution = match resolve_candidates(
        &state,
        protocol,
        &requested_model,
        &requirements,
        &auth,
        &validated,
    )
    .await
    {
        Ok(resolution) => resolution,
        Err(failure) => return audio_failure(&state, &ctx, failure).await,
    };

    let total_candidates = resolution.candidates.len();
    let mut total_attempts = 0usize;
    let mut last_failure: Option<(ErrorClass, String, Option<i32>)> = None;
    let mut decrypt_failures = 0usize;

    for candidate in resolution.candidates {
        ctx.resolved_model = Some(candidate.model.id.clone());
        ctx.model_id = Some(candidate.model.id.clone());
        ctx.provider_id = Some(candidate.provider.id.clone());
        ctx.provider_name = Some(candidate.provider.name.clone());
        ctx.credential_id = None;

        let credentials = match state
            .inner
            .store
            .list_enabled_credentials(&candidate.provider.id)
            .await
        {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("failed to load credentials: {err}");
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::internal(protocol, "Failed to load provider credentials."),
                )
                .await;
            }
        };
        let attempts: Vec<Option<Credential>> = if candidate.provider.auth_type == AuthType::None {
            vec![None]
        } else {
            let ordered = state.inner.health.order_credentials(&credentials, now());
            if ordered.is_empty() {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        503,
                        "server_error",
                        "no_available_credential",
                        "No enabled credential is configured for this provider.",
                    ),
                )
                .await;
            }
            ordered.into_iter().map(Some).collect()
        };

        let prepared = match speech::prepare_audio_speech_request(
            &validated,
            &candidate.model.upstream_model_id,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                return audio_failure(
                    &state,
                    &ctx,
                    ApiFailure::custom(
                        protocol,
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        err.to_string(),
                    ),
                )
                .await;
            }
        };
        let input_estimate = speech::estimate_audio_speech_tokens(&prepared);
        let response_format = prepared
            .get("response_format")
            .and_then(Value::as_str)
            .unwrap_or("mp3")
            .to_string();

        for credential_option in attempts {
            total_attempts += 1;
            ctx.credential_id = credential_option
                .as_ref()
                .map(|credential| credential.id.clone());
            let secret = match &credential_option {
                Some(credential) => match state.inner.vault.decrypt(&credential.secret_encrypted) {
                    Ok(secret) => Some(secret),
                    Err(err) => {
                        error!(credential_id = %credential.id, "failed to decrypt credential: {err}");
                        decrypt_failures += 1;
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
                .audio_speech(&candidate.provider, secret.as_deref(), &prepared)
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    error!(request_id = %request_id, "failed to build upstream audio speech request: {err}");
                    let failure = match err {
                        ProviderError::InvalidConfig(message)
                        | ProviderError::Unsupported(message) => ApiFailure::custom(
                            protocol,
                            400,
                            "invalid_request_error",
                            "invalid_request",
                            message,
                        ),
                        ProviderError::InvalidResponse(message) => ApiFailure::custom(
                            protocol,
                            502,
                            "server_error",
                            "upstream_error",
                            message,
                        ),
                        _ => ApiFailure::internal(
                            protocol,
                            "Failed to build the upstream audio speech request.",
                        ),
                    };
                    return audio_failure(&state, &ctx, failure).await;
                }
            };

            match outcome {
                SpeechOutcome::Success {
                    status,
                    content_type,
                    body,
                } => {
                    state.inner.routing.record_success(&candidate.route_id);
                    if let Some(credential) = &credential_option {
                        state.inner.health.record_success(&credential.id);
                        let _ = state
                            .inner
                            .store
                            .update_credential_status(&credential.id, None, true)
                            .await;
                    }
                    let usage = TokenUsage {
                        input_tokens: input_estimate,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                        reasoning_tokens: 0,
                        estimated: true,
                    };
                    let cost = compute_cost(candidate.model.pricing.as_ref(), &usage);
                    if let Some(reservation) = tpm_reservation.take() {
                        reservation.settle(usage.total().max(0) as u64);
                    }
                    state.inner.metrics.record_usage(
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cached_input_tokens,
                        cost.as_ref().map(|(micros, _)| *micros),
                    );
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                            "response_format": response_format,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist audio speech usage: {err}");
                    }
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    response.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_str(&content_type)
                            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
                    );
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                SpeechOutcome::HttpError {
                    status,
                    body,
                    class,
                    retry_after,
                } => {
                    let message =
                        format!("upstream HTTP {status}: {}", summarize_speech_error(&body));
                    if class.retryable_with_another_credential() {
                        if let Some(credential) = &credential_option {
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
                        state
                            .inner
                            .routing
                            .record_failure(&candidate.route_id, now());
                        last_failure = Some((class, message, Some(status as i32)));
                        continue;
                    }

                    state.inner.routing.record_success(&candidate.route_id);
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
                        body.len() as i64,
                        None,
                        json!({
                            "attempts": total_attempts,
                            "candidates": total_candidates,
                        }),
                    );
                    if let Err(err) = state
                        .inner
                        .store
                        .insert_usage_and_log(&usage_record, &log)
                        .await
                    {
                        warn!(request_id = %request_id, "failed to persist audio speech error: {err}");
                    }
                    let content_type = if serde_json::from_slice::<Value>(&body).is_ok() {
                        "application/json"
                    } else if std::str::from_utf8(&body).is_ok() {
                        "text/plain"
                    } else {
                        "application/octet-stream"
                    };
                    let mut response = Response::new(axum::body::Body::from(body));
                    *response.status_mut() =
                        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                    response
                        .headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
                    apply_trace_headers(
                        &mut response,
                        &candidate.model.id,
                        &candidate.provider.name,
                    );
                    return response;
                }
                SpeechOutcome::Transport { class, message } => {
                    if let Some(credential) = &credential_option {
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
                    state
                        .inner
                        .routing
                        .record_failure(&candidate.route_id, now());
                    last_failure = Some((class, message, None));
                    continue;
                }
            }
        }
    }

    let Some((class, _message, upstream_status)) = last_failure else {
        let failure = if decrypt_failures > 0 {
            ApiFailure::internal(
                protocol,
                "No usable provider credential could be decrypted.",
            )
        } else {
            ApiFailure::custom(
                protocol,
                503,
                "server_error",
                "no_available_target",
                "No route target could be attempted.",
            )
        };
        return audio_failure(&state, &ctx, failure).await;
    };

    let detail = safe_upstream_failure_detail(class, upstream_status);
    let failure = if class == ErrorClass::Auth {
        ApiFailure::custom(
            protocol,
            502,
            "server_error",
            "upstream_auth_failed",
            format!("Provider rejected all configured credentials ({detail})."),
        )
    } else {
        ApiFailure::from_class(
            protocol,
            class,
            format!("Upstream request failed after {total_attempts} attempt(s) ({detail})."),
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
    let mut response = failure.into_response();
    if let Some(model_id) = &ctx.resolved_model {
        if let Some(provider_name) = &ctx.provider_name {
            apply_trace_headers(&mut response, model_id, provider_name);
        }
    }
    response
}
