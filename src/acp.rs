//! Agent Client Protocol (ACP) stdio adapter.
//!
//! The adapter speaks newline-delimited JSON-RPC 2.0 on a byte stream (normally stdin/stdout).
//! It owns the protocol lifecycle, durable sessions, content-block translation, and the client
//! interaction rounds the agent's tool loop cannot answer by itself: permission requests and
//! `clarify` elicitation.
//!
//! Wire invariants:
//! - one JSON object per line, UTF-8, no batch messages;
//! - a request has `id` + `method` and always receives exactly one response;
//! - a notification has `method` and never receives a response;
//! - server-initiated requests (`session/request_permission`, `elicitation/create`) carry an
//!   id from a separate counter; their responses are routed to the waiting turn, never treated
//!   as client requests;
//! - `initialize` runs once; a protocol-version mismatch and a duplicate initialize are typed
//!   errors;
//! - every prompt turn runs on the adapter's dispatch thread, so notifications and the prompt
//!   response are emitted in order.
//!
//! Approval is enforced at the tool boundary, not in the prompt parser: the adapter registers
//! every production tool behind a gate that asks the policy first, and a policy `Deny` or a
//! client refusal returns a tool error without invoking the production handler. `clarify` is
//! registered as an interactive tool whose handler drives the ACP elicitation round.
//!
//! Image prompts are accepted and validated, then flattened into the provider's text-only
//! conversation seam as a bounded data-URL attachment. The provider contract in this port has
//! no multimodal message slot, so this is explicit translation rather than a silent drop; an
//! unsupported block type is refused with a typed error.

use crate::agent::{Agent, AgentToolOptions, TurnEvent};
use crate::approval::{ApprovalMode, ApprovalPolicy, ApprovalRequest, ApprovalScope, Decision};
use crate::clarify;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{SessionMessage, SessionStore};
use crate::provider::{default_provider_registry, Provider, ProviderRoute};
use crate::tools::{
    CancelToken, DispatchOutcome, DispatchRequest, DispatchStatus, PropertySchema, Scope,
    ToolContext, ToolError, ToolErrorCode, ToolRegistry, ToolRuntime, ToolSchema, MAX_TOOL_TIMEOUT,
};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{Display, Formatter};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Current ACP protocol version understood by this adapter.
pub const PROTOCOL_VERSION: u64 = 1;
/// Agent name advertised in `initialize`.
pub const AGENT_NAME: &str = "hermes-agent";
/// Agent version advertised in `initialize`.
pub const AGENT_VERSION: &str = "1.1.1";
/// Environment variable consulted when no token is configured explicitly.
pub const AUTH_TOKEN_ENV: &str = "HERMES_ACP_TOKEN";
/// Stable auth-method id for the token method.
pub const AUTH_METHOD_ID: &str = "token";
/// Longest client interaction wait this adapter accepts (kept below the tool dispatch ceiling).
pub const MAX_CLIENT_WAIT: Duration = Duration::from_secs(240);
/// Default wait for one permission round.
pub const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(120);
/// Default wait for one elicitation round.
pub const DEFAULT_ELICITATION_TIMEOUT: Duration = Duration::from_secs(120);

const MAX_PROMPT_TEXT_BYTES: usize = 60 * 1024;
const MAX_IMAGE_BYTES: usize = 24 * 1024;
const MAX_TOOL_UPDATE_BYTES: usize = 16 * 1024;
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIFF_LINES: usize = 240;
const MAX_TITLE_CHARS: usize = 200;
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// ACP edit modes and the approval policy each one selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpMode {
    /// Read-only planning: every mutating tool is refused without a prompt.
    Plan,
    /// Ask before mutating tools.
    Default,
    /// Auto-allow tools the approval floors do not refuse.
    Yolo,
}

impl AcpMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Default => "default",
            Self::Yolo => "yolo",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "default" => Some(Self::Default),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }

    fn approval_mode(self) -> ApprovalMode {
        match self {
            Self::Plan => ApprovalMode::Deny,
            Self::Default => ApprovalMode::Ask,
            Self::Yolo => ApprovalMode::Allow,
        }
    }

    fn policy(self) -> ApprovalPolicy {
        let mut block = serde_yaml::Mapping::new();
        block.insert(
            serde_yaml::Value::String("mode".to_owned()),
            serde_yaml::Value::String(self.approval_mode().as_str().to_owned()),
        );
        // The mapping is built from a closed enum; the default (ask) is the safe fallback.
        ApprovalPolicy::from_config(&serde_yaml::Value::Mapping(block)).unwrap_or_default()
    }

    fn list() -> Value {
        json!([
            {"id": "plan", "name": "Plan", "description": "Read-only: mutating tools are refused."},
            {"id": "default", "name": "Default", "description": "Ask before mutating tools."},
            {"id": "yolo", "name": "Yolo", "description": "Auto-allow tools the approval floors do not refuse."},
        ])
    }

    fn state(self) -> Value {
        json!({"currentModeId": self.as_str(), "availableModes": Self::list()})
    }
}

/// Adapter tuning. The token is never echoed on the wire.
#[derive(Clone, Debug)]
pub struct AcpConfig {
    /// Expected authentication token. `None` falls back to [`AUTH_TOKEN_ENV`], then to no auth.
    pub token: Option<String>,
    /// How long one `session/request_permission` round may wait for the client.
    pub permission_timeout: Duration,
    /// How long one `elicitation/create` round may wait for the client.
    pub elicitation_timeout: Duration,
}

impl Default for AcpConfig {
    fn default() -> Self {
        let token = std::env::var(AUTH_TOKEN_ENV)
            .ok()
            .filter(|value| !value.is_empty());
        Self {
            token,
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
            elicitation_timeout: DEFAULT_ELICITATION_TIMEOUT,
        }
    }
}

impl AcpConfig {
    fn normalized(mut self) -> Result<Self, AcpError> {
        if self.permission_timeout.is_zero() || self.elicitation_timeout.is_zero() {
            return Err(AcpError::InvalidParams {
                message: "client interaction timeouts must be positive".to_owned(),
                kind: "invalid_timeout",
            });
        }
        self.permission_timeout = self.permission_timeout.min(MAX_CLIENT_WAIT);
        self.elicitation_timeout = self.elicitation_timeout.min(MAX_CLIENT_WAIT);
        Ok(self)
    }
}

/// Typed adapter failure. Each variant maps to one JSON-RPC code and one stable `data.kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpError {
    Parse(String),
    InvalidRequest(String),
    MethodNotFound(String),
    InvalidParams { message: String, kind: &'static str },
    Unauthorized(String),
    ProtocolVersion { expected: u64, received: u64 },
    AlreadyInitialized,
    Timeout { method: String },
    Cancelled,
    Closed,
    UnsupportedContentBlock(String),
    SessionNotFound(String),
    ClientError { method: String, message: String },
    Turn(String),
    Internal(String),
    Io(String),
}

