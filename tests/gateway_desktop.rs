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
use hermes_agent_rs::controls::{
    ApprovalKind, ApprovalPrompt, ClarifyPrompt, ClarifyQuestion, SecretKind, SecretPrompt,
};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayControlError, GatewayControlHandle, GatewayServer, GATEWAY_WS_PROTOCOL,
    GATEWAY_WS_TICKET_PREFIX,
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
    controls: GatewayControlHandle,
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
            provider: None,
        });
        let runtime = server.bind().await.expect("loopback bind failed");
        let controls = runtime.control_handle();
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
            controls,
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
            "title",
            "toolsets"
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
    let stored_session_id = created["stored_session_id"].as_str().unwrap();
    assert!(
        stored_session_id.starts_with("gateway-"),
        "{stored_session_id}"
    );
    assert!(
        stored_session_id.ends_with("-session-1"),
        "{stored_session_id}"
    );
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

    // Oracle `client.hello`: capabilities + per-session replay in one round trip. This fixture
    // opens no controls, so `open_requests` stays empty while the supported server-request
    // methods are advertised.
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
    assert_eq!(
        hello["capabilities_result"]["server_requests"],
        json!(["approval", "clarify", "secret", "sudo"])
    );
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
    let stored_session_id = created["stored_session_id"].as_str().unwrap().to_owned();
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

    // Live and durable listings share the canonical row shape; stored rows come from the
    // profile's state.db so a restarted desktop/client still sees its sidebar sessions.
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
    let stored = call_ok(
        &mut socket,
        9,
        "session.list",
        json!({"scope": "stored", "limit": 10}),
    )
    .await;
    assert_eq!(stored["scope"], "stored");
    assert!(
        stored["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["session_id"] == stored_session_id),
        "{stored}"
    );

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

fn approval_prompt() -> Value {
    json!({
        "tool": "terminal",
        "kind": "command",
        "command": "echo fixture",
        "description": "run the fixture command",
        "path": null,
        "access": null,
        "host": null,
        "label": null,
        "risk": null,
        "allow_session": true,
        "allow_always": false
    })
}

fn server_approval_prompt() -> ApprovalPrompt {
    ApprovalPrompt {
        tool: Some("terminal".to_owned()),
        kind: ApprovalKind::Command,
        command: "echo server-request".to_owned(),
        description: "run the server-request fixture".to_owned(),
        path: None,
        access: None,
        host: None,
        label: None,
        risk: None,
        allow_session: true,
        allow_always: false,
    }
}

fn server_clarify_prompt() -> ClarifyPrompt {
    ClarifyPrompt {
        questions: vec![ClarifyQuestion {
            qid: "q1".to_owned(),
            question: "Proceed?".to_owned(),
            choices: Some(vec!["yes".to_owned(), "no".to_owned()]),
            multi_select: false,
        }],
    }
}

fn server_secret_prompt() -> SecretPrompt {
    SecretPrompt {
        kind: SecretKind::Sudo,
        prompt: "Password required".to_owned(),
        env_var: None,
        label: None,
    }
}

fn approval_request(session_id: &str, ttl_ms: Option<u64>) -> Value {
    let mut params = json!({
        "session_id": session_id,
        "method": "approval",
        "prompt": approval_prompt(),
    });
    if let Some(ttl_ms) = ttl_ms {
        params["ttl_ms"] = json!(ttl_ms);
    }
    params
}

#[tokio::test]
async fn session_control_lifecycle_owns_requests_and_resolves_response_frames() {
    let harness = Harness::start().await;
    let mut owner = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut owner).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let created = call_ok(&mut owner, 1, "session.create", json!({"source": "gui"})).await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();

    // A real approval request is opened on the attached session and returns the
    // oracle-shaped server-request frame plus the binding generation.
    let control = call_ok(
        &mut owner,
        2,
        "control.request",
        approval_request(&session_id, Some(60_000)),
    )
    .await;
    let request_id = control["request_id"].as_str().unwrap().to_owned();
    let generation = control["generation"].as_u64().unwrap();
    assert!(request_id.starts_with("srq-"));
    assert_eq!(control["state"], "pending");
    assert_eq!(control["method"], "approval");
    assert_eq!(control["frame"]["jsonrpc"], "2.0");
    assert_eq!(control["frame"]["id"], request_id);
    assert_eq!(control["frame"]["method"], "approval");
    assert_eq!(control["frame"]["params"]["session_id"], session_id);

    let list = call_ok(
        &mut owner,
        3,
        "control.list",
        json!({"session_id": session_id, "generation": generation}),
    )
    .await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["generation"], generation);
    assert_eq!(list["requests"][0]["request_id"], request_id);

    // A stale binding generation fails closed instead of rebinding.
    let stale = call_error(
        &mut owner,
        4,
        "control.list",
        json!({"session_id": session_id, "generation": generation + 1}),
    )
    .await;
    assert_eq!(stale["data"]["reason"], "stale_generation");

    // Ownership is the connection's attached session, not merely the profile.
    let mut stranger = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut stranger).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let stranger_session = call_ok(&mut stranger, 1, "session.create", json!({"source": "gui"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let denied = call_error(
        &mut owner,
        5,
        "control.list",
        json!({"session_id": stranger_session}),
    )
    .await;
    assert_eq!(denied["data"]["reason"], "permission_denied");
    let denied = call_error(
        &mut stranger,
        2,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id}),
    )
    .await;
    assert_eq!(denied["data"]["reason"], "permission_denied");

    // Malformed prompts and unimplemented methods are refused before any control opens.
    let mut malformed = approval_request(&session_id, None);
    malformed["prompt"]["unexpected"] = json!(true);
    let error = call_error(&mut owner, 6, "control.request", malformed).await;
    assert_eq!(error["message"], "invalid_params");
    let error = call_error(
        &mut owner,
        7,
        "control.request",
        json!({"session_id": session_id, "method": "shell", "prompt": {}}),
    )
    .await;
    assert_eq!(error["message"], "invalid_params");

    // A bulk approval is unsupported: the answer frame is dropped and the control
    // remains pending.
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {"choice": "once", "all": true}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 8, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        9,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "pending");

    // A valid response frame settles the approval exactly once.
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {"choice": "once", "all": false}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 10, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        11,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "answered");
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {"choice": "once"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 12, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        13,
        "control.status",
        json!({"session_id": session_id, "request_id": request_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "answered");

    // Clarify and secret controls use their own answer grammars; the secret value
    // is never echoed by a status or list response.
    let clarify = call_ok(
        &mut owner,
        14,
        "control.request",
        json!({
            "session_id": session_id,
            "method": "clarify",
            "prompt": {"questions": [{
                "qid": "q1",
                "question": "Proceed?",
                "choices": ["yes", "no"],
                "multi_select": false
            }]}
        }),
    )
    .await;
    let clarify_id = clarify["request_id"].as_str().unwrap().to_owned();
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": clarify_id,
                "result": {"outcome": "submitted", "answers": {"q1": "yes"}}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 15, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        16,
        "control.status",
        json!({"session_id": session_id, "request_id": clarify_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "answered");
    assert!(state.get("value").is_none());
    assert!(state.get("answers").is_none());

    let mismatch = call_error(
        &mut owner,
        17,
        "control.request",
        json!({
            "session_id": session_id,
            "method": "sudo",
            "prompt": {"kind": "secret", "prompt": "mismatched kind"}
        }),
    )
    .await;
    assert_eq!(mismatch["message"], "invalid_params");

    let secret = call_ok(
        &mut owner,
        18,
        "control.request",
        json!({
            "session_id": session_id,
            "method": "sudo",
            "prompt": {"kind": "sudo", "prompt": "Password required", "env_var": null, "label": null}
        }),
    )
    .await;
    let secret_id = secret["request_id"].as_str().unwrap().to_owned();
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": secret_id,
                "result": {"value": "fixture-secret-value"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 19, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        20,
        "control.status",
        json!({"session_id": session_id, "request_id": secret_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "answered");
    assert!(state.get("value").is_none());
    assert_eq!(state["frame"]["params"].get("value"), None);

    // Deadlines fail closed and an answer after expiry cannot revive the control.
    let expiring = call_ok(
        &mut owner,
        21,
        "control.request",
        approval_request(&session_id, Some(1)),
    )
    .await;
    let expiring_id = expiring["request_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(10)).await;
    let state = call_ok(
        &mut owner,
        22,
        "control.status",
        json!({"session_id": session_id, "request_id": expiring_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "expired");
    owner
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": expiring_id,
                "result": {"choice": "once"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut owner, 23, "ping", json!({})).await,
        json!({"pong": true})
    );
    let state = call_ok(
        &mut owner,
        24,
        "control.status",
        json!({"session_id": session_id, "request_id": expiring_id, "generation": generation}),
    )
    .await;
    assert_eq!(state["state"], "expired");

    // Closing the session cancels its binding and detaches it from the connection.
    call_ok(
        &mut owner,
        25,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    let closed = call_error(
        &mut owner,
        26,
        "control.request",
        approval_request(&session_id, None),
    )
    .await;
    assert_eq!(closed["data"]["reason"], "permission_denied");

    stranger.close(None).await.unwrap();
    owner.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn server_request_push_open_requests_and_owner_settlement_fixture() {
    let harness = Harness::start().await;
    let mut owner = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut owner).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let created = call_ok(&mut owner, 1, "session.create", json!({"source": "gui"})).await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();

    // A producer cannot store a request before an attached viewer advertises the
    // server-request half of the protocol, for a foreign subject, or for a missing session.
    assert_eq!(
        harness
            .controls
            .open_approval("local", &session_id, server_approval_prompt(), Some(60_000))
            .unwrap_err(),
        GatewayControlError::NoAttachedViewer
    );
    assert_eq!(
        harness
            .controls
            .open_approval("other", &session_id, server_approval_prompt(), Some(60_000))
            .unwrap_err(),
        GatewayControlError::Denied
    );
    assert_eq!(
        harness
            .controls
            .open_approval(
                "local",
                "session-missing",
                server_approval_prompt(),
                Some(60_000)
            )
            .unwrap_err(),
        GatewayControlError::NotFound
    );

    let capabilities = call_ok(
        &mut owner,
        2,
        "client.capabilities",
        json!({"server_requests": true}),
    )
    .await;
    assert_eq!(
        capabilities["server_requests"],
        json!(["approval", "clarify", "secret", "sudo"])
    );

    // The server-side seam stores one control and emits a real JSON-RPC request frame.
    let opened = harness
        .controls
        .open_approval("local", &session_id, server_approval_prompt(), Some(60_000))
        .unwrap();
    assert_eq!(opened.session_id, session_id);
    assert_eq!(opened.method, "approval");
    assert_eq!(opened.delivered, 1);
    assert!(opened.request_id.starts_with("srq-"));
    let pushed = next_json(&mut owner).await;
    assert_eq!(pushed["jsonrpc"], "2.0");
    assert_eq!(pushed["id"], opened.request_id);
    assert_eq!(pushed["method"], "approval");
    assert_eq!(pushed["params"]["session_id"], session_id);
    assert!(pushed.get("result").is_none());
    assert!(pushed["params"].get("value").is_none());
    assert!(pushed["params"].get("answers").is_none());

    // The open request is replay-visible in the resume snapshot.
    let resumed = call_ok(
        &mut owner,
        3,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["open_requests"].as_array().unwrap().len(), 1);
    let entry = &resumed["open_requests"][0];
    assert_eq!(entry["id"], opened.request_id);
    assert_eq!(entry["method"], "approval");
    assert_eq!(entry["params"]["session_id"], session_id);
    assert!(entry["params"].get("value").is_none());
    assert!(entry["params"].get("answers").is_none());
    let generation = opened.generation;
    let stale = call_error(
        &mut owner,
        4,
        "control.list",
        json!({"session_id": session_id, "generation": generation + 1}),
    )
    .await;
    assert_eq!(stale["data"]["reason"], "stale_generation");

    // Malformed and unknown answer frames are dropped without settling the request.
    for answer in [
        json!({"jsonrpc": "2.0", "id": opened.request_id, "result": {"choice": "bogus"}}),
        json!({"jsonrpc": "2.0", "id": "srq-ffffffffffff", "result": {"choice": "once"}}),
    ] {
        owner.send(Message::Text(answer.to_string())).await.unwrap();
    }
    assert_eq!(
        call_ok(&mut owner, 5, "ping", json!({})).await,
        json!({"pong": true})
    );
    let status = call_ok(
        &mut owner,
        6,
        "control.status",
        json!({"session_id": session_id, "request_id": opened.request_id, "generation": generation}),
    )
    .await;
    assert_eq!(status["state"], "pending");

    // A foreign connection with its own control binding cannot settle another session's request.
    let mut stranger = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut stranger).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let stranger_session = call_ok(&mut stranger, 1, "session.create", json!({"source": "gui"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    call_ok(
        &mut stranger,
        2,
        "control.request",
        approval_request(&stranger_session, None),
    )
    .await;
    stranger
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": opened.request_id,
                "result": {"choice": "once"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut stranger, 3, "ping", json!({})).await,
        json!({"pong": true})
    );
    let status = call_ok(
        &mut owner,
        7,
        "control.status",
        json!({"session_id": session_id, "request_id": opened.request_id, "generation": generation}),
    )
    .await;
    assert_eq!(status["state"], "pending");

    // Disconnect the opener: the pending control is not tied to one socket and must be replayed.
    owner.close(None).await.unwrap();
    let mut viewer = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut viewer).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let resumed = call_ok(
        &mut viewer,
        1,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["open_requests"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["open_requests"][0]["id"], opened.request_id);

    let hello = call_ok(
        &mut viewer,
        2,
        "client.hello",
        json!({
            "capabilities": {"server_requests": true},
            "watermarks": {session_id.clone(): 0}
        }),
    )
    .await;
    assert_eq!(
        hello["capabilities_result"]["server_requests"],
        json!(["approval", "clarify", "secret", "sudo"])
    );
    assert_eq!(hello["open_requests"].as_array().unwrap().len(), 1);
    assert_eq!(hello["open_requests"][0]["id"], opened.request_id);
    assert!(hello["open_requests"][0]["params"].get("value").is_none());

    let since = call_ok(
        &mut viewer,
        3,
        "session.events.since",
        json!({"session_id": session_id, "last_sequence": 0}),
    )
    .await;
    assert_eq!(since["open_requests"].as_array().unwrap().len(), 1);
    assert_eq!(since["open_requests"][0]["id"], opened.request_id);

    // The owner answer settles exactly once; a duplicate is dropped and changes nothing.
    for id in [4, 6] {
        viewer
            .send(Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": opened.request_id,
                    "result": {"choice": "once", "all": false}
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(
            call_ok(&mut viewer, id, "ping", json!({})).await,
            json!({"pong": true})
        );
        let status = call_ok(
            &mut viewer,
            id + 1,
            "control.status",
            json!({"session_id": session_id, "request_id": opened.request_id, "generation": generation}),
        )
        .await;
        assert_eq!(status["state"], "answered");
        assert!(status["frame"]["params"].get("value").is_none());
    }
    let resumed = call_ok(
        &mut viewer,
        8,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["open_requests"], json!([]));

    // The producer seam covers clarify as well; its request is replayed and answered with the
    // structured submitted grammar.
    let clarify = harness
        .controls
        .open_clarify("local", &session_id, server_clarify_prompt(), Some(60_000))
        .unwrap();
    assert_eq!(clarify.method, "clarify");
    let pushed = next_json(&mut viewer).await;
    assert_eq!(pushed["id"], clarify.request_id);
    assert_eq!(pushed["method"], "clarify");
    assert_eq!(pushed["params"]["session_id"], session_id);
    assert_eq!(pushed["params"]["questions"][0]["qid"], "q1");
    let resumed = call_ok(
        &mut viewer,
        9,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["open_requests"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["open_requests"][0]["id"], clarify.request_id);
    viewer
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": clarify.request_id,
                "result": {"outcome": "submitted", "answers": {"q1": "yes"}}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut viewer, 10, "ping", json!({})).await,
        json!({"pong": true})
    );
    let status = call_ok(
        &mut viewer,
        11,
        "control.status",
        json!({"session_id": session_id, "request_id": clarify.request_id, "generation": generation}),
    )
    .await;
    assert_eq!(status["state"], "answered");
    assert!(status["frame"]["params"].get("answers").is_none());

    // A producer-created secret request is pushed with its prompt only; the answer value is never
    // copied into replay metadata or control views.
    let secret = harness
        .controls
        .open_secret("local", &session_id, server_secret_prompt(), Some(60_000))
        .unwrap();
    assert_eq!(secret.method, "sudo");
    let pushed = next_json(&mut viewer).await;
    assert_eq!(pushed["id"], secret.request_id);
    assert_eq!(pushed["method"], "sudo");
    assert_eq!(pushed["params"]["session_id"], session_id);
    assert_eq!(pushed["params"]["prompt"], "Password required");
    assert!(pushed["params"].get("value").is_none());
    assert!(pushed["params"].get("answers").is_none());

    viewer.close(None).await.unwrap();
    let mut closer = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut closer).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let resumed = call_ok(
        &mut closer,
        1,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["open_requests"].as_array().unwrap().len(), 1);
    let entry = &resumed["open_requests"][0];
    assert_eq!(entry["id"], secret.request_id);
    assert_eq!(entry["method"], "sudo");
    assert_eq!(entry["params"]["prompt"], "Password required");
    assert!(entry["params"].get("value").is_none());
    assert!(entry["params"].get("answers").is_none());

    // Closing the session cancels the pending secret control; its answer cannot revive it.
    let closed = call_ok(
        &mut closer,
        2,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed, json!({"closed": true, "messages": []}));
    closer
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": secret.request_id,
                "result": {"value": "late-secret"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(
        call_ok(&mut closer, 3, "ping", json!({})).await,
        json!({"pong": true})
    );
    let missing = call_error(
        &mut closer,
        4,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(missing["message"], "not_found");
    let hello = call_ok(
        &mut closer,
        5,
        "client.hello",
        json!({"watermarks": {session_id.clone(): 0}}),
    )
    .await;
    assert_eq!(hello["open_requests"], json!([]));
    assert_eq!(hello["per_session_replay"][0]["error"], "not_found");

    stranger.close(None).await.unwrap();
    closer.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn session_create_desktop_payload_tolerates_canonical_additive_fields() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    for (id, source) in [(1, "desktop"), (2, "webapp")] {
        let created = call_ok(
            &mut socket,
            id,
            "session.create",
            json!({
                "source": source,
                "title": "canonical",
                "cols": 120,
                "messages": [],
                "reasoning_effort": "high",
                "fast": true,
                "close_on_disconnect": false,
                "room_plumbing": true,
                "idempotency_key": format!("desktop-{id}")
            }),
        )
        .await;
        assert_eq!(created["info"]["source"], source);
        assert!(created["session_id"].as_str().is_some());
    }

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn local_billing_is_a_hermex_router_coming_soon_placeholder() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    let billing = call_ok(&mut socket, 1, "billing.state", json!({})).await;
    assert_eq!(billing["coming_soon"], true);
    assert_eq!(billing["router_name"], "Hermex Router");
    assert_eq!(billing["logged_in"], false);
    assert_eq!(billing["portal_url"], Value::Null);
    assert_eq!(billing["keep_going_on_credits"], Value::Null);
    assert!(!billing.to_string().contains("portal.nousresearch.com"));

    let subscription = call_ok(&mut socket, 2, "subscription.state", json!({})).await;
    assert_eq!(subscription["coming_soon"], true);
    assert_eq!(subscription["router_name"], "Hermex Router");
    assert_eq!(subscription["portal_url"], Value::Null);
    assert!(!subscription.to_string().contains("portal.nousresearch.com"));

    for (id, method) in [
        (3, "subscription.preview"),
        (4, "subscription.change"),
        (5, "subscription.resume"),
        (6, "subscription.upgrade"),
        (7, "billing.charge"),
        (8, "billing.charge_status"),
        (9, "billing.step_up"),
        (10, "billing.auto_reload"),
        (11, "billing.keep_going_on_credits"),
    ] {
        let response = call_ok(&mut socket, id, method, json!({})).await;
        assert_eq!(response["ok"], false, "{method}: {response}");
        assert_eq!(response["code"], "hermex_router_coming_soon", "{method}");
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|text| text.contains("Hermex Router is coming soon")),
            "{method}: {response}"
        );
    }

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn desktop_compat_methods_dispatch_without_unknown_method_errors() {
    let harness = Harness::start().await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    let approval = call_ok(
        &mut socket,
        1,
        "config.get",
        json!({"key": "approval_mode"}),
    )
    .await;
    assert_eq!(approval["value"], "manual");

    let set = call_ok(
        &mut socket,
        2,
        "config.set",
        json!({"key": "theme", "value": "dark"}),
    )
    .await;
    assert_eq!(set, json!({"key": "theme", "value": "dark"}));
    let theme = call_ok(&mut socket, 3, "config.get", json!({"key": "theme"})).await;
    assert_eq!(theme["value"], "dark");

    let density = call_ok(&mut socket, 4, "config.get", json!({"key": "density"})).await;
    assert_eq!(density["value"], "off");
    call_ok(
        &mut socket,
        5,
        "config.set",
        json!({"key": "density", "value": "toggle"}),
    )
    .await;
    let density = call_ok(&mut socket, 6, "config.get", json!({"key": "density"})).await;
    assert_eq!(density["value"], "on");

    let tips = call_ok(&mut socket, 7, "display.in_app_tips", json!({})).await;
    assert_eq!(tips["value"], false);
    call_ok(
        &mut socket,
        8,
        "config.set",
        json!({"key": "display.in_app_tips", "value": "false"}),
    )
    .await;
    let mode = call_ok(&mut socket, 9, "voice.voice_chat_mode", json!({})).await;
    assert_eq!(mode["value"], "auto");

    let model_error = call_error(
        &mut socket,
        10,
        "config.set",
        json!({"key": "model", "value": "anthropic/claude"}),
    )
    .await;
    assert_eq!(model_error["code"], 4002);
    let unknown = call_error(
        &mut socket,
        11,
        "config.set",
        json!({"key": "not.a.key", "value": "x"}),
    )
    .await;
    assert_eq!(unknown["code"], 4002);

    let projects = call_ok(&mut socket, 12, "projects.list", json!({})).await;
    assert_eq!(projects["projects"], json!([]));
    let created = call_ok(
        &mut socket,
        13,
        "projects.create",
        json!({"name": "Fixture Project", "path": harness.root.to_string_lossy()}),
    )
    .await;
    let project_id = created["project"]["id"].as_str().unwrap().to_owned();
    let projects = call_ok(&mut socket, 14, "projects.list", json!({})).await;
    assert_eq!(projects["projects"].as_array().unwrap().len(), 1);
    let deleted = call_ok(
        &mut socket,
        15,
        "projects.delete",
        json!({"id": project_id}),
    )
    .await;
    assert_eq!(deleted["projects"], json!([]));

    let session = call_ok(
        &mut socket,
        16,
        "session.create",
        json!({"source": "desktop", "title": "compat"}),
    )
    .await;
    let session_id = session["session_id"].as_str().unwrap().to_owned();
    let control = call_ok(
        &mut socket,
        17,
        "session.control.read",
        json!({"session_id": session_id}),
    )
    .await;
    assert!(control["control"]["revision"].as_str().is_some());
    let model = call_ok(
        &mut socket,
        18,
        "session.model",
        json!({"session_id": session_id, "model": "openai/gpt-5"}),
    )
    .await;
    assert_eq!(model["model"], "openai/gpt-5");
    let pushed = next_json(&mut socket).await;
    assert_eq!(pushed["method"], "event");
    assert_eq!(pushed["params"]["payload"]["session_key"], session_id);
    let breakdown = call_ok(
        &mut socket,
        19,
        "session.context_breakdown",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(breakdown["message_count"], 0);

    let roster = call_ok(&mut socket, 20, "subagent.roster", json!({})).await;
    assert_eq!(roster["sessions"], json!([]));
    let wake = call_ok(&mut socket, 21, "wake.status", json!({})).await;
    assert_eq!(wake["listening"], false);
    let pet = call_ok(&mut socket, 22, "pet.info", json!({})).await;
    assert_eq!(pet["enabled"], false);

    const GAP_METHODS: &[&str] = &[
        "approval.pending",
        "approval.received",
        "approval.request",
        "approval.respond",
        "bot_delivery.list",
        "browser.manage",
        "clarify.lock",
        "clarify.request",
        "clarify.respond",
        "cli.exec",
        "client.activity",
        "command.dispatch",
        "commands.catalog",
        "complete.path",
        "config.get",
        "config.set",
        "connection.respond",
        "connectors.connect",
        "connectors.operation.status",
        "connectors.operation.wake",
        "cron.manage",
        "diagnostics.share_nous",
        "display.in_app_tips",
        "display.in_app_tours",
        "display.message_reactions",
        "file.attach",
        "handoff.fail",
        "handoff.request",
        "handoff.state",
        "image.attach",
        "image.attach_bytes",
        "image.detach",
        "image.generate",
        "inbox.list",
        "inbox.read",
        "llm.oneshot",
        "media.attach",
        "media.attach_bytes",
        "model.disconnect",
        "model.options",
        "model.save_key",
        "pet.cancel",
        "pet.gallery",
        "pet.generate",
        "pet.generate.status",
        "pet.hatch",
        "pet.info",
        "pet.info.meta",
        "pet.remove",
        "pet.rename",
        "pet.select",
        "pet.thumb",
        "plugins.catalog.lookup",
        "plugins.list",
        "plugins.manage",
        "preview.restart",
        "projects.add_folder",
        "projects.create",
        "projects.delete",
        "projects.list",
        "projects.project_sessions",
        "projects.set_agents",
        "projects.tree",
        "projects.update",
        "prompt.recheck_detached_hold",
        "reload.env",
        "rollback.list",
        "session.branch_stored",
        "session.context_breakdown",
        "session.control.read",
        "session.model",
        "session.rewind",
        "session.updated",
        "shared_metrics.desktop_connections",
        "shared_metrics.desktop_daily",
        "subagent.list",
        "subagent.roster",
        "subagent.tail",
        "vault.add",
        "vault.list",
        "vault.lock",
        "vault.preview.fill",
        "vault.remove",
        "vault.source.set",
        "vault.sources",
        "vault.unlock",
        "vault.update",
        "voice.record",
        "voice.toggle",
        "voice.tts",
        "voice.voice_chat_mode",
        "wake.feed",
        "wake.pause",
        "wake.resume",
        "wake.start",
        "wake.status",
        "wake.stop",
    ];
    for (offset, method) in GAP_METHODS.iter().enumerate() {
        let frame = call(&mut socket, 100 + offset as i64, method, json!({})).await;
        assert_ne!(
            frame["error"]["code"], -32601,
            "{method} is still unknown: {frame}"
        );
    }

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn canonical_session_mutate_model_and_reasoning_support_custom_provider() {
    let harness = Harness::start().await;
    // Mirror Pargon's profile: the endpoint was saved by the old build into the sidecar only,
    // while config.yaml's main model still points at openai-codex.
    fs::write(
        harness.root.join("config.yaml"),
        "model:\n  provider: openai-codex\n  default: gpt-6-luna\nproviders: {}\n",
    )
    .unwrap();
    fs::write(
        harness.root.join(".env"),
        "CUSTOM_ENDPOINT_DEPLOY_API_KEY=sk-deploy-test\n",
    )
    .unwrap();
    fs::write(
        harness.root.join("custom-endpoints.json"),
        serde_json::to_vec(&json!([{
            "api_mode": "",
            "base_url": "https://api.deploy.test/v1",
            "discover_models": true,
            "id": "deploy",
            "make_default": true,
            "model": "deepseek-ai/deepseek-v4.1-flash-1214",
            "model_details": [],
            "models": [
                "deepseek-ai/deepseek-v4.1-flash-1017",
                "deepseek-ai/deepseek-v4.1-flash-1214",
                "zai-org/glm-5.3-flash"
            ],
            "name": "Deploy"
        }]))
        .unwrap(),
    )
    .unwrap();
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({"source": "desktop", "title": "custom provider"}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let initial_revision = created["info"]["revision"].as_u64().unwrap_or(1);

    // The desktop composer sends model picks as canonical `session.mutate operation=model`.
    let model = call_ok(
        &mut socket,
        2,
        "session.mutate",
        json!({
            "session_id": session_id,
            "request_id": "mutate-model-1",
            "expected_revision": initial_revision,
            "expected_generation": 0,
            "operation": "model",
            "payload": {
                "model": "deepseek-ai/deepseek-v4.1-flash-1214",
                "provider": "deploy"
            }
        }),
    )
    .await;
    assert_eq!(model["session_id"], session_id, "{model}");
    assert_eq!(model["operation"], "model");
    assert_eq!(model["status"], "applied");
    assert_eq!(model["provider"], "deploy");
    assert_eq!(model["model"], "deepseek-ai/deepseek-v4.1-flash-1214");
    let model_revision = model["revision"].as_u64().unwrap();
    assert!(model_revision > initial_revision, "{model}");
    assert_eq!(model["execution_generation"], 0);
    let info_event = next_json(&mut socket).await;
    assert_eq!(info_event["method"], "event");
    assert_eq!(info_event["params"]["type"], "session.info");
    assert_eq!(info_event["params"]["payload"]["provider"], "deploy");

    let config_text = fs::read_to_string(harness.root.join("config.yaml")).unwrap();
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(config_value["model"]["provider"].as_str(), Some("deploy"));
    assert_eq!(
        config_value["model"]["default"].as_str(),
        Some("deepseek-ai/deepseek-v4.1-flash-1214")
    );
    assert_eq!(
        config_value["model"]["base_url"].as_str(),
        Some("https://api.deploy.test/v1")
    );
    assert_eq!(
        config_value["model"]["key_env"].as_str(),
        Some("CUSTOM_ENDPOINT_DEPLOY_API_KEY")
    );
    assert_eq!(
        config_value["providers"]["deploy"]["base_url"].as_str(),
        Some("https://api.deploy.test/v1")
    );
    assert_eq!(
        config_value["providers"]["deploy"]["key_env"].as_str(),
        Some("CUSTOM_ENDPOINT_DEPLOY_API_KEY")
    );
    assert!(
        !harness.root.join("custom-endpoints.json").exists(),
        "picking the legacy endpoint must migrate it into providers.<id>"
    );

    let info = call_ok(
        &mut socket,
        3,
        "session.info",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(info["provider"], "deploy");
    assert_eq!(info["model"], "deepseek-ai/deepseek-v4.1-flash-1214");

    // The composer effort pill sends canonical `session.mutate operation=reasoning`.
    let reasoning = call_ok(
        &mut socket,
        4,
        "session.mutate",
        json!({
            "session_id": session_id,
            "operation": "reasoning",
            "payload": {"effort": "high"}
        }),
    )
    .await;
    assert_eq!(reasoning["session_id"], session_id);
    assert_eq!(reasoning["operation"], "reasoning");
    assert_eq!(reasoning["status"], "applied");
    assert_eq!(reasoning["effort"], "high");
    assert!(reasoning["revision"].as_u64().unwrap() > model_revision);
    let info_event = next_json(&mut socket).await;
    assert_eq!(info_event["params"]["type"], "session.info");
    let config_text = fs::read_to_string(harness.root.join("config.yaml")).unwrap();
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(
        config_value["agent"]["reasoning_effort"].as_str(),
        Some("high")
    );

    // Unsupported operations report a typed refusal instead of the old blanket unsupported_host.
    let refused = call_error(
        &mut socket,
        5,
        "session.mutate",
        json!({"session_id": session_id, "operation": "branch", "payload": {}}),
    )
    .await;
    assert_eq!(refused["code"], -32601);
    assert_eq!(refused["data"]["reason"], "unsupported_operation");
    assert!(
        !refused.to_string().contains("unsupported_host"),
        "{refused}"
    );

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}
