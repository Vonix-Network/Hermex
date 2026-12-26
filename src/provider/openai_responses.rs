//! OpenAI Responses API (`codex_responses`) wire support.
//!
//! The request carries `model`, `input` (role messages plus typed
//! `function_call` / `function_call_output` items), Responses-shaped `tools`,
//! the optional top-level `instructions`, and `stream`. Responses are parsed
//! from `output[]` items (`message` parts and `function_call`), SSE from
//! `response.output_text.delta` / `response.function_call_arguments.delta` (with
//! `response.output_item.added|done` supplying ids and names), and usage from
//! the `usage` object.

use super::api_mode::{
    append_content, for_each_sse_event, parse_json_object, push_tool_call, usage_u64,
    validate_request_messages, validate_system, validate_tool_definitions,
};
use super::{
    CompletionMode, DeltaSink, ProviderContentPart, ProviderDelta, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderToolCall, Usage as ProviderUsage,
    MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Absolute path for the Responses endpoint (upstream `/v1/responses`).
pub const RESPONSES_PATH: &str = "/v1/responses";

const DEFAULT_PARAMETERS: &str = r#"{"type":"object","properties":{}}"#;
const MAX_ERROR_TEXT_BYTES: usize = 256;

/// Chat Completions audio format aliases → Responses inline media type.
const AUDIO_MEDIA_TYPES: &[(&str, &str)] = &[
    ("wav", "audio/wav"),
    ("x-wav", "audio/wav"),
    ("wave", "audio/wav"),
    ("vnd.wave", "audio/wav"),
    ("mp3", "audio/mpeg"),
    ("mpeg", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("x-m4a", "audio/mp4"),
    ("mp4", "audio/mp4"),
    ("webm", "audio/webm"),
    ("ogg", "audio/ogg"),
];
/// Inline data-URL cap for one audio clip (50 MiB).
const MAX_INLINE_AUDIO_URL_CHARS: usize = 50 * 1024 * 1024;
const ASSISTANT_IMAGE_PLACEHOLDER: &str = "[Assistant image omitted during replay]";

fn audio_media_type(format: &str) -> Option<&'static str> {
    let format = format.trim().to_ascii_lowercase();
    AUDIO_MEDIA_TYPES
        .iter()
        .find_map(|(alias, mime)| (*alias == format).then_some(*mime))
}

fn is_valid_base64(data: &str) -> bool {
    if data.is_empty() || data.len() % 4 != 0 {
        return false;
    }
    let mut padding = 0usize;
    for byte in data.bytes() {
        if byte == b'=' {
            padding += 1;
            if padding > 2 {
                return false;
            }
        } else if padding > 0 {
            return false;
        } else if !byte.is_ascii_alphanumeric() && !matches!(byte, b'+' | b'/') {
            return false;
        }
    }
    true
}

fn inline_audio_wire_part(mime: Option<&str>, data: &str) -> Result<Value, &'static str> {
    let Some(mime) = mime else {
        return Err("unsupported audio format (send wav, mp3, m4a, webm, or ogg)");
    };
    if data.len() + mime.len() + "data:;base64,".len() > MAX_INLINE_AUDIO_URL_CHARS {
        return Err("inline audio is over the 50 MiB limit");
    }
    if !is_valid_base64(data) {
        return Err("inline audio is not valid base64");
    }
    Ok(json!({
        "type": "input_audio",
        "audio_url": format!("data:{mime};base64,{data}"),
    }))
}

fn omitted_audio_text(role: &str, reason: &str) -> Value {
    let text_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    json!({"type": text_type, "text": format!("[audio omitted: {reason}]")})
}

