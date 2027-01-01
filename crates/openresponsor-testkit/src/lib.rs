use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use axum::body::{Body, Bytes};
use axum::extract::{Multipart, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub api_key_header: Option<String>,
    pub body: Value,
}

#[derive(Debug, Clone)]
struct MockConfig {
    rate_limited_secrets: Vec<String>,
    forced_error: Option<(u16, Value)>,
    model_errors: HashMap<String, (u16, Value)>,
    chat_tool_call: Option<(String, String, String)>,
    chat_reasoning: Option<String>,
    response_delay_ms: u64,
    stream_chunk_size: usize,
    stream_delay_ms: u64,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            rate_limited_secrets: Vec::new(),
            forced_error: None,
            model_errors: HashMap::new(),
            chat_tool_call: None,
            chat_reasoning: None,
            response_delay_ms: 0,
            stream_chunk_size: 7,
            stream_delay_ms: 2,
        }
    }
}

struct MockInner {
    config: Mutex<MockConfig>,
    requests: Mutex<Vec<RecordedRequest>>,
}

pub struct MockUpstream {
    addr: SocketAddr,
    inner: Arc<MockInner>,
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl MockUpstream {
    pub async fn start() -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(MockInner {
            config: Mutex::new(MockConfig::default()),
            requests: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .route("/v1/models", get(models_handler))
            .route("/v1/chat/completions", post(chat_handler))
            .route("/v1/embeddings", post(embeddings_handler))
            .route(
                "/openai/deployments/{deployment}/chat/completions",
                post(chat_handler),
            )
            .route(
                "/openai/deployments/{deployment}/embeddings",
                post(embeddings_handler),
            )
            .route("/v1/images/generations", post(images_handler))
            .route("/v1/images/edits", post(image_edits_handler))
            .route("/v1/images/variations", post(image_variations_handler))
            .route(
                "/v1/audio/transcriptions",
                post(audio_transcriptions_handler),
            )
            .route("/v1/audio/speech", post(audio_speech_handler))
            .route("/v1/messages", post(anthropic_handler))
            .route("/v1beta/models", get(gemini_models_handler))
            .route("/v1beta/{*path}", post(gemini_path_handler))
            .route("/api/tags", get(ollama_tags_handler))
            .with_state(inner.clone());
        let (tx, rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        Ok(Self {
            addr,
            inner,
            shutdown: Some(tx),
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn rate_limit_secret(&self, secret: &str) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .rate_limited_secrets
            .push(secret.to_string());
    }

    pub fn force_error(&self, status: u16, body: Value) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .forced_error = Some((status, body));
    }

    pub fn clear_forced_error(&self) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .forced_error = None;
    }

    /// Fail requests targeting a specific upstream model id with the given HTTP status/body.
    pub fn force_error_for_model(&self, model: &str, status: u16, body: Value) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .model_errors
            .insert(model.to_string(), (status, body));
    }

    pub fn clear_model_errors(&self) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .model_errors
            .clear();
    }

    pub fn set_chat_tool_call(&self, call_id: &str, name: &str, arguments: &str) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .chat_tool_call = Some((call_id.to_string(), name.to_string(), arguments.to_string()));
    }

    pub fn set_chat_reasoning(&self, reasoning: &str) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .chat_reasoning = Some(reasoning.to_string());
    }

    pub fn clear_chat_semantics(&self) {
        let mut config = self.inner.config.lock().expect("mock config lock");
        config.chat_tool_call = None;
        config.chat_reasoning = None;
    }

    pub fn set_response_delay(&self, delay_ms: u64) {
        self.inner
            .config
            .lock()
            .expect("mock config lock")
            .response_delay_ms = delay_ms;
    }

    pub fn set_stream_timing(&self, chunk_size: usize, delay_ms: u64) {
        let mut config = self.inner.config.lock().expect("mock config lock");
        config.stream_chunk_size = chunk_size.max(1);
        config.stream_delay_ms = delay_ms;
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.inner
            .requests
            .lock()
            .expect("mock requests lock")
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.inner
            .requests
            .lock()
            .expect("mock requests lock")
            .len()
    }

    pub fn clear_requests(&self) {
        self.inner
            .requests
            .lock()
            .expect("mock requests lock")
            .clear();
    }

    pub async fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), join).await;
        }
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

