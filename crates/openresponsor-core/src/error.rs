use serde::{Deserialize, Serialize};

/// Stable classification of request failures used for routing and observability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    Auth,
    RateLimit,
    Quota,
    Timeout,
    BadRequest,
    NotFound,
    ContextLength,
    Upstream,
    Cancelled,
    Internal,
    Other,
}

impl ErrorClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::Quota => "quota",
            Self::Timeout => "timeout",
            Self::BadRequest => "bad_request",
            Self::NotFound => "not_found",
            Self::ContextLength => "context_length",
            Self::Upstream => "upstream",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
            Self::Other => "other",
        }
    }

    /// Whether another credential for the same model may succeed.
    pub fn retryable_with_another_credential(&self) -> bool {
        matches!(
            self,
            Self::Auth | Self::RateLimit | Self::Timeout | Self::Upstream
        )
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Auth => 401,
            Self::RateLimit | Self::Quota => 429,
            Self::Timeout => 504,
            Self::BadRequest | Self::ContextLength => 400,
            Self::NotFound => 404,
            Self::Upstream => 502,
            Self::Cancelled => 499,
            Self::Internal | Self::Other => 500,
        }
    }
}

/// Classify an upstream HTTP error status into a stable error class.
pub fn classify_http_status(status: u16, body: &str) -> ErrorClass {
    match status {
        401 | 403 => ErrorClass::Auth,
        429 => ErrorClass::RateLimit,
        408 => ErrorClass::Timeout,
        404 => ErrorClass::NotFound,
        400 => {
            let lower = body.to_ascii_lowercase();
            if lower.contains("context_length_exceeded")
                || lower.contains("context length")
                || lower.contains("maximum context")
                || lower.contains("too many tokens")
                || lower.contains("prompt is too long")
            {
                ErrorClass::ContextLength
            } else {
                ErrorClass::BadRequest
            }
        }
        409 | 422 => ErrorClass::BadRequest,
        500..=599 => ErrorClass::Upstream,
        _ => ErrorClass::Other,
    }
}
