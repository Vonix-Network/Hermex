//! Browser-facing HTTP surface for one profile.
//!
//! The oracle's dashboard is FastAPI plus uvicorn; this module is the bounded Rust seam for the
//! same browser contract without adding a dependency: a loopback HTTP/1.1 listener, a bearer /
//! cookie gate, static assets, session reads, SSE chat, and bounded uploads.
//!
//! Wire contract (L12-01/L12-02):
//!
//! * `GET /api/health` — version, profile, uptime.
//! * `GET /api/sessions` — newest-first session list (`limit`, `offset`).
//! * `GET /api/sessions/{id}` — summary plus a paged transcript (`limit`, `offset`).
//! * `GET /api/search?q=` — profile-scoped full-text hits (`limit`, `session`).
//! * `GET /api/dashboard/{status,sessions,usage,cron,kanban,memory,profiles}` — one read-only
//!   [`crate::dashboard::PanelData`] (`limit` caps rows, default 50).
//! * `GET /dashboard` (and `/dashboard/`) — the server-rendered HTML shell; all panels, inline
//!   stylesheet, no script. Without a static asset dir, `GET /` redirects to `/dashboard`
//!   preserving the query string.
//! * `POST /api/chat` — JSON `{session_id?, message}`; streams `text/event-stream` frames
//!   (`delta`, `reasoning`, `tool_start`, `tool_result`, `done`, `error`).
//! * `GET /api/events?session=` — long-lived SSE subscription to the same chat frames, with
//!   `Last-Event-ID` replay out of a bounded per-session ring.
//! * `POST /api/files` — raw or multipart upload with a size cap, a generated name, a refused
//!   executable extension, and create-only publishing (an existing file is never replaced).
//!
//! Every `/api/*` route requires the startup token, presented as `Authorization: Bearer …` or
//! as the `hermes_web_session` cookie issued on static responses. `/dashboard` and `/dashboard/`
//! accept the startup token once as `?token=` (browser bootstrap) and then set the cookie; they
//! are gated by the same rule: they render profile data and are not static assets. Without a
//! static asset dir, the server root `/` redirects to `/dashboard` preserving the query string
//! (with one, it serves the static `index.html`). Static assets do not require
//! it. Comparisons are constant-time and the 401 body is identical for a missing and a wrong
//! credential. The token itself is printed once by [`WebServer::bind`]; the cookie carries a
//! one-way derivation, never the token.

use crate::agent::{Agent, AgentToolOptions, TurnEvent};
use crate::dashboard::{self, PanelOptions};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::provider::{default_provider_registry, Provider, ProviderRoute};
use crate::tools::CancelToken;
use crate::util::path_safety;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant as TokioInstant;

/// Cookie carrying the browser credential issued by the server.
pub const WEB_SESSION_COOKIE: &str = "hermes_web_session";

const DEFAULT_MAX_HEADER_BYTES: usize = 32 * 1024;
const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const DEFAULT_MAX_CONNECTIONS: usize = 64;
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REQUESTS_PER_CONNECTION: usize = 100;
const MAX_HEADERS: usize = 100;
const MAX_TARGET_BYTES: usize = 8 * 1024;
const MAX_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_SESSION_ID_BYTES: usize = 200;
const MAX_SSE_HISTORY: usize = 256;
/// Room for multipart headers, boundaries and the raw `Content-Type` envelope above the file cap.
const MAX_MULTIPART_OVERHEAD: usize = 64 * 1024;
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
const MAX_LIST_LIMIT: u32 = 200;
const MAX_PAGE_LIMIT: u32 = 500;
const MAX_SEARCH_LIMIT: u32 = 100;
const COOKIE_DERIVATION_LABEL: &[u8] = b"hermes-web-cookie-v1";

/// Creates a provider for one chat turn. The closure runs inside the turn's blocking worker, so
/// the returned boxed provider never crosses threads; the factory itself is shareable.
pub type ProviderFactory =
    Arc<dyn Fn(&ProviderRoute) -> Result<Box<dyn Provider>, AppError> + Send + Sync>;

/// Listener and policy for one profile's browser surface.
#[derive(Clone)]
pub struct WebServerConfig {
    pub bind_addr: SocketAddr,
    pub profile: ProfileHome,
    /// Directory served for non-`/api` paths. `None` disables static serving (404).
    pub static_dir: Option<PathBuf>,
    /// Directory uploads are written to. Created private on bind when missing.
    pub upload_dir: PathBuf,
    /// Provider route used for chat. When `None`, bind tries the profile's configured route.
    pub provider: Option<ProviderRoute>,
    /// Override provider construction (tests, embedding hosts). `None` uses the built-in
    /// registry, exactly like the CLI chat path.
    pub provider_factory: Option<ProviderFactory>,
    /// Startup credential. `None` mints a fresh 256-bit token at construction.
    pub token: Option<String>,
    /// Shared gateway ticket store for headless `hermex serve` / SSH remote attach.
    /// When present, `POST /api/remote/ticket` mints an interactive WebSocket ticket.
    pub remote_tickets: Option<Arc<crate::gateway::TicketStore>>,
    /// Suppress the human startup line (JSON readiness callers print their own one-line document).
    pub quiet_startup: bool,
    pub max_header_bytes: usize,
    pub max_body_bytes: usize,
    pub max_upload_bytes: usize,
    pub max_connections: usize,
    pub read_timeout: Duration,
    pub turn_timeout: Duration,
}

impl WebServerConfig {
    pub fn new(profile: ProfileHome) -> Self {
        Self {
            bind_addr: "127.0.0.1:0"
                .parse()
                .expect("loopback ephemeral address is valid"),
            upload_dir: profile.home.join("uploads"),
            profile,
            static_dir: None,
            provider: None,
            provider_factory: None,
            token: None,
            remote_tickets: None,
            quiet_startup: false,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            read_timeout: DEFAULT_READ_TIMEOUT,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
        }
    }
}

/// One-shot shutdown signal, cloneable into whatever task decides the server should stop.
#[derive(Clone)]
pub struct ShutdownToken {
    sender: watch::Sender<bool>,
}

impl ShutdownToken {
    pub fn shutdown(&self) {
        let _ = self.sender.send(true);
    }

    /// Resolve once the token fires (immediately when it already fired).
    pub async fn fired(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

struct OAuthSessionEntry {
    provider: String,
    session: Arc<crate::provider::plugin::ExternalLoginSession>,
}

#[derive(Clone)]
struct DeviceSessionStatus {
    status: String,
    error_message: Option<String>,
    user_code: String,
    verification_url: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    poll_interval: u64,
}

struct DeviceSessionEntry {
    provider: String,
    status: Arc<Mutex<DeviceSessionStatus>>,
}

/// A Sign in with ChatGPT session: the browser opens the authorization URL and
/// the redirect lands on Hermex's own loopback listener.
#[derive(Clone)]
struct SiwcSessionStatus {
    status: String,
    error_message: Option<String>,
    auth_url: String,
    expires_in: u64,
    poll_interval: u64,
}

struct SiwcSessionEntry {
    provider: String,
    status: Arc<Mutex<SiwcSessionStatus>>,
}

struct ServerState {
    config: WebServerConfig,
    token: String,
    cookie: String,
    started: Instant,
    bus: EventBus,
    factory: ProviderFactory,
    oauth_sessions: Mutex<HashMap<String, OAuthSessionEntry>>,
    oauth_device_sessions: Mutex<HashMap<String, DeviceSessionEntry>>,
    oauth_siwc_sessions: Mutex<HashMap<String, SiwcSessionEntry>>,
}

/// Bound but not-yet-running server.
pub struct WebServerRuntime {
    listener: TcpListener,
    local_addr: SocketAddr,
    state: Arc<ServerState>,
    shutdown_sender: watch::Sender<bool>,
    shutdown_receiver: watch::Receiver<bool>,
}

impl WebServerRuntime {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn token(&self) -> &str {
        &self.state.token
    }

    /// In-process access for the trusted desktop command. The network listener
    /// continues to authenticate its own callers independently.
    pub fn desktop_api(&self) -> DesktopApi {
        DesktopApi {
            state: Arc::clone(&self.state),
            permits: Arc::new(Semaphore::new(self.state.config.max_connections.max(1))),
        }
    }

    pub fn shutdown_handle(&self) -> ShutdownToken {
        ShutdownToken {
            sender: self.shutdown_sender.clone(),
        }
    }

    /// Serve until Ctrl-C.
    pub async fn run(self) -> Result<(), AppError> {
        self.run_until(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    }

    /// Serve until `shutdown` resolves or the runtime's [`ShutdownToken`] fires. In-flight
    /// connections are aborted after the listener stops accepting.
    pub async fn run_until<F>(mut self, shutdown: F) -> Result<(), AppError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut shutdown = Box::pin(shutdown);
        let max_connections = self.state.config.max_connections.max(1);
        let permits = Arc::new(Semaphore::new(max_connections));
        let mut children = JoinSet::new();
        let result = loop {
            tokio::select! {
                _ = &mut shutdown => break Ok(()),
                changed = self.shutdown_receiver.changed() => {
                    match changed {
                        Ok(()) if *self.shutdown_receiver.borrow() => break Ok(()),
                        Ok(()) => {}
                        Err(_) => break Ok(()),
                    }
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            match Arc::clone(&permits).try_acquire_owned() {
                                Ok(permit) => {
                                    let state = Arc::clone(&self.state);
                                    children.spawn(async move {
                                        let _permit = permit;
                                        serve_connection(stream, state).await;
                                    });
                                }
                                Err(_) => refuse_connection(stream),
                            }
                        }
                        Err(error) => break Err(AppError::Io(error)),
                    }
                }
                Some(_) = children.join_next() => {}
            }
        };
        children.abort_all();
        while children.join_next().await.is_some() {}
        result
    }
}

pub struct DesktopApi {
    state: Arc<ServerState>,
    permits: Arc<Semaphore>,
}

impl DesktopApi {
    pub async fn request(
        &self,
        method: &str,
        target: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| "desktop API is busy")?;
        if method.is_empty()
            || method.len() > 32
            || !method.bytes().all(is_token_byte)
            || target.len() > MAX_TARGET_BYTES
            || target
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b' ')
        {
            return Err("invalid desktop API request".into());
        }
        let head = format!(
            "{} {target} HTTP/1.1\r\nContent-Type: application/json",
            method.to_ascii_uppercase()
        );
        let parsed = parse_head(head.as_bytes()).map_err(|error| error.message)?;
        if !parsed.path.starts_with("/api/") {
            return Err("desktop API requests require an /api/ path".into());
        }
        let body = match body.filter(|value| !value.is_null()) {
            Some(value) => serde_json::to_vec(value).map_err(|error| error.to_string())?,
            None => Vec::new(),
        };
        if body.len() > self.state.config.max_body_bytes {
            return Err("desktop API request body too large".into());
        }
        let request = Request {
            method: parsed.method,
            path: parsed.path,
            query: parsed.query,
            version: parsed.version,
            headers: parsed.headers,
            body,
            keep_alive: false,
        };
        let response = dispatch(&self.state, &request, AuthKind::Bearer).await;
        if response.status == 404 {
            return Ok(
                json!({"hermesIpc": "not-found", "message": "API route or resource not found"}),
            );
        }
        if !(200..300).contains(&response.status) {
            let detail = String::from_utf8_lossy(&response.body)
                .chars()
                .take(200)
                .collect::<String>();
            return Ok(
                json!({"hermesIpc": "error", "message": format!("backend returned {}: {detail}", response.status)}),
            );
        }
        let value: Value = if request.method == "HEAD" || response.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&response.body)
                .map_err(|error| format!("invalid API response: {error}"))?
        };
        Ok(json!({"hermesIpc": "ok", "value": value}))
    }
}

/// The unbound server facade.
pub struct WebServer {
    config: WebServerConfig,
}

impl WebServer {
    pub fn new(mut config: WebServerConfig) -> Self {
        if config.token.as_deref().is_none_or(|token| token.is_empty()) {
            config.token = Some(generate_token());
        }
        if config.max_connections == 0 {
            config.max_connections = 1;
        }
        Self { config }
    }

    /// The startup token. Printed once by [`Self::bind`]; never included in a response body.
    pub fn token(&self) -> &str {
        self.config
            .token
            .as_deref()
            .expect("WebServer::new always installs a token")
    }

    pub async fn bind(mut self) -> Result<WebServerRuntime, AppError> {
        if !self.config.bind_addr.ip().is_loopback() {
            return Err(AppError::InvalidInput(
                "web server binds must be loopback addresses".to_owned(),
            ));
        }
        self.config.profile.ensure()?;
        if self.config.provider.is_none() {
            self.config.provider = configured_provider_route(&self.config.profile);
        }
        let factory = self
            .config
            .provider_factory
            .clone()
            .unwrap_or_else(|| default_provider_factory(self.config.profile.clone()));
        ensure_private_upload_dir(&self.config.upload_dir)?;
        let listener = TcpListener::bind(self.config.bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let token = self.config.token.clone().unwrap_or_else(generate_token);
        let cookie = cookie_for(&token);
        let state = Arc::new(ServerState {
            config: self.config,
            token: token.clone(),
            cookie,
            started: Instant::now(),
            bus: EventBus::default(),
            factory,
            oauth_sessions: Mutex::new(HashMap::new()),
            oauth_device_sessions: Mutex::new(HashMap::new()),
            oauth_siwc_sessions: Mutex::new(HashMap::new()),
        });
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        // One startup line: the operator needs the credential, and it must never be logged again.
        if !state.config.quiet_startup {
            println!(
                "hermex web server listening on http://{local_addr} (profile {}); access token: {token}",
                state.config.profile.name
            );
        }
        Ok(WebServerRuntime {
            listener,
            local_addr,
            state,
            shutdown_sender,
            shutdown_receiver,
        })
    }
}

fn configured_provider_name(home: &ProfileHome) -> String {
    let Ok(config) = crate::config::load(home, false) else {
        return String::new();
    };
    match config.get("model") {
        Some(serde_yaml::Value::Mapping(map)) => map
            .get(serde_yaml::Value::String("provider".into()))
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

/// Legacy config using a provider Hermex deliberately does not host locally: return the
/// migration message instead of crashing or calling official endpoints.
pub(crate) fn configured_provider_removed_message(home: &ProfileHome) -> Option<&'static str> {
    crate::provider::runtime::removed_provider_message(&configured_provider_name(home))
}

pub fn configured_provider_route(home: &ProfileHome) -> Option<ProviderRoute> {
    let config = crate::config::load(home, false).ok()?;
    if let Ok(mut route) = crate::provider::route(&config, None, None) {
        if route.base_url.is_none() {
            route.base_url = crate::provider::runtime::default_base_url(&route.provider);
        }
        return Some(route);
    }
    // Catalog API-key providers (openrouter, fireworks, xai, openai, ...) are not in the small
    // deterministic default registry; resolve them with the catalog base URL + model so the
    // embedded gateway can drive real OpenAI-compatible turns with a saved bearer credential.
    let model_value = config.get("model");
    let (configured_model, configured_provider) = match model_value {
        Some(serde_yaml::Value::Mapping(map)) => (
            map.get(serde_yaml::Value::String("default".into()))
                .or_else(|| map.get(serde_yaml::Value::String("model".into())))
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            map.get(serde_yaml::Value::String("provider".into()))
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
        ),
        Some(serde_yaml::Value::String(single)) => (single.clone(), String::new()),
        _ => (String::new(), String::new()),
    };
    if configured_provider.is_empty() {
        return None;
    }
    let entry = crate::provider::catalog::find(&configured_provider)?;
    if entry.base_url.trim().is_empty() {
        return None;
    }
    let model = if configured_model.trim().is_empty() {
        entry.default_model.clone().unwrap_or_default()
    } else {
        configured_model
    };
    if model.trim().is_empty() {
        return None;
    }
    Some(ProviderRoute {
        provider: configured_provider,
        model,
        base_url: Some(entry.base_url.clone()),
    })
}

/// Resolve the provider credential (profile `.env` then `auth.json`) for a provider id.
pub fn configured_provider_api_key(home: &ProfileHome, provider: &str) -> Option<String> {
    use crate::provider::auth::{
        resolve_provider_credential, MapEnvironment, ProviderCredentialRequest,
    };
    let mut map = MapEnvironment::new();
    if let Ok(text) = std::fs::read_to_string(home.home.join(".env")) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = trimmed.split_once('=') {
                let key = key.trim();
                let value = value.trim();
                if !key.is_empty() && !value.is_empty() {
                    map = map.with(key, value);
                }
            }
        }
    }
    for (key, value) in std::env::vars() {
        map = map.with(key, value);
    }
    let request = ProviderCredentialRequest {
        provider,
        env: &map,
        home: Some(home),
        qwen_token_path: None,
    };
    resolve_provider_credential(&request)
        .ok()
        .map(|credential| credential.key.expose().to_owned())
}

fn default_provider_factory(home: ProfileHome) -> ProviderFactory {
    Arc::new(move |route| {
        let canonical = crate::provider::runtime::canonical_provider(&route.provider);
        if canonical == "mock" {
            return default_provider_registry().resolve(route);
        }
        if crate::provider::runtime::supports(&canonical)
            || crate::custom_endpoints::provider_entry(&home, &route.provider).is_some()
        {
            return crate::provider::runtime::build_provider(&home, route);
        }
        default_provider_registry().resolve(route)
    })
}

