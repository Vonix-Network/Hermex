//! Wire-level witnesses for the ACP stdio adapter.
//!
//! Every test drives a real adapter over an in-process channel pipe: the adapter loop runs on a
//! thread, the test writes newline-delimited JSON-RPC and asserts the lines that come back. No
//! subprocess, socket, or editor is involved. The provider is a scripted in-process fake.

use hermes_agent_rs::acp::{channel_pair, AcpAdapter, AcpConfig, AcpError, AcpPeer};
use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::{
    CompletionMode, CompletionResponse, Provider, ProviderError, ProviderMessage,
    ProviderMessageRole, ProviderResponse, ProviderRoute, ProviderToolCall,
    ProviderToolCallingRequest, Usage,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const RECV: Duration = Duration::from_secs(30);
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "hermes-rs-acp-{label}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

fn profile_home(root: &Path) -> ProfileHome {
    ProfileHome {
        root: root.to_owned(),
        home: root.to_owned(),
        name: "default".into(),
    }
}

fn route() -> ProviderRoute {
    ProviderRoute {
        provider: "mock".into(),
        model: "mock-model".into(),
        base_url: None,
    }
}

// ── Scripted provider ───────────────────────────────────────────────────────

struct FakeInner {
    script: Mutex<VecDeque<ProviderResponse>>,
    seen: Mutex<Vec<Vec<ProviderMessage>>>,
    delay: Duration,
    started: Option<std::sync::mpsc::Sender<()>>,
}

#[derive(Clone)]
struct FakeProvider {
    inner: Arc<FakeInner>,
}

impl FakeProvider {
    fn new(script: Vec<ProviderResponse>) -> Self {
        Self::delayed(script, Duration::ZERO)
    }

    fn delayed(script: Vec<ProviderResponse>, delay: Duration) -> Self {
        Self {
            inner: Arc::new(FakeInner {
                script: Mutex::new(script.into()),
                seen: Mutex::new(Vec::new()),
                delay,
                started: None,
            }),
        }
    }

    /// A provider that reports the first time the agent actually calls it. The cancel test
    /// uses it to send `session/cancel` only after the turn's cancel token is registered.
    fn watched(script: Vec<ProviderResponse>, delay: Duration) -> (Self, Receiver<()>) {
        let (sender, receiver) = channel();
        let inner = FakeInner {
            script: Mutex::new(script.into()),
            seen: Mutex::new(Vec::new()),
            delay,
            started: Some(sender),
        };
        (
            Self {
                inner: Arc::new(inner),
            },
            receiver,
        )
    }

    fn seen(&self) -> Vec<Vec<ProviderMessage>> {
        self.inner.seen.lock().unwrap().clone()
    }
}

impl Provider for FakeProvider {
    fn complete(
        &self,
        _request: &hermes_agent_rs::provider::CompletionRequest<'_>,
    ) -> Result<CompletionResponse, AppError> {
        Err(AppError::Provider(
            "fake provider has no text-only path".into(),
        ))
    }

    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        self.inner
            .seen
            .lock()
            .unwrap()
            .push(request.messages.to_vec());
        if let Some(started) = &self.inner.started {
            let _ = started.send(());
        }
        if !self.inner.delay.is_zero() {
            thread::sleep(self.inner.delay);
        }
        self.inner
            .script
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::from(AppError::Provider("fake script exhausted".into())))
    }
}

fn text_response(text: &str) -> ProviderResponse {
    ProviderResponse {
        content: text.to_owned(),
        mode: CompletionMode::NonStreaming,
        finish_reason: Some("stop".into()),
        tool_calls: Vec::new(),
        usage: Usage::default(),
    }
}

fn tool_response(calls: Vec<ProviderToolCall>) -> ProviderResponse {
    ProviderResponse {
        content: String::new(),
        mode: CompletionMode::NonStreaming,
        finish_reason: Some("tool_calls".into()),
        tool_calls: calls,
        usage: Usage::default(),
    }
}

fn write_file_call(id: &str, path: &str, content: &str) -> ProviderToolCall {
    ProviderToolCall::new(
        id,
        "write_file",
        json!({"path": path, "content": content}).to_string(),
    )
}

