//! Google Gemini `generateContent` encoder/decoder.
//!
//! Request shape: `contents[]` with user/model turns and parts (`text`,
//! `functionCall`, `functionResponse`), optional `systemInstruction`,
//! `generationConfig.maxOutputTokens`, and `tools[].functionDeclarations`.
//! Responses are decoded from `candidates[0].content.parts[]`, `finishReason`,
//! `usageMetadata`; streaming chunks are SSE `data:` payloads.

use super::api_mode::{
    append_content, as_malformed, for_each_sse_event, parse_arguments, parse_json_object,
    push_tool_call, serialize_object, usage_u64, validate_request_messages, validate_system,
    validate_tool_definitions,
};
use super::{
    validate_tool_name, CompletionMode, DeltaSink, ProviderDelta, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderToolCall, Usage, MAX_ASSISTANT_CONTENT_BYTES,
    MAX_PROVIDER_TOOL_CALLS,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const VERTEX_EXPRESS_BASE_URL: &str =
    "https://aiplatform.googleapis.com/v1beta1/publishers/google";
const GEMINI_STUDIO_HOST: &str = "generativelanguage.googleapis.com";
const VERTEX_EXPRESS_HOST: &str = "aiplatform.googleapis.com";

fn base_url_hostname(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if let Some(rest) = trimmed.strip_prefix("//") {
        rest
    } else if let Some(index) = trimmed.find("://") {
        &trimmed[index + 3..]
    } else {
        trimmed
    };
    let authority = candidate.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with('[') {
        let Some(end) = host_port.find(']') else {
            return String::new();
        };
        return host_port[1..end]
            .to_ascii_lowercase()
            .trim_end_matches('.')
            .to_string();
    }
    let host = host_port.split(':').next().unwrap_or(host_port);
    host.to_ascii_lowercase().trim_end_matches('.').to_string()
}

pub fn is_gemini_studio_base_url(base_url: &str) -> bool {
    base_url_hostname(base_url) == GEMINI_STUDIO_HOST
}

pub fn is_vertex_express_base_url(base_url: &str) -> bool {
    let normalized = base_url.trim().to_ascii_lowercase();
    let host = base_url_hostname(&normalized);
    let vertex = host == VERTEX_EXPRESS_HOST || host.ends_with(&format!("-{VERTEX_EXPRESS_HOST}"));
    vertex && !normalized.contains("/endpoints/")
}

fn is_api_version_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.len() < 2 || !matches!(bytes[0], b'v' | b'V') {
        return false;
    }
    let mut index = 1;
    let digits_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits_start {
        return false;
    }
    let rest = &bytes[index..];
    if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case(b"alpha") {
        index += 5;
    } else if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"beta") {
        index += 4;
    }
    bytes[index..].iter().all(u8::is_ascii_digit)
}

fn strip_openai_suffix(value: &str) -> &str {
    let Some(index) = value.len().checked_sub(7) else {
        return value;
    };
    if value.is_char_boundary(index) && value[index..].eq_ignore_ascii_case("/openai") {
        &value[..index]
    } else {
        value
    }
}

pub fn normalize_gemini_base_url<'a>(base_url: impl Into<Option<&'a str>>) -> String {
    let base_url = base_url.into();
    let mut trimmed = base_url.unwrap_or("").trim().trim_end_matches('/');
    trimmed = strip_openai_suffix(trimmed).trim_end_matches('/');
    let owned;
    if trimmed.is_empty() {
        owned = DEFAULT_GEMINI_BASE_URL.to_string();
    } else {
        owned = trimmed.to_string();
    }
    if is_vertex_express_base_url(&owned) {
        if owned.to_ascii_lowercase().ends_with("/publishers/google") {
            return owned;
        }
        let has_version = is_api_version_segment(owned.rsplit('/').next().unwrap_or(""));
        let mut completed = owned;
        if !completed.to_ascii_lowercase().contains("/projects/") && !has_version {
            completed.push_str("/v1beta1");
        }
        completed.push_str("/publishers/google");
        return completed;
    }
    let last = owned.rsplit('/').next().unwrap_or("");
    if is_api_version_segment(last) {
        owned
    } else {
        format!("{owned}/v1beta")
    }
}

pub fn is_native_gemini_base_url(base_url: &str) -> bool {
    let normalized = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    if normalized.ends_with("/openai") {
        return false;
    }
    is_gemini_studio_base_url(base_url) || is_vertex_express_base_url(base_url)
}

pub fn is_gemini_openai_compat_base_url(base_url: &str) -> bool {
    let normalized = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    !normalized.is_empty() && is_gemini_studio_base_url(base_url) && normalized.ends_with("/openai")
}

