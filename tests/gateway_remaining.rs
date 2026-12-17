//! Oracle v1.0.4 parity for the remaining gateway delta helpers and surface contracts:
//! launchd supervision, restart/notice chains, media-part validation, pool claim persistence,
//! and prompt-history FileHistory compatibility.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    delta, GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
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

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-gateway-remaining-{tag}-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

struct Harness {
    address: SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    root: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<TokioJoinHandle<()>>,
}

impl Harness {
    async fn start() -> Self {
        let root = temp_root("wire");
        let server = GatewayServer::new(GatewayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            instance_id: format!(
                "gateway-remaining-fixture-{}",
                NEXT_ROOT.load(Ordering::Relaxed)
            ),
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

#[tokio::test]
async fn prompt_history_uses_prompt_toolkit_file_format_and_strict_params() {
    let harness = Harness::start().await;
    let mut socket = connect_ready(&harness).await;
    let history_file = harness.root.join(".hermes_history");

    assert_eq!(
        call_ok(
            &mut socket,
            1,
            "prompt.history.add",
            json!({"text": "line one\nline two\n\nline four"}),
        )
        .await,
        json!({"ok": true, "remembered": true})
    );
    let stored = fs::read_to_string(&history_file).unwrap();
    assert!(stored.starts_with("# "), "{stored:?}");
    assert!(
        stored.contains("+line one\n+line two\n+\n+line four\n"),
        "{stored:?}"
    );

    let listed = call_ok(&mut socket, 2, "prompt.history.list", json!({})).await;
    assert_eq!(
        listed,
        json!({"entries": ["line one\nline two\n\nline four"]})
    );

    // Whitespace-only text is a successful no-op and leaves the file untouched.
    call_ok(
        &mut socket,
        3,
        "prompt.history.add",
        json!({"text": "  \n "}),
    )
    .await;
    assert_eq!(fs::read_to_string(&history_file).unwrap(), stored);

    let extra_list = call_error(&mut socket, 4, "prompt.history.list", json!({"limit": 1})).await;
    assert_eq!(extra_list["code"], 4001);
    assert_eq!(extra_list["message"], "invalid_params");
    let extra_add = call_error(
        &mut socket,
        5,
        "prompt.history.add",
        json!({"text": "ok", "extra": true}),
    )
    .await;
    assert_eq!(extra_add["code"], 4001);
    assert_eq!(extra_add["message"], "invalid_params");
    let non_string = call_error(&mut socket, 6, "prompt.history.add", json!({"text": 7})).await;
    assert_eq!(non_string["code"], 4001);
    let mismatched = call_error(
        &mut socket,
        7,
        "prompt.history.list",
        json!({"profile": "other"}),
    )
    .await;
    assert_eq!(mismatched["code"], 4001);
    assert_eq!(mismatched["message"], "profile_mismatch");
    let non_string_profile =
        call_error(&mut socket, 8, "prompt.history.list", json!({"profile": 7})).await;
    assert_eq!(non_string_profile["code"], 4001);
    assert_eq!(non_string_profile["message"], "profile_mismatch");

    // Prompt-toolkit grouping: contiguous '+' lines form one multi-line entry; plain lines
    // and comments are ignored; entries are returned newest-first, trimmed, unique, capped.
    fs::write(
        &history_file,
        "# 100\n+old one\n+second line\nplain ignored\n# 200\n+newest\n# 300\n+dup\n# 400\n+dup\n",
    )
    .unwrap();
    let parsed = call_ok(&mut socket, 9, "prompt.history.list", json!({})).await;
    assert_eq!(
        parsed,
        json!({"entries": ["dup", "newest", "old one\nsecond line"]})
    );

    // Duplicate consecutive adds collapse; a different newest entry is appended.
    fs::write(&history_file, "# 1\n+same\n").unwrap();
    call_ok(
        &mut socket,
        10,
        "prompt.history.add",
        json!({"text": "same"}),
    )
    .await;
    assert_eq!(fs::read_to_string(&history_file).unwrap(), "# 1\n+same\n");
    call_ok(
        &mut socket,
        11,
        "prompt.history.add",
        json!({"text": "next"}),
    )
    .await;
    let after = fs::read_to_string(&history_file).unwrap();
    let rest = after.strip_prefix("# 1\n+same\n# ").unwrap();
    let (stamp, suffix) = rest.split_once('\n').unwrap();
    assert!(stamp.parse::<u64>().is_ok(), "{stamp:?}");
    assert_eq!(suffix, "+next\n");

    // Entries over 2000 characters are skipped by the read path.
    let long = "x".repeat(2001);
    fs::write(&history_file, format!("# 1\n+{long}\n# 2\n+short\n")).unwrap();
    let filtered = call_ok(&mut socket, 12, "prompt.history.list", json!({})).await;
    assert_eq!(filtered, json!({"entries": ["short"]}));
}

#[test]
fn supervision_helpers_match_oracle_contract() {
    use delta::supervision;

    let mut env = BTreeMap::new();
    env.insert(
        "HERMES_LAUNCHD_LABEL".to_owned(),
        "ai.hermes.gateway".to_owned(),
    );
    assert_eq!(
        supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.gateway")
    );
    env.insert(
        "XPC_SERVICE_NAME".to_owned(),
        "application.example".to_owned(),
    );
    assert_eq!(
        supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.gateway")
    );
    env.insert(
        "XPC_SERVICE_NAME".to_owned(),
        "  ai.hermes.desktop  ".to_owned(),
    );
    assert_eq!(
        supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.desktop")
    );
    env.insert("XPC_SERVICE_NAME".to_owned(), "0".to_owned());
    assert_eq!(
        supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.gateway")
    );
    assert_eq!(supervision::launchd_job_label(&BTreeMap::new()), None);

    assert_eq!(supervision::map_fatal_config_exit_for_launchd(78), 0);
    assert_eq!(supervision::map_fatal_config_exit_for_launchd(75), 75);
    assert_eq!(supervision::map_fatal_config_exit_for_launchd(1), 1);
    assert_eq!(supervision::map_fatal_config_exit_for_launchd(0), 0);

    assert_eq!(
        supervision::launchd_service_label(&env, "darwin").as_deref(),
        Some("ai.hermes.gateway")
    );
    assert_eq!(supervision::launchd_service_label(&env, "linux"), None);

    assert_eq!(
        supervision::parse_launchd_exit_timeout("  exit timeout = 45\n"),
        Some(45.0)
    );
    assert_eq!(
        supervision::parse_launchd_exit_timeout("\texit timeout\t=\t60  \n"),
        Some(60.0)
    );
    assert_eq!(
        supervision::parse_launchd_exit_timeout("state = running\nexit timeout = 30\n"),
        Some(30.0)
    );
    assert_eq!(
        supervision::parse_launchd_exit_timeout("<key>ExitTimeOut</key><integer>30</integer>"),
        None
    );
    assert_eq!(
        supervision::parse_launchd_exit_timeout("exit timeout = 45.5"),
        None
    );
    assert_eq!(
        supervision::parse_launchd_exit_timeout("exit timeout = 45 extra"),
        None
    );
    assert_eq!(supervision::parse_launchd_exit_timeout(""), None);

    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, None, 10.0),
        120.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, Some(60.0), 10.0),
        50.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(30.0, Some(60.0), 10.0),
        30.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, Some(5.0), 10.0),
        0.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, Some(0.0), 10.0),
        120.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, Some(-5.0), 10.0),
        120.0
    );
    assert_eq!(
        supervision::resolve_launchd_capped_drain(120.0, Some(60.0), 70.0),
        0.0
    );

    let mut env = BTreeMap::new();
    assert!(!supervision::is_gateway_supervisor_process(&env));
    assert!(!supervision::is_supervised_gateway_launch(&env));
    env.insert("INVOCATION_ID".to_owned(), "inv".to_owned());
    assert!(supervision::is_gateway_supervisor_process(&env));
    let mut env = BTreeMap::new();
    env.insert("XPC_SERVICE_NAME".to_owned(), "0".to_owned());
    assert!(!supervision::is_gateway_supervisor_process(&env));
    env.insert(
        "XPC_SERVICE_NAME".to_owned(),
        "application.example".to_owned(),
    );
    assert!(supervision::is_gateway_supervisor_process(&env));
    let mut env = BTreeMap::new();
    env.insert(
        "HERMES_LAUNCHD_LABEL".to_owned(),
        "ai.hermes.gateway".to_owned(),
    );
    assert!(supervision::is_gateway_supervisor_process(&env));
    let mut env = BTreeMap::new();
    env.insert(
        "HERMES_GATEWAY_EXTERNAL_SUPERVISOR".to_owned(),
        " YES ".to_owned(),
    );
    assert!(supervision::is_gateway_supervisor_process(&env));
    env.insert(
        "HERMES_GATEWAY_EXTERNAL_SUPERVISOR".to_owned(),
        "no".to_owned(),
    );
    assert!(!supervision::is_gateway_supervisor_process(&env));
    let mut env = BTreeMap::new();
    env.insert("HERMES_SUPERVISED_CHILD".to_owned(), "0".to_owned());
    assert!(!supervision::is_gateway_supervisor_process(&env));
    assert!(supervision::is_supervised_gateway_launch(&env));
    env.insert("HERMES_SUPERVISED_CHILD".to_owned(), String::new());
    assert!(!supervision::is_supervised_gateway_launch(&env));
    env.insert("HERMES_S6_SUPERVISED_CHILD".to_owned(), "1".to_owned());
    assert!(supervision::is_gateway_supervisor_process(&env));
}

