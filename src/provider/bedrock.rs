//! AWS Bedrock Converse API encoder/decoder and SigV4 request signing.
//!
//! Request shape (oracle: `agent/bedrock_adapter.py#build_converse_kwargs`): the
//! model id travels in the path (`/model/{modelId}/converse`), messages are
//! strict user/assistant turns whose content is a list of `text`, `toolUse` or
//! `toolResult` blocks, the system prompt is a list of text blocks, tools are
//! `toolSpec` entries, and generation limits live in `inferenceConfig`.
//! Responses are `output.message.content` blocks plus `stopReason` and
//! `usage` (`inputTokens` excludes both cache buckets, unlike OpenAI's
//! `prompt_tokens`).
//!
//! Streaming is the binary AWS event-stream framing
//! (`application/vnd.amazon.eventstream`), not SSE. Every frame carries two
//! CRC32 checksums; a corrupt or truncated frame fails closed.
//!
//! Signing is AWS Signature Version 4 with service `bedrock`. The transport is
//! loopback-only, so the configured base URL is the connect address; a caller
//! behind a TLS-terminating local proxy can set a virtual host with
//! [`super::api_mode::ApiModeProvider::with_virtual_host`] so the signed `Host`
//! is the AWS endpoint rather than the loopback socket.

use super::api_mode::{
    as_malformed, parse_arguments, parse_json_object, push_tool_call, serialize_object, usage_u64,
    validate_request_messages, validate_system, validate_tool_definitions,
};
use super::{
    validate_tool_name, CompletionMode, DeltaSink, ProviderDelta, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderToolCall, Usage, MAX_ASSISTANT_CONTENT_BYTES,
    MAX_PROVIDER_TOOL_CALLS, MAX_PROVIDER_TOOL_CALL_ID_BYTES,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

/// Oracle refusal (`hermes_cli/runtime_provider_backends.py`) when Bedrock is
/// selected without any AWS credential source.
pub const CREDENTIALS_REFUSAL: &str = "No AWS credentials found for Bedrock. Configure one of:\n  - AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY\n  - AWS_PROFILE (for SSO / named profiles)\n  - IAM instance role (EC2, ECS, Lambda)\nOr run 'aws configure' to set up credentials.";

/// Converse rejects empty and whitespace-only text blocks; the oracle sends
/// this non-whitespace placeholder instead.
const EMPTY_TEXT_PLACEHOLDER: &str = "(empty)";

/// One signed request's AWS credential material. `Debug` is redacted.
#[derive(Clone)]
pub struct BedrockCredentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    region: String,
}

impl std::fmt::Debug for BedrockCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BedrockCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field("region", &self.region)
            .finish()
    }
}

impl BedrockCredentials {
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
            region: region.into(),
        }
    }

    pub fn with_session_token(mut self, session_token: impl Into<String>) -> Self {
        self.session_token = Some(session_token.into());
        self
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// Resolve the credential chain this build supports: the profile's
    /// `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` pair, an optional
    /// `AWS_SESSION_TOKEN`, and `AWS_REGION` (then `AWS_DEFAULT_REGION`, then
    /// the oracle's `us-east-1` default). Named profiles, SSO and instance
    /// roles are refused with [`CREDENTIALS_REFUSAL`].
    pub fn from_env() -> Option<Self> {
        let access_key_id = non_empty_env("AWS_ACCESS_KEY_ID")?;
        let secret_access_key = non_empty_env("AWS_SECRET_ACCESS_KEY")?;
        let region = non_empty_env("AWS_REGION")
            .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into());
        let mut credentials = Self::new(access_key_id, secret_access_key, region);
        credentials.session_token = non_empty_env("AWS_SESSION_TOKEN");
        Some(credentials)
    }

    fn validate(&self) -> Result<(), ProviderError> {
        if !valid_header_secret(&self.access_key_id) {
            return Err(ProviderError::invalid_request(
                "bedrock access key id is malformed",
            ));
        }
        if !valid_header_secret(&self.secret_access_key) {
            return Err(ProviderError::invalid_request(
                "bedrock secret access key is malformed",
            ));
        }
        if let Some(token) = &self.session_token {
            if !valid_header_secret(token) {
                return Err(ProviderError::invalid_request(
                    "bedrock session token is malformed",
                ));
            }
        }
        if !valid_header_secret(&self.region) {
            return Err(ProviderError::invalid_request(
                "bedrock region is malformed",
            ));
        }
        Ok(())
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn valid_header_secret(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\r' && byte != b'\n')
}

#[derive(Debug, Clone, Copy)]
pub struct BedrockRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BedrockUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
}