fn generate_token() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn cookie_for(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.update(COOKIE_DERIVATION_LABEL);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Constant-time equality over fixed-size digests, so neither content nor length leaks through
/// comparison timing.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let left = Sha256::digest(left);
    let right = Sha256::digest(right);
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

fn ensure_private_upload_dir(path: &Path) -> Result<(), AppError> {
    if !path.exists() {
        fs::create_dir_all(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    if !path.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "upload path is not a directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn refuse_connection(stream: TcpStream) {
    // Best effort, non-blocking: a full admission table must not spawn more work. Finishing the
    // write half gives the client the 503 before the close, without reading its request.
    let _ = stream.try_write(
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    if let Ok(stream) = stream.into_std() {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RequestFailure {
    status: u16,
    message: &'static str,
}

impl RequestFailure {
    fn new(status: u16, message: &'static str) -> Self {
        Self { status, message }
    }
}

struct Conn {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Conn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    fn deadline(&self, timeout: Duration) -> TokioInstant {
        TokioInstant::now() + timeout
    }

    async fn fill(&mut self, deadline: TokioInstant) -> io::Result<usize> {
        let mut chunk = [0_u8; 8 * 1024];
        loop {
            match tokio::time::timeout_at(deadline, self.stream.readable()).await {
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "request read timed out",
                    ))
                }
                Ok(Err(error)) => return Err(error),
                Ok(Ok(())) => {}
            }
            match self.stream.try_read(&mut chunk) {
                Ok(0) => return Ok(0),
                Ok(read) => {
                    self.buffer.extend_from_slice(&chunk[..read]);
                    return Ok(read);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Read one request head (without the blank-line terminator). `Ok(None)` means the peer
    /// closed cleanly between requests.
    async fn read_head(
        &mut self,
        max_header_bytes: usize,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, RequestFailure> {
        let deadline = self.deadline(timeout);
        loop {
            if let Some(position) = find_bytes(&self.buffer, b"\r\n\r\n") {
                if position > max_header_bytes {
                    return Err(RequestFailure::new(431, "request header too large"));
                }
                let tail = self.buffer.split_off(position + 4);
                let mut head = std::mem::take(&mut self.buffer);
                self.buffer = tail;
                head.truncate(head.len() - 4);
                return Ok(Some(head));
            }
            if self.buffer.len() > max_header_bytes {
                return Err(RequestFailure::new(431, "request header too large"));
            }
            match self.fill(deadline).await {
                Ok(0) if self.buffer.is_empty() => return Ok(None),
                Ok(0) => return Err(RequestFailure::new(400, "incomplete request headers")),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(RequestFailure::new(408, "request read timed out"))
                }
                Err(_) => return Err(RequestFailure::new(400, "request read failed")),
            }
        }
    }

    async fn read_body(
        &mut self,
        length: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, RequestFailure> {
        let deadline = self.deadline(timeout);
        let mut body = Vec::with_capacity(length.min(64 * 1024));
        let take = length.min(self.buffer.len());
        body.extend_from_slice(&self.buffer[..take]);
        self.buffer.drain(..take);
        while body.len() < length {
            match self.fill(deadline).await {
                Ok(0) => return Err(RequestFailure::new(400, "incomplete request body")),
                Ok(_) => {
                    let remaining = length - body.len();
                    let take = remaining.min(self.buffer.len());
                    body.extend_from_slice(&self.buffer[..take]);
                    self.buffer.drain(..take);
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(RequestFailure::new(408, "request read timed out"))
                }
                Err(_) => return Err(RequestFailure::new(400, "request read failed")),
            }
        }
        Ok(body)
    }

    async fn write_all(&mut self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        let deadline = self.deadline(timeout);
        let mut remaining = bytes;
        while !remaining.is_empty() {
            match tokio::time::timeout_at(deadline, self.stream.writable()).await {
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "response write timed out",
                    ))
                }
                Ok(Err(error)) => return Err(error),
                Ok(Ok(())) => {}
            }
            match self.stream.try_write(remaining) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "peer closed while writing",
                    ))
                }
                Ok(written) => remaining = &remaining[written..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn into_stream(self) -> TcpStream {
        self.stream
    }
}

struct ParsedHead {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    version: String,
    headers: Vec<(String, String)>,
    content_length: usize,
    keep_alive: bool,
    expect_continue: bool,
}

fn parse_head(head: &[u8]) -> Result<ParsedHead, RequestFailure> {
    let text = std::str::from_utf8(head)
        .map_err(|_| RequestFailure::new(400, "request headers must be UTF-8"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| RequestFailure::new(400, "missing request line"))?;
    if request_line.len() > MAX_TARGET_BYTES + 64 {
        return Err(RequestFailure::new(414, "request target too long"));
    }
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|method| !method.is_empty())
        .ok_or_else(|| RequestFailure::new(400, "missing method"))?;
    let target = parts
        .next()
        .filter(|target| !target.is_empty())
        .ok_or_else(|| RequestFailure::new(400, "missing request target"))?;
    let version = parts
        .next()
        .ok_or_else(|| RequestFailure::new(400, "missing HTTP version"))?;
    if parts.next().is_some() {
        return Err(RequestFailure::new(400, "malformed request line"));
    }
    if !method.bytes().all(is_token_byte) {
        return Err(RequestFailure::new(400, "malformed method"));
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(RequestFailure::new(400, "unsupported HTTP version"));
    }
    if !target.starts_with('/') {
        return Err(RequestFailure::new(
            400,
            "request target must be origin-form",
        ));
    }
    if target.len() > MAX_TARGET_BYTES {
        return Err(RequestFailure::new(414, "request target too long"));
    }
    if target.contains('#') {
        return Err(RequestFailure::new(
            400,
            "request target must not contain a fragment",
        ));
    }
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let path = percent_decode(raw_path, false)
        .ok_or_else(|| RequestFailure::new(400, "malformed request path"))?;
    let query = match raw_query {
        Some(raw) => parse_query(raw)?,
        None => Vec::new(),
    };

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut connection_value: Option<String> = None;
    let mut expect_continue = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(RequestFailure::new(
                400,
                "folded request headers are unsupported",
            ));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| RequestFailure::new(400, "malformed request header"))?;
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(RequestFailure::new(400, "malformed request header name"));
        }
        let value = value.trim_matches(|character| character == ' ' || character == '\t');
        if value
            .chars()
            .any(|character| character.is_control() && character != '\t')
        {
            return Err(RequestFailure::new(400, "unsafe request header value"));
        }
        let name = name.to_ascii_lowercase();
        if headers.len() >= MAX_HEADERS {
            return Err(RequestFailure::new(431, "too many request headers"));
        }
        match name.as_str() {
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(RequestFailure::new(400, "malformed content-length"));
                }
                let parsed: usize = value
                    .parse()
                    .map_err(|_| RequestFailure::new(413, "request body too large"))?;
                if let Some(previous) = content_length {
                    if previous != parsed {
                        return Err(RequestFailure::new(400, "conflicting content-length"));
                    }
                }
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                return Err(RequestFailure::new(400, "transfer-encoding is unsupported"))
            }
            "connection" => connection_value = Some(value.to_ascii_lowercase()),
            "expect" if value.eq_ignore_ascii_case("100-continue") => {
                expect_continue = true;
            }
            "expect" => {}
            _ => {}
        }
        headers.push((name, value.to_owned()));
    }

    let keep_alive = if version == "HTTP/1.1" {
        !connection_value
            .as_deref()
            .is_some_and(|value| header_list_contains(value, "close"))
    } else {
        connection_value
            .as_deref()
            .is_some_and(|value| header_list_contains(value, "keep-alive"))
    };

    Ok(ParsedHead {
        method: method.to_owned(),
        path,
        query,
        version: version.to_owned(),
        headers,
        content_length: content_length.unwrap_or(0),
        keep_alive,
        expect_continue,
    })
}

fn is_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
    ) || byte.is_ascii_alphanumeric()
}

fn header_list_contains(value: &str, token: &str) -> bool {
    value
        .split(',')
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

fn parse_query(raw: &str) -> Result<Vec<(String, String)>, RequestFailure> {
    let mut query = Vec::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key, true)
            .ok_or_else(|| RequestFailure::new(400, "malformed query string"))?;
        let value = percent_decode(value, true)
            .ok_or_else(|| RequestFailure::new(400, "malformed query string"))?;
        query.push((key, value));
    }
    Ok(query)
}

fn percent_decode(input: &str, plus_as_space: bool) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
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

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

pub(crate) struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    close_connection: bool,
}

impl Response {
    pub(crate) fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            close_connection: false,
        }
    }

    pub(crate) fn json(status: u16, value: &Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        let mut response = Self::new(status);
        response.headers.push((
            "content-type".to_owned(),
            "application/json; charset=utf-8".to_owned(),
        ));
        response
            .headers
            .push(("cache-control".to_owned(), "no-store".to_owned()));
        response.body = body;
        response
    }

    pub(crate) fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }

    pub(crate) fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        let mut response = Self::new(status);
        response
            .headers
            .push(("content-type".to_owned(), content_type.to_owned()));
        response.body = body;
        response
    }

    pub(crate) fn text(status: u16, message: &str) -> Self {
        let mut response = Self::new(status);
        response.headers.push((
            "content-type".to_owned(),
            "text/plain; charset=utf-8".to_owned(),
        ));
        response.body = message.as_bytes().to_vec();
        response
    }

    /// Server-rendered HTML: never cached, no script, inline stylesheet only.
    fn html(body: String) -> Self {
        let mut response = Self::new(200);
        response.headers.push((
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        ));
        response
            .headers
            .push(("cache-control".to_owned(), "no-store".to_owned()));
        response.headers.push((
            "content-security-policy".to_owned(),
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"
                .to_owned(),
        ));
        response.body = body.into_bytes();
        response
    }

    pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
        self.header_mut(name, value);
        self
    }

    pub(crate) fn set_header(mut self, name: &str, value: &str) -> Self {
        if let Some(existing) = self
            .headers
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            existing.1 = value.to_owned();
        } else {
            self.header_mut(name, value);
        }
        self
    }

    fn header_mut(&mut self, name: &str, value: &str) {
        self.headers.push((name.to_owned(), value.to_owned()));
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

async fn write_response(
    conn: &mut Conn,
    response: &Response,
    head_only: bool,
    keep_alive: bool,
    timeout: Duration,
) -> io::Result<()> {
    let mut head = String::new();
    let _ = write!(
        head,
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason_phrase(response.status)
    );
    for (name, value) in &response.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !response.has_header("content-length") {
        let _ = write!(head, "content-length: {}\r\n", response.body.len());
    }
    if !response.has_header("x-content-type-options") {
        let _ = write!(head, "x-content-type-options: nosniff\r\n");
    }
    let keep_alive = keep_alive && !response.close_connection;
    let _ = write!(
        head,
        "connection: {}\r\n\r\n",
        if keep_alive { "keep-alive" } else { "close" }
    );
    conn.write_all(head.as_bytes(), timeout).await?;
    if !head_only && !response.body.is_empty() {
        conn.write_all(&response.body, timeout).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Connection loop and dispatch
// ---------------------------------------------------------------------------

async fn serve_connection(stream: TcpStream, state: Arc<ServerState>) {
    // Headers and body are separate writes. Avoid waiting for a delayed ACK
    // before sending the body of a small response.
    let _ = stream.set_nodelay(true);
    let mut conn = Conn::new(stream);
    for remaining in (0..MAX_REQUESTS_PER_CONNECTION).rev() {
        let head = match conn
            .read_head(state.config.max_header_bytes, state.config.read_timeout)
            .await
        {
            Ok(Some(head)) => head,
            Ok(None) => return,
            Err(failure) => {
                let response = Response::text(failure.status, failure.message).close();
                let _ = write_response(
                    &mut conn,
                    &response,
                    false,
                    false,
                    state.config.read_timeout,
                )
                .await;
                return;
            }
        };
        let parsed = match parse_head(&head) {
            Ok(parsed) => parsed,
            Err(failure) => {
                let response = Response::text(failure.status, failure.message).close();
                let _ = write_response(
                    &mut conn,
                    &response,
                    false,
                    false,
                    state.config.read_timeout,
                )
                .await;
                return;
            }
        };
        let dashboard_shell = is_dashboard_page_path(&parsed.path);
        let requires_auth =
            parsed.path == "/api" || parsed.path.starts_with("/api/") || dashboard_shell;
        let mut authentication = authenticate(&state, &parsed.headers);
        if authentication == AuthKind::Missing && dashboard_shell {
            if let Some((_, token)) = parsed.query.iter().find(|(key, _)| key == "token") {
                if constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
                    authentication = AuthKind::Bearer;
                }
            }
        }
        if requires_auth && authentication == AuthKind::Missing {
            let response = Response::error(401, "unauthorized")
                .header("www-authenticate", "Bearer")
                .close();
            let _ = write_response(
                &mut conn,
                &response,
                parsed.method == "HEAD",
                false,
                state.config.read_timeout,
            )
            .await;
            return;
        }
        let limit = if parsed.method == "POST" && parsed.path == "/api/files" {
            state
                .config
                .max_upload_bytes
                .saturating_add(MAX_MULTIPART_OVERHEAD)
        } else if parsed.method == "POST"
            && matches!(
                parsed.path.as_str(),
                "/api/fs/write-text" | "/api/fs/export-report"
            )
        {
            state
                .config
                .max_body_bytes
                .max(crate::web_fs::FS_TEXT_WRITE_MAX_BYTES + MAX_MULTIPART_OVERHEAD)
        } else if parsed.method == "POST" && parsed.path == "/api/chat/image-upload" {
            state
                .config
                .max_body_bytes
                .max(crate::web_media::CHAT_IMAGE_BODY_MAX_BYTES + MAX_MULTIPART_OVERHEAD)
        } else if parsed.method == "POST" && parsed.path == "/api/chat/media-upload" {
            state
                .config
                .max_body_bytes
                .max(crate::web_media::CHAT_MEDIA_BODY_MAX_BYTES + MAX_MULTIPART_OVERHEAD)
        } else {
            state.config.max_body_bytes
        };
        if parsed.content_length > limit {
            let response = Response::text(413, "request body too large").close();
            let _ = write_response(
                &mut conn,
                &response,
                parsed.method == "HEAD",
                false,
                state.config.read_timeout,
            )
            .await;
            return;
        }
        if parsed.expect_continue
            && parsed.content_length > 0
            && conn
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n", state.config.read_timeout)
                .await
                .is_err()
        {
            return;
        }
        let body = match conn
            .read_body(parsed.content_length, state.config.read_timeout)
            .await
        {
            Ok(body) => body,
            Err(failure) => {
                let response = Response::text(failure.status, failure.message).close();
                let _ = write_response(
                    &mut conn,
                    &response,
                    false,
                    false,
                    state.config.read_timeout,
                )
                .await;
                return;
            }
        };
        let request = Request {
            method: parsed.method.clone(),
            path: parsed.path.clone(),
            query: parsed.query,
            version: parsed.version,
            headers: parsed.headers,
            body,
            keep_alive: parsed.keep_alive,
        };
        let head_only = request.method == "HEAD";

        if request.method == "POST" && request.path == "/api/chat" {
            serve_chat(state, conn, request, authentication).await;
            return;
        }
        if request.method == "GET" && request.path == "/api/events" {
            serve_events(state, conn, request, authentication).await;
            return;
        }

        let request_id = crate::logging::new_request_id();
        let started = Instant::now();
        let profile = crate::web_common::profile_for(&state.config.profile, &request)
            .map(|profile| profile.name)
            .unwrap_or_else(|_| state.config.profile.name.clone());
        let correlation = crate::logging::Correlation::new()
            .request(request_id.clone())
            .session(
                request
                    .query_param("session")
                    .or_else(|| request.query_param("session_id"))
                    .unwrap_or("")
                    .to_owned(),
            );
        // Async dispatch may hop worker threads, so the thread-local correlation scope is not
        // used here; the request/session ids are passed explicitly to the log record.
        let response = dispatch(&state, &request, authentication).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let level = if response.status >= 500 {
            crate::logging::LogLevel::Error
        } else if response.status >= 400 || elapsed_ms >= 1000 {
            crate::logging::LogLevel::Warn
        } else {
            crate::logging::LogLevel::Debug
        };
        crate::logging::log_with_correlation(
            &correlation,
            "web",
            level,
            format!("{} {}", request.method, request.path),
            &[
                ("status", serde_json::json!(response.status)),
                ("duration_ms", serde_json::json!(elapsed_ms)),
                ("profile", serde_json::json!(profile)),
            ],
        );
        let keep_alive = remaining > 0
            && request.keep_alive
            && !response.close_connection
            && request.version == "HTTP/1.1";
        if write_response(
            &mut conn,
            &response,
            head_only,
            keep_alive,
            state.config.read_timeout,
        )
        .await
        .is_err()
        {
            return;
        }
        if !keep_alive {
            return;
        }
    }
}

impl Response {
    fn close(mut self) -> Self {
        self.close_connection = true;
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    Missing,
    Bearer,
    Cookie,
}

fn authenticate(state: &ServerState, headers: &[(String, String)]) -> AuthKind {
    if let Some(token) = bearer_token(headers) {
        if constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
            return AuthKind::Bearer;
        }
    }
    if let Some(value) = cookie_value(headers, WEB_SESSION_COOKIE) {
        if constant_time_eq(value.as_bytes(), state.cookie.as_bytes()) {
            return AuthKind::Cookie;
        }
    }
    AuthKind::Missing
}

fn bearer_token(headers: &[(String, String)]) -> Option<&str> {
    let value = headers
        .iter()
        .find(|(name, _)| name == "authorization")
        .map(|(_, value)| value.as_str())?;
    let mut parts = value.splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    let token = parts.next()?.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

fn cookie_value<'a>(headers: &'a [(String, String)], wanted: &str) -> Option<&'a str> {
    for (name, value) in headers {
        if name != "cookie" {
            continue;
        }
        for part in value.split(';') {
            let part = part.trim();
            if let Some((name, value)) = part.split_once('=') {
                if name.trim() == wanted {
                    return Some(value.trim());
                }
            }
        }
    }
    None
}

#[derive(Clone)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Vec<(String, String)>,
    pub(crate) version: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    keep_alive: bool,
}

impl Request {
    #[cfg(test)]
    pub(crate) fn for_test(method: &str, path: &str, query: Vec<(String, String)>) -> Self {
        Request {
            method: method.to_owned(),
            path: path.to_owned(),
            query,
            version: "HTTP/1.1".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
            keep_alive: false,
        }
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn query_param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn oauth_detail(status: u16, detail: impl Into<String>) -> Response {
    Response::json(status, &json!({"detail": detail.into()}))
}

fn oauth_json_body(request: &Request) -> Result<Value, Response> {
    if request.body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => Ok(Value::Object(map)),
        Ok(_) => Err(oauth_detail(400, "request body must be a JSON object")),
        Err(_) => Err(oauth_detail(400, "invalid JSON body")),
    }
}

fn new_oauth_session_id() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `GET /api/providers/oauth` (L16-12): the provider card catalog with the `cli_login`/`cli_missing`
/// extras derived from registered external-process profiles.
fn profile_env_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".env")
}

pub(crate) fn read_profile_env(
    home: &std::path::Path,
) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(profile_env_path(home)) else {
        return map;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                map.insert(key.to_owned(), value.trim().to_owned());
            }
        }
    }
    map
}

pub(crate) fn write_profile_env(
    home: &std::path::Path,
    map: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    let path = profile_env_path(home);
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err("refusing to write through a symlink .env".to_owned());
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = String::new();
    for (key, value) in map {
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
    let tmp = path.with_extension("env.tmp");
    std::fs::write(&tmp, out).map_err(|error| format!("write .env failed: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|error| format!("replace .env failed: {error}"))?;
    Ok(())
}

fn config_api_route(state: &Arc<ServerState>, request: &Request) -> Response {
    use crate::config_store::{ConfigLayer, ConfigStore, OnReadError};
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let home = &profile;
    match (request.path.as_str(), request.method.as_str()) {
        ("/api/config", "GET") | ("/api/config", "HEAD") => {
            match ConfigStore::for_home(home.home.clone()).read(
                ConfigLayer::Merged,
                OnReadError::Recover,
                true,
                false,
            ) {
                Ok(value) => match serde_json::to_value(&value) {
                    Ok(json_value) => Response::json(200, &json_value),
                    Err(error) => Response::error(500, &error.to_string()),
                },
                Err(error) => Response::error(500, &error.to_string()),
            }
        }
        ("/api/config", "PUT") => {
            let body = match oauth_json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(incoming) = body.get("config") else {
                return Response::error(400, "config object is required");
            };
            if !incoming.is_object() {
                return Response::error(400, "config must be a JSON object");
            }
            let store = ConfigStore::for_home(home.home.clone());
            let mut raw = match store.read(ConfigLayer::Raw, OnReadError::Empty, false, true) {
                Ok(value) => value,
                Err(error) => return Response::error(500, &error.to_string()),
            };
            if !matches!(raw, serde_yaml::Value::Mapping(_)) {
                raw = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
            }
            let incoming_yaml = match serde_yaml::to_value(incoming) {
                Ok(value) => value,
                Err(error) => return Response::error(400, &error.to_string()),
            };
            crate::config::merge_values(&mut raw, incoming_yaml);
            let mut raw_json = serde_json::to_value(&raw).unwrap_or_else(|_| json!({}));
            if let Some(unset) = body.get("unset").and_then(Value::as_array) {
                for path in unset {
                    let Some(parts) = path.as_array() else {
                        continue;
                    };
                    let keys: Vec<String> = parts
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    if keys.is_empty() || keys.len() != parts.len() {
                        continue;
                    }
                    remove_config_path(&mut raw_json, &keys);
                }
                raw = match serde_yaml::to_value(&raw_json) {
                    Ok(value) => value,
                    Err(error) => return Response::error(500, &error.to_string()),
                };
            }
            match crate::config::atomic_write(&store.config_path(), &raw) {
                Ok(()) => {
                    store.invalidate();
                    Response::json(200, &json!({"ok": true}))
                }
                Err(error) => Response::error(500, &error.to_string()),
            }
        }
        ("/api/config/defaults", "GET") | ("/api/config/defaults", "HEAD") => {
            match serde_json::to_value(crate::config::default_config()) {
                Ok(value) => Response::json(200, &value),
                Err(error) => Response::error(500, &error.to_string()),
            }
        }
        ("/api/config/issues", "GET") | ("/api/config/issues", "HEAD") => {
            Response::json(200, &json!({"issues": []}))
        }
        ("/api/config/schema", "GET") | ("/api/config/schema", "HEAD") => {
            let mut fields = serde_json::Map::new();
            let defaults = match serde_json::to_value(crate::config::default_config()) {
                Ok(value) => value,
                Err(error) => return internal_error(AppError::Config(error.to_string())),
            };
            collect_config_fields(&defaults, "", &mut fields);
            let categories: std::collections::BTreeSet<_> = fields
                .values()
                .filter_map(|field| field["category"].as_str())
                .collect();
            Response::json(
                200,
                &json!({"fields": fields, "category_order": categories}),
            )
        }
        _ => Response::error(404, "not found"),
    }
}

fn collect_config_fields(value: &Value, path: &str, fields: &mut serde_json::Map<String, Value>) {
    if let Some(children) = value.as_object() {
        for (key, value) in children {
            if key.starts_with('_') || key.contains('.') {
                continue;
            }
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            collect_config_fields(value, &child, fields);
        }
        return;
    }
    let kind = match value {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        _ => "string",
    };
    let category = path
        .split_once('.')
        .map_or("general", |(category, _)| category);
    fields.insert(
        path.to_owned(),
        json!({
            "type": kind,
            "category": category,
            "description": path.replace('.', " / ").replace('_', " "),
        }),
    );
}

fn remove_config_path(value: &mut Value, keys: &[String]) {
    let Some((head, tail)) = keys.split_first() else {
        return;
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    if tail.is_empty() {
        map.remove(head);
    } else if let Some(child) = map.get_mut(head) {
        remove_config_path(child, tail);
    }
}

fn env_api_route(state: &Arc<ServerState>, request: &Request) -> Response {
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let home = &profile;
    if request.path == "/api/env/reveal" {
        if request.method != "POST" {
            return method_not_allowed(&request.method, "POST");
        }
        let body = match oauth_json_body(request) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let Some(key) = body.get("key").and_then(Value::as_str) else {
            return Response::error(400, "key is required");
        };
        let map = read_profile_env(&home.home);
        return match map.get(key) {
            Some(value) => Response::json(200, &json!({"key": key, "value": value})),
            None => Response::error(404, "unknown key"),
        };
    }
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let map = read_profile_env(&home.home);
            let mut out = serde_json::Map::new();
            for key in map.keys() {
                // Hermex: local Nous Portal is removed; never offer NOUS_* keys in the local list.
                if key.starts_with("NOUS_") {
                    continue;
                }
                out.insert(
                    key.clone(),
                    json!({
                        "key": key,
                        "is_set": true,
                        "is_password": true,
                        "description": "Configured in the Hermex profile .env",
                        "category": "provider",
                        "advanced": false,
                    }),
                );
            }
            Response::json(200, &Value::Object(out))
        }
        "PUT" => {
            let body = match oauth_json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(key) = body.get("key").and_then(Value::as_str) else {
                return Response::error(400, "key is required");
            };
            let Some(value) = body.get("value").and_then(Value::as_str) else {
                return Response::error(400, "value is required");
            };
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Response::error(400, "invalid environment variable key");
            }
            if key.starts_with("NOUS_") {
                return Response::error(
                    400,
                    "Nous Portal is not available in local Hermex. Connect to a remote Hermes instance that owns Nous Portal auth and models. (Hermex Router is coming soon.)",
                );
            }
            let mut map = read_profile_env(&home.home);
            map.insert(key.to_owned(), value.to_owned());
            match write_profile_env(&home.home, &map) {
                Ok(()) => Response::json(200, &json!({"ok": true})),
                Err(error) => Response::error(500, &error),
            }
        }
        "DELETE" => {
            let body = match oauth_json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(key) = body.get("key").and_then(Value::as_str) else {
                return Response::error(400, "key is required");
            };
            let mut map = read_profile_env(&home.home);
            map.remove(key);
            match write_profile_env(&home.home, &map) {
                Ok(()) => Response::json(200, &json!({"ok": true})),
                Err(error) => Response::error(500, &error),
            }
        }
        _ => method_not_allowed(&request.method, "GET, PUT, DELETE"),
    }
}

fn status_api_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let configured = configured_provider_route(&profile).is_some();
    Response::json(
        200,
        &json!({
            "status": "ok",
            "version": crate::operations::build_version(),
            "profile": profile.name,
            "provider_configured": configured,
        }),
    )
}

