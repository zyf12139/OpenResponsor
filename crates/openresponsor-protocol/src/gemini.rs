use std::collections::HashMap;

use openresponsor_core::TokenUsage;
use serde_json::{json, Map, Value};

use crate::convert::{unix_now, ConversionError};
use crate::sse::SseEvent;
use crate::stream::SseTranslator;

fn conversion_error(message: impl Into<String>) -> ConversionError {
    ConversionError(message.into())
}

fn content_parts(content: Option<&Value>) -> Result<Vec<Value>, ConversionError> {
    match content {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => Ok(vec![json!({"text": text})]),
        Some(Value::Array(parts)) => {
            let mut result = Vec::with_capacity(parts.len());
            for part in parts {
                let object = part
                    .as_object()
                    .ok_or_else(|| conversion_error("message content parts must be objects"))?;
                match object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "text" | "input_text" | "output_text" => {
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            conversion_error("text content parts must include a string 'text'")
                        })?;
                        result.push(json!({"text": text}));
                    }
                    "image_url" | "input_image" | "image" | "file" => {
                        return Err(conversion_error(
                            "Gemini native provider does not support image or file content yet",
                        ));
                    }
                    other => {
                        return Err(conversion_error(format!(
                            "unsupported message content part type '{other}' for Gemini"
                        )));
                    }
                }
            }
            Ok(result)
        }
        Some(_) => Err(conversion_error(
            "message content must be a string, null, or an array of text parts",
        )),
    }
}

fn tool_arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(object)) => Value::Object(object.clone()),
        Some(Value::String(text)) => serde_json::from_str(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    }
}

fn tool_result(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(object)) => Value::Object(object.clone()),
        Some(Value::String(text)) => {
            serde_json::from_str(text).unwrap_or_else(|_| json!({"result": text}))
        }
        Some(other) => other.clone(),
        None => json!({}),
    }
}

fn normalize_gemini_schema(value: &Value) -> Result<Value, ConversionError> {
    let object = value
        .as_object()
        .ok_or_else(|| conversion_error("function tool schema must be an object"))?;
    let mut normalized = Map::new();
    for (key, value) in object {
        match key.as_str() {
            "additionalProperties" => {
                return Err(conversion_error(
                    "Gemini function schemas do not support 'additionalProperties'",
                ));
            }
            "type" => {
                if let Some(kind) = value.as_str() {
                    normalized.insert(key.clone(), Value::String(kind.to_ascii_uppercase()));
                } else {
                    return Err(conversion_error("function schema 'type' must be a string"));
                }
            }
            "properties" => {
                let properties = value.as_object().ok_or_else(|| {
                    conversion_error("function schema 'properties' must be an object")
                })?;
                let mut converted = Map::new();
                for (name, schema) in properties {
                    converted.insert(name.clone(), normalize_gemini_schema(schema)?);
                }
                normalized.insert(key.clone(), Value::Object(converted));
            }
            "items" => {
                normalized.insert(key.clone(), normalize_gemini_schema(value)?);
            }
            _ => {
                normalized.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(Value::Object(normalized))
}

fn convert_tools(value: &Value) -> Result<Value, ConversionError> {
    let tools = value
        .as_array()
        .ok_or_else(|| conversion_error("'tools' must be an array"))?;
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        let object = tool
            .as_object()
            .ok_or_else(|| conversion_error("each tool must be an object"))?;
        if object.get("type").and_then(Value::as_str) != Some("function") {
            return Err(conversion_error(
                "Gemini native provider supports only function tools",
            ));
        }
        let function = object
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| conversion_error("function tools must include a 'function' object"))?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| conversion_error("function tools must include a non-empty 'name'"))?;
        let mut declaration = Map::new();
        declaration.insert("name".to_string(), json!(name));
        if let Some(description) = function.get("description") {
            if !description.is_string() {
                return Err(conversion_error(
                    "function tool 'description' must be a string",
                ));
            }
            declaration.insert("description".to_string(), description.clone());
        }
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        declaration.insert(
            "parameters".to_string(),
            normalize_gemini_schema(&parameters)?,
        );
        declarations.push(Value::Object(declaration));
    }
    Ok(json!([{"functionDeclarations": declarations}]))
}

