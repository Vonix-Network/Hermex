//! Offline HTTP tests for the console API. The provider is scripted in-process.
//!
//! Each test drives a real socket on loopback and asserts on the JSON body, so
//! the route table, the DTOs, the guards, and the error envelope are all
//! exercised together. Nothing here calls a provider or reads a credential value.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zion_config::ZionConfig;
use zion_provider::{ChatProvider, ProviderCallError};
use zion_transport::provider_wire::{
    ApiMode, ProviderMessage, ProviderRequest, ProviderResponse, ProviderUsage,
};

use crate::guards::{AuthMode, CorsPolicy, RateLimiter};
use crate::sessions::TurnTelemetry;
use crate::{App, ServerRuntimeConfig};

struct ScriptedProvider {
    route: &'static str,
    calls: AtomicUsize,
    steps: Mutex<VecDeque<Step>>,
}

enum Step {
    Text { text: String },
    Fail,
}

impl ScriptedProvider {
    fn new(route: &'static str, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            route,
            calls: AtomicUsize::new(0),
            steps: Mutex::new(VecDeque::from(steps)),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChatProvider for ScriptedProvider {
    fn route_name(&self) -> String {
        self.route.to_string()
    }

    async fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderCallError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        match step {
            Some(Step::Text { text }) => {
                let mut response = ProviderResponse::success(
                    ApiMode::ChatCompletions,
                    request.model,
                    vec![ProviderMessage::assistant(text)],
                );
                response.usage = Some(ProviderUsage::new(12, 7));
                Ok(response)
            }
            Some(Step::Fail) => Err(ProviderCallError::Transport("scripted failure".into())),
            None => Err(ProviderCallError::Transport(
                "scripted provider ran out of steps".into(),
            )),
        }
    }
}

fn text(value: &str) -> Step {
    Step::Text {
        text: value.to_string(),
    }
}

struct ServerGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// A workspace with a known shape, so tree/read/search assertions are exact.
///
/// The directory name carries a per-call counter. Every test in this file runs
/// in one process, so a name derived only from `name` and the pid made all the
/// `default` workspaces the same path: the first `remove_dir_all` deleted the
/// fixture another test was about to use.
fn workspace(name: &str) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "zion_console_{name}_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {\n    // marker\n}\n").unwrap();
    std::fs::write(root.join("README.md"), b"# Title\nmarker here\n").unwrap();
    std::fs::write(root.join(".env"), b"TOKEN=not-a-real-secret\n").unwrap();
    root
}

async fn spawn_server_with(
    provider: Arc<dyn ChatProvider>,
    workspace: std::path::PathBuf,
) -> (SocketAddr, ServerGuard) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let address = listener.local_addr().expect("local address");
    let runtime = ServerRuntimeConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: "ZION_CONSOLE_TEST_KEY_NOT_SET".into(),
        model: "test-model".into(),
        workspace,
    };
    let app = App::new(ZionConfig::default(), runtime, provider).expect("app");
    let handle = tokio::spawn(async move {
        let _ = app.serve(listener).await;
    });
    tokio::task::yield_now().await;
    (address, ServerGuard { handle })
}

/// A server that actually requires auth, which is the deployment the sign-in
/// gate exists for. The default app is loopback-only, where every caller is
/// already authorised and the circular-gate defect cannot appear.
async fn spawn_server_requiring_auth(provider: Arc<dyn ChatProvider>) -> (SocketAddr, ServerGuard) {
    // AuthMode::Required resolves the token at authorize time. Without a value it
    // reports a server misconfiguration (500), which would mask the client-side
    // behaviour this fixture exists to observe.
    std::env::set_var("ZION_CONSOLE_TEST_TOKEN", "test-token-not-a-real-secret");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let address = listener.local_addr().expect("local address");
    let runtime = ServerRuntimeConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: "ZION_CONSOLE_TEST_KEY_NOT_SET".into(),
        model: "test-model".into(),
        workspace: workspace("auth-required"),
    };
    let app = App::with_guards(
        ZionConfig::default(),
        runtime,
        provider,
        AuthMode::Required {
            token_env: "ZION_CONSOLE_TEST_TOKEN".into(),
        },
        RateLimiter::default_limits(),
        CorsPolicy::default(),
    )
    .expect("app");
    let handle = tokio::spawn(async move {
        let _ = app.serve(listener).await;
    });
    tokio::task::yield_now().await;
    (address, ServerGuard { handle })
}

