use serde_json::{json, Map, Value};

use crate::convert::ConversionError;

fn conversion_error(message: impl Into<String>) -> ConversionError {
    ConversionError(message.into())
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, ConversionError> {
    let value = object
        .get(field)
        .ok_or_else(|| conversion_error(format!("'{field}' is required")))?;
    let value = value
        .as_str()
        .ok_or_else(|| conversion_error(format!("'{field}' must be a string")))?;
    if value.trim().is_empty() {
        return Err(conversion_error(format!("'{field}' must not be empty")));
    }
    Ok(value.to_string())
}

/// Validate and retarget an OpenAI image generation request for an upstream model.
pub fn prepare_image_generation_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let object = original
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    let supported = [
        "model",
        "prompt",
        "n",
        "size",
        "quality",
        "style",
        "response_format",
        "user",
    ];
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Images API field(s): {}",
            unsupported.join(", ")
        )));
    }

    let prompt = required_string(object, "prompt")?;
    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );
    request.insert("prompt".to_string(), Value::String(prompt));

    if let Some(n) = object.get("n") {
        let n = n
            .as_u64()
            .filter(|value| (1..=10).contains(value))
            .ok_or_else(|| conversion_error("'n' must be an integer between 1 and 10"))?;
        request.insert("n".to_string(), json!(n));
    }
    if let Some(size) = object.get("size") {
        let size = size
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| conversion_error("'size' must be a non-empty string"))?;
        request.insert("size".to_string(), Value::String(size.to_string()));
    }
    if let Some(quality) = object.get("quality") {
        let quality = quality
            .as_str()
            .filter(|value| matches!(*value, "standard" | "hd"))
            .ok_or_else(|| conversion_error("'quality' must be 'standard' or 'hd'"))?;
        request.insert("quality".to_string(), Value::String(quality.to_string()));
    }
    if let Some(style) = object.get("style") {
        let style = style
            .as_str()
            .filter(|value| matches!(*value, "vivid" | "natural"))
            .ok_or_else(|| conversion_error("'style' must be 'vivid' or 'natural'"))?;
        request.insert("style".to_string(), Value::String(style.to_string()));
    }
    if let Some(response_format) = object.get("response_format") {
        let response_format = response_format
            .as_str()
            .filter(|value| matches!(*value, "url" | "b64_json"))
            .ok_or_else(|| conversion_error("'response_format' must be 'url' or 'b64_json'"))?;
        request.insert(
            "response_format".to_string(),
            Value::String(response_format.to_string()),
        );
    }
    if let Some(user) = object.get("user") {
        let user = user
            .as_str()
            .ok_or_else(|| conversion_error("'user' must be a string"))?;
        request.insert("user".to_string(), Value::String(user.to_string()));
    }
    Ok(Value::Object(request))
}

fn prepare_image_multipart_request(
    original: &Value,
    upstream_model: &str,
    operation: &str,
) -> Result<Value, ConversionError> {
    let object = original
        .as_object()
        .ok_or_else(|| conversion_error("multipart fields must form an object"))?;
    let supported = if operation == "edit" {
        ["model", "prompt", "n", "size", "response_format", "user"].as_slice()
    } else {
        ["model", "n", "size", "response_format", "user"].as_slice()
    };
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Images API {operation} field(s): {}",
            unsupported.join(", ")
        )));
    }

    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );
    if operation == "edit" {
        request.insert(
            "prompt".to_string(),
            Value::String(required_string(object, "prompt")?),
        );
    }
    if let Some(n) = object.get("n") {
        let n = n
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
            .or_else(|| n.as_u64())
            .filter(|value| (1..=10).contains(value))
            .ok_or_else(|| conversion_error("'n' must be an integer between 1 and 10"))?;
        request.insert("n".to_string(), json!(n));
    }
    if let Some(size) = object.get("size") {
        let size = size
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| conversion_error("'size' must be a non-empty string"))?;
        request.insert("size".to_string(), Value::String(size.to_string()));
    }
    if let Some(response_format) = object.get("response_format") {
        let response_format = response_format
            .as_str()
            .filter(|value| matches!(*value, "url" | "b64_json"))
            .ok_or_else(|| conversion_error("'response_format' must be 'url' or 'b64_json'"))?;
        request.insert(
            "response_format".to_string(),
            Value::String(response_format.to_string()),
        );
    }
    if let Some(user) = object.get("user") {
        let user = user
            .as_str()
            .ok_or_else(|| conversion_error("'user' must be a string"))?;
        request.insert("user".to_string(), Value::String(user.to_string()));
    }
    Ok(Value::Object(request))
}

/// Validate textual fields for an OpenAI image edit multipart request.
pub fn prepare_image_edit_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    prepare_image_multipart_request(original, upstream_model, "edit")
}

/// Validate textual fields for an OpenAI image variation multipart request.
pub fn prepare_image_variation_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    prepare_image_multipart_request(original, upstream_model, "variation")
}