impl BedrockUsage {
    fn provider_usage(&self) -> Usage {
        Usage {
            // Converse's inputTokens excludes cache reads/writes; OpenAI's
            // prompt_tokens includes them, so add both buckets back.
            prompt_tokens: sum_present([
                self.input_tokens,
                self.cache_read_input_tokens,
                self.cache_write_input_tokens,
            ]),
            completion_tokens: self.output_tokens,
            cached_tokens: self.cache_read_input_tokens,
            cache_creation_tokens: self.cache_write_input_tokens,
            reasoning_tokens: None,
            cost_usd: None,
        }
    }
}

fn sum_present(values: [Option<u64>; 3]) -> Option<u64> {
    values.into_iter().flatten().reduce(u64::saturating_add)
}

#[derive(Debug, Clone, PartialEq)]
pub struct BedrockResponse {
    pub response: ProviderResponse,
    pub usage: BedrockUsage,
}

/// The Converse request path. The model id is a single percent-encoded path
/// segment (ARN slashes and colons are escaped).
pub fn request_path(model: &str, streaming: bool) -> Result<String, ProviderError> {
    if model.trim().is_empty() {
        return Err(ProviderError::invalid_request(
            "bedrock converse request model must not be empty",
        ));
    }
    let model = percent_encode_path_segment(model);
    Ok(if streaming {
        format!("/model/{model}/converse-stream")
    } else {
        format!("/model/{model}/converse")
    })
}

pub fn encode_request(request: &BedrockRequest<'_>) -> Result<Value, ProviderError> {
    validate_request_messages(request.model, request.messages)?;
    validate_tool_definitions(request.tools)?;
    if request.max_tokens == 0 {
        return Err(ProviderError::invalid_request(
            "bedrock converse requests require a positive maxTokens",
        ));
    }
    let messages = encode_messages(request.messages)?;
    let mut body = Map::new();
    if let Some(system) = request.system {
        validate_system(system)?;
        body.insert("system".into(), json!([{"text": system}]));
    }
    body.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        body.insert("toolConfig".into(), encode_tools(request.tools)?);
    }
    body.insert(
        "inferenceConfig".into(),
        json!({"maxTokens": request.max_tokens}),
    );
    Ok(Value::Object(body))
}