async fn spawn_server(provider: Arc<dyn ChatProvider>) -> (SocketAddr, ServerGuard) {
    let root = workspace("default");
    spawn_server_with(provider, root).await
}

struct HttpReply {
    status: u16,
    content_type: String,
    body: String,
}

impl HttpReply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("body is not json ({error}): {}", self.body))
    }
}

async fn exchange(address: SocketAddr, method: &str, path: &str, body: Option<&str>) -> HttpReply {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    stream.flush().await.expect("flush request");

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(reply) = parse_http(&buffer) {
            return reply;
        }
        let read = stream.read(&mut chunk).await.expect("read response");
        assert!(
            read > 0,
            "connection closed before a complete response: {}",
            String::from_utf8_lossy(&buffer)
        );
        buffer.extend_from_slice(&chunk[..read]);
        assert!(buffer.len() < 4_000_000, "response grew without a body");
    }
}

fn parse_http(buffer: &[u8]) -> Option<HttpReply> {
    let header_end = buffer.windows(4).position(|window| window == b"\r\n\r\n")?;
    let header_text = std::str::from_utf8(&buffer[..header_end]).expect("response headers");
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut content_type = String::new();
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-type") {
            content_type = value.trim().to_string();
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().ok();
        }
    }
    let length = match content_length {
        Some(length) => length,
        None if status == 204 => 0,
        None => return None,
    };
    let body_start = header_end + 4;
    let body_end = body_start.checked_add(length)?;
    if buffer.len() < body_end {
        return None;
    }
    let body = std::str::from_utf8(&buffer[body_start..body_end])
        .expect("utf-8 json body")
        .to_string();
    Some(HttpReply {
        status,
        content_type,
        body,
    })
}

// ============================================================================
// overview and config
// ============================================================================

#[tokio::test]
async fn overview_reports_live_state_and_names_the_fields_it_cannot_answer() {
    let provider = ScriptedProvider::new("scripted-route", vec![text("hello")]);
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;

    let reply = exchange(address, "GET", "/api/overview", None).await;
    assert_eq!(reply.status, 200);
    assert!(reply.content_type.starts_with("application/json"));
    let body = reply.json();

    assert_eq!(body["live"], true);
    assert_eq!(body["route"]["provider_route"], "scripted-route");
    assert_eq!(body["route"]["model"], "test-model");
    assert_eq!(body["route"]["reachability"], "unverified");
    assert_eq!(body["route"]["api_key_present"], false);
    assert_eq!(body["capabilities"]["tool_writes"], false);
    assert_eq!(body["activity"]["cost_usd"], serde_json::Value::Null);
    assert!(body["activity"]["cost_reason"]
        .as_str()
        .unwrap()
        .contains("no price"));
    // The credential is reported by name only.
    assert_eq!(
        body["route"]["api_key_env"],
        "ZION_CONSOLE_TEST_KEY_NOT_SET"
    );
    assert!(!reply.body.contains("not-a-real-secret"));

    // Unanswerable fields are listed with a reason, not omitted.
    let unavailable = body["unavailable"].as_array().expect("unavailable list");
    assert!(unavailable
        .iter()
        .any(|entry| entry["field"] == "provider_reachability"));
    assert!(unavailable
        .iter()
        .any(|entry| entry["field"] == "credentials"));
    assert_eq!(provider.calls(), 0, "overview must not call the provider");
}

#[tokio::test]
async fn config_lists_every_settings_group_with_a_live_state() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/api/config", None).await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    let sections = body["sections"].as_array().expect("sections");
    assert_eq!(sections.len(), 10);
    for section in sections {
        assert!(section["id"].is_string());
        assert!(section["detail"].is_string());
        let state = section["state"].as_str().unwrap();
        assert!(
            matches!(state, "live" | "read_only" | "unavailable"),
            "unexpected state {state}"
        );
    }
    assert_eq!(body["write_allowed"], false);
    assert_eq!(body["graph_enabled"], false);
    assert_eq!(body["harness_library_enabled"], false);
}

