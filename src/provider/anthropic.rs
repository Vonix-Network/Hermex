//! Anthropic Messages API encoder/decoder.
//!
//! Request shape: top-level `model`, `max_tokens`, optional `system`, `messages`
//! with content blocks, `tools` with `input_schema`, and `stream`. Responses are
//! decoded from `content[]` blocks (`text`, `tool_use`, `thinking`,
//! `redacted_thinking`), `stop_reason` and `usage`; streaming follows the
//! Messages SSE event sequence.

use super::api_mode::{
    append_content, as_malformed, for_each_sse_event, parse_arguments, parse_json_object,
    push_tool_call, serialize_object, usage_u64, validate_request_messages, validate_system,
    validate_tool_definitions,
};
use super::{
    validate_tool_name, CompletionMode, DeltaSink, ProviderDelta, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderToolCall, Usage, MAX_ASSISTANT_CONTENT_BYTES,
    MAX_PROVIDER_TOOL_CALLS, MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES,
    MAX_PROVIDER_TOOL_CALL_ID_BYTES,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const MESSAGES_PATH: &str = "/v1/messages";

#[derive(Debug, Clone, Copy)]
pub struct AnthropicRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub max_tokens: u32,
    pub stream: bool,
    /// Place `cache_control` breakpoints on the system prompt and the last
    /// message blocks (the oracle's default native-Anthropic layout). Disabled
    /// for one-shot requests, which have no later call to read the cache.
    pub prompt_cache: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnthropicUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub thinking_tokens: Option<u64>,
}

impl AnthropicUsage {
    fn provider_usage(&self) -> Usage {
        Usage {
            // Anthropic reports uncached input directly; the canonical prompt total also
            // includes both cache buckets.
            prompt_tokens: sum_present([
                self.input_tokens,
                self.cache_read_input_tokens,
                self.cache_creation_input_tokens,
            ]),
            completion_tokens: self.output_tokens,
            cached_tokens: self.cache_read_input_tokens,
            cache_creation_tokens: self.cache_creation_input_tokens,
            reasoning_tokens: self.thinking_tokens,
            cost_usd: None,
        }
    }
}

fn sum_present(values: [Option<u64>; 3]) -> Option<u64> {
    values.into_iter().flatten().reduce(u64::saturating_add)
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnthropicResponse {
    pub response: ProviderResponse,
    pub thinking: Vec<String>,
    pub usage: AnthropicUsage,
}

pub fn encode_request(request: &AnthropicRequest<'_>) -> Result<Value, ProviderError> {
    validate_request_messages(request.model, request.messages)?;
    validate_tool_definitions(request.tools)?;
    if request.max_tokens == 0 {
        return Err(ProviderError::invalid_request(
            "anthropic messages requests require a positive max_tokens",
        ));
    }
    let cache = request.prompt_cache && !is_one_shot(request.messages, request.tools);
    let message_breakpoints = if !cache {
        0
    } else if request.system.is_some() {
        3
    } else {
        4
    };
    let messages = encode_messages(request.messages, message_breakpoints)?;
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("max_tokens".into(), json!(request.max_tokens));
    if let Some(system) = request.system {
        validate_system(system)?;
        if cache {
            body.insert(
                "system".into(),
                json!([{"type": "text", "text": system, "cache_control": cache_marker()}]),
            );
        } else {
            body.insert("system".into(), json!(system));
        }
    }
    body.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        body.insert("tools".into(), encode_tools(request.tools)?);
    }
    body.insert("stream".into(), json!(request.stream));
    Ok(Value::Object(body))
}

fn cache_marker() -> Value {
    json!({"type": "ephemeral"})
}

/// The oracle skips cache markers for a request no later call can read back:
/// no tools, at most one user turn, and no assistant/tool history.
fn is_one_shot(messages: &[ProviderMessage], tools: &[Value]) -> bool {
    if !tools.is_empty() {
        return false;
    }
    let mut users = 0usize;
    for message in messages {
        match message.role {
            ProviderMessageRole::User => users = users.saturating_add(1),
            ProviderMessageRole::Assistant | ProviderMessageRole::Tool => return false,
        }
    }
    users <= 1
}

