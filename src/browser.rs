//! Browser CDP client, session lifecycle and navigation URL policy.
//!
//! Oracle sources: `browser/session.py` (session records, session keys, teardown order),
//! `browser/session_cdp.py` (`resolve_cdp_override`, CDP endpoint precedence),
//! `browser/session_lifecycle.py` (`_cdp_rpc` framing), `browser/supervisor.py` (`_cdp`
//! correlation of `{id, method, params}` -> `{id, result|error}`), `browser/launcher.py`
//! (websocket endpoint shape) and `tools/browser_url_policy.py` (SSRF floors and the
//! `http`/`https`-only navigation policy).
//!
//! This lane is transport-only. It speaks CDP over a WebSocket to an endpoint an operator
//! supplied, correlates response ids, buffers unsolicited events, enforces a per-call
//! deadline and a message-size cap, and guards navigation with the ported URL policy. It
//! never launches a browser, reads a profile, or resolves anything the policy has not
//! accepted.
//!
//! Safety invariants:
//!
//! * No token is ever printed: [`SecretLike`] and [`CdpEndpoint`] redact in `Debug`, and
//!   connection errors run through the same redaction before they reach a caller.
//! * A socket that closes mid-request fails the pending call with [`BrowserError::Closed`];
//!   the client is then closed for every later call instead of silently handing out results.
//! * The navigation policy fails closed: only `http`/`https`, no userinfo, no
//!   `file:`/`javascript:`/`data:`, and loopback/private/metadata addresses are refused
//!   unless the policy explicitly allows local.

use self::policy::NavigationUrl;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fmt::{Display, Formatter};
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

pub use policy::{check_navigation_url, UrlPolicy};

/// Default deadline for one CDP command, matching the supervisor's 10 s default scaled to
/// a screenshot-sized call.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on one inbound/outbound CDP frame. A `Page.captureScreenshot` result is a
/// base64 PNG, so the cap is deliberately generous but still bounded.
pub const MAX_CDP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Unsolicited events kept for the caller; older ones are dropped first.
pub const MAX_BUFFERED_EVENTS: usize = 128;
/// Bound on a `Runtime.evaluate` by-value result returned to the caller.
pub const MAX_EVALUATION_BYTES: usize = 256 * 1024;

const MAX_METHOD_BYTES: usize = 128;
const MAX_ERROR_CHARS: usize = 240;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

// ---------------------------------------------------------------------------------------
// Secrets and endpoints
// ---------------------------------------------------------------------------------------

/// A CDP bearer token. `Debug` (and therefore every derived `Debug`) prints
/// `SecretLike(<redacted>)`; the value is only reachable through [`SecretLike::expose`],
/// which the connect path calls once to build the `Authorization` header.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct SecretLike(String);

impl SecretLike {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw secret. Callers must not log, format or persist the returned value.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretLike {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretLike {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl std::fmt::Debug for SecretLike {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretLike(<redacted>)")
    }
}

/// A concrete CDP websocket endpoint, optionally carrying a bearer token.
#[derive(Clone, PartialEq, Eq)]
pub struct CdpEndpoint {
    pub ws_url: String,
    pub token: Option<SecretLike>,
}

impl CdpEndpoint {
    pub fn new(ws_url: impl Into<String>) -> Self {
        Self {
            ws_url: ws_url.into(),
            token: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<SecretLike>) -> Self {
        self.token = Some(token.into());
        self
    }
}

impl std::fmt::Debug for CdpEndpoint {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CdpEndpoint")
            .field("ws_url", &redact_endpoint(&self.ws_url))
            .field("token", &self.token)
            .finish()
    }
}

/// Keep the scheme and host, drop userinfo/path/query (cloud CDP URLs carry the bearer
/// token in the path or query, matching `agent/redaction/cdp_path.py`).
fn redact_endpoint(raw: &str) -> String {
    let (scheme, rest) = match raw.split_once("://") {
        Some(parts) => parts,
        None => return "<redacted-endpoint>".to_string(),
    };
    let end = rest
        .find(|c: char| matches!(c, '/' | '?' | '#'))
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if end == rest.len() {
        format!("{scheme}://{authority}")
    } else {
        format!("{scheme}://{authority}/<redacted>")
    }
}

fn redact_text(text: &str, endpoint: &CdpEndpoint) -> String {
    let mut out = text.replace(&endpoint.ws_url, &redact_endpoint(&endpoint.ws_url));
    if let Some(token) = &endpoint.token {
        if !token.is_empty() {
            out = out.replace(token.expose(), "<redacted>");
        }
    }
    truncate(&out, MAX_ERROR_CHARS)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut bounded: String = text.chars().take(limit).collect();
    bounded.push_str("...");
    bounded
}

// ---------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------

/// Typed browser failure. Variants are deliberately small and cloneable so a gateway can
/// map them onto a tool error without touching a socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserError {
    /// The endpoint or navigation URL is syntactically unusable.
    InvalidUrl(String),
    /// A scheme outside the allow-list (`ws` for endpoints, `http`/`https` for pages).
    UnsupportedScheme(String),
    /// The URL policy refused the target.
    Blocked(String),
    /// A CDP method name was empty or oversized.
    InvalidMethod(String),
    /// The websocket transport failed outside a pending call.
    Transport(String),
    /// The connect handshake failed.
    Connect(String),
    /// A deadline elapsed; no result was produced.
    Timeout {
        operation: &'static str,
        timeout_ms: u64,
    },
    /// The socket closed (or was already closed) and no response can arrive.
    Closed,
    /// A CDP response carried an `error` object.
    Protocol { code: i64, message: String },
    /// A frame exceeded [`MAX_CDP_MESSAGE_BYTES`] (or the configured cap).
    MessageTooLarge { limit: usize },
    /// A frame was not the JSON object CDP promises.
    MalformedFrame(String),
    /// `Page.navigate` reported `errorText`.
    NavigationFailed(String),
    /// `Runtime.evaluate` raised in the page or produced an unbounded/unusable value.
    Evaluation(String),
    /// A base64 payload (screenshot/PDF) did not decode.
    Base64(String),
}

impl Display for BrowserError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(message) => write!(formatter, "browser: invalid URL: {message}"),
            Self::UnsupportedScheme(scheme) => {
                write!(formatter, "browser: unsupported scheme: {scheme}")
            }
            Self::Blocked(reason) => write!(formatter, "browser: blocked: {reason}"),
            Self::InvalidMethod(message) => write!(formatter, "browser: invalid method: {message}"),
            Self::Transport(message) => write!(formatter, "browser: transport error: {message}"),
            Self::Connect(message) => write!(formatter, "browser: connect failed: {message}"),
            Self::Timeout {
                operation,
                timeout_ms,
            } => write!(
                formatter,
                "browser: {operation} timed out after {timeout_ms} ms"
            ),
            Self::Closed => write!(formatter, "browser: websocket closed before a response"),
            Self::Protocol { code, message } => {
                write!(formatter, "browser: protocol error {code}: {message}")
            }
            Self::MessageTooLarge { limit } => {
                write!(formatter, "browser: message exceeds {limit} bytes")
            }
            Self::MalformedFrame(message) => {
                write!(formatter, "browser: malformed frame: {message}")
            }
            Self::NavigationFailed(message) => {
                write!(formatter, "browser: navigation failed: {message}")
            }
            Self::Evaluation(message) => {
                write!(formatter, "browser: evaluation rejected: {message}")
            }
            Self::Base64(message) => write!(formatter, "browser: base64 payload: {message}"),
        }
    }
}