impl AcpError {
    pub fn code(&self) -> i64 {
        match self {
            Self::Parse(_) => -32700,
            Self::InvalidRequest(_) => -32600,
            Self::MethodNotFound(_) => -32601,
            Self::InvalidParams { .. }
            | Self::UnsupportedContentBlock(_)
            | Self::SessionNotFound(_) => -32602,
            Self::Unauthorized(_) => -32001,
            Self::ProtocolVersion { .. } => -32002,
            Self::AlreadyInitialized => -32003,
            Self::Timeout { .. } => -32004,
            Self::Cancelled => -32005,
            Self::Closed => -32006,
            Self::ClientError { .. } | Self::Turn(_) | Self::Internal(_) | Self::Io(_) => -32603,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Parse(_) => "parse_error",
            Self::InvalidRequest(_) => "invalid_request",
            Self::MethodNotFound(_) => "method_not_found",
            Self::InvalidParams { kind, .. } => kind,
            Self::Unauthorized(_) => "unauthorized",
            Self::ProtocolVersion { .. } => "protocol_version_mismatch",
            Self::AlreadyInitialized => "already_initialized",
            Self::Timeout { .. } => "client_timeout",
            Self::Cancelled => "cancelled",
            Self::Closed => "closed",
            Self::UnsupportedContentBlock(_) => "unsupported_content_block",
            Self::SessionNotFound(_) => "session_not_found",
            Self::ClientError { .. } => "client_error",
            Self::Turn(_) => "turn_failed",
            Self::Internal(_) => "internal_error",
            Self::Io(_) => "io_error",
        }
    }

    fn data(&self) -> Value {
        match self {
            Self::InvalidParams { kind, .. } => json!({"kind": kind}),
            Self::UnsupportedContentBlock(block) => {
                json!({"kind": self.kind(), "blockType": block})
            }
            Self::ProtocolVersion { expected, received } => {
                json!({"kind": self.kind(), "expected": expected, "received": received})
            }
            Self::Timeout { method } => json!({"kind": self.kind(), "method": method}),
            Self::ClientError { method, .. } => json!({"kind": self.kind(), "method": method}),
            Self::MethodNotFound(method) => json!({"kind": self.kind(), "method": method}),
            Self::SessionNotFound(session) => json!({"kind": self.kind(), "sessionId": session}),
            _ => json!({"kind": self.kind()}),
        }
    }

    fn wire_error(&self) -> Value {
        json!({
            "code": self.code(),
            "message": self.to_string(),
            "data": self.data(),
        })
    }
}

impl Display for AcpError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(message) => write!(formatter, "parse error: {message}"),
            Self::InvalidRequest(message) => write!(formatter, "invalid request: {message}"),
            Self::MethodNotFound(method) => write!(formatter, "method not found: {method}"),
            Self::InvalidParams { message, .. } => write!(formatter, "invalid params: {message}"),
            Self::Unauthorized(message) => write!(formatter, "unauthorized: {message}"),
            Self::ProtocolVersion { expected, received } => write!(
                formatter,
                "unsupported ACP protocol version {received} (expected {expected})"
            ),
            Self::AlreadyInitialized => {
                write!(formatter, "initialize may only be called once")
            }
            Self::Timeout { method } => {
                write!(
                    formatter,
                    "client did not answer {method} before the deadline"
                )
            }
            Self::Cancelled => write!(formatter, "operation was cancelled"),
            Self::Closed => write!(formatter, "the client connection closed"),
            Self::UnsupportedContentBlock(kind) => {
                write!(formatter, "unsupported content block type '{kind}'")
            }
            Self::SessionNotFound(session) => write!(formatter, "session not found: {session}"),
            Self::ClientError { method, message } => {
                write!(formatter, "client rejected {method}: {message}")
            }
            Self::Turn(message) => write!(formatter, "turn failed: {message}"),
            Self::Internal(message) => write!(formatter, "internal error: {message}"),
            Self::Io(message) => write!(formatter, "io error: {message}"),
        }
    }
}

impl std::error::Error for AcpError {}

impl From<AppError> for AcpError {
    fn from(error: AppError) -> Self {
        match error {
            AppError::InvalidInput(message) => Self::InvalidParams {
                message,
                kind: "invalid_input",
            },
            AppError::Io(error) => Self::Io(error.to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<io::Error> for AcpError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<serde_json::Error> for AcpError {
    fn from(error: serde_json::Error) -> Self {
        Self::Internal(format!("json encoding failed: {error}"))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── Line transport ──────────────────────────────────────────────────────────

/// Blocking line source for the adapter's reader thread.
///
/// Implementations return `Ok(None)` at end of stream. The returned string may include a
/// trailing newline; the adapter trims it before parsing.
pub trait AcpLineReader: Send {
    fn read_line(&mut self) -> io::Result<Option<String>>;
}

/// Serialized line sink. Every call writes exactly one message and flushes it.
pub trait AcpLineWriter: Send {
    fn write_line(&mut self, line: &str) -> io::Result<()>;
}

/// Channel-backed reader used by in-process tests and embeddings.
pub struct ChannelReader {
    input: Receiver<String>,
}

impl AcpLineReader for ChannelReader {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        match self.input.recv() {
            Ok(line) => Ok(Some(line)),
            Err(_) => Ok(None),
        }
    }
}

/// Channel-backed writer used by in-process tests and embeddings.
pub struct ChannelWriter {
    output: Sender<String>,
}

impl AcpLineWriter for ChannelWriter {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.output
            .send(line.to_owned())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "ACP peer disconnected"))
    }
}

/// The client side of an in-process pipe pair.
pub struct AcpPeer {
    output: Sender<String>,
    input: Receiver<String>,
}

impl AcpPeer {
    /// Write one JSON value to the adapter.
    pub fn send(&mut self, value: &Value) -> Result<(), AcpError> {
        let line = serde_json::to_string(value)?;
        self.output.send(line).map_err(|_| AcpError::Closed)
    }

    /// Write one raw line to the adapter.
    pub fn send_line(&mut self, line: impl Into<String>) -> Result<(), AcpError> {
        self.output.send(line.into()).map_err(|_| AcpError::Closed)
    }

    /// Read one raw line, or `None` when the adapter exited or the wait elapsed.
    pub fn recv_line(&mut self, timeout: Duration) -> Option<String> {
        self.input.recv_timeout(timeout).ok()
    }

    /// Read and parse one message, or `None` on exit/timeout.
    pub fn recv(&mut self, timeout: Duration) -> Option<Value> {
        let line = self.recv_line(timeout)?;
        serde_json::from_str(&line).ok()
    }

    /// Send one request and return its id.
    pub fn send_request(&mut self, id: u64, method: &str, params: Value) -> Result<(), AcpError> {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
    }

    /// Send one notification.
    pub fn send_notification(&mut self, method: &str, params: Value) -> Result<(), AcpError> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Answer a server-initiated request.
    pub fn send_response(&mut self, id: Value, result: Value) -> Result<(), AcpError> {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    /// Answer a server-initiated request with an error object.
    pub fn send_error_response(
        &mut self,
        id: Value,
        code: i64,
        message: &str,
    ) -> Result<(), AcpError> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }))
    }
}

/// Create a connected client/server pipe pair. The server ends implement [`AcpLineReader`] and
/// [`AcpLineWriter`]; the returned [`AcpPeer`] is the editor side.
pub fn channel_pair() -> (AcpPeer, ChannelReader, ChannelWriter) {
    let (client_to_server, reader) = mpsc::channel();
    let (writer, server_to_client) = mpsc::channel();
    (
        AcpPeer {
            output: client_to_server,
            input: server_to_client,
        },
        ChannelReader { input: reader },
        ChannelWriter { output: writer },
    )
}

struct StdioReader {
    input: io::BufReader<io::Stdin>,
}