// ── Test client ─────────────────────────────────────────────────────────────

struct Client {
    peer: AcpPeer,
    next: u64,
    log: Vec<String>,
    server_error: Arc<Mutex<Option<String>>>,
}

impl Client {
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        self.peer
            .send(&json!({
                "jsonrpc": "2.0",
                "id": self.next,
                "method": method,
                "params": params,
            }))
            .unwrap();
        self.next
    }

    fn recv(&mut self) -> Value {
        let line = self.peer.recv_line(RECV).unwrap_or_else(|| {
            panic!(
                "adapter produced no line; server_error={:?}; log={:#?}",
                self.server_error.lock().unwrap(),
                self.log
            )
        });
        self.log.push(line.clone());
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("adapter wrote invalid JSON: {error}: {line}"))
    }

    fn result(&mut self, id: u64) -> Value {
        loop {
            let message = self.recv();
            if message.get("method").is_none()
                && message.get("id").and_then(Value::as_u64) == Some(id)
            {
                if let Some(error) = message.get("error") {
                    panic!("unexpected protocol error: {error}");
                }
                return message.get("result").cloned().unwrap_or(Value::Null);
            }
        }
    }

    fn error(&mut self, id: u64) -> Value {
        loop {
            let message = self.recv();
            if message.get("method").is_none()
                && message.get("id").and_then(Value::as_u64) == Some(id)
            {
                return message
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| panic!("expected an error, got {message}"));
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        self.result(id)
    }

    fn initialize(&mut self, version: u64) -> Value {
        self.call(
            "initialize",
            json!({
                "protocolVersion": version,
                "clientCapabilities": {
                    "elicitation": {"form": {}},
                    "promptCapabilities": {"image": true},
                },
            }),
        )
    }

    fn new_session(&mut self, cwd: Option<&Path>) -> String {
        let mut params = json!({});
        if let Some(cwd) = cwd {
            params["cwd"] = Value::String(cwd.display().to_string());
        }
        let result = self.call("session/new", params);
        result
            .get("sessionId")
            .and_then(Value::as_str)
            .expect("session/new returned no sessionId")
            .to_owned()
    }
}

// ── Harness ─────────────────────────────────────────────────────────────────

struct Harness {
    client: Client,
    server: Option<JoinHandle<Result<(), AcpError>>>,
    home: ProfileHome,
    provider: FakeProvider,
}

impl Harness {
    fn start(label: &str, provider: FakeProvider, config: AcpConfig) -> Self {
        Self::start_at(temp_root(label), provider, config)
    }

    fn start_at(root: PathBuf, provider: FakeProvider, config: AcpConfig) -> Self {
        let home = profile_home(&root);
        let (peer, reader, writer) = channel_pair();
        let mut adapter = AcpAdapter::new(home.clone(), route(), config)
            .expect("build adapter")
            .with_provider(Box::new(provider.clone()));
        let server_error = Arc::new(Mutex::new(None));
        let recorded = server_error.clone();
        let server = thread::spawn(move || {
            let result = adapter.serve(reader, writer);
            if let Err(error) = &result {
                *recorded.lock().unwrap() = Some(error.to_string());
            }
            result
        });
        Self {
            client: Client {
                peer,
                next: 0,
                log: Vec::new(),
                server_error,
            },
            server: Some(server),
            home,
            provider,
        }
    }

    fn store(&self) -> SessionStore {
        SessionStore::open(&self.home).unwrap()
    }

    fn shutdown(mut self) {
        if self.server.is_some() {
            let id = self.client.send_request("shutdown", json!({}));
            let _ = self.client.result(id);
        }
        self.join();
    }

    fn join(mut self) {
        if let Some(server) = self.server.take() {
            server.join().unwrap().unwrap();
        }
    }
}

fn tool_messages(messages: &[ProviderMessage]) -> Vec<&ProviderMessage> {
    messages
        .iter()
        .filter(|message| message.role == ProviderMessageRole::Tool)
        .collect()
}

