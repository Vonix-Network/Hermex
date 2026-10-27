//! HTTP service and the one-shot chat path.
//!
//! `/health` is liveness only. `/status` reports configuration that is already
//! loaded: the provider route name, the registered tool count, and the model.
//! It does not call the provider, and it does not claim the provider is healthy.
//!
//! The console API lives in [`crate::console`]; this module owns the transport:
//! routing, body limits, guards, and the turn lifecycle that produces the
//! telemetry the console reads.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{header::CONTENT_TYPE, http::StatusCode, Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::TcpListener;
use zion_agent::{AgentConfig, AgentError, ApiMode, TurnRunner, TurnStopReason};
use zion_config::ZionConfig;
use zion_provider::{ChatProvider, OpenAiCompatProvider, ProviderConfig};
use zion_tools::workspace;
use zion_tools::{standard_registry, ExecShell, ToolContext, ToolRegistry};
use zion_transport::{HealthResponse, StatusResponse};

use crate::approvals::{Approvals, Resolution};
use crate::config::ServerRuntimeConfig;
use crate::console::{self, ErrorBody};
use crate::diagnostics::{Counters, EventLog};
use crate::guards::{AuthMode, CorsPolicy, GuardError, RateLimiter};
use crate::sessions::{bound_transcript, SessionSlot, Sessions, TurnTelemetry};
use crate::ChatFailure;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SYSTEM_PROMPT: &str = "You are Zion, a local assistant.";
pub(crate) const MAX_ITERATIONS: usize = 8;
pub(crate) const MAX_TOOL_CALLS: usize = 8;
pub(crate) const MAX_TURN_DURATION_S: u64 = 180;
const MAX_TURN_DURATION: Duration = Duration::from_secs(MAX_TURN_DURATION_S);
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_TIMEOUT_S: u64 = 30;
const TOOL_TIMEOUT: Duration = Duration::from_secs(TOOL_TIMEOUT_S);
pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_SESSION_ID_CHARS: usize = 128;
const MAX_ERROR_CHARS: usize = 2_000;
/// Cap on one workspace read from the console.
const MAX_READ_BYTES: usize = 512 * 1024;
/// Cap on one workspace listing from the console.
const MAX_TREE_ENTRIES: usize = 500;
/// Cap on one workspace search from the console.
const MAX_SEARCH_HITS: usize = 200;
/// Cap on the search walk.
const MAX_SEARCH_FILES: usize = 2_000;
const MAX_SEARCH_DEPTH: usize = 8;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
/// Cap on one audit page.
const MAX_AUDIT_PAGE: usize = 500;

type HttpBody = Full<Bytes>;

/// The legacy single-field error envelope used by the pre-existing routes.
///
/// The console routes use [`crate::console::ErrorBody`], which also carries a
/// machine `code`. Both are kept because `/v1/chat` clients already parse
/// `{"error": "..."}` and a shape change there would break them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LegacyErrorBody<'a> {
    error: &'a str,
}

#[derive(Debug, Clone, Serialize)]
struct StatusBody {
    #[serde(flatten)]
    base: StatusResponse,
    provider_route: String,
    tools: usize,
    model: String,
}

#[derive(Clone)]
pub struct App {
    inner: Arc<AppInner>,
}

struct AppInner {
    config: ZionConfig,
    runtime: ServerRuntimeConfig,
    provider: Arc<dyn ChatProvider>,
    /// The provider's route identity, read once at startup.
    provider_route: String,
    tools: Arc<ToolRegistry>,
    sessions: Mutex<Sessions>,
    auth: AuthMode,
    limiter: RateLimiter,
    cors: CorsPolicy,
    /// Resolved once at startup. `None` disables the graph endpoint entirely,
    /// which is the safe default: an unconfigured index must not silently point
    /// at whatever directory the process happens to start in.
    graph_root: Option<std::path::PathBuf>,
    /// Same contract as `graph_root`, for the Harness² improvement library.
    harness_root: Option<std::path::PathBuf>,
    approvals: Approvals,
    /// Owner account and browser sessions. `None` path means in-memory only.
    accounts: crate::auth::AuthStore,
    counters: Counters,
    events: EventLog,
    /// Whether the loop's tool context allows mutating tools. Reported, never
    /// inferred by a panel.
    write_allowed: bool,
    /// Rate limiter settings, for the diagnostics pane.
    rate: (usize, u64),
    /// The configuration error list, captured once at startup.
    config_errors: Vec<String>,
}

impl App {
    pub fn new(
        config: ZionConfig,
        runtime: ServerRuntimeConfig,
        provider: Arc<dyn ChatProvider>,
    ) -> Result<Self, crate::ServerError> {
        Self::with_guards(
            config,
            runtime,
            provider,
            AuthMode::Loopback,
            RateLimiter::default_limits(),
            CorsPolicy::default(),
        )
    }

    /// Build an app with explicit production guards.
    ///
    /// [`Self::new`] uses the loopback-only default; a deployment reachable from
    /// another host must call this with [`AuthMode::Required`].
    pub fn with_guards(
        config: ZionConfig,
        runtime: ServerRuntimeConfig,
        provider: Arc<dyn ChatProvider>,
        auth: AuthMode,
        limiter: RateLimiter,
        cors: CorsPolicy,
    ) -> Result<Self, crate::ServerError> {
        if runtime.model.trim().is_empty() {
            return Err(crate::ServerError::Startup(
                "model must not be empty".into(),
            ));
        }
        if runtime.api_key_env.trim().is_empty() {
            return Err(crate::ServerError::Startup(
                "api_key_env must not be empty".into(),
            ));
        }
        if let AuthMode::Required { ref token_env } = auth {
            if token_env.trim().is_empty() {
                return Err(crate::ServerError::Startup(
                    "auth token env var must not be empty".into(),
                ));
            }
        }
        Ok(Self {
            inner: Arc::new(AppInner {
                provider_route: provider.route_name(),
                config,
                runtime,
                provider,
                tools: Arc::new(tool_registry()),
                sessions: Mutex::new(Sessions::production()),
                auth,
                limiter,
                cors,
                graph_root: crate::graph::resolve_root(
                    std::env::var("ZION_GRAPH_ROOT").ok().as_deref(),
                ),
                harness_root: crate::harness_state::resolve_root(
                    std::env::var("ZION_HARNESS_ROOT").ok().as_deref(),
                ),
                approvals: Approvals::new(deny_patterns_from_env()),
                accounts: crate::auth::AuthStore::open(account_path_from_env()),
                counters: Counters::new(),
                events: EventLog::new(),
                // Fixed for the process. Turning writes on is a deliberate build
                // decision, not a runtime toggle: a console that could flip its own
                // write permission would defeat the approval lane.
                write_allowed: false,
                rate: rate_from_env(),
                config_errors: Vec::new(),
            }),
        })
    }