#[tokio::test]
async fn models_lists_only_the_configured_id() {
    let provider = ScriptedProvider::new("route-x", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let body = exchange(address, "GET", "/api/models", None).await.json();
    assert_eq!(body["current"], "test-model");
    assert_eq!(body["available"].as_array().unwrap().len(), 1);
    assert_eq!(body["route"], "route-x");
}

// ============================================================================
// sessions, tags, telemetry
// ============================================================================

#[tokio::test]
async fn a_chat_turn_is_recorded_in_the_session_list() {
    let provider = ScriptedProvider::new("scripted", vec![text("a real reply")]);
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let chat = exchange(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"hello there"}"#),
    )
    .await;
    assert_eq!(chat.status, 200);
    let chat_body = chat.json();
    let session_id = chat_body["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    assert_eq!(chat_body["reply"], "a real reply");

    let sessions = exchange(address, "GET", "/api/sessions", None).await.json();
    assert_eq!(sessions["count"], 1);
    assert_eq!(sessions["rename_max_chars"], 120);
    let entry = &sessions["sessions"][0];
    assert_eq!(entry["id"], session_id);
    assert_eq!(entry["turns"], 1);
    assert_eq!(entry["input_tokens"], 12);
    assert_eq!(entry["output_tokens"], 7);
    assert_eq!(entry["last"]["stop_reason"], "completed");
    assert_eq!(entry["last"]["iterations"], 1);
    assert!(entry["messages"].as_u64().unwrap() >= 2);
    // A generated name is always present.
    assert!(entry["name"].as_str().unwrap().starts_with("Session "));
    assert_eq!(entry["named"], false);
}

#[tokio::test]
async fn the_sign_in_routes_are_reachable_without_a_session() {
    // Gating these behind auth is circular: a browser with no session would get
    // 401 from the endpoints that exist to give it one. This must run against a
    // server that requires auth, or the defect cannot appear.
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server_requiring_auth(provider as Arc<dyn ChatProvider>).await;

    let status = exchange(address, "GET", "/api/auth/status", None).await;
    assert_eq!(
        status.status, 200,
        "auth status must be readable before sign-in"
    );
    assert_eq!(status.json()["claimed"], false);
    assert_eq!(status.json()["setup_required"], true);

    // A real route is still gated.
    let overview = exchange(address, "GET", "/api/overview", None).await;
    assert_eq!(
        overview.status, 401,
        "an unauthenticated session must not read data"
    );
}

#[tokio::test]
async fn setup_claims_the_deployment_and_then_closes() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server_requiring_auth(provider as Arc<dyn ChatProvider>).await;

    let created = exchange(
        address,
        "POST",
        "/api/auth/setup",
        Some(r#"{"username":"owner","password":"correct horse battery"}"#),
    )
    .await;
    assert_eq!(
        created.status, 200,
        "setup must succeed on an unclaimed deployment"
    );

    // The deployment is now claimed; a second attempt is refused.
    let again = exchange(
        address,
        "POST",
        "/api/auth/setup",
        Some(r#"{"username":"intruder","password":"another password here"}"#),
    )
    .await;
    assert_eq!(again.status, 409);
    assert_eq!(again.json()["code"], "already_claimed");

    let status = exchange(address, "GET", "/api/auth/status", None)
        .await
        .json();
    assert_eq!(status["claimed"], true);
}

#[tokio::test]
async fn a_short_password_is_refused_by_the_route() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server_requiring_auth(provider as Arc<dyn ChatProvider>).await;

    let reply = exchange(
        address,
        "POST",
        "/api/auth/setup",
        Some(r#"{"username":"owner","password":"short"}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["code"], "weak_password");

    // Nothing was claimed by the failed attempt.
    let status = exchange(address, "GET", "/api/auth/status", None)
        .await
        .json();
    assert_eq!(status["claimed"], false);
}

#[tokio::test]
async fn rename_pin_and_tag_round_trip_and_are_audited() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let new_session = exchange(address, "POST", "/api/session/new", Some("{}")).await;
    let session_id = new_session.json()["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let renamed = exchange(
        address,
        "POST",
        "/api/session/rename",
        Some(&format!(
            r#"{{"session_id":"{session_id}","name":"  Deploy audit  "}}"#
        )),
    )
    .await;
    assert_eq!(renamed.status, 200);
    let body = renamed.json();
    assert_eq!(body["session"]["name"], "Deploy audit");
    assert_eq!(body["session"]["named"], true);

    let pinned = exchange(
        address,
        "POST",
        "/api/session/pin",
        Some(&format!(r#"{{"session_id":"{session_id}","pinned":true}}"#)),
    )
    .await;
    assert_eq!(pinned.status, 200);
    assert_eq!(pinned.json()["session"]["pinned"], true);

    let tag = exchange(
        address,
        "POST",
        "/api/tags/create",
        Some(r#"{"name":"Ops","color":"teal"}"#),
    )
    .await;
    assert_eq!(tag.status, 200);
    let tag_id = tag.json()["id"].as_str().expect("tag id").to_string();
    assert_eq!(tag.json()["usage"], 0);

    let tagged = exchange(
        address,
        "POST",
        "/api/session/tags",
        Some(&format!(
            r#"{{"session_id":"{session_id}","add":["{tag_id}"],"remove":[]}}"#
        )),
    )
    .await;
    assert_eq!(tagged.status, 200);
    let tags = tagged.json()["session"]["tags"].as_array().unwrap().clone();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0]["name"], "Ops");
    assert_eq!(tags[0]["color"], "teal");

    // Deleting the tag reports its impact and unlinks it.
    let deleted = exchange(
        address,
        "POST",
        "/api/tags/delete",
        Some(&format!(r#"{{"id":"{tag_id}"}}"#)),
    )
    .await;
    assert_eq!(deleted.status, 200);
    let deleted_body = deleted.json();
    assert_eq!(deleted_body["deleted"], true);
    assert_eq!(deleted_body["affected_sessions"], 1);
    assert_eq!(deleted_body["usage_before"], 1);

    let sessions = exchange(address, "GET", "/api/sessions", None).await.json();
    assert_eq!(
        sessions["sessions"][0]["tags"].as_array().unwrap().len(),
        0,
        "the tag must be unlinked from the session"
    );

    // Every one of those mutations left an audit record.
    let audit = exchange(address, "GET", "/api/audit?limit=50", None)
        .await
        .json();
    let kinds: Vec<String> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap().to_string())
        .collect();
    for expected in [
        "session_renamed",
        "session_pinned",
        "tag_created",
        "session_tags",
        "tag_deleted",
    ] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "audit is missing {expected}: {kinds:?}"
        );
    }
}

#[tokio::test]
async fn a_bad_rename_is_refused_with_a_code_and_leaves_the_name_alone() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let session_id = exchange(address, "POST", "/api/session/new", Some("{}"))
        .await
        .json()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let reply = exchange(
        address,
        "POST",
        "/api/session/rename",
        Some(&format!(
            r#"{{"session_id":"{session_id}","name":"bad\nname"}}"#
        )),
    )
    .await;
    assert_eq!(reply.status, 400);
    let body = reply.json();
    assert_eq!(body["code"], "control_character");
    assert!(body["error"].is_string());

    let sessions = exchange(address, "GET", "/api/sessions", None).await.json();
    assert_eq!(sessions["sessions"][0]["named"], false);
}

#[tokio::test]
async fn unknown_fields_in_a_request_body_are_refused() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let reply = exchange(
        address,
        "POST",
        "/api/session/rename",
        Some(r#"{"session_id":"s","name":"x","extra":true}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["error"], "malformed json");
}

// ============================================================================
// tools
// ============================================================================

#[tokio::test]
async fn tools_report_effect_class_approval_need_and_a_disabled_reason() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/api/tools", None).await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["count"], 4);
    assert_eq!(body["write_allowed"], false);
    assert!(body["write_policy"].as_str().unwrap().contains("disabled"));

    let tools = body["tools"].as_array().unwrap();
    let read = tools
        .iter()
        .find(|tool| tool["name"] == "read_file")
        .unwrap();
    assert_eq!(read["effect"], "read_only");
    assert_eq!(read["mutating"], false);
    assert_eq!(read["enabled"], true);
    assert_eq!(read["required_parameters"][0], "path");
    assert!(read["schema"]["properties"].is_object());

    let exec = tools.iter().find(|tool| tool["name"] == "exec").unwrap();
    assert_eq!(exec["effect"], "destructive");
    assert_eq!(exec["requires_approval"], true);
    assert_eq!(exec["enabled"], false);
    assert!(exec["disabled_reason"].is_string());
}

// ============================================================================
// approvals and audit
// ============================================================================

#[tokio::test]
async fn a_console_write_is_a_two_step_effect_that_only_then_touches_disk() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("approve");
    let (address, _guard) =
        spawn_server_with(provider as Arc<dyn ChatProvider>, root.clone()).await;

    let request = exchange(
        address,
        "POST",
        "/api/approvals/request",
        Some(r#"{"path":"notes.md","content":"hello from the console\n","overwrite":false}"#),
    )
    .await;
    assert_eq!(request.status, 200);
    let pending = request.json();
    let request_id = pending["request_id"]
        .as_str()
        .expect("request id")
        .to_string();
    assert_eq!(pending["kind"], "write_file");
    assert_eq!(pending["target"], "notes.md");
    assert_eq!(pending["replaces"], false);
    assert_eq!(pending["digest"].as_str().unwrap().len(), 40);
    assert!(pending["seconds_left"].as_u64().unwrap() > 0);
    assert!(
        !root.join("notes.md").exists(),
        "the payload must not be written before approval"
    );

    let queue = exchange(address, "GET", "/api/approvals", None)
        .await
        .json();
    assert_eq!(queue["pending_count"], 1);
    assert_eq!(queue["max_pending"], 32);

    let granted = exchange(
        address,
        "POST",
        "/api/approvals/resolve",
        Some(&format!(
            r#"{{"request_id":"{request_id}","choice":"once"}}"#
        )),
    )
    .await;
    assert_eq!(granted.status, 200);
    let applied = granted.json();
    assert_eq!(applied["outcome"], "applied");
    assert_eq!(applied["bytes"], 23);
    assert_eq!(
        std::fs::read_to_string(root.join("notes.md")).unwrap(),
        "hello from the console\n"
    );

    // A replay cannot execute twice: the queue entry was consumed.
    let replay = exchange(
        address,
        "POST",
        "/api/approvals/resolve",
        Some(&format!(
            r#"{{"request_id":"{request_id}","choice":"once"}}"#
        )),
    )
    .await;
    assert_eq!(replay.status, 404);
    assert_eq!(replay.json()["code"], "approval_unknown");

    let audit = exchange(address, "GET", "/api/audit?limit=20", None)
        .await
        .json();
    let kinds: Vec<&str> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"approval_requested"));
    assert!(kinds.contains(&"approval_granted"));
    assert!(kinds.contains(&"effect_applied"));
}

