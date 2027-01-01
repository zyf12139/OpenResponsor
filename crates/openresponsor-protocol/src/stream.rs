use std::collections::HashMap;

use openresponsor_core::TokenUsage;
use serde_json::{json, Value};

use crate::anthropic::AnthropicUsageTracker;
use crate::convert::{map_stop_reason_to_anthropic, map_stop_reason_to_openai, unix_now};
use crate::openai::UsageAccumulator;
use crate::sse::SseEvent;

/// Converts parsed upstream SSE events into downstream SSE frames while tracking usage.
pub trait SseTranslator: Send {
    /// Process one upstream event and return zero or more SSE frames to forward downstream.
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>>;

    /// Flush any pending output when the upstream stream ends.
    fn finish(&mut self) -> Vec<Vec<u8>> {
        Vec::new()
    }

    /// Current usage estimate/measurement.
    fn usage(&self) -> Option<TokenUsage>;

    /// Completed Responses envelope when this translator produces one.
    fn completed_response(&self) -> Option<Value> {
        None
    }

    /// Whether a terminal marker (`[DONE]`, `message_stop`, ...) has been produced.
    fn done(&self) -> bool {
        false
    }
}

fn data_frame(value: &Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}

fn event_frame(event: &str, value: &Value) -> Vec<u8> {
    format!("event: {event}\ndata: {value}\n\n").into_bytes()
}

/// Passthrough usage tracker for OpenAI-compatible SSE streams.
#[derive(Debug)]
pub struct OpenAiPassthroughTracker {
    accumulator: UsageAccumulator,
}

impl OpenAiPassthroughTracker {
    pub fn new(input_estimate: i64) -> Self {
        Self {
            accumulator: UsageAccumulator::new(input_estimate),
        }
    }
}

impl SseTranslator for OpenAiPassthroughTracker {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        self.accumulator.consume_event(event);
        Vec::new()
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.accumulator.current_usage())
    }

    fn done(&self) -> bool {
        self.accumulator.saw_done
    }
}

/// Passthrough usage tracker for Anthropic SSE streams.
#[derive(Debug)]
pub struct AnthropicPassthroughTracker {
    tracker: AnthropicUsageTracker,
    input_estimate: i64,
}

impl AnthropicPassthroughTracker {
    pub fn new(input_estimate: i64) -> Self {
        Self {
            tracker: AnthropicUsageTracker::new(),
            input_estimate,
        }
    }
}

impl SseTranslator for AnthropicPassthroughTracker {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        self.tracker.consume_event(event);
        Vec::new()
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.tracker.usage(self.input_estimate))
    }

    fn done(&self) -> bool {
        self.tracker.saw_stop() || self.tracker.saw_error()
    }
}

fn openai_chunk(
    id: &str,
    model: &str,
    created: i64,
    delta: Value,
    finish_reason: Option<&str>,
    usage: Option<Value>,
) -> Value {
    let mut chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    });
    if let Some(usage) = usage {
        chunk["usage"] = usage;
    }
    chunk
}

fn usage_to_openai(usage: &TokenUsage) -> Value {
    json!({
        "prompt_tokens": usage.input_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens + usage.output_tokens,
        "prompt_tokens_details": {"cached_tokens": usage.cached_input_tokens},
    })
}

/// Translate an Anthropic Messages SSE stream into an OpenAI Chat Completions SSE stream.
pub struct AnthropicToOpenAiStream {
    id: String,
    model: String,
    created: i64,
    started: bool,
    tool_map: HashMap<u64, usize>,
    next_tool_index: usize,
    finish_reason: Option<String>,
    finish_emitted: bool,
    done_sent: bool,
    usage: AnthropicUsageTracker,
    input_estimate: i64,
}

