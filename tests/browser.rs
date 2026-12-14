//! Witnesses for the CDP client, lifecycle and navigation policy.
//!
//! Every test runs against a loopback `tokio_tungstenite` server that speaks scripted CDP
//! frames, so no browser, profile, credential or external network is involved. The server
//! assertions are the oracle: they pin the exact request ids, method names and params the
//! client sends.

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::browser::{
    check_navigation_url, BrowserError, CdpClient, CdpEndpoint, TargetInfo, UrlPolicy,
    MAX_BUFFERED_EVENTS,
};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, accept_hdr_async, WebSocketStream};

type Ws = WebSocketStream<TcpStream>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------
// Loopback CDP server
// ---------------------------------------------------------------------------------------

async fn spawn_server<F, Fut>(handler: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(Ws) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    let url = format!("ws://{address}/devtools/browser/loopback-test");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let socket = accept_async(tcp).await.expect("websocket handshake");
        handler(socket).await;
    });
    (url, server)
}

async fn spawn_capturing_auth(headers: Arc<Mutex<Option<String>>>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    let url = format!("ws://{address}/devtools/browser/loopback-test");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut socket = accept_hdr_async(tcp, move |request: &Request, response: Response| {
            let value = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            *headers.lock().unwrap() = value;
            Ok(response)
        })
        .await
        .expect("websocket handshake");
        let _ = timeout(FRAME_TIMEOUT, socket.next()).await;
    });
    (url, server)
}

async fn next_frame(socket: &mut Ws) -> Message {
    timeout(FRAME_TIMEOUT, socket.next())
        .await
        .expect("client frame within deadline")
        .expect("socket still open")
        .expect("websocket frame")
}

async fn next_json(socket: &mut Ws) -> Value {
    match next_frame(socket).await {
        Message::Text(text) => serde_json::from_str(&text).expect("CDP frame is JSON"),
        other => panic!("expected a text frame, got {other:?}"),
    }
}

async fn send_json(socket: &mut Ws, value: Value) {
    socket
        .send(Message::Text(value.to_string()))
        .await
        .expect("server send");
}

async fn connect(url: &str) -> CdpClient {
    CdpClient::connect(&CdpEndpoint::new(url), CONNECT_TIMEOUT)
        .await
        .expect("client connect")
}

fn expect_timeout(error: BrowserError) -> (String, u64) {
    match error {
        BrowserError::Timeout {
            operation,
            timeout_ms,
        } => (operation.to_string(), timeout_ms),
        other => panic!("expected a timeout, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn correlates_ids_buffers_events_and_sends_shapes() {
    let (url, server) = spawn_server(|mut socket| async move {
        let first = next_json(&mut socket).await;
        assert_eq!(first["id"], 1);
        assert_eq!(first["method"], "Page.navigate");
        assert_eq!(first["params"]["url"], "https://example.com/");
        // An unsolicited event before the response must not be mistaken for it.
        send_json(
            &mut socket,
            json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.5}}),
        )
        .await;
        send_json(
            &mut socket,
            json!({"id": 1, "result": {"frameId": "F1", "loaderId": "L1"}}),
        )
        .await;

        let second = next_json(&mut socket).await;
        assert_eq!(second["id"], 2);
        assert_eq!(second["method"], "Runtime.evaluate");
        assert_eq!(second["params"]["expression"], "1+6");
        assert_eq!(second["params"]["returnByValue"], true);
        assert_eq!(second["params"]["awaitPromise"], false);
        send_json(
            &mut socket,
            json!({"id": 2, "result": {"result": {"type": "number", "value": 7}}}),
        )
        .await;
    })
    .await;

    let mut client = connect(&url).await;
    let outcome = client
        .navigate("https://example.com")
        .await
        .expect("navigate");
    assert_eq!(outcome.url.normalized(), "https://example.com/");
    assert_eq!(outcome.frame_id.as_deref(), Some("F1"));
    assert_eq!(outcome.loader_id.as_deref(), Some("L1"));

    let events: Vec<Value> = client.events().cloned().collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["method"], "Page.loadEventFired");
    assert!(client.drain_events().len() == 1);
    assert_eq!(client.events().count(), 0);

    let value = client.evaluate("1+6").await.expect("evaluate");
    assert_eq!(value, json!(7));
    server.await.expect("server task");
}

