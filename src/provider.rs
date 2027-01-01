use crate::config;
use crate::error::AppError;
use crate::tls::HttpStream;
use serde_json::{json, Map};
use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub mod anthropic;
pub mod api_mode;
pub mod auth;
pub mod bedrock;
pub mod catalog;
pub mod gemini;
pub mod minimax;
pub mod ollama;
pub mod openai_responses;
pub mod plugin;
pub mod resilience;
pub mod runtime;
pub mod siwc;
pub mod vertex;

pub use api_mode::azure_foundry;
pub use api_mode::azure_foundry as azure;
pub use api_mode::{
    AZURE_FOUNDRY_API_KEY_REFUSAL, AZURE_FOUNDRY_API_VERSION, AZURE_FOUNDRY_BASE_URL_REFUSAL,
};

pub use resilience::{
    model_aliases, resolve_alias, AuthorizedChain, ChainAuth, ChainResponse, ChainSkipReason,
    ModelAlias, RetryPolicy, SkippedRoute,
};

/// Merge header layers case-insensitively: later layers replace earlier keys, and any
/// `Authorization` spelling is emitted as `Authorization` (oracle: `agent/header_merge.py`).
pub fn merge_headers_ci(layers: &[&[(String, String)]]) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for layer in layers {
        for (key, value) in *layer {
            let lower = key.to_ascii_lowercase();
            let canonical = if lower == "authorization" {
                "Authorization".to_string()
            } else {
                key.clone()
            };
            merged.retain(|(existing, _)| existing.to_ascii_lowercase() != lower);
            merged.push((canonical, value.clone()));
        }
    }
    merged
}

/// Wire body cap. Sized to carry one 50 MiB inline audio clip (base64 + envelope) per
/// the v1.0.4 Codex Responses multimodal limit.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
const MAX_SSE_EVENTS: usize = 16_384;
const MAX_ASSISTANT_CONTENT_BYTES: usize = 1024 * 1024;

/// Hard cap on tool calls accepted in one provider response.
pub const MAX_PROVIDER_TOOL_CALLS: usize = 8;
/// Hard cap on one tool-call argument string accepted from a provider.
pub const MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES: usize = 16 * 1024;
/// Hard cap on all tool-call argument strings in one response.
pub const MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES: usize = 64 * 1024;
/// Hard cap on a tool name accepted from a provider.
pub const MAX_PROVIDER_TOOL_NAME_BYTES: usize = 64;
/// Hard cap on a provider tool-call id accepted in one response.
pub const MAX_PROVIDER_TOOL_CALL_ID_BYTES: usize = 128;
/// Hard cap on the number of conversation messages sent in one tool-calling request.
pub const MAX_TOOL_CONVERSATION_MESSAGES: usize = 64;
const MAX_TOOL_CONVERSATION_CONTENT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRoute {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompletionRequest<'a> {
    pub user_message: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResponse {
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionMode {
    NonStreaming,
    Streaming,
}

/// One tool call returned by a provider. `arguments` is the raw JSON string from
/// the wire, deliberately unparsed so the dispatch boundary rejects malformed
/// input instead of a provider adapter repairing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ProviderToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    /// OpenAI-compatible wire object used in assistant messages and persistence.
    pub fn wire_value(&self) -> serde_json::Value {
        json!({
            "id": self.id,
            "type": "function",
            "function": {
                "name": self.name,
                "arguments": self.arguments,
            }
        })
    }
}

/// Role of one message in the explicit tool-calling request seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderMessageRole {
    User,
    Assistant,
    Tool,
}

impl ProviderMessageRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// One typed content part of a multimodal [`ProviderMessage`].
///
/// Mirrors the v1.0.4 Codex Responses multimodal seam (`agent/codex_responses_adapter.py`):
/// audio clips are inline base64 or provider file ids, images are URLs, and raw video input
/// fails closed while a client-side video reference is forwarded on user messages only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderContentPart {
    Text(String),
    ImageUrl {
        url: String,
        detail: Option<String>,
    },
    /// Chat-Completions `input_audio` source: inline base64 data plus optional format
    /// (`wav`/`mp3`/`m4a`/`mp4`/`webm`/`ogg`, or an accepted alias).
    InputAudio {
        data: String,
        format: Option<String>,
    },
    /// Responses `audio_url` source, normally a `data:audio/...;base64,...` URL.
    AudioUrl(String),
    AudioFileId(String),
    VideoReference {
        video_id: String,
    },
    /// Any raw video part (`video`/`video_url`/`input_video`); the Codex Responses adapter
    /// refuses these instead of silently degrading the request to text.
    Video {
        media_type: String,
    },
}

/// One bounded conversation message sent back to a tool-calling provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMessage {
    pub role: ProviderMessageRole,
    pub content: String,
    /// Multimodal content parts; empty for ordinary text-only messages (which use `content`).
    pub parts: Vec<ProviderContentPart>,
    pub tool_calls: Vec<ProviderToolCall>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

impl ProviderMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ProviderMessageRole::User,
            content: content.into(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    pub fn assistant_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<ProviderToolCall>,
    ) -> Self {
        Self {
            role: ProviderMessageRole::Assistant,
            content: content.into(),
            parts: Vec::new(),
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn tool(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ProviderMessageRole::Tool,
            content: content.into(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
        }
    }

    /// Attach multimodal parts (text, images, audio, video references).
    pub fn with_parts(mut self, parts: Vec<ProviderContentPart>) -> Self {
        self.parts = parts;
        self
    }

    pub fn has_parts(&self) -> bool {
        !self.parts.is_empty()
    }

    fn to_wire(&self) -> Result<serde_json::Value, ProviderError> {
        if self.content.len() > MAX_TOOL_CONVERSATION_CONTENT_BYTES {
            return Err(ProviderError::invalid_request(
                "tool-calling message content exceeds the bounded message size",
            ));
        }
        if !self.parts.is_empty() {
            return Err(ProviderError::invalid_request(
                "multimodal message parts are only supported by the Responses provider route",
            ));
        }
        match self.role {
            ProviderMessageRole::User => {
                if !self.tool_calls.is_empty() || self.tool_call_id.is_some() || self.name.is_some()
                {
                    return Err(ProviderError::invalid_request(
                        "user tool-calling message carries tool-call fields",
                    ));
                }
                Ok(json!({"role": "user", "content": self.content}))
            }
            ProviderMessageRole::Assistant => {
                if self.tool_call_id.is_some() || self.name.is_some() {
                    return Err(ProviderError::invalid_request(
                        "assistant tool-calling message carries tool-result fields",
                    ));
                }
                if self.tool_calls.len() > MAX_PROVIDER_TOOL_CALLS {
                    return Err(ProviderError::invalid_request(
                        "assistant tool-calling message exceeds the tool-call cap",
                    ));
                }
                let mut wire = Map::new();
                wire.insert("role".into(), json!("assistant"));
                wire.insert("content".into(), json!(self.content));
                if !self.tool_calls.is_empty() {
                    let mut total = 0usize;
                    let mut seen = BTreeSet::new();
                    let mut calls = Vec::with_capacity(self.tool_calls.len());
                    for (index, call) in self.tool_calls.iter().enumerate() {
                        validate_tool_call(call, index, &mut total, &mut seen)?;
                        calls.push(call.wire_value());
                    }
                    wire.insert("tool_calls".into(), serde_json::Value::Array(calls));
                }
                Ok(serde_json::Value::Object(wire))
            }
            ProviderMessageRole::Tool => {
                if !self.tool_calls.is_empty() || self.name.is_none() {
                    return Err(ProviderError::invalid_request(
                        "tool result message is missing its bounded identity",
                    ));
                }
                let call_id = self.tool_call_id.as_deref().unwrap_or_default();
                if call_id.is_empty()
                    || call_id.len() > MAX_PROVIDER_TOOL_CALL_ID_BYTES
                    || !call_id.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err(ProviderError::invalid_request(
                        "tool result message has an invalid tool_call_id",
                    ));
                }
                let name = self.name.as_deref().unwrap_or_default();
                validate_tool_name(name)?;
                Ok(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "name": name,
                    "content": self.content,
                }))
            }
        }
    }
}

/// Explicit, bounded tool-calling request. No live provider adapter is inferred
/// from presence of text-only support; a provider must opt in by overriding
/// [`Provider::execute_tool_calling`].
#[derive(Debug, Clone, Copy)]
pub struct ProviderToolCallingRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [serde_json::Value],
    /// Optional system prompt placed in the mode's native slot. `None` keeps the
    /// request byte-identical to a request built before this slot existed.
    pub system: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRequest<'a> {
    pub model: &'a str,
    pub user_message: &'a str,
    pub mode: CompletionMode,
}

impl<'a> ProviderRequest<'a> {
    pub fn non_streaming(model: &'a str, user_message: &'a str) -> Self {
        Self {
            model,
            user_message,
            mode: CompletionMode::NonStreaming,
        }
    }

    pub fn streaming(model: &'a str, user_message: &'a str) -> Self {
        Self {
            model,
            user_message,
            mode: CompletionMode::Streaming,
        }
    }
}
/// Explicit conversation request used when a durable session is resumed.
///
/// Providers that cannot replay prior turns must refuse this request instead
/// of silently sending only the newest user message.
#[derive(Debug, Clone, Copy)]
pub struct ProviderConversationRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub mode: CompletionMode,
    /// Optional system prompt placed in the mode's native slot.
    pub system: Option<&'a str>,
}

