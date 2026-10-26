//! HTTP service and the one-shot chat path.
//!
//! `/health` is liveness only. `/status` reports configuration that is already
//! loaded: the provider route name, the registered tool count, and the model.
//! It does not call the provider, and it does not claim the provider is healthy.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use hermes_agent::{AgentConfig, AgentError, ApiMode, TurnRunner, TurnStopReason};
use hermes_config::HermesConfig;
use hermes_provider::{ChatProvider, OpenAiCompatProvider, ProviderConfig};
use hermes_tools::{standard_registry, ExecShell, ToolContext, ToolRegistry};
use hermes_transport::{HealthResponse, StatusResponse};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{header::CONTENT_TYPE, http::StatusCode, Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::TcpListener;

use crate::config::ServerRuntimeConfig;
use crate::guards::{AuthMode, CorsPolicy, GuardError, RateLimiter};
use crate::sessions::{bound_transcript, SessionSlot, Sessions};
use crate::ChatFailure;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SYSTEM_PROMPT: &str = "You are Hermes, a local assistant.";
const MAX_ITERATIONS: usize = 8;
const MAX_TOOL_CALLS: usize = 8;
const MAX_TURN_DURATION: Duration = Duration::from_secs(180);
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_SESSION_ID_CHARS: usize = 128;
const MAX_ERROR_CHARS: usize = 2_000;

type HttpBody = Full<Bytes>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ErrorBody<'a> {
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
    config: HermesConfig,
    runtime: ServerRuntimeConfig,
    provider: Arc<dyn ChatProvider>,
    tools: Arc<ToolRegistry>,
    sessions: Mutex<Sessions>,
    auth: AuthMode,
    limiter: RateLimiter,
    cors: CorsPolicy,
    /// Resolved once at startup. `None` disables the graph endpoint entirely,
    /// which is the safe default: an unconfigured index must not silently point
    /// at whatever directory the process happens to start in.
    graph_root: Option<std::path::PathBuf>,
}