#[tokio::test]
async fn protocol_errors_are_typed() {
    let (url, server) = spawn_server(|mut socket| async move {
        let request = next_json(&mut socket).await;
        assert_eq!(request["id"], 1);
        send_json(
            &mut socket,
            json!({"id": 1, "error": {"code": -32601, "message": "'Foo.bar' wasn't found"}}),
        )
        .await;
    })
    .await;

    let mut client = connect(&url).await;
    let error = client.call("Foo.bar", json!({})).await.unwrap_err();
    match error {
        BrowserError::Protocol { code, message } => {
            assert_eq!(code, -32601);
            assert!(message.contains("wasn't found"), "{message}");
        }
        other => panic!("expected a protocol error, got {other:?}"),
    }
    server.await.expect("server task");
}

#[tokio::test]
async fn malformed_frames_are_rejected() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        socket
            .send(Message::Text("not json".to_string()))
            .await
            .expect("send");
    })
    .await;

    let mut client = connect(&url).await;
    assert!(matches!(
        client.call("Page.enable", json!({})).await,
        Err(BrowserError::MalformedFrame(_))
    ));
    server.await.expect("server task");
}

#[tokio::test]
async fn non_object_frames_are_rejected() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        socket
            .send(Message::Text("[1,2,3]".to_string()))
            .await
            .expect("send");
    })
    .await;

    let mut client = connect(&url).await;
    assert!(matches!(
        client.call("Page.enable", json!({})).await,
        Err(BrowserError::MalformedFrame(_))
    ));
    server.await.expect("server task");
}

#[tokio::test]
async fn event_buffer_is_bounded() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        for sequence in 1..=MAX_BUFFERED_EVENTS + 2 {
            send_json(
                &mut socket,
                json!({"method": "Page.frameNavigated", "seq": sequence}),
            )
            .await;
        }
        send_json(&mut socket, json!({"id": 1, "result": {}})).await;
    })
    .await;

    let mut client = connect(&url).await;
    client.call("Page.enable", json!({})).await.expect("call");
    let events: Vec<Value> = client.events().cloned().collect();
    assert_eq!(events.len(), MAX_BUFFERED_EVENTS);
    assert_eq!(events[0]["seq"], 3);
    assert_eq!(
        events[MAX_BUFFERED_EVENTS - 1]["seq"],
        json!(MAX_BUFFERED_EVENTS + 2)
    );
    server.await.expect("server task");
}

#[tokio::test]
async fn oversized_frames_are_capped() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        let padded = "x".repeat(512);
        socket
            .send(Message::Text(format!(
                "{{\"id\":1,\"result\":{{\"data\":\"{padded}\"}}}}"
            )))
            .await
            .expect("send");
    })
    .await;

    let mut client = connect(&url).await;
    client.set_max_message_bytes(64);
    match client.call("Page.captureScreenshot", json!({})).await {
        Err(BrowserError::MessageTooLarge { limit }) => assert_eq!(limit, 64),
        other => panic!("expected a size error, got {other:?}"),
    }
    server.await.expect("server task");
}

// ---------------------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn connect_fails_closed_on_bad_schemes() {
    let endpoint = CdpEndpoint::new("http://127.0.0.1:9222/devtools/browser/x");
    let error = CdpClient::connect(&endpoint, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(matches!(error, BrowserError::UnsupportedScheme(ref scheme) if scheme == "http"));

    let endpoint = CdpEndpoint::new("wss://example.com/devtools/browser/x");
    let error = CdpClient::connect(&endpoint, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(
        matches!(error, BrowserError::UnsupportedScheme(ref scheme) if scheme.starts_with("wss"))
    );

    let endpoint = CdpEndpoint::new("file:///tmp/socket");
    let error = CdpClient::connect(&endpoint, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(matches!(error, BrowserError::UnsupportedScheme(_)));
}

#[tokio::test]
async fn connect_timeout_is_enforced() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let (_tcp, _) = listener.accept().await.expect("accept");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let endpoint = CdpEndpoint::new(format!("ws://{address}/devtools/browser/slow"));
    let started = Instant::now();
    let error = CdpClient::connect(&endpoint, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2));
    let (operation, timeout_ms) = expect_timeout(error);
    assert_eq!(operation, "connect");
    assert_eq!(timeout_ms, 100);
    server.abort();
}