/// Convert one audio part to Responses `input_audio`; non-user or invalid clips degrade to an
/// explicit `[audio omitted: ...]` text part instead of being silently dropped or 400ing.
fn input_audio_part(part: &ProviderContentPart, role: &str) -> Value {
    if role != "user" {
        let reason = match role {
            "assistant" => "only user messages can carry audio",
            "tool" => "this endpoint takes audio only in user messages",
            _ => "only user messages can carry audio",
        };
        return omitted_audio_text(role, reason);
    }
    let wire = match part {
        ProviderContentPart::InputAudio { data, format } => {
            if data.trim().is_empty() {
                return omitted_audio_text(role, "the clip has no data");
            }
            let mime = format.as_deref().and_then(audio_media_type);
            inline_audio_wire_part(mime, data.trim())
        }
        ProviderContentPart::AudioFileId(file_id) => {
            let file_id = file_id.trim();
            if file_id.is_empty() {
                return omitted_audio_text(role, "the clip has no data");
            }
            return json!({"type": "input_audio", "file_id": file_id});
        }
        ProviderContentPart::AudioUrl(url) => {
            let url = url.trim();
            let (header, data) = url.split_once(',').unwrap_or((url, ""));
            let header_lower = header.to_ascii_lowercase();
            let Some(parameters) = header_lower.strip_prefix("data:") else {
                return omitted_audio_text(
                    role,
                    "remote audio URLs are not supported; send the clip inline",
                );
            };
            let mut segments = parameters.split(';');
            let media_type = segments.next().unwrap_or("").trim();
            let is_base64 = segments.any(|segment| segment.trim() == "base64");
            if !is_base64 {
                return omitted_audio_text(role, "inline audio must be base64-encoded");
            }
            let subtype = media_type.strip_prefix("audio/").unwrap_or("");
            inline_audio_wire_part(audio_media_type(subtype), data)
        }
        _ => return omitted_audio_text(role, "the clip has no data"),
    };
    match wire {
        Ok(value) => value,
        Err(reason) => omitted_audio_text(role, reason),
    }
}

/// Convert one image part. Assistant replays always degrade to a text placeholder (an assistant
/// `input_image` 400s every replay); a user image with an empty URL is omitted.
fn input_image_part(part: &ProviderContentPart, role: &str) -> Option<Value> {
    if role == "assistant" {
        return Some(json!({"type": "output_text", "text": ASSISTANT_IMAGE_PLACEHOLDER}));
    }
    let ProviderContentPart::ImageUrl { url, detail } = part else {
        return None;
    };
    if url.is_empty() {
        return None;
    }
    let mut image = json!({"type": "input_image", "image_url": url});
    if let Some(detail) = detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
    {
        image["detail"] = json!(detail);
    }
    Some(image)
}

fn reject_raw_video(parts: &[ProviderContentPart]) -> Result<(), ProviderError> {
    for part in parts {
        if let ProviderContentPart::Video { media_type } = part {
            let kind = if media_type.trim().is_empty() {
                "video"
            } else {
                media_type.trim()
            };
            return Err(ProviderError::invalid_request(format!(
                "Codex Responses does not support {kind} input; use a video-capable provider."
            )));
        }
    }
    Ok(())
}

/// Chat-style multimodal parts → Responses input parts for one role.
fn content_to_responses_parts(
    role: &str,
    lead_text: &str,
    parts: &[ProviderContentPart],
) -> Result<Vec<Value>, ProviderError> {
    reject_raw_video(parts)?;
    let text_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    let mut converted = Vec::new();
    if !lead_text.is_empty() {
        converted.push(json!({"type": text_type, "text": lead_text}));
    }
    for part in parts {
        match part {
            ProviderContentPart::Text(text) => {
                if !text.is_empty() {
                    converted.push(json!({"type": text_type, "text": text}));
                }
            }
            ProviderContentPart::InputAudio { .. }
            | ProviderContentPart::AudioUrl(_)
            | ProviderContentPart::AudioFileId(_) => {
                converted.push(input_audio_part(part, role));
            }
            ProviderContentPart::ImageUrl { .. } => {
                if let Some(image) = input_image_part(part, role) {
                    converted.push(image);
                }
            }
            ProviderContentPart::VideoReference { video_id } => {
                if role == "user" {
                    converted.push(json!({
                        "type": "input_video_reference",
                        "execution": "client",
                        "video_id": video_id,
                    }));
                }
            }
            ProviderContentPart::Video { .. } => {}
        }
    }
    Ok(converted)
}

/// Multimodal `function_call_output` cleaning: keep `input_text` / `input_image` /
/// `input_audio` parts, drop everything else (4xx otherwise). Audio in tool results follows the
/// user-message conversion rules upstream.
fn tool_output_parts(message: &ProviderMessage) -> Result<Vec<Value>, ProviderError> {
    reject_raw_video(&message.parts)?;
    let mut cleaned = Vec::new();
    if !message.content.is_empty() {
        cleaned.push(json!({"type": "input_text", "text": message.content}));
    }
    for part in &message.parts {
        match part {
            ProviderContentPart::Text(text) => {
                if !text.is_empty() {
                    cleaned.push(json!({"type": "input_text", "text": text}));
                }
            }
            ProviderContentPart::ImageUrl { .. } => {
                if let Some(image) = input_image_part(part, "user") {
                    cleaned.push(image);
                }
            }
            ProviderContentPart::InputAudio { .. }
            | ProviderContentPart::AudioUrl(_)
            | ProviderContentPart::AudioFileId(_) => {
                cleaned.push(input_audio_part(part, "user"));
            }
            ProviderContentPart::VideoReference { .. } | ProviderContentPart::Video { .. } => {}
        }
    }
    Ok(cleaned)
}