impl std::error::Error for BrowserError {}

// ---------------------------------------------------------------------------------------
// Convenience call results
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigateOutcome {
    pub url: NavigationUrl,
    pub frame_id: Option<String>,
    pub loader_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
    pub title: String,
}

// ---------------------------------------------------------------------------------------
// Endpoint parsing
// ---------------------------------------------------------------------------------------

fn validate_ws_endpoint(raw: &str) -> Result<(), BrowserError> {
    if raw.is_empty() {
        return Err(BrowserError::InvalidUrl("empty CDP endpoint".to_string()));
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(BrowserError::InvalidUrl(
            "CDP endpoint contains whitespace or control characters".to_string(),
        ));
    }
    let (scheme, rest) = raw.split_once("://").ok_or_else(|| {
        BrowserError::InvalidUrl("CDP endpoint must be an absolute ws:// URL".to_string())
    })?;
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "ws" => {}
        // TLS is deliberately not compiled in (no new dependencies), so `wss://` fails
        // closed here instead of at handshake time.
        "wss" => {
            return Err(BrowserError::UnsupportedScheme(
                "wss:// (TLS support is not enabled in this build)".to_string(),
            ))
        }
        other => return Err(BrowserError::UnsupportedScheme(other.to_string())),
    }
    if rest.is_empty() || rest.starts_with('/') {
        return Err(BrowserError::InvalidUrl(
            "CDP endpoint has no host".to_string(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------------------

/// One CDP websocket, one in-flight command at a time.
///
/// `call` allocates monotonically increasing ids, writes `{id, method, params}`, and reads
/// until the matching `{id, ...}` arrives. Frames without our id (events, stale responses
/// after a timeout) are buffered in order and capped at [`MAX_BUFFERED_EVENTS`].
pub struct CdpClient {
    socket: Socket,
    next_id: i64,
    call_timeout: Duration,
    max_message_bytes: usize,
    events: VecDeque<Value>,
    closed: bool,
}

impl CdpClient {
    /// Dial `endpoint` with a bounded handshake deadline.
    pub async fn connect(
        endpoint: &CdpEndpoint,
        timeout_budget: Duration,
    ) -> Result<Self, BrowserError> {
        validate_ws_endpoint(&endpoint.ws_url)?;
        let mut request = endpoint
            .ws_url
            .clone()
            .into_client_request()
            .map_err(|error| BrowserError::InvalidUrl(redact_text(&error.to_string(), endpoint)))?;
        if let Some(token) = endpoint.token.as_ref().filter(|token| !token.is_empty()) {
            let value =
                HeaderValue::from_str(&format!("Bearer {}", token.expose())).map_err(|_| {
                    BrowserError::InvalidUrl("CDP token is not a valid header value".to_string())
                })?;
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        let budget_ms = timeout_budget.as_millis().min(u64::MAX as u128) as u64;
        match timeout(timeout_budget, connect_async(request)).await {
            Err(_) => Err(BrowserError::Timeout {
                operation: "connect",
                timeout_ms: budget_ms,
            }),
            Ok(Err(error)) => Err(BrowserError::Connect(redact_text(
                &error.to_string(),
                endpoint,
            ))),
            Ok(Ok((socket, _response))) => Ok(Self {
                socket,
                next_id: 1,
                call_timeout: DEFAULT_CALL_TIMEOUT,
                max_message_bytes: MAX_CDP_MESSAGE_BYTES,
                events: VecDeque::new(),
                closed: false,
            }),
        }
    }

    pub fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    /// Override the per-call deadline (default [`DEFAULT_CALL_TIMEOUT`]).
    pub fn set_call_timeout(&mut self, timeout_budget: Duration) {
        self.call_timeout = timeout_budget;
    }

    pub fn max_message_bytes(&self) -> usize {
        self.max_message_bytes
    }

    /// Override the inbound frame cap (default [`MAX_CDP_MESSAGE_BYTES`]).
    pub fn set_max_message_bytes(&mut self, limit: usize) {
        self.max_message_bytes = limit.max(1);
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Buffered unsolicited events, oldest first.
    pub fn events(&self) -> impl Iterator<Item = &Value> {
        self.events.iter()
    }

    pub fn drain_events(&mut self) -> Vec<Value> {
        self.events.drain(..).collect()
    }

    fn buffer_event(&mut self, frame: Value) {
        while self.events.len() >= MAX_BUFFERED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(frame);
    }

    /// Send one CDP command and return its `result` object.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, BrowserError> {
        self.call_with_session(method, params, None).await
    }

    /// Send one CDP command on a flattened target session (or browser level when `None`).
    pub async fn call_with_session(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, BrowserError> {
        if method.is_empty() || method.len() > MAX_METHOD_BYTES {
            return Err(BrowserError::InvalidMethod(format!(
                "method must be 1..={MAX_METHOD_BYTES} bytes"
            )));
        }
        if self.closed {
            return Err(BrowserError::Closed);
        }
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| BrowserError::Transport("CDP request id overflow".to_string()))?;
        let mut frame = json!({"id": id, "method": method, "params": params});
        if let Some(session_id) = session_id {
            frame["sessionId"] = json!(session_id);
        }
        let text = serde_json::to_string(&frame).map_err(|error| {
            BrowserError::Transport(format!("could not encode CDP frame: {error}"))
        })?;
        if text.len() > self.max_message_bytes {
            return Err(BrowserError::MessageTooLarge {
                limit: self.max_message_bytes,
            });
        }
        if let Err(error) = self.socket.send(Message::Text(text)).await {
            self.closed = true;
            return Err(BrowserError::Transport(truncate(
                &error.to_string(),
                MAX_ERROR_CHARS,
            )));
        }
        let timeout_ms = self.call_timeout.as_millis().min(u64::MAX as u128) as u64;
        let deadline = Instant::now() + self.call_timeout;
        loop {
            let next = timeout_at(deadline, self.socket.next()).await;
            let message = match next {
                Err(_) => {
                    return Err(BrowserError::Timeout {
                        operation: "call",
                        timeout_ms,
                    })
                }
                Ok(None) => {
                    self.closed = true;
                    return Err(BrowserError::Closed);
                }
                Ok(Some(Err(error))) => {
                    self.closed = true;
                    return Err(BrowserError::Transport(truncate(
                        &error.to_string(),
                        MAX_ERROR_CHARS,
                    )));
                }
                Ok(Some(Ok(message))) => message,
            };
            match message {
                Message::Text(text) => {
                    if let Some(result) = self.accept_frame(&text, id)? {
                        return Ok(result);
                    }
                }
                Message::Binary(bytes) => {
                    if bytes.len() > self.max_message_bytes {
                        return Err(BrowserError::MessageTooLarge {
                            limit: self.max_message_bytes,
                        });
                    }
                    let text = String::from_utf8(bytes).map_err(|_| {
                        BrowserError::MalformedFrame("binary frame is not UTF-8 JSON".to_string())
                    })?;
                    if let Some(result) = self.accept_frame(&text, id)? {
                        return Ok(result);
                    }
                }
                Message::Close(_) => {
                    self.closed = true;
                    return Err(BrowserError::Closed);
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }

    /// Parse one text frame; `Some(result)` when it answers `id`, `None` when buffered.
    fn accept_frame(&mut self, text: &str, id: i64) -> Result<Option<Value>, BrowserError> {
        if text.len() > self.max_message_bytes {
            return Err(BrowserError::MessageTooLarge {
                limit: self.max_message_bytes,
            });
        }
        let frame: Value = serde_json::from_str(text).map_err(|error| {
            BrowserError::MalformedFrame(truncate(&error.to_string(), MAX_ERROR_CHARS))
        })?;
        if !frame.is_object() {
            return Err(BrowserError::MalformedFrame(
                "CDP frame is not a JSON object".to_string(),
            ));
        }
        let response_id = frame.get("id").and_then(Value::as_i64);
        if response_id != Some(id) {
            self.buffer_event(frame);
            return Ok(None);
        }
        if let Some(error) = frame.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "unspecified CDP error".to_string());
            return Err(BrowserError::Protocol {
                code,
                message: truncate(&message, MAX_ERROR_CHARS),
            });
        }
        Ok(Some(frame.get("result").cloned().unwrap_or(Value::Null)))
    }

    /// Send a `Close` frame and drop the socket. A peer that already closed is not an error.
    pub async fn close(mut self) -> Result<(), BrowserError> {
        if !self.closed {
            let _ = self.socket.send(Message::Close(None)).await;
            let _ = self.socket.flush().await;
            self.closed = true;
        }
        Ok(())
    }

    // -- Convenience calls ---------------------------------------------------------------

    /// `Page.navigate` under the default policy (no local addresses).
    pub async fn navigate(&mut self, raw_url: &str) -> Result<NavigateOutcome, BrowserError> {
        self.navigate_with(&UrlPolicy::default(), raw_url).await
    }

    /// Check `raw_url` against `policy`, then `Page.navigate` to the normalized URL.
    pub async fn navigate_with(
        &mut self,
        policy: &UrlPolicy,
        raw_url: &str,
    ) -> Result<NavigateOutcome, BrowserError> {
        let checked = policy.check(raw_url)?;
        let result = self
            .call("Page.navigate", json!({ "url": checked.normalized() }))
            .await?;
        if let Some(error_text) = result
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Err(BrowserError::NavigationFailed(truncate(
                error_text,
                MAX_ERROR_CHARS,
            )));
        }
        Ok(NavigateOutcome {
            url: checked,
            frame_id: result
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::to_string),
            loader_id: result
                .get("loaderId")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// `Page.captureScreenshot` as PNG, decoded from the base64 `data` field.
    pub async fn capture_screenshot(&mut self) -> Result<Vec<u8>, BrowserError> {
        self.capture_screenshot_with(json!({ "format": "png" }))
            .await
    }

    /// `Page.captureScreenshot` with explicit params (`format`, `quality`, `clip`, ...).
    pub async fn capture_screenshot_with(
        &mut self,
        params: Value,
    ) -> Result<Vec<u8>, BrowserError> {
        let result = self.call("Page.captureScreenshot", params).await?;
        let data = result.get("data").and_then(Value::as_str).ok_or_else(|| {
            BrowserError::MalformedFrame("captureScreenshot has no data".to_string())
        })?;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| BrowserError::Base64(truncate(&error.to_string(), MAX_ERROR_CHARS)))
    }

    /// `Runtime.evaluate` by value, bounded and never awaiting a Promise.
    pub async fn evaluate(&mut self, expression: &str) -> Result<Value, BrowserError> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
            )
            .await?;
        if let Some(details) = result.get("exceptionDetails") {
            let message = details
                .get("exception")
                .and_then(|exception| exception.get("description"))
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("page exception");
            return Err(BrowserError::Evaluation(truncate(message, MAX_ERROR_CHARS)));
        }
        let remote = result.get("result").cloned().unwrap_or(Value::Null);
        if remote.get("subtype").and_then(Value::as_str) == Some("promise") {
            return Err(BrowserError::Evaluation(
                "expression returned a Promise; awaitPromise is disabled".to_string(),
            ));
        }
        let value = remote.get("value").cloned().unwrap_or(Value::Null);
        let encoded = serde_json::to_string(&value).map_err(|error| {
            BrowserError::Evaluation(truncate(&error.to_string(), MAX_ERROR_CHARS))
        })?;
        if encoded.len() > MAX_EVALUATION_BYTES {
            return Err(BrowserError::Evaluation(format!(
                "result exceeds {MAX_EVALUATION_BYTES} bytes"
            )));
        }
        Ok(value)
    }

    /// `Target.getTargets` reduced to `{id, type, url, title}`.
    pub async fn targets(&mut self) -> Result<Vec<TargetInfo>, BrowserError> {
        let result = self.call("Target.getTargets", json!({})).await?;
        let infos = match result.get("targetInfos") {
            None => return Ok(Vec::new()),
            Some(Value::Array(infos)) => infos,
            Some(_) => {
                return Err(BrowserError::MalformedFrame(
                    "Target.getTargets targetInfos is not an array".to_string(),
                ))
            }
        };
        Ok(infos
            .iter()
            .map(|info| TargetInfo {
                id: info
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                target_type: info
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                url: info
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                title: info
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect())
    }
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CdpClient")
            .field("next_id", &self.next_id)
            .field("call_timeout", &self.call_timeout)
            .field("max_message_bytes", &self.max_message_bytes)
            .field("events", &self.events.len())
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------------------
// URL policy (ported from `tools/browser_url_policy.py`)
// ---------------------------------------------------------------------------------------

pub mod policy {
    //! `http`/`https`-only navigation policy with the oracle's ordered SSRF floors:
    //! metadata is refused unconditionally, then private/loopback/link-local/CGNAT
    //! addresses unless [`UrlPolicy::allow_local`] is set, then the URL is accepted.
    //!
    //! The oracle also consults a website allow/deny policy and a DNS resolver. Both are
    //! host-side configuration this lane does not own; name resolution is available as an
    //! opt-in and literal addresses are always judged. An unresolvable name is not treated
    //! as private, matching `url_is_private`'s "DNS failures are NOT private".

    use super::{parse_legacy_ipv4, BrowserError};
    use std::fmt::{Display, Formatter};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
    use std::str::FromStr;

    /// Normalized navigation target: lowercase scheme/host, default port removed, path
    /// defaulted to `/`, fragment dropped.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct NavigationUrl {
        scheme: String,
        host: String,
        port: Option<u16>,
        path: String,
        query: Option<String>,
    }

    impl NavigationUrl {
        pub fn scheme(&self) -> &str {
            &self.scheme
        }

        pub fn host(&self) -> &str {
            &self.host
        }

        pub fn port(&self) -> Option<u16> {
            self.port
        }

        pub fn path(&self) -> &str {
            &self.path
        }

        pub fn query(&self) -> Option<&str> {
            self.query.as_deref()
        }

        /// The URL as it would be sent to `Page.navigate`.
        pub fn normalized(&self) -> String {
            let mut out = format!("{}://", self.scheme);
            if self.host.contains(':') {
                out.push('[');
                out.push_str(&self.host);
                out.push(']');
            } else {
                out.push_str(&self.host);
            }
            if let Some(port) = self.port {
                out.push(':');
                out.push_str(&port.to_string());
            }
            out.push_str(&self.path);
            if let Some(query) = &self.query {
                out.push('?');
                out.push_str(query);
            }
            out
        }
    }

    impl Display for NavigationUrl {
        fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(&self.normalized())
        }
    }

    /// Navigation policy. `allow_local` mirrors `browser.allow_private_urls` / a local
    /// backend and never relaxes the metadata floor.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct UrlPolicy {
        /// Permit loopback/private/LAN addresses (still never cloud metadata).
        pub allow_local: bool,
        /// Resolve DNS names and refuse ones pointing into a local network (blocking).
        pub resolve_names: bool,
    }

    impl UrlPolicy {
        /// Policy matching a local Chromium backend: private addresses allowed.
        pub fn local() -> Self {
            Self {
                allow_local: true,
                resolve_names: false,
            }
        }

        /// Check one absolute navigation URL.
        pub fn check(&self, raw: &str) -> Result<NavigationUrl, BrowserError> {
            let url = parse_navigation_url(raw)?;
            if host_is_metadata(&url.host) {
                return Err(BrowserError::Blocked(
                    "URL targets a cloud metadata endpoint".to_string(),
                ));
            }
            if !self.allow_local && host_is_local(&url.host) {
                return Err(BrowserError::Blocked(
                    "URL targets a private or internal address".to_string(),
                ));
            }
            if !self.allow_local
                && self.resolve_names
                && !host_is_literal(&url.host)
                && host_resolves_local(&url.host)
            {
                return Err(BrowserError::Blocked(
                    "URL resolves to a private or internal address".to_string(),
                ));
            }
            Ok(url)
        }

        /// Re-run the full policy on a redirect target. `previous` is the URL that produced
        /// the redirect; it is carried for diagnostics and to make the re-check explicit at
        /// every hop.
        pub fn check_redirect(
            &self,
            previous: &NavigationUrl,
            next: &str,
        ) -> Result<NavigationUrl, BrowserError> {
            let checked = self.check(next)?;
            let _ = previous;
            Ok(checked)
        }
    }

    /// The default navigation policy: `http`/`https` only, no local addresses.
    pub fn check_navigation_url(raw: &str) -> Result<NavigationUrl, BrowserError> {
        UrlPolicy::default().check(raw)
    }

    struct ParsedUrl {
        scheme: String,
        host: String,
        port: Option<u16>,
        path: String,
        query: Option<String>,
    }

    fn invalid(message: &str) -> BrowserError {
        BrowserError::InvalidUrl(message.to_string())
    }

    fn parse_navigation_url(raw: &str) -> Result<NavigationUrl, BrowserError> {
        let parsed = parse_url(raw)?;
        Ok(NavigationUrl {
            scheme: parsed.scheme,
            host: parsed.host,
            port: parsed.port,
            path: parsed.path,
            query: parsed.query,
        })
    }

    fn parse_url(raw: &str) -> Result<ParsedUrl, BrowserError> {
        if raw.is_empty() {
            return Err(invalid("empty URL"));
        }
        if raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\u{00a0}')
        {
            return Err(invalid("URL contains whitespace or control characters"));
        }
        let (scheme_raw, rest) = raw
            .split_once(':')
            .ok_or_else(|| invalid("URL must be absolute with an http or https scheme"))?;
        if scheme_raw.is_empty()
            || !scheme_raw
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return Err(invalid("URL scheme is malformed"));
        }
        let scheme = scheme_raw.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(BrowserError::UnsupportedScheme(scheme));
        }
        let rest = rest
            .strip_prefix("//")
            .ok_or_else(|| invalid("http(s) URL must be absolute (scheme://host)"))?;
        let authority_end = rest
            .find(|c: char| matches!(c, '/' | '?' | '#'))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let tail = &rest[authority_end..];
        if authority.is_empty() {
            return Err(invalid("URL has no host"));
        }
        if authority.contains('@') {
            return Err(BrowserError::Blocked("URL embeds credentials".to_string()));
        }
        if authority.contains('\\') {
            return Err(invalid("URL authority contains a backslash"));
        }
        let (host, port) = split_authority(authority)?;
        let tail = tail.split('#').next().unwrap_or_default();
        let (path, query) = match tail.split_once('?') {
            Some((path, query)) => (path, Some(query.to_string())),
            None => (tail, None),
        };
        let path = if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        };
        let port = match (scheme.as_str(), port) {
            ("http", Some(80)) | ("https", Some(443)) => None,
            _ => port,
        };
        Ok(ParsedUrl {
            scheme,
            host,
            port,
            path,
            query,
        })
    }

    fn split_authority(authority: &str) -> Result<(String, Option<u16>), BrowserError> {
        let (host_raw, port_raw) = if let Some(rest) = authority.strip_prefix('[') {
            let close = rest
                .find(']')
                .ok_or_else(|| invalid("unterminated IPv6 host literal"))?;
            let host = &rest[..close];
            let after = &rest[close + 1..];
            if after.is_empty() {
                (host, None)
            } else if let Some(port) = after.strip_prefix(':') {
                if port.is_empty() {
                    return Err(invalid("URL has an empty port"));
                }
                (host, Some(port))
            } else {
                return Err(invalid("malformed IPv6 host literal"));
            }
        } else {
            if authority.matches(':').count() > 1 {
                return Err(invalid("IPv6 host literals must be bracketed"));
            }
            match authority.rsplit_once(':') {
                Some((host, port)) => {
                    if port.is_empty() {
                        return Err(invalid("URL has an empty port"));
                    }
                    (host, Some(port))
                }
                None => (authority, None),
            }
        };
        let host = percent_decode(host_raw).unwrap_or_else(|| host_raw.to_string());
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Err(invalid("URL has no host"));
        }
        if host.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@' | '[' | ']')
        }) {
            return Err(invalid("URL host contains illegal characters"));
        }
        if !host.is_ascii() {
            return Err(invalid("URL host must be ASCII (punycode)"));
        }
        let port = match port_raw {
            Some(port) => Some(
                port.parse::<u16>()
                    .map_err(|_| invalid("URL port is not a valid 16-bit number"))?,
            ),
            None => None,
        };
        Ok((host, port))
    }

    fn percent_decode(input: &str) -> Option<String> {
        if !input.contains('%') {
            return Some(input.to_string());
        }
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_value(bytes[index + 1])?;
                let lo = hex_value(bytes[index + 2])?;
                out.push(hi * 16 + lo);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).ok()
    }

    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    const METADATA_HOSTS: &[&str] = &[
        "metadata",
        "metadata.google.internal",
        "metadata.goog",
        "instance-data",
        "instance-data.ec2.internal",
    ];
    const PRIVATE_HOST_SUFFIXES: &[&str] = &[".localhost", ".local", ".lan", ".internal"];

    fn host_is_metadata(host: &str) -> bool {
        if METADATA_HOSTS.contains(&host) {
            return true;
        }
        if let Ok(ip) = IpAddr::from_str(host) {
            return ip_is_metadata(ip);
        }
        match parse_legacy_ipv4(host) {
            Some(ip) => ipv4_is_metadata(ip),
            None => false,
        }
    }

    fn host_is_local(host: &str) -> bool {
        if host == "localhost"
            || PRIVATE_HOST_SUFFIXES
                .iter()
                .any(|suffix| host.ends_with(suffix))
        {
            return true;
        }
        if let Ok(ip) = IpAddr::from_str(host) {
            return ip_is_local(ip);
        }
        match parse_legacy_ipv4(host) {
            Some(ip) => ipv4_is_local(ip),
            None => false,
        }
    }

    fn host_is_literal(host: &str) -> bool {
        IpAddr::from_str(host).is_ok() || parse_legacy_ipv4(host).is_some()
    }

    fn host_resolves_local(host: &str) -> bool {
        match (host, 0u16).to_socket_addrs() {
            Ok(addresses) => addresses
                .map(|address| ip_is_local(address.ip()))
                .any(|local| local),
            // A DNS failure is not private: the configured browser surfaces the error.
            Err(_) => false,
        }
    }

    fn ipv4_is_metadata(ip: Ipv4Addr) -> bool {
        matches!(
            ip.octets(),
            [169, 254, 169, 254] | [169, 254, 170, 2] | [169, 254, 170, 23] | [100, 100, 100, 200]
        )
    }

    fn ip_is_metadata(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => ipv4_is_metadata(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4() {
                    return ipv4_is_metadata(v4);
                }
                ipv6_is_metadata(v6)
            }
        }
    }

    fn ipv6_is_metadata(ip: Ipv6Addr) -> bool {
        ip.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
    }

    fn ipv4_is_local(ip: Ipv4Addr) -> bool {
        let octets = ip.octets();
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || octets[0] == 0
            || (octets[0] == 100 && (64..=127).contains(&octets[1]))
            || (octets[0] == 192 && octets[1] == 0 && matches!(octets[2], 0 | 2))
            || (octets[0] == 198 && matches!(octets[1], 18 | 19))
            || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
            || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
    }

    fn ip_is_local(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => ipv4_is_local(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4() {
                    return ipv4_is_local(v4);
                }
                let octets = v6.octets();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (octets[0] & 0xfe) == 0xfc
                    || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
                    || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0xc0)
            }
        }
    }
}