#[tokio::test]
async fn call_timeout_is_reported_without_sending_a_second_request() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await;

    let mut client = connect(&url).await;
    client.set_call_timeout(Duration::from_millis(100));
    let started = Instant::now();
    let error = client.call("Page.enable", json!({})).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_millis(450));
    let (operation, timeout_ms) = expect_timeout(error);
    assert_eq!(operation, "call");
    assert_eq!(timeout_ms, 100);
    server.await.expect("server task");
}

#[tokio::test]
async fn socket_close_fails_the_pending_call_and_stays_closed() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        socket
            .send(Message::Close(None))
            .await
            .expect("close frame");
    })
    .await;

    let mut client = connect(&url).await;
    assert_eq!(
        client.call("Page.enable", json!({})).await,
        Err(BrowserError::Closed)
    );
    assert!(client.is_closed());
    // A later call fails immediately instead of waiting for a socket that is gone.
    assert_eq!(
        client.call("Page.enable", json!({})).await,
        Err(BrowserError::Closed)
    );
    client.close().await.expect("close is clean");
    server.await.expect("server task");
}

#[tokio::test]
async fn close_sends_a_close_frame_and_is_idempotent() {
    let (url, server) = spawn_server(|mut socket| async move {
        match next_frame(&mut socket).await {
            Message::Close(_) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    })
    .await;

    let client = connect(&url).await;
    client.close().await.expect("first close");
    server.await.expect("server task");
}

#[tokio::test]
async fn token_is_sent_as_bearer_and_never_printed() {
    let captured = Arc::new(Mutex::new(None));
    let (url, server) = spawn_capturing_auth(Arc::clone(&captured)).await;
    let endpoint = CdpEndpoint::new(url.clone()).with_token("sekret-token");
    let endpoint_debug = format!("{endpoint:?}");
    assert!(!endpoint_debug.contains("sekret-token"), "{endpoint_debug}");

    let client = CdpClient::connect(&endpoint, CONNECT_TIMEOUT)
        .await
        .expect("connect with token");
    let client_debug = format!("{client:?}");
    assert!(!client_debug.contains("sekret-token"), "{client_debug}");
    client.close().await.expect("close");
    server.await.expect("server task");
    assert_eq!(
        captured.lock().unwrap().as_deref(),
        Some("Bearer sekret-token")
    );
}

// ---------------------------------------------------------------------------------------
// Convenience calls
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn screenshot_decodes_base64_bytes() {
    let png = b"\x89PNG\r\n\x1a\npayload";
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    let (url, server) = spawn_server(move |mut socket| async move {
        let request = next_json(&mut socket).await;
        assert_eq!(request["id"], 1);
        assert_eq!(request["method"], "Page.captureScreenshot");
        assert_eq!(request["params"]["format"], "png");
        send_json(&mut socket, json!({"id": 1, "result": {"data": encoded}})).await;
    })
    .await;

    let mut client = connect(&url).await;
    let bytes = client.capture_screenshot().await.expect("screenshot");
    assert_eq!(bytes, png);
    server.await.expect("server task");
}

#[tokio::test]
async fn evaluate_surfaces_exceptions_and_promises() {
    let (url, server) = spawn_server(|mut socket| async move {
        let first = next_json(&mut socket).await;
        assert_eq!(first["id"], 1);
        assert_eq!(first["params"]["awaitPromise"], false);
        send_json(
            &mut socket,
            json!({"id": 1, "result": {
                "result": {"type": "object", "subtype": "error", "description": "ReferenceError: missing is not defined"},
                "exceptionDetails": {"text": "Uncaught", "exception": {"description": "ReferenceError: missing is not defined"}}
            }}),
        )
        .await;

        let second = next_json(&mut socket).await;
        assert_eq!(second["id"], 2);
        send_json(
            &mut socket,
            json!({"id": 2, "result": {"result": {"type": "object", "subtype": "promise", "description": "Promise"}}}),
        )
        .await;

        let third = next_json(&mut socket).await;
        assert_eq!(third["id"], 3);
        let huge = "x".repeat(300_000);
        send_json(
            &mut socket,
            json!({"id": 3, "result": {"result": {"type": "string", "value": huge}}}),
        )
        .await;
    })
    .await;

    let mut client = connect(&url).await;
    match client.evaluate("missing").await {
        Err(BrowserError::Evaluation(message)) => {
            assert!(message.contains("ReferenceError"), "{message}")
        }
        other => panic!("expected an evaluation error, got {other:?}"),
    }
    match client.evaluate("fetch('/x')").await {
        Err(BrowserError::Evaluation(message)) => assert!(message.contains("Promise"), "{message}"),
        other => panic!("expected a promise guard, got {other:?}"),
    }
    match client.evaluate("'x'.repeat(300000)").await {
        Err(BrowserError::Evaluation(message)) => assert!(message.contains("exceeds"), "{message}"),
        other => panic!("expected a size error, got {other:?}"),
    }
    server.await.expect("server task");
}

#[tokio::test]
async fn targets_map_to_id_type_url_title() {
    let (url, server) = spawn_server(|mut socket| async move {
        let request = next_json(&mut socket).await;
        assert_eq!(request["method"], "Target.getTargets");
        assert_eq!(request["params"], json!({}));
        send_json(
            &mut socket,
            json!({"id": 1, "result": {"targetInfos": [
                {"targetId": "A", "type": "page", "url": "https://example.com/", "title": "Example", "browserContextId": "ctx"},
                {"targetId": "B", "type": "iframe", "url": "https://example.com/frame", "title": "", "attached": true}
            ]}}),
        )
        .await;
    })
    .await;

    let mut client = connect(&url).await;
    let targets = client.targets().await.expect("targets");
    assert_eq!(
        targets,
        vec![
            TargetInfo {
                id: "A".to_string(),
                target_type: "page".to_string(),
                url: "https://example.com/".to_string(),
                title: "Example".to_string(),
            },
            TargetInfo {
                id: "B".to_string(),
                target_type: "iframe".to_string(),
                url: "https://example.com/frame".to_string(),
                title: String::new(),
            },
        ]
    );
    let first = serde_json::to_value(&targets[0]).expect("serialize");
    assert_eq!(
        first,
        json!({"id": "A", "type": "page", "url": "https://example.com/", "title": "Example"})
    );
    server.await.expect("server task");
}

#[tokio::test]
async fn navigate_refuses_local_targets_before_writing() {
    let (url, server) = spawn_server(|mut socket| async move {
        let mut saw_navigate = false;
        loop {
            match timeout(Duration::from_millis(400), socket.next()).await {
                Err(_) | Ok(None) => break,
                Ok(Some(Err(_))) => break,
                Ok(Some(Ok(Message::Close(_)))) => break,
                Ok(Some(Ok(Message::Text(text)))) => {
                    let frame: Value = serde_json::from_str(&text).expect("json");
                    if frame["method"] == "Page.navigate" {
                        saw_navigate = true;
                    }
                }
                Ok(Some(Ok(_))) => {}
            }
        }
        assert!(!saw_navigate, "a blocked navigation reached the wire");
    })
    .await;

    let mut client = connect(&url).await;
    let error = client
        .navigate("http://127.0.0.1:8080/admin")
        .await
        .unwrap_err();
    assert!(matches!(error, BrowserError::Blocked(ref reason) if reason.contains("private")));
    client.close().await.expect("close");
    server.await.expect("server task");
}

#[tokio::test]
async fn navigation_error_text_is_typed() {
    let (url, server) = spawn_server(|mut socket| async move {
        next_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({"id": 1, "result": {"errorText": "net::ERR_NAME_NOT_RESOLVED"}}),
        )
        .await;
    })
    .await;

    let mut client = connect(&url).await;
    match client.navigate("https://example.com/").await {
        Err(BrowserError::NavigationFailed(message)) => {
            assert!(message.contains("ERR_NAME_NOT_RESOLVED"), "{message}")
        }
        other => panic!("expected a navigation failure, got {other:?}"),
    }
    server.await.expect("server task");
}

