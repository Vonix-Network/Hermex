//! Differential integration coverage for the desktop gateway vault, credential lifecycle,
//! plugin listing, and voice/wake-word RPC surfaces.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayServer, GATEWAY_WS_PROTOCOL, GATEWAY_WS_TICKET_PREFIX,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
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
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Harness {
    address: std::net::SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    root: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl Harness {
    async fn start() -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-rs-vault-{}-{}",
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

    fn config_path(&self) -> PathBuf {
        self.root.join("config.yaml")
    }

    fn write_config(&self, text: &str) {
        fs::write(self.config_path(), text).unwrap();
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap();
        }
        let _ = fs::remove_dir_all(&self.root);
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

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }

    fn set(&mut self, key: &str, value: &str) {
        if !self.saved.iter().any(|(saved, _)| saved == key) {
            self.saved.push((key.to_owned(), std::env::var_os(key)));
        }
        std::env::set_var(key, value);
    }

    fn remove(&mut self, key: &str) {
        if !self.saved.iter().any(|(saved, _)| saved == key) {
            self.saved.push((key.to_owned(), std::env::var_os(key)));
        }
        std::env::remove_var(key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(&key, value),
                None => std::env::remove_var(&key),
            }
        }
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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

async fn connect(harness: &Harness) -> Socket {
    let mut request = format!("ws://{}/api/ws", harness.address)
        .into_client_request()
        .unwrap();
    let ticket = harness.ticket();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    let (mut socket, response) = connect_async(request).await.expect("handshake failed");
    assert_eq!(response.status(), 101);
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket
}

async fn call(socket: &mut Socket, id: i64, method: &str, params: Value) -> Value {
    let frame = Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap(),
    );
    socket.send(frame).await.unwrap();
    let response = next_json(socket).await;
    assert_eq!(response["id"], id, "unexpected response frame: {response}");
    response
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

fn assert_code(error: &Value, code: i64, contains: &str) {
    assert_eq!(error["code"], code, "unexpected error: {error}");
    let message = error["message"].as_str().unwrap_or("");
    assert!(
        message.contains(contains),
        "error message {message:?} did not contain {contains:?}"
    );
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn vault_crud_encryption_conflicts_sources_and_refusals() {
    let _serial = SERIAL.lock().await;
    let mut env = EnvGuard::new();
    env.remove("HERMES_IGNORE_USER_CONFIG");
    env.remove("HERMES_MANAGED");
    env.remove("HERMES_MANAGED_DIR");

    let harness = Harness::start().await;
    let mut socket = connect(&harness).await;

    let empty = call_ok(&mut socket, 1, "vault.list", json!({})).await;
    assert_eq!(empty["items"], json!([]));

    let missing = call_error(&mut socket, 2, "vault.add", json!({"kind": "login"})).await;
    assert_code(&missing, 5095, "secret payload is required");
    let bad_secret = call_error(
        &mut socket,
        3,
        "vault.add",
        json!({"kind": "login", "label": "Bad", "origin": "https://example.com", "secret": {"identifier_type": "email", "foo": "bar"}}),
    )
    .await;
    assert_code(
        &bad_secret,
        5095,
        "login items require identifier and password",
    );
    let no_origin = call_error(
        &mut socket,
        4,
        "vault.add",
        json!({"kind": "login", "label": "Bad", "secret": {"identifier": "a", "identifier_type": "email", "password": "p"}}),
    )
    .await;
    assert_code(&no_origin, 5095, "origin is required for login items");

    let added = call_ok(
        &mut socket,
        5,
        "vault.add",
        json!({
            "kind": "login",
            "label": "Example",
            "origin": "https://example.com/login?next=/",
            "secret": {
                "identifier": "alice@example.com",
                "identifier_type": "email",
                "password": "hunter2-secret",
                "otp_secret": "JBSWY3DPEHPK3PXP"
            }
        }),
    )
    .await;
    let id = added["id"].as_str().unwrap().to_owned();
    assert!(!id.is_empty());

    let listed = call_ok(&mut socket, 6, "vault.list", json!({})).await;
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["id"], id.as_str());
    assert_eq!(item["kind"], "login");
    assert_eq!(item["label"], "Example");
    assert_eq!(item["origin"], "https://example.com");
    assert_eq!(item["backend"], "local");
    assert_eq!(item["identifier"], "alice@example.com");
    assert_eq!(item["identifier_type"], "email");
    assert_eq!(item["has_otp"], true);
    assert_eq!(item["revision"], 0);
    assert!(item["created_at"].as_str().is_some_and(|v| !v.is_empty()));
    let listed_text = listed.to_string();
    assert!(!listed_text.contains("hunter2-secret"));
    assert!(!listed_text.contains("JBSWY3DPEHPK3PXP"));

    let vault_dir = harness.root.join("vault");
    let ciphertext = fs::read_to_string(vault_dir.join("vault.json.enc")).unwrap();
    assert!(!ciphertext.contains("hunter2-secret"));
    assert!(!ciphertext.contains("alice@example.com"));
    assert!(!ciphertext.trim().is_empty());
    assert!(vault_dir.join("vault.key").is_file());
    #[cfg(unix)]
    assert_eq!(mode(&vault_dir.join("vault.key")), 0o600);

    let stale = call_error(
        &mut socket,
        7,
        "vault.update",
        json!({"id": id, "expected_revision": 7, "label": "Stale"}),
    )
    .await;
    assert_code(&stale, 5195, "This item changed");

    let missing_id = call_error(&mut socket, 8, "vault.update", json!({})).await;
    assert_code(&missing_id, 5095, "id is required");
    let bad_secret_type = call_error(
        &mut socket,
        9,
        "vault.update",
        json!({"id": id, "secret": "not-an-object"}),
    )
    .await;
    assert_code(&bad_secret_type, 5095, "secret must be an object");

    let updated = call_ok(
        &mut socket,
        10,
        "vault.update",
        json!({
            "id": id,
            "expected_revision": 0,
            "label": "Example Updated",
            "origin": "https://accounts.example.com:8443/path?x=1",
            "secret": {
                "identifier": "bob@example.com",
                "identifier_type": "username",
                "password": "new-secret-value"
            }
        }),
    )
    .await;
    assert_eq!(updated["id"], id.as_str());
    let listed = call_ok(&mut socket, 11, "vault.list", json!({})).await;
    let item = &listed["items"][0];
    assert_eq!(item["label"], "Example Updated");
    assert_eq!(item["origin"], "https://accounts.example.com:8443");
    assert_eq!(item["identifier"], "bob@example.com");
    assert_eq!(item["identifier_type"], "username");
    assert_eq!(item["revision"], 1);
    assert_eq!(item["has_otp"], true);
    assert!(!listed.to_string().contains("new-secret-value"));

    let cleared = call_ok(
        &mut socket,
        10_1,
        "vault.update",
        json!({"id": id, "expected_revision": 1, "secret": {"otp_secret": ""}}),
    )
    .await;
    assert_eq!(cleared["id"], id.as_str());
    let listed = call_ok(&mut socket, 10_2, "vault.list", json!({})).await;
    let item = &listed["items"][0];
    assert_eq!(item["revision"], 2);
    assert!(item.get("has_otp").is_none());
    let ciphertext = fs::read_to_string(vault_dir.join("vault.json.enc")).unwrap();
    assert!(!ciphertext.contains("new-secret-value"));

    let fill_missing =
        call_error(&mut socket, 12, "vault.preview.fill", json!({"handle": id})).await;
    assert_code(&fill_missing, 5095, "handle and target are required");
    let fill = call_ok(
        &mut socket,
        13,
        "vault.preview.fill",
        json!({"handle": id, "target": {"selector": "#login"}}),
    )
    .await;
    assert_eq!(fill["success"], false);
    assert!(!fill.to_string().contains("new-secret-value"));
    let fill_unknown = call_error(
        &mut socket,
        14,
        "vault.preview.fill",
        json!({"handle": "missing-handle", "target": {"selector": "#login"}}),
    )
    .await;
    assert_code(&fill_unknown, 5095, "no saved login with this handle");

    let removed = call_ok(&mut socket, 15, "vault.remove", json!({"id": id})).await;
    assert_eq!(removed["removed"], true);
    let removed_again = call_ok(&mut socket, 16, "vault.remove", json!({"id": id})).await;
    assert_eq!(removed_again["removed"], false);
    let missing_remove = call_error(&mut socket, 17, "vault.remove", json!({})).await;
    assert_code(&missing_remove, 5095, "id is required");
    let locked = call_ok(&mut socket, 18, "vault.lock", json!({})).await;
    assert_eq!(locked["locked"], true);

    // Sources + source.set lifecycle.
    let sources = call_ok(&mut socket, 19, "vault.sources", json!({})).await;
    let rows = sources["sources"].as_array().unwrap();
    assert_eq!(rows[0]["name"], "local");
    assert_eq!(rows[0]["display_name"], "Hermes vault");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[0]["needs_unlock"], false);
    assert_eq!(rows[0]["unlocked"], true);
    assert_eq!(rows[0]["installed"], true);
    let op_row = rows
        .iter()
        .find(|row| row["name"] == "onepassword")
        .unwrap();
    assert_eq!(op_row["installed"], false);
    assert_eq!(op_row["enabled"], false);
    assert_eq!(op_row["needs_unlock"], true);
    assert_eq!(op_row["unlocked"], false);
    let bw_row = rows.iter().find(|row| row["name"] == "bitwarden").unwrap();
    assert_eq!(bw_row["installed"], false);

    let unknown_source = call_error(
        &mut socket,
        20,
        "vault.source.set",
        json!({"name": "unknown", "enabled": false}),
    )
    .await;
    assert_code(&unknown_source, 5095, "unknown vault source: unknown");

    // Fake `op` binary makes onepassword detected + enabled by default.
    let op_path = harness.root.join("bin").join("op");
    fs::create_dir_all(op_path.parent().unwrap()).unwrap();
    fs::write(&op_path, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&op_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    harness.write_config(&format!(
        "vault:\n  onepassword:\n    binary_path: {}\n",
        op_path.display()
    ));
    let sources = call_ok(&mut socket, 21, "vault.sources", json!({})).await;
    let op_row = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "onepassword")
        .unwrap()
        .clone();
    assert_eq!(op_row["installed"], true);
    assert_eq!(op_row["enabled"], true);

    // Unlock refusal paths.
    let unlock_unavailable = call_error(
        &mut socket,
        22,
        "vault.unlock",
        json!({"name": "bitwarden", "password": "secret"}),
    )
    .await;
    assert_code(
        &unlock_unavailable,
        5095,
        "bitwarden is not an enabled password manager",
    );
    let unlock_empty = call_error(
        &mut socket,
        23,
        "vault.unlock",
        json!({"name": "onepassword", "password": ""}),
    )
    .await;
    assert_code(&unlock_empty, 5095, "master password is required");
    let unlock_error = call_error(
        &mut socket,
        24,
        "vault.unlock",
        json!({"name": "onepassword", "password": "super-secret-password"}),
    )
    .await;
    assert_code(&unlock_error, 5095, "not available in this build");
    assert!(!unlock_error.to_string().contains("super-secret-password"));

    // Disable writes `enabled: false`; enable removes the key.
    let disabled = call_ok(
        &mut socket,
        25,
        "vault.source.set",
        json!({"name": "onepassword", "enabled": false}),
    )
    .await;
    assert_eq!(disabled, json!({"name": "onepassword", "enabled": false}));
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert_eq!(raw["vault"]["onepassword"]["enabled"], false);
    let sources = call_ok(&mut socket, 26, "vault.sources", json!({})).await;
    assert_eq!(
        sources["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "onepassword")
            .unwrap()["enabled"],
        false
    );

    // HERMES_IGNORE_USER_CONFIG refuses both enable and disable writes with the ConfigIgnoredError text.
    env.set("HERMES_IGNORE_USER_CONFIG", "1");
    let ignored = call_error(
        &mut socket,
        27,
        "vault.source.set",
        json!({"name": "onepassword", "enabled": false}),
    )
    .await;
    assert_code(
        &ignored,
        4001,
        "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): start Hermex without it to change settings",
    );
    let ignored_enable = call_error(
        &mut socket,
        27_1,
        "vault.source.set",
        json!({"name": "onepassword", "enabled": true}),
    )
    .await;
    assert_code(
        &ignored_enable,
        4001,
        "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): start Hermex without it to change settings",
    );
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert_eq!(raw["vault"]["onepassword"]["enabled"], false);
    env.remove("HERMES_IGNORE_USER_CONFIG");
    let enabled = call_ok(
        &mut socket,
        28,
        "vault.source.set",
        json!({"name": "onepassword", "enabled": true}),
    )
    .await;
    assert_eq!(enabled, json!({"name": "onepassword", "enabled": true}));
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert!(raw["vault"]["onepassword"].get("enabled").is_none());

    // Scalar `vault:` section is tolerated and coerced to a mapping on write.
    harness.write_config("vault: true\n");
    let enabled = call_ok(
        &mut socket,
        29,
        "vault.source.set",
        json!({"name": "bitwarden", "enabled": true}),
    )
    .await;
    assert_eq!(enabled["name"], "bitwarden");
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert!(raw["vault"].is_object());

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn model_save_key_disconnect_credentials_and_managed_refusals() {
    let _serial = SERIAL.lock().await;
    let mut env = EnvGuard::new();
    for key in [
        "HERMES_MANAGED",
        "HERMES_MANAGED_DIR",
        "HERMES_IGNORE_USER_CONFIG",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "OPENAI_API_KEY",
    ] {
        env.remove(key);
    }

    let harness = Harness::start().await;
    let mut socket = connect(&harness).await;
    harness.write_config(
        "model:\n  provider: anthropic\n  api_key: sk-ant-old\n  default: claude-fable-5-2\n",
    );
    let env_path = harness.root.join(".env");
    fs::write(&env_path, "ANTHROPIC_API_KEY=sk-ant-old\nOTHER=keep\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let auth_path = harness.root.join("auth.json");
    fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "providers": {"anthropic": {"access_token": "tok"}},
            "credential_pool": {"anthropic": [{"id": "cred-1", "source": "env:ANTHROPIC_API_KEY"}]},
            "active_provider": "anthropic",
            "suppressed_sources": {"anthropic": ["env:ANTHROPIC_API_KEY"]}
        }))
        .unwrap(),
    )
    .unwrap();

    let required = call_error(
        &mut socket,
        1,
        "model.save_key",
        json!({"slug": "anthropic"}),
    )
    .await;
    assert_code(&required, 4001, "slug and api_key are required");
    let unknown = call_error(
        &mut socket,
        2,
        "model.save_key",
        json!({"slug": "not-a-provider", "api_key": "k"}),
    )
    .await;
    assert_code(&unknown, 4002, "unknown provider: not-a-provider");
    let wrong_auth = call_error(
        &mut socket,
        3,
        "model.save_key",
        json!({"slug": "moa", "api_key": "k"}),
    )
    .await;
    assert_code(
        &wrong_auth,
        4003,
        "uses virtual auth — run `hermes model` to configure",
    );

    env.set("HERMES_MANAGED", "nixos");
    let managed = call_error(
        &mut socket,
        4,
        "model.save_key",
        json!({"slug": "anthropic", "api_key": "sk-ant-new"}),
    )
    .await;
    assert_code(
        &managed,
        4006,
        "managed install — credentials are read-only",
    );
    env.remove("HERMES_MANAGED");

    let saved = call_ok(
        &mut socket,
        5,
        "model.save_key",
        json!({"slug": "anthropic", "api_key": "sk-ant-new"}),
    )
    .await;
    let row = &saved["provider"];
    assert_eq!(row["slug"], "anthropic");
    assert_eq!(row["id"], "anthropic");
    assert_eq!(row["authenticated"], true);
    assert_eq!(row["is_current"], true);
    assert_eq!(row["auth_type"], "api_key");
    assert_eq!(row["key_env"], "ANTHROPIC_API_KEY");
    assert_eq!(row["is_user_defined"], false);
    assert_eq!(row["models"], json!(["claude-fable-5-2"]));
    assert_eq!(std::env::var("ANTHROPIC_API_KEY").unwrap(), "sk-ant-new");

    let dotenv = fs::read_to_string(&env_path).unwrap();
    assert!(dotenv.contains("ANTHROPIC_API_KEY=sk-ant-new"));
    assert!(!dotenv.contains("sk-ant-old"));
    assert!(dotenv.contains("OTHER=keep"));
    #[cfg(unix)]
    assert_eq!(mode(&env_path), 0o600);
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert_eq!(raw["model"]["api_key"], "sk-ant-new");
    let auth: Value = serde_json::from_str(&fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert!(auth.get("suppressed_sources").is_none());
    assert_eq!(auth["version"], 1);
    assert!(auth["updated_at"].as_str().is_some());
    assert!(auth["providers"]["anthropic"].is_object());
    #[cfg(unix)]
    assert_eq!(mode(&auth_path), 0o600);

    // Managed env key refuses writes with the exact administrator message.
    let managed_dir = harness.root.join("managed");
    fs::create_dir_all(&managed_dir).unwrap();
    fs::write(managed_dir.join(".env"), "ANTHROPIC_API_KEY=admin\n").unwrap();
    env.set("HERMES_MANAGED_DIR", managed_dir.to_str().unwrap());
    let refused = call_error(
        &mut socket,
        6,
        "model.save_key",
        json!({"slug": "anthropic", "api_key": "sk-ant-blocked"}),
    )
    .await;
    assert_code(&refused, 5034, "it is managed by your administrator");
    let message = refused["message"].as_str().unwrap();
    assert_eq!(
        message,
        format!(
            "Cannot set ANTHROPIC_API_KEY: it is managed by your administrator ({}) and cannot be changed.",
            managed_dir.join(".env").display()
        )
    );
    assert_eq!(
        fs::read_to_string(&env_path)
            .unwrap()
            .contains("sk-ant-blocked"),
        false
    );
    env.remove("HERMES_MANAGED_DIR");

    // Disconnect removes env + auth state and suppresses the env source.
    let disconnected = call_ok(
        &mut socket,
        7,
        "model.disconnect",
        json!({"slug": "anthropic"}),
    )
    .await;
    assert_eq!(
        disconnected,
        json!({"slug": "anthropic", "name": "Anthropic", "disconnected": true})
    );
    let dotenv = fs::read_to_string(&env_path).unwrap();
    assert!(!dotenv.contains("ANTHROPIC_API_KEY"));
    assert!(dotenv.contains("OTHER=keep"));
    assert!(std::env::var_os("ANTHROPIC_API_KEY").is_none());
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert!(raw["model"].get("api_key").is_none());
    assert_eq!(raw["model"]["provider"], "anthropic");
    let auth: Value = serde_json::from_str(&fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert!(auth["providers"].get("anthropic").is_none());
    assert!(auth["credential_pool"].get("anthropic").is_none());
    assert!(auth["active_provider"].is_null());
    let suppressed = auth["suppressed_sources"]["anthropic"].as_array().unwrap();
    assert!(suppressed
        .iter()
        .any(|entry| entry == "env:ANTHROPIC_API_KEY"));

    let again = call_error(
        &mut socket,
        8,
        "model.disconnect",
        json!({"slug": "anthropic"}),
    )
    .await;
    assert_code(&again, 4005, "no credentials found for anthropic");
    let missing_slug = call_error(&mut socket, 9, "model.disconnect", json!({})).await;
    assert_code(&missing_slug, 4001, "slug is required");

    // Disconnect refusal when the credential is managed.
    fs::write(&env_path, "ANTHROPIC_API_KEY=sk-ant-managed\n").unwrap();
    env.set("HERMES_MANAGED_DIR", managed_dir.to_str().unwrap());
    let refused = call_error(
        &mut socket,
        10,
        "model.disconnect",
        json!({"slug": "anthropic"}),
    )
    .await;
    assert_code(&refused, 5035, "it is managed by your administrator");
    env.remove("HERMES_MANAGED_DIR");

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn plugins_list_voice_and_wake_word_rpc_parity() {
    let _serial = SERIAL.lock().await;
    let mut env = EnvGuard::new();
    for key in [
        "HERMES_VOICE",
        "HERMES_VOICE_TTS",
        "HERMES_IGNORE_USER_CONFIG",
        "HERMES_MANAGED",
        "HERMES_MANAGED_DIR",
    ] {
        env.remove(key);
    }
    let harness = Harness::start().await;
    let mut socket = connect(&harness).await;

    // plugins.list: canonical gateway flat rows + user plugin enable precedence.
    let listed = call_ok(&mut socket, 1, "plugins.list", json!({})).await;
    assert_eq!(listed["toolsets"], json!([]));
    assert_eq!(listed["portable_mcp_servers"], json!([]));
    let plugins = listed["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["name"], "secure-input");
    assert_eq!(plugins[0]["key"], "secure-input");
    assert_eq!(plugins[0]["version"], "1.0.0");
    assert_eq!(plugins[0]["enabled"], false);
    assert_eq!(plugins[0]["tools"], 0);
    assert_eq!(plugins[0]["hooks"], 0);
    assert_eq!(plugins[0]["commands"], 0);
    assert_eq!(plugins[0]["error"], "");

    let user_plugin = harness.root.join("plugins").join("test-plugin");
    fs::create_dir_all(&user_plugin).unwrap();
    fs::write(
        user_plugin.join("plugin.yaml"),
        "name: test-plugin\nversion: \"1.2.3\"\nmanifest_version: 2\ndescription: \"Test plugin\"\nkind: standalone\ntransport: in_process\nentrypoint: __init__.py\ncapabilities: [tools.override]\nprovides_tools: []\n",
    )
    .unwrap();
    fs::write(user_plugin.join("__init__.py"), "").unwrap();
    let listed = call_ok(&mut socket, 2, "plugins.list", json!({})).await;
    assert_eq!(listed["plugins"].as_array().unwrap().len(), 2);
    let row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "test-plugin")
        .unwrap()
        .clone();
    assert_eq!(row["key"], "test-plugin");
    assert_eq!(row["version"], "1.2.3");
    assert_eq!(row["enabled"], false);

    harness.write_config("plugins:\n  enabled: [test-plugin]\n");
    let listed = call_ok(&mut socket, 3, "plugins.list", json!({})).await;
    let row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "test-plugin")
        .unwrap()
        .clone();
    assert_eq!(row["enabled"], true);

    harness.write_config("plugins:\n  enabled: [test-plugin]\n  disabled: [test-plugin]\n");
    let listed = call_ok(&mut socket, 4, "plugins.list", json!({})).await;
    let row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "test-plugin")
        .unwrap()
        .clone();
    assert_eq!(row["enabled"], false);
    harness.write_config("{}\n");

    // voice.toggle status / on / off / tts.
    let status = call_ok(&mut socket, 5, "voice.toggle", json!({"action": "status"})).await;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["tts"], false);
    assert_eq!(status["record_key"], "ctrl+b");
    assert_eq!(status["available"], false);
    assert_eq!(status["audio_available"], false);
    assert_eq!(status["stt_available"], false);
    assert!(status["details"].as_str().is_some_and(|v| !v.is_empty()));

    harness.write_config("voice:\n  auto_tts: true\n  stop_phrases: [halt]\n");
    let on = call_ok(&mut socket, 6, "voice.toggle", json!({"action": "on"})).await;
    assert_eq!(on["enabled"], true);
    assert_eq!(on["tts"], true);
    assert_eq!(on["stop_hint"], "Say \"halt\" to end the voice chat.");
    assert_eq!(std::env::var("HERMES_VOICE").unwrap(), "1");
    assert_eq!(std::env::var("HERMES_VOICE_TTS").unwrap(), "1");

    let toggled = call_ok(&mut socket, 7, "voice.toggle", json!({"action": "tts"})).await;
    assert_eq!(toggled["tts"], false);
    assert_eq!(std::env::var("HERMES_VOICE_TTS").unwrap(), "0");
    let toggled = call_ok(&mut socket, 8, "voice.toggle", json!({"action": "tts"})).await;
    assert_eq!(toggled["tts"], true);

    let off = call_ok(&mut socket, 9, "voice.toggle", json!({"action": "off"})).await;
    assert_eq!(off["enabled"], false);
    assert_eq!(off["tts"], false);
    assert_eq!(std::env::var("HERMES_VOICE").unwrap(), "0");
    assert_eq!(std::env::var("HERMES_VOICE_TTS").unwrap(), "0");
    let bad_action = call_error(&mut socket, 10, "voice.toggle", json!({"action": "bogus"})).await;
    assert_code(&bad_action, 4013, "unknown voice action: bogus");
    let tts_off = call_error(&mut socket, 11, "voice.toggle", json!({"action": "tts"})).await;
    assert_code(&tts_off, 4014, "enable voice mode first: /voice on");

    harness.write_config("{}\n");

    // voice.record / voice.tts.
    let record_off = call_error(&mut socket, 12, "voice.record", json!({"action": "start"})).await;
    assert_code(
        &record_off,
        4015,
        "voice mode is off — enable with /voice on",
    );
    let record_bad = call_error(&mut socket, 13, "voice.record", json!({"action": "bogus"})).await;
    assert_code(&record_bad, 4019, "unknown voice action: bogus");
    let record_stop = call_ok(&mut socket, 14, "voice.record", json!({"action": "stop"})).await;
    assert_eq!(record_stop, json!({"status": "stopped"}));
    env.set("HERMES_VOICE", "1");
    let record_start =
        call_error(&mut socket, 15, "voice.record", json!({"action": "start"})).await;
    assert_code(
        &record_start,
        5025,
        "voice module not available — install audio dependencies",
    );
    env.remove("HERMES_VOICE");

    let tts_stop = call_ok(&mut socket, 16, "voice.tts", json!({"stop": true})).await;
    assert_eq!(tts_stop, json!({"status": "stopped"}));
    let tts_empty = call_error(&mut socket, 17, "voice.tts", json!({"text": ""})).await;
    assert_code(&tts_empty, 4020, "text required");
    let tts_zero = call_error(&mut socket, 18, "voice.tts", json!({"text": 0})).await;
    assert_code(&tts_zero, 4020, "text required");
    let tts_unavailable = call_error(&mut socket, 19, "voice.tts", json!({"text": "hello"})).await;
    assert_code(&tts_unavailable, 5026, "voice module not available");

    // wake.status defaults + config merge.
    let status = call_ok(&mut socket, 20, "wake.status", json!({})).await;
    assert_eq!(status["listening"], false);
    assert_eq!(status["owned_by_caller"], false);
    assert!(status["owner_surface"].is_null());
    assert_eq!(status["phrase"], "hey hermes");
    assert_eq!(status["provider"], "openwakeword");
    assert_eq!(status["configured_surface"], "auto");
    assert_eq!(status["available"], false);
    assert_eq!(status["enabled"], false);
    assert_eq!(status["capture"], "local");
    assert_eq!(status["local_input_available"], false);
    assert_eq!(status["audio_silent"], false);
    assert_eq!(status["engine_error"], "");
    assert_eq!(status["unheard"], json!([]));
    assert_eq!(status["sample_rate"], 16000);
    assert_eq!(status["frame_length"], 1280);
    assert!(status["hint"].as_str().unwrap().contains("speech-to-text"));
    assert_eq!(status["input_device"]["selector"], Value::Null);
    assert!(status["input_device"]["error"].as_str().is_some());

    harness.write_config(
        "wake_word:\n  enabled: true\n  phrase: computer\n  surface: tui\n  input_device: 2\n",
    );
    let status = call_ok(&mut socket, 21, "wake.status", json!({})).await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["phrase"], "computer");
    assert_eq!(status["configured_surface"], "tui");
    assert_eq!(status["capture"], "local");
    assert_eq!(status["input_device"]["selector"], 2);

    let started_gui = call_ok(&mut socket, 22, "wake.start", json!({"surface": "gui"})).await;
    assert_eq!(started_gui["started"], false);
    assert_eq!(started_gui["reason"], "unavailable");
    assert_eq!(started_gui["capture"], "client");
    assert!(started_gui["hint"].as_str().is_some_and(|v| !v.is_empty()));
    let started_tui = call_ok(&mut socket, 23, "wake.start", json!({"surface": "tui"})).await;
    assert_eq!(started_tui["capture"], "local");

    // wake.feed validation and non-owner response (no wake engine in this build).
    let feed_empty = call_error(&mut socket, 24, "wake.feed", json!({})).await;
    assert_code(&feed_empty, 4001, "wake.feed requires base64 pcm");
    let feed_non_string = call_error(&mut socket, 25, "wake.feed", json!({"pcm": 5})).await;
    assert_code(&feed_non_string, 4001, "wake.feed requires base64 pcm");
    let feed_invalid_chars = call_ok(&mut socket, 26, "wake.feed", json!({"pcm": "!!!"})).await;
    assert_eq!(feed_invalid_chars, json!({"fed": false, "reason": "empty"}));
    let feed_not_owner = call_ok(&mut socket, 27, "wake.feed", json!({"pcm": "AAAA"})).await;
    assert_eq!(feed_not_owner, json!({"fed": false, "reason": "not_owner"}));
    let feed_rate = call_error(
        &mut socket,
        28,
        "wake.feed",
        json!({"pcm": "AAAA", "sample_rate": 44100}),
    )
    .await;
    assert_code(&feed_rate, 4001, "wake.feed only accepts 16 kHz PCM");

    // wake.stop persists enabled: false when currently enabled, unless config is ignored.
    let stopped = call_ok(&mut socket, 29, "wake.stop", json!({"persist": true})).await;
    assert_eq!(stopped["stopped"], false);
    assert_eq!(stopped["reason"], "not_owner");
    assert_eq!(stopped["disabled_persisted"], true);
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert_eq!(raw["wake_word"]["enabled"], false);

    harness.write_config("wake_word:\n  enabled: true\n");
    env.set("HERMES_IGNORE_USER_CONFIG", "1");
    let stopped = call_ok(&mut socket, 30, "wake.stop", json!({"persist": true})).await;
    assert_eq!(stopped["disabled_persisted"], false);
    let raw: Value =
        serde_yaml::from_str(&fs::read_to_string(harness.config_path()).unwrap()).unwrap();
    assert_eq!(raw["wake_word"]["enabled"], true);
    env.remove("HERMES_IGNORE_USER_CONFIG");

    let paused = call_ok(&mut socket, 31, "wake.pause", json!({})).await;
    assert_eq!(paused, json!({"paused": false, "reason": "not_owner"}));
    let resumed = call_ok(&mut socket, 32, "wake.resume", json!({})).await;
    assert_eq!(resumed, json!({"resumed": false, "reason": "not_owner"}));

    socket.close(None).await.unwrap();
    harness.shutdown().await;
}