pub fn gemini_accepts_parameters_json_schema(base_url: &str) -> bool {
    base_url
        .trim()
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/v1beta")
}

#[derive(Debug, Clone, Copy)]
pub struct GeminiRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiUsage {
    pub prompt_tokens: Option<u64>,
    pub candidates_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub thoughts_tokens: Option<u64>,
}

impl GeminiUsage {
    fn provider_usage(&self) -> Usage {
        Usage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: match (self.candidates_tokens, self.thoughts_tokens) {
                (None, None) => None,
                (candidates, thoughts) => Some(
                    candidates
                        .unwrap_or(0)
                        .saturating_add(thoughts.unwrap_or(0)),
                ),
            },
            cached_tokens: self.cached_tokens,
            cache_creation_tokens: None,
            reasoning_tokens: self.thoughts_tokens,
            cost_usd: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GeminiResponse {
    pub response: ProviderResponse,
    pub thinking: Vec<String>,
    pub usage: GeminiUsage,
}

pub fn encode_request(request: &GeminiRequest<'_>) -> Result<Value, ProviderError> {
    validate_request_messages(request.model, request.messages)?;
    validate_tool_definitions(request.tools)?;
    if request.max_tokens == 0 {
        return Err(ProviderError::invalid_request(
            "gemini generateContent requests require a positive maxOutputTokens",
        ));
    }
    let contents = encode_contents(request.messages)?;
    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));
    if let Some(system) = request.system {
        validate_system(system)?;
        body.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": system}]}),
        );
    }
    body.insert(
        "generationConfig".into(),
        json!({"maxOutputTokens": request.max_tokens}),
    );
    if !request.tools.is_empty() {
        body.insert("tools".into(), encode_tools(request.tools)?);
    }
    Ok(Value::Object(body))
}

fn encode_contents(messages: &[ProviderMessage]) -> Result<Vec<Value>, ProviderError> {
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
                        "gemini user message {index} carries tool-call fields"
                    )));
                }
                if message.content.trim().is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "gemini user message {index} content must not be empty"
                    )));
                }
                encoded.push(json!({
                    "role": "user",
                    "parts": [{"text": message.content}],
                }));
                merging_tool_results = false;
            }
            ProviderMessageRole::Assistant => {
                if message.tool_call_id.is_some() || message.name.is_some() {
                    return Err(ProviderError::invalid_request(format!(
                        "gemini model message {index} carries tool-result fields"
                    )));
                }
                if message.tool_calls.len() > MAX_PROVIDER_TOOL_CALLS {
                    return Err(ProviderError::invalid_request(format!(
                        "gemini model message {index} exceeds the tool-call cap"
                    )));
                }
                let mut parts = Vec::new();
                if !message.content.is_empty() {
                    parts.push(json!({"text": message.content}));
                }
                for (call_index, call) in message.tool_calls.iter().enumerate() {
                    validate_tool_name(&call.name)?;
                    let id = validate_tool_call_id(&call.id)?;
                    let args = parse_arguments(
                        &call.arguments,
                        &format!("gemini model message {index} tool call {call_index}"),
                    )?;
                    parts.push(json!({
                        "functionCall": {
                            "id": id,
                            "name": call.name,
                            "args": Value::Object(args),
                        }
                    }));
                }
                if parts.is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "gemini model message {index} has no parts"
                    )));
                }
                encoded.push(json!({"role": "model", "parts": parts}));
                merging_tool_results = false;
            }
            ProviderMessageRole::Tool => {
                if !message.tool_calls.is_empty() {
                    return Err(ProviderError::invalid_request(format!(
                        "gemini tool message {index} carries tool calls"
                    )));
                }
                let id = message.tool_call_id.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "gemini tool message {index} is missing its tool_call_id"
                    ))
                })?;
                let id = validate_tool_call_id(id)?;
                let name = message.name.as_deref().ok_or_else(|| {
                    ProviderError::invalid_request(format!(
                        "gemini tool message {index} is missing its tool name"
                    ))
                })?;
                validate_tool_name(name)?;
                let part = json!({
                    "functionResponse": {
                        "id": id,
                        "name": name,
                        "response": {"content": message.content},
                    }
                });
                if merging_tool_results {
                    let last = encoded.last_mut().ok_or_else(|| {
                        ProviderError::invalid_request(
                            "gemini function response has no preceding user turn",
                        )
                    })?;
                    let parts = last
                        .get_mut("parts")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| {
                            ProviderError::invalid_request(
                                "gemini function response cannot merge into the preceding turn",
                            )
                        })?;
                    parts.push(part);
                } else {
                    encoded.push(json!({"role": "user", "parts": [part]}));
                    merging_tool_results = true;
                }
            }
        }
    }
    Ok(encoded)
}

