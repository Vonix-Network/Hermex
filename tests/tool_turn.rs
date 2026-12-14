//! End-to-end witnesses for the session-bound agent/tool-turn executor.
//!
//! The executor is exercised through the real loopback gateway transport, the real control
//! plane response-frame path, and the production tool runtime. The provider is a loopback
//! OpenAI-compatible fixture; no live network, credential, or external effect is used.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::agent::{Agent, AgentToolOptions};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayControlError, GatewayServer, GatewayToolTurnHandle, GATEWAY_WS_PROTOCOL,
    GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::{default_provider_registry, ProviderRoute};
use hermes_agent_rs::tools::{
    production_registry, production_registry_with_root, register_clarify_tool, CancelToken,
    DispatchLimits, DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime,
};
use hermes_agent_rs::turns::InteractiveToolHost;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle as TokioJoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

struct Harness {
    address: std::net::SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    turns: GatewayToolTurnHandle,
    stop: Option<oneshot::Sender<()>>,
    task: Option<TokioJoinHandle<()>>,
}

impl Harness {
    async fn start() -> Self {
        // Unix-domain sockets cap the whole path at ~108 bytes. `TMPDIR` on a CI or agent host
        // can be deep enough that a nested `gateway.sock` exceeds it, so the fixture root goes to
        // `/tmp` when that is usable and falls back to the platform temp dir otherwise.
        let base = {
            let short = std::path::PathBuf::from("/tmp");
            if short.is_dir() && fs::metadata(&short).is_ok() {
                short
            } else {
                std::env::temp_dir()
            }
        };
        let root = base.join(format!(
            "hermes-rs-tool-turn-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let server = GatewayServer::new(GatewayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            instance_id: "tool-turn-fixture".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
            provider: None,
        });
        let runtime = server.bind().await.expect("loopback bind failed");
        let turns = runtime.tool_turn_handle();
        let tickets = (0..8)
            .map(|_| runtime.issue_ticket().unwrap())
            .collect::<VecDeque<_>>();
        let address = runtime.local_addr().unwrap();
        let (stop_tx, stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            runtime
                .run_until_loopback(async move {
                    let _ = stop_rx.await;
                })
                .await
                .expect("loopback runtime");
        });
        Self {
            address,
            tickets: Arc::new(Mutex::new(tickets)),
            turns,
            stop: Some(stop_tx),
            task: Some(task),
        }
    }

    fn ticket(&self) -> String {
        self.tickets
            .lock()
            .unwrap()
            .pop_front()
            .expect("fixture ticket available")
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(address: std::net::SocketAddr, ticket: &str) -> Socket {
    let mut request = format!("ws://{address}/api/ws")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    let (socket, response) = connect_async(request).await.expect("gateway handshake");
    assert_eq!(response.status(), 101);
    socket
}

async fn next_json(socket: &mut Socket) -> Value {
    loop {
        match timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("gateway receive timed out")
            .expect("gateway socket ended unexpectedly")
            .expect("gateway socket failed")
        {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("gateway sent invalid JSON")
            }
            Message::Ping(payload) => socket.send(Message::Pong(payload)).await.unwrap(),
            Message::Pong(_) => {}
            Message::Frame(_) => {}
            other => panic!("unexpected gateway frame: {other:?}"),
        }
    }
}

fn request(id: i64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
    )
}

async fn call_ok(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_json(socket).await;
        if frame.get("method").is_some() {
            continue;
        }
        assert_eq!(frame["id"], id, "unexpected response frame: {frame}");
        assert!(
            frame.get("error").is_none(),
            "{method} returned an error: {frame}"
        );
        return frame["result"].clone();
    }
}