impl AcpLineReader for StdioReader {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        let mut bytes = Vec::new();
        let read = self.input.read_until(b'\n', &mut bytes)?;
        if read == 0 {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

struct StdioWriter {
    output: io::Stdout,
}

impl AcpLineWriter for StdioWriter {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.output.write_all(line.as_bytes())?;
        self.output.write_all(b"\n")?;
        self.output.flush()
    }
}

// ── Server-to-client request routing ────────────────────────────────────────

struct ResponseRegistry {
    pending: Mutex<HashMap<u64, Value>>,
    wake: Condvar,
    closed: AtomicBool,
}

impl ResponseRegistry {
    fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn complete(&self, id: u64, value: Value) {
        lock(&self.pending).insert(id, value);
        self.wake.notify_all();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    fn take(
        &self,
        id: u64,
        method: &str,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, AcpError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = lock(&self.pending).remove(&id) {
                return Ok(value);
            }
            if self.closed.load(Ordering::SeqCst) {
                return Err(AcpError::Closed);
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                lock(&self.pending).remove(&id);
                return Err(AcpError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                lock(&self.pending).remove(&id);
                return Err(AcpError::Timeout {
                    method: method.to_owned(),
                });
            }
            let wait = deadline.saturating_duration_since(now).min(WAIT_SLICE);
            let pending = lock(&self.pending);
            let _ = self
                .wake
                .wait_timeout(pending, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct ClientWriter<W: AcpLineWriter> {
    output: Arc<Mutex<W>>,
    responses: Arc<ResponseRegistry>,
    next_id: Arc<AtomicU64>,
}

impl<W: AcpLineWriter> Clone for ClientWriter<W> {
    fn clone(&self) -> Self {
        Self {
            output: self.output.clone(),
            responses: self.responses.clone(),
            next_id: self.next_id.clone(),
        }
    }
}

impl<W: AcpLineWriter> ClientWriter<W> {
    fn new(output: W, responses: Arc<ResponseRegistry>) -> Self {
        Self {
            output: Arc::new(Mutex::new(output)),
            responses,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    fn send(&self, value: &Value) -> Result<(), AcpError> {
        let line = serde_json::to_string(value)?;
        lock(&self.output).write_line(&line).map_err(AcpError::from)
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), AcpError> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let response = self.responses.take(id, method, timeout, cancel)?;
        if let Some(error) = response.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("client returned an error without a message");
            return Err(AcpError::ClientError {
                method: method.to_owned(),
                message: message.to_owned(),
            });
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }
}

enum Inbound {
    Message(Value),
    ParseError(String),
}

fn read_loop<R: AcpLineReader>(
    mut reader: R,
    sender: Sender<Inbound>,
    active: Arc<Mutex<HashMap<String, CancelToken>>>,
    responses: Arc<ResponseRegistry>,
) {
    loop {
        let line = match reader.read_line() {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => break,
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > MAX_LINE_BYTES {
            if sender
                .send(Inbound::ParseError(format!(
                    "message exceeds the {MAX_LINE_BYTES} byte line cap"
                )))
                .is_err()
            {
                break;
            }
            continue;
        }
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(error) => {
                if sender.send(Inbound::ParseError(error.to_string())).is_err() {
                    break;
                }
                continue;
            }
        };
        let method = value.get("method").and_then(Value::as_str);
        if method.is_none() {
            if let Some(id) = value.get("id").and_then(json_id) {
                responses.complete(id, value);
                continue;
            }
        }
        if method == Some("session/cancel") && value.get("id").is_none() {
            if let Some(session) = value
                .get("params")
                .and_then(|params| params.get("sessionId"))
                .and_then(Value::as_str)
            {
                if let Some(token) = lock(&active).get(session) {
                    token.cancel();
                }
            }
            continue;
        }
        if sender.send(Inbound::Message(value)).is_err() {
            break;
        }
    }
    responses.close();
}

fn json_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

// ── Content blocks ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
enum ContentBlock {
    Text(String),
    Image {
        data: String,
        mime_type: String,
    },
    ToolCall {
        id: String,
        title: String,
        status: String,
        text: String,
    },
}

fn parse_prompt_blocks(prompt: &Value) -> Result<Vec<ContentBlock>, AcpError> {
    let items = prompt.as_array().ok_or(AcpError::InvalidParams {
        message: "prompt must be an array of content blocks".to_owned(),
        kind: "invalid_prompt",
    })?;
    if items.is_empty() {
        return Err(AcpError::InvalidParams {
            message: "prompt must contain at least one content block".to_owned(),
            kind: "invalid_prompt",
        });
    }
    let mut blocks = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .ok_or(AcpError::InvalidParams {
                message: format!("prompt[{index}] is missing a string type"),
                kind: "invalid_prompt",
            })?;
        match kind {
            "text" => {
                let text =
                    item.get("text")
                        .and_then(Value::as_str)
                        .ok_or(AcpError::InvalidParams {
                            message: format!("prompt[{index}].text must be a string"),
                            kind: "invalid_prompt",
                        })?;
                blocks.push(ContentBlock::Text(text.to_owned()));
            }
            "image" => {
                let data =
                    item.get("data")
                        .and_then(Value::as_str)
                        .ok_or(AcpError::InvalidParams {
                            message: format!("prompt[{index}].data must be a base64 string"),
                            kind: "invalid_image",
                        })?;
                let mime_type = item.get("mimeType").and_then(Value::as_str).ok_or(
                    AcpError::InvalidParams {
                        message: format!("prompt[{index}].mimeType must be a string"),
                        kind: "invalid_image",
                    },
                )?;
                if !mime_type.to_ascii_lowercase().starts_with("image/") {
                    return Err(AcpError::InvalidParams {
                        message: format!("prompt[{index}].mimeType must be an image MIME type"),
                        kind: "invalid_image",
                    });
                }
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| AcpError::InvalidParams {
                        message: format!("prompt[{index}].data is not valid base64"),
                        kind: "invalid_image",
                    })?;
                if decoded.len() > MAX_IMAGE_BYTES {
                    return Err(AcpError::InvalidParams {
                        message: format!(
                            "prompt[{index}] image is {} bytes, above the {} byte cap",
                            decoded.len(),
                            MAX_IMAGE_BYTES
                        ),
                        kind: "image_too_large",
                    });
                }
                blocks.push(ContentBlock::Image {
                    data: data.to_owned(),
                    mime_type: mime_type.to_owned(),
                });
            }
            "tool_call" => {
                let id = item
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("tool-call")
                    .to_owned();
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool call")
                    .to_owned();
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_owned();
                let text = content_blocks_text(item.get("content"));
                blocks.push(ContentBlock::ToolCall {
                    id,
                    title,
                    status,
                    text,
                });
            }
            other => return Err(AcpError::UnsupportedContentBlock(other.to_owned())),
        }
    }
    Ok(blocks)
}

fn content_blocks_text(content: Option<&Value>) -> String {
    let mut parts = Vec::new();
    if let Some(items) = content.and_then(Value::as_array) {
        for item in items {
            let block = item.get("content").unwrap_or(item);
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
                }
            }
        }
    }
    parts.join("\n")
}

fn flatten_prompt(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text(text) => parts.push(text.clone()),
            ContentBlock::Image { data, mime_type } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0);
                parts.push(format!(
                    "[Attached image: {mime_type}, {bytes} bytes]\ndata:{mime_type};base64,{data}"
                ));
            }
            ContentBlock::ToolCall {
                id,
                title,
                status,
                text,
            } => {
                let mut rendered = format!("[Tool call {id}: {title} ({status})]");
                if !text.is_empty() {
                    rendered.push('\n');
                    rendered.push_str(text);
                }
                parts.push(rendered);
            }
        }
    }
    parts.join("\n\n")
}

fn text_content(text: impl Into<String>) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text.into()}})
}

fn bound_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &text[..end])
}

// ── Approval gate and gated tool runtime ────────────────────────────────────

