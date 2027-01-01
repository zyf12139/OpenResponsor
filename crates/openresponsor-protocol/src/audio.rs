use serde_json::{json, Map, Value};

use crate::convert::ConversionError;

fn conversion_error(message: impl Into<String>) -> ConversionError {
    ConversionError(message.into())
}

fn optional_string(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, ConversionError> {
    let Some(value) = object.get(field) else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .ok_or_else(|| conversion_error(format!("'{field}' must be a string")))?;
    if value.trim().is_empty() {
        return Err(conversion_error(format!("'{field}' must not be empty")));
    }
    Ok(Some(value.to_string()))
}

/// Validate and retarget an OpenAI Audio Transcriptions request.
///
/// The file bytes are handled separately by the gateway and provider client. This value
/// contains only textual multipart fields so audio data never enters JSON logs.
pub fn prepare_audio_transcription_request(
    original: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let object = original
        .as_object()
        .ok_or_else(|| conversion_error("multipart fields must form an object"))?;
    let supported = [
        "model",
        "language",
        "prompt",
        "response_format",
        "temperature",
        "timestamp_granularities",
    ];
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Audio Transcriptions API field(s): {}",
            unsupported.join(", ")
        )));
    }

    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(upstream_model.to_string()),
    );

    if let Some(language) = optional_string(object, "language")? {
        request.insert("language".to_string(), Value::String(language));
    }
    if let Some(prompt) = object.get("prompt") {
        let prompt = prompt
            .as_str()
            .ok_or_else(|| conversion_error("'prompt' must be a string"))?;
        request.insert("prompt".to_string(), Value::String(prompt.to_string()));
    }

    let response_format = object
        .get("response_format")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| conversion_error("'response_format' must be a string"))
        })
        .transpose()?
        .unwrap_or("json");
    if !matches!(
        response_format,
        "text" | "json" | "verbose_json" | "srt" | "vtt"
    ) {
        return Err(conversion_error(
            "'response_format' must be one of 'text', 'json', 'verbose_json', 'srt', or 'vtt'",
        ));
    }
    request.insert(
        "response_format".to_string(),
        Value::String(response_format.to_string()),
    );

    if let Some(temperature) = object.get("temperature") {
        let temperature = temperature
            .as_f64()
            .or_else(|| {
                temperature
                    .as_str()
                    .and_then(|value| value.parse::<f64>().ok())
            })
            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
            .ok_or_else(|| conversion_error("'temperature' must be a number between 0 and 1"))?;
        request.insert("temperature".to_string(), json!(temperature));
    }

    if let Some(granularities) = object.get("timestamp_granularities") {
        if response_format != "verbose_json" {
            return Err(conversion_error(
                "'timestamp_granularities' requires 'response_format=verbose_json'",
            ));
        }
        let granularities = granularities.as_array().ok_or_else(|| {
            conversion_error("'timestamp_granularities' must be an array of strings")
        })?;
        if granularities.is_empty() {
            return Err(conversion_error(
                "'timestamp_granularities' must not be empty",
            ));
        }
        let mut normalized = Vec::with_capacity(granularities.len());
        for value in granularities {
            let value = value.as_str().ok_or_else(|| {
                conversion_error("'timestamp_granularities' must be an array of strings")
            })?;
            if !matches!(value, "segment" | "word") {
                return Err(conversion_error(
                    "'timestamp_granularities' values must be 'segment' or 'word'",
                ));
            }
            normalized.push(Value::String(value.to_string()));
        }
        request.insert(
            "timestamp_granularities".to_string(),
            Value::Array(normalized),
        );
    }

    Ok(Value::Object(request))
}

/// Approximate transcription tokens for TPM reservation and usage accounting.
pub fn estimate_audio_transcription_tokens(request: &Value, file_bytes: usize) -> i64 {
    let prompt_tokens = request
        .get("prompt")
        .and_then(Value::as_str)
        .map(|prompt| prompt.chars().count().div_ceil(4) as i64)
        .unwrap_or(0);
    let audio_tokens = file_bytes.div_ceil(1024) as i64;
    prompt_tokens.saturating_add(audio_tokens).max(1)
}