fn encode_messages(
    messages: &[ProviderMessage],
    message_breakpoints: usize,
) -> Result<Vec<Value>, ProviderError> {
    let mut encoded = Vec::with_capacity(messages.len());
    let mut merging_tool_results = false;
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            ProviderMessageRole::User => {
                if !message.tool_calls.is_empty()
                    || message.tool_call_id.is_some()
                    || message.name.is_some()
                {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic user message {index} carries tool-call fields"
                    )));
                }
                if message.content.trim().is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic user message {index} content must not be empty"
                    )));
                }
                encoded.push(json!({"role": "user", "content": message.content}));
                merging_tool_results = false;
            }
            ProviderMessageRole::Assistant => {
                if message.tool_call_id.is_some() || message.name.is_some() {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic assistant message {index} carries tool-result fields"
                    )));
                }
                if message.tool_calls.len() > MAX_PROVIDER_TOOL_CALLS {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic assistant message {index} exceeds the tool-call cap"
                    )));
                }
                let mut blocks = Vec::new();
                if !message.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.content}));
                }
                let mut seen_ids = BTreeSet::new();
                for (call_index, call) in message.tool_calls.iter().enumerate() {
                    let id = sanitize_tool_id(&call.id).map_err(|error| {
                        ProviderError::invalid_request(format!(
                            "anthropic assistant message {index} tool call {call_index}: {}",
                            error.message
                        ))
                    })?;
                    if !seen_ids.insert(id.clone()) {
                        return Err(ProviderError::invalid_request(format!(
                            "anthropic assistant message {index} tool call {call_index} repeats a tool id"
                        )));
                    }
                    validate_tool_name(&call.name)?;
                    let input = parse_arguments(
                        &call.arguments,
                        &format!("anthropic assistant message {index} tool call {call_index}"),
                    )?;
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": call.name,
                        "input": Value::Object(input),
                    }));
                }
                if blocks.is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic assistant message {index} has no content blocks"
                    )));
                }
                encoded.push(json!({"role": "assistant", "content": blocks}));
                merging_tool_results = false;
            }
            ProviderMessageRole::Tool => {
                if !message.tool_calls.is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "anthropic tool message {index} carries tool calls"
                    )));
                }
                let raw_id = message.tool_call_id.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "anthropic tool message {index} is missing its tool_call_id"
                    ))
                })?;
                let id = sanitize_tool_id(raw_id)?;
                let name = message.name.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "anthropic tool message {index} is missing its tool name"
                    ))
                })?;
                validate_tool_name(name)?;
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": message.content,
                });
                if merging_tool_results {
                    let last = encoded.last_mut().ok_or_else(|| {
                        ProviderError::invalid_request(
                            "anthropic tool result has no preceding user turn",
                        )
                    })?;
                    let blocks = last
                        .get_mut("content")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| {
                            ProviderError::invalid_request(
                                "anthropic tool result cannot merge into the preceding turn",
                            )
                        })?;
                    blocks.push(block);
                } else {
                    encoded.push(json!({"role": "user", "content": [block]}));
                    merging_tool_results = true;
                }
            }
        }
    }
    if message_breakpoints > 0 {
        for turn in encoded.iter_mut().rev().take(message_breakpoints) {
            mark_last_content_block(turn)?;
        }
    }
    Ok(encoded)
}