#[test]
fn restart_and_notice_chains_follow_oracle_window_and_gap_rules() {
    use delta::restart_loop;

    let root = temp_root("restart");
    fs::create_dir_all(root.join("gateway")).unwrap();
    fs::write(
        root.join("gateway/restart_loop.json"),
        "\u{feff}{\"boots\":[100.0]}",
    )
    .unwrap();
    // The gap floor is max(window, max_gap, 1): widening the window keeps the chain linked even
    // when max_gap is smaller.
    assert!(restart_loop::check_and_record(&root, 2, 60.0, 140.0, 20.0));
    // A long quiet reset clears the chain.
    assert!(!restart_loop::check_and_record(
        &root, 3, 60.0, 1000.0, 300.0
    ));
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(root.join("gateway/restart_loop.json")).unwrap())
            .unwrap();
    assert_eq!(stored["boots"], json!([1000.0]));
    assert!(!restart_loop::check_and_record(
        &root, 3, 60.0, 1060.0, 300.0
    ));
    assert!(restart_loop::check_and_record(
        &root, 3, 60.0, 1100.0, 300.0
    ));
    assert!(!restart_loop::check_and_record(
        &root, 0, 60.0, 1101.0, 300.0
    ));

    // Boundary: a gap exactly at the limit stays linked; one second beyond breaks it.
    let root = temp_root("restart-boundary");
    assert!(!restart_loop::check_and_record(&root, 2, 60.0, 100.0, 60.0));
    assert!(restart_loop::check_and_record(&root, 2, 60.0, 160.0, 60.0));
    let root = temp_root("restart-break");
    assert!(!restart_loop::check_and_record(&root, 2, 60.0, 100.0, 60.0));
    assert!(!restart_loop::check_and_record(&root, 2, 60.0, 161.0, 60.0));

    restart_loop::clear(&root);
    assert!(!root.join("gateway/restart_loop.json").exists());

    let root = temp_root("notice");
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 100.0, 300.0
    ));
    restart_loop::record_notice_delivered(&root, 105.0);
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 110.0, 300.0
    ));
    restart_loop::record_notice_delivered(&root, 112.0);
    assert!(restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 120.0, 300.0
    ));
    assert!(restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 121.0, 300.0
    ));

    // A quiet period resets the notice chain and forgets previously delivered notices.
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 1000.0, 300.0
    ));
    let state: Value = serde_json::from_str(
        &fs::read_to_string(root.join("gateway/lifecycle_notice_loop.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["sent"], json!([]));
    assert_eq!(state["start"], json!(1000.0));
    restart_loop::record_notice_delivered(&root, 1001.0);
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 1002.0, 300.0
    ));
    restart_loop::record_notice_delivered(&root, 1003.0);
    assert!(restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 1004.0, 300.0
    ));

    // The chain gap is floored by the window for notices too.
    let root = temp_root("notice-window");
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 100.0, 20.0
    ));
    restart_loop::record_notice_delivered(&root, 102.0);
    assert!(!restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 140.0, 20.0
    ));
    restart_loop::record_notice_delivered(&root, 142.0);
    assert!(restart_loop::notice_loop_tripped(
        &root, 2, 60.0, 150.0, 20.0
    ));
}