/// Browsers accept `inet_aton` spellings (`127.1`, `0x7f000001`, `0177.0.0.1`,
/// `2130706433`). Parse them so a legacy spelling cannot slip past the private floor.
fn parse_legacy_ipv4(host: &str) -> Option<Ipv4Addr> {
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b'.' | b'x' | b'X'))
    {
        return None;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in &parts {
        numbers.push(parse_ipv4_component(part)?);
    }
    let remaining_bytes = 4 - (numbers.len() - 1);
    let last = *numbers.last()?;
    let last_limit = 1u64
        .checked_shl((remaining_bytes as u32) * 8)
        .unwrap_or(u64::MAX);
    if remaining_bytes == 4 {
        if last > u32::MAX as u64 {
            return None;
        }
    } else if last >= last_limit {
        return None;
    }
    if numbers[..numbers.len() - 1]
        .iter()
        .any(|value| *value > 255)
    {
        return None;
    }
    let value = match numbers.as_slice() {
        [a] => *a,
        [a, b] => (a << 24) | b,
        [a, b, c] => (a << 24) | (b << 16) | c,
        [a, b, c, d] => (a << 24) | (b << 16) | (c << 8) | d,
        _ => return None,
    };
    if value > u32::MAX as u64 {
        return None;
    }
    Some(Ipv4Addr::from(value as u32))
}