fn encode_messages(messages: &[ProviderMessage]) -> Result<Vec<Value>, ProviderError> {
    let mut turns: Vec<Value> = Vec::with_capacity(messages.len() + 2);
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            ProviderMessageRole::User => {
                if !message.tool_calls.is_empty()
                    || message.tool_call_id.is_some()
                    || message.name.is_some()
                {
                    return Err(ProviderError::invalid_request(format!(
                        "bedrock user message {index} carries tool-call fields"
                    )));
                }
                append_turn(
                    &mut turns,
                    "user",
                    vec![json!({"text": safe_text(&message.content)})],
                );
            }
            ProviderMessageRole::Assistant => {
                if message.tool_call_id.is_some() || message.name.is_some() {
                    return Err(ProviderError::invalid_request(format!(
                        "bedrock assistant message {index} carries tool-result fields"
                    )));
                }
                if message.tool_calls.len() > MAX_PROVIDER_TOOL_CALLS {
                    return Err(ProviderError::invalid_request(format!(
                        "bedrock assistant message {index} exceeds the tool-call cap"
                    )));
                }
                let mut blocks = Vec::new();
                if !message.content.trim().is_empty() {
                    blocks.push(json!({"text": message.content}));
                }
                let mut seen_ids = BTreeSet::new();
                for (call_index, call) in message.tool_calls.iter().enumerate() {
                    validate_tool_call_id(&call.id).map_err(|error| {
                        ProviderError::invalid_request(format!(
                            "bedrock assistant message {index} tool call {call_index}: {}",
                            error.message
                        ))
                    })?;
                    if !seen_ids.insert(call.id.clone()) {
                        return Err(ProviderError::invalid_request(format!(
                            "bedrock assistant message {index} tool call {call_index} repeats a tool id"
                        )));
                    }
                    validate_tool_name(&call.name)?;
                    let input = parse_arguments(
                        &call.arguments,
                        &format!("bedrock assistant message {index} tool call {call_index}"),
                    )?;
                    blocks.push(json!({
                        "toolUse": {
                            "toolUseId": call.id,
                            "name": call.name,
                            "input": Value::Object(input),
                        }
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"text": EMPTY_TEXT_PLACEHOLDER}));
                }
                append_turn(&mut turns, "assistant", blocks);
            }
            ProviderMessageRole::Tool => {
                if !message.tool_calls.is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "bedrock tool message {index} carries tool calls"
                    )));
                }
                let id = message.tool_call_id.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "bedrock tool message {index} is missing its tool_call_id"
                    ))
                })?;
                validate_tool_call_id(id)?;
                let name = message.name.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "bedrock tool message {index} is missing its tool name"
                    ))
                })?;
                validate_tool_name(name)?;
                append_turn(
                    &mut turns,
                    "user",
                    vec![json!({
                        "toolResult": {
                            "toolUseId": id,
                            "content": [{"text": safe_text(&message.content)}],
                        }
                    })],
                );
            }
        }
    }
    // Converse requires strict user/assistant alternation that starts and
    // ends on a user turn; same-role neighbours merge above.
    if turns
        .first()
        .and_then(|turn| turn.get("role"))
        .and_then(Value::as_str)
        != Some("user")
    {
        turns.insert(
            0,
            json!({"role": "user", "content": [{"text": EMPTY_TEXT_PLACEHOLDER}]}),
        );
    }
    if turns
        .last()
        .and_then(|turn| turn.get("role"))
        .and_then(Value::as_str)
        != Some("user")
    {
        turns.push(json!({"role": "user", "content": [{"text": EMPTY_TEXT_PLACEHOLDER}]}));
    }
    Ok(turns)
}

fn append_turn(turns: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = turns.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
        }
    }
    turns.push(json!({"role": role, "content": blocks}));
}

fn safe_text(content: &str) -> &str {
    if content.trim().is_empty() {
        EMPTY_TEXT_PLACEHOLDER
    } else {
        content
    }
}

fn encode_tools(tools: &[Value]) -> Result<Value, ProviderError> {
    let mut seen_names = BTreeSet::new();
    let mut encoded = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let tool = tool.as_object().ok_or_else(|| {
            ProviderError::invalid_request(format!(
                "bedrock tool definition {index} is not an object"
            ))
        })?;
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "bedrock tool definition {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "bedrock tool definition {index} has no string function.name"
                ))
            })?;
        validate_tool_name(name)?;
        if !seen_names.insert(name.to_owned()) {
            return Err(ProviderError::invalid_request(format!(
                "bedrock tool definition {index} repeats a tool name"
            )));
        }
        let description = match function.get("description") {
            None | Some(Value::Null) => "",
            Some(Value::String(description)) => description.as_str(),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "bedrock tool definition {index} function.description is not a string"
                )))
            }
        };
        let schema = match function.get("parameters") {
            None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
            Some(Value::Object(schema)) => Value::Object(schema.clone()),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "bedrock tool definition {index} input schema is not an object"
                )))
            }
        };
        encoded.push(json!({
            "toolSpec": {
                "name": name,
                "description": description,
                "inputSchema": {"json": schema},
            }
        }));
    }
    Ok(json!({"tools": encoded}))
}

fn validate_tool_call_id(raw: &str) -> Result<(), ProviderError> {
    if raw.is_empty()
        || raw.len() > MAX_PROVIDER_TOOL_CALL_ID_BYTES
        || !raw.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProviderError::invalid_request(
            "bedrock tool call has an invalid id",
        ));
    }
    Ok(())
}

