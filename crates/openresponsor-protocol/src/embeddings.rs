use openresponsor_core::TokenUsage;
use serde_json::{json, Map, Value};

use crate::convert::ConversionError;

fn conversion_error(message: impl Into<String>) -> ConversionError {
    ConversionError(message.into())
}

fn validate_input(value: &Value) -> Result<Value, ConversionError> {
    match value {
        Value::String(text) if !text.is_empty() => Ok(value.clone()),
        Value::String(_) => Err(conversion_error("'input' must not be empty")),
        Value::Array(items) if items.is_empty() => {
            Err(conversion_error("'input' array must not be empty"))
        }
        Value::Array(items) if items.iter().all(Value::is_string) => Ok(value.clone()),
        Value::Array(_) => Err(conversion_error(
            "'input' must be a string or an array of strings",
        )),
        _ => Err(conversion_error(
            "'input' must be a string or an array of strings",
        )),
    }
}

/// Validate and retarget an OpenAI Embeddings request for an upstream model.
///
/// Embeddings requests are intentionally strict so fields from another API are not silently
/// dropped before reaching an OpenAI-compatible provider.
pub fn prepare_embeddings_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let object = original
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    let supported = ["model", "input", "encoding_format", "dimensions", "user"];
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Embeddings API field(s): {}",
            unsupported.join(", ")
        )));
    }

    let input = object
        .get("input")
        .ok_or_else(|| conversion_error("'input' is required"))?;
    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );
    request.insert("input".to_string(), validate_input(input)?);

    if let Some(format) = object.get("encoding_format") {
        let format = format
            .as_str()
            .ok_or_else(|| conversion_error("'encoding_format' must be a string"))?;
        if !matches!(format, "float" | "base64") {
            return Err(conversion_error(
                "'encoding_format' must be 'float' or 'base64'",
            ));
        }
        request.insert(
            "encoding_format".to_string(),
            Value::String(format.to_string()),
        );
    }
    if let Some(dimensions) = object.get("dimensions") {
        let dimensions = dimensions
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| conversion_error("'dimensions' must be a positive integer"))?;
        request.insert("dimensions".to_string(), json!(dimensions));
    }
    if let Some(user) = object.get("user") {
        let user = user
            .as_str()
            .ok_or_else(|| conversion_error("'user' must be a string"))?;
        request.insert("user".to_string(), Value::String(user.to_string()));
    }
    Ok(Value::Object(request))
}

/// Approximate embedding input token usage when an upstream omits usage metadata.
pub fn estimate_embedding_tokens(request: &Value) -> i64 {
    let chars = match request.get("input") {
        Some(Value::String(text)) => text.chars().count(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|text| text.chars().count())
            .sum(),
        _ => 0,
    };
    chars.div_ceil(4) as i64
}

pub fn embedding_usage_from_response(response: &Value, input_estimate: i64) -> TokenUsage {
    let usage = response.get("usage");
    let input_from_response = usage.and_then(|value| {
        value
            .get("prompt_tokens")
            .or_else(|| value.get("input_tokens"))
            .and_then(Value::as_i64)
    });
    let total_from_response =
        usage.and_then(|value| value.get("total_tokens").and_then(Value::as_i64));
    let input = input_from_response.unwrap_or(input_estimate);
    let total = total_from_response.unwrap_or(input);
    TokenUsage {
        input_tokens: input,
        output_tokens: total.saturating_sub(input).max(0),
        cached_input_tokens: 0,
        reasoning_tokens: 0,
        estimated: input_from_response.is_none() || total_from_response.is_none(),
    }
}

/// Ensure an OpenAI Embeddings envelope has a usage object for downstream clients.
pub fn normalize_embeddings_response(
    response: &Value,
    input_estimate: i64,
) -> Result<Value, ConversionError> {
    let object = response
        .as_object()
        .ok_or_else(|| conversion_error("upstream embeddings response must be an object"))?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            conversion_error("upstream embeddings response must include a 'data' array")
        })?;
    if data.is_empty() {
        return Err(conversion_error(
            "upstream embeddings response returned an empty 'data' array",
        ));
    }

    let mut normalized = object.clone();
    normalized
        .entry("object".to_string())
        .or_insert_with(|| Value::String("list".to_string()));
    let usage = embedding_usage_from_response(response, input_estimate);
    match normalized.get_mut("usage") {
        Some(Value::Object(existing)) => {
            existing
                .entry("prompt_tokens".to_string())
                .or_insert_with(|| json!(usage.input_tokens));
            existing
                .entry("total_tokens".to_string())
                .or_insert_with(|| json!(usage.input_tokens + usage.output_tokens));
        }
        _ => {
            normalized.insert(
                "usage".to_string(),
                json!({
                    "prompt_tokens": usage.input_tokens,
                    "total_tokens": usage.input_tokens + usage.output_tokens
                }),
            );
        }
    }
    Ok(Value::Object(normalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_string_and_array_inputs() {
        let request = json!({
            "model": "text-embedding-3-small",
            "input": ["hello", "world"],
            "encoding_format": "base64",
            "dimensions": 256,
            "user": "test-user"
        });
        let prepared = prepare_embeddings_request(&request, "upstream-embedding").expect("request");
        assert_eq!(prepared["model"], "upstream-embedding");
        assert_eq!(prepared["input"][1], "world");
        assert_eq!(prepared["encoding_format"], "base64");
        assert_eq!(prepared["dimensions"], 256);
        assert_eq!(estimate_embedding_tokens(&prepared), 3);
    }

    #[test]
    fn rejects_unknown_and_invalid_fields() {
        let unknown = json!({"model": "m", "input": "hello", "stream": true});
        let error = prepare_embeddings_request(&unknown, "m").expect_err("unknown field");
        assert!(error.to_string().contains("stream"));

        let invalid = json!({"model": "m", "input": [1, 2]});
        let error = prepare_embeddings_request(&invalid, "m").expect_err("invalid input");
        assert!(error.to_string().contains("array of strings"));
    }

    #[test]
    fn normalizes_missing_usage() {
        let response = json!({
            "data": [{"object": "embedding", "embedding": [0.1, 0.2], "index": 0}]
        });
        let normalized = normalize_embeddings_response(&response, 4).expect("response");
        assert_eq!(normalized["object"], "list");
        assert_eq!(normalized["usage"]["prompt_tokens"], 4);
        assert_eq!(normalized["usage"]["total_tokens"], 4);
    }
}