fn tool_choice(value: &Value) -> Result<Value, ConversionError> {
    match value {
        Value::String(choice) => match choice.as_str() {
            "auto" => Ok(json!({"functionCallingConfig": {"mode": "AUTO"}})),
            "none" => Ok(json!({"functionCallingConfig": {"mode": "NONE"}})),
            "required" => Ok(json!({"functionCallingConfig": {"mode": "ANY"}})),
            _ => Err(conversion_error(
                "'tool_choice' must be 'auto', 'none', 'required', or a function choice",
            )),
        },
        Value::Object(object) => {
            let name = object
                .get("name")
                .or_else(|| {
                    object
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|function| function.get("name"))
                })
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    conversion_error("function tool_choice must include a string 'name'")
                })?;
            Ok(json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": [name]
                }
            }))
        }
        _ => Err(conversion_error(
            "'tool_choice' must be 'auto', 'none', 'required', or a function choice",
        )),
    }
}

/// Convert the OpenAI Chat Completions IR into Gemini's generateContent request shape.
pub fn openai_to_gemini_request(openai: &Value) -> Result<Value, ConversionError> {
    let object = openai
        .as_object()
        .ok_or_else(|| conversion_error("request body must be an object"))?;
    let supported = [
        "model",
        "messages",
        "tools",
        "tool_choice",
        "temperature",
        "top_p",
        "max_tokens",
        "max_completion_tokens",
        "stop",
        "stream",
        "stream_options",
        "parallel_tool_calls",
    ];
    let unsupported: Vec<&str> = object
        .keys()
        .filter_map(|key| (!supported.contains(&key.as_str())).then_some(key.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return Err(conversion_error(format!(
            "unsupported Gemini provider field(s): {}",
            unsupported.join(", ")
        )));
    }

    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| conversion_error("'messages' must be an array"))?;
    if messages.is_empty() {
        return Err(conversion_error("'messages' must not be empty"));
    }

    let mut contents = Vec::new();
    let mut system_parts = Vec::new();
    let mut tool_names = HashMap::new();

    for message in messages {
        let message = message
            .as_object()
            .ok_or_else(|| conversion_error("each message must be an object"))?;
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match role {
            "system" | "developer" => {
                system_parts.extend(content_parts(message.get("content"))?);
            }
            "user" => {
                let parts = content_parts(message.get("content"))?;
                if parts.is_empty() {
                    return Err(conversion_error("user messages must include content"));
                }
                contents.push(json!({"role": "user", "parts": parts}));
            }
            "assistant" => {
                let mut parts = content_parts(message.get("content"))?;
                if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in tool_calls {
                        let function =
                            call.get("function")
                                .and_then(Value::as_object)
                                .ok_or_else(|| {
                                    conversion_error("tool calls must include a 'function' object")
                                })?;
                        let name = function
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|name| !name.trim().is_empty())
                            .ok_or_else(|| {
                                conversion_error(
                                    "tool calls must include a non-empty function name",
                                )
                            })?;
                        let id = call.get("id").and_then(Value::as_str).unwrap_or(name);
                        tool_names.insert(id.to_string(), name.to_string());
                        parts.push(json!({
                            "functionCall": {
                                "name": name,
                                "args": tool_arguments(function.get("arguments"))
                            }
                        }));
                    }
                }
                if parts.is_empty() {
                    return Err(conversion_error(
                        "assistant messages must include text or tool calls",
                    ));
                }
                contents.push(json!({"role": "model", "parts": parts}));
            }
            "tool" => {
                let call_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| conversion_error("tool messages must include 'tool_call_id'"))?;
                let name = tool_names
                    .get(call_id)
                    .cloned()
                    .unwrap_or_else(|| call_id.to_string());
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": name,
                            "response": tool_result(message.get("content"))
                        }
                    }]
                }));
            }
            other => {
                return Err(conversion_error(format!(
                    "unsupported message role '{other}' for Gemini"
                )));
            }
        }
    }
    if contents.is_empty() {
        return Err(conversion_error(
            "messages must include a user or assistant turn",
        ));
    }

    let mut request = Map::new();
    request.insert("contents".to_string(), Value::Array(contents));
    if !system_parts.is_empty() {
        request.insert(
            "systemInstruction".to_string(),
            json!({"parts": system_parts}),
        );
    }

    let mut generation = Map::new();
    if let Some(value) = object.get("temperature").filter(|value| value.is_number()) {
        generation.insert("temperature".to_string(), value.clone());
    }
    if let Some(value) = object.get("top_p").filter(|value| value.is_number()) {
        generation.insert("topP".to_string(), value.clone());
    }
    if let Some(value) = object
        .get("max_completion_tokens")
        .or_else(|| object.get("max_tokens"))
        .filter(|value| value.is_number())
    {
        generation.insert("maxOutputTokens".to_string(), value.clone());
    }
    if let Some(stop) = object.get("stop") {
        let sequences = match stop {
            Value::String(text) => vec![Value::String(text.clone())],
            Value::Array(items) if items.iter().all(Value::is_string) => items.clone(),
            _ => {
                return Err(conversion_error(
                    "'stop' must be a string or an array of strings",
                ));
            }
        };
        request.insert(
            "generationConfig".to_string(),
            json!({"stopSequences": sequences}),
        );
    }
    if !generation.is_empty() {
        request
            .entry("generationConfig".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(config) = request
            .get_mut("generationConfig")
            .and_then(Value::as_object_mut)
        {
            config.extend(generation);
        }
    }

    if let Some(tools) = object.get("tools") {
        request.insert("tools".to_string(), convert_tools(tools)?);
        if let Some(choice) = object.get("tool_choice") {
            request.insert("toolConfig".to_string(), tool_choice(choice)?);
        }
    } else if object.contains_key("tool_choice") {
        return Err(conversion_error("'tool_choice' requires 'tools'"));
    }
    if object.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false)
        && object
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
    {
        return Err(conversion_error(
            "Gemini native provider cannot guarantee parallel_tool_calls=false",
        ));
    }
    Ok(Value::Object(request))
}