pub fn decode_response(body: &[u8]) -> Result<BedrockResponse, ProviderError> {
    let object = parse_json_object(body, "bedrock converse response")?;
    let message = object
        .get("output")
        .and_then(Value::as_object)
        .and_then(|output| output.get("message"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "bedrock converse response has no output.message object",
            )
        })?;
    let content = message
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "bedrock converse response has no output.message.content array",
            )
        })?;
    let mut texts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut total_argument_bytes = 0usize;
    let mut seen_ids = BTreeSet::new();
    let mut content_bytes = 0usize;
    for (index, block) in content.iter().enumerate() {
        let block = block.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "bedrock converse content block {index} is not an object"
            ))
        })?;
        if let Some(text) = block.get("text") {
            let text = text.as_str().ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "bedrock converse text block {index} has a non-string text"
                ))
            })?;
            content_bytes = content_bytes.saturating_add(text.len());
            if content_bytes > MAX_ASSISTANT_CONTENT_BYTES {
                return Err(ProviderError::malformed_response(
                    "bedrock converse text content exceeds the bounded response size",
                ));
            }
            texts.push(text.to_owned());
        } else if let Some(tool_use) = block.get("toolUse") {
            let tool_use = tool_use.as_object().ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "bedrock converse toolUse block {index} is not an object"
                ))
            })?;
            let id = tool_use
                .get("toolUseId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "bedrock converse toolUse block {index} has no string toolUseId"
                    ))
                })?;
            let name = tool_use
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "bedrock converse toolUse block {index} has no string name"
                    ))
                })?;
            let input = tool_use.get("input").ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "bedrock converse toolUse block {index} has no input"
                ))
            })?;
            let arguments =
                serialize_object(input, "bedrock toolUse input").map_err(as_malformed)?;
            push_tool_call(
                &mut tool_calls,
                &mut total_argument_bytes,
                &mut seen_ids,
                ProviderToolCall::new(id, name, arguments),
            )?;
        } else if let Some(reasoning) = block.get("reasoningContent") {
            if !reasoning.is_object() {
                return Err(ProviderError::malformed_response(format!(
                    "bedrock converse reasoningContent block {index} is not an object"
                )));
            }
        } else {
            return Err(ProviderError::malformed_response(format!(
                "bedrock converse content block {index} has no text, toolUse or reasoningContent"
            )));
        }
    }
    let content = texts.join("\n");
    if content.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::malformed_response(
            "bedrock converse response contained no text or toolUse content",
        ));
    }
    let stop_reason = object.get("stopReason").and_then(Value::as_str);
    let mut finish_reason = stop_reason_to_finish_reason(stop_reason).to_owned();
    if !tool_calls.is_empty() && finish_reason == "stop" {
        finish_reason = "tool_calls".into();
    }
    let usage = decode_usage(object.get("usage"));
    Ok(BedrockResponse {
        response: ProviderResponse {
            content,
            mode: CompletionMode::NonStreaming,
            finish_reason: Some(finish_reason),
            tool_calls,
            usage: usage.provider_usage(),
        },
        usage,
    })
}

fn stop_reason_to_finish_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("tool_use") => "tool_calls",
        Some("max_tokens") => "length",
        Some("content_filtered") | Some("guardrail_intervened") => "content_filter",
        Some("end_turn") | Some("stop_sequence") | Some("") | None => "stop",
        Some(_) => "stop",
    }
}

fn decode_usage(usage: Option<&Value>) -> BedrockUsage {
    let Some(Value::Object(object)) = usage else {
        return BedrockUsage::default();
    };
    BedrockUsage {
        input_tokens: usage_u64(object.get("inputTokens")),
        output_tokens: usage_u64(object.get("outputTokens")),
        cache_read_input_tokens: usage_u64(object.get("cacheReadInputTokens")),
        cache_write_input_tokens: usage_u64(object.get("cacheWriteInputTokens")),
    }
}

pub fn decode_stream(body: &[u8]) -> Result<BedrockResponse, ProviderError> {
    let mut cursor = std::io::Cursor::new(body);
    decode_stream_reader(&mut cursor, &mut SinkDiscard)
}

pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<BedrockResponse, ProviderError> {
    let mut cursor = std::io::Cursor::new(body);
    decode_stream_reader(&mut cursor, sink)
}

pub fn decode_stream_reader(
    reader: &mut dyn Read,
    sink: &mut dyn DeltaSink,
) -> Result<BedrockResponse, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    for_each_aws_event(reader, |event_type, payload| {
        state.consume(event_type, payload)
    })?;
    state.finish()
}