/// Token and cost usage reported by one provider response.
///
/// Counters are deliberately optional: a provider that omits a bucket, or reports one with an
/// unexpected type, leaves that field `None` instead of failing the turn. `prompt_tokens` is
/// normalized to the total prompt side (uncached + cache read + cache write), matching the
/// oracle's `CanonicalUsage.prompt_tokens`; `completion_tokens` is the total output side and may
/// include `reasoning_tokens` when the wire reports reasoning as part of completion.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    /// Provider-reported cost, when the provider's own response carries one. Catalog pricing is
    /// applied by the accounting path and does not invent a value here.
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// Prompt-side tokens not served from or written to a cache.
    pub fn uncached_prompt_tokens(&self) -> u64 {
        let prompt = self.prompt_tokens.unwrap_or(0);
        let cached = self.cached_tokens.unwrap_or(0).min(prompt);
        let created = self
            .cache_creation_tokens
            .unwrap_or(0)
            .min(prompt.saturating_sub(cached));
        prompt.saturating_sub(cached).saturating_sub(created)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderResponse {
    pub content: String,
    pub mode: CompletionMode,
    pub finish_reason: Option<String>,
    /// Empty for text-only responses. Non-empty responses are only executed by
    /// the explicit tool-calling agent path; the text chat path refuses them.
    pub tool_calls: Vec<ProviderToolCall>,
    /// Usage decoded from the provider's response block. Missing or malformed
    /// usage is represented by empty fields, never by a turn failure.
    pub usage: Usage,
}

/// One incremental piece of a provider response, delivered while its native
/// stream is decoded. The finished [`ProviderResponse`] is still returned in
/// full: the delta channel is additive and never replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderDelta {
    /// A non-empty assistant text fragment.
    Text(String),
    /// A non-empty reasoning/thinking fragment.
    Reasoning(String),
    /// A tool call announced by the stream, before its arguments finish.
    ToolCallStart { id: String, name: String },
    /// One raw argument fragment for the most recently started tool call.
    ToolCallArgs(String),
    /// The stream finished the tool call identified by `id`.
    ToolCallEnd { id: String },
}

/// Receives [`ProviderDelta`] values from a provider's native stream.
///
/// Implementations must not block; the provider calls this from its decoder.
pub trait DeltaSink {
    fn on_delta(&mut self, delta: ProviderDelta);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    InvalidRequest,
    UnsupportedCapability,
    Connection,
    Timeout,
    HttpStatus,
    MalformedResponse,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub status: Option<u16>,
    /// Server-declared cooldown captured from a `Retry-After` response header.
    pub retry_after: Option<Duration>,
    pub message: String,
}

impl ProviderError {
    fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            retry_after: None,
            message: message.into(),
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::InvalidRequest, message)
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::UnsupportedCapability, message)
    }

    fn connection(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Connection, message)
    }

    fn malformed_response(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::MalformedResponse, message)
    }

    fn http_status_with_retry_after(status: u16, retry_after: Option<Duration>) -> Self {
        let mut error = Self::new(
            ProviderErrorKind::HttpStatus,
            format!("provider returned HTTP status {status}"),
        );
        error.status = Some(status);
        error.retry_after = retry_after;
        error
    }

    fn http_status_with_headers(status: u16, headers: &str) -> Self {
        Self::http_status_with_retry_after(status, parse_retry_after(headers))
    }

    /// Whether retrying the same route can plausibly succeed: transport failures,
    /// `408`/`429` and `5xx`. Authentication, validation and malformed-request
    /// statuses are never retried.
    pub fn is_retryable(&self) -> bool {
        match self.kind {
            ProviderErrorKind::Connection | ProviderErrorKind::Timeout => true,
            ProviderErrorKind::HttpStatus => {
                matches!(self.status, Some(408) | Some(429) | Some(500..=599))
            }
            _ => false,
        }
    }

    /// Whether the next authorized route may serve the request. Retryable
    /// failures qualify, as do auth (`401`/`403`/`407`), missing-model (`404`),
    /// conflict (`409`) and provider-specific malformed responses. Validation
    /// errors do not: another provider would reject the same request.
    pub fn is_failover(&self) -> bool {
        if self.is_retryable() {
            return true;
        }
        match self.kind {
            ProviderErrorKind::HttpStatus => matches!(
                self.status,
                Some(401) | Some(403) | Some(404) | Some(407) | Some(409)
            ),
            ProviderErrorKind::MalformedResponse => true,
            _ => false,
        }
    }

    fn from_io(context: &str, error: std::io::Error) -> Self {
        let kind = match error.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                ProviderErrorKind::Timeout
            }
            _ => ProviderErrorKind::Connection,
        };
        Self::new(kind, format!("local provider {context} failed: {error}"))
    }
}

impl Display for ProviderError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        // HTTP providers are called locally even when they target a remote endpoint; the old
        // "local provider" prefix mislabelled remote custom providers as local models. The route
        // layer prefixes the real provider id, URL and remote/local scope.
        if let Some(rest) = self.message.strip_prefix("local provider ") {
            f.write_str("provider ")?;
            f.write_str(rest)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for ProviderError {}

/// Parse a `Retry-After` value: either delay-seconds or an RFC 7231 HTTP-date.
fn parse_retry_after_value(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    parse_http_date_seconds_until(raw).map(Duration::from_secs)
}

/// Extract `Retry-After` from an HTTP header block. Header names are
/// case-insensitive; the first value wins.
pub(crate) fn parse_retry_after(headers: &str) -> Option<Duration> {
    headers.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("retry-after")
            .then(|| parse_retry_after_value(value))
            .flatten()
    })
}

