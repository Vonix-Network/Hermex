//! Loopback witnesses for the gateway core lane: tickets/identity, session lifecycle
//! (pending admission, replay gaps, detach, close), controls/prompt settlement, steering, and
//! the lifecycle verbs that map to this candidate's stores.
//!
//! Every wire test drives the real authenticated loopback WebSocket and the production dispatch
//! path. Provider turns use a loopback OpenAI-compatible fixture only; no public network,
//! credential, or external effect is used.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, TicketError, TicketPurpose, TicketStore,
    GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{now_seconds, SessionResume, SessionStore};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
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
            "hermes-rs-gateway-core-{}-{}",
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
            instance_id: "gateway-core-fixture".to_owned(),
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
                .run_until(async move {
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

/// Buffers event/notification frames read while awaiting a response, because the gateway
/// queues lifecycle events on the same socket as the response.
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

async fn next_raw_json(socket: &mut TestSocket) -> Value {
    loop {
        match timeout(Duration::from_secs(30), socket.inner.next())
            .await
            .expect("gateway receive timed out")
            .expect("gateway socket ended unexpectedly")
            .expect("gateway socket failed")
        {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("gateway sent invalid JSON")
            }
            Message::Ping(payload) => socket.inner.send(Message::Pong(payload)).await.unwrap(),
            Message::Pong(_) | Message::Frame(_) => {}
            other => panic!("unexpected gateway frame: {other:?}"),
        }
    }
}

fn request(id: i64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
    )
}

async fn call_frame(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_raw_json(socket).await;
        if frame.get("id") == Some(&json!(id)) {
            return frame;
        }
        socket.pending.push_back(frame);
    }
}

async fn call_ok(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    let frame = call_frame(socket, id, method, params).await;
    assert!(
        frame.get("error").is_none(),
        "{method} failed: {}",
        frame["error"]
    );
    frame["result"].clone()
}

async fn call_error(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    let frame = call_frame(socket, id, method, params).await;
    assert!(
        frame.get("result").is_none(),
        "{method} unexpectedly succeeded"
    );
    frame["error"].clone()
}

async fn connect_ready(harness: &Harness) -> TestSocket {
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket
}

