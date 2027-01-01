//! Desktop HTTP API route coverage for the newly wired `web_*.rs` modules.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_home(label: &str) -> (ProfileHome, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-web-api-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

fn config(home: &ProfileHome) -> WebServerConfig {
    let mut config = WebServerConfig::new(home.clone());
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    config
}

fn ok_message(response: &Value) -> String {
    assert_eq!(
        response["hermesIpc"], "error",
        "expected typed error: {response}"
    );
    response["message"].as_str().unwrap_or("").to_owned()
}

#[tokio::test]
async fn session_routes_honor_requested_profile_and_expose_unknown_profiles() {
    use hermes_agent_rs::persistence::SessionStore;
    let (home, root) = temp_home("profile-sessions");
    let murphy = home.for_name("murphy").expect("murphy profile");
    murphy.ensure().expect("murphy home");
    fs::create_dir_all(murphy.home.join("sessions")).expect("murphy sessions dir");
    let (default_id, murphy_id) = {
        let default_store = SessionStore::open(&home).expect("default store");
        let default_id = default_store
            .create_session("default", "test-model", Some("default session"))
            .expect("default session");
        default_store
            .append_message(&default_id, "user", "default needle message")
            .expect("default message");
        let murphy_store = SessionStore::open(&murphy).expect("murphy store");
        let murphy_id = murphy_store
            .create_session("murphy", "test-model", Some("murphy session"))
            .expect("murphy session");
        murphy_store
            .append_message(&murphy_id, "user", "murphy needle message")
            .expect("murphy message");
        fs::write(
            murphy.home.join("sessions-meta.json"),
            serde_json::to_string_pretty(&json!({
                murphy_id.clone(): { "source": "cron", "pinned": true }
            }))
            .unwrap(),
        )
        .expect("murphy meta");
        (default_id, murphy_id)
    };
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let murphy_list = api
        .request("GET", "/api/sessions?profile=murphy", None)
        .await
        .unwrap();
    assert_eq!(murphy_list["hermesIpc"], "ok", "{murphy_list}");
    let rows = murphy_list["value"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], murphy_id);
    assert_eq!(rows[0]["profile"], "murphy");
    assert_eq!(rows[0]["pinned"], true);

    let default_detail = api
        .request(
            "GET",
            &format!("/api/sessions/{default_id}?profile=murphy"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(default_detail["hermesIpc"], "not-found", "{default_detail}");
    let murphy_detail = api
        .request(
            "GET",
            &format!("/api/sessions/{murphy_id}?profile=murphy"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(murphy_detail["hermesIpc"], "ok", "{murphy_detail}");
    assert_eq!(murphy_detail["value"]["id"], murphy_id);
    assert_eq!(murphy_detail["value"]["pinned"], true);

    let murphy_status = api
        .request("GET", "/api/status?profile=murphy", None)
        .await
        .unwrap();
    assert_eq!(murphy_status["hermesIpc"], "ok", "{murphy_status}");
    assert_eq!(murphy_status["value"]["profile"], "murphy");
    let murphy_config = api
        .request("GET", "/api/config?profile=murphy", None)
        .await
        .unwrap();
    assert_eq!(murphy_config["hermesIpc"], "ok", "{murphy_config}");
    let missing_config = api
        .request("GET", "/api/config?profile=missing-profile", None)
        .await
        .unwrap();
    assert_eq!(missing_config["hermesIpc"], "not-found", "{missing_config}");

    let murphy_search = api
        .request("GET", "/api/sessions/search?q=needle&profile=murphy", None)
        .await
        .unwrap();
    assert_eq!(murphy_search["hermesIpc"], "ok", "{murphy_search}");
    let hits = murphy_search["value"]["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{murphy_search}");
    assert_eq!(hits[0]["session_id"], murphy_id);

    let default_search = api
        .request("GET", "/api/sessions/search?q=needle&profile=default", None)
        .await
        .unwrap();
    let hits = default_search["value"]["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{default_search}");
    assert_eq!(hits[0]["session_id"], default_id);

    let sidebar_murphy = api
        .request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=murphy",
            None,
        )
        .await
        .unwrap();
    assert_eq!(sidebar_murphy["hermesIpc"], "ok", "{sidebar_murphy}");
    let recents = sidebar_murphy["value"]["recents"]["sessions"]
        .as_array()
        .unwrap();
    assert_eq!(recents.len(), 1, "{sidebar_murphy}");
    assert_eq!(recents[0]["id"], murphy_id);
    assert_eq!(recents[0]["pinned"], true);
    let cron = sidebar_murphy["value"]["cron"]["sessions"]
        .as_array()
        .unwrap();
    assert_eq!(cron.len(), 1, "{sidebar_murphy}");
    assert_eq!(cron[0]["id"], murphy_id);

    let sidebar_all = api
        .request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=all",
            None,
        )
        .await
        .unwrap();
    let recents = sidebar_all["value"]["recents"]["sessions"]
        .as_array()
        .unwrap();
    assert_eq!(recents.len(), 2, "{sidebar_all}");

    let missing_list = api
        .request("GET", "/api/sessions?profile=missing-profile", None)
        .await
        .unwrap();
    assert_eq!(missing_list["hermesIpc"], "not-found", "{missing_list}");
    let missing_detail = api
        .request(
            "GET",
            &format!("/api/sessions/{default_id}?profile=missing-profile"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(missing_detail["hermesIpc"], "not-found", "{missing_detail}");
    let missing_search = api
        .request(
            "GET",
            "/api/sessions/search?q=needle&profile=missing-profile",
            None,
        )
        .await
        .unwrap();
    assert_eq!(missing_search["hermesIpc"], "not-found", "{missing_search}");

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn gateway_connections_and_delegation_round_trip() {
    let (home, root) = temp_home("connections");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let initial = api
        .request("GET", "/api/gateway-connections", None)
        .await
        .unwrap();
    assert_eq!(initial["value"]["version"], 2);
    assert_eq!(initial["value"]["connections"][0]["id"], "local");

    let saved = api
        .request(
            "POST",
            "/api/gateway-connections",
            Some(&json!({
                "label": "Homelab",
                "kind": "remote",
                "url": "https://homelab.example",
                "token": "super-secret-token-123456",
            })),
        )
        .await
        .unwrap();
    assert_eq!(saved["value"]["ok"], true);
    assert_eq!(saved["value"]["connection"]["tokenSet"], true);
    assert_eq!(saved["value"]["connection"]["tokenPreview"], "...123456");
    assert!(!saved.to_string().contains("super-secret-token-123456"));

    let duplicate = api
        .request(
            "POST",
            "/api/gateway-connections",
            Some(&json!({"label": "homelab", "kind": "remote", "url": "https://x", "token": "t"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&duplicate).contains("already exists"));

    let routing = api
        .request("GET", "/api/delegation/routing", None)
        .await
        .unwrap();
    assert_eq!(routing["value"]["backends"][0]["name"], "default");
    assert_eq!(routing["value"]["configured"], "default");

    let bad_backend = api
        .request(
            "PUT",
            "/api/delegation/backend",
            Some(&json!({"backend": "other"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&bad_backend).contains("not available"));

    let stats = api.request("GET", "/api/system/stats", None).await.unwrap();
    assert_eq!(stats["value"]["psutil"], false);
    assert_eq!(stats["value"]["hermes_version"], env!("CARGO_PKG_VERSION"));

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn gateway_connection_test_probes_remote_http_and_missing_credentials() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("mock HTTP listener");
    let port = listener.local_addr().unwrap().port();
    let (request_tx, request_rx) = std::sync::mpsc::channel::<String>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let mut buffer = [0u8; 4096];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let text = String::from_utf8_lossy(&buffer[..read]).to_string();
        let _ = request_tx.send(text);
        let body = r#"{"version":"1.1.1","gateway_running":true,"gateway_state":"running"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
    });

    let (home, root) = temp_home("connection-test");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let local = api
        .request("POST", "/api/gateway-connections/local/test", None)
        .await
        .unwrap();
    assert_eq!(local["value"]["ok"], true);
    assert_eq!(local["value"]["version"], env!("CARGO_PKG_VERSION"));

    let saved = api
        .request(
            "POST",
            "/api/gateway-connections",
            Some(&json!({
                "label": "Homelab",
                "kind": "remote",
                "url": format!("http://127.0.0.1:{port}"),
                "token": "probe-token",
            })),
        )
        .await
        .unwrap();
    let id = saved["value"]["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tested = api
        .request("POST", &format!("/api/gateway-connections/{id}/test"), None)
        .await
        .unwrap();
    assert_eq!(tested["value"]["ok"], true);
    assert_eq!(tested["value"]["version"], "1.1.1");
    assert_eq!(tested["value"]["gatewayRunning"], true);
    let request = request_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(request.starts_with("GET /api/status HTTP/1.1"), "{request}");
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-hermes-session-token: probe-token"),
        "{request}"
    );
    server.join().unwrap();

    let no_token = api
        .request(
            "POST",
            "/api/gateway-connections",
            Some(&json!({
                "label": "No Token",
                "kind": "remote",
                "url": "http://127.0.0.1:9",
                "authMode": "oauth",
            })),
        )
        .await
        .unwrap();
    let no_token_id = no_token["value"]["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let missing = api
        .request(
            "POST",
            &format!("/api/gateway-connections/{no_token_id}/test"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(missing["hermesIpc"], "error");
    assert!(ok_message(&missing).contains("not signed in"), "{missing}");

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn operations_update_and_webapp_routes() {
    let (home, root) = temp_home("ops");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let unknown = api
        .request("GET", "/api/actions/does-not-exist/status", None)
        .await
        .unwrap();
    assert_eq!(unknown["hermesIpc"], "not-found");

    let check = api
        .request("GET", "/api/hermes/update/check", None)
        .await
        .unwrap();
    assert_eq!(check["value"]["update_available"], false);
    assert_eq!(check["value"]["channel_selectable"], false);

    let bad_channel = api
        .request(
            "POST",
            "/api/hermes/update/channel",
            Some(&json!({"channel": "beta"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&bad_channel).contains("Update channel must be stable, canary, or main."));

    let cancel = api
        .request("POST", "/api/hermes/update/cancel", None)
        .await
        .unwrap();
    assert!(ok_message(&cancel).contains("No running update to force-stop."));

    let active = api
        .request("GET", "/api/hermes/update/active-work", None)
        .await
        .unwrap();
    assert_eq!(active["value"]["count"], 0);

    let ticket = api
        .request("POST", "/api/webapp/window-ticket", None)
        .await
        .unwrap();
    assert!(ticket["value"]["ticket"]
        .as_str()
        .unwrap()
        .starts_with("window."));

    let socket = api
        .request("POST", "/api/webapp/socket-ticket?socket=gateway", None)
        .await
        .unwrap();
    assert_eq!(socket["value"]["ttl_seconds"], 30);

    let invalid_exp = api
        .request(
            "POST",
            "/api/webapp/experiments/evaluate",
            Some(&json!({"experiments": "nope"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&invalid_exp).contains("Invalid experiments"));

    let start = api
        .request(
            "POST",
            "/api/webapp-access/start",
            Some(&json!({"mode": "lan"})),
        )
        .await
        .unwrap();
    assert_eq!(start["value"]["enabled"], true);
    assert_eq!(start["value"]["mode"], "lan");

    let status = api
        .request("GET", "/api/webapp-access/status", None)
        .await
        .unwrap();
    assert_eq!(status["value"]["enabled"], true);

    let stop = api
        .request("POST", "/api/webapp-access/stop", None)
        .await
        .unwrap();
    assert_eq!(stop["value"]["enabled"], false);

    let ws = api
        .request("GET", "/api/host-terminal", None)
        .await
        .unwrap();
    assert!(ok_message(&ws).contains("426"));

    let hooks = api.request("GET", "/api/ops/hooks", None).await.unwrap();
    assert_eq!(hooks["value"]["hooks"], json!([]));
    assert_eq!(hooks["value"]["valid_events"].as_array().unwrap().len(), 52);

    let bad_event = api
        .request(
            "POST",
            "/api/ops/hooks",
            Some(&json!({"event": "nope", "command": "/bin/true"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&bad_event).contains("Unknown event 'nope'"));

    let created_hook = api
        .request(
            "POST",
            "/api/ops/hooks",
            Some(&json!({"event": "pre_tool_call", "command": "/bin/true", "timeout": 5})),
        )
        .await
        .unwrap();
    assert_eq!(created_hook["value"]["ok"], true);
    assert_eq!(created_hook["value"]["approved"], false);

    let hooks = api.request("GET", "/api/ops/hooks", None).await.unwrap();
    assert_eq!(hooks["value"]["hooks"][0]["event"], "pre_tool_call");
    assert_eq!(hooks["value"]["hooks"][0]["timeout"], 5);

    let deleted_hook = api
        .request(
            "DELETE",
            "/api/ops/hooks",
            Some(&json!({"event": "pre_tool_call", "command": "/bin/true"})),
        )
        .await
        .unwrap();
    assert_eq!(deleted_hook["value"]["ok"], true);

    let missing_hook = api
        .request(
            "DELETE",
            "/api/ops/hooks",
            Some(&json!({"event": "pre_tool_call", "command": "/bin/true"})),
        )
        .await
        .unwrap();
    assert_eq!(missing_hook["hermesIpc"], "not-found");

    let no_file = api
        .request(
            "POST",
            "/api/ops/import-upload",
            Some(&json!({"force": true})),
        )
        .await
        .unwrap();
    assert!(ok_message(&no_file).contains("Missing archive file"));

    let profiles = api
        .request("GET", "/api/ops/transfer/profiles", None)
        .await
        .unwrap();
    assert_eq!(profiles["value"]["names"], json!(["default"]));

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn local_models_audio_files_and_cloud_shapes() {
    let (home, root) = temp_home("local");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let status = api
        .request("GET", "/api/local-models/status", None)
        .await
        .unwrap();
    assert_eq!(status["value"]["server_running"], false);
    assert_eq!(status["value"]["models"], json!([]));

    let hardware = api
        .request("GET", "/api/local-models/hardware", None)
        .await
        .unwrap();
    assert_eq!(hardware["value"]["uma"], false);

    let server = api
        .request(
            "POST",
            "/api/local-models/server",
            Some(&json!({"action": "bogus"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&server).contains("action must be 'stop' or 'start'"));

    let eject = api
        .request("POST", "/api/local-models/eject", None)
        .await
        .unwrap();
    assert!(ok_message(&eject).contains("local server is not running"));

    let voice = api
        .request("GET", "/api/audio/voice-config", None)
        .await
        .unwrap();
    assert_eq!(voice["value"]["ok"], true);

    let empty_speak = api
        .request("POST", "/api/audio/speak", Some(&json!({"text": "  "})))
        .await
        .unwrap();
    assert!(ok_message(&empty_speak).contains("Text is required"));

    let legacy_ws = api
        .request("GET", "/api/audio/speak-stream", None)
        .await
        .unwrap();
    assert!(ok_message(&legacy_ws).contains("426"));

    let me = api.request("GET", "/api/auth/me", None).await.unwrap();
    assert_eq!(me["value"]["user_id"], "local");
    assert_eq!(me["value"]["provider"], "loopback");

    let workspaces = api
        .request("GET", "/api/chat/workspaces", None)
        .await
        .unwrap();
    assert_eq!(workspaces["value"]["projects"], json!([]));

    let created = api
        .request(
            "POST",
            "/api/files/mkdir",
            Some(&json!({"path": "sub/dir"})),
        )
        .await
        .unwrap();
    assert_eq!(created["value"]["ok"], true);
    assert!(home.home.join("files/sub/dir").is_dir());

    let escape = api
        .request(
            "POST",
            "/api/files/mkdir",
            Some(&json!({"path": "../outside"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&escape).contains("outside"));

    let handoff = api
        .request("GET", "/api/providers/oauth/nous/handoff", None)
        .await
        .unwrap();
    let handoff_text = handoff.to_string();
    assert!(
        handoff_text.contains("Hermex Router") || handoff_text.contains("removed"),
        "{handoff_text}"
    );

    let machines = api
        .request("GET", "/api/cloud/machines", None)
        .await
        .unwrap();
    assert_ne!(machines["hermesIpc"], "not-found");
    assert_eq!(machines["value"]["accounts"], json!([]));
    assert_eq!(machines["value"]["comingSoon"], true);
    let cloud_agents = api.request("GET", "/api/cloud/agents", None).await.unwrap();
    assert_eq!(cloud_agents["value"]["agents"], json!([]));
    assert_eq!(cloud_agents["value"]["comingSoon"], true);
    assert_eq!(cloud_agents["value"]["routerName"], "Hermex Router");

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn implemented_gap_families_return_real_state_and_typed_unavailable() {
    let (home, root) = temp_home("gap-families");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let speak = api
        .request("POST", "/api/audio/speak", Some(&json!({"text": "hello"})))
        .await
        .unwrap();
    assert!(ok_message(&speak).contains("No text-to-speech provider is configured"));

    let voices = api
        .request("GET", "/api/audio/elevenlabs/voices", None)
        .await
        .unwrap();
    assert_eq!(voices["value"]["available"], false);
    assert_eq!(voices["value"]["voices"], json!([]));

    let transcribe = api
        .request(
            "POST",
            "/api/audio/transcribe",
            Some(&json!({"data_url": "data:audio/wav;base64,AAAA"})),
        )
        .await
        .unwrap();
    assert!(ok_message(&transcribe).contains("No speech-to-text provider"));

    let doctor = api
        .request("POST", "/api/ops/doctor", Some(&json!({})))
        .await
        .unwrap();
    assert_eq!(doctor["value"]["ok"], true);
    assert_eq!(doctor["value"]["completed"], true);
    assert!(home.home.join("logs/doctor.result").exists());

    let security = api
        .request("POST", "/api/ops/security-audit", Some(&json!({})))
        .await
        .unwrap();
    assert_eq!(
        security["value"]["report"]["schema"],
        "hermes-rs/security-audit@1"
    );

    let prompt = api
        .request("POST", "/api/ops/prompt-size", Some(&json!({})))
        .await
        .unwrap();
    assert!(prompt["value"]["system_prompt"]["bytes"].as_u64().unwrap() > 0);
    assert!(prompt["value"]["tools"]["count"].as_u64().unwrap() > 0);

    let packed = api
        .request("POST", "/api/ops/transfer/pack", Some(&json!({})))
        .await
        .unwrap();
    assert_eq!(packed["value"]["status"], "ready");
    let archive = packed["value"]["archive"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&archive).is_file());
    let packed_status = api
        .request("GET", "/api/ops/transfer/profiles/status", None)
        .await
        .unwrap();
    assert_eq!(packed_status["value"]["status"], "ready");
    let discarded = api
        .request("POST", "/api/ops/transfer/pack/discard", Some(&json!({})))
        .await
        .unwrap();
    assert_eq!(discarded["value"]["ok"], true);
    assert_eq!(discarded["value"]["discarded"], true);
    assert!(!std::path::Path::new(&archive).exists());
    let undo = api
        .request("POST", "/api/ops/transfer/profiles/undo", Some(&json!({})))
        .await
        .unwrap();
    assert!(ok_message(&undo).contains("No pending transfer changes"));

    let created = api
        .request(
            "POST",
            "/api/mcp/servers",
            Some(&json!({"name": "local-stdio", "command": "echo"})),
        )
        .await
        .unwrap();
    assert_eq!(created["value"]["name"], "local-stdio");
    let probe = api
        .request(
            "POST",
            "/api/mcp/servers/local-stdio/test",
            Some(&json!({})),
        )
        .await
        .unwrap();
    assert_eq!(probe["value"]["ok"], false);
    assert!(probe["value"]["tools"].as_array().unwrap().is_empty());
    assert!(probe["value"]["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty()));
    let toolsets = api
        .request("GET", "/api/tools/toolsets", None)
        .await
        .unwrap();
    let rows = toolsets["value"].as_array().unwrap();
    assert!(rows
        .iter()
        .any(|row| row["name"] == "web" && row["enabled"] == true));
    assert!(rows.iter().any(|row| row["name"] == "terminal"));
    let mcp_row = rows
        .iter()
        .find(|row| row["name"] == "mcp-local-stdio")
        .expect("configured MCP server is a default toolset row");
    assert_eq!(mcp_row["enabled"], true);
    assert!(mcp_row["description"]
        .as_str()
        .unwrap()
        .contains("tools/mcp/"));
    let disabled = api
        .request(
            "PUT",
            "/api/tools/toolsets/mcp-local-stdio",
            Some(&json!({"enabled": false})),
        )
        .await
        .unwrap();
    assert_eq!(disabled["value"]["ok"], true);
    assert_eq!(disabled["value"]["enabled"], false);
    let enabled = api
        .request(
            "PUT",
            "/api/tools/toolsets/mcp-local-stdio",
            Some(&json!({"enabled": true})),
        )
        .await
        .unwrap();
    assert_eq!(enabled["value"]["ok"], true);
    assert_eq!(enabled["value"]["enabled"], true);
    let web = api
        .request("GET", "/api/tools/toolsets/web", None)
        .await
        .unwrap();
    assert_eq!(web["value"]["name"], "web");
    assert!(web["value"]["description"]
        .as_str()
        .unwrap()
        .contains("web_search"));
    let bad_callback = api
        .request("GET", "/api/mcp/oauth/callback?state=missing", None)
        .await
        .unwrap();
    assert!(ok_message(&bad_callback).contains("Invalid OAuth callback state"));

    let relay = api
        .request("GET", "/api/messaging/relay", None)
        .await
        .unwrap();
    assert_eq!(relay["value"]["enabled"], false);
    assert_eq!(relay["value"]["platforms"].as_array().unwrap().len(), 3);
    let first = api
        .request("GET", "/api/messaging/platforms/signature", None)
        .await
        .unwrap();
    let second = api
        .request("GET", "/api/messaging/platforms/signature", None)
        .await
        .unwrap();
    assert_eq!(first["value"]["signature"], second["value"]["signature"]);

    let computer = api
        .request("GET", "/api/tools/computer-use/status", None)
        .await
        .unwrap();
    assert_eq!(computer["value"]["available"], false);
    assert_eq!(computer["value"]["enabled"], false);
    let grant = api
        .request(
            "POST",
            "/api/tools/computer-use/permissions/grant",
            Some(&json!({})),
        )
        .await
        .unwrap();
    assert!(ok_message(&grant).contains("desktop app"));

    let models = api
        .request(
            "GET",
            "/api/tools/toolsets/custom/models?provider=openrouter",
            None,
        )
        .await
        .unwrap();
    assert_eq!(models["value"]["provider"], "openrouter");
    assert_eq!(models["value"]["has_models"], false);
    let missing_key = api
        .request(
            "POST",
            "/api/tools/toolsets/custom/post-setup",
            Some(&json!({})),
        )
        .await
        .unwrap();
    assert!(ok_message(&missing_key).contains("key is required"));
    let no_hook = api
        .request(
            "POST",
            "/api/tools/toolsets/custom/post-setup",
            Some(&json!({"key": "install"})),
        )
        .await
        .unwrap();
    assert_eq!(no_hook["hermesIpc"], "not-found");

    let memory_start = api
        .request(
            "POST",
            "/api/memory/providers/builtin/oauth/start",
            Some(&json!({})),
        )
        .await
        .unwrap();
    assert_eq!(memory_start["hermesIpc"], "not-found");
    let memory_status = api
        .request("GET", "/api/memory/providers/builtin/oauth/status", None)
        .await
        .unwrap();
    assert_eq!(memory_status["hermesIpc"], "not-found");

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn skills_cron_existing_routes_still_resolve() {
    let (home, root) = temp_home("existing");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let sessions = api.request("GET", "/api/sessions", None).await.unwrap();
    assert_eq!(sessions["value"]["sessions"], json!([]));
    let cron = api.request("GET", "/api/cron/jobs", None).await.unwrap();
    assert_eq!(cron["value"], json!([]));
    let toolsets = api
        .request("GET", "/api/tools/toolsets", None)
        .await
        .unwrap();
    let rows = toolsets["value"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().any(|row| row["name"] == "web"));
    assert!(rows.iter().any(|row| row["name"] == "terminal"));
    assert!(!rows.iter().any(|row| row["name"] == "mcp-missing"));
    let skills = api.request("GET", "/api/skills", None).await.unwrap();
    assert_eq!(skills["value"], json!([]));

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn custom_endpoint_persists_into_providers_model_options_and_activation() {
    let (home, root) = temp_home("custom-endpoints");
    fs::write(
        root.join("config.yaml"),
        "model:\n  provider: openai-codex\n  default: gpt-6-luna\nproviders: {}\n",
    )
    .unwrap();
    fs::write(
        root.join(".env"),
        "CUSTOM_ENDPOINT_DEPLOY_API_KEY=sk-legacy-deploy\n",
    )
    .unwrap();
    fs::write(
        root.join("custom-endpoints.json"),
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

    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    // A legacy sidecar endpoint is visible in the picker before any migration write.
    let options = api
        .request("GET", "/api/model/options", None)
        .await
        .unwrap();
    let providers = options["value"]["providers"].as_array().unwrap();
    let deploy_row = providers
        .iter()
        .find(|row| row["slug"] == "deploy")
        .expect("legacy custom endpoint must appear in model options");
    assert_eq!(deploy_row["is_current"], false);
    assert_eq!(deploy_row["is_remote"], true);
    assert_eq!(deploy_row["endpoint_scope"], "remote");
    assert_eq!(deploy_row["base_url"], "https://api.deploy.test/v1");
    assert_eq!(deploy_row["models"].as_array().unwrap().len(), 3);

    let failed_probe = api
        .request(
            "POST",
            "/api/providers/custom-endpoints/validate",
            Some(&json!({
                "name": "Local dead",
                "base_url": "http://127.0.0.1:1/v1",
                "discover_models": true
            })),
        )
        .await
        .unwrap();
    assert_eq!(failed_probe["value"]["reachable"], false, "{failed_probe}");
    let probe_log = fs::read_to_string(root.join("desktop-bridge.log"))
        .expect("failed endpoint probe must be logged locally");
    let probe_entry: serde_json::Value = probe_log
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|line: &serde_json::Value| line["kind"] == "provider-endpoint-error")
        .expect("provider-endpoint-error log line");
    assert_eq!(probe_entry["provider_scope"], "local");
    assert_eq!(probe_entry["base_url"], "http://127.0.0.1:1/v1");
    assert!(probe_entry["detail"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));

    let saved = api
        .request(
            "POST",
            "/api/providers/custom-endpoints",
            Some(&json!({
                "name": "Acme",
                "base_url": "https://api.acme.test/v1/",
                "model": "acme/model-1",
                "api_key": "sk-acme-secret",
                "api_mode": "chat_completions",
                "discover_models": true,
                "make_default": true,
                "models": ["acme/model-1", "acme/model-2"],
                "model_details": [
                    {"id": "acme/model-1", "label": "acme/model-1", "context_length": 32768},
                    {"id": "acme/model-2", "label": "acme/model-2", "context_length": null}
                ]
            })),
        )
        .await
        .unwrap();
    assert_eq!(saved["value"]["ok"], true, "{saved}");
    assert_eq!(saved["value"]["id"], "acme");
    let endpoints = saved["value"]["endpoints"].as_array().unwrap();
    let acme = endpoints
        .iter()
        .find(|entry| entry["id"] == "acme")
        .expect("saved endpoint returned");
    assert_eq!(acme["is_current"], true);
    assert_eq!(acme["has_api_key"], true);
    assert_eq!(acme["is_remote"], true);
    assert_eq!(acme["endpoint_scope"], "remote");
    assert_eq!(acme["models"], json!(["acme/model-1", "acme/model-2"]));
    assert_eq!(acme["context_length"], 32768);

    let config_text = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config_text.contains("providers:"), "{config_text}");
    assert!(config_text.contains("acme:"), "{config_text}");
    assert!(!config_text.contains("sk-acme-secret"), "{config_text}");
    assert!(
        config_text.contains("key_env: CUSTOM_ENDPOINT_ACME_API_KEY"),
        "{config_text}"
    );
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(config_value["model"]["provider"].as_str(), Some("acme"));
    assert_eq!(
        config_value["model"]["default"].as_str(),
        Some("acme/model-1")
    );
    assert_eq!(
        config_value["model"]["base_url"].as_str(),
        Some("https://api.acme.test/v1")
    );
    assert_eq!(
        config_value["providers"]["acme"]["base_url"].as_str(),
        Some("https://api.acme.test/v1")
    );
    let env_text = fs::read_to_string(root.join(".env")).unwrap();
    assert!(
        env_text.contains("CUSTOM_ENDPOINT_ACME_API_KEY=sk-acme-secret"),
        "{env_text}"
    );

    let options = api
        .request("GET", "/api/model/options", None)
        .await
        .unwrap();
    assert_eq!(options["value"]["provider"], "acme");
    assert_eq!(options["value"]["model"], "acme/model-1");
    let providers = options["value"]["providers"].as_array().unwrap();
    let acme_row = providers
        .iter()
        .find(|row| row["slug"] == "acme")
        .expect("saved endpoint must be selectable");
    assert_eq!(acme_row["is_current"], true);
    assert_eq!(acme_row["is_remote"], true);
    assert_eq!(acme_row["endpoint_scope"], "remote");
    assert_eq!(acme_row["models"], json!(["acme/model-1", "acme/model-2"]));

    // Restart: a fresh server over the same home still lists the provider and model options.
    drop(api);
    drop(runtime);
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();
    let endpoints = api
        .request("GET", "/api/providers/custom-endpoints", None)
        .await
        .unwrap();
    assert!(
        endpoints["value"]["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == "acme" && entry["is_current"] == true),
        "{endpoints}"
    );
    let options = api
        .request("GET", "/api/model/options", None)
        .await
        .unwrap();
    assert_eq!(options["value"]["provider"], "acme");
    assert!(
        options["value"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"] == "acme" && row["is_current"] == true),
        "{options}"
    );
    let status = api.request("GET", "/api/status", None).await.unwrap();
    assert_eq!(status["value"]["provider_configured"], true);

    // Activating the legacy endpoint migrates it into providers.<id> and points model.* at it.
    let activated = api
        .request(
            "POST",
            "/api/providers/custom-endpoints/deploy/activate",
            None,
        )
        .await
        .unwrap();
    assert_eq!(activated["value"]["ok"], true, "{activated}");
    assert_eq!(activated["value"]["provider"], "deploy");
    assert_eq!(
        activated["value"]["model"],
        "deepseek-ai/deepseek-v4.1-flash-1214"
    );
    let config_text = fs::read_to_string(root.join("config.yaml")).unwrap();
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(config_value["model"]["provider"].as_str(), Some("deploy"));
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
        config_value["providers"]["deploy"]["name"].as_str(),
        Some("Deploy")
    );
    assert!(
        !root.join("custom-endpoints.json").exists(),
        "legacy sidecar entry should migrate out once activated"
    );
    let endpoints = api
        .request("GET", "/api/providers/custom-endpoints", None)
        .await
        .unwrap();
    let deploy_count = endpoints["value"]["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["id"] == "deploy")
        .count();
    assert_eq!(deploy_count, 1, "{endpoints}");
    let options = api
        .request("GET", "/api/model/options", None)
        .await
        .unwrap();
    assert_eq!(options["value"]["provider"], "deploy");
    assert!(
        options["value"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"] == "deploy" && row["is_current"] == true),
        "{options}"
    );

    // /api/model/set keeps a named custom endpoint's URL/key and cleans them when switching away.
    let set = api
        .request(
            "POST",
            "/api/model/set",
            Some(&json!({
                "provider": "deploy",
                "model": "zai-org/glm-5.3-flash",
                "scope": "main"
            })),
        )
        .await
        .unwrap();
    assert_eq!(set["value"]["ok"], true, "{set}");
    let config_text = fs::read_to_string(root.join("config.yaml")).unwrap();
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(config_value["model"]["provider"].as_str(), Some("deploy"));
    assert_eq!(
        config_value["model"]["default"].as_str(),
        Some("zai-org/glm-5.3-flash")
    );
    assert_eq!(
        config_value["model"]["base_url"].as_str(),
        Some("https://api.deploy.test/v1")
    );
    assert_eq!(
        config_value["model"]["key_env"].as_str(),
        Some("CUSTOM_ENDPOINT_DEPLOY_API_KEY")
    );
    let set = api
        .request(
            "POST",
            "/api/model/set",
            Some(&json!({"scope": "main", "provider": "openai-codex", "model": "gpt-6-luna"})),
        )
        .await
        .unwrap();
    assert_eq!(set["value"]["ok"], true, "{set}");
    let config_text = fs::read_to_string(root.join("config.yaml")).unwrap();
    let config_value: serde_yaml::Value = serde_yaml::from_str(&config_text).unwrap();
    assert_eq!(
        config_value["model"]["provider"].as_str(),
        Some("openai-codex")
    );
    assert!(config_value["model"].get("base_url").is_none());
    assert!(config_value["model"].get("key_env").is_none());

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn logs_route_reads_structured_log_and_diagnostics_bundle_redacts() {
    let (home, root) = temp_home("logging-routes");
    let logger = hermes_agent_rs::logging::init(&home.home).expect("init logger");
    logger.log(
        "web",
        hermes_agent_rs::logging::LogLevel::Error,
        "test event Authorization: Bearer sk-planted-route-token-123456",
        &[("api_key", json!("sk-other-planted-route-secret"))],
    );
    logger.flush();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: gpt-5.6-luna\n  provider: openai\nproviders:\n  openai:\n    api_key: sk-provider-planted-secret\nlogging:\n  level: DEBUG\n",
    )
    .expect("config");

    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let logs = api
        .request("GET", "/api/logs?lines=50", None)
        .await
        .unwrap();
    assert_eq!(logs["hermesIpc"], "ok", "{logs}");
    let lines = logs["value"]["lines"].as_array().unwrap();
    assert!(lines
        .iter()
        .any(|line| line.as_str().unwrap_or("").contains("test event")));
    for line in lines {
        let text = line.as_str().unwrap_or("");
        assert!(!text.contains("sk-planted-route-token-123456"), "{text}");
        assert!(!text.contains("sk-other-planted-route-secret"), "{text}");
    }
    assert!(logs["value"]["file"]
        .as_str()
        .unwrap()
        .ends_with("hermex.log"));

    let out = root.join("diag.zip");
    let export = api
        .request(
            "POST",
            "/api/diagnostics/export",
            Some(&json!({"path": out.to_string_lossy(), "frontend_version": "1.1.2-p4-rs"})),
        )
        .await
        .unwrap();
    assert_eq!(export["hermesIpc"], "ok", "{export}");
    assert_eq!(export["value"]["ok"], true);
    assert_eq!(export["value"]["path"], out.to_string_lossy().as_ref());
    let bytes = fs::read(&out).expect("bundle zip");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("PK\x03\x04"), "not a zip");
    assert!(text.contains("summary.json"), "missing summary");
    assert!(text.contains("logs/hermex.log"), "missing logs");
    assert!(text.contains("1.1.2-p4-rs"), "frontend version missing");
    for secret in [
        "sk-planted-route-token-123456",
        "sk-other-planted-route-secret",
        "sk-provider-planted-secret",
    ] {
        assert!(!text.contains(secret), "bundle leaked {secret}");
    }
    drop(runtime);
    hermes_agent_rs::logging::replace_global(None);
    let _ = fs::remove_dir_all(root);
}