impl AnthropicToOpenAiStream {
    pub fn new(input_estimate: i64, model_hint: &str) -> Self {
        Self {
            id: "chatcmpl-anthropic".to_string(),
            model: model_hint.to_string(),
            created: unix_now(),
            started: false,
            tool_map: HashMap::new(),
            next_tool_index: 0,
            finish_reason: None,
            finish_emitted: false,
            done_sent: false,
            usage: AnthropicUsageTracker::new(),
            input_estimate,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.started {
            return;
        }
        self.started = true;
        let chunk = openai_chunk(
            &self.id,
            &self.model,
            self.created,
            json!({"role": "assistant"}),
            None,
            None,
        );
        out.push(data_frame(&chunk));
    }

    fn emit_finish(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.finish_emitted {
            return;
        }
        self.ensure_started(out);
        self.finish_emitted = true;
        let reason = self
            .finish_reason
            .clone()
            .unwrap_or_else(|| "stop".to_string());
        let usage = self.usage.usage(self.input_estimate);
        let chunk = openai_chunk(
            &self.id,
            &self.model,
            self.created,
            json!({}),
            Some(&reason),
            Some(usage_to_openai(&usage)),
        );
        out.push(data_frame(&chunk));
    }

    fn finish_stream(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.done_sent {
            return;
        }
        self.emit_finish(out);
        out.push(b"data: [DONE]\n\n".to_vec());
        self.done_sent = true;
    }
}

impl SseTranslator for AnthropicToOpenAiStream {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let data = event.data.trim();
        if data.is_empty() {
            return out;
        }
        if data == "[DONE]" {
            self.finish_stream(&mut out);
            return out;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return out;
        };
        self.usage.consume_json(&value);
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or_default();
        match event_type {
            "message_start" => {
                if let Some(id) = value.pointer("/message/id").and_then(Value::as_str) {
                    self.id = id.to_string();
                }
                if let Some(model) = value.pointer("/message/model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                self.ensure_started(&mut out);
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    self.ensure_started(&mut out);
                                    let chunk = openai_chunk(
                                        &self.id,
                                        &self.model,
                                        self.created,
                                        json!({"content": text}),
                                        None,
                                        None,
                                    );
                                    out.push(data_frame(&chunk));
                                }
                            }
                        }
                        Some("tool_use") => {
                            self.ensure_started(&mut out);
                            let tool_index = self.next_tool_index;
                            self.next_tool_index += 1;
                            self.tool_map.insert(index, tool_index);
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("call_unknown");
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let chunk = openai_chunk(
                                &self.id,
                                &self.model,
                                self.created,
                                json!({
                                    "tool_calls": [{
                                        "index": tool_index,
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": ""}
                                    }]
                                }),
                                None,
                                None,
                            );
                            out.push(data_frame(&chunk));
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(delta) = value.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    self.ensure_started(&mut out);
                                    let chunk = openai_chunk(
                                        &self.id,
                                        &self.model,
                                        self.created,
                                        json!({"content": text}),
                                        None,
                                        None,
                                    );
                                    out.push(data_frame(&chunk));
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            {
                                if !partial.is_empty() {
                                    self.ensure_started(&mut out);
                                    let tool_index = if let Some(mapped) = self.tool_map.get(&index)
                                    {
                                        *mapped
                                    } else {
                                        let mapped = self.next_tool_index;
                                        self.next_tool_index += 1;
                                        self.tool_map.insert(index, mapped);
                                        mapped
                                    };
                                    let chunk = openai_chunk(
                                        &self.id,
                                        &self.model,
                                        self.created,
                                        json!({
                                            "tool_calls": [{
                                                "index": tool_index,
                                                "function": {"arguments": partial}
                                            }]
                                        }),
                                        None,
                                        None,
                                    );
                                    out.push(data_frame(&chunk));
                                }
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    self.ensure_started(&mut out);
                                    let chunk = openai_chunk(
                                        &self.id,
                                        &self.model,
                                        self.created,
                                        json!({"reasoning_content": text}),
                                        None,
                                        None,
                                    );
                                    out.push(data_frame(&chunk));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish_reason = Some(map_stop_reason_to_openai(Some(reason)).to_string());
                }
            }
            "message_stop" => {
                self.finish_stream(&mut out);
            }
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Upstream Anthropic stream error");
                let error_type = value
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let chunk = json!({
                    "error": {
                        "message": message,
                        "type": error_type,
                        "code": error_type,
                    }
                });
                out.push(data_frame(&chunk));
                out.push(b"data: [DONE]\n\n".to_vec());
                self.done_sent = true;
            }
            _ => {}
        }
        out
    }

    fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.finish_stream(&mut out);
        out
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.usage.usage(self.input_estimate))
    }

    fn done(&self) -> bool {
        self.done_sent
    }
}

