use openresponsor_core::{ErrorClass, TokenUsage};
use serde_json::{json, Value};

use crate::sse::SseEvent;

/// Build an Anthropic-compatible error envelope.
pub fn error_body(message: impl AsRef<str>, error_type: &str) -> Value {
    json!({
        "type": "error",
        "error": {
            "type": error_type,
            "message": message.as_ref(),
        }
    })
}

/// Map an internal error class to an Anthropic-compatible HTTP status and JSON body.
pub fn error_response(class: ErrorClass, message: impl AsRef<str>) -> (u16, Value) {
    let (status, error_type) = match class {
        ErrorClass::Auth => (401, "authentication_error"),
        ErrorClass::RateLimit => (429, "rate_limit_error"),
        ErrorClass::Quota => (429, "rate_limit_error"),
        ErrorClass::Timeout => (504, "api_error"),
        ErrorClass::BadRequest => (400, "invalid_request_error"),
        ErrorClass::ContextLength => (400, "invalid_request_error"),
        ErrorClass::NotFound => (404, "not_found_error"),
        ErrorClass::Upstream => (502, "api_error"),
        ErrorClass::Cancelled => (499, "api_error"),
        ErrorClass::Internal => (500, "api_error"),
        ErrorClass::Other => (500, "api_error"),
    };
    (status, error_body(message, error_type))
}

fn usage_total_input(usage: &Value) -> Option<(i64, i64)> {
    let base = usage.get("input_tokens").and_then(Value::as_i64);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    match base {
        Some(input) => Some((input + cache_creation + cache_read, cache_read)),
        None if cache_record_present(usage) => Some((cache_creation + cache_read, cache_read)),
        None => None,
    }
}

fn cache_record_present(usage: &Value) -> bool {
    usage.get("cache_creation_input_tokens").is_some()
        || usage.get("cache_read_input_tokens").is_some()
}

/// Extract usage from a non-streaming Anthropic Messages response.
///
/// Anthropic reports `input_tokens` excluding cache tokens. OpenResponsor normalizes this to
/// total input tokens with `cached_input_tokens` holding cache reads.
pub fn extract_usage_from_message(response: &Value) -> Option<TokenUsage> {
    let usage = response.get("usage")?;
    let (input_tokens, cached_input_tokens) = usage_total_input(usage)?;
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        reasoning_tokens: 0,
        estimated: false,
    })
}

/// Extract assistant text from a non-streaming Anthropic response (for fallback estimates).
pub fn extract_text_from_message(response: &Value) -> String {
    let mut text = String::new();
    if let Some(blocks) = response.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(value) = block.get("text").and_then(Value::as_str) {
                    text.push_str(value);
                }
            }
        }
    }
    text
}

/// Rough token estimate for Anthropic prompt payloads when usage is missing.
pub fn estimate_input_tokens(request: &Value) -> i64 {
    let mut text = String::new();
    for key in ["system", "messages", "tools"] {
        if let Some(value) = request.get(key) {
            if let Ok(serialized) = serde_json::to_string(value) {
                text.push_str(&serialized);
            }
        }
    }
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4) as i64
    }
}

/// Non-streaming Anthropic fallback usage estimate when the upstream omits usage.
pub fn estimate_non_stream_usage(request: &Value, response: &Value) -> TokenUsage {
    if let Some(usage) = extract_usage_from_message(response) {
        return usage;
    }
    let output_chars = extract_text_from_message(response).chars().count();
    TokenUsage {
        input_tokens: estimate_input_tokens(request),
        output_tokens: output_chars.div_ceil(4) as i64,
        cached_input_tokens: 0,
        reasoning_tokens: 0,
        estimated: true,
    }
}