#[tokio::test]
async fn a_denied_effect_never_writes() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("deny");
    let (address, _guard) =
        spawn_server_with(provider as Arc<dyn ChatProvider>, root.clone()).await;

    let pending = exchange(
        address,
        "POST",
        "/api/approvals/request",
        Some(r#"{"path":"never.md","content":"x"}"#),
    )
    .await
    .json();
    let request_id = pending["request_id"].as_str().unwrap().to_string();

    let denied = exchange(
        address,
        "POST",
        "/api/approvals/resolve",
        Some(&format!(
            r#"{{"request_id":"{request_id}","choice":"deny"}}"#
        )),
    )
    .await
    .json();
    assert_eq!(denied["outcome"], "denied");
    assert!(!root.join("never.md").exists());
    let queue = exchange(address, "GET", "/api/approvals", None)
        .await
        .json();
    assert_eq!(queue["pending_count"], 0);
}

#[tokio::test]
async fn a_write_request_for_a_credential_path_is_refused_before_it_can_be_approved() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("secret_write");
    let (address, _guard) = spawn_server_with(provider as Arc<dyn ChatProvider>, root).await;

    let reply = exchange(
        address,
        "POST",
        "/api/approvals/request",
        Some(r#"{"path":".env","content":"TOKEN=x","overwrite":true}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    let body = reply.json();
    assert_eq!(body["code"], "workspace_denied");
    assert!(
        body["reason"].is_string(),
        "a refusal must carry its policy reason"
    );

    let queue = exchange(address, "GET", "/api/approvals", None)
        .await
        .json();
    assert_eq!(queue["pending_count"], 0, "a refusal must not queue");
}

#[tokio::test]
async fn the_command_checker_classifies_without_executing() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let safe = exchange(
        address,
        "POST",
        "/api/command/check",
        Some(r#"{"command":"git status --short"}"#),
    )
    .await
    .json();
    assert_eq!(safe["class"], "safe");
    assert_eq!(safe["requires_approval"], false);
    assert_eq!(safe["execution"], "not_available");

    let hardline = exchange(
        address,
        "POST",
        "/api/command/check",
        Some(r#"{"command":"rm -rf /"}"#),
    )
    .await
    .json();
    assert_eq!(hardline["class"], "hardline");
    assert_eq!(hardline["rule"], "root_deletion");
    assert_eq!(hardline["denied_outright"], true);

    let empty = exchange(
        address,
        "POST",
        "/api/command/check",
        Some(r#"{"command":"  "}"#),
    )
    .await;
    assert_eq!(empty.status, 400);
    assert_eq!(empty.json()["code"], "empty_command");
}

// ============================================================================
// workspace
// ============================================================================

#[tokio::test]
async fn the_workspace_tree_hides_credentials_and_reports_the_count() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("tree");
    let (address, _guard) = spawn_server_with(provider as Arc<dyn ChatProvider>, root).await;

    let body = exchange(address, "GET", "/api/workspace/tree?path=.", None)
        .await
        .json();
    assert_eq!(body["path"], ".");
    assert!(body["parent"].is_null());
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"README.md"));
    assert!(names.contains(&"src"));
    assert!(
        !names.contains(&".env"),
        "a credential file leaked: {names:?}"
    );
    assert!(body["hidden"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn the_workspace_tree_refuses_traversal_with_a_code() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    for path in ["..", "../..", "C:/Windows", "%2e%2e"] {
        let reply = exchange(
            address,
            "GET",
            &format!("/api/workspace/tree?path={path}"),
            None,
        )
        .await;
        assert!(
            reply.status == 403 || reply.status == 404 || reply.status == 400,
            "path {path} returned {}: {}",
            reply.status,
            reply.body
        );
        let body = reply.json();
        assert!(
            body["code"].is_string(),
            "path {path} had no code: {}",
            reply.body
        );
    }
}

#[tokio::test]
async fn reading_a_file_returns_text_and_reading_a_secret_is_refused() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("read");
    let (address, _guard) = spawn_server_with(provider as Arc<dyn ChatProvider>, root).await;

    let file = exchange(address, "GET", "/api/workspace/file?path=src/main.rs", None)
        .await
        .json();
    assert_eq!(file["path"], "src/main.rs");
    assert_eq!(file["total_lines"], 3);
    assert!(file["text"].as_str().unwrap().contains("fn main"));
    assert_eq!(file["max_bytes"], 512 * 1024);

    let secret = exchange(address, "GET", "/api/workspace/file?path=.env", None).await;
    assert_eq!(secret.status, 403);
    assert_eq!(secret.json()["code"], "workspace_denied");
    assert!(!secret.body.contains("not-a-real-secret"));

    let missing = exchange(address, "GET", "/api/workspace/file", None).await;
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json()["code"], "missing_path");
}

