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
use hermes_agent_rs::home::{HomeLayout, ProfileHome};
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
        // Liveness bound only (60s, matching the fixture waits): a slow shared
        // runner can starve the gateway tasks well past 30s without losing a frame.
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
    // Legacy fixtures opt out of automatic session naming with an explicit title; the
    // dedicated auto-title tests call `session.create` directly without one.
    static NEXT_FIXTURE_TITLE: AtomicU64 = AtomicU64::new(1);
    let mut params = params;
    if let Some(object) = params.as_object_mut() {
        object.entry("title".to_owned()).or_insert_with(|| {
            json!(format!(
                "fixture {}",
                NEXT_FIXTURE_TITLE.fetch_add(1, Ordering::Relaxed)
            ))
        });
    }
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
    // Liveness bound only (60s): under parallel load on a slow shared runner the
    // turn worker plus store/registry setup can take tens of seconds to commit.
    let deadline = Instant::now() + Duration::from_secs(60);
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
        if Instant::now() >= deadline {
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
        // Liveness bound only (60s, matching `next_json`): under parallel load on a
        // slow Windows runner the turn worker plus store/registry setup can take tens
        // of seconds to issue its first provider request, while the request itself is
        // never lost. Poll quickly so a healthy run returns immediately.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if self.requests.lock().unwrap().len() >= count {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let captured = self.requests.lock().unwrap().len();
        panic!(
            "fixture did not capture {count} provider request(s) within 60s (captured {captured}; fixture thread {}; base_url {})",
            if self.join.as_ref().is_some_and(|join| join.is_finished()) {
                "exited early"
            } else {
                "still running"
            },
            self.base_url
        );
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

/// Loopback fixture that answers title-generation requests (`You name chat sessions` in the
/// request body) with `title_reply` and ordinary turn requests with `turn_reply`, independent of
/// thread scheduling order.
fn title_fixture_server(turn_reply: &str, title_reply: &str) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback title fixture");
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().expect("title fixture address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let turn_reply = turn_reply.to_owned();
    let title_reply = title_reply.to_owned();
    let join = thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut request = Vec::new();
                    if stream.read_to_end(&mut request).is_err() {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&request);
                    let reply = if text.contains("You name chat sessions") {
                        &title_reply
                    } else {
                        &turn_reply
                    };
                    captured.lock().unwrap().push(request);
                    let body = final_body(reply);
                    let _ = stream.write_all(body.as_bytes());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_title_derives_then_upgrades_from_provider_and_emits_events() {
    let model_title = "Postgres pool exhaustion fix";
    let fixture =
        title_fixture_server("fixed the pool", &format!(r#"{{"title":"{model_title}"}}"#));
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let stored_session_id = created["stored_session_id"].as_str().unwrap().to_owned();

    let user_text = "please fix the postgres connection pool";
    let receipt = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": user_text, "input_id": "title-1"}),
    )
    .await;
    assert_eq!(receipt["status"], "started");

    let mut title_events = Vec::new();
    let mut info_titles = Vec::new();
    let mut completed = false;
    while !(completed
        && title_events.iter().any(|title| title == model_title)
        && info_titles.iter().any(|title| title == model_title))
    {
        let event = next_event(&mut socket).await;
        let kind = event["params"]["type"].as_str().unwrap_or("");
        match kind {
            "session.title" => title_events.push(
                event["params"]["payload"]["title"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            ),
            "session.info" => {
                if let Some(title) = event["params"]["payload"]["title"].as_str() {
                    info_titles.push(title.to_owned());
                }
            }
            "message.complete" => completed = true,
            _ => {}
        }
    }
    assert_eq!(
        title_events.first().map(String::as_str),
        Some(user_text),
        "the instant derived title is emitted before the model upgrade"
    );
    assert!(
        title_events.iter().any(|title| title == model_title),
        "model title event missing: {title_events:?}"
    );
    assert!(info_titles.iter().any(|title| title == model_title));

    let info = call_ok(
        &mut socket,
        3,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["title"], model_title);
    let home = profile_home(&harness.root);
    let store = SessionStore::open(&home).unwrap();
    let row = store.get(&stored_session_id).unwrap().unwrap();
    assert_eq!(row.title.as_deref(), Some(model_title));
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_session_title_is_preserved_and_skips_auto_title_calls() {
    let fixture = title_fixture_server("ok", r#"{"title":"Should not be applied"}"#);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({
            "source": "tui",
            "title": "Keep my title",
            "toolsets": ["clarify"]
        }),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let stored_session_id = created["stored_session_id"].as_str().unwrap().to_owned();

    call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "rename nothing please", "input_id": "keep-1"}),
    )
    .await;

    let mut event_types = Vec::new();
    while event_types.last().map(String::as_str) != Some("message.complete") {
        let event = next_event(&mut socket).await;
        event_types.push(event["params"]["type"].as_str().unwrap_or("").to_owned());
    }
    assert!(
        !event_types.iter().any(|kind| kind == "session.title"),
        "an explicit title must not emit auto-title events: {event_types:?}"
    );
    fixture.wait_for_requests(1);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        1,
        "explicitly titled sessions must not spend a title-generation provider call"
    );

    let info = call_ok(
        &mut socket,
        3,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["title"], "Keep my title");
    let store = SessionStore::open(&profile_home(&harness.root)).unwrap();
    let row = store.get(&stored_session_id).unwrap().unwrap();
    assert_eq!(row.title.as_deref(), Some("Keep my title"));

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_model_title_keeps_the_derived_fallback() {
    let answer_shaped =
        "I cannot help with that because I do not have enough context about your request at all right now";
    let fixture = title_fixture_server("done", answer_shaped);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;
    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let stored_session_id = created["stored_session_id"].as_str().unwrap().to_owned();

    let user_text = "refactor the billing invoice exporter";
    call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": user_text, "input_id": "fallback-1"}),
    )
    .await;
    let mut derived_event = None;
    loop {
        let event = next_event(&mut socket).await;
        let kind = event["params"]["type"].as_str().unwrap_or("");
        if kind == "session.title" {
            derived_event = event["params"]["payload"]["title"]
                .as_str()
                .map(str::to_owned);
        }
        if kind == "message.complete" {
            break;
        }
    }
    assert_eq!(derived_event.as_deref(), Some(user_text));
    fixture.wait_for_requests(2);
    thread::sleep(Duration::from_millis(120));

    let info = call_ok(
        &mut socket,
        3,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(
        info["title"], user_text,
        "an answer-shaped model reply must not replace the derived title"
    );
    let store = SessionStore::open(&profile_home(&harness.root)).unwrap();
    let row = store.get(&stored_session_id).unwrap().unwrap();
    assert_eq!(row.title.as_deref(), Some(user_text));

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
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
    // Give the live row a title so the later `never_active_days: 0` sweep cannot match it.
    // Without a title this active session is a valid never-active candidate whenever the
    // clock ticks between creation and the prune call (a real Windows CI flake).
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "title": "lifecycle live session"}),
    )
    .await;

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