fn validate_tool_call_id(raw: &str) -> Result<&str, ProviderError> {
    if raw.is_empty()
        || raw.len() > super::MAX_PROVIDER_TOOL_CALL_ID_BYTES
        || !raw.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProviderError::invalid_request(
            "gemini tool call has an invalid id",
        ));
    }
    Ok(raw)
}

fn encode_tools(tools: &[Value]) -> Result<Value, ProviderError> {
    let mut seen_names = BTreeSet::new();
    let mut declarations = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let tool = tool.as_object().ok_or_else(|| {
            ProviderError::invalid_request(format!(
                "gemini tool definition {index} is not an object"
            ))
        })?;
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "gemini tool definition {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "gemini tool definition {index} has no string function.name"
                ))
            })?;
        validate_tool_name(name)?;
        if !seen_names.insert(name.to_owned()) {
            return Err(ProviderError::invalid_request(format!(
                "gemini tool definition {index} repeats a tool name"
            )));
        }
        let description = match function.get("description") {
            None | Some(Value::Null) => "",
            Some(Value::String(description)) => description.as_str(),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "gemini tool definition {index} function.description is not a string"
                )))
            }
        };
        let mut schema = match function.get("parameters") {
            None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
            Some(Value::Object(schema)) => Value::Object(schema.clone()),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "gemini tool definition {index} parameters is not an object"
                )))
            }
        };
        if schema.get("type").is_none() {
            schema["type"] = json!("object");
        } else if schema.get("type").and_then(Value::as_str) != Some("object") {
            return Err(ProviderError::invalid_request(format!(
                "gemini tool definition {index} parameters must describe an object"
            )));
        }
        declarations.push(json!({
            "name": name,
            "description": description,
            "parametersJsonSchema": schema,
        }));
    }
    Ok(json!([{"functionDeclarations": declarations}]))
}

pub fn decode_response(body: &[u8]) -> Result<GeminiResponse, ProviderError> {
    let object = parse_json_object(body, "gemini response")?;
    if let Some(reason) = prompt_block_reason(&object)? {
        return Err(blocked_error(&reason));
    }
    let candidates = object
        .get("candidates")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::malformed_response("gemini response has no candidates array")
        })?;
    let candidate = candidates
        .first()
        .ok_or_else(|| ProviderError::malformed_response("gemini response has no candidates"))?;
    let candidate = candidate.as_object().ok_or_else(|| {
        ProviderError::malformed_response("gemini response candidates[0] is not an object")
    })?;
    let finish_reason = candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "gemini response candidates[0] has no string finishReason",
            )
        })?;
    let content = candidate.get("content");
    if content.is_none() {
        if is_safety_finish_reason(finish_reason) {
            return Err(blocked_error(finish_reason));
        }
        return Err(ProviderError::malformed_response(
            "gemini response candidates[0] has no content",
        ));
    }
    let content = content.and_then(Value::as_object).ok_or_else(|| {
        ProviderError::malformed_response("gemini response candidates[0].content is not an object")
    })?;
    let parts = content
        .get("parts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "gemini response candidates[0].content has no parts array",
            )
        })?;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    let mut total_argument_bytes = 0usize;
    let mut seen_ids = BTreeSet::new();
    decode_parts(
        parts,
        &mut text,
        &mut thinking,
        &mut tool_calls,
        &mut total_argument_bytes,
        &mut seen_ids,
        None,
    )?;
    if text.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::malformed_response(
            "gemini response contained no text or functionCall content",
        ));
    }
    let usage = decode_usage(object.get("usageMetadata"));
    let thinking = if thinking.is_empty() {
        Vec::new()
    } else {
        vec![thinking]
    };
    Ok(GeminiResponse {
        response: ProviderResponse {
            content: text,
            mode: CompletionMode::NonStreaming,
            finish_reason: Some(finish_reason.to_owned()),
            tool_calls,
            usage: usage.provider_usage(),
        },
        thinking,
        usage,
    })
}

