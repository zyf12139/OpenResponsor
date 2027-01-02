use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use openresponsor_core::TokenUsage;
use serde_json::{json, Map, Value};

use crate::convert::{unix_now, ConversionError};
use crate::openai::UsageAccumulator;
use crate::sse::SseEvent;
use crate::stream::{AnthropicToOpenAiStream, SseTranslator};

const SUPPORTED_FIELDS: &[&str] = &[
    "input",
    "instructions",
    "metadata",
    "max_output_tokens",
    "model",
    "parallel_tool_calls",
    "reasoning",
    "reasoning_summary",
    "stream",
    "store",
    "temperature",
    "tool_choice",
    "tools",
    "top_p",
    "user",
    "previous_response_id",
    "conversation",
];

pub const MAX_RESPONSES_IMAGE_DATA_URL_BYTES: usize = 8 * 1024 * 1024;
const RESPONSES_IMAGE_MEDIA_TYPES: &[&str] =
    &["image/gif", "image/jpeg", "image/png", "image/webp"];

fn conversion_error(message: impl Into<String>) -> ConversionError {
    ConversionError(message.into())
}

fn require_string(object: &Map<String, Value>, name: &str) -> Result<String, ConversionError> {
    object
        .get(name)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| conversion_error(format!("'{name}' must be a non-empty string")))
}

const REASONING_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
const REASONING_SUMMARIES: &[&str] = &["auto", "concise", "detailed", "none"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponsesStateRequest {
    pub store: bool,
    pub previous_response_id: Option<String>,
    pub conversation: Option<String>,
}

fn validate_enum_string(
    value: &Value,
    field: &str,
    allowed: &[&str],
) -> Result<String, ConversionError> {
    let value = value
        .as_str()
        .ok_or_else(|| conversion_error(format!("'{field}' must be a string")))?;
    if !allowed.contains(&value) {
        return Err(conversion_error(format!(
            "'{field}' must be one of: {}",
            allowed.join(", ")
        )));
    }
    Ok(value.to_string())
}

fn validate_reasoning_fields(
    object: &Map<String, Value>,
) -> Result<Option<Value>, ConversionError> {
    let reasoning = match object.get("reasoning") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let reasoning = value
                .as_object()
                .ok_or_else(|| conversion_error("'reasoning' must be an object or null"))?;
            for key in reasoning.keys() {
                if key != "effort" && key != "summary" {
                    return Err(conversion_error(format!(
                        "unsupported Responses reasoning field '{key}'"
                    )));
                }
            }
            let mut normalized = Map::new();
            if let Some(effort) = reasoning.get("effort") {
                if !effort.is_null() {
                    normalized.insert(
                        "effort".to_string(),
                        Value::String(validate_enum_string(
                            effort,
                            "reasoning.effort",
                            REASONING_EFFORTS,
                        )?),
                    );
                }
            }
            if let Some(summary) = reasoning.get("summary") {
                if !summary.is_null() {
                    normalized.insert(
                        "summary".to_string(),
                        Value::String(validate_enum_string(
                            summary,
                            "reasoning.summary",
                            REASONING_SUMMARIES,
                        )?),
                    );
                }
            }
            Some(Value::Object(normalized))
        }
    };

    let top_level_summary = match object.get("reasoning_summary") {
        None | Some(Value::Null) => None,
        Some(value) => Some(Value::String(validate_enum_string(
            value,
            "reasoning_summary",
            REASONING_SUMMARIES,
        )?)),
    };

    if let (Some(Value::Object(reasoning)), Some(summary)) = (&reasoning, &top_level_summary) {
        if let Some(existing) = reasoning.get("summary") {
            if existing != summary {
                return Err(conversion_error(
                    "'reasoning.summary' and 'reasoning_summary' must match",
                ));
            }
        }
    }

    match (reasoning, top_level_summary) {
        (Some(Value::Object(mut reasoning)), Some(summary)) => {
            reasoning.entry("summary".to_string()).or_insert(summary);
            Ok(Some(Value::Object(reasoning)))
        }
        (Some(value), None) => Ok(Some(value)),
        (None, Some(summary)) => Ok(Some(json!({"summary": summary}))),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(conversion_error("'reasoning' must be an object or null")),
    }
}

fn parse_state_fields(
    object: &Map<String, Value>,
) -> Result<ResponsesStateRequest, ConversionError> {
    let previous_response_id = match object.get("previous_response_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    conversion_error("'previous_response_id' must be a non-empty string or null")
                })?
                .to_string(),
        ),
    };
    let conversation = match object.get("conversation") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    conversion_error("'conversation' must be a non-empty string or null")
                })?
                .to_string(),
        ),
    };
    let store = match object.get("store") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| conversion_error("'store' must be a boolean"))?,
    };
    Ok(ResponsesStateRequest {
        store,
        previous_response_id,
        conversation,
    })
}

pub fn parse_response_state_request(
    responses: &Value,
) -> Result<ResponsesStateRequest, ConversionError> {
    let object = responses
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    parse_state_fields(object)
}

fn validate_image_detail(value: Option<&Value>) -> Result<Option<String>, ConversionError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let detail = value
        .as_str()
        .ok_or_else(|| conversion_error("'detail' must be one of: low, high, auto"))?;
    if !matches!(detail, "low" | "high" | "auto") {
        return Err(conversion_error("'detail' must be one of: low, high, auto"));
    }
    Ok(Some(detail.to_string()))
}