/// Normalize an upstream transcription response to the requested OpenAI output format.
pub fn normalize_audio_transcription_response(
    response_format: &str,
    body: &[u8],
) -> Result<(String, Vec<u8>), ConversionError> {
    match response_format {
        "text" | "srt" | "vtt" => {
            let text = response_text(body)?;
            let content_type = if response_format == "vtt" {
                "text/vtt"
            } else {
                "text/plain"
            };
            Ok((content_type.to_string(), text.into_bytes()))
        }
        "json" => {
            let value = response_json(body, false)?;
            Ok((
                "application/json".to_string(),
                serde_json::to_vec(&value).map_err(|err| {
                    conversion_error(format!("failed to encode JSON response: {err}"))
                })?,
            ))
        }
        "verbose_json" => {
            let value = response_json(body, true)?;
            Ok((
                "application/json".to_string(),
                serde_json::to_vec(&value).map_err(|err| {
                    conversion_error(format!("failed to encode JSON response: {err}"))
                })?,
            ))
        }
        other => Err(conversion_error(format!(
            "unsupported response format '{other}'"
        ))),
    }
}

fn response_text(body: &[u8]) -> Result<String, ConversionError> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        match value {
            Value::Object(object) => object
                .get("text")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    conversion_error(
                        "upstream transcription JSON response must include string 'text'",
                    )
                }),
            Value::String(text) => Ok(text),
            _ => Err(conversion_error(
                "upstream transcription response must be UTF-8 text or JSON with string 'text'",
            )),
        }
    } else {
        String::from_utf8(body.to_vec())
            .map_err(|_| conversion_error("upstream transcription response is not valid UTF-8"))
    }
}

fn response_json(body: &[u8], verbose: bool) -> Result<Value, ConversionError> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return match value {
            Value::Object(object) if object.get("text").and_then(Value::as_str).is_some() => {
                Ok(Value::Object(object))
            }
            Value::String(text) if !verbose => Ok(json!({ "text": text })),
            _ => Err(conversion_error(if verbose {
                "upstream verbose transcription JSON response must be an object with string 'text'"
            } else {
                "upstream transcription JSON response must be an object with string 'text'"
            })),
        };
    }

    if verbose {
        return Err(conversion_error(
            "upstream verbose transcription response is not valid JSON",
        ));
    }
    let text = String::from_utf8(body.to_vec())
        .map_err(|_| conversion_error("upstream transcription response is not valid UTF-8"))?;
    Ok(json!({ "text": text }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_multipart_fields() {
        let request = json!({
            "model": "whisper-1",
            "language": "en",
            "prompt": "technical terms",
            "response_format": "verbose_json",
            "temperature": 0.2,
            "timestamp_granularities": ["segment", "word"]
        });
        let prepared =
            prepare_audio_transcription_request(&request, "upstream-whisper").expect("request");
        assert_eq!(prepared["model"], "upstream-whisper");
        assert_eq!(prepared["response_format"], "verbose_json");
        assert_eq!(prepared["timestamp_granularities"][1], "word");
        assert_eq!(estimate_audio_transcription_tokens(&prepared, 2048), 6);
    }

    #[test]
    fn rejects_unknown_and_incompatible_fields() {
        let unknown = json!({
            "model": "whisper-1",
            "stream": "true"
        });
        let error =
            prepare_audio_transcription_request(&unknown, "whisper-1").expect_err("unknown field");
        assert!(error.to_string().contains("stream"));

        let invalid = json!({
            "model": "whisper-1",
            "response_format": "json",
            "timestamp_granularities": ["segment"]
        });
        let error = prepare_audio_transcription_request(&invalid, "whisper-1")
            .expect_err("incompatible granularity");
        assert!(error.to_string().contains("verbose_json"));
    }

    #[test]
    fn normalizes_text_and_verbose_json() {
        let (content_type, body) =
            normalize_audio_transcription_response("text", br#"{"text":"hello"}"#)
                .expect("text response");
        assert_eq!(content_type, "text/plain");
        assert_eq!(String::from_utf8(body).expect("utf8"), "hello");

        let (content_type, body) = normalize_audio_transcription_response(
            "verbose_json",
            br#"{"text":"hello","segments":[{"start":0.0}]}"#,
        )
        .expect("verbose response");
        assert_eq!(content_type, "application/json");
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["segments"][0]["start"], 0.0);
    }
}