/// Sink used by the buffered decoder; deltas are intentionally dropped.
struct SinkDiscard;

impl DeltaSink for SinkDiscard {
    fn on_delta(&mut self, _delta: ProviderDelta) {}
}

fn for_each_aws_event(
    reader: &mut dyn Read,
    mut on_event: impl FnMut(&str, &[u8]) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut events = 0usize;
    loop {
        let read = reader
            .read(&mut chunk)
            .map_err(super::api_mode::stream_read_error)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        loop {
            if buffer.len() < 4 {
                break;
            }
            let total = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
            if !(16..=super::MAX_SSE_EVENT_BYTES.saturating_add(4096)).contains(&total) {
                return Err(ProviderError::malformed_response(
                    "bedrock event stream frame has an invalid length",
                ));
            }
            if buffer.len() < total {
                break;
            }
            events = events.saturating_add(1);
            if events > super::MAX_SSE_EVENTS {
                return Err(ProviderError::malformed_response(
                    "bedrock event stream exceeds the bounded event count",
                ));
            }
            parse_aws_event(&buffer[..total], &mut on_event)?;
            buffer.drain(..total);
        }
    }
    if !buffer.is_empty() {
        return Err(ProviderError::malformed_response(
            "bedrock event stream ended with a truncated frame",
        ));
    }
    Ok(())
}

fn parse_aws_event(
    message: &[u8],
    on_event: &mut impl FnMut(&str, &[u8]) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    if message.len() < 16 {
        return Err(ProviderError::malformed_response(
            "bedrock event stream frame is too short",
        ));
    }
    let total = u32::from_be_bytes([message[0], message[1], message[2], message[3]]) as usize;
    let headers_len = u32::from_be_bytes([message[4], message[5], message[6], message[7]]) as usize;
    let prelude_crc = u32::from_be_bytes([message[8], message[9], message[10], message[11]]);
    if total != message.len() {
        return Err(ProviderError::malformed_response(
            "bedrock event stream frame length does not match its prelude",
        ));
    }
    if crc32(&message[..8]) != prelude_crc {
        return Err(ProviderError::malformed_response(
            "bedrock event stream prelude checksum mismatch",
        ));
    }
    let headers_end = 12usize.saturating_add(headers_len);
    let payload_end = total.saturating_sub(4);
    if headers_end > payload_end {
        return Err(ProviderError::malformed_response(
            "bedrock event stream frame headers exceed the frame length",
        ));
    }
    let message_crc = u32::from_be_bytes([
        message[total - 4],
        message[total - 3],
        message[total - 2],
        message[total - 1],
    ]);
    if crc32(&message[..total - 4]) != message_crc {
        return Err(ProviderError::malformed_response(
            "bedrock event stream message checksum mismatch",
        ));
    }
    let headers = parse_aws_headers(&message[12..headers_end])?;
    let payload = &message[headers_end..payload_end];
    let event_type = headers.get(":event-type").map(String::as_str).unwrap_or("");
    let message_type = headers
        .get(":message-type")
        .map(String::as_str)
        .unwrap_or("");
    if message_type == "exception"
        || headers.contains_key(":exception-type")
        || event_type.ends_with("Exception")
    {
        let detail = serde_json::from_slice::<Value>(payload)
            .ok()
            .and_then(|value| {
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "bedrock event stream returned an exception".into());
        return Err(ProviderError::malformed_response(detail));
    }
    if event_type.is_empty() {
        return Err(ProviderError::malformed_response(
            "bedrock event stream frame has no :event-type header",
        ));
    }
    on_event(event_type, payload)
}

fn parse_aws_headers(bytes: &[u8]) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut headers = BTreeMap::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let name_len = *bytes.get(index).ok_or_else(|| {
            ProviderError::malformed_response("bedrock event stream header name is truncated")
        })? as usize;
        index += 1;
        let name_end = index.saturating_add(name_len);
        let name = bytes.get(index..name_end).ok_or_else(|| {
            ProviderError::malformed_response("bedrock event stream header name is truncated")
        })?;
        let name = std::str::from_utf8(name).map_err(|_| {
            ProviderError::malformed_response("bedrock event stream header name is not UTF-8")
        })?;
        index = name_end;
        let value_type = *bytes.get(index).ok_or_else(|| {
            ProviderError::malformed_response("bedrock event stream header type is truncated")
        })?;
        index += 1;
        let value = match value_type {
            0 | 1 => String::new(),
            2 => {
                index = index.saturating_add(1);
                String::new()
            }
            3 => {
                index = index.saturating_add(2);
                String::new()
            }
            4 => {
                index = index.saturating_add(4);
                String::new()
            }
            5 | 8 => {
                index = index.saturating_add(8);
                String::new()
            }
            9 => {
                index = index.saturating_add(16);
                String::new()
            }
            6 | 7 => {
                let length = read_u16(bytes, index)? as usize;
                index += 2;
                let end = index.saturating_add(length);
                let raw = bytes.get(index..end).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "bedrock event stream header value is truncated",
                    )
                })?;
                index = end;
                if value_type == 7 {
                    std::str::from_utf8(raw)
                        .map_err(|_| {
                            ProviderError::malformed_response(
                                "bedrock event stream header value is not UTF-8",
                            )
                        })?
                        .to_owned()
                } else {
                    String::new()
                }
            }
            _ => {
                return Err(ProviderError::malformed_response(
                    "bedrock event stream header has an unknown value type",
                ))
            }
        };
        if index > bytes.len() {
            return Err(ProviderError::malformed_response(
                "bedrock event stream header value is truncated",
            ));
        }
        headers.insert(name.to_owned(), value);
    }
    Ok(headers)
}

