//! Ollama `/api/chat` encoder/decoder.
//!
//! Local Ollama has no auth. Requests use OpenAI-shaped tool definitions and
//! assistant `tool_calls`, with tool results carried as `role: "tool"` messages
//! plus `tool_name`. Responses expose `message.content`, `message.tool_calls`,
//! `done`, and `eval_count`; streaming is newline-delimited JSON.

use super::api_mode::{
    append_content, as_malformed, parse_arguments, parse_json_object, push_tool_call,
    serialize_object, usage_u64, validate_request_messages, validate_system,
    validate_tool_definitions,
};
use super::{
    validate_tool_name, CompletionMode, DeltaSink, ProviderDelta, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderToolCall, Usage, MAX_PROVIDER_TOOL_CALLS,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub const CHAT_PATH: &str = "/api/chat";

#[derive(Debug, Clone, Copy)]
pub struct OllamaRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub stream: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OllamaUsage {
    pub eval_count: Option<u64>,
    pub prompt_eval_count: Option<u64>,
}

impl OllamaUsage {
    fn provider_usage(&self) -> Usage {
        Usage {
            prompt_tokens: self.prompt_eval_count,
            completion_tokens: self.eval_count,
            ..Usage::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OllamaResponse {
    pub response: ProviderResponse,
    pub usage: OllamaUsage,
}

pub fn encode_request(request: &OllamaRequest<'_>) -> Result<Value, ProviderError> {
    validate_request_messages(request.model, request.messages)?;
    validate_tool_definitions(request.tools)?;
    let mut messages =
        Vec::with_capacity(request.messages.len() + usize::from(request.system.is_some()));
    if let Some(system) = request.system {
        validate_system(system)?;
        messages.push(json!({"role": "system", "content": system}));
    }
    for (index, message) in request.messages.iter().enumerate() {
        messages.push(encode_message(message, index)?);
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        body.insert("tools".into(), encode_tools(request.tools)?);
    }
    body.insert("stream".into(), json!(request.stream));
    Ok(Value::Object(body))
}

fn encode_message(message: &ProviderMessage, index: usize) -> Result<Value, ProviderError> {
    match message.role {
        ProviderMessageRole::User => {
            if !message.tool_calls.is_empty()
                || message.tool_call_id.is_some()
                || message.name.is_some()
            {
                return Err(ProviderError::invalid_request(format!(
                    "ollama user message {index} carries tool-call fields"
                )));
            }
            if message.content.trim().is_empty() {
                return Err(ProviderError::invalid_request(format!(
                    "ollama user message {index} content must not be empty"
                )));
            }
            Ok(json!({"role": "user", "content": message.content}))
        }
        ProviderMessageRole::Assistant => {
            if message.tool_call_id.is_some() || message.name.is_some() {
                return Err(ProviderError::invalid_request(format!(
                    "ollama assistant message {index} carries tool-result fields"
                )));
            }
            if message.tool_calls.len() > MAX_PROVIDER_TOOL_CALLS {
                return Err(ProviderError::invalid_request(format!(
                    "ollama assistant message {index} exceeds the tool-call cap"
                )));
            }
            if message.content.is_empty() && message.tool_calls.is_empty() {
                return Err(ProviderError::invalid_request(format!(
                    "ollama assistant message {index} has no content or tool calls"
                )));
            }
            let mut encoded = Map::new();
            encoded.insert("role".into(), json!("assistant"));
            encoded.insert("content".into(), json!(message.content));
            if !message.tool_calls.is_empty() {
                let mut calls = Vec::with_capacity(message.tool_calls.len());
                for (call_index, call) in message.tool_calls.iter().enumerate() {
                    validate_tool_name(&call.name)?;
                    let arguments = parse_arguments(
                        &call.arguments,
                        &format!("ollama assistant message {index} tool call {call_index}"),
                    )?;
                    calls.push(json!({
                        "function": {
                            "name": call.name,
                            "arguments": Value::Object(arguments),
                        }
                    }));
                }
                encoded.insert("tool_calls".into(), Value::Array(calls));
            }
            Ok(Value::Object(encoded))
        }
        ProviderMessageRole::Tool => {
            if !message.tool_calls.is_empty() {
                return Err(ProviderError::invalid_request(format!(
                    "ollama tool message {index} carries tool calls"
                )));
            }
            let name = message.name.as_deref().ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "ollama tool message {index} is missing its tool name"
                ))
            })?;
            validate_tool_name(name)?;
            Ok(json!({
                "role": "tool",
                "content": message.content,
                "tool_name": name,
            }))
        }
    }
}