fn assert_media_error(result: Result<Value, delta::media::MediaError>, code: &str, message: &str) {
    let error = result.expect_err("expected validation failure");
    assert_eq!(error.code, code, "{error:?}");
    assert_eq!(error.message, message, "{error:?}");
}

#[test]
fn media_part_validation_matches_oracle_messages() {
    use delta::media;

    assert_media_error(
        media::normalize_image_part(&json!({})),
        "invalid_image_url",
        "Image parts must include a non-empty image URL.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "  "})),
        "invalid_image_url",
        "Image parts must include a non-empty image URL.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "ftp://example.com/a.png"})),
        "invalid_image_url",
        "Image inputs must use http(s) URLs or data:image/... URLs.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "data:text/plain;base64,AAAA"})),
        "unsupported_content_type",
        "Only image data URLs are supported. Non-image data payloads are not supported.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "data:image/png;base64"})),
        "unsupported_content_type",
        "Only image data URLs are supported. Non-image data payloads are not supported.",
    );
    // URL validation runs before detail validation.
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "ftp://x", "detail": ""})),
        "invalid_image_url",
        "Image inputs must use http(s) URLs or data:image/... URLs.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "https://x", "detail": "  "})),
        "invalid_content_part",
        "Image detail must be a non-empty string when provided.",
    );
    assert_media_error(
        media::normalize_image_part(&json!({"image_url": "https://x", "detail": 3})),
        "invalid_content_part",
        "Image detail must be a non-empty string when provided.",
    );

    let upper =
        media::normalize_image_part(&json!({"image_url": " HTTPS://Example.COM/A.PNG "})).unwrap();
    assert_eq!(
        upper,
        json!({"type": "image_url", "image_url": {"url": "HTTPS://Example.COM/A.PNG"}})
    );
    let data_raw =
        media::normalize_image_part(&json!({"image_url": "DATA:IMAGE/PNG,raw"})).unwrap();
    assert_eq!(data_raw["image_url"]["url"], "DATA:IMAGE/PNG,raw");
    let object_detail = media::normalize_image_part(
        &json!({"image_url": {"url": "https://x", "detail": " high "}}),
    )
    .unwrap();
    assert_eq!(object_detail["image_url"]["detail"], "high");
    let object_null_detail = media::normalize_image_part(
        &json!({"image_url": {"url": "https://x", "detail": null}, "detail": "low"}),
    )
    .unwrap();
    assert!(object_null_detail["image_url"].get("detail").is_none());
    let fallback_detail =
        media::normalize_image_part(&json!({"image_url": {"url": "https://x"}, "detail": " low "}))
            .unwrap();
    assert_eq!(fallback_detail["image_url"]["detail"], "low");

    let audio =
        media::normalize_audio_part(&json!({"input_audio": {"data": " QUJD ", "format": " WAV "}}))
            .unwrap();
    assert_eq!(
        audio,
        json!({"type": "input_audio", "input_audio": {"data": "QUJD", "format": "wav"}})
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"input_audio": {"data": "QUJD", "format": "ogg"}})),
        "unsupported_content_type",
        "Audio must be wav or mp3.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"input_audio": {"data": "QUJD"}})),
        "unsupported_content_type",
        "Audio must be wav or mp3.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"input_audio": {"data": "  ", "format": "wav"}})),
        "invalid_content_part",
        "Audio parts must include non-empty base64 data.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"input_audio": {"data": 4, "format": "wav"}})),
        "invalid_content_part",
        "Audio parts must include non-empty base64 data.",
    );
    assert_media_error(
        media::normalize_audio_part(
            &json!({"input_audio": {"data": "not base64!", "format": "wav"}}),
        ),
        "invalid_content_part",
        "Audio data must be valid base64.",
    );
    assert_media_error(
        media::normalize_audio_part(
            &json!({"file_id": "file-1", "input_audio": {"data": "QUJD", "format": "wav"}}),
        ),
        "unsupported_content_type",
        "Audio file_id references are not supported; send the clip inline.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"audio_url": "https://x/a.wav"})),
        "invalid_content_part",
        "Audio parts must carry input_audio {data, format} or a base64 audio_url data URL.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"sound": "x"})),
        "invalid_content_part",
        "Audio parts must carry input_audio {data, format} or a base64 audio_url data URL.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"audio_url": "data:audio/ogg;base64,QUJD"})),
        "unsupported_content_type",
        "Audio must be wav or mp3.",
    );
    assert_media_error(
        media::normalize_audio_part(&json!({"audio_url": "data:audio/wav,QUJD"})),
        "unsupported_content_type",
        "Audio must be wav or mp3.",
    );
    let false_file_id = media::normalize_audio_part(
        &json!({"file_id": false, "input_audio": {"data": "QUJD", "format": "mp3"}}),
    )
    .unwrap();
    assert_eq!(false_file_id["input_audio"]["format"], "mp3");
    let data_url =
        media::normalize_audio_part(&json!({"audio_url": " DATA:AUDIO/X-WAV;BASE64,QUJD "}))
            .unwrap();
    assert_eq!(data_url["input_audio"]["format"], "wav");
    let mp3_url =
        media::normalize_audio_part(&json!({"audio_url": "data:audio/mpeg;base64,QUJD"})).unwrap();
    assert_eq!(mp3_url["input_audio"]["format"], "mp3");

    assert!(media::messages_carry_audio(&[
        json!({"role": "user", "content": [{"type": "input_audio"}]})
    ]));
    assert!(!media::messages_carry_audio(&[
        json!({"role": "user", "content": [{"input_audio": {"data": "QUJD", "format": "wav"}}]})
    ]));
    assert!(!media::messages_carry_audio(&[
        json!({"role": "user", "content": "text"})
    ]));
    assert!(media::messages_carry_audio(&[
        json!({"role": "assistant", "content": []}),
        json!({"role": "user", "content": [{"type": "text"}, {"type": "input_audio"}]})
    ]));
}