async fn connect_session(harness: &Harness) -> (Socket, String) {
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let capabilities = call_ok(
        &mut socket,
        1,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    assert!(capabilities["server_requests"]
        .as_array()
        .unwrap()
        .iter()
        .any(|method| method == "clarify"));
    let created = call_ok(
        &mut socket,
        2,
        "session.create",
        json!({"source": "gui", "title": "tool-turn fixture"}),
    )
    .await;
    (socket, created["session_id"].as_str().unwrap().to_owned())
}

async fn next_clarify_frame(socket: &mut Socket) -> Value {
    loop {
        let frame = next_json(socket).await;
        if frame["method"] == "clarify" {
            return frame;
        }
        assert_eq!(frame["jsonrpc"], "2.0");
    }
}

async fn answer(socket: &mut Socket, request_id: &str, result: Value) {
    let text = json!({"jsonrpc": "2.0", "id": request_id, "result": result}).to_string();
    socket.send(Message::Text(text)).await.unwrap();
}

fn interactive_runtime(host: InteractiveToolHost) -> ToolRuntime {
    let workspace = std::env::temp_dir();
    let mut registry = production_registry_with_root(Some(workspace));
    register_clarify_tool(&mut registry).expect("clarify registration");
    ToolRuntime::from_registry_with_limits(registry, DispatchLimits::default())
        .expect("tool runtime")
        .with_interactive_host(host)
}

fn clarify_arguments() -> String {
    json!({
        "questions": [
            {"question": "Deploy?", "choices": ["yes", "no"]},
            {"question": "Targets?", "choices": ["prod", "staging"], "multi_select": true}
        ]
    })
    .to_string()
}

// ── Loopback provider fixture ───────────────────────────────────────────────

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<Value> {
        self.join.join().expect("loopback fixture server failed");
        self.requests
            .try_iter()
            .map(|raw| request_body(&raw))
            .collect()
    }
}