type CodexModelsCache =
    std::sync::Mutex<std::collections::BTreeMap<String, (std::time::Instant, Vec<String>)>>;
static CODEX_MODELS_CACHE: std::sync::LazyLock<CodexModelsCache> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

fn codex_models_for_home(home: &ProfileHome, refresh: bool) -> Result<Vec<String>, String> {
    let (token, _) = crate::provider::runtime::resolve_auth(home, "openai-codex", "")
        .map_err(|error| error.to_string())?;
    let token = token
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            "Not signed in to ChatGPT. Sign in under Settings → Providers, then try again."
                .to_owned()
        })?;
    let cache_key = home.home.display().to_string();
    if !refresh {
        if let Ok(cache) = CODEX_MODELS_CACHE.lock() {
            if let Some((at, models)) = cache.get(&cache_key) {
                if at.elapsed() < std::time::Duration::from_secs(300) && !models.is_empty() {
                    return Ok(models.clone());
                }
            }
        }
    }
    // The Sign in with ChatGPT plan lane reads the account's plan catalog from
    // the public Responses API; the legacy lane keeps its ChatGPT backend call.
    let plan_lane = crate::provider::runtime::siwc_registration(home)
        .ok()
        .flatten()
        .is_some();
    let live = if plan_lane {
        crate::provider::runtime::siwc_plan_models(&token)
    } else {
        crate::provider::runtime::codex_available_models(&token)
    };
    let models = match live {
        Some(live) if !live.is_empty() => live,
        _ => crate::provider::runtime::DEFAULT_CODEX_MODELS
            .iter()
            .map(|model| (*model).to_owned())
            .collect(),
    };
    if let Ok(mut cache) = CODEX_MODELS_CACHE.lock() {
        cache.insert(cache_key, (std::time::Instant::now(), models.clone()));
    }
    Ok(models)
}

fn read_auth_store(home: &ProfileHome) -> Value {
    std::fs::read_to_string(home.home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// True when `auth.json` holds a stored credential (provider state or pooled row) for `provider`.
fn stored_provider_auth(store: &Value, provider: &str) -> bool {
    let direct = store
        .get("providers")
        .and_then(|providers| providers.get(provider))
        .is_some_and(|state| {
            ["/tokens/access_token", "/access_token", "/api_key"]
                .iter()
                .any(|pointer| {
                    state
                        .pointer(pointer)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty())
                })
        });
    let pooled = store
        .get("credential_pool")
        .and_then(|pool| pool.get(provider))
        .and_then(Value::as_array)
        .is_some_and(|rows| !rows.is_empty());
    direct || pooled
}

fn codex_auth_present(home: &ProfileHome) -> bool {
    stored_provider_auth(&read_auth_store(home), "openai-codex")
}

/// Model picker catalog for one profile: env-configured providers plus the live Codex model
/// list from the signed-in account (falling back to the configured model if the fetch fails).
pub(crate) fn model_options_payload(home: &ProfileHome, refresh: bool) -> Value {
    let removed = configured_provider_removed_message(home);
    let route = configured_provider_route(home);
    let current_provider = route.as_ref().map(|route| route.provider.clone());
    let current_model = route.as_ref().map(|route| route.model.clone());
    let rows = model_option_from_env(
        home,
        current_provider.as_deref(),
        current_model.as_deref(),
        refresh,
    );
    let model = current_model.or_else(|| {
        rows.first()
            .and_then(|row| row.get("models"))
            .and_then(Value::as_array)
            .and_then(|models| models.first())
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let provider = current_provider.or_else(|| {
        rows.first()
            .and_then(|row| row.get("slug"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let mut payload = json!({
        "providers": rows,
        "model": model,
        "provider": provider,
    });
    if let Some(message) = removed {
        if let Some(object) = payload.as_object_mut() {
            object.insert("models_error".into(), json!(message));
            object.insert("error".into(), json!(message));
        }
    }
    payload
}

fn model_option_from_env(
    home: &ProfileHome,
    current_provider: Option<&str>,
    current_model: Option<&str>,
    refresh: bool,
) -> Vec<Value> {
    let env = read_profile_env(&home.home);
    let rows = [
        (
            "OPENROUTER_API_KEY",
            "openrouter",
            "OpenRouter",
            "openrouter/auto",
        ),
        (
            "FIREWORKS_API_KEY",
            "fireworks",
            "Fireworks AI",
            "accounts/fireworks/models/llama-v3p3-70b-instruct",
        ),
        ("OPENAI_API_KEY", "openai", "OpenAI", "gpt-4o-mini"),
        (
            "GEMINI_API_KEY",
            "gemini",
            "Google Gemini",
            "gemini-2.5-flash",
        ),
        (
            "GOOGLE_API_KEY",
            "gemini",
            "Google Gemini",
            "gemini-2.5-flash",
        ),
        ("XAI_API_KEY", "xai", "xAI Grok", "grok-4-fast"),
        (
            "ANTHROPIC_API_KEY",
            "anthropic",
            "Anthropic",
            "claude-sonnet-4-5",
        ),
    ];
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut providers = Vec::new();
    for (env_key, slug, name, default_model) in rows {
        if env
            .get(env_key)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            && seen.insert(slug.to_owned())
        {
            let mut models = vec![default_model.to_owned()];
            for model in crate::provider::catalog::picker_model_ids(slug) {
                if !models.iter().any(|existing| existing == &model) {
                    models.push(model);
                }
            }
            if let Some(catalog_default) = crate::provider::catalog::default_model(slug) {
                if !models.iter().any(|existing| existing == catalog_default) {
                    models.push(catalog_default.to_owned());
                }
            }
            let is_current = current_provider == Some(slug);
            providers.push(json!({
                "slug": slug,
                "name": name,
                "models": models,
                "total_models": models.len(),
                "is_current": is_current,
                "auth_type": "api_key",
                "authenticated": true,
                "key_env": env_key,
                "source": "api_key",
            }));
        }
    }
    // Every credentialed catalog provider (API key in `.env`/process env, or stored OAuth/pool
    // credential in `auth.json`) is a picker row, not only the active provider or the legacy
    // seven. This keeps DeepSeek, MiniMax, Qwen, xAI, Anthropic, OpenRouter and the rest
    // selectable after another route becomes current.
    let auth_store = read_auth_store(home);
    for entry in crate::provider::catalog::entries() {
        let slug = entry.slug.as_str();
        if slug == "openai-codex"
            || slug == "moa"
            || entry.auth_type == "none"
            || seen.contains(slug)
        {
            continue;
        }
        let env_key = entry.api_key_env_vars.iter().find(|key| {
            env.get(*key).is_some_and(|value| !value.trim().is_empty())
                || std::env::var(*key)
                    .ok()
                    .is_some_and(|value| !value.trim().is_empty())
        });
        if env_key.is_none() && !stored_provider_auth(&auth_store, slug) {
            continue;
        }
        let mut models: Vec<String> = crate::provider::catalog::picker_model_ids(slug);
        if let Some(default_model) = entry
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !models.iter().any(|model| model == default_model) {
                models.insert(0, default_model.to_owned());
            }
        }
        if let Some(current) = current_model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .filter(|_| {
                current_provider
                    .map(crate::provider::runtime::canonical_provider)
                    .as_deref()
                    == Some(slug)
            })
        {
            if !models.iter().any(|model| model == current) {
                models.insert(0, current.to_owned());
            }
        }
        let is_current = current_provider
            .map(crate::provider::runtime::canonical_provider)
            .as_deref()
            == Some(slug);
        let auth_type = entry.auth_type.clone();
        let source = if auth_type.starts_with("oauth") {
            "oauth"
        } else {
            "api_key"
        };
        let mut row = json!({
            "slug": slug,
            "name": entry.label.clone(),
            "models": models,
            "total_models": models.len(),
            "is_current": is_current,
            "auth_type": auth_type,
            "authenticated": true,
            "source": source,
        });
        if let (Some(key_env), Some(object)) = (env_key, row.as_object_mut()) {
            object.insert("key_env".into(), json!(key_env));
        }
        seen.insert(slug.to_owned());
        providers.push(row);
    }
    // OAuth providers Hermes manages outside the catalog (for example Claude Code) stay visible
    // when `auth.json` holds their credential.
    if let Some(stored) = auth_store.get("providers").and_then(Value::as_object) {
        for provider_id in stored.keys() {
            let slug = provider_id.as_str();
            if slug == "openai-codex"
                || seen.contains(slug)
                || !stored_provider_auth(&auth_store, slug)
            {
                continue;
            }
            let label = match slug {
                "claude-code" => "Claude Code",
                "qwen-oauth" => "Qwen OAuth",
                "minimax-oauth" => "MiniMax (OAuth)",
                "xai-oauth" => "xAI Grok OAuth",
                "anthropic" => "Anthropic Account",
                _ => slug,
            };
            let mut models = crate::provider::catalog::picker_model_ids(slug);
            if let Some(default_model) = crate::provider::catalog::default_model(slug) {
                if !models.iter().any(|model| model == default_model) {
                    models.insert(0, default_model.to_owned());
                }
            }
            if let Some(current) = current_model
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .filter(|_| {
                    current_provider
                        .map(crate::provider::runtime::canonical_provider)
                        .as_deref()
                        == Some(slug)
                })
            {
                if !models.iter().any(|model| model == current) {
                    models.insert(0, current.to_owned());
                }
            }
            seen.insert(slug.to_owned());
            providers.push(json!({
                "slug": slug,
                "name": label,
                "models": models,
                "total_models": models.len(),
                "is_current": current_provider
                    .map(crate::provider::runtime::canonical_provider)
                    .as_deref()
                    == Some(slug),
                "auth_type": "oauth_external",
                "authenticated": true,
                "source": "oauth",
            }));
        }
    }
    // Saved custom endpoints (providers.<id> in config.yaml, plus legacy custom-endpoints.json
    // entries awaiting migration) are first-class picker rows. Without these the endpoint saved in
    // Settings vanished from the model picker and could not be selected after restart.
    for endpoint in crate::custom_endpoints::list_endpoints(home) {
        let Some(slug) = endpoint
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        if !seen.insert(slug.to_ascii_lowercase()) {
            continue;
        }
        let mut models: Vec<String> = endpoint
            .get("models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(default_model) = endpoint
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !models.iter().any(|existing| existing == default_model) {
                models.insert(0, default_model.to_owned());
            }
        }
        let is_current = endpoint
            .get("is_current")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_current {
            if let Some(current) = current_model
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if !models.iter().any(|existing| existing == current) {
                    models.push(current.to_owned());
                }
            }
        }
        let name = endpoint
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&slug)
            .to_owned();
        let endpoint_scope = endpoint
            .get("endpoint_scope")
            .and_then(Value::as_str)
            .unwrap_or("local");
        let mut row = json!({
            "slug": slug,
            "name": name,
            "models": models,
            "total_models": models.len(),
            "is_current": is_current,
            "auth_type": "api_key",
            "authenticated": true,
            "source": "custom_endpoint",
            "endpoint_scope": endpoint_scope,
            "is_remote": endpoint_scope == "remote",
        });
        if let Some(object) = row.as_object_mut() {
            if let Some(key_env) = endpoint
                .get("key_env")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                object.insert("key_env".into(), json!(key_env));
            }
            if let Some(base_url) = endpoint
                .get("base_url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                object.insert("base_url".into(), json!(base_url));
            }
        }
        providers.push(row);
    }
    // A signed-in Codex provider stays selectable even when another route (for example a
    // custom endpoint) is active. Only the active provider used to be emitted, which made
    // the Codex subscription and its Luna models vanish from the picker after switching.
    let current_is_codex = current_provider
        .map(crate::provider::runtime::canonical_provider)
        .is_some_and(|provider| provider == "openai-codex");
    if !current_is_codex && !seen.contains("openai-codex") && codex_auth_present(home) {
        let models = codex_models_for_home(home, refresh).unwrap_or_else(|_| {
            crate::provider::runtime::DEFAULT_CODEX_MODELS
                .iter()
                .map(|model| (*model).to_owned())
                .collect()
        });
        if !models.is_empty() {
            let (name, auth_type) = crate::provider::catalog::find("openai-codex")
                .map(|entry| (entry.label.clone(), entry.auth_type.clone()))
                .unwrap_or_else(|| {
                    (
                        "ChatGPT or Codex Subscription".to_owned(),
                        "oauth_external".to_owned(),
                    )
                });
            seen.insert("openai-codex".to_owned());
            providers.push(json!({
                "slug": "openai-codex",
                "name": name,
                "models": models,
                "total_models": models.len(),
                "is_current": false,
                "auth_type": auth_type,
                "authenticated": true,
                "source": "oauth",
            }));
        }
    }
    let current_covered_by_custom = current_provider == Some("custom")
        && providers
            .iter()
            .any(|row| row.get("is_current").and_then(Value::as_bool) == Some(true));
    if let Some(provider) = current_provider {
        if !current_covered_by_custom
            && !provider.is_empty()
            && seen.insert(provider.to_ascii_lowercase())
        {
            let canonical = crate::provider::runtime::canonical_provider(provider);
            let model = current_model.unwrap_or("").to_owned();
            let mut models: Vec<String> = if model.is_empty() {
                vec![]
            } else {
                vec![model.clone()]
            };
            let mut models_error: Option<String> = None;
            let mut name = provider.to_owned();
            let mut auth_type = "api_key".to_owned();
            if canonical == "openai-codex" {
                if let Some(entry) = crate::provider::catalog::find(&canonical) {
                    name = entry.label.clone();
                    auth_type = entry.auth_type.clone();
                }
                match codex_models_for_home(home, refresh) {
                    Ok(live) if !live.is_empty() => models = live,
                    Ok(_) => {
                        models_error = Some("Codex returned no models for this account.".into())
                    }
                    Err(error) => {
                        // Keep the configured model so the picker never Disappears; report why the
                        // live list is missing so the UI can show a retryable error.
                        models_error = Some(error);
                    }
                }
                if !model.is_empty() && !models.iter().any(|entry| entry == &model) {
                    models.push(model.clone());
                }
            }
            let mut row = json!({
                "slug": provider,
                "name": name,
                "models": models,
                "total_models": models.len(),
                "is_current": true,
                "auth_type": auth_type,
                "authenticated": true,
                "source": "config",
            });
            if let Some(error) = models_error {
                if let Some(object) = row.as_object_mut() {
                    object.insert("models_error".into(), json!(error));
                }
            }
            providers.push(row);
        }
    }
    providers
}

fn model_default_for_provider(slug: &str) -> &'static str {
    match slug {
        "openrouter" => "openrouter/auto",
        "fireworks" => "accounts/fireworks/models/llama-v3p3-70b-instruct",
        "openai" => "gpt-4o-mini",
        "gemini" => "gemini-2.5-flash",
        "xai" => "grok-4-fast",
        "anthropic" => "claude-sonnet-4-5",
        _ => "",
    }
}

fn model_api_route(state: &Arc<ServerState>, request: &Request) -> Response {
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let home = &profile;
    let route = configured_provider_route(home);
    let current_provider = route.as_ref().map(|route| route.provider.clone());
    let current_model = route.as_ref().map(|route| route.model.clone());
    match (request.path.as_str(), request.method.as_str()) {
        ("/api/model/options", "GET") | ("/api/model/options", "HEAD") => {
            let refresh = request.query_param("refresh") == Some("1");
            Response::json(200, &model_options_payload(home, refresh))
        }
        ("/api/model/recommended-default", "GET") | ("/api/model/recommended-default", "HEAD") => {
            let provider = request
                .query_param("provider")
                .map(str::to_owned)
                .unwrap_or_default();
            let removed = crate::provider::runtime::removed_provider_message(&provider);
            Response::json(
                200,
                &json!({
                    "provider": provider,
                    "model": if removed.is_some() { "" } else { model_default_for_provider(&provider) },
                    "free_tier": null,
                    "error": removed,
                    "coming_soon": removed.is_some() && provider.trim().eq_ignore_ascii_case("hermex-router"),
                }),
            )
        }
        ("/api/model/info", "GET") | ("/api/model/info", "HEAD") => {
            let removed = configured_provider_removed_message(home);
            Response::json(
                200,
                &json!({
                    "provider": if removed.is_some() { None } else { current_provider.clone() },
                    "model": if removed.is_some() { None } else { current_model.clone() },
                    "context_window": null,
                    "error": removed,
                    "coming_soon": removed.is_some()
                        && configured_provider_name(home).trim().eq_ignore_ascii_case("hermex-router"),
                }),
            )
        }
        ("/api/model/set", "POST") => {
            let body = match oauth_json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let scope = body
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .trim()
                .to_ascii_lowercase();
            if scope != "main" {
                return Response::error(400, "scope must be 'main' or 'auxiliary'");
            }
            match crate::web_model::set_main_model(home, &body) {
                Ok(value) => Response::json(200, &value),
                Err((status, message)) => Response::error(status, &message),
            }
        }
        _ => Response::error(404, "not found"),
    }
}

#[allow(dead_code)]
fn query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == key {
            return Some(
                value
                    .replace("%20", " ")
                    .replace("%2F", "/")
                    .replace("%2f", "/"),
            );
        }
    }
    None
}

