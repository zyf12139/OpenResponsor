use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("protocol conversion failed: {0}")]
pub struct ConversionError(pub String);

impl ConversionError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn extract_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let mut text = String::new();
            for part in parts {
                if let Some(piece) = part.get("text").and_then(Value::as_str) {
                    text.push_str(piece);
                }
            }
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn push_anthropic_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({ "role": role, "content": Value::Array(blocks) }));
}

fn openai_content_to_anthropic_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(text) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": "text", "text": text})]
            }
        }
        Value::Array(parts) => {
            let mut blocks = Vec::new();
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or_default();
                match part_type {
                    "text" | "input_text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    "image_url" => {
                        let url = part
                            .pointer("/image_url/url")
                            .and_then(Value::as_str)
                            .or_else(|| part.get("image_url").and_then(Value::as_str));
                        if let Some(url) = url {
                            if let Some(source) = image_url_to_anthropic_source(url) {
                                blocks.push(json!({"type": "image", "source": source}));
                            }
                        }
                    }
                    "image" => {
                        // Already Anthropic-like image block; pass through.
                        if part.get("source").is_some() {
                            blocks.push(part.clone());
                        }
                    }
                    _ => {}
                }
            }
            blocks
        }
        _ => Vec::new(),
    }
}

fn image_url_to_anthropic_source(url: &str) -> Option<Value> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media_type = meta.split(';').next().unwrap_or("image/png");
        let encoding = if meta.contains(";base64") {
            "base64"
        } else {
            return None;
        };
        Some(json!({
            "type": encoding,
            "media_type": media_type,
            "data": data,
        }))
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Some(json!({"type": "url", "url": url}))
    } else {
        None
    }
}

fn anthropic_image_to_openai_part(source: &Value) -> Option<Value> {
    let source_type = source.get("type").and_then(Value::as_str)?;
    match source_type {
        "base64" => {
            let media_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            Some(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{media_type};base64,{data}")}
            }))
        }
        "url" => {
            let url = source.get("url").and_then(Value::as_str)?;
            Some(json!({"type": "image_url", "image_url": {"url": url}}))
        }
        _ => None,
    }
}

fn tool_result_content_to_string(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            for block in blocks {
                if let Some(piece) = block.get("text").and_then(Value::as_str) {
                    text.push_str(piece);
                } else if let Ok(serialized) = serde_json::to_string(block) {
                    text.push_str(&serialized);
                }
            }
            text
        }
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn tool_arguments_to_input(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Some(value) if value.is_object() => value.clone(),
        _ => json!({}),
    }
}