/// Seconds until an IMF-fixdate instant (`Sun, 06 Nov 1994 08:49:37 GMT`).
/// Non-GMT zones and malformed values yield `None`; a past instant yields 0.
fn parse_http_date_seconds_until(raw: &str) -> Option<u64> {
    let mut parts = raw.split_whitespace();
    let _weekday = parts.next()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let month = match parts.next()?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let zone = parts.next()?;
    if parts.next().is_some()
        || !zone.eq_ignore_ascii_case("GMT") && !zone.eq_ignore_ascii_case("UTC")
    {
        return None;
    }
    let mut clock = time.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if clock.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let stamp = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(stamp.saturating_sub(now).max(0) as u64)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`); no calendar crate needed for one header field.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

impl From<ProviderError> for AppError {
    fn from(error: ProviderError) -> Self {
        if error.kind == ProviderErrorKind::Timeout {
            return Self::Deadline(error.to_string());
        }
        Self::Provider(error.to_string())
    }
}

impl From<AppError> for ProviderError {
    fn from(error: AppError) -> Self {
        let kind = match &error {
            AppError::InvalidInput(_) => ProviderErrorKind::InvalidRequest,
            AppError::Io(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                ProviderErrorKind::Timeout
            }
            AppError::Io(_) => ProviderErrorKind::Connection,
            _ => ProviderErrorKind::Internal,
        };
        Self::new(kind, error.to_string())
    }
}

pub trait Provider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError>;

    fn execute(&self, request: &ProviderRequest<'_>) -> Result<ProviderResponse, ProviderError> {
        if request.mode == CompletionMode::Streaming {
            return Err(ProviderError::unsupported(
                "streaming completion is unsupported by this provider",
            ));
        }
        if request.model.trim().is_empty() {
            return Err(ProviderError::invalid_request(
                "provider request model must not be empty",
            ));
        }
        let response = self
            .complete(&CompletionRequest {
                user_message: request.user_message,
            })
            .map_err(ProviderError::from)?;
        Ok(ProviderResponse {
            content: response.content,
            mode: request.mode,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
    /// Execute a durable conversation without dropping replayed context.
    ///
    /// The default implementation only accepts a new one-message turn. A
    /// provider must opt in to replaying a longer transcript explicitly.
    fn execute_conversation(
        &self,
        request: &ProviderConversationRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        if request.messages.is_empty() {
            return Err(ProviderError::invalid_request(
                "conversation request must contain at least one message",
            ));
        }
        if request.messages.len() > MAX_TOOL_CONVERSATION_MESSAGES {
            return Err(ProviderError::invalid_request(
                "conversation request exceeds the bounded conversation length",
            ));
        }
        if request.messages.len() != 1 {
            return Err(ProviderError::unsupported(
                "provider does not support replaying conversation history",
            ));
        }
        let message = &request.messages[0];
        if message.role != ProviderMessageRole::User
            || !message.tool_calls.is_empty()
            || message.tool_call_id.is_some()
            || message.name.is_some()
        {
            return Err(ProviderError::invalid_request(
                "single-message conversation requests must contain one user message",
            ));
        }
        self.execute(&ProviderRequest {
            model: request.model,
            user_message: &message.content,
            mode: request.mode,
        })
    }

    /// Sink-aware conversation execution. The default implementation is the
    /// buffered seam and emits no deltas; a streaming transport overrides it.
    /// Callers that receive no text deltas still emit the assembled answer once,
    /// so buffered providers keep their existing single-chunk behavior.
    fn execute_conversation_with_sink(
        &self,
        request: &ProviderConversationRequest<'_>,
        _sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        self.execute_conversation(request)
    }

    /// Explicit opt-in seam for provider tool-call responses. The default is a
    /// capability refusal, not a silent text fallback: a provider that cannot
    /// return tool calls must not look like one the agent loop can drive.
    fn execute_tool_calling(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        Err(ProviderError::unsupported(
            "tool-calling completions are unsupported by this provider",
        ))
    }

    /// Sink-aware tool-calling execution. A streaming transport requests its
    /// native stream and feeds every decoded event to `sink`; the default keeps
    /// the buffered request and emits no deltas.
    fn execute_tool_calling_with_sink(
        &self,
        request: &ProviderToolCallingRequest<'_>,
        _sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        self.execute_tool_calling(request)
    }
}

pub type ProviderBuilder = fn(&ProviderRoute) -> Result<Box<dyn Provider>, AppError>;
pub type RouteValidator = fn(&ProviderRoute) -> Result<(), AppError>;

#[derive(Clone, Copy)]
struct ProviderRegistration {
    validate: RouteValidator,
    build: ProviderBuilder,
    default_model: &'static str,
}

#[derive(Clone, Default)]
pub struct ProviderRegistry {
    registrations: BTreeMap<String, ProviderRegistration>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        provider: impl Into<String>,
        build: ProviderBuilder,
    ) -> Result<(), AppError> {
        self.register_with_validator_and_default(provider, "mock", validate_any_route, build)
    }

    pub fn register_with_validator(
        &mut self,
        provider: impl Into<String>,
        validate: RouteValidator,
        build: ProviderBuilder,
    ) -> Result<(), AppError> {
        self.register_with_validator_and_default(provider, "local", validate, build)
    }

    pub fn register_with_validator_and_default(
        &mut self,
        provider: impl Into<String>,
        default_model: &'static str,
        validate: RouteValidator,
        build: ProviderBuilder,
    ) -> Result<(), AppError> {
        let provider = normalize_provider_name(&provider.into());
        if provider.is_empty() {
            return Err(AppError::Provider(
                "provider registry entries must have a non-empty name".into(),
            ));
        }
        self.registrations.insert(
            provider,
            ProviderRegistration {
                validate,
                build,
                default_model,
            },
        );
        Ok(())
    }

    pub fn default_model(&self, provider: &str) -> Result<&'static str, AppError> {
        let provider = normalize_provider_name(provider);
        let registration = self.registration(&provider)?;
        Ok(catalog::default_model(&provider).unwrap_or(registration.default_model))
    }

    /// Return the normalized provider names in deterministic order.
    ///
    /// The registry is intentionally explicit: callers can expose this list to
    /// configuration and diagnostics without probing credentials or attempting
    /// network discovery.
    pub fn names(&self) -> Vec<String> {
        self.registrations.keys().cloned().collect()
    }

    pub fn validate_route(&self, route: &ProviderRoute) -> Result<(), AppError> {
        let registration = self.registration(&route.provider)?;
        (registration.validate)(route)
    }

    pub fn resolve(&self, route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
        let registration = self.registration(&route.provider)?;
        (registration.validate)(route)?;
        (registration.build)(route)
    }

    fn registration(&self, provider: &str) -> Result<ProviderRegistration, AppError> {
        self.registrations
            .get(&normalize_provider_name(provider))
            .copied()
            .ok_or_else(|| {
                AppError::Provider(format!(
                    "unsupported provider {:?}",
                    normalize_provider_name(provider)
                ))
            })
    }
}

fn normalize_provider_name(provider: &str) -> String {
    match provider.trim().to_ascii_lowercase().as_str() {
        "azure" | "azure-ai" | "azure_ai" | "azure-ai-foundry" | "azure_ai_foundry"
        | "azure_foundry" | "azure_foundry_chat" => "azure-foundry".into(),
        normalized => normalized.to_owned(),
    }
}

fn validate_any_route(_route: &ProviderRoute) -> Result<(), AppError> {
    Ok(())
}

fn validate_custom_route(route: &ProviderRoute) -> Result<(), AppError> {
    Endpoint::parse(route.base_url.as_deref().unwrap_or_default())
        .map(|_| ())
        .map_err(AppError::from)
}

fn build_mock_provider(_route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    Ok(Box::new(MockProvider))
}

fn build_custom_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    Ok(Box::new(LocalOpenAiProvider::new(
        route
            .base_url
            .clone()
            .ok_or_else(|| AppError::Provider("custom provider requires a base URL".into()))?,
        route.model.clone(),
    )))
}

pub fn default_provider_registry() -> ProviderRegistry {
    let mut registry = ProviderRegistry::new();
    registry
        .register("mock", build_mock_provider)
        .expect("built-in mock provider name is valid");
    registry
        .register_with_validator("custom", validate_custom_route, build_custom_provider)
        .expect("built-in custom provider name is valid");
    registry
        .register_with_validator_and_default(
            "anthropic",
            catalog::default_model("anthropic").unwrap_or("claude-sonnet-4-6"),
            api_mode::validate_anthropic_route,
            api_mode::build_anthropic_provider,
        )
        .expect("built-in anthropic provider name is valid");
    registry
        .register_with_validator_and_default(
            "gemini",
            catalog::default_model("gemini").unwrap_or("gemini-3.8-flash"),
            api_mode::validate_gemini_route,
            api_mode::build_gemini_provider,
        )
        .expect("built-in gemini provider name is valid");
    registry
        .register_with_validator_and_default(
            "ollama",
            catalog::default_model("ollama").unwrap_or("qwen3.5:4b"),
            api_mode::validate_ollama_route,
            api_mode::build_ollama_provider,
        )
        .expect("built-in ollama provider name is valid");
    registry
        .register_with_validator_and_default(
            "openai-responses",
            catalog::default_model("openai-responses").unwrap_or("gpt-6.2-sol"),
            api_mode::validate_openai_responses_route,
            api_mode::build_openai_responses_provider,
        )
        .expect("built-in openai-responses provider name is valid");
    registry
}

/// Register the Azure Foundry provider (and its aliases) on a caller-owned
/// registry.
///
/// `default_provider_registry()` keeps its six deterministic provider names;
/// Azure Foundry joins Bedrock and Vertex as an opt-in route builder. Callers
/// resolving persisted `azure-foundry` routes register it explicitly before
/// [`resolve_route_with_base_url`] or [`ProviderRegistry::resolve`].
pub fn register_azure_foundry_provider(registry: &mut ProviderRegistry) -> Result<(), AppError> {
    registry.register_with_validator_and_default(
        "azure-foundry",
        catalog::default_model("azure-foundry").unwrap_or("gpt-4o"),
        api_mode::validate_azure_foundry_route,
        api_mode::build_azure_foundry_provider,
    )
}

pub struct MockProvider;

impl Provider for MockProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        let content = std::env::var("HERMES_MOCK_RESPONSE")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("mock: {}", request.user_message));
        Ok(CompletionResponse { content })
    }

    /// The deterministic mock never emits tool calls. It answers the last user
    /// message so `chat --tools --provider mock` remains the same text-only
    /// fixture as the existing mock chat contract.
    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        if request.model.trim().is_empty() {
            return Err(ProviderError::invalid_request(
                "provider request model must not be empty",
            ));
        }
        let user_message = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == ProviderMessageRole::User)
            .map(|message| message.content.as_str())
            .unwrap_or_default();
        let response = self.complete(&CompletionRequest { user_message })?;
        Ok(ProviderResponse {
            content: response.content,
            mode: CompletionMode::NonStreaming,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
    fn execute_conversation(
        &self,
        request: &ProviderConversationRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        if request.model.trim().is_empty() {
            return Err(ProviderError::invalid_request(
                "provider request model must not be empty",
            ));
        }
        if request.messages.is_empty() {
            return Err(ProviderError::invalid_request(
                "conversation request must contain at least one message",
            ));
        }
        if request.messages.len() > MAX_TOOL_CONVERSATION_MESSAGES {
            return Err(ProviderError::invalid_request(
                "conversation request exceeds the bounded conversation length",
            ));
        }
        if request.mode == CompletionMode::Streaming {
            return Err(ProviderError::unsupported(
                "streaming completion is unsupported by the mock provider",
            ));
        }
        let user_message = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == ProviderMessageRole::User)
            .map(|message| message.content.as_str())
            .unwrap_or_default();
        let response = self.complete(&CompletionRequest { user_message })?;
        Ok(ProviderResponse {
            content: response.content,
            mode: request.mode,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
}

pub struct LocalOpenAiProvider {
    base_url: String,
    model: String,
    timeout: Duration,
    api_key: Option<String>,
}

impl LocalOpenAiProvider {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            timeout: Duration::from_secs(5),
            api_key: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key;
        self
    }
}

impl Provider for LocalOpenAiProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        let request = ProviderRequest::non_streaming(&self.model, request.user_message);
        let response = self.execute(&request).map_err(AppError::from)?;
        if !response.tool_calls.is_empty() {
            return Err(AppError::Provider(
                "local provider returned tool calls on the text-only completion path".into(),
            ));
        }
        Ok(CompletionResponse {
            content: response.content,
        })
    }

    fn execute(&self, request: &ProviderRequest<'_>) -> Result<ProviderResponse, ProviderError> {
        let message = ProviderMessage::user(request.user_message);
        self.execute_conversation(&ProviderConversationRequest {
            model: request.model,
            messages: std::slice::from_ref(&message),
            mode: request.mode,
            system: None,
        })
    }

    fn execute_conversation(
        &self,
        request: &ProviderConversationRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_local_request(request.model, request.messages, "conversation")?;
        let messages = encode_openai_messages(request.messages, request.system)?;
        let body = serde_json::to_vec(&json!({
            "model": request.model,
            "messages": messages,
            "stream": request.mode == CompletionMode::Streaming
        }))
        .map_err(encode_error)?;
        self.send_json(body, request.mode, None)
    }

    fn execute_conversation_with_sink(
        &self,
        request: &ProviderConversationRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_local_request(request.model, request.messages, "conversation")?;
        let messages = encode_openai_messages(request.messages, request.system)?;
        let body = serde_json::to_vec(&json!({
            "model": request.model,
            "messages": messages,
            "stream": true
        }))
        .map_err(encode_error)?;
        self.send_json(body, CompletionMode::Streaming, Some(sink))
    }

    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_local_request(request.model, request.messages, "tool-calling")?;
        validate_local_tools(request.tools)?;
        let messages = encode_openai_messages(request.messages, request.system)?;
        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": false
        });
        if !request.tools.is_empty() {
            body["tools"] = json!(request.tools);
        }
        let body = serde_json::to_vec(&body).map_err(encode_error)?;
        self.send_json(body, CompletionMode::NonStreaming, None)
    }

    fn execute_tool_calling_with_sink(
        &self,
        request: &ProviderToolCallingRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_local_request(request.model, request.messages, "tool-calling")?;
        validate_local_tools(request.tools)?;
        let messages = encode_openai_messages(request.messages, request.system)?;
        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": true
        });
        if !request.tools.is_empty() {
            body["tools"] = json!(request.tools);
        }
        let body = serde_json::to_vec(&body).map_err(encode_error)?;
        self.send_json(body, CompletionMode::Streaming, Some(sink))
    }
}

fn validate_local_request(
    model: &str,
    messages: &[ProviderMessage],
    context: &str,
) -> Result<(), ProviderError> {
    if model.trim().is_empty() {
        return Err(ProviderError::invalid_request(
            "provider request model must not be empty",
        ));
    }
    if messages.is_empty() {
        return Err(ProviderError::invalid_request(format!(
            "{context} request must contain at least one message"
        )));
    }
    if messages.len() > MAX_TOOL_CONVERSATION_MESSAGES {
        return Err(ProviderError::invalid_request(format!(
            "{context} request exceeds the bounded conversation length"
        )));
    }
    Ok(())
}

fn validate_local_tools(tools: &[serde_json::Value]) -> Result<(), ProviderError> {
    if tools.len() > 128 {
        return Err(ProviderError::invalid_request(
            "tool-calling request exceeds the bounded tool definition count",
        ));
    }
    Ok(())
}

/// Encode chat-completions messages with the optional system prompt in the
/// leading `system` slot. `None` produces exactly the previous message list.
fn encode_openai_messages(
    messages: &[ProviderMessage],
    system: Option<&str>,
) -> Result<Vec<serde_json::Value>, ProviderError> {
    let mut encoded = Vec::with_capacity(messages.len() + usize::from(system.is_some()));
    if let Some(system) = system {
        api_mode::validate_system(system)?;
        encoded.push(json!({"role": "system", "content": system}));
    }
    for message in messages {
        encoded.push(message.to_wire()?);
    }
    Ok(encoded)
}

impl LocalOpenAiProvider {
    fn send_json(
        &self,
        body: Vec<u8>,
        mode: CompletionMode,
        sink: Option<&mut dyn DeltaSink>,
    ) -> Result<ProviderResponse, ProviderError> {
        if body.len() > MAX_REQUEST_BODY_BYTES {
            return Err(ProviderError::invalid_request(
                "local provider request exceeds the bounded request size",
            ));
        }
        let endpoint = Endpoint::parse(&self.base_url)?;
        let socket_address = endpoint.socket_address();
        let addresses = socket_address
            .to_socket_addrs()
            .map_err(|error| {
                ProviderError::connection(format!("provider address failed: {error}"))
            })?
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Err(ProviderError::connection("provider resolved no address"));
        }
        // Plain HTTP stays loopback-only so API keys never cross the wire in
        // clear text; HTTPS may use any address because the certificate
        // verifies the peer.
        if !endpoint.secure && addresses.iter().any(|address| !address.ip().is_loopback()) {
            return Err(ProviderError::invalid_request(
                "plain http provider URL resolved outside loopback",
            ));
        }
        let mut stream = None;
        let mut last_error = None;
        for address in &addresses {
            match TcpStream::connect_timeout(address, self.timeout) {
                Ok(value) => {
                    stream = Some(value);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = stream.ok_or_else(|| {
            ProviderError::from_io(
                "connection",
                last_error.unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no address resolved")
                }),
            )
        })?;
        let pinned_tls = if endpoint.secure {
            std::env::var_os("HERMEX_PROVIDER_CA_BUNDLE")
                .map(std::path::PathBuf::from)
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|pem| crate::tls::TlsClient::from_pem_roots(&pem).ok())
        } else {
            None
        };
        let mut stream = HttpStream::establish(
            endpoint.secure,
            tcp,
            &endpoint.host,
            self.timeout,
            pinned_tls.as_ref(),
        )
        .map_err(provider_tls_error)?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|error| ProviderError::from_io("read timeout setup", error))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|error| ProviderError::from_io("write timeout setup", error))?;
        let authorization = self
            .api_key
            .as_deref()
            .map(|key| format!("Authorization: Bearer {key}\r\n"))
            .unwrap_or_default();
        let request_head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.request_path(),
            endpoint.host_header(),
            authorization,
            body.len()
        );
        stream
            .write_all(request_head.as_bytes())
            .map_err(|error| ProviderError::from_io("request write", error))?;
        stream
            .write_all(&body)
            .map_err(|error| ProviderError::from_io("request body write", error))?;
        // The request is fully framed by Content-Length/Connection: close. Do not half-close
        // TLS with close_notify before reading the response: Deploy's HTTPS front proxy rejects
        // that as `400 Bad request` ("Your browser sent an invalid request."). Plain HTTP local
        // fixtures still close the write side so their EOF-read servers finish promptly.
        if !endpoint.secure {
            stream
                .shutdown(std::net::Shutdown::Write)
                .map_err(|error| ProviderError::from_io("request shutdown", error))?;
        }
        if mode == CompletionMode::Streaming {
            if let Some(sink) = sink {
                let mut reader = BufReader::new(stream);
                let head = read_http_stream_head(&mut reader)?;
                if !(200..300).contains(&head.status) {
                    return Err(ProviderError::http_status_with_retry_after(
                        head.status,
                        head.retry_after,
                    ));
                }
                let mut body = HttpBodyReader::new(&mut reader, head.framing);
                return parse_streaming_sse_reader(&mut body, sink);
            }
        }
        let mut response = Vec::new();
        stream
            .take((MAX_HTTP_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut response)
            .map_err(|error| ProviderError::from_io("response read", error))?;
        if response.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(ProviderError::malformed_response(
                "local provider response exceeds the bounded response size",
            ));
        }
        parse_provider_response_with_sink(&response, mode, sink)
    }
}

/// Map a transport failure onto the provider error surface. Certificate and
/// hostname failures arrive here as connection errors whose message names the
/// failure class; they are never retried over plaintext.
fn provider_tls_error(error: crate::tls::TlsError) -> ProviderError {
    let kind = match &error {
        crate::tls::TlsError::Handshake(message) if message.contains("timed out") => {
            ProviderErrorKind::Timeout
        }
        _ => ProviderErrorKind::Connection,
    };
    ProviderError::new(kind, error.to_string())
}

fn encode_error(error: serde_json::Error) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Internal,
        format!("cannot encode local request: {error}"),
    )
}

fn validate_tool_name(name: &str) -> Result<(), ProviderError> {
    if name.is_empty()
        || name.len() > MAX_PROVIDER_TOOL_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(ProviderError::invalid_request(
            "provider tool call has an invalid tool name",
        ));
    }
    Ok(())
}

fn validate_tool_call(
    call: &ProviderToolCall,
    index: usize,
    total_argument_bytes: &mut usize,
    seen_ids: &mut BTreeSet<String>,
) -> Result<(), ProviderError> {
    if call.id.is_empty()
        || call.id.len() > MAX_PROVIDER_TOOL_CALL_ID_BYTES
        || !call.id.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProviderError::invalid_request(format!(
            "provider tool call {index} has an invalid id"
        )));
    }
    if !seen_ids.insert(call.id.clone()) {
        return Err(ProviderError::invalid_request(format!(
            "provider tool call {index} repeats an earlier id"
        )));
    }
    validate_tool_name(&call.name).map_err(|_| {
        ProviderError::invalid_request(format!("provider tool call {index} has an invalid name"))
    })?;
    if call.arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
        return Err(ProviderError::invalid_request(format!(
            "provider tool call {index} arguments exceed the bounded argument size"
        )));
    }
    *total_argument_bytes = total_argument_bytes.saturating_add(call.arguments.len());
    if *total_argument_bytes > MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES {
        return Err(ProviderError::invalid_request(
            "provider tool-call arguments exceed the bounded response total",
        ));
    }
    Ok(())
}

pub fn route(
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    resolve_route_with_base_url(
        &default_provider_registry(),
        config_value,
        provider_override,
        model_override,
        None,
    )
}

pub fn route_with_base_url(
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    resolve_route_with_base_url(
        &default_provider_registry(),
        config_value,
        provider_override,
        model_override,
        base_url_override,
    )
}

pub fn resolve_route(
    registry: &ProviderRegistry,
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    resolve_route_with_base_url(
        registry,
        config_value,
        provider_override,
        model_override,
        None,
    )
}

pub fn resolve_route_with_base_url(
    registry: &ProviderRegistry,
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    let model_value = config::get(config_value, "model");
    let (configured_model, configured_provider, configured_base_url) = match model_value {
        Some(Value::String(model)) => (model.clone(), String::new(), String::new()),
        Some(Value::Mapping(map)) => (
            map.get(Value::String("default".into()))
                .or_else(|| map.get(Value::String("model".into())))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            map.get(Value::String("provider".into()))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            map.get(Value::String("base_url".into()))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        ),
        _ => (String::new(), String::new(), String::new()),
    };
    let mut provider = provider_override
        .unwrap_or(&configured_provider)
        .trim()
        .to_lowercase();
    let mut model = model_override
        .unwrap_or(&configured_model)
        .trim()
        .to_owned();
    let provider_override_matches_configured = provider_override
        .map(|value| {
            runtime::canonical_provider(value) == runtime::canonical_provider(&configured_provider)
        })
        .unwrap_or(true);
    let mut base_url = base_url_override
        .map(|value| value.trim().to_owned())
        .unwrap_or_else(|| {
            // `model.base_url` belongs to the configured provider; `--provider <other>` must
            // resolve that provider's own default/endpoint instead of posting to the old one.
            if provider_override_matches_configured {
                configured_base_url.trim().to_owned()
            } else {
                String::new()
            }
        });
    // A configured or requested alias resolves to its own provider/model/endpoint
    // before route validation. An explicit --provider/--base-url still wins.
    if let Some(alias) = resolve_alias(config_value, &model) {
        if provider_override.is_none() {
            provider = alias.provider.trim().to_ascii_lowercase();
        }
        model = alias.model.trim().to_owned();
        if base_url_override.is_none() {
            base_url = match alias.base_url {
                Some(alias_url) => alias_url,
                None if provider == configured_provider.trim().to_ascii_lowercase() => {
                    configured_base_url.clone()
                }
                None => String::new(),
            };
        }
    }
    if let Some(message) = runtime::removed_provider_message(&provider) {
        return Err(AppError::Provider(message.to_owned()));
    }
    if provider.is_empty() {
        return Err(AppError::Provider(
            "no provider is configured; pass --provider mock for a local deterministic run".into(),
        ));
    }
    provider = runtime::canonical_provider(&provider);
    let custom_entry = crate::custom_endpoints::provider_entry_from_config(config_value, &provider);
    if let Some(entry) = &custom_entry {
        if base_url.is_empty() {
            base_url = entry
                .get("base_url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
        let provider_override_uses_other_provider = model_override.is_none()
            && provider_override.is_some()
            && !provider_override_matches_configured;
        if model.is_empty() || provider_override_uses_other_provider {
            if let Some(entry_model) = entry
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                model = entry_model.to_owned();
            }
        }
    }
    let model = if model.is_empty() {
        match registry.default_model(&provider) {
            Ok(default) => default.to_owned(),
            Err(error) => match catalog::default_model(&provider) {
                Some(default) => default.to_owned(),
                None => return Err(error),
            },
        }
    } else {
        model
    };
    let route = ProviderRoute {
        provider: provider.clone(),
        model,
        base_url: (!base_url.is_empty()).then_some(base_url),
    };
    if custom_entry.is_some() {
        runtime::validate_custom_endpoint_route(&route)?;
    } else if provider == "custom" {
        runtime::validate_route(&route)?;
    } else if let Err(error) = registry.validate_route(&route) {
        if runtime::supports(&route.provider) {
            runtime::validate_route(&route)?;
        } else {
            return Err(error);
        }
    }
    Ok(route)
}

pub fn provider_for(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    default_provider_registry().resolve(route)
}

#[derive(Debug)]
struct Endpoint {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

impl Endpoint {
    fn parse(raw: &str) -> Result<Self, ProviderError> {
        let (secure, rest) = if let Some(rest) = raw.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(ProviderError::invalid_request(
                "custom provider base URL must start with http:// or https://",
            ));
        };
        if rest.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err(ProviderError::invalid_request(
                "provider URL contains unsupported components",
            ));
        }
        if rest
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(ProviderError::invalid_request(
                "provider URL contains whitespace or control characters",
            ));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = parse_authority(authority, secure)?;
        if !secure && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
            return Err(ProviderError::invalid_request(
                "plain http provider URLs are restricted to localhost/loopback; use https:// for a remote provider",
            ));
        }
        let path = if path.is_empty() {
            "/v1/chat/completions".into()
        } else if path.ends_with("/chat/completions") {
            format!("/{path}")
        } else {
            format!("/{}/chat/completions", path.trim_end_matches('/'))
        };
        Ok(Self {
            secure,
            host,
            port,
            path,
        })
    }

    fn socket_address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host.trim_matches(['[', ']']), self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn host_header(&self) -> String {
        // Origin servers and reverse proxies key on the default-port-less Host. Sending
        // `api.deploy.com:443` produced HTTP 503 from Deploy's proxy for every custom-provider
        // request even though port 443 is the HTTPS default.
        if (self.secure && self.port == 443) || (!self.secure && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn request_path(&self) -> &str {
        &self.path
    }
}

/// Split `host[:port]` (or `[v6][:port]`). `https` defaults to port 443;
/// plain `http` keeps the previous explicit-port requirement.
fn parse_authority(authority: &str, secure: bool) -> Result<(String, u16), ProviderError> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err(ProviderError::invalid_request(
                "provider URL has an unterminated IPv6 host",
            ));
        };
        let host = format!("[{}]", &stripped[..close]);
        let port = match &stripped[close + 1..] {
            "" if secure => 443,
            "" => {
                return Err(ProviderError::invalid_request(
                    "provider URL must include an explicit port",
                ))
            }
            suffix => {
                let suffix = suffix.strip_prefix(':').ok_or_else(|| {
                    ProviderError::invalid_request("provider URL has an invalid authority")
                })?;
                parse_port(suffix)?
            }
        };
        return Ok((host, port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') || host.is_empty() {
            return Err(ProviderError::invalid_request(
                "provider URL has an invalid host",
            ));
        }
        return Ok((host.to_owned(), parse_port(port)?));
    }
    if !secure {
        return Err(ProviderError::invalid_request(
            "provider URL must include an explicit port",
        ));
    }
    if authority.is_empty() {
        return Err(ProviderError::invalid_request("provider URL has no host"));
    }
    Ok((authority.to_owned(), 443))
}

fn parse_port(raw: &str) -> Result<u16, ProviderError> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| ProviderError::invalid_request("provider URL has an invalid port"))?;
    if port == 0 {
        return Err(ProviderError::invalid_request(
            "provider URL cannot use port 0",
        ));
    }
    Ok(port)
}

#[cfg(test)]
fn parse_local_response(response: &[u8]) -> Result<CompletionResponse, AppError> {
    parse_provider_response(response, CompletionMode::NonStreaming)
        .map(|response| CompletionResponse {
            content: response.content,
        })
        .map_err(AppError::from)
}

#[cfg(test)]
fn parse_provider_response(
    response: &[u8],
    mode: CompletionMode,
) -> Result<ProviderResponse, ProviderError> {
    parse_provider_response_with_sink(response, mode, None)
}

fn parse_provider_response_with_sink(
    response: &[u8],
    mode: CompletionMode,
    sink: Option<&mut dyn DeltaSink>,
) -> Result<ProviderResponse, ProviderError> {
    if response.len() > MAX_HTTP_RESPONSE_BYTES {
        return Err(ProviderError::malformed_response(
            "local provider response exceeds the bounded response size",
        ));
    }
    let (header_end, delimiter_len) = find_http_header_end(response).ok_or_else(|| {
        ProviderError::malformed_response("local provider returned an incomplete HTTP response")
    })?;
    let headers = std::str::from_utf8(&response[..header_end]).map_err(|_| {
        ProviderError::malformed_response("local provider returned invalid HTTP headers")
    })?;
    let status_line = headers.lines().next().ok_or_else(|| {
        ProviderError::malformed_response("local provider returned an empty HTTP status line")
    })?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| {
            ProviderError::malformed_response("local provider returned an invalid HTTP status")
        })?;
    if !version.starts_with("HTTP/") {
        return Err(ProviderError::malformed_response(
            "local provider returned an invalid HTTP protocol",
        ));
    }
    let framing = response_framing(headers)?;
    let raw_body = &response[header_end + delimiter_len..];
    let decoded_body = match framing {
        ResponseFraming::ContentLength(length) => {
            if raw_body.len() != length {
                return Err(ProviderError::malformed_response(
                    "local provider returned a truncated or oversized HTTP body",
                ));
            }
            None
        }
        ResponseFraming::Chunked => Some(decode_chunked_body(raw_body)?),
        ResponseFraming::UntilClose => None,
    };
    if !(200..300).contains(&status) {
        return Err(ProviderError::http_status_with_headers(status, headers));
    }
    let body = decoded_body.as_deref().unwrap_or(raw_body);
    match mode {
        CompletionMode::Streaming => parse_streaming_sse_with_sink(body, sink),
        CompletionMode::NonStreaming => parse_json_completion(body, mode),
    }
}

fn find_http_header_end(response: &[u8]) -> Option<(usize, usize)> {
    response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| (position, 4))
        .or_else(|| {
            response
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|position| (position, 2))
        })
}

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const MAX_CHUNK_TRAILER_BYTES: usize = 64 * 1024;

/// Parsed HTTP response head, including the server's declared cooldown.
pub(crate) struct HttpResponseHead {
    pub status: u16,
    pub framing: ResponseFraming,
    pub retry_after: Option<Duration>,
}

/// Read and validate an HTTP response head from a buffered transport, leaving
/// the body unread. Used by the incremental streaming path.
pub(crate) fn read_http_stream_head(
    reader: &mut impl BufRead,
) -> Result<HttpResponseHead, ProviderError> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| ProviderError::from_io("response header read", error))?;
        if read == 0 {
            return Err(ProviderError::malformed_response(
                "provider returned an incomplete HTTP response",
            ));
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_HTTP_HEADER_BYTES {
            return Err(ProviderError::malformed_response(
                "provider HTTP headers exceed the bounded size",
            ));
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let headers = std::str::from_utf8(&head)
        .map_err(|_| ProviderError::malformed_response("provider returned invalid HTTP headers"))?;
    let status_line = headers.lines().next().ok_or_else(|| {
        ProviderError::malformed_response("provider returned an empty HTTP status line")
    })?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| {
            ProviderError::malformed_response("provider returned an invalid HTTP status")
        })?;
    if !version.starts_with("HTTP/") {
        return Err(ProviderError::malformed_response(
            "provider returned an invalid HTTP protocol",
        ));
    }
    Ok(HttpResponseHead {
        status,
        framing: response_framing(headers)?,
        retry_after: parse_retry_after(headers),
    })
}

/// Incrementally decode an HTTP response body over a buffered transport.
///
/// `Content-Length`, `Transfer-Encoding: chunked`, and read-until-close bodies
/// are all supported; decoded bytes are capped at [`MAX_HTTP_RESPONSE_BYTES`].
pub(crate) struct HttpBodyReader<'a, R: BufRead> {
    reader: &'a mut R,
    state: HttpBodyState,
    decoded: usize,
}

enum HttpBodyState {
    ContentLength(usize),
    Chunked { remaining: usize, need_crlf: bool },
    UntilClose,
    Done,
}

impl<'a, R: BufRead> HttpBodyReader<'a, R> {
    pub(crate) fn new(reader: &'a mut R, framing: ResponseFraming) -> Self {
        let state = match framing {
            ResponseFraming::ContentLength(length) => HttpBodyState::ContentLength(length),
            ResponseFraming::Chunked => HttpBodyState::Chunked {
                remaining: 0,
                need_crlf: false,
            },
            ResponseFraming::UntilClose => HttpBodyState::UntilClose,
        };
        Self {
            reader,
            state,
            decoded: 0,
        }
    }

    fn account(&mut self, bytes: usize) -> std::io::Result<()> {
        self.decoded = self.decoded.saturating_add(bytes);
        if self.decoded > MAX_HTTP_RESPONSE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider response exceeds the bounded response size",
            ));
        }
        Ok(())
    }

    fn read_line(&mut self) -> std::io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let read = self.reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "provider chunked body ended without a size line",
            ));
        }
        if line.len() > MAX_CHUNK_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider chunk size line exceeds the bounded size",
            ));
        }
        if line.ends_with(b"\n") {
            line.pop();
        }
        if line.ends_with(b"\r") {
            line.pop();
        }
        Ok(line)
    }

    fn read_trailers(&mut self) -> std::io::Result<()> {
        let mut total = 0usize;
        loop {
            let line = self.read_line()?;
            total = total.saturating_add(line.len().saturating_add(2));
            if total > MAX_CHUNK_TRAILER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "provider chunked trailers exceed the bounded size",
                ));
            }
            if line.is_empty() {
                return Ok(());
            }
        }
    }

    fn parse_chunk_size(line: &[u8]) -> std::io::Result<usize> {
        let text = std::str::from_utf8(line).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider chunk size is not UTF-8",
            )
        })?;
        let size_text = text.split(';').next().unwrap_or_default().trim();
        if size_text.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider returned an empty chunk size",
            ));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider returned an invalid chunk size",
            )
        })?;
        if size > MAX_HTTP_RESPONSE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider chunk exceeds the bounded response size",
            ));
        }
        Ok(size)
    }
}

impl<R: BufRead> Read for HttpBodyReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match std::mem::replace(&mut self.state, HttpBodyState::Done) {
                HttpBodyState::Done => return Ok(0),
                HttpBodyState::UntilClose => {
                    self.state = HttpBodyState::UntilClose;
                    let read = self.reader.read(out)?;
                    if read > 0 {
                        self.account(read)?;
                    }
                    return Ok(read);
                }
                HttpBodyState::ContentLength(remaining) => {
                    if remaining == 0 {
                        return Ok(0);
                    }
                    let want = out.len().min(remaining);
                    let read = self.reader.read(&mut out[..want])?;
                    if read == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "provider response body ended before its content length",
                        ));
                    }
                    self.account(read)?;
                    self.state = HttpBodyState::ContentLength(remaining - read);
                    return Ok(read);
                }
                HttpBodyState::Chunked {
                    remaining,
                    need_crlf,
                } => {
                    if remaining == 0 {
                        if need_crlf {
                            let mut boundary = [0u8; 2];
                            self.reader.read_exact(&mut boundary)?;
                            if boundary != *b"\r\n" {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "provider returned a malformed chunk boundary",
                                ));
                            }
                        }
                        let line = self.read_line()?;
                        let size = Self::parse_chunk_size(&line)?;
                        if size == 0 {
                            self.read_trailers()?;
                            return Ok(0);
                        }
                        self.state = HttpBodyState::Chunked {
                            remaining: size,
                            need_crlf: true,
                        };
                        continue;
                    }
                    let want = out.len().min(remaining);
                    let read = self.reader.read(&mut out[..want])?;
                    if read == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "provider chunked body ended before its chunk",
                        ));
                    }
                    self.account(read)?;
                    self.state = HttpBodyState::Chunked {
                        remaining: remaining - read,
                        need_crlf,
                    };
                    return Ok(read);
                }
            }
        }
    }
}

pub(crate) enum ResponseFraming {
    ContentLength(usize),
    Chunked,
    UntilClose,
}

fn response_framing(headers: &str) -> Result<ResponseFraming, ProviderError> {
    let mut content_length = None;
    let mut transfer_encoding: Option<Vec<String>> = None;
    for line in headers.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(ProviderError::malformed_response(
                    "local provider returned duplicate content-length headers",
                ));
            }
            let value = value.trim().parse::<usize>().map_err(|_| {
                ProviderError::malformed_response(
                    "local provider returned an invalid content length",
                )
            })?;
            if value > MAX_HTTP_RESPONSE_BYTES {
                return Err(ProviderError::malformed_response(
                    "local provider content length exceeds the bounded response size",
                ));
            }
            content_length = Some(value);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if transfer_encoding.is_some() {
                return Err(ProviderError::malformed_response(
                    "local provider returned duplicate transfer-encoding headers",
                ));
            }
            transfer_encoding = Some(
                value
                    .split(',')
                    .map(|token| token.trim().to_ascii_lowercase())
                    .filter(|token| !token.is_empty())
                    .collect(),
            );
        }
    }
    match (content_length, transfer_encoding) {
        (Some(_), Some(_)) => Err(ProviderError::malformed_response(
            "local provider returned ambiguous content-length and transfer-encoding headers",
        )),
        (Some(length), None) => Ok(ResponseFraming::ContentLength(length)),
        (None, Some(tokens)) if tokens.len() == 1 && tokens[0] == "chunked" => {
            Ok(ResponseFraming::Chunked)
        }
        (None, Some(_)) => Err(ProviderError::malformed_response(
            "local provider returned an unsupported transfer encoding",
        )),
        (None, None) => Ok(ResponseFraming::UntilClose),
    }
}

fn decode_chunked_body(body: &[u8]) -> Result<Vec<u8>, ProviderError> {
    let mut decoded = Vec::new();
    let mut remaining = body;
    loop {
        let (line, rest) = take_http_line(remaining, "chunk size")?;
        let text = std::str::from_utf8(line).map_err(|_| {
            ProviderError::malformed_response("local provider chunk size is not UTF-8")
        })?;
        let size_text = text.split(';').next().unwrap_or_default().trim();
        if size_text.is_empty() {
            return Err(ProviderError::malformed_response(
                "local provider returned an empty chunk size",
            ));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            ProviderError::malformed_response("local provider returned an invalid chunk size")
        })?;
        if size == 0 {
            consume_chunk_trailers(rest)?;
            return Ok(decoded);
        }
        if decoded.len().saturating_add(size) > MAX_HTTP_RESPONSE_BYTES {
            return Err(ProviderError::malformed_response(
                "local provider chunked response exceeds the bounded response size",
            ));
        }
        let required = size.checked_add(2).ok_or_else(|| {
            ProviderError::malformed_response("local provider returned an oversized chunk")
        })?;
        if rest.len() < required {
            return Err(ProviderError::malformed_response(
                "local provider returned a truncated chunked response",
            ));
        }
        decoded.extend_from_slice(&rest[..size]);
        if &rest[size..required] != b"\r\n" {
            return Err(ProviderError::malformed_response(
                "local provider returned a malformed chunk boundary",
            ));
        }
        remaining = &rest[required..];
    }
}

fn consume_chunk_trailers(rest: &[u8]) -> Result<(), ProviderError> {
    let mut remaining = rest;
    let mut trailer_bytes = 0usize;
    for _ in 0..64 {
        let (line, after) = take_http_line(remaining, "chunk trailer")?;
        trailer_bytes = trailer_bytes.saturating_add(line.len().saturating_add(2));
        if trailer_bytes > 64 * 1024 {
            return Err(ProviderError::malformed_response(
                "local provider chunked trailers exceed the bounded size",
            ));
        }
        remaining = after;
        if line.is_empty() {
            if !remaining.is_empty() {
                return Err(ProviderError::malformed_response(
                    "local provider returned data after the chunked response",
                ));
            }
            return Ok(());
        }
    }
    Err(ProviderError::malformed_response(
        "local provider returned too many chunked trailers",
    ))
}

fn take_http_line<'a>(
    input: &'a [u8],
    context: &str,
) -> Result<(&'a [u8], &'a [u8]), ProviderError> {
    input
        .windows(2)
        .position(|window| window == b"\r\n")
        .map(|position| (&input[..position], &input[position + 2..]))
        .ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "local provider chunked response has no complete {context} line"
            ))
        })
}

fn parse_json_completion(
    body: &[u8],
    mode: CompletionMode,
) -> Result<ProviderResponse, ProviderError> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|error| {
        ProviderError::malformed_response(format!("local provider returned invalid JSON: {error}"))
    })?;
    let choice = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            ProviderError::malformed_response("local provider response has no choices[0] entry")
        })?;
    let message = choice.get("message").ok_or_else(|| {
        ProviderError::malformed_response(
            "local provider response has no choices[0].message object",
        )
    })?;
    let tool_calls = parse_provider_tool_calls(message.get("tool_calls"))?;
    let content = match message.get("content") {
        Some(serde_json::Value::String(content)) => content.as_str(),
        Some(serde_json::Value::Null) | None if !tool_calls.is_empty() => "",
        Some(serde_json::Value::Null) => {
            return Err(ProviderError::malformed_response(
                "local provider response content is null and carries no tool calls",
            ));
        }
        None => {
            return Err(ProviderError::malformed_response(
                "local provider response has no choices[0].message.content",
            ));
        }
        Some(_) => {
            return Err(ProviderError::malformed_response(
                "local provider response message.content is not a string or null",
            ));
        }
    };
    if content.len() > MAX_ASSISTANT_CONTENT_BYTES {
        return Err(ProviderError::malformed_response(
            "local provider assistant content exceeds the bounded response size",
        ));
    }
    let finish_reason = choice
        .get("finish_reason")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(ProviderResponse {
        content: content.into(),
        mode,
        finish_reason,
        tool_calls,
        usage: decode_chat_usage(value.get("usage")),
    })
}

/// Decode an OpenAI-compatible `usage` block. Every field is optional and every type mismatch is
/// ignored: metering is diagnostic metadata and must never turn a valid completion into an error.
pub(crate) fn decode_chat_usage(value: Option<&serde_json::Value>) -> Usage {
    let Some(serde_json::Value::Object(object)) = value else {
        return Usage::default();
    };
    let details = object
        .get("prompt_tokens_details")
        .and_then(serde_json::Value::as_object);
    let completion_details = object
        .get("completion_tokens_details")
        .and_then(serde_json::Value::as_object);
    Usage {
        prompt_tokens: lossy_u64(object.get("prompt_tokens")),
        completion_tokens: lossy_u64(object.get("completion_tokens")),
        cached_tokens: details.and_then(|details| lossy_u64(details.get("cached_tokens"))),
        cache_creation_tokens: details.and_then(|details| {
            lossy_u64(details.get("cache_write_tokens"))
                .or_else(|| lossy_u64(details.get("cache_creation_tokens")))
        }),
        reasoning_tokens: completion_details
            .and_then(|details| lossy_u64(details.get("reasoning_tokens"))),
        cost_usd: lossy_f64(object.get("cost")).or_else(|| lossy_f64(object.get("cost_usd"))),
    }
}

fn lossy_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    value.and_then(serde_json::Value::as_u64)
}

fn lossy_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    value
        .and_then(serde_json::Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_provider_tool_calls(
    value: Option<&serde_json::Value>,
) -> Result<Vec<ProviderToolCall>, ProviderError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let calls = value.as_array().ok_or_else(|| {
        ProviderError::malformed_response("provider message.tool_calls is not an array")
    })?;
    if calls.len() > MAX_PROVIDER_TOOL_CALLS {
        return Err(ProviderError::malformed_response(
            "provider tool-call response exceeds the bounded call count",
        ));
    }
    let mut parsed = Vec::with_capacity(calls.len());
    let mut total_argument_bytes = 0;
    let mut seen_ids = BTreeSet::new();
    for (index, call) in calls.iter().enumerate() {
        let object = call.as_object().ok_or_else(|| {
            ProviderError::malformed_response(format!(
                "provider tool call {index} is not an object"
            ))
        })?;
        let kind = object
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("function");
        if kind != "function" {
            return Err(ProviderError::malformed_response(format!(
                "provider tool call {index} has an unsupported type"
            )));
        }
        let id = object
            .get("id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "provider tool call {index} has no string id"
                ))
            })?;
        let function = object
            .get("function")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "provider tool call {index} has no function object"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "provider tool call {index} has no string function.name"
                ))
            })?;
        let arguments = function
            .get("arguments")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ProviderError::malformed_response(format!(
                    "provider tool call {index} has no string function.arguments"
                ))
            })?;
        let call = ProviderToolCall::new(id, name, arguments);
        if let Err(error) =
            validate_tool_call(&call, index, &mut total_argument_bytes, &mut seen_ids)
        {
            return Err(ProviderError::malformed_response(error.message));
        }
        parsed.push(call);
    }
    Ok(parsed)
}

pub fn parse_streaming_sse(body: &[u8]) -> Result<ProviderResponse, ProviderError> {
    parse_streaming_sse_with_sink(body, None)
}

/// Decode an OpenAI-compatible SSE stream, feeding every native delta to `sink`.
pub fn parse_streaming_sse_with_sink(
    body: &[u8],
    sink: Option<&mut dyn DeltaSink>,
) -> Result<ProviderResponse, ProviderError> {
    let mut accumulator = StreamingAccumulator {
        sink,
        ..StreamingAccumulator::default()
    };
    let mut data = Vec::new();
    let mut event_name = None;

    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = if raw_line.ends_with(b"\r") {
            &raw_line[..raw_line.len() - 1]
        } else {
            raw_line
        };
        if line.is_empty() {
            accumulator.consume_event(event_name.as_deref(), &data)?;
            data.clear();
            event_name = None;
            continue;
        }
        if line.starts_with(b":") {
            continue;
        }
        if line == b"data" || line.starts_with(b"data:") {
            let mut value = if line == b"data" {
                &line[4..]
            } else {
                &line[5..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let required = data
                .len()
                .saturating_add(value.len())
                .saturating_add(usize::from(!data.is_empty()));
            if required > MAX_SSE_EVENT_BYTES {
                return Err(ProviderError::malformed_response(
                    "local provider SSE event exceeds the bounded event size",
                ));
            }
            if !data.is_empty() {
                data.push(b'\n');
            }
            data.extend_from_slice(value);
        } else if line == b"event" || line.starts_with(b"event:") {
            let mut value = if line == b"event" {
                &line[5..]
            } else {
                &line[6..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let value = std::str::from_utf8(value).map_err(|_| {
                ProviderError::malformed_response("local provider SSE event name is not UTF-8")
            })?;
            event_name = Some(value.to_owned());
        }
    }
    accumulator.consume_event(event_name.as_deref(), &data)?;
    accumulator.finish()
}

/// Decode an OpenAI-compatible SSE stream as its bytes arrive, feeding every
/// native delta to `sink` before the response completes.
pub fn parse_streaming_sse_reader(
    reader: &mut dyn Read,
    sink: &mut dyn DeltaSink,
) -> Result<ProviderResponse, ProviderError> {
    let mut accumulator = StreamingAccumulator {
        sink: Some(sink),
        ..StreamingAccumulator::default()
    };
    api_mode::for_each_sse_event_reader(reader, |event_name, data| {
        accumulator.consume_event(event_name, data)
    })?;
    accumulator.finish()
}

#[derive(Default)]
struct StreamingToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
    started: bool,
}

#[derive(Default)]
struct StreamingAccumulator<'a> {
    content: String,
    finish_reason: Option<String>,
    usage: Usage,
    saw_choice: bool,
    terminal: bool,
    done: bool,
    events: usize,
    sink: Option<&'a mut dyn DeltaSink>,
    tool_calls: BTreeMap<usize, StreamingToolCall>,
    tool_call_order: Vec<usize>,
}

impl StreamingAccumulator<'_> {
    fn emit(&mut self, delta: ProviderDelta) {
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.on_delta(delta);
        }
    }

    fn consume_event(
        &mut self,
        event_name: Option<&str>,
        data: &[u8],
    ) -> Result<(), ProviderError> {
        if data.is_empty() {
            return Ok(());
        }
        self.events = self.events.saturating_add(1);
        if self.events > MAX_SSE_EVENTS {
            return Err(ProviderError::malformed_response(
                "local provider SSE stream exceeds the bounded event count",
            ));
        }
        let text = std::str::from_utf8(data).map_err(|_| {
            ProviderError::malformed_response("local provider SSE data is not UTF-8")
        })?;
        if text.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        if self.done {
            return Ok(());
        }
        if event_name == Some("error") {
            return Err(ProviderError::malformed_response(
                "local provider returned an SSE error event",
            ));
        }
        let value: serde_json::Value = serde_json::from_str(text).map_err(|error| {
            ProviderError::malformed_response(format!(
                "local provider returned invalid SSE JSON: {error}"
            ))
        })?;
        if value.get("error").is_some() {
            return Err(ProviderError::malformed_response(
                "local provider returned an SSE error payload",
            ));
        }
        merge_chat_usage(&mut self.usage, decode_chat_usage(value.get("usage")));
        let Some(choices) = value.get("choices") else {
            return Ok(());
        };
        let choices = choices.as_array().ok_or_else(|| {
            ProviderError::malformed_response("local provider SSE choices is not an array")
        })?;
        let Some(choice) = choices.first() else {
            return Ok(());
        };
        let choice = choice.as_object().ok_or_else(|| {
            ProviderError::malformed_response("local provider SSE choices[0] is not an object")
        })?;
        self.saw_choice = true;
        if let Some(reason) = choice.get("finish_reason") {
            if reason.is_null() {
                // A null finish reason is the normal non-terminal delta shape.
            } else if let Some(reason) = reason.as_str() {
                self.finish_reason = Some(reason.to_owned());
                self.terminal = true;
            } else {
                return Err(ProviderError::malformed_response(
                    "local provider SSE finish_reason is not a string or null",
                ));
            }
        }
        if let Some(delta) = choice.get("delta") {
            let delta = delta.as_object().ok_or_else(|| {
                ProviderError::malformed_response("local provider SSE delta is not an object")
            })?;
            let mut pending = Vec::new();
            if let Some(reasoning) = delta.get("reasoning_content") {
                if !reasoning.is_null() {
                    let reasoning = reasoning.as_str().ok_or_else(|| {
                        ProviderError::malformed_response(
                            "local provider SSE reasoning_content is not a string or null",
                        )
                    })?;
                    if !reasoning.is_empty() {
                        pending.push(ProviderDelta::Reasoning(reasoning.to_owned()));
                    }
                }
            }
            let before = self.content.len();
            append_stream_content(&mut self.content, delta.get("content"))?;
            if self.content.len() > before {
                pending.push(ProviderDelta::Text(self.content[before..].to_owned()));
            }
            self.consume_tool_call_deltas(delta.get("tool_calls"), &mut pending)?;
            for delta in pending {
                self.emit(delta);
            }
        } else if let Some(message) = choice.get("message") {
            let message = message.as_object().ok_or_else(|| {
                ProviderError::malformed_response("local provider SSE message is not an object")
            })?;
            let before = self.content.len();
            append_stream_content(&mut self.content, message.get("content"))?;
            if self.content.len() > before {
                let text = self.content[before..].to_owned();
                self.emit(ProviderDelta::Text(text));
            }
        } else if !self.terminal {
            return Err(ProviderError::malformed_response(
                "local provider SSE choice has no delta or message",
            ));
        }
        Ok(())
    }

    fn consume_tool_call_deltas(
        &mut self,
        value: Option<&serde_json::Value>,
        pending: &mut Vec<ProviderDelta>,
    ) -> Result<(), ProviderError> {
        let Some(value) = value else {
            return Ok(());
        };
        if value.is_null() {
            return Ok(());
        }
        let calls = value.as_array().ok_or_else(|| {
            ProviderError::malformed_response("local provider SSE tool_calls is not an array")
        })?;
        for (position, call) in calls.iter().enumerate() {
            let object = call.as_object().ok_or_else(|| {
                ProviderError::malformed_response("local provider SSE tool call is not an object")
            })?;
            if let Some(kind) = object.get("type") {
                if !kind.is_null() && kind.as_str() != Some("function") {
                    return Err(ProviderError::malformed_response(
                        "local provider SSE tool call has an unsupported type",
                    ));
                }
            }
            let index = match object.get("index") {
                None | Some(serde_json::Value::Null) => position as u64,
                Some(value) => value.as_u64().ok_or_else(|| {
                    ProviderError::malformed_response(
                        "local provider SSE tool call index is not an integer",
                    )
                })?,
            };
            let index = usize::try_from(index).map_err(|_| {
                ProviderError::malformed_response(
                    "local provider SSE tool call index is out of range",
                )
            })?;
            if !self.tool_calls.contains_key(&index) {
                if self.tool_calls.len() >= MAX_PROVIDER_TOOL_CALLS {
                    return Err(ProviderError::malformed_response(
                        "provider response exceeds the bounded tool-call count",
                    ));
                }
                self.tool_calls.insert(index, StreamingToolCall::default());
                self.tool_call_order.push(index);
            }
            let mut argument_fragment = None;
            let mut start = None;
            let entry = self
                .tool_calls
                .get_mut(&index)
                .expect("tool-call entry was inserted above");
            if let Some(id) = object.get("id") {
                if !id.is_null() {
                    entry.id = Some(
                        id.as_str()
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "local provider SSE tool call id is not a string",
                                )
                            })?
                            .to_owned(),
                    );
                }
            }
            if let Some(function) = object.get("function") {
                let function = function.as_object().ok_or_else(|| {
                    ProviderError::malformed_response(
                        "local provider SSE tool call function is not an object",
                    )
                })?;
                if let Some(name) = function.get("name") {
                    if !name.is_null() {
                        entry.name = name
                            .as_str()
                            .ok_or_else(|| {
                                ProviderError::malformed_response(
                                    "local provider SSE tool call name is not a string",
                                )
                            })?
                            .to_owned();
                    }
                }
                if let Some(arguments) = function.get("arguments") {
                    if !arguments.is_null() {
                        let fragment = arguments.as_str().ok_or_else(|| {
                            ProviderError::malformed_response(
                                "local provider SSE tool call arguments are not a string",
                            )
                        })?;
                        if entry.arguments.len().saturating_add(fragment.len())
                            > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES
                        {
                            return Err(ProviderError::malformed_response(
                                "streamed tool-call arguments exceed the bounded size",
                            ));
                        }
                        entry.arguments.push_str(fragment);
                        if !fragment.is_empty() {
                            argument_fragment = Some(fragment.to_owned());
                        }
                    }
                }
            }
            if !entry.started {
                if let Some(id) = entry.id.clone() {
                    if !entry.name.is_empty() {
                        entry.started = true;
                        start = Some(ProviderDelta::ToolCallStart {
                            id,
                            name: entry.name.clone(),
                        });
                    }
                }
            }
            if let Some(start) = start {
                pending.push(start);
                // A fragment that arrived before the call's identity is delivered
                // once, with the start, in stream order.
                if !entry.arguments.is_empty() {
                    pending.push(ProviderDelta::ToolCallArgs(entry.arguments.clone()));
                }
            } else if entry.started {
                if let Some(fragment) = argument_fragment {
                    pending.push(ProviderDelta::ToolCallArgs(fragment));
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<ProviderResponse, ProviderError> {
        if !self.saw_choice {
            return Err(ProviderError::malformed_response(
                "local provider SSE stream has no choices[0] entry",
            ));
        }
        if !self.terminal && !self.done {
            return Err(ProviderError::malformed_response(
                "local provider SSE stream ended without a terminal completion event",
            ));
        }
        let mut tool_calls = Vec::with_capacity(self.tool_call_order.len());
        let mut total_argument_bytes = 0usize;
        let mut seen_ids = BTreeSet::new();
        for index in std::mem::take(&mut self.tool_call_order) {
            let call = self.tool_calls.remove(&index).ok_or_else(|| {
                ProviderError::malformed_response(
                    "local provider SSE tool call disappeared before completion",
                )
            })?;
            let id = call
                .id
                .ok_or_else(|| ProviderError::malformed_response("streamed tool call has no id"))?;
            if call.name.is_empty() {
                return Err(ProviderError::malformed_response(
                    "streamed tool call has no name",
                ));
            }
            let arguments = if call.arguments.trim().is_empty() {
                "{}".to_owned()
            } else {
                call.arguments
            };
            let call = ProviderToolCall::new(id, call.name, arguments);
            validate_tool_call(
                &call,
                tool_calls.len(),
                &mut total_argument_bytes,
                &mut seen_ids,
            )
            .map_err(|error| ProviderError::malformed_response(error.message))?;
            tool_calls.push(call);
        }
        for call in &tool_calls {
            self.emit(ProviderDelta::ToolCallEnd {
                id: call.id.clone(),
            });
        }
        Ok(ProviderResponse {
            content: self.content,
            mode: CompletionMode::Streaming,
            finish_reason: self.finish_reason,
            tool_calls,
            usage: self.usage,
        })
    }
}

fn merge_chat_usage(target: &mut Usage, incoming: Usage) {
    if incoming.prompt_tokens.is_some() {
        target.prompt_tokens = incoming.prompt_tokens;
    }
    if incoming.completion_tokens.is_some() {
        target.completion_tokens = incoming.completion_tokens;
    }
    if incoming.cached_tokens.is_some() {
        target.cached_tokens = incoming.cached_tokens;
    }
    if incoming.cache_creation_tokens.is_some() {
        target.cache_creation_tokens = incoming.cache_creation_tokens;
    }
    if incoming.reasoning_tokens.is_some() {
        target.reasoning_tokens = incoming.reasoning_tokens;
    }
    if incoming.cost_usd.is_some() {
        target.cost_usd = incoming.cost_usd;
    }
}

fn append_stream_content(
    content: &mut String,
    value: Option<&serde_json::Value>,
) -> Result<(), ProviderError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let value = value.as_str().ok_or_else(|| {
        ProviderError::malformed_response("local provider SSE content is not a string or null")
    })?;
    if content.len().saturating_add(value.len()) > MAX_ASSISTANT_CONTENT_BYTES {
        return Err(ProviderError::malformed_response(
            "local provider streamed content exceeds the bounded response size",
        ));
    }
    content.push_str(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        parse_local_response, CompletionMode, Endpoint, LocalOpenAiProvider, MockProvider,
        Provider, ProviderErrorKind, ProviderRequest,
    };
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    struct MockHttpServer {
        base_url: String,
        request: Receiver<Vec<u8>>,
        join: JoinHandle<()>,
    }

    impl MockHttpServer {
        fn take_request(self) -> Vec<u8> {
            let request = self
                .request
                .recv_timeout(Duration::from_secs(1))
                .expect("mock provider request");
            self.join.join().expect("mock provider server");
            request
        }
    }

    fn mock_http_server(response: String, delay: Duration) -> MockHttpServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, request) = mpsc::channel();
        let join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request_body = Vec::new();
            stream.read_to_end(&mut request_body).unwrap();
            sender.send(request_body).unwrap();
            if delay.as_nanos() != 0 {
                thread::sleep(delay);
            }
            let _ = stream.write_all(response.as_bytes());
        });
        MockHttpServer {
            base_url: format!("http://127.0.0.1:{port}"),
            request,
            join,
        }
    }

    fn http_response(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn request_body(request: &[u8]) -> Value {
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("request headers");
        serde_json::from_slice(&request[header_end + 4..]).expect("request JSON")
    }

    #[test]
    fn endpoint_adds_chat_completion_path() {
        let endpoint = Endpoint::parse("http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(endpoint.socket_address(), "127.0.0.1:8080");
        assert_eq!(endpoint.request_path(), "/v1/chat/completions");
    }

    #[test]
    fn endpoint_accepts_https_and_defaults_to_port_443() {
        let endpoint = Endpoint::parse("https://api.example.test/v1").unwrap();
        assert!(endpoint.secure);
        assert_eq!(endpoint.socket_address(), "api.example.test:443");
        assert_eq!(endpoint.host_header(), "api.example.test");
        assert_eq!(endpoint.request_path(), "/v1/chat/completions");
        let custom_port = Endpoint::parse("https://api.example.test:8443/v1").unwrap();
        assert_eq!(custom_port.host_header(), "api.example.test:8443");
    }

    #[test]
    fn plain_http_endpoint_stays_loopback_only() {
        let error = Endpoint::parse("http://api.example.test:8080/v1").unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("localhost/loopback"));
    }

    #[test]
    fn local_http_provider_sends_request_and_parses_response() {
        let response_body =
            r#"{"choices":[{"message":{"content":"fixture response"},"finish_reason":"stop"}]}"#;
        let server = mock_http_server(http_response(200, response_body), Duration::ZERO);
        let provider = LocalOpenAiProvider::new(&server.base_url, "configured-model");
        let request = ProviderRequest::non_streaming("request-model", "hello");

        let response = provider.execute(&request).unwrap();

        assert_eq!(response.content, "fixture response");
        assert_eq!(response.mode, CompletionMode::NonStreaming);
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
        let raw_request = server.take_request();
        let request_text = String::from_utf8(raw_request.clone()).unwrap();
        assert!(request_text.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        let body = request_body(&raw_request);
        assert_eq!(body["model"], "request-model");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn local_http_provider_reports_http_status() {
        let server = mock_http_server(
            http_response(503, r#"{"error":{"message":"fixture unavailable"}}"#),
            Duration::ZERO,
        );
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model");

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::HttpStatus);
        assert_eq!(error.status, Some(503));
        assert!(error.message.contains("503"));
        let _ = server.take_request();
    }

    #[test]
    fn local_http_provider_rejects_malformed_response() {
        let server = mock_http_server(http_response(200, "not-json"), Duration::ZERO);
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model");

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(error.message.contains("invalid JSON"));
        let _ = server.take_request();
    }

    #[test]
    fn local_http_provider_reports_read_timeout() {
        let server = mock_http_server(
            http_response(200, r#"{"choices":[{"message":{"content":"late"}}]}"#),
            Duration::from_millis(100),
        );
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model")
            .with_timeout(Duration::from_millis(20));

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::Timeout);
        assert!(error.message.contains("response read"));
        let _ = server.take_request();
    }

    #[test]
    fn streaming_requests_are_refused_without_fabricated_output() {
        let error = MockProvider
            .execute(&ProviderRequest::streaming("mock", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::UnsupportedCapability);
        assert!(error.message.contains("streaming"));
    }

    #[test]
    fn local_response_extracts_message_content() {
        let body = r#"{"choices":[{"message":{"content":"fixture response"}}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        assert_eq!(
            parse_local_response(response.as_bytes()).unwrap().content,
            "fixture response"
        );
    }
}