fn update_of(message: &Value) -> Option<&Value> {
    if message.get("method").and_then(Value::as_str) == Some("session/update") {
        message
            .get("params")
            .and_then(|params| params.get("update"))
    } else {
        None
    }
}

// ── Lifecycle and auth ──────────────────────────────────────────────────────

#[test]
fn initialize_is_single_shot_and_versioned() {
    let mut harness = Harness::start(
        "lifecycle",
        FakeProvider::new(Vec::new()),
        AcpConfig::default(),
    );
    let mismatch = {
        let id = harness
            .client
            .send_request("initialize", json!({"protocolVersion": 2}));
        harness.client.error(id)
    };
    assert_eq!(mismatch["code"], json!(-32002));
    assert_eq!(mismatch["data"]["kind"], json!("protocol_version_mismatch"));
    assert_eq!(mismatch["data"]["expected"], json!(1));
    assert_eq!(mismatch["data"]["received"], json!(2));

    let initialized = harness.client.initialize(1);
    assert_eq!(initialized["protocolVersion"], json!(1));
    assert_eq!(initialized["agentInfo"]["name"], json!("hermes-agent"));
    assert_eq!(initialized["agentCapabilities"]["loadSession"], json!(true));
    assert_eq!(
        initialized["agentCapabilities"]["promptCapabilities"]["image"],
        json!(true)
    );

    let duplicate = {
        let id = harness
            .client
            .send_request("initialize", json!({"protocolVersion": 1}));
        harness.client.error(id)
    };
    assert_eq!(duplicate["code"], json!(-32003));
    assert_eq!(duplicate["data"]["kind"], json!("already_initialized"));

    let shutdown = {
        let id = harness.client.send_request("shutdown", json!({}));
        harness.client.result(id)
    };
    assert_eq!(shutdown, Value::Null);
    harness.join();
}

#[test]
fn requests_before_initialize_are_refused() {
    let mut harness = Harness::start(
        "preinit",
        FakeProvider::new(Vec::new()),
        AcpConfig::default(),
    );
    let id = harness.client.send_request("session/new", json!({}));
    let error = harness.client.error(id);
    assert_eq!(error["code"], json!(-32600));
    assert_eq!(error["data"]["kind"], json!("invalid_request"));
    harness.client.initialize(1);
    harness.shutdown();
}

#[test]
fn authenticate_checks_the_configured_token_without_echoing_it() {
    let token = "acp-secret-token-value";
    let config = AcpConfig {
        token: Some(token.to_owned()),
        ..AcpConfig::default()
    };
    let mut harness = Harness::start("auth", FakeProvider::new(Vec::new()), config);
    let initialized = harness.client.initialize(1);
    let methods = initialized["authMethods"].as_array().unwrap();
    assert_eq!(methods[0]["id"], json!("token"));

    let wrong = {
        let id = harness.client.send_request(
            "authenticate",
            json!({"methodId": "token", "token": "not-the-token"}),
        );
        harness.client.error(id)
    };
    assert_eq!(wrong["code"], json!(-32001));
    assert_eq!(wrong["data"]["kind"], json!("unauthorized"));

    let accepted = harness
        .client
        .call("authenticate", json!({"methodId": "token", "token": token}));
    assert_eq!(accepted["authenticated"], json!(true));

    let unknown = {
        let id = harness.client.send_request(
            "authenticate",
            json!({"methodId": "terminal", "token": token}),
        );
        harness.client.error(id)
    };
    assert_eq!(unknown["code"], json!(-32001));

    assert!(
        harness.client.log.iter().all(|line| !line.contains(token)),
        "the configured token appeared on the wire: {:#?}",
        harness.client.log
    );
    harness.shutdown();
}

// ── Sessions and content ────────────────────────────────────────────────────