const READ_ONLY_TOOLS: &[&str] = &[
    "a2a_discover",
    "a2a_history",
    "a2a_list",
    "clarify",
    "jina_extract",
    "kanban_attachments",
    "kanban_list",
    "kanban_show",
    "mobile_alarms_list",
    "mobile_calendar_events",
    "mobile_contacts_search",
    "mobile_devices",
    "mobile_health_summary",
    "mobile_location",
    "mobile_reminders_list",
    "port_probe_big",
    "port_probe_echo",
    "port_probe_fail",
    "port_probe_panic",
    "port_probe_secret",
    "port_probe_slow",
    "read_file",
    "read_terminal",
    "read_window_below",
    "search_files",
    "session_search",
    "skill_view",
    "skills_list",
    "video_analyze",
    "vision_analyze",
    "web_extract",
    "web_search",
];

const FILESYSTEM_TOOLS: &[&str] = &["patch", "read_file", "search_files", "write_file"];

fn tool_mutates(name: &str) -> bool {
    !READ_ONLY_TOOLS.contains(&name)
}

fn tool_command<'a>(name: &str, arguments: &'a Value) -> Option<&'a str> {
    if name == "terminal" {
        arguments.get("command").and_then(Value::as_str)
    } else {
        None
    }
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "terminal" | "execute_code" | "process_manage" => "execute",
        "write_file" | "patch" => "edit",
        "read_file" | "search_files" => "read",
        _ => "other",
    }
}

fn tool_title(name: &str, arguments: &Value) -> String {
    let detail = tool_command(name, arguments)
        .map(|command| format!("$ {command}"))
        .or_else(|| {
            arguments
                .get("path")
                .and_then(Value::as_str)
                .map(|path| format!("{name} {path}"))
        })
        .or_else(|| {
            arguments
                .get("question")
                .and_then(Value::as_str)
                .map(|question| question.to_owned())
        })
        .unwrap_or_else(|| name.to_owned());
    bound_text(&detail, MAX_TITLE_CHARS)
}

fn edit_diff(name: &str, arguments: &Value) -> Option<String> {
    let path = arguments.get("path").and_then(Value::as_str)?;
    match name {
        "write_file" => {
            let content = arguments.get("content").and_then(Value::as_str)?;
            Some(write_file_diff(path, content))
        }
        "patch" => {
            let old = arguments.get("old_string").and_then(Value::as_str)?;
            let new = arguments.get("new_string").and_then(Value::as_str)?;
            Some(patch_diff(path, old, new))
        }
        _ => None,
    }
}

fn write_file_diff(path: &str, content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let shown = lines.len().min(MAX_DIFF_LINES);
    let mut out = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in &lines[..shown] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if shown < lines.len() {
        out.push_str(&format!(
            "… {} more line(s) not shown\n",
            lines.len() - shown
        ));
    }
    bound_text(&out, MAX_TOOL_UPDATE_BYTES)
}

