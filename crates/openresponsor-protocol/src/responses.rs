use std::collections::HashMap;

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
    "stream",
    "temperature",
    "tool_choice",
    "tools",
    "top_p",
    "user",
];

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
                    "input_image" | "image" | "image_url" => {
                        return Err(conversion_error(format!(
                            "Responses content part '{part_type}' is not supported yet"
                        )));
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
    if messages.is_empty() {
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

    Ok(Value::Object(chat))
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

fn response_usage(usage: &TokenUsage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens + usage.output_tokens,
        "input_tokens_details": {"cached_tokens": usage.cached_input_tokens},
        "output_tokens_details": {"reasoning_tokens": usage.reasoning_tokens},
    })
}

/// Convert a Chat Completions response into an OpenAI Responses envelope.
pub fn chat_response_to_responses(
    chat: &Value,
    requested_model: &str,
    usage: &TokenUsage,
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
    let mut status = "completed";
    let mut incomplete_details = Value::Null;

    if let Some(choices) = chat.get("choices").and_then(Value::as_array) {
        for (index, choice) in choices.iter().enumerate() {
            let message = choice.get("message").cloned().unwrap_or(Value::Null);
            let text = text_from_content(message.get("content"));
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
                    "id": format!("fc_{id}_{tool_index}"),
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                    "status": "completed",
                }));
            }
            if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
                status = "incomplete";
                incomplete_details = json!({"reason": "max_output_tokens"});
            }
        }
    }

    json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": status,
        "incomplete_details": incomplete_details,
        "model": requested_model,
        "output": output,
        "parallel_tool_calls": true,
        "usage": response_usage(usage),
    })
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
    tool_calls: HashMap<usize, ToolCallState>,
    finish_reason: Option<String>,
    done: bool,
}

impl ResponsesStream {
    pub fn for_openai(input_estimate: i64, model_hint: &str) -> Self {
        Self {
            source: StreamSource::OpenAi(UsageAccumulator::new(input_estimate)),
            response_id: format!("resp_{}_{}", model_hint.replace('/', "_"), unix_now()),
            model: model_hint.to_string(),
            created_at: unix_now(),
            started: false,
            message_started: false,
            text: String::new(),
            tool_calls: HashMap::new(),
            finish_reason: None,
            done: false,
        }
    }

    pub fn for_anthropic(input_estimate: i64, model_hint: &str) -> Self {
        Self {
            source: StreamSource::Anthropic(AnthropicToOpenAiStream::new(
                input_estimate,
                model_hint,
            )),
            response_id: format!("resp_{}_{}", model_hint.replace('/', "_"), unix_now()),
            model: model_hint.to_string(),
            created_at: unix_now(),
            started: false,
            message_started: false,
            text: String::new(),
            tool_calls: HashMap::new(),
            finish_reason: None,
            done: false,
        }
    }

    fn usage_now(&self) -> TokenUsage {
        match &self.source {
            StreamSource::OpenAi(tracker) => tracker.current_usage(),
            StreamSource::Anthropic(translator) => translator.usage().unwrap_or_default(),
        }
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
        out.push(event_frame(
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "id": format!("msg_{}", self.response_id),
                    "status": "in_progress",
                    "role": "assistant",
                    "content": [],
                },
            }),
        ));
    }

    fn consume_chat_chunk(&mut self, chunk: &Value, out: &mut Vec<Vec<u8>>) {
        let Some(choice) = chunk.pointer("/choices/0") else {
            return;
        };
        let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                self.ensure_message_started(out);
                self.text.push_str(text);
                out.push(event_frame(
                    "response.output_text.delta",
                    &json!({
                        "type": "response.output_text.delta",
                        "item_id": format!("msg_{}", self.response_id),
                        "output_index": 0,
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
                let entry = self.tool_calls.entry(index).or_insert_with(|| {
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
                    let output_index = index + 1;
                    out.push(event_frame(
                        "response.output_item.added",
                        &json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "function_call",
                                "id": format!("fc_{}_{}", self.response_id, index),
                                "call_id": id,
                                "name": name,
                                "arguments": "",
                                "status": "in_progress",
                            },
                        }),
                    ));
                    ToolCallState {
                        id,
                        name,
                        arguments: String::new(),
                        output_index,
                    }
                });
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    entry.id = id.to_string();
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str)
                {
                    entry.arguments.push_str(arguments);
                    out.push(event_frame(
                        "response.function_call_arguments.delta",
                        &json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": format!("fc_{}_{}", self.response_id, index),
                            "output_index": entry.output_index,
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
        self.ensure_message_started(out);
        if !self.text.is_empty() {
            out.push(event_frame(
                "response.output_text.done",
                &json!({
                    "type": "response.output_text.done",
                    "item_id": format!("msg_{}", self.response_id),
                    "output_index": 0,
                    "content_index": 0,
                    "text": self.text,
                }),
            ));
        }
        for call in self.tool_calls.values() {
            out.push(event_frame(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "output_index": call.output_index,
                    "item": {
                        "type": "function_call",
                        "id": format!("fc_{}_{}", self.response_id, call.output_index - 1),
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments,
                        "status": "completed",
                    },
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
        let response = chat_response_to_responses(&chat, &self.model, &self.usage_now());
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
    fn rejects_unknown_fields_with_names() {
        let error = responses_to_chat_request(&json!({
            "model": "gpt-4.1",
            "input": "Hi",
            "previous_response_id": "resp_old"
        }))
        .expect_err("unsupported field");
        assert!(error.0.contains("previous_response_id"));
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
        assert_eq!(response["usage"]["total_tokens"], 8);
    }
}
