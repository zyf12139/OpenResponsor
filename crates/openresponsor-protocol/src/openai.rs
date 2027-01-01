use openresponsor_core::{ErrorClass, TokenUsage};
use serde_json::{json, Value};

use crate::sse::SseEvent;

/// Build an OpenAI-compatible error envelope.
pub fn error_body(message: impl AsRef<str>, error_type: &str, code: Option<&str>) -> Value {
    json!({
        "error": {
            "message": message.as_ref(),
            "type": error_type,
            "param": null,
            "code": code,
        }
    })
}

/// Map an internal error class to an OpenAI-compatible HTTP status and JSON body.
pub fn error_response(class: ErrorClass, message: impl AsRef<str>) -> (u16, Value) {
    let (status, error_type, code) = match class {
        ErrorClass::Auth => (401, "authentication_error", "invalid_api_key"),
        ErrorClass::RateLimit => (429, "rate_limit_error", "rate_limit_exceeded"),
        ErrorClass::Quota => (429, "insufficient_quota", "quota_exceeded"),
        ErrorClass::Timeout => (504, "server_error", "upstream_timeout"),
        ErrorClass::BadRequest => (400, "invalid_request_error", "invalid_request"),
        ErrorClass::ContextLength => (400, "invalid_request_error", "context_length_exceeded"),
        ErrorClass::NotFound => (404, "invalid_request_error", "model_not_found"),
        ErrorClass::Upstream => (502, "server_error", "upstream_error"),
        ErrorClass::Cancelled => (499, "server_error", "client_cancelled"),
        ErrorClass::Internal => (500, "server_error", "internal_error"),
        ErrorClass::Other => (500, "server_error", "error"),
    };
    (status, error_body(message, error_type, Some(code)))
}

pub fn is_streaming_request(body: &Value) -> bool {
    body.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

pub fn request_model(body: &Value) -> Option<&str> {
    body.get("model").and_then(Value::as_str)
}

/// Return a copy of the request targeting the upstream model, preserving unknown fields.
///
/// When `include_stream_usage` is set and the request is streaming, `stream_options.include_usage`
/// is forced to `true` so usage can be extracted from the final SSE chunk.
pub fn prepare_chat_request(
    original: &Value,
    upstream_model: &str,
    streaming: bool,
    include_stream_usage: bool,
) -> Value {
    let mut body = original.clone();
    let Some(object) = body.as_object_mut() else {
        return body;
    };
    object.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );
    if streaming && include_stream_usage {
        match object
            .entry("stream_options".to_string())
            .or_insert_with(|| json!({}))
        {
            Value::Object(options) => {
                options.insert("include_usage".to_string(), Value::Bool(true));
            }
            other => {
                *other = json!({ "include_usage": true });
            }
        }
    }
    body
}

fn parse_usage_object(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    let input = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if input == 0 && output == 0 {
        return None;
    }
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_i64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_i64))
        .unwrap_or(0);
    let reasoning = usage
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some(TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        reasoning_tokens: reasoning,
        estimated: false,
    })
}

/// Extract usage from a non-streaming chat completion response.
pub fn extract_usage_from_response(response: &Value) -> Option<TokenUsage> {
    response.get("usage").and_then(parse_usage_object)
}

/// Extract usage from a streaming chunk, if present.
pub fn extract_usage_from_chunk(chunk: &Value) -> Option<TokenUsage> {
    chunk.get("usage").and_then(parse_usage_object)
}

/// Extract assistant text from a non-streaming response for fallback estimation.
pub fn extract_message_text(response: &Value) -> String {
    let mut text = String::new();
    if let Some(choices) = response.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(content) = choice.pointer("/message/content") {
                append_content(content, &mut text);
            }
        }
    }
    text
}

/// Extract delta text from a streaming chunk for fallback estimation.
pub fn extract_delta_text(chunk: &Value) -> String {
    let mut text = String::new();
    if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(content) = choice.pointer("/delta/content") {
                append_content(content, &mut text);
            }
        }
    }
    text
}

fn append_content(content: &Value, out: &mut String) {
    match content {
        Value::String(s) => out.push_str(s),
        Value::Array(parts) => {
            for part in parts {
                if let Some(s) = part.get("text").and_then(Value::as_str) {
                    out.push_str(s);
                }
            }
        }
        _ => {}
    }
}

/// Rough token estimate (about 4 characters per token) for fallback accounting.
pub fn estimate_tokens_from_text(text: &str) -> i64 {
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4) as i64
    }
}

/// Estimate input tokens from the prompt-bearing fields of a chat request.
pub fn estimate_input_tokens(request: &Value) -> i64 {
    let mut text = String::new();
    for key in ["messages", "tools"] {
        if let Some(value) = request.get(key) {
            if let Ok(serialized) = serde_json::to_string(value) {
                text.push_str(&serialized);
            }
        }
    }
    estimate_tokens_from_text(&text)
}