    /// Serve until `shutdown` resolves.
    ///
    /// In-flight connections are allowed to finish; the listener stops accepting
    /// immediately. Without this a deploy leaves sockets half-open and the process
    /// cannot be stopped cleanly.
    pub async fn serve_until(
        self,
        listener: TcpListener,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), crate::ServerError> {
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    // A closed sender means the supervisor is gone; stop.
                    let _ = changed;
                    if *shutdown.borrow() {
                        tracing::info!("shutdown signal received; draining");
                        return Ok(());
                    }
                }
                accepted = listener.accept() => {
                    let (stream, peer) = accepted?;
                    let io = TokioIo::new(stream);
                    let app = self.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |request| {
                            handle(request, app.clone(), Some(peer))
                        });
                        if let Err(error) = http1::Builder::new()
                            .serve_connection(io, service)
                            .await
                        {
                            tracing::warn!(%error, "connection error");
                        }
                    });
                }
            }
        }
    }

    pub async fn serve(self, listener: TcpListener) -> Result<(), crate::ServerError> {
        loop {
            let (stream, peer) = listener.accept().await?;
            let io = TokioIo::new(stream);
            let app = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| handle(request, app.clone(), Some(peer)));
                if let Err(error) = http1::Builder::new().serve_connection(io, service).await {
                    tracing::warn!(%error, "connection error");
                }
            });
        }
    }

    fn status_body(&self) -> StatusBody {
        StatusBody {
            base: StatusResponse {
                service: "zion-server".into(),
                version: VERSION.into(),
                gateway_enabled: self.inner.config.gateway_enabled,
                cron_enabled: self.inner.config.cron_enabled,
            },
            provider_route: self.inner.provider_route.clone(),
            tools: self.inner.tools.len(),
            model: self.inner.runtime.model.clone(),
        }
    }

    async fn respond(
        &self,
        request: Request<Incoming>,
        peer_addr: Option<SocketAddr>,
    ) -> Response<HttpBody> {
        let peer_is_loopback = peer_addr
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false);
        let method = request.method().clone();
        let path = request.uri().path().to_string();

        // CORS preflight is answered before auth: a browser cannot send
        // Authorization on a preflight, so requiring auth there breaks every
        // legitimate cross-origin client.
        if method == Method::OPTIONS {
            return self.preflight(
                request
                    .headers()
                    .get("origin")
                    .and_then(|v| v.to_str().ok()),
            );
        }

        // Health is unauthenticated by design: a supervisor must be able to probe
        // liveness without holding the API token. It exposes no configuration.
        if matches!((&method, path.as_str()), (&Method::GET, "/health")) {
            return self.with_cors(
                encode(StatusCode::OK, &health_response()),
                request
                    .headers()
                    .get("origin")
                    .and_then(|v| v.to_str().ok()),
            );
        }

        // The console page itself is served before auth: a browser navigating to
        // `/` cannot attach an Authorization header, so requiring one here would
        // make the UI unreachable. The page holds no data — every value it shows
        // comes from an API call below, which IS authenticated. Nothing secret is
        // in the HTML/JS/CSS, so serving them is equivalent to serving a login form.
        if method == Method::GET {
            if let Some(asset) = ui_asset(path.as_str()) {
                return self.with_cors(
                    asset_response(asset),
                    request
                        .headers()
                        .get("origin")
                        .and_then(|v| v.to_str().ok()),
                );
            }
        }

        let origin = request
            .headers()
            .get("origin")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        self.inner.counters.request();

        let presented = request
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        // Two ways in: a browser session cookie, or the bot bearer token. The
        // cookie is checked first so a signed-in browser never needs the token,
        // and the token still works for automation.
        //
        // The sign-in routes are exempt: gating them behind auth is circular —
        // a browser with no session would get 401 from the endpoints that exist
        // to give it one, and the deployment could never be claimed. The
        // exemption is these four paths only; everything else still needs a
        // session or the token.
        let is_auth_route = matches!(
            (method.as_str(), path.as_str()),
            ("GET", "/api/auth/status")
                | ("POST", "/api/auth/setup")
                | ("POST", "/api/auth/login")
                | ("POST", "/api/auth/logout")
        );
        let session_user = Self::session_cookie(&request)
            .and_then(|token| self.inner.accounts.verify_session(&token).ok());
        if session_user.is_none() && !is_auth_route {
            if let Err(error) = self
                .inner
                .auth
                .authorize(presented.as_deref(), peer_is_loopback)
            {
                tracing::warn!(mode = self.inner.auth.name(), "request refused by auth");
                return self.with_cors(auth_failure(&error), origin.as_deref());
            }
        }

        // Key on the actual peer. The previous form mapped every
        // non-loopback caller to the literal "unknown", so a LAN browser
        // shared one bucket with every other client and tripped the limit
        // on a normal page load.
        let client_key = origin.clone().unwrap_or_else(|| {
            if peer_is_loopback {
                "loopback".to_string()
            } else {
                peer_addr
                    .map(|addr| addr.ip().to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            }
        });
        if let Err(error) = self.inner.limiter.check(&client_key) {
            tracing::warn!(%client_key, "request refused by rate limit");
            return self.with_cors(rate_limited(&error), origin.as_deref());
        }

        let response = match (method.as_str(), path.as_str()) {
            ("GET", "/status") => encode(StatusCode::OK, &self.status_body()),
            ("GET", "/api/auth/status") => {
                let signed_in = Self::session_cookie(&request)
                    .and_then(|token| self.inner.accounts.verify_session(&token).ok());
                encode(
                    StatusCode::OK,
                    &serde_json::json!({
                        "claimed": self.inner.accounts.is_claimed(),
                        "username": self.inner.accounts.username(),
                        "signed_in": signed_in.is_some(),
                        "signed_in_as": signed_in,
                        "sessions": self.inner.accounts.session_count(),
                        "setup_required": !self.inner.accounts.is_claimed(),
                    }),
                )
            }
            ("POST", "/api/auth/setup") => match read_json::<AuthCredentials>(request).await {
                Ok(body) => match self.inner.accounts.setup(&body.username, &body.password) {
                    Ok(()) => match self.inner.accounts.login(&body.username, &body.password) {
                        Ok(token) => auth_success(token, &body.username),
                        Err(error) => auth_error(&error),
                    },
                    Err(error) => auth_error(&error),
                },
                Err(error) => error.response(),
            },
            ("POST", "/api/auth/login") => match read_json::<AuthCredentials>(request).await {
                Ok(body) => match self.inner.accounts.login(&body.username, &body.password) {
                    Ok(token) => auth_success(token, &body.username),
                    Err(error) => auth_error(&error),
                },
                Err(error) => error.response(),
            },
            ("POST", "/api/auth/logout") => {
                if let Some(token) = Self::session_cookie(&request) {
                    self.inner.accounts.logout(&token);
                }
                let mut response = json_bytes(StatusCode::OK, br#"{"signed_out":true}"#.to_vec());
                response.headers_mut().insert(
                    hyper::header::SET_COOKIE,
                    hyper::header::HeaderValue::from_static(
                        "venix_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
                    ),
                );
                response
            }
            ("GET", "/api/config") => encode(StatusCode::OK, &self.config_body()),
            ("GET", "/api/tools") => encode(StatusCode::OK, &self.tools_body()),
            ("GET", "/api/sessions") => encode(StatusCode::OK, &self.sessions_body()),
            ("GET", "/api/models") => encode(
                StatusCode::OK,
                &console::models_body(&self.inner.runtime, &self.inner.provider_route),
            ),
            ("POST", "/api/session/new") => {
                // Open a real slot so the id this returns is one the console can
                // then rename, pin, tag, or chat in. Minting an id without
                // registering it produced sessions that existed only in the
                // response body.
                let (id, _slot) = self.sessions().open(None);
                encode(StatusCode::OK, &console::NewSessionBody { session_id: id })
            }
            ("POST", "/api/session/clear") => {
                match read_json::<console::ClearRequest>(request).await {
                    Ok(body) => encode(StatusCode::OK, &self.clear_session(&body.session_id)),
                    Err(error) => error.response(),
                }
            }
            ("GET", "/api/graph") => {
                // The root is resolved once at startup from ZION_GRAPH_ROOT and
                // canonicalised. No request input reaches it, so there is no path
                // to traverse: the endpoint cannot be pointed at another
                // directory. Unset means the feature is off, and it says so.
                match self.inner.graph_root.as_ref() {
                    Some(root) => match crate::graph::index(root) {
                        // `encode` runs serde over its argument, which would turn
                        // this already-serialised document into a JSON *string*.
                        // json_bytes writes the bytes as-is.
                        Some(g) => json_bytes(StatusCode::OK, g.to_json().into_bytes()),
                        None => error_response(
                            StatusCode::NOT_FOUND,
                            "graph root became unreadable",
                        ),
                    },
                    None => error_response(
                        StatusCode::NOT_FOUND,
                        "graph indexing is disabled: set ZION_GRAPH_ROOT to a directory to enable it",
                    ),
                }
            }
            ("POST", "/v1/chat") => self.chat_http(request).await,
            _ => match self.console_route(&method, &path, request).await {
                Some(response) => response,
                None => error_response(StatusCode::NOT_FOUND, "not found"),
            },
        };
        self.with_cors(response, origin.as_deref())
    }

    fn preflight(&self, origin: Option<&str>) -> Response<HttpBody> {
        let mut response = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(
                hyper::header::ACCESS_CONTROL_ALLOW_METHODS,
                "GET, POST, OPTIONS",
            )
            .header(
                hyper::header::ACCESS_CONTROL_ALLOW_HEADERS,
                "authorization, content-type",
            )
            .header(hyper::header::ACCESS_CONTROL_MAX_AGE, "600");
        if let Some(allowed) = self.inner.cors.allow_origin(origin) {
            response = response.header(hyper::header::ACCESS_CONTROL_ALLOW_ORIGIN, allowed);
        }
        response
            .body(Full::new(Bytes::new()))
            .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "cors"))
    }

    fn with_cors(
        &self,
        mut response: Response<HttpBody>,
        origin: Option<&str>,
    ) -> Response<HttpBody> {
        if let Some(allowed) = self.inner.cors.allow_origin(origin) {
            if let Ok(value) = hyper::header::HeaderValue::from_str(&allowed) {
                response
                    .headers_mut()
                    .insert(hyper::header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
            }
        }
        response
    }

    async fn chat_http(&self, request: Request<Incoming>) -> Response<HttpBody> {
        if content_length_exceeds(&request, MAX_BODY_BYTES) {
            return error_response(StatusCode::BAD_REQUEST, "request body is too large");
        }
        // `Content-Length` is a claim. Read with a hard cap so a chunked or lying
        // client cannot stream unbounded bytes into memory.
        let bytes = match read_capped_body(request.into_body(), MAX_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(BodyError::TooLarge) => {
                return error_response(StatusCode::BAD_REQUEST, "request body is too large")
            }
            Err(BodyError::Malformed) => {
                return error_response(StatusCode::BAD_REQUEST, "malformed body")
            }
        };
        let parsed: ChatRequestBody = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return error_response(StatusCode::BAD_REQUEST, "malformed chat request"),
        };
        if parsed.message.trim().is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "message must not be empty");
        }
        if parsed
            .session_id
            .as_deref()
            .is_some_and(|id| id.chars().count() > MAX_SESSION_ID_CHARS)
        {
            return error_response(StatusCode::BAD_REQUEST, "session_id is too long");
        }
        match self
            .chat_turn(&parsed.message, parsed.session_id.as_deref())
            .await
        {
            Ok(chat) => encode(StatusCode::OK, &chat),
            Err(error) => {
                let message = bounded_text(&error.to_string());
                error_response(agent_status(&error), &message)
            }
        }
    }

    pub(crate) async fn chat_turn(
        &self,
        message: &str,
        session_id: Option<&str>,
    ) -> Result<crate::ChatRun, AgentError> {
        let (session_id, slot) = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sessions.open(session_id)
        };
        let outcome = run_on_slot(&slot, &self.runner(), message).await;
        let at_s = crate::sessions::now_s();
        match outcome {
            Ok(outcome) => {
                // Tool events come from the turn's own messages: the only record of
                // what the loop actually dispatched.
                let events = crate::sessions::tool_events_from(&outcome.messages, at_s);
                slot.record_turn(
                    TurnTelemetry {
                        at_s,
                        session_id: session_id.clone(),
                        iterations: outcome.iterations,
                        tool_calls: outcome.tool_calls,
                        input_tokens: outcome.input_tokens,
                        output_tokens: outcome.output_tokens,
                        duration_ms: u64::try_from(outcome.duration.as_millis())
                            .unwrap_or(u64::MAX),
                        stop_reason: stop_reason_name(outcome.stop_reason).to_string(),
                        error: None,
                    },
                    events,
                );
                self.inner.counters.turn(true);
                Ok(crate::ChatRun {
                    reply: outcome.final_text,
                    session_id,
                    iterations: outcome.iterations,
                    tool_calls: outcome.tool_calls,
                    stop_reason: stop_reason_name(outcome.stop_reason).to_string(),
                    input_tokens: outcome.input_tokens,
                    output_tokens: outcome.output_tokens,
                })
            }
            Err(error) => {
                // A failed turn is still a turn. It is recorded so the console can
                // show the failure instead of a session that looks untouched.
                let message = error.to_string();
                slot.record_turn(
                    TurnTelemetry {
                        at_s,
                        session_id: session_id.clone(),
                        iterations: 0,
                        tool_calls: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        duration_ms: 0,
                        stop_reason: "error".to_string(),
                        error: Some(message.clone()),
                    },
                    Vec::new(),
                );
                self.inner.counters.turn(false);
                self.inner
                    .events
                    .push("turn_failed", format!("session {session_id}: {message}"));
                Err(error)
            }
        }
    }

    fn runner(&self) -> TurnRunner {
        TurnRunner::new(
            Arc::clone(&self.inner.provider),
            Arc::clone(&self.inner.tools),
            tool_context(&self.inner.runtime),
            agent_config(&self.inner.runtime.model),
        )
    }
}

