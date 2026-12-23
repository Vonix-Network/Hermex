//! L9-07 (more adapters): webhook, email, WhatsApp, Signal, Matrix contract witnesses.

use hermes_agent_rs::cli;
use hermes_agent_rs::platforms::matrix::{
    apply_relation_metadata, build_text_message_content, content_bytes, extract_reply_fallback,
    is_bot_mentioned, markdown_to_html, mxc_to_http, normalize_bang_command, split_reply_fallback,
    strip_mention, strip_reply_fallback, MatrixAdapter,
};
use hermes_agent_rs::platforms::signal::{
    markdown_to_signal, render_mentions, split_signal_formatted_message, SignalAdapter,
    SignalMention, SIGNAL_MAX_MESSAGE_LENGTH,
};
use hermes_agent_rs::platforms::webhook::{
    batch_context, batch_control_headers, claim_replay_receipt, compose_email_message,
    extract_email_address, is_automated_sender, normalize_security, release_replay_receipts,
    render_prompt, route_from_chat_id, strip_html, validate_batch_config,
    verify_sender_authentication, verify_webhook_signature, webhook_session_chat_id, EmailAdapter,
    QueuedEvent, WebhookAdapter, WebhookRoute, LEDGER_FILENAME,
};
use hermes_agent_rs::platforms::whatsapp::{
    classify_bridge_message, format_message, normalize_whatsapp_id, sanitize_outbound_text,
    to_whatsapp_jid, WhatsAppAdapter, WHATSAPP_MAX_MESSAGE_LENGTH,
};
use hermes_agent_rs::platforms::{
    AdapterConfig, DeliveryError, OutboundMessage, PlatformAdapter, TriggerPolicy,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const TOKEN: &str = "test-token-secret";
const SECRET: &str = "test-signing-secret";
const BOT: &str = "@bot:example.org";

#[derive(Clone)]
struct ScriptedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl ScriptedResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }
    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }
    fn bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            413 => "Payload Too Large",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            _ => "Response",
        };
        let body = self.body.as_bytes();
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            reason,
            body.len()
        );
        for (name, value) in &self.headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }
}

#[derive(Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