fn encode_tools(tools: &[Value]) -> Result<Value, ProviderError> {
    let mut seen_names = BTreeSet::new();
    let mut encoded = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let tool = tool.as_object().ok_or_else(|| {
            ProviderError::invalid_request(format!(
                "ollama tool definition {index} is not an object"
            ))
        })?;
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "ollama tool definition {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "ollama tool definition {index} has no string function.name"
                ))
            })?;
        validate_tool_name(name)?;
        if !seen_names.insert(name.to_owned()) {
            return Err(ProviderError::invalid_request(format!(
                "ollama tool definition {index} repeats a tool name"
            )));
        }
        let description = match function.get("description") {
            None | Some(Value::Null) => "",
            Some(Value::String(description)) => description.as_str(),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "ollama tool definition {index} function.description is not a string"
                )))
            }
        };
        let parameters = match function.get("parameters") {
            None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
            Some(Value::Object(schema)) => Value::Object(schema.clone()),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "ollama tool definition {index} parameters is not an object"
                )))
            }
        };
        encoded.push(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters,
            }
        }));
    }
    Ok(Value::Array(encoded))
}

pub fn decode_response(body: &[u8]) -> Result<OllamaResponse, ProviderError> {
    let object = parse_json_object(body, "ollama response")?;
    let done = object.get("done").and_then(Value::as_bool).ok_or_else(|| {
        ProviderError::malformed_response("ollama response has no boolean done field")
    })?;
    if !done {
        return Err(ProviderError::malformed_response(
            "ollama response is not final (done is false)",
        ));
    }
    let message = object
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ProviderError::malformed_response("ollama response has no message object")
        })?;
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProviderError::malformed_response("ollama response message has no string content")
        })?;
    let mut calls = Vec::new();
    let mut total_argument_bytes = 0usize;
    let mut seen_ids = BTreeSet::new();
    if let Some(tool_calls) = message.get("tool_calls") {
        decode_tool_calls(
            tool_calls,
            &mut calls,
            &mut total_argument_bytes,
            &mut seen_ids,
        )?;
    }
    if content.is_empty() && calls.is_empty() {
        return Err(ProviderError::malformed_response(
            "ollama response contained no content or tool calls",
        ));
    }
    let finish_reason = match object.get("done_reason") {
        None | Some(Value::Null) => Some("stop".into()),
        Some(Value::String(reason)) => Some(reason.clone()),
        Some(_) => {
            return Err(ProviderError::malformed_response(
                "ollama response done_reason is not a string",
            ))
        }
    };
    let usage = OllamaUsage {
        eval_count: usage_u64(object.get("eval_count")),
        prompt_eval_count: usage_u64(object.get("prompt_eval_count")),
    };
    Ok(OllamaResponse {
        response: ProviderResponse {
            content: content.into(),
            mode: CompletionMode::NonStreaming,
            finish_reason,
            tool_calls: calls,
            usage: usage.provider_usage(),
        },
        usage,
    })
}

fn decode_tool_calls(
    value: &Value,
    calls: &mut Vec<ProviderToolCall>,
    total_argument_bytes: &mut usize,
    seen_ids: &mut BTreeSet<String>,
) -> Result<(), ProviderError> {
    let tool_calls = value.as_array().ok_or_else(|| {
        ProviderError::malformed_response("ollama message.tool_calls is not an array")
    })?;
    for (index, call) in tool_calls.iter().enumerate() {
        let call = call.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!("ollama tool call {index} is not an object"))
        })?;
        let function = call
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "ollama tool call {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "ollama tool call {index} has no string function.name"
                ))
            })?;
        let arguments = function.get("arguments").ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "ollama tool call {index} has no function.arguments"
            ))
        })?;
        let arguments =
            serialize_object(arguments, "ollama tool call arguments").map_err(as_malformed)?;
        let id = format!("call_{index}");
        push_tool_call(
            calls,
            total_argument_bytes,
            seen_ids,
            ProviderToolCall::new(id, name, arguments),
        )?;
    }
    Ok(())
}

pub fn decode_stream(body: &[u8]) -> Result<OllamaResponse, ProviderError> {
    decode_stream_inner(body, None)
}

/// Decode Ollama NDJSON lines, feeding every native delta to `sink`.
pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<OllamaResponse, ProviderError> {
    decode_stream_inner(body, Some(sink))
}

/// Decode Ollama NDJSON lines as their bytes arrive.
pub fn decode_stream_reader(
    reader: &mut dyn std::io::Read,
    sink: &mut dyn DeltaSink,
) -> Result<OllamaResponse, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    let mut pending = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(super::api_mode::stream_read_error)?;
        if read == 0 {
            break;
        }
        let mut bytes = &buffer[..read];
        while let Some(position) = bytes.iter().position(|byte| *byte == b'\n') {
            pending.extend_from_slice(&bytes[..position]);
            bytes = &bytes[position + 1..];
            consume_stream_line(&mut state, &pending)?;
            pending.clear();
        }
        pending.extend_from_slice(bytes);
    }
    if !pending.is_empty() {
        consume_stream_line(&mut state, &pending)?;
    }
    state.finish()
}