fn parse_ipv4_component(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(hex, 16).ok();
    }
    if part.len() > 1
        && part.starts_with('0')
        && part.bytes().all(|byte| matches!(byte, b'0'..=b'7'))
    {
        return u64::from_str_radix(&part[1..], 8).ok().or(Some(0));
    }
    if !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

// ---------------------------------------------------------------------------------------
// Raw CDP tool support: endpoint resolution, URL literals, redaction, profile logins
// ---------------------------------------------------------------------------------------

/// Redact a CDP endpoint or arbitrary tool error text before it is echoed.
///
/// Matches oracle `agent/redaction/cdp_path.py`: shape redaction, query
/// credentials masked, URL userinfo passwords masked, and token-length path
/// segments (`>= 32` chars) masked while Chrome `/devtools/<kind>/<uuid|32hex>`
/// ids are preserved.
pub fn redact_cdp_url(raw: &str) -> String {
    let text = crate::util::redact::redact_shapes(raw);
    if text.is_empty() {
        return text;
    }
    let text = redact_cdp_url_credentials(&text);
    mask_cdp_path_tokens(&text)
}

fn is_sensitive_cdp_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "access_token"
            | "refresh_token"
            | "id_token"
            | "token"
            | "api_key"
            | "apikey"
            | "client_secret"
            | "password"
            | "auth"
            | "jwt"
            | "session"
            | "secret"
            | "key"
            | "code"
            | "signature"
            | "x-amz-signature"
            | "x-goog-signature"
            | "sig"
            | "usertoken"
    )
}

