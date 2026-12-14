//! Loopback witnesses for the gateway capability surfaces: cron, kanban, memory, files, and
//! the durable session transcript reads.
//!
//! Every test drives the real authenticated WebSocket, the production dispatch path, and the
//! profile's real stores. Seeds for cron and kanban go through the same registered tools the
//! gateway surface dispatches, so the tests prove the surface reaches production code rather
//! than a test copy.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionStore};
use hermes_agent_rs::tools::{
    DispatchRequest, DispatchStatus, Scope, ToolRuntime, MAX_TOOL_TIMEOUT,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
    async fn start() -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-rs-gateway-surfaces-{}-{}",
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
            instance_id: "gateway-surfaces-fixture".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
            provider: None,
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

    fn home(&self) -> ProfileHome {
        ProfileHome {
            root: self.root.clone(),
            home: self.root.clone(),
            name: "default".to_owned(),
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

/// Buffers event/notification frames read while awaiting a response.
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
    let ready = next_raw_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket
}

/// Seed or inspect a profile store through the same registered tool the surface dispatches.
fn tool_call(home: &ProfileHome, tool: &str, arguments: Value) -> Value {
    let runtime = ToolRuntime::production_for_home(home.clone()).without_background_processes();
    let outcome = runtime.dispatch(
        DispatchRequest::new(tool, &arguments.to_string())
            .scope(Scope::Local)
            .timeout(MAX_TOOL_TIMEOUT),
    );
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "{tool} dispatch failed: {}",
        outcome.content
    );
    serde_json::from_str(&outcome.content).expect("tool returned JSON")
}

#[tokio::test]
async fn cron_surface_lists_shows_and_mutates_jobs() {
    let harness = Harness::start().await;
    let home = harness.home();
    let created = tool_call(
        &home,
        "cronjob_manage",
        json!({
            "action": "create",
            "schedule": "every 30m",
            "prompt": "report status",
            "name": "surface-cron"
        }),
    );
    assert_eq!(created["success"], true, "{created}");
    let job_id = created["job_id"].as_str().unwrap().to_owned();

    let mut socket = connect_ready(&harness).await;
    let list = call_ok(&mut socket, 1, "cron.list", json!({})).await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["jobs"][0]["job_id"], job_id);

    let show = call_ok(&mut socket, 2, "cron.show", json!({"job_id": job_id})).await;
    assert_eq!(show["job"]["name"], "surface-cron");
    assert_eq!(show["job"]["schedule"], "every 30m");

    let paused = call_ok(
        &mut socket,
        3,
        "cron.pause",
        json!({"job_id": "surface-cron"}),
    )
    .await;
    assert_eq!(paused["success"], true);
    assert_eq!(paused["job"]["state"], "paused");

    let resumed = call_ok(
        &mut socket,
        4,
        "cron.resume",
        json!({"name": "surface-cron"}),
    )
    .await;
    assert_eq!(resumed["success"], true);
    assert_eq!(resumed["job"]["state"], "scheduled");

    let removed = call_ok(&mut socket, 5, "cron.remove", json!({"job_id": job_id})).await;
    assert_eq!(removed["success"], true);
    assert_eq!(removed["removed_job"]["id"], job_id);

    let missing = call_error(&mut socket, 6, "cron.show", json!({"job_id": job_id})).await;
    assert_eq!(missing["code"], 4001);
    assert_eq!(missing["message"], "not_found");

    let run_missing =
        call_error(&mut socket, 7, "cron.run", json!({"job_id": "no-such-job"})).await;
    assert_eq!(run_missing["code"], 4001);
    assert_eq!(run_missing["message"], "not_found");

    let unknown = call_error(
        &mut socket,
        8,
        "cron.list",
        json!({"include_disabled": true}),
    )
    .await;
    assert_eq!(unknown["code"], -32602);
    assert_eq!(unknown["data"]["field"], "include_disabled");
}