fn decode_parts<'s>(
    parts: &[Value],
    text: &mut String,
    thinking: &mut String,
    tool_calls: &mut Vec<ProviderToolCall>,
    total_argument_bytes: &mut usize,
    seen_ids: &mut BTreeSet<String>,
    mut sink: Option<&mut (dyn DeltaSink + 's)>,
) -> Result<(), ProviderError> {
    for (index, part) in parts.iter().enumerate() {
        let part = part.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "gemini response part {index} is not an object"
            ))
        })?;
        let thought = match part.get("thought") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(ProviderError::malformed_response(format!(
                    "gemini response part {index} thought is not a boolean"
                )))
            }
        };
        let text_value = part.get("text");
        let call_value = part.get("functionCall");
        match (text_value, call_value) {
            (Some(_), Some(_)) => {
                return Err(ProviderError::malformed_response(format!(
                    "gemini response part {index} carries both text and functionCall"
                )))
            }
            (Some(text_value), None) => {
                let value = text_value.as_str().ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "gemini response part {index} text is not a string"
                    ))
                })?;
                if thought {
                    if thinking.len().saturating_add(value.len()) > MAX_ASSISTANT_CONTENT_BYTES {
                        return Err(ProviderError::malformed_response(
                            "gemini thinking content exceeds the bounded response size",
                        ));
                    }
                    thinking.push_str(value);
                    if !value.is_empty() {
                        if let Some(sink) = sink.as_deref_mut() {
                            sink.on_delta(ProviderDelta::Reasoning(value.to_owned()));
                        }
                    }
                } else {
                    append_content(text, value)?;
                    if !value.is_empty() {
                        if let Some(sink) = sink.as_deref_mut() {
                            sink.on_delta(ProviderDelta::Text(value.to_owned()));
                        }
                    }
                }
            }
            (None, Some(call_value)) => {
                if thought {
                    return Err(ProviderError::malformed_response(format!(
                        "gemini response part {index} is a thought functionCall"
                    )));
                }
                let call = call_value.as_object().ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "gemini response part {index} functionCall is not an object"
                    ))
                })?;
                let name = call.get("name").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(format!(
                        "gemini response part {index} functionCall has no string name"
                    ))
                })?;
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                let arguments =
                    serialize_object(&args, "gemini functionCall args").map_err(as_malformed)?;
                let id = match call.get("id") {
                    None | Some(Value::Null) => format!("call_{}", tool_calls.len()),
                    Some(Value::String(id)) => id.clone(),
                    Some(_) => {
                        return Err(ProviderError::malformed_response(format!(
                            "gemini response part {index} functionCall id is not a string"
                        )))
                    }
                };
                push_tool_call(
                    tool_calls,
                    total_argument_bytes,
                    seen_ids,
                    ProviderToolCall::new(id.clone(), name.to_owned(), arguments.clone()),
                )?;
                if let Some(sink) = sink.as_deref_mut() {
                    sink.on_delta(ProviderDelta::ToolCallStart {
                        id: id.clone(),
                        name: name.to_owned(),
                    });
                    sink.on_delta(ProviderDelta::ToolCallArgs(arguments));
                    sink.on_delta(ProviderDelta::ToolCallEnd { id });
                }
            }
            (None, None) => {
                return Err(ProviderError::malformed_response(format!(
                    "gemini response part {index} has no supported text or functionCall field"
                )))
            }
        }
    }
    Ok(())
}

fn prompt_block_reason(object: &Map<String, Value>) -> Result<Option<String>, ProviderError> {
    let Some(feedback) = object.get("promptFeedback") else {
        return Ok(None);
    };
    if feedback.is_null() {
        return Ok(None);
    }
    let feedback = feedback.as_object().ok_or_else(|| {
        ProviderError::malformed_response("gemini response promptFeedback is not an object")
    })?;
    match feedback.get("blockReason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(reason)) => Ok(Some(reason.clone())),
        Some(_) => Err(ProviderError::malformed_response(
            "gemini response promptFeedback.blockReason is not a string",
        )),
    }
}

fn is_safety_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "LANGUAGE"
    )
}

fn blocked_error(reason: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "gemini response was blocked by safety filters ({reason})"
    ))
}

fn decode_usage(usage: Option<&Value>) -> GeminiUsage {
    let Some(Value::Object(object)) = usage else {
        return GeminiUsage::default();
    };
    GeminiUsage {
        prompt_tokens: usage_u64(object.get("promptTokenCount")),
        candidates_tokens: usage_u64(object.get("candidatesTokenCount")),
        total_tokens: usage_u64(object.get("totalTokenCount")),
        cached_tokens: usage_u64(object.get("cachedContentTokenCount")),
        thoughts_tokens: usage_u64(object.get("thoughtsTokenCount")),
    }
}

pub fn decode_stream(body: &[u8]) -> Result<GeminiResponse, ProviderError> {
    decode_stream_inner(body, None)
}