fn redact_cdp_query_string(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            if let Some((key, _)) = pair.split_once('=') {
                if is_sensitive_cdp_query_key(key) {
                    return format!("{key}=***");
                }
            }
            pair.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn redact_cdp_url_credentials(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b':'
            && bytes.get(index + 1) == Some(&b'/')
            && bytes.get(index + 2) == Some(&b'/')
        {
            let mut scheme_start = index;
            while scheme_start > 0 && bytes[scheme_start - 1].is_ascii_alphabetic() {
                scheme_start -= 1;
            }
            let scheme = text[scheme_start..index].to_ascii_lowercase();
            if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss" | "ftp") {
                let auth_start = index + 3;
                let mut auth_end = auth_start;
                while auth_end < bytes.len()
                    && !matches!(
                        bytes[auth_end],
                        b'/' | b'?' | b'#' | b' ' | b'\t' | b'\n' | b'\r'
                    )
                {
                    auth_end += 1;
                }
                out.push_str(&text[copied..auth_start]);
                let authority = &text[auth_start..auth_end];
                if let Some(at) = authority.find('@') {
                    let userinfo = &authority[..at];
                    let host = &authority[at + 1..];
                    if let Some((user, pass)) = userinfo.split_once(':') {
                        if !user.is_empty() && !pass.is_empty() && !user.contains(':') {
                            out.push_str(user);
                            out.push_str(":***@");
                            out.push_str(host);
                        } else {
                            out.push_str(authority);
                        }
                    } else {
                        out.push_str(authority);
                    }
                } else {
                    out.push_str(authority);
                }
                copied = auth_end;
                if auth_end < bytes.len() && bytes[auth_end] == b'?' {
                    let query_start = auth_end + 1;
                    let mut query_end = query_start;
                    while query_end < bytes.len()
                        && !matches!(
                            bytes[query_end],
                            b'#' | b' ' | b'\t' | b'\n' | b'\r'
                        )
                    {
                        query_end += 1;
                    }
                    out.push('?');
                    out.push_str(&redact_cdp_query_string(&text[query_start..query_end]));
                    copied = query_end;
                    index = query_end;
                } else {
                    index = auth_end;
                }
                continue;
            }
        }
        index += 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn is_chrome_devtools_parent(prefix: &str) -> bool {
    let Some(last_slash) = prefix.rfind('/') else {
        return false;
    };
    let kind = &prefix[last_slash + 1..];
    if kind.is_empty() || !kind.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_') {
        return false;
    }
    prefix[..last_slash].ends_with("/devtools")
}