fn patch_diff(path: &str, old: &str, new: &str) -> String {
    let mut out = format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n");
    for line in old.lines().take(MAX_DIFF_LINES) {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new.lines().take(MAX_DIFF_LINES) {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    bound_text(&out, MAX_TOOL_UPDATE_BYTES)
}

fn tool_call_update(id: &str, name: &str, arguments: &Value, status: &str) -> Value {
    let body = edit_diff(name, arguments).unwrap_or_else(|| {
        if let Some(command) = tool_command(name, arguments) {
            format!("$ {command}")
        } else {
            bound_text(&serde_json::to_string(arguments).unwrap_or_default(), 2048)
        }
    });
    json!({
        "toolCallId": id,
        "title": tool_title(name, arguments),
        "kind": tool_kind(name),
        "status": status,
        "content": [text_content(body)],
        "rawInput": arguments,
    })
}

struct Gate<W: AcpLineWriter + 'static> {
    client: ClientWriter<W>,
    profile_runtime: ToolRuntime,
    workspace_runtimes: Mutex<HashMap<PathBuf, ToolRuntime>>,
    workspaces: Mutex<HashMap<String, PathBuf>>,
    modes: Mutex<HashMap<String, AcpMode>>,
    current_session: Mutex<Option<String>>,
    active: Arc<Mutex<HashMap<String, CancelToken>>>,
    fault: Mutex<Option<AcpError>>,
    config: AcpConfig,
    supports_elicitation: AtomicBool,
    permission_seq: AtomicU64,
}

impl<W: AcpLineWriter + 'static> Gate<W> {
    fn new(
        client: ClientWriter<W>,
        profile_runtime: ToolRuntime,
        config: AcpConfig,
        active: Arc<Mutex<HashMap<String, CancelToken>>>,
    ) -> Self {
        Self {
            client,
            profile_runtime,
            workspace_runtimes: Mutex::new(HashMap::new()),
            workspaces: Mutex::new(HashMap::new()),
            modes: Mutex::new(HashMap::new()),
            current_session: Mutex::new(None),
            active,
            fault: Mutex::new(None),
            config,
            supports_elicitation: AtomicBool::new(false),
            permission_seq: AtomicU64::new(1),
        }
    }

    fn set_mode(&self, session: &str, mode: AcpMode) {
        lock(&self.modes).insert(session.to_owned(), mode);
    }

    fn enter_turn(&self, session: &str) {
        *lock(&self.current_session) = Some(session.to_owned());
    }

    fn leave_turn(&self) {
        *lock(&self.current_session) = None;
    }

    /// The tool dispatch seam does not carry the session id, so the adapter records the one
    /// authoritative in-flight turn. A context-bound session (when a caller supplies one) wins.
    fn session_for(&self, context: &ToolContext) -> String {
        context
            .session_key()
            .map(str::to_owned)
            .or_else(|| lock(&self.current_session).clone())
            .unwrap_or_default()
    }

    fn set_workspace(&self, session: &str, cwd: Option<PathBuf>) {
        let mut workspaces = lock(&self.workspaces);
        match cwd {
            Some(path) => {
                workspaces.insert(session.to_owned(), path);
            }
            None => {
                workspaces.remove(session);
            }
        }
    }

    fn mode(&self, session: &str) -> AcpMode {
        lock(&self.modes)
            .get(session)
            .copied()
            .unwrap_or(AcpMode::Default)
    }

    fn policy(&self, session: &str) -> ApprovalPolicy {
        self.mode(session).policy()
    }

    fn runtime_for(&self, tool: &str, session: &str) -> ToolRuntime {
        if FILESYSTEM_TOOLS.contains(&tool) {
            if let Some(cwd) = lock(&self.workspaces).get(session).cloned() {
                let mut runtimes = lock(&self.workspace_runtimes);
                return runtimes
                    .entry(cwd.clone())
                    .or_insert_with(|| ToolRuntime::production_with_workspace(cwd))
                    .clone();
            }
        }
        self.profile_runtime.clone()
    }

    fn take_fault(&self) -> Option<AcpError> {
        lock(&self.fault).take()
    }

    fn raise(&self, session: &str, error: AcpError) -> ToolError {
        let cancelled = matches!(error, AcpError::Cancelled);
        if !cancelled {
            let mut fault = lock(&self.fault);
            if fault.is_none() {
                *fault = Some(error.clone());
            }
        }
        if let Some(token) = lock(&self.active).get(session) {
            token.cancel();
        }
        if cancelled {
            ToolError::new(ToolErrorCode::Cancelled, "permission request cancelled")
        } else {
            ToolError::handler(format!("client interaction failed: {error}"))
        }
    }

    fn authorize(
        &self,
        session: &str,
        tool: &str,
        arguments: &Value,
        cancel: &CancelToken,
    ) -> Result<(), ToolError> {
        let policy = self.policy(session);
        let decision = policy.decide(&ApprovalRequest {
            tool,
            arguments,
            scope: ApprovalScope::Local,
            write: tool_mutates(tool),
            command: tool_command(tool, arguments),
        });
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny { reason } => {
                Err(ToolError::handler(format!("Permission denied: {reason}")))
            }
            Decision::Ask { prompt } => {
                if self.ask_permission(session, tool, arguments, &prompt, cancel)? {
                    Ok(())
                } else {
                    Err(ToolError::handler(format!(
                        "Permission denied by the client: {prompt}"
                    )))
                }
            }
        }
    }

    fn ask_permission(
        &self,
        session: &str,
        tool: &str,
        arguments: &Value,
        prompt: &str,
        cancel: &CancelToken,
    ) -> Result<bool, ToolError> {
        let request_id = self.permission_seq.fetch_add(1, Ordering::SeqCst);
        let call_id = format!("perm-check-{request_id}");
        let body = edit_diff(tool, arguments).unwrap_or_else(|| prompt.to_owned());
        let params = json!({
            "sessionId": session,
            "toolCall": {
                "toolCallId": call_id,
                "title": tool_title(tool, arguments),
                "kind": tool_kind(tool),
                "status": "pending",
                "content": [text_content(body)],
                "rawInput": arguments,
            },
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
            ],
        });
        let response = self.client.request(
            "session/request_permission",
            params,
            self.config.permission_timeout,
            Some(cancel),
        );
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let _ = self.client.notify(
                    "session/update",
                    json!({
                        "sessionId": session,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id,
                            "status": "failed",
                        },
                    }),
                );
                return Err(self.raise(session, error));
            }
        };
        let allowed = permission_allowed(&response);
        let _ = self.client.notify(
            "session/update",
            json!({
                "sessionId": session,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call_id,
                    "status": if allowed { "completed" } else { "failed" },
                },
            }),
        );
        Ok(allowed)
    }

    fn ask_clarify(
        &self,
        session: &str,
        questions: &[clarify::NormalizedQuestion],
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        if self.supports_elicitation.load(Ordering::SeqCst) {
            self.ask_clarify_form(session, questions, cancel)
        } else {
            self.ask_clarify_permission(session, questions, cancel)
        }
    }

    fn ask_clarify_form(
        &self,
        session: &str,
        questions: &[clarify::NormalizedQuestion],
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for question in questions {
            let schema = match &question.choices_offered {
                Some(choices) if question.multi_select => json!({
                    "type": "array",
                    "title": question.question,
                    "items": {"type": "string", "enum": choices},
                }),
                Some(choices) => json!({
                    "type": "string",
                    "title": question.question,
                    "enum": choices,
                }),
                None => json!({"type": "string", "title": question.question}),
            };
            properties.insert(question.qid.clone(), schema);
            required.push(Value::String(question.qid.clone()));
        }
        let message = questions
            .iter()
            .map(|question| question.question.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let params = json!({
            "sessionId": session,
            "mode": "form",
            "message": message,
            "requestedSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
            },
        });
        let response = self
            .client
            .request(
                "elicitation/create",
                params,
                self.config.elicitation_timeout,
                Some(cancel),
            )
            .map_err(|error| self.raise(session, error))?;
        let action = response
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                self.raise(
                    session,
                    AcpError::ClientError {
                        method: "elicitation/create".to_owned(),
                        message: "response is missing a string action".to_owned(),
                    },
                )
            })?;
        if action != "accept" {
            return Ok(json!({"answers": {}, "outcome": "cancelled"}));
        }
        let content = response
            .get("content")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let known: HashMap<&str, &str> = questions
            .iter()
            .map(|question| (question.qid.as_str(), question.question.as_str()))
            .collect();
        let mut answers = Map::new();
        for (key, value) in content {
            if known.contains_key(key.as_str()) {
                answers.insert(key, value);
            }
        }
        Ok(json!({"answers": answers, "outcome": "submitted"}))
    }

    fn ask_clarify_permission(
        &self,
        session: &str,
        questions: &[clarify::NormalizedQuestion],
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        let mut answers = Map::new();
        let mut answered = false;
        for question in questions {
            let request_id = self.permission_seq.fetch_add(1, Ordering::SeqCst);
            let call_id = format!("clarify-{request_id}");
            let mut options = Vec::new();
            if let Some(choices) = &question.choices_offered {
                for (index, choice) in choices.iter().enumerate() {
                    options.push(json!({
                        "optionId": format!("choice-{index}"),
                        "name": choice,
                        "kind": "allow_once",
                    }));
                }
            }
            options.push(json!({"optionId": "skip", "name": "Skip", "kind": "reject_once"}));
            let params = json!({
                "sessionId": session,
                "toolCall": {
                    "toolCallId": call_id,
                    "title": question.question,
                    "kind": "other",
                    "status": "pending",
                    "content": [text_content(question.question.clone())],
                    "rawInput": {
                        "question": question.question.clone(),
                        "choices": question.choices_offered.clone(),
                    },
                },
                "options": options,
            });
            let response = self
                .client
                .request(
                    "session/request_permission",
                    params,
                    self.config.elicitation_timeout,
                    Some(cancel),
                )
                .map_err(|error| self.raise(session, error))?;
            let option = permission_option(&response);
            if let Some(option) = option {
                if let Some(index) = option
                    .strip_prefix("choice-")
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    if let Some(choice) = question
                        .choices_offered
                        .as_ref()
                        .and_then(|choices| choices.get(index))
                    {
                        answers.insert(question.qid.clone(), Value::String(choice.clone()));
                        answered = true;
                    }
                }
            }
        }
        let outcome = if answered { "submitted" } else { "cancelled" };
        Ok(json!({"answers": answers, "outcome": outcome}))
    }

    fn run_clarify(
        &self,
        session: &str,
        arguments: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        let normalized = clarify::normalize_arguments(arguments)
            .map_err(|error| ToolError::invalid_argument(error.message()))?;
        let reply = self.ask_clarify(session, &normalized, cancel)?;
        let text = clarify::result(&normalized, &reply)
            .map_err(|error| ToolError::handler(error.message()))?;
        serde_json::from_str(&text).map_err(|_| {
            ToolError::new(
                ToolErrorCode::Internal,
                "clarify result could not be encoded",
            )
        })
    }
}