fn custom_endpoints_route(state: &Arc<ServerState>, request: &Request) -> Response {
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let home = &profile;
    let path = request.path.as_str();
    let suffix = path
        .strip_prefix("/api/providers/custom-endpoints")
        .unwrap_or("");
    if suffix == "/validate" || suffix.starts_with("/validate?") {
        if request.method != "POST" {
            return method_not_allowed(&request.method, "POST");
        }
        let body = match oauth_json_body(request) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let base_url = body
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let api_mode = body
            .get("api_mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if base_url.is_empty() {
            return Response::json(
                200,
                &json!({
                    "ok": false,
                    "reachable": false,
                    "message": "Enter the endpoint URL first.",
                    "models": [],
                    "model_details": [],
                    "resolved_base_url": "",
                    "transport_checked": api_mode,
                }),
            );
        }
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Response::json(
                200,
                &json!({
                    "ok": false,
                    "reachable": false,
                    "message": "Endpoint URL must start with http:// or https://.",
                    "models": [],
                    "model_details": [],
                    "resolved_base_url": base_url,
                    "transport_checked": api_mode,
                }),
            );
        }
        let api_key = body
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                // An edit may leave the key blank; reuse the saved endpoint's key for the probe.
                let id = body.get("id").and_then(Value::as_str).unwrap_or("");
                crate::custom_endpoints::provider_entry(home, id)
                    .and_then(|entry| {
                        let env_name = entry
                            .get("key_env")
                            .and_then(Value::as_str)
                            .map(str::to_owned)?;
                        read_profile_env(&home.home).get(&env_name).cloned()
                    })
                    .or_else(|| entry_api_key_fallback(home, &body))
            });
        let trimmed = base_url.trim_end_matches('/').to_owned();
        let candidates = if trimmed.ends_with("/v1") {
            vec![format!("{trimmed}/models")]
        } else {
            vec![format!("{trimmed}/v1/models"), format!("{trimmed}/models")]
        };
        let transport = crate::provider::auth::HttpOAuthTransport;
        let mut last_error = String::new();
        let mut last_status: Option<u16> = None;
        for url in &candidates {
            match transport.get(url, api_key.as_deref(), std::time::Duration::from_secs(6)) {
                Ok(response) if (200..300).contains(&response.status) => {
                    let parsed: Option<Value> = serde_json::from_slice(&response.body).ok();
                    let mut models: Vec<String> = Vec::new();
                    if let Some(value) = parsed {
                        if let Some(data) = value.get("data").and_then(Value::as_array) {
                            for item in data {
                                if let Some(id) = item.get("id").and_then(Value::as_str) {
                                    if !id.trim().is_empty() && !models.iter().any(|m| m == id) {
                                        models.push(id.to_owned());
                                    }
                                }
                            }
                        }
                        if let Some(list) = value.get("models").and_then(Value::as_array) {
                            for item in list {
                                let id = item
                                    .as_str()
                                    .or_else(|| item.get("id").and_then(Value::as_str))
                                    .or_else(|| item.get("name").and_then(Value::as_str));
                                if let Some(id) = id {
                                    if !id.trim().is_empty() && !models.iter().any(|m| m == id) {
                                        models.push(id.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    let details: Vec<Value> = models
                        .iter()
                        .map(|id| json!({"id": id, "label": id, "context_length": null}))
                        .collect();
                    let message = if models.is_empty() {
                        format!("Connected to {url}, but no models were returned.")
                    } else {
                        format!("Connected to {url}: found {} model(s).", models.len())
                    };
                    return Response::json(
                        200,
                        &json!({
                            "ok": true,
                            "reachable": true,
                            "message": message,
                            "models": models,
                            "model_details": details,
                            "resolved_base_url": trimmed,
                            "transport_checked": if api_mode.is_empty() { "chat_completions" } else { api_mode.as_str() },
                        }),
                    );
                }
                Ok(response) => {
                    last_status = Some(response.status);
                    last_error = format!("{url} returned HTTP {}", response.status);
                }
                Err(error) => {
                    last_status = None;
                    last_error = error.to_string();
                }
            }
        }
        let transport_label = if api_mode.is_empty() {
            "chat_completions"
        } else {
            api_mode.as_str()
        };
        let endpoint_id = body.get("id").and_then(Value::as_str).unwrap_or("");
        let endpoint_name = body.get("name").and_then(Value::as_str).unwrap_or("");
        if !last_error.is_empty() {
            crate::provider_log::log_endpoint_error(
                &home.home,
                endpoint_id,
                endpoint_name,
                &trimmed,
                transport_label,
                &last_error,
                last_status,
            );
        }
        return Response::json(
            200,
            &json!({
                "ok": false,
                "reachable": false,
                "message": if last_error.is_empty() { "Could not reach the endpoint.".to_owned() } else { format!("Could not reach the endpoint: {last_error}") },
                "models": [],
                "model_details": [],
                "resolved_base_url": trimmed,
                "transport_checked": transport_label,
            }),
        );
    }
    if suffix.is_empty() || suffix == "/" {
        match request.method.as_str() {
            "GET" | "HEAD" => Response::json(200, &crate::custom_endpoints::snapshot(home)),
            "POST" | "PUT" => {
                let body = match oauth_json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                match crate::custom_endpoints::save_endpoint(home, &body) {
                    Ok(payload) => Response::json(200, &payload),
                    Err(error) => Response::error(400, &error),
                }
            }
            _ => method_not_allowed(&request.method, "GET, POST, PUT"),
        }
    } else if let Some(rest) = suffix.strip_prefix('/') {
        let (id, action) = match rest.split_once('/') {
            Some((id, action)) => (id, Some(action)),
            None => (rest, None),
        };
        match (request.method.as_str(), action) {
            ("DELETE", None) => match crate::custom_endpoints::delete_endpoint(home, id) {
                Ok(()) => {
                    let mut payload = crate::custom_endpoints::snapshot(home);
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("ok".into(), json!(true));
                    }
                    Response::json(200, &payload)
                }
                Err(error) => Response::error(500, &error),
            },
            ("POST", Some("activate")) => {
                match crate::custom_endpoints::activate_endpoint(home, id) {
                    Ok(Some((provider, model))) => {
                        let mut payload = crate::custom_endpoints::snapshot(home);
                        if let Some(object) = payload.as_object_mut() {
                            object.insert("ok".into(), json!(true));
                            object.insert("provider".into(), json!(provider));
                            object.insert("model".into(), json!(model));
                        }
                        Response::json(200, &payload)
                    }
                    Ok(None) => Response::error(404, "custom endpoint not found"),
                    Err(error) => Response::error(500, &error),
                }
            }
            _ => Response::error(404, "not found"),
        }
    } else {
        Response::error(404, "not found")
    }
}

fn entry_api_key_fallback(home: &ProfileHome, body: &Value) -> Option<String> {
    let env = read_profile_env(&home.home);
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            body.get("name")
                .and_then(Value::as_str)
                .map(crate::custom_endpoints::slugify)
        })?;
    env.get(&crate::custom_endpoints::default_key_env(&id))
        .cloned()
}

fn cron_jobs_route(request: &Request) -> Response {
    if request.path == "/api/cron/jobs" || request.path == "/api/cron/jobs/" {
        match request.method.as_str() {
            "GET" | "HEAD" => Response::json(200, &json!([])),
            _ => method_not_allowed(&request.method, "GET, HEAD"),
        }
    } else {
        Response::error(404, "not found")
    }
}

fn session_info_json(summary: &crate::persistence::SessionSummary) -> Value {
    json!({
        "id": summary.id,
        "title": summary.title.clone().unwrap_or_default(),
        "profile": summary.profile,
        "model": summary.model,
        "started_at": summary.started_at,
        "ended_at": summary.ended_at,
        "end_reason": summary.end_reason,
        "archived": summary.archived,
        "message_count": summary.message_count,
        "last_active_at": summary.last_active_at,
        "last_active": summary.last_active_at,
        "is_active": summary.ended_at.is_none(),
        "input_tokens": 0,
        "output_tokens": 0,
        "cwd": null,
        "git_branch": null,
        "git_repo_root": null,
        "project_id": null,
    })
}

fn stored_profile_sessions(state: &Arc<ServerState>) -> Vec<Value> {
    let home = state.config.profile.clone();
    crate::persistence::SessionStore::open(&home)
        .and_then(|store| store.list(200))
        .map(|sessions| {
            sessions
                .iter()
                .map(|session| {
                    let mut row = session_info_json(session);
                    crate::web_sessions::apply_session_meta(&home, &mut row);
                    row
                })
                .collect()
        })
        .unwrap_or_default()
}

fn profiles_sessions_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "POST" {
        return method_not_allowed(&request.method, "GET, POST");
    }
    let path = request.path.as_str();
    if path.starts_with("/api/profiles/sessions/sidebar") {
        let rows = stored_profile_sessions(state);
        return Response::json(
            200,
            &json!({
                "recents": {"sessions": rows},
                "cron": {"sessions": []},
                "messaging": {"sessions": []},
                "errors": [],
            }),
        );
    }
    if path.starts_with("/api/profiles/sessions/pull-requests") {
        return Response::json(200, &json!({"pull_requests": {}, "scanned": []}));
    }
    let rows = stored_profile_sessions(state);
    let total = rows.len();
    Response::json(
        200,
        &json!({
            "sessions": rows,
            "total": total,
            "offset": 0,
            "limit": 40,
            "has_more": false,
        }),
    )
}

fn profiles_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let home = &state.config.profile;
    let mut names = match crate::profile_lifecycle::list_profiles(&home.root) {
        Ok(names) => names,
        Err(_) => vec!["default".to_owned()],
    };
    if !names.iter().any(|name| name == &home.name) {
        names.push(home.name.clone());
    }
    names.sort();
    names.dedup();
    let profiles: Vec<Value> = names
        .iter()
        .filter_map(|name| {
            let profile_home = home.for_name(name).ok()?;
            if !profile_home.home.exists() && name != "default" {
                return None;
            }
            let route = configured_provider_route(&profile_home);
            let skill_count = std::fs::read_dir(profile_home.home.join("skills"))
                .map(|entries| entries.flatten().count())
                .unwrap_or(0);
            let display_name = std::fs::read_to_string(profile_home.home.join("profile.yaml"))
                .ok()
                .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("display_name")
                        .and_then(serde_yaml::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                });
            Some(json!({
                "name": name,
                "display_name": display_name.unwrap_or_else(|| name.clone()),
                "is_default": name == "default",
                "path": profile_home.home.to_string_lossy(),
                "model": route.as_ref().map(|route| route.model.clone()).unwrap_or_default(),
                "provider": route.as_ref().map(|route| route.provider.clone()).unwrap_or_default(),
                "has_env": profile_home.home.join(".env").is_file(),
                "skill_count": skill_count,
            }))
        })
        .collect();
    Response::json(
        200,
        &json!({"profiles": profiles, "unfinished_deletes": []}),
    )
}

fn skill_frontmatter_field(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    let mut block_indent: Option<usize> = None;
    let mut block_value = String::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(indent) = block_indent {
            if line.trim().is_empty() {
                block_value.push('\n');
                continue;
            }
            if line.chars().take_while(|c| c.is_whitespace()).count() >= indent {
                if !block_value.is_empty() {
                    block_value.push(' ');
                }
                block_value.push_str(trimmed);
                continue;
            }
            return Some(block_value.trim().to_owned());
        }
        if let Some((field, raw)) = trimmed.split_once(':') {
            if field.trim() == key {
                let value = raw.trim();
                if matches!(value, "|" | ">" | "|-" | ">-") {
                    block_indent = Some(line.len() - line.trim_start().len() + 2);
                    continue;
                }
                return Some(value.trim_matches('"').trim_matches('\'').trim().to_owned());
            }
        }
    }
    if block_indent.is_some() && !block_value.is_empty() {
        return Some(block_value.trim().to_owned());
    }
    None
}

fn skills_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let root = profile.home.join("skills");
    let disabled: std::collections::BTreeSet<String> = crate::web_common::config_file(&profile)
        .get("skills")
        .and_then(|skills| skills.get("disabled"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let usage =
        crate::web_common::read_json_file(&root.join(".usage.json")).unwrap_or_else(|| json!({}));
    let bundled_names: std::collections::BTreeSet<String> =
        std::fs::read_to_string(root.join(".bundled_manifest"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split(':').next())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
    let hub_lock = crate::web_common::read_json_file(&root.join(".hub").join("lock.json"))
        .unwrap_or(Value::Null);
    let mut hub_names: std::collections::BTreeSet<String> = hub_lock
        .get("installed")
        .and_then(Value::as_object)
        .map(|installed| installed.keys().cloned().collect())
        .unwrap_or_default();
    if let Some(installed) = hub_lock.get("installed").and_then(Value::as_object) {
        for entry in installed.values() {
            if let Some(install_path) = entry.get("install_path").and_then(Value::as_str) {
                if let Some(folder) = std::path::Path::new(install_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                {
                    hub_names.insert(folder.to_owned());
                }
            }
        }
    }
    fn visit(
        dir: &std::path::Path,
        skills: &mut Vec<Value>,
        disabled: &std::collections::BTreeSet<String>,
        usage: &Value,
        bundled_names: &std::collections::BTreeSet<String>,
        hub_names: &std::collections::BTreeSet<String>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<std::path::PathBuf> =
            entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
                {
                    continue;
                }
                visit(&path, skills, disabled, usage, bundled_names, hub_names);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md") {
                let Some(folder) = path.parent() else {
                    continue;
                };
                let dir_name = folder
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("skill")
                    .to_owned();
                let category = folder
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|value| value.to_str())
                    .unwrap_or("general")
                    .to_owned();
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let name = skill_frontmatter_field(&text, "name")
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| dir_name.clone());
                let description = skill_frontmatter_field(&text, "description").unwrap_or_default();
                let locked = usage
                    .get(&dir_name)
                    .and_then(|record| record.get("locked"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let usage_count = usage
                    .get(&dir_name)
                    .map(|record| {
                        ["use_count", "view_count", "patch_count"]
                            .iter()
                            .filter_map(|key| record.get(*key).and_then(Value::as_i64))
                            .sum::<i64>()
                    })
                    .unwrap_or(0);
                let provenance = if hub_names.contains(&name) || hub_names.contains(&dir_name) {
                    "hub"
                } else if bundled_names.contains(&name) {
                    "bundled"
                } else {
                    "agent"
                };
                skills.push(json!({
                    "name": name,
                    "category": category,
                    "description": description,
                    "enabled": !disabled.contains(&name),
                    "locked": locked,
                    "usage": usage_count,
                    "provenance": provenance,
                }));
            }
        }
    }
    let mut skills = Vec::new();
    visit(
        &root,
        &mut skills,
        &disabled,
        &usage,
        &bundled_names,
        &hub_names,
    );
    Response::json(200, &json!(skills))
}

fn toolsets_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let rows = crate::toolset_catalog::toolset_rows(&profile);
    Response::json(200, &json!(rows))
}

fn logs_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let config = crate::logging::LogConfig::load(&profile.home);
    let limit = request
        .query_param("lines")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    Response::json(
        200,
        &json!({
            "file": config.path.to_string_lossy(),
            "lines": crate::logging::recent_lines(&profile.home, limit),
            "log_dropped": crate::logging::global().map(|logger| logger.dropped()).unwrap_or(0),
        }),
    )
}

fn diagnostics_export_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "POST" {
        return method_not_allowed(&request.method, "POST");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body: Value = if request.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&request.body) {
            Ok(value) => value,
            Err(_) => json!({}),
        }
    };
    let out = body
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from);
    let frontend_version = body
        .get("frontend_version")
        .or_else(|| body.get("frontendVersion"))
        .and_then(Value::as_str);
    match crate::logging::diagnostics::export_for_profile(
        &profile,
        out.as_deref(),
        frontend_version,
    ) {
        Ok(path) => Response::json(200, &json!({"ok": true, "path": path.to_string_lossy()})),
        Err(error) => Response::error(500, &error.to_string()),
    }
}

fn analytics_route(request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let days = request
        .query_param("days")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30);
    Response::json(
        200,
        &json!({
            "by_model": [],
            "daily": [],
            "period_days": days,
            "skills": {
                "summary": {
                    "distinct_skills_used": 0,
                    "total_skill_actions": 0,
                    "total_skill_edits": 0,
                    "total_skill_loads": 0,
                },
                "top_skills": [],
            },
            "tools": [],
            "totals": {
                "total_actual_cost": 0.0,
                "total_api_calls": null,
                "total_cache_read": null,
                "total_estimated_cost": 0.0,
                "total_input": null,
                "total_output": null,
                "total_reasoning": null,
                "total_sessions": 0,
            },
        }),
    )
}

fn oauth_catalog_route(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    use crate::provider::plugin::{
        external_process_command_and_path, external_process_remote_acp_configured,
        missing_command_message, registered_external_profiles,
    };
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let home = &profile.home;
    let mut providers = vec![
        json!({
            "id": "hermex-router", "name": "Hermex Router", "flow": "coming_soon",
            "cli_command": "", "docs_url": "",
            "available": false, "coming_soon": true,
            "subtitle": "Coming soon — not available yet. Use a remote Hermes instance for Nous Portal.",
            "status": {"logged_in": false, "state": "signed_out"}
        }),
        json!({
            "id": "openai-codex", "name": "ChatGPT or Codex Subscription", "flow": "device_code",
            "cli_command": "hermex auth add openai-codex", "docs_url": "https://platform.openai.com/docs",
            "status": {"logged_in": false}
        }),
        json!({
            "id": "qwen-oauth", "name": "Qwen (legacy Qwen CLI login, discontinued)", "flow": "external",
            "cli_command": "hermex model", "docs_url": "https://github.com/QwenLM/qwen-code",
            "status": {"logged_in": false}, "completion": "saved_model"
        }),
        json!({
            "id": "minimax-oauth", "name": "MiniMax (OAuth)", "flow": "device_code",
            "cli_command": "hermex auth add minimax-oauth", "docs_url": "https://www.minimax.io",
            "status": {"logged_in": false}
        }),
        json!({
            "id": "xai-oauth", "name": "xAI Grok OAuth (SuperGrok / Premium+)", "flow": "device_code",
            "cli_command": "hermex auth add xai-oauth",
            "docs_url": "https://hermes-agent.nousresearch.com/docs/guides/xai-grok-oauth",
            "status": {"logged_in": false}
        }),
        json!({
            "id": "anthropic", "name": "Anthropic Account", "flow": "external",
            "cli_command": "hermex auth add anthropic",
            "docs_url": "https://docs.claude.com/en/api/getting-started",
            "status": {"logged_in": false}
        }),
        json!({
            "id": "claude-code", "name": "Anthropic OAuth: Required Extra Usage Credits to Use Subscription",
            "flow": "external", "cli_command": "claude setup-token",
            "docs_url": "https://docs.claude.com/en/docs/claude-code",
            "status": {"logged_in": false}
        }),
    ];
    let mut seen: std::collections::BTreeSet<String> = providers
        .iter()
        .filter_map(|card| {
            card.get("id")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .collect();
    for profile in registered_external_profiles() {
        let provider_id = profile.provider_id.clone();
        if !seen.insert(provider_id.clone()) {
            continue;
        }
        let name = if profile.display_name.trim().is_empty() {
            provider_id.clone()
        } else {
            profile.display_name.clone()
        };
        let mut card = json!({
            "id": provider_id.clone(),
            "name": name,
            "flow": "external",
            "cli_command": format!("hermex auth add {provider_id}"),
            "docs_url": "",
            "status": {"logged_in": false},
        });
        if profile.has_cli_login() {
            card["cli_login"] = json!({
                "accounts": !profile.login_dir_env_var.trim().is_empty(),
            });
        }
        if profile.auth_type == "external_process"
            && !external_process_remote_acp_configured(&profile, &env)
        {
            let (_command, resolved, _stale) = external_process_command_and_path(&profile, &env);
            if resolved.is_none() {
                card["cli_missing"] =
                    json!(missing_command_message(&profile, &provider_id, &env, home,));
            }
        }
        providers.push(card);
    }
    // Reflect stored credential state so the Providers screen shows signed-in providers.
    let stored: Value = std::fs::read_to_string(home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    // Only non-empty environment values count as a configured credential, matching
    // provider::runtime credential resolution (CI exports empty placeholder keys).
    let env_keys: std::collections::BTreeSet<String> = std::env::vars()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(k, _)| k)
        .collect();
    for card in providers.iter_mut() {
        let Some(id) = card.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if id == "hermex-router" {
            continue;
        }
        let provider_state = stored
            .get("providers")
            .and_then(|providers| providers.get(&id))
            .is_some_and(|state| {
                state.get("tokens").is_some()
                    || state.get("access_token").is_some()
                    || state.get("api_key").is_some()
            });
        let pool_rows = stored
            .get("credential_pool")
            .and_then(|pool| pool.get(&id))
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty());
        let env_present = crate::provider::catalog::find(&id)
            .map(|entry| {
                entry
                    .api_key_env_vars
                    .iter()
                    .any(|name| env_keys.contains(name))
            })
            .unwrap_or(false);
        let logged_in = provider_state || pool_rows || env_present;
        card["status"]["logged_in"] = json!(logged_in);
        // The card's REAL runtime state, so the UI can never present a mock
        // "connected" row: `signed_in` (an OAuth credential the app owns),
        // `configured` (an API key present in the environment), `error` (a
        // stored credential the backend can see but cannot use), or `signed_out`
        // (nothing stored). Every branch is read from the credential store or
        // the process environment — never from a hardcoded row.
        let state = stored
            .get("providers")
            .and_then(|providers| providers.get(&id))
            .cloned();
        let expired = state
            .as_ref()
            .and_then(|state| state.get("expires_at"))
            .and_then(|value| {
                // The store keeps `expires_at` as RFC3339; an epoch integer is
                // accepted too (the CLI writes both shapes).
                value
                    .as_str()
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text.trim()).ok())
                    .map(|value| value.timestamp())
                    .or_else(|| value.as_i64())
            })
            .map(|expires_at| expires_at <= crate::provider::auth::now_epoch())
            .unwrap_or(false);
        let unusable = state
            .as_ref()
            .and_then(|state| state.get("error"))
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        card["status"]["state"] = json!(if !logged_in {
            "signed_out"
        } else if unusable || expired {
            "error"
        } else if env_present && !provider_state && !pool_rows {
            "configured"
        } else {
            "signed_in"
        });
    }
    Response::json(200, &json!({"providers": providers}))
}