fn is_chrome_devtools_id(segment: &str) -> bool {
    if segment.len() == 32 {
        return segment.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if segment.len() == 36 {
        let parts: Vec<&str> = segment.split('-').collect();
        return parts.len() == 5
            && parts[0].len() == 8
            && parts[1].len() == 4
            && parts[2].len() == 4
            && parts[3].len() == 4
            && parts[4].len() == 12
            && parts
                .iter()
                .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    false
}

fn mask_cdp_path_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'/' {
            if index >= 2 && &text.as_bytes()[index - 2..=index] == b"://" {
                index += 1;
                continue;
            }
            let segment_start = index + 1;
            let mut segment_end = segment_start;
            while segment_end < bytes.len()
                && !matches!(
                    bytes[segment_end],
                    b'/' | b'?'
                        | b'#'
                        | b' '
                        | b'\t'
                        | b'\n'
                        | b'\r'
                        | b'\''
                        | b'"'
                        | b'<'
                        | b'>'
                )
            {
                segment_end += 1;
            }
            let segment = &text[segment_start..segment_end];
            if segment.len() >= 32 {
                let keep = is_chrome_devtools_parent(&text[..index])
                    && is_chrome_devtools_id(segment);
                if !keep {
                    out.push_str(&text[copied..segment_start]);
                    out.push_str("***");
                    copied = segment_end;
                    index = segment_end;
                    continue;
                }
            }
            index = segment_end;
            continue;
        }
        index += 1;
    }
    out.push_str(&text[copied..]);
    out
}