/// Native Anthropic accepts `cache_control` on the last content block of a
/// message, including a `tool_result` block (the adapter relocates a top-level
/// role:tool marker there). A string user turn becomes one text part so the
/// breakpoint has a block to sit on.
fn mark_last_content_block(turn: &mut Value) -> Result<(), ProviderError> {
    let content = turn.get_mut("content").ok_or_else(|| {
        ProviderError::invalid_request("anthropic cache marker found a turn without content")
    })?;
    match content {
        Value::String(text) => {
            let text = std::mem::take(text);
            *content = Value::Array(vec![
                json!({"type": "text", "text": text, "cache_control": cache_marker()}),
            ]);
        }
        Value::Array(blocks) => {
            let last = blocks.last_mut().ok_or_else(|| {
                ProviderError::invalid_request(
                    "anthropic cache marker found an empty content block list",
                )
            })?;
            let object = last.as_object_mut().ok_or_else(|| {
                ProviderError::invalid_request(
                    "anthropic cache marker found a non-object content block",
                )
            })?;
            object.insert("cache_control".into(), cache_marker());
        }
        _ => {
            return Err(ProviderError::invalid_request(
                "anthropic cache marker found an unsupported content shape",
            ))
        }
    }
    Ok(())
}

fn encode_tools(tools: &[Value]) -> Result<Value, ProviderError> {
    let mut seen_names = BTreeSet::new();
    let mut encoded = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let tool = tool.as_object().ok_or_else(|| {
            ProviderError::invalid_request(format!(
                "anthropic tool definition {index} is not an object"
            ))
        })?;
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "anthropic tool definition {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "anthropic tool definition {index} has no string function.name"
                ))
            })?;
        validate_tool_name(name)?;
        if !seen_names.insert(name.to_owned()) {
            return Err(ProviderError::invalid_request(format!(
                "anthropic tool definition {index} repeats a tool name"
            )));
        }
        let description = match function.get("description") {
            None | Some(Value::Null) => "",
            Some(Value::String(description)) => description.as_str(),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "anthropic tool definition {index} function.description is not a string"
                )))
            }
        };
        let schema = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        if !schema.is_object() {
            return Err(ProviderError::invalid_request(format!(
                "anthropic tool definition {index} input schema is not an object"
            )));
        }
        let mut encoded_tool = Map::new();
        encoded_tool.insert("name".into(), json!(name));
        encoded_tool.insert("description".into(), json!(description));
        encoded_tool.insert("input_schema".into(), schema);
        if let Some(cache_control) = tool.get("cache_control") {
            if !cache_control.is_object() {
                return Err(ProviderError::invalid_request(format!(
                    "anthropic tool definition {index} cache_control is not an object"
                )));
            }
            encoded_tool.insert("cache_control".into(), cache_control.clone());
        }
        encoded.push(Value::Object(encoded_tool));
    }
    Ok(Value::Array(encoded))
}

fn sanitize_tool_id(raw: &str) -> Result<String, ProviderError> {
    if raw.is_empty() || raw.len() > MAX_PROVIDER_TOOL_CALL_ID_BYTES {
        return Err(ProviderError::invalid_request(
            "anthropic tool call has an invalid id",
        ));
    }
    Ok(raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect())
}