async fn models_handler(State(inner): State<Arc<MockInner>>, headers: HeaderMap) -> Response {
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "GET".to_string(),
        path: "/v1/models".to_string(),
        authorization: header_string(&headers, AUTHORIZATION.as_str()),
        api_key_header: header_string(&headers, "x-api-key"),
        body: Value::Null,
    });
    json_response(
        200,
        json!({
            "object": "list",
            "data": [
                {"id": "mock-model", "object": "model", "created": 0, "owned_by": "mock"},
                {"id": "mock-model-2", "object": "model", "created": 0, "owned_by": "mock"},
                {"id": "text-embedding-3-small", "object": "model", "created": 0, "owned_by": "mock"},
                {"id": "dall-e-3", "object": "model", "created": 0, "owned_by": "mock"},
                {"id": "whisper-1", "object": "model", "created": 0, "owned_by": "mock"},
                {"id": "tts-1", "object": "model", "created": 0, "owned_by": "mock"}
            ]
        }),
    )
}

async fn embeddings_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header =
        header_string(&headers, "api-key").or_else(|| header_string(&headers, "x-api-key"));
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_else(|| uri.path().to_string()),
        authorization,
        api_key_header,
        body: body_json.clone(),
    });
    let config = inner.config.lock().expect("lock").clone();
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("text-embedding-3-small")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let count = body_json
        .get("input")
        .and_then(|input| input.as_array().map(Vec::len))
        .unwrap_or(1);
    let data: Vec<Value> = (0..count)
        .map(|index| {
            json!({
                "object": "embedding",
                "embedding": [0.1, 0.2, 0.3],
                "index": index,
            })
        })
        .collect();
    json_response(
        200,
        json!({
            "object": "list",
            "data": data,
            "model": model,
            "usage": {
                "prompt_tokens": 7,
                "total_tokens": 7
            }
        }),
    )
}

async fn images_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header = header_string(&headers, "x-api-key");
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: "/v1/images/generations".to_string(),
        authorization,
        api_key_header,
        body: body_json.clone(),
    });
    let config = inner.config.lock().expect("lock").clone();
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }

    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("dall-e-3")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let count = body_json.get("n").and_then(Value::as_u64).unwrap_or(1) as usize;
    let response_format = body_json
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("url");
    let data: Vec<Value> = (0..count)
        .map(|index| {
            if response_format == "b64_json" {
                json!({
                    "b64_json": format!("ZmFrZS1pbWFnZS0{index}"),
                    "revised_prompt": body_json.get("prompt").cloned().unwrap_or(Value::Null),
                })
            } else {
                json!({
                    "url": format!("https://example.test/generated/{index}.png"),
                    "revised_prompt": body_json.get("prompt").cloned().unwrap_or(Value::Null),
                })
            }
        })
        .collect();
    json_response(
        200,
        json!({
            "created": 0,
            "data": data,
            "model": model
        }),
    )
}

async fn image_edits_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    image_multipart_handler(inner, headers, multipart, "/v1/images/edits", true).await
}

async fn image_variations_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    image_multipart_handler(inner, headers, multipart, "/v1/images/variations", false).await
}

async fn image_multipart_handler(
    inner: Arc<MockInner>,
    headers: HeaderMap,
    mut multipart: Multipart,
    path: &str,
    edit: bool,
) -> Response {
    let mut body = serde_json::Map::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        if matches!(name.as_str(), "image" | "mask") {
            let filename = field.file_name().unwrap_or_default().to_string();
            let content_type = field.content_type().map(ToString::to_string);
            let bytes = field.bytes().await.unwrap_or_default();
            body.insert(
                name,
                json!({
                    "filename": filename,
                    "content_type": content_type,
                    "bytes": bytes.len()
                }),
            );
        } else if let Ok(value) = field.text().await {
            body.insert(name, Value::String(value));
        }
    }
    let body_json = Value::Object(body);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header = header_string(&headers, "x-api-key");
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: path.to_string(),
        authorization,
        api_key_header,
        body: body_json.clone(),
    });
    let config = inner.config.lock().expect("lock").clone();
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("dall-e-2")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let count = body_json
        .get("n")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1);
    let response_format = body_json
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("url");
    let data: Vec<Value> = (0..count)
        .map(|index| {
            if response_format == "b64_json" {
                json!({"b64_json": format!("ZmFrZS1pbWFnZS0{index}")})
            } else {
                json!({"url": format!("https://example.test/{}/{}.png", if edit { "edited" } else { "variation" }, index)})
            }
        })
        .collect();
    json_response(200, json!({"created": 0, "data": data, "model": model}))
}