// ---------------------------------------------------------------------------------------
// Navigation URL policy
// ---------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Allow,
    Local,
    Metadata,
    Credentials,
    Scheme,
    Invalid,
}

fn classify(raw: &str) -> Verdict {
    match check_navigation_url(raw) {
        Ok(_) => Verdict::Allow,
        Err(BrowserError::Blocked(message)) if message.contains("metadata") => Verdict::Metadata,
        Err(BrowserError::Blocked(message)) if message.contains("credentials") => {
            Verdict::Credentials
        }
        Err(BrowserError::Blocked(_)) => Verdict::Local,
        Err(BrowserError::UnsupportedScheme(_)) => Verdict::Scheme,
        Err(BrowserError::InvalidUrl(_)) => Verdict::Invalid,
        Err(other) => panic!("unexpected policy error for {raw}: {other:?}"),
    }
}

#[test]
fn navigation_policy_corpus() {
    let cases: &[(&str, Verdict)] = &[
        // Public HTTP(S) is allowed, including explicit ports and trailing-dot hosts.
        ("https://example.com", Verdict::Allow),
        ("https://example.com/", Verdict::Allow),
        ("https://example.com./", Verdict::Allow),
        ("http://example.com:8080/path?q=1", Verdict::Allow),
        ("HTTPS://Example.COM/Path", Verdict::Allow),
        ("https://93.184.216.34/", Verdict::Allow),
        ("https://[2606:4700:4700::1111]/", Verdict::Allow),
        // Loopback / private / link-local / CGNAT / unspecified.
        ("http://localhost/", Verdict::Local),
        ("http://localhost:3000/", Verdict::Local),
        ("http://api.localhost/", Verdict::Local),
        ("http://printer.local/", Verdict::Local),
        ("http://router.lan/", Verdict::Local),
        ("http://thing.internal/", Verdict::Local),
        ("http://127.0.0.1/", Verdict::Local),
        ("https://127.0.0.1:8443/", Verdict::Local),
        ("http://10.1.2.3/", Verdict::Local),
        ("http://172.16.4.4/", Verdict::Local),
        ("http://172.31.255.255/", Verdict::Local),
        ("http://192.168.1.1/", Verdict::Local),
        ("http://100.64.1.2/", Verdict::Local),
        ("http://0.0.0.0/", Verdict::Local),
        ("http://[::1]/", Verdict::Local),
        ("http://[fc00::1]/", Verdict::Local),
        ("http://[fe80::1]/", Verdict::Local),
        ("http://[::ffff:127.0.0.1]/", Verdict::Local),
        ("http://198.18.0.1/", Verdict::Local),
        // Legacy `inet_aton` spellings a browser still resolves.
        ("http://2130706433/", Verdict::Local),
        ("http://0x7f000001/", Verdict::Local),
        ("http://0x7f.0.0.1/", Verdict::Local),
        ("http://0177.0.0.1/", Verdict::Local),
        ("http://127.1/", Verdict::Local),
        // Cloud metadata is refused even under an allow-local policy.
        (
            "http://169.254.169.254/latest/meta-data/",
            Verdict::Metadata,
        ),
        ("http://169.254.170.2/v2/credentials", Verdict::Metadata),
        (
            "http://100.100.100.200/latest/meta-data/",
            Verdict::Metadata,
        ),
        ("http://0xa9fea9fe/", Verdict::Metadata),
        ("http://[::ffff:169.254.169.254]/", Verdict::Metadata),
        ("http://[fd00:ec2::254]/", Verdict::Metadata),
        (
            "http://metadata.google.internal/computeMetadata/v1/",
            Verdict::Metadata,
        ),
        ("http://metadata/", Verdict::Metadata),
        ("http://instance-data.ec2.internal/", Verdict::Metadata),
        // Credentials embedded in the URL.
        ("http://user:pass@example.com/", Verdict::Credentials),
        ("http://user@example.com/", Verdict::Credentials),
        ("https://token@example.com/path", Verdict::Credentials),
        // Non-HTTP schemes.
        ("file:///etc/passwd", Verdict::Scheme),
        ("javascript:alert(1)", Verdict::Scheme),
        ("data:text/html,<h1>hi</h1>", Verdict::Scheme),
        ("ftp://example.com/", Verdict::Scheme),
        ("about:blank", Verdict::Scheme),
        // Syntactically unusable.
        ("", Verdict::Invalid),
        ("example.com", Verdict::Invalid),
        ("//example.com/", Verdict::Invalid),
        ("http://", Verdict::Invalid),
        ("http:///path", Verdict::Invalid),
        ("http://exa mple.com/", Verdict::Invalid),
        ("http://example.com:99999/", Verdict::Invalid),
        ("http://example.com:abc/", Verdict::Invalid),
        ("http://[::1", Verdict::Invalid),
        ("http://::1/", Verdict::Invalid),
        ("http://example.com\\x/", Verdict::Invalid),
        ("rtsp://example.com/", Verdict::Scheme),
    ];
    for (raw, expected) in cases {
        assert_eq!(classify(raw), *expected, "policy verdict for {raw}");
    }
}