impl App {
    pub fn new(
        config: HermesConfig,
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
        config: HermesConfig,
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
                config,
                runtime,
                provider,
                tools: Arc::new(tool_registry()),
                sessions: Mutex::new(Sessions::production()),
                auth,
                limiter,
                cors,
                graph_root: crate::graph::resolve_root(
                    std::env::var("HERMES_GRAPH_ROOT").ok().as_deref(),
                ),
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
                    let peer_is_loopback = peer.ip().is_loopback();
                    tokio::spawn(async move {
                        let service = service_fn(move |request| {
                            handle(request, app.clone(), peer_is_loopback)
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
            let peer_is_loopback = peer.ip().is_loopback();
            tokio::spawn(async move {
                let service =
                    service_fn(move |request| handle(request, app.clone(), peer_is_loopback));
                if let Err(error) = http1::Builder::new().serve_connection(io, service).await {
                    tracing::warn!(%error, "connection error");
                }
            });
        }
    }

    fn status_body(&self) -> StatusBody {
        StatusBody {
            base: StatusResponse {
                service: "hermes-server".into(),
                version: VERSION.into(),
                gateway_enabled: self.inner.config.gateway_enabled,
                cron_enabled: self.inner.config.cron_enabled,
            },
            provider_route: self.inner.provider.route_name(),
            tools: self.inner.tools.len(),
            model: self.inner.runtime.model.clone(),
        }
    }

    async fn respond(
        &self,
        request: Request<Incoming>,
        peer_is_loopback: bool,
    ) -> Response<HttpBody> {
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

        let presented = request
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if let Err(error) = self
            .inner
            .auth
            .authorize(presented.as_deref(), peer_is_loopback)
        {
            tracing::warn!(mode = self.inner.auth.name(), "request refused by auth");
            return self.with_cors(auth_failure(&error), origin.as_deref());
        }

        let client_key = origin.clone().unwrap_or_else(|| {
            if peer_is_loopback {
                "loopback".to_string()
            } else {
                "unknown".to_string()
            }
        });
        if let Err(error) = self.inner.limiter.check(&client_key) {
            tracing::warn!(%client_key, "request refused by rate limit");
            return self.with_cors(rate_limited(&error), origin.as_deref());
        }

        let response = match (method, path.as_str()) {
            (Method::GET, "/status") => encode(StatusCode::OK, &self.status_body()),
            (Method::GET, "/api/harness") => encode(StatusCode::OK, &harness_body()),
            (Method::GET, "/api/config") => encode(StatusCode::OK, &self.config_body()),
            (Method::GET, "/api/tools") => encode(StatusCode::OK, &self.tools_body()),
            (Method::GET, "/api/sessions") => encode(StatusCode::OK, &self.sessions_body()),
            (Method::GET, "/api/models") => encode(
                StatusCode::OK,
                &ModelsBody {
                    current: self.inner.runtime.model.clone(),
                    available: vec![self.inner.runtime.model.clone()],
                    note: "only the configured model is listed; the server cannot serve ids it was not started with",
                },
            ),
            (Method::POST, "/api/session/new") => {
                // Same shape the session store uses; no extra dependency.
                let id = format!("s-{}", std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0));
                encode(StatusCode::OK, &NewSessionBody { session_id: id })
            }
            (Method::POST, "/api/session/clear") => {
                match read_json::<ClearRequest>(request).await {
                    Ok(body) => encode(StatusCode::OK, &self.clear_session(&body.session_id)),
                    Err(error) => error.response(),
                }
            }
            (Method::GET, "/api/graph") => {
                // The root is resolved once at startup from HERMES_GRAPH_ROOT and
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
                        "graph indexing is disabled: set HERMES_GRAPH_ROOT to a directory to enable it",
                    ),
                }
            }
            (Method::POST, "/v1/chat") => self.chat_http(request).await,
            _ => error_response(StatusCode::NOT_FOUND, "not found"),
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
        let outcome = outcome?;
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
) -> Result<hermes_agent::TurnOutcome, AgentError> {
    let mut transcript = slot.messages.lock().await;
    bound_transcript(&mut transcript);
    let outcome = runner.run_turn(&mut transcript, message).await;
    bound_transcript(&mut transcript);
    outcome
}

async fn handle(
    request: Request<Incoming>,
    app: App,
    peer_is_loopback: bool,
) -> Result<Response<HttpBody>, Infallible> {
    Ok(app.respond(request, peer_is_loopback).await)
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

pub async fn run(config: HermesConfig) -> Result<(), crate::ServerError> {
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
            "refusing to bind {address} without authentication; set HERMES_AUTH_MODE=required \
             and HERMES_AUTH_TOKEN_ENV to the variable holding the token"
        )));
    }
    tracing::info!(%address, auth = auth.name(), "hermes server listening");

    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = tx.send(true);
    });
    app.serve_until(listener, rx).await
}