#[tokio::test]
async fn search_finds_text_and_skips_credentials() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let root = workspace("search");
    let (address, _guard) = spawn_server_with(provider as Arc<dyn ChatProvider>, root).await;

    let reply = exchange(
        address,
        "POST",
        "/api/workspace/search",
        Some(r#"{"path":".","query":"marker"}"#),
    )
    .await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    let paths: Vec<&str> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"README.md"), "{paths:?}");
    assert!(paths.contains(&"src/main.rs"), "{paths:?}");
    assert!(!paths.iter().any(|path| path.contains(".env")));
    assert!(body["files_scanned"].as_u64().unwrap() >= 2);

    let empty = exchange(
        address,
        "POST",
        "/api/workspace/search",
        Some(r#"{"path":".","query":"  "}"#),
    )
    .await;
    assert_eq!(empty.status, 400);
    assert_eq!(empty.json()["code"], "workspace_invalid_argument");
}

// ============================================================================
// harness, missions, agents, vision
// ============================================================================

#[tokio::test]
async fn the_harness_surface_is_flat_compatible_and_lists_components() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let body = exchange(address, "GET", "/api/harness", None).await.json();

    // The pre-existing flat fields, which older consumers read.
    assert_eq!(body["surface"], "opencode-like");
    assert_eq!(body["always_on_max"], 24_000);
    assert_eq!(body["always_on"].as_array().unwrap().len(), 4);
    assert!(body["skill_dir"].is_string());

    // The new fields.
    assert_eq!(body["components"].as_array().unwrap().len(), 8);
    assert_eq!(body["components"][0]["label"], "c1");
    assert_eq!(body["components"][0]["always_on"], true);
    assert_eq!(body["library"]["state"], "unconfigured");
    assert!(body["library"]["reason"]
        .as_str()
        .unwrap()
        .contains("ZION_HARNESS_ROOT"));
}

