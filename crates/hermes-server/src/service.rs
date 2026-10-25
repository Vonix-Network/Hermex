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
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{header::CONTENT_TYPE, http::StatusCode, Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::TcpListener;

use crate::config::ServerRuntimeConfig;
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
}

impl App {
    pub fn new(
        config: HermesConfig,
        runtime: ServerRuntimeConfig,
        provider: Arc<dyn ChatProvider>,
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
        Ok(Self {
            inner: Arc::new(AppInner {
                config,
                runtime,
                provider,
                tools: Arc::new(tool_registry()),
                sessions: Mutex::new(Sessions::production()),
            }),
        })
    }

    pub async fn serve(self, listener: TcpListener) -> Result<(), crate::ServerError> {
        loop {
            let (stream, _) = listener.accept().await?;
            let io = TokioIo::new(stream);
            let app = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| handle(request, app.clone()));
                if let Err(error) = http1::Builder::new().serve_connection(io, service).await {
                    eprintln!("connection error: {error}");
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

    async fn respond(&self, request: Request<Incoming>) -> Response<HttpBody> {
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        match (method, path.as_str()) {
            (Method::GET, "/health") => encode(StatusCode::OK, &health_response()),
            (Method::GET, "/status") => encode(StatusCode::OK, &self.status_body()),
            (Method::POST, "/v1/chat") => self.chat_http(request).await,
            _ => error_response(StatusCode::NOT_FOUND, "not found"),
        }
    }

    async fn chat_http(&self, request: Request<Incoming>) -> Response<HttpBody> {
        if content_length_exceeds(&request, MAX_BODY_BYTES) {
            return error_response(StatusCode::BAD_REQUEST, "request body is too large");
        }
        let bytes = match request.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(_) => return error_response(StatusCode::BAD_REQUEST, "malformed body"),
        };
        if bytes.len() > MAX_BODY_BYTES {
            return error_response(StatusCode::BAD_REQUEST, "request body is too large");
        }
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

async fn handle(request: Request<Incoming>, app: App) -> Result<Response<HttpBody>, Infallible> {
    Ok(app.respond(request).await)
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
    let app = App::new(config, runtime, provider)?;
    let listener = TcpListener::bind(app.inner.config.bind_addr()?).await?;
    let address = listener.local_addr()?;
    eprintln!("hermes server listening on {address}");
    app.serve(listener).await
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