fn fixture_server(responses: Vec<String>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read provider request");
            sender.send(request).expect("capture provider request");
            let _ = stream.write_all(response.as_bytes());
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

fn http_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn tool_call_body(calls: &[(&str, &str, &str)], content: Option<&str>) -> String {
    let calls = calls
        .iter()
        .map(|(id, name, arguments)| {
            json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            })
        })
        .collect::<Vec<_>>();
    http_response(
        &json!({
            "choices": [{
                "message": {"content": content, "tool_calls": calls},
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    )
}

fn final_body(content: &str) -> String {
    http_response(
        &json!({
            "choices": [{
                "message": {"content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    )
}

fn request_body(request: &[u8]) -> Value {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-tool-turn-home-{label}-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create tool-turn test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict tool-turn test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve tool-turn test home");
    home.ensure().expect("ensure tool-turn test home");
    (root, home)
}

fn custom_route(base_url: &str) -> ProviderRoute {
    ProviderRoute {
        provider: "custom".into(),
        model: "fixture-model".into(),
        base_url: Some(base_url.to_owned()),
    }
}

#[test]
fn clarify_is_opt_in_and_fails_closed_without_a_host() {
    let plain = ToolRuntime::from_registry(production_registry()).expect("plain runtime");
    assert!(plain.registry().get("clarify").is_none());

    let mut registry = production_registry_with_root(Some(std::env::temp_dir()));
    register_clarify_tool(&mut registry).expect("clarify registration");
    let runtime = ToolRuntime::from_registry_with_limits(registry, DispatchLimits::default())
        .expect("interactive-capable runtime");
    let arguments = clarify_arguments();

    // The synchronous path never parks a turn on the 5 s dispatch deadline.
    let sync = runtime.dispatch(DispatchRequest::new("clarify", &arguments));
    assert_eq!(sync.status, DispatchStatus::Rejected);
    assert_eq!(sync.code, Some(ToolErrorCode::NotImplemented));

    // Without a host the handler reports the oracle's unavailable error and no answers.
    let outcome = runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments));
    assert_eq!(outcome.status, DispatchStatus::Failed);
    let error: Value = serde_json::from_str(&outcome.content).expect("tool error JSON");
    assert_eq!(
        error["error"],
        "Clarify tool is not available in this execution context."
    );
    assert!(error.get("responses").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_tool_loop_resumes_clarify_and_persists_in_order() {
    let harness = Harness::start().await;
    let (mut viewer, session_id) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    let server = fixture_server(vec![
        tool_call_body(
            &[
                ("call_clarify", "clarify", &clarify_arguments()),
                (
                    "call_echo",
                    "port_probe_echo",
                    r#"{"message":"after","uppercase":true}"#,
                ),
            ],
            None,
        ),
        final_body("done"),
    ]);
    let (root, home) = temp_home("loop");
    let agent_home = home.clone();
    let base_url = server.base_url.clone();
    let workspace = root.clone();
    let turn = tokio::task::spawn_blocking(move || {
        let mut registry = production_registry_with_root(Some(workspace));
        register_clarify_tool(&mut registry).expect("clarify registration");
        let runtime = ToolRuntime::from_registry_with_limits(registry, DispatchLimits::default())
            .expect("tool runtime")
            .with_interactive_host(host);
        let agent = Agent::open_with_registry_and_tools(
            agent_home,
            custom_route(&base_url),
            default_provider_registry(),
            runtime,
        )
        .expect("agent");
        agent.chat_with_tools("please ask", None, Some("clarify turn"))
    });

    let frame = next_clarify_frame(&mut viewer).await;
    let request_id = frame["id"].as_str().expect("clarify request id").to_owned();
    assert!(request_id.starts_with("srq-"));
    assert_eq!(frame["params"]["session_id"], session_id);
    assert_eq!(frame["params"]["questions"][0]["qid"], "q0");
    assert_eq!(frame["params"]["questions"][0]["question"], "Deploy?");
    assert_eq!(
        frame["params"]["questions"][0]["choices"],
        json!(["yes (Recommended)", "no"])
    );
    assert_eq!(frame["params"]["questions"][1]["multi_select"], true);

    // The gateway worker is free while the tool turn is parked on the answer.
    assert_eq!(
        call_ok(&mut viewer, 3, "ping", json!({})).await,
        json!({"pong": true})
    );

    answer(
        &mut viewer,
        &request_id,
        json!({
            "outcome": "submitted",
            "answers": {"q0": "yes (Recommended)", "q1": "[\"prod\"]"}
        }),
    )
    .await;

    let (session, response) = turn.await.expect("agent task").expect("tool-call chat");
    assert_eq!(response, "done");

    let base_url_for_reopen = server.base_url.clone();
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    let definition = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "clarify")
        .expect("clarify definition is advertised");
    assert_eq!(
        definition["function"]["parameters"]["properties"]["questions"]["maxItems"],
        json!(5)
    );
    // The tool result carries the raw choices, not the display labels.
    let result: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("tool result content"),
    )
    .expect("tool result JSON");
    assert_eq!(result["outcome"], "submitted");
    assert_eq!(result["responses"][0]["user_response"], "yes");
    assert_eq!(result["responses"][0]["status"], "answered");
    assert_eq!(result["responses"][1]["user_response"], json!(["prod"]));
    assert_eq!(result["responses"][1]["status"], "answered");
    // The second call in the same provider response ran only after the parked turn settled,
    // and its result follows the clarify result in call order.
    let echo: Value = serde_json::from_str(
        requests[1]["messages"][4]["content"]
            .as_str()
            .expect("echo result content"),
    )
    .expect("echo result JSON");
    assert_eq!(echo, json!({"echo": "AFTER"}));

    let agent = Agent::open(home, custom_route(&base_url_for_reopen)).expect("reopen agent");
    let resumed = agent.resume(&session).expect("resume transcript");
    let roles = resumed
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool", "tool", "assistant"]
    );
    let persisted: Value =
        serde_json::from_str(&resumed.messages[2].content).expect("persisted tool result JSON");
    assert_eq!(persisted, result);
    let persisted_echo: Value =
        serde_json::from_str(&resumed.messages[3].content).expect("persisted echo result JSON");
    assert_eq!(persisted_echo, echo);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_and_malformed_answers_do_not_settle_the_owner_turn() {
    let harness = Harness::start().await;
    let (mut owner, session_id) = connect_session(&harness).await;
    let (mut foreign, _foreign_session) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    let runtime = interactive_runtime(host);
    let arguments = clarify_arguments();
    let turn = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments))
    });

    let frame = next_clarify_frame(&mut owner).await;
    let request_id = frame["id"].as_str().unwrap().to_owned();

    // A connection attached only to another session cannot settle this turn.
    answer(
        &mut foreign,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "yes", "q1": null}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut owner, 3, "ping", json!({})).await,
        json!({"pong": true})
    );

    // A malformed answer (unknown qid) is rejected and leaves the turn armed.
    answer(
        &mut owner,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "yes", "q9": "no"}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut owner, 4, "ping", json!({})).await,
        json!({"pong": true})
    );

    // The owner's valid answer settles exactly once.
    answer(
        &mut owner,
        &request_id,
        json!({
            "outcome": "submitted",
            "answers": {"q0": "yes", "q1": "[\"prod\"]"}
        }),
    )
    .await;
    let outcome = turn.await.expect("turn task");
    assert_eq!(outcome.status.as_str(), "ok");
    let result: Value = serde_json::from_str(&outcome.content).expect("clarify result JSON");
    assert_eq!(result["outcome"], "submitted");
    assert_eq!(result["responses"][0]["user_response"], "yes");
    // A replay after settlement is dropped without changing the result.
    answer(
        &mut owner,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "no", "q1": "[\"staging\"]"}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut owner, 5, "ping", json!({})).await,
        json!({"pong": true})
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_display_is_redacted_before_the_viewer_frame() {
    let harness = Harness::start().await;
    let (mut viewer, session_id) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    let runtime = interactive_runtime(host);
    let arguments = json!({
        "questions": [{
            "question": "Use sk-abcdefgh12345678?",
            "choices": ["sk-abcdefgh12345678", "no"]
        }]
    })
    .to_string();
    let turn = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments))
    });
    let frame = next_clarify_frame(&mut viewer).await;
    let question = frame["params"]["questions"][0]["question"]
        .as_str()
        .expect("question text");
    assert!(question.contains("[REDACTED]"));
    assert!(!question.contains("sk-abcdefgh12345678"));
    let choices = frame["params"]["questions"][0]["choices"]
        .as_array()
        .expect("choices");
    assert!(choices[0].as_str().unwrap().contains("[REDACTED]"));
    assert!(!choices[0].as_str().unwrap().contains("sk-abcdefgh12345678"));

    answer(
        &mut viewer,
        frame["id"].as_str().unwrap(),
        json!({
            "outcome": "submitted",
            "answers": {"q0": "[REDACTED] (Recommended)"}
        }),
    )
    .await;
    let outcome = turn.await.expect("turn task");
    assert_eq!(outcome.status.as_str(), "ok");
    let result: Value = serde_json::from_str(&outcome.content).expect("clarify result JSON");
    // The tool layer echoes the picked raw choice, then the runtime's result pipeline
    // scrubs the token shape; the answer never reaches the caller in cleartext.
    assert_eq!(result["responses"][0]["user_response"], "[REDACTED]");
    assert!(!outcome.content.contains("sk-abcdefgh12345678"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_and_session_close_end_the_turn_without_an_answer() {
    let harness = Harness::start().await;
    let (mut viewer, session_id) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    let runtime = interactive_runtime(host);
    let arguments = clarify_arguments();
    let turn = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(
            DispatchRequest::new("clarify", &arguments).timeout(Duration::from_millis(150)),
        )
    });
    let frame = next_clarify_frame(&mut viewer).await;
    assert_eq!(frame["params"]["questions"][0]["qid"], "q0");
    let outcome = turn.await.expect("turn task");
    assert_eq!(outcome.status.as_str(), "ok");
    let result: Value = serde_json::from_str(&outcome.content).expect("clarify result JSON");
    assert_eq!(result["outcome"], "timed_out");
    for response in result["responses"].as_array().unwrap() {
        assert_eq!(response["status"], "unanswered");
        assert_eq!(response["user_response"], Value::Null);
    }

    // A long-running turn ends cancelled when the owning session closes.
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("rebind interactive host");
    let runtime = interactive_runtime(host.clone());
    let arguments = clarify_arguments();
    let turn = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments))
    });
    let frame = next_clarify_frame(&mut viewer).await;
    assert_eq!(frame["params"]["session_id"], session_id);
    let closed = call_ok(
        &mut viewer,
        3,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    let outcome = turn.await.expect("turn task");
    assert_eq!(outcome.status.as_str(), "ok");
    let result: Value = serde_json::from_str(&outcome.content).expect("clarify result JSON");
    assert_eq!(result["outcome"], "cancelled");
    for response in result["responses"].as_array().unwrap() {
        assert_eq!(response["user_response"], Value::Null);
    }

    // The stale host cannot open a new turn on the closed session.
    let runtime = interactive_runtime(host);
    let arguments = clarify_arguments();
    let outcome = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments))
    })
    .await
    .expect("stale host task");
    assert_eq!(outcome.status.as_str(), "failed");
    let error: Value = serde_json::from_str(&outcome.content).expect("tool error JSON");
    assert_eq!(error["code"], "handler_error");
    assert!(error.get("responses").is_none());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_binding_refuses_foreign_and_closed_sessions_and_adds_no_rpc() {
    let harness = Harness::start().await;
    let (mut viewer, session_id) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    assert_eq!(host.binding().profile(), "default");
    assert_eq!(host.binding().subject(), "local");
    assert_eq!(host.binding().session(), session_id);
    assert_eq!(
        harness
            .turns
            .interactive_host("intruder", &session_id)
            .unwrap_err(),
        GatewayControlError::Denied
    );
    assert_eq!(
        harness
            .turns
            .interactive_host("local", "session-missing")
            .unwrap_err(),
        GatewayControlError::NotFound
    );

    // No JSON-RPC method exposes the host capability itself.
    viewer
        .send(request(
            3,
            "interactive.host",
            json!({"session_id": session_id}),
        ))
        .await
        .unwrap();
    let frame = next_json(&mut viewer).await;
    assert_eq!(frame["error"]["code"], -32601);
    assert!(frame["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown method"));

    let closed = call_ok(
        &mut viewer,
        4,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    assert_eq!(
        harness
            .turns
            .interactive_host("local", &session_id)
            .unwrap_err(),
        GatewayControlError::NotFound
    );

    let runtime = interactive_runtime(host);
    let arguments = clarify_arguments();
    let outcome = tokio::task::spawn_blocking(move || {
        runtime.dispatch_interactive(DispatchRequest::new("clarify", &arguments))
    })
    .await
    .expect("closed host task");
    assert_eq!(outcome.status.as_str(), "failed");
    let error: Value = serde_json::from_str(&outcome.content).expect("tool error JSON");
    assert_eq!(error["code"], "handler_error");
    assert!(error.get("responses").is_none());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_provider_turn_retires_the_prompt_without_a_follow_up_request() {
    let harness = Harness::start().await;
    let (mut viewer, session_id) = connect_session(&harness).await;
    let host = harness
        .turns
        .interactive_host("local", &session_id)
        .expect("bind interactive host");
    let server = fixture_server(vec![tool_call_body(
        &[("call_clarify", "clarify", &clarify_arguments())],
        None,
    )]);
    let (root, home) = temp_home("cancel");
    let agent_home = home.clone();
    let base_url = server.base_url.clone();
    let base_url_for_reopen = server.base_url.clone();
    let workspace = root.clone();
    let cancel = CancelToken::new();
    let turn_cancel = cancel.clone();
    let turn = tokio::task::spawn_blocking(move || {
        let mut registry = production_registry_with_root(Some(workspace));
        register_clarify_tool(&mut registry).expect("clarify registration");
        let runtime = ToolRuntime::from_registry_with_limits(registry, DispatchLimits::default())
            .expect("tool runtime")
            .with_interactive_host(host);
        let agent = Agent::open_with_registry_and_tools(
            agent_home,
            custom_route(&base_url),
            default_provider_registry(),
            runtime,
        )
        .expect("agent");
        let options = AgentToolOptions {
            cancel: Some(turn_cancel),
            ..AgentToolOptions::default()
        };
        agent.chat_with_tools_options("please ask", None, Some("cancel turn"), &options)
    });

    let frame = next_clarify_frame(&mut viewer).await;
    let request_id = frame["id"].as_str().expect("clarify request id").to_owned();
    assert_eq!(
        call_ok(&mut viewer, 3, "ping", json!({})).await,
        json!({"pong": true})
    );
    cancel.cancel();
    let error = turn
        .await
        .expect("agent task")
        .expect_err("a cancelled turn must not produce a final response");
    assert!(error.to_string().contains("tool loop cancelled"), "{error}");

    // The displayed control is retired, so a late answer is a no-op.
    let mut state = String::new();
    for attempt in 0..100 {
        let status = call_ok(
            &mut viewer,
            4 + attempt,
            "control.status",
            json!({"session_id": session_id, "request_id": request_id}),
        )
        .await;
        state = status["state"].as_str().unwrap_or_default().to_owned();
        if state == "cancelled" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(state, "cancelled");
    answer(
        &mut viewer,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "yes", "q1": null}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut viewer, 200, "ping", json!({})).await,
        json!({"pong": true})
    );

    let requests = server.finish();
    assert_eq!(
        requests.len(),
        1,
        "cancellation must not trigger a follow-up provider request"
    );
    let agent = Agent::open(home, custom_route(&base_url_for_reopen)).expect("reopen agent");
    let sessions = agent.sessions(10).expect("sessions");
    assert_eq!(sessions.len(), 1);
    let resumed = agent.resume(&sessions[0].id).expect("resume transcript");
    let roles = resumed
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant", "tool"]);
    let persisted: Value =
        serde_json::from_str(&resumed.messages[2].content).expect("persisted tool result JSON");
    assert!(
        persisted["code"] == json!("cancelled") || persisted["outcome"] == json!("cancelled"),
        "cancelled tool result expected, got {persisted}"
    );
    assert!(!persisted.to_string().contains("\"answered\""));
    harness.shutdown().await;
}