/// Accumulates usage and fallback text estimates across a streaming response.
#[derive(Debug, Clone)]
pub struct UsageAccumulator {
    usage: Option<TokenUsage>,
    input_estimate: i64,
    output_chars: usize,
    pub saw_done: bool,
}

impl UsageAccumulator {
    pub fn new(input_estimate: i64) -> Self {
        Self {
            usage: None,
            input_estimate,
            output_chars: 0,
            saw_done: false,
        }
    }

    pub fn consume_event(&mut self, event: &SseEvent) {
        let data = event.data.trim();
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.saw_done = true;
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return;
        };
        self.consume_chunk(&chunk);
    }

    /// Record usage or delta text from an already parsed streaming chunk.
    pub fn consume_chunk(&mut self, chunk: &Value) {
        if let Some(usage) = extract_usage_from_chunk(chunk) {
            self.usage = Some(usage);
        }
        self.output_chars += extract_delta_text(chunk).chars().count();
    }

    pub fn mark_done(&mut self) {
        self.saw_done = true;
    }

    /// Current usage (upstream usage if seen, otherwise an estimate).
    pub fn current_usage(&self) -> TokenUsage {
        self.clone().finalize()
    }

    pub fn finalize(self) -> TokenUsage {
        if let Some(usage) = self.usage {
            return usage;
        }
        TokenUsage {
            input_tokens: self.input_estimate,
            output_tokens: (self.output_chars.div_ceil(4)) as i64,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            estimated: true,
        }
    }
}

/// Non-streaming fallback usage estimate when the upstream omits usage.
pub fn estimate_non_stream_usage(request: &Value, response: &Value) -> TokenUsage {
    if let Some(usage) = extract_usage_from_response(response) {
        return usage;
    }
    TokenUsage {
        input_tokens: estimate_input_tokens(request),
        output_tokens: estimate_tokens_from_text(&extract_message_text(response)),
        cached_input_tokens: 0,
        reasoning_tokens: 0,
        estimated: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_request_preserves_unknown_fields_and_injects_usage_option() {
        let original = json!({
            "model": "provider/old",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "custom_vendor_field": {"keep": true}
        });
        let prepared = prepare_chat_request(&original, "upstream-model", true, true);
        assert_eq!(prepared["model"], "upstream-model");
        assert_eq!(prepared["stream_options"]["include_usage"], true);
        assert_eq!(prepared["custom_vendor_field"]["keep"], true);
        assert_eq!(original["model"], "provider/old");
    }

    #[test]
    fn prepare_request_skips_usage_option_when_not_streaming() {
        let original = json!({"model": "x", "stream": false});
        let prepared = prepare_chat_request(&original, "up", false, true);
        assert!(prepared.get("stream_options").is_none());
    }

    #[test]
    fn extracts_usage_details() {
        let response = json!({
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "prompt_tokens_details": {"cached_tokens": 4},
                "completion_tokens_details": {"reasoning_tokens": 2}
            }
        });
        let usage = extract_usage_from_response(&response).expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_input_tokens, 4);
        assert_eq!(usage.reasoning_tokens, 2);
        assert!(!usage.estimated);
    }

    #[test]
    fn accumulator_prefers_upstream_usage() {
        let mut acc = UsageAccumulator::new(100);
        acc.consume_event(&SseEvent {
            data: json!({"choices": [{"delta": {"content": "hello"}}]}).to_string(),
            ..Default::default()
        });
        acc.consume_event(&SseEvent {
            data: json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}})
                .to_string(),
            ..Default::default()
        });
        acc.consume_event(&SseEvent {
            data: "[DONE]".to_string(),
            ..Default::default()
        });
        assert!(acc.saw_done);
        let usage = acc.finalize();
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.output_tokens, 3);
        assert!(!usage.estimated);
    }

    #[test]
    fn accumulator_estimates_when_usage_missing() {
        let mut acc = UsageAccumulator::new(12);
        acc.consume_event(&SseEvent {
            data: json!({"choices": [{"delta": {"content": "abcdefgh"}}]}).to_string(),
            ..Default::default()
        });
        let usage = acc.finalize();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 2);
        assert!(usage.estimated);
    }

    #[test]
    fn non_stream_estimate_uses_response_text() {
        let request = json!({"messages": [{"role": "user", "content": "hello world!"}]});
        let response =
            json!({"choices": [{"message": {"role": "assistant", "content": "abcdefgh"}}]});
        let usage = estimate_non_stream_usage(&request, &response);
        assert!(usage.estimated);
        assert_eq!(usage.output_tokens, 2);
        assert!(usage.input_tokens > 0);
    }

    #[test]
    fn error_response_maps_classes() {
        let (status, body) = error_response(ErrorClass::ContextLength, "too long");
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "context_length_exceeded");
        let (status, body) = error_response(ErrorClass::Auth, "bad key");
        assert_eq!(status, 401);
        assert_eq!(body["error"]["type"], "authentication_error");
    }
}
