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
    assert_eq!(handoff["value"]["state"], "idle");

    let machines = api
        .request("GET", "/api/cloud/machines", None)
        .await
        .unwrap();
    assert_ne!(machines["hermesIpc"], "not-found");
    assert_eq!(machines["value"]["accounts"], json!([]));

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
    assert_eq!(toolsets["value"], json!([]));
    let skills = api.request("GET", "/api/skills", None).await.unwrap();
    assert_eq!(skills["value"], json!([]));

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}