/// Read rate-limit settings from the environment, defaulting to 30 requests/min.
fn rate_limiter_from_env() -> Result<RateLimiter, crate::ServerError> {
    let limit = match std::env::var("HERMES_RATE_LIMIT") {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().parse::<usize>().map_err(|_| {
            crate::ServerError::Startup(format!("HERMES_RATE_LIMIT '{raw}' is not a number"))
        })?,
        _ => 30,
    };
    let window_secs = match std::env::var("HERMES_RATE_WINDOW_SECS") {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().parse::<u64>().map_err(|_| {
            crate::ServerError::Startup(format!("HERMES_RATE_WINDOW_SECS '{raw}' is not a number"))
        })?,
        _ => 60,
    };
    Ok(RateLimiter::new(limit, Duration::from_secs(window_secs)))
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
pub fn build_runner_from_env() -> Result<hermes_agent::TurnRunner, ChatFailure> {
    let runtime = ServerRuntimeConfig::from_env();
    let provider =
        build_provider(&runtime).map_err(|error| ChatFailure::new(&runtime.api_key_env, error))?;
    let app = App::new(HermesConfig::default(), runtime.clone(), provider)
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
    let app = match App::new(HermesConfig::default(), runtime.clone(), provider) {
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
pub fn doctor_report(config: &HermesConfig, runtime: &ServerRuntimeConfig) -> DoctorReport {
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
    encode(status, &ErrorBody { error: &message })
}

// ============================================================================
// Console API — everything the orb UI needs, served from real state.
//
// Design rule: a panel is only allowed to render a value this module actually
// produced. Where the server cannot answer (a provider that is not configured, a
// dataset that is not on disk) the endpoint says so in `error` instead of
// returning a plausible-looking default.
// ============================================================================

/// `GET /api/config` — the effective runtime configuration.
///
/// The API key is reported as a NAME and a boolean, never a value: the console
/// must be able to say "key is missing" without ever holding the key.
#[derive(Debug, serde::Serialize)]
pub struct ConfigBody {
    base_url: String,
    api_key_env: String,
    api_key_present: bool,
    model: String,
    workspace: String,
    auth_mode: String,
    max_iterations: usize,
    max_tool_calls: usize,
    bind: String,
}

/// `GET /api/tools` — the tools this build actually registered.
#[derive(Debug, serde::Serialize)]
pub struct ToolsBody {
    count: usize,
    tools: Vec<ToolEntry>,
}

#[derive(Debug, serde::Serialize)]
pub struct ToolEntry {
    name: String,
    description: String,
}

/// `GET /api/sessions` — live sessions held in memory.
#[derive(Debug, serde::Serialize)]
pub struct SessionsBody {
    count: usize,
    max: usize,
    sessions: Vec<SessionEntry>,
}

#[derive(Debug, serde::Serialize)]
pub struct SessionEntry {
    id: String,
    messages: usize,
}

/// `GET /api/models` — the model ids this server can be asked for.
///
/// Only the configured model is reported. This is deliberate: inventing a
/// catalogue would let the UI offer a model the server cannot serve.
#[derive(Debug, serde::Serialize)]
pub struct ModelsBody {
    current: String,
    available: Vec<String>,
    note: &'static str,
}

/// `POST /api/session/new` — start a fresh session id.
#[derive(Debug, serde::Serialize)]
pub struct NewSessionBody {
    session_id: String,
}

/// `POST /api/session/clear` — drop one session's transcript.
#[derive(Debug, serde::Serialize)]
pub struct ClearBody {
    cleared: bool,
    session_id: String,
}

impl App {
    /// Build the `/api/config` body from the live runtime.
    fn config_body(&self) -> ConfigBody {
        let runtime = &self.inner.runtime;
        let key_present = std::env::var(&runtime.api_key_env)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        ConfigBody {
            base_url: runtime.base_url.clone(),
            api_key_env: runtime.api_key_env.clone(),
            api_key_present: key_present,
            model: runtime.model.clone(),
            workspace: runtime.workspace.display().to_string(),
            auth_mode: self.inner.auth.name().to_string(),
            max_iterations: MAX_ITERATIONS,
            max_tool_calls: MAX_TOOL_CALLS,
            bind: std::env::var("HERMES_BIND").unwrap_or_else(|_| "127.0.0.1:8787".to_string()),
        }
    }

    /// Build the `/api/tools` body from the registry the loop actually uses.
    fn tools_body(&self) -> ToolsBody {
        let definitions = self.inner.tools.definitions();
        let tools = definitions
            .iter()
            .map(|definition| ToolEntry {
                name: definition.name.clone(),
                description: definition.description.clone(),
            })
            .collect::<Vec<_>>();
        ToolsBody {
            count: tools.len(),
            tools,
        }
    }

    /// Build the `/api/sessions` body from the in-memory store.
    fn sessions_body(&self) -> SessionsBody {
        let sessions = self.inner.sessions.lock().expect("sessions lock poisoned");
        let entries = sessions
            .snapshot()
            .into_iter()
            .map(|(id, messages)| SessionEntry { id, messages })
            .collect::<Vec<_>>();
        SessionsBody {
            count: entries.len(),
            max: sessions.capacity(),
            sessions: entries,
        }
    }

    /// Drop one session's transcript.
    fn clear_session(&self, session_id: &str) -> ClearBody {
        let mut sessions = self.inner.sessions.lock().expect("sessions lock poisoned");
        let cleared = sessions.remove(session_id);
        ClearBody {
            cleared,
            session_id: session_id.to_string(),
        }
    }
}

/// Request body for `/api/session/clear`.
#[derive(Debug, serde::Deserialize)]
pub struct ClearRequest {
    session_id: String,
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
    pub const VENIX_SHELL: &str = include_str!("../assets/venix-shell.js");
    /// The full settings surface (7 sections, each backed by a live endpoint).
    pub const VENIX_SETTINGS: &str = include_str!("../assets/venix-settings.js");
    /// The conversation surface: markdown rendering, code blocks, tool cards,
    /// meta rows, composer polish. Upgrades AgentOrb.say in place.
    pub const VENIX_CHAT: &str = include_str!("../assets/venix-chat.js");
    /// The Jarvis shell: orb centrepiece + console panes.
    pub const JARVIS: &str = include_str!("../assets/jarvis.html");
    /// The orb engine, extracted verbatim from Agent_Orb_2.html (20 variants,
    /// audio analysis, state machine). Not modified: it is the reference.
    pub const ORB_CORE: &str = include_str!("../assets/orb-core.js");
    /// The Jarvis controller: chat, settings, tabs, voice controls.
    pub const JARVIS_APP: &str = include_str!("../assets/jarvis-app.js");
    /// Voice: push-to-talk STT in, speech out routed to the orb's analyser.
    pub const VENIX_VOICE: &str = include_str!("../assets/venix-voice.js");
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
        "/ui/venix-shell.js" => UiAsset {
            body: ui::VENIX_SHELL,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/venix-settings.js" => UiAsset {
            body: ui::VENIX_SETTINGS,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/venix-chat.js" => UiAsset {
            body: ui::VENIX_CHAT,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/jarvis" => UiAsset {
            body: ui::JARVIS,
            content_type: "text/html; charset=utf-8",
            csp: CSP_ORB,
        },
        "/ui/orb-core.js" => UiAsset {
            body: ui::ORB_CORE,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/jarvis-app.js" => UiAsset {
            body: ui::JARVIS_APP,
            content_type: "text/javascript; charset=utf-8",
            csp: CSP_STRICT,
        },
        "/ui/venix-voice.js" => UiAsset {
            body: ui::VENIX_VOICE,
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

/// The harness surface, as JSON, for the console's Harness pane.
///
/// Read from the same `SurfaceSpec` the CLI and the sweep use, so the console can
/// never show a cap or a path that the engine does not actually enforce.
#[derive(Debug, serde::Serialize)]
pub struct HarnessBody {
    surface: &'static str,
    always_on_max: usize,
    always_on: Vec<&'static str>,
    skill_dir: &'static str,
    subagent_dir: &'static str,
    script_dir: &'static str,
    plugin_dir: Option<&'static str>,
}

pub fn harness_body() -> HarnessBody {
    let surface = hermes_harness::surface::opencode_like();
    HarnessBody {
        surface: surface.name,
        always_on_max: surface.always_on_max,
        always_on: surface.always_on.to_vec(),
        skill_dir: surface.skill_dir,
        subagent_dir: surface.subagent_dir,
        script_dir: surface.script_dir,
        plugin_dir: surface.plugin_dir,
    }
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
        let name = "HERMES_D2_CREDENTIAL_NOT_SET";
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
        let report = doctor_report(&HermesConfig::default(), &runtime);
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
        let config = HermesConfig {
            bind: "not-an-address".into(),
            ..HermesConfig::default()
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