// ── v1.0.7 L18-03/L20-04: attachments, side agents, suggestions, interruption ───────────────

fn usage_body(
    content: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
) -> String {
    let body = json!({
        "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "prompt_tokens_details": {"cached_tokens": cached_tokens}
        }
    })
    .to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn captured_request_text(fixture: &FixtureServer, index: usize) -> String {
    let requests = fixture.requests.lock().unwrap();
    String::from_utf8_lossy(&requests[index]).into_owned()
}

fn captured_request_messages_text(fixture: &FixtureServer, index: usize) -> String {
    let raw = captured_request_text(fixture, index);
    let body = raw
        .split_once("\r\n\r\n")
        .expect("request header terminator")
        .1;
    let payload: Value = serde_json::from_str(body).expect("request JSON body");
    payload["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachments_are_staged_cache_path_notes_for_steer_and_submit() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: final_body("first"),
            delay: Duration::from_millis(400),
        },
        FixtureResponse {
            body: final_body("steered"),
            delay: Duration::ZERO,
        },
        FixtureResponse {
            body: final_body("attached"),
            delay: Duration::ZERO,
        },
    ]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let staged = HomeLayout::for_home(&profile_home(&harness.root).home).image_cache_dir();
    fs::create_dir_all(&staged).unwrap();
    let staged_path = staged.join("paste.png");
    fs::write(&staged_path, b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let outside_path = harness.root.join("outside.png");
    fs::write(&outside_path, b"\x89PNG\r\n\x1a\nfixture").unwrap();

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
        json!({"session_id": session_id, "text": "first turn", "input_id": "attach-1"}),
    )
    .await;
    let generation = receipt["execution_generation"].as_u64().unwrap();
    let first_start = next_event(&mut socket).await;
    assert_eq!(first_start["params"]["type"], "message.start");
    fixture.wait_for_requests(1);

    let outside = call_error(
        &mut socket,
        3,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "look",
            "execution_generation": generation,
            "attachments": [{"path": outside_path.to_string_lossy(), "mime": "image/png"}]
        }),
    )
    .await;
    assert_eq!(outside["code"], 4001);
    assert_eq!(outside["data"]["reason"], "invalid_params");
    assert_eq!(outside["data"]["field"], "attachments");

    let bad_mime = call_error(
        &mut socket,
        4,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "look",
            "execution_generation": generation,
            "attachments": [{"path": staged_path.to_string_lossy(), "mime": "application/pdf"}]
        }),
    )
    .await;
    assert_eq!(bad_mime["code"], 4001);
    assert_eq!(bad_mime["data"]["field"], "attachments");

    let redirect_attachment = call_error(
        &mut socket,
        5,
        "session.redirect",
        json!({
            "session_id": session_id,
            "text": "take a different path",
            "execution_generation": generation,
            "attachments": [{"path": staged_path.to_string_lossy(), "mime": "image/png"}]
        }),
    )
    .await;
    assert_eq!(redirect_attachment["code"], 4001);
    assert_eq!(redirect_attachment["data"]["field"], "attachments");
    assert_eq!(
        redirect_attachment["data"]["details"],
        "attachments are only accepted by session.steer"
    );

    let queued = call_ok(
        &mut socket,
        6,
        "session.steer",
        json!({
            "session_id": session_id,
            "text": "look at this screenshot",
            "execution_generation": generation,
            "attachments": [{"path": staged_path.to_string_lossy(), "mime": "image/png"}]
        }),
    )
    .await;
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["text"], "look at this screenshot");

    let first_complete = next_event(&mut socket).await;
    assert_eq!(first_complete["params"]["type"], "message.complete");
    assert_eq!(first_complete["params"]["payload"]["text"], "first");
    let second_start = next_event(&mut socket).await;
    assert_eq!(second_start["params"]["type"], "message.start");
    let second_complete = next_event(&mut socket).await;
    assert_eq!(second_complete["params"]["type"], "message.complete");
    assert_eq!(second_complete["params"]["payload"]["text"], "steered");

    fixture.wait_for_requests(2);
    let staged_expected = fs::canonicalize(&staged_path).expect("canonical staged attachment");
    let steered_request = captured_request_messages_text(&fixture, 1);
    assert!(
        steered_request.contains(&staged_expected.to_string_lossy().to_string()),
        "steered provider request must carry the staged attachment path: {steered_request}"
    );
    assert!(
        steered_request.contains("[The user attached an image with this message. It is saved at:")
    );
    assert!(steered_request.contains("look at this screenshot"));

    let second_session = create_session(
        &mut socket,
        7,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;
    let submit_receipt = call_ok(
        &mut socket,
        8,
        "prompt.submit",
        json!({
            "session_id": second_session,
            "text": "describe the attachment",
            "input_id": "attach-2",
            "attachments": [{"path": staged_path.to_string_lossy(), "mime": "image/png"}]
        }),
    )
    .await;
    assert!(submit_receipt["admission_id"].is_string());
    let submit_start = next_event(&mut socket).await;
    assert_eq!(submit_start["params"]["type"], "message.start");
    let submit_complete = next_event(&mut socket).await;
    assert_eq!(submit_complete["params"]["type"], "message.complete");
    assert_eq!(submit_complete["params"]["payload"]["text"], "attached");
    fixture.wait_for_requests(3);
    let submitted_request = captured_request_messages_text(&fixture, 2);
    assert!(submitted_request.contains(&staged_expected.to_string_lossy().to_string()));
    assert!(submitted_request.contains("describe the attachment"));

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn side_agents_answer_detached_and_emit_completion_events() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: final_body("bg answer"),
            delay: Duration::ZERO,
        },
        FixtureResponse {
            body: final_body("btw answer"),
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

    let background = call_ok(
        &mut socket,
        2,
        "prompt.background",
        json!({"session_id": session_id, "text": "summarize the repository"}),
    )
    .await;
    let background_task = background["task_id"].as_str().unwrap().to_owned();
    assert!(
        background_task.starts_with("bg_"),
        "task: {background_task}"
    );
    let background_event = next_event(&mut socket).await;
    assert_eq!(background_event["params"]["type"], "background.complete");
    assert_eq!(
        background_event["params"]["payload"]["task_id"].as_str(),
        Some(background_task.as_str())
    );
    assert_eq!(
        background_event["params"]["payload"]["text"].as_str(),
        Some("bg answer")
    );

    let btw = call_ok(
        &mut socket,
        3,
        "prompt.btw",
        json!({"session_id": session_id, "text": "quick side question"}),
    )
    .await;
    let btw_task = btw["task_id"].as_str().unwrap().to_owned();
    assert!(btw_task.starts_with("btw_"), "task: {btw_task}");
    let btw_event = next_event(&mut socket).await;
    assert_eq!(btw_event["params"]["type"], "btw.complete");
    assert_eq!(
        btw_event["params"]["payload"]["task_id"].as_str(),
        Some(btw_task.as_str())
    );
    assert_eq!(
        btw_event["params"]["payload"]["question"].as_str(),
        Some("quick side question")
    );
    assert_eq!(
        btw_event["params"]["payload"]["text"].as_str(),
        Some("btw answer")
    );

    fixture.wait_for_requests(2);
    assert!(captured_request_text(&fixture, 0).contains("summarize the repository"));
    assert!(captured_request_text(&fixture, 1).contains("quick side question"));
    // Side agents never write the parent session transcript.
    let wait_for_requests = fixture.requests.lock().unwrap().len();
    assert_eq!(wait_for_requests, 2);

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_suggestion_emits_after_a_cached_second_turn() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: usage_body("first answer", 100, 5, 50),
            delay: Duration::ZERO,
        },
        FixtureResponse {
            body: usage_body("second answer", 200, 6, 100),
            delay: Duration::ZERO,
        },
        FixtureResponse {
            body: final_body("What next?"),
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

    call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello there", "input_id": "sug-1"}),
    )
    .await;
    let first_start = next_event(&mut socket).await;
    assert_eq!(first_start["params"]["type"], "message.start");
    let first_complete = next_event(&mut socket).await;
    assert_eq!(first_complete["params"]["type"], "message.complete");
    assert_eq!(first_complete["params"]["payload"]["text"], "first answer");

    let second_receipt = call_ok(
        &mut socket,
        3,
        "prompt.submit",
        json!({"session_id": session_id, "text": "one more thing", "input_id": "sug-2"}),
    )
    .await;
    let second_admission = second_receipt["admission_id"].as_str().unwrap().to_owned();
    let second_start = next_event(&mut socket).await;
    assert_eq!(second_start["params"]["type"], "message.start");
    let second_complete = next_event(&mut socket).await;
    assert_eq!(second_complete["params"]["type"], "message.complete");
    assert_eq!(
        second_complete["params"]["payload"]["text"],
        "second answer"
    );

    let suggestion = next_event(&mut socket).await;
    assert_eq!(suggestion["params"]["type"], "prompt.suggestion");
    assert_eq!(
        suggestion["params"]["payload"]["text"].as_str(),
        Some("What next?")
    );
    assert_eq!(
        suggestion["params"]["payload"]["turn_id"].as_str(),
        Some(second_admission.as_str())
    );

    fixture.wait_for_requests(3);
    let suggestion_request = captured_request_text(&fixture, 2);
    assert!(suggestion_request.contains("Predict the next message"));
    assert!(suggestion_request.contains("first answer"));
    assert!(suggestion_request.contains("second answer"));

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn session_create_refuses_unknown_and_off_route_persistent_reasoning() {
    let provider = GatewayProviderConfig::new("http://127.0.0.1:9/v1", "gpt-6.3-astra");
    let harness = Harness::start(Some(provider)).await;
    let mut socket = connect_ready(&harness).await;

    let unknown = call_error(
        &mut socket,
        1,
        "session.create",
        json!({"source": "tui", "reasoning": "galaxy"}),
    )
    .await;
    assert_error_reason(&unknown, 4001, "invalid_params");
    assert_eq!(unknown["data"]["field"], "reasoning");
    assert!(unknown["data"]["details"]
        .as_str()
        .unwrap()
        .contains("not a known effort level"));

    let persistent = call_error(
        &mut socket,
        2,
        "session.create",
        json!({"source": "desktop", "reasoning": "persistent"}),
    )
    .await;
    assert_error_reason(&persistent, 4001, "invalid_params");
    assert_eq!(persistent["data"]["field"], "reasoning");
    assert!(persistent["data"]["details"]
        .as_str()
        .unwrap()
        .contains("current model: gpt-6.3-astra"));

    let high = create_session(
        &mut socket,
        3,
        json!({"source": "tui", "reasoning": "high"}),
    )
    .await;
    let none = create_session(
        &mut socket,
        4,
        json!({"source": "desktop", "reasoning": "none"}),
    )
    .await;
    assert_eq!(high, "session-1");
    assert_eq!(none, "session-2");

    // Even without an explicit effort, session.info always carries the string
    // field so the renderer clears its pending loader and uses the profile default.
    let default_created = call_ok(
        &mut socket,
        5,
        "session.create",
        json!({"source": "desktop"}),
    )
    .await;
    assert_eq!(default_created["info"]["reasoning_effort"], "");
    assert_eq!(default_created["info"]["reasoning_effort_wire"], "");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_exec_serves_live_status_and_interrupt_admission_replaces_the_active_turn() {
    let fixture = fixture_server(vec![
        FixtureResponse {
            body: final_body("stale answer"),
            delay: Duration::from_millis(400),
        },
        FixtureResponse {
            body: final_body("fresh answer"),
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

    let slash_status = call_ok(
        &mut socket,
        2,
        "slash.exec",
        json!({"session_id": session_id, "command": "/status"}),
    )
    .await;
    let status_output = slash_status["output"].as_str().unwrap();
    assert!(status_output.contains("Hermes TUI Status"));
    assert!(status_output.contains(&format!("session_id: {session_id}")));
    assert!(status_output.contains("profile: default"));
    assert!(status_output.contains("model: gateway-core-fixture"));
    assert!(status_output.contains("agent_running: no"));

    // The leading slash is optional, and the read is answerable from live state without events.
    let bare_status = call_ok(
        &mut socket,
        3,
        "slash.exec",
        json!({"session_id": session_id, "command": "status"}),
    )
    .await;
    assert_eq!(bare_status["output"].as_str().unwrap(), status_output);

    let missing = call_error(
        &mut socket,
        4,
        "slash.exec",
        json!({"session_id": "any", "command": "/status"}),
    )
    .await;
    assert_eq!(missing["code"], 4001);
    assert_eq!(missing["message"], "not_found");

    let wrong_profile = call_error(
        &mut socket,
        5,
        "slash.exec",
        json!({"session_id": session_id, "command": "/status", "profile": "other"}),
    )
    .await;
    assert_error_reason(&wrong_profile, 4001, "profile_mismatch");

    let worker_only = call_error(
        &mut socket,
        6,
        "slash.exec",
        json!({"session_id": session_id, "command": "/compress"}),
    )
    .await;
    assert_error_reason(&worker_only, -32601, "method_not_available");
    assert_eq!(worker_only["data"]["method"], "slash.exec");
    assert_eq!(worker_only["data"]["capability"], "slash_command_worker");

    let empty = call_error(
        &mut socket,
        7,
        "slash.exec",
        json!({"session_id": session_id, "command": "   /   "}),
    )
    .await;
    assert_error_reason(&empty, 4001, "invalid_params");
    assert_eq!(empty["data"]["field"], "command");

    let attached = call_error(
        &mut socket,
        8,
        "slash.exec",
        json!({
            "session_id": session_id,
            "command": "/status",
            "attachments": [{"path": "/tmp/not-staged.png", "mime": "image/png"}]
        }),
    )
    .await;
    assert_error_reason(&attached, 4001, "invalid_params");
    assert_eq!(attached["data"]["field"], "attachments");

    let first_receipt = call_ok(
        &mut socket,
        9,
        "prompt.submit",
        json!({"session_id": session_id, "text": "old direction", "input_id": "int-1"}),
    )
    .await;
    let first_admission = first_receipt["admission_id"].as_str().unwrap().to_owned();
    let first_start = next_event(&mut socket).await;
    assert_eq!(first_start["params"]["type"], "message.start");
    fixture.wait_for_requests(1);

    let replacement = call_ok(
        &mut socket,
        10,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "new direction",
            "input_id": "int-2",
            "interrupt_admission_id": first_admission
        }),
    )
    .await;
    let replacement_admission = replacement["admission_id"].as_str().unwrap().to_owned();
    assert_ne!(replacement_admission, first_admission);

    let interrupted = next_event(&mut socket).await;
    assert_eq!(interrupted["params"]["type"], "message.complete");
    assert_eq!(interrupted["params"]["payload"]["status"], "cancelled");
    assert_eq!(
        interrupted["params"]["payload"]["failure_reason"],
        "interrupted"
    );
    assert_eq!(
        interrupted["params"]["admission_id"].as_str(),
        Some(first_admission.as_str())
    );
    let second_start = next_event(&mut socket).await;
    assert_eq!(second_start["params"]["type"], "message.start");
    assert_eq!(
        second_start["params"]["payload"]["turn_id"].as_str(),
        Some(replacement_admission.as_str())
    );
    let second_complete = next_event(&mut socket).await;
    assert_eq!(second_complete["params"]["type"], "message.complete");
    assert_eq!(second_complete["params"]["payload"]["text"], "fresh answer");

    fixture.wait_for_requests(2);
    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_exec_context_reports_live_conversation_counts_and_model() {
    let fixture = fixture_server(vec![FixtureResponse {
        body: final_body("context answer"),
        delay: Duration::ZERO,
    }]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;

    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;

    let empty = call_ok(
        &mut socket,
        2,
        "slash.exec",
        json!({"session_id": session_id, "command": "/context"}),
    )
    .await;
    assert_eq!(
        empty["output"].as_str().unwrap(),
        "Conversation is empty (no messages yet).\n  user: 0, assistant: 0, tool: 0, system: 0\nModel: gateway-core-fixture\nProvider: auto"
    );

    // Bare command and extra arguments resolve to the same live read.
    let bare = call_ok(
        &mut socket,
        3,
        "slash.exec",
        json!({"session_id": session_id, "command": "context details"}),
    )
    .await;
    assert_eq!(bare["output"], empty["output"]);

    let receipt = call_ok(
        &mut socket,
        4,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello", "input_id": "ctx-turn"}),
    )
    .await;
    assert!(receipt["admission_id"].is_string());
    let start = next_event(&mut socket).await;
    assert_eq!(start["params"]["type"], "message.start");
    let complete = next_event(&mut socket).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "context answer");

    let populated = call_ok(
        &mut socket,
        5,
        "slash.exec",
        json!({"session_id": session_id, "command": "/context"}),
    )
    .await;
    assert_eq!(
        populated["output"].as_str().unwrap(),
        "Conversation: 2 messages\n  user: 1, assistant: 1, tool: 0, system: 0\nModel: gateway-core-fixture\nProvider: auto\nCache misses: unknown (this provider does not report cache reads)."
    );

    fixture.wait_for_requests(1);
    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_exec_usage_reports_live_token_totals_and_message_count() {
    let fixture = fixture_server(vec![FixtureResponse {
        body: usage_body("usage answer", 120, 45, 20),
        delay: Duration::ZERO,
    }]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;

    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;

    let unused = call_ok(
        &mut socket,
        2,
        "slash.exec",
        json!({"session_id": session_id, "command": "/usage"}),
    )
    .await;
    assert_eq!(
        unused["output"].as_str().unwrap(),
        "(._.) No active agent -- send a message first."
    );

    let receipt = call_ok(
        &mut socket,
        3,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello", "input_id": "usage-turn"}),
    )
    .await;
    assert!(receipt["admission_id"].is_string());
    let start = next_event(&mut socket).await;
    assert_eq!(start["params"]["type"], "message.start");
    let complete = next_event(&mut socket).await;
    assert_eq!(complete["params"]["type"], "message.complete");
    assert_eq!(complete["params"]["payload"]["text"], "usage answer");

    let usage = call_ok(
        &mut socket,
        4,
        "slash.exec",
        json!({"session_id": session_id, "command": "/usage"}),
    )
    .await;
    let expected = [
        "Session Token Usage",
        "────────────────────────────────────────",
        "Model: gateway-core-fixture",
        "Input tokens:                 100",
        "Output tokens:                45",
        "Prompt tokens:                120",
        "Completion tokens:            45",
        "Total tokens:                 165",
        "API calls:                    1",
        "Messages:                     2",
        "Compressions:                 0",
        "No cache miss yet. Misses: 0 expected, 0 unexpected (0 tokens written, as reported; ~0 estimated re-cached).",
    ]
    .join("\n");
    assert_eq!(usage["output"].as_str().unwrap(), expected);

    let bare = call_ok(
        &mut socket,
        5,
        "slash.exec",
        json!({"session_id": session_id, "command": "usage"}),
    )
    .await;
    assert_eq!(bare["output"], usage["output"]);

    fixture.wait_for_requests(1);
    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_exec_model_reports_current_model_and_refuses_switching() {
    let fixture = fixture_server(vec![]);
    let harness = Harness::start(Some(provider(fixture.base_url.clone()))).await;
    let mut socket = connect_ready(&harness).await;

    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;

    let model = call_ok(
        &mut socket,
        2,
        "slash.exec",
        json!({"session_id": session_id, "command": "/model"}),
    )
    .await;
    assert_eq!(
        model["output"].as_str().unwrap(),
        "Current model: gateway-core-fixture (custom)"
    );

    // Leading slash optional, like the other live reads.
    let bare = call_ok(
        &mut socket,
        3,
        "slash.exec",
        json!({"session_id": session_id, "command": "model"}),
    )
    .await;
    assert_eq!(bare["output"], model["output"]);

    // `/model <name>` mutates the live route; this gateway has no switch seam, so it must refuse
    // instead of reporting success or echoing the old model as if the switch happened.
    let switch = call_error(
        &mut socket,
        4,
        "slash.exec",
        json!({"session_id": session_id, "command": "/model other/model"}),
    )
    .await;
    assert_error_reason(&switch, -32601, "method_not_available");
    assert_eq!(switch["data"]["method"], "slash.exec");
    assert_eq!(switch["data"]["capability"], "slash_command_worker");

    let unchanged = call_ok(
        &mut socket,
        5,
        "slash.exec",
        json!({"session_id": session_id, "command": "/model"}),
    )
    .await;
    assert_eq!(unchanged["output"], model["output"]);

    let missing = call_error(
        &mut socket,
        6,
        "slash.exec",
        json!({"session_id": "any", "command": "/model"}),
    )
    .await;
    assert_eq!(missing["code"], 4001);
    assert_eq!(missing["message"], "not_found");

    // No configured route: no model to report, and never fabricate one.
    let bare_harness = Harness::start(None).await;
    let mut bare_socket = connect_ready(&bare_harness).await;
    let bare_session = create_session(&mut bare_socket, 1, json!({"source": "tui"})).await;
    let unknown = call_ok(
        &mut bare_socket,
        2,
        "slash.exec",
        json!({"session_id": bare_session, "command": "/model"}),
    )
    .await;
    assert_eq!(
        unknown["output"].as_str().unwrap(),
        "Current model: (unknown)"
    );
    bare_socket.close(None).await.unwrap();
    bare_harness.shutdown().await;

    fixture.finish();
    socket.close(None).await.unwrap();
    harness.shutdown().await;
}