/// Token usage from a Responses payload, mapped from `usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    fn provider_usage(&self) -> ProviderUsage {
        ProviderUsage {
            prompt_tokens: Some(self.input_tokens),
            completion_tokens: Some(self.output_tokens),
            cached_tokens: self.cached_input_tokens,
            cache_creation_tokens: None,
            reasoning_tokens: self.reasoning_tokens,
            cost_usd: None,
        }
    }
}

/// One decoded Responses payload. The wire-specific `usage` view is kept for
/// callers that assert exact token fields; the generic response also carries the
/// normalized usage used by accounting.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponses {
    pub response: ProviderResponse,
    pub usage: Option<Usage>,
}

/// Encode a Responses request body.
pub fn encode_request(
    model: &str,
    messages: &[ProviderMessage],
    tools: &[Value],
    system: Option<&str>,
    stream: bool,
) -> Result<Value, ProviderError> {
    validate_request_messages(model, messages)?;
    let mut input = Vec::with_capacity(messages.len());
    for message in messages {
        encode_message(message, &mut input)?;
    }
    if input.is_empty() {
        return Err(ProviderError::invalid_request(
            "responses request produced no input items",
        ));
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(stream));
    // Codex Responses contract: the ChatGPT backend rejects requests without `store: false`.
    body.insert("store".into(), json!(false));
    if let Some(system) = system {
        validate_system(system)?;
        body.insert("instructions".into(), json!(system));
    }
    if !tools.is_empty() {
        validate_tool_definitions(tools)?;
        body.insert("tools".into(), Value::Array(encode_tools(tools)?));
    }
    Ok(Value::Object(body))
}

fn encode_message(message: &ProviderMessage, input: &mut Vec<Value>) -> Result<(), ProviderError> {
    match message.role {
        ProviderMessageRole::User => {
            let content = if message.has_parts() {
                Value::Array(content_to_responses_parts(
                    "user",
                    &message.content,
                    &message.parts,
                )?)
            } else {
                Value::String(message.content.clone())
            };
            input.push(json!({
                "type": "message",
                "role": "user",
                "content": content,
            }));
        }
        ProviderMessageRole::Assistant => {
            if message.has_parts() {
                let parts =
                    content_to_responses_parts("assistant", &message.content, &message.parts)?;
                if !parts.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": Value::Array(parts),
                    }));
                }
            } else if !message.content.is_empty() {
                input.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": message.content,
                }));
            }
            let mut total_argument_bytes = 0usize;
            let mut seen_ids = BTreeSet::new();
            for (index, call) in message.tool_calls.iter().enumerate() {
                super::validate_tool_call(call, index, &mut total_argument_bytes, &mut seen_ids)?;
                input.push(json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                }));
            }
        }
        ProviderMessageRole::Tool => {
            let call_id = message.tool_call_id.as_deref().ok_or_else(|| {
                ProviderError::invalid_request("responses tool message is missing a tool_call_id")
            })?;
            if call_id.is_empty()
                || call_id.len() > super::MAX_PROVIDER_TOOL_CALL_ID_BYTES
                || !call_id.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err(ProviderError::invalid_request(
                    "responses tool message has an invalid tool_call_id",
                ));
            }
            let output = if message.has_parts() {
                let cleaned = tool_output_parts(message)?;
                if cleaned.is_empty() {
                    Value::String(String::new())
                } else {
                    Value::Array(cleaned)
                }
            } else {
                Value::String(message.content.clone())
            };
            input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            }));
        }
    }
    Ok(())
}

