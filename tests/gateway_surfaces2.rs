//! Loopback witnesses for the v1.0.4 gateway surface and supervision delta: profile control,
//! MCP management, process/status surfaces, prompt history, bot relay, multi-gateway isolation,
//! and the pure supervision/relay/voice/media/pool/routing helpers.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    delta, GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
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
            "hermes-rs-gateway-surfaces2-{}-{}",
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
            instance_id: format!(
                "gateway-surfaces2-fixture-{}",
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
        let tickets = (0..16)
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

const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl2nXcAAAAASUVORK5CYII=";

#[tokio::test]
async fn profiles_surface_creates_configures_and_stores_assets() {
    let harness = Harness::start().await;
    let mut socket = connect_ready(&harness).await;

    let catalog = call_ok(&mut socket, 1, "mcp.catalog", json!({})).await;
    assert_eq!(catalog, json!({"servers": []}));

    let empty_name = call_error(&mut socket, 2, "profiles.create", json!({})).await;
    assert_eq!(empty_name["code"], 4061);

    let created = call_ok(
        &mut socket,
        3,
        "profiles.create",
        json!({"name": "work", "description": "Team profile", "soul": "You are work."}),
    )
    .await;
    assert_eq!(created["ok"], true);
    assert_eq!(created["name"], "work");
    assert_eq!(created["soul_written"], true);
    assert_eq!(created["model_set"], false);
    assert!(created["warnings"].is_array(), "{created}");
    let work_path = PathBuf::from(created["path"].as_str().unwrap());
    assert!(work_path.join("profile.yaml").is_file());

    let duplicate = call_error(&mut socket, 4, "profiles.create", json!({"name": "work"})).await;
    assert_eq!(duplicate["code"], 4062);

    let listed = call_ok(&mut socket, 5, "profiles.list", json!({})).await;
    let rows = listed["profiles"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{listed}");
    let work = rows.iter().find(|row| row["name"] == "work").unwrap();
    assert_eq!(work["description"], "Team profile");
    assert_eq!(work["display_name"], "");
    assert!(work["ui_meta_revisions"].is_object());
    assert_eq!(work["has_avatar"], false);
    assert_eq!(work["is_default"], false);

    let described = call_ok(&mut socket, 6, "profiles.describe", json!({"name": "work"})).await;
    assert_eq!(described["name"], "work");
    assert_eq!(described["description"], "Team profile");
    assert_eq!(described["soul"], "You are work.");
    assert_eq!(described["model"], json!({"provider": "", "default": ""}));
    assert!(described["skills"].is_array());
    assert_eq!(described["mcp_servers"], json!([]));

    let missing = call_error(&mut socket, 7, "profiles.describe", json!({"name": "nope"})).await;
    assert_eq!(missing["code"], 4064);

    let configured = call_ok(
        &mut socket,
        8,
        "profiles.configure",
        json!({
            "name": "work",
            "ui_meta": {"theme": "dark"},
            "description": "Updated",
            "soul": "Be precise."
        }),
    )
    .await;
    assert_eq!(configured["ok"], true);
    assert_eq!(configured["applied"]["ui_meta"], true);
    assert_eq!(
        configured["applied"]["ui_meta_revisions"],
        json!({"theme": 1})
    );
    assert_eq!(configured["applied"]["description"], true);
    assert_eq!(configured["applied"]["soul"], true);

    let conflict = call_ok(
        &mut socket,
        9,
        "profiles.configure",
        json!({"name": "work", "ui_meta": {"theme": "light"}, "ui_meta_expected_revisions": {"theme": 0}}),
    )
    .await;
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["applied"]["ui_meta"], false);
    assert_eq!(
        conflict["applied"]["ui_meta_conflicts"]["theme"],
        json!({"expected": 0, "actual": 1})
    );

    let asset = call_ok(
        &mut socket,
        10,
        "profiles.set_asset",
        json!({"name": "work", "data": format!("data:image/png;base64,{PNG_1X1}")}),
    )
    .await;
    assert_eq!(asset["ok"], true);
    assert_eq!(asset["size"], 68);

    let fetched = call_ok(
        &mut socket,
        11,
        "profiles.get_asset",
        json!({"name": "work"}),
    )
    .await;
    assert_eq!(fetched["found"], true);
    assert_eq!(fetched["mime"], "image/png");
    assert!(fetched["data"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    let after_asset = call_ok(&mut socket, 12, "profiles.list", json!({})).await;
    let work_row = after_asset["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "work")
        .unwrap();
    assert_eq!(work_row["has_avatar"], true);
    assert_eq!(work_row["description"], "Updated");

    let cleared = call_ok(
        &mut socket,
        13,
        "profiles.set_asset",
        json!({"name": "work", "clear": true}),
    )
    .await;
    assert_eq!(cleared["removed"], 1);
    let gone = call_ok(
        &mut socket,
        14,
        "profiles.get_asset",
        json!({"name": "work"}),
    )
    .await;
    assert_eq!(gone, json!({"found": false}));

    let bad_asset = call_error(
        &mut socket,
        15,
        "profiles.set_asset",
        json!({"name": "work", "asset": "cover", "data": "AAAA"}),
    )
    .await;
    assert_eq!(bad_asset["code"], 4066);
    let bad_base64 = call_error(
        &mut socket,
        16,
        "profiles.set_asset",
        json!({"name": "work", "data": "@@@"}),
    )
    .await;
    assert_eq!(bad_base64["code"], 4068);
}

#[tokio::test]
async fn mcp_surfaces_manage_servers_and_reload_requires_confirm() {
    let harness = Harness::start().await;
    let mut socket = connect_ready(&harness).await;

    let listed = call_ok(&mut socket, 1, "mcp.servers.list", json!({})).await;
    assert_eq!(listed, json!({"servers": []}));

    let added = call_ok(
        &mut socket,
        2,
        "mcp.servers.add",
        json!({"name": "demo", "config": {"url": "https://mcp.example/api", "enabled": true}}),
    )
    .await;
    assert_eq!(added["ok"], true);
    assert_eq!(added["server"]["name"], "demo");
    assert_eq!(added["server"]["transport"], "http");
    assert_eq!(added["server"]["source"], "config");

    let duplicate = call_error(
        &mut socket,
        3,
        "mcp.servers.add",
        json!({"name": "demo", "config": {"url": "https://mcp.example/other"}}),
    )
    .await;
    assert_eq!(duplicate["code"], 4090);

    let no_config = call_error(&mut socket, 4, "mcp.servers.add", json!({"name": "empty"})).await;
    assert_eq!(no_config["code"], 4063);

    let keyed = call_ok(
        &mut socket,
        5,
        "mcp.servers.set_api_key",
        json!({"name": "demo", "value": "secret-token"}),
    )
    .await;
    assert_eq!(keyed["ok"], true);
    assert_eq!(keyed["env_var"], "MCP_DEMO_API_KEY");
    let env_text = fs::read_to_string(harness.root.join(".env")).unwrap();
    assert!(
        env_text.contains("MCP_DEMO_API_KEY=secret-token"),
        "{env_text}"
    );
    let config_text = fs::read_to_string(harness.root.join("config.yaml")).unwrap();
    assert!(config_text.contains("${MCP_DEMO_API_KEY}"), "{config_text}");

    let listed = call_ok(&mut socket, 6, "mcp.servers.list", json!({})).await;
    assert_eq!(listed["servers"][0]["name"], "demo");
    assert_eq!(listed["servers"][0]["source"], "config");
    assert_eq!(listed["servers"][0]["auth"], "bearer");

    let status = call_ok(&mut socket, 7, "mcp.servers.status", json!({})).await;
    assert_eq!(status["servers"][0]["name"], "demo");
    assert_eq!(status["servers"][0]["status"], "configured");
    assert!(status["checked_at"].as_u64().is_some());

    let tested = call_ok(&mut socket, 8, "mcp.servers.test", json!({"name": "demo"})).await;
    assert_eq!(tested["ok"], false);
    assert!(tested["tools"].is_array());
    assert_eq!(tested["oauth_needed"], false);

    let reload_unconfirmed = call_ok(&mut socket, 9, "reload.mcp", json!({})).await;
    assert_eq!(reload_unconfirmed["status"], "confirm_required");
    assert_eq!(
        reload_unconfirmed["message"],
        "⚠️  /reload mcp invalidates the prompt cache (next message re-sends full input tokens). Reply `/reload mcp now` to proceed, or `/reload mcp always` to proceed and silence this prompt permanently."
    );

    let reload_cancelled = call_ok(
        &mut socket,
        12,
        "reload.mcp",
        json!({"answer": "nevermind"}),
    )
    .await;
    assert_eq!(reload_cancelled["status"], "cancelled");
    assert_eq!(
        reload_cancelled["message"],
        "🟡 /reload mcp cancelled. MCP tools unchanged."
    );

    let reload_always = call_ok(&mut socket, 13, "reload.mcp", json!({"answer": "always"})).await;
    assert_eq!(reload_always["status"], "reloaded");
    assert_eq!(reload_always["opted_out"], true);
    assert!(reload_always["message"]
        .as_str()
        .unwrap()
        .contains("Future `/reload mcp` calls will run without confirmation"));

    let reload_silenced = call_ok(&mut socket, 14, "reload.mcp", json!({})).await;
    assert_eq!(reload_silenced["status"], "reloaded");

    let reloaded = call_ok(&mut socket, 10, "reload.mcp", json!({"confirm": true})).await;
    assert_eq!(reloaded["status"], "reloaded");
    assert!(reloaded["message"]
        .as_str()
        .unwrap()
        .starts_with("MCP servers reconciled"));

    let removed = call_ok(
        &mut socket,
        11,
        "mcp.servers.remove",
        json!({"name": "demo"}),
    )
    .await;
    assert_eq!(removed, json!({"ok": true, "removed": true}));
    let missing = call_error(
        &mut socket,
        12,
        "mcp.servers.remove",
        json!({"name": "demo"}),
    )
    .await;
    assert_eq!(missing["code"], 4064);
}

#[tokio::test]
async fn process_agents_battery_and_prompt_history_surfaces() {
    let harness = Harness::start().await;
    let mut socket = connect_ready(&harness).await;

    let processes = call_ok(
        &mut socket,
        1,
        "process.list",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_eq!(processes, json!({"processes": []}));

    let missing_id = call_error(
        &mut socket,
        2,
        "process.kill",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_eq!(missing_id["code"], 4012);
    assert_eq!(missing_id["message"], "process_id required");

    let unknown = call_error(
        &mut socket,
        3,
        "process.kill",
        json!({"session_id": "session-missing", "process_id": "proc-1"}),
    )
    .await;
    assert_eq!(unknown["code"], 4044);
    assert_eq!(unknown["message"], "no such process: proc-1");

    let stopped = call_ok(
        &mut socket,
        4,
        "process.stop",
        json!({"session_id": "session-missing"}),
    )
    .await;
    assert_eq!(stopped, json!({"killed": 0, "delegations": 0}));

    let agents = call_ok(&mut socket, 5, "agents.list", json!({})).await;
    assert_eq!(agents, json!({"processes": []}));

    let battery = call_ok(&mut socket, 6, "system.battery", json!({})).await;
    assert!(battery["available"].is_boolean());
    assert!(battery.get("percent").is_some());
    assert!(battery.get("plugged").is_some());
    let category = battery["category"].as_str().unwrap();
    assert!(["good", "warn", "bad", "critical", "dim"].contains(&category));

    let added = call_ok(
        &mut socket,
        7,
        "prompt.history.add",
        json!({"text": "first prompt"}),
    )
    .await;
    assert_eq!(added, json!({"ok": true, "remembered": true}));
    call_ok(
        &mut socket,
        8,
        "prompt.history.add",
        json!({"text": "first prompt"}),
    )
    .await;
    call_ok(
        &mut socket,
        9,
        "prompt.history.add",
        json!({"text": "second prompt"}),
    )
    .await;
    let history = call_ok(&mut socket, 10, "prompt.history.list", json!({})).await;
    assert_eq!(
        history,
        json!({"entries": ["second prompt", "first prompt"]})
    );
    let unknown = call_error(
        &mut socket,
        11,
        "prompt.history.list",
        json!({"profile": "other"}),
    )
    .await;
    assert_eq!(unknown["code"], 4001);

    let shown = delta::notifications::notification_show_event(
        "notice-1",
        "build failed",
        "error",
        "sticky",
        Some("k1"),
        None,
        None,
    );
    assert_eq!(shown["method"], "event");
    assert_eq!(shown["params"]["type"], "notification.show");
    assert_eq!(shown["params"]["payload"]["text"], "build failed");
    let cleared = delta::notifications::notification_clear_event("k1", Some("session"));
    assert_eq!(cleared["params"]["type"], "notification.clear");
    assert_eq!(cleared["params"]["payload"]["scope"], "session");
}

#[tokio::test]
async fn supervision_restart_guard_and_lock_reporting() {
    assert_eq!(delta::supervision::GATEWAY_SERVICE_RESTART_EXIT_CODE, 75);
    assert_eq!(delta::supervision::GATEWAY_FATAL_CONFIG_EXIT_CODE, 78);
    let mut env = BTreeMap::new();
    assert_eq!(delta::supervision::detect_supervisor(&env), "manual");
    env.insert("INVOCATION_ID".to_owned(), "abc".to_owned());
    assert_eq!(delta::supervision::detect_supervisor(&env), "systemd");
    let mut env = BTreeMap::new();
    env.insert(
        "HERMES_LAUNCHD_LABEL".to_owned(),
        "ai.hermes.gateway".to_owned(),
    );
    assert_eq!(delta::supervision::detect_supervisor(&env), "launchd");
    assert_eq!(
        delta::supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.gateway")
    );
    env.insert(
        "XPC_SERVICE_NAME".to_owned(),
        "application.com.example".to_owned(),
    );
    assert_eq!(
        delta::supervision::launchd_job_label(&env).as_deref(),
        Some("ai.hermes.gateway")
    );
    let mut env = BTreeMap::new();
    env.insert("HERMES_DESKTOP_MANAGED".to_owned(), "1".to_owned());
    assert_eq!(delta::supervision::detect_supervisor(&env), "desktop");
    let mut env = BTreeMap::new();
    env.insert(
        "HERMES_GATEWAY_EXTERNAL_SUPERVISOR".to_owned(),
        "true".to_owned(),
    );
    assert_eq!(delta::supervision::detect_supervisor(&env), "external");
    assert_eq!(
        delta::supervision::parse_launchd_exit_timeout("  exit timeout = 45\n"),
        Some(45.0)
    );

    let root = std::env::temp_dir().join(format!(
        "hermes-rs-restart-loop-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    assert!(!delta::restart_loop::check_and_record(
        &root, 3, 60.0, 1000.0, 300.0
    ));
    assert!(!delta::restart_loop::check_and_record(
        &root, 3, 60.0, 1010.0, 300.0
    ));
    assert!(delta::restart_loop::check_and_record(
        &root, 3, 60.0, 1020.0, 300.0
    ));
    assert!(root.join("gateway/restart_loop.json").is_file());
    assert!(!delta::restart_loop::check_and_record(
        &root, 3, 60.0, 5000.0, 300.0
    ));
    delta::restart_loop::clear(&root);
    assert!(!root.join("gateway/restart_loop.json").exists());

    let lock_dir = root.join("gateway-locks");
    delta::lock_dir::reset_unusable_lock_dir_reports();
    assert!(!delta::lock_dir::unusable_lock_dir_reported(&lock_dir));
    assert!(
        delta::lock_dir::report_unusable_lock_dir(&lock_dir, "Permission denied")
            .contains("gateway-locks")
    );
    assert!(delta::lock_dir::unusable_lock_dir_reported(&lock_dir));
    delta::lock_dir::unusable_lock_dir_recovered(&lock_dir);
    assert!(!delta::lock_dir::unusable_lock_dir_reported(&lock_dir));
}

#[tokio::test]
async fn relay_voice_media_routing_and_pool_claim_helpers() {
    let secret = "a-strong-secret-for-tests-only-0123456789";
    let token = delta::relay::make_token("gw-1", secret, 300, 1_700_000_000);
    assert!(!token.contains('='));
    assert_eq!(
        delta::relay::verify_token(secret, &token, 1_700_000_100).as_deref(),
        Some("gw-1")
    );
    assert_eq!(
        delta::relay::verify_token(secret, &token, 1_700_000_400),
        None
    );
    assert_eq!(
        delta::relay::verify_token("wrong", &token, 1_700_000_100),
        None
    );
    assert_eq!(
        delta::relay::normalize_dial_url("https://relay.example.com/"),
        "wss://relay.example.com/relay"
    );
    assert_eq!(
        delta::relay::normalize_dial_url("ws://127.0.0.1:9999/relay"),
        "ws://127.0.0.1:9999/relay"
    );
    let descriptor = delta::relay::CapabilityDescriptor::from_json(
        r#"{"platform":"slack","label":"Slack","max_message_length":0,"markdown_dialect":"mrkdwn","len_unit":"utf16","supported_ops":["send","edit",""]}"#,
    );
    assert_eq!(descriptor.contract_version, 1);
    assert_eq!(descriptor.max_message_length, 4096);
    assert_eq!(descriptor.supported_ops, vec!["send", "edit"]);
    assert!(descriptor.supports_op("send"));
    assert!(!descriptor.supports_op("post"));
    let frame = delta::relay::encode_gateway_frame(&json!({"type": "hello", "protocol": 1}));
    assert!(frame.ends_with('\n'));
    assert_eq!(
        delta::relay::decode_frame(frame.trim()).unwrap()["type"],
        "hello"
    );

    assert!(delta::voice::wake_gate_active("auto", 2));
    assert!(!delta::voice::wake_gate_active("auto", 1));
    assert!(delta::voice::wake_gate_active("always", 1));
    let (accepted, text) = delta::voice::apply_wake_gate(
        "Hey Hermes, deploy the build",
        "auto",
        2,
        &["Hermes".to_owned()],
    );
    assert!(accepted);
    assert_eq!(text, "deploy the build");
    let (accepted, _) = delta::voice::apply_wake_gate("just chatting", "auto", 2, &[]);
    assert!(!accepted);

    let image = delta::media::normalize_image_part(
        &json!({"image_url": "https://example.com/a.png", "detail": " high "}),
    )
    .unwrap();
    assert_eq!(image["image_url"]["detail"], "high");
    assert!(delta::media::normalize_image_part(
        &json!({"image_url": "data:text/plain;base64,AAAA"})
    )
    .is_err());
    let audio = delta::media::normalize_audio_part(
        &json!({"input_audio": {"data": "QUJD", "format": "wav"}}),
    )
    .unwrap();
    assert_eq!(audio["type"], "input_audio");
    assert!(delta::media::normalize_audio_part(
        &json!({"audio_url": "data:audio/ogg;base64,QUJD"})
    )
    .is_err());
    assert!(delta::media::messages_carry_audio(&[
        json!({"role": "user", "content": [audio]})
    ]));

    let root = std::env::temp_dir().join(format!(
        "hermes-rs-routing-pool-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    let mut state = delta::routing::RoutingIndexState::default();
    state.bump_key_revision("telegram:1");
    state.mark_db_sync(true, 100.0);
    assert!(state.db_retry_due(100.0 + delta::routing::ROUTING_DB_RETRY_INTERVAL_S));
    let path = root.join("sessions.json");
    delta::routing::save_routing_state(&path, &state).unwrap();
    let loaded = delta::routing::load_routing_state(&path).unwrap();
    assert_eq!(loaded.routing_generation, state.routing_generation);
    assert_eq!(loaded.key_revisions.get("telegram:1"), Some(&1));

    assert_eq!(
        delta::pool_claim::claim_response(&root, None, None, b"{}").status,
        404
    );
    let env_secret = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        delta::pool_claim::claim_response(&root, Some(env_secret), Some("Bearer wrong"), b"{}")
            .status,
        401
    );
    assert_eq!(
        delta::pool_claim::claim_response(
            &root,
            Some(env_secret),
            Some(&format!("Bearer {env_secret}")),
            b"{bad"
        )
        .status,
        422
    );
    let ok = delta::pool_claim::claim_response(
        &root,
        Some(env_secret),
        Some(&format!("Bearer {env_secret}")),
        br#"{"env":{"OPENAI_API_KEY":"sk-test"},"soul":"Claimed soul."}"#,
    );
    assert_eq!(ok.status, 200, "{:?}", ok.body);
    assert_eq!(ok.body, json!({"ok": true}));
    assert!(root.join(".pool_claim_started").is_file());
    assert!(root.join(".pool_claimed").is_file());
    assert!(fs::read_to_string(root.join("SOUL.md"))
        .unwrap()
        .contains("Claimed soul."));
    assert!(fs::read_to_string(root.join(".env"))
        .unwrap()
        .contains("OPENAI_API_KEY=sk-test"));
    let again = delta::pool_claim::claim_response(
        &root,
        Some(env_secret),
        Some(&format!("Bearer {env_secret}")),
        b"{}",
    );
    assert_eq!(again.status, 404);
}

#[tokio::test]
async fn bot_relay_surfaces_and_multi_gateway_isolation() {
    let first = Harness::start().await;
    let second = Harness::start().await;
    let mut socket = connect_ready(&first).await;

    let synced = call_ok(
        &mut socket,
        1,
        "bot_relay.roster.sync",
        json!({"agents": [
            {"profile": "alpha", "handle": "alpha", "connection_id": "conn-a"},
            {"profile": "bad name", "handle": "bad", "connection_id": "conn-b"},
            "not-a-row"
        ]}),
    )
    .await;
    assert_eq!(synced, json!({"count": 1}));

    let drained = call_ok(&mut socket, 2, "bot_relay.outbox.drain", json!({})).await;
    assert_eq!(drained, json!({"envelopes": []}));

    let missing_id = call_error(&mut socket, 3, "bot_relay.reply", json!({})).await;
    assert_eq!(missing_id["code"], 4093);
    let missing_envelope = call_error(
        &mut socket,
        4,
        "bot_relay.reply",
        json!({"id": "env-missing", "reply": "hi"}),
    )
    .await;
    assert_eq!(missing_envelope["code"], 4094);

    let unknown_profile = call_error(
        &mut socket,
        5,
        "bot_relay.deliver",
        json!({"id": "env-1", "profile": "work", "message": "hi"}),
    )
    .await;
    assert_eq!(unknown_profile["code"], 4092);

    // Cross-gateway isolation: a ticket minted on the first gateway never opens the second.
    let ticket = first.ticket();
    let mut cross = format!("ws://{}/api/ws", second.address)
        .into_client_request()
        .unwrap();
    cross.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    assert!(
        connect_async(cross).await.is_err(),
        "cross-gateway ticket accepted"
    );

    // A profile created on the first gateway is not visible on the second.
    call_ok(
        &mut socket,
        6,
        "profiles.create",
        json!({"name": "isolated"}),
    )
    .await;
    let mut second_socket = connect_ready(&second).await;
    let second_profiles = call_ok(&mut second_socket, 7, "profiles.list", json!({})).await;
    assert_eq!(second_profiles["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(second_profiles["profiles"][0]["name"], "default");
    assert_ne!(first.root, second.root);
}

#[tokio::test]
async fn cloned_profiles_serve_scoped_sessions_and_durable_listing() {
    let harness = Harness::start().await;
    fs::write(
        harness.root.join("config.yaml"),
        "model:\n  provider: custom\n  default: copied-model\n",
    )
    .unwrap();
    fs::write(harness.root.join("SOUL.md"), "Source profile soul\n").unwrap();
    let mut socket = connect_ready(&harness).await;

    let created = call_ok(
        &mut socket,
        1,
        "profiles.create",
        json!({"name": "copy", "clone_from": "default", "description": "Cloned agent"}),
    )
    .await;
    assert_eq!(created["ok"], true);
    assert_eq!(created["mirrored"], true);
    assert!(
        created["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.is_empty()),
        "{created}"
    );
    let copy_path = PathBuf::from(created["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(copy_path.join("SOUL.md")).unwrap(),
        "Source profile soul\n"
    );
    assert!(fs::read_to_string(copy_path.join("config.yaml"))
        .unwrap()
        .contains("copied-model"));

    // A non-default profile may use profiles.list and session.* on the same gateway process.
    let listed = call_ok(&mut socket, 2, "profiles.list", json!({"profile": "copy"})).await;
    let rows = listed["profiles"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "copy"), "{listed}");
    assert!(
        rows.iter()
            .any(|row| row["name"] == "default" && row["is_default"] == true),
        "{listed}"
    );

    let session = call_ok(
        &mut socket,
        3,
        "session.create",
        json!({"profile": "copy", "source": "gui", "title": "Copy chat"}),
    )
    .await;
    let stored_id = session["stored_session_id"].as_str().unwrap().to_owned();
    let stored = call_ok(
        &mut socket,
        4,
        "session.list",
        json!({"profile": "copy", "scope": "stored", "limit": 10}),
    )
    .await;
    assert!(
        stored["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["session_id"] == stored_id),
        "{stored}"
    );

    // The live session belongs to the copy profile, not the default profile's listing.
    let copy_live = call_ok(
        &mut socket,
        5,
        "session.list",
        json!({"profile": "copy", "scope": "live"}),
    )
    .await;
    assert_eq!(copy_live["sessions"].as_array().unwrap().len(), 1);
    let default_live = call_ok(
        &mut socket,
        6,
        "session.list",
        json!({"profile": "default", "scope": "live"}),
    )
    .await;
    assert!(
        default_live["sessions"].as_array().unwrap().is_empty(),
        "{default_live}"
    );
}
