use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use openresponsor_core::{
    classify_http_status, AuthType, ErrorClass, Provider, ProviderKind, AZURE_DEFAULT_API_VERSION,
};
use openresponsor_protocol::{
    estimate_embedding_tokens, gemini_response_to_openai, normalize_audio_speech_content_type,
    normalize_audio_transcription_response, normalize_embeddings_response,
    normalize_image_generation_response, openai_to_gemini_request, prepare_audio_speech_request,
    prepare_audio_transcription_request, prepare_embeddings_request, prepare_image_edit_request,
    prepare_image_generation_request, prepare_image_variation_request, GeminiToOpenAiStream,
    SseParser, SseTranslator,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, RETRY_AFTER};
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde_json::Value;
use thiserror::Error;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("HTTP request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("invalid provider configuration: {0}")]
    InvalidConfig(String),
    #[error("upstream returned HTTP {status}: {message}")]
    Upstream { status: u16, message: String },
    #[error("invalid upstream response: {0}")]
    InvalidResponse(String),
    #[error("operation is not supported: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, Copy)]
pub struct UpstreamTimeouts {
    pub connect: Duration,
    pub read: Duration,
    pub total: Duration,
}

impl Default for UpstreamTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            read: Duration::from_secs(120),
            total: Duration::from_secs(600),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteModel {
    pub id: String,
    pub display_name: Option<String>,
    pub metadata: Value,
}

pub enum ChatOutcome {
    Success {
        status: u16,
        content_type: Option<String>,
        body: Bytes,
    },
    Stream {
        status: u16,
        content_type: Option<String>,
        stream: ByteStream,
    },
    HttpError {
        status: u16,
        body: Bytes,
        class: ErrorClass,
        retry_after: Option<Duration>,
    },
    Transport {
        class: ErrorClass,
        message: String,
    },
}

pub enum EmbeddingOutcome {
    Success {
        status: u16,
        content_type: Option<String>,
        body: Bytes,
    },
    HttpError {
        status: u16,
        body: Bytes,
        class: ErrorClass,
        retry_after: Option<Duration>,
    },
    Transport {
        class: ErrorClass,
        message: String,
    },
}

pub enum ImageOutcome {
    Success {
        status: u16,
        content_type: Option<String>,
        body: Bytes,
    },
    HttpError {
        status: u16,
        body: Bytes,
        class: ErrorClass,
        retry_after: Option<Duration>,
    },
    Transport {
        class: ErrorClass,
        message: String,
    },
}

pub enum AudioOutcome {
    Success {
        status: u16,
        content_type: Option<String>,
        body: Bytes,
    },
    HttpError {
        status: u16,
        body: Bytes,
        class: ErrorClass,
        retry_after: Option<Duration>,
    },
    Transport {
        class: ErrorClass,
        message: String,
    },
}

pub enum SpeechOutcome {
    Success {
        status: u16,
        content_type: String,
        body: Bytes,
    },
    HttpError {
        status: u16,
        body: Bytes,
        class: ErrorClass,
        retry_after: Option<Duration>,
    },
    Transport {
        class: ErrorClass,
        message: String,
    },
}

#[derive(Clone)]
pub struct ProviderClient {
    http: Client,
    timeouts: UpstreamTimeouts,
}

impl std::fmt::Debug for ProviderClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderClient")
            .field("timeouts", &self.timeouts)
            .finish()
    }
}