struct ServerState {
    script: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

struct ScriptedServer {
    base: String,
    state: Arc<ServerState>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ScriptedServer {
    fn start(script: Vec<ScriptedResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let port = listener.local_addr().expect("server address").port();
        let state = Arc::new(ServerState {
            script: Mutex::new(VecDeque::from(script)),
            requests: Mutex::new(Vec::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows accepts inherit the listener's nonblocking mode; the
                        // scripted server needs blocking request reads on every platform.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(request) = read_http_request(&mut stream) {
                            thread_state
                                .requests
                                .lock()
                                .expect("request log")
                                .push(request);
                            let response = thread_state
                                .script
                                .lock()
                                .expect("script")
                                .pop_front()
                                .unwrap_or_else(|| {
                                    ScriptedResponse::raw(500, "no scripted response")
                                });
                            let _ = stream.write_all(&response.bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            state,
            stop,
            join: Some(join),
        }
    }
    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().expect("request log").clone()
    }
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&received[..header_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }
    let mut body = received[(header_end + 4).min(received.len())..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn base_config(server: &ScriptedServer) -> AdapterConfig {
    AdapterConfig::new(TOKEN)
        .with_api_base(&server.base)
        .with_bot_user(BOT)
        .with_dedupe_capacity(16)
        .with_retry(
            3,
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_secs(1),
        )
}

fn outbound(channel: &str, text: &str) -> OutboundMessage {
    OutboundMessage::new(channel, text)
}

use sha2::{Digest, Sha256};

fn hex_hmac(secret: &str, data: &[u8]) -> String {
    let mut key = secret.as_bytes().to_vec();
    if key.len() > 64 {
        let mut hasher = Sha256::new();
        hasher.update(&key);
        key = hasher.finalize().to_vec();
    }
    key.resize(64, 0);
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let ipad: Vec<u8> = key.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = key.iter().map(|b| b ^ 0x5c).collect();
    inner.update(&ipad);
    inner.update(data);
    let inner_hash = inner.finalize();
    outer.update(&opad);
    outer.update(inner_hash);
    outer
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Webhook
// ---------------------------------------------------------------------------

#[test]
fn webhook_signature_families_and_rejections() {
    let body = br#"{"hello":"world"}"#;
    let github = vec![(
        "X-Hub-Signature-256".to_string(),
        format!("sha256={}", hex_hmac(SECRET, body)),
    )];
    assert_eq!(
        verify_webhook_signature(&github, body, SECRET, Some("github")),
        Some("github".to_string())
    );
    let gitlab = vec![("X-Gitlab-Token".to_string(), SECRET.to_string())];
    assert_eq!(
        verify_webhook_signature(&gitlab, body, SECRET, Some("gitlab")),
        Some("gitlab".to_string())
    );
    let linear = vec![("linear-signature".to_string(), hex_hmac(SECRET, body))];
    assert_eq!(
        verify_webhook_signature(&linear, body, SECRET, Some("linear")),
        Some("linear".to_string())
    );
    let ts = unix_now();
    let signed = format!("{ts}.").into_bytes();
    let mut full = signed.clone();
    full.extend_from_slice(body);
    let v2 = vec![
        ("X-Webhook-Timestamp".to_string(), ts.to_string()),
        (
            "X-Webhook-Signature-V2".to_string(),
            hex_hmac(SECRET, &full),
        ),
    ];
    assert_eq!(
        verify_webhook_signature(&v2, body, SECRET, None),
        Some("v2".to_string())
    );
    // V1 is always rejected.
    let v1 = vec![("X-Webhook-Signature".to_string(), "deadbeef".to_string())];
    assert_eq!(verify_webhook_signature(&v1, body, SECRET, None), None);
    assert_eq!(verify_webhook_signature(&github, body, "", None), None);
    let stale = vec![
        ("X-Webhook-Timestamp".to_string(), "100".to_string()),
        (
            "X-Webhook-Signature-V2".to_string(),
            hex_hmac(SECRET, b"100.{\"hello\":\"world\"}"),
        ),
    ];
    assert_eq!(verify_webhook_signature(&stale, body, SECRET, None), None);
}

#[test]
fn webhook_request_auth_route_response_and_dedupe() {
    let mut adapter = WebhookAdapter::new(AdapterConfig::new(""));
    let mut route = WebhookRoute::new("build", "Event {event_type}: {data.message}");
    route = route
        .with_secret(SECRET)
        .with_signature("gitlab")
        .with_filters(json!({
            "all": [
                {"field": "data.branch", "equals": "main"},
                {"not": {"field": "headers.x-skip", "exists": true}}
            ]
        }));
    adapter.add_route(route);
    adapter = adapter.with_global_secret("gsecret");
    let headers = vec![("X-Gitlab-Token".to_string(), SECRET.to_string())];
    let body = serde_json::to_vec(&json!({"data": {"branch": "main", "message": "ok"}})).unwrap();
    let response = adapter.handle_request("build", &headers, &body);
    assert_eq!(response.status, 202);
    let turn = response.turn.expect("turn");
    assert_eq!(turn.text, "Event unknown: ok");
    assert_eq!(
        route_from_chat_id(&turn.channel_id).as_deref(),
        Some("build")
    );
    // duplicate delivery id is ignored
    let dup = adapter.handle_request("build", &headers, &body);
    assert_eq!(dup.status, 200);
    assert!(dup.turn.is_none());

    // unknown route and bad signature return the same 404 body
    let mut empty_adapter = WebhookAdapter::new(AdapterConfig::new(""));
    let unknown = empty_adapter.handle_request("build", &headers, &body);
    let bad = adapter.handle_request("build", &[], &body);
    assert_eq!(unknown.status, 404);
    assert_eq!(bad.status, 404);
    assert_eq!(unknown.body, bad.body);

    // disabled / rate limited / per-route pin
    let mut disabled = WebhookAdapter::new(AdapterConfig::new(""));
    disabled.add_route(WebhookRoute::new("off", "x").with_enabled(false));
    assert_eq!(disabled.handle_request("off", &[], b"{}").status, 403);
    let mut limited = WebhookAdapter::new(AdapterConfig::new(""))
        .with_host("127.0.0.1")
        .with_rate_limit(1);
    limited.add_route(WebhookRoute::new("r", "x").with_secret("INSECURE_NO_AUTH"));
    assert_eq!(limited.handle_request("r", &[], b"{}").status, 202);
    assert_eq!(limited.handle_request("r", &[], b"{}").status, 429);
    let mut bad_pin = WebhookAdapter::new(AdapterConfig::new(""));
    bad_pin.add_route(
        WebhookRoute::new("p", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_signature("unknown"),
    );
    assert_eq!(bad_pin.handle_request("p", &[], b"{}").status, 403);

    // parse error and huge body
    let mut parser = WebhookAdapter::new(AdapterConfig::new(""))
        .with_host("127.0.0.1")
        .with_max_body_bytes(8);
    parser.add_route(WebhookRoute::new("small", "x").with_secret("INSECURE_NO_AUTH"));
    let big = parser.handle_request("small", &[], b"0123456789");
    assert_eq!(big.status, 413);
    let mut parser = parser.with_max_body_bytes(1024);
    assert_eq!(parser.handle_request("small", &[], b"%zz").status, 400);

    // deliver_only log / failure and cron_job
    let mut special = WebhookAdapter::new(AdapterConfig::new("")).with_host("127.0.0.1");
    special.add_route(
        WebhookRoute::new("logonly", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_deliver("log")
            .with_deliver_only(true),
    );
    special.add_route(
        WebhookRoute::new("failonly", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_deliver("http")
            .with_deliver_only(true),
    );
    special.add_route(
        WebhookRoute::new("cron", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_cron_job("nightly"),
    );
    assert_eq!(special.handle_request("logonly", &[], b"{}").status, 200);
    assert_eq!(special.handle_request("failonly", &[], b"{}").status, 502);
    let cron = special.handle_request("cron", &[], b"{}");
    assert_eq!(cron.status, 202);
    assert!(cron.body["cron_job"].as_str() == Some("nightly"));

    // non-loopback insecure secret is refused
    let mut non_loopback = WebhookAdapter::new(AdapterConfig::new("")).with_host("example.com");
    non_loopback.add_route(WebhookRoute::new("r", "x").with_secret("INSECURE_NO_AUTH"));
    assert_eq!(non_loopback.handle_request("r", &[], b"{}").status, 403);

    // session/chat id roundtrip
    let chat = webhook_session_chat_id("prof", "build", "d1");
    assert_eq!(route_from_chat_id(&chat).as_deref(), Some("build"));
    assert_eq!(
        route_from_chat_id("webhook:legacy:rest").as_deref(),
        Some("legacy")
    );
    // log delivery via adapter trait
    let mut log_delivery = WebhookAdapter::new(AdapterConfig::new(""));
    log_delivery.add_route(WebhookRoute::new("log", "x").with_deliver("log"));
    let ack = log_delivery
        .deliver(&outbound(&chat, "hi")) // route build missing -> error
        .unwrap_err();
    assert!(matches!(ack, DeliveryError::Permanent { .. }));
    let log_chat = webhook_session_chat_id("default", "log", "d2");
    let ack = log_delivery
        .deliver(&outbound(&log_chat, "hi"))
        .expect("log delivery");
    assert_eq!(ack.chunks, 1);
}

#[test]
fn webhook_batch_config_validation_matches_oracle() {
    let not_mapping = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!([]));
    assert_eq!(
        validate_batch_config(&not_mapping).unwrap_err(),
        "[webhook] Route 'r' batch must be a mapping (window_seconds, max_wait_seconds, max_events)."
    );
    let no_job = WebhookRoute::new("r", "x").with_batch(json!({}));
    assert_eq!(
        validate_batch_config(&no_job).unwrap_err(),
        "[webhook] Route 'r' sets batch without cron_job. Batching queues events for one cron job run; agent routes use coalesce instead."
    );
    let bad_window = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!({"window_seconds": 0}));
    assert_eq!(
        validate_batch_config(&bad_window).unwrap_err(),
        "[webhook] Route 'r' batch.window_seconds must be a positive number, got 0."
    );
    let bad_wait = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!({"max_wait_seconds": "fast"}));
    assert_eq!(
        validate_batch_config(&bad_wait).unwrap_err(),
        "[webhook] Route 'r' batch.max_wait_seconds must be a positive number, got 'fast'."
    );
    let bad_events = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!({"max_events": 201}));
    assert_eq!(
        validate_batch_config(&bad_events).unwrap_err(),
        "[webhook] Route 'r' batch.max_events must be an integer from 1 to 200, got 201."
    );
    let bool_events = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!({"max_events": true}));
    assert_eq!(
        validate_batch_config(&bool_events).unwrap_err(),
        "[webhook] Route 'r' batch.max_events must be an integer from 1 to 200, got True."
    );
    let valid = WebhookRoute::new("r", "x")
        .with_cron_job("job")
        .with_batch(json!({"window_seconds": 1.5, "max_wait_seconds": 60, "max_events": 5}));
    assert!(validate_batch_config(&valid).is_ok());
    let mut adapter = WebhookAdapter::new(AdapterConfig::new("")).with_host("127.0.0.1");
    adapter.add_route(
        WebhookRoute::new("r", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_cron_job("job")
            .with_batch(json!({"window_seconds": 1.5, "max_wait_seconds": 60, "max_events": 5})),
    );
    assert!(adapter.validate().is_ok());
}

#[test]
fn webhook_batch_queue_status_flush_and_release() {
    let clock = Arc::new(Mutex::new(100.0_f64));
    let adapter_clock = Arc::clone(&clock);
    let mut adapter = WebhookAdapter::new(AdapterConfig::new(""))
        .with_host("127.0.0.1")
        .with_rate_limit(100)
        .with_clock(move || *adapter_clock.lock().expect("clock"));
    adapter.add_route(
        WebhookRoute::new("alerts", "Alert {data.n}")
            .with_secret("INSECURE_NO_AUTH")
            .with_cron_job("nightly")
            .with_batch(json!({"window_seconds": 10, "max_wait_seconds": 30, "max_events": 3})),
    );
    adapter.add_route(
        WebhookRoute::new("plain", "x")
            .with_secret("INSECURE_NO_AUTH")
            .with_deliver("log"),
    );

    let headers = |id: &str| {
        vec![
            ("X-Request-ID".to_string(), id.to_string()),
            ("X-GitHub-Event".to_string(), "push".to_string()),
        ]
    };
    let first = adapter.handle_request("alerts", &headers("d1"), br#"{"data":{"n":1}}"#);
    assert_eq!(first.status, 202);
    assert_eq!(first.body["status"], "queued");
    assert_eq!(first.body["route"], "alerts");
    assert_eq!(first.body["cron_job"], "nightly");
    assert_eq!(first.body["event"], "push");
    assert_eq!(first.body["delivery_id"], "d1");
    assert_eq!(first.body["pending"], 1);
    assert_eq!(first.body["running"], false);

    *clock.lock().unwrap() = 105.0;
    let second = adapter.handle_request("alerts", &headers("d2"), br#"{"data":{"n":2}}"#);
    assert_eq!(second.status, 202);
    assert_eq!(second.body["pending"], 2);
    assert_eq!(second.body["running"], false);

    let status = adapter.handle_batch_control("alerts", &[], br#"{"action":"status"}"#);
    assert_eq!(status.status, 200);
    assert_eq!(status.body["route"], "alerts");
    assert_eq!(status.body["cron_job"], "nightly");
    assert_eq!(status.body["pending"], 2);
    assert_eq!(status.body["delivery_ids"], json!(["d1", "d2"]));
    assert_eq!(status.body["running"], false);

    let flush = adapter.handle_batch_control("alerts", &[], br#"{"action":"flush"}"#);
    assert_eq!(flush.status, 200);
    assert_eq!(flush.body["pending"], 0);
    assert_eq!(flush.body["delivery_ids"], json!([]));
    assert_eq!(flush.body["running"], true);
    assert_eq!(flush.body["flushed"], 2);
    assert_eq!(flush.body["started"], true);

    let ready = adapter.take_ready_batch().expect("ready batch");
    assert_eq!(ready.profile, "");
    assert_eq!(ready.job_ref, "nightly");
    assert_eq!(
        ready
            .events
            .iter()
            .map(|event| event.delivery_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d1", "d2"]
    );
    assert_eq!(
        batch_context(&ready.events),
        "This run was triggered by 2 webhook events (not the schedule), queued together for one run. Handle every one of them.\n\n### Event 1 of 2: 'push' on route 'alerts' (delivery d1)\nAlert 1\n\n### Event 2 of 2: 'push' on route 'alerts' (delivery d2)\nAlert 2"
    );
    assert_eq!(
        batch_context(&[QueuedEvent {
            delivery_id: "solo".into(),
            route_name: "alerts".into(),
            event_type: "push".into(),
            prompt: "body".into(),
        }]),
        "This run was triggered by webhook event 'push' on route 'alerts' (not the schedule).\n\nbody"
    );

    let third = adapter.handle_request("alerts", &headers("d3"), br#"{"data":{"n":3}}"#);
    assert_eq!(third.status, 202);
    assert_eq!(third.body["pending"], 1);
    assert_eq!(third.body["running"], true);
    let fourth = adapter.handle_request("alerts", &headers("d4"), br#"{"data":{"n":4}}"#);
    assert_eq!(fourth.status, 202);
    let fifth = adapter.handle_request("alerts", &headers("d5"), br#"{"data":{"n":5}}"#);
    assert_eq!(fifth.status, 202);
    assert_eq!(fifth.body["pending"], 3);
    assert_eq!(fifth.body["running"], true);
    let full = adapter.handle_request("alerts", &headers("d6"), br#"{"data":{"n":6}}"#);
    assert_eq!(full.status, 429);
    assert_eq!(full.body["status"], "error");
    assert_eq!(full.body["error"], "Batch queue is full");
    assert_eq!(full.body["pending"], 3);
    assert_eq!(full.body["running"], true);
    assert_eq!(full.body["delivery_id"], "d6");

    adapter.finish_batch("", "nightly");
    let second_ready = adapter.take_ready_batch().expect("second batch");
    assert_eq!(
        second_ready
            .events
            .iter()
            .map(|event| event.delivery_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d3", "d4", "d5"]
    );
    adapter.finish_batch("", "nightly");
    let retried = adapter.handle_request("alerts", &headers("d6"), br#"{"data":{"n":6}}"#);
    assert_eq!(retried.status, 202);
    assert_eq!(retried.body["pending"], 1);
    assert_eq!(retried.body["running"], false);

    let empty_flush = adapter.handle_batch_control("alerts", &[], br#"{"action":"flush"}"#);
    assert_eq!(empty_flush.body["started"], true);
    assert_eq!(empty_flush.body["flushed"], 1);
    let empty = adapter.handle_batch_control("alerts", &[], br#"{"action":"flush"}"#);
    assert_eq!(empty.body["flushed"], 0);
    assert_eq!(empty.body["started"], false);

    let invalid = adapter.handle_batch_control("alerts", &[], br#"{"action":"nope"}"#);
    assert_eq!(invalid.status, 400);
    assert_eq!(
        invalid.body,
        json!({"error": "action must be 'status' or 'flush'"})
    );
    let missing = adapter.handle_batch_control("plain", &[], br#"{}"#);
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.body,
        json!({"error": "Route plain has no batch queue"})
    );
}

#[test]
fn webhook_batch_timer_respects_window_and_max_wait() {
    let clock = Arc::new(Mutex::new(0.0_f64));
    let adapter_clock = Arc::clone(&clock);
    let mut adapter = WebhookAdapter::new(AdapterConfig::new(""))
        .with_host("127.0.0.1")
        .with_rate_limit(100)
        .with_clock(move || *adapter_clock.lock().expect("clock"));
    adapter.add_route(
        WebhookRoute::new("alerts", "A {data.n}")
            .with_secret("INSECURE_NO_AUTH")
            .with_cron_job("nightly")
            .with_batch(json!({"window_seconds": 10, "max_wait_seconds": 15, "max_events": 20})),
    );
    let headers = |id: &str| vec![("X-Request-ID".to_string(), id.to_string())];
    assert_eq!(
        adapter
            .handle_request("alerts", &headers("t1"), br#"{"data":{"n":1}}"#)
            .status,
        202
    );
    *clock.lock().unwrap() = 8.0;
    assert_eq!(
        adapter
            .handle_request("alerts", &headers("t2"), br#"{"data":{"n":2}}"#)
            .status,
        202
    );
    *clock.lock().unwrap() = 14.0;
    adapter.flush_due_batches();
    assert!(adapter.take_ready_batch().is_none());
    *clock.lock().unwrap() = 15.0;
    adapter.flush_due_batches();
    let ready = adapter.take_ready_batch().expect("due after max_wait");
    assert_eq!(ready.events.len(), 2);
    adapter.finish_batch("", "nightly");
}

#[test]
fn webhook_replay_receipts_are_durable_released_and_fail_closed() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!(
        "hermes-webhook-replay-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();

    let first = claim_replay_receipt(&root, "direct", "d", 100.0, 60.0).unwrap();
    assert!(first.fresh);
    assert_eq!(first.at, 100.0);
    let replay = claim_replay_receipt(&root, "direct", "d", 110.0, 60.0).unwrap();
    assert!(!replay.fresh);
    assert_eq!(replay.at, 100.0);
    release_replay_receipts(&root, "direct", &["d".to_string()]).unwrap();
    let released = claim_replay_receipt(&root, "direct", "d", 120.0, 60.0).unwrap();
    assert!(released.fresh);
    let expired = claim_replay_receipt(&root, "direct", "d", 181.0, 60.0).unwrap();
    assert!(expired.fresh);
    assert_eq!(expired.at, 181.0);

    let make_adapter = || {
        let mut adapter = WebhookAdapter::new(AdapterConfig::new(""))
            .with_host("127.0.0.1")
            .with_rate_limit(100)
            .with_replay_dir(root.clone());
        adapter.add_route(
            WebhookRoute::new("logonly", "x")
                .with_secret("INSECURE_NO_AUTH")
                .with_deliver("log")
                .with_deliver_only(true),
        );
        adapter.add_route(
            WebhookRoute::new("failonly", "x")
                .with_secret("INSECURE_NO_AUTH")
                .with_deliver("http")
                .with_deliver_only(true),
        );
        adapter
    };
    let headers = |id: &str| vec![("X-Request-ID".to_string(), id.to_string())];
    let mut adapter = make_adapter();
    let delivered = adapter.handle_request("logonly", &headers("r1"), b"{}");
    assert_eq!(delivered.status, 200);
    assert_eq!(delivered.body["status"], "delivered");
    assert!(root.join(LEDGER_FILENAME).is_file());
    let duplicate = adapter.handle_request("logonly", &headers("r1"), b"{}");
    assert_eq!(duplicate.status, 200);
    assert_eq!(duplicate.body["status"], "duplicate");
    drop(adapter);
    let mut restarted = make_adapter();
    let duplicate_after_restart = restarted.handle_request("logonly", &headers("r1"), b"{}");
    assert_eq!(duplicate_after_restart.status, 200);
    assert_eq!(duplicate_after_restart.body["status"], "duplicate");

    let failed = restarted.handle_request("failonly", &headers("f1"), b"{}");
    assert_eq!(failed.status, 502);
    let retried = restarted.handle_request("failonly", &headers("f1"), b"{}");
    assert_eq!(retried.status, 502);
    drop(restarted);
    let mut restarted_again = make_adapter();
    let retried_after_restart = restarted_again.handle_request("failonly", &headers("f1"), b"{}");
    assert_eq!(retried_after_restart.status, 502);

    std::fs::write(root.join(LEDGER_FILENAME), b"not json").unwrap();
    let mut broken = make_adapter();
    let unavailable = broken.handle_request("logonly", &headers("r2"), b"{}");
    assert_eq!(unavailable.status, 503);
    assert_eq!(
        unavailable.body,
        json!({"error": "Replay receipt unavailable; retry this delivery"})
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn webhook_filters_templates_parse_and_inbound() {
    let payload = json!({"user": {"login": "octo"}, "labels": ["bug", "p1"]});
    // Filters exercised through a route with an insecure loopback secret.
    let make_route = |filters: Value| {
        let mut adapter = WebhookAdapter::new(AdapterConfig::new("")).with_host("127.0.0.1");
        adapter.add_route(
            WebhookRoute::new("r", "x")
                .with_secret("INSECURE_NO_AUTH")
                .with_filters(filters)
                .with_deliver("log"),
        );
        adapter
    };
    let body = serde_json::to_vec(&payload).unwrap();
    let any = json!({
        "any": [
            {"field": "user.login", "in": ["octo", "hubot"]},
            {"field": "labels", "contains": "never"}
        ]
    });
    let mut adapter = make_route(any);
    let dup_headers = vec![("X-Request-ID".to_string(), "dup-1".to_string())];
    let res = adapter.handle_request("r", &dup_headers, &body);
    assert_eq!(res.status, 202);
    assert!(adapter.handle_request("r", &dup_headers, &body).body["status"] == "duplicate");
    let absent_file = json!({"field": "user.login", "in_file": "/nonexistent/file"});
    let mut adapter = make_route(absent_file);
    let res = adapter.handle_request("r", &[], &body);
    assert_eq!(res.status, 200);
    assert_eq!(res.body["status"], "ignored");
    let regex = json!({"field": "user.login", "regex": "^oct"});
    let mut adapter = make_route(regex);
    assert_eq!(adapter.handle_request("r", &[], &body).status, 202);
    let _ = render_prompt("{user.login} {missing}", &payload, "push", "r");
    assert_eq!(
        render_prompt("{user.login} {missing} {__raw__}", &payload, "push", "r"),
        "octo {missing} {\n  \"labels\": [\n    \"bug\",\n    \"p1\"\n  ],\n  \"user\": {\n    \"login\": \"octo\"\n  }\n}"
    );
    let mut adapter = WebhookAdapter::new(AdapterConfig::new(""));
    adapter.add_route(WebhookRoute::new("x", "x").with_deliver("log"));
    let turn = adapter
        .handle_inbound(
            &json!({"route": "x", "payload": {"a": 1}, "event_type": "e", "delivery_id": "9"}),
        )
        .expect("turn");
    assert!(turn.text.contains("x"));
    assert!(turn.raw_id == "9");
}

// ---------------------------------------------------------------------------
// Email
// ---------------------------------------------------------------------------

#[test]
fn email_extraction_html_and_sender_checks() {
    assert_eq!(normalize_security("starttls", "plain"), "starttls");
    assert_eq!(normalize_security(" SSL ", "plain"), "tls");
    assert_eq!(normalize_security("bogus", "plain"), "plain");
    assert_eq!(
        extract_email_address("Alice <alice@example.com>"),
        "alice@example.com"
    );
    assert_eq!(
        extract_email_address("\"alice@evil.com\" <alice@example.com>"),
        ""
    );
    assert_eq!(
        extract_email_address("alice@example.com, bob@example.com"),
        ""
    );
    assert_eq!(extract_email_address("not an address"), "");
    assert_eq!(
        strip_html("<p>Hello &amp; <b>world</b></p>"),
        "Hello & world"
    );
    assert!(is_automated_sender("noreply@example.com", &[]));
    assert!(is_automated_sender(
        "alice@example.com",
        &[("Auto-Submitted".into(), "auto-replied".into())]
    ));
    assert!(!is_automated_sender("alice@example.com", &[]));

    let headers = vec![(
        "Authentication-Results".to_string(),
        "mx.example.com; dmarc=pass header.from=example.com".to_string(),
    )];
    let (ok, _) = verify_sender_authentication(&headers, "alice@example.com", "mx.example.com");
    assert!(ok);
    let (bad, reason) = verify_sender_authentication(&[], "alice@example.com", "mx.example.com");
    assert!(!bad);
    assert!(!reason.is_empty());
    let spoof = vec![(
        "Authentication-Results".to_string(),
        "evil.example; dmarc=pass".to_string(),
    )];
    let (ok, _) = verify_sender_authentication(&spoof, "alice@example.com", "mx.example.com");
    assert!(!ok);

    let composed = compose_email_message(
        "hermes@example.com",
        "alice@example.com",
        "Re: hi",
        "body",
        Some("<orig@example.com>"),
        Some("<orig@example.com>"),
    );
    assert!(composed.message.contains("From: hermes@example.com"));
    assert!(composed.message.contains("In-Reply-To: <orig@example.com>"));
    assert!(composed.message.contains("Subject: Re: hi"));
    assert!(!composed.message_id.is_empty());
}

#[test]
fn email_adapter_allowlist_and_transport_limits() {
    let mut adapter = EmailAdapter::new(AdapterConfig::new(TOKEN))
        .with_address("hermes@example.com")
        .with_allowed_senders(&["alice@example.com"])
        .with_authserv_id("mx.example.com");
    let msg = json!({
        "from": "alice@example.com",
        "to": "hermes@example.com",
        "subject": "Hello",
        "text": "Hi there",
        "headers": {"Authentication-Results": "mx.example.com; dmarc=pass header.from=example.com"}
    });
    let turn = adapter.handle_inbound(&msg).expect("allowed turn");
    assert_eq!(turn.text, "[Subject: Hello]\n\nHi there");
    assert_eq!(turn.platform, "email");
    let blocked = json!({"from": "mallory@example.com", "text": "x"});
    assert!(adapter.handle_inbound(&blocked).is_none());
    let own = json!({"from": "hermes@example.com", "text": "x"});
    assert!(adapter.handle_inbound(&own).is_none());
    let ack = adapter.deliver(&outbound("alice@example.com", "reply"));
    assert!(matches!(ack, Err(DeliveryError::UnsupportedTransport(_))));
}

// ---------------------------------------------------------------------------
// WhatsApp
// ---------------------------------------------------------------------------

#[test]
fn whatsapp_formatting_and_jids() {
    let formatted =
        format_message("**bold** *italic* ~~strike~~\n# Title\n[link](https://x.test) `code`");
    assert!(formatted.contains("*bold*"));
    assert!(formatted.contains("_italic_"));
    assert!(formatted.contains("~strike~"));
    assert!(formatted.contains("Title"));
    assert!(formatted.contains("https://x.test"));
    assert!(formatted.contains("```code```") || formatted.contains("`code`"));
    assert_eq!(sanitize_outbound_text("a\u{200b}b\u{00a0}c"), "ab c");
    assert_eq!(
        normalize_whatsapp_id("15550109999:12@s.whatsapp.net"),
        "15550109999@s.whatsapp.net"
    );
    assert_eq!(to_whatsapp_jid("15550109999"), "15550109999@s.whatsapp.net");
    assert_eq!(to_whatsapp_jid("123-456@g.us"), "123-456@g.us");
    assert_eq!(
        classify_bridge_message(&json!({"mediaType": "image", "hasMedia": true})),
        "PHOTO"
    );
    assert_eq!(
        classify_bridge_message(&json!({"type": "text", "text": "hi"})),
        "TEXT"
    );
}

#[test]
fn whatsapp_adapter_gating_and_delivery() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(200, json!({"messageId": "wamid.1"})),
        ScriptedResponse::json(200, json!({"messageId": "wamid.2"})),
        ScriptedResponse::json(200, json!({"messageId": "wamid.3"})),
    ]);
    let mut config = base_config(&server)
        .with_bot_user("15550000000")
        .with_allowlists(&["group@g.us"], &["15550100000"]);
    config = config.with_trigger(TriggerPolicy {
        require_mention: true,
        command_prefix: Some("/".into()),
        allow_direct_messages: true,
    });
    let mut adapter = WhatsAppAdapter::new(config);
    let dm = json!({"data": {"senderId": "15550100000", "chatId": "15550100000@s.whatsapp.net", "body": "hello", "messageId": "m1"}});
    let turn = adapter.handle_inbound(&dm).expect("dm turn");
    assert_eq!(turn.text, "hello");
    assert!(adapter.handle_inbound(&json!({"data": {"senderId": "15550999999", "chatId": "15550999999@s.whatsapp.net", "body": "x", "messageId": "m2"}})).is_none());
    let group = json!({"data": {"isGroup": true, "senderId": "15550100000", "chatId": "group@g.us", "body": "@15550000000 ping", "messageId": "m3", "mentionedIds": ["15550000000@s.whatsapp.net"]}});
    let turn = adapter.handle_inbound(&group).expect("group turn");
    assert!(turn.text.contains("ping"));
    let unmentioned = json!({"data": {"isGroup": true, "senderId": "15550100000", "chatId": "group@g.us", "body": "ping", "messageId": "m4"}});
    assert!(adapter.handle_inbound(&unmentioned).is_none());

    let ack = adapter
        .deliver(&outbound("15550100000@s.whatsapp.net", "reply"))
        .expect("delivery");
    assert_eq!(ack.chunks, 1);
    assert_eq!(ack.message_ids, vec!["wamid.1".to_string()]);
    let req = &server.requests()[0];
    assert!(req.path.contains("/send"));
    assert_eq!(req.json()["chatId"], "15550100000@s.whatsapp.net");
    assert_eq!(req.json()["message"], "reply");
    let big = "x".repeat(WHATSAPP_MAX_MESSAGE_LENGTH + 100);
    let ack = adapter
        .deliver(&outbound("15550100000@s.whatsapp.net", &big))
        .expect("chunked delivery");
    assert_eq!(ack.chunks, 2);
}

// ---------------------------------------------------------------------------
// Signal
// ---------------------------------------------------------------------------

#[test]
fn signal_markdown_mentions_and_splitting() {
    let (plain, styles) = markdown_to_signal("**bold** _italic_ ~~gone~~ `code`\n# Head\n- item");
    assert!(plain.contains("bold"));
    assert!(styles.iter().any(|s| s.ends_with(":BOLD")));
    assert!(styles.iter().any(|s| s.ends_with(":ITALIC")));
    assert!(styles.iter().any(|s| s.ends_with(":STRIKETHROUGH")));
    assert!(styles.iter().any(|s| s.ends_with(":MONOSPACE")));
    let mentions = vec![
        SignalMention {
            start: 3,
            length: 1,
            number: Some("+100".into()),
            uuid: Some("u1".into()),
        },
        SignalMention {
            start: 9,
            length: 1,
            number: Some("+200".into()),
            uuid: Some("u2".into()),
        },
    ];
    let rendered = render_mentions("hi \u{fffc} and \u{fffc}", &mentions);
    assert!(rendered.contains("@+100"));
    assert!(rendered.contains("@+200"));
    let (styled_plain, styled_spans) = markdown_to_signal("**x** **y**");
    assert!(styled_plain.contains("x y"));
    assert_eq!(styled_spans.len(), 2);
    let long = "x ".repeat((SIGNAL_MAX_MESSAGE_LENGTH / 2) + 10);
    let chunks = split_signal_formatted_message(&long, &styled_spans, SIGNAL_MAX_MESSAGE_LENGTH);
    assert!(chunks.len() > 1);
    for chunk in chunks {
        assert!(chunk.text.chars().count() <= SIGNAL_MAX_MESSAGE_LENGTH + 16);
    }
}

#[test]
fn signal_adapter_inbound_and_jsonrpc_delivery() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"timestamp": 1, "results": [{"type": "SUCCESS", "success": true}]}}),
        ),
        ScriptedResponse::json(
            200,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"timestamp": 2}}),
        ),
    ]);
    let config = base_config(&server)
        .with_bot_user("+12345")
        .with_allowlists(&["group-1"], &[])
        .with_trigger(TriggerPolicy {
            require_mention: true,
            command_prefix: None,
            allow_direct_messages: true,
        });
    let mut adapter = SignalAdapter::new(config);
    let group_env = json!({
        "envelope": {
            "source": "+1999",
            "sourceName": "Bob",
            "timestamp": 123,
            "dataMessage": {
                "timestamp": 123,
                "message": "hello",
                "groupInfo": {"groupId": "group-1"}
            }
        }
    });
    assert!(adapter.handle_inbound(&group_env).is_none());
    let mentioned_env = json!({
        "envelope": {
            "source": "+1999",
            "sourceName": "Bob",
            "timestamp": 124,
            "dataMessage": {
                "timestamp": 124,
                "message": "@+12345 hello",
                "mentions": [{"start": 0, "length": 7, "number": "+12345", "uuid": "bot-uuid"}],
                "groupInfo": {"groupId": "group-1"}
            }
        }
    });
    let turn = adapter.handle_inbound(&mentioned_env).expect("group turn");
    assert!(turn.text.contains("hello"));
    let dm_env = json!({
        "envelope": {
            "source": "+1999",
            "sourceName": "Bob",
            "timestamp": 125,
            "dataMessage": {"timestamp": 125, "message": "direct"}
        }
    });
    let turn = adapter.handle_inbound(&dm_env).expect("dm turn");
    assert_eq!(turn.text, "direct");

    let ack = adapter
        .deliver(&outbound("+1999", "reply"))
        .expect("delivery");
    assert_eq!(ack.chunks, 1);
    assert!(!ack.message_ids.is_empty());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].path.ends_with("/api/v1/rpc"));
    let body = requests[0].json();
    assert_eq!(body["method"], "send");
    assert!(body["params"].is_object() || body["params"].is_array());
}

// ---------------------------------------------------------------------------
// Matrix
// ---------------------------------------------------------------------------

#[test]
fn matrix_text_content_mentions_and_markdown() {
    let content = build_text_message_content("Hello @alice:example.org and @room **bold**");
    assert_eq!(content["msgtype"], "m.text");
    assert_eq!(
        content["body"],
        "Hello @alice:example.org and @room **bold**"
    );
    assert_eq!(content["m.mentions"]["user_ids"][0], "@alice:example.org");
    assert_eq!(content["m.mentions"]["room"], true);
    assert!(content["format"].as_str().is_some());
    assert!(content["formatted_body"]
        .as_str()
        .unwrap()
        .contains("<strong>"));
    let html = markdown_to_html("# Title\n\n`code` and [x](https://e.test)\n<script>");
    assert!(html.contains("<h1>Title</h1>"));
    assert!(html.contains("<code>code</code>"));
    assert!(html.contains("https://e.test"));
    assert!(!html.contains("<script>"));
    let big = "a".repeat(50_000);
    let built = build_text_message_content(&big);
    assert!(content_bytes(&built) > 0);
    assert!(built.get("formatted_body").is_none());
    assert!(built.get("format").is_none());
    assert!(is_bot_mentioned(BOT, "hi @bot:example.org", None, &[]));
    assert!(is_bot_mentioned(BOT, "hi", None, &[BOT.to_string()]));
    assert_eq!(strip_mention("@bot:example.org hello", BOT), "hello");
    assert_eq!(normalize_bang_command("!my_cmd arg", &[]), "/my-cmd arg");
    assert_eq!(
        normalize_bang_command("!unknown arg", &["known".to_string()]),
        "!unknown arg"
    );
    assert_eq!(
        mxc_to_http("https://mx.test", "mxc://mx.test/abc"),
        "https://mx.test/_matrix/client/v1/media/download/mx.test/abc"
    );
    let mut content = json!({"msgtype": "m.text", "body": "x"});
    apply_relation_metadata(&mut content, Some("$reply"), Some("$thread"));
    assert_eq!(content["m.relates_to"]["rel_type"], "m.thread");
    assert_eq!(
        content["m.relates_to"]["m.in_reply_to"]["event_id"],
        "$reply"
    );
}

#[test]
fn matrix_reply_fallback_and_adapter_flow() {
    let body = "> <@alice:example.org> quoted line\n\nactual reply";
    let (quoted, author) = extract_reply_fallback(body);
    assert_eq!(quoted.as_deref(), Some("quoted line"));
    assert_eq!(author.as_deref(), Some("@alice:example.org"));
    assert_eq!(strip_reply_fallback(body), "actual reply");
    let (head, tail) = split_reply_fallback(body);
    assert!(head.starts_with("> <@alice"));
    assert_eq!(tail, "actual reply");

    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(200, json!({"event_id": "$ev1"})),
        ScriptedResponse::json(200, json!({"event_id": "$ev2"})),
    ]);
    let config = base_config(&server)
        .with_allowlists(&[], &["!room:example.org"])
        .with_trigger(TriggerPolicy {
            require_mention: true,
            command_prefix: None,
            allow_direct_messages: true,
        });
    let mut adapter = MatrixAdapter::new(config);
    let mention_msg = json!({
        "sender": "@alice:example.org",
        "room_id": "!room:example.org",
        "event_id": "$in1",
        "content": {
            "msgtype": "m.text",
            "body": "@bot:example.org hello",
            "m.mentions": {"user_ids": [BOT]}
        }
    });
    let turn = adapter.handle_inbound(&mention_msg).expect("mention turn");
    assert_eq!(turn.text, "hello");
    assert_eq!(turn.channel_id, "!room:example.org");
    assert!(
        adapter.handle_inbound(&mention_msg).is_none(),
        "duplicate skipped"
    );
    let self_msg = json!({
        "sender": BOT,
        "room_id": "!room:example.org",
        "event_id": "$self",
        "content": {"msgtype": "m.text", "body": "hi"}
    });
    assert!(adapter.handle_inbound(&self_msg).is_none());
    let media_msg = json!({
        "sender": "@alice:example.org",
        "room_id": "!room:example.org",
        "event_id": "$in2",
        "content": {
            "msgtype": "m.image",
            "body": "pic.png",
            "url": "mxc://example.org/media1",
            "info": {"mimetype": "image/png", "size": 42},
            "m.mentions": {"user_ids": [BOT]}
        }
    });
    let turn = adapter.handle_inbound(&media_msg).expect("media turn");
    assert_eq!(turn.attachments.len(), 1);
    assert_eq!(turn.attachments[0].mime.as_deref(), Some("image/png"));
    assert!(turn.attachments[0]
        .url
        .contains("/_matrix/client/v1/media/download/example.org/media1"));

    let ack = adapter
        .deliver(&outbound("!room:example.org", "reply"))
        .expect("delivery");
    assert_eq!(ack.chunks, 1);
    assert_eq!(ack.message_ids, vec!["$ev1".to_string()]);
    let req = &server.requests()[0];
    assert_eq!(req.method, "PUT");
    assert!(req
        .path
        .contains("/_matrix/client/v3/rooms/%21room%3Aexample.org/send/m.room.message/"));
    assert_eq!(
        req.header("authorization"),
        Some("Bearer test-token-secret")
    );
    assert_eq!(req.json()["body"], "reply");
}

// ---------------------------------------------------------------------------
// L21-04: webhook CLI batch front door (`hermes webhook pending|flush`)
// ---------------------------------------------------------------------------

static NEXT_CLI_HOME: AtomicU64 = AtomicU64::new(0);

struct CliHome {
    root: PathBuf,
}

impl CliHome {
    fn new(label: &str) -> Self {
        let unique = NEXT_CLI_HOME.fetch_add(1, Ordering::Relaxed);
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermes-webhook-cli-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod home");
        }
        Self { root }
    }

    fn write_config(&self, port: u16) {
        fs::write(
            self.root.join("config.yaml"),
            format!(
                "platforms:\n  webhook:\n    enabled: true\n    extra:\n      host: 127.0.0.1\n      port: {port}\n"
            ),
        )
        .expect("write config");
    }

    fn write_subscriptions(&self, subscriptions: Value) {
        fs::write(
            self.root.join("webhook_subscriptions.json"),
            subscriptions.to_string(),
        )
        .expect("write subscriptions");
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        ProcessCommand::new(env!("CARGO_BIN_EXE_hermes-agent-rs"))
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_HOME")
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }
}

impl Drop for CliHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn server_port(server: &ScriptedServer) -> u16 {
    server
        .base
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .expect("server port")
}

fn cli_stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn cli_stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

#[test]
fn webhook_batch_control_headers_sign_like_the_route_pin() {
    let body = br#"{"action": "status"}"#;
    let timestamp = unix_now();

    for pin in [None, Some("generic")] {
        let headers = batch_control_headers(pin, SECRET, body, timestamp);
        assert_eq!(
            verify_webhook_signature(&headers, body, SECRET, pin),
            Some("v2".to_string()),
            "pin {pin:?} headers must verify as timestamp-bound V2"
        );
    }

    let github = batch_control_headers(Some("github"), SECRET, body, timestamp);
    assert_eq!(
        verify_webhook_signature(&github, body, SECRET, Some("github")),
        Some("github".to_string())
    );
    assert!(github.iter().any(|(name, value)| {
        name.as_str() == "X-Hub-Signature-256" && value.starts_with("sha256=")
    }));

    let linear = batch_control_headers(Some("linear"), SECRET, body, timestamp);
    assert_eq!(
        verify_webhook_signature(&linear, body, SECRET, Some("linear")),
        Some("linear".to_string())
    );

    let gitlab = batch_control_headers(Some("gitlab"), SECRET, body, timestamp);
    assert_eq!(
        verify_webhook_signature(&gitlab, body, SECRET, Some("gitlab")),
        Some("gitlab".to_string())
    );

    let wrong_secret = batch_control_headers(Some("generic"), "not-the-secret", body, timestamp);
    assert_eq!(
        verify_webhook_signature(&wrong_secret, body, SECRET, Some("generic")),
        None,
        "headers signed with another secret must fail closed"
    );
}

#[test]
fn webhook_cli_parses_batch_actions_and_preserves_existing_refusals() {
    let pending = cli::parse(["hermes", "webhook", "pending", "alerts"]).expect("pending parses");
    assert!(matches!(
        pending.command,
        Some(cli::Command::Webhook(cli::WebhookArgs {
            command: cli::WebhookCommand::Pending { ref name },
        })) if name.as_str() == "alerts"
    ));

    let flush = cli::parse(["hermes", "--profile", "ops", "webhook", "flush", "alerts"])
        .expect("flush parses with a global profile flag");
    assert!(matches!(
        flush.command,
        Some(cli::Command::Webhook(cli::WebhookArgs {
            command: cli::WebhookCommand::Flush { ref name },
        })) if name.as_str() == "alerts"
    ));

    assert!(cli::parse(["hermes", "webhook", "pending"]).is_err());
    assert!(cli::parse(["hermes", "webhook", "pending", "alerts", "--bogus"]).is_err());

    // The rest of the dynamic subscription store stays fail-closed.
    for args in [
        vec!["hermes", "webhook"],
        vec!["hermes", "webhook", "subscribe", "alerts"],
        vec!["hermes", "webhook", "list"],
    ] {
        let refused = cli::parse(args).expect_err("non-batch webhook actions remain refused");
        let text = refused.to_string();
        assert!(
            text.contains("is not available in this port"),
            "refusal text changed: {text}"
        );
    }
}

#[test]
fn webhook_cli_pending_posts_signed_status_request() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        200,
        json!({
            "route": "alerts",
            "cron_job": "nightly",
            "pending": 2,
            "delivery_ids": ["d1", "d2"],
            "running": false
        }),
    )]);
    let home = CliHome::new("pending");
    home.write_config(server_port(&server));
    home.write_subscriptions(json!({
        "alerts": {
            "cron_job": "nightly",
            "secret": SECRET,
            "signature": "generic",
            "batch": {"window_seconds": 10, "max_wait_seconds": 30, "max_events": 5}
        }
    }));

    let output = home.run(&["webhook", "pending", "Alerts"]);
    assert!(
        output.status.success(),
        "pending failed\nstdout:\n{}\nstderr:\n{}",
        cli_stdout(&output),
        cli_stderr(&output)
    );
    assert_eq!(
        cli_stdout(&output),
        "  alerts: 2 event(s) waiting for 'nightly'\n    - d1\n    - d2\n"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/webhooks/alerts/batch");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.json(), json!({"action": "status"}));
    assert_eq!(
        verify_webhook_signature(&request.headers, &request.body, SECRET, Some("generic")),
        Some("v2".to_string()),
        "the CLI request must authenticate against the gateway"
    );
}

#[test]
fn webhook_cli_flush_uses_route_profile_prefix_and_reports_start() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        200,
        json!({
            "route": "alerts",
            "cron_job": "nightly",
            "pending": 0,
            "delivery_ids": [],
            "running": true,
            "flushed": 3,
            "started": true
        }),
    )]);
    let home = CliHome::new("flush");
    home.write_config(server_port(&server));
    home.write_subscriptions(json!({
        "alerts": {
            "profile": "ops",
            "cron_job": "nightly",
            "secret": SECRET,
            "signature": "github",
            "batch": {"window_seconds": 10}
        }
    }));

