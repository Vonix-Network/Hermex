//! Loopback witnesses for the gateway-owned provider/session turn runner.
//!
//! Every test uses the real authenticated loopback WebSocket, the real control response path,
//! the production tool runtime, and a loopback OpenAI-compatible fixture. No live network,
//! credential, public bind, or external effect is used.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, GATEWAY_WS_PROTOCOL,
    GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{SessionResume, SessionStore};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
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
    address: SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    root: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<TokioJoinHandle<()>>,
}

impl Harness {
    async fn start(provider: Option<GatewayProviderConfig>) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-rs-gateway-provider-{}-{}",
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
            instance_id: "gateway-provider-fixture".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
            provider,
        });
        let runtime = server.bind().await.expect("loopback bind failed");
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
            root,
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

async fn connect(address: SocketAddr, ticket: &str) -> Socket {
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

async fn call_error(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_json(socket).await;
        if frame.get("method").is_some() {
            continue;
        }
        assert_eq!(frame["id"], id, "unexpected response frame: {frame}");
        assert!(
            frame.get("error").is_some(),
            "{method} unexpectedly succeeded"
        );
        return frame["error"].clone();
    }
}

async fn connect_session(harness: &Harness, toolsets: Option<Value>) -> (Socket, String, Value) {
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
    let mut params = json!({"source": "gui", "title": "runner"});
    if let Some(toolsets) = toolsets {
        params["toolsets"] = toolsets;
    }
    let created = call_ok(&mut socket, 2, "session.create", params).await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    (socket, session_id, created)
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

async fn next_event(socket: &mut Socket) -> Value {
    loop {
        let frame = next_json(socket).await;
        if frame["method"] == "event" {
            return frame;
        }
    }
}

async fn answer(socket: &mut Socket, request_id: &str, result: Value) {
    let text = json!({"jsonrpc": "2.0", "id": request_id, "result": result}).to_string();
    socket.send(Message::Text(text)).await.unwrap();
}

fn profile_home(root: &Path) -> ProfileHome {
    ProfileHome {
        root: root.to_path_buf(),
        home: root.to_path_buf(),
        name: "default".to_owned(),
    }
}

fn durable_session(root: &Path) -> (String, SessionResume) {
    let home = profile_home(root);
    let store = SessionStore::open(&home).expect("durable store");
    let sessions = store.list(10).expect("durable sessions");
    assert_eq!(sessions.len(), 1, "expected one durable session");
    let session = store.resume(&sessions[0].id).expect("durable transcript");
    (sessions[0].id.clone(), session)
}

fn wait_durable(root: &Path, expected_rows: usize) -> SessionResume {
    for _ in 0..200 {
        let home = profile_home(root);
        if let Ok(store) = SessionStore::open(&home) {
            if let Ok(sessions) = store.list(10) {
                if let Some(summary) = sessions.first() {
                    if let Ok(session) = store.resume(&summary.id) {
                        if session.messages.len() >= expected_rows {
                            return session;
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("durable transcript did not reach {expected_rows} rows");
}

// ── Loopback OpenAI-compatible fixture ─────────────────────────────────────

struct FixtureResponse {
    body: String,
    delay: Duration,
}

fn fixture_response(body: String) -> FixtureResponse {
    FixtureResponse {
        body,
        delay: Duration::ZERO,
    }
}

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    raw: Arc<Mutex<Vec<Vec<u8>>>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<Value> {
        self.finish_with_raw().0
    }

    fn finish_with_raw(self) -> (Vec<Value>, Vec<Vec<u8>>) {
        self.join.join().expect("loopback fixture server failed");
        let bodies = self
            .requests
            .try_iter()
            .map(|raw| request_body(&raw))
            .collect();
        let raw = self.raw.lock().unwrap().clone();
        (bodies, raw)
    }
}

fn fixture_server(responses: Vec<FixtureResponse>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let raw = Arc::new(Mutex::new(Vec::new()));
    let raw_thread = Arc::clone(&raw);
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read provider request");
            raw_thread.lock().unwrap().push(request.clone());
            sender.send(request).expect("capture provider request");
            if !response.delay.is_zero() {
                thread::sleep(response.delay);
            }
            let _ = stream.write_all(response.body.as_bytes());
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        raw,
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

fn clarify_arguments() -> String {
    json!({
        "questions": [
            {"question": "Deploy?", "choices": ["yes", "no"]},
            {"question": "Targets?", "choices": ["prod", "staging"], "multi_select": true}
        ]
    })
    .to_string()
}

fn capability_provider(base_url: String) -> GatewayProviderConfig {
    GatewayProviderConfig::new(base_url, "gateway-fixture")
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(5))
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_session_submit_stays_terminal_without_a_negotiated_capability() {
    let server = fixture_server(Vec::new());
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, created) = connect_session(&harness, None).await;
    assert_eq!(created["running"], false);

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello", "input_id": "ordinary-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["id"], 3);
    assert_eq!(receipt["result"]["status"], "terminal");
    assert_eq!(receipt["result"]["outcome"], "provider_unavailable");
    assert_eq!(receipt["result"]["execution_generation"], Value::Null);
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let first = next_json(&mut viewer).await;
    let second = next_json(&mut viewer).await;
    let third = next_json(&mut viewer).await;
    assert_eq!(first["params"]["type"], "message.start");
    assert_eq!(second["params"]["type"], "error");
    assert_eq!(second["params"]["payload"]["code"], "provider_unavailable");
    assert_eq!(third["params"]["type"], "message.complete");
    assert_eq!(third["params"]["payload"]["status"], "error");
    assert_eq!(
        third["params"]["payload"]["failure_reason"],
        "provider_unavailable"
    );
    assert_eq!(third["params"]["admission_id"], admission_id);
    assert_eq!(
        call_ok(&mut viewer, 4, "ping", json!({})).await,
        json!({"pong": true})
    );

    let resumed = call_ok(
        &mut viewer,
        5,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["messages"].as_array().unwrap().len(), 1);
    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "the default path must not call the configured provider"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_negotiation_is_bounded_and_requires_a_gateway_route() {
    let harness = Harness::start(Some(GatewayProviderConfig::new(
        "http://127.0.0.1:1",
        "gateway-fixture",
    )))
    .await;
    let (mut viewer, _session_id, _created) = connect_session(&harness, None).await;

    for (id, toolsets) in [
        (10, json!(["web"])),
        (11, json!(["clarify", "web"])),
        (12, json!(["clarify", "clarify"])),
    ] {
        let error = call_error(
            &mut viewer,
            id,
            "session.create",
            json!({"source": "gui", "toolsets": toolsets}),
        )
        .await;
        assert_eq!(error["code"], 4001, "{error}");
        assert_eq!(error["message"], "invalid_params");
    }

    let mismatch = call_error(
        &mut viewer,
        13,
        "session.create",
        json!({"source": "gui", "toolsets": ["clarify"], "model": "other-model"}),
    )
    .await;
    assert_eq!(mismatch["message"], "invalid_params");

    // Caller-supplied route, credential, and environment fields stay rejected before the
    // capability check, even on an explicitly opted-in session.
    for (id, field, value) in [
        (14, "provider", json!("custom")),
        (15, "base_url", json!("http://127.0.0.1:1")),
        (16, "api_key", json!("sk-not-a-real-credential")),
        (17, "client_env", json!({"HERMES_HOME": "/tmp"})),
    ] {
        let mut params = json!({"source": "gui", "toolsets": ["clarify"]});
        params[field] = value;
        let error = call_error(&mut viewer, id, "session.create", params).await;
        assert_eq!(error["code"], 4001, "{error}");
        assert_eq!(error["message"], "invalid_params");
    }

    // An empty toolset list is the ordinary session, not a capability.
    let created = call_ok(
        &mut viewer,
        18,
        "session.create",
        json!({"source": "gui", "toolsets": []}),
    )
    .await;
    assert_eq!(created["messages"], json!([]));
    harness.shutdown().await;

    let harness = Harness::start(None).await;
    let (mut viewer, _session_id, _created) = connect_session(&harness, None).await;
    let error = call_error(
        &mut viewer,
        19,
        "session.create",
        json!({"source": "gui", "toolsets": ["clarify"]}),
    )
    .await;
    assert_eq!(error["code"], 4001);
    assert!(error["data"]["details"]
        .as_str()
        .unwrap()
        .contains("requires a configured gateway provider route"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_route_owns_the_provider_turn_and_emits_the_existing_lifecycle() {
    let server = fixture_server(vec![fixture_response(final_body("hello-runtime"))]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;
    assert_eq!(created["info"]["title"], "runner");
    assert_eq!(created["info"]["model"], "gateway-fixture");

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello", "input_id": "provider-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    let receipt = &receipt["result"];
    assert_eq!(receipt["status"], "started");
    assert_eq!(receipt["outcome"], Value::Null);
    assert_eq!(receipt["execution_generation"], 1);
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();

    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    assert_eq!(start["params"]["seq"], 1);
    assert_eq!(start["params"]["execution_generation"], 1);
    assert_eq!(start["params"]["admission_id"], admission_id);
    assert_eq!(start["params"]["payload"]["turn_id"], admission_id);

    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["seq"], 2);
    assert_eq!(complete["params"]["payload"]["text"], "hello-runtime");
    assert_eq!(complete["params"]["payload"]["status"], "complete");
    assert_eq!(complete["params"]["admission_id"], admission_id);

    let (requests, raw_requests) = server.finish_with_raw();
    assert_eq!(requests.len(), 1);
    let raw_headers = String::from_utf8_lossy(&raw_requests[0]).to_ascii_lowercase();
    assert!(
        !raw_headers.contains("authorization:"),
        "the loopback provider request must carry no credential"
    );
    assert!(!raw_headers.contains("cookie:"));
    assert_eq!(requests[0]["model"], "gateway-fixture");
    assert_eq!(requests[0]["messages"][0]["role"], "user");
    assert_eq!(requests[0]["messages"][0]["content"], "hello");
    assert!(requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "clarify"));
    assert_eq!(requests[0]["stream"], false);

    let receipt = call_ok(
        &mut viewer,
        4,
        "prompt.receipt",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "complete");
    assert_eq!(receipt["execution_generation"], 1);

    let resumed = call_ok(
        &mut viewer,
        5,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["running"], false);
    assert_eq!(resumed["message_count"], 2);
    assert_eq!(resumed["execution_generation"], 1);
    assert_eq!(resumed["messages"][0]["role"], "user");
    assert_eq!(resumed["messages"][0]["text"], "hello");
    assert_eq!(resumed["messages"][1]["role"], "assistant");
    assert_eq!(resumed["messages"][1]["text"], "hello-runtime");

    let replay = call_ok(
        &mut viewer,
        11,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    assert_eq!(replay["count"], 2);
    assert_eq!(replay["events"][0]["type"], "message.start");
    assert_eq!(replay["events"][0]["seq"], 1);
    assert_eq!(replay["events"][1]["type"], "message.complete");
    assert_eq!(replay["events"][1]["seq"], 2);

    let (_durable_id, durable) = durable_session(&harness.root);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant"]);
    assert_eq!(durable.messages[1].content, "hello-runtime");

    // The prompt cannot override the gateway-owned model, and the rejection happens before
    // any follow-up provider request.
    let error = call_error(
        &mut viewer,
        6,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "override",
            "input_id": "provider-override",
            "model_override": {"model": "attacker-model"}
        }),
    )
    .await;
    assert_eq!(error["code"], 4001);
    assert!(error["data"]["details"]
        .as_str()
        .unwrap()
        .contains("model_override"));
    for (id, field, value) in [
        (7, "base_url", json!("http://example.com:8080")),
        (8, "api_key", json!("sk-not-a-real-credential")),
        (9, "client_env", json!({"HERMES_HOME": "/tmp"})),
    ] {
        let mut prompt = json!({
            "session_id": session_id,
            "text": "inject",
            "input_id": format!("inject-{id}")
        });
        prompt[field] = value;
        let error = call_error(&mut viewer, id, "prompt.submit", prompt).await;
        assert_eq!(error["code"], 4001, "prompt field {field}: {error}");
    }
    assert_eq!(
        call_ok(&mut viewer, 10, "ping", json!({})).await,
        json!({"pong": true})
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_clarify_round_trip_keeps_ping_live_and_persists_in_order() {
    let server = fixture_server(vec![
        fixture_response(tool_call_body(
            &[
                ("call_clarify", "clarify", &clarify_arguments()),
                (
                    "call_echo",
                    "port_probe_echo",
                    r#"{"message":"after","uppercase":true}"#,
                ),
            ],
            None,
        )),
        fixture_response(final_body("done")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "please ask", "input_id": "clarify-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");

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

    // The provider turn and its parked tool worker are off the gateway event loop.
    assert_eq!(
        call_ok(&mut viewer, 4, "ping", json!({})).await,
        json!({"pong": true})
    );

    let busy = call_error(
        &mut viewer,
        9,
        "prompt.submit",
        json!({"session_id": session_id, "text": "second", "input_id": "busy-1"}),
    )
    .await;
    assert_eq!(busy["message"], "session_busy");
    assert_eq!(busy["data"]["reason"], "session_busy");

    // A second authenticated session cannot settle this turn, even with the exact id.
    let (mut foreign, _foreign_session, _) = connect_session(&harness, None).await;
    answer(
        &mut foreign,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "no", "q1": null}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut viewer, 5, "ping", json!({})).await,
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

    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "done");
    assert_eq!(complete["params"]["payload"]["status"], "complete");
    assert_eq!(complete["params"]["admission_id"], admission_id);

    // A replay after settlement is dropped and cannot change the stored turn.
    answer(
        &mut viewer,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "no", "q1": "[\"staging\"]"}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut viewer, 6, "ping", json!({})).await,
        json!({"pong": true})
    );

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    assert!(definitions
        .iter()
        .any(|definition| definition["function"]["name"] == "clarify"));
    let clarify_result: Value = serde_json::from_str(
        requests[1]["messages"][2]["content"]
            .as_str()
            .expect("tool result content"),
    )
    .expect("tool result JSON");
    assert_eq!(clarify_result["outcome"], "submitted");
    assert_eq!(clarify_result["responses"][0]["user_response"], "yes");
    assert_eq!(clarify_result["responses"][0]["status"], "answered");
    assert_eq!(
        clarify_result["responses"][1]["user_response"],
        json!(["prod"])
    );
    let echo: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("echo result content"),
    )
    .expect("echo result JSON");
    assert_eq!(echo, json!({"echo": "AFTER"}));

    let durable = wait_durable(&harness.root, 5);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool", "tool", "assistant"]
    );
    assert_eq!(
        durable.messages[2].tool_call_id.as_deref(),
        Some("call_clarify")
    );
    assert_eq!(durable.messages[2].tool_name.as_deref(), Some("clarify"));
    assert_eq!(
        durable.messages[3].tool_call_id.as_deref(),
        Some("call_echo")
    );
    assert_eq!(
        durable.messages[3].tool_name.as_deref(),
        Some("port_probe_echo")
    );
    let calls = durable.messages[1]
        .tool_calls
        .as_ref()
        .expect("assistant tool calls");
    assert_eq!(calls[0]["id"], "call_clarify");
    assert_eq!(calls[1]["id"], "call_echo");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_emits_no_partial_assistant_text() {
    let server = fixture_server(vec![FixtureResponse {
        body: final_body("too late"),
        delay: Duration::from_millis(1200),
    }]);
    let harness = Harness::start(Some(
        GatewayProviderConfig::new(server.base_url.clone(), "gateway-fixture")
            .with_timeouts(Duration::from_secs(5), Duration::from_secs(1)),
    ))
    .await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "slow", "input_id": "timeout-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    let error = next_event(&mut viewer).await;
    assert_eq!(error["params"]["type"], "error");
    assert_eq!(error["params"]["payload"]["code"], "timeout");
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "");
    assert_eq!(complete["params"]["payload"]["status"], "error");
    assert_eq!(complete["params"]["payload"]["failure_reason"], "timeout");

    let resumed = call_ok(
        &mut viewer,
        4,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["messages"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["messages"][0]["role"], "user");
    let durable = wait_durable(&harness.root, 1);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user"]);
    let _ = server.finish();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_close_during_clarify_cancels_without_completion_or_an_answer() {
    let server = fixture_server(vec![fixture_response(tool_call_body(
        &[("call_clarify", "clarify", &clarify_arguments())],
        None,
    ))]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "close me", "input_id": "close-1"}),
        ))
        .await
        .unwrap();
    let _receipt = next_json(&mut viewer).await;
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    let frame = next_clarify_frame(&mut viewer).await;
    let request_id = frame["id"].as_str().unwrap().to_owned();

    let closed = call_ok(
        &mut viewer,
        4,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    assert_eq!(
        call_ok(&mut viewer, 5, "ping", json!({})).await,
        json!({"pong": true})
    );
    assert!(
        timeout(Duration::from_millis(300), next_json(&mut viewer))
            .await
            .is_err(),
        "a closed session must not receive a terminal completion event"
    );
    // A late answer cannot settle anything.
    answer(
        &mut viewer,
        &request_id,
        json!({"outcome": "submitted", "answers": {"q0": "yes", "q1": null}}),
    )
    .await;
    assert_eq!(
        call_ok(&mut viewer, 6, "ping", json!({})).await,
        json!({"pong": true})
    );

    let durable = wait_durable(&harness.root, 3);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant", "tool"]);
    let result: Value =
        serde_json::from_str(&durable.messages[2].content).expect("cancelled tool JSON");
    // The close may land before the clarify handler opens (a prepare-stage refusal) or while it
    // is parked (a cancelled control outcome). Neither is an answer.
    assert!(
        result["code"] == json!("cancelled") || result["outcome"] == json!("cancelled"),
        "expected a cancelled tool result, got {result}"
    );
    assert!(!result.to_string().contains("\"answered\""));
    if let Some(responses) = result["responses"].as_array() {
        for response in responses {
            assert_eq!(response["status"], "unanswered");
            assert_eq!(response["user_response"], Value::Null);
        }
    }
    let _ = server.finish();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_session_exclusive_turn_and_execution_generation_are_enforced() {
    let server = fixture_server(vec![
        fixture_response(final_body("first")),
        fixture_response(final_body("second")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "one", "input_id": "turn-1"}),
        ))
        .await
        .unwrap();
    let first = next_json(&mut viewer).await;
    assert_eq!(first["result"]["execution_generation"], 1);
    let _ = next_event(&mut viewer).await;
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["payload"]["text"], "first");

    viewer
        .send(request(
            4,
            "prompt.submit",
            json!({"session_id": session_id, "text": "two", "input_id": "turn-2"}),
        ))
        .await
        .unwrap();
    let second = next_json(&mut viewer).await;
    assert_eq!(second["result"]["status"], "started");
    assert_eq!(second["result"]["execution_generation"], 2);
    let _ = next_event(&mut viewer).await;
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "second");
    assert_eq!(complete["params"]["execution_generation"], 2);

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["messages"][0]["content"], "one");
    assert_eq!(requests[1]["messages"][0]["content"], "two");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_loopback_or_credential_bearing_provider_routes_are_rejected() {
    for (base_url, expected) in [
        ("http://10.2.3.4:8080", "loopback"),
        ("http://example.com:8080", "loopback"),
        ("https://127.0.0.1:8080", "http://"),
        ("http://user:pass@127.0.0.1:8080", "unsupported components"),
    ] {
        let config = GatewayProviderConfig::new(base_url, "gateway-fixture");
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.contains(expected),
            "{base_url} rejection was {error:?}, expected {expected:?}"
        );
    }
    assert!(
        GatewayProviderConfig::new("http://127.0.0.1:8080", "gateway-fixture")
            .validate()
            .is_ok()
    );
    assert!(
        GatewayProviderConfig::new("http://[::1]:8080", "gateway-fixture")
            .validate()
            .is_ok()
    );
    assert!(
        GatewayProviderConfig::new("http://localhost:8080", "gateway-fixture")
            .validate()
            .is_ok()
    );

    let root = std::env::temp_dir().join(format!(
        "hermes-rs-gateway-public-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    let server = GatewayServer::new(GatewayConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        instance_id: "public-refusal".to_owned(),
        profile_id: "default".to_owned(),
        profile_home: root.clone(),
        control_socket_path: root.join("gateway.sock"),
        control_pointer_path: root.join("gateway.sock.path"),
        readiness_path: root.join("gateway.ready.json"),
        provider: Some(GatewayProviderConfig::new(
            "http://example.com:8080",
            "gateway-fixture",
        )),
    });
    let error = match server.bind().await {
        Ok(_) => panic!("public route must fail closed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("loopback"));
    let _ = fs::remove_dir_all(root);
}