async fn create_session(socket: &mut TestSocket, id: i64, params: Value) -> String {
    call_ok(socket, id, "session.create", params).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn next_event(socket: &mut TestSocket) -> Value {
    loop {
        let frame = next_json(socket).await;
        if frame["method"] == "event" {
            return frame;
        }
        socket.pending.push_back(frame);
    }
}

fn assert_error_reason(error: &Value, code: i32, reason: &str) {
    assert_eq!(error["code"], code, "unexpected code: {error}");
    assert_eq!(
        error["data"]["reason"], reason,
        "unexpected reason: {error}"
    );
}

fn profile_home(root: &Path) -> ProfileHome {
    ProfileHome {
        root: root.to_path_buf(),
        home: root.to_path_buf(),
        name: "default".to_owned(),
    }
}

fn wait_durable(root: &Path, expected_rows: usize) -> SessionResume {
    for _ in 0..300 {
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

fn final_body(content: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json!({
            "choices": [{"message": {"content": content}, "finish_reason": "stop"}]
        })
        .to_string()
        .len(),
        json!({
            "choices": [{"message": {"content": content}, "finish_reason": "stop"}]
        })
    )
}

struct FixtureServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FixtureServer {
    fn wait_for_requests(&self, count: usize) {
        for _ in 0..3_000 {
            if self.requests.lock().unwrap().len() >= count {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("fixture did not capture {count} provider request(s)");
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn fixture_server(responses: Vec<FixtureResponse>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    listener.set_nonblocking(true).unwrap();
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let join = thread::spawn(move || {
        let mut index = 0usize;
        while !stopped.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut request = Vec::new();
                    if stream.read_to_end(&mut request).is_err() {
                        continue;
                    }
                    captured.lock().unwrap().push(request);
                    if let Some(response) = responses.get(index) {
                        if !response.delay.is_zero() {
                            thread::sleep(response.delay);
                        }
                        let _ = stream.write_all(response.body.as_bytes());
                    }
                    index += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        stop,
        join: Some(join),
    }
}

fn provider(base_url: String) -> GatewayProviderConfig {
    GatewayProviderConfig::new(base_url, "gateway-core-fixture")
}

// ── L9-02: tickets, identity, device capabilities ──────────────────────────

#[test]
fn tickets_bind_identity_expire_and_redeem_once() {
    let store = TicketStore::with_ttl("instance", "profile", Duration::from_secs(10));
    let now = Instant::now();
    let ticket = store.mint_at(TicketPurpose::Interactive, now).unwrap();
    assert_eq!(
        store.redeem_at(
            &ticket,
            "other-instance",
            "profile",
            TicketPurpose::Interactive,
            now
        ),
        Err(TicketError::BindingMismatch)
    );
    assert_eq!(
        store.redeem_at(
            &ticket,
            "instance",
            "other-profile",
            TicketPurpose::Interactive,
            now
        ),
        Err(TicketError::BindingMismatch)
    );
    assert_eq!(
        store.redeem_at(
            &ticket,
            "instance",
            "profile",
            TicketPurpose::LocalControl,
            now
        ),
        Err(TicketError::BindingMismatch)
    );
    let grant = store
        .redeem_at(
            &ticket,
            "instance",
            "profile",
            TicketPurpose::Interactive,
            now,
        )
        .unwrap();
    assert_eq!(grant.subject, "local");
    assert_eq!(grant.scope, "profile");
    assert!(grant
        .capabilities
        .iter()
        .any(|value| value == "session:submit"));
    assert_eq!(
        store.redeem_at(
            &ticket,
            "instance",
            "profile",
            TicketPurpose::Interactive,
            now
        ),
        Err(TicketError::Invalid),
        "a redeemed ticket is single use"
    );

    let expiring = store.mint_at(TicketPurpose::Interactive, now).unwrap();
    assert_eq!(
        store.redeem_at(
            &expiring,
            "instance",
            "profile",
            TicketPurpose::Interactive,
            now + Duration::from_secs(11)
        ),
        Err(TicketError::Expired)
    );

    let bound = store
        .mint_for(
            "profile",
            "auth:v1:[\"a\",\"b\",\"c\"]",
            TicketPurpose::Interactive,
            "profile",
        )
        .unwrap();
    let grant = store
        .redeem(&bound, "instance", "profile", TicketPurpose::Interactive)
        .unwrap();
    assert_eq!(grant.subject, "auth:v1:[\"a\",\"b\",\"c\"]");
    assert!(store
        .mint_for(
            "foreign-profile",
            "local",
            TicketPurpose::Interactive,
            "profile"
        )
        .is_err());
    assert!(store
        .mint_for("profile", "local", TicketPurpose::LocalControl, "profile")
        .is_err());

    let revoked = store.mint(TicketPurpose::Interactive).unwrap();
    store.revoke();
    assert_eq!(
        store.redeem(&revoked, "instance", "profile", TicketPurpose::Interactive),
        Err(TicketError::Invalid)
    );
    assert!(!store.outstanding());
}

#[cfg(unix)]
#[tokio::test]
async fn tickets_bind_the_authenticated_subject_on_the_wire() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let harness = Harness::start(None).await;
    for _ in 0..300 {
        if harness.root.join("gateway.sock").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut stream = tokio::net::UnixStream::connect(harness.root.join("gateway.sock"))
        .await
        .expect("control socket");
    stream
        .write_all(
            format!(
                "{}\n",
                json!({
                    "protocol": 1,
                    "id": 1,
                    "verb": "session-ticket",
                    "params": {
                        "profile_id": "default",
                        "instance_id": "gateway-core-fixture",
                        "purpose": "interactive",
                        "subject": "auth:v1:[\"tenant\",\"alice\",\"desktop\"]"
                    }
                })
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).await.unwrap();
    let reply: Value = serde_json::from_slice(&line).unwrap();
    assert_eq!(reply["ok"], true);
    let ticket = reply["result"]["ticket"].as_str().unwrap().to_owned();

    let mut owner = connect(harness.address, &ticket).await;
    assert_eq!(
        next_json(&mut owner).await["params"]["type"],
        "gateway.ready"
    );
    let session_id = create_session(&mut owner, 1, json!({"source": "tui"})).await;

    let mut stranger = connect_ready(&harness).await;
    let denied = call_error(
        &mut stranger,
        1,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_error_reason(&denied, 4001, "permission_denied");
    let owned = call_ok(
        &mut owner,
        2,
        "session.resume",
        json!({"session_id": session_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(owned["session_id"], session_id);

    owner.close(None).await.unwrap();
    stranger.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn client_identity_and_device_declarations_are_validated() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;

    let declared = call_ok(
        &mut socket,
        1,
        "client.capabilities",
        json!({
            "server_requests": true,
            "desktop_local": true,
            "client": {"name": "desktop", "version": "1.2.0", "kind": "desktop"},
            "device": {
                "device_id": "device-1234",
                "mode": "ask",
                "os": "linux",
                "os_version": "Linux 7.0",
                "arch": "x86_64",
                "hostname": "fixture",
                "username": "tester",
                "home": "/home/tester",
                "shell": "bash 5.2",
                "shell_available": true,
                "cwd": "/home/tester",
                "temp_dir": "/tmp"
            }
        }),
    )
    .await;
    assert_eq!(declared["device_bridge"], false);
    assert!(declared["server_requests"]
        .as_array()
        .unwrap()
        .contains(&json!("approval")));

    let off = call_ok(
        &mut socket,
        2,
        "client.capabilities",
        json!({"device": {"device_id": "device-1234", "mode": "off"}}),
    )
    .await;
    assert_eq!(off["device_bridge"], false);

    let malformed_client = call_error(
        &mut socket,
        3,
        "client.capabilities",
        json!({"client": {"name": "Desktop UI"}}),
    )
    .await;
    assert_eq!(malformed_client["message"], "invalid_params");
    assert!(malformed_client["data"]["details"]
        .as_str()
        .unwrap()
        .starts_with("client "));

    let malformed_device = call_error(
        &mut socket,
        4,
        "client.capabilities",
        json!({"device": {"device_id": "short", "mode": "ask"}}),
    )
    .await;
    assert_eq!(malformed_device["message"], "invalid_params");
    assert!(malformed_device["data"]["details"]
        .as_str()
        .unwrap()
        .contains("device_id"));

    let malformed_os = call_error(
        &mut socket,
        5,
        "client.capabilities",
        json!({"device": {
            "device_id": "device-1234", "mode": "ask", "os": "solaris",
            "os_version": "v", "arch": "x", "hostname": "h", "username": "u",
            "home": "/", "shell": "sh", "shell_available": true, "cwd": "/", "temp_dir": "/tmp"
        }}),
    )
    .await;
    assert_eq!(malformed_os["message"], "invalid_params");

    let created = call_ok(
        &mut socket,
        6,
        "session.create",
        json!({"source": "tui", "client": {"name": "my-client", "version": "1", "kind": "unknown"}}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let info = call_ok(
        &mut socket,
        7,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["client"]["name"], "my-client");
    assert!(
        info["client"].get("kind").is_none(),
        "an unknown kind is kept off the label"
    );

    let bad_create = call_error(
        &mut socket,
        8,
        "session.create",
        json!({"source": "tui", "client": {"name": "Bad Name"}}),
    )
    .await;
    assert_eq!(bad_create["message"], "invalid_params");

    let hello = call_ok(
        &mut socket,
        9,
        "client.hello",
        json!({"capabilities": {"client": {"name": "tui"}, "server_requests": true}}),
    )
    .await;
    assert_eq!(hello["capabilities_result"]["device_bridge"], false);
    let bad_hello = call_error(
        &mut socket,
        10,
        "client.hello",
        json!({"capabilities": {"client": {"name": "-bad"}}}),
    )
    .await;
    assert_eq!(bad_hello["message"], "invalid_params");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

// ── L9-03: lifecycle, replay gaps, detach, close ───────────────────────────

#[tokio::test]
async fn lifecycle_resume_gap_detach_and_close() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let receipt = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello", "input_id": "input-1"}),
    )
    .await;
    assert_eq!(receipt["outcome"], "provider_unavailable");
    for _ in 0..3 {
        let event = next_event(&mut socket).await;
        assert_eq!(event["params"]["session_id"], session_id);
    }

    let replay = call_ok(
        &mut socket,
        3,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    assert_eq!(replay["count"], 3);
    assert_eq!(replay["truncated"], false);

    let gap = call_ok(
        &mut socket,
        4,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 9_999}),
    )
    .await;
    assert_eq!(gap["truncated"], true);
    assert_eq!(gap["snapshot_required"], true);
    assert_eq!(gap["count"], 0);

    let epoch_gap = call_ok(
        &mut socket,
        5,
        "session.events.since",
        json!({
            "session_id": session_id,
            "last_sequence": 0,
            "replay_epoch": "stale-epoch"
        }),
    )
    .await;
    assert_eq!(epoch_gap["truncated"], true);
    assert_eq!(epoch_gap["snapshot_required"], true);

    let reset_without_reason = call_error(
        &mut socket,
        6,
        "session.detach",
        json!({
            "session_id": session_id,
            "subscription_id": format!("subscription-{session_id}"),
            "reset_to_session_id": "replacement"
        }),
    )
    .await;
    assert_error_reason(&reset_without_reason, 4001, "invalid_params");
    let reset_not_held = call_error(
        &mut socket,
        6,
        "session.detach",
        json!({
            "session_id": session_id,
            "subscription_id": format!("subscription-{session_id}"),
            "end_reason": "user_request",
            "reset_to_session_id": "not-attached"
        }),
    )
    .await;
    assert_error_reason(&reset_not_held, 4001, "invalid_params");

    let wrong_detach = call_ok(
        &mut socket,
        6,
        "session.detach",
        json!({
            "session_id": session_id,
            "subscription_id": "wrong",
            "end_reason": "user_request"
        }),
    )
    .await;
    assert_eq!(wrong_detach["detached"], false);
    let detached = call_ok(
        &mut socket,
        7,
        "session.detach",
        json!({
            "session_id": session_id,
            "subscription_id": format!("subscription-{session_id}"),
            "end_reason": "user_request"
        }),
    )
    .await;
    assert_eq!(detached["detached"], true);
    let submit_after_detach = call_error(
        &mut socket,
        8,
        "prompt.submit",
        json!({"session_id": session_id, "text": "later", "input_id": "input-2"}),
    )
    .await;
    assert_error_reason(&submit_after_detach, 4001, "permission_denied");

    let resumed = call_ok(
        &mut socket,
        9,
        "session.resume",
        json!({"session_id": session_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(resumed["messages_omitted"], true);

    let replacement_id = create_session(&mut socket, 10, json!({"source": "tui"})).await;
    let bad_reset = call_error(
        &mut socket,
        10,
        "session.close",
        json!({"session_id": session_id, "reset_to_session_id": "missing-session"}),
    )
    .await;
    assert_error_reason(&bad_reset, 4001, "invalid_params");
    let self_reset = call_error(
        &mut socket,
        10,
        "session.close",
        json!({"session_id": session_id, "reset_to_session_id": session_id}),
    )
    .await;
    assert_error_reason(&self_reset, 4001, "invalid_params");
    let closed = call_ok(
        &mut socket,
        10,
        "session.close",
        json!({"session_id": session_id, "reset_to_session_id": replacement_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    let replacement_alive = call_ok(
        &mut socket,
        10,
        "session.resume",
        json!({"session_id": replacement_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(replacement_alive["messages_omitted"], true);
    let closed_again = call_ok(
        &mut socket,
        11,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed_again["closed"], false);
    let after_close = call_error(
        &mut socket,
        12,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(after_close["message"], "not_found");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_admission_is_visible_and_close_keeps_durable_input() {
    let fixture = fixture_server(vec![FixtureResponse {
        body: final_body("late answer"),
        delay: Duration::from_millis(800),
    }]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let receipt = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "slow input",
            "input_id": "slow-1"
        }),
    )
    .await;
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(receipt["status"], "started");

    let resumed = call_ok(
        &mut socket,
        3,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["running"], true);
    assert_eq!(resumed["pending"].as_array().unwrap().len(), 1);
    let pending = &resumed["pending"][0];
    assert_eq!(pending["admission_id"], admission_id);
    assert_eq!(pending["input_id"], "slow-1");
    assert_eq!(pending["text"], "slow input");
    assert_eq!(pending["status"], "started");

    let closed = call_ok(
        &mut socket,
        4,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);

    // The worker may close before or after it appends the admitted input. Either way the
    // durable transcript keeps exactly that user row and no assistant completion.
    let durable = wait_durable(&harness.root, 1);
    assert_eq!(durable.messages.len(), 1);
    assert_eq!(durable.messages[0].role, "user");
    assert_eq!(durable.messages[0].content, "slow input");
    thread::sleep(Duration::from_millis(150));
    let durable = wait_durable(&harness.root, 1);
    assert_eq!(
        durable.messages.len(),
        1,
        "a closed turn must not append assistant text"
    );

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

// ── L9-04: controls, receipts, steering ────────────────────────────────────

#[tokio::test]
async fn controls_list_status_and_prompt_cancel_have_one_terminal_winner() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let control = call_ok(
        &mut socket,
        2,
        "control.request",
        json!({
            "session_id": session_id,
            "method": "approval",
            "prompt": {
                "tool": "terminal",
                "kind": "command",
                "command": "echo fixture",
                "description": "fixture",
                "path": null,
                "access": null,
                "host": null,
                "label": null,
                "risk": null,
                "allow_session": true,
                "allow_always": false
            }
        }),
    )
    .await;
    let control_id = control["request_id"].as_str().unwrap().to_owned();
    let generation = control["generation"].as_u64().unwrap();
    assert_eq!(control["state"], "pending");

    let list = call_ok(
        &mut socket,
        3,
        "control.list",
        json!({"session_id": session_id, "generation": generation}),
    )
    .await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["requests"][0]["request_id"], control_id);
    let status = call_ok(
        &mut socket,
        4,
        "control.status",
        json!({"session_id": session_id, "request_id": control_id}),
    )
    .await;
    assert_eq!(status["state"], "pending");
    let stale = call_error(
        &mut socket,
        5,
        "control.list",
        json!({"session_id": session_id, "generation": generation + 1}),
    )
    .await;
    assert_error_reason(&stale, 4001, "stale_generation");

    socket
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": control_id,
                "result": {"choice": "once", "all": false}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut socket, 6, "ping", json!({})).await,
        json!({"pong": true})
    );
    let answered = call_ok(
        &mut socket,
        7,
        "control.status",
        json!({"session_id": session_id, "request_id": control_id}),
    )
    .await;
    assert_eq!(answered["state"], "answered");

    // The non-provider admission is terminal immediately. A cancel returns that same receipt
    // and cannot rewrite it, so exactly one terminal outcome wins.
    let receipt = call_ok(
        &mut socket,
        8,
        "prompt.submit",
        json!({"session_id": session_id, "text": "settle", "input_id": "settle-1"}),
    )
    .await;
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(receipt["status"], "terminal");
    let read_back = call_ok(
        &mut socket,
        9,
        "prompt.receipt",
        json!({
            "session_id": session_id,
            "admission_id": admission_id,
            "include_result": true
        }),
    )
    .await;
    assert_eq!(read_back["outcome"], "provider_unavailable");
    let cancelled = call_ok(
        &mut socket,
        10,
        "prompt.cancel",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(cancelled["outcome"], "provider_unavailable");
    assert_eq!(cancelled["status"], "terminal");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_queues_text_for_the_live_turn_and_delivers_it_next() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: final_body("first"),
            delay: Duration::from_millis(400),
        },
        FixtureResponse {
            body: final_body("steered"),
            delay: Duration::ZERO,
        },
    ]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let receipt = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "first turn", "input_id": "first-1"}),
    )
    .await;
    let first_admission = receipt["admission_id"].as_str().unwrap().to_owned();
    let generation = receipt["execution_generation"].as_u64().unwrap();
    let first_start = next_event(&mut socket).await;
    assert_eq!(first_start["params"]["type"], "message.start");
    fixture.wait_for_requests(1);

    let stale = call_error(
        &mut socket,
        3,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "too late",
            "execution_generation": generation + 1
        }),
    )
    .await;
    assert_error_reason(&stale, 4001, "stale_generation");

    let queued = call_ok(
        &mut socket,
        4,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "steer text",
            "execution_generation": generation
        }),
    )
    .await;
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["text"], "steer text");

    let first_complete = next_event(&mut socket).await;
    assert_eq!(first_complete["params"]["type"], "message.complete");
    assert_eq!(first_complete["params"]["payload"]["text"], "first");
    let second_start = next_event(&mut socket).await;
    assert_eq!(second_start["params"]["type"], "message.start");
    let second_admission = second_start["params"]["payload"]["turn_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let second_complete = next_event(&mut socket).await;
    assert_eq!(second_complete["params"]["type"], "message.complete");
    assert_eq!(second_complete["params"]["payload"]["text"], "steered");
    assert_ne!(second_admission, first_admission);

    let first_receipt = call_ok(
        &mut socket,
        5,
        "prompt.receipt",
        json!({
            "session_id": session_id,
            "admission_id": first_admission,
            "include_result": true
        }),
    )
    .await;
    assert_eq!(first_receipt["result"]["text"], "first");
    let second_receipt = call_ok(
        &mut socket,
        6,
        "prompt.receipt",
        json!({
            "session_id": session_id,
            "admission_id": second_admission,
            "include_result": true
        }),
    )
    .await;
    assert_eq!(second_receipt["result"]["text"], "steered");

    let idle = call_ok(
        &mut socket,
        7,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "nobody is running",
            "execution_generation": second_receipt["execution_generation"].as_u64().unwrap()
        }),
    )
    .await;
    assert_eq!(idle["status"], "rejected");
    assert_eq!(idle["delivered"], false);

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirect_claims_the_live_turn_and_runs_the_replacement() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: final_body("abandoned"),
            delay: Duration::from_millis(400),
        },
        FixtureResponse {
            body: final_body("redirected"),
            delay: Duration::ZERO,
        },
    ]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let receipt = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "wrong direction", "input_id": "wrong-1"}),
    )
    .await;
    let generation = receipt["execution_generation"].as_u64().unwrap();
    let first_start = next_event(&mut socket).await;
    assert_eq!(first_start["params"]["type"], "message.start");
    fixture.wait_for_requests(1);

    let redirected = call_ok(
        &mut socket,
        3,
        "session.redirect",
        json!({
            "session_id": session_id,
            "text": "right direction",
            "execution_generation": generation
        }),
    )
    .await;
    assert_eq!(redirected["status"], "redirected");

    let cancelled = next_event(&mut socket).await;
    assert_eq!(cancelled["params"]["type"], "message.complete");
    assert_eq!(cancelled["params"]["payload"]["status"], "cancelled");
    assert_eq!(
        cancelled["params"]["payload"]["failure_reason"],
        "redirected"
    );
    let replacement_start = next_event(&mut socket).await;
    assert_eq!(replacement_start["params"]["type"], "message.start");
    let replacement_complete = next_event(&mut socket).await;
    assert_eq!(replacement_complete["params"]["type"], "message.complete");
    assert_eq!(
        replacement_complete["params"]["payload"]["text"],
        "redirected"
    );

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

// ── L9-01: lifecycle verbs that map to the stores, explicit refusals ────────

#[tokio::test]
async fn lifecycle_verbs_map_to_the_stores_or_refuse_explicitly() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let status = call_ok(
        &mut socket,
        2,
        "session.status",
        json!({"session_id": session_id}),
    )
    .await;
    let output = status["output"].as_str().unwrap();
    assert!(output.contains("Hermes TUI Status"));
    assert!(output.contains("agent_running: no"));
    let stats = call_ok(
        &mut socket,
        3,
        "session.stats",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(stats["total_tokens"], 0);
    assert_eq!(stats["api_calls"], 0);
    assert_eq!(stats["active_subagents"], 0);

    let archived = call_ok(
        &mut socket,
        4,
        "session.archive",
        json!({"session_id": session_id, "archived": true}),
    )
    .await;
    assert_eq!(archived["archived"], true);
    let info = call_ok(
        &mut socket,
        5,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["archived"], true);
    let visible = call_ok(&mut socket, 6, "session.list", json!({"scope": "live"})).await;
    assert_eq!(visible["sessions"].as_array().unwrap().len(), 0);
    let all = call_ok(
        &mut socket,
        7,
        "session.list",
        json!({"scope": "live", "include_archived": true}),
    )
    .await;
    assert_eq!(all["sessions"].as_array().unwrap().len(), 1);
    let unarchived = call_ok(
        &mut socket,
        8,
        "session.archive",
        json!({"session_key": session_id, "archived": false}),
    )
    .await;
    assert_eq!(unarchived["archived"], false);

    let live_delete = call_error(
        &mut socket,
        9,
        "session.delete",
        json!({"session_id": session_id}),
    )
    .await;
    assert_error_reason(&live_delete, 4001, "session_delete_active");

    // Stored rows support durable delete/archive and the bare prune modes.
    let home = profile_home(&harness.root);
    let store = SessionStore::open(&home).unwrap();
    let stored_id = store
        .create_session_at(
            "default",
            "fixture-model",
            Some("stored"),
            now_seconds() - 3_600,
        )
        .unwrap();
    let deleted = call_ok(
        &mut socket,
        10,
        "session.delete",
        json!({"session_id": stored_id}),
    )
    .await;
    assert_eq!(deleted["deleted"], stored_id);
    assert!(store.get(&stored_id).unwrap().is_none());
    let missing_delete = call_error(
        &mut socket,
        11,
        "session.delete",
        json!({"session_id": stored_id}),
    )
    .await;
    assert_eq!(missing_delete["code"], 4001);
    assert_eq!(missing_delete["message"], "not_found");

    let archived_id = store
        .create_session_at(
            "default",
            "fixture-model",
            Some("stored archive"),
            now_seconds() - 3_600,
        )
        .unwrap();
    let archived = call_ok(
        &mut socket,
        12,
        "session.archive",
        json!({"session_id": archived_id}),
    )
    .await;
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["session_key"], archived_id);
    assert!(
        store
            .list(10)
            .unwrap()
            .iter()
            .find(|row| row.id == archived_id)
            .unwrap()
            .archived
    );

    let named_id = store
        .create_session_at(
            "default",
            "fixture-model",
            Some("named prune"),
            now_seconds() - 3_600,
        )
        .unwrap();
    let named_prune = call_ok(
        &mut socket,
        13,
        "session.prune",
        json!({"ids": [named_id, "missing-id"]}),
    )
    .await;
    assert_eq!(named_prune["deleted"], 1);
    assert_eq!(named_prune["skipped_ids"], json!(["missing-id"]));
    assert!(store.get(&named_id).unwrap().is_none());
    let unsupported_filter = call_error(
        &mut socket,
        14,
        "session.prune",
        json!({"filters": {"source": "tui"}}),
    )
    .await;
    assert_error_reason(&unsupported_filter, -32601, "method_not_available");
    assert_eq!(
        unsupported_filter["data"]["capability"],
        "prune_filter:source"
    );

    let empty_id = store
        .create_session_at("default", "fixture-model", None, now_seconds() - 3_600)
        .unwrap();
    store.end_session(&empty_id, "fixture_done").unwrap();
    let empty_prune = call_ok(&mut socket, 15, "session.prune", json!({"empty": true})).await;
    assert_eq!(empty_prune["deleted"], 1);
    assert!(store.get(&empty_id).unwrap().is_none());

    let never_active = store
        .create_session_at("default", "fixture-model", None, now_seconds() - 86_400)
        .unwrap();
    let never_prune = call_ok(
        &mut socket,
        16,
        "session.prune",
        json!({"never_active_days": 0}),
    )
    .await;
    assert_eq!(never_prune["deleted"], 1);
    assert_eq!(never_prune["routing_deleted"], 0);
    assert_eq!(never_prune["skipped"], 0);
    assert!(store.get(&never_active).unwrap().is_none());

    let stored_id2 = store
        .create_session_at(
            "default",
            "fixture-model",
            Some("pruned"),
            now_seconds() - 3_600,
        )
        .unwrap();
    store.end_session(&stored_id2, "fixture_done").unwrap();
    let pruned = call_ok(
        &mut socket,
        17,
        "session.prune",
        json!({"filters": {"older_than_days": 0}}),
    )
    .await;
    assert_eq!(pruned["deleted"], 1);
    assert!(store.get(&stored_id2).unwrap().is_none());

    let hosted = call_error(
        &mut socket,
        15,
        "worker.register",
        json!({"session_id": session_id, "execution_generation": 1}),
    )
    .await;
    assert_error_reason(&hosted, -32601, "unsupported_host");
    let activate = call_error(
        &mut socket,
        16,
        "session.activate",
        json!({"session_id": session_id}),
    )
    .await;
    assert_error_reason(&activate, -32601, "unsupported_host");
    let queued_steer = call_error(
        &mut socket,
        17,
        "prompt.steer_queued",
        json!({"session_id": session_id, "admission_id": "admission-1"}),
    )
    .await;
    assert_error_reason(&queued_steer, -32601, "method_not_available");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}