#[test]
fn session_prompt_streams_updates_and_persists_history() {
    let provider = FakeProvider::new(vec![text_response("hello from hermes")]);
    let mut harness = Harness::start("prompt", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let id = harness.client.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let mut chunks = Vec::new();
    let result = loop {
        let message = harness.client.recv();
        if let Some(update) = update_of(&message) {
            chunks.push(update.clone());
            continue;
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message.get("result").cloned().unwrap();
        }
    };
    assert_eq!(result["stopReason"], json!("end_turn"));
    assert!(chunks.iter().any(|chunk| {
        chunk["sessionUpdate"] == json!("agent_message_chunk")
            && chunk["content"]["text"] == json!("hello from hermes")
    }));

    let messages = harness.store().read_messages(&session).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].content, "hi");
    assert_eq!(messages[1].role, "assistant");
    assert_eq!(messages[1].content, "hello from hermes");

    harness.shutdown();
}

#[test]
fn image_prompts_are_translated_and_bad_blocks_are_refused() {
    let provider = FakeProvider::new(vec![text_response("seen")]);
    let mut harness = Harness::start("content", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let result = harness.client.call(
        "session/prompt",
        json!({
            "sessionId": session,
            "prompt": [
                {"type": "text", "text": "what is this"},
                {"type": "image", "mimeType": "image/png", "data": "UE5HREFUQQ=="},
            ],
        }),
    );
    assert_eq!(result["stopReason"], json!("end_turn"));
    let seen = harness.provider.seen();
    let user = seen
        .first()
        .and_then(|messages| messages.first())
        .expect("provider saw no user message");
    assert!(user.content.contains("what is this"));
    assert!(user
        .content
        .contains("[Attached image: image/png, 7 bytes]"));
    assert!(user.content.contains("data:image/png;base64,UE5HREFUQQ=="));

    let invalid = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "image", "mimeType": "image/png", "data": "@@@not-base64"}],
            }),
        );
        harness.client.error(id)
    };
    assert_eq!(invalid["code"], json!(-32602));
    assert_eq!(invalid["data"]["kind"], json!("invalid_image"));

    let unsupported = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}],
            }),
        );
        harness.client.error(id)
    };
    assert_eq!(unsupported["code"], json!(-32602));
    assert_eq!(
        unsupported["data"]["kind"],
        json!("unsupported_content_block")
    );
    assert_eq!(unsupported["data"]["blockType"], json!("audio"));

    harness.shutdown();
}

#[test]
fn tool_call_blocks_in_prompts_are_rendered_for_the_provider() {
    let provider = FakeProvider::new(vec![text_response("ok")]);
    let mut harness = Harness::start("tool-block", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let result = harness.client.call(
        "session/prompt",
        json!({
            "sessionId": session,
            "prompt": [
                {"type": "text", "text": "review this call"},
                {
                    "type": "tool_call",
                    "toolCallId": "call_lookup",
                    "title": "lookup",
                    "status": "completed",
                    "content": [{"type": "text", "text": "result body"}],
                },
            ],
        }),
    );
    assert_eq!(result["stopReason"], json!("end_turn"));
    let seen = harness.provider.seen();
    let user = &seen[0][0];
    assert!(user
        .content
        .contains("[Tool call call_lookup: lookup (completed)]"));
    assert!(user.content.contains("result body"));
    harness.shutdown();
}

#[test]
fn load_replays_durable_history_as_content_blocks_after_restart() {
    let root = temp_root("replay");
    let first = FakeProvider::new(vec![
        tool_response(vec![ProviderToolCall::new(
            "call_echo",
            "port_probe_echo",
            r#"{"message":"hi"}"#,
        )]),
        text_response("stored"),
    ]);
    let mut one = Harness::start_at(root.clone(), first, AcpConfig::default());
    one.client.initialize(1);
    let session = one.client.new_session(None);
    let result = one.client.call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "remember me"}]}),
    );
    assert_eq!(result["stopReason"], json!("end_turn"));
    one.shutdown();

    let mut two = Harness::start_at(root, FakeProvider::new(Vec::new()), AcpConfig::default());
    two.client.initialize(1);
    let id = two
        .client
        .send_request("session/load", json!({"sessionId": session}));
    let mut updates = Vec::new();
    let response = loop {
        let message = two.client.recv();
        if let Some(update) = update_of(&message) {
            updates.push(update.clone());
            continue;
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message.get("result").cloned().unwrap();
        }
    };
    assert_eq!(response["modes"]["currentModeId"], json!("default"));
    let kinds: Vec<&str> = updates
        .iter()
        .filter_map(|update| update["sessionUpdate"].as_str())
        .collect();
    assert!(kinds.contains(&"user_message_chunk"), "{kinds:?}");
    assert!(kinds.contains(&"agent_message_chunk"), "{kinds:?}");
    assert!(kinds.contains(&"tool_call"), "{kinds:?}");
    assert!(kinds.contains(&"tool_call_update"), "{kinds:?}");
    assert!(updates.iter().any(|update| {
        update["sessionUpdate"] == json!("user_message_chunk")
            && update["content"]["text"] == json!("remember me")
    }));
    assert!(updates.iter().any(|update| {
        update["sessionUpdate"] == json!("agent_message_chunk")
            && update["content"]["text"] == json!("stored")
    }));

    two.shutdown();
}