/// Tracks usage from Anthropic SSE events (`message_start` + `message_delta`).
#[derive(Debug, Clone, Default)]
pub struct AnthropicUsageTracker {
    input_tokens: i64,
    cached_input_tokens: i64,
    output_tokens: i64,
    got_input: bool,
    got_output: bool,
    output_chars: usize,
    saw_stop: bool,
    saw_error: bool,
}

impl AnthropicUsageTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn consume_event(&mut self, event: &SseEvent) {
        let data = event.data.trim();
        if data.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        self.consume_json(&value);
    }

    pub fn consume_json(&mut self, value: &Value) {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    if let Some((input, cached)) = usage_total_input(usage) {
                        self.input_tokens = input;
                        self.cached_input_tokens = cached;
                        self.got_input = true;
                    }
                    if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                        if output > 0 {
                            self.output_tokens = output;
                            self.got_output = true;
                        }
                    }
                }
            }
            "content_block_delta" => {
                if let Some(delta) = value.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                self.output_chars += text.chars().count();
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(text) = delta.get("partial_json").and_then(Value::as_str) {
                                self.output_chars += text.chars().count();
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(usage) = value.get("usage") {
                    if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                        self.output_tokens = output;
                        self.got_output = true;
                    }
                    if let Some(input) = usage.get("input_tokens").and_then(Value::as_i64) {
                        let cache_creation = usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let cache_read = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        self.input_tokens = input + cache_creation + cache_read;
                        self.cached_input_tokens = cache_read;
                        self.got_input = true;
                    }
                }
            }
            "message_stop" => self.saw_stop = true,
            "error" => self.saw_error = true,
            _ => {}
        }
    }

    pub fn usage(&self, input_estimate: i64) -> TokenUsage {
        if self.got_input || self.got_output {
            return TokenUsage {
                input_tokens: if self.got_input {
                    self.input_tokens
                } else {
                    input_estimate
                },
                output_tokens: self.output_tokens,
                cached_input_tokens: self.cached_input_tokens,
                reasoning_tokens: 0,
                estimated: !(self.got_input && self.got_output),
            };
        }
        TokenUsage {
            input_tokens: input_estimate,
            output_tokens: (self.output_chars.div_ceil(4)) as i64,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            estimated: true,
        }
    }

    pub fn saw_stop(&self) -> bool {
        self.saw_stop
    }

    pub fn saw_error(&self) -> bool {
        self.saw_error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_errors_to_anthropic_format() {
        let (status, body) = error_response(ErrorClass::Auth, "bad key");
        assert_eq!(status, 401);
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "authentication_error");
        let (status, body) = error_response(ErrorClass::ContextLength, "too long");
        assert_eq!(status, 400);
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[test]
    fn extracts_usage_including_cache_tokens() {
        let response = json!({
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 3,
                "cache_read_input_tokens": 4,
                "output_tokens": 7
            }
        });
        let usage = extract_usage_from_message(&response).expect("usage");
        assert_eq!(usage.input_tokens, 17);
        assert_eq!(usage.cached_input_tokens, 4);
        assert_eq!(usage.output_tokens, 7);
        assert!(!usage.estimated);
    }

    #[test]
    fn tracker_reads_message_start_and_delta() {
        let mut tracker = AnthropicUsageTracker::new();
        tracker.consume_json(&json!({
            "type": "message_start",
            "message": {"usage": {"input_tokens": 10, "cache_read_input_tokens": 2, "output_tokens": 1}}
        }));
        tracker.consume_json(&json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 22}
        }));
        let usage = tracker.usage(999);
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cached_input_tokens, 2);
        assert_eq!(usage.output_tokens, 22);
        assert!(!usage.estimated);
    }

    #[test]
    fn tracker_falls_back_to_estimates() {
        let mut tracker = AnthropicUsageTracker::new();
        tracker.consume_json(&json!({
            "type": "content_block_delta",
            "delta": {"type": "text_delta", "text": "abcdefgh"}
        }));
        let usage = tracker.usage(12);
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 2);
        assert!(usage.estimated);
    }
}