/// Translate an OpenAI Chat Completions SSE stream into an Anthropic Messages SSE stream.
pub struct OpenAiToAnthropicStream {
    id: String,
    model: String,
    input_estimate: i64,
    message_start_sent: bool,
    next_block_index: usize,
    text_block: Option<usize>,
    open_blocks: Vec<usize>,
    tool_blocks: HashMap<usize, usize>,
    finish_reason: Option<String>,
    done_sent: bool,
    accumulator: UsageAccumulator,
}

impl OpenAiToAnthropicStream {
    pub fn new(input_estimate: i64, model_hint: &str) -> Self {
        Self {
            id: String::new(),
            model: model_hint.to_string(),
            input_estimate,
            message_start_sent: false,
            next_block_index: 0,
            text_block: None,
            open_blocks: Vec::new(),
            tool_blocks: HashMap::new(),
            finish_reason: None,
            done_sent: false,
            accumulator: UsageAccumulator::new(input_estimate),
        }
    }

    fn ensure_message_start(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.message_start_sent {
            return;
        }
        self.message_start_sent = true;
        if self.id.is_empty() {
            self.id = format!("msg_openresponsor_{}", unix_now());
        }
        let frame = event_frame(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": self.id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.input_estimate,
                        "output_tokens": 0
                    }
                }
            }),
        );
        out.push(frame);
    }

    fn open_text_block(&mut self, out: &mut Vec<Vec<u8>>) -> usize {
        if let Some(index) = self.text_block {
            return index;
        }
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.text_block = Some(index);
        self.open_blocks.push(index);
        out.push(event_frame(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "text", "text": ""}
            }),
        ));
        index
    }

    fn close_block(&mut self, index: usize, out: &mut Vec<Vec<u8>>) {
        if let Some(position) = self.open_blocks.iter().position(|item| *item == index) {
            self.open_blocks.remove(position);
            out.push(event_frame(
                "content_block_stop",
                &json!({"type": "content_block_stop", "index": index}),
            ));
        }
    }

    fn close_text_block(&mut self, out: &mut Vec<Vec<u8>>) {
        if let Some(index) = self.text_block.take() {
            self.close_block(index, out);
        }
    }
}

impl SseTranslator for OpenAiToAnthropicStream {
    fn on_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let data = event.data.trim();
        if data.is_empty() {
            return out;
        }
        if data == "[DONE]" {
            let mut tail = self.finish();
            out.append(&mut tail);
            return out;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return out;
        };
        self.accumulator.consume_chunk(&chunk);
        if let Some(id) = chunk.get("id").and_then(Value::as_str) {
            if self.id.is_empty() {
                self.id = id.to_string();
            }
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str) {
            self.model = model.to_string();
        }
        self.ensure_message_start(&mut out);

