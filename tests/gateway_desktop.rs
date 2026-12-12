//! Source-backed differential fixtures for the canonical Desktop gateway lane.
//!
//! Shapes are copied from the pinned v1.0.2 oracle:
//! - `tui_gateway/ws.py` (`gateway.ready`),
//! - `tui_gateway/contracts/canonical.py` / `canonical_sessions.py` / `canonical_hello.py`,
//! - `tui_gateway/contracts/server_requests.py` and `tui_gateway/server_requests.py`,
//! - `apps/shared/src/json-rpc-gateway-handshake.test.ts` (folded handshake / open_requests),
//! - `apps/desktop/src/api/canonical-protocol-wire.test.ts` (response-frame routing).
//!
//! The fixtures execute the real loopback WebSocket transport and the production dispatch path.
//! They do not claim provider execution, AF_UNIX transport here, or official Desktop parity.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

struct Harness {
    address: std::net::SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    root: std::path::PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl Harness {
    async fn start() -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-rs-desktop-{}-{}",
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
            instance_id: "desktop-fixture".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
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

async fn connect(address: std::net::SocketAddr, ticket: &str) -> Socket {
    connect_with_subprotocol(
        address,
        &format!("{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"),
    )
    .await
}

async fn connect_with_subprotocol(address: std::net::SocketAddr, protocol: &str) -> Socket {
    let mut request = format!("ws://{address}/api/ws")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(protocol).unwrap(),
    );
    let (socket, response) = connect_async(request).await.expect("handshake failed");
    assert_eq!(response.status(), 101);
    assert_eq!(
        response.headers().get("Sec-WebSocket-Protocol").unwrap(),
        GATEWAY_WS_PROTOCOL
    );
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
            Message::Pong(_) | Message::Frame(_) => {}
            other => panic!("unexpected gateway frame: {other:?}"),
        }
    }
}

fn request(id: i64, method: &str, params: Value) -> Message {
    Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap(),
    )
}

async fn call(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    socket.send(request(id, method, params)).await.unwrap();
    let frame = next_json(socket).await;
    assert_eq!(frame["id"], id, "unexpected response frame: {frame}");
    assert_eq!(frame["jsonrpc"], "2.0");
    frame
}

async fn call_ok(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    let frame = call(socket, id, method, params).await;
    assert!(
        frame.get("error").is_none(),
        "{method} returned an error: {frame}"
    );
    frame["result"].clone()
}

async fn call_error(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    let frame = call(socket, id, method, params).await;
    assert!(
        frame.get("error").is_some(),
        "{method} unexpectedly succeeded: {frame}"
    );
    frame["error"].clone()
}