fn permission_option(response: &Value) -> Option<String> {
    let outcome = response.get("outcome")?;
    if let Some(outcome) = outcome.as_object() {
        if outcome.get("outcome").and_then(Value::as_str) == Some("selected") {
            return outcome
                .get("optionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        return None;
    }
    if outcome.as_str() == Some("selected") {
        return response
            .get("optionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    None
}

fn permission_allowed(response: &Value) -> bool {
    match permission_option(response).as_deref() {
        Some("allow_once" | "allow_session" | "allow_always") => true,
        _ => false,
    }
}

fn run_gated_tool<W: AcpLineWriter + 'static>(
    gate: &Gate<W>,
    tool: &str,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let session = gate.session_for(context);
    let cancel = context.cancel_token();
    gate.authorize(&session, tool, arguments, &cancel)?;
    let raw = serde_json::to_string(arguments).map_err(|_| {
        ToolError::new(
            ToolErrorCode::Internal,
            "tool arguments could not be encoded",
        )
    })?;
    let mut request = DispatchRequest::new(tool, &raw).cancel(cancel);
    if !session.is_empty() {
        request = request.session(session.clone());
    }
    let remaining = context.remaining();
    if remaining.is_zero() {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "tool invocation has no remaining deadline",
        ));
    }
    request = request.timeout(remaining);
    let outcome = gate.runtime_for(tool, &session).dispatch(request);
    outcome_to_tool_result(outcome)
}

fn outcome_to_tool_result(outcome: DispatchOutcome) -> Result<Value, ToolError> {
    if outcome.status == DispatchStatus::Ok {
        return Ok(match serde_json::from_str(&outcome.content) {
            Ok(value) => value,
            Err(_) => Value::String(outcome.content),
        });
    }
    let content = outcome.content;
    let message = serde_json::from_str::<Value>(&content)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(content);
    Err(ToolError::new(
        outcome.code.unwrap_or(ToolErrorCode::HandlerError),
        message,
    ))
}

fn gated_runtime<W: AcpLineWriter + 'static>(
    base: ToolRuntime,
    gate: Arc<Gate<W>>,
) -> Result<ToolRuntime, AcpError> {
    let mut registry = ToolRegistry::new();
    let names: Vec<String> = base.registry().names().map(str::to_owned).collect();
    for name in names {
        let tool = base
            .registry()
            .get(&name)
            .ok_or_else(|| AcpError::Internal(format!("registered tool {name} disappeared")))?;
        if tool.is_interactive() {
            return Err(AcpError::Internal(format!(
                "interactive tool '{name}' needs an explicit ACP handler"
            )));
        }
        let scopes: Vec<Scope> = tool.allowed_scopes().iter().copied().collect();
        let gate = gate.clone();
        let tool_name = name.clone();
        registry
            .register(
                &name,
                tool.description(),
                tool.schema().clone(),
                &scopes,
                move |context, arguments| run_gated_tool(&gate, &tool_name, context, arguments),
            )
            .map_err(|error| AcpError::Internal(format!("register {name}: {error:?}")))?;
    }
    let clarify_schema = ToolSchema::new()
        .property("questions", PropertySchema::json_array())
        .require("questions");
    let clarify_gate = gate.clone();
    registry
        .register_interactive_with_definition(
            "clarify",
            clarify::description(),
            clarify_schema,
            &[Scope::Local],
            clarify::definition(),
            move |context, arguments| {
                let session = clarify_gate.session_for(context);
                clarify_gate.run_clarify(&session, arguments, &context.cancel_token())
            },
        )
        .map_err(|error| AcpError::Internal(format!("register clarify: {error:?}")))?;

    let runtime = ToolRuntime::from_registry_with_limits(registry, base.limits())
        .map_err(|error| AcpError::Internal(format!("tool runtime: {error:?}")))?;
    let runtime = match &gate.config.token {
        Some(token) if !token.is_empty() => runtime.with_secret_value(token.clone()),
        _ => runtime,
    };
    Ok(runtime)
}

// ── Session state ───────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct SessionState {
    id: String,
    mode: AcpMode,
    cwd: Option<PathBuf>,
}

struct ActiveTurn {
    active: Arc<Mutex<HashMap<String, CancelToken>>>,
    session: String,
}

impl ActiveTurn {
    fn register(
        active: Arc<Mutex<HashMap<String, CancelToken>>>,
        session: String,
        token: CancelToken,
    ) -> Self {
        lock(&active).insert(session.clone(), token);
        Self { active, session }
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        lock(&self.active).remove(&self.session);
    }
}

struct ProtocolState {
    initialized: bool,
    running: bool,
    supports_elicitation: bool,
}

// ── Adapter ─────────────────────────────────────────────────────────────────

/// Stdio ACP adapter over one profile home and provider route.
pub struct AcpAdapter {
    home: ProfileHome,
    route: ProviderRoute,
    config: AcpConfig,
    provider: Option<Box<dyn Provider + Send + Sync>>,
}

impl AcpAdapter {
    /// Build an adapter. Graph and session storage are opened by [`Self::serve`].
    pub fn new(
        home: ProfileHome,
        route: ProviderRoute,
        config: AcpConfig,
    ) -> Result<Self, AcpError> {
        Ok(Self {
            home,
            route,
            config: config.normalized()?,
            provider: None,
        })
    }