fn finish_reason(reason: Option<&str>) -> &'static str {
    match reason.unwrap_or("STOP") {
        "MAX_TOKENS" => "length",
        "SAFETY" | "RECITATION" => "content_filter",
        _ => "stop",
    }
}

fn usage_from_metadata(metadata: Option<&Value>, input_estimate: i64) -> TokenUsage {
    let input = metadata
        .and_then(|value| value.get("promptTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(input_estimate);
    let output = metadata
        .and_then(|value| value.get("candidatesTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cached = metadata
        .and_then(|value| value.get("cachedContentTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        reasoning_tokens: 0,
        estimated: metadata.is_none(),
    }
}

pub fn gemini_usage_from_response(response: &Value, input_estimate: i64) -> TokenUsage {
    usage_from_metadata(response.get("usageMetadata"), input_estimate)
}

/// Convert a Gemini generateContent response into OpenAI Chat Completions IR.
pub fn gemini_response_to_openai(
    response: &Value,
    model: &str,
    input_estimate: i64,
) -> Result<Value, ConversionError> {
    let candidate = response
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .ok_or_else(|| conversion_error("Gemini response did not include a candidate"))?;
    let content = candidate
        .get("content")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let parts = content
        .get("parts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if let Some(piece) = part.get("text").and_then(Value::as_str) {
            text.push_str(piece);
        }
        if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": call
                        .get("args")
                        .map(|args| serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string()))
                        .unwrap_or_else(|| "{}".to_string())
                }
            }));
        }
    }
    let message = json!({
        "role": "assistant",
        "content": if text.is_empty() && !tool_calls.is_empty() { Value::Null } else { Value::String(text) },
        "tool_calls": if tool_calls.is_empty() { Value::Null } else { Value::Array(tool_calls) }
    });
    let mut message = message;
    if message.get("tool_calls") == Some(&Value::Null) {
        message
            .as_object_mut()
            .expect("message object")
            .remove("tool_calls");
    }
    let usage = usage_from_metadata(response.get("usageMetadata"), input_estimate);
    let mut output = json!({
        "id": format!("chatcmpl-gemini-{}", unix_now()),
        "object": "chat.completion",
        "created": unix_now(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason(candidate.get("finishReason").and_then(Value::as_str))
        }]
    });
    if response.get("usageMetadata").is_some() {
        output["usage"] = json!({
            "prompt_tokens": usage.input_tokens,
            "completion_tokens": usage.output_tokens,
            "total_tokens": usage.input_tokens + usage.output_tokens,
            "prompt_tokens_details": {"cached_tokens": usage.cached_input_tokens}
        });
    }
    Ok(output)
}