fn encode_tools(tools: &[Value]) -> Result<Vec<Value>, ProviderError> {
    let mut encoded = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let function = tool
            .as_object()
            .and_then(|object| object.get("function"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!(
                    "responses tool {index} is not a chat-completions function tool"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::invalid_request(format!("responses tool {index} has no name"))
            })?;
        super::validate_tool_name(name).map_err(|error| {
            ProviderError::invalid_request(format!(
                "responses tool {index} has an invalid name: {}",
                error.message
            ))
        })?;
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let strict = function
            .get("strict")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parameters = match function.get("parameters") {
            Some(value @ Value::Object(_)) => value.clone(),
            None | Some(Value::Null) => serde_json::from_str::<Value>(DEFAULT_PARAMETERS)
                .expect("default parameters are valid JSON"),
            Some(_) => {
                return Err(ProviderError::invalid_request(format!(
                    "responses tool {index} parameters are not a JSON object"
                )))
            }
        };
        encoded.push(json!({
            "type": "function",
            "name": name,
            "description": description,
            "strict": strict,
            "parameters": parameters,
        }));
    }
    Ok(encoded)
}

/// Decode a non-streaming Responses body.
pub fn decode_response(body: &[u8]) -> Result<ParsedResponses, ProviderError> {
    let object = parse_json_object(body, "responses API")?;
    decode_value(&Value::Object(object), CompletionMode::NonStreaming)
}

fn decode_value(value: &Value, mode: CompletionMode) -> Result<ParsedResponses, ProviderError> {
    check_failure(value)?;
    let status = value.get("status").and_then(Value::as_str);
    let mut parser = OutputParser::default();
    match value.get("output") {
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                parser.parse_item(item, index)?;
            }
        }
        Some(Value::Null) | None => {
            if let Some(text) = value.get("output_text").and_then(Value::as_str) {
                parser.push_text(text)?;
            } else {
                return Err(ProviderError::malformed_response(
                    "responses API response has no output array",
                ));
            }
        }
        Some(_) => {
            return Err(ProviderError::malformed_response(
                "responses API output is not an array",
            ))
        }
    }
    let usage = parse_usage(value.get("usage"))?;
    Ok(parser.finish(mode, status, usage))
}