fn read_u16(bytes: &[u8], index: usize) -> Result<u16, ProviderError> {
    let raw = bytes.get(index..index + 2).ok_or_else(|| {
        ProviderError::malformed_response("bedrock event stream header length is truncated")
    })?;
    Ok(u16::from_be_bytes([raw[0], raw[1]]))
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Default)]
struct StreamState<'a> {
    text_parts: Vec<String>,
    current_text: String,
    content_bytes: usize,
    blocks: BTreeMap<usize, OpenBlock>,
    current_block: Option<usize>,
    tool_calls: Vec<ProviderToolCall>,
    total_argument_bytes: usize,
    seen_ids: BTreeSet<String>,
    usage: BedrockUsage,
    stop_reason: Option<String>,
    saw_message_stop: bool,
    sink: Option<&'a mut dyn DeltaSink>,
}

enum OpenBlock {
    Text,
    ToolUse {
        id: String,
        name: String,
        input: String,
    },
}

impl StreamState<'_> {
    fn emit(&mut self, delta: ProviderDelta) {
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.on_delta(delta);
        }
    }

    fn flush_text(&mut self) {
        if !self.current_text.is_empty() {
            self.text_parts.push(std::mem::take(&mut self.current_text));
        }
    }

    fn consume(&mut self, event_type: &str, payload: &[u8]) -> Result<(), ProviderError> {
        if self.saw_message_stop && event_type != "metadata" {
            return Ok(());
        }
        let object = parse_json_object(payload, "bedrock converse stream event")?;
        match event_type {
            "messageStart" => Ok(()),
            "contentBlockStart" => {
                let index = self.event_index(&object, true)?;
                if self.blocks.contains_key(&index) {
                    return Err(ProviderError::malformed_response(
                        "bedrock stream started the same content block twice",
                    ));
                }
                let start = object
                    .get("start")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "bedrock contentBlockStart has no start object",
                        )
                    })?;
                if let Some(tool_use) = start.get("toolUse") {
                    let tool_use = tool_use.as_object().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "bedrock contentBlockStart toolUse is not an object",
                        )
                    })?;
                    let id = tool_use
                        .get("toolUseId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ProviderError::malformed_response(
                                "bedrock toolUse start has no string toolUseId",
                            )
                        })?;
                    let name = tool_use
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ProviderError::malformed_response(
                                "bedrock toolUse start has no string name",
                            )
                        })?;
                    self.flush_text();
                    self.blocks.insert(
                        index,
                        OpenBlock::ToolUse {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            input: String::new(),
                        },
                    );
                    self.emit(ProviderDelta::ToolCallStart {
                        id: id.to_owned(),
                        name: name.to_owned(),
                    });
                } else {
                    self.blocks.insert(index, OpenBlock::Text);
                    if let Some(text) = start.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            self.append_text(text)?;
                            self.emit(ProviderDelta::Text(text.to_owned()));
                        }
                    }
                }
                self.current_block = Some(index);
                Ok(())
            }
            "contentBlockDelta" => {
                let index = self.event_index(&object, false)?;
                let delta = object
                    .get("delta")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::malformed_response(
                            "bedrock contentBlockDelta has no delta object",
                        )
                    })?;
                if let Some(text) = delta.get("text") {
                    let text = text.as_str().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "bedrock text delta has a non-string text",
                        )
                    })?;
                    self.blocks.entry(index).or_insert(OpenBlock::Text);
                    self.append_text(text)?;
                    if !text.is_empty() {
                        self.emit(ProviderDelta::Text(text.to_owned()));
                    }
                } else if let Some(tool_use) = delta.get("toolUse") {
                    let tool_use = tool_use.as_object().ok_or_else(|| {
                        ProviderError::malformed_response("bedrock toolUse delta is not an object")
                    })?;
                    let fragment =
                        tool_use
                            .get("input")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "bedrock toolUse delta has no string input",
                                )
                            })?;
                    match self.blocks.get_mut(&index) {
                        Some(OpenBlock::ToolUse { input, .. }) => {
                            input.push_str(fragment);
                        }
                        _ => {
                            return Err(ProviderError::malformed_response(
                                "bedrock toolUse delta references an unopened tool block",
                            ))
                        }
                    }
                    if !fragment.is_empty() {
                        self.emit(ProviderDelta::ToolCallArgs(fragment.to_owned()));
                    }
                } else if let Some(reasoning) = delta.get("reasoningContent") {
                    let reasoning = reasoning.as_object().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "bedrock reasoningContent delta is not an object",
                        )
                    })?;
                    let text = reasoning
                        .get("text")
                        .or_else(|| {
                            reasoning
                                .get("reasoningText")
                                .and_then(Value::as_object)
                                .and_then(|text| text.get("text"))
                        })
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !text.is_empty() {
                        self.emit(ProviderDelta::Reasoning(text.to_owned()));
                    }
                }
                self.current_block = Some(index);
                Ok(())
            }
            "contentBlockStop" => {
                let index = self.event_index(&object, false)?;
                if let Some(OpenBlock::ToolUse { id, name, input }) = self.blocks.remove(&index) {
                    let input = parse_arguments(&input, "bedrock streamed tool input")
                        .map_err(as_malformed)?;
                    let arguments =
                        serialize_object(&Value::Object(input), "bedrock streamed tool input")
                            .map_err(as_malformed)?;
                    push_tool_call(
                        &mut self.tool_calls,
                        &mut self.total_argument_bytes,
                        &mut self.seen_ids,
                        ProviderToolCall::new(&id, &name, arguments),
                    )?;
                    self.emit(ProviderDelta::ToolCallEnd { id });
                } else {
                    self.flush_text();
                }
                self.current_block = None;
                Ok(())
            }
            "messageStop" => {
                self.saw_message_stop = true;
                self.stop_reason = object
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(())
            }
            "metadata" => {
                self.usage = decode_usage(object.get("usage"));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn append_text(&mut self, text: &str) -> Result<(), ProviderError> {
        self.content_bytes = self.content_bytes.saturating_add(text.len());
        if self.content_bytes > MAX_ASSISTANT_CONTENT_BYTES {
            return Err(ProviderError::malformed_response(
                "bedrock stream text exceeds the bounded response size",
            ));
        }
        self.current_text.push_str(text);
        Ok(())
    }

    fn event_index(
        &self,
        object: &Map<String, Value>,
        new_block: bool,
    ) -> Result<usize, ProviderError> {
        if let Some(index) = object.get("contentBlockIndex") {
            let index = index.as_u64().ok_or_else(|| {
                ProviderError::malformed_response(
                    "bedrock stream contentBlockIndex is not an unsigned integer",
                )
            })?;
            return usize::try_from(index).map_err(|_| {
                ProviderError::malformed_response(
                    "bedrock stream contentBlockIndex exceeds the addressable range",
                )
            });
        }
        if new_block {
            Ok(self.blocks.len())
        } else {
            Ok(self.current_block.unwrap_or_else(|| self.blocks.len()))
        }
    }

    fn finish(mut self) -> Result<BedrockResponse, ProviderError> {
        self.flush_text();
        if !self.saw_message_stop {
            return Err(ProviderError::malformed_response(
                "bedrock converse stream ended before messageStop",
            ));
        }
        let content = self.text_parts.join("\n");
        if content.is_empty() && self.tool_calls.is_empty() {
            return Err(ProviderError::malformed_response(
                "bedrock converse stream produced no text or tool calls",
            ));
        }
        let mut finish_reason =
            stop_reason_to_finish_reason(self.stop_reason.as_deref()).to_owned();
        if !self.tool_calls.is_empty() && finish_reason == "stop" {
            finish_reason = "tool_calls".into();
        }
        Ok(BedrockResponse {
            response: ProviderResponse {
                content,
                mode: CompletionMode::Streaming,
                finish_reason: Some(finish_reason),
                tool_calls: self.tool_calls,
                usage: self.usage.provider_usage(),
            },
            usage: self.usage,
        })
    }
}