async fn audio_transcriptions_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let mut fields = serde_json::Map::new();
    let mut granularities = Vec::new();
    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(err) => return json_response(400, json!({"error": {"message": err.to_string()}})),
    } {
        let Some(name) = field.name().map(ToString::to_string) else {
            return json_response(
                400,
                json!({"error": {"message": "multipart field has no name"}}),
            );
        };
        match name.as_str() {
            "file" => {
                let filename = field
                    .file_name()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "audio.bin".to_string());
                let content_type = field.content_type().map(ToString::to_string);
                let bytes = match field.bytes().await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return json_response(400, json!({"error": {"message": err.to_string()}}))
                    }
                };
                fields.insert(
                    "file".to_string(),
                    json!({
                        "filename": filename,
                        "content_type": content_type,
                        "bytes": bytes.len()
                    }),
                );
            }
            "timestamp_granularities[]" => {
                let value = match field.text().await {
                    Ok(value) => value,
                    Err(err) => {
                        return json_response(400, json!({"error": {"message": err.to_string()}}))
                    }
                };
                granularities.push(Value::String(value));
            }
            _ => {
                let value = match field.text().await {
                    Ok(value) => value,
                    Err(err) => {
                        return json_response(400, json!({"error": {"message": err.to_string()}}))
                    }
                };
                fields.insert(name, Value::String(value));
            }
        }
    }
    if !granularities.is_empty() {
        fields.insert(
            "timestamp_granularities".to_string(),
            Value::Array(granularities),
        );
    }
    let body_json = Value::Object(fields);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header = header_string(&headers, "x-api-key");
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: "/v1/audio/transcriptions".to_string(),
        authorization,
        api_key_header,
        body: body_json.clone(),
    });
    let config = inner.config.lock().expect("lock").clone();
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("whisper-1")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let response_format = body_json
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("json");
    match response_format {
        "text" => text_response(200, "Hello from transcription", "text/plain"),
        "srt" => text_response(
            200,
            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
            "text/plain",
        ),
        "vtt" => text_response(
            200,
            "WEBVTT\n\n00:00.000 --> 00:01.000\nHello\n",
            "text/vtt",
        ),
        "verbose_json" => json_response(
            200,
            json!({
                "task": "transcribe",
                "language": "en",
                "duration": 1.0,
                "text": "Hello from transcription",
                "segments": [{"id": 0, "start": 0.0, "end": 1.0, "text": "Hello"}],
                "words": [{"word": "Hello", "start": 0.0, "end": 1.0}]
            }),
        ),
        _ => json_response(200, json!({"text": "Hello from transcription"})),
    }
}

async fn audio_speech_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header = header_string(&headers, "x-api-key");
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: "/v1/audio/speech".to_string(),
        authorization,
        api_key_header,
        body: body_json.clone(),
    });
    let config = inner.config.lock().expect("lock").clone();
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("tts-1")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let response_format = body_json
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("mp3");
    let (content_type, marker) = match response_format {
        "opus" => ("audio/ogg", b"FAKE-OPUS".as_slice()),
        "aac" => ("audio/aac", b"FAKE-AAC".as_slice()),
        "flac" => ("audio/flac", b"FAKE-FLAC".as_slice()),
        "wav" => ("audio/wav", b"FAKE-WAV".as_slice()),
        "pcm" => ("audio/pcm", b"FAKE-PCM".as_slice()),
        _ => ("audio/mpeg", b"FAKE-MP3".as_slice()),
    };
    audio_response(200, marker, content_type)
}

async fn ollama_tags_handler(State(inner): State<Arc<MockInner>>, headers: HeaderMap) -> Response {
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "GET".to_string(),
        path: "/api/tags".to_string(),
        authorization: header_string(&headers, AUTHORIZATION.as_str()),
        api_key_header: header_string(&headers, "x-api-key"),
        body: Value::Null,
    });
    json_response(
        200,
        json!({
            "models": [
                {"name": "llama3.2:latest", "model": "llama3.2:latest", "size": 1234}
            ]
        }),
    )
}