async fn run_on_slot(
    slot: &SessionSlot,
    runner: &TurnRunner,
    message: &str,
) -> Result<zion_agent::TurnOutcome, AgentError> {
    let mut transcript = slot.messages.lock().await;
    bound_transcript(&mut transcript);
    let outcome = runner.run_turn(&mut transcript, message).await;
    bound_transcript(&mut transcript);
    outcome
}

async fn handle(
    request: Request<Incoming>,
    app: App,
    peer_addr: Option<SocketAddr>,
) -> Result<Response<HttpBody>, Infallible> {
    Ok(app.respond(request, peer_addr).await)
}

/// Why reading a body failed.
#[derive(Debug, PartialEq, Eq)]
enum BodyError {
    TooLarge,
    Malformed,
}

/// Read a body with a hard byte cap, independent of `Content-Length`.
async fn read_capped_body(body: Incoming, max_bytes: usize) -> Result<Bytes, BodyError> {
    use http_body_util::BodyExt;
    let mut body = body;
    let mut collected = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| BodyError::Malformed)?;
        if let Some(data) = frame.data_ref() {
            if collected.len() + data.len() > max_bytes {
                return Err(BodyError::TooLarge);
            }
            collected.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(collected))
}

fn auth_failure(error: &GuardError) -> Response<HttpBody> {
    match error {
        GuardError::MissingToken { .. } => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authentication is required but no server token is configured",
        ),
        _ => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
    }
}

/// Credentials for setup and login. Never logged, never echoed back.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthCredentials {
    username: String,
    password: String,
}