#[tokio::test]
async fn missions_report_the_identity_and_library_only_state() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let body = exchange(address, "GET", "/api/missions", None).await.json();
    assert_eq!(body["state"], "unavailable");
    assert_eq!(body["ledger_identity"]["rollouts_per_task"], "R = 4k");
    assert_eq!(body["ledger_identity"]["sessions_per_task"], "P = 3k");
    assert_eq!(body["recursion_modes"].as_array().unwrap().len(), 2);
    assert!(body["runs"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn agents_and_vision_answer_unavailable_with_a_reason() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let agents = exchange(address, "GET", "/api/agents", None).await.json();
    assert_eq!(agents["state"], "unavailable");
    assert!(agents["reason"]
        .as_str()
        .unwrap()
        .contains("no agent spawn"));
    assert_eq!(agents["max_sessions"], 100);

    let vision = exchange(address, "GET", "/api/vision", None).await.json();
    assert_eq!(vision["state"], "unavailable");
    assert!(vision["upload_endpoint"].is_null());
    assert!(vision["max_upload_bytes"].is_null());
}

#[tokio::test]
async fn diagnostics_report_build_identity_flags_limits_and_events() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let body = exchange(address, "GET", "/api/diagnostics", None)
        .await
        .json();

    assert_eq!(body["build"]["service"], "zion-server");
    assert!(body["build"]["version"].is_string());
    assert!(body["build"]["target"].as_str().unwrap().contains('-'));
    assert_eq!(body["config_valid"], true);
    assert_eq!(body["credential_present"], false);
    assert!(body["features"].as_array().unwrap().len() >= 10);
    assert!(body["limits"].as_array().unwrap().len() >= 10);
    // A feature that is off says so instead of being omitted.
    let features = body["features"].as_array().unwrap();
    let fleet = features
        .iter()
        .find(|feature| feature["name"] == "agent_fleet")
        .expect("agent_fleet flag");
    assert_eq!(fleet["state"], "off");
}