#[test]
fn available_commands_lists_the_production_registry_read_only() {
    let mut harness = Harness::start(
        "commands",
        FakeProvider::new(Vec::new()),
        AcpConfig::default(),
    );
    harness.client.initialize(1);
    let listing = harness.client.call("session/available_commands", json!({}));
    let tools = listing["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"write_file"), "{names:?}");
    assert!(names.contains(&"clarify"), "{names:?}");
    assert!(names.contains(&"terminal"), "{names:?}");
    let commands: Vec<&str> = listing["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert_eq!(commands, vec!["plan", "default", "yolo"]);
    harness.shutdown();
}

// ── Permissions and edits ───────────────────────────────────────────────────

#[test]
fn permission_asks_surface_edit_diffs_and_allow_or_deny_controls_dispatch() {
    let workspace = temp_root("permission-workspace");
    let provider = FakeProvider::new(vec![
        tool_response(vec![write_file_call(
            "call_allow",
            "allowed.txt",
            "approved",
        )]),
        text_response("allowed"),
        tool_response(vec![write_file_call("call_deny", "denied.txt", "nope")]),
        text_response("denied"),
    ]);
    let mut harness = Harness::start("permission", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(Some(&workspace));

    // The provider's tool-call argument is supplied by the script, so the helper's `call` is
    // not used; the two prompts below line up with the four scripted responses.
    let allow = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "write allowed"}]}),
        );
        let mut request = None;
        loop {
            let message = harness.client.recv();
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                let request_id = message["id"].clone();
                request = Some(message.clone());
                harness
                    .client
                    .peer
                    .send_response(
                        request_id,
                        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
                    )
                    .unwrap();
                continue;
            }
            if message.get("method").is_some() {
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                break (
                    message.get("result").cloned().unwrap_or(Value::Null),
                    request.expect("no permission request"),
                );
            }
        }
    };
    assert_eq!(allow.0["stopReason"], json!("end_turn"));
    let tool_call = &allow.1["params"]["toolCall"];
    assert_eq!(tool_call["kind"], json!("edit"));
    let diff = tool_call["content"][0]["content"]["text"].as_str().unwrap();
    assert!(diff.contains("--- a/allowed.txt"), "{diff}");
    assert!(diff.contains("+++ b/allowed.txt"), "{diff}");
    assert!(diff.contains("+approved"), "{diff}");
    let options = allow.1["params"]["options"].as_array().unwrap();
    assert!(options
        .iter()
        .any(|option| option["optionId"] == json!("allow_once")));
    assert!(options
        .iter()
        .any(|option| option["optionId"] == json!("deny")));
    assert_eq!(
        fs::read_to_string(workspace.join("allowed.txt")).unwrap(),
        "approved"
    );

    let deny = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "write denied"}]}),
        );
        let mut request = None;
        loop {
            let message = harness.client.recv();
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                let request_id = message["id"].clone();
                request = Some(message.clone());
                harness
                    .client
                    .peer
                    .send_response(
                        request_id,
                        json!({"outcome": {"outcome": "selected", "optionId": "deny"}}),
                    )
                    .unwrap();
                continue;
            }
            if message.get("method").is_some() {
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                break (
                    message.get("result").cloned().unwrap_or(Value::Null),
                    request.expect("no permission request"),
                );
            }
        }
    };
    assert_eq!(deny.0["stopReason"], json!("end_turn"));
    assert!(!workspace.join("denied.txt").exists());
    let seen = harness.provider.seen();
    let denied_results = tool_messages(&seen[3]);
    assert!(
        denied_results
            .iter()
            .any(|message| message.content.contains("Permission denied")),
        "{denied_results:#?}"
    );

    harness.shutdown();
}