    /// Use an explicit provider instead of resolving the route through the production registry.
    pub fn with_provider(mut self, provider: Box<dyn Provider + Send + Sync>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Serve the protocol on stdin/stdout until `shutdown`, `exit`, or EOF.
    pub fn serve_stdio(&mut self) -> Result<(), AcpError> {
        self.serve(
            StdioReader {
                input: io::BufReader::new(io::stdin()),
            },
            StdioWriter {
                output: io::stdout(),
            },
        )
    }

    /// Serve the protocol over an explicit line reader/writer pair.
    pub fn serve<R, W>(&mut self, reader: R, writer: W) -> Result<(), AcpError>
    where
        R: AcpLineReader + 'static,
        W: AcpLineWriter + 'static,
    {
        let store = SessionStore::open(&self.home)?;
        let profile_runtime = ToolRuntime::production_for_home(self.home.clone());
        let responses = Arc::new(ResponseRegistry::new());
        let active = Arc::new(Mutex::new(HashMap::new()));
        let client = ClientWriter::new(writer, responses.clone());
        let gate = Arc::new(Gate::new(
            client.clone(),
            profile_runtime.clone(),
            self.config.clone(),
            active.clone(),
        ));
        let tools = gated_runtime(profile_runtime, gate.clone())?;
        let agent = Agent::open_with_registry_and_tools(
            self.home.clone(),
            self.route.clone(),
            default_provider_registry(),
            tools.clone(),
        )?;

        let (inbound, incoming) = mpsc::channel();
        let reader_active = active.clone();
        let reader_responses = responses.clone();
        thread::Builder::new()
            .name("hermes-acp-reader".to_owned())
            .spawn(move || read_loop(reader, inbound, reader_active, reader_responses))
            .map_err(|error| AcpError::Internal(format!("ACP reader thread: {error}")))?;

        let provider: Option<&dyn Provider> = self
            .provider
            .as_deref()
            .map(|provider| provider as &dyn Provider);
        let mut server = Server {
            config: self.config.clone(),
            store,
            agent,
            tools,
            client,
            gate,
            active,
            sessions: BTreeMap::new(),
            state: ProtocolState {
                initialized: false,
                running: true,
                supports_elicitation: false,
            },
            provider,
            route: self.route.clone(),
            profile: self.home.name.clone(),
        };

        while server.state.running {
            match incoming.recv() {
                Ok(Inbound::Message(message)) => {
                    if !server.handle(message)? {
                        break;
                    }
                }
                Ok(Inbound::ParseError(message)) => {
                    server.send_error(Value::Null, AcpError::Parse(message))?;
                }
                Err(_) => break,
            }
        }
        responses.close();
        Ok(())
    }
}

struct Server<'a, W: AcpLineWriter + 'static> {
    config: AcpConfig,
    store: SessionStore,
    agent: Agent,
    tools: ToolRuntime,
    client: ClientWriter<W>,
    gate: Arc<Gate<W>>,
    active: Arc<Mutex<HashMap<String, CancelToken>>>,
    sessions: BTreeMap<String, SessionState>,
    state: ProtocolState,
    provider: Option<&'a dyn Provider>,
    route: ProviderRoute,
    profile: String,
}

impl<W: AcpLineWriter + 'static> Server<'_, W> {
    fn handle(&mut self, message: Value) -> Result<bool, AcpError> {
        if !message.is_object() || message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            self.send_error(
                Value::Null,
                AcpError::InvalidRequest("message must be a JSON-RPC 2.0 object".to_owned()),
            )?;
            return Ok(true);
        }
        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method.to_owned(),
            None => {
                self.send_error(
                    message.get("id").cloned().unwrap_or(Value::Null),
                    AcpError::InvalidRequest("request is missing a string method".to_owned()),
                )?;
                return Ok(true);
            }
        };
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match id {
            Some(id) => {
                let result = self.dispatch_request(&method, &params);
                let stop = method == "shutdown" && result.is_ok();
                match result {
                    Ok(result) => self.send_result(id, result)?,
                    Err(error) => self.send_error(id, error)?,
                }
                if stop {
                    self.state.running = false;
                }
            }
            None => {
                self.dispatch_notification(&method, &params)?;
            }
        }
        Ok(self.state.running)
    }

    fn dispatch_notification(&mut self, method: &str, params: &Value) -> Result<(), AcpError> {
        match method {
            "session/cancel" => {
                if let Some(session) = params.get("sessionId").and_then(Value::as_str) {
                    if let Some(token) = lock(&self.active).get(session) {
                        token.cancel();
                    }
                }
                Ok(())
            }
            "exit" => {
                self.state.running = false;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn dispatch_request(&mut self, method: &str, params: &Value) -> Result<Value, AcpError> {
        if method == "initialize" {
            return self.initialize(params);
        }
        if !self.state.initialized {
            return Err(AcpError::InvalidRequest(
                "initialize must be called before any other method".to_owned(),
            ));
        }
        if !(params.is_null() || params.is_object()) {
            return Err(AcpError::InvalidParams {
                message: "params must be an object".to_owned(),
                kind: "invalid_params",
            });
        }
        match method {
            "authenticate" => self.authenticate(params),
            "shutdown" => Ok(Value::Null),
            "session/new" => self.new_session(params),
            "session/load" => self.load_session(params),
            "session/prompt" => self.prompt(params),
            "session/cancel" => {
                let session = require_string(params, "sessionId", "invalid_session")?;
                if let Some(token) = lock(&self.active).get(&session) {
                    token.cancel();
                }
                Ok(Value::Null)
            }
            "session/available_commands" => self.available_commands(),
            "session/set_mode" => self.set_mode(params),
            other => Err(AcpError::MethodNotFound(other.to_owned())),
        }
    }

    fn initialize(&mut self, params: &Value) -> Result<Value, AcpError> {
        if self.state.initialized {
            return Err(AcpError::AlreadyInitialized);
        }
        if !(params.is_null() || params.is_object()) {
            return Err(AcpError::InvalidParams {
                message: "initialize params must be an object".to_owned(),
                kind: "invalid_params",
            });
        }
        let received = params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(PROTOCOL_VERSION);
        if received != PROTOCOL_VERSION {
            return Err(AcpError::ProtocolVersion {
                expected: PROTOCOL_VERSION,
                received,
            });
        }
        self.state.supports_elicitation = supports_form_elicitation(params);
        self.gate
            .supports_elicitation
            .store(self.state.supports_elicitation, Ordering::SeqCst);
        self.state.initialized = true;
        let auth_methods = match &self.config.token {
            Some(token) if !token.is_empty() => json!([{
                "id": AUTH_METHOD_ID,
                "name": "Hermes ACP token",
                "description": "Authenticate with the token from HERMES_ACP_TOKEN or the adapter configuration.",
            }]),
            _ => json!([]),
        };
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentInfo": {"name": AGENT_NAME, "version": AGENT_VERSION},
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": false},
                "sessionCapabilities": {"resume": {}, "list": {}},
                "mcpCapabilities": {"stdio": false, "http": false, "sse": false},
            },
            "authMethods": auth_methods,
        }))
    }

    fn authenticate(&mut self, params: &Value) -> Result<Value, AcpError> {
        let method =
            params
                .get("methodId")
                .and_then(Value::as_str)
                .ok_or(AcpError::InvalidParams {
                    message: "authenticate requires a string methodId".to_owned(),
                    kind: "invalid_auth",
                })?;
        if method != AUTH_METHOD_ID {
            return Err(AcpError::Unauthorized(
                "unknown authentication method".to_owned(),
            ));
        }
        let expected = self
            .config
            .token
            .as_deref()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| AcpError::Unauthorized("authentication is not configured".to_owned()))?;
        let supplied = params
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::Unauthorized("authentication failed".to_owned()))?;
        if !secure_eq(supplied, expected) {
            return Err(AcpError::Unauthorized("authentication failed".to_owned()));
        }
        Ok(json!({"authenticated": true, "methodId": AUTH_METHOD_ID}))
    }

    fn new_session(&mut self, params: &Value) -> Result<Value, AcpError> {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from);
        let title = cwd
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty());
        let session = self
            .store
            .create_session(&self.profile, &self.route.model, title)?;
        let state = SessionState {
            id: session.clone(),
            mode: AcpMode::Default,
            cwd,
        };
        self.install_session(state);
        Ok(json!({
            "sessionId": session,
            "modes": AcpMode::Default.state(),
        }))
    }

    fn load_session(&mut self, params: &Value) -> Result<Value, AcpError> {
        let session = require_string(params, "sessionId", "invalid_session")?;
        let summary = self
            .store
            .get(&session)?
            .ok_or_else(|| AcpError::SessionNotFound(session.clone()))?;
        if summary.profile != self.profile {
            return Err(AcpError::SessionNotFound(session));
        }
        let messages = self.store.read_messages(&summary.id)?;
        for message in &messages {
            self.replay_message(&summary.id, message)?;
        }
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| {
                self.sessions
                    .get(&summary.id)
                    .and_then(|state| state.cwd.clone())
            });
        let mode = self
            .sessions
            .get(&summary.id)
            .map(|state| state.mode)
            .unwrap_or(AcpMode::Default);
        self.install_session(SessionState {
            id: summary.id.clone(),
            mode,
            cwd,
        });
        Ok(json!({
            "sessionId": summary.id,
            "modes": mode.state(),
        }))
    }

    fn install_session(&mut self, state: SessionState) {
        self.gate.set_mode(&state.id, state.mode);
        self.gate.set_workspace(&state.id, state.cwd.clone());
        self.sessions.insert(state.id.clone(), state);
    }

    fn session_state(&mut self, session: &str) -> Result<SessionState, AcpError> {
        if let Some(state) = self.sessions.get(session) {
            return Ok(state.clone());
        }
        let summary = self
            .store
            .get(session)?
            .ok_or_else(|| AcpError::SessionNotFound(session.to_owned()))?;
        if summary.profile != self.profile {
            return Err(AcpError::SessionNotFound(session.to_owned()));
        }
        let state = SessionState {
            id: summary.id,
            mode: AcpMode::Default,
            cwd: None,
        };
        self.install_session(state.clone());
        Ok(state)
    }

    fn set_mode(&mut self, params: &Value) -> Result<Value, AcpError> {
        let session = require_string(params, "sessionId", "invalid_session")?;
        let mode_id = require_string(params, "modeId", "invalid_mode")?;
        let mode = AcpMode::parse(&mode_id).ok_or(AcpError::InvalidParams {
            message: format!("unknown mode '{mode_id}'"),
            kind: "unknown_mode",
        })?;
        let mut state = self.session_state(&session)?;
        state.mode = mode;
        self.install_session(state);
        Ok(json!({"modes": mode.state()}))
    }

    fn available_commands(&self) -> Result<Value, AcpError> {
        let mut tools = BTreeMap::new();
        for definition in self.tools.definitions() {
            let function = match definition.get("function") {
                Some(function) => function,
                None => continue,
            };
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            tools.insert(
                name.to_owned(),
                json!({
                    "name": name,
                    "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                    "inputSchema": function.get("parameters").cloned().unwrap_or(Value::Null),
                }),
            );
        }
        Ok(json!({
            "commands": [
                {"name": "plan", "description": "Switch to read-only plan mode."},
                {"name": "default", "description": "Switch to default mode (ask before edits)."},
                {"name": "yolo", "description": "Switch to yolo mode (auto-allow safe tools)."},
            ],
            "tools": tools.into_values().collect::<Vec<_>>(),
        }))
    }

    fn prompt(&mut self, params: &Value) -> Result<Value, AcpError> {
        let session = require_string(params, "sessionId", "invalid_session")?;
        let state = self.session_state(&session)?;
        self.gate.set_mode(&session, state.mode);
        let blocks = parse_prompt_blocks(params.get("prompt").unwrap_or(&Value::Null))?;
        let prompt = flatten_prompt(&blocks);
        if prompt.trim().is_empty() {
            return Err(AcpError::InvalidParams {
                message: "prompt must contain non-empty content".to_owned(),
                kind: "invalid_prompt",
            });
        }
        if prompt.len() > MAX_PROMPT_TEXT_BYTES {
            return Err(AcpError::InvalidParams {
                message: format!(
                    "prompt is {} bytes, above the {} byte cap",
                    prompt.len(),
                    MAX_PROMPT_TEXT_BYTES
                ),
                kind: "prompt_too_large",
            });
        }

        let resolved = if self.provider.is_none() {
            Some(
                default_provider_registry()
                    .resolve(&self.route)
                    .map_err(AcpError::from)?,
            )
        } else {
            None
        };
        let provider: &dyn Provider = match (self.provider, resolved.as_deref()) {
            (Some(provider), _) => provider,
            (None, Some(provider)) => provider,
            (None, None) => {
                return Err(AcpError::Turn(
                    "no provider is available for this route".to_owned(),
                ))
            }
        };

        let cancel = CancelToken::new();
        let _active = ActiveTurn::register(self.active.clone(), session.clone(), cancel.clone());
        let mut options = AgentToolOptions::default();
        options.scope = Scope::Local;
        options.cancel = Some(cancel.clone());
        // The runtime caps one dispatch at this ceiling; it must outlast the longest client
        // interaction round (clamped to MAX_CLIENT_WAIT) so a permission card cannot be killed
        // by the tool deadline underneath it.
        options.timeout = Some(MAX_TOOL_TIMEOUT);

        self.gate.enter_turn(&session);
        let client = self.client.clone();
        let update_session = session.clone();
        let mut emit = move |event: TurnEvent| -> Result<(), AppError> {
            emit_turn_event(&client, &update_session, event).map_err(|error| {
                AppError::Io(io::Error::new(io::ErrorKind::BrokenPipe, error.to_string()))
            })
        };
        let result = self
            .agent
            .chat_existing_with_tools_options_and_provider_streaming(
                &session, &prompt, provider, &options, &mut emit,
            );
        drop(emit);
        self.gate.leave_turn();

        if let Some(fault) = self.gate.take_fault() {
            return Err(fault);
        }
        match result {
            Ok(_) => Ok(json!({"stopReason": "end_turn"})),
            Err(error) => {
                if cancel.is_cancelled() {
                    Ok(json!({"stopReason": "cancelled"}))
                } else {
                    Err(AcpError::Turn(self.redact(error.to_string())))
                }
            }
        }
    }

    fn replay_message(&self, session: &str, message: &SessionMessage) -> Result<(), AcpError> {
        match message.role.as_str() {
            "user" => {
                if !message.content.is_empty() {
                    self.send_update(
                        session,
                        json!({
                            "sessionUpdate": "user_message_chunk",
                            "content": {"type": "text", "text": message.content},
                        }),
                    )?;
                }
            }
            "assistant" => {
                if !message.content.is_empty() {
                    self.send_update(
                        session,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": message.content},
                        }),
                    )?;
                }
                if let Some(calls) = message.tool_calls.as_ref().and_then(Value::as_array) {
                    for call in calls {
                        self.replay_tool_call(session, call)?;
                    }
                }
            }
            "tool" => {
                if let Some(call_id) = &message.tool_call_id {
                    let failed = serde_json::from_str::<Value>(&message.content)
                        .ok()
                        .is_some_and(|value| value.get("error").is_some());
                    self.send_update(
                        session,
                        json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id,
                            "status": if failed { "failed" } else { "completed" },
                            "content": [text_content(bound_text(&message.content, MAX_TOOL_UPDATE_BYTES))],
                        }),
                    )?;
                }
            }
            other => {
                self.send_update(
                    session,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": format!("[{other}] {}", message.content)},
                    }),
                )?;
            }
        }
        Ok(())
    }

    fn replay_tool_call(&self, session: &str, call: &Value) -> Result<(), AcpError> {
        let function = call.get("function").unwrap_or(call);
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let raw_arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let arguments = serde_json::from_str::<Value>(raw_arguments).unwrap_or(Value::Null);
        let call_id = call
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("tool-call");
        let mut update = tool_call_update(call_id, name, &arguments, "pending");
        update["sessionUpdate"] = Value::String("tool_call".to_owned());
        self.send_update(session, update)
    }

    fn send_update(&self, session: &str, update: Value) -> Result<(), AcpError> {
        self.client.notify(
            "session/update",
            json!({"sessionId": session, "update": update}),
        )
    }

    fn redact(&self, text: String) -> String {
        let text = match &self.config.token {
            Some(token) if !token.is_empty() => text.replace(token, "[REDACTED]"),
            _ => text,
        };
        crate::tools::redact_display(&text)
    }

    fn send_result(&self, id: Value, result: Value) -> Result<(), AcpError> {
        self.client
            .send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn send_error(&self, id: Value, error: AcpError) -> Result<(), AcpError> {
        let mut wire = error.wire_error();
        if let Some(message) = wire.get("message").and_then(Value::as_str) {
            wire["message"] = Value::String(self.redact(message.to_owned()));
        }
        self.client
            .send(&json!({"jsonrpc": "2.0", "id": id, "error": wire}))
    }
}