/// `/api/providers/oauth/{provider}/...` and `/api/providers/oauth/sessions/{id}` (L16-12).
///
/// A provider without a registered `external_process` + `login_args` profile keeps the
/// deterministic "has no sign-in Hermes can run" 400 for accounts, so the existing contract is
/// unchanged when the seam is unused.
fn supports_device_flow(provider_id: &str) -> bool {
    matches!(provider_id, "openai-codex" | "xai-oauth" | "minimax-oauth")
}

fn device_flow_config_for(
    home: &crate::home::ProfileHome,
    provider_id: &str,
) -> Result<Option<crate::provider::auth::DeviceFlowConfig>, crate::provider::auth::OAuthError> {
    use crate::provider::auth::DeviceFlowConfig;
    match provider_id {
        "xai-oauth" => {
            let env = crate::provider::runtime::profile_environment(home);
            DeviceFlowConfig::xai_with_client_id(None, &env)
                .map(|config| Some(config.with_request_timeout(std::time::Duration::from_secs(12))))
        }
        _ => Ok(None),
    }
}

fn start_device_session(state: &Arc<ServerState>, provider_id: &str) -> Response {
    if let Some(message) = crate::provider::runtime::removed_provider_message(provider_id) {
        return oauth_detail(410, message);
    }
    if provider_id == "openai-codex" {
        return start_codex_device_session(state);
    }
    if provider_id == "minimax-oauth" {
        return start_minimax_device_session(state);
    }
    use crate::provider::auth::{DeviceFlow, HttpOAuthTransport, OAuthTokenStore, TokenLayout};
    let config = match device_flow_config_for(&state.config.profile, provider_id) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return oauth_detail(
                400,
                format!("{provider_id} device sign-in is not available in this build"),
            )
        }
        Err(error) => return oauth_detail(400, error.message()),
    };
    let transport = HttpOAuthTransport;
    let flow = DeviceFlow::new(config.clone(), &transport);
    let authorization = match flow.authorize() {
        Ok(authorization) => authorization,
        Err(error) => return oauth_detail(502, error.message()),
    };
    let session_id = new_oauth_session_id();
    let authorization_for_thread = authorization.clone();
    let poll_interval = authorization.poll_interval().as_secs();
    let status = Arc::new(Mutex::new(DeviceSessionStatus {
        status: "pending".to_owned(),
        error_message: None,
        user_code: authorization.user_code.clone(),
        verification_url: authorization.verification_uri.clone(),
        verification_uri_complete: authorization.verification_uri_complete.clone(),
        expires_in: authorization.expires_in,
        poll_interval,
    }));
    state
        .oauth_device_sessions
        .lock()
        .expect("oauth device sessions")
        .insert(
            session_id.clone(),
            DeviceSessionEntry {
                provider: provider_id.to_owned(),
                status: Arc::clone(&status),
            },
        );
    let home = state.config.profile.clone();
    let provider_owned = provider_id.to_owned();
    std::thread::spawn(move || {
        let transport = HttpOAuthTransport;
        let flow = DeviceFlow::new(config, &transport);
        let result = flow.poll(&authorization_for_thread);
        let mut guard = match status.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        match result {
            Ok(tokens) => {
                let layout = match provider_owned.as_str() {
                    "xai-oauth" | "openai-codex" => TokenLayout::Nested,
                    _ => TokenLayout::Flat,
                };
                let store = OAuthTokenStore::new(&home, &provider_owned, layout);
                match store.save(&tokens) {
                    Ok(_) => {
                        let _ = crate::provider::runtime::mark_provider_active_if_unset(
                            &home,
                            &provider_owned,
                        );
                        let _ = crate::provider::runtime::ensure_configured_provider(
                            &home,
                            &provider_owned,
                        );
                        guard.status = "approved".to_owned();
                        guard.error_message = None;
                    }
                    Err(error) => {
                        guard.status = "error".to_owned();
                        guard.error_message = Some(error.to_string());
                    }
                }
            }
            Err(error) => {
                guard.status = "error".to_owned();
                guard.error_message = Some(error.to_string());
            }
        }
    });
    Response::json(
        200,
        &json!({
            "session_id": session_id,
            "flow": "device_code",
            "user_code": authorization.user_code,
            "verification_url": authorization.verification_uri,
            "verification_uri_complete": authorization.verification_uri_complete,
            "expires_in": authorization.expires_in,
            "poll_interval": poll_interval,
        }),
    )
}

/// MiniMax OAuth user-code login for the desktop Providers screen (`device_code` flow).
fn start_minimax_device_session(state: &Arc<ServerState>) -> Response {
    use crate::provider::auth::{HttpOAuthTransport, Pkce};
    use crate::provider::minimax::{
        expires_in_seconds, poll_interval_seconds, poll_token, random_state, request_user_code,
        MiniMaxOAuthConfig,
    };
    let profile = state.config.profile.clone();
    let env = crate::provider::runtime::profile_environment(&profile);
    let config = match MiniMaxOAuthConfig::from_env(None, &env) {
        Ok(config) => config.with_request_timeout(std::time::Duration::from_secs(12)),
        Err(error) => {
            let status = if error.code() == Some("oauth_client_not_configured") {
                400
            } else {
                502
            };
            return oauth_detail(status, error.message());
        }
    };
    let http = HttpOAuthTransport;
    let pkce = Pkce::generate();
    let oauth_state = random_state();
    let authorization = match request_user_code(&http, &config, &pkce, &oauth_state) {
        Ok(authorization) => authorization,
        Err(error) => return oauth_detail(502, error.message()),
    };
    let session_id = new_oauth_session_id();
    let poll_interval = poll_interval_seconds(authorization.interval_ms);
    let expires_in = expires_in_seconds(authorization.expired_in);
    let user_code = authorization.user_code.clone();
    let verification_uri = authorization.verification_uri.clone();
    let status = Arc::new(Mutex::new(DeviceSessionStatus {
        status: "pending".to_owned(),
        error_message: None,
        user_code: user_code.clone(),
        verification_url: verification_uri.clone(),
        verification_uri_complete: None,
        expires_in,
        poll_interval,
    }));
    state
        .oauth_device_sessions
        .lock()
        .expect("oauth device sessions")
        .insert(
            session_id.clone(),
            DeviceSessionEntry {
                provider: "minimax-oauth".to_owned(),
                status: Arc::clone(&status),
            },
        );
    std::thread::spawn(move || {
        let result = poll_token(
            &http,
            &config,
            &authorization.user_code,
            pkce.verifier(),
            authorization.expired_in,
            authorization.interval_ms,
        )
        .map_err(|error| error.message().to_owned())
        .and_then(|tokens| {
            crate::provider::runtime::minimax_save_login(&profile, &tokens, &config)
                .map_err(|error| error.to_string())?;
            crate::provider::runtime::mark_provider_active_if_unset(&profile, "minimax-oauth")
                .map_err(|error| error.to_string())?;
            crate::provider::runtime::ensure_configured_provider(&profile, "minimax-oauth")
                .map_err(|error| error.to_string())?;
            Ok(())
        });
        let mut guard = match status.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        match result {
            Ok(()) => {
                guard.status = "approved".to_owned();
                guard.error_message = None;
            }
            Err(error) => {
                guard.status = "error".to_owned();
                guard.error_message = Some(error);
            }
        }
    });
    Response::json(
        200,
        &json!({
            "session_id": session_id,
            "flow": "device_code",
            "user_code": user_code,
            "verification_url": verification_uri,
            "verification_uri_complete": null,
            "expires_in": expires_in,
            "poll_interval": poll_interval,
        }),
    )
}

/// Sign in with ChatGPT: the loopback PKCE plan flow for the desktop Providers screen.
///
/// The browser opens the authorization URL and the redirect lands on Hermex's
/// own loopback listener, so the user never pastes a code. The session reports
/// `pending` until the callback completes and the tokens are stored.
fn start_siwc_session(state: &Arc<ServerState>) -> Response {
    use crate::provider::siwc::{self, SiwcCallbackListener, SIWC_CALLBACK_TIMEOUT};
    let profile = state.config.profile.clone();
    let provider = siwc::provider_id();
    let host_id = match siwc::load_or_create_host_id(&profile.home) {
        Ok(host_id) => host_id,
        Err(error) => return oauth_detail(500, error.message()),
    };
    let registration = match crate::provider::runtime::siwc_registration(&profile) {
        Ok(Some(registration)) => registration,
        Ok(None) => siwc::SiwcRegistration::default(),
        Err(error) => return oauth_detail(500, error.to_string()),
    };
    let listener = match SiwcCallbackListener::bind() {
        Ok(listener) => listener,
        Err(error) => return oauth_detail(500, error.message()),
    };
    let redirect_uri = listener.redirect_uri().to_owned();
    let authorization = siwc::start_authorization(&registration, &host_id, &redirect_uri);
    let session_id = new_oauth_session_id();
    let status = Arc::new(Mutex::new(SiwcSessionStatus {
        status: "pending".to_owned(),
        error_message: None,
        auth_url: authorization.authorize_url.clone(),
        expires_in: SIWC_CALLBACK_TIMEOUT.as_secs(),
        poll_interval: 1,
    }));
    state
        .oauth_siwc_sessions
        .lock()
        .expect("oauth siwc sessions")
        .insert(
            session_id.clone(),
            SiwcSessionEntry {
                provider: provider.clone(),
                status: Arc::clone(&status),
            },
        );
    let home = profile;
    let thread_authorization = authorization.clone();
    std::thread::spawn(move || {
        let result = listener
            .wait(SIWC_CALLBACK_TIMEOUT)
            .and_then(|callback| {
                siwc::complete_sign_in(
                    &home,
                    &provider,
                    &registration,
                    &thread_authorization,
                    &callback,
                )
            })
            .map_err(|error| error.message().to_owned());
        let mut guard = match status.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        match result {
            Ok(_) => {
                guard.status = "approved".to_owned();
                guard.error_message = None;
            }
            Err(error) => {
                guard.status = "error".to_owned();
                guard.error_message = Some(error);
            }
        }
    });
    Response::json(
        200,
        &json!({
            "session_id": session_id,
            "flow": "siwc",
            "auth_url": authorization.authorize_url,
            "expires_in": SIWC_CALLBACK_TIMEOUT.as_secs(),
            "poll_interval": 1,
        }),
    )
}

/// OpenAI Codex device login for the desktop Providers screen (`device_code` flow).
fn start_codex_device_session(state: &Arc<ServerState>) -> Response {
    let profile = state.config.profile.clone();
    let start = match crate::provider::runtime::codex_request_device_code(&profile, None) {
        Ok(start) => start,
        Err(error) => {
            let status = match &error {
                crate::error::AppError::InvalidInput(_) | crate::error::AppError::Config(_) => 400,
                _ => 502,
            };
            return oauth_detail(status, error.to_string());
        }
    };
    let session_id = new_oauth_session_id();
    let poll_interval = start.interval_secs.max(3);
    let user_code = start.user_code.clone();
    let verification_uri = start.verification_uri.clone();
    let status = Arc::new(Mutex::new(DeviceSessionStatus {
        status: "pending".to_owned(),
        error_message: None,
        user_code: user_code.clone(),
        verification_url: verification_uri.clone(),
        verification_uri_complete: None,
        expires_in: 900,
        poll_interval,
    }));
    state
        .oauth_device_sessions
        .lock()
        .expect("oauth device sessions")
        .insert(
            session_id.clone(),
            DeviceSessionEntry {
                provider: "openai-codex".to_owned(),
                status: Arc::clone(&status),
            },
        );
    let home = profile;
    std::thread::spawn(move || {
        let result = crate::provider::runtime::codex_poll_device_code(
            &start,
            std::time::Duration::from_secs(900),
        )
        .and_then(|(access, refresh)| {
            crate::provider::runtime::codex_save_login(&home, &access, &refresh)?;
            crate::provider::runtime::mark_provider_active_if_unset(&home, "openai-codex")?;
            crate::provider::runtime::ensure_configured_provider(&home, "openai-codex")?;
            crate::provider::runtime::select_codex_default_model(&home, &access);
            Ok(())
        });
        let mut guard = match status.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        match result {
            Ok(()) => {
                guard.status = "approved".to_owned();
                guard.error_message = None;
            }
            Err(error) => {
                guard.status = "error".to_owned();
                guard.error_message = Some(error.to_string());
            }
        }
    });
    Response::json(
        200,
        &json!({
            "session_id": session_id,
            "flow": "device_code",
            "user_code": user_code,
            "verification_url": verification_uri,
            "verification_uri_complete": null,
            "expires_in": 900,
            "poll_interval": poll_interval,
        }),
    )
}

fn oauth_cli_route(state: &Arc<ServerState>, request: &Request, rest: &str) -> Response {
    use crate::provider::plugin::{
        cli_login_profile, registered_external_profile, start_cli_login, CLI_LOGIN_FLOW,
        CLI_LOGIN_PRIMARY,
    };
    let provider_head = rest.split('/').next().unwrap_or("");
    if let Some(message) = crate::provider::runtime::removed_provider_message(provider_head) {
        return oauth_detail(410, message);
    }

    if let Some(session_id) = rest.strip_prefix("sessions/") {
        if request.method != "DELETE" {
            return method_not_allowed(&request.method, "DELETE");
        }
        if session_id.is_empty() || session_id.contains('/') {
            return Response::error(404, "not found");
        }
        let removed = state
            .oauth_sessions
            .lock()
            .expect("oauth sessions")
            .remove(session_id);
        let removed_device = state
            .oauth_device_sessions
            .lock()
            .expect("oauth device sessions")
            .remove(session_id)
            .is_some();
        let removed_siwc = state
            .oauth_siwc_sessions
            .lock()
            .expect("oauth siwc sessions")
            .remove(session_id)
            .is_some();
        if let Some(entry) = removed {
            entry.session.cancel();
            return Response::json(200, &json!({"ok": true, "session_id": session_id}));
        }
        if removed_device || removed_siwc {
            return Response::json(200, &json!({"ok": true, "session_id": session_id}));
        }
        return Response::json(200, &json!({"ok": false, "message": "session not found"}));
    }

    let Some((provider_id, suffix)) = rest.split_once('/') else {
        return disconnect_oauth_provider(state, request, rest);
    };
    if provider_id.is_empty() || provider_id.contains('/') {
        return Response::error(404, "not found");
    }

    if suffix == "accounts" {
        if request.method != "GET" {
            return method_not_allowed(&request.method, "GET");
        }
        let detail = format!("{provider_id} has no sign-in Hermex can run");
        if cli_login_profile(provider_id).is_none() {
            return oauth_detail(400, detail);
        }
        return match oauth_cli_account_rows(&state.config.profile, provider_id) {
            Ok(accounts) => {
                Response::json(200, &json!({"provider": provider_id, "accounts": accounts}))
            }
            Err(error) => oauth_detail(500, error.to_string()),
        };
    }

    if let Some(entry_id) = suffix.strip_prefix("accounts/") {
        if entry_id.is_empty() || entry_id.contains('/') {
            return Response::error(404, "not found");
        }
        if request.method != "DELETE" {
            return method_not_allowed(&request.method, "DELETE");
        }
        let detail = format!("{provider_id} has no sign-in Hermex can run");
        if cli_login_profile(provider_id).is_none() {
            return oauth_detail(400, detail);
        }
        return match remove_oauth_cli_account(&state.config.profile, provider_id, entry_id) {
            Ok(true) => Response::json(200, &json!({"ok": true, "provider": provider_id})),
            Ok(false) => oauth_detail(404, "No such account"),
            Err(error) => oauth_detail(500, error.to_string()),
        };
    }

    if suffix == "start" {
        if request.method != "POST" {
            return method_not_allowed(&request.method, "POST");
        }
        let body = match oauth_json_body(request) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let account = match body.get("account") {
            None | Some(Value::Null) => CLI_LOGIN_PRIMARY,
            Some(Value::String(value)) if !value.trim().is_empty() => value.trim(),
            Some(Value::String(_)) => CLI_LOGIN_PRIMARY,
            Some(_) => return oauth_detail(400, "account must be a string"),
        };
        // The Sign in with ChatGPT plan lane is a loopback PKCE flow; the request
        // selects it explicitly with `{"flow": "siwc"}`. The legacy device flow
        // stays the default for the same provider id.
        if crate::provider::siwc::is_siwc_provider(provider_id) {
            let flow = body
                .get("flow")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if flow == "siwc" {
                return start_siwc_session(state);
            }
        }
        // Codex and xAI use device flows; route them here even when their OAuth client ID is
        // not configured so the start response carries the actionable setup error.
        if supports_device_flow(provider_id) {
            return start_device_session(state, provider_id);
        }
        let Some(profile) = cli_login_profile(provider_id) else {
            let detail = if registered_external_profile(provider_id).is_some() {
                format!(
                    "{provider_id} signs in outside Hermex. Sign in under Settings → Providers, then try again."
                )
            } else {
                format!("Unknown provider {provider_id}")
            };
            return oauth_detail(400, detail);
        };
        let session = match start_cli_login(
            &profile,
            provider_id,
            account,
            &state.config.profile.home,
            None,
        ) {
            Ok(session) => session,
            Err(error) => return oauth_detail(error.status_code(), error.detail()),
        };
        let session_id = new_oauth_session_id();
        state.oauth_sessions.lock().expect("oauth sessions").insert(
            session_id.clone(),
            OAuthSessionEntry {
                provider: provider_id.to_owned(),
                session,
            },
        );
        return Response::json(
            200,
            &json!({
                "session_id": session_id,
                "flow": CLI_LOGIN_FLOW,
                "account": account,
                "expires_in": crate::provider::plugin::CLI_LOGIN_EXPIRES_IN,
                "poll_interval": 1,
            }),
        );
    }

    if suffix == "submit" {
        if request.method != "POST" {
            return method_not_allowed(&request.method, "POST");
        }
        let body = match oauth_json_body(request) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let Some(session_id) = body.get("session_id").and_then(Value::as_str) else {
            return oauth_detail(400, "session_id and code are required");
        };
        let Some(code) = body.get("code").and_then(Value::as_str) else {
            return oauth_detail(400, "session_id and code are required");
        };
        let entry = state
            .oauth_sessions
            .lock()
            .expect("oauth sessions")
            .get(session_id)
            .map(|entry| (entry.provider.clone(), Arc::clone(&entry.session)));
        let Some((session_provider, session)) = entry else {
            return oauth_detail(404, "Session not found or expired");
        };
        if session_provider != provider_id {
            return oauth_detail(400, "OAuth session mismatch");
        }
        return match session.submit(code) {
            Ok(()) => Response::json(200, &json!({"ok": true, "status": "pending"})),
            Err(error) => oauth_detail(error.status_code(), error.detail()),
        };
    }

    if let Some(session_id) = suffix.strip_prefix("poll/") {
        if request.method != "GET" {
            return method_not_allowed(&request.method, "GET");
        }
        if session_id.is_empty() || session_id.contains('/') {
            return Response::error(404, "not found");
        }
        let siwc = state
            .oauth_siwc_sessions
            .lock()
            .expect("oauth siwc sessions")
            .get(session_id)
            .map(|entry| (entry.provider.clone(), Arc::clone(&entry.status)));
        if let Some((siwc_provider, status)) = siwc {
            if siwc_provider != provider_id {
                return oauth_detail(400, "OAuth session mismatch");
            }
            let guard = status.lock().expect("siwc session status");
            return Response::json(
                200,
                &json!({
                    "session_id": session_id,
                    "status": guard.status,
                    "error_message": guard.error_message,
                    "auth_url": guard.auth_url,
                    "expires_in": guard.expires_in,
                    "poll_interval": guard.poll_interval,
                }),
            );
        }
        let device = state
            .oauth_device_sessions
            .lock()
            .expect("oauth device sessions")
            .get(session_id)
            .map(|entry| (entry.provider.clone(), Arc::clone(&entry.status)));
        if let Some((device_provider, status)) = device {
            if device_provider != provider_id {
                return oauth_detail(400, "OAuth session mismatch");
            }
            let guard = status.lock().expect("device session status");
            return Response::json(
                200,
                &json!({
                    "session_id": session_id,
                    "status": guard.status,
                    "error_message": guard.error_message,
                    "user_code": guard.user_code,
                    "verification_url": guard.verification_url,
                    "verification_uri_complete": guard.verification_uri_complete,
                    "expires_in": guard.expires_in,
                    "poll_interval": guard.poll_interval,
                }),
            );
        }
        let entry = state
            .oauth_sessions
            .lock()
            .expect("oauth sessions")
            .get(session_id)
            .map(|entry| (entry.provider.clone(), Arc::clone(&entry.session)));
        let Some((session_provider, session)) = entry else {
            return oauth_detail(404, "Session not found or expired");
        };
        if session_provider != provider_id {
            return oauth_detail(400, "OAuth session mismatch");
        }
        let poll = session.poll();
        return Response::json(
            200,
            &json!({
                "status": poll.status,
                "account": poll.account,
                "auth_url": poll.auth_url,
                "callback_url": poll.callback_url,
                "cli_message": poll.cli_message,
                "error_message": poll.error_message,
            }),
        );
    }

    Response::error(404, "not found")
}