async fn gemini_models_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
) -> Response {
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "GET".to_string(),
        path: "/v1beta/models".to_string(),
        authorization: header_string(&headers, AUTHORIZATION.as_str()),
        api_key_header: header_string(&headers, "x-goog-api-key")
            .or_else(|| header_string(&headers, "x-api-key")),
        body: Value::Null,
    });
    json_response(
        200,
        json!({
            "models": [
                {
                    "name": "models/gemini-2.0-flash",
                    "displayName": "Gemini 2.0 Flash",
                    "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
                    "inputTokenLimit": 1000000,
                    "outputTokenLimit": 8192
                }
            ]
        }),
    )
}

async fn gemini_path_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    axum::extract::Path(path): axum::extract::Path<String>,
    body: Bytes,
) -> Response {
    let Some(path) = path.strip_prefix("models/") else {
        return json_response(404, json!({"error": {"message": "not found"}}));
    };
    let Some((model, action)) = path.split_once(':') else {
        return json_response(404, json!({"error": {"message": "not found"}}));
    };
    let streaming = action == "streamGenerateContent";
    if !streaming && action != "generateContent" {
        return json_response(404, json!({"error": {"message": "not found"}}));
    }
    gemini_handler(inner, headers, model.to_string(), body, streaming).await
}

async fn gemini_handler(
    inner: Arc<MockInner>,
    headers: HeaderMap,
    model: String,
    body: Bytes,
    streaming: bool,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header =
        header_string(&headers, "x-goog-api-key").or_else(|| header_string(&headers, "x-api-key"));
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: if streaming {
            format!("/v1beta/models/{model}:streamGenerateContent")
        } else {
            format!("/v1beta/models/{model}:generateContent")
        },
        authorization: authorization.clone(),
        api_key_header: api_key_header.clone(),
        body: body_json,
    });
    let secret = api_key_header
        .or_else(|| {
            authorization
                .as_deref()
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    let config = inner.config.lock().expect("config lock").clone();
    if config
        .rate_limited_secrets
        .iter()
        .any(|limited| limited == &secret)
    {
        return json_response(
            429,
            json!({"error": {"code": 429, "message": "rate limited", "status": "RESOURCE_EXHAUSTED"}}),
        );
    }
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    if streaming {
        gemini_stream_response(&model, &config)
    } else {
        json_response(
            200,
            json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": "Hello from Gemini"}]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 6,
                    "candidatesTokenCount": 4,
                    "totalTokenCount": 10
                }
            }),
        )
    }
}

fn gemini_stream_response(_model: &str, config: &MockConfig) -> Response {
    let payloads = [
        json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "Hello"}]}
            }]
        }),
        json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": " from Gemini"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 6,
                "candidatesTokenCount": 4,
                "totalTokenCount": 10
            }
        }),
    ];
    let full: Vec<u8> = payloads
        .into_iter()
        .flat_map(|payload| format!("data: {payload}\n\n").into_bytes())
        .collect();
    let chunks: Vec<Bytes> = full
        .chunks(config.stream_chunk_size.max(1))
        .map(Bytes::copy_from_slice)
        .collect();
    let delay = Duration::from_millis(config.stream_delay_ms);
    let body_stream = stream! {
        for chunk in chunks {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            yield Ok::<Bytes, std::io::Error>(chunk);
        }
    };
    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response
}

async fn chat_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header =
        header_string(&headers, "api-key").or_else(|| header_string(&headers, "x-api-key"));
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_else(|| uri.path().to_string()),
        authorization: authorization.clone(),
        api_key_header: api_key_header.clone(),
        body: body_json.clone(),
    });

    let secret = authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .or(api_key_header.as_deref())
        .unwrap_or("")
        .to_string();
    let config = inner.config.lock().expect("config lock").clone();

    if config
        .rate_limited_secrets
        .iter()
        .any(|limited| limited == &secret)
    {
        let mut response = json_response(
            429,
            json!({"error": {"message": "rate limited", "type": "rate_limit_error", "code": "rate_limit_exceeded"}}),
        );
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static("1"));
        return response;
    }
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }

    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("mock-model")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    if config.response_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(config.response_delay_ms)).await;
    }
    let streaming = body_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if streaming {
        stream_response(&model, &body_json, &config)
    } else {
        let mut message = json!({"role": "assistant", "content": "Hello from mock"});
        let mut finish_reason = "stop";
        if let Some(reasoning) = &config.chat_reasoning {
            message["reasoning_content"] = Value::String(reasoning.clone());
        }
        if let Some((call_id, name, arguments)) = &config.chat_tool_call {
            message["content"] = Value::Null;
            message["tool_calls"] = json!([{
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            }]);
            finish_reason = "tool_calls";
        }
        json_response(
            200,
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "created": 0,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": message,
                    "finish_reason": finish_reason
                }],
                "usage": {
                    "prompt_tokens": 5,
                    "completion_tokens": 3,
                    "total_tokens": 8
                }
            }),
        )
    }
}