impl ProviderClient {
    pub fn new(timeouts: UpstreamTimeouts) -> Result<Self, ProviderError> {
        let http = Client::builder()
            .connect_timeout(timeouts.connect)
            .read_timeout(timeouts.read)
            .user_agent(concat!("OpenResponsor/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { http, timeouts })
    }

    /// List remote models for a provider. Ollama uses its native tags endpoint first.
    pub async fn list_models(
        &self,
        provider: &Provider,
        secret: Option<&str>,
    ) -> Result<Vec<RemoteModel>, ProviderError> {
        if provider.kind == ProviderKind::AzureOpenAi {
            return Err(ProviderError::Unsupported(
                "Azure OpenAI model discovery is not available; add each deployment manually with its deployment name as the upstream model id".to_string(),
            ));
        }
        if provider.kind == ProviderKind::Gemini {
            return self.fetch_gemini_models(provider, secret).await;
        }
        if provider.kind == ProviderKind::Ollama {
            match self.fetch_ollama_models(provider, secret).await {
                Ok(models) => return Ok(models),
                Err(ProviderError::Upstream { status: 404, .. })
                | Err(ProviderError::Request(_)) => {
                    // Fall back to the OpenAI-compatible /v1/models endpoint.
                }
                Err(err) => return Err(err),
            }
        }
        self.fetch_openai_models(provider, secret).await
    }

    async fn fetch_gemini_models(
        &self,
        provider: &Provider,
        secret: Option<&str>,
    ) -> Result<Vec<RemoteModel>, ProviderError> {
        let url = gemini_models_url(provider);
        let headers = build_headers(provider, secret)?;
        let response = self
            .http
            .get(url)
            .headers(headers)
            .timeout(self.timeouts.total)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            return Err(ProviderError::Upstream {
                status: status.as_u16(),
                message: summarize_error_body(&bytes),
            });
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            ProviderError::InvalidResponse(format!("invalid Gemini models JSON: {e}"))
        })?;
        let mut models = Vec::new();
        if let Some(items) = value.get("models").and_then(Value::as_array) {
            for item in items {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let id = name.strip_prefix("models/").unwrap_or(name).to_string();
                if id.is_empty() {
                    continue;
                }
                models.push(RemoteModel {
                    display_name: item
                        .get("displayName")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| Some(id.clone())),
                    id,
                    metadata: item.clone(),
                });
            }
        }
        Ok(models)
    }

    async fn fetch_ollama_models(
        &self,
        provider: &Provider,
        secret: Option<&str>,
    ) -> Result<Vec<RemoteModel>, ProviderError> {
        let url = ollama_tags_url(provider);
        let headers = build_headers(provider, secret)?;
        let response = self
            .http
            .get(url)
            .headers(headers)
            .timeout(self.timeouts.total)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            return Err(ProviderError::Upstream {
                status: status.as_u16(),
                message: summarize_error_body(&bytes),
            });
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            ProviderError::InvalidResponse(format!("invalid Ollama tags JSON: {e}"))
        })?;
        let mut models = Vec::new();
        if let Some(items) = value.get("models").and_then(Value::as_array) {
            for item in items {
                let id = item
                    .get("name")
                    .or_else(|| item.get("model"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                if let Some(id) = id {
                    models.push(RemoteModel {
                        display_name: Some(id.clone()),
                        id,
                        metadata: item.clone(),
                    });
                }
            }
        }
        Ok(models)
    }

    async fn fetch_openai_models(
        &self,
        provider: &Provider,
        secret: Option<&str>,
    ) -> Result<Vec<RemoteModel>, ProviderError> {
        let url = models_url(provider);
        let headers = build_headers(provider, secret)?;
        let response = self
            .http
            .get(url)
            .headers(headers)
            .timeout(self.timeouts.total)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            return Err(ProviderError::Upstream {
                status: status.as_u16(),
                message: summarize_error_body(&bytes),
            });
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::InvalidResponse(format!("invalid models JSON: {e}")))?;
        let mut models = Vec::new();
        if let Some(items) = value.get("data").and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    models.push(RemoteModel {
                        id: id.to_string(),
                        display_name: Some(id.to_string()),
                        metadata: item.clone(),
                    });
                }
            }
        }
        Ok(models)
    }

    /// Execute a prepared chat completion request. `prepared_body` must already target the
    /// upstream model id and include any stream options needed for usage accounting.
    pub async fn chat(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
        streaming: bool,
    ) -> Result<ChatOutcome, ProviderError> {
        if provider.kind == ProviderKind::Gemini {
            return self
                .send_gemini(provider, secret, prepared_body, streaming)
                .await;
        }
        let model = prepared_body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        let url = chat_completions_url_for(provider, model);
        self.send_chat_like(provider, secret, &url, prepared_body, streaming)
            .await
    }

    /// Execute an OpenAI Embeddings request against an OpenAI-compatible upstream.
    pub async fn embeddings(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
    ) -> Result<EmbeddingOutcome, ProviderError> {
        if provider.kind.is_anthropic() || provider.kind == ProviderKind::Gemini {
            return Err(ProviderError::Unsupported(format!(
                "provider kind '{}' does not support the OpenAI Embeddings API",
                provider.kind
            )));
        }
        let model = prepared_body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Embeddings request is missing model".into())
            })?;
        let body = prepare_embeddings_request(prepared_body, model)
            .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;
        let input_estimate = estimate_embedding_tokens(&body);
        let outcome = self
            .send_chat_like(
                provider,
                secret,
                &embeddings_url_for(provider, model),
                &body,
                false,
            )
            .await?;
        match outcome {
            ChatOutcome::Success {
                status,
                content_type,
                body,
            } => {
                let value: Value = serde_json::from_slice(&body).map_err(|err| {
                    ProviderError::InvalidResponse(format!(
                        "invalid embeddings response JSON: {err}"
                    ))
                })?;
                let normalized = normalize_embeddings_response(&value, input_estimate)
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
                Ok(EmbeddingOutcome::Success {
                    status,
                    content_type: Some(
                        content_type.unwrap_or_else(|| "application/json".to_string()),
                    ),
                    body: serde_json::to_vec(&normalized)
                        .map(Bytes::from)
                        .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?,
                })
            }
            ChatOutcome::HttpError {
                status,
                body,
                class,
                retry_after,
            } => Ok(EmbeddingOutcome::HttpError {
                status,
                body,
                class,
                retry_after,
            }),
            ChatOutcome::Transport { class, message } => {
                Ok(EmbeddingOutcome::Transport { class, message })
            }
            ChatOutcome::Stream { .. } => Err(ProviderError::InvalidResponse(
                "embeddings upstream unexpectedly returned a stream".to_string(),
            )),
        }
    }

    /// Execute an OpenAI image generation request against an OpenAI-compatible upstream.
    pub async fn image_generation(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
    ) -> Result<ImageOutcome, ProviderError> {
        if provider.kind.is_anthropic() || provider.kind == ProviderKind::Gemini {
            return Err(ProviderError::Unsupported(format!(
                "provider kind '{}' does not support the OpenAI Images API",
                provider.kind
            )));
        }
        let model = prepared_body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Images request is missing model".into())
            })?;
        let body = prepare_image_generation_request(prepared_body, model)
            .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;
        let outcome = self
            .send_chat_like(
                provider,
                secret,
                &images_url_for(provider, model),
                &body,
                false,
            )
            .await?;
        match outcome {
            ChatOutcome::Success {
                status,
                content_type,
                body,
            } => {
                let value: Value = serde_json::from_slice(&body).map_err(|err| {
                    ProviderError::InvalidResponse(format!(
                        "invalid image generation response JSON: {err}"
                    ))
                })?;
                let normalized = normalize_image_generation_response(&value)
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
                Ok(ImageOutcome::Success {
                    status,
                    content_type: Some(
                        content_type.unwrap_or_else(|| "application/json".to_string()),
                    ),
                    body: serde_json::to_vec(&normalized)
                        .map(Bytes::from)
                        .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?,
                })
            }
            ChatOutcome::HttpError {
                status,
                body,
                class,
                retry_after,
            } => Ok(ImageOutcome::HttpError {
                status,
                body,
                class,
                retry_after,
            }),
            ChatOutcome::Transport { class, message } => {
                Ok(ImageOutcome::Transport { class, message })
            }
            ChatOutcome::Stream { .. } => Err(ProviderError::InvalidResponse(
                "image generation upstream unexpectedly returned a stream".to_string(),
            )),
        }
    }

    /// Execute an OpenAI image edit request against an OpenAI-compatible upstream.
    #[allow(clippy::too_many_arguments)]
    pub async fn image_edit(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_fields: &Value,
        image_filename: &str,
        image_content_type: Option<&str>,
        image_bytes: &[u8],
        mask_filename: Option<&str>,
        mask_content_type: Option<&str>,
        mask_bytes: Option<&[u8]>,
    ) -> Result<ImageOutcome, ProviderError> {
        self.image_multipart(
            provider,
            secret,
            prepared_fields,
            "edit",
            image_filename,
            image_content_type,
            image_bytes,
            mask_filename,
            mask_content_type,
            mask_bytes,
        )
        .await
    }

    /// Execute an OpenAI image variation request against an OpenAI-compatible upstream.
    pub async fn image_variation(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_fields: &Value,
        image_filename: &str,
        image_content_type: Option<&str>,
        image_bytes: &[u8],
    ) -> Result<ImageOutcome, ProviderError> {
        self.image_multipart(
            provider,
            secret,
            prepared_fields,
            "variation",
            image_filename,
            image_content_type,
            image_bytes,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn image_multipart(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_fields: &Value,
        operation: &str,
        image_filename: &str,
        image_content_type: Option<&str>,
        image_bytes: &[u8],
        mask_filename: Option<&str>,
        mask_content_type: Option<&str>,
        mask_bytes: Option<&[u8]>,
    ) -> Result<ImageOutcome, ProviderError> {
        if provider.kind.is_anthropic() || provider.kind == ProviderKind::Gemini {
            return Err(ProviderError::Unsupported(format!(
                "provider kind '{}' does not support the OpenAI Images {operation} API",
                provider.kind
            )));
        }
        let model = prepared_fields
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig(format!("Images {operation} request is missing model"))
            })?;
        let fields = if operation == "edit" {
            prepare_image_edit_request(prepared_fields, model)
        } else {
            prepare_image_variation_request(prepared_fields, model)
        }
        .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;

        let mut image_part =
            Part::bytes(image_bytes.to_vec()).file_name(image_filename.to_string());
        if let Some(content_type) = image_content_type {
            image_part = image_part.mime_str(content_type).map_err(|_| {
                ProviderError::InvalidConfig(
                    "uploaded image file has an invalid content type".to_string(),
                )
            })?;
        }
        let mut form = Form::new().part("image", image_part);
        for field in ["model", "prompt", "n", "size", "response_format", "user"] {
            if let Some(value) = fields.get(field) {
                let value = match value {
                    Value::String(value) => value.clone(),
                    Value::Number(value) => value.to_string(),
                    _ => {
                        return Err(ProviderError::InvalidConfig(format!(
                            "Images {operation} field '{field}' has an invalid type"
                        )));
                    }
                };
                form = form.text(field.to_string(), value);
            }
        }
        if let Some(mask_bytes) = mask_bytes {
            let mut mask_part = Part::bytes(mask_bytes.to_vec())
                .file_name(mask_filename.unwrap_or("mask.png").to_string());
            if let Some(content_type) = mask_content_type {
                mask_part = mask_part.mime_str(content_type).map_err(|_| {
                    ProviderError::InvalidConfig(
                        "uploaded image mask has an invalid content type".to_string(),
                    )
                })?;
            }
            form = form.part("mask", mask_part);
        }

        let headers = build_headers(provider, secret)?;
        let response = match self
            .http
            .post(image_multipart_url_for(provider, model, operation))
            .headers(headers)
            .multipart(form)
            .timeout(self.timeouts.total)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                let class = if err.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Upstream
                };
                return Ok(ImageOutcome::Transport {
                    class,
                    message: err.to_string(),
                });
            }
        };

        let status = response.status().as_u16();
        if response.status().is_success() {
            let body = match response.bytes().await {
                Ok(body) => body,
                Err(err) => {
                    let class = if err.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Upstream
                    };
                    return Ok(ImageOutcome::Transport {
                        class,
                        message: err.to_string(),
                    });
                }
            };
            let value: Value = serde_json::from_slice(&body).map_err(|err| {
                ProviderError::InvalidResponse(format!(
                    "invalid image {operation} response JSON: {err}"
                ))
            })?;
            let normalized = normalize_image_generation_response(&value)
                .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
            return Ok(ImageOutcome::Success {
                status,
                content_type: Some("application/json".to_string()),
                body: serde_json::to_vec(&normalized)
                    .map(Bytes::from)
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?,
            });
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Ok(ImageOutcome::Transport {
                    class: ErrorClass::Upstream,
                    message: err.to_string(),
                });
            }
        };
        let body_text = String::from_utf8_lossy(&body);
        let class = classify_http_status(status, &body_text);
        Ok(ImageOutcome::HttpError {
            status,
            body,
            class,
            retry_after,
        })
    }

    /// Execute an OpenAI Audio Transcriptions request against an OpenAI-compatible upstream.
    pub async fn audio_transcription(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_fields: &Value,
        filename: &str,
        file_content_type: Option<&str>,
        file_bytes: &[u8],
    ) -> Result<AudioOutcome, ProviderError> {
        if provider.kind.is_anthropic() || provider.kind == ProviderKind::Gemini {
            return Err(ProviderError::Unsupported(format!(
                "provider kind '{}' does not support the OpenAI Audio Transcriptions API",
                provider.kind
            )));
        }
        let model = prepared_fields
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Audio Transcriptions request is missing model".into())
            })?;
        let fields = prepare_audio_transcription_request(prepared_fields, model)
            .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;
        let response_format = fields
            .get("response_format")
            .and_then(Value::as_str)
            .unwrap_or("json");

        let mut file_part = Part::bytes(file_bytes.to_vec()).file_name(filename.to_string());
        if let Some(content_type) = file_content_type {
            file_part = file_part.mime_str(content_type).map_err(|_| {
                ProviderError::InvalidConfig(
                    "uploaded audio file has an invalid content type".to_string(),
                )
            })?;
        }
        let mut form = Form::new()
            .part("file", file_part)
            .text("model", model.to_string());
        for field in ["language", "prompt", "response_format", "temperature"] {
            if let Some(value) = fields.get(field) {
                let value = match value {
                    Value::String(value) => value.clone(),
                    Value::Number(value) => value.to_string(),
                    _ => {
                        return Err(ProviderError::InvalidConfig(format!(
                            "Audio Transcriptions field '{field}' has an invalid type"
                        )));
                    }
                };
                form = form.text(field.to_string(), value);
            }
        }
        if let Some(Value::Array(granularities)) = fields.get("timestamp_granularities") {
            for value in granularities {
                let value = value.as_str().ok_or_else(|| {
                    ProviderError::InvalidConfig(
                        "Audio Transcriptions timestamp granularity is not a string".to_string(),
                    )
                })?;
                form = form.text("timestamp_granularities[]", value.to_string());
            }
        }

        let headers = build_headers(provider, secret)?;
        let response = match self
            .http
            .post(audio_transcriptions_url_for(provider, model))
            .headers(headers)
            .multipart(form)
            .timeout(self.timeouts.total)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                let class = if err.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Upstream
                };
                return Ok(AudioOutcome::Transport {
                    class,
                    message: err.to_string(),
                });
            }
        };

        let status = response.status().as_u16();
        if response.status().is_success() {
            let body = match response.bytes().await {
                Ok(body) => body,
                Err(err) => {
                    let class = if err.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Upstream
                    };
                    return Ok(AudioOutcome::Transport {
                        class,
                        message: err.to_string(),
                    });
                }
            };
            let (normalized_content_type, normalized_body) =
                normalize_audio_transcription_response(response_format, &body)
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
            return Ok(AudioOutcome::Success {
                status,
                content_type: Some(normalized_content_type),
                body: Bytes::from(normalized_body),
            });
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Ok(AudioOutcome::Transport {
                    class: ErrorClass::Upstream,
                    message: err.to_string(),
                });
            }
        };
        let body_text = String::from_utf8_lossy(&body);
        let class = classify_http_status(status, &body_text);
        Ok(AudioOutcome::HttpError {
            status,
            body,
            class,
            retry_after,
        })
    }

    /// Execute an OpenAI Audio Speech request against an OpenAI-compatible upstream.
    pub async fn audio_speech(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
    ) -> Result<SpeechOutcome, ProviderError> {
        if provider.kind.is_anthropic() || provider.kind == ProviderKind::Gemini {
            return Err(ProviderError::Unsupported(format!(
                "provider kind '{}' does not support the OpenAI Audio Speech API",
                provider.kind
            )));
        }
        let model = prepared_body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Audio Speech request is missing model".into())
            })?;
        let body = prepare_audio_speech_request(prepared_body, model)
            .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;
        let response_format = body
            .get("response_format")
            .and_then(Value::as_str)
            .unwrap_or("mp3");
        let headers = build_headers(provider, secret)?;
        let response = match self
            .http
            .post(audio_speech_url_for(provider, model))
            .headers(headers)
            .json(&body)
            .timeout(self.timeouts.total)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                let class = if err.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Upstream
                };
                return Ok(SpeechOutcome::Transport {
                    class,
                    message: err.to_string(),
                });
            }
        };

        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let content_type = content_type.map(ToString::to_string);
        if response.status().is_success() {
            let body_bytes = match response.bytes().await {
                Ok(body) if !body.is_empty() => body,
                Ok(_) => {
                    return Err(ProviderError::InvalidResponse(
                        "Audio Speech upstream returned an empty audio response".to_string(),
                    ))
                }
                Err(err) => {
                    let class = if err.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Upstream
                    };
                    return Ok(SpeechOutcome::Transport {
                        class,
                        message: err.to_string(),
                    });
                }
            };
            let normalized_content_type =
                normalize_audio_speech_content_type(response_format, content_type.as_deref())
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
            return Ok(SpeechOutcome::Success {
                status,
                content_type: normalized_content_type,
                body: body_bytes,
            });
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Ok(SpeechOutcome::Transport {
                    class: ErrorClass::Upstream,
                    message: err.to_string(),
                });
            }
        };
        let body_text = std::str::from_utf8(&body).unwrap_or_default();
        let class = classify_http_status(status, body_text);
        Ok(SpeechOutcome::HttpError {
            status,
            body,
            class,
            retry_after,
        })
    }

    /// Execute a prepared Anthropic Messages request (`POST /v1/messages`).
    pub async fn messages(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
        streaming: bool,
    ) -> Result<ChatOutcome, ProviderError> {
        let url = messages_url(provider);
        self.send_chat_like(provider, secret, &url, prepared_body, streaming)
            .await
    }

    async fn send_chat_like(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        url: &str,
        prepared_body: &Value,
        streaming: bool,
    ) -> Result<ChatOutcome, ProviderError> {
        let headers = build_headers(provider, secret)?;
        let mut request = self.http.post(url).headers(headers).json(prepared_body);
        if !streaming {
            request = request.timeout(self.timeouts.total);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                let class = if err.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Upstream
                };
                return Ok(ChatOutcome::Transport {
                    class,
                    message: err.to_string(),
                });
            }
        };

        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);

        if response.status().is_success() {
            if streaming {
                let stream = response.bytes_stream();
                return Ok(ChatOutcome::Stream {
                    status,
                    content_type,
                    stream: Box::pin(stream),
                });
            }
            return match response.bytes().await {
                Ok(body) => Ok(ChatOutcome::Success {
                    status,
                    content_type,
                    body,
                }),
                Err(err) => {
                    let class = if err.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Upstream
                    };
                    Ok(ChatOutcome::Transport {
                        class,
                        message: err.to_string(),
                    })
                }
            };
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Ok(ChatOutcome::Transport {
                    class: ErrorClass::Upstream,
                    message: err.to_string(),
                });
            }
        };
        let body_text = String::from_utf8_lossy(&body);
        let class = classify_http_status(status, &body_text);
        Ok(ChatOutcome::HttpError {
            status,
            body,
            class,
            retry_after,
        })
    }

    async fn send_gemini(
        &self,
        provider: &Provider,
        secret: Option<&str>,
        prepared_body: &Value,
        streaming: bool,
    ) -> Result<ChatOutcome, ProviderError> {
        let input_estimate = openresponsor_protocol::openai::estimate_input_tokens(prepared_body);
        let model = prepared_body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidConfig("Gemini request is missing model".into())
            })?;
        let body = openai_to_gemini_request(prepared_body)
            .map_err(|err| ProviderError::InvalidConfig(err.to_string()))?;
        let url = gemini_generate_url(provider, model, streaming);
        let headers = build_headers(provider, secret)?;
        let mut request = self.http.post(url).headers(headers).json(&body);
        if !streaming {
            request = request.timeout(self.timeouts.total);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                let class = if err.is_timeout() {
                    ErrorClass::Timeout
                } else {
                    ErrorClass::Upstream
                };
                return Ok(ChatOutcome::Transport {
                    class,
                    message: err.to_string(),
                });
            }
        };

        let status = response.status().as_u16();
        if response.status().is_success() {
            if streaming {
                let upstream = response.bytes_stream();
                let stream = translate_gemini_stream(upstream, input_estimate, model.to_string());
                return Ok(ChatOutcome::Stream {
                    status,
                    content_type: Some("text/event-stream".to_string()),
                    stream,
                });
            }
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    let class = if err.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::Upstream
                    };
                    return Ok(ChatOutcome::Transport {
                        class,
                        message: err.to_string(),
                    });
                }
            };
            let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                ProviderError::InvalidResponse(format!("invalid Gemini response JSON: {err}"))
            })?;
            let converted = gemini_response_to_openai(&value, model, input_estimate)
                .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?;
            return Ok(ChatOutcome::Success {
                status,
                content_type: Some("application/json".to_string()),
                body: serde_json::to_vec(&converted)
                    .map(Bytes::from)
                    .map_err(|err| ProviderError::InvalidResponse(err.to_string()))?,
            });
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Ok(ChatOutcome::Transport {
                    class: ErrorClass::Upstream,
                    message: err.to_string(),
                });
            }
        };
        let body_text = String::from_utf8_lossy(&body);
        let class = classify_http_status(status, &body_text);
        Ok(ChatOutcome::HttpError {
            status,
            body,
            class,
            retry_after,
        })
    }
}