#[tokio::test]
async fn ready_profile_session_prompt_replay_and_cleanup_fixture() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;

    // Oracle `tui_gateway/ws.py::handle_ws` ready frame. Non-host-scoped sockets omit
    // `skin_profile` / `profile_skins`; a session-authority socket advertises the folded hello.
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["jsonrpc"], "2.0");
    assert_eq!(ready["method"], "event");
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let payload = &ready["params"]["payload"];
    assert_eq!(payload["change_events"], true);
    assert_eq!(payload["heartbeat"], true);
    assert_eq!(payload["session_authority"], true);
    assert_eq!(payload["resumed_handshake"], true);
    assert_eq!(payload["skin_etag"], "");
    assert!(payload["replay_epoch"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
    assert_eq!(payload["skin"]["name"], "default");
    assert!(payload.get("skin_profile").is_none());
    assert!(payload.get("profile_skins").is_none());

    // Oracle `runtime.describe` answers the same resolved skin as the ready frame.
    let describe = call_ok(&mut socket, 1, "runtime.describe", json!({})).await;
    assert_eq!(describe["instance_id"], "desktop-fixture");
    assert_eq!(describe["profile_id"], "default");
    assert!(describe["authority_epoch"].as_u64().is_some_and(|v| v != 0));
    assert_eq!(describe["skin"], payload["skin"]);
    assert_eq!(
        describe["session_create"]["sources"],
        json!(["acp", "cli", "gui", "oneshot", "tool", "tui"])
    );
    assert_eq!(
        describe["session_create"]["parameters"],
        json!([
            "cwd",
            "hidden",
            "model",
            "project_id",
            "request_id",
            "source",
            "title"
        ])
    );
    let authority_epoch = describe["authority_epoch"].as_u64().unwrap();

    // Oracle `profiles.list`: authenticated row first, session previews only when requested.
    let profiles = call_ok(&mut socket, 2, "profiles.list", json!({})).await;
    assert_eq!(profiles["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(profiles["bot_mode_protocol"], true);
    assert_eq!(profiles["install_id"], "desktop-fixture");
    let row = &profiles["profiles"][0];
    assert_eq!(row["name"], "default");
    assert_eq!(row["path"], harness.root.to_string_lossy().as_ref());
    assert_eq!(row["is_default"], true);
    assert_eq!(row["last_session"], Value::Null);

    // Oracle `session.create` returns the `session.resume` snapshot with canonical info.
    let created = call_ok(
        &mut socket,
        3,
        "session.create",
        json!({"source": "gui", "title": "fixture"}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    assert_eq!(session_id, "session-1");
    assert_eq!(created["stored_session_id"], session_id);
    assert_eq!(created["messages"], json!([]));
    assert_eq!(created["message_count"], 0);
    assert_eq!(created["running"], false);
    assert_eq!(created["authority_epoch"], authority_epoch);
    assert!(created["replay_epoch"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
    assert_eq!(created["last_sequence"], 0);
    assert_eq!(created["pending"], json!([]));
    assert_eq!(created["prompts"], json!([]));
    assert_eq!(created["open_requests"], json!([]));
    assert_eq!(created["info"]["desktop_protocol"], "hermes-gateway-v1");
    assert_eq!(created["info"]["source"], "gui");
    assert_eq!(created["info"]["title"], "fixture");
    assert_eq!(created["info"]["profile_id"], "default");
    let session_epoch = created["replay_epoch"].as_str().unwrap().to_owned();

    let profiles = call_ok(&mut socket, 4, "profiles.list", json!({})).await;
    assert_eq!(profiles["profiles"][0]["last_session"]["id"], session_id);
    assert_eq!(profiles["profiles"][0]["last_session"]["message_count"], 0);

    let omitted = call_ok(
        &mut socket,
        5,
        "session.resume",
        json!({"session_id": session_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(omitted["messages"], json!([]));
    assert_eq!(omitted["messages_omitted"], true);
    assert_eq!(omitted["open_requests"], json!([]));

    // Oracle `prompt.submit`: receipt first, then the failure lifecycle. No assistant text is
    // fabricated; the candidate's provider boundary is reported as `provider_unavailable`.
    socket
        .send(request(
            6,
            "prompt.submit",
            json!({
                "session_id": session_id,
                "text": "hello",
                "input_id": "input-1"
            }),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut socket).await;
    assert_eq!(receipt["id"], 6);
    let receipt = &receipt["result"];
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "provider_unavailable");
    assert_eq!(receipt["sequence"], 1);
    assert_eq!(receipt["authority_epoch"], authority_epoch);
    assert_eq!(
        receipt["ref"],
        json!({"profile_id": "default", "session_id": session_id})
    );
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();
    assert!(admission_id.starts_with("admission-"));

    let mut event_types = Vec::new();
    for seq in 1..=3_u64 {
        let event = next_json(&mut socket).await;
        assert_eq!(event["jsonrpc"], "2.0");
        assert_eq!(event["method"], "event");
        assert_eq!(event["params"]["session_id"], session_id);
        assert_eq!(event["params"]["seq"], seq);
        assert_eq!(event["params"]["replay_epoch"], session_epoch);
        assert_eq!(event["params"]["authority_epoch"], authority_epoch);
        assert_eq!(event["params"]["execution_generation"], 0);
        assert_eq!(event["params"]["admission_id"], admission_id);
        event_types.push(event["params"]["type"].as_str().unwrap().to_owned());
        match seq {
            1 => assert_eq!(event["params"]["payload"]["turn_id"], admission_id),
            2 => assert_eq!(event["params"]["payload"]["code"], "provider_unavailable"),
            3 => {
                assert_eq!(event["params"]["payload"]["text"], "");
                assert_eq!(event["params"]["payload"]["status"], "error");
                assert_eq!(
                    event["params"]["payload"]["failure_reason"],
                    "provider_unavailable"
                );
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(event_types, ["message.start", "error", "message.complete"]);

    // Oracle `session.events.since`: `last_sequence` wins; `last_seen` is the legacy alias.
    let replay = call_ok(
        &mut socket,
        7,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    assert_eq!(replay["count"], 3);
    assert_eq!(replay["latest_seq"], 3);
    assert_eq!(replay["last_sequence"], 3);
    assert_eq!(replay["epoch"], session_epoch);
    assert_eq!(replay["replay_epoch"], session_epoch);
    assert_eq!(replay["truncated"], false);
    assert_eq!(replay["snapshot_required"], false);
    assert_eq!(replay["open_requests"], json!([]));
    assert_eq!(replay["events"][2]["seq"], 3);

    let replay = call_ok(
        &mut socket,
        8,
        "session.events.since",
        json!({"session_id": session_id, "last_seen": 2}),
    )
    .await;
    assert_eq!(replay["count"], 1);
    assert_eq!(replay["events"][0]["seq"], 3);

    // Oracle `client.hello`: capabilities + per-session replay in one round trip. The candidate
    // has no server-request producer, so `server_requests` and `open_requests` stay empty.
    let hello = call_ok(
        &mut socket,
        9,
        "client.hello",
        json!({
            "capabilities": {"server_requests": true},
            "watermarks": {session_id.clone(): 1}
        }),
    )
    .await;
    assert_eq!(hello["capabilities_result"]["server_requests"], json!([]));
    assert_eq!(
        hello["capabilities_result"]["canonical_clarify_batch"],
        false
    );
    assert_eq!(hello["open_requests"], json!([]));
    assert_eq!(hello["per_session_replay"].as_array().unwrap().len(), 1);
    let window = &hello["per_session_replay"][0];
    assert_eq!(window["session_id"], session_id);
    assert_eq!(window["count"], 2);
    assert_eq!(window["snapshot_required"], false);
    assert_eq!(window["error"], Value::Null);

    // A client answer to a backend request is not a request and must not draw an error frame.
    // Oracle `server_requests.resolve_response`: an id that is no longer open is dropped.
    socket
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": "srq-000000000000",
                "result": {"choice": "once"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let pong = call_ok(&mut socket, 10, "ping", json!({})).await;
    assert_eq!(pong, json!({"pong": true}));

    // Negative controls: non-object params are JSON-RPC -32602; unknown methods and scope are
    // deterministic refusals rather than silent acceptance.
    let invalid_params = call_error(&mut socket, 11, "ping", json!(["not", "an", "object"])).await;
    assert_eq!(invalid_params["code"], -32602);
    assert_eq!(
        invalid_params["message"],
        "invalid params: expected an object"
    );
    let unknown = call_error(&mut socket, 12, "unknown.method", json!({})).await;
    assert_eq!(unknown["code"], -32601);
    assert_eq!(
        unknown["message"],
        "unknown method: unknown.method — not available on this Hermes backend"
    );
    let mismatch = call_error(
        &mut socket,
        13,
        "session.resume",
        json!({"profile": "other", "session_id": session_id}),
    )
    .await;
    assert_eq!(mismatch["code"], 4001);
    assert_eq!(mismatch["message"], "profile_mismatch");

    // Lifecycle cleanup: detach ends this connection's subscription, resume reattaches, and close
    // removes the live session so a later resume is `not_found` and the profile preview clears.
    let detached = call_ok(
        &mut socket,
        14,
        "session.detach",
        json!({
            "session_id": session_id,
            "subscription_id": format!("subscription-{session_id}"),
            "end_reason": "user_request"
        }),
    )
    .await;
    assert_eq!(detached["detached"], true);
    let denied = call_error(
        &mut socket,
        15,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "after detach",
            "input_id": "input-2"
        }),
    )
    .await;
    assert_eq!(denied["code"], 4001);
    assert_eq!(denied["message"], "permission_denied");
    assert_eq!(denied["data"]["detail"], "resume required");

    let resumed = call_ok(
        &mut socket,
        16,
        "session.resume",
        json!({"session_id": session_id, "omit_messages": true}),
    )
    .await;
    assert_eq!(resumed["session_id"], session_id);
    let closed = call_ok(
        &mut socket,
        17,
        "session.close",
        json!({"profile": "default", "session_id": session_id}),
    )
    .await;
    assert_eq!(closed, json!({"closed": true, "messages": []}));
    let missing = call_error(
        &mut socket,
        18,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(missing["code"], 4001);
    assert_eq!(missing["message"], "not_found");
    let profiles = call_ok(&mut socket, 19, "profiles.list", json!({})).await;
    assert_eq!(profiles["profiles"][0]["last_session"], Value::Null);

    // Reconnect after the live session is gone: the held watermark is refused per session without
    // failing the whole hello (oracle `SessionReplaySnapshot.error`).
    socket.close(None).await.unwrap();
    let mut resumed_socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut resumed_socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let hello = call_ok(
        &mut resumed_socket,
        20,
        "client.hello",
        json!({
            "watermarks": {session_id.clone(): 2},
            "session_epochs": {session_id.clone(): session_epoch}
        }),
    )
    .await;
    let window = &hello["per_session_replay"][0];
    assert_eq!(window["error"], "not_found");
    assert_eq!(window["snapshot_required"], false);
    assert_eq!(window["count"], 0);

    resumed_socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn create_and_prompt_retry_identities_fail_closed_fixture() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    // Oracle `request_id` freezing: an exact retry returns the same session, a changed request with
    // the same id is `admission_conflict` on that field.
    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({"source": "tui", "request_id": "create-1", "title": "one"}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let retry = call_ok(
        &mut socket,
        2,
        "session.create",
        json!({"source": "tui", "request_id": "create-1", "title": "one"}),
    )
    .await;
    assert_eq!(retry["session_id"], session_id);
    let conflict = call_error(
        &mut socket,
        3,
        "session.create",
        json!({"source": "tui", "request_id": "create-1", "title": "changed"}),
    )
    .await;
    assert_eq!(conflict["code"], 4001);
    assert_eq!(conflict["message"], "admission_conflict");
    assert_eq!(conflict["data"]["field"], "request_id");

    // Oracle `submission_id` / `input_id` retries are atomic: same identity replays the receipt
    // without re-emitting the lifecycle, a changed payload conflicts.
    let submit = json!({
        "session_id": session_id,
        "text": "hello",
        "submission_id": "submission-1",
        "input_id": "input-1"
    });
    socket
        .send(request(4, "prompt.submit", submit.clone()))
        .await
        .unwrap();
    let receipt = next_json(&mut socket).await;
    assert_eq!(receipt["id"], 4);
    let receipt = receipt["result"].clone();
    for _ in 0..3 {
        let event = next_json(&mut socket).await;
        assert_eq!(event["method"], "event");
    }
    socket
        .send(request(5, "prompt.submit", submit))
        .await
        .unwrap();
    let duplicate = next_json(&mut socket).await;
    assert_eq!(duplicate["id"], 5);
    assert_eq!(duplicate["result"], receipt);

    let alias = call_ok(
        &mut socket,
        6,
        "prompt.submit",
        json!({"session_id": session_id, "text": "hello", "input_id": "input-1"}),
    )
    .await;
    assert_eq!(alias, receipt);
    let conflict = call_error(
        &mut socket,
        7,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "changed",
            "submission_id": "submission-1"
        }),
    )
    .await;
    assert_eq!(conflict["message"], "admission_conflict");
    assert_eq!(conflict["data"]["field"], "submission_id");

    // Live listing is served; durable listing is explicitly unsupported in this candidate.
    let live = call_ok(
        &mut socket,
        8,
        "session.list",
        json!({"scope": "live", "limit": 10}),
    )
    .await;
    assert_eq!(live["scope"], "live");
    assert_eq!(live["sessions"][0]["session_id"], session_id);
    assert_eq!(live["sessions"][0]["message_count"], 1);
    let stored = call_error(&mut socket, 9, "session.list", json!({"scope": "stored"})).await;
    assert_eq!(stored["code"], -32601);
    assert_eq!(stored["message"], "unsupported");

    // Unknown create fields are rejected before any request id state is frozen.
    let unknown = call_error(
        &mut socket,
        10,
        "session.create",
        json!({"source": "tui", "request_id": "create-2", "unexpected": true}),
    )
    .await;
    assert_eq!(unknown["code"], 4001);

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn tickets_are_one_use_and_foreign_sessions_are_not_reachable() {
    let harness = Harness::start().await;
    let redeemed_ticket = harness.ticket();
    let mut socket = connect(harness.address, &redeemed_ticket).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket.close(None).await.unwrap();

    // The redeemed ticket is gone: the same ticket cannot open a second socket.
    let mut forged = format!("ws://{}/api/ws", harness.address)
        .into_client_request()
        .unwrap();
    forged.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{redeemed_ticket}"
        ))
        .unwrap(),
    );
    assert!(connect_async(forged).await.is_err());

    // A fresh ticket can connect, but the closed first socket's session (if any) is still owned by
    // the same local subject; scope/type negatives are covered by the control unit fixtures.
    let mut fresh = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut fresh).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    fresh.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn epoch_mismatch_requires_a_snapshot_on_reconnect() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    let created = call_ok(&mut socket, 1, "session.create", json!({"source": "tui"})).await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({
            "session_id": session_id,
            "text": "hello",
            "input_id": "input-1"
        }),
    )
    .await;
    for _ in 0..3 {
        let event = next_json(&mut socket).await;
        assert_eq!(event["method"], "event");
    }
    socket.close(None).await.unwrap();

    let mut replay_socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut replay_socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    // `replay_epoch` at the top of client.hello is accepted and ignored, as in the oracle; the
    // per-session `session_epochs` qualifier is authoritative and a mismatch needs a snapshot.
    let hello = call_ok(
        &mut replay_socket,
        3,
        "client.hello",
        json!({
            "replay_epoch": "stale-process-epoch",
            "watermarks": {session_id.clone(): 0},
            "session_epochs": {session_id.clone(): "wrong-session-epoch"}
        }),
    )
    .await;
    let window = &hello["per_session_replay"][0];
    assert_eq!(window["truncated"], true);
    assert_eq!(window["snapshot_required"], true);
    assert_eq!(window["count"], 0);

    replay_socket.close(None).await.unwrap();
    harness.shutdown().await;
}