pub fn decode_response(body: &[u8]) -> Result<AnthropicResponse, ProviderError> {
    let object = parse_json_object(body, "anthropic response")?;
    if let Some(kind) = object.get("type") {
        if kind.as_str() != Some("message") {
            return Err(ProviderError::malformed_response(
                "anthropic response type is not \"message\"",
            ));
        }
    }
    let content = object
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::malformed_response("anthropic response has no content array")
        })?;
    let mut text = String::new();
    let mut thinking = Vec::new();
    let mut thinking_bytes = 0usize;
    let mut tool_calls = Vec::new();
    let mut total_argument_bytes = 0usize;
    let mut seen_ids = BTreeSet::new();
    for (index, block) in content.iter().enumerate() {
        let block = block.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "anthropic response content block {index} is not an object"
            ))
        })?;
        let kind = block.get("type").and_then(Value::as_str).ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "anthropic response content block {index} has no string type"
            ))
        })?;
        match kind {
            "text" => {
                let value = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "anthropic response content block {index} has no string text"
                    ))
                })?;
                append_content(&mut text, value)?;
            }
            "thinking" => {
                let value = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(format!(
                            "anthropic thinking block {index} has no string thinking"
                        ))
                    })?;
                thinking_bytes = thinking_bytes.saturating_add(value.len());
                if thinking_bytes > MAX_ASSISTANT_CONTENT_BYTES {
                    return Err(ProviderError::malformed_response(
                        "anthropic thinking content exceeds the bounded response size",
                    ));
                }
                thinking.push(value.to_owned());
            }
            "redacted_thinking" => {
                if !block.get("data").map(Value::is_string).unwrap_or(false) {
                    return Err(ProviderError::malformed_response(format!(
                        "anthropic redacted_thinking block {index} has no string data"
                    )));
                }
            }
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "anthropic tool_use block {index} has no string id"
                    ))
                })?;
                let name = block.get("name").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "anthropic tool_use block {index} has no string name"
                    ))
                })?;
                let input = block.get("input").ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "anthropic tool_use block {index} has no input"
                    ))
                })?;
                let arguments =
                    serialize_object(input, "anthropic tool_use input").map_err(as_malformed)?;
                push_tool_call(
                    &mut tool_calls,
                    &mut total_argument_bytes,
                    &mut seen_ids,
                    ProviderToolCall::new(id, name, arguments),
                )?;
            }
            other => {
                return Err(ProviderError::malformed_response(format!(
                    "anthropic response content block {index} has unsupported type {other:?}"
                )))
            }
        }
    }
    if text.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::malformed_response(
            "anthropic response contained no text or tool_use content",
        ));
    }
    let finish_reason = match object.get("stop_reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason)) => Some(reason.clone()),
        Some(_) => {
            return Err(ProviderError::malformed_response(
                "anthropic response stop_reason is not a string or null",
            ))
        }
    };
    let usage = decode_usage(object.get("usage"));
    Ok(AnthropicResponse {
        response: ProviderResponse {
            content: text,
            mode: CompletionMode::NonStreaming,
            finish_reason,
            tool_calls,
            usage: usage.provider_usage(),
        },
        thinking,
        usage,
    })
}

fn decode_usage(usage: Option<&Value>) -> AnthropicUsage {
    let Some(Value::Object(object)) = usage else {
        return AnthropicUsage::default();
    };
    AnthropicUsage {
        input_tokens: usage_u64(object.get("input_tokens")),
        output_tokens: usage_u64(object.get("output_tokens")),
        cache_read_input_tokens: usage_u64(object.get("cache_read_input_tokens")),
        cache_creation_input_tokens: usage_u64(object.get("cache_creation_input_tokens")),
        thinking_tokens: object
            .get("output_tokens_details")
            .and_then(Value::as_object)
            .and_then(|details| usage_u64(details.get("thinking_tokens"))),
    }
}

pub fn decode_stream(body: &[u8]) -> Result<AnthropicResponse, ProviderError> {
    let mut state = StreamState::default();
    for_each_sse_event(body, |event_name, data| state.consume(event_name, data))?;
    state.finish()
}

/// Decode a Messages SSE stream, feeding every native delta to `sink`.
pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<AnthropicResponse, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    for_each_sse_event(body, |event_name, data| state.consume(event_name, data))?;
    state.finish()
}

/// Decode a Messages SSE stream as its bytes arrive.
pub fn decode_stream_reader(
    reader: &mut dyn std::io::Read,
    sink: &mut dyn DeltaSink,
) -> Result<AnthropicResponse, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    super::api_mode::for_each_sse_event_reader(reader, |event_name, data| {
        state.consume(event_name, data)
    })?;
    state.finish()
}

#[derive(Default)]
struct StreamState<'a> {
    content: String,
    thinking: Vec<String>,
    blocks: BTreeMap<usize, OpenBlock>,
    tool_calls: Vec<ProviderToolCall>,
    total_argument_bytes: usize,
    seen_ids: BTreeSet<String>,
    usage: AnthropicUsage,
    finish_reason: Option<String>,
    started: bool,
    saw_message_delta: bool,
    stopped: bool,
    sink: Option<&'a mut dyn DeltaSink>,
}