fn validate_image_url(url: &str, field: &str) -> Result<String, ConversionError> {
    if url.trim().is_empty() {
        return Err(conversion_error(format!(
            "'{field}' must be a non-empty string"
        )));
    }
    if let Some(rest) = url.strip_prefix("data:") {
        if url.len() > MAX_RESPONSES_IMAGE_DATA_URL_BYTES {
            return Err(conversion_error(format!(
                "'{field}' data URL exceeds the {} byte limit",
                MAX_RESPONSES_IMAGE_DATA_URL_BYTES
            )));
        }
        let (metadata, data) = rest.split_once(',').ok_or_else(|| {
            conversion_error(format!("'{field}' data URL must include a base64 payload"))
        })?;
        let mut metadata_parts = metadata.split(';');
        let media_type = metadata_parts
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !RESPONSES_IMAGE_MEDIA_TYPES.contains(&media_type.as_str()) {
            return Err(conversion_error(format!(
                "'{field}' data URL must use a supported image media type"
            )));
        }
        let mut has_base64 = false;
        for part in metadata_parts {
            if part.eq_ignore_ascii_case("base64") {
                has_base64 = true;
            } else if !part.is_empty() {
                return Err(conversion_error(format!(
                    "'{field}' data URL contains an unsupported parameter"
                )));
            }
        }
        if !has_base64 {
            return Err(conversion_error(format!(
                "'{field}' data URL must use base64 encoding"
            )));
        }
        if data.is_empty() {
            return Err(conversion_error(format!(
                "'{field}' data URL must include a non-empty base64 payload"
            )));
        }
        if STANDARD.decode(data).is_err() {
            return Err(conversion_error(format!(
                "'{field}' data URL contains invalid base64"
            )));
        }
        return Ok(url.to_string());
    }
    if let Some(host_and_path) = url.strip_prefix("https://") {
        let host = host_and_path.split('/').next().unwrap_or_default();
        if host.is_empty()
            || host.starts_with('?')
            || url
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(conversion_error(format!(
                "'{field}' must be an https URL or a supported data URL"
            )));
        }
        return Ok(url.to_string());
    }
    Err(conversion_error(format!(
        "'{field}' must be an https URL or a supported data URL"
    )))
}

fn image_part(object: &Map<String, Value>, part_type: &str) -> Result<Value, ConversionError> {
    for key in object.keys() {
        if !matches!(key.as_str(), "type" | "image_url" | "detail") {
            return Err(conversion_error(format!(
                "unsupported Responses image field '{key}'"
            )));
        }
    }

    let (url, detail) = match object.get("image_url") {
        Some(Value::String(url)) => (
            validate_image_url(url, "image_url")?,
            validate_image_detail(object.get("detail"))?,
        ),
        Some(Value::Object(image_url)) => {
            for key in image_url.keys() {
                if !matches!(key.as_str(), "url" | "detail") {
                    return Err(conversion_error(format!(
                        "unsupported Responses image field 'image_url.{key}'"
                    )));
                }
            }
            let url = image_url
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("'image_url.url' must be a non-empty string"))?;
            let detail =
                validate_image_detail(image_url.get("detail").or_else(|| object.get("detail")))?;
            (validate_image_url(url, "image_url.url")?, detail)
        }
        Some(_) => {
            return Err(conversion_error(
                "'image_url' must be a string or an object with a string 'url'",
            ));
        }
        None => {
            return Err(conversion_error(format!(
                "Responses image part '{part_type}' must include 'image_url'"
            )));
        }
    };

    let mut image_url = Map::new();
    image_url.insert("url".to_string(), Value::String(url));
    if let Some(detail) = detail {
        image_url.insert("detail".to_string(), Value::String(detail));
    }
    Ok(json!({"type": "image_url", "image_url": Value::Object(image_url)}))
}

fn content_to_chat(value: &Value) -> Result<Value, ConversionError> {
    match value {
        Value::String(_) => Ok(value.clone()),
        Value::Array(parts) => {
            let mut converted = Vec::with_capacity(parts.len());
            for part in parts {
                let object = part
                    .as_object()
                    .ok_or_else(|| conversion_error("input content parts must be objects"))?;
                let part_type = object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match part_type {
                    "input_text" | "output_text" | "text" => {
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            conversion_error(format!(
                                "content part '{part_type}' must include a string 'text'"
                            ))
                        })?;
                        converted.push(json!({"type": "text", "text": text}));
                    }
                    "input_image" | "image_url" => converted.push(image_part(object, part_type)?),
                    "image" => {
                        return Err(conversion_error(
                            "unsupported Responses content part type 'image'",
                        ));
                    }
                    _ => {
                        return Err(conversion_error(format!(
                            "unsupported Responses content part type '{part_type}'"
                        )));
                    }
                }
            }
            Ok(Value::Array(converted))
        }
        _ => Err(conversion_error(
            "message content must be a string or an array of text parts",
        )),
    }
}

fn push_message(
    messages: &mut Vec<Value>,
    role: &str,
    content: &Value,
) -> Result<(), ConversionError> {
    match role {
        "system" | "developer" | "user" | "assistant" => {}
        _ => {
            return Err(conversion_error(format!(
                "unsupported Responses message role '{role}'"
            )));
        }
    }
    messages.push(json!({
        "role": role,
        "content": content_to_chat(content)?,
    }));
    Ok(())
}

fn push_input_item(messages: &mut Vec<Value>, item: &Value) -> Result<(), ConversionError> {
    if let Some(text) = item.as_str() {
        messages.push(json!({"role": "user", "content": text}));
        return Ok(());
    }

    let object = item
        .as_object()
        .ok_or_else(|| conversion_error("each Responses input item must be an object or string"))?;
    let item_type = object.get("type").and_then(Value::as_str);
    match item_type {
        None => {
            let role = object
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("input message must include a string 'role'"))?;
            let content = object
                .get("content")
                .ok_or_else(|| conversion_error("input message must include 'content'"))?;
            push_message(messages, role, content)
        }
        Some("message") => {
            let role = object.get("role").and_then(Value::as_str).ok_or_else(|| {
                conversion_error("Responses message must include a string 'role'")
            })?;
            let content = object
                .get("content")
                .ok_or_else(|| conversion_error("Responses message must include 'content'"))?;
            push_message(messages, role, content)
        }
        Some("input_text") => {
            let text = object
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("input_text must include a string 'text'"))?;
            messages.push(json!({"role": "user", "content": text}));
            Ok(())
        }
        Some("input_image") | Some("image_url") => {
            let content = content_to_chat(&Value::Array(vec![item.clone()]))?;
            messages.push(json!({"role": "user", "content": content}));
            Ok(())
        }
        Some("function_call") => {
            let call_id = object
                .get("call_id")
                .or_else(|| object.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("function_call must include 'call_id'"))?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("function_call must include a string 'name'"))?;
            let arguments = object
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!("{}"));
            let arguments = if arguments.is_string() {
                arguments
            } else {
                Value::String(serde_json::to_string(&arguments).map_err(|err| {
                    conversion_error(format!("invalid function_call arguments: {err}"))
                })?)
            };
            messages.push(json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            }));
            Ok(())
        }
        Some("function_call_output") => {
            let call_id = object
                .get("call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| conversion_error("function_call_output must include 'call_id'"))?;
            let output = object
                .get("output")
                .ok_or_else(|| conversion_error("function_call_output must include 'output'"))?;
            let content = if let Some(text) = output.as_str() {
                text.to_string()
            } else {
                serde_json::to_string(output).map_err(|err| {
                    conversion_error(format!("invalid function_call_output: {err}"))
                })?
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": content,
            }));
            Ok(())
        }
        Some("item_reference") => Err(conversion_error(
            "Responses input item type 'item_reference' is not supported yet",
        )),
        Some(other) => Err(conversion_error(format!(
            "unsupported Responses input item type '{other}'"
        ))),
    }
}