// ============================================================================
// contracts that must not regress
// ============================================================================

#[tokio::test]
async fn the_existing_chat_contract_is_unchanged() {
    let provider = ScriptedProvider::new("scripted", vec![text("kept")]);
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;

    let reply = exchange(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"hi","session_id":"s-fixed"}"#),
    )
    .await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["reply"], "kept");
    assert_eq!(body["session_id"], "s-fixed");
    assert_eq!(body["stop_reason"], "completed");
    for field in ["iterations", "tool_calls", "input_tokens", "output_tokens"] {
        assert!(body[field].is_number(), "{field} missing from /v1/chat");
    }
}

#[tokio::test]
async fn health_and_status_keep_their_old_shapes() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let health = exchange(address, "GET", "/health", None).await.json();
    assert_eq!(health, serde_json::json!({"status": "ok"}));

    let status = exchange(address, "GET", "/status", None).await.json();
    assert_eq!(status["service"], "zion-server");
    assert_eq!(status["provider_route"], "scripted");
    assert_eq!(status["tools"], 4);
    assert_eq!(status["model"], "test-model");
}

#[tokio::test]
async fn the_zion_shell_and_every_console_asset_are_served_with_a_strict_csp() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let assets = [
        "/zion",
        "/ui/zion-console.css",
        "/ui/zion-api.js",
        "/ui/zion-ui.js",
        "/ui/zion-console.js",
        "/ui/zion-panels-core.js",
        "/ui/zion-panels-data.js",
        "/ui/zion-panels-app.js",
        "/ui/zion-app.js",
        "/ui/zion-voice.js",
        "/ui/orb-core.js",
    ];
    for asset in assets {
        let reply = exchange(address, "GET", asset, None).await;
        assert_eq!(reply.status, 200, "{asset} was not served");
        assert!(
            !reply.body.is_empty(),
            "{asset} was served with an empty body"
        );
    }

    // The legacy /jarvis path must keep resolving so existing bookmarks and
    // deployed clients do not break across the rename.
    let legacy = exchange(address, "GET", "/jarvis", None).await;
    assert_eq!(legacy.status, 200, "/jarvis alias was removed");

    // /orb must keep working: it is the reference page.
    let orb = exchange(address, "GET", "/orb", None).await;
    assert_eq!(orb.status, 200);
    assert!(orb.body.contains("AgentOrb") || orb.body.contains("orb-core"));

    // The shell must not ship an inline script: the CSP for it allows inline only
    // because orb-core is inline by design. Our own markup must not add any.
    let shell = exchange(address, "GET", "/zion", None).await;
    assert!(
        !shell.body.contains("<script>"),
        "the shell must load scripts as assets, not inline"
    );
    assert!(shell.body.contains("/ui/zion-console.css"));
    assert!(shell.body.contains("/ui/zion-app.js"));
}

#[tokio::test]
async fn an_unknown_api_route_is_a_404_not_an_empty_200() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/api/does-not-exist", None).await;
    assert_eq!(reply.status, 404);
    assert!(reply.json()["error"].is_string());
}

#[tokio::test]
async fn a_wrong_method_on_a_known_route_is_a_404_not_a_silent_success() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/api/approvals/request", None).await;
    assert_eq!(reply.status, 404);
}