#[tokio::test]
async fn kanban_surface_boards_list_and_show_tasks() {
    let harness = Harness::start().await;
    let home = harness.home();
    let mut socket = connect_ready(&harness).await;

    let boards = call_ok(&mut socket, 1, "kanban.boards", json!({})).await;
    assert_eq!(boards["count"], 1);
    assert_eq!(boards["current"], "default");
    assert_eq!(boards["boards"][0]["slug"], "default");
    assert_eq!(boards["boards"][0]["exists"], false);

    let empty = call_ok(&mut socket, 2, "kanban.list", json!({})).await;
    assert_eq!(empty["count"], 0);
    assert_eq!(empty["tasks"], json!([]));
    assert!(
        !home.home.join("kanban.db").exists(),
        "read-only board verbs must not create the database"
    );

    let created = tool_call(
        &home,
        "kanban_create",
        json!({"title": "Surface task", "assignee": "default"}),
    );
    assert_eq!(created["ok"], true, "{created}");
    let task_id = created["task_id"].as_str().unwrap().to_owned();

    let list = call_ok(
        &mut socket,
        3,
        "kanban.list",
        json!({"assignee": "default"}),
    )
    .await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["tasks"][0]["id"], task_id);

    let show = call_ok(&mut socket, 4, "kanban.show", json!({"task_id": task_id})).await;
    assert_eq!(show["task"]["id"], task_id);
    assert_eq!(show["task"]["title"], "Surface task");

    let missing = call_error(
        &mut socket,
        5,
        "kanban.show",
        json!({"task_id": "task-missing"}),
    )
    .await;
    assert_eq!(missing["message"], "not_found");

    let other_board = call_error(&mut socket, 6, "kanban.list", json!({"board": "other"})).await;
    assert_eq!(other_board["code"], 4001);
    assert_eq!(other_board["data"]["field"], "board");

    let bad_limit = call_error(&mut socket, 7, "kanban.list", json!({"limit": 0})).await;
    assert_eq!(bad_limit["code"], 4001);
    assert_eq!(bad_limit["data"]["field"], "limit");
}

#[tokio::test]
async fn memory_surface_lists_adds_and_removes_entries() {
    let harness = Harness::start().await;
    let mut socket = connect_ready(&harness).await;

    let empty = call_ok(&mut socket, 1, "memory.list", json!({"target": "user"})).await;
    assert_eq!(empty["count"], 0);
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["limit"], 1375);

    let added = call_ok(
        &mut socket,
        2,
        "memory.add",
        json!({"target": "user", "content": "prefers concise reports"}),
    )
    .await;
    assert_eq!(added["success"], true);
    assert_eq!(added["target"], "user");

    let listed = call_ok(&mut socket, 3, "memory.list", json!({"target": "user"})).await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["entries"][0], "prefers concise reports");
    assert!(listed["chars"].as_u64().unwrap() > 0);

    let removed = call_ok(
        &mut socket,
        4,
        "memory.remove",
        json!({"target": "user", "old_text": "prefers concise reports"}),
    )
    .await;
    assert_eq!(removed["success"], true);

    let empty = call_ok(&mut socket, 5, "memory.list", json!({"target": "user"})).await;
    assert_eq!(empty["count"], 0);

    let bad_target = call_error(&mut socket, 6, "memory.list", json!({"target": "system"})).await;
    assert_eq!(bad_target["code"], 4001);
    assert_eq!(bad_target["data"]["field"], "target");

    let unknown = call_error(
        &mut socket,
        7,
        "memory.add",
        json!({"content": "x", "extra": 1}),
    )
    .await;
    assert_eq!(unknown["code"], -32602);
    assert_eq!(unknown["data"]["field"], "extra");
}

#[tokio::test]
async fn files_surface_reads_and_lists_inside_the_workspace() {
    let harness = Harness::start().await;
    let workspace = harness.root.join("workspace");
    fs::create_dir_all(workspace.join("notes")).unwrap();
    fs::write(workspace.join("notes").join("a.txt"), "alpha\nbeta\n").unwrap();
    fs::write(workspace.join("README.md"), "readme\n").unwrap();
    fs::write(workspace.join(".env"), "SECRET=1\n").unwrap();
    let workspace_arg = workspace.to_string_lossy().into_owned();

    let mut socket = connect_ready(&harness).await;
    let read = call_ok(
        &mut socket,
        1,
        "files.read",
        json!({"workspace": workspace_arg, "path": "notes/a.txt"}),
    )
    .await;
    assert_eq!(read["total_lines"], 2);
    assert!(read["content"].as_str().unwrap().contains("1|alpha"));
    assert!(read["content"].as_str().unwrap().contains("2|beta"));

    let listing = call_ok(
        &mut socket,
        2,
        "files.list",
        json!({"workspace": workspace_arg, "path": "."}),
    )
    .await;
    assert_eq!(listing["is_directory"], true);
    assert_eq!(listing["total_entries"], 2);
    assert!(listing["content"].as_str().unwrap().contains("notes/"));

    let escape = call_error(
        &mut socket,
        3,
        "files.read",
        json!({"workspace": workspace_arg, "path": "../outside.txt"}),
    )
    .await;
    assert_eq!(escape["code"], 4001);
    let details = escape["data"]["details"].as_str().unwrap();
    assert!(
        details.contains("resolves outside the workspace root"),
        "unexpected refusal: {details}"
    );

    let credential = call_error(
        &mut socket,
        4,
        "files.read",
        json!({"workspace": workspace_arg, "path": ".env"}),
    )
    .await;
    assert_eq!(credential["code"], 4001);
    assert!(credential["data"]["details"]
        .as_str()
        .unwrap()
        .contains("protected credential path"));

    let file_listing = call_error(
        &mut socket,
        5,
        "files.list",
        json!({"workspace": workspace_arg, "path": "notes/a.txt"}),
    )
    .await;
    assert_eq!(file_listing["code"], 4001);
    assert_eq!(file_listing["data"]["field"], "path");

    let directory_read = call_error(
        &mut socket,
        6,
        "files.read",
        json!({"workspace": workspace_arg, "path": "notes"}),
    )
    .await;
    assert_eq!(directory_read["code"], 4001);
    assert_eq!(directory_read["data"]["field"], "path");

    let missing_path = call_error(
        &mut socket,
        7,
        "files.read",
        json!({"workspace": workspace_arg}),
    )
    .await;
    assert_eq!(missing_path["code"], -32602);
    assert_eq!(missing_path["data"]["field"], "path");
}