async fn anthropic_handler(
    State(inner): State<Arc<MockInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header_string(&headers, AUTHORIZATION.as_str());
    let api_key_header = header_string(&headers, "x-api-key");
    inner.requests.lock().expect("lock").push(RecordedRequest {
        method: "POST".to_string(),
        path: "/v1/messages".to_string(),
        authorization: authorization.clone(),
        api_key_header: api_key_header.clone(),
        body: body_json.clone(),
    });

    let secret = api_key_header
        .clone()
        .or_else(|| {
            authorization
                .as_deref()
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    let config = inner.config.lock().expect("config lock").clone();

    if config
        .rate_limited_secrets
        .iter()
        .any(|limited| limited == &secret)
    {
        let mut response = json_response(
            429,
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "rate limited"}}),
        );
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static("1"));
        return response;
    }
    if let Some((status, body)) = &config.forced_error {
        return json_response(*status, body.clone());
    }
    let model = body_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-mock")
        .to_string();
    if let Some((status, body)) = config.model_errors.get(&model) {
        return json_response(*status, body.clone());
    }
    let streaming = body_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if streaming {
        anthropic_stream_response(&model, &config)
    } else {
        json_response(
            200,
            json!({
                "id": "msg_mock",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [{"type": "text", "text": "Hello from anthropic"}],
                "stop_reason": "end_turn",
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 7,
                    "cache_read_input_tokens": 2,
                    "output_tokens": 5
                }
            }),
        )
    }
}

fn anthropic_stream_response(model: &str, config: &MockConfig) -> Response {
    let frames = [
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_mock",
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": model,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 7, "cache_read_input_tokens": 2, "output_tokens": 0}
                }
            }),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        ("ping", json!({"type": "ping"})),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": " from anthropic"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 5}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    let full: Vec<u8> = frames
        .into_iter()
        .flat_map(|(event, value)| format!("event: {event}\ndata: {value}\n\n").into_bytes())
        .collect();
    let chunks: Vec<Bytes> = full
        .chunks(config.stream_chunk_size.max(1))
        .map(Bytes::copy_from_slice)
        .collect();
    let delay = Duration::from_millis(config.stream_delay_ms);
    let body_stream = stream! {
        for chunk in chunks {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            yield Ok::<Bytes, std::io::Error>(chunk);
        }
    };
    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response
}

fn stream_response(model: &str, request: &Value, config: &MockConfig) -> Response {
    let include_usage = request
        .pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut payloads = vec![format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}]
        })
    )];
    if let Some(reasoning) = &config.chat_reasoning {
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {"reasoning_content": reasoning}, "finish_reason": null}]
            })
        ));
    }
    if let Some((call_id, name, arguments)) = &config.chat_tool_call {
        let split_at = arguments.len() / 2;
        let (first, second) = arguments.split_at(split_at);
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": first}
                }]}, "finish_reason": null}]
            })
        ));
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": second}
                }]}, "finish_reason": null}]
            })
        ));
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
        ));
    } else {
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {"content": "Hello"}, "finish_reason": null}]
            })
        ));
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {"content": " world"}, "finish_reason": null}]
            })
        ));
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            })
        ));
    }
    if include_usage {
        payloads.push(format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [],
                "usage": {
                    "prompt_tokens": 5,
                    "completion_tokens": 2,
                    "total_tokens": 7,
                    "prompt_tokens_details": {"cached_tokens": 1}
                }
            })
        ));
    }
    payloads.push("data: [DONE]\n\n".to_string());

    let full = payloads.concat().into_bytes();
    let chunks: Vec<Bytes> = full
        .chunks(config.stream_chunk_size.max(1))
        .map(Bytes::copy_from_slice)
        .collect();
    let delay = Duration::from_millis(config.stream_delay_ms);
    let body_stream = stream! {
        for chunk in chunks {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            yield Ok::<Bytes, std::io::Error>(chunk);
        }
    };
    let mut response = Response::new(Body::from_stream(body_stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response
}

fn json_response(status: u16, body: Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn text_response(status: u16, body: &str, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn audio_response(status: u16, body: &[u8], content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body.to_vec()));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string)
}