fn convert_tools(value: &Value) -> Result<Value, ConversionError> {
    let tools = value
        .as_array()
        .ok_or_else(|| conversion_error("'tools' must be an array"))?;
    let mut converted = Vec::with_capacity(tools.len());
    for tool in tools {
        let object = tool
            .as_object()
            .ok_or_else(|| conversion_error("each Responses tool must be an object"))?;
        if object.get("type").and_then(Value::as_str) != Some("function") {
            return Err(conversion_error(
                "only Responses tools with type 'function' are supported",
            ));
        }
        let function = object
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(object);
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| conversion_error("function tools must include a string 'name'"))?;
        let mut function_out = Map::new();
        function_out.insert("name".to_string(), json!(name));
        if let Some(description) = function.get("description") {
            if !description.is_string() {
                return Err(conversion_error(
                    "function tool 'description' must be a string",
                ));
            }
            function_out.insert("description".to_string(), description.clone());
        }
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        if !parameters.is_object() {
            return Err(conversion_error(
                "function tool 'parameters' must be an object",
            ));
        }
        function_out.insert("parameters".to_string(), parameters);
        if let Some(strict) = function.get("strict") {
            if !strict.is_boolean() {
                return Err(conversion_error("function tool 'strict' must be a boolean"));
            }
            function_out.insert("strict".to_string(), strict.clone());
        }
        converted.push(json!({"type": "function", "function": Value::Object(function_out)}));
    }
    Ok(Value::Array(converted))
}

fn convert_tool_choice(value: &Value) -> Result<Value, ConversionError> {
    match value {
        Value::String(choice) if matches!(choice.as_str(), "auto" | "none" | "required") => {
            Ok(value.clone())
        }
        Value::Object(object) if object.get("type").and_then(Value::as_str) == Some("function") => {
            let name = object
                .get("name")
                .or_else(|| {
                    object
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|function| function.get("name"))
                })
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    conversion_error("function tool_choice must include a string 'name'")
                })?;
            Ok(json!({"type": "function", "function": {"name": name}}))
        }
        _ => Err(conversion_error(
            "'tool_choice' must be 'auto', 'none', 'required', or a function choice",
        )),
    }
}

/// Convert the minimal supported OpenAI Responses request into Chat Completions IR.
///
/// Unknown top-level fields are rejected with their names so they are never silently dropped.
pub fn responses_to_chat_request(responses: &Value) -> Result<Value, ConversionError> {
    let object = responses
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    if object.contains_key("execute_tools") {
        return Err(conversion_error(
            "'execute_tools' is not supported; OpenResponsor does not execute tools server-side; submit 'function_call_output'",
        ));
    }
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!SUPPORTED_FIELDS.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Responses API field(s): {}",
            unsupported.join(", ")
        )));
    }
    let _state = parse_state_fields(object)?;
    let reasoning = validate_reasoning_fields(object)?;

    let model = require_string(object, "model")?;
    let input = object
        .get("input")
        .ok_or_else(|| conversion_error("'input' is required"))?;
    let mut messages = Vec::new();

    if let Some(instructions) = object.get("instructions") {
        if !instructions.is_null() {
            let instructions = instructions
                .as_str()
                .ok_or_else(|| conversion_error("'instructions' must be a string or null"))?;
            messages.push(json!({"role": "system", "content": instructions}));
        }
    }

    match input {
        Value::String(text) => messages.push(json!({"role": "user", "content": text})),
        Value::Array(items) => {
            for item in items {
                push_input_item(&mut messages, item)?;
            }
        }
        _ => {
            return Err(conversion_error(
                "'input' must be a string or an array of input items",
            ));
        }
    }
    if messages.is_empty() && _state.previous_response_id.is_none() {
        return Err(conversion_error("'input' must not be empty"));
    }

    let mut chat = Map::new();
    chat.insert("model".to_string(), Value::String(model));
    chat.insert("messages".to_string(), Value::Array(messages));

    if let Some(tools) = object.get("tools") {
        chat.insert("tools".to_string(), convert_tools(tools)?);
    }
    if let Some(tool_choice) = object.get("tool_choice") {
        chat.insert("tool_choice".to_string(), convert_tool_choice(tool_choice)?);
    }
    for name in [
        "parallel_tool_calls",
        "stream",
        "temperature",
        "top_p",
        "user",
        "metadata",
    ] {
        if let Some(value) = object.get(name) {
            chat.insert(name.to_string(), value.clone());
        }
    }
    if let Some(max_output_tokens) = object.get("max_output_tokens") {
        let value = max_output_tokens
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| conversion_error("'max_output_tokens' must be a positive integer"))?;
        chat.insert("max_completion_tokens".to_string(), json!(value));
    }
    if let Some(reasoning) = reasoning {
        if let Some(effort) = reasoning.get("effort") {
            chat.insert("reasoning_effort".to_string(), effort.clone());
        }
        if let Some(summary) = reasoning.get("summary") {
            chat.insert("reasoning_summary".to_string(), summary.clone());
        }
        chat.insert("reasoning".to_string(), reasoning);
    }

    Ok(Value::Object(chat))
}

fn is_data_image_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("image_url")
        && part
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .is_some_and(|url| url.starts_with("data:"))
}