/// Resolve a configured endpoint through `/json/version` when it is a bare `ws://host:port`.
/// Full `/devtools/browser/...` endpoints pass through; discovery failures fall back to `raw`.
pub fn resolve_cdp_endpoint(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let lowered = raw.to_ascii_lowercase();
    if lowered.contains("/devtools/browser/") {
        return raw.to_string();
    }
    let discovery = if let Some(rest) = lowered.strip_prefix("ws://") {
        let _ = rest;
        let colon_count = raw.matches(':').count();
        let after_scheme = raw.split_once("://").map(|(_, rest)| rest).unwrap_or("");
        let trimmed = raw.trim_end_matches('/');
        let suffix = trimmed.rsplit(':').next().unwrap_or("");
        let authority_has_slash = after_scheme.contains('/');
        if !(colon_count == 2 && suffix.bytes().all(|b| b.is_ascii_digit()) && !authority_has_slash) {
            return raw.to_string();
        }
        format!(
            "http://{}",
            raw.split_once("://").map(|(_, rest)| rest).unwrap_or("")
        )
    } else if lowered.starts_with("wss://") {
        // TLS discovery is not available in this build; the endpoint itself rejects wss at connect.
        return raw.to_string();
    } else {
        return raw.to_string();
    };
    let version_url = if discovery
        .to_ascii_lowercase()
        .ends_with("/json/version")
    {
        discovery
    } else {
        format!("{}/json/version", discovery.trim_end_matches('/'))
    };
    match fetch_discovery_ws_url(&version_url) {
        Some(ws_url) if !ws_url.is_empty() => ws_url,
        _ => raw.to_string(),
    }
}

fn fetch_discovery_ws_url(version_url: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let rest = version_url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let host = authority
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(authority);
    let port = authority
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(80);
    let addr = format!("{host}:{port}");
    let socket = addr.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&socket, Duration::from_secs(10)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    // Cap the discovery response so a hostile endpoint cannot exhaust memory.
    let mut limited = stream.take(1024 * 1024);
    limited.read_to_string(&mut response).ok()?;
    let status = response.lines().next().unwrap_or("");
    let mut parts = status.split_whitespace();
    let _version = parts.next()?;
    let code = parts.next().and_then(|code| code.parse::<u16>().ok())?;
    if !(200..300).contains(&code) {
        return None;
    }
    let (_, body) = response.split_once("\r\n\r\n")?;
    let payload: Value = serde_json::from_str(body.trim()).ok()?;
    payload
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// True when `literal` names a private/internal/non-web destination (or metadata).
pub fn url_literal_blocked(literal: &str) -> bool {
    let candidate = if literal.starts_with('/') || literal.starts_with('\\') {
        let normalized = literal
            .trim_start_matches(['/', '\\'])
            .replace('\\', "/");
        format!("http://{normalized}")
    } else {
        literal.to_string()
    };
    policy::UrlPolicy::default().check(&candidate).is_err()
}

/// True when `literal` hits the unconditional cloud-metadata floor.
pub fn literal_targets_metadata(literal: &str) -> bool {
    let candidate = if literal.starts_with('/') || literal.starts_with('\\') {
        let normalized = literal
            .trim_start_matches(['/', '\\'])
            .replace('\\', "/");
        format!("http://{normalized}")
    } else {
        literal.to_string()
    };
    let policy = policy::UrlPolicy {
        allow_local: true,
        resolve_names: false,
    };
    match policy.check(&candidate) {
        Err(BrowserError::Blocked(message)) => message.contains("cloud metadata"),
        _ => false,
    }
}

/// Extract `http(s)://` literals (and optionally scheme-relative `//host`/`\\host`) from free text.
pub fn url_literals(text: &str, protocol_relative: bool) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    let lb = lower.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let http_len = if lb[index..].starts_with(b"https://") {
            Some(8)
        } else if lb[index..].starts_with(b"http://") {
            Some(7)
        } else {
            None
        };
        let start_len = if let Some(len) = http_len {
            Some(len)
        } else if protocol_relative {
            let is_slash_pair = bytes[index] == b'/' || bytes[index] == b'\\';
            if is_slash_pair {
                let mut end = index;
                while end < bytes.len() && (bytes[end] == b'/' || bytes[end] == b'\\') {
                    end += 1;
                }
                let run = end - index;
                let prev_ok = index == 0
                    || !(bytes[index - 1].is_ascii_alphanumeric()
                        || matches!(bytes[index - 1], b'_' | b':' | b'/' | b'\\'));
                let next = bytes.get(end).copied();
                let next_ok = matches!(next, Some(c) if c != b'/' && c != b'\\' && !c.is_ascii_whitespace());
                if run >= 2 && prev_ok && next_ok {
                    Some(run)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some(prefix_len) = start_len else {
            index += 1;
            continue;
        };
        let mut end = index + prefix_len;
        let mut bracket = false;
        while end < bytes.len() {
            let ch = bytes[end];
            if bracket {
                bracket = ch != b']';
                end += 1;
                continue;
            }
            if ch == b'[' {
                bracket = true;
                end += 1;
                continue;
            }
            if ch.is_ascii_whitespace()
                || matches!(ch, b'"' | b'\'' | b'`' | b')' | b']' | b'<' | b'>')
            {
                break;
            }
            end += 1;
        }
        let literal = text[index..end].trim_end_matches(['.', ',', ';']);
        if !literal.is_empty() {
            out.push(literal.to_string());
        }
        index = end.max(index + 1);
    }
    out
}

fn descend_paths<'a>(paths: &[&[&'a str]], key: &str) -> Vec<Vec<&'a str>> {
    paths
        .iter()
        .filter(|path| path.len() > 1 && path[0] == key)
        .map(|path| path[1..].to_vec())
        .collect()
}