const CLAIM_SECRET: &str = "0123456789abcdef0123456789abcdef";

fn claim(root: &std::path::Path, body: &Value) -> delta::pool_claim::ClaimResponse {
    let auth = format!("Bearer {CLAIM_SECRET}");
    delta::pool_claim::claim_response(
        root,
        Some(CLAIM_SECRET),
        Some(&auth),
        body.to_string().as_bytes(),
    )
}

#[test]
fn pool_claim_validates_body_reserves_slot_and_persists_auth_config_env() {
    let root = temp_root("claim-basic");
    assert_eq!(
        delta::pool_claim::claim_response(&root, None, None, b"{}").status,
        404
    );
    assert_eq!(
        delta::pool_claim::claim_response(&root, Some("short"), None, b"{}").status,
        404
    );
    assert_eq!(
        delta::pool_claim::claim_response(&root, Some(CLAIM_SECRET), Some("Bearer wrong"), b"{}")
            .status,
        401
    );
    let auth = format!("Bearer {CLAIM_SECRET}");
    assert_eq!(
        delta::pool_claim::claim_response(&root, Some(CLAIM_SECRET), Some(&auth), b"not json")
            .status,
        422
    );
    for body in [
        json!([]),
        json!({"auth_json": []}),
        json!({"auth_json": "text"}),
        json!({"config": null}),
        json!({"config": []}),
        json!({"env": {"OPENAI_API_KEY": 5}}),
        json!({"env": []}),
        json!({"soul": 4}),
        json!({"unknown": true}),
    ] {
        let response = claim(&root, &body);
        assert_eq!(response.status, 422, "{body} -> {:?}", response.body);
        assert_eq!(response.body, json!({"detail": "Invalid claim."}));
    }
    assert!(!root.join(".pool_claim_started").exists());
    assert!(!root.join(".pool_claimed").exists());

    fs::write(root.join("config.yaml"), "existing: keep\n").unwrap();
    let ok = claim(
        &root,
        &json!({
            "auth_json": {"providers": {"openai": {"access_token": "tok"}}},
            "env": {"OPENAI_API_KEY": "sk-test"},
            "config": {"ui": {"theme": "dark"}},
            "soul": "Claimed soul."
        }),
    );
    assert_eq!(ok.status, 200, "{:?}", ok.body);
    assert_eq!(ok.body, json!({"ok": true}));
    assert!(root.join(".pool_claim_started").is_file());
    assert!(root.join(".pool_claimed").is_file());

    let auth_store: Value =
        serde_json::from_str(&fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth_store["version"], 1);
    assert!(auth_store["updated_at"].as_str().unwrap().contains('T'));
    assert_eq!(auth_store["providers"]["openai"]["access_token"], "tok");
    assert!(fs::read_to_string(root.join(".env"))
        .unwrap()
        .contains("OPENAI_API_KEY=sk-test"));
    let config = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("existing: keep"), "{config}");
    assert!(config.contains("theme: dark"), "{config}");
    assert_eq!(
        fs::read_to_string(root.join("SOUL.md")).unwrap(),
        "Claimed soul."
    );
    assert_eq!(claim(&root, &json!({})).status, 404);

    // Null auth_json skips auth.json; an empty config object skips config.yaml.
    let root = temp_root("claim-null");
    let ok = claim(
        &root,
        &json!({"auth_json": null, "config": {}, "soul": null}),
    );
    assert_eq!(ok.status, 200, "{:?}", ok.body);
    assert!(!root.join("auth.json").exists());
    assert!(!root.join("config.yaml").exists());
    assert!(!root.join("SOUL.md").exists());

    // A denylisted env name fails during save_env_value after reservation: 502 and slot retired.
    let root = temp_root("claim-denied");
    let denied = claim(&root, &json!({"env": {"LD_PRELOAD": "/tmp/x.so"}}));
    assert_eq!(denied.status, 502, "{:?}", denied.body);
    assert_eq!(
        denied.body,
        json!({"detail": "The gateway did not apply the claim."})
    );
    assert!(root.join(".pool_claim_started").is_file());
    assert!(!root.join(".pool_claimed").exists());
    assert_eq!(claim(&root, &json!({})).status, 404);

    // Managed-scope pins refuse before reservation (409) with the oracle's message format.
    let managed = temp_root("claim-managed");
    fs::write(managed.join("config.yaml"), "model:\n  default: pinned\n").unwrap();
    fs::write(managed.join(".env"), "MANAGED_ONLY_KEY=managed\n").unwrap();
    let previous = std::env::var_os("HERMES_MANAGED_DIR");
    std::env::set_var("HERMES_MANAGED_DIR", &managed);
    let root = temp_root("claim-locked");
    let locked = claim(
        &root,
        &json!({
            "env": {"MANAGED_ONLY_KEY": "x"},
            "config": {"model": {"default": "other"}}
        }),
    );
    match previous {
        Some(value) => std::env::set_var("HERMES_MANAGED_DIR", value),
        None => std::env::remove_var("HERMES_MANAGED_DIR"),
    }
    assert_eq!(locked.status, 409, "{:?}", locked.body);
    let detail = locked.body["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("Locked settings cannot be claimed: "),
        "{detail}"
    );
    assert!(
        detail.contains("Cannot set MANAGED_ONLY_KEY: it is managed by your administrator ("),
        "{detail}"
    );
    assert!(detail.contains("model.default"), "{detail}");
    assert!(!root.join(".pool_claim_started").exists());
}