/// Map the Responses `usage` object. Missing fields default to zero; wrongly
/// typed fields stay absent; unknown fields are ignored. Usage never fails a
/// response.
pub fn parse_usage(value: Option<&Value>) -> Result<Option<Usage>, ProviderError> {
    let Some(object) = value.and_then(Value::as_object) else {
        return Ok(None);
    };
    let input_tokens = usage_u64(object.get("input_tokens")).unwrap_or(0);
    let output_tokens = usage_u64(object.get("output_tokens")).unwrap_or(0);
    let total_tokens =
        usage_u64(object.get("total_tokens")).unwrap_or(input_tokens.saturating_add(output_tokens));
    let cached_input_tokens = object
        .get("input_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| usage_u64(details.get("cached_tokens")));
    let reasoning_tokens = object
        .get("output_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| usage_u64(details.get("reasoning_tokens")));
    Ok(Some(Usage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_tokens,
    }))
}

fn check_failure(value: &Value) -> Result<(), ProviderError> {
    if let Some(error) = value.get("error") {
        if !error.is_null() {
            return Err(ProviderError::malformed_response(format!(
                "responses API returned an error: {}",
                error_text(error)
            )));
        }
    }
    let status = value.get("status").and_then(Value::as_str);
    if status == Some("failed") {
        return Err(ProviderError::malformed_response(
            "responses API response failed",
        ));
    }
    Ok(())
}

fn error_text(value: &Value) -> String {
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = match (code.is_empty(), message.is_empty()) {
        (false, false) => format!("{code}: {message}"),
        (false, true) => code.to_owned(),
        (true, false) => message.to_owned(),
        (true, true) => "provider did not describe the failure".to_owned(),
    };
    truncate(&text, MAX_ERROR_TEXT_BYTES)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[derive(Default)]
struct OutputParser {
    content: String,
    calls: Vec<ProviderToolCall>,
    total_argument_bytes: usize,
    seen_ids: BTreeSet<String>,
}

impl OutputParser {
    fn push_text(&mut self, text: &str) -> Result<(), ProviderError> {
        append_content(&mut self.content, text)
    }

    fn push_call(&mut self, id: &str, name: &str, arguments: String) -> Result<(), ProviderError> {
        if arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
            return Err(ProviderError::malformed_response(
                "responses function_call arguments exceed the bounded argument size",
            ));
        }
        push_tool_call(
            &mut self.calls,
            &mut self.total_argument_bytes,
            &mut self.seen_ids,
            ProviderToolCall::new(id, name, arguments),
        )
    }

    fn parse_item(&mut self, item: &Value, index: usize) -> Result<(), ProviderError> {
        let object = item.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "responses output item {index} is not an object"
            ))
        })?;
        match object.get("type").and_then(Value::as_str) {
            Some("message") => self.parse_message(object, index),
            Some("function_call") => self.parse_function_call(object, index),
            // reasoning / compaction / built-in tool items are not part of the
            // bounded text-or-function-call seam.
            _ => Ok(()),
        }
    }

    fn parse_message(
        &mut self,
        item: &Map<String, Value>,
        index: usize,
    ) -> Result<(), ProviderError> {
        let content = match item.get("content") {
            Some(Value::String(text)) => return self.push_text(text),
            Some(Value::Array(parts)) => parts,
            Some(Value::Null) | None => return Ok(()),
            Some(_) => {
                return Err(ProviderError::malformed_response(format!(
                    "responses message {index} content is not a string or array"
                )))
            }
        };
        for (part_index, part) in content.iter().enumerate() {
            let part = part.as_object().ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "responses message {index} content part {part_index} is not an object"
                ))
            })?;
            match part.get("type").and_then(Value::as_str) {
                Some("output_text") | Some("text") => {
                    let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                        ProviderError::malformed_response(format!(
                            "responses message {index} content part {part_index} has no text"
                        ))
                    })?;
                    self.push_text(text)?;
                }
                Some("refusal") => {
                    if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                        self.push_text(refusal)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_function_call(
        &mut self,
        item: &Map<String, Value>,
        index: usize,
    ) -> Result<(), ProviderError> {
        let id = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .or_else(|| {
                item.get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
            })
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "responses function_call item {index} has no call_id"
                ))
            })?;
        let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "responses function_call item {index} has no name"
            ))
        })?;
        let arguments = match item.get("arguments") {
            Some(Value::String(arguments)) => arguments.clone(),
            None | Some(Value::Null) => "{}".to_owned(),
            Some(Value::Object(_)) => {
                serde_json::to_string(&item["arguments"]).map_err(|error| {
                    ProviderError::malformed_response(format!(
                        "cannot encode responses function_call arguments: {error}"
                    ))
                })?
            }
            Some(_) => {
                return Err(ProviderError::malformed_response(format!(
                    "responses function_call item {index} arguments are not a string"
                )))
            }
        };
        self.push_call(id, name, arguments)
    }

    fn finish(
        self,
        mode: CompletionMode,
        status: Option<&str>,
        usage: Option<Usage>,
    ) -> ParsedResponses {
        let finish_reason = if !self.calls.is_empty() {
            Some("tool_calls".to_owned())
        } else {
            match status {
                Some("completed") | None => Some("stop".to_owned()),
                Some("incomplete") => Some("length".to_owned()),
                Some(other) => Some(other.to_owned()),
            }
        };
        let provider_usage = usage
            .as_ref()
            .map(Usage::provider_usage)
            .unwrap_or_default();
        ParsedResponses {
            response: ProviderResponse {
                content: self.content,
                mode,
                finish_reason,
                tool_calls: self.calls,
                usage: provider_usage,
            },
            usage,
        }
    }
}

/// Decode an SSE Responses stream.
pub fn decode_stream(body: &[u8]) -> Result<ParsedResponses, ProviderError> {
    decode_stream_inner(body, None)
}

/// Decode a Responses SSE stream, feeding every native delta to `sink`.
pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<ParsedResponses, ProviderError> {
    decode_stream_inner(body, Some(sink))
}

/// Decode a Responses SSE stream as its bytes arrive.
pub fn decode_stream_reader(
    reader: &mut dyn std::io::Read,
    sink: &mut dyn DeltaSink,
) -> Result<ParsedResponses, ProviderError> {
    let mut state = StreamState {
        sink: Some(sink),
        ..StreamState::default()
    };
    super::api_mode::for_each_sse_event_reader(reader, |event, data| state.consume(event, data))?;
    state.finish()
}

fn decode_stream_inner(
    body: &[u8],
    sink: Option<&mut dyn DeltaSink>,
) -> Result<ParsedResponses, ProviderError> {
    let mut state = StreamState {
        sink,
        ..StreamState::default()
    };
    for_each_sse_event(body, |event, data| state.consume(event, data))?;
    state.finish()
}