/// Redact a CDP method result per the oracle's opaque-binary path rules and 320-level cap.
pub fn redact_cdp_output(method: &str, value: &Value) -> Value {
    let always: &[&[&str]] = match method {
        "Page.captureScreenshot" | "Page.printToPDF" => &[&["data"]],
        "Network.streamResourceContent" => &[&["bufferedData"]],
        "HeadlessExperimental.beginFrame" => &[&["screenshotData"]],
        "CacheStorage.requestCachedResponse" => &[&["response", "body"]],
        _ => &[],
    };
    let flagged: &[&[&str]] = match method {
        "Network.getResponseBody" | "Fetch.getResponseBody" => &[&["body"]],
        "IO.read" => &[&["data"]],
        "Network.getRequestPostData" => &[&["postData"]],
        _ => &[],
    };

    fn walk(
        value: &Value,
        depth: usize,
        always: &[&[&str]],
        flagged: &[&[&str]],
    ) -> Value {
        if depth >= 320 {
            return Value::String("[redacted: nesting limit]".to_string());
        }
        match value {
            Value::String(text) => Value::String(crate::util::redact::redact_shapes(text)),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| walk(item, depth + 1, &[], &[]))
                    .collect(),
            ),
            Value::Object(map) => {
                let base64_flagged = map.get("base64Encoded") == Some(&Value::Bool(true));
                let mut out = Map::new();
                for (key, item) in map {
                    let exact = |paths: &[&[&str]]| {
                        paths.iter().any(|path| path.len() == 1 && path[0] == key.as_str())
                    };
                    let opaque = exact(always) || (base64_flagged && exact(flagged));
                    let new_key = crate::util::redact::redact_shapes(key);
                    let next_value = if opaque && item.is_string() {
                        item.clone()
                    } else {
                        let next_always_raw = descend_paths(always, key.as_str());
                        let next_flagged_raw = descend_paths(flagged, key.as_str());
                        let next_always: Vec<&[&str]> =
                            next_always_raw.iter().map(Vec::as_slice).collect();
                        let next_flagged: Vec<&[&str]> =
                            next_flagged_raw.iter().map(Vec::as_slice).collect();
                        walk(item, depth + 1, &next_always, &next_flagged)
                    };
                    out.insert(new_key, next_value);
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    walk(value, 0, always, flagged)
}

/// Normalize a URL or origin to `scheme://host[:port]` (default ports removed).
pub fn normalize_origin(raw: &str) -> Option<String> {
    let value = raw.trim();
    if !value.contains("://") {
        return None;
    }
    let (scheme_raw, rest) = value.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let mut authority = &rest[..authority_end];
    if let Some((_, hostpart)) = authority.rsplit_once('@') {
        authority = hostpart;
    }
    let (host, port) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = authority[..=close].to_ascii_lowercase();
        let port = authority[close + 1..].strip_prefix(':');
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
                (host.to_ascii_lowercase(), Some(port))
            }
            _ => (authority.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port_num = match port {
        Some(text) => Some(text.parse::<u16>().ok()?),
        None => None,
    };
    let default_port = (scheme == "http" && port_num == Some(80))
        || (scheme == "https" && port_num == Some(443));
    if port_num.is_none() || default_port {
        Some(format!("{scheme}://{host}"))
    } else {
        Some(format!("{scheme}://{host}:{}", port_num.unwrap()))
    }
}

/// Read plaintext `origin_url` / `username_value` rows from a profile snapshot's `Login Data`.
/// Never selects or reads `password_value`.
pub fn read_profile_login_metadata(copy_dir: &Path) -> Vec<(String, String)> {
    let candidates = [
        copy_dir.join("Default").join("Login Data"),
        copy_dir.join("Default").join("Login Data For Account"),
    ];
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = match rusqlite::Connection::open_with_flags(&path, flags) {
            Ok(connection) => connection,
            Err(_) => continue,
        };
        let mut statement = match connection.prepare(
            "SELECT origin_url, username_value FROM logins \
             WHERE blacklisted_by_user = 0 AND origin_url <> ''",
        ) {
            Ok(statement) => statement,
            Err(_) => continue,
        };
        let rows = match statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            Ok(rows) => rows,
            Err(_) => continue,
        };
        for row in rows {
            let Ok((origin_url, username)) = row else {
                continue;
            };
            let origin_url = origin_url.trim().to_string();
            if origin_url.is_empty() {
                continue;
            }
            if seen.insert((origin_url.clone(), username.clone())) {
                out.push((origin_url, username));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_and_endpoint_debug_redact() {
        let endpoint = CdpEndpoint::new("ws://127.0.0.1:9222/devtools/browser/abc?token=sekret")
            .with_token("sekret-token");
        let debug = format!("{endpoint:?}");
        assert!(!debug.contains("sekret"), "{debug}");
        assert!(!debug.contains("abc"), "{debug}");
        let secret = SecretLike::new("sekret-token");
        assert!(!format!("{secret:?}").contains("sekret-token"));
        assert_eq!(secret.expose(), "sekret-token");
    }

    #[test]
    fn legacy_ipv4_spellings_parse() {
        assert_eq!(
            parse_legacy_ipv4("2130706433"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_legacy_ipv4("0x7f000001"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_legacy_ipv4("0177.0.0.1"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_legacy_ipv4("127.1"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_legacy_ipv4("169.254.169.254"),
            Some(Ipv4Addr::new(169, 254, 169, 254))
        );
        assert_eq!(parse_legacy_ipv4("example"), None);
        assert_eq!(parse_legacy_ipv4("999.1.1.1"), None);
    }

    #[test]
    fn ws_endpoint_scheme_is_enforced() {
        assert!(validate_ws_endpoint("ws://127.0.0.1:9222/").is_ok());
        assert!(matches!(
            validate_ws_endpoint("http://127.0.0.1:9222/"),
            Err(BrowserError::UnsupportedScheme(_))
        ));
        assert!(matches!(
            validate_ws_endpoint("wss://example.com/devtools/browser/x"),
            Err(BrowserError::UnsupportedScheme(_))
        ));
        assert!(matches!(
            validate_ws_endpoint("not-a-url"),
            Err(BrowserError::InvalidUrl(_))
        ));
        assert!(matches!(
            validate_ws_endpoint("ws://"),
            Err(BrowserError::InvalidUrl(_))
        ));
    }
}