pub fn include_stream_usage(provider: &Provider) -> bool {
    provider.kind != ProviderKind::Ollama && !provider.kind.is_anthropic()
}

pub fn chat_completions_url(provider: &Provider) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(provider, "{deployment}", "chat/completions");
    }
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

fn chat_completions_url_for(provider: &Provider, deployment: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(provider, deployment, "chat/completions")
    } else {
        chat_completions_url(provider)
    }
}

pub fn messages_url(provider: &Provider) -> String {
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/messages") {
        base.to_string()
    } else {
        format!("{base}/messages")
    }
}

pub fn models_url(provider: &Provider) -> String {
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/models") {
        base.to_string()
    } else {
        format!("{base}/models")
    }
}

pub fn embeddings_url(provider: &Provider) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(provider, "{deployment}", "embeddings");
    }
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/embeddings") {
        base.to_string()
    } else {
        format!("{base}/embeddings")
    }
}

fn embeddings_url_for(provider: &Provider, deployment: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(provider, deployment, "embeddings")
    } else {
        embeddings_url(provider)
    }
}

pub fn images_url(provider: &Provider) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(provider, "{deployment}", "images/generations");
    }
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/images/generations") {
        base.to_string()
    } else {
        format!("{base}/images/generations")
    }
}

fn images_url_for(provider: &Provider, deployment: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(provider, deployment, "images/generations")
    } else {
        images_url(provider)
    }
}