#[derive(Default)]
struct StreamState<'a> {
    content: String,
    calls: Vec<ProviderToolCall>,
    usage: Option<Usage>,
    status: Option<String>,
    pending: BTreeMap<String, PendingCall>,
    index_to_key: BTreeMap<String, String>,
    done_items: BTreeSet<String>,
    seen_call_ids: BTreeSet<String>,
    total_argument_bytes: usize,
    completed_payload: Option<Value>,
    started_items: BTreeSet<String>,
    sink: Option<&'a mut dyn DeltaSink>,
}

struct PendingCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl StreamState<'_> {
    fn emit(&mut self, delta: ProviderDelta) {
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.on_delta(delta);
        }
    }

    fn consume(&mut self, event: Option<&str>, data: &[u8]) -> Result<(), ProviderError> {
        if data == b"[DONE]" {
            return Ok(());
        }
        let value: Value = serde_json::from_slice(data).map_err(|error| {
            ProviderError::malformed_response(format!(
                "responses SSE event is not valid JSON: {error}"
            ))
        })?;
        let object = value.as_object().ok_or_else(|| {
            ProviderError::malformed_response("responses SSE event is not a JSON object")
        })?;
        let event_type = object
            .get("type")
            .and_then(Value::as_str)
            .or(event)
            .unwrap_or_default();
        match event_type {
            "response.output_text.delta" | "response.text.delta" => {
                let delta = object.get("delta").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "responses output_text.delta has no delta string",
                    )
                })?;
                append_content(&mut self.content, delta)?;
                if !delta.is_empty() {
                    self.emit(ProviderDelta::Text(delta.to_owned()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = object.get("delta").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "responses reasoning delta has no delta string",
                    )
                })?;
                if !delta.is_empty() {
                    self.emit(ProviderDelta::Reasoning(delta.to_owned()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = object.get("item").and_then(Value::as_object) {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let key = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| index_key(object))
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "responses function_call item has no id",
                                )
                            })?;
                        if let Some(index) = object.get("output_index").and_then(Value::as_u64) {
                            self.index_to_key.insert(index.to_string(), key.clone());
                        }
                        let pending = PendingCall {
                            id: item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("id").and_then(Value::as_str))
                                .map(str::to_owned),
                            name: item.get("name").and_then(Value::as_str).map(str::to_owned),
                            arguments: item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        };
                        let start = pending.id.clone().zip(pending.name.clone());
                        let initial_arguments = pending.arguments.clone();
                        self.pending.insert(key.clone(), pending);
                        if let Some((id, name)) = start {
                            self.started_items.insert(key);
                            self.emit(ProviderDelta::ToolCallStart { id, name });
                            if !initial_arguments.is_empty() {
                                self.emit(ProviderDelta::ToolCallArgs(initial_arguments));
                            }
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let key = self.event_item_key(object)?;
                let delta = object.get("delta").and_then(Value::as_str).ok_or_else(|| {
                    ProviderError::malformed_response(
                        "responses function_call_arguments.delta has no delta string",
                    )
                })?;
                let start;
                {
                    let pending = self
                        .pending
                        .entry(key.clone())
                        .or_insert_with(|| PendingCall {
                            id: None,
                            name: None,
                            arguments: String::new(),
                        });
                    if pending.arguments.len().saturating_add(delta.len())
                        > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES
                    {
                        return Err(ProviderError::malformed_response(
                            "responses function_call arguments exceed the bounded argument size",
                        ));
                    }
                    pending.arguments.push_str(delta);
                    start = if self.started_items.contains(&key) {
                        None
                    } else {
                        pending
                            .id
                            .clone()
                            .zip(pending.name.clone())
                            .map(|(id, name)| ProviderDelta::ToolCallStart { id, name })
                    };
                }
                if let Some(start) = start {
                    self.started_items.insert(key);
                    self.emit(start);
                }
                if !delta.is_empty() {
                    self.emit(ProviderDelta::ToolCallArgs(delta.to_owned()));
                }
            }
            "response.function_call_arguments.done" => {
                let key = self.event_item_key(object)?;
                if let Some(arguments) = object.get("arguments").and_then(Value::as_str) {
                    if let Some(pending) = self.pending.get_mut(&key) {
                        pending.arguments = arguments.to_owned();
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = object.get("item").and_then(Value::as_object) {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let key = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| self.event_item_key(object).ok())
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "responses function_call item has no id",
                                )
                            })?;
                        let mut pending = self.pending.remove(&key).unwrap_or(PendingCall {
                            id: None,
                            name: None,
                            arguments: String::new(),
                        });
                        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                            pending.id = Some(call_id.to_owned());
                        }
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            pending.name = Some(name.to_owned());
                        }
                        if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                            pending.arguments = arguments.to_owned();
                        }
                        self.push_call(&key, pending)?;
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(response) = object.get("response") {
                    check_failure(response)?;
                    self.status = response
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| {
                            (event_type == "response.incomplete").then(|| "incomplete".to_owned())
                        });
                    if self.usage.is_none() {
                        self.usage = parse_usage(response.get("usage"))?;
                    }
                    if self.content.is_empty() && self.calls.is_empty() {
                        self.completed_payload = Some(response.clone());
                    }
                }
            }
            "response.failed" => {
                let error = object
                    .get("response")
                    .and_then(|response| response.get("error"));
                return Err(ProviderError::malformed_response(format!(
                    "responses API stream failed: {}",
                    error
                        .map(error_text)
                        .unwrap_or_else(|| "no error detail".to_owned())
                )));
            }
            "error" => {
                let error = object.get("error").unwrap_or(&Value::Null);
                return Err(ProviderError::malformed_response(format!(
                    "responses API stream error: {}",
                    error_text(error)
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn event_item_key(&self, object: &Map<String, Value>) -> Result<String, ProviderError> {
        if let Some(item_id) = object.get("item_id").and_then(Value::as_str) {
            return Ok(item_id.to_owned());
        }
        if let Some(index) = object.get("output_index").and_then(Value::as_u64) {
            if let Some(key) = self.index_to_key.get(&index.to_string()) {
                return Ok(key.clone());
            }
        }
        Err(ProviderError::malformed_response(
            "responses function_call delta does not identify its item",
        ))
    }

    fn push_call(&mut self, key: &str, pending: PendingCall) -> Result<(), ProviderError> {
        if self.done_items.contains(key) {
            return Ok(());
        }
        let id = pending.id.ok_or_else(|| {
            ProviderError::malformed_response("responses function_call is missing its call_id")
        })?;
        let name = pending.name.ok_or_else(|| {
            ProviderError::malformed_response("responses function_call is missing its name")
        })?;
        let arguments = if pending.arguments.trim().is_empty() {
            "{}".to_owned()
        } else {
            pending.arguments
        };
        push_tool_call(
            &mut self.calls,
            &mut self.total_argument_bytes,
            &mut self.seen_call_ids,
            ProviderToolCall::new(id, name, arguments),
        )?;
        self.done_items.insert(key.to_owned());
        Ok(())
    }

    fn finish(mut self) -> Result<ParsedResponses, ProviderError> {
        if let Some(payload) = self.completed_payload.take() {
            if self.content.is_empty() && self.calls.is_empty() {
                let mut parsed = decode_value(&payload, CompletionMode::Streaming)?;
                if parsed.usage.is_none() {
                    parsed.usage = self.usage;
                }
                let ids = parsed
                    .response
                    .tool_calls
                    .iter()
                    .map(|call| call.id.clone())
                    .collect::<Vec<_>>();
                for id in ids {
                    self.emit(ProviderDelta::ToolCallEnd { id });
                }
                return Ok(parsed);
            }
        }
        let keys = self.pending.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            if let Some(pending) = self.pending.remove(&key) {
                self.push_call(&key, pending)?;
            }
        }
        let ids = self
            .calls
            .iter()
            .map(|call| call.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.emit(ProviderDelta::ToolCallEnd { id });
        }
        let finish_reason = if !self.calls.is_empty() {
            Some("tool_calls".to_owned())
        } else {
            Some(match self.status.as_deref() {
                Some("completed") | None => "stop".to_owned(),
                Some("incomplete") => "length".to_owned(),
                Some(other) => other.to_owned(),
            })
        };
        let provider_usage = self
            .usage
            .as_ref()
            .map(Usage::provider_usage)
            .unwrap_or_default();
        Ok(ParsedResponses {
            response: ProviderResponse {
                content: self.content,
                mode: CompletionMode::Streaming,
                finish_reason,
                tool_calls: self.calls,
                usage: provider_usage,
            },
            usage: self.usage,
        })
    }
}

fn index_key(object: &Map<String, Value>) -> Option<String> {
    object
        .get("output_index")
        .and_then(Value::as_u64)
        .map(|index| format!("index:{index}"))
}