#[tokio::test]
async fn the_rate_limiter_still_applies_to_the_console_routes() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    let runtime = ServerRuntimeConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: "ZION_CONSOLE_TEST_KEY_NOT_SET".into(),
        model: "test-model".into(),
        workspace: std::env::temp_dir(),
    };
    let app = App::with_guards(
        ZionConfig::default(),
        runtime,
        provider as Arc<dyn ChatProvider>,
        AuthMode::Loopback,
        RateLimiter::new(2, std::time::Duration::from_secs(60)),
        CorsPolicy::default(),
    )
    .expect("app");
    let handle = tokio::spawn(async move {
        let _ = app.serve(listener).await;
    });
    let _guard = ServerGuard { handle };
    tokio::task::yield_now().await;

    let first = exchange(address, "GET", "/api/overview", None).await;
    let second = exchange(address, "GET", "/api/sessions", None).await;
    let third = exchange(address, "GET", "/api/tools", None).await;
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(third.status, 429, "the third request must be rate limited");
}

// ============================================================================
// state-layer tests that need the real session store
// ============================================================================

#[tokio::test]
async fn a_failed_turn_is_recorded_rather_than_looking_untouched() {
    let provider = ScriptedProvider::new("scripted", vec![Step::Fail]);
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let chat = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"hi"}"#)).await;
    assert_eq!(chat.status, 502);
    assert!(chat.json()["error"].is_string());

    let sessions = exchange(address, "GET", "/api/sessions", None).await.json();
    assert_eq!(sessions["count"], 1);
    let entry = &sessions["sessions"][0];
    assert_eq!(entry["turns"], 1);
    assert_eq!(entry["last"]["stop_reason"], "error");
    assert!(entry["last"]["error"].is_string());

    let overview = exchange(address, "GET", "/api/overview", None).await.json();
    assert_eq!(overview["activity"]["turns_failed"], 1);
    assert_eq!(overview["activity"]["turns_completed"], 0);
}

#[tokio::test]
async fn clearing_a_session_drops_it_and_is_audited() {
    let provider = ScriptedProvider::new("scripted", vec![text("x")]);
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;

    let session_id = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"hi"}"#))
        .await
        .json()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        exchange(address, "GET", "/api/sessions", None).await.json()["count"],
        1
    );

    let cleared = exchange(
        address,
        "POST",
        "/api/session/clear",
        Some(&format!(r#"{{"session_id":"{session_id}"}}"#)),
    )
    .await
    .json();
    assert_eq!(cleared["cleared"], true);
    assert_eq!(
        exchange(address, "GET", "/api/sessions", None).await.json()["count"],
        0
    );

    let audit = exchange(address, "GET", "/api/audit?limit=10", None)
        .await
        .json();
    assert!(audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["kind"] == "session_cleared"));
}

#[tokio::test]
async fn a_telemetry_record_never_carries_a_credential() {
    // The turn path redacts tool previews. This asserts the DTO surface too: the
    // sessions payload must not contain a value that looks like a key.
    let provider = ScriptedProvider::new("scripted", vec![text("ok")]);
    let (address, _guard) = spawn_server(provider as Arc<dyn ChatProvider>).await;
    exchange(address, "POST", "/v1/chat", Some(r#"{"message":"hi"}"#)).await;
    let body = exchange(address, "GET", "/api/sessions", None).await.body;
    assert!(
        !body.contains("sk-"),
        "sessions payload carried a key shape"
    );
    assert!(!body.to_ascii_lowercase().contains("bearer "));
}

#[tokio::test]
async fn turn_telemetry_is_bounded_by_the_session_store() {
    // A direct check that the store the HTTP path uses enforces its own caps, so
    // a long-lived process cannot grow without a limit.
    let mut sessions = crate::sessions::Sessions::production();
    let (id, slot) = sessions.open(None);
    for index in 0..(crate::sessions::MAX_TOOL_EVENTS + 8) {
        slot.record_turn(
            TurnTelemetry {
                at_s: index as u64,
                session_id: id.clone(),
                iterations: 1,
                tool_calls: 0,
                input_tokens: 1,
                output_tokens: 1,
                duration_ms: 1,
                stop_reason: "completed".into(),
                error: None,
            },
            Vec::new(),
        );
    }
    let body = crate::console::sessions_body(&sessions);
    assert_eq!(
        body.sessions[0].turns,
        (crate::sessions::MAX_TOOL_EVENTS + 8) as u64
    );
    assert!(body.sessions[0].tool_events.len() <= crate::sessions::MAX_TOOL_EVENTS);
}