pub fn image_edits_url(provider: &Provider) -> String {
    image_multipart_url(provider, "edit")
}

pub fn image_variations_url(provider: &Provider) -> String {
    image_multipart_url(provider, "variation")
}

fn image_multipart_url(provider: &Provider, operation: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(
            provider,
            "{deployment}",
            if operation == "edit" {
                "images/edits"
            } else {
                "images/variations"
            },
        );
    }
    let base = provider.base_url.trim_end_matches('/');
    let suffix = if operation == "edit" {
        "/images/edits"
    } else {
        "/images/variations"
    };
    if base.ends_with(suffix) {
        base.to_string()
    } else {
        format!("{base}{suffix}")
    }
}

fn image_multipart_url_for(provider: &Provider, deployment: &str, operation: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(
            provider,
            deployment,
            if operation == "edit" {
                "images/edits"
            } else {
                "images/variations"
            },
        )
    } else {
        image_multipart_url(provider, operation)
    }
}

pub fn audio_transcriptions_url(provider: &Provider) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(provider, "{deployment}", "audio/transcriptions");
    }
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/audio/transcriptions") {
        base.to_string()
    } else {
        format!("{base}/audio/transcriptions")
    }
}

fn audio_transcriptions_url_for(provider: &Provider, deployment: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(provider, deployment, "audio/transcriptions")
    } else {
        audio_transcriptions_url(provider)
    }
}