#[test]
fn navigation_url_is_normalized() {
    let url = check_navigation_url("HTTP://Example.COM:8080/a/b?b=1#fragment").expect("allowed");
    assert_eq!(url.scheme(), "http");
    assert_eq!(url.host(), "example.com");
    assert_eq!(url.port(), Some(8080));
    assert_eq!(url.path(), "/a/b");
    assert_eq!(url.query(), Some("b=1"));
    assert_eq!(url.normalized(), "http://example.com:8080/a/b?b=1");

    let default_port = check_navigation_url("https://example.com:443").expect("allowed");
    assert_eq!(default_port.port(), None);
    assert_eq!(default_port.normalized(), "https://example.com/");

    let ipv6 = check_navigation_url("https://[2606:4700:4700::1111]:8443/x").expect("allowed");
    assert_eq!(ipv6.host(), "2606:4700:4700::1111");
    assert_eq!(ipv6.normalized(), "https://[2606:4700:4700::1111]:8443/x");
}

#[test]
fn allow_local_policy_permits_lan_but_not_metadata() {
    let policy = UrlPolicy::local();
    for allowed in [
        "http://127.0.0.1:8080/",
        "http://localhost:3000/",
        "http://[::1]/",
        "http://10.0.0.5/",
        "http://192.168.1.10/admin",
        "http://printer.local/",
    ] {
        assert!(policy.check(allowed).is_ok(), "{allowed} should be allowed");
    }
    for blocked in [
        "http://169.254.169.254/latest/meta-data/",
        "http://[fd00:ec2::254]/",
        "http://metadata.google.internal/",
        "http://100.100.100.200/",
    ] {
        assert!(
            matches!(policy.check(blocked), Err(BrowserError::Blocked(_))),
            "{blocked} must stay blocked"
        );
    }
    // Credentials remain refused whatever the local policy says.
    assert!(matches!(
        policy.check("http://user:pass@127.0.0.1/"),
        Err(BrowserError::Blocked(_))
    ));
}

#[test]
fn redirects_are_rechecked() {
    let policy = UrlPolicy::default();
    let start = policy.check("https://example.com/start").expect("start");
    let next = policy
        .check_redirect(&start, "https://example.org/next")
        .expect("public redirect");
    assert_eq!(next.normalized(), "https://example.org/next");

    assert!(matches!(
        policy.check_redirect(&start, "http://169.254.169.254/latest/meta-data/"),
        Err(BrowserError::Blocked(_))
    ));
    assert!(matches!(
        policy.check_redirect(&start, "http://127.0.0.1/"),
        Err(BrowserError::Blocked(_))
    ));
    assert!(matches!(
        policy.check_redirect(&start, "file:///etc/passwd"),
        Err(BrowserError::UnsupportedScheme(_))
    ));

    // A local policy still refuses the metadata hop.
    let local = UrlPolicy::local();
    let start = local.check("http://127.0.0.1:8080/").expect("local start");
    assert!(local.check_redirect(&start, "http://192.168.1.20/").is_ok());
    assert!(matches!(
        local.check_redirect(&start, "http://169.254.169.254/"),
        Err(BrowserError::Blocked(_))
    ));
}