/// Decode a Gemini SSE stream, feeding every native delta to `sink`.
pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<GeminiResponse, ProviderError> {
    decode_stream_inner(body, Some(sink))
}

/// Decode a Gemini SSE stream as its bytes arrive.
pub fn decode_stream_reader(
    reader: &mut dyn std::io::Read,
    sink: &mut dyn DeltaSink,
) -> Result<GeminiResponse, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    super::api_mode::for_each_sse_event_reader(reader, |_event_name, data| state.consume(data))?;
    state.finish()
}

fn decode_stream_inner(
    body: &[u8],
    sink: Option<&mut dyn DeltaSink>,
) -> Result<GeminiResponse, ProviderError> {
    let mut state = StreamState {
        sink,
        ..StreamState::default()
    };
    for_each_sse_event(body, |_event_name, data| state.consume(data))?;
    state.finish()
}

#[derive(Default)]
struct StreamState<'a> {
    content: String,
    thinking: String,
    tool_calls: Vec<ProviderToolCall>,
    total_argument_bytes: usize,
    seen_ids: BTreeSet<String>,
    usage: GeminiUsage,
    finish_reason: Option<String>,
    chunks: usize,
    sink: Option<&'a mut dyn DeltaSink>,
}

impl StreamState<'_> {
    fn consume(&mut self, data: &[u8]) -> Result<(), ProviderError> {
        let object = parse_json_object(data, "gemini stream chunk")?;
        self.chunks = self.chunks.saturating_add(1);
        if let Some(reason) = prompt_block_reason(&object)? {
            return Err(blocked_error(&reason));
        }
        if let Some(usage) = object.get("usageMetadata") {
            self.usage = decode_usage(Some(usage));
        }
        let Some(candidates) = object.get("candidates") else {
            return Ok(());
        };
        let candidates = candidates.as_array().ok_or_else(|| {
            ProviderError::malformed_response("gemini stream chunk candidates is not an array")
        })?;
        let Some(candidate) = candidates.first() else {
            return Ok(());
        };
        let candidate = candidate.as_object().ok_or_else(|| {
            ProviderError::malformed_response("gemini stream chunk candidates[0] is not an object")
        })?;
        let finish_reason = match candidate.get("finishReason") {
            None | Some(Value::Null) => None,
            Some(Value::String(reason)) => Some(reason.clone()),
            Some(_) => {
                return Err(ProviderError::malformed_response(
                    "gemini stream chunk finishReason is not a string",
                ))
            }
        };
        let content = candidate.get("content");
        if content.is_none() {
            if let Some(reason) = &finish_reason {
                if is_safety_finish_reason(reason) {
                    return Err(blocked_error(reason));
                }
            }
            if finish_reason.is_none() {
                return Err(ProviderError::malformed_response(
                    "gemini stream chunk has neither content nor finishReason",
                ));
            }
            self.finish_reason = finish_reason;
            return Ok(());
        }
        let content = content.and_then(Value::as_object).ok_or_else(|| {
            ProviderError::malformed_response(
                "gemini stream chunk candidates[0].content is not an object",
            )
        })?;
        let parts = content
            .get("parts")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ProviderError::malformed_response(
                    "gemini stream chunk candidates[0].content has no parts array",
                )
            })?;
        decode_parts(
            parts,
            &mut self.content,
            &mut self.thinking,
            &mut self.tool_calls,
            &mut self.total_argument_bytes,
            &mut self.seen_ids,
            self.sink.as_deref_mut(),
        )?;
        if finish_reason.is_some() {
            self.finish_reason = finish_reason;
        }
        Ok(())
    }

    fn finish(self) -> Result<GeminiResponse, ProviderError> {
        if self.chunks == 0 {
            return Err(ProviderError::malformed_response(
                "gemini stream contained no chunks",
            ));
        }
        if self.finish_reason.is_none() {
            return Err(ProviderError::malformed_response(
                "gemini stream ended without a finishReason",
            ));
        }
        if self.content.is_empty() && self.tool_calls.is_empty() {
            return Err(ProviderError::malformed_response(
                "gemini stream produced no text or functionCall content",
            ));
        }
        let thinking = if self.thinking.is_empty() {
            Vec::new()
        } else {
            vec![self.thinking]
        };
        Ok(GeminiResponse {
            response: ProviderResponse {
                content: self.content,
                mode: CompletionMode::Streaming,
                finish_reason: self.finish_reason,
                tool_calls: self.tool_calls,
                usage: self.usage.provider_usage(),
            },
            thinking,
            usage: self.usage,
        })
    }
}
