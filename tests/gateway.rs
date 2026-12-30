use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use serde_json::{json, Value};
use std::fs;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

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

async fn next_json<S>(socket: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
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

#[tokio::test]
async fn loopback_handshake_ready_and_admission_contract() {
    let control_root =
        std::env::temp_dir().join(format!("hermes-rs-gateway-test-{}", std::process::id()));
    fs::create_dir_all(&control_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&control_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let control_socket = control_root.join("gateway.sock");
    let server = GatewayServer::new(GatewayConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        instance_id: "loopback-test".to_owned(),
        profile_id: "default".to_owned(),
        profile_home: control_root.clone(),
        control_socket_path: control_socket.clone(),
        control_pointer_path: control_root.join("gateway.sock.path"),
        readiness_path: control_root.join("gateway.ready.json"),
        provider: None,
    });
    let runtime = server.bind().await.expect("loopback bind failed");
    let ticket = runtime.issue_ticket().unwrap();
    let address = runtime.local_addr().unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let server_task = tokio::spawn(runtime.run_until_loopback(async move {
        let _ = stop_rx.await;
    }));

    let mut query_request = format!("ws://{address}/api/ws?ticket={ticket}")
        .into_client_request()
        .unwrap();
    query_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    assert!(
        connect_async(query_request).await.is_err(),
        "query-string ticket must not authorize a socket"
    );

    let mut socket_request = format!("ws://{address}/api/ws")
        .into_client_request()
        .unwrap();
    socket_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    let (mut socket, response) = connect_async(socket_request)
        .await
        .expect("valid gateway handshake failed");
    assert_eq!(response.status(), 101);
    assert_eq!(
        response.headers().get("Sec-WebSocket-Protocol").unwrap(),
        GATEWAY_WS_PROTOCOL
    );

    let ready = next_json(&mut socket).await;
    assert_eq!(ready["method"], "event");
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["session_authority"], true);
    assert_eq!(ready["params"]["payload"]["change_events"], true);
    assert_eq!(ready["params"]["payload"]["resumed_handshake"], true);

    socket
        .send(request(1, "runtime.describe", json!({})))
        .await
        .unwrap();
    let described = next_json(&mut socket).await;
    assert_eq!(described["id"], 1);
    assert_eq!(described["result"]["session_create"]["sources"][0], "acp");

    socket.send(Message::Text("{".to_owned())).await.unwrap();
    let parse_error = next_json(&mut socket).await;
    assert_eq!(parse_error["error"]["code"], -32700);

    socket
        .send(request(2, "unknown.method", json!({})))
        .await
        .unwrap();
    let unknown = next_json(&mut socket).await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(
        unknown["error"]["message"],
        "unknown method: unknown.method — not available on this Hermes backend"
    );

    socket
        .send(request(
            3,
            "session.create",
            json!({"source": "tui", "title": "loopback fixture"}),
        ))
        .await
        .unwrap();
    let created = next_json(&mut socket).await;
    assert_eq!(created["id"], 3);
    let session_id = created["result"]["session_id"].as_str().unwrap().to_owned();

    socket
        .send(request(
            4,
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello", "input_id": "input-1"}),
        ))
        .await
        .unwrap();
    let receipt = next_json(&mut socket).await;
    assert_eq!(receipt["result"]["outcome"], "provider_unavailable");
    assert!(receipt["result"]["ref"].is_object());
    let first_event = next_json(&mut socket).await;
    let second_event = next_json(&mut socket).await;
    let third_event = next_json(&mut socket).await;
    assert_eq!(first_event["params"]["type"], "message.start");
    assert_eq!(second_event["params"]["type"], "error");
    assert_eq!(third_event["params"]["type"], "message.complete");
    assert_eq!(third_event["params"]["payload"]["text"], "");
    assert_ne!(third_event["params"]["payload"]["status"], "complete");

    socket
        .send(request(
            5,
            "session.events.since",
            json!({"session_id": session_id, "last_sequence": 0}),
        ))
        .await
        .unwrap();
    let replay = next_json(&mut socket).await;
    assert_eq!(replay["result"]["count"], 3);

    socket
        .send(request(6, "client.hello", json!({"watermarks": {}})))
        .await
        .unwrap();
    let hello = next_json(&mut socket).await;
    assert_eq!(hello["id"], 6);
    assert_eq!(
        hello["result"]["capabilities_result"]["canonical_clarify_batch"],
        false
    );

    socket.close(None).await.unwrap();
    stop_tx.send(()).unwrap();
    server_task.await.unwrap().unwrap();
}
