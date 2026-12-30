//! Loopback witnesses for the gateway read/lifecycle RPC surface added by lane G.
//!
//! Every test drives the real authenticated WebSocket, the production dispatch path, and the
//! profile's real `SessionStore`/config files. Provider tests use a loopback OpenAI-compatible
//! fixture only; no public network, credential, or external effect is used.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, GATEWAY_WS_PROTOCOL,
    GATEWAY_WS_TICKET_PREFIX,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
            "hermes-rs-gateway-methods-{}-{}",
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
            instance_id: "gateway-methods-fixture".to_owned(),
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
/// queues an event (`session.info`, `message.start`) on the same socket as the response.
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

async fn call_ok(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    loop {
        let frame = next_raw_json(socket).await;
        if frame.get("method").is_some() {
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
            "{method} unexpectedly succeeded: {frame}"
        );
        return frame["error"].clone();
    }
}

async fn connect_ready(harness: &Harness) -> TestSocket {
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket
}

async fn create_session(socket: &mut TestSocket, id: i64, params: Value) -> String {
    // Legacy fixtures opt out of automatic session naming with a unique explicit title; the
    // dedicated auto-title tests live in gateway_core.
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
    let created = call_ok(socket, id, "session.create", params).await;
    created["session_id"]
        .as_str()
        .expect("session.create returns session_id")
        .to_owned()
}

fn assert_error_reason(error: &Value, code: i32, reason: &str) {
    assert_eq!(error["code"], code, "unexpected error code: {error}");
    assert_eq!(
        error["data"]["reason"], reason,
        "unexpected reason: {error}"
    );
}

fn assert_not_found(error: &Value) {
    assert_eq!(error["code"], 4001, "unexpected error: {error}");
    assert_eq!(error["message"], "not_found");
}