#[tokio::test]
async fn session_history_and_search_read_the_durable_transcript() {
    let harness = Harness::start().await;
    let home = harness.home();
    {
        let store = SessionStore::open(&home).expect("open fixture store");
        store
            .create_session_with_id(
                "stored-history",
                "default",
                "fixture-model",
                Some("Stored history"),
                1_700_000_000,
            )
            .unwrap();
        store
            .append_messages(
                "stored-history",
                &[
                    MessageInput {
                        role: "user".to_owned(),
                        content: "zebra crossing notes".to_owned(),
                        created_at: 1_700_000_001,
                        tool_name: None,
                        tool_call_id: None,
                        tool_calls: None,
                    },
                    MessageInput {
                        role: "assistant".to_owned(),
                        content: "the zebra is here".to_owned(),
                        created_at: 1_700_000_002,
                        tool_name: None,
                        tool_call_id: None,
                        tool_calls: None,
                    },
                ],
            )
            .unwrap();
        store.end_session("stored-history", "test").unwrap();
    }

    let mut socket = connect_ready(&harness).await;
    let history = call_ok(
        &mut socket,
        1,
        "session.history",
        json!({"session_id": "stored-history"}),
    )
    .await;
    assert_eq!(history["count"], 2);
    assert_eq!(history["stored_session_id"], "stored-history");
    assert_eq!(history["truncated"], false);
    assert_eq!(history["messages"][0]["role"], "user");
    assert_eq!(history["messages"][0]["text"], "zebra crossing notes");
    assert!(history["messages"][0]["row_id"].as_u64().is_some());
    assert_eq!(history["messages"][1]["role"], "assistant");

    let page = call_ok(
        &mut socket,
        2,
        "session.history",
        json!({"session_id": "stored-history", "limit": 1}),
    )
    .await;
    assert_eq!(page["count"], 2);
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(page["next_offset"], 1);
    assert_eq!(page["truncated"], true);

    let second = call_ok(
        &mut socket,
        3,
        "session.history",
        json!({"session_id": "stored-history", "offset": 1, "limit": 1}),
    )
    .await;
    assert_eq!(second["messages"].as_array().unwrap().len(), 1);
    assert_eq!(second["messages"][0]["role"], "assistant");

    let search = call_ok(&mut socket, 4, "session.search", json!({"query": "zebra"})).await;
    assert_eq!(search["count"], 2);
    for hit in search["hits"].as_array().unwrap() {
        assert_eq!(hit["session_id"], "stored-history");
        assert!(hit["snippet"].as_str().unwrap().contains("zebra"));
        assert!(hit["rank"].is_number());
    }

    let filtered = call_ok(
        &mut socket,
        5,
        "session.search",
        json!({"query": "zebra", "session_id": "stored-history", "limit": 1}),
    )
    .await;
    assert_eq!(filtered["count"], 1);

    let no_hits = call_ok(
        &mut socket,
        6,
        "session.search",
        json!({"query": "giraffe"}),
    )
    .await;
    assert_eq!(no_hits["count"], 0);

    let missing = call_error(
        &mut socket,
        7,
        "session.history",
        json!({"session_id": "stored-missing"}),
    )
    .await;
    assert_eq!(missing["code"], 4001);
    assert_eq!(missing["message"], "not_found");

    let bad_limit = call_error(
        &mut socket,
        8,
        "session.history",
        json!({"session_id": "stored-history", "limit": 0}),
    )
    .await;
    assert_eq!(bad_limit["code"], 4001);
    assert_eq!(bad_limit["data"]["field"], "limit");

    let empty_query = call_error(&mut socket, 9, "session.search", json!({"query": "  "})).await;
    assert_eq!(empty_query["code"], 4001);
    assert_eq!(empty_query["data"]["field"], "query");
}