/// Mint the session cookie and report the signed-in user.
fn auth_success(token: String, username: &str) -> Response<HttpBody> {
    let body = serde_json::json!({
        "signed_in": true,
        "username": username,
    });
    let mut response = encode(StatusCode::OK, &body);
    let cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        crate::auth::SESSION_COOKIE,
        token,
        crate::auth::session_ttl().as_secs()
    );
    if let Ok(value) = hyper::header::HeaderValue::from_str(&cookie) {
        response
            .headers_mut()
            .insert(hyper::header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Report an auth failure with its stable code and a safe message.
fn auth_error(error: &crate::auth::AuthError) -> Response<HttpBody> {
    let status = match error {
        crate::auth::AuthError::AlreadyClaimed => StatusCode::CONFLICT,
        crate::auth::AuthError::Rejected | crate::auth::AuthError::NoSession => {
            StatusCode::UNAUTHORIZED
        }
        crate::auth::AuthError::WeakPassword { .. } | crate::auth::AuthError::InvalidUsername => {
            StatusCode::BAD_REQUEST
        }
        crate::auth::AuthError::SetupRequired => StatusCode::CONFLICT,
        crate::auth::AuthError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = serde_json::json!({
        "error": error.message(),
        "code": error.code(),
    });
    encode(status, &body)
}

fn rate_limited(error: &GuardError) -> Response<HttpBody> {
    let retry_after = match error {
        GuardError::RateLimited { retry_after_ms } => *retry_after_ms,
        _ => 1000,
    };
    let mut response = error_response(StatusCode::TOO_MANY_REQUESTS, "rate limited");
    if let Ok(value) =
        hyper::header::HeaderValue::from_str(&(retry_after / 1000).max(1).to_string())
    {
        response
            .headers_mut()
            .insert(hyper::header::RETRY_AFTER, value);
    }
    response
}

pub fn health_response() -> HealthResponse {
    HealthResponse {
        status: "ok".into(),
    }
}

pub fn tool_registry() -> ToolRegistry {
    // `cmd()` does not spawn a process and does not open a socket. `detect()`
    // probes a shell, which doctor must not do.
    standard_registry(ExecShell::cmd())
}

pub fn build_provider(
    runtime: &ServerRuntimeConfig,
) -> Result<Arc<dyn ChatProvider>, crate::ServerError> {
    let provider = OpenAiCompatProvider::new(ProviderConfig {
        base_url: runtime.base_url.clone(),
        api_key_env: runtime.api_key_env.clone(),
        model: runtime.model.clone(),
        timeout: PROVIDER_TIMEOUT,
    })
    .map_err(|error| crate::ServerError::Startup(error.to_string()))?;
    Ok(Arc::new(provider))
}

pub async fn run(config: ZionConfig) -> Result<(), crate::ServerError> {
    config.validate()?;
    let runtime = ServerRuntimeConfig::from_env();
    let provider = build_provider(&runtime)?;
    let auth =
        AuthMode::from_env().map_err(|error| crate::ServerError::Startup(error.to_string()))?;
    let cors = CorsPolicy::from_env();
    let limiter = rate_limiter_from_env()?;
    let app = App::with_guards(config, runtime, provider, auth.clone(), limiter, cors)?;
    let listener = TcpListener::bind(app.inner.config.bind_addr()?).await?;
    let address = listener.local_addr()?;

    // A deployment that is not loopback-only must not run unauthenticated.
    if !matches!(auth, AuthMode::Required { .. }) && !address.ip().is_loopback() {
        return Err(crate::ServerError::Startup(format!(
            "refusing to bind {address} without authentication; set ZION_AUTH_MODE=required \
             and ZION_AUTH_TOKEN_ENV to the variable holding the token"
        )));
    }
    tracing::info!(%address, auth = auth.name(), "zion server listening");

    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = tx.send(true);
    });
    app.serve_until(listener, rx).await
}

/// Read rate-limit settings from the environment, defaulting to 30 requests/min.
fn rate_limiter_from_env() -> Result<RateLimiter, crate::ServerError> {
    let limit = match std::env::var("ZION_RATE_LIMIT") {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().parse::<usize>().map_err(|_| {
            crate::ServerError::Startup(format!("ZION_RATE_LIMIT '{raw}' is not a number"))
        })?,
        _ => 600,
    };
    let window_secs = match std::env::var("ZION_RATE_WINDOW_SECS") {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().parse::<u64>().map_err(|_| {
            crate::ServerError::Startup(format!("ZION_RATE_WINDOW_SECS '{raw}' is not a number"))
        })?,
        _ => 60,
    };
    Ok(RateLimiter::new(limit, Duration::from_secs(window_secs)))
}

/// Where the owner account lives. Defaults to `<workspace>/.venix/account.json`
/// so a deployment keeps its account beside its workspace; `ZION_ACCOUNT_FILE`
/// overrides it. A path that cannot be created leaves the store in memory only,
/// which still enforces auth for the life of the process.
fn account_path_from_env() -> Option<std::path::PathBuf> {
    if let Ok(raw) = std::env::var("ZION_ACCOUNT_FILE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(std::path::PathBuf::from(trimmed));
        }
    }
    let workspace = std::env::var("ZION_WORKSPACE").ok()?;
    let workspace = workspace.trim();
    if workspace.is_empty() {
        return None;
    }
    Some(
        std::path::PathBuf::from(workspace)
            .join(".venix")
            .join("account.json"),
    )
}

/// Resolve when the process is asked to stop.
///
/// Both Ctrl-C and SIGTERM are handled so a systemd `stop` and an interactive
/// interrupt take the same path.
async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // No console attached; park so the other branch can win.
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// Build a `TurnRunner` from the environment, for a front end other than HTTP
/// (the Discord gateway, a CLI, a test).
///
/// This is deliberately the SAME construction `run_chat` and the HTTP service use:
/// one provider, one tool registry, one agent config. A second wiring path would
/// drift, and a front end that behaves differently from the server is a bug.
pub fn build_runner_from_env() -> Result<zion_agent::TurnRunner, ChatFailure> {
    let runtime = ServerRuntimeConfig::from_env();
    let provider =
        build_provider(&runtime).map_err(|error| ChatFailure::new(&runtime.api_key_env, error))?;
    let app = App::new(ZionConfig::default(), runtime.clone(), provider)
        .map_err(|error| ChatFailure::new(&runtime.api_key_env, error))?;
    Ok(app.runner())
}

/// The runtime config a front end should report against.
pub fn runtime_from_env() -> ServerRuntimeConfig {
    ServerRuntimeConfig::from_env()
}

pub async fn run_chat(query: &str) -> Result<crate::ChatRun, ChatFailure> {
    let runtime = ServerRuntimeConfig::from_env();
    let provider = match build_provider(&runtime) {
        Ok(provider) => provider,
        Err(error) => return Err(ChatFailure::new(&runtime.api_key_env, error)),
    };
    let app = match App::new(ZionConfig::default(), runtime.clone(), provider) {
        Ok(app) => app,
        Err(error) => return Err(ChatFailure::new(&runtime.api_key_env, error)),
    };
    let mut transcript = Vec::new();
    let runner = app.runner();
    match runner.run_turn(&mut transcript, query).await {
        Ok(outcome) => Ok(crate::ChatRun {
            reply: outcome.final_text,
            session_id: String::new(),
            iterations: outcome.iterations,
            tool_calls: outcome.tool_calls,
            stop_reason: stop_reason_name(outcome.stop_reason).to_string(),
            input_tokens: outcome.input_tokens,
            output_tokens: outcome.output_tokens,
        }),
        Err(error) => Err(ChatFailure::new(&runtime.api_key_env, error)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub lines: Vec<String>,
}

impl DoctorReport {
    pub fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    }
}

/// Local checks only. This does not construct an HTTP client and does not
/// read a credential value into the report.
pub fn doctor_report(config: &ZionConfig, runtime: &ServerRuntimeConfig) -> DoctorReport {
    let mut lines = Vec::with_capacity(4);

    match config.validate() {
        Ok(()) => lines.push("pass: config valid".to_string()),
        Err(error) => lines.push(format!("fail: config valid: {error}")),
    }
    match config.bind_addr() {
        Ok(_) => lines.push("pass: bind parseable".to_string()),
        Err(error) => lines.push(format!("fail: bind parseable: {error}")),
    }

    let env_name = runtime.api_key_env.trim();
    if env_name.is_empty() {
        lines.push("fail: credential env var name is empty".to_string());
    } else if credential_is_present(env_name) {
        lines.push(format!("pass: credential env var {env_name} is set"));
    } else {
        lines.push(format!("fail: credential env var {env_name} is absent"));
    }

    let registry = tool_registry();
    if registry_is_complete(&registry) {
        lines.push("pass: tool registry populated with 4 tools".to_string());
    } else {
        lines.push(format!(
            "fail: tool registry populated with {} tools",
            registry.len()
        ));
    }

    let ok = lines.iter().all(|line| line.starts_with("pass:"));
    DoctorReport { ok, lines }
}

fn credential_is_present(name: &str) -> bool {
    let Some(value) = std::env::var_os(name) else {
        return false;
    };
    let text = value.to_string_lossy();
    !text.trim().is_empty()
}

fn registry_is_complete(registry: &ToolRegistry) -> bool {
    if registry.len() != 4 {
        return false;
    }
    let definitions = registry.definitions();
    ["read_file", "write_file", "list_dir", "exec"]
        .into_iter()
        .all(|expected| {
            definitions
                .iter()
                .any(|definition| definition.name == expected)
        })
}

fn agent_config(model: &str) -> AgentConfig {
    AgentConfig {
        system_prompt: SYSTEM_PROMPT.to_string(),
        max_iterations: MAX_ITERATIONS,
        max_tool_calls: MAX_TOOL_CALLS,
        max_turn_duration: MAX_TURN_DURATION,
        model: model.to_string(),
        api_mode: ApiMode::ChatCompletions,
    }
}

fn tool_context(runtime: &ServerRuntimeConfig) -> ToolContext {
    ToolContext {
        workspace: runtime.workspace.clone(),
        timeout: TOOL_TIMEOUT,
        // Mutating tools refuse until a later brief opts in. Reads still run.
        write_allowed: false,
    }
}

fn stop_reason_name(reason: TurnStopReason) -> &'static str {
    match reason {
        TurnStopReason::Completed => "completed",
        TurnStopReason::MaxIterations => "max_iterations",
        TurnStopReason::MaxToolCalls => "max_tool_calls",
        TurnStopReason::Deadline => "deadline",
    }
}