/// Convert an OpenAI Chat Completions request into an Anthropic Messages request.
///
/// Unsupported OpenAI-only parameters are dropped so both protocols remain valid.
pub fn openai_to_anthropic_request(
    openai: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let Some(object) = openai.as_object() else {
        return Err(ConversionError::new("request body must be an object"));
    };
    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return Err(ConversionError::new("messages must be an array"));
    };

    let mut system_segments: Vec<String> = Vec::new();
    let mut anthropic_messages: Vec<Value> = Vec::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = message.get("content").unwrap_or(&Value::Null);
        match role {
            "system" | "developer" => {
                if let Some(text) = extract_text(content) {
                    if !text.is_empty() {
                        system_segments.push(text);
                    }
                }
            }
            "user" => {
                let blocks = openai_content_to_anthropic_blocks(content);
                push_anthropic_message(&mut anthropic_messages, "user", blocks);
            }
            "assistant" => {
                let mut blocks = openai_content_to_anthropic_blocks(content);
                if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for (index, call) in tool_calls.iter().enumerate() {
                        let id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("call_{index}"));
                        let function = call.get("function").cloned().unwrap_or(Value::Null);
                        let name = function
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let input = tool_arguments_to_input(function.get("arguments"));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": input,
                        }));
                    }
                }
                push_anthropic_message(&mut anthropic_messages, "assistant", blocks);
            }
            "tool" => {
                let tool_use_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result_content = tool_result_content_to_string(Some(content));
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": result_content,
                });
                push_anthropic_message(&mut anthropic_messages, "user", vec![block]);
            }
            _ => {
                // Unknown roles are treated as user text when possible.
                let blocks = openai_content_to_anthropic_blocks(content);
                push_anthropic_message(&mut anthropic_messages, "user", blocks);
            }
        }
    }

    if anthropic_messages.is_empty() {
        return Err(ConversionError::new("messages must not be empty"));
    }

    let mut request = Map::new();
    request.insert("model".to_string(), json!(upstream_model));
    request.insert("messages".to_string(), Value::Array(anthropic_messages));

    if !system_segments.is_empty() {
        request.insert("system".to_string(), json!(system_segments.join("\n\n")));
    }

    let max_tokens = object
        .get("max_completion_tokens")
        .or_else(|| object.get("max_tokens"))
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(4096);
    request.insert("max_tokens".to_string(), json!(max_tokens));

    if let Some(temperature) = object.get("temperature").filter(|v| v.is_number()) {
        request.insert("temperature".to_string(), temperature.clone());
    }
    if let Some(top_p) = object.get("top_p").filter(|v| v.is_number()) {
        request.insert("top_p".to_string(), top_p.clone());
    }
    if let Some(stop) = object.get("stop") {
        let sequences: Vec<Value> = match stop {
            Value::String(text) => vec![json!(text)],
            Value::Array(items) => items
                .iter()
                .filter(|item| item.is_string())
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        if !sequences.is_empty() {
            request.insert("stop_sequences".to_string(), Value::Array(sequences));
        }
    }

    let disable_parallel =
        object.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false);
    let tool_choice_value = object.get("tool_choice");
    let tools_disabled = tool_choice_value.and_then(Value::as_str) == Some("none");

    if !tools_disabled {
        if let Some(tools) = object.get("tools").and_then(Value::as_array) {
            let converted: Vec<Value> = tools
                .iter()
                .filter_map(|tool| {
                    if tool.get("type").and_then(Value::as_str) != Some("function") {
                        return None;
                    }
                    let function = tool.get("function")?;
                    let name = function.get("name").and_then(Value::as_str)?;
                    let mut entry = Map::new();
                    entry.insert("name".to_string(), json!(name));
                    if let Some(description) = function.get("description").and_then(Value::as_str) {
                        entry.insert("description".to_string(), json!(description));
                    }
                    let input_schema = function
                        .get("parameters")
                        .filter(|value| value.is_object())
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                    entry.insert("input_schema".to_string(), input_schema);
                    Some(Value::Object(entry))
                })
                .collect();
            if !converted.is_empty() {
                request.insert("tools".to_string(), Value::Array(converted));
                let mut choice = match tool_choice_value {
                    Some(Value::String(choice)) if choice == "required" => json!({"type": "any"}),
                    Some(Value::String(choice)) if choice == "auto" => json!({"type": "auto"}),
                    Some(Value::Object(choice))
                        if choice.get("type").and_then(Value::as_str) == Some("function") =>
                    {
                        match choice
                            .get("function")
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                        {
                            Some(name) => json!({"type": "tool", "name": name}),
                            None => json!({"type": "auto"}),
                        }
                    }
                    _ => json!({"type": "auto"}),
                };
                if disable_parallel {
                    if let Some(choice_object) = choice.as_object_mut() {
                        choice_object.insert("disable_parallel_tool_use".to_string(), json!(true));
                    }
                }
                request.insert("tool_choice".to_string(), choice);
            }
        }
    }

    if object.get("stream").and_then(Value::as_bool) == Some(true) {
        request.insert("stream".to_string(), json!(true));
    }

    Ok(Value::Object(request))
}