/// Current UTC timestamp in the SigV4 `YYYYMMDDTHHMMSSZ` form.
pub fn current_amz_date() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

/// Produce the `x-amz-date`, optional `x-amz-security-token` and
/// `Authorization` headers for one request. `canonical_uri` must be exactly the
/// request target sent on the wire (already percent-encoded); `host` must be
/// exactly the `Host` header value.
pub fn sign_request(
    credentials: &BedrockCredentials,
    method: &str,
    canonical_uri: &str,
    host: &str,
    body: &[u8],
    amz_date: &str,
) -> Result<Vec<(String, String)>, ProviderError> {
    credentials.validate()?;
    if !matches!(method, "POST" | "GET" | "PUT" | "DELETE" | "HEAD") {
        return Err(ProviderError::invalid_request(
            "bedrock SigV4 request method is unsupported",
        ));
    }
    if !canonical_uri.starts_with('/')
        || canonical_uri
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(ProviderError::invalid_request(
            "bedrock SigV4 canonical URI is malformed",
        ));
    }
    if !valid_header_secret(host) {
        return Err(ProviderError::invalid_request(
            "bedrock SigV4 host header is malformed",
        ));
    }
    if amz_date.len() != 16 || !amz_date.ends_with('Z') {
        return Err(ProviderError::invalid_request(
            "bedrock SigV4 timestamp must be YYYYMMDDTHHMMSSZ",
        ));
    }
    let date = &amz_date[..8];
    let mut canonical_headers = format!("host:{host}\nx-amz-date:{amz_date}\n");
    let mut signed_headers = "host;x-amz-date".to_owned();
    let mut headers = vec![("x-amz-date".to_owned(), amz_date.to_owned())];
    if let Some(token) = &credentials.session_token {
        canonical_headers.push_str(&format!("x-amz-security-token:{token}\n"));
        signed_headers.push_str(";x-amz-security-token");
        headers.push(("x-amz-security-token".to_owned(), token.clone()));
    }
    let payload_hash = hex_lower(&Sha256::digest(body));
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date}/{}/bedrock/aws4_request", credentials.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_lower(&Sha256::digest(canonical_request.as_bytes()))
    );
    let signing_key = hmac_sha256(
        &hmac_sha256(
            &hmac_sha256(
                &hmac_sha256(
                    format!("AWS4{}", credentials.secret_access_key).as_bytes(),
                    date.as_bytes(),
                ),
                credentials.region.as_bytes(),
            ),
            b"bedrock",
        ),
        b"aws4_request",
    );
    let signature = hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    headers.push((
        "Authorization".to_owned(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    ));
    Ok(headers)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        block[..digest.len()].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut inner_pad = [0u8; BLOCK_SIZE];
    let mut outer_pad = [0u8; BLOCK_SIZE];
    for index in 0..BLOCK_SIZE {
        inner_pad[index] = block[index] ^ 0x36;
        outer_pad[index] = block[index] ^ 0x5c;
    }
    inner.update(inner_pad);
    inner.update(data);
    let inner = inner.finalize();
    outer.update(outer_pad);
    outer.update(inner);
    let outer = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&outer);
    result
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn percent_encode_path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}