fn agent_status(error: &AgentError) -> StatusCode {
    match error {
        AgentError::Provider(_) | AgentError::ProviderReported(_) => StatusCode::BAD_GATEWAY,
        AgentError::Tool(_)
        | AgentError::BudgetExhausted
        | AgentError::Timeout
        | AgentError::Configuration(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn content_length_exceeds(request: &Request<Incoming>, max_bytes: usize) -> bool {
    request
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > max_bytes)
}

fn error_response(status: StatusCode, message: &str) -> Response<HttpBody> {
    let message = bounded_text(message);
    encode(status, &LegacyErrorBody { error: &message })
}

// ============================================================================
// Console API
//
// The DTOs live in `crate::console`; this block is the transport: it reads the
// request, calls one state function, and maps a refusal onto the error envelope.
// Every handler is synchronous except the ones that must read a body, so a slow
// provider turn cannot delay a panel that only wants a session list.
// ============================================================================

impl App {
    /// Read the session cookie from a request, if present.
    fn session_cookie(request: &Request<Incoming>) -> Option<String> {
        let raw = request
            .headers()
            .get(hyper::header::COOKIE)
            .and_then(|value| value.to_str().ok())?;
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(value) = part.strip_prefix(&format!("{}=", crate::auth::SESSION_COOKIE)) {
                return Some(value.to_string());
            }
        }
        None
    }

    /// Build the `/api/config` body from the live runtime.
    fn config_body(&self) -> console::ConfigBody {
        console::config_body(
            &self.inner.runtime,
            self.inner.auth.name(),
            &self.inner.config.profile,
            &console::ConfigFlags {
                write_allowed: self.inner.write_allowed,
                graph_enabled: self.inner.graph_root.is_some(),
                harness_enabled: self.inner.harness_root.is_some(),
                deny_patterns: self.inner.approvals.deny_patterns(),
                bind: &self.inner.config.bind,
            },
        )
    }

    /// Build the `/api/tools` body from the registry the loop actually uses.
    fn tools_body(&self) -> console::ToolsBody {
        let sessions = self.sessions();
        console::tools_body(
            &self.inner.tools.definitions(),
            self.inner.write_allowed,
            &sessions,
        )
    }

    /// Build the `/api/sessions` body from the in-memory store.
    fn sessions_body(&self) -> console::SessionsBody {
        console::sessions_body(&self.sessions())
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, Sessions> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Drop one session's transcript and its metadata.
    fn clear_session(&self, session_id: &str) -> console::ClearBody {
        let mut sessions = self.sessions();
        let cleared = sessions.remove(session_id);
        drop(sessions);
        self.inner.events.push(
            "session_cleared",
            format!("session {session_id} cleared={cleared}"),
        );
        self.inner.approvals.record(
            "session_cleared",
            "info",
            "operator",
            Some(session_id.to_string()),
            session_id.to_string(),
            format!("cleared={cleared}"),
        );
        console::ClearBody {
            cleared,
            session_id: session_id.to_string(),
        }
    }

    /// One session as the console renders it.
    fn session_entry(&self, session_id: &str) -> Option<console::SessionEntry> {
        let body = console::sessions_body(&self.sessions());
        body.sessions
            .into_iter()
            .find(|entry| entry.id == session_id)
    }

    /// The state snapshot every console builder reads.
    ///
    /// Takes the caller's session guard rather than locking again: `std::sync`
    /// mutexes are not re-entrant, so a builder that locked a second time would
    /// deadlock the moment one route called another.
    fn console_state_with<'a>(&'a self, sessions: &'a Sessions) -> console::ConsoleState<'a> {
        console::ConsoleState {
            runtime: &self.inner.runtime,
            auth_mode: self.inner.auth.name(),
            provider_route: &self.inner.provider_route,
            counters: &self.inner.counters,
            events: &self.inner.events,
            sessions,
            profile: &self.inner.config.profile,
            graph_root: self.inner.graph_root.as_deref(),
            harness_root: self.inner.harness_root.as_deref(),
            rate: self.inner.rate,
            tool_timeout_s: TOOL_TIMEOUT_S,
            max_turn_duration_s: MAX_TURN_DURATION_S,
            write_allowed: self.inner.write_allowed,
            config_valid: self.inner.config_errors.is_empty(),
            config_errors: &self.inner.config_errors,
        }
    }

    /// Dispatch one console route. `None` means "not a console route".
    async fn console_route(
        &self,
        method: &Method,
        path: &str,
        request: Request<Incoming>,
    ) -> Option<Response<HttpBody>> {
        let response = match (method.as_str(), path) {
            ("GET", "/api/overview") => {
                let sessions = self.sessions();
                let state = self.console_state_with(&sessions);
                encode(StatusCode::OK, &console::overview_body(&state))
            }
            ("GET", "/api/harness") => encode(
                StatusCode::OK,
                &console::harness_body(self.inner.harness_root.as_deref()),
            ),
            ("GET", "/api/harness/library") => encode(
                StatusCode::OK,
                &console::harness_library_view(self.inner.harness_root.as_deref()),
            ),
            ("GET", "/api/tags") => encode(StatusCode::OK, &console::tags_body(&self.sessions())),
            ("POST", "/api/tags/create") => {
                match read_json::<console::CreateTagRequest>(request).await {
                    Ok(body) => {
                        let mut sessions = self.sessions();
                        match sessions.create_tag(&body.name, &body.color) {
                            Ok(tag) => {
                                let view = console::tags_body(&sessions)
                                    .tags
                                    .into_iter()
                                    .find(|candidate| candidate.id == tag.id);
                                drop(sessions);
                                self.inner.approvals.record(
                                    "tag_created",
                                    "info",
                                    "operator",
                                    None,
                                    tag.id.clone(),
                                    format!("created tag {:?} colour {}", tag.name, tag.color),
                                );
                                match view {
                                    Some(tag) => encode(StatusCode::OK, &tag),
                                    None => console_error(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "tag_created_but_not_listed",
                                        "the tag was created but did not appear in the catalog",
                                    ),
                                }
                            }
                            Err(error) => console_error(
                                StatusCode::BAD_REQUEST,
                                error.code(),
                                &error.message(),
                            ),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("POST", "/api/tags/update") => {
                match read_json::<console::UpdateTagRequest>(request).await {
                    Ok(body) => {
                        let mut sessions = self.sessions();
                        match sessions.update_tag(
                            &body.id,
                            body.name.as_deref(),
                            body.color.as_deref(),
                        ) {
                            Ok(tag) => {
                                let view = console::tags_body(&sessions)
                                    .tags
                                    .into_iter()
                                    .find(|candidate| candidate.id == tag.id);
                                drop(sessions);
                                self.inner.approvals.record(
                                    "tag_updated",
                                    "info",
                                    "operator",
                                    None,
                                    tag.id.clone(),
                                    format!("updated tag {:?} colour {}", tag.name, tag.color),
                                );
                                match view {
                                    Some(tag) => encode(StatusCode::OK, &tag),
                                    None => console_error(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        "tag_updated_but_not_listed",
                                        "the tag was updated but did not appear in the catalog",
                                    ),
                                }
                            }
                            Err(error) => console_error(
                                StatusCode::BAD_REQUEST,
                                error.code(),
                                &error.message(),
                            ),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("POST", "/api/tags/delete") => {
                match read_json::<console::DeleteTagRequest>(request).await {
                    Ok(body) => {
                        let mut sessions = self.sessions();
                        // The impact is measured before the delete, so the console can
                        // show what it is about to unlink.
                        let usage = sessions.tag_usage(&body.id);
                        match sessions.delete_tag(&body.id) {
                            Ok(affected) => {
                                drop(sessions);
                                self.inner.approvals.record(
                                    "tag_deleted",
                                    "info",
                                    "operator",
                                    None,
                                    body.id.clone(),
                                    format!("deleted tag; unlinked from {affected} sessions"),
                                );
                                encode(
                                    StatusCode::OK,
                                    &serde_json::json!({
                                        "deleted": true,
                                        "id": body.id,
                                        "affected_sessions": affected,
                                        "usage_before": usage,
                                    }),
                                )
                            }
                            Err(error) => {
                                console_error(StatusCode::NOT_FOUND, error.code(), &error.message())
                            }
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("POST", "/api/session/rename") => {
                match read_json::<console::RenameRequest>(request).await {
                    Ok(body) => {
                        let mut sessions = self.sessions();
                        match sessions.rename(&body.session_id, body.name.as_deref()) {
                            Ok(_) => {
                                drop(sessions);
                                self.inner.approvals.record(
                                    "session_renamed",
                                    "info",
                                    "operator",
                                    Some(body.session_id.clone()),
                                    body.session_id.clone(),
                                    match body.name.as_deref() {
                                        Some(name) if !name.trim().is_empty() => {
                                            format!("renamed to {name:?}")
                                        }
                                        _ => "cleared the name override".to_string(),
                                    },
                                );
                                match self.session_entry(&body.session_id) {
                                    Some(session) => {
                                        encode(StatusCode::OK, &console::RenameBody { session })
                                    }
                                    None => console_error(
                                        StatusCode::NOT_FOUND,
                                        "session_not_found",
                                        "the session was renamed but is no longer present",
                                    ),
                                }
                            }
                            Err(error) => console_error(
                                StatusCode::BAD_REQUEST,
                                error.code(),
                                &error.message(),
                            ),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("POST", "/api/session/pin") => match read_json::<console::PinRequest>(request).await {
                Ok(body) => {
                    let mut sessions = self.sessions();
                    match sessions.set_pinned(&body.session_id, body.pinned) {
                        Ok(_) => {
                            drop(sessions);
                            self.inner.approvals.record(
                                "session_pinned",
                                "info",
                                "operator",
                                Some(body.session_id.clone()),
                                body.session_id.clone(),
                                format!("pinned={}", body.pinned),
                            );
                            match self.session_entry(&body.session_id) {
                                Some(session) => {
                                    encode(StatusCode::OK, &console::RenameBody { session })
                                }
                                None => console_error(
                                    StatusCode::NOT_FOUND,
                                    "session_not_found",
                                    "the session was pinned but is no longer present",
                                ),
                            }
                        }
                        Err(error) => {
                            console_error(StatusCode::NOT_FOUND, error.code(), &error.message())
                        }
                    }
                }
                Err(error) => error.response(),
            },
            ("POST", "/api/session/tags") => {
                match read_json::<console::TagsRequest>(request).await {
                    Ok(body) => {
                        let mut sessions = self.sessions();
                        match sessions.assign_tags(&body.session_id, &body.add, &body.remove) {
                            Ok(_) => {
                                drop(sessions);
                                self.inner.approvals.record(
                                    "session_tags",
                                    "info",
                                    "operator",
                                    Some(body.session_id.clone()),
                                    body.session_id.clone(),
                                    format!(
                                        "added {} removed {}",
                                        body.add.len(),
                                        body.remove.len()
                                    ),
                                );
                                match self.session_entry(&body.session_id) {
                                    Some(session) => {
                                        encode(StatusCode::OK, &console::RenameBody { session })
                                    }
                                    None => console_error(
                                        StatusCode::NOT_FOUND,
                                        "session_not_found",
                                        "the tags were applied but the session is gone",
                                    ),
                                }
                            }
                            Err(error) => console_error(
                                StatusCode::BAD_REQUEST,
                                error.code(),
                                &error.message(),
                            ),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("GET", "/api/approvals") => {
                let pending = self.inner.approvals.pending();
                let body = console::ApprovalsBody {
                    pending_count: pending.len(),
                    pending: pending.iter().map(console::pending_view).collect(),
                    deny_patterns: self.inner.approvals.deny_patterns().to_vec(),
                    effect_ttl_s: crate::approvals::EFFECT_TTL_S,
                    max_pending: crate::approvals::MAX_PENDING,
                    max_effect_bytes: crate::approvals::MAX_EFFECT_BYTES,
                };
                encode(StatusCode::OK, &body)
            }
            ("POST", "/api/approvals/request") => {
                match read_json::<console::WriteRequest>(request).await {
                    Ok(body) => {
                        match self.inner.approvals.request_write(
                            &self.inner.runtime.workspace,
                            &body.path,
                            &body.content,
                            body.overwrite,
                            body.session_id.clone(),
                            "operator",
                        ) {
                            Ok(pending) => {
                                self.inner.events.push(
                                    "approval_requested",
                                    format!("{} for {}", pending.request_id, body.path),
                                );
                                encode(StatusCode::OK, &console::pending_view(&pending))
                            }
                            Err(refused) => {
                                self.inner.events.push(
                                    "write_refused",
                                    format!("{}: {}", refused.code, refused.message),
                                );
                                console_refusal(
                                    StatusCode::BAD_REQUEST,
                                    refused.code,
                                    &refused.message,
                                    "a console write is a two-step effect: the request is validated against the workspace jail and the credential-name policy before it can be approved",
                                )
                            }
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("POST", "/api/approvals/resolve") => {
                match read_json::<console::ResolveRequest>(request).await {
                    Ok(body) => {
                        let resolution = self.inner.approvals.resolve(
                            &body.request_id,
                            &body.choice,
                            body.session_id.as_deref(),
                            "operator",
                        );
                        match resolution {
                            Resolution::Apply(pending) => {
                                let target = match &pending.effect {
                                    crate::approvals::Effect::WriteFile { path, .. } => {
                                        path.clone()
                                    }
                                };
                                let applied = match &pending.effect {
                                    crate::approvals::Effect::WriteFile {
                                        path,
                                        content,
                                        replaces,
                                        ..
                                    } => workspace::write_text(
                                        &self.inner.runtime.workspace,
                                        path,
                                        content,
                                        crate::approvals::MAX_EFFECT_BYTES,
                                        *replaces,
                                    )
                                    .map(|outcome| outcome.bytes_written)
                                    .map_err(|error| error.message()),
                                };
                                self.inner
                                    .approvals
                                    .record_effect(&pending, applied.clone());
                                match applied {
                                    Ok(bytes) => {
                                        self.inner.events.push(
                                            "effect_applied",
                                            format!("{bytes} bytes written to {target}"),
                                        );
                                        encode(
                                            StatusCode::OK,
                                            &console::ResolutionBody {
                                                outcome: "applied".into(),
                                                request_id: body.request_id,
                                                detail: "the file was written and read back".into(),
                                                path: Some(target),
                                                bytes: Some(bytes),
                                            },
                                        )
                                    }
                                    Err(message) => {
                                        self.inner.events.push("effect_failed", message.clone());
                                        console_error(
                                            StatusCode::INTERNAL_SERVER_ERROR,
                                            "effect_failed",
                                            &format!(
                                                "the approval was granted but the write failed: {message}"
                                            ),
                                        )
                                    }
                                }
                            }
                            Resolution::Denied(detail) => encode(
                                StatusCode::OK,
                                &console::ResolutionBody {
                                    outcome: "denied".into(),
                                    request_id: body.request_id,
                                    detail,
                                    path: None,
                                    bytes: None,
                                },
                            ),
                            Resolution::Expired(detail) => encode(
                                StatusCode::OK,
                                &console::ResolutionBody {
                                    outcome: "expired".into(),
                                    request_id: body.request_id,
                                    detail,
                                    path: None,
                                    bytes: None,
                                },
                            ),
                            Resolution::Unknown(detail) => console_error(
                                StatusCode::NOT_FOUND,
                                "approval_unknown",
                                &format!("no pending request {detail}"),
                            ),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("GET", "/api/audit") => {
                let limit = query_param(path_and_query(request.uri()), "limit")
                    .and_then(|value| value.parse::<usize>().ok())
                    .map(|value| value.clamp(1, MAX_AUDIT_PAGE))
                    .unwrap_or(100);
                let (entries, dropped) = self.inner.approvals.audit(limit);
                encode(
                    StatusCode::OK,
                    &console::AuditBody {
                        count: entries.len(),
                        dropped,
                        max: crate::approvals::MAX_AUDIT,
                        entries: entries.iter().map(console::audit_view).collect(),
                    },
                )
            }
            ("POST", "/api/command/check") => {
                match read_json::<console::CommandCheckRequest>(request).await {
                    Ok(body) => {
                        if body.command.trim().is_empty() {
                            return Some(console_error(
                                StatusCode::BAD_REQUEST,
                                "empty_command",
                                "command must not be empty",
                            ));
                        }
                        if body.command.chars().count() > 4_000 {
                            return Some(console_error(
                                StatusCode::BAD_REQUEST,
                                "command_too_long",
                                "command is longer than 4000 characters",
                            ));
                        }
                        let verdict = self.inner.approvals.classify(&body.command);
                        encode(StatusCode::OK, &console::command_check_body(verdict))
                    }
                    Err(error) => error.response(),
                }
            }
            ("GET", "/api/workspace/tree") => {
                let requested = query_param(path_and_query(request.uri()), "path")
                    .unwrap_or_else(|| ".".into());
                match workspace::list(&self.inner.runtime.workspace, &requested, MAX_TREE_ENTRIES) {
                    Ok(listing) => encode(
                        StatusCode::OK,
                        &console::tree_body(
                            &self.inner.runtime.workspace,
                            listing,
                            MAX_TREE_ENTRIES,
                        ),
                    ),
                    Err(error) => workspace_error(&error),
                }
            }
            ("GET", "/api/workspace/file") => {
                let Some(requested) = query_param(path_and_query(request.uri()), "path") else {
                    return Some(console_error(
                        StatusCode::BAD_REQUEST,
                        "missing_path",
                        "a `path` query parameter is required",
                    ));
                };
                match workspace::read_text(
                    &self.inner.runtime.workspace,
                    &requested,
                    MAX_READ_BYTES,
                ) {
                    Ok(view) => encode(StatusCode::OK, &console::file_body(view, MAX_READ_BYTES)),
                    Err(error) => workspace_error(&error),
                }
            }
            ("POST", "/api/workspace/search") => {
                match read_json::<console::SearchRequest>(request).await {
                    Ok(body) => {
                        let limit = body
                            .limit
                            .unwrap_or(MAX_SEARCH_HITS)
                            .clamp(1, MAX_SEARCH_HITS);
                        match workspace::search(
                            &self.inner.runtime.workspace,
                            &body.path,
                            &body.query,
                            limit,
                            MAX_SEARCH_FILES,
                            MAX_SEARCH_DEPTH,
                            MAX_SEARCH_FILE_BYTES,
                        ) {
                            Ok(search) => encode(
                                StatusCode::OK,
                                &console::search_body(body.path, body.query, search, limit),
                            ),
                            Err(error) => workspace_error(&error),
                        }
                    }
                    Err(error) => error.response(),
                }
            }
            ("GET", "/api/diagnostics") => {
                let sessions = self.sessions();
                let state = self.console_state_with(&sessions);
                encode(StatusCode::OK, &console::diagnostics_body(&state))
            }
            ("GET", "/api/agents") => {
                encode(StatusCode::OK, &console::agents_body(&self.sessions()))
            }
            ("GET", "/api/vision") => encode(StatusCode::OK, &console::vision_body()),
            ("GET", "/api/missions") => encode(
                StatusCode::OK,
                &console::missions_body(self.inner.harness_root.as_deref()),
            ),
            _ => return None,
        };
        Some(response)
    }
}

/// The path plus query string of a request URI.
fn path_and_query(uri: &hyper::Uri) -> &str {
    uri.path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/")
}

/// Read one query parameter.
///
/// Percent-decoding is limited to `%20` and `+`, which covers a path with a
/// space. Anything else is passed through verbatim and then rejected by the
/// workspace jail if it is not a legal component — a decoder that guessed would
/// be a second, weaker path parser in front of the real one.
fn query_param(path_and_query: &str, key: &str) -> Option<String> {
    let query = path_and_query.split_once('?')?.1;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == key {
            let decoded = value.replace("%20", " ").replace('+', " ");
            if decoded.is_empty() {
                return None;
            }
            return Some(decoded);
        }
    }
    None
}

/// Map a workspace refusal onto the error envelope, keeping the machine code.
fn workspace_error(error: &workspace::WorkspaceError) -> Response<HttpBody> {
    let status = match error {
        workspace::WorkspaceError::Denied(_) => StatusCode::FORBIDDEN,
        workspace::WorkspaceError::NotFound(_) => StatusCode::NOT_FOUND,
        workspace::WorkspaceError::NotADirectory(_) | workspace::WorkspaceError::NotAFile(_) => {
            StatusCode::BAD_REQUEST
        }
        workspace::WorkspaceError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        workspace::WorkspaceError::NotText(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        workspace::WorkspaceError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
        workspace::WorkspaceError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    console_error(status, error.code(), &error.message())
}

/// The console error envelope: `{"error", "code"}`, with the message clipped.
fn console_error(status: StatusCode, code: &str, message: &str) -> Response<HttpBody> {
    encode(
        status,
        &ErrorBody::new(code.to_string(), bounded_text(message)),
    )
}

/// The same envelope with an explicit policy reason attached.
fn console_refusal(
    status: StatusCode,
    code: &str,
    message: &str,
    reason: &str,
) -> Response<HttpBody> {
    encode(
        status,
        &ErrorBody::new(code.to_string(), bounded_text(message)).with_reason(reason),
    )
}

/// `ZION_DENY_COMMANDS`: a comma-separated list of command globs that are
/// unconditional deny floors for the command checker.
fn deny_patterns_from_env() -> Vec<String> {
    std::env::var("ZION_DENY_COMMANDS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Rate limiter settings as reported, resolved the same way `run` resolves them.
fn rate_from_env() -> (usize, u64) {
    let limit = std::env::var("ZION_RATE_LIMIT")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(30);
    let window = std::env::var("ZION_RATE_WINDOW_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(60);
    (limit, window)
}

/// Read a small JSON body, or return the response to send back on failure.
///
/// A malformed body is a 400 with a message that names the problem; it is never
/// silently treated as an empty request.
async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
) -> Result<T, JsonBodyError> {
    let bytes = match read_capped_body(request.into_body(), MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyError::TooLarge) => return Err(JsonBodyError::TooLarge),
        Err(BodyError::Malformed) => return Err(JsonBodyError::Malformed),
    };
    serde_json::from_slice(&bytes).map_err(|_| JsonBodyError::NotJson)
}

/// Why a small JSON body could not be read.
///
/// A small enum rather than a `Response`: a 144-byte `Response` in the `Err` arm
/// makes every caller pay for it, and the caller can build exactly the response
/// it wants from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonBodyError {
    TooLarge,
    Malformed,
    NotJson,
}

impl JsonBodyError {
    fn response(self) -> Response<HttpBody> {
        match self {
            Self::TooLarge => error_response(StatusCode::BAD_REQUEST, "request body is too large"),
            Self::Malformed => error_response(StatusCode::BAD_REQUEST, "malformed body"),
            Self::NotJson => error_response(StatusCode::BAD_REQUEST, "malformed json"),
        }
    }
}

/// The console, embedded at compile time.
///
/// `include_str!` rather than a runtime directory read: a single binary with no
/// asset path to misconfigure, and a missing asset becomes a build failure instead
/// of a 404 in production.
mod ui {
    pub const INDEX: &str = include_str!("../assets/index.html");
    pub const CSS: &str = include_str!("../assets/styles.css");
    pub const APP_JS: &str = include_str!("../assets/app.js");
    pub const ORB_JS: &str = include_str!("../assets/orb.js");
    /// The full Agent Orb (20 variants). Served at `/orb`.
    pub const ORB_PAGE: &str = include_str!("../assets/orb.html");
    /// The one file this repo adds to it: routes its chat at `/v1/chat`.
    pub const ORB_BRIDGE: &str = include_str!("../assets/orb-bridge.js");
    /// Our own dock + panels, replacing the orb's testing hotbar.
    pub const ZION_SHELL: &str = include_str!("../assets/zion-shell.js");
    /// The full settings surface (7 sections, each backed by a live endpoint).
    pub const ZION_SETTINGS: &str = include_str!("../assets/zion-settings.js");
    /// The conversation surface: markdown rendering, code blocks, tool cards,
    /// meta rows, composer polish. Upgrades AgentOrb.say in place.
    pub const ZION_CHAT: &str = include_str!("../assets/zion-chat.js");
    /// The Zion shell: orb centrepiece + console panes.
    pub const ZION_PAGE: &str = include_str!("../assets/zion.html");
    /// The console stylesheet. Its own file so the shell markup stays readable
    /// and a panel's styles are not interleaved with the document.
    pub const CONSOLE_CSS: &str = include_str!("../assets/zion-console.css");
    /// The API layer: one fetch wrapper, one result type, one shared store.
    pub const ZION_API: &str = include_str!("../assets/zion-api.js");
    /// The DOM kit: builders, formatters, and the five panel states.
    pub const ZION_UI: &str = include_str!("../assets/zion-ui.js");
    /// The pane host and router.
    pub const ZION_CONSOLE: &str = include_str!("../assets/zion-console.js");
    /// Panels: overview, sessions, tools, approvals.
    pub const ZION_PANELS_CORE: &str = include_str!("../assets/zion-panels-core.js");
    /// Panels: workspace, agents, missions/harness, graph.
    pub const ZION_PANELS_DATA: &str = include_str!("../assets/zion-panels-data.js");
    /// Panels: chat, vision, voice, settings, diagnostics.
    pub const ZION_PANELS_APP: &str = include_str!("../assets/zion-panels-app.js");
    /// The orb engine, extracted verbatim from Agent_Orb_2.html (20 variants,
    /// audio analysis, state machine). Not modified: it is the reference.
    pub const ORB_CORE: &str = include_str!("../assets/orb-core.js");
    /// The Jarvis controller: chat, settings, tabs, voice controls.
    pub const ZION_APP: &str = include_str!("../assets/zion-app.js");
    /// Voice: push-to-talk STT in, speech out routed to the orb's analyser.
    pub const ZION_VOICE: &str = include_str!("../assets/zion-voice.js");
}

/// One static asset: its bytes, content type, and CSP.
struct UiAsset {
    body: &'static str,
    content_type: &'static str,
    /// The policy for THIS asset. The console is our own code and gets the strict
    /// policy; the Agent Orb ships as a single self-contained file whose script is
    /// inline by design, so it needs `'unsafe-inline'` for script-src only.
    csp: &'static str,
}

/// Strict policy: no inline script, no remote origins. Used for our own UI.
const CSP_STRICT: &str = "default-src 'self'; script-src 'self'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
     frame-ancestors 'none'; base-uri 'none'";

/// The orb is one file with an inline script by design. Everything else stays
/// locked down: no remote origins, no framing, no eval.
const CSP_ORB: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
     media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Resolve a request path to an embedded asset, or `None` if it is not the UI.
fn ui_asset(path: &str) -> Option<UiAsset> {
    let asset = match path {
        "/" | "/index.html" | "/ui" | "/ui/" => UiAsset {
            body: ui::INDEX,
            content_type: "text/html; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/styles.css" => UiAsset {
            body: ui::CSS,
            content_type: "text/css; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/app.js" => UiAsset {
            body: ui::APP_JS,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/orb.js" => UiAsset {
            body: ui::ORB_JS,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/orb" | "/orb.html" => UiAsset {
            body: ui::ORB_PAGE,
            content_type: "text/html; charset=utf-8",
            csp: CSP_ORB,
        },
        "/ui/orb-bridge.js" => UiAsset {
            body: ui::ORB_BRIDGE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-shell.js" => UiAsset {
            body: ui::ZION_SHELL,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-settings.js" => UiAsset {
            body: ui::ZION_SETTINGS,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-chat.js" => UiAsset {
            body: ui::ZION_CHAT,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/zion" | "/jarvis" => UiAsset {
            body: ui::ZION_PAGE,
            content_type: "text/html; charset=utf-8",
            csp: CSP_ORB,
        },
        "/ui/orb-core.js" => UiAsset {
            body: ui::ORB_CORE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-app.js" => UiAsset {
            body: ui::ZION_APP,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-voice.js" => UiAsset {
            body: ui::ZION_VOICE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-console.css" => UiAsset {
            body: ui::CONSOLE_CSS,
            content_type: "text/css; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-api.js" => UiAsset {
            body: ui::ZION_API,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-ui.js" => UiAsset {
            body: ui::ZION_UI,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-console.js" => UiAsset {
            body: ui::ZION_CONSOLE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-panels-core.js" => UiAsset {
            body: ui::ZION_PANELS_CORE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-panels-data.js" => UiAsset {
            body: ui::ZION_PANELS_DATA,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/zion-panels-app.js" => UiAsset {
            body: ui::ZION_PANELS_APP,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        _ => return None,
    };
    Some(asset)
}

/// A static asset response. `no-store` because a stale console is a support
/// burden: the operator must always see the build that is actually running.
fn asset_response(asset: UiAsset) -> Response<HttpBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, asset.content_type)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        // The console is self-contained: no CDN, no inline eval, no framing.
        .header("x-content-type-options", "nosniff")
        .header("x-frame-options", "DENY")
        .header("content-security-policy", asset.csp)
        .body(Full::new(Bytes::from_static(asset.body.as_bytes())))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "asset"))
}

fn encode<T: Serialize>(status: StatusCode, value: &T) -> Response<HttpBody> {
    match serde_json::to_vec(value) {
        Ok(body) => json_bytes(status, body),
        Err(_) => json_bytes(
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{"error":"serialization error"}"#.to_vec(),
        ),
    }
}

fn json_bytes(status: StatusCode, body: Vec<u8>) -> Response<HttpBody> {
    match Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
    {
        Ok(response) => response,
        Err(_) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from_static(
                br#"{"error":"response could not be built"}"#,
            )))
            .expect("static fallback response"),
    }
}

fn bounded_text(message: &str) -> String {
    if message.chars().count() <= MAX_ERROR_CHARS {
        return message.to_string();
    }
    message.chars().take(MAX_ERROR_CHARS).collect()
}

#[derive(Debug, serde::Deserialize)]
struct ChatRequestBody {
    message: String,
    #[serde(default)]
    session_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_BASE_URL;

    #[test]
    fn doctor_fails_when_the_credential_env_var_is_absent() {
        let name = "ZION_D2_CREDENTIAL_NOT_SET";
        assert!(
            std::env::var_os(name).is_none(),
            "this test name must stay unset"
        );
        let runtime = ServerRuntimeConfig {
            base_url: DEFAULT_BASE_URL.into(),
            api_key_env: name.into(),
            model: "local".into(),
            workspace: std::path::PathBuf::from("."),
        };
        let report = doctor_report(&ZionConfig::default(), &runtime);
        assert!(!report.ok);
        let text = report.text();
        let expected = format!("fail: credential env var {name} is absent");
        assert!(report.lines.iter().any(|line| line == &expected), "{text}");
        assert!(text.contains(name));
        assert!(!text.contains("sk-"));
        assert!(text.contains("pass: config valid"));
        assert!(text.contains("pass: bind parseable"));
        assert!(text.contains("pass: tool registry populated with 4 tools"));
    }

    #[test]
    fn doctor_reports_an_unparseable_bind() {
        let config = ZionConfig {
            bind: "not-an-address".into(),
            ..ZionConfig::default()
        };
        let runtime = ServerRuntimeConfig::from_values(None, None, None, None, None);
        let report = doctor_report(&config, &runtime);
        assert!(!report.ok);
        assert!(report
            .lines
            .iter()
            .any(|line| line.starts_with("fail: config valid:")));
        assert!(report
            .lines
            .iter()
            .any(|line| line.starts_with("fail: bind parseable:")));
    }

    #[test]
    fn tool_registry_has_the_four_built_in_tools() {
        let registry = tool_registry();
        assert!(registry_is_complete(&registry));
        assert_eq!(registry.len(), 4);
    }
}