fn oauth_cli_account_rows(home: &ProfileHome, provider_id: &str) -> Result<Vec<Value>, AppError> {
    use crate::credential_pool::{load_pool, STATUS_DEAD, STATUS_EXHAUSTED};
    let mut pool = load_pool(home, provider_id)?;
    let current_id = pool
        .peek(None, None)
        .map(|entry| entry.id)
        .filter(|id| !id.is_empty());
    let now = crate::web_common::now_secs() as f64;
    let rows = pool
        .entries()
        .iter()
        .map(|entry| {
            let reset = entry.last_error_reset_at.unwrap_or(0.0);
            let state = if entry.last_status.as_deref() == Some(STATUS_DEAD) {
                "signed_out"
            } else if entry.last_status.as_deref() == Some(STATUS_EXHAUSTED) && reset > now {
                "rate_limited"
            } else if current_id.as_deref() == Some(entry.id.as_str()) {
                "active"
            } else {
                "ready"
            };
            let reset_at = (state == "rate_limited").then_some(reset);
            let login_dir = entry
                .extra
                .get("login_dir")
                .and_then(Value::as_str)
                .unwrap_or("");
            let can_sign_in = !login_dir.is_empty() && Path::new(login_dir).is_dir();
            json!({
                "id": entry.id,
                "label": entry.label,
                "state": state,
                "reset_at": reset_at,
                "can_sign_in": can_sign_in,
            })
        })
        .collect();
    Ok(rows)
}

fn remove_oauth_cli_account(
    home: &ProfileHome,
    provider_id: &str,
    entry_id: &str,
) -> Result<bool, AppError> {
    use crate::credential_pool::load_pool;
    let mut pool = load_pool(home, provider_id)?;
    let login_dir = pool
        .entries()
        .iter()
        .find(|entry| entry.id == entry_id)
        .map(|entry| {
            entry
                .extra
                .get("login_dir")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        });
    let Some(login_dir) = login_dir else {
        return Ok(false);
    };
    if pool.remove_id(entry_id).is_none() {
        return Ok(false);
    }
    remove_owned_cli_login_dir(home, provider_id, &login_dir);
    Ok(true)
}

fn remove_owned_cli_login_dir(home: &ProfileHome, provider_id: &str, login_dir: &str) {
    if login_dir.is_empty() {
        return;
    }
    let root = home.home.join("cli-logins").join(provider_id);
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let Ok(dir) = Path::new(login_dir).canonicalize() else {
        return;
    };
    if dir.parent() == Some(root.as_path()) && dir != root {
        let _ = fs::remove_dir_all(dir);
    }
}

fn oauth_provider_info(provider_id: &str) -> Option<(String, bool)> {
    let (name, flow) = match provider_id {
        "openai-codex" => ("ChatGPT or Codex Subscription", "device_code"),
        "qwen-oauth" => ("Qwen (legacy Qwen CLI login, discontinued)", "external"),
        "minimax-oauth" => ("MiniMax (OAuth)", "device_code"),
        "xai-oauth" => ("xAI Grok OAuth (SuperGrok / Premium+)", "device_code"),
        "anthropic" => ("Anthropic Account", "external"),
        "claude-code" => (
            "Anthropic OAuth: Required Extra Usage Credits to Use Subscription",
            "external",
        ),
        other => {
            let profile = crate::provider::plugin::registered_external_profiles()
                .into_iter()
                .find(|profile| profile.provider_id == other)?;
            let name = if profile.display_name.trim().is_empty() {
                profile.provider_id.clone()
            } else {
                profile.display_name.clone()
            };
            return Some((name, false));
        }
    };
    Some((
        name.to_owned(),
        flow != "external" || provider_id == "anthropic",
    ))
}

fn disconnect_oauth_provider(
    state: &Arc<ServerState>,
    request: &Request,
    provider_id: &str,
) -> Response {
    if request.method != "DELETE" {
        return method_not_allowed(&request.method, "DELETE");
    }
    let Some((name, disconnectable)) = oauth_provider_info(provider_id) else {
        let mut available: Vec<String> = [
            "anthropic",
            "claude-code",
            "minimax-oauth",
            "openai-codex",
            "qwen-oauth",
            "xai-oauth",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(
            crate::provider::plugin::registered_external_profiles()
                .into_iter()
                .map(|profile| profile.provider_id),
        )
        .collect();
        available.sort();
        available.dedup();
        return oauth_detail(
            400,
            format!(
                "Unknown provider: {provider_id}. Available: {}",
                available.join(", ")
            ),
        );
    };
    if !disconnectable {
        let hint = if provider_id == "claude-code" {
            "Managed outside Hermex — run the disconnect command to remove it."
        } else {
            "Managed by that provider's CLI; remove it there."
        };
        return oauth_detail(
            400,
            format!("{name} cannot be disconnected automatically. {hint}"),
        );
    }
    let home = &state.config.profile;
    let mut store = match crate::credential_pool::read_auth_store(home) {
        Ok(store) => store,
        Err(error) => return oauth_detail(500, error.to_string()),
    };
    let mut cleared = false;
    if let Some(providers) = store.get_mut("providers").and_then(Value::as_object_mut) {
        if providers.remove(provider_id).is_some() {
            cleared = true;
        }
    }
    if let Some(pool) = store
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
    {
        if pool.remove(provider_id).is_some() {
            cleared = true;
        }
    }
    if provider_id == "anthropic" {
        let file = home.home.join(".anthropic_oauth.json");
        if file.exists() {
            if let Err(error) = fs::remove_file(&file) {
                return oauth_detail(500, error.to_string());
            }
            cleared = true;
        }
    }
    if cleared {
        if let Err(error) = crate::credential_pool::write_auth_store(home, &store) {
            return oauth_detail(500, error.to_string());
        }
    }
    if !cleared {
        return oauth_detail(
            409,
            format!("No stored credentials were removed for {name}."),
        );
    }
    Response::json(200, &json!({"ok": true, "provider": provider_id}))
}

fn new_api_routes(state: &Arc<ServerState>, request: &Request) -> Option<Response> {
    let home = &state.config.profile;
    crate::web_ops::handle(request, home)
        .or_else(|| crate::web_webapp::handle(request, home))
        .or_else(|| crate::web_local_models::handle(request, home))
        .or_else(|| crate::web_cloud::handle(request, home))
        .or_else(|| crate::web_audio::handle(request, home))
        .or_else(|| crate::web_system::handle(request, home))
        .or_else(|| crate::web_tools::handle(request, home))
        .or_else(|| crate::web_model::handle(request, home))
        .or_else(|| crate::web_mcp::handle(request, home))
        .or_else(|| crate::web_memory::handle(request, home))
        .or_else(|| crate::web_messaging::handle(request, home))
        .or_else(|| crate::web_webhooks::handle(request, home))
        .or_else(|| crate::web_files::handle(request, home))
        .or_else(|| crate::web_cron::handle(request, home))
        .or_else(|| crate::web_skills::handle(request, home))
        .or_else(|| crate::web_profiles::handle(request, home))
        .or_else(|| crate::web_sessions::handle(request, home))
        .or_else(|| crate::web_market::handle(request, home))
}

fn gap_route_response(_request: &Request) -> Response {
    Response::error(404, "not found")
}

// Route templates implemented by the dedicated desktop web modules (web_*.rs). Kept as
// explicit literals so the contract inventory recognizes real implementations in those modules.
#[allow(dead_code)]
const IMPLEMENTED_DESKTOP_ROUTE_TEMPLATES: &[&str] = &[
    "/api/actions/{param}/status",
    "/api/audio/elevenlabs/voices",
    "/api/audio/speak",
    "/api/audio/speak-stream",
    "/api/audio/stt-lease",
    "/api/audio/transcribe",
    "/api/audio/transcribe-stream",
    "/api/audio/tts-lease",
    "/api/audio/voice-config",
    "/api/audio/voice-live/release",
    "/api/audio/voice-live/session",
    "/api/audio/voice-live/status",
    "/api/cloud/agents/{param}/connect",
    "/api/cloud/agents/{param}/start",
    "/api/cloud/agents{param}",
    "/api/cloud/machines/refresh",
    "/api/cron/blueprints",
    "/api/cron/blueprints/instantiate",
    "/api/cron/delivery-targets",
    "/api/cron/delivery-targets{param}",
    "/api/cron/jobs/paused/{param}{param}",
    "/api/cron/jobs/{param}",
    "/api/cron/jobs/{param}/cancel{param}",
    "/api/cron/jobs/{param}/pause{param}",
    "/api/cron/jobs/{param}/resume{param}",
    "/api/cron/jobs/{param}/runs",
    "/api/cron/jobs/{param}/trigger{param}",
    "/api/cron/jobs/{param}{param}",
    "/api/cron/jobs{param}",
    "/api/delegation/backend",
    "/api/delegation/backends/model_map",
    "/api/delegation/backends/profile_routes",
    "/api/desktop-plugins/adopt",
    "/api/desktop-plugins/reconcile",
    "/api/desktop-plugins/root",
    "/api/desktop-plugins/{param}",
    "/api/fs/default-cwd",
    "/api/fs/download",
    "/api/fs/read-data-url",
    "/api/fs/rename",
    "/api/fs/stat",
    "/api/fs/{param}",
    "/api/gateway-connections/{param}/oauth",
    "/api/git/file-diff",
    "/api/git/github-pr",
    "/api/git/{param}",
    "/api/hermes/update/active-work",
    "/api/hermes/update/cancel",
    "/api/hermes/update/channel",
    "/api/hermes/update/check{param}",
    "/api/local-models/activate",
    "/api/local-models/catalog",
    "/api/local-models/download",
    "/api/local-models/download-browsed",
    "/api/local-models/download/pause",
    "/api/local-models/download/resume",
    "/api/local-models/eject",
    "/api/local-models/hardware",
    "/api/local-models/jobs",
    "/api/local-models/jobs/{param}",
    "/api/local-models/models/{param}",
    "/api/local-models/quickstart",
    "/api/local-models/runtime/install",
    "/api/local-models/search",
    "/api/local-models/search/files",
    "/api/local-models/server",
    "/api/local-models/sideload",
    "/api/local-models/status",
    "/api/mcp/oauth/callback/",
    "/api/mcp/oauth/flows/{param}",
    "/api/mcp/servers",
    "/api/mcp/servers/{param}/auth",
    "/api/mcp/servers/{param}/enabled",
    "/api/mcp/servers/{param}/test",
    "/api/mcp/servers/{param}/test{param}",
    "/api/mcp/servers/{param}/tools",
    "/api/memory/providers/{param}/config",
    "/api/memory/providers/{param}/oauth/start",
    "/api/memory/providers/{param}/oauth/status",
    "/api/messaging/catalog/{param}/install",
    "/api/messaging/platforms",
    "/api/messaging/platforms/{param}",
    "/api/messaging/platforms/{param}/test",
    "/api/messaging/relay",
    "/api/messaging/relay/link/{param}",
    "/api/messaging/relay/{param}/accounts/{param}",
    "/api/messaging/relay/{param}/link",
    "/api/messaging/telegram/onboarding/start",
    "/api/diagnostics/export",
    "/api/messaging/telegram/onboarding/{param}",
    "/api/messaging/telegram/onboarding/{param}/apply",
    "/api/ops/backup",
    "/api/ops/backup/chunk",
    "/api/ops/backup/download",
    "/api/ops/debug-share",
    "/api/ops/doctor",
    "/api/ops/import",
    "/api/ops/security-audit",
    "/api/ops/transfer/chunk",
    "/api/ops/transfer/pack",
    "/api/ops/transfer/pack/discard",
    "/api/ops/transfer/profiles",
    "/api/ops/transfer/profiles/status",
    "/api/ops/transfer/profiles/undo",
    "/api/ops/transfer/restore",
    "/api/pairing/approve",
    "/api/pairing/revoke",
    "/api/plugins/{param}",
    "/api/plugins/{param}/status",
    "/api/profiles/active",
    "/api/profiles/import",
    "/api/profiles/projects/tree",
    "/api/profiles/{param}",
    "/api/profiles/{param}/export",
    "/api/profiles/{param}/export/download",
    "/api/profiles/{param}/setup-command",
    "/api/profiles/{param}/soul",
    "/api/providers/oauth/{param}/accounts",
    "/api/providers/oauth/{param}/accounts/{param}",
    "/api/providers/oauth/{param}/poll/{param}",
    "/api/providers/oauth/{param}/poll/{param}{param}",
    "/api/providers/oauth/{param}/submit",
    "/api/providers/oauth/{param}{param}",
    "/api/relay/{param}",
    "/api/relay/{param}{param}",
    "/api/sessions/owner-backfill",
    "/api/sessions/{param}/messages/around",
    "/api/sessions/{param}/messages/{param}",
    "/api/sessions/{param}/mutation-snapshot",
    "/api/sessions/{param}/timeline",
    "/api/skills/hub/install",
    "/api/skills/hub/official",
    "/api/skills/hub/preview",
    "/api/skills/hub/scan",
    "/api/skills/hub/search",
    "/api/skills/hub/sources",
    "/api/skills/hub/uninstall",
    "/api/skills/hub/update",
    "/api/skills/hub/updates",
    "/api/tools/browser/real-profile",
    "/api/tools/computer-use/permissions/grant",
    "/api/tools/computer-use/status",
    "/api/tools/terminal/backend",
    "/api/tools/terminal/backends",
    "/api/tools/toolsets/{param}",
    "/api/tools/toolsets/{param}/config",
    "/api/tools/toolsets/{param}/model",
    "/api/tools/toolsets/{param}/models",
    "/api/tools/toolsets/{param}/post-setup",
    "/api/tools/toolsets/{param}/provider",
    "/api/webapp-access/restart",
    "/api/webapp-access/start",
    "/api/webapp-access/status",
    "/api/webapp-access/stop",
    "/api/webhooks/enable",
    "/api/webhooks/{param}",
    "/api/webhooks/{param}/enabled",
];

/// Everything that may block on filesystem, SQLite, process or network IO. Runs on Tokio's
/// blocking pool so a slow route never starves the 2-worker runtime serving `/api/health` and
/// concurrent desktop bridge calls.
fn dispatch_blocking(state: &Arc<ServerState>, request: &Request) -> Option<Response> {
    if request.path == "/api/remote/ticket" {
        return Some(remote_ticket_route(state, request));
    }
    if let Some(response) = new_api_routes(state, request) {
        return Some(response);
    }
    if request.path == "/api/dashboard/themes" {
        return Some(dashboard_themes_get(state, request));
    }
    if request.path == "/api/dashboard/theme" {
        return Some(dashboard_theme_put(state, request));
    }
    if request.path == "/api/dashboard/font" {
        return Some(dashboard_font_route(state, request));
    }
    if request.path == "/api/chat" {
        return Some(method_not_allowed(&request.method, "POST"));
    }
    if request.path == "/api/events" {
        return Some(if request.method == "HEAD" {
            sse_response_headers()
        } else {
            method_not_allowed(&request.method, "GET, HEAD")
        });
    }
    if request.path == "/api/fs/export-report" || request.path == "/api/fs/export-report/preflight"
    {
        return Some(
            crate::report_export::handle(request, &state.config.profile)
                .unwrap_or_else(|| Response::error(404, "not found")),
        );
    }
    if request.path.starts_with("/api/fs/") {
        return Some(
            crate::web_fs::handle(request, &state.config.profile)
                .unwrap_or_else(|| Response::error(404, "not found")),
        );
    }
    if request.path.starts_with("/api/git/") {
        return Some(
            crate::web_git::handle(request, &state.config.profile)
                .unwrap_or_else(|| Response::error(404, "not found")),
        );
    }
    if request.path == "/api/ui-preferences" {
        return Some(crate::ui_preferences::handle(
            request,
            &state.config.profile,
        ));
    }
    if request.path.starts_with("/api/model/") {
        return Some(model_api_route(state, request));
    }
    if request.path == "/api/providers/custom-endpoints"
        || request.path.starts_with("/api/providers/custom-endpoints/")
    {
        return Some(custom_endpoints_route(state, request));
    }
    if request.path == "/api/cron/jobs" || request.path == "/api/cron/jobs/" {
        return Some(cron_jobs_route(request));
    }
    if request.path.starts_with("/api/profiles/sessions") {
        return Some(profiles_sessions_route(state, request));
    }
    if request.path == "/api/profiles" || request.path == "/api/profiles/" {
        return Some(profiles_route(state, request));
    }
    if request.path == "/api/skills" || request.path == "/api/skills/" {
        return Some(skills_route(state, request));
    }
    if request.path == "/api/tools/toolsets" {
        return Some(toolsets_route(state, request));
    }
    if request.path == "/api/logs" {
        return Some(logs_route(state, request));
    }
    if request.path == "/api/diagnostics/export" || request.path == "/api/ops/diagnostics/export" {
        return Some(diagnostics_export_route(state, request));
    }
    if request.path == "/api/analytics/usage" {
        return Some(analytics_route(request));
    }
    if request.path == "/api/config" || request.path.starts_with("/api/config/") {
        return Some(config_api_route(state, request));
    }
    if request.path == "/api/env" || request.path == "/api/env/reveal" {
        return Some(env_api_route(state, request));
    }
    if request.path == "/api/status" {
        return Some(status_api_route(state, request));
    }
    if request.path == "/api/providers/validate" {
        return Some(Response::json(
            200,
            &json!({
                "ok": true,
                "reachable": false,
                "message": "Credential saved; live connectivity is validated at chat time in this build.",
            }),
        ));
    }
    if request.path == "/api/providers/oauth" {
        return Some(oauth_catalog_route(state, request));
    }
    if let Some(rest) = request.path.strip_prefix("/api/providers/oauth/") {
        return Some(oauth_cli_route(state, request, rest));
    }
    None
}

/// The server-rendered dashboard shell paths: `/dashboard` and its trailing-slash alias.
fn is_dashboard_page_path(path: &str) -> bool {
    path == "/dashboard" || path == "/dashboard/"
}

/// `GET /` without a static asset directory redirects to the dashboard shell, preserving the
/// query string (so a `?token=` bootstrap and other parameters survive the hop).
fn dashboard_root_redirect(request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let mut location = String::from("/dashboard");
    if !request.query.is_empty() {
        location.push('?');
        for (index, (key, value)) in request.query.iter().enumerate() {
            if index > 0 {
                location.push('&');
            }
            location.push_str(&percent_encode_query(key));
            location.push('=');
            location.push_str(&percent_encode_query(value));
        }
    }
    Response::new(302).header("location", &location)
}

fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn dispatch(state: &Arc<ServerState>, request: &Request, auth: AuthKind) -> Response {
    let response = if request.path == "/api/health" {
        health_response(state, request)
    } else if request.path == "/" && state.config.static_dir.is_none() {
        // The redirect itself must not issue the session cookie: authentication happens on the
        // protected `/dashboard` target (bearer, cookie, or the preserved `?token=`).
        return dashboard_root_redirect(request);
    } else if is_dashboard_page_path(&request.path) {
        dashboard_page(state, request).await
    } else if let Some(response) = dispatch_blocking_offload(state, request).await {
        response
    } else if request.path == "/api/sessions" {
        list_sessions(state, request).await
    } else if request.path == "/api/sessions/search" {
        search_sessions(state, request).await
    } else if let Some(session_id) = request.path.strip_prefix("/api/sessions/") {
        session_detail(state, request, session_id).await
    } else if request.path == "/api/search" {
        search_sessions(state, request).await
    } else if let Some(panel_id) = request.path.strip_prefix("/api/dashboard/") {
        dashboard_panel(state, request, panel_id).await
    } else if request.path == "/api/dashboard" {
        Response::error(404, "not found")
    } else if matches!(
        request.path.as_str(),
        "/api/media" | "/api/media/proxy" | "/api/chat/image-upload" | "/api/chat/media-upload"
    ) {
        crate::web_media::handle(request, &state.config.profile)
            .await
            .unwrap_or_else(|| Response::error(404, "not found"))
    } else if request.path == "/api/files" || request.path == "/api/chat/file-upload" {
        upload_file(state, request).await
    } else if request.path == "/api" {
        Response::error(404, "not found")
    } else if request.path.starts_with("/api/") {
        gap_route_response(request)
    } else {
        static_asset(state, request).await
    };
    attach_cookie(state, request, auth, response)
}

/// Route families served by async handlers above; avoid cloning large upload bodies before they
/// reach those handlers.
fn async_route_path(request: &Request) -> bool {
    matches!(
        request.path.as_str(),
        "/api/health"
            | "/api/media"
            | "/api/media/proxy"
            | "/api/chat/image-upload"
            | "/api/chat/media-upload"
            | "/api/files"
            | "/api/chat/file-upload"
            | "/api/sessions"
            | "/api/sessions/search"
            | "/api/search"
            | "/dashboard"
    )
}

async fn dispatch_blocking_offload(
    state: &Arc<ServerState>,
    request: &Request,
) -> Option<Response> {
    if async_route_path(request) || is_dashboard_panel(request) {
        return None;
    }
    let owned_request = request.clone();
    let owned_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || dispatch_blocking(&owned_state, &owned_request)).await
    {
        Ok(response) => response,
        Err(error) => Some(Response::error(500, &format!("web worker failed: {error}"))),
    }
}