fn data_frame(value: &Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}

fn openai_chunk(
    id: &str,
    model: &str,
    created: i64,
    delta: Value,
    finish: Option<&str>,
    usage: Option<&TokenUsage>,
) -> Value {
    let mut chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish
        }]
    });
    if let Some(usage) = usage {
        chunk["usage"] = json!({
            "prompt_tokens": usage.input_tokens,
            "completion_tokens": usage.output_tokens,
            "total_tokens": usage.input_tokens + usage.output_tokens,
            "prompt_tokens_details": {"cached_tokens": usage.cached_input_tokens}
        });
    }
    chunk
}

pub struct GeminiToOpenAiStream {
    id: String,
    model: String,
    created: i64,
    started: bool,
    finish_reason: Option<String>,
    finish_emitted: bool,
    done_sent: bool,
    input_estimate: i64,
    usage: Option<TokenUsage>,
    output_chars: usize,
    next_tool_index: usize,
}

impl GeminiToOpenAiStream {
    pub fn new(input_estimate: i64, model_hint: &str) -> Self {
        Self {
            id: format!("chatcmpl-gemini-{}", unix_now()),
            model: model_hint.to_string(),
            created: unix_now(),
            started: false,
            finish_reason: None,
            finish_emitted: false,
            done_sent: false,
            input_estimate,
            usage: None,
            output_chars: 0,
            next_tool_index: 0,
        }
    }

    fn ensure_started(&mut self, output: &mut Vec<Vec<u8>>) {
        if self.started {
            return;
        }
        self.started = true;
        output.push(data_frame(&openai_chunk(
            &self.id,
            &self.model,
            self.created,
            json!({"role": "assistant"}),
            None,
            None,
        )));
    }

    fn current_usage(&self) -> TokenUsage {
        self.usage.clone().unwrap_or_else(|| TokenUsage {
            input_tokens: self.input_estimate,
            output_tokens: self.output_chars.div_ceil(4) as i64,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            estimated: true,
        })
    }

    fn finish_stream(&mut self, output: &mut Vec<Vec<u8>>) {
        if self.done_sent {
            return;
        }
        self.ensure_started(output);
        if !self.finish_emitted {
            self.finish_emitted = true;
            let usage = self.current_usage();
            output.push(data_frame(&openai_chunk(
                &self.id,
                &self.model,
                self.created,
                json!({}),
                Some(self.finish_reason.as_deref().unwrap_or("stop")),
                Some(&usage),
            )));
        }
        output.push(b"data: [DONE]\n\n".to_vec());
        self.done_sent = true;
    }
}