/// Remove inline image bytes before storing normalized Responses message history.
///
/// Remote image references remain available for continuation. A message that
/// contains only an inline image is omitted because there is no safe replayable
/// representation for its content.
pub fn sanitize_messages_for_response_state(messages: &Value) -> Value {
    let Some(messages) = messages.as_array() else {
        return Value::Array(Vec::new());
    };
    let mut sanitized = Vec::with_capacity(messages.len());
    for message in messages {
        let Some(object) = message.as_object() else {
            continue;
        };
        let Some(content) = object.get("content").and_then(Value::as_array) else {
            sanitized.push(message.clone());
            continue;
        };
        let content: Vec<Value> = content
            .iter()
            .filter(|part| !is_data_image_part(part))
            .cloned()
            .collect();
        if content.is_empty() {
            continue;
        }
        let mut message = object.clone();
        message.insert("content".to_string(), Value::Array(content));
        sanitized.push(Value::Object(message));
    }
    Value::Array(sanitized)
}

fn text_from_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(values) => values.iter().map(value_to_text).collect(),
        Value::Object(object) => {
            for key in ["text", "summary", "content", "reasoning_summary"] {
                if let Some(value) = object.get(key) {
                    let text = value_to_text(value);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn reasoning_text_from_message(message: &Value) -> String {
    for key in ["reasoning_content", "reasoning_summary", "reasoning"] {
        if let Some(value) = message.get(key) {
            let text = value_to_text(value);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

fn response_reasoning_options(request: Option<&Value>) -> Value {
    let mut options = Map::new();
    let Some(object) = request.and_then(Value::as_object) else {
        return json!({"effort": null, "summary": null});
    };
    if let Some(reasoning) = object.get("reasoning").and_then(Value::as_object) {
        if let Some(effort) = reasoning.get("effort") {
            options.insert("effort".to_string(), effort.clone());
        }
        if let Some(summary) = reasoning.get("summary") {
            options.insert("summary".to_string(), summary.clone());
        }
    }
    if let Some(summary) = object.get("reasoning_summary") {
        options
            .entry("summary".to_string())
            .or_insert_with(|| summary.clone());
    }
    options.entry("effort".to_string()).or_insert(Value::Null);
    options.entry("summary".to_string()).or_insert(Value::Null);
    Value::Object(options)
}

fn response_usage(usage: &TokenUsage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens + usage.output_tokens,
        "input_tokens_details": {"cached_tokens": usage.cached_input_tokens},
        "output_tokens_details": {"reasoning_tokens": usage.reasoning_tokens},
    })
}

fn required_action_from_output(output: &[Value]) -> Value {
    let tool_calls: Vec<Value> = output
        .iter()
        .filter_map(|item| {
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return None;
            }
            let call_id = item.get("call_id").and_then(Value::as_str)?;
            let name = item.get("name").and_then(Value::as_str)?;
            let arguments = item.get("arguments").and_then(Value::as_str)?;
            Some(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": arguments,
                },
            }))
        })
        .collect();
    if tool_calls.is_empty() {
        Value::Null
    } else {
        json!({
            "type": "submit_tool_outputs",
            "tool_calls": tool_calls,
        })
    }
}

/// Convert a Chat Completions response into an OpenAI Responses envelope.
pub fn chat_response_to_responses(
    chat: &Value,
    requested_model: &str,
    usage: &TokenUsage,
) -> Value {
    chat_response_to_responses_with_request(chat, requested_model, usage, None)
}

/// Convert a Chat Completions response into an OpenAI Responses envelope while
/// retaining request-level reasoning metadata.
pub fn chat_response_to_responses_with_request(
    chat: &Value,
    requested_model: &str,
    usage: &TokenUsage,
    request: Option<&Value>,
) -> Value {
    let source_id = chat.get("id").and_then(Value::as_str).unwrap_or("response");
    let id = if source_id.starts_with("resp_") {
        source_id.to_string()
    } else {
        format!("resp_{source_id}")
    };
    let created_at = chat
        .get("created")
        .and_then(Value::as_i64)
        .unwrap_or_else(unix_now);
    let mut output = Vec::new();
    let mut output_text = String::new();
    let mut reasoning_summary = String::new();
    let mut status = "completed";
    let mut incomplete_details = Value::Null;

    if let Some(choices) = chat.get("choices").and_then(Value::as_array) {
        for (index, choice) in choices.iter().enumerate() {
            let message = choice.get("message").cloned().unwrap_or(Value::Null);
            let reasoning_text = reasoning_text_from_message(&message);
            if !reasoning_text.is_empty() {
                reasoning_summary.push_str(&reasoning_text);
                output.push(json!({
                    "type": "reasoning",
                    "id": format!("rs_{id}_{index}"),
                    "status": "completed",
                    "summary": [{"type": "summary_text", "text": reasoning_text}],
                    "content": [],
                }));
            }
            let text = text_from_content(message.get("content"));
            output_text.push_str(&text);
            let tool_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !text.is_empty() || tool_calls.is_empty() {
                output.push(json!({
                    "type": "message",
                    "id": format!("msg_{id}_{index}"),
                    "status": "completed",
                    "role": "assistant",
                    "content": if text.is_empty() {
                        json!([])
                    } else {
                        json!([{"type": "output_text", "text": text, "annotations": []}])
                    },
                }));
            }
            for (tool_index, call) in tool_calls.iter().enumerate() {
                let function = call.get("function").cloned().unwrap_or(Value::Null);
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("call_{index}_{tool_index}"));
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = function
                    .get("arguments")
                    .map(|value| {
                        value
                            .as_str()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .unwrap_or_else(|| "{}".to_string());
                output.push(json!({
                    "type": "function_call",
                    "id": format!("fc_{id}_{index}_{tool_index}"),
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                    "status": "completed",
                }));
            }
            if !tool_calls.is_empty() {
                status = "incomplete";
                incomplete_details = json!({"reason": "tool_calls"});
            }
            match choice.get("finish_reason").and_then(Value::as_str) {
                Some("tool_calls") => {
                    status = "incomplete";
                    incomplete_details = json!({"reason": "tool_calls"});
                }
                Some("length") => {
                    status = "incomplete";
                    incomplete_details = json!({"reason": "max_output_tokens"});
                }
                Some("content_filter") => {
                    status = "incomplete";
                    incomplete_details = json!({"reason": "content_filter"});
                }
                _ => {}
            }
        }
    }

    let required_action = required_action_from_output(&output);
    json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": status,
        "incomplete_details": incomplete_details,
        "model": requested_model,
        "output": output,
        "output_text": output_text,
        "reasoning": response_reasoning_options(request),
        "reasoning_summary": if reasoning_summary.is_empty() {
            Value::Null
        } else {
            Value::String(reasoning_summary)
        },
        "required_action": required_action,
        "parallel_tool_calls": chat
            .get("parallel_tool_calls")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        "usage": response_usage(usage),
    })
}