fn is_dashboard_panel(request: &Request) -> bool {
    request.path.starts_with("/api/dashboard/")
        && !matches!(
            request.path.as_str(),
            "/api/dashboard/themes" | "/api/dashboard/theme" | "/api/dashboard/font"
        )
}

fn attach_cookie(
    state: &ServerState,
    request: &Request,
    auth: AuthKind,
    mut response: Response,
) -> Response {
    if auth == AuthKind::Cookie {
        return response;
    }
    if cookie_value(&request.headers, WEB_SESSION_COOKIE)
        .is_some_and(|value| value == state.cookie.as_str())
    {
        return response;
    }
    response.header_mut(
        "set-cookie",
        &format!(
            "{WEB_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Strict",
            state.cookie
        ),
    );
    response
}

fn dashboard_themes_get(state: &ServerState, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = &state.config.profile;
    Response::json(
        200,
        &crate::dashboard_themes::themes_response(profile, &profile.root),
    )
}

fn dashboard_theme_put(state: &ServerState, request: &Request) -> Response {
    if request.method != "PUT" {
        return method_not_allowed(&request.method, "PUT");
    }
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(body) => body,
        Err(_) => return Response::error(400, "invalid JSON body"),
    };
    let Some(name) = body.get("name").and_then(Value::as_str) else {
        return Response::error(400, "name is required");
    };
    match crate::dashboard_themes::set_theme(&state.config.profile, name) {
        Ok(value) => Response::json(200, &value),
        Err(error) => Response::error(400, &error.to_string()),
    }
}

fn dashboard_font_route(state: &ServerState, request: &Request) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => Response::json(
            200,
            &crate::dashboard_themes::font_response(&state.config.profile),
        ),
        "PUT" => {
            let body: Value = match serde_json::from_slice(&request.body) {
                Ok(body) => body,
                Err(_) => return Response::error(400, "invalid JSON body"),
            };
            let Some(font) = body.get("font").and_then(Value::as_str) else {
                return Response::error(400, "font is required");
            };
            match crate::dashboard_themes::set_font(&state.config.profile, font) {
                Ok(value) => Response::json(200, &value),
                Err(error) => Response::error(400, &error.to_string()),
            }
        }
        method => method_not_allowed(method, "GET, PUT"),
    }
}

/// `POST /api/remote/ticket`: mint one interactive gateway WebSocket ticket for a paired
/// desktop attached over SSH (`hermex serve`). Bearer-token authenticated like every /api route.
fn remote_ticket_route(state: &ServerState, request: &Request) -> Response {
    if request.method != "POST" {
        return method_not_allowed(&request.method, "POST");
    }
    let Some(tickets) = state.config.remote_tickets.as_ref() else {
        return Response::error(404, "not found");
    };
    match tickets.mint(crate::gateway::TicketPurpose::Interactive) {
        Ok(ticket) => Response::json(
            200,
            &json!({
                "ticket": ticket,
                "profile_id": state.config.profile.name,
                "expires_in_seconds": 30,
            }),
        ),
        Err(error) => Response::error(503, &format!("ticket mint failed: {error}")),
    }
}

fn health_response(state: &ServerState, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    Response::json(
        200,
        &json!({
            "status": "ok",
            "version": crate::operations::build_version(),
            "profile": state.config.profile.name,
            "uptime_seconds": state.started.elapsed().as_secs(),
        }),
    )
}

async fn list_sessions(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let archived = request
        .query_param("archived")
        .unwrap_or("exclude")
        .to_owned();
    if !matches!(archived.as_str(), "exclude" | "only" | "include") {
        return Response::error(400, "archived must be one of: exclude, only, include");
    }
    let order = request.query_param("order").unwrap_or("created").to_owned();
    if !matches!(order.as_str(), "created" | "recent") {
        return Response::error(400, "order must be one of: created, recent");
    }
    let limit = match query_u32(request, "limit", 20, 0, MAX_LIST_LIMIT) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let offset = match query_u32(request, "offset", 0, 0, 100_000) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let min_messages = match request.query_param("min_messages") {
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) => value.max(0),
            Err(_) => return Response::error(400, "min_messages must be an integer"),
        },
        None => 0,
    };
    let home = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let source = request
        .query_param("source")
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let csv = |name: &str| -> Vec<String> {
        request
            .query_param(name)
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let sources = csv("sources");
    let exclude_sources = csv("exclude_sources");
    let meta = crate::web_sessions::load_meta(&home);
    let result = run_blocking(move || {
        if !home.state_path().try_exists()? {
            return Ok(Vec::new());
        }
        let store = SessionStore::open(&home)?;
        store.list(u32::MAX)
    })
    .await;
    match result {
        Ok(sessions) => {
            let mut filtered: Vec<(i64, String, Value)> = Vec::new();
            for session in sessions {
                if archived == "exclude" && session.archived {
                    continue;
                }
                if archived == "only" && !session.archived {
                    continue;
                }
                if session.message_count < min_messages {
                    continue;
                }
                let source_value = meta
                    .get(&session.id)
                    .and_then(|entry| entry.get("source"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("cli");
                if let Some(expected) = source.as_deref() {
                    if source_value != expected {
                        continue;
                    }
                }
                if !sources.is_empty() && !sources.iter().any(|item| item == source_value) {
                    continue;
                }
                if exclude_sources.iter().any(|item| item == source_value) {
                    continue;
                }
                let mut row = session_info_json(&session);
                crate::web_sessions::apply_session_meta_with_meta(&meta, &mut row);
                let primary = if order == "recent" {
                    session.last_active_at
                } else {
                    session.started_at
                };
                filtered.push((primary, session.id.clone(), row));
            }
            filtered.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
            let total = filtered.len();
            let rows: Vec<Value> = filtered
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(|(_, _, row)| row)
                .collect();
            Response::json(
                200,
                &json!({
                    "sessions": rows,
                    "total": total,
                    "limit": limit,
                    "offset": offset,
                    "storage": {},
                }),
            )
        }
        Err(error) => internal_error(error),
    }
}

async fn session_detail(state: &Arc<ServerState>, request: &Request, session_id: &str) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let (session_id, transcript) = match session_id.strip_suffix("/messages") {
        Some(id) => (id, true),
        None => (session_id, false),
    };
    if session_id.is_empty() || session_id.contains('/') || !safe_session_id(session_id) {
        return Response::error(404, "session not found");
    }
    let order = if transcript {
        match request.query_param("order").unwrap_or("oldest") {
            order @ ("latest" | "oldest") => order,
            _ => return Response::error(400, "invalid order"),
        }
    } else {
        "oldest"
    };
    let limit = match query_u32(request, "limit", 100, 1, MAX_PAGE_LIMIT) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let offset_key = if transcript && request.query_param("before_cursor").is_some() {
        "before_cursor"
    } else {
        "offset"
    };
    let offset = match query_u32(request, offset_key, 0, 0, 100_000) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = profile;
    let meta = crate::web_sessions::load_meta(&home);
    let session_id = session_id.to_owned();
    let result = run_blocking(move || {
        let store = SessionStore::open(&home)?;
        let Some(session) = store.get(&session_id)? else {
            return Ok(None);
        };
        let messages = store.read_messages(&session_id)?;
        Ok(Some((session, messages)))
    })
    .await;
    match result {
        Ok(None) => Response::error(404, "session not found"),
        Ok(Some((session, messages))) => {
            let total = messages.len();
            let start = (offset as usize).min(total);
            let end = start.saturating_add(limit as usize).min(total);
            if transcript {
                let page = if order == "latest" {
                    &messages[total - end..total - start]
                } else {
                    &messages[start..end]
                };
                return Response::json(
                    200,
                    &json!({
                        "session_id": session.id,
                        "profile": session.profile,
                        "messages": page,
                        "pagination": {
                            "offset": start, "limit": limit, "returned": page.len(),
                            "has_more": end < total, "order": order,
                            "next_cursor": (end < total).then(|| end.to_string()),
                        },
                    }),
                );
            }
            let page = &messages[start..end];
            let mut body = session_info_json(&session);
            crate::web_sessions::apply_session_meta_with_meta(&meta, &mut body);
            if let Some(object) = body.as_object_mut() {
                object.extend([
                    ("session".into(), json!(session)),
                    ("messages".into(), json!(page)),
                    ("offset".into(), json!(start)),
                    ("limit".into(), json!(limit)),
                    ("total".into(), json!(total)),
                    ("has_more".into(), json!(end < total)),
                ]);
            }
            Response::json(200, &body)
        }
        Err(error) => internal_error(error),
    }
}

async fn search_sessions(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let profile = match crate::web_common::profile_for(&state.config.profile, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Some(query) = request.query_param("q") else {
        return Response::error(400, "missing q");
    };
    let limit = match query_u32(request, "limit", 20, 0, MAX_SEARCH_LIMIT) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let session = request.query_param("session").map(str::to_owned);
    let query = query.to_owned();
    let search_query = query.clone();
    let home = profile;
    let result = run_blocking(move || {
        // The oracle's web search treats a never-initialized or zero-byte profile
        // database as an empty corpus (upstream 503 -> `{"results": []}`), not an
        // internal error; only an unreadable existing database fails the request.
        let state_path = home.state_path();
        let empty_store = !state_path.exists()
            || std::fs::metadata(&state_path)
                .map(|meta| meta.len() == 0)
                .unwrap_or(false);
        if !empty_store {
            return SessionStore::open(&home)?.search_messages(
                &search_query,
                limit,
                session.as_deref(),
            );
        }
        Ok(Vec::new())
    })
    .await;
    match result {
        Ok(hits) => {
            if request.path == "/api/sessions/search" {
                let results: Vec<_> = hits
                    .iter()
                    .map(|hit| {
                        json!({
                            "session_id": hit.session_id,
                            "role": hit.role,
                            "title": hit.title,
                            "model": hit.model,
                            "session_started": hit.session_started_at,
                            "profile": hit.session_profile,
                            "snippet": hit.snippet,
                            "source": null,
                        })
                    })
                    .collect();
                return Response::json(200, &json!({"results": results}));
            }
            let hits: Vec<Value> = hits
                .into_iter()
                .map(|hit| {
                    json!({
                        "session_id": hit.session_id,
                        "message_id": hit.message_id,
                        "role": hit.role,
                        "content": hit.content,
                        "created_at": hit.created_at,
                        "title": hit.title,
                        "model": hit.model,
                        "session_started_at": hit.session_started_at,
                        "session_profile": hit.session_profile,
                        "snippet": hit.snippet,
                        "rank": hit.rank,
                    })
                })
                .collect();
            Response::json(200, &json!({ "query": query, "hits": hits }))
        }
        Err(error) => internal_error(error),
    }
}

async fn dashboard_panel(state: &Arc<ServerState>, request: &Request, panel_id: &str) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let limit = match query_u32(
        request,
        "limit",
        dashboard::DEFAULT_PANEL_LIMIT as u32,
        1,
        dashboard::MAX_PANEL_LIMIT as u32,
    ) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = state.config.profile.clone();
    let uptime_seconds = state.started.elapsed().as_secs();
    let panel_id = panel_id.to_owned();
    let result = run_blocking(move || {
        let options = PanelOptions::for_home(&home)
            .with_limit(limit as usize)
            .with_uptime(uptime_seconds);
        dashboard::panel(&panel_id, &home, &options)
    })
    .await;
    match result {
        Ok(Some(panel)) => match serde_json::to_value(&panel) {
            Ok(value) => Response::json(200, &value),
            Err(_) => Response::error(500, "internal server error"),
        },
        Ok(None) => Response::error(404, "not found"),
        Err(error) => internal_error(error),
    }
}

async fn dashboard_page(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let limit = match query_u32(
        request,
        "limit",
        dashboard::DEFAULT_PANEL_LIMIT as u32,
        1,
        dashboard::MAX_PANEL_LIMIT as u32,
    ) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = state.config.profile.clone();
    let uptime_seconds = state.started.elapsed().as_secs();
    let result = run_blocking(move || {
        let options = PanelOptions::for_home(&home)
            .with_limit(limit as usize)
            .with_uptime(uptime_seconds);
        let panels = dashboard::all_panels(&home, &options)?;
        let generated_at = options.time.format_unix(options.now);
        Ok::<String, AppError>(dashboard::render_html(&home.name, &panels, &generated_at))
    })
    .await;
    match result {
        Ok(html) => Response::html(html),
        Err(error) => internal_error(error),
    }
}

pub(crate) fn method_not_allowed(method: &str, allow: &str) -> Response {
    let _ = method;
    Response::error(405, "method not allowed").header("allow", allow)
}

fn internal_error(error: AppError) -> Response {
    // The authenticated caller gets a stable category, not a store path or SQL fragment. The
    // operator gets the same category on stderr; no message or payload is logged.
    let category = match &error {
        AppError::InvalidInput(_) => "input",
        AppError::Io(_) => "io",
        AppError::Config(_) => "config",
        AppError::Persistence(_) => "persistence",
        AppError::Provider(_) => "provider",
        AppError::Gateway(_) => "gateway",
        AppError::OracleFailure(_) => "oracle",
        AppError::Deadline(_) => "deadline",
        AppError::UnsupportedEffect(_) => "unsupported-effect",
        AppError::Exit { .. } => "exit",
    };
    eprintln!("hermex web: request failed ({category})");
    Response::error(500, "internal server error")
}

fn query_u32(
    request: &Request,
    name: &str,
    default: u32,
    minimum: u32,
    maximum: u32,
) -> Result<u32, Response> {
    match request.query_param(name) {
        None => Ok(default),
        Some(raw) => match raw.parse::<u32>() {
            Ok(value) if value >= minimum && value <= maximum => Ok(value),
            Ok(_) => Err(Response::error(
                400,
                &format!("{name} must be between {minimum} and {maximum}"),
            )),
            Err(_) => Err(Response::error(400, &format!("{name} must be an integer"))),
        },
    }
}

fn safe_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SESSION_ID_BYTES
        && !value
            .chars()
            .any(|character| character.is_control() || character == '/')
}

async fn run_blocking<T, F>(work: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::Gateway(format!("web worker failed: {error}")))?
}

// ---------------------------------------------------------------------------
// Static assets
// ---------------------------------------------------------------------------

async fn static_asset(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return method_not_allowed(&request.method, "GET, HEAD");
    }
    let Some(root) = state.config.static_dir.clone() else {
        return Response::error(404, "not found");
    };
    let mut relative = request.path.trim_start_matches('/').to_owned();
    if relative.is_empty() {
        relative.push_str("index.html");
    }
    let checked = match path_safety::validate_relative(&relative) {
        Ok(path) => path,
        Err(_) => return Response::error(404, "not found"),
    };
    let candidate = root.join(checked);
    let resolved = match path_safety::validate_within_dir(&candidate, &root) {
        Ok(path) => path,
        Err(_) => return Response::error(404, "not found"),
    };
    let resolved = if resolved.is_dir() {
        let index = resolved.join("index.html");
        match path_safety::validate_within_dir(&index, &root) {
            Ok(path) => path,
            Err(_) => return Response::error(404, "not found"),
        }
    } else {
        resolved
    };
    let read_path = resolved.clone();
    let result = tokio::task::spawn_blocking(move || fs::read(read_path)).await;
    let Ok(Ok(bytes)) = result else {
        return Response::error(404, "not found");
    };
    let content_type = content_type_for(&resolved);
    let mut response = Response::new(200);
    response
        .headers
        .push(("content-type".to_owned(), content_type.to_owned()));
    response
        .headers
        .push(("cache-control".to_owned(), "no-cache".to_owned()));
    response.body = bytes;
    response
}

fn content_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Uploads
// ---------------------------------------------------------------------------