fn consume_stream_line(state: &mut StreamState<'_>, line: &[u8]) -> Result<(), ProviderError> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    if line.len() > super::MAX_SSE_EVENT_BYTES {
        return Err(ProviderError::malformed_response(
            "ollama stream line exceeds the bounded size",
        ));
    }
    state.consume(line)
}

fn decode_stream_inner(
    body: &[u8],
    sink: Option<&mut dyn DeltaSink>,
) -> Result<OllamaResponse, ProviderError> {
    let mut state = StreamState {
        sink,
        ..StreamState::default()
    };
    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if line.len() > super::MAX_SSE_EVENT_BYTES {
            return Err(ProviderError::malformed_response(
                "ollama stream line exceeds the bounded size",
            ));
        }
        state.consume(line)?;
    }
    state.finish()
}

#[derive(Default)]
struct StreamState<'a> {
    content: String,
    tool_calls: Vec<ProviderToolCall>,
    total_argument_bytes: usize,
    seen_ids: BTreeSet<String>,
    usage: OllamaUsage,
    finish_reason: Option<String>,
    done: bool,
    lines: usize,
    sink: Option<&'a mut dyn DeltaSink>,
}

impl StreamState<'_> {
    fn emit(&mut self, delta: ProviderDelta) {
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.on_delta(delta);
        }
    }

    fn consume(&mut self, line: &[u8]) -> Result<(), ProviderError> {
        self.lines = self.lines.saturating_add(1);
        if self.lines > super::MAX_SSE_EVENTS {
            return Err(ProviderError::malformed_response(
                "ollama stream exceeds the bounded line count",
            ));
        }
        let object = parse_json_object(line, "ollama stream line")?;
        if object.contains_key("error") {
            return Err(ProviderError::malformed_response(
                "ollama stream returned an error payload",
            ));
        }
        if let Some(message) = object.get("message") {
            let message = message.as_object().ok_or_else(|| {
                ProviderError::malformed_response("ollama stream message is not an object")
            })?;
            if let Some(content) = message.get("content") {
                if !content.is_null() {
                    let content = content.as_str().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "ollama stream message.content is not a string",
                        )
                    })?;
                    append_content(&mut self.content, content)?;
                    if !content.is_empty() {
                        self.emit(ProviderDelta::Text(content.to_owned()));
                    }
                }
            }
            if let Some(thinking) = message.get("thinking") {
                if !thinking.is_null() {
                    let thinking = thinking.as_str().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "ollama stream message.thinking is not a string",
                        )
                    })?;
                    if !thinking.is_empty() {
                        self.emit(ProviderDelta::Reasoning(thinking.to_owned()));
                    }
                }
            }
            if let Some(tool_calls) = message.get("tool_calls") {
                if !tool_calls.is_null() {
                    let before = self.tool_calls.len();
                    decode_tool_calls(
                        tool_calls,
                        &mut self.tool_calls,
                        &mut self.total_argument_bytes,
                        &mut self.seen_ids,
                    )?;
                    let completed = self.tool_calls[before..].to_vec();
                    for call in completed {
                        self.emit(ProviderDelta::ToolCallStart {
                            id: call.id.clone(),
                            name: call.name.clone(),
                        });
                        self.emit(ProviderDelta::ToolCallArgs(call.arguments));
                        self.emit(ProviderDelta::ToolCallEnd { id: call.id });
                    }
                }
            }
        }
        match object.get("done") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(true)) => {
                self.done = true;
                self.finish_reason = match object.get("done_reason") {
                    None | Some(Value::Null) => Some("stop".into()),
                    Some(Value::String(reason)) => Some(reason.clone()),
                    Some(_) => {
                        return Err(ProviderError::malformed_response(
                            "ollama stream done_reason is not a string",
                        ))
                    }
                };
                self.usage = OllamaUsage {
                    eval_count: usage_u64(object.get("eval_count")),
                    prompt_eval_count: usage_u64(object.get("prompt_eval_count")),
                };
            }
            Some(Value::Bool(false)) => {}
            Some(_) => {
                return Err(ProviderError::malformed_response(
                    "ollama stream done field is not a boolean",
                ))
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<OllamaResponse, ProviderError> {
        if self.lines == 0 {
            return Err(ProviderError::malformed_response(
                "ollama stream contained no lines",
            ));
        }
        if !self.done {
            return Err(ProviderError::malformed_response(
                "ollama stream ended without a done line",
            ));
        }
        if self.content.is_empty() && self.tool_calls.is_empty() {
            return Err(ProviderError::malformed_response(
                "ollama stream produced no content or tool calls",
            ));
        }
        Ok(OllamaResponse {
            response: ProviderResponse {
                content: self.content,
                mode: CompletionMode::Streaming,
                finish_reason: self.finish_reason,
                tool_calls: self.tool_calls,
                usage: self.usage.provider_usage(),
            },
            usage: self.usage,
        })
    }
}