/// Convert an Anthropic Messages request into an OpenAI Chat Completions request.
pub fn anthropic_to_openai_request(
    anthropic: &Value,
    upstream_model: &str,
) -> Result<Value, ConversionError> {
    let Some(object) = anthropic.as_object() else {
        return Err(ConversionError::new("request body must be an object"));
    };
    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return Err(ConversionError::new("messages must be an array"));
    };

    let mut openai_messages: Vec<Value> = Vec::new();

    if let Some(system) = object.get("system") {
        if let Some(text) = extract_text(system) {
            if !text.is_empty() {
                openai_messages.push(json!({"role": "system", "content": text}));
            }
        }
    }

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = message.get("content").unwrap_or(&Value::Null);
        match role {
            "assistant" => {
                let mut text = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                match content {
                    Value::String(parts) => text.push_str(parts),
                    Value::Array(blocks) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(piece) = block.get("text").and_then(Value::as_str) {
                                        text.push_str(piece);
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| format!("call_{}", tool_calls.len()));
                                    let name = block
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    let input =
                                        block.get("input").cloned().unwrap_or_else(|| json!({}));
                                    let arguments = serde_json::to_string(&input)
                                        .unwrap_or_else(|_| "{}".to_string());
                                    tool_calls.push(json!({
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": arguments},
                                    }));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                let message_content = if text.is_empty() && !tool_calls.is_empty() {
                    Value::Null
                } else {
                    Value::String(text)
                };
                let mut message = Map::new();
                message.insert("role".to_string(), json!("assistant"));
                message.insert("content".to_string(), message_content);
                if !tool_calls.is_empty() {
                    message.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
                openai_messages.push(Value::Object(message));
            }
            "user" => {
                let mut parts: Vec<Value> = Vec::new();
                let mut tool_messages: Vec<Value> = Vec::new();
                match content {
                    Value::String(text) => {
                        openai_messages.push(json!({"role": "user", "content": text}));
                        continue;
                    }
                    Value::Array(blocks) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(piece) = block.get("text").and_then(Value::as_str) {
                                        parts.push(json!({"type": "text", "text": piece}));
                                    }
                                }
                                Some("image") => {
                                    if let Some(source) = block.get("source") {
                                        if let Some(part) = anthropic_image_to_openai_part(source) {
                                            parts.push(part);
                                        }
                                    }
                                }
                                Some("tool_result") => {
                                    let tool_use_id = block
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    let result =
                                        tool_result_content_to_string(block.get("content"));
                                    tool_messages.push(json!({
                                        "role": "tool",
                                        "tool_call_id": tool_use_id,
                                        "content": result,
                                    }));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                openai_messages.extend(tool_messages);
                if !parts.is_empty() {
                    let has_image = parts
                        .iter()
                        .any(|part| part.get("type").and_then(Value::as_str) == Some("image_url"));
                    if has_image {
                        openai_messages.push(json!({"role": "user", "content": parts}));
                    } else {
                        let text: String = parts
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect();
                        openai_messages.push(json!({"role": "user", "content": text}));
                    }
                }
            }
            _ => {}
        }
    }

    if openai_messages.is_empty() {
        return Err(ConversionError::new("messages must not be empty"));
    }

    let mut request = Map::new();
    request.insert("model".to_string(), json!(upstream_model));
    request.insert("messages".to_string(), Value::Array(openai_messages));

    if let Some(tools) = object.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?;
                let mut function = Map::new();
                function.insert("name".to_string(), json!(name));
                if let Some(description) = tool.get("description").and_then(Value::as_str) {
                    function.insert("description".to_string(), json!(description));
                }
                if let Some(input_schema) = tool.get("input_schema").filter(|v| v.is_object()) {
                    function.insert("parameters".to_string(), input_schema.clone());
                }
                Some(json!({"type": "function", "function": Value::Object(function)}))
            })
            .collect();
        if !converted.is_empty() {
            request.insert("tools".to_string(), Value::Array(converted));
        }
    }

    if let Some(choice) = object.get("tool_choice") {
        let mapped = match choice.get("type").and_then(Value::as_str) {
            Some("auto") => Some(json!("auto")),
            Some("any") => Some(json!("required")),
            Some("none") => Some(json!("none")),
            Some("tool") => choice
                .get("name")
                .and_then(Value::as_str)
                .map(|name| json!({"type": "function", "function": {"name": name}})),
            _ => None,
        };
        if let Some(mapped) = mapped {
            request.insert("tool_choice".to_string(), mapped);
        }
        if choice
            .get("disable_parallel_tool_use")
            .and_then(Value::as_bool)
            == Some(true)
        {
            request.insert("parallel_tool_calls".to_string(), json!(false));
        }
    }

    if let Some(max_tokens) = object.get("max_tokens").and_then(Value::as_i64) {
        request.insert("max_tokens".to_string(), json!(max_tokens));
    }
    if let Some(temperature) = object.get("temperature").filter(|v| v.is_number()) {
        request.insert("temperature".to_string(), temperature.clone());
    }
    if let Some(top_p) = object.get("top_p").filter(|v| v.is_number()) {
        request.insert("top_p".to_string(), top_p.clone());
    }
    if let Some(stop_sequences) = object.get("stop_sequences").and_then(Value::as_array) {
        let stops: Vec<Value> = stop_sequences
            .iter()
            .filter(|item| item.is_string())
            .cloned()
            .collect();
        if !stops.is_empty() {
            request.insert("stop".to_string(), Value::Array(stops));
        }
    }
    if let Some(stream) = object.get("stream").and_then(Value::as_bool) {
        if stream {
            request.insert("stream".to_string(), json!(true));
        }
    }

    Ok(Value::Object(request))
}

