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

/// Validate and retarget an OpenAI Audio Speech request for an upstream model.
pub fn prepare_audio_speech_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let object = original
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    let supported = ["model", "input", "voice", "response_format", "speed"];
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Audio Speech API field(s): {}",
            unsupported.join(", ")
        )));
    }

    let input = required_string(object, "input")?;
    let voice = required_string(object, "voice")?;
    let response_format = object
        .get("response_format")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| conversion_error("'response_format' must be a string"))
        })
        .transpose()?
        .unwrap_or("mp3");
    if !matches!(
        response_format,
        "mp3" | "opus" | "aac" | "flac" | "wav" | "pcm"
    ) {
        return Err(conversion_error(
            "'response_format' must be one of 'mp3', 'opus', 'aac', 'flac', 'wav', or 'pcm'",
        ));
    }

    let speed = object
        .get("speed")
        .map(|value| {
            value
                .as_f64()
                .ok_or_else(|| conversion_error("'speed' must be a number"))
        })
        .transpose()?
        .unwrap_or(1.0);
    if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
        return Err(conversion_error(
            "'speed' must be a number between 0.25 and 4",
        ));
    }

    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );
    request.insert("input".to_string(), Value::String(input));
    request.insert("voice".to_string(), Value::String(voice));
    request.insert(
        "response_format".to_string(),
        Value::String(response_format.to_string()),
    );
    request.insert("speed".to_string(), json!(speed));
    Ok(Value::Object(request))
}

/// Approximate speech input tokens for TPM reservation and usage accounting.
pub fn estimate_audio_speech_tokens(request: &Value) -> i64 {
    request
        .get("input")
        .and_then(Value::as_str)
        .map(|input| input.chars().count().div_ceil(4) as i64)
        .unwrap_or(1)
        .max(1)
}

/// Normalize an upstream speech content type while preserving audio media types.
pub fn normalize_audio_speech_content_type(
    response_format: &str,
    upstream_content_type: Option<&str>,
) -> Result<String, ConversionError> {
    let canonical = match response_format {
        "mp3" => "audio/mpeg",
        "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        other => {
            return Err(conversion_error(format!(
                "unsupported response format '{other}'"
            )))
        }
    };
    let Some(upstream_content_type) = upstream_content_type else {
        return Ok(canonical.to_string());
    };
    let media_type = upstream_content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type.is_empty() || media_type == "application/octet-stream" {
        return Ok(canonical.to_string());
    }
    if media_type.starts_with("audio/") {
        return Ok(media_type);
    }
    Err(conversion_error(format!(
        "upstream Audio Speech response has non-audio content type '{media_type}'"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_speech_fields_and_retargets_model() {
        let request = json!({
            "model": "tts-1",
            "input": "Hello from OpenResponsor",
            "voice": "alloy",
            "response_format": "wav",
            "speed": 1.25
        });
        let prepared =
            prepare_audio_speech_request(&request, "upstream-tts").expect("speech request");
        assert_eq!(prepared["model"], "upstream-tts");
        assert_eq!(prepared["voice"], "alloy");
        assert_eq!(prepared["response_format"], "wav");
        assert_eq!(estimate_audio_speech_tokens(&prepared), 6);
    }

    #[test]
    fn rejects_unknown_and_invalid_speech_fields() {
        let unknown = json!({
            "model": "tts-1",
            "input": "hello",
            "voice": "alloy",
            "stream": true
        });
        let error =
            prepare_audio_speech_request(&unknown, "tts-1").expect_err("unknown speech field");
        assert!(error.to_string().contains("stream"));

        let invalid = json!({
            "model": "tts-1",
            "input": "hello",
            "voice": "alloy",
            "speed": 5
        });
        let error = prepare_audio_speech_request(&invalid, "tts-1").expect_err("invalid speed");
        assert!(error.to_string().contains("between 0.25 and 4"));
    }

    #[test]
    fn normalizes_audio_content_types() {
        assert_eq!(
            normalize_audio_speech_content_type("mp3", None).expect("default type"),
            "audio/mpeg"
        );
        assert_eq!(
            normalize_audio_speech_content_type("wav", Some("audio/wav; charset=binary"))
                .expect("audio type"),
            "audio/wav"
        );
        assert!(normalize_audio_speech_content_type("wav", Some("application/json")).is_err());
    }
}