#[tokio::test]
async fn session_info_active_list_and_usage_report_live_state() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let info = call_ok(
        &mut socket,
        2,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["session_key"], session_id);
    let stored_session_id = info["stored_session_id"].as_str().unwrap();
    assert!(
        stored_session_id.starts_with("gateway-"),
        "{stored_session_id}"
    );
    assert!(
        stored_session_id.ends_with(&format!("-{session_id}")),
        "{stored_session_id}"
    );
    assert_eq!(info["source"], "tui");
    assert_eq!(info["lazy"], false);
    assert_eq!(info["profile_id"], "default");
    assert_eq!(info["desktop_protocol"], GATEWAY_WS_PROTOCOL);
    assert_eq!(info["message_count"], 0);
    assert_eq!(info["live_message_count"], 0);
    assert_eq!(info["running"], false);
    assert_eq!(info["archived"], false);
    assert_eq!(info["approval_mode"], "manual");
    assert_eq!(info["usage"]["calls"], 0);
    assert_eq!(info["usage"]["cost_status"], "unknown");

    let active = call_ok(
        &mut socket,
        3,
        "session.active_list",
        json!({"current_session_id": session_id}),
    )
    .await;
    let rows = active["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], session_id);
    assert_eq!(rows[0]["current"], true);
    assert_eq!(rows[0]["status"], "idle");
    assert_eq!(rows[0]["session_key"], session_id);
    assert_eq!(rows[0]["message_count"], 0);

    let usage = call_ok(
        &mut socket,
        4,
        "session.usage",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(usage["session_id"], session_id);
    assert_eq!(usage["calls"], 0);
    assert_eq!(usage["message_count"], 0);
    assert_eq!(usage["user_messages"], 0);
    assert_eq!(usage["assistant_messages"], 0);

    let aggregate = call_ok(&mut socket, 5, "session.usage", json!({})).await;
    assert_eq!(aggregate["sessions"], 1);
    assert!(aggregate["session_id"].is_null());
    assert_eq!(aggregate["message_count"], 0);

    let missing = call_error(
        &mut socket,
        6,
        "session.info",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_not_found(&missing);

    let bad_type = call_error(&mut socket, 7, "session.info", json!({"session_id": 5})).await;
    assert_eq!(bad_type["code"], -32602);

    let unknown_field = call_error(
        &mut socket,
        8,
        "session.info",
        json!({"session_id": session_id, "extra": true}),
    )
    .await;
    assert_eq!(unknown_field["code"], -32602);

    let routed = call_ok(
        &mut socket,
        10,
        "session.info",
        json!({"session_id": session_id, "profile": "default"}),
    )
    .await;
    assert_eq!(routed["session_key"], session_id);

    let bad_usage = call_error(
        &mut socket,
        9,
        "session.usage",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_not_found(&bad_usage);
}

#[tokio::test]
async fn session_title_reads_sets_and_persists_a_row() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui", "title": ""})).await;

    let read = call_ok(
        &mut socket,
        2,
        "session.title",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(read["title"], "");
    assert_eq!(read["session_key"], session_id);

    let set = call_ok(
        &mut socket,
        3,
        "session.title",
        json!({"session_id": session_id, "title": "  Alpha   chat  "}),
    )
    .await;
    assert_eq!(set["title"], "Alpha chat");
    assert_eq!(set["pending"], false);

    let stored = rusqlite::Connection::open(harness.root.join("state.db")).unwrap();
    let stored_title: String = stored
        .query_row(
            "SELECT title FROM sessions ORDER BY started_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("titled durable row");
    assert_eq!(stored_title, "Alpha chat");

    let read_back = call_ok(
        &mut socket,
        4,
        "session.title",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(read_back["title"], "Alpha chat");
    assert_eq!(read_back["session_key"], session_id);

    let info = call_ok(
        &mut socket,
        5,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["title"], "Alpha chat");

    // The durable row already exists; the second set is a real title mutation and persists.
    let changed = call_ok(
        &mut socket,
        6,
        "session.title",
        json!({"session_id": session_id, "title": "Beta chat"}),
    )
    .await;
    assert_eq!(changed["title"], "Beta chat");
    assert_eq!(changed["pending"], false);
    let stored_title: String = stored
        .query_row(
            "SELECT title FROM sessions ORDER BY started_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("mutated durable title");
    assert_eq!(stored_title, "Beta chat");

    let empty = call_error(
        &mut socket,
        7,
        "session.title",
        json!({"session_id": session_id, "title": "   "}),
    )
    .await;
    assert_eq!(empty["code"], 4001);
    assert_eq!(empty["data"]["field"], "title");

    let too_long = call_error(
        &mut socket,
        8,
        "session.title",
        json!({"session_id": session_id, "title": "x".repeat(101)}),
    )
    .await;
    assert_eq!(too_long["code"], 4001);
    assert_eq!(too_long["data"]["field"], "title");

    let unknown = call_error(
        &mut socket,
        9,
        "session.title",
        json!({"session_id": session_id, "title": "x", "extra": true}),
    )
    .await;
    assert_eq!(unknown["code"], -32602);
}

#[tokio::test]
async fn groups_approvals_and_skills_surfaces_validate_and_persist() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let groups = call_ok(&mut socket, 2, "groups.list", json!({})).await;
    assert!(groups["rooms"].as_array().unwrap().is_empty());
    assert!(groups["next_offset"].is_null());

    let bad_limit = call_error(&mut socket, 3, "groups.list", json!({"limit": 0})).await;
    assert_eq!(bad_limit["code"], 4001);
    assert_eq!(bad_limit["data"]["field"], "limit");

    let active_limit =
        call_error(&mut socket, 30, "session.active_list", json!({"limit": 1})).await;
    assert_eq!(active_limit["code"], -32602);

    let skills_bad_revision = call_error(
        &mut socket,
        31,
        "skills.changed",
        json!({"known_revision": "not-a-number"}),
    )
    .await;
    assert_eq!(skills_bad_revision["code"], -32602);

    let capabilities = call_ok(&mut socket, 4, "groups.capabilities", json!({})).await;
    assert_eq!(capabilities["driver"], false);
    assert_eq!(capabilities["persistent_process"], false);
    assert_eq!(capabilities["room_link"]["enabled"], false);
    assert_eq!(capabilities["room_link"]["reason"], "unsupported_host");
    assert_eq!(
        capabilities["authority_gateway_id"],
        "gateway-methods-fixture"
    );
    assert_eq!(
        capabilities["methods"],
        json!(["groups.capabilities", "groups.list"])
    );

    let mode = call_ok(&mut socket, 5, "approvals.mode", json!({})).await;
    assert_eq!(mode["key"], "approvals.mode");
    assert_eq!(mode["value"], "manual");

    let set = call_ok(&mut socket, 6, "approvals.mode", json!({"mode": "SMART"})).await;
    assert_eq!(set["value"], "smart");
    let config = fs::read_to_string(harness.root.join("config.yaml")).unwrap();
    assert!(
        config.contains("approvals"),
        "config was not persisted: {config}"
    );
    assert!(
        config.contains("smart"),
        "config was not persisted: {config}"
    );

    let read = call_ok(&mut socket, 7, "approvals.mode", json!({})).await;
    assert_eq!(read["value"], "smart");
    let info = call_ok(
        &mut socket,
        8,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["approval_mode"], "smart");

    let refused = call_error(&mut socket, 9, "approvals.mode", json!({"mode": "yolo"})).await;
    assert_eq!(refused["code"], 4001);
    assert_eq!(refused["data"]["field"], "mode");

    let first = call_ok(&mut socket, 10, "skills.changed", json!({})).await;
    let first_revision = first["revision"].as_u64().unwrap();
    assert!(!first["signature"].as_str().unwrap().is_empty());

    let same = call_ok(&mut socket, 11, "skills.changed", json!({})).await;
    assert_eq!(same["revision"], first_revision);
    assert_eq!(same["changed"], false);

    fs::create_dir_all(harness.root.join("skills").join("demo")).unwrap();
    fs::write(
        harness.root.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: demo skill\n---\nbody\n",
    )
    .unwrap();
    let moved = call_ok(
        &mut socket,
        12,
        "skills.changed",
        json!({"known_revision": first_revision}),
    )
    .await;
    assert_eq!(moved["revision"], first_revision + 1);
    assert_eq!(moved["changed"], true);
}

#[tokio::test]
async fn absent_hosts_and_missing_compressors_refuse_precisely() {
    let harness = Harness::start(None).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(&mut socket, 1, json!({"source": "tui"})).await;

    let compress = call_error(
        &mut socket,
        2,
        "session.compress",
        json!({"session_id": session_id}),
    )
    .await;
    assert_error_reason(&compress, -32601, "method_not_available");
    assert_eq!(compress["data"]["capability"], "transcript_compressor");

    let missing_session = call_error(
        &mut socket,
        3,
        "session.compress",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_not_found(&missing_session);

    let reload = call_ok(&mut socket, 4, "reload.mcp", json!({"confirm": true})).await;
    assert_eq!(reload["status"], "reloaded");
    assert!(reload["message"]
        .as_str()
        .unwrap_or("")
        .contains("MCP servers reconciled"));

    let reload_missing = call_error(
        &mut socket,
        5,
        "reload.mcp",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_not_found(&reload_missing);

    let preview = call_error(
        &mut socket,
        6,
        "preview.act",
        json!({"session_id": session_id, "action": "click"}),
    )
    .await;
    assert_error_reason(&preview, -32601, "unsupported_host");
    assert_eq!(preview["data"]["host"], "desktop_preview");

    let preview_missing_action = call_error(
        &mut socket,
        7,
        "preview.act",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(preview_missing_action["code"], -32602);

    let notification = call_error(
        &mut socket,
        8,
        "notification.show",
        json!({
            "session_id": session_id,
            "text": "hello",
            "level": "info",
            "kind": "ttl"
        }),
    )
    .await;
    assert_error_reason(&notification, -32601, "unsupported_host");
    assert_eq!(notification["data"]["host"], "desktop_notification");

    let notification_level = call_error(
        &mut socket,
        9,
        "notification.show",
        json!({"text": "hello", "level": "loud", "kind": "ttl"}),
    )
    .await;
    assert_eq!(notification_level["code"], 4001);
    assert_eq!(notification_level["data"]["field"], "level");
}

#[tokio::test]
async fn session_interrupt_cancels_the_running_turn_once() {
    let provider = StallingProvider::start();
    let harness = Harness::start(Some(provider.config())).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["clarify"]}),
    )
    .await;

    let bad_generation = call_error(
        &mut socket,
        10,
        "session.interrupt",
        json!({"session_id": session_id, "execution_generation": "not-a-number"}),
    )
    .await;
    assert_eq!(bad_generation["code"], -32602);

    let submitted = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello", "submission_id": "sub-1"}),
    )
    .await;
    let admission_id = submitted["admission_id"].as_str().unwrap().to_owned();
    let generation = submitted["execution_generation"].as_u64().unwrap();

    let resume_refused = call_error(
        &mut socket,
        11,
        "session.interrupt",
        json!({"session_id": session_id, "resume": true}),
    )
    .await;
    assert_error_reason(&resume_refused, -32601, "method_not_available");
    assert_eq!(resume_refused["data"]["capability"], "paused_turn_resume");

    let stale = call_error(
        &mut socket,
        3,
        "session.interrupt",
        json!({"session_id": session_id, "execution_generation": generation + 1}),
    )
    .await;
    assert_error_reason(&stale, 4001, "stale_generation");

    let interrupted = call_ok(
        &mut socket,
        4,
        "session.interrupt",
        json!({"session_id": session_id, "execution_generation": generation}),
    )
    .await;
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["interrupted"], true);

    let receipt = call_ok(
        &mut socket,
        5,
        "prompt.receipt",
        json!({"session_id": session_id, "admission_id": admission_id}),
    )
    .await;
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "cancelled");

    let again = call_ok(
        &mut socket,
        6,
        "session.interrupt",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(again["status"], "not_interrupted");
    assert_eq!(again["interrupted"], false);

    let idle = call_ok(
        &mut socket,
        7,
        "session.interrupt",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(idle["status"], "not_interrupted");

    provider.stop();
}

#[tokio::test]
async fn tool_turn_emits_start_output_and_complete_events() {
    let provider = ScriptedProvider::start(vec![
        tool_call_body(&[("call-1", "execute_code", "{\"code\":\"\"}")], None),
        final_body("done"),
    ]);
    let harness = Harness::start(Some(provider.config())).await;
    let mut socket = connect_ready(&harness).await;
    let session_id = create_session(
        &mut socket,
        1,
        json!({"source": "tui", "toolsets": ["code_execution"]}),
    )
    .await;

    let submitted = call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "run", "submission_id": "sub-1"}),
    )
    .await;
    assert_eq!(submitted["status"], "started");

    let mut tool_events = Vec::new();
    loop {
        let frame = next_json(&mut socket).await;
        if frame["method"] != "event" {
            continue;
        }
        let event_type = frame["params"]["type"].as_str().unwrap_or_default();
        if event_type.starts_with("tool.") {
            tool_events.push((event_type.to_owned(), frame["params"]["payload"].clone()));
        }
        if event_type == "message.complete" {
            break;
        }
    }
    let event_types = tool_events
        .iter()
        .map(|(event_type, _)| event_type.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        event_types
            .iter()
            .filter(|event_type| **event_type == "tool.start")
            .count(),
        1,
        "tool events: {tool_events:?}"
    );
    assert_eq!(
        event_types
            .iter()
            .filter(|event_type| **event_type == "tool.output")
            .count(),
        1
    );
    assert_eq!(
        event_types
            .iter()
            .filter(|event_type| **event_type == "tool.complete")
            .count(),
        1
    );
    for (_, payload) in &tool_events {
        assert_eq!(payload["tool_id"], "call-1");
        assert_eq!(payload["name"], "execute_code");
    }

    let usage = call_ok(
        &mut socket,
        3,
        "session.usage",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(usage["calls"], 2, "one response per tool round plus final");
}

// ── loopback provider fixtures ───────────────────────────────────────────────────────────────

struct StallingProvider {
    base_url: String,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl StallingProvider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling provider");
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = thread::spawn(move || {
            let mut held = Vec::new();
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(100)))
                            .ok();
                        let mut buffer = [0u8; 8192];
                        let _ = stream.read(&mut buffer);
                        // Keep the socket open without ever writing a response: the gateway
                        // worker stays blocked in its provider read until its own deadline.
                        held.push(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            stop,
            join: Some(join),
        }
    }

    fn config(&self) -> GatewayProviderConfig {
        GatewayProviderConfig::new(self.base_url.clone(), "fixture-model")
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(10))
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for StallingProvider {
    fn drop(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            join.join().ok();
        }
    }
}

struct ScriptedProvider {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: Option<JoinHandle<()>>,
}

impl ScriptedProvider {
    fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted provider");
        let address = listener.local_addr().unwrap();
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
        Self {
            base_url: format!("http://{address}"),
            requests,
            join: Some(join),
        }
    }

    fn config(&self) -> GatewayProviderConfig {
        GatewayProviderConfig::new(self.base_url.clone(), "fixture-model")
    }
}

impl Drop for ScriptedProvider {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            join.join().ok();
        }
        while self.requests.try_recv().is_ok() {}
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