#[test]
fn permission_timeout_is_a_typed_error_and_does_not_hang() {
    let workspace = temp_root("permission-timeout-workspace");
    let config = AcpConfig {
        permission_timeout: Duration::from_millis(120),
        ..AcpConfig::default()
    };
    let provider = FakeProvider::new(vec![
        tool_response(vec![write_file_call("call_timeout", "never.txt", "x")]),
        text_response("unreachable"),
    ]);
    let mut harness = Harness::start("permission-timeout", provider, config);
    harness.client.initialize(1);
    let session = harness.client.new_session(Some(&workspace));

    let id = harness.client.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "write"}]}),
    );
    let mut saw_request = false;
    let error = loop {
        let message = harness.client.recv();
        if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            saw_request = true;
            continue;
        }
        if message.get("method").is_some() {
            continue;
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message.get("error").cloned().expect("expected an error");
        }
    };
    assert!(saw_request);
    assert_eq!(error["code"], json!(-32004));
    assert_eq!(error["data"]["kind"], json!("client_timeout"));
    assert_eq!(error["data"]["method"], json!("session/request_permission"));
    assert!(!workspace.join("never.txt").exists());
    harness.shutdown();
}

// ── Modes ───────────────────────────────────────────────────────────────────

#[test]
fn modes_map_to_the_approval_policy() {
    let workspace = temp_root("modes-workspace");
    let provider = FakeProvider::new(vec![
        tool_response(vec![write_file_call("call_plan", "plan.txt", "x")]),
        text_response("plan done"),
        tool_response(vec![write_file_call("call_yolo", "yolo.txt", "y")]),
        text_response("yolo done"),
    ]);
    let mut harness = Harness::start("modes", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(Some(&workspace));
    let modes = harness
        .client
        .call("session/available_commands", json!({"sessionId": session}));
    assert!(modes["tools"].as_array().is_some());

    let plan = harness.client.call(
        "session/set_mode",
        json!({"sessionId": session, "modeId": "plan"}),
    );
    assert_eq!(plan["modes"]["currentModeId"], json!("plan"));

    let plan_result = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "write"}]}),
        );
        loop {
            let message = harness.client.recv();
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                panic!("plan mode must not ask to run a mutating tool");
            }
            if message.get("method").is_some() {
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                break message.get("result").cloned().unwrap_or(Value::Null);
            }
        }
    };
    assert_eq!(plan_result["stopReason"], json!("end_turn"));
    assert!(!workspace.join("plan.txt").exists());
    assert!(harness.provider.seen()[1]
        .iter()
        .filter(|message| message.role == ProviderMessageRole::Tool)
        .any(|message| message.content.contains("Permission denied")));

    let yolo = harness.client.call(
        "session/set_mode",
        json!({"sessionId": session, "modeId": "yolo"}),
    );
    assert_eq!(yolo["modes"]["currentModeId"], json!("yolo"));
    let yolo_result = {
        let id = harness.client.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "write"}]}),
        );
        loop {
            let message = harness.client.recv();
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                panic!("yolo mode must not ask for a tool it allows");
            }
            if message.get("method").is_some() {
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                break message.get("result").cloned().unwrap_or(Value::Null);
            }
        }
    };
    assert_eq!(yolo_result["stopReason"], json!("end_turn"));
    assert_eq!(fs::read_to_string(workspace.join("yolo.txt")).unwrap(), "y");

    let unknown = {
        let id = harness.client.send_request(
            "session/set_mode",
            json!({"sessionId": session, "modeId": "turbo"}),
        );
        harness.client.error(id)
    };
    assert_eq!(unknown["data"]["kind"], json!("unknown_mode"));
    harness.shutdown();
}

