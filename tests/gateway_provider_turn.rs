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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

/// Set process environment variables for one test and restore the previous values on drop.
struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn set(values: &[(&'static str, &str)]) -> Self {
        let saved = values
            .iter()
            .map(|(key, _)| (*key, std::env::var_os(key)))
            .collect();
        for (key, value) in values {
            std::env::set_var(key, value);
        }
        Self(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.0.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Test client socket that buffers notification/event frames read while awaiting a
/// response. The gateway's connection task serializes direct responses and queued
/// events on one socket, but their relative order is scheduling-dependent: a
/// terminal `message.complete` can reach the client just before the response to a
/// concurrent `prompt.cancel`/`control.status` call. Discarding it in `call_ok`
/// loses the terminal event and hangs the next read; buffering and replaying it
/// keeps the wire order observable without touching production delivery.
struct TestSocket {
    inner: Socket,
    pending: VecDeque<Value>,
}

impl std::ops::Deref for TestSocket {
    type Target = Socket;

    fn deref(&self) -> &Socket {
        &self.inner
    }
}

impl std::ops::DerefMut for TestSocket {
    fn deref_mut(&mut self) -> &mut Socket {
        &mut self.inner
    }
}

async fn connect(address: SocketAddr, ticket: &str) -> TestSocket {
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
    TestSocket {
        inner: socket,
        pending: VecDeque::new(),
    }
}

async fn next_json(socket: &mut TestSocket) -> Value {
    if let Some(frame) = socket.pending.pop_front() {
        return frame;
    }
    next_raw_json(socket).await
}

/// Read the next frame from the wire only, ignoring buffered frames. Response
/// waits use this so a buffered event is never mistaken for the response (or
/// re-read forever); buffered frames stay queued in wire order because every
/// frame skipped here is appended after them.
async fn next_raw_json(socket: &mut TestSocket) -> Value {
    loop {
        // Liveness bound only (60s): on a heavily loaded shared host the gateway
        // tasks can be starved well past 10s without any frame being lost.
        match timeout(Duration::from_secs(60), socket.inner.next())
            .await
            .expect("gateway receive timed out")
            .expect("gateway socket ended unexpectedly")
            .expect("gateway socket failed")
        {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("gateway sent invalid JSON")
            }
            Message::Ping(payload) => socket.inner.send(Message::Pong(payload)).await.unwrap(),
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

async fn call_ok(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_raw_json(socket).await;
        if frame.get("method").is_some() {
            // Buffer, do not drop: a terminal event can precede this response
            // on the wire and later reads must still observe it in order.
            socket.pending.push_back(frame);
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

async fn call_error(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_raw_json(socket).await;
        if frame.get("method").is_some() {
            socket.pending.push_back(frame);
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

async fn connect_session(
    harness: &Harness,
    toolsets: Option<Value>,
) -> (TestSocket, String, Value) {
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
    let mut params = json!({"source": "tui", "title": "runner"});
    if let Some(toolsets) = toolsets {
        params["toolsets"] = toolsets;
    }
    let created = call_ok(&mut socket, 2, "session.create", params).await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    (socket, session_id, created)
}

async fn next_clarify_frame(socket: &mut TestSocket) -> Value {
    loop {
        let frame = next_json(socket).await;
        if frame["method"] == "clarify" {
            return frame;
        }
        assert_eq!(frame["jsonrpc"], "2.0");
    }
}

/// Next lifecycle event. Tool-turn events (`tool.start` / `tool.output` / `tool.complete`)
/// are additive server→client rows from the same turn; these lifecycle tests ignore them and
/// keep asserting the message/control sequence.
async fn next_event(socket: &mut TestSocket) -> Value {
    loop {
        let frame = next_json(socket).await;
        if frame["method"] == "event"
            && !frame["params"]["type"]
                .as_str()
                .unwrap_or_default()
                .starts_with("tool.")
        {
            return frame;
        }
    }
}

/// Read events until the terminal `message.complete`, returning every event frame seen.
async fn terminal_events(socket: &mut TestSocket) -> (Vec<Value>, Value) {
    let mut seen = Vec::new();
    loop {
        let frame = next_event(socket).await;
        let terminal = frame["params"]["type"] == "message.complete";
        seen.push(frame.clone());
        if terminal {
            return (seen, frame);
        }
    }
}

async fn answer(socket: &mut TestSocket, request_id: &str, result: Value) {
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
    // Liveness bound only (60s): under parallel load on a slow shared runner the
    // turn worker plus store/registry setup can take tens of seconds to commit.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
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
        if std::time::Instant::now() >= deadline {
            break;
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

    /// Block until the fixture has captured `count` complete provider requests. A
    /// request is captured after the client half-closes; the fixture then delays its
    /// response, so this is the deterministic point to race an RPC against a provider
    /// response that is still in flight.
    fn wait_for_requests(&self, count: usize) {
        // Liveness bound only (60s, matching `next_json`): under parallel
        // load the worker thread plus store/registry setup can take tens of
        // seconds of wall time to issue its first provider request, while
        // the request itself is never lost. Poll quickly so a healthy run
        // returns immediately; report fixture death explicitly.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if self.raw.lock().unwrap().len() >= count {
                return;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let captured = self.raw.lock().unwrap().len();
        panic!(
            "fixture did not capture {count} provider request(s) within 60s (captured {captured}; fixture thread {}; base_url {})",
            if self.join.is_finished() {
                "exited early"
            } else {
                "still running"
            },
            self.base_url
        );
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

fn http_response_with_content_type(content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn http_response(body: &str) -> String {
    http_response_with_content_type("application/json", body)
}

fn streaming_final_body(content: &str) -> String {
    let body = format!(
        "data: {}\n\n\
         data: {}\n\n\
         data: [DONE]\n\n",
        json!({"choices": [{"delta": {"content": content}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    );
    http_response_with_content_type("text/event-stream", &body)
}

fn write_http_chunk(stream: &mut std::net::TcpStream, body: &str) {
    write!(stream, "{:X}\r\n", body.len()).expect("write chunk size");
    stream.write_all(body.as_bytes()).expect("write chunk body");
    stream.write_all(b"\r\n").expect("write chunk boundary");
    stream.flush().expect("flush chunk");
}

struct StreamTailGate {
    release: Option<mpsc::Sender<()>>,
}

impl StreamTailGate {
    fn new(release: mpsc::Sender<()>) -> Self {
        Self {
            release: Some(release),
        }
    }

    fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

impl Drop for StreamTailGate {
    fn drop(&mut self) {
        self.release();
    }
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
    // Production-default deadlines (`GatewayProviderConfig::new`: 5s per
    // provider request, 60s per turn). A tighter artificial turn bound made
    // loaded-host runs fail with failure_reason=timeout ("tool turn deadline
    // expired") even though every round trip was healthy loopback work; the
    // pinned oracle's clarify wait defaults to 90s, so a 5s whole-turn bound
    // (including time parked awaiting the test's own answer) is tighter than
    // any contract under test. The dedicated timeout test overrides this.
    GatewayProviderConfig::new(base_url, "gateway-fixture")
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
            json!({"source": "tui", "toolsets": toolsets}),
        )
        .await;
        assert_eq!(error["code"], 4001, "{error}");
        assert_eq!(error["message"], "invalid_params");
    }

    let mismatch = call_error(
        &mut viewer,
        13,
        "session.create",
        json!({"source": "tui", "toolsets": ["clarify"], "model": "other-model"}),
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
        let mut params = json!({"source": "tui", "toolsets": ["clarify"]});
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
        json!({"source": "tui", "toolsets": []}),
    )
    .await;
    assert_eq!(created["messages"], json!([]));

    // code_execution is a separate explicit capability; both bounded
    // capabilities may be requested together without implying each other.
    let code = call_ok(
        &mut viewer,
        19,
        "session.create",
        json!({"source": "tui", "toolsets": ["code_execution"]}),
    )
    .await;
    assert!(code["session_id"].is_string());
    let both = call_ok(
        &mut viewer,
        20,
        "session.create",
        json!({"source": "tui", "toolsets": ["code_execution", "clarify"]}),
    )
    .await;
    assert!(both["session_id"].is_string());
    harness.shutdown().await;

    let harness = Harness::start(None).await;
    let (mut viewer, _session_id, _created) = connect_session(&harness, None).await;
    for (id, toolset) in [(19, "clarify"), (20, "code_execution")] {
        let error = call_error(
            &mut viewer,
            id,
            "session.create",
            json!({"source": "tui", "toolsets": [toolset]}),
        )
        .await;
        assert_eq!(error["code"], 4001);
        assert!(error["data"]["details"]
            .as_str()
            .unwrap()
            .contains("requires a configured gateway provider route"));
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_empty_toolset_session_uses_provider_turn() {
    let server = fixture_server(vec![fixture_response(streaming_final_body(
        "desktop-hello",
    ))]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let mut viewer = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut viewer).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let _ = call_ok(
        &mut viewer,
        1,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    let created = call_ok(
        &mut viewer,
        2,
        "session.create",
        json!({"source": "desktop", "title": "desktop-chat"}),
    )
    .await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello desktop", "input_id": "desktop-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started", "{receipt}");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .expect("admission id")
        .to_owned();
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    assert_eq!(start["params"]["seq"], 1);
    assert_eq!(start["params"]["admission_id"], admission_id);
    let delta = next_event(&mut viewer).await;
    assert_eq!(delta["params"]["type"], "message.delta");
    assert_eq!(delta["params"]["seq"], 2);
    assert_eq!(delta["params"]["admission_id"], admission_id);
    assert_eq!(delta["params"]["payload"]["text"], "desktop-hello");
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["seq"], 3);
    assert_eq!(complete["params"]["admission_id"], admission_id);
    assert_eq!(complete["params"]["payload"]["text"], "desktop-hello");
    assert_eq!(complete["params"]["payload"]["status"], "complete");
    let (requests, _raw_requests) = server.finish_with_raw();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["stream"], true);
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    assert_eq!(requests[0]["messages"][1]["content"], "hello desktop");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_empty_toolset_session_uses_provider_turn_and_streams() {
    let server = fixture_server(vec![fixture_response(streaming_final_body("gui-hello"))]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let mut viewer = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut viewer).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let _ = call_ok(
        &mut viewer,
        1,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    let created = call_ok(
        &mut viewer,
        2,
        "session.create",
        json!({"source": "gui", "title": "gui-chat"}),
    )
    .await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello gui", "input_id": "gui-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started", "{receipt}");
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    let delta = next_event(&mut viewer).await;
    assert_eq!(delta["params"]["type"], "message.delta");
    assert_eq!(delta["params"]["payload"]["text"], "gui-hello");
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "gui-hello");
    let (requests, _raw_requests) = server.finish_with_raw();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["stream"], true);
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    assert_eq!(requests[0]["messages"][1]["content"], "hello gui");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_provider_streams_first_delta_before_tail_and_commits_once() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind incremental fixture");
    let address = listener.local_addr().expect("incremental fixture address");
    let (request_sender, request_receiver) = mpsc::channel::<Vec<u8>>();
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    let mut tail_gate = StreamTailGate::new(release_sender);
    let join = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        let mut request = Vec::new();
        stream
            .read_to_end(&mut request)
            .expect("read provider request");
        request_sender
            .send(request)
            .expect("capture provider request");
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .expect("write stream headers");
        stream.flush().expect("flush stream headers");
        write_http_chunk(
            &mut stream,
            "data: {\"choices\":[{\"delta\":{\"content\":\"stream-head\"},\"finish_reason\":null}]}\n\n",
        );
        release_receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("test releases provider tail");
        write_http_chunk(
            &mut stream,
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"-tail\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":2},\"total_tokens\":12}}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        stream.write_all(b"0\r\n\r\n").expect("finish chunked body");
        stream.flush().expect("flush stream tail");
    });

    let harness = Harness::start(Some(capability_provider(format!("http://{address}")))).await;
    let mut viewer = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut viewer).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let _ = call_ok(
        &mut viewer,
        1,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    let created = call_ok(
        &mut viewer,
        2,
        "session.create",
        json!({"source": "desktop", "title": "desktop-stream"}),
    )
    .await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello desktop", "input_id": "desktop-stream-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started", "{receipt}");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .expect("admission id")
        .to_owned();
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    assert_eq!(start["params"]["seq"], 1);
    assert_eq!(start["params"]["admission_id"], admission_id);

    let first = timeout(Duration::from_secs(5), next_event(&mut viewer))
        .await
        .expect("first delta must arrive while the provider still holds its tail");
    assert_eq!(first["params"]["type"], "message.delta");
    assert_eq!(first["params"]["seq"], 2);
    assert_eq!(first["params"]["execution_generation"], 1);
    assert_eq!(first["params"]["admission_id"], admission_id);
    assert_eq!(first["params"]["payload"]["text"], "stream-head");

    let request = request_body(
        &request_receiver
            .try_recv()
            .expect("provider request captured before the first delta"),
    );
    assert_eq!(request["stream"], true);
    let messages = request["messages"].as_array().expect("request messages");
    assert_eq!(
        messages.len(),
        2,
        "gateway-owned stream sends system prompt plus the admitted prompt"
    );
    assert_eq!(messages[0]["role"], "system");
    assert!(messages[0]["content"]
        .as_str()
        .expect("system content")
        .contains("Hermex"));
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hello desktop");

    tail_gate.release();
    let second = next_event(&mut viewer).await;
    assert_eq!(second["params"]["type"], "message.delta");
    assert_eq!(second["params"]["seq"], 3);
    assert_eq!(second["params"]["admission_id"], admission_id);
    assert_eq!(second["params"]["payload"]["text"], "-tail");
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["seq"], 4);
    assert_eq!(complete["params"]["execution_generation"], 1);
    assert_eq!(complete["params"]["admission_id"], admission_id);
    assert_eq!(complete["params"]["payload"]["status"], "complete");
    assert_eq!(complete["params"]["payload"]["text"], "stream-head-tail");
    assert!(complete["params"]["payload"]["failure_reason"].is_null());
    join.join().expect("incremental fixture thread");

    let (_durable_id, durable) = durable_session(&harness.root);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        vec!["user", "assistant"],
        "streaming final commit must not duplicate the assistant row"
    );
    assert_eq!(durable.messages[1].content, "stream-head-tail");

    let replay = call_ok(
        &mut viewer,
        4,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    assert_eq!(replay["count"], 4);
    let events = replay["events"].as_array().expect("replayed events");
    let types = events
        .iter()
        .map(|event| event["type"].as_str().expect("event type"))
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        vec![
            "message.start",
            "message.delta",
            "message.delta",
            "message.complete"
        ]
    );
    let sequences = events
        .iter()
        .map(|event| event["seq"].as_u64().expect("event sequence"))
        .collect::<Vec<_>>();
    assert_eq!(sequences, vec![1, 2, 3, 4]);
    for event in events {
        assert_eq!(event["admission_id"], admission_id);
        assert_eq!(event["execution_generation"], 1);
    }

    let usage = call_ok(
        &mut viewer,
        5,
        "session.usage",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(usage["calls"], 1);
    assert_eq!(usage["input"], 7);
    assert_eq!(usage["output"], 3);
    assert_eq!(usage["prompt"], 9);
    assert_eq!(usage["total"], 12);
    assert_eq!(usage["cache_read"], 2);
    assert_eq!(usage["message_count"], 2);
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
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    assert_eq!(requests[0]["messages"][1]["role"], "user");
    assert_eq!(requests[0]["messages"][1]["content"], "hello");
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
    // The negotiated capability is the entire surface: exactly `clarify`, never the
    // production probe, file, process, web, cron, memory, or skill tools.
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "clarify");
    assert!(!definitions
        .iter()
        .any(|definition| definition["function"]["name"] == "port_probe_echo"));
    let clarify_result: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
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
    let rejected: Value = serde_json::from_str(
        requests[1]["messages"][4]["content"]
            .as_str()
            .expect("rejected result content"),
    )
    .expect("rejected result JSON");
    assert_eq!(rejected["code"], "unknown_tool");
    assert!(!rejected.to_string().contains("AFTER"));

    // Answer-first remains valid: the completed admission replays its terminal receipt and
    // a late cancel adds no second lifecycle event.
    let late_cancel = call_ok(
        &mut viewer,
        7,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(late_cancel["status"], "terminal");
    assert_eq!(late_cancel["outcome"], "complete");
    assert_eq!(
        call_ok(&mut viewer, 8, "ping", json!({})).await,
        json!({"pong": true})
    );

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
async fn capability_surface_is_clarify_only_and_rejects_filesystem_tools() {
    // `write_file` is a real oracle tool with a real handler in the production registry.
    // On a `clarify`-only session it must not be defined and its call must be rejected
    // before the handler can create anything in the profile workspace.
    let write_arguments = json!({
        "path": "capability-escaped.txt",
        "content": "SENTINEL"
    })
    .to_string();
    let server = fixture_server(vec![
        fixture_response(tool_call_body(
            &[("call_write", "write_file", &write_arguments)],
            None,
        )),
        fixture_response(final_body("after-rejection")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "try files", "input_id": "surface-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 2, "unexpected lifecycle: {events:?}");
    assert_eq!(events[0]["params"]["type"], "message.start");
    assert_eq!(terminal["params"]["payload"]["status"], "complete");
    assert_eq!(terminal["params"]["payload"]["text"], "after-rejection");
    assert!(!harness.root.join("capability-escaped.txt").exists());

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "clarify");
    let rejected: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("rejected tool result"),
    )
    .expect("rejected tool result JSON");
    assert_eq!(rejected["code"], "not_implemented");
    assert!(!rejected.to_string().contains("SENTINEL"));

    let durable = wait_durable(&harness.root, 4);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert_eq!(durable.messages[2].tool_name.as_deref(), Some("write_file"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_execution_capability_exposes_and_runs_execute_code() {
    // The separate code_execution capability is the only surface: execute_code
    // is defined, the call runs in the bounded local sandbox, and the provider
    // sees a real tool result before its final answer. `clarify` is not implied.
    let execute_arguments = json!({"code": "print('script-ok')"}).to_string();
    let server = fixture_server(vec![
        fixture_response(tool_call_body(
            &[("call_code", "execute_code", &execute_arguments)],
            None,
        )),
        fixture_response(final_body("after-script")),
    ]);
    let harness = Harness::start(Some(
        GatewayProviderConfig::new(server.base_url.clone(), "gateway-fixture")
            .with_timeouts(Duration::from_secs(5), Duration::from_secs(30)),
    ))
    .await;
    let (mut viewer, session_id, created) =
        connect_session(&harness, Some(json!(["code_execution"]))).await;
    assert_eq!(created["info"]["model"], "gateway-fixture");

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "run code", "input_id": "code-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 2, "unexpected lifecycle: {events:?}");
    assert_eq!(events[0]["params"]["type"], "message.start");
    assert_eq!(terminal["params"]["payload"]["status"], "complete");
    assert_eq!(terminal["params"]["payload"]["text"], "after-script");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "execute_code");
    assert!(!requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "clarify"));
    let script_result: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("tool result content"),
    )
    .expect("execute_code result JSON");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(script_result["status"], "success", "{script_result}");
        assert_eq!(script_result["exit_code"], 0);
        assert_eq!(script_result["tool_calls_made"], 0);
        assert_eq!(script_result["kernel"]["persistent"], false);
        assert!(script_result["output"]
            .as_str()
            .expect("script output")
            .contains("script-ok"));
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(script_result["code"], "handler_error", "{script_result}");
        assert!(
            script_result["error"]
                .as_str()
                .expect("refusal error")
                .contains("execute_code has no OS-enforced sandbox on this platform"),
            "{script_result}"
        );
        assert!(script_result.get("output").is_none(), "{script_result}");
    }

    let durable = wait_durable(&harness.root, 4);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert_eq!(
        durable.messages[2].tool_name.as_deref(),
        Some("execute_code")
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_turn_does_not_load_ambient_web_credentials() {
    // A listener stands in for an ambient SearXNG/Jina endpoint. If the gateway turn
    // still built the production registry, `web_search` would be defined, its call would
    // reach this listener, and the test would observe a connection. The capability
    // turn must expose only `clarify`, reject the catalogued web call, and never load
    // the environment seams.
    let sentinel = TcpListener::bind("127.0.0.1:0").expect("ambient sentinel bind");
    sentinel
        .set_nonblocking(true)
        .expect("sentinel nonblocking");
    let address = sentinel.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_thread = Arc::clone(&hits);
    let stop_thread = Arc::clone(&stop);
    let sentinel_thread = thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match sentinel.accept() {
                Ok((_stream, _)) => {
                    hits_thread.fetch_add(1, Ordering::Relaxed);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let _env = EnvGuard::set(&[
        ("SEARXNG_URL", &format!("http://{address}")),
        ("JINA_READER_URL", &format!("http://{address}")),
        ("JINA_API_KEY", "sentinel-key"),
    ]);

    let server = fixture_server(vec![
        fixture_response(tool_call_body(
            &[("call_web", "web_search", r#"{"query":"ambient"}"#)],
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
            json!({"session_id": session_id, "text": "web?", "input_id": "ambient-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let (_, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(terminal["params"]["payload"]["status"], "complete");
    assert_eq!(terminal["params"]["payload"]["text"], "done");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "clarify");
    let rejected: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("rejected web result"),
    )
    .expect("rejected web result JSON");
    assert_eq!(rejected["code"], "not_implemented");
    stop.store(true, Ordering::Relaxed);
    sentinel_thread.join().expect("sentinel thread");
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "an ambient web endpoint was contacted"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_cancel_and_completion_have_exactly_one_terminal_winner() {
    let server = fixture_server(vec![
        FixtureResponse {
            body: final_body("late-completion"),
            delay: Duration::from_millis(400),
        },
        fixture_response(final_body("fast-completion")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    // Cancellation wins: the provider response is still delayed when the cancel is
    // admitted, so the worker's later Ok(text) must not overwrite the receipt or
    // commit an assistant row.
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({
                "session_id": session_id,
                "text": "first",
                "submission_id": "race-submission-1",
                "input_id": "race-1"
            }),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(receipt["result"]["status"], "started");
    assert_eq!(
        next_event(&mut viewer).await["params"]["type"],
        "message.start"
    );
    server.wait_for_requests(1);
    let cancelled = call_ok(
        &mut viewer,
        4,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(cancelled["status"], "terminal");
    assert_eq!(cancelled["outcome"], "cancelled");
    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 1, "cancel must emit one terminal event");
    assert_eq!(terminal["params"]["payload"]["status"], "cancelled");
    assert_eq!(terminal["params"]["payload"]["text"], "");
    assert_eq!(terminal["params"]["admission_id"], admission_id);
    viewer.send(request(5, "ping", json!({}))).await.unwrap();
    let frame = next_json(&mut viewer).await;
    assert_eq!(
        frame["id"], 5,
        "a duplicate terminal event arrived: {frame}"
    );
    assert_eq!(frame["result"], json!({"pong": true}));

    let fetched = call_ok(
        &mut viewer,
        6,
        "prompt.receipt",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(fetched["status"], "terminal");
    assert_eq!(fetched["outcome"], "cancelled");
    let resumed = call_ok(
        &mut viewer,
        7,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["running"], false);
    assert_eq!(resumed["message_count"], 1);
    let durable = wait_durable(&harness.root, 1);
    assert_eq!(durable.messages.len(), 1);
    assert_eq!(durable.messages[0].role, "user");

    // Completion wins: a cancel arriving after the terminal completion replays the
    // completed receipt and never emits a second event.
    viewer
        .send(request(
            8,
            "prompt.submit",
            json!({
                "session_id": session_id,
                "text": "second",
                "submission_id": "race-submission-2",
                "input_id": "race-2"
            }),
        ))
        .await
        .unwrap();
    let second = next_json(&mut viewer).await;
    assert_eq!(second["result"]["status"], "started");
    let second_admission = second["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        next_event(&mut viewer).await["params"]["type"],
        "message.start"
    );
    let (_, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(terminal["params"]["payload"]["text"], "fast-completion");
    assert_eq!(terminal["params"]["payload"]["status"], "complete");
    let late_cancel = call_ok(
        &mut viewer,
        9,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": second_admission}),
    )
    .await;
    assert_eq!(late_cancel["status"], "terminal");
    assert_eq!(late_cancel["outcome"], "complete");
    viewer.send(request(10, "ping", json!({}))).await.unwrap();
    let frame = next_json(&mut viewer).await;
    assert_eq!(frame["id"], 10, "a second terminal event arrived: {frame}");

    let resumed = call_ok(
        &mut viewer,
        11,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["message_count"], 3);
    let roles = resumed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "user", "assistant"]);
    let durable = wait_durable(&harness.root, 3);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "user", "assistant"]);
    assert_eq!(durable.messages[2].content, "fast-completion");
    assert_eq!(server.finish().len(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_tool_round_is_not_persisted_after_cancellation() {
    let server = fixture_server(vec![
        FixtureResponse {
            body: tool_call_body(
                &[(
                    "call_cancelled",
                    "port_probe_echo",
                    r#"{"message":"late-round","uppercase":true}"#,
                )],
                None,
            ),
            delay: Duration::from_millis(400),
        },
        fixture_response(tool_call_body(
            &[(
                "call_completed",
                "port_probe_echo",
                r#"{"message":"after-cancel","uppercase":true}"#,
            )],
            None,
        )),
        fixture_response(final_body("completion-first")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    // Cancellation wins while the provider round that will return a tool call is delayed.
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "cancel this round", "input_id": "fence-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        next_event(&mut viewer).await["params"]["type"],
        "message.start"
    );
    server.wait_for_requests(1);
    let cancelled = call_ok(
        &mut viewer,
        4,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(cancelled["outcome"], "cancelled");

    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 1, "cancel must emit one terminal event");
    assert_eq!(terminal["params"]["payload"]["status"], "cancelled");
    assert_eq!(terminal["params"]["admission_id"], admission_id);
    assert_eq!(
        call_ok(&mut viewer, 5, "ping", json!({})).await,
        json!({"pong": true})
    );

    // The delayed tool-call response is released after the cancel receipt. Neither the live
    // snapshot nor the durable transcript may gain the assistant tool-call row or a tool result.
    let live = call_ok(
        &mut viewer,
        6,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(live["running"], false);
    assert_eq!(live["message_count"], 1);
    assert_eq!(live["messages"][0]["role"], "user");

    let durable = wait_durable(&harness.root, 1);
    assert_eq!(durable.messages.len(), 1);
    assert_eq!(durable.messages[0].role, "user");
    assert!(durable.messages.iter().all(|message| {
        message.tool_calls.is_none()
            && message.tool_name.is_none()
            && message.tool_call_id.is_none()
    }));

    // Completion-first remains valid: an ordinary tool round still commits both the assistant
    // call row and its paired result before the final assistant row.
    viewer
        .send(request(
            7,
            "prompt.submit",
            json!({"session_id": session_id, "text": "complete this round", "input_id": "fence-2"}),
        ))
        .await
        .unwrap();
    let second = next_json(&mut viewer).await;
    assert_eq!(second["result"]["status"], "started");
    assert_eq!(
        next_event(&mut viewer).await["params"]["type"],
        "message.start"
    );
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["status"], "complete");
    assert_eq!(complete["params"]["payload"]["text"], "completion-first");

    let durable = wait_durable(&harness.root, 5);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        vec!["user", "user", "assistant", "tool", "assistant"]
    );
    let calls = durable.messages[2]
        .tool_calls
        .as_ref()
        .expect("assistant tool calls");
    assert_eq!(calls[0]["id"], "call_completed");
    assert_eq!(
        durable.messages[3].tool_call_id.as_deref(),
        Some("call_completed")
    );
    assert!(durable.messages.iter().all(|message| {
        message.tool_call_id.as_deref() != Some("call_cancelled")
            && message
                .tool_calls
                .as_ref()
                .is_none_or(|calls| calls[0]["id"] != "call_cancelled")
    }));
    let requests = server.finish();
    assert_eq!(requests.len(), 3);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_clarify_rejects_a_late_answer_and_keeps_one_terminal_outcome() {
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
            json!({
                "session_id": session_id,
                "text": "cancel the question",
                "input_id": "clarify-cancel-1"
            }),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        next_event(&mut viewer).await["params"]["type"],
        "message.start"
    );
    let frame = next_clarify_frame(&mut viewer).await;
    let request_id = frame["id"].as_str().expect("clarify request id").to_owned();

    let cancelled = call_ok(
        &mut viewer,
        4,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(cancelled["status"], "terminal");
    assert_eq!(cancelled["outcome"], "cancelled");

    // Cancellation invalidated the pending control before returning the receipt.
    let status = call_ok(
        &mut viewer,
        5,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id}),
    )
    .await;
    assert_eq!(status["state"], "cancelled");

    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 1, "cancel must emit one terminal event");
    assert_eq!(terminal["params"]["payload"]["status"], "cancelled");
    assert_eq!(terminal["params"]["admission_id"], admission_id);

    // The previously issued response frame arrives after the cancel receipt. It must be
    // dropped without settling the control or writing an answered tool result.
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
    let status = call_ok(
        &mut viewer,
        7,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id}),
    )
    .await;
    assert_eq!(status["state"], "cancelled");

    let replay = call_ok(
        &mut viewer,
        8,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    let events = replay["events"].as_array().expect("replayed events");
    let terminals = events
        .iter()
        .filter(|event| event["type"] == "message.complete")
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1, "exactly one terminal lifecycle outcome");
    assert_eq!(terminals[0]["payload"]["status"], "cancelled");
    assert_eq!(terminals[0]["admission_id"], admission_id);

    let live = call_ok(
        &mut viewer,
        9,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(live["running"], false);
    assert_eq!(live["message_count"], 1);
    assert_eq!(live["open_requests"], json!([]));

    let durable = wait_durable(&harness.root, 1);
    assert_eq!(durable.messages.len(), 1);
    assert_eq!(durable.messages[0].role, "user");
    let persisted = durable
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<String>();
    assert!(!persisted.contains("submitted"));
    assert!(!persisted.contains("answered"));
    let _ = server.finish();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_success_is_terminal_and_uses_one_transcript_policy() {
    let server = fixture_server(vec![fixture_response(final_body(""))]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "empty", "input_id": "empty-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let admission_id = receipt["result"]["admission_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (events, terminal) = terminal_events(&mut viewer).await;
    assert_eq!(events.len(), 2);
    assert_eq!(terminal["params"]["payload"]["status"], "complete");
    assert_eq!(terminal["params"]["payload"]["text"], "");

    let resumed = call_ok(
        &mut viewer,
        4,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["running"], false);
    assert_eq!(resumed["message_count"], 1);
    assert_eq!(resumed["messages"][0]["role"], "user");
    let durable = wait_durable(&harness.root, 1);
    assert_eq!(durable.messages.len(), 1);
    assert_eq!(durable.messages[0].role, "user");
    let receipt = call_ok(
        &mut viewer,
        5,
        "prompt.receipt",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "complete");
    assert_eq!(server.finish().len(), 1);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_default_session_carries_profile_system_prompt_and_production_tools() {
    let server = fixture_server(vec![fixture_response(streaming_final_body("soul-ok"))]);
    let harness = Harness::start(Some(GatewayProviderConfig::new(
        server.base_url.clone(),
        "gateway-fixture",
    )))
    .await;
    fs::write(
        harness.root.join("SOUL.md"),
        "SOUL-MARKER: You are Hermex.\n",
    )
    .unwrap();
    fs::create_dir_all(harness.root.join("memories")).unwrap();
    fs::write(
        harness.root.join("memories").join("MEMORY.md"),
        "memory fact: prefers short answers\n",
    )
    .unwrap();
    fs::create_dir_all(harness.root.join("skills").join("demo-skill")).unwrap();
    fs::write(
        harness
            .root
            .join("skills")
            .join("demo-skill")
            .join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill.\n---\nDemo body.\n",
    )
    .unwrap();

    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let _ = call_ok(
        &mut socket,
        1,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    let created = call_ok(
        &mut socket,
        2,
        "session.create",
        json!({"source": "desktop", "title": "desktop-default"}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    socket
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "who are you", "input_id": "soul-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut socket).await;
    assert_eq!(receipt["result"]["status"], "started", "{receipt}");
    let (_, terminal) = terminal_events(&mut socket).await;
    assert_eq!(
        terminal["params"]["payload"]["status"], "complete",
        "{terminal}"
    );
    assert_eq!(terminal["params"]["payload"]["text"], "soul-ok");

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    let messages = requests[0]["messages"].as_array().expect("messages array");
    assert_eq!(messages[0]["role"], "system");
    let system = messages[0]["content"].as_str().expect("system content");
    assert!(system.contains("SOUL-MARKER: You are Hermex."), "{system}");
    assert!(
        system.contains("memory fact: prefers short answers"),
        "{system}"
    );
    assert!(system.contains("demo-skill"), "{system}");
    let names: Vec<&str> = requests[0]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|definition| definition["function"]["name"].as_str())
        .collect();
    for expected in [
        "memory",
        "skills_list",
        "skill_view",
        "read_file",
        "terminal",
    ] {
        assert!(
            names.contains(&expected),
            "production tool {expected} missing from {names:?}"
        );
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_quota_failure_precedes_the_durable_assistant_commit() {
    // Eight bounded provider texts stay under MAX_SESSION_TEXT_BYTES; the ninth crosses
    // it once the user rows are charged too. The failed completion must exist in neither
    // transcript: otherwise an error receipt is paired with a durable assistant success.
    // 500,000 bytes keeps each live event under the 512 KiB outbound frame bound while
    // still crossing the 4 MiB session text quota on the ninth turn.
    let payload = "x".repeat(500_000);
    let server = fixture_server(
        (0..9)
            .map(|_| fixture_response(final_body(&payload)))
            .collect(),
    );
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;

    let mut last_admission = String::new();
    for turn in 0..9 {
        viewer
            .send(request(
                3 + turn,
                "prompt.submit",
                json!({
                    "session_id": session_id,
                    "text": format!("quota-{turn}"),
                    "input_id": format!("quota-{turn}")
                }),
            ))
            .await
            .unwrap();
        let receipt = next_json(&mut viewer).await;
        assert_eq!(receipt["result"]["status"], "started");
        last_admission = receipt["result"]["admission_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (events, terminal) = terminal_events(&mut viewer).await;
        if turn < 8 {
            assert_eq!(
                terminal["params"]["payload"]["status"], "complete",
                "turn {turn} failed: {terminal}"
            );
            assert_eq!(
                terminal["params"]["payload"]["text"]
                    .as_str()
                    .unwrap()
                    .len(),
                payload.len()
            );
        } else {
            assert!(
                events
                    .iter()
                    .any(|event| event["params"]["type"] == "error"),
                "quota failure must emit an error event: {events:?}"
            );
            assert_eq!(terminal["params"]["payload"]["status"], "error");
            assert_eq!(
                terminal["params"]["payload"]["failure_reason"],
                "quota_exceeded"
            );
            assert_eq!(terminal["params"]["payload"]["text"], "");
        }
    }
    viewer.send(request(20, "ping", json!({}))).await.unwrap();
    let frame = next_json(&mut viewer).await;
    assert_eq!(
        frame["id"], 20,
        "unexpected event after quota terminal: {frame}"
    );
    let receipt = call_ok(
        &mut viewer,
        21,
        "prompt.receipt",
        json!({"session_id": session_id, "admission_id": last_admission}),
    )
    .await;
    assert_eq!(receipt["outcome"], "quota_exceeded");

    // The live snapshot itself would exceed the bounded outbound frame with eight
    // 500 KiB rows, so request the count only and compare the durable transcript.
    let resumed = call_ok(
        &mut viewer,
        22,
        "session.resume",
        json!({"session_id": session_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(resumed["running"], false);
    assert_eq!(resumed["message_count"], 17);
    let durable = wait_durable(&harness.root, 17);
    let mut expected = Vec::new();
    for _ in 0..8 {
        expected.push("user");
        expected.push("assistant");
    }
    expected.push("user");
    let durable_roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(durable_roles, expected);
    assert_eq!(durable.messages.last().unwrap().role, "user");
    assert_eq!(server.finish().len(), 9);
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

    // The close may land before the clarify handler opens (a prepare-stage refusal) or while it
    // is parked (a cancelled control outcome). Neither is an answer, and the gateway tool-round
    // fence refuses the cancelled round once the session/terminal claim has won.
    let durable = wait_durable(&harness.root, 1);
    let roles = durable
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user"]);
    assert!(!durable.messages[0].content.contains("\"submitted\""));
    assert!(!durable.messages[0].content.contains("\"answered\""));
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
    assert_eq!(requests[0]["messages"][1]["content"], "one");
    assert_eq!(requests[1]["messages"][1]["content"], "two");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plaintext_remote_or_credential_bearing_provider_routes_are_rejected() {
    for (base_url, expected) in [
        ("http://10.2.3.4:8080", "loopback"),
        ("http://example.com:8080", "loopback"),
        ("http://user:pass@127.0.0.1:8080", "unsupported components"),
        ("https://user:pass@example.com", "unsupported components"),
    ] {
        let config = GatewayProviderConfig::new(base_url, "gateway-fixture");
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.contains(expected),
            "{base_url} rejection was {error:?}, expected {expected:?}"
        );
    }
    // Loopback plaintext and any TLS route (loopback or remote) are allowed:
    // https carries the credential inside a verified session.
    for base_url in [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://localhost:8080",
        "https://127.0.0.1:8080",
        "https://api.example.test",
    ] {
        assert!(
            GatewayProviderConfig::new(base_url, "gateway-fixture")
                .validate()
                .is_ok(),
            "{base_url} should be accepted"
        );
    }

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_secret_round_trip_saves_privately_and_returns_reference() {
    let server = fixture_server(vec![
        fixture_response(tool_call_body(
            &[(
                "call_secret",
                "request_secret",
                r#"{"name":"GITHUB_TOKEN","reason":"Create the release"}"#,
            )],
            None,
        )),
        fixture_response(final_body("done")),
    ]);
    let harness = Harness::start(Some(capability_provider(server.base_url.clone()))).await;
    // Install the secure-input plugin manifest into the profile: the tool registers on a
    // `clarify` session without the client negotiating a new toolset.
    let plugin_dir = harness.root.join("plugins").join("secure-input");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.yaml"),
        "name: secure-input\nversion: \"1.0.0\"\n",
    )
    .unwrap();

    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "please ask", "input_id": "secret-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");

    let frame = loop {
        let frame = next_json(&mut viewer).await;
        if frame["method"] == "secret" {
            break frame;
        }
        assert_eq!(frame["jsonrpc"], "2.0", "unexpected frame {frame}");
    };
    let request_id = frame["id"].as_str().expect("secret request id").to_owned();
    assert!(request_id.starts_with("srq-"));
    assert_eq!(frame["params"]["session_id"], session_id);
    assert_eq!(frame["params"]["kind"], "secret");
    assert_eq!(frame["params"]["env_var"], "GITHUB_TOKEN");
    assert_eq!(frame["params"]["prompt"], "Create the release");

    // The provider turn and its parked tool worker are off the gateway event loop.
    assert_eq!(
        call_ok(&mut viewer, 4, "ping", json!({})).await,
        json!({"pong": true})
    );

    // A second authenticated session cannot settle this turn, even with the exact id.
    let (mut foreign, _foreign_session, _) = connect_session(&harness, None).await;
    answer(&mut foreign, &request_id, json!({"value": "ghp_foreign"})).await;
    assert_eq!(
        call_ok(&mut viewer, 5, "ping", json!({})).await,
        json!({"pong": true})
    );

    answer(
        &mut viewer,
        &request_id,
        json!({"value": "ghp_gateway_secret_123456"}),
    )
    .await;

    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "done");
    assert_eq!(complete["params"]["payload"]["status"], "complete");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    let names = definitions
        .iter()
        .filter_map(|definition| definition["function"]["name"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"clarify"), "{names:?}");
    assert!(names.contains(&"request_secret"), "{names:?}");
    assert!(names.contains(&"list_secrets"), "{names:?}");

    let tool_content = requests[1]["messages"][3]["content"]
        .as_str()
        .expect("tool result content");
    let result: Value = serde_json::from_str(tool_content).expect("tool result JSON");
    assert_eq!(result["ok"], true);
    assert_eq!(result["secret_ref"], "{{secret:GITHUB_TOKEN}}");
    assert!(
        !tool_content.contains("ghp_gateway_secret_123456"),
        "{tool_content}"
    );

    let _ = wait_durable(&harness.root, 3);
    let (durable_id, durable) = durable_session(&harness.root);
    assert_eq!(
        durable.messages[2].tool_name.as_deref(),
        Some("request_secret")
    );
    assert!(!durable.messages[2]
        .content
        .contains("ghp_gateway_secret_123456"));
    assert!(durable.messages[2]
        .content
        .contains("{{secret:GITHUB_TOKEN}}"));

    let (resolved, missing) = hermes_agent_rs::secure_input::resolve(
        &harness.root,
        "Bearer {{secret:GITHUB_TOKEN}}",
        &durable_id,
        None,
    );
    assert_eq!(resolved, "Bearer ghp_gateway_secret_123456");
    assert!(missing.is_empty());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_http_failure_names_route_and_logs_context() {
    let body = r#"{"error":{"message":"fixture remote unavailable"}}"#;
    let response = format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let server = fixture_server(vec![fixture_response(response)]);
    let profile_root = std::env::temp_dir().join(format!(
        "hermes-rs-gateway-provider-profile-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&profile_root).unwrap();
    fs::write(
        profile_root.join("custom-endpoints.json"),
        serde_json::to_string(&json!([{
            "id": "deploy",
            "name": "Deploy",
            "base_url": server.base_url,
            "api_mode": "chat_completions",
            "discover_models": false,
            "model": "zai-org/glm-5.3-flash",
            "models": ["zai-org/glm-5.3-flash"]
        }]))
        .unwrap(),
    )
    .unwrap();
    let profile = ProfileHome {
        root: profile_root.clone(),
        home: profile_root.clone(),
        name: "default".to_owned(),
    };
    let provider = GatewayProviderConfig::new(server.base_url.clone(), "zai-org/glm-5.3-flash")
        .with_provider("deploy")
        .with_profile_home(profile);
    let harness = Harness::start(Some(provider)).await;
    let (mut viewer, session_id, _created) =
        connect_session(&harness, Some(json!(["clarify"]))).await;
    viewer
        .send(request(
            3,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello", "input_id": "provider-503"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut viewer).await;
    assert_eq!(receipt["result"]["status"], "started");
    let start = next_event(&mut viewer).await;
    assert_eq!(start["params"]["type"], "message.start");
    let error = next_event(&mut viewer).await;
    assert_eq!(error["params"]["type"], "error");
    let message = error["params"]["payload"]["message"].as_str().unwrap();
    assert!(message.contains("provider \"deploy\""), "{message}");
    assert!(message.contains(&server.base_url), "{message}");
    assert!(message.contains("503"), "{message}");
    assert!(!message.contains("local provider returned"), "{message}");
    assert!(
        !message.contains("fixture remote unavailable"),
        "provider body must not leak: {message}"
    );
    let complete = next_event(&mut viewer).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["status"], "error");
    assert_eq!(
        complete["params"]["payload"]["failure_reason"],
        "provider_error"
    );

    let log = fs::read_to_string(harness.root.join("desktop-bridge.log"))
        .expect("provider failure is logged locally");
    let entry: Value = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["kind"] == "provider-error")
        .expect("provider-error log line");
    assert_eq!(entry["provider"], "deploy");
    assert_eq!(entry["model"], "zai-org/glm-5.3-flash");
    assert_eq!(entry["base_url"], server.base_url);
    assert_eq!(entry["provider_scope"], "local");
    assert_eq!(entry["status"], 503);
    assert_eq!(entry["reason"], "provider_error");
    assert_eq!(entry["profile"], "default");
    assert!(entry["session_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert!(server.finish().len() == 1);
    let _ = fs::remove_dir_all(&profile_root);
    harness.shutdown().await;
}