pub(crate) fn map_stop_reason_to_openai(reason: Option<&str>) -> &'static str {
    match reason {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("stop_sequence") | Some("end_turn") | None => "stop",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

pub(crate) fn map_stop_reason_to_anthropic(reason: Option<&str>) -> &'static str {
    match reason {
        Some("length") => "max_tokens",
        Some("tool_calls") => "tool_use",
        Some("content_filter") => "refusal",
        Some("stop") | None => "end_turn",
        _ => "end_turn",
    }
}

/// Convert an Anthropic Messages response into an OpenAI Chat Completions response.
pub fn anthropic_response_to_openai(anthropic: &Value, requested_model: &str) -> Value {
    let mut content_text = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(blocks) = anthropic.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        content_text.push_str(text);
                    }
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("call_{}", tool_calls.len()));
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                    let arguments =
                        serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments},
                    }));
                }
                _ => {}
            }
        }
    }

    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    if content_text.is_empty() && !tool_calls.is_empty() {
        message.insert("content".to_string(), Value::Null);
    } else {
        message.insert("content".to_string(), json!(content_text));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }

    let finish_reason =
        map_stop_reason_to_openai(anthropic.get("stop_reason").and_then(Value::as_str));
    let usage = anthropic.get("usage").cloned().unwrap_or(Value::Null);
    let input_total = usage
        .get("input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0)
        + usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cached = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let id = anthropic
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-unknown");
    let model = anthropic
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(requested_model);

    json!({
        "id": id,
        "object": "chat.completion",
        "created": unix_now(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
        "usage": {
            "prompt_tokens": input_total,
            "completion_tokens": output_tokens,
            "total_tokens": input_total + output_tokens,
            "prompt_tokens_details": {"cached_tokens": cached},
        }
    })
}

/// Convert an OpenAI Chat Completions response into an Anthropic Messages response.
pub fn openai_response_to_anthropic(openai: &Value, requested_model: &str) -> Value {
    let choice = openai.pointer("/choices/0").cloned().unwrap_or(Value::Null);
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let mut content: Vec<Value> = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
    } else if let Some(parts) = message.get("content").and_then(Value::as_array) {
        let mut text = String::new();
        for part in parts {
            if let Some(piece) = part.get("text").and_then(Value::as_str) {
                text.push_str(piece);
            }
        }
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
    }
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in tool_calls.iter().enumerate() {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("toolu_{index}"));
            let function = call.get("function").cloned().unwrap_or(Value::Null);
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let input = tool_arguments_to_input(function.get("arguments"));
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }

    let stop_reason =
        map_stop_reason_to_anthropic(choice.get("finish_reason").and_then(Value::as_str));
    let prompt = openai
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cached = openai
        .pointer("/usage/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = openai
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let id = openai
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("msg_unknown");
    let model = openai
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(requested_model);

    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": (prompt - cached).max(0),
            "cache_read_input_tokens": cached,
            "output_tokens": output,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_request_with_tools_and_tool_results_converts_to_anthropic() {
        let openai = json!({
            "model": "provider/model",
            "max_tokens": 512,
            "temperature": 0.2,
            "stop": ["END"],
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": [
                    {"type": "text", "text": "What is in this image?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "Sunny"},
                {"role": "user", "content": "Thanks"}
            ],
            "tools": [
                {"type": "function", "function": {"name": "get_weather", "description": "Weather lookup", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}}
            ],
            "tool_choice": "required",
            "stream": true,
            "stream_options": {"include_usage": true}
        });
        let anthropic = openai_to_anthropic_request(&openai, "claude-upstream").expect("convert");
        assert_eq!(anthropic["model"], "claude-upstream");
        assert_eq!(anthropic["system"], "You are helpful.");
        assert_eq!(anthropic["max_tokens"], 512);
        assert_eq!(anthropic["temperature"], 0.2);
        assert_eq!(anthropic["stop_sequences"], json!(["END"]));
        assert_eq!(anthropic["stream"], true);
        assert!(anthropic.get("stream_options").is_none());
        assert_eq!(anthropic["tools"][0]["name"], "get_weather");
        assert_eq!(
            anthropic["tools"][0]["input_schema"]["properties"]["city"]["type"],
            "string"
        );
        assert_eq!(anthropic["tool_choice"]["type"], "any");

        let messages = anthropic["messages"].as_array().expect("messages");
        // Consecutive user-role turns (tool result + follow-up text) are merged.
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][1]["type"], "image");
        assert_eq!(messages[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(
            messages[0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[1]["content"][0]["id"], "call_1");
        assert_eq!(messages[1]["content"][0]["input"]["city"], "Paris");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(messages[2]["content"][0]["content"], "Sunny");
        assert_eq!(messages[2]["content"][1]["type"], "text");
        assert_eq!(messages[2]["content"][1]["text"], "Thanks");
    }

    #[test]
    fn openai_tool_choice_none_disables_tools() {
        let openai = json!({
            "model": "x",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "f"}}],
            "tool_choice": "none"
        });
        let anthropic = openai_to_anthropic_request(&openai, "up").expect("convert");
        assert!(anthropic.get("tools").is_none());
        assert!(anthropic.get("tool_choice").is_none());
        assert_eq!(anthropic["max_tokens"], 4096);
    }

    #[test]
    fn anthropic_request_converts_to_openai() {
        let anthropic = json!({
            "model": "claude",
            "max_tokens": 256,
            "system": [{"type": "text", "text": "Be concise."}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "Look"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "BBBB"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Calling tool"},
                    {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"q": "rust"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "result text"}
                ]}
            ],
            "tools": [{"name": "lookup", "description": "Lookup things", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "lookup"},
            "stop_sequences": ["STOP"],
            "stream": true
        });
        let openai = anthropic_to_openai_request(&anthropic, "gpt-upstream").expect("convert");
        assert_eq!(openai["model"], "gpt-upstream");
        assert_eq!(openai["max_tokens"], 256);
        assert_eq!(openai["stop"], json!(["STOP"]));
        assert_eq!(openai["stream"], true);
        assert_eq!(openai["tools"][0]["type"], "function");
        assert_eq!(openai["tools"][0]["function"]["name"], "lookup");
        assert_eq!(openai["tool_choice"]["type"], "function");
        assert_eq!(openai["tool_choice"]["function"]["name"], "lookup");

        let messages = openai["messages"].as_array().expect("messages");
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Be concise.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"][1]["type"], "image_url");
        assert_eq!(
            messages[1]["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,BBBB"
        );
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Calling tool");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "lookup");
        let args: Value = serde_json::from_str(
            messages[2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .expect("arguments"),
        )
        .expect("valid arguments");
        assert_eq!(args["q"], "rust");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "toolu_1");
        assert_eq!(messages[3]["content"], "result text");
    }

    #[test]
    fn anthropic_response_converts_to_openai() {
        let anthropic = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet",
            "content": [
                {"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3, "output_tokens": 5}
        });
        let openai = anthropic_response_to_openai(&anthropic, "fallback");
        assert_eq!(openai["id"], "msg_1");
        assert_eq!(openai["object"], "chat.completion");
        assert_eq!(openai["model"], "claude-sonnet");
        assert_eq!(openai["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(openai["choices"][0]["message"]["content"], "Let me check.");
        assert_eq!(
            openai["choices"][0]["message"]["tool_calls"][0]["id"],
            "toolu_1"
        );
        assert_eq!(
            openai["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "get_weather"
        );
        assert_eq!(openai["usage"]["prompt_tokens"], 15);
        assert_eq!(openai["usage"]["completion_tokens"], 5);
        assert_eq!(openai["usage"]["total_tokens"], 20);
        assert_eq!(openai["usage"]["prompt_tokens_details"]["cached_tokens"], 2);
    }

    #[test]
    fn openai_response_converts_to_anthropic() {
        let openai = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "gpt-upstream",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "call_9", "type": "function", "function": {"name": "search", "arguments": "{\"q\":\"x\"}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 5}}
        });
        let anthropic = openai_response_to_anthropic(&openai, "fallback");
        assert_eq!(anthropic["id"], "chatcmpl-1");
        assert_eq!(anthropic["type"], "message");
        assert_eq!(anthropic["role"], "assistant");
        assert_eq!(anthropic["model"], "gpt-upstream");
        assert_eq!(anthropic["stop_reason"], "tool_use");
        assert_eq!(anthropic["content"][0]["type"], "tool_use");
        assert_eq!(anthropic["content"][0]["id"], "call_9");
        assert_eq!(anthropic["content"][0]["input"]["q"], "x");
        assert_eq!(anthropic["usage"]["input_tokens"], 15);
        assert_eq!(anthropic["usage"]["cache_read_input_tokens"], 5);
        assert_eq!(anthropic["usage"]["output_tokens"], 8);
    }

    #[test]
    fn empty_messages_are_rejected() {
        let openai = json!({"model": "x", "messages": []});
        assert!(openai_to_anthropic_request(&openai, "up").is_err());
        let anthropic = json!({"model": "x", "messages": []});
        assert!(anthropic_to_openai_request(&anthropic, "up").is_err());
    }
}