// ── Elicitation ─────────────────────────────────────────────────────────────

fn clarify_call() -> ProviderToolCall {
    ProviderToolCall::new(
        "call_clarify",
        "clarify",
        json!({
            "questions": [{
                "question": "Color?",
                "choices": ["red", "blue"],
            }]
        })
        .to_string(),
    )
}

#[test]
fn clarify_is_surfaced_as_an_elicitation_and_its_answer_returns_to_the_tool() {
    let provider = FakeProvider::new(vec![
        tool_response(vec![clarify_call()]),
        text_response("done"),
    ]);
    let mut harness = Harness::start("elicit", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let id = harness.client.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "ask"}]}),
    );
    let mut elicitation = None;
    let result = loop {
        let message = harness.client.recv();
        if message.get("method").and_then(Value::as_str) == Some("elicitation/create") {
            let request_id = message["id"].clone();
            elicitation = Some(message.clone());
            harness
                .client
                .peer
                .send_response(
                    request_id,
                    json!({"action": "accept", "content": {"q0": "blue"}}),
                )
                .unwrap();
            continue;
        }
        if message.get("method").is_some() {
            continue;
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message.get("result").cloned().unwrap_or(Value::Null);
        }
    };
    assert_eq!(result["stopReason"], json!("end_turn"));
    let request = elicitation.expect("no elicitation reached the client");
    assert_eq!(request["params"]["mode"], json!("form"));
    assert_eq!(request["params"]["message"], json!("Color?"));
    assert_eq!(
        request["params"]["requestedSchema"]["properties"]["q0"]["enum"],
        json!(["red", "blue"])
    );

    let seen = harness.provider.seen();
    let results = tool_messages(&seen[1]);
    assert_eq!(results.len(), 1);
    assert!(results[0].content.contains("\"status\":\"answered\""));
    assert!(results[0].content.contains("\"user_response\":\"blue\""));
    assert!(results[0].content.contains("\"outcome\":\"submitted\""));
    harness.shutdown();
}

#[test]
fn elicitation_timeout_is_a_typed_error_and_does_not_hang() {
    let config = AcpConfig {
        elicitation_timeout: Duration::from_millis(120),
        ..AcpConfig::default()
    };
    let provider = FakeProvider::new(vec![
        tool_response(vec![clarify_call()]),
        text_response("unreachable"),
    ]);
    let mut harness = Harness::start("elicit-timeout", provider, config);
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let id = harness.client.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "ask"}]}),
    );
    let mut saw_request = false;
    let error = loop {
        let message = harness.client.recv();
        if message.get("method").and_then(Value::as_str) == Some("elicitation/create") {
            saw_request = true;
            continue;
        }
        if message.get("method").is_some() {
            continue;
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message.get("error").cloned().expect("expected an error");
        }
    };
    assert!(saw_request);
    assert_eq!(error["code"], json!(-32004));
    assert_eq!(error["data"]["kind"], json!("client_timeout"));
    assert_eq!(error["data"]["method"], json!("elicitation/create"));
    harness.shutdown();
}

// ── Cancellation ────────────────────────────────────────────────────────────

#[test]
fn cancel_stops_the_turn_without_committing_a_partial_assistant_row() {
    let (provider, started) =
        FakeProvider::watched(vec![text_response("too late")], Duration::from_millis(300));
    let mut harness = Harness::start("cancel", provider, AcpConfig::default());
    harness.client.initialize(1);
    let session = harness.client.new_session(None);

    let id = harness.client.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "slow"}]}),
    );
    started
        .recv_timeout(RECV)
        .expect("the provider never received the turn");
    harness
        .client
        .peer
        .send_notification("session/cancel", json!({"sessionId": session}))
        .unwrap();
    let result = harness.client.result(id);
    assert_eq!(result["stopReason"], json!("cancelled"));

    let messages = harness.store().read_messages(&session).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user");
    assert!(
        messages.iter().all(|message| message.role != "assistant"),
        "{messages:#?}"
    );
    harness.shutdown();
}