    let output = home.run(&["webhook", "flush", "alerts"]);
    assert!(
        output.status.success(),
        "flush failed\nstdout:\n{}\nstderr:\n{}",
        cli_stdout(&output),
        cli_stderr(&output)
    );
    assert_eq!(
        cli_stdout(&output),
        "  Started a run of 'nightly' with 3 queued event(s).\n"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/p/ops/webhooks/alerts/batch");
    assert_eq!(request.json(), json!({"action": "flush"}));
    assert_eq!(
        verify_webhook_signature(&request.headers, &request.body, SECRET, Some("github")),
        Some("github".to_string())
    );
}

#[test]
fn webhook_cli_batch_refuses_when_platform_is_not_enabled() {
    let home = CliHome::new("disabled");
    let output = home.run(&["webhook", "pending", "alerts"]);
    assert_eq!(output.status.code(), Some(1));
    let diagnostic = cli_stderr(&output);
    assert!(
        diagnostic.contains("Webhook platform is not enabled. To set it up:"),
        "stderr: {diagnostic}"
    );
    assert!(
        diagnostic.contains("hermes gateway setup"),
        "stderr: {diagnostic}"
    );
    assert!(diagnostic.contains("config.yaml"), "stderr: {diagnostic}");
}

#[test]
fn webhook_cli_batch_fails_closed_for_missing_or_unbatched_routes_and_http_errors() {
    let home = CliHome::new("errors");
    home.write_config(9);

    let missing = home.run(&["webhook", "pending", "alerts"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        cli_stderr(&missing).contains("No subscription named 'alerts'."),
        "stderr: {}",
        cli_stderr(&missing)
    );

    home.write_subscriptions(json!({
        "plain": {"secret": SECRET}
    }));
    let unbatched = home.run(&["webhook", "flush", "plain"]);
    assert_eq!(unbatched.status.code(), Some(1));
    assert!(
        cli_stderr(&unbatched).contains("Route 'plain' does not batch events"),
        "stderr: {}",
        cli_stderr(&unbatched)
    );

    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        404,
        json!({"error": "Unknown route: alerts"}),
    )]);
    home.write_config(server_port(&server));
    home.write_subscriptions(json!({
        "alerts": {
            "cron_job": "nightly",
            "secret": SECRET,
            "signature": "generic",
            "batch": {"window_seconds": 10}
        }
    }));
    let rejected = home.run(&["webhook", "pending", "alerts"]);
    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        cli_stderr(&rejected).contains("404"),
        "stderr: {}",
        cli_stderr(&rejected)
    );
}