        if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if let Some(content) = delta.get("content").and_then(Value::as_str) {
                        if !content.is_empty() {
                            let index = self.open_text_block(&mut out);
                            out.push(event_frame(
                                "content_block_delta",
                                &json!({
                                    "type": "content_block_delta",
                                    "index": index,
                                    "delta": {"type": "text_delta", "text": content}
                                }),
                            ));
                        }
                    }
                    if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                        for (position, call) in tool_calls.iter().enumerate() {
                            let tool_index = call
                                .get("index")
                                .and_then(Value::as_u64)
                                .map(|value| value as usize)
                                .unwrap_or(position);
                            let block_index = match self.tool_blocks.get(&tool_index) {
                                Some(existing) => *existing,
                                None => {
                                    self.close_text_block(&mut out);
                                    let block_index = self.next_block_index;
                                    self.next_block_index += 1;
                                    self.tool_blocks.insert(tool_index, block_index);
                                    self.open_blocks.push(block_index);
                                    let id = call
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| format!("toolu_{block_index}"));
                                    let name = call
                                        .pointer("/function/name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    out.push(event_frame(
                                        "content_block_start",
                                        &json!({
                                            "type": "content_block_start",
                                            "index": block_index,
                                            "content_block": {
                                                "type": "tool_use",
                                                "id": id,
                                                "name": name,
                                                "input": {}
                                            }
                                        }),
                                    ));
                                    block_index
                                }
                            };
                            if let Some(arguments) =
                                call.pointer("/function/arguments").and_then(Value::as_str)
                            {
                                if !arguments.is_empty() {
                                    out.push(event_frame(
                                        "content_block_delta",
                                        &json!({
                                            "type": "content_block_delta",
                                            "index": block_index,
                                            "delta": {
                                                "type": "input_json_delta",
                                                "partial_json": arguments
                                            }
                                        }),
                                    ));
                                }
                            }
                        }
                    }
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    self.finish_reason =
                        Some(map_stop_reason_to_anthropic(Some(reason)).to_string());
                }
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.done_sent {
            return out;
        }
        self.done_sent = true;
        self.ensure_message_start(&mut out);
        self.close_text_block(&mut out);
        let open_blocks = std::mem::take(&mut self.open_blocks);
        for index in open_blocks {
            out.push(event_frame(
                "content_block_stop",
                &json!({"type": "content_block_stop", "index": index}),
            ));
        }
        let usage = self.accumulator.current_usage();
        let stop_reason = self
            .finish_reason
            .clone()
            .unwrap_or_else(|| "end_turn".to_string());
        out.push(event_frame(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": {
                    "input_tokens": usage.input_tokens,
                    "cache_read_input_tokens": usage.cached_input_tokens,
                    "output_tokens": usage.output_tokens,
                }
            }),
        ));
        out.push(event_frame(
            "message_stop",
            &json!({"type": "message_stop"}),
        ));
        out
    }

    fn usage(&self) -> Option<TokenUsage> {
        Some(self.accumulator.current_usage())
    }

    fn done(&self) -> bool {
        self.done_sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;

    fn parse_frames(frames: &[Vec<u8>]) -> Vec<(Option<String>, Value)> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for frame in frames {
            events.extend(parser.feed(frame).expect("feed frame"));
        }
        events.extend(parser.finish().expect("finish"));
        events
            .into_iter()
            .map(|event| {
                let value = serde_json::from_str::<Value>(&event.data)
                    .unwrap_or_else(|_| Value::String(event.data.clone()));
                (event.event, value)
            })
            .collect()
    }

    #[test]
    fn anthropic_stream_converts_to_openai_chunks() {
        let mut translator = AnthropicToOpenAiStream::new(11, "claude-upstream");
        let mut frames = Vec::new();
        let events = [
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-upstream", "usage": {"input_tokens": 9, "cache_read_input_tokens": 1, "output_tokens": 0}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hel"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "lo"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"q\":"}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "\"rust\"}"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ];
        for value in events {
            let event = SseEvent {
                data: value.to_string(),
                ..Default::default()
            };
            frames.extend(translator.on_event(&event));
        }
        let parsed = parse_frames(&frames);
        assert_eq!(parsed[0].1["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(parsed[0].1["id"], "msg_1");
        let text: String = parsed
            .iter()
            .filter_map(|(_, value)| value.pointer("/choices/0/delta/content"))
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(text, "Hello");
        let tool_name = parsed
            .iter()
            .find_map(|(_, value)| {
                value
                    .pointer("/choices/0/delta/tool_calls/0/function/name")
                    .and_then(Value::as_str)
            })
            .expect("tool name");
        assert_eq!(tool_name, "lookup");
        let arguments: String = parsed
            .iter()
            .filter_map(|(_, value)| {
                value
                    .pointer("/choices/0/delta/tool_calls/0/function/arguments")
                    .and_then(Value::as_str)
            })
            .collect();
        assert_eq!(arguments, "{\"q\":\"rust\"}");
        let finish = parsed
            .iter()
            .find_map(|(_, value)| {
                let entry = value.pointer("/choices/0/finish_reason")?;
                entry.as_str().map(ToString::to_string)
            })
            .expect("finish reason");
        assert_eq!(finish, "tool_calls");
        assert_eq!(
            parsed.last().expect("done").1,
            Value::String("[DONE]".to_string())
        );
        let usage = translator.usage().expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cached_input_tokens, 1);
    }

    #[test]
    fn openai_stream_converts_to_anthropic_events() {
        let mut translator = OpenAiToAnthropicStream::new(20, "gpt-fallback");
        let chunks = [
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"content": "Hi "}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"content": "there"}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": ""}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"q\":"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"x\"}"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"id": "chatcmpl-1", "choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 6, "prompt_tokens_details": {"cached_tokens": 2}}}),
        ];
        let mut frames = Vec::new();
        for chunk in chunks {
            let event = SseEvent {
                data: chunk.to_string(),
                ..Default::default()
            };
            frames.extend(translator.on_event(&event));
        }
        frames.extend(translator.on_event(&SseEvent {
            data: "[DONE]".to_string(),
            ..Default::default()
        }));

        let parsed = parse_frames(&frames);
        let event_types: Vec<&str> = parsed
            .iter()
            .filter_map(|(event, _)| event.as_deref())
            .collect();
        assert_eq!(event_types.first(), Some(&"message_start"));
        assert!(event_types.contains(&"content_block_start"));
        assert!(event_types.contains(&"content_block_delta"));
        assert!(event_types.contains(&"content_block_stop"));
        assert_eq!(event_types.last(), Some(&"message_stop"));

        let text: String = parsed
            .iter()
            .filter_map(|(_, value)| {
                if value.get("type").and_then(Value::as_str) == Some("content_block_delta")
                    && value.pointer("/delta/type").and_then(Value::as_str) == Some("text_delta")
                {
                    value.pointer("/delta/text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(text, "Hi there");

        let tool_start = parsed
            .iter()
            .find(|(_, value)| {
                value.get("type").and_then(Value::as_str) == Some("content_block_start")
                    && value.pointer("/content_block/type").and_then(Value::as_str)
                        == Some("tool_use")
            })
            .expect("tool block start");
        assert_eq!(tool_start.1["content_block"]["id"], "call_1");
        assert_eq!(tool_start.1["content_block"]["name"], "lookup");

        let tool_args: String = parsed
            .iter()
            .filter_map(|(_, value)| {
                if value.get("type").and_then(Value::as_str) == Some("content_block_delta")
                    && value.pointer("/delta/type").and_then(Value::as_str)
                        == Some("input_json_delta")
                {
                    value.pointer("/delta/partial_json").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(tool_args, "{\"q\":\"x\"}");

        let message_delta = parsed
            .iter()
            .find(|(_, value)| value.get("type").and_then(Value::as_str) == Some("message_delta"))
            .expect("message_delta");
        assert_eq!(message_delta.1["delta"]["stop_reason"], "tool_use");
        assert_eq!(message_delta.1["usage"]["output_tokens"], 6);
        let usage = translator.usage().expect("usage");
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 6);
        assert_eq!(usage.cached_input_tokens, 2);
        assert!(!usage.estimated);
    }

    #[test]
    fn openai_stream_without_usage_is_estimated() {
        let mut translator = OpenAiToAnthropicStream::new(8, "model");
        let frames = translator.on_event(&SseEvent {
            data: json!({"id": "x", "choices": [{"index": 0, "delta": {"content": "abcdefgh"}, "finish_reason": null}]}).to_string(),
            ..Default::default()
        });
        assert!(!frames.is_empty());
        let end = translator.finish();
        assert!(!end.is_empty());
        let usage = translator.usage().expect("usage");
        assert_eq!(usage.input_tokens, 8);
        assert_eq!(usage.output_tokens, 2);
        assert!(usage.estimated);
    }
}