fn emit_turn_event<W: AcpLineWriter + 'static>(
    client: &ClientWriter<W>,
    session: &str,
    event: TurnEvent,
) -> Result<(), AcpError> {
    let update = match event {
        TurnEvent::TextDelta { text } => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }),
        TurnEvent::ReasoningDelta { text } => json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": text},
        }),
        TurnEvent::ToolStart {
            call_id,
            name,
            arguments,
        } => {
            let arguments = serde_json::from_str::<Value>(&arguments).unwrap_or(Value::Null);
            let mut update = tool_call_update(&call_id, &name, &arguments, "pending");
            update["sessionUpdate"] = Value::String("tool_call".to_owned());
            update
        }
        TurnEvent::ToolResult {
            call_id,
            name: _,
            content,
            is_error,
        } => json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": if is_error { "failed" } else { "completed" },
            "content": [text_content(bound_text(&content, MAX_TOOL_UPDATE_BYTES))],
        }),
        TurnEvent::TurnDone { .. } | TurnEvent::Error { .. } => return Ok(()),
    };
    client.notify(
        "session/update",
        json!({"sessionId": session, "update": update}),
    )
}

fn require_string(params: &Value, key: &str, kind: &'static str) -> Result<String, AcpError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or(AcpError::InvalidParams {
            message: format!("missing string parameter {key}"),
            kind,
        })
}

fn supports_form_elicitation(params: &Value) -> bool {
    for key in ["clientCapabilities", "capabilities"] {
        let elicitation = params.get(key).and_then(|value| value.get("elicitation"));
        if let Some(form) = elicitation.and_then(|value| value.get("form")) {
            if !form.is_null() {
                return true;
            }
        }
    }
    false
}

fn secure_eq(left: &str, right: &str) -> bool {
    let mut difference = left.len() ^ right.len();
    for (a, b) in left.bytes().zip(right.bytes()) {
        difference |= usize::from(a ^ b);
    }
    difference == 0
}