pub fn audio_speech_url(provider: &Provider) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        return azure_operation_url(provider, "{deployment}", "audio/speech");
    }
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/audio/speech") {
        base.to_string()
    } else {
        format!("{base}/audio/speech")
    }
}

fn audio_speech_url_for(provider: &Provider, deployment: &str) -> String {
    if provider.kind == ProviderKind::AzureOpenAi {
        azure_operation_url(provider, deployment, "audio/speech")
    } else {
        audio_speech_url(provider)
    }
}

fn azure_operation_url(provider: &Provider, deployment: &str, operation: &str) -> String {
    let base = provider.base_url.trim_end_matches('/');
    let base = base.strip_suffix("/openai").unwrap_or(base);
    let deployment = if deployment.is_empty() {
        "{deployment}".to_string()
    } else {
        escape_path_segment(deployment)
    };
    let api_version = provider
        .settings
        .api_version
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(AZURE_DEFAULT_API_VERSION);
    format!(
        "{base}/openai/deployments/{deployment}/{operation}?api-version={}",
        escape_query_value(api_version)
    )
}

fn escape_path_segment(value: &str) -> String {
    percent_encode(value, true)
}

fn escape_query_value(value: &str) -> String {
    percent_encode(value, false)
}

fn percent_encode(value: &str, allow_path_segment: bool) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        let safe = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (allow_path_segment && byte == b':');
        if safe {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

pub fn gemini_models_url(provider: &Provider) -> String {
    let base = provider.base_url.trim_end_matches('/');
    if base.ends_with("/models") {
        base.to_string()
    } else {
        format!("{base}/models")
    }
}

pub fn gemini_generate_url(provider: &Provider, model: &str, streaming: bool) -> String {
    let base = provider.base_url.trim_end_matches('/');
    let action = if streaming {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    if base.ends_with(":generateContent") || base.ends_with(":streamGenerateContent?alt=sse") {
        base.to_string()
    } else {
        format!("{base}/models/{model}:{action}")
    }
}

pub fn ollama_tags_url(provider: &Provider) -> String {
    let base = provider.base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    if root.ends_with("/api/tags") {
        root.to_string()
    } else {
        format!("{root}/api/tags")
    }
}

pub fn build_headers(
    provider: &Provider,
    secret: Option<&str>,
) -> Result<HeaderMap, ProviderError> {
    let mut headers = HeaderMap::new();
    match provider.auth_type {
        AuthType::None => {}
        AuthType::Bearer => {
            let secret = secret.ok_or_else(|| {
                ProviderError::InvalidConfig(format!(
                    "provider '{}' requires a credential for bearer auth",
                    provider.name
                ))
            })?;
            let value = HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| {
                ProviderError::InvalidConfig(
                    "credential contains invalid header characters".to_string(),
                )
            })?;
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        AuthType::Header => {
            let secret = secret.ok_or_else(|| {
                ProviderError::InvalidConfig(format!(
                    "provider '{}' requires a credential for header auth",
                    provider.name
                ))
            })?;
            let header_name = provider.auth_header.as_deref().unwrap_or_else(|| {
                if provider.kind == ProviderKind::Gemini {
                    "x-goog-api-key"
                } else if provider.kind == ProviderKind::AzureOpenAi {
                    "api-key"
                } else {
                    "x-api-key"
                }
            });
            let name = HeaderName::from_bytes(header_name.as_bytes()).map_err(|_| {
                ProviderError::InvalidConfig(format!("invalid auth header name '{header_name}'"))
            })?;
            let value = HeaderValue::from_str(secret).map_err(|_| {
                ProviderError::InvalidConfig(
                    "credential contains invalid header characters".to_string(),
                )
            })?;
            headers.insert(name, value);
        }
    }
    if provider.kind.is_anthropic() {
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static("2023-06-01"),
        );
    }
    for (name, value) in &provider.settings.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            ProviderError::InvalidConfig(format!("invalid extra header name '{name}'"))
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|_| {
            ProviderError::InvalidConfig(format!("invalid value for extra header '{name}'"))
        })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

fn translate_gemini_stream<S>(upstream: S, input_estimate: i64, model: String) -> ByteStream
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    Box::pin(async_stream::stream! {
        let mut parser = SseParser::new();
        let mut translator = GeminiToOpenAiStream::new(input_estimate, &model);
        futures_util::pin_mut!(upstream);
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(bytes) => {
                    let events = match parser.feed(&bytes) {
                        Ok(events) => events,
                        Err(_) => break,
                    };
                    for event in events {
                        for frame in translator.on_event(&event) {
                            yield Ok(Bytes::from(frame));
                        }
                    }
                }
                Err(err) => {
                    yield Err(err);
                    return;
                }
            }
        }
        if let Ok(events) = parser.finish() {
            for event in events {
                for frame in translator.on_event(&event) {
                    yield Ok(Bytes::from(frame));
                }
            }
        }
        for frame in translator.finish() {
            yield Ok(Bytes::from(frame));
        }
    })
}