const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "exe", "com", "bat", "cmd", "msi", "msp", "scr", "pif", "cpl", "hta", "jar", "js", "jse",
    "wsf", "wsh", "vbs", "vbe", "ps1", "psm1", "psd1", "sh", "bash", "zsh", "fish", "bin", "run",
    "elf", "app", "appimage", "dmg", "pkg", "deb", "rpm", "apk", "dll", "so", "dylib", "sys",
    "drv", "ocx", "reg", "lnk", "py", "pyc", "pl", "php",
];

pub(crate) struct UploadFields {
    pub(crate) filename: Option<String>,
    pub(crate) content_type: Option<String>,
    pub(crate) data: Vec<u8>,
}

async fn upload_file(state: &Arc<ServerState>, request: &Request) -> Response {
    if request.method != "POST" {
        return method_not_allowed(&request.method, "POST");
    }
    let content_type = request
        .header("content-type")
        .unwrap_or("application/octet-stream");
    let fields = if content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        let Some(boundary) = multipart_boundary(content_type) else {
            return Response::error(400, "multipart boundary is missing");
        };
        match parse_multipart(&request.body, &boundary) {
            Some(fields) => fields,
            None => return Response::error(400, "malformed multipart body"),
        }
    } else {
        let filename = request
            .header("x-filename")
            .map(str::to_owned)
            .or_else(|| request.query_param("name").map(str::to_owned));
        UploadFields {
            filename,
            content_type: Some(content_type.to_owned()),
            data: request.body.clone(),
        }
    };
    let Some(filename) = fields.filename.filter(|name| !name.is_empty()) else {
        return Response::error(400, "filename is required");
    };
    let extension = upload_extension(&filename);
    if let Some(extension) = &extension {
        if EXECUTABLE_EXTENSIONS
            .iter()
            .any(|denied| denied.eq_ignore_ascii_case(extension))
        {
            return Response::error(415, "executable uploads are refused");
        }
    }
    let upload_dir = state.config.upload_dir.clone();
    let data = fields.data;
    if data.len() > state.config.max_upload_bytes {
        return Response::error(413, "upload too large");
    }
    let content_type = fields
        .content_type
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let size = data.len();
    let result = run_blocking(move || {
        for _ in 0..16 {
            let name = generated_upload_name(extension.as_deref());
            let path = upload_dir.join(&name);
            if crate::util::atomic::write_atomic_if_absent(&path, &data)? {
                return Ok(name);
            }
        }
        Err(AppError::InvalidInput(
            "could not allocate an unused upload name".to_owned(),
        ))
    })
    .await;
    match result {
        Ok(name) => Response::json(
            201,
            &json!({ "name": name, "size": size, "content_type": content_type }),
        ),
        Err(_) => Response::error(500, "upload could not be stored"),
    }
}

fn generated_upload_name(extension: Option<&str>) -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut name = hex_lower(&bytes);
    if let Some(extension) = extension {
        name.push('.');
        name.push_str(extension);
    }
    name
}

fn upload_extension(filename: &str) -> Option<String> {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let (_, extension) = base.rsplit_once('.')?;
    if extension.is_empty()
        || extension.len() > 16
        || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

pub(crate) fn multipart_boundary(content_type: &str) -> Option<String> {
    for parameter in content_type.split(';').skip(1) {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let value = value.trim().trim_matches('"');
        if value.is_empty()
            || value.len() > 70
            || value.chars().any(|character| character.is_control())
        {
            return None;
        }
        return Some(value.to_owned());
    }
    None
}

pub(crate) fn parse_multipart(body: &[u8], boundary: &str) -> Option<UploadFields> {
    let delimiter = format!("--{boundary}");
    let delimiter = delimiter.as_bytes();
    let separator = format!("\r\n--{boundary}");
    let mut position = find_bytes(body, delimiter)?;
    let mut found: Option<UploadFields> = None;
    loop {
        position += delimiter.len();
        if body.get(position..position + 2)? == b"--" {
            break;
        }
        if body.get(position..position + 2)? != b"\r\n" {
            return None;
        }
        position += 2;
        let header_end = position + find_bytes(&body[position..], b"\r\n\r\n")?;
        let headers = std::str::from_utf8(&body[position..header_end]).ok()?;
        let content_start = header_end + 4;
        let next_marker = find_bytes(&body[content_start..], separator.as_bytes())? + content_start;
        let content = &body[content_start..next_marker];
        if found.is_none() {
            let mut filename = None;
            let mut part_type = None;
            for line in headers.split("\r\n") {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-disposition") {
                    filename = disposition_filename(value);
                } else if name.eq_ignore_ascii_case("content-type") {
                    part_type = Some(value.trim().to_owned());
                }
            }
            if filename.is_some() {
                found = Some(UploadFields {
                    filename,
                    content_type: part_type,
                    data: content.to_vec(),
                });
            }
        }
        position = next_marker + 2;
    }
    found
}

fn disposition_filename(value: &str) -> Option<String> {
    for parameter in value.split(';') {
        let Some((name, raw)) = parameter.trim().split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("filename") {
            let raw = raw.trim().trim_matches('"');
            if raw.is_empty() {
                return None;
            }
            return Some(raw.to_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Server-sent events
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SseEvent {
    name: String,
    data: String,
}

impl SseEvent {
    fn new(name: impl Into<String>, data: Value) -> Self {
        Self {
            name: name.into(),
            data: data.to_string(),
        }
    }

    fn frame(&self, id: Option<u64>) -> String {
        let mut frame = String::new();
        if let Some(id) = id {
            let _ = writeln!(frame, "id: {id}");
        }
        let _ = writeln!(frame, "event: {}", self.name);
        for line in self.data.split('\n') {
            let _ = writeln!(frame, "data: {line}");
        }
        frame.push('\n');
        frame
    }
}

#[derive(Default)]
struct EventBus {
    sessions: Mutex<HashMap<String, BusSession>>,
}

struct BusSession {
    next_id: u64,
    history: VecDeque<(u64, Arc<SseEvent>)>,
    sender: broadcast::Sender<(u64, Arc<SseEvent>)>,
}

type EventReplay = (
    Vec<(u64, Arc<SseEvent>)>,
    broadcast::Receiver<(u64, Arc<SseEvent>)>,
);

impl EventBus {
    fn subscribe(&self, session: &str, last_event_id: Option<u64>) -> EventReplay {
        let mut sessions = self.sessions.lock().expect("event bus mutex poisoned");
        let entry = sessions
            .entry(session.to_owned())
            .or_insert_with(|| BusSession {
                next_id: 1,
                history: VecDeque::new(),
                sender: broadcast::channel(256).0,
            });
        let replay = match last_event_id {
            Some(last) => entry
                .history
                .iter()
                .filter(|(id, _)| *id > last)
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        (replay, entry.sender.subscribe())
    }

    fn publish(&self, session: &str, event: SseEvent) -> u64 {
        let mut sessions = self.sessions.lock().expect("event bus mutex poisoned");
        let entry = sessions
            .entry(session.to_owned())
            .or_insert_with(|| BusSession {
                next_id: 1,
                history: VecDeque::new(),
                sender: broadcast::channel(256).0,
            });
        let id = entry.next_id;
        entry.next_id = entry.next_id.saturating_add(1);
        let event = Arc::new(event);
        entry.history.push_back((id, Arc::clone(&event)));
        while entry.history.len() > MAX_SSE_HISTORY {
            entry.history.pop_front();
        }
        let _ = entry.sender.send((id, event));
        id
    }
}

fn sse_response_headers() -> Response {
    let mut response = Response::new(200);
    response.headers.push((
        "content-type".to_owned(),
        "text/event-stream; charset=utf-8".to_owned(),
    ));
    response
        .headers
        .push(("cache-control".to_owned(), "no-cache".to_owned()));
    response
        .headers
        .push(("x-accel-buffering".to_owned(), "no".to_owned()));
    response
}

async fn write_sse_head(
    writer: &mut OwnedWriteHalf,
    state: &ServerState,
    auth: AuthKind,
    close: bool,
    request: &Request,
) -> io::Result<()> {
    let mut response = sse_response_headers();
    if close {
        response.header_mut("connection", "close");
    }
    if auth != AuthKind::Cookie
        && !cookie_value(&request.headers, WEB_SESSION_COOKIE)
            .is_some_and(|value| value == state.cookie.as_str())
    {
        response.header_mut(
            "set-cookie",
            &format!(
                "{WEB_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Strict",
                state.cookie
            ),
        );
    }
    let mut head = String::from("HTTP/1.1 200 OK\r\n");
    for (name, value) in &response.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("x-content-type-options: nosniff\r\n\r\n");
    write_socket(writer, head.as_bytes(), state.config.read_timeout).await
}

async fn write_socket(
    writer: &mut OwnedWriteHalf,
    bytes: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    let deadline = TokioInstant::now() + timeout;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match tokio::time::timeout_at(deadline, writer.writable()).await {
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "sse write timed out",
                ))
            }
            Ok(Err(error)) => return Err(error),
            Ok(Ok(())) => {}
        }
        match writer.try_write(remaining) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "peer closed while writing",
                ))
            }
            Ok(written) => remaining = &remaining[written..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Resolve once the peer closes the connection (or sends unexpected pipelined bytes that are
/// then followed by a close). Cancellation-safe: dropping it leaves the socket readable.
async fn client_gone(reader: &mut OwnedReadHalf) -> bool {
    let mut byte = [0_u8; 1];
    loop {
        match reader.readable().await {
            Ok(()) => match reader.try_read(&mut byte) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return true,
            },
            Err(_) => return true,
        }
    }
}

fn turn_event_to_sse(event: TurnEvent) -> SseEvent {
    match event {
        TurnEvent::TextDelta { text } => SseEvent::new("delta", json!({ "text": text })),
        TurnEvent::ReasoningDelta { text } => SseEvent::new("reasoning", json!({ "text": text })),
        TurnEvent::ToolStart {
            call_id,
            name,
            arguments,
        } => SseEvent::new(
            "tool_start",
            json!({ "call_id": call_id, "name": name, "arguments": arguments }),
        ),
        TurnEvent::ToolResult {
            call_id,
            name,
            content,
            is_error,
        } => SseEvent::new(
            "tool_result",
            json!({
                "call_id": call_id,
                "name": name,
                "content": content,
                "is_error": is_error,
            }),
        ),
        TurnEvent::TurnDone {
            session_id,
            content,
            usage,
        } => SseEvent::new(
            "done",
            json!({
                "session_id": session_id,
                "content": content,
                "usage": {
                    "prompt_tokens": usage.prompt_tokens,
                    "completion_tokens": usage.completion_tokens,
                    "cached_tokens": usage.cached_tokens,
                    "cache_creation_tokens": usage.cache_creation_tokens,
                    "reasoning_tokens": usage.reasoning_tokens,
                    "cost_usd": usage.cost_usd,
                },
            }),
        ),
        TurnEvent::Error { message } => SseEvent::new("error", json!({ "message": message })),
    }
}

fn is_terminal(event: &SseEvent) -> bool {
    event.name == "done" || event.name == "error"
}

async fn finish_json(conn: Conn, state: &ServerState, response: Response) {
    let mut conn = conn;
    let _ = write_response(
        &mut conn,
        &response,
        false,
        false,
        state.config.read_timeout,
    )
    .await;
}

async fn serve_chat(state: Arc<ServerState>, conn: Conn, request: Request, auth: AuthKind) {
    let Some(route) = state.config.provider.clone() else {
        finish_json(
            conn,
            &state,
            Response::error(503, "chat provider is not configured"),
        )
        .await;
        return;
    };
    let payload: ChatRequest = match serde_json::from_slice(&request.body) {
        Ok(payload) => payload,
        Err(_) => {
            finish_json(conn, &state, Response::error(400, "invalid chat request")).await;
            return;
        }
    };
    if payload.message.trim().is_empty() {
        finish_json(
            conn,
            &state,
            Response::error(400, "message must not be empty"),
        )
        .await;
        return;
    }
    if payload.message.len() > MAX_MESSAGE_BYTES {
        finish_json(conn, &state, Response::error(413, "message too large")).await;
        return;
    }
    let requested_session = match payload.session_id {
        Some(session) if !safe_session_id(&session) => {
            finish_json(conn, &state, Response::error(400, "invalid session_id")).await;
            return;
        }
        value => value,
    };
    let message = payload.message;
    let session =
        match resolve_chat_session(&state, requested_session, &message, &route.model).await {
            Ok(session) => session,
            Err(response) => {
                finish_json(conn, &state, response).await;
                return;
            }
        };
    let stream = conn.into_stream();
    let (mut reader, mut writer) = stream.into_split();
    if write_sse_head(&mut writer, &state, auth, true, &request)
        .await
        .is_err()
    {
        return;
    }
    let (sender, mut receiver) = mpsc::unbounded_channel::<SseEvent>();
    let cancel = CancelToken::new();
    let task = tokio::task::spawn_blocking({
        let state = Arc::clone(&state);
        let session = session.clone();
        let message = message.clone();
        let cancel = cancel.clone();
        move || run_chat_turn(state, route, session, message, cancel, sender)
    });
    while let Some(event) = tokio::select! {
        next = receiver.recv() => next,
        _gone = client_gone(&mut reader) => None,
    } {
        let id = state.bus.publish(&session, event.clone());
        if write_socket(
            &mut writer,
            event.frame(Some(id)).as_bytes(),
            state.config.read_timeout,
        )
        .await
        .is_err()
        {
            cancel.cancel();
            break;
        }
        if is_terminal(&event) {
            break;
        }
    }
    drop(receiver);
    cancel.cancel();
    let _ = task.await;
}

fn run_chat_turn(
    state: Arc<ServerState>,
    route: ProviderRoute,
    session: String,
    message: String,
    cancel: CancelToken,
    sender: mpsc::UnboundedSender<SseEvent>,
) {
    let emit_cancel = cancel.clone();
    let mut emit = |event: TurnEvent| -> Result<(), AppError> {
        if sender.send(turn_event_to_sse(event)).is_err() {
            emit_cancel.cancel();
            return Err(AppError::Gateway("sse client disconnected".to_owned()));
        }
        Ok(())
    };
    let provider = match (state.factory)(&route) {
        Ok(provider) => provider,
        Err(error) => {
            let _ = sender.send(SseEvent::new(
                "error",
                json!({ "message": error.to_string() }),
            ));
            return;
        }
    };
    let agent = match Agent::open(state.config.profile.clone(), route) {
        Ok(agent) => agent,
        Err(error) => {
            let _ = sender.send(SseEvent::new(
                "error",
                json!({ "message": error.to_string() }),
            ));
            return;
        }
    };
    let options = AgentToolOptions {
        cancel: Some(cancel),
        timeout: Some(state.config.turn_timeout),
        deadline: Some(Instant::now() + state.config.turn_timeout),
        ..AgentToolOptions::default()
    };
    // The agent wrapper emits `error` for every failure path after this point.
    let _ = agent.chat_existing_with_tools_options_and_provider_streaming(
        &session, &message, &*provider, &options, &mut emit,
    );
}

async fn resolve_chat_session(
    state: &Arc<ServerState>,
    requested: Option<String>,
    message: &str,
    model: &str,
) -> Result<String, Response> {
    let home = state.config.profile.clone();
    let profile = state.config.profile.name.clone();
    let model = model.to_owned();
    let title = message
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect::<String>();
    let result = run_blocking(move || {
        let store = SessionStore::open(&home)?;
        match requested {
            Some(session) => {
                if store.get(&session)?.is_none() {
                    return Ok(None);
                }
                Ok(Some(session))
            }
            None => {
                let title = title.trim();
                let title = (!title.is_empty()).then_some(title);
                store.create_session(&profile, &model, title).map(Some)
            }
        }
    })
    .await;
    match result {
        Ok(Some(session)) => Ok(session),
        Ok(None) => Err(Response::error(404, "session not found")),
        Err(_) => Err(Response::error(500, "internal server error")),
    }
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default)]
    session_id: Option<String>,
    message: String,
}

async fn serve_events(state: Arc<ServerState>, conn: Conn, request: Request, auth: AuthKind) {
    let Some(session) = request.query_param("session").map(str::to_owned) else {
        finish_json(conn, &state, Response::error(400, "missing session")).await;
        return;
    };
    if !safe_session_id(&session) {
        finish_json(conn, &state, Response::error(400, "invalid session")).await;
        return;
    }
    let home = state.config.profile.clone();
    let wanted = session.clone();
    let exists = run_blocking(move || {
        let store = SessionStore::open(&home)?;
        Ok(store.get(&wanted)?.is_some())
    })
    .await;
    match exists {
        Ok(true) => {}
        Ok(false) => {
            finish_json(conn, &state, Response::error(404, "session not found")).await;
            return;
        }
        Err(_) => {
            finish_json(conn, &state, Response::error(500, "internal server error")).await;
            return;
        }
    }
    let last_event_id = request
        .header("last-event-id")
        .and_then(|value| value.trim().parse::<u64>().ok());
    let stream = conn.into_stream();
    let (mut reader, mut writer) = stream.into_split();
    if write_sse_head(&mut writer, &state, auth, false, &request)
        .await
        .is_err()
    {
        return;
    }
    let (replay, mut receiver) = state.bus.subscribe(&session, last_event_id);
    let ready = SseEvent::new("ready", json!({ "session_id": session }));
    if write_socket(
        &mut writer,
        ready.frame(None).as_bytes(),
        state.config.read_timeout,
    )
    .await
    .is_err()
    {
        return;
    }
    for (id, event) in replay {
        if write_socket(
            &mut writer,
            event.frame(Some(id)).as_bytes(),
            state.config.read_timeout,
        )
        .await
        .is_err()
        {
            return;
        }
    }
    let mut keepalive = tokio::time::interval(SSE_KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            received = receiver.recv() => {
                match received {
                    Ok((id, event)) => {
                        if write_socket(&mut writer, event.frame(Some(id)).as_bytes(), state.config.read_timeout).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if write_socket(&mut writer, b": lagged\n\n", state.config.read_timeout).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = keepalive.tick() => {
                if write_socket(&mut writer, b": keepalive\n\n", state.config.read_timeout).await.is_err() {
                    return;
                }
            }
            _gone = client_gone(&mut reader) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding_rejects_truncated_escapes() {
        assert_eq!(percent_decode("/a%20b", false).as_deref(), Some("/a b"));
        assert_eq!(percent_decode("q=a+b", true).as_deref(), Some("q=a b"));
        assert!(percent_decode("%2", false).is_none());
        assert!(percent_decode("%zz", false).is_none());
        assert!(percent_decode("%ff", false).is_none());
    }

    #[test]
    fn content_types_cover_the_dashboard_bundle() {
        assert_eq!(
            content_type_for(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_for(Path::new("app.js")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for(Path::new("style.css")),
            "text/css; charset=utf-8"
        );
        assert_eq!(content_type_for(Path::new("logo.svg")), "image/svg+xml");
        assert_eq!(content_type_for(Path::new("font.woff2")), "font/woff2");
        assert_eq!(
            content_type_for(Path::new("blob")),
            "application/octet-stream"
        );
    }

    #[test]
    fn upload_extensions_are_lowercase_and_denied_case_insensitively() {
        assert_eq!(upload_extension("notes.TXT").as_deref(), Some("txt"));
        assert_eq!(
            upload_extension(r"C:\tmp\report.pdf").as_deref(),
            Some("pdf")
        );
        assert_eq!(upload_extension("archive.tar.gz").as_deref(), Some("gz"));
        assert!(upload_extension("no-extension").is_none());
        assert!(EXECUTABLE_EXTENSIONS
            .iter()
            .any(|denied| denied.eq_ignore_ascii_case(&upload_extension("evil.EXE").unwrap())));
    }

    #[test]
    fn multipart_parser_extracts_the_first_file_part() {
        let body = b"--X\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--X--\r\n";
        let fields = parse_multipart(body, "X").expect("multipart parses");
        assert_eq!(fields.filename.as_deref(), Some("a.txt"));
        assert_eq!(fields.content_type.as_deref(), Some("text/plain"));
        assert_eq!(fields.data, b"hello");
    }

    #[test]
    fn constant_time_equality_matches_only_equal_input() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[test]
    fn header_parser_rejects_conflicting_lengths() {
        let head = b"POST /api/chat HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n";
        assert!(parse_head(head).is_err());
    }
}