/// Convert persisted Responses output items into an assistant Chat message.
///
/// This keeps only normalized assistant content and tool calls for a future
/// `previous_response_id` continuation; request bodies are not retained here.
pub fn response_to_chat_messages(response: &Value) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    let mut message_seen = false;

    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for item in output {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    message_seen = true;
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for part in content {
                            if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                                text.push_str(part_text);
                            }
                        }
                    }
                }
                Some("reasoning") => {
                    if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                        for part in summary {
                            if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                                reasoning.push_str(part_text);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    let arguments = item
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!("{}"));
                    tool_calls.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": if arguments.is_string() {
                                arguments
                            } else {
                                Value::String(arguments.to_string())
                            },
                        },
                    }));
                }
                _ => {}
            }
        }
    }

    if !message_seen && tool_calls.is_empty() && reasoning.is_empty() {
        return Value::Array(Vec::new());
    }

    let mut message = if tool_calls.is_empty() {
        json!({"role": "assistant", "content": text})
    } else {
        json!({"role": "assistant", "content": Value::Null, "tool_calls": tool_calls})
    };
    if !reasoning.is_empty() {
        message["reasoning_content"] = Value::String(reasoning);
    }
    Value::Array(vec![message])
}

fn event_frame(event: &str, value: &Value) -> Vec<u8> {
    format!("event: {event}\ndata: {value}\n\n").into_bytes()
}

fn frame_data(frame: &[u8]) -> Option<String> {
    String::from_utf8_lossy(frame)
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .map(ToString::to_string)
}

#[derive(Debug, Clone)]
struct ToolCallState {
    id: String,
    item_id: String,
    name: String,
    arguments: String,
    output_index: usize,
}

enum StreamSource {
    OpenAi(UsageAccumulator),
    Anthropic(AnthropicToOpenAiStream),
}

/// Convert a basic Chat/Anthropic SSE stream into Responses events.
pub struct ResponsesStream {
    source: StreamSource,
    response_id: String,
    model: String,
    created_at: i64,
    started: bool,
    message_started: bool,
    text: String,
    reasoning_text: String,
    tool_calls: BTreeMap<usize, ToolCallState>,
    request: Option<Value>,
    next_output_index: usize,
    message_output_index: Option<usize>,
    reasoning_output_index: Option<usize>,
    finish_reason: Option<String>,
    completed_response: Option<Value>,
    done: bool,
}

impl ResponsesStream {
    pub fn for_openai(input_estimate: i64, model_hint: &str) -> Self {
        Self::for_openai_with_request(input_estimate, model_hint, None)
    }

    pub fn for_openai_with_request(
        input_estimate: i64,
        model_hint: &str,
        request: Option<&Value>,
    ) -> Self {
        Self::new(
            StreamSource::OpenAi(UsageAccumulator::new(input_estimate)),
            model_hint,
            request,
        )
    }

    fn new(source: StreamSource, model_hint: &str, request: Option<&Value>) -> Self {
        let created_at = unix_now();
        Self {
            source,
            response_id: format!("resp_{}_{}", model_hint.replace('/', "_"), created_at),
            model: model_hint.to_string(),
            created_at,
            started: false,
            message_started: false,
            text: String::new(),
            reasoning_text: String::new(),
            tool_calls: BTreeMap::new(),
            request: request.cloned(),
            next_output_index: 0,
            message_output_index: None,
            reasoning_output_index: None,
            finish_reason: None,
            completed_response: None,
            done: false,
        }
    }

    pub fn for_anthropic(input_estimate: i64, model_hint: &str) -> Self {
        Self::for_anthropic_with_request(input_estimate, model_hint, None)
    }

    pub fn for_anthropic_with_request(
        input_estimate: i64,
        model_hint: &str,
        request: Option<&Value>,
    ) -> Self {
        Self::new(
            StreamSource::Anthropic(AnthropicToOpenAiStream::new(input_estimate, model_hint)),
            model_hint,
            request,
        )
    }

    fn message_item_id(&self) -> String {
        format!("msg_{}_0", self.response_id)
    }

    fn reasoning_item_id(&self) -> String {
        format!("rs_{}_0", self.response_id)
    }

    fn function_item_id(&self, index: usize) -> String {
        format!("fc_{}_0_{index}", self.response_id)
    }

    fn allocate_output_index(&mut self) -> usize {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }

    fn ensure_reasoning_started(&mut self, out: &mut Vec<Vec<u8>>) {
        self.ensure_started(out);
        if self.reasoning_output_index.is_some() {
            return;
        }
        let output_index = self.allocate_output_index();
        self.reasoning_output_index = Some(output_index);
        out.push(event_frame(
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "reasoning",
                    "id": self.reasoning_item_id(),
                    "status": "in_progress",
                    "summary": [],
                    "content": [],
                },
            }),
        ));
    }

    fn consume_reasoning_delta(&mut self, delta: &Value, out: &mut Vec<Vec<u8>>) {
        let text = ["reasoning_content", "reasoning_summary", "reasoning"]
            .iter()
            .find_map(|key| delta.get(*key).map(value_to_text))
            .unwrap_or_default();
        if text.is_empty() {
            return;
        }
        self.ensure_reasoning_started(out);
        self.reasoning_text.push_str(&text);
        out.push(event_frame(
            "response.reasoning_summary_text.delta",
            &json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": self.reasoning_item_id(),
                "output_index": self.reasoning_output_index,
                "summary_index": 0,
                "delta": text,
            }),
        ));
    }

    fn message_output_item(&self) -> Value {
        json!({
            "type": "message",
            "id": self.message_item_id(),
            "status": "completed",
            "role": "assistant",
            "content": if self.text.is_empty() {
                json!([])
            } else {
                json!([{"type": "output_text", "text": self.text, "annotations": []}])
            },
        })
    }

    fn reasoning_output_item(&self) -> Value {
        json!({
            "type": "reasoning",
            "id": self.reasoning_item_id(),
            "status": "completed",
            "summary": [{"type": "summary_text", "text": self.reasoning_text}],
            "content": [],
        })
    }

    fn function_output_item(&self, call: &ToolCallState) -> Value {
        json!({
            "type": "function_call",
            "id": call.item_id,
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments,
            "status": "completed",
        })
    }

    fn response_skeleton(&self, status: &str) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "incomplete_details": null,
            "model": self.model,
            "output": [],
            "output_text": "",
            "reasoning": response_reasoning_options(self.request.as_ref()),
            "reasoning_summary": null,
            "required_action": null,
            "parallel_tool_calls": true,
            "usage": Value::Null,
        })
    }

    fn ensure_started(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(event_frame(
            "response.created",
            &json!({"type": "response.created", "response": self.response_skeleton("in_progress")}),
        ));
    }

    fn ensure_message_started(&mut self, out: &mut Vec<Vec<u8>>) {
        self.ensure_started(out);
        if self.message_started {
            return;
        }
        self.message_started = true;
        let output_index = self.allocate_output_index();
        self.message_output_index = Some(output_index);
        out.push(event_frame(
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "message",
                    "id": self.message_item_id(),
                    "status": "in_progress",
                    "role": "assistant",
                    "content": [],
                },
            }),
        ));
    }

    fn usage_now(&self) -> TokenUsage {
        match &self.source {
            StreamSource::OpenAi(tracker) => tracker.current_usage(),
            StreamSource::Anthropic(translator) => translator.usage().unwrap_or_default(),
        }
    }

    fn consume_chat_chunk(&mut self, chunk: &Value, out: &mut Vec<Vec<u8>>) {
        let Some(choice) = chunk.pointer("/choices/0") else {
            return;
        };
        let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
        self.consume_reasoning_delta(&delta, out);
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                self.ensure_message_started(out);
                self.text.push_str(text);
                let output_index = self.message_output_index.unwrap_or(0);
                out.push(event_frame(
                    "response.output_text.delta",
                    &json!({
                        "type": "response.output_text.delta",
                        "item_id": self.message_item_id(),
                        "output_index": output_index,
                        "content_index": 0,
                        "delta": text,
                    }),
                ));
            }
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            self.ensure_started(out);
            for call in tool_calls {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.tool_calls.len() as u64) as usize;
                if !self.tool_calls.contains_key(&index) {
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("call_{index}"));
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let output_index = self.allocate_output_index();
                    let item_id = self.function_item_id(index);
                    out.push(event_frame(
                        "response.output_item.added",
                        &json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "function_call",
                                "id": item_id,
                                "call_id": id,
                                "name": name,
                                "arguments": "",
                                "status": "in_progress",
                            },
                        }),
                    ));
                    self.tool_calls.insert(
                        index,
                        ToolCallState {
                            id,
                            item_id,
                            name,
                            arguments: String::new(),
                            output_index,
                        },
                    );
                }
                let entry = self
                    .tool_calls
                    .get_mut(&index)
                    .expect("tool call inserted above");
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    entry.id = id.to_string();
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str)
                {
                    entry.arguments.push_str(arguments);
                    let output_index = entry.output_index;
                    let item_id = entry.item_id.clone();
                    out.push(event_frame(
                        "response.function_call_arguments.delta",
                        &json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "delta": arguments,
                        }),
                    ));
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
    }

    fn complete(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.done {
            return;
        }
        self.ensure_started(out);
        if !self.reasoning_text.is_empty() {
            let output_index = self.reasoning_output_index.unwrap_or(0);
            out.push(event_frame(
                "response.reasoning_summary_text.done",
                &json!({
                    "type": "response.reasoning_summary_text.done",
                    "item_id": self.reasoning_item_id(),
                    "output_index": output_index,
                    "summary_index": 0,
                    "text": self.reasoning_text,
                }),
            ));
            out.push(event_frame(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": self.reasoning_output_item(),
                }),
            ));
        }
        if self.tool_calls.is_empty() || !self.text.is_empty() {
            self.ensure_message_started(out);
            let output_index = self.message_output_index.unwrap_or(0);
            if !self.text.is_empty() {
                out.push(event_frame(
                    "response.output_text.done",
                    &json!({
                        "type": "response.output_text.done",
                        "item_id": self.message_item_id(),
                        "output_index": output_index,
                        "content_index": 0,
                        "text": self.text,
                    }),
                ));
            }
            out.push(event_frame(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": self.message_output_item(),
                }),
            ));
        }
        for call in self.tool_calls.values() {
            out.push(event_frame(
                "response.function_call_arguments.done",
                &json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "arguments": call.arguments,
                }),
            ));
            out.push(event_frame(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "output_index": call.output_index,
                    "item": self.function_output_item(call),
                }),
            ));
        }
        let message = if self.tool_calls.is_empty() {
            json!({"role": "assistant", "content": self.text})
        } else {
            let calls: Vec<Value> = self
                .tool_calls
                .values()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments},
                    })
                })
                .collect();
            json!({"role": "assistant", "content": Value::Null, "tool_calls": calls})
        };
        let mut message = message;
        if !self.reasoning_text.is_empty() {
            message["reasoning_content"] = Value::String(self.reasoning_text.clone());
        }
        let finish_reason = self.finish_reason.as_deref().unwrap_or("stop");
        let chat = json!({
            "id": self.response_id,
            "created": self.created_at,
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish_reason,
            }],
        });
        let response = chat_response_to_responses_with_request(
            &chat,
            &self.model,
            &self.usage_now(),
            self.request.as_ref(),
        );
        self.completed_response = Some(response.clone());
        out.push(event_frame(
            "response.completed",
            &json!({"type": "response.completed", "response": response}),
        ));
        self.done = true;
    }
}