impl SseTranslator for GeminiToOpenAiStream {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        let mut output = Vec::new();
        let data = event.data.trim();
        if data.is_empty() || self.done_sent {
            return output;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return output;
        };
        if value.get("error").is_some() {
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini stream error");
            output.push(data_frame(&json!({
                "error": {
                    "message": message,
                    "type": "upstream_error",
                    "code": "upstream_error"
                }
            })));
            output.push(b"data: [DONE]\n\n".to_vec());
            self.done_sent = true;
            return output;
        }
        if let Some(metadata) = value.get("usageMetadata") {
            self.usage = Some(usage_from_metadata(Some(metadata), self.input_estimate));
        }
        if let Some(candidate) = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
        {
            self.ensure_started(&mut output);
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            self.output_chars += text.chars().count();
                            output.push(data_frame(&openai_chunk(
                                &self.id,
                                &self.model,
                                self.created,
                                json!({"content": text}),
                                None,
                                None,
                            )));
                        }
                    }
                    if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
                        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
                        let tool_index = self.next_tool_index;
                        self.next_tool_index += 1;
                        let id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("call_{tool_index}"));
                        let arguments = call
                            .get("args")
                            .map(|args| {
                                serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string())
                            })
                            .unwrap_or_else(|| "{}".to_string());
                        output.push(data_frame(&openai_chunk(
                            &self.id,
                            &self.model,
                            self.created,
                            json!({
                                "tool_calls": [{
                                    "index": tool_index,
                                    "id": id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": arguments}
                                }]
                            }),
                            None,
                            None,
                        )));
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                self.finish_reason = Some(finish_reason(Some(reason)).to_string());
            }
        }
        output
    }

    fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut output = Vec::new();
        self.finish_stream(&mut output);
        output
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.current_usage())
    }

    fn done(&self) -> bool {
        self.done_sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_text_system_and_tools() {
        let request = json!({
            "model": "gemini-1.5-flash",
            "messages": [
                {"role": "system", "content": "Be concise"},
                {"role": "user", "content": "What is the weather?"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "weather",
                    "description": "Get weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }
            }],
            "tool_choice": "auto",
            "temperature": 0.2
        });
        let converted = openai_to_gemini_request(&request).expect("conversion");
        assert_eq!(converted["contents"][0]["role"], "user");
        assert_eq!(
            converted["systemInstruction"]["parts"][0]["text"],
            "Be concise"
        );
        assert_eq!(
            converted["tools"][0]["functionDeclarations"][0]["name"],
            "weather"
        );
        assert_eq!(
            converted["tools"][0]["functionDeclarations"][0]["parameters"]["type"],
            "OBJECT"
        );
        assert_eq!(converted["generationConfig"]["temperature"], 0.2);
    }

    #[test]
    fn converts_function_response() {
        let request = json!({
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"temp\": 20}"}
            ]
        });
        let converted = openai_to_gemini_request(&request).expect("conversion");
        assert_eq!(
            converted["contents"][1]["parts"][0]["functionResponse"]["name"],
            "weather"
        );
        assert_eq!(
            converted["contents"][1]["parts"][0]["functionResponse"]["response"]["temp"],
            20
        );
    }

    #[test]
    fn rejects_unsupported_fields() {
        let request = json!({"messages": [], "response_format": {"type": "json_object"}});
        let error = openai_to_gemini_request(&request).expect_err("must reject");
        assert!(error.to_string().contains("response_format"));
    }

    #[test]
    fn converts_response_and_usage() {
        let response = json!({
            "candidates": [{
                "content": {"parts": [{"text": "hello"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 7,
                "candidatesTokenCount": 3,
                "totalTokenCount": 10
            }
        });
        let converted =
            gemini_response_to_openai(&response, "gemini/gemini-1.5-flash", 7).expect("conversion");
        assert_eq!(converted["choices"][0]["message"]["content"], "hello");
        assert_eq!(converted["usage"]["prompt_tokens"], 7);
        assert_eq!(converted["usage"]["completion_tokens"], 3);
    }
}