/// Approximate prompt tokens for TPM reservation and usage accounting.
pub fn estimate_image_prompt_tokens(request: &Value) -> i64 {
    request
        .get("prompt")
        .and_then(Value::as_str)
        .map(|prompt| prompt.chars().count().div_ceil(4) as i64)
        .unwrap_or(0)
}

/// Approximate image edit/variation input tokens without retaining image bytes in JSON.
pub fn estimate_image_multipart_tokens(
    request: &Value,
    image_bytes: usize,
    mask_bytes: usize,
) -> i64 {
    let prompt_tokens = estimate_image_prompt_tokens(request);
    let image_tokens = image_bytes.div_ceil(1024) as i64;
    let mask_tokens = mask_bytes.div_ceil(1024) as i64;
    prompt_tokens
        .saturating_add(image_tokens)
        .saturating_add(mask_tokens)
        .max(1)
}

/// Validate and preserve an OpenAI image generation response envelope.
pub fn normalize_image_generation_response(response: &Value) -> Result<Value, ConversionError> {
    let object = response
        .as_object()
        .ok_or_else(|| conversion_error("upstream image response must be an object"))?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| conversion_error("upstream image response must include a 'data' array"))?;
    if data.is_empty() {
        return Err(conversion_error(
            "upstream image response returned an empty 'data' array",
        ));
    }
    for (index, item) in data.iter().enumerate() {
        let item = item.as_object().ok_or_else(|| {
            conversion_error(format!(
                "upstream image data item {index} must be an object"
            ))
        })?;
        let has_url = item
            .get("url")
            .and_then(Value::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        let has_b64 = item
            .get("b64_json")
            .and_then(Value::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        if !has_url && !has_b64 {
            return Err(conversion_error(format!(
                "upstream image data item {index} must include a non-empty 'url' or 'b64_json'"
            )));
        }
    }

    let mut normalized = object.clone();
    normalized
        .entry("created".to_string())
        .or_insert_with(|| json!(0));
    Ok(Value::Object(normalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_supported_fields_and_retargets_model() {
        let request = json!({
            "model": "dall-e-3",
            "prompt": "a red kite",
            "n": 2,
            "size": "1024x1024",
            "quality": "hd",
            "style": "vivid",
            "response_format": "b64_json",
            "user": "test-user"
        });
        let prepared =
            prepare_image_generation_request(&request, "upstream-image").expect("request");
        assert_eq!(prepared["model"], "upstream-image");
        assert_eq!(prepared["n"], 2);
        assert_eq!(prepared["response_format"], "b64_json");
        assert_eq!(estimate_image_prompt_tokens(&prepared), 3);
    }

    #[test]
    fn rejects_unknown_and_invalid_fields() {
        let unknown = json!({"model": "m", "prompt": "hello", "stream": true});
        let error = prepare_image_generation_request(&unknown, "m").expect_err("unknown field");
        assert!(error.to_string().contains("stream"));

        let invalid = json!({"model": "m", "prompt": "hello", "n": 11});
        let error = prepare_image_generation_request(&invalid, "m").expect_err("invalid n");
        assert!(error.to_string().contains("between 1 and 10"));
    }

    #[test]
    fn normalizes_url_and_base64_responses() {
        let response = json!({
            "data": [
                {"url": "https://example.test/image.png"},
                {"b64_json": "ZmFrZQ=="}
            ]
        });
        let normalized = normalize_image_generation_response(&response).expect("image response");
        assert_eq!(normalized["created"], 0);
        assert_eq!(normalized["data"][1]["b64_json"], "ZmFrZQ==");
    }

    #[test]
    fn prepares_edit_and_variation_fields() {
        let edit = prepare_image_edit_request(
            &json!({
                "model": "dall-e-2",
                "prompt": "replace the sky",
                "n": 2,
                "response_format": "b64_json",
                "user": "test-user"
            }),
            "upstream-image",
        )
        .expect("edit request");
        assert_eq!(edit["model"], "upstream-image");
        assert_eq!(edit["prompt"], "replace the sky");
        assert_eq!(edit["n"], 2);

        let variation = prepare_image_variation_request(
            &json!({"model": "dall-e-2", "n": 2, "size": "512x512"}),
            "upstream-image",
        )
        .expect("variation request");
        assert_eq!(variation["n"], 2);
        assert!(variation.get("prompt").is_none());
    }

    #[test]
    fn rejects_invalid_edit_and_variation_fields() {
        let missing_prompt = prepare_image_edit_request(&json!({"model": "dall-e-2"}), "dall-e-2")
            .expect_err("missing prompt");
        assert!(missing_prompt.to_string().contains("'prompt' is required"));

        let prompt_on_variation = prepare_image_variation_request(
            &json!({"model": "dall-e-2", "prompt": "not supported"}),
            "dall-e-2",
        )
        .expect_err("prompt on variation");
        assert!(prompt_on_variation.to_string().contains("prompt"));
    }
}