impl SseTranslator for ResponsesStream {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut chunks = Vec::new();
        let mut source_done = false;
        match &mut self.source {
            StreamSource::OpenAi(tracker) => {
                tracker.consume_event(event);
                let data = event.data.trim();
                if data == "[DONE]" {
                    source_done = true;
                } else if let Ok(value) = serde_json::from_str::<Value>(data) {
                    chunks.push(value);
                }
            }
            StreamSource::Anthropic(translator) => {
                for frame in translator.on_event(event) {
                    if let Some(data) = frame_data(&frame) {
                        if data == "[DONE]" {
                            source_done = true;
                        } else if let Ok(value) = serde_json::from_str::<Value>(&data) {
                            chunks.push(value);
                        }
                    }
                }
                if translator.done() {
                    source_done = true;
                }
            }
        }
        for chunk in chunks {
            self.consume_chat_chunk(&chunk, &mut out);
        }
        if source_done {
            self.complete(&mut out);
        }
        out
    }

    fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.complete(&mut out);
        out
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.usage_now())
    }

    fn completed_response(&self) -> Option<Value> {
        self.completed_response.clone()
    }

    fn done(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_string_input_and_instructions() {
        let chat = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "instructions": "Be concise",
            "input": "Hello",
            "max_output_tokens": 32,
            "metadata": {"ticket": "M5"}
        }))
        .expect("conversion");
        assert_eq!(
            chat["messages"][0],
            json!({"role": "system", "content": "Be concise"})
        );
        assert_eq!(
            chat["messages"][1],
            json!({"role": "user", "content": "Hello"})
        );
        assert_eq!(chat["max_completion_tokens"], 32);
        assert_eq!(chat["metadata"]["ticket"], "M5");
    }

    #[test]
    fn converts_tools_and_multiple_input_items() {
        let chat = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hi"}]},
                {"type": "function_call_output", "call_id": "call_1", "output": {"ok": true}}
            ],
            "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "lookup"}
        }))
        .expect("conversion");
        assert_eq!(chat["messages"][1]["role"], "tool");
        assert_eq!(chat["tools"][0]["function"]["name"], "lookup");
        assert_eq!(chat["tool_choice"]["function"]["name"], "lookup");
    }

    #[test]
    fn rejects_server_side_tool_execution_request() {
        let error = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": "Run the tool",
            "execute_tools": true
        }))
        .expect_err("server-side tool execution must be rejected");
        assert_eq!(
            error.to_string(),
            "protocol conversion failed: 'execute_tools' is not supported; OpenResponsor does not execute tools server-side; submit 'function_call_output'"
        );
    }

    #[test]
    fn converts_image_parts_and_preserves_mixed_content_order() {
        let chat = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "before"},
                    {
                        "type": "input_image",
                        "image_url": "data:image/png;base64,aGVsbG8=",
                        "detail": "high"
                    },
                    {
                        "type": "image_url",
                        "image_url": {"url": "https://example.test/image.webp", "detail": "low"}
                    },
                    {"type": "text", "text": "after"}
                ]
            }, "next turn"],
        }))
        .expect("image conversion");

        let content = &chat["messages"][0]["content"];
        assert_eq!(content[0], json!({"type": "text", "text": "before"}));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"],
            json!({"url": "data:image/png;base64,aGVsbG8=", "detail": "high"})
        );
        assert_eq!(
            content[2]["image_url"],
            json!({"url": "https://example.test/image.webp", "detail": "low"})
        );
        assert_eq!(content[3], json!({"type": "text", "text": "after"}));
        assert_eq!(chat["messages"][1]["content"], "next turn");

        let anthropic =
            crate::convert::openai_to_anthropic_request(&chat, "claude-3-5-sonnet").expect("IR");
        assert_eq!(anthropic["messages"][0]["content"][1]["type"], "image");
        assert_eq!(
            anthropic["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(
            anthropic["messages"][0]["content"][2]["source"]["url"],
            "https://example.test/image.webp"
        );
    }

    #[test]
    fn rejects_invalid_image_fields_without_echoing_image_data() {
        let cases = [
            (json!({"type": "input_image", "image_url": 42}), "image_url"),
            (
                json!({
                    "type": "input_image",
                    "image_url": "https://example.test/image.png",
                    "detail": "medium"
                }),
                "detail",
            ),
            (
                json!({"type": "input_image", "image_url": "http://example.test/image.png"}),
                "image_url",
            ),
            (
                json!({"type": "input_image", "image_url": "data:image/svg+xml;base64,PHN2Zw=="}),
                "image_url",
            ),
            (
                json!({"type": "image", "source": {"type": "base64"}}),
                "unsupported Responses content part type 'image'",
            ),
            (
                json!({
                    "type": "input_image",
                    "image_url": "data:image/png;base64,aGVsbG8=",
                    "unexpected": "secret"
                }),
                "unexpected",
            ),
        ];
        for (part, field) in cases {
            let error = responses_to_chat_request(&json!({
                "model": "gpt-4.1",
                "input": [{"type": "message", "role": "user", "content": [part]}]
            }))
            .expect_err("invalid image input");
            assert!(error.0.contains(field), "error was: {}", error.0);
            assert!(!error.0.contains("aGVsbG8="));
        }

        let oversized = format!(
            "data:image/png;base64,{}",
            "a".repeat(MAX_RESPONSES_IMAGE_DATA_URL_BYTES)
        );
        let error = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": [{"type": "input_image", "image_url": oversized}]
        }))
        .expect_err("oversized image input");
        assert!(error.0.contains("image_url"));
        assert!(error.0.contains("limit"));
    }

    #[test]
    fn removes_inline_image_data_from_response_state_messages() {
        let messages = sanitize_messages_for_response_state(&json!([
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "keep"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.test/image.png"}}
                ]
            }
        ]));
        assert_eq!(messages.as_array().map(Vec::len), Some(2));
        assert_eq!(messages[0]["content"][0]["text"], "keep");
        assert_eq!(
            messages[1]["content"][0]["image_url"]["url"],
            "https://example.test/image.png"
        );
        assert!(!messages.to_string().contains("aGVsbG8="));
    }

    #[test]
    fn rejects_invalid_state_fields_with_names() {
        let error = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": "Hi",
            "previous_response_id": 42
        }))
        .expect_err("invalid state field");
        assert!(error.0.contains("previous_response_id"));
    }

    #[test]
    fn validates_reasoning_and_state_persistence_fields() {
        let chat = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": "Think carefully",
            "reasoning": {"effort": "high", "summary": "concise"},
            "reasoning_summary": "concise",
            "store": false
        }))
        .expect("reasoning conversion");
        assert_eq!(chat["reasoning"]["effort"], "high");
        assert_eq!(chat["reasoning"]["summary"], "concise");
        assert_eq!(chat["reasoning_effort"], "high");
        assert_eq!(chat["reasoning_summary"], "concise");

        let state = parse_response_state_request(&json!({
            "model": "gpt-4.1",
            "input": "Continue",
            "previous_response_id": "resp_old",
            "conversation": "conv_1",
            "store": true
        }))
        .expect("state fields");
        assert_eq!(state.previous_response_id.as_deref(), Some("resp_old"));
        assert_eq!(state.conversation.as_deref(), Some("conv_1"));
        assert!(state.store);
    }

    #[test]
    fn rebuilds_chat_message_from_persisted_response_output() {
        let messages = response_to_chat_messages(&json!({
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "Think"}]},
                {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":\"x\"}"}
            ]
        }));
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], Value::Null);
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Think");
    }

    #[test]
    fn maps_reasoning_function_calls_and_response_metadata() {
        let response = chat_response_to_responses(
            &json!({
                "id": "chatcmpl-tool",
                "created": 42,
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "reasoning_content": "I should call the tool.",
                        "tool_calls": [{
                            "id": "call_lookup",
                            "type": "function",
                            "function": {"name": "lookup", "arguments": "{\"key\":\"x\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            "gpt-4.1",
            &TokenUsage {
                input_tokens: 5,
                output_tokens: 7,
                cached_input_tokens: 0,
                reasoning_tokens: 3,
                estimated: false,
            },
        );
        assert_eq!(response["id"], "resp_chatcmpl-tool");
        assert_eq!(response["created_at"], 42);
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["incomplete_details"]["reason"], "tool_calls");
        assert_eq!(response["output_text"], "");
        assert_eq!(response["reasoning_summary"], "I should call the tool.");
        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["type"], "function_call");
        assert_eq!(response["output"][1]["call_id"], "call_lookup");
        assert_eq!(response["output"][1]["arguments"], "{\"key\":\"x\"}");
        assert_eq!(response["required_action"]["type"], "submit_tool_outputs");
        assert_eq!(
            response["required_action"]["tool_calls"][0]["id"],
            "call_lookup"
        );
        assert_eq!(
            response["required_action"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        assert_eq!(
            response["required_action"]["tool_calls"][0]["function"]["arguments"],
            "{\"key\":\"x\"}"
        );
        assert_eq!(
            response["usage"]["output_tokens_details"]["reasoning_tokens"],
            3
        );
    }

    #[test]
    fn streams_reasoning_and_function_call_events_in_order() {
        let request = json!({
            "model": "gpt-4.1",
            "input": "Call lookup",
            "reasoning": {"effort": "low", "summary": "auto"}
        });
        let mut stream =
            ResponsesStream::for_openai_with_request(4, "mock/mock-model", Some(&request));
        let mut output = String::new();
        for data in [
            json!({
                "choices": [{"index": 0, "delta": {"reasoning_content": "Think"}, "finish_reason": null}]
            }),
            json!({
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_lookup",
                    "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"key\":"}
                }]}, "finish_reason": null}]
            }),
            json!({
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": "\"x\"}"}
                }]}, "finish_reason": "tool_calls"}]
            }),
        ] {
            for frame in stream.on_event(&SseEvent {
                data: data.to_string(),
                ..SseEvent::default()
            }) {
                output.push_str(std::str::from_utf8(&frame).expect("UTF-8 event"));
            }
        }
        for frame in stream.on_event(&SseEvent {
            data: "[DONE]".to_string(),
            ..SseEvent::default()
        }) {
            output.push_str(std::str::from_utf8(&frame).expect("UTF-8 event"));
        }
        let created = output
            .find("event: response.created")
            .expect("created event");
        let reasoning = output
            .find("event: response.reasoning_summary_text.delta")
            .expect("reasoning event");
        let arguments = output
            .find("event: response.function_call_arguments.delta")
            .expect("arguments event");
        let arguments_done = output
            .find("event: response.function_call_arguments.done")
            .expect("arguments done event");
        let completed = output
            .find("event: response.completed")
            .expect("completed event");
        assert!(created < reasoning);
        assert!(reasoning < arguments);
        assert!(arguments < arguments_done);
        assert!(arguments_done < completed);
        assert!(output.contains("\"reasoning\":{\"effort\":\"low\",\"summary\":\"auto\"}"));
        assert!(output.contains("\"status\":\"incomplete\""));
        assert!(output.contains("\"incomplete_details\":{\"reason\":\"tool_calls\"}"));
        assert!(
            output.contains("\"required_action\":{\"tool_calls\""),
            "stream output did not contain required_action: {output}"
        );
        assert!(output.contains("\"type\":\"submit_tool_outputs\""));
        assert!(output.contains("\"id\":\"call_lookup\""));
    }

    #[test]
    fn converts_chat_response_envelope() {
        let response = chat_response_to_responses(
            &json!({
                "id": "chatcmpl-1",
                "created": 7,
                "choices": [{
                    "message": {"role": "assistant", "content": "Hello"},
                    "finish_reason": "stop"
                }]
            }),
            "gpt-4.1",
            &TokenUsage {
                input_tokens: 5,
                output_tokens: 3,
                cached_input_tokens: 0,
                reasoning_tokens: 0,
                estimated: false,
            },
        );
        assert_eq!(response["object"], "response");
        assert_eq!(response["output"][0]["content"][0]["text"], "Hello");
        assert_eq!(response["required_action"], Value::Null);
        assert_eq!(response["usage"]["total_tokens"], 8);
    }
}