enum OpenBlock {
    Text,
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        input: String,
    },
    Redacted,
}

impl StreamState<'_> {
    fn emit(&mut self, delta: ProviderDelta) {
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.on_delta(delta);
        }
    }

    fn consume(&mut self, event_name: Option<&str>, data: &[u8]) -> Result<(), ProviderError> {
        let object = parse_json_object(data, "anthropic stream event")?;
        let event_type = object.get("type").and_then(Value::as_str).ok_or_else(|| {
            ProviderError::malformed_response("anthropic stream event has no string type")
        })?;
        if let Some(name) = event_name {
            if name != event_type {
                return Err(ProviderError::malformed_response(
                    "anthropic stream event name does not match its payload type",
                ));
            }
        }
        if self.stopped && event_type != "error" {
            return Ok(());
        }
        match event_type {
            "message_start" => {
                if self.started {
                    return Err(ProviderError::malformed_response(
                        "anthropic stream repeated message_start",
                    ));
                }
                let message = object
                    .get("message")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "anthropic message_start has no message object",
                        )
                    })?;
                if let Some(content) = message.get("content") {
                    match content {
                        Value::Array(blocks) if blocks.is_empty() => {}
                        Value::Array(_) => {
                            return Err(ProviderError::malformed_response(
                                "anthropic message_start carries pre-populated content",
                            ))
                        }
                        _ => {
                            return Err(ProviderError::malformed_response(
                                "anthropic message_start content is not an array",
                            ))
                        }
                    }
                }
                self.usage = decode_usage(message.get("usage"));
                self.started = true;
                Ok(())
            }
            "content_block_start" => {
                self.require_started()?;
                let index = event_index(&object)?;
                if self.blocks.contains_key(&index) {
                    return Err(ProviderError::malformed_response(
                        "anthropic stream started the same content block twice",
                    ));
                }
                let block = object
                    .get("content_block")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "anthropic content_block_start has no content_block object",
                        )
                    })?;
                let kind = block.get("type").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "anthropic content_block_start block has no string type",
                    )
                })?;
                let mut inline_deltas = Vec::new();
                let open = match kind {
                    "text" => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        append_content(&mut self.content, text)?;
                        if !text.is_empty() {
                            inline_deltas.push(ProviderDelta::Text(text.to_owned()));
                        }
                        OpenBlock::Text
                    }
                    "thinking" => {
                        let text =
                            block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ProviderError::malformed_response(
                                        "anthropic thinking block has no string thinking",
                                    )
                                })?;
                        if !text.is_empty() {
                            inline_deltas.push(ProviderDelta::Reasoning(text.to_owned()));
                        }
                        OpenBlock::Thinking(text.to_owned())
                    }
                    "tool_use" => {
                        let id = block.get("id").and_then(Value::as_str).ok_or_else(|| {
                            ProviderError::malformed_response(
                                "anthropic tool_use block has no string id",
                            )
                        })?;
                        let name = block.get("name").and_then(Value::as_str).ok_or_else(|| {
                            ProviderError::malformed_response(
                                "anthropic tool_use block has no string name",
                            )
                        })?;
                        let input = block.get("input").ok_or_else(|| {
                            ProviderError::malformed_response(
                                "anthropic tool_use block has no input",
                            )
                        })?;
                        let input = if input.as_object().map(Map::is_empty).unwrap_or(false) {
                            String::new()
                        } else {
                            serialize_object(input, "anthropic streamed tool input")
                                .map_err(as_malformed)?
                        };
                        inline_deltas.push(ProviderDelta::ToolCallStart {
                            id: id.to_owned(),
                            name: name.to_owned(),
                        });
                        if !input.is_empty() {
                            inline_deltas.push(ProviderDelta::ToolCallArgs(input.clone()));
                        }
                        OpenBlock::ToolUse {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            input,
                        }
                    }
                    "redacted_thinking" => OpenBlock::Redacted,
                    other => {
                        return Err(ProviderError::malformed_response(format!(
                            "anthropic stream started unsupported content block type {other:?}"
                        )))
                    }
                };
                self.blocks.insert(index, open);
                for delta in inline_deltas {
                    self.emit(delta);
                }
                Ok(())
            }
            "content_block_delta" => {
                self.require_started()?;
                let index = event_index(&object)?;
                let delta = object
                    .get("delta")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "anthropic content_block_delta has no delta object",
                        )
                    })?;
                let kind = delta.get("type").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "anthropic content_block_delta delta has no string type",
                    )
                })?;
                let block = self.blocks.get_mut(&index).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "anthropic content_block_delta references an unopened block",
                    )
                })?;
                let mut emitted = None;
                match (block, kind) {
                    (OpenBlock::Text, "text_delta") => {
                        let text = delta.get("text").and_then(Value::as_str).ok_or_else(|| {
                            ProviderError::malformed_response(
                                "anthropic text_delta has no string text",
                            )
                        })?;
                        append_content(&mut self.content, text)?;
                        if !text.is_empty() {
                            emitted = Some(ProviderDelta::Text(text.to_owned()));
                        }
                    }
                    (OpenBlock::Text, "citations_delta") => {}
                    (OpenBlock::Thinking(buffer), "thinking_delta") => {
                        let text =
                            delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ProviderError::malformed_response(
                                        "anthropic thinking_delta has no string thinking",
                                    )
                                })?;
                        if buffer.len().saturating_add(text.len()) > MAX_ASSISTANT_CONTENT_BYTES {
                            return Err(ProviderError::malformed_response(
                                "anthropic thinking content exceeds the bounded response size",
                            ));
                        }
                        buffer.push_str(text);
                        if !text.is_empty() {
                            emitted = Some(ProviderDelta::Reasoning(text.to_owned()));
                        }
                    }
                    (OpenBlock::Thinking(_), "signature_delta") => {
                        if !delta
                            .get("signature")
                            .map(Value::is_string)
                            .unwrap_or(false)
                        {
                            return Err(ProviderError::malformed_response(
                                "anthropic signature_delta has no string signature",
                            ));
                        }
                    }
                    (OpenBlock::ToolUse { input, .. }, "input_json_delta") => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "anthropic input_json_delta has no string partial_json",
                                )
                            })?;
                        if input.len().saturating_add(partial.len())
                            > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES
                        {
                            return Err(ProviderError::malformed_response(
                                "anthropic streamed tool input exceeds the bounded argument size",
                            ));
                        }
                        input.push_str(partial);
                        if !partial.is_empty() {
                            emitted = Some(ProviderDelta::ToolCallArgs(partial.to_owned()));
                        }
                    }
                    (OpenBlock::Redacted, "signature_delta") => {}
                    _ => {
                        return Err(ProviderError::malformed_response(format!(
                            "anthropic stream delta type {kind:?} does not match its content block"
                        )))
                    }
                }
                if let Some(delta) = emitted {
                    self.emit(delta);
                }
                Ok(())
            }
            "content_block_stop" => {
                self.require_started()?;
                let index = event_index(&object)?;
                let block = self.blocks.remove(&index).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "anthropic content_block_stop references an unopened block",
                    )
                })?;
                match block {
                    OpenBlock::Text | OpenBlock::Redacted => {}
                    OpenBlock::Thinking(buffer) => {
                        if !buffer.is_empty() {
                            self.thinking.push(buffer);
                        }
                    }
                    OpenBlock::ToolUse { id, name, input } => {
                        let input = if input.trim().is_empty() {
                            "{}"
                        } else {
                            &input
                        };
                        let value: Value = serde_json::from_str(input).map_err(|error| {
                            ProviderError::malformed_response(format!(
                                "anthropic streamed tool input is not valid JSON: {error}"
                            ))
                        })?;
                        let arguments = serialize_object(&value, "anthropic streamed tool input")
                            .map_err(as_malformed)?;
                        let call_id = id.clone();
                        push_tool_call(
                            &mut self.tool_calls,
                            &mut self.total_argument_bytes,
                            &mut self.seen_ids,
                            ProviderToolCall::new(id, name, arguments),
                        )?;
                        self.emit(ProviderDelta::ToolCallEnd { id: call_id });
                    }
                }
                Ok(())
            }
            "message_delta" => {
                self.require_started()?;
                let delta = object
                    .get("delta")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "anthropic message_delta has no delta object",
                        )
                    })?;
                match delta.get("stop_reason") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(reason)) => self.finish_reason = Some(reason.clone()),
                    Some(_) => {
                        return Err(ProviderError::malformed_response(
                            "anthropic message_delta stop_reason is not a string or null",
                        ))
                    }
                }
                if let Some(usage) = object.get("usage") {
                    merge_usage(&mut self.usage, usage);
                }
                self.saw_message_delta = true;
                Ok(())
            }
            "message_stop" => {
                self.require_started()?;
                if !self.blocks.is_empty() {
                    return Err(ProviderError::malformed_response(
                        "anthropic stream stopped with open content blocks",
                    ));
                }
                self.stopped = true;
                Ok(())
            }
            "ping" => Ok(()),
            "error" => {
                let error = object
                    .get("error")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "anthropic error event has no error object",
                        )
                    })?;
                let kind = error
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                Err(ProviderError::malformed_response(format!(
                    "anthropic stream returned an error event ({kind})"
                )))
            }
            other => Err(ProviderError::malformed_response(format!(
                "anthropic stream returned an unsupported event type {other:?}"
            ))),
        }
    }

    fn require_started(&self) -> Result<(), ProviderError> {
        if !self.started {
            return Err(ProviderError::malformed_response(
                "anthropic stream event arrived before message_start",
            ));
        }
        Ok(())
    }

    fn finish(self) -> Result<AnthropicResponse, ProviderError> {
        if !self.started {
            return Err(ProviderError::malformed_response(
                "anthropic stream has no message_start event",
            ));
        }
        if !self.saw_message_delta {
            return Err(ProviderError::malformed_response(
                "anthropic stream ended without message_delta",
            ));
        }
        if !self.stopped {
            return Err(ProviderError::malformed_response(
                "anthropic stream ended without message_stop",
            ));
        }
        if self.content.is_empty() && self.tool_calls.is_empty() {
            return Err(ProviderError::malformed_response(
                "anthropic stream produced no text or tool_use content",
            ));
        }
        Ok(AnthropicResponse {
            response: ProviderResponse {
                content: self.content,
                mode: CompletionMode::Streaming,
                finish_reason: self.finish_reason,
                tool_calls: self.tool_calls,
                usage: self.usage.provider_usage(),
            },
            thinking: self.thinking,
            usage: self.usage,
        })
    }
}

fn merge_usage(usage: &mut AnthropicUsage, value: &Value) {
    let Some(object) = value.as_object() else {
        return;
    };
    if let Some(input) = usage_u64(object.get("input_tokens")) {
        usage.input_tokens = Some(input);
    }
    if let Some(output) = usage_u64(object.get("output_tokens")) {
        usage.output_tokens = Some(output);
    }
    if let Some(cached) = usage_u64(object.get("cache_read_input_tokens")) {
        usage.cache_read_input_tokens = Some(cached);
    }
    if let Some(created) = usage_u64(object.get("cache_creation_input_tokens")) {
        usage.cache_creation_input_tokens = Some(created);
    }
    if let Some(thinking) = object
        .get("output_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| usage_u64(details.get("thinking_tokens")))
    {
        usage.thinking_tokens = Some(thinking);
    }
}

fn event_index(object: &Map<String, Value>) -> Result<usize, ProviderError> {
    object
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "anthropic stream event has no valid content block index",
            )
        })
}