fn parse_retry_after(value: &HeaderValue) -> Option<Duration> {
    let text = value.to_str().ok()?.trim();
    let seconds = text.parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds.min(3600)))
}

fn summarize_error_body(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let compact = text.trim().replace('\n', " ");
    compact.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use openresponsor_core::ProviderSettings;
    use std::collections::BTreeMap;

    fn provider(kind: ProviderKind, base_url: &str) -> Provider {
        let ts = Utc::now();
        Provider {
            id: "id".to_string(),
            name: "test".to_string(),
            kind,
            display_name: None,
            base_url: base_url.to_string(),
            auth_type: AuthType::Bearer,
            auth_header: None,
            settings: ProviderSettings::default(),
            enabled: true,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[test]
    fn builds_chat_and_models_urls() {
        let p = provider(ProviderKind::OpenAi, "https://api.openai.com/v1/");
        assert_eq!(
            chat_completions_url(&p),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(models_url(&p), "https://api.openai.com/v1/models");
        assert_eq!(embeddings_url(&p), "https://api.openai.com/v1/embeddings");
        assert_eq!(
            images_url(&p),
            "https://api.openai.com/v1/images/generations"
        );
        assert_eq!(
            image_edits_url(&p),
            "https://api.openai.com/v1/images/edits"
        );
        assert_eq!(
            image_variations_url(&p),
            "https://api.openai.com/v1/images/variations"
        );
        assert_eq!(
            audio_transcriptions_url(&p),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            audio_speech_url(&p),
            "https://api.openai.com/v1/audio/speech"
        );

        let p = provider(ProviderKind::Ollama, "http://localhost:11434/v1");
        assert_eq!(ollama_tags_url(&p), "http://localhost:11434/api/tags");
        assert_eq!(
            chat_completions_url(&p),
            "http://localhost:11434/v1/chat/completions"
        );

        let p = provider(ProviderKind::Anthropic, "https://api.anthropic.com/v1/");
        assert_eq!(messages_url(&p), "https://api.anthropic.com/v1/messages");
        assert_eq!(models_url(&p), "https://api.anthropic.com/v1/models");
    }

    #[test]
    fn anthropic_headers_include_version_and_api_key() {
        let mut p = provider(ProviderKind::Anthropic, "https://api.anthropic.com/v1");
        p.auth_type = AuthType::Header;
        p.auth_header = Some("x-api-key".to_string());
        let headers = build_headers(&p, Some("sk-ant-test")).expect("headers");
        assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-test");
        assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
    }

    #[test]
    fn bearer_header_is_added() {
        let p = provider(ProviderKind::OpenAi, "https://example.test/v1");
        let headers = build_headers(&p, Some("sk-test")).expect("headers");
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            "Bearer sk-test"
        );
    }

    #[test]
    fn custom_header_auth_and_extra_headers() {
        let mut p = provider(ProviderKind::OpenAiCompatible, "https://example.test/v1");
        p.auth_type = AuthType::Header;
        p.auth_header = Some("api-key".to_string());
        let mut extra = BTreeMap::new();
        extra.insert(
            "HTTP-Referer".to_string(),
            "https://app.example".to_string(),
        );
        p.settings.headers = extra;
        let headers = build_headers(&p, Some("secret")).expect("headers");
        assert_eq!(headers.get("api-key").unwrap(), "secret");
        assert_eq!(headers.get("http-referer").unwrap(), "https://app.example");
    }

    #[test]
    fn missing_secret_for_bearer_is_config_error() {
        let p = provider(ProviderKind::OpenAi, "https://example.test/v1");
        let err = build_headers(&p, None).expect_err("must require secret");
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
    }

    #[test]
    fn no_auth_needs_no_secret() {
        let mut p = provider(ProviderKind::Ollama, "http://localhost:11434/v1");
        p.auth_type = AuthType::None;
        let headers = build_headers(&p, None).expect("headers");
        assert!(headers.is_empty());
    }

    #[test]
    fn azure_urls_use_deployment_and_api_version() {
        let mut p = provider(
            ProviderKind::AzureOpenAi,
            "https://resource.openai.azure.com",
        );
        p.auth_type = AuthType::Header;
        p.auth_header = Some("api-key".to_string());
        p.settings.api_version = Some("2024-06-01 preview".to_string());

        assert_eq!(
            chat_completions_url_for(&p, "gpt 4o/prod"),
            "https://resource.openai.azure.com/openai/deployments/gpt%204o%2Fprod/chat/completions?api-version=2024-06-01%20preview"
        );
        assert_eq!(
            embeddings_url_for(&p, "embed-prod"),
            "https://resource.openai.azure.com/openai/deployments/embed-prod/embeddings?api-version=2024-06-01%20preview"
        );
        assert_eq!(
            audio_speech_url_for(&p, "tts-prod"),
            "https://resource.openai.azure.com/openai/deployments/tts-prod/audio/speech?api-version=2024-06-01%20preview"
        );
    }

    #[test]
    fn azure_defaults_to_api_key_header_and_api_version() {
        let mut p = provider(
            ProviderKind::AzureOpenAi,
            "https://resource.openai.azure.com/openai/",
        );
        p.auth_type = AuthType::Header;
        p.auth_header = None;
        let headers = build_headers(&p, Some("azure-secret")).expect("headers");
        assert_eq!(headers.get("api-key").unwrap(), "azure-secret");
        assert_eq!(
            chat_completions_url_for(&p, "deployment"),
            "https://resource.openai.azure.com/openai/deployments/deployment/chat/completions?api-version=2024-02-01"
        );
    }

    #[tokio::test]
    async fn azure_model_discovery_returns_stable_unsupported_error() {
        let client = ProviderClient::new(UpstreamTimeouts::default()).expect("client");
        let p = provider(
            ProviderKind::AzureOpenAi,
            "https://resource.openai.azure.com",
        );
        let err = client
            .list_models(&p, Some("azure-secret"))
            .await
            .expect_err("Azure discovery must be explicit");
        assert_eq!(
            err.to_string(),
            "operation is not supported: Azure OpenAI model discovery is not available; add each deployment manually with its deployment name as the upstream model id"
        );
    }

    #[test]
    fn retry_after_is_parsed_and_capped() {
        let value = HeaderValue::from_static("12");
        assert_eq!(parse_retry_after(&value), Some(Duration::from_secs(12)));
        let value = HeaderValue::from_static("999999");
        assert_eq!(parse_retry_after(&value), Some(Duration::from_secs(3600)));
        let value = HeaderValue::from_static("not-a-number");
        assert_eq!(parse_retry_after(&value), None);
    }
}
