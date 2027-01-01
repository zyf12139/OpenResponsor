use axum::response::Response;
use openresponsor_core::ErrorClass;
use openresponsor_protocol::{anthropic, openai};
use serde_json::Value;

use crate::json_response;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngressProtocol {
    OpenAiChat,
    OpenAiResponses,
    OpenAiEmbeddings,
    OpenAiImages,
    OpenAiImageEdits,
    OpenAiImageVariations,
    OpenAiAudioTranscriptions,
    OpenAiAudioSpeech,
    AnthropicMessages,
}

impl IngressProtocol {
    pub(crate) fn endpoint(&self) -> &'static str {
        match self {
            Self::OpenAiChat => "/v1/chat/completions",
            Self::OpenAiResponses => "/v1/responses",
            Self::OpenAiEmbeddings => "/v1/embeddings",
            Self::OpenAiImages => "/v1/images/generations",
            Self::OpenAiImageEdits => "/v1/images/edits",
            Self::OpenAiImageVariations => "/v1/images/variations",
            Self::OpenAiAudioTranscriptions => "/v1/audio/transcriptions",
            Self::OpenAiAudioSpeech => "/v1/audio/speech",
            Self::AnthropicMessages => "/v1/messages",
        }
    }
}

#[derive(Debug)]
pub(crate) struct ApiFailure {
    pub status: u16,
    pub body: Value,
    pub error_code: String,
    pub class: ErrorClass,
    pub retry_after: Option<u64>,
}

pub(crate) fn class_from_status(status: u16) -> ErrorClass {
    match status {
        401 | 403 => ErrorClass::Auth,
        429 => ErrorClass::RateLimit,
        400 | 409 | 422 => ErrorClass::BadRequest,
        404 => ErrorClass::NotFound,
        408 | 504 => ErrorClass::Timeout,
        500 => ErrorClass::Internal,
        502 | 503 | 529 => ErrorClass::Upstream,
        _ => ErrorClass::Other,
    }
}

impl ApiFailure {
    pub fn from_class(
        protocol: IngressProtocol,
        class: ErrorClass,
        message: impl AsRef<str>,
    ) -> Self {
        let (status, body) = match protocol {
            IngressProtocol::OpenAiChat
            | IngressProtocol::OpenAiResponses
            | IngressProtocol::OpenAiEmbeddings
            | IngressProtocol::OpenAiImages
            | IngressProtocol::OpenAiImageEdits
            | IngressProtocol::OpenAiImageVariations
            | IngressProtocol::OpenAiAudioTranscriptions
            | IngressProtocol::OpenAiAudioSpeech => openai::error_response(class, message),
            IngressProtocol::AnthropicMessages => anthropic::error_response(class, message),
        };
        let error_code = match protocol {
            IngressProtocol::OpenAiChat
            | IngressProtocol::OpenAiResponses
            | IngressProtocol::OpenAiEmbeddings
            | IngressProtocol::OpenAiImages
            | IngressProtocol::OpenAiImageEdits
            | IngressProtocol::OpenAiImageVariations
            | IngressProtocol::OpenAiAudioTranscriptions
            | IngressProtocol::OpenAiAudioSpeech => body
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
            IngressProtocol::AnthropicMessages => body
                .pointer("/error/type")
                .and_then(Value::as_str)
                .unwrap_or("api_error")
                .to_string(),
        };
        Self {
            status,
            body,
            error_code,
            class,
            retry_after: None,
        }
    }

    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub fn custom(
        protocol: IngressProtocol,
        status: u16,
        error_type: &str,
        code: &str,
        message: impl AsRef<str>,
    ) -> Self {
        let body = match protocol {
            IngressProtocol::OpenAiChat
            | IngressProtocol::OpenAiResponses
            | IngressProtocol::OpenAiEmbeddings
            | IngressProtocol::OpenAiImages
            | IngressProtocol::OpenAiImageEdits
            | IngressProtocol::OpenAiImageVariations
            | IngressProtocol::OpenAiAudioTranscriptions => {
                openai::error_body(message, error_type, Some(code))
            }
            IngressProtocol::OpenAiAudioSpeech => {
                openai::error_body(message, error_type, Some(code))
            }
            IngressProtocol::AnthropicMessages => anthropic::error_body(message, error_type),
        };
        Self {
            status,
            body,
            error_code: code.to_string(),
            class: class_from_status(status),
            retry_after: None,
        }
    }

    pub fn internal(protocol: IngressProtocol, message: impl AsRef<str>) -> Self {
        Self::from_class(protocol, ErrorClass::Internal, message)
    }

    pub fn into_response(self) -> Response {
        let mut response = json_response(self.status, &self.body);
        if let Some(seconds) = self.retry_after {
            if let Ok(value) = axum::http::HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert("retry-after", value);
            }
        }
        response
    }
}
