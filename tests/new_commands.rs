//! Integration coverage for the command families wired in P8: home migration, curator,
//! migration, connector-transfer, egress setup, LSP detection, proxy loopback, send, security.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT: AtomicU32 = AtomicU32::new(0);

struct Home {
    root: PathBuf,
}

impl Home {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermex-new-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .env_remove("HERMES_HOME")
            .output()
            .expect("run hermex")
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .env_remove("HERMES_HOME");
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("run hermex")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn mock_server<F>(handler: F) -> (u16, thread::JoinHandle<()>)
where
    F: Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let join = thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("/").to_owned();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let body = String::from_utf8_lossy(&body).into_owned();
            let (status, payload) = handler(&method, &path, &body);
            let reason = if status == 200 { "OK" } else { "Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let mut writer = stream;
            let _ = writer.write_all(response.as_bytes());
            let _ = writer.flush();
        }
    });
    (port, join)
}

fn http_get(port: u16, path: &str, bearer: Option<&str>) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let auth = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn home_migrate_copies_config_skills_sessions_and_never_credentials() {
    let home = Home::new("home-migrate");
    let legacy = home.root.join("legacy");
    let target = home.root.join("canonical");
    fs::create_dir_all(legacy.join("skills/demo")).unwrap();
    fs::create_dir_all(legacy.join("sessions")).unwrap();
    fs::write(legacy.join("config.yaml"), "model: test\n").unwrap();
    fs::write(
        legacy.join("skills/demo/SKILL.md"),
        "---\nname: demo\n---\n",
    )
    .unwrap();
    fs::write(legacy.join("sessions/s1.json"), "{}").unwrap();
    fs::write(legacy.join(".env"), "OPENAI_API_KEY=sk-secret\n").unwrap();
    fs::write(legacy.join("auth.json"), "{\"providers\":{}}\n").unwrap();
    fs::write(legacy.join("state.db"), "sqlite").unwrap();
    let output = home.run(&[
        "home",
        "migrate",
        "--from",
        legacy.to_str().unwrap(),
        "--to",
        target.to_str().unwrap(),
    ]);
    let text = ok(&output);
    assert!(text.contains("Credentials were never copied"), "{text}");
    assert!(target.join("config.yaml").is_file());
    assert!(target.join("skills/demo/SKILL.md").is_file());
    assert!(target.join("sessions/s1.json").is_file());
    assert!(!target.join(".env").exists());
    assert!(!target.join("auth.json").exists());
    assert!(!target.join("state.db").exists());
    assert!(target.join(".hermex-migrated-from-hermes").is_file());
}

#[test]
fn curator_archive_restore_pin_lock_backup_and_ledger() {
    let home = Home::new("curator");
    fs::create_dir_all(home.root.join("skills/alpha")).unwrap();
    fs::write(
        home.root.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: demo\n---\n# alpha\n",
    )
    .unwrap();
    fs::write(
        home.root.join("skills/.usage.json"),
        "{\"alpha\":{\"created_by\":\"agent\",\"use_count\":3}}\n",
    )
    .unwrap();
    assert!(ok(&home.run(&["curator", "status"])).contains("curator-managed skills: 1"));
    assert!(ok(&home.run(&["curator", "pin", "alpha"])).contains("pinned 'alpha'"));
    assert!(ok(&home.run(&["curator", "unpin", "alpha"])).contains("unpinned 'alpha'"));
    assert!(ok(&home.run(&["curator", "lock", "alpha"])).contains("locked 'alpha'"));
    assert!(ok(&home.run(&["curator", "unlock", "alpha"])).contains("unlocked 'alpha'"));
    assert!(ok(&home.run(&["curator", "archive", "alpha"])).contains("archived 'alpha'"));
    assert!(home.root.join("skills/.archive/alpha/SKILL.md").is_file());
    assert!(ok(&home.run(&["curator", "list-archived"])).contains("alpha"));
    assert!(ok(&home.run(&["curator", "restore", "alpha"])).contains("restored 'alpha'"));
    assert!(home.root.join("skills/alpha/SKILL.md").is_file());
    assert!(ok(&home.run(&["curator", "backup", "--reason", "test"])).contains("snapshot created"));
    assert!(ok(&home.run(&["curator", "ledger"])).contains("archive"));
}

#[test]
fn migrate_xai_rewrites_retired_models_with_backup() {
    let home = Home::new("migrate-xai");
    fs::write(
        home.root.join("config.yaml"),
        "principal:\n  model: grok-4-0709\nauxiliary:\n  vision:\n    model: xai/grok-4-fast-non-reasoning\n",
    )
    .unwrap();
    let dry = ok(&home.run(&["migrate", "xai"]));
    assert!(dry.contains("Dry-run mode"), "{dry}");
    assert!(fs::read_to_string(home.root.join("config.yaml"))
        .unwrap()
        .contains("grok-4-0709"));
    let applied = ok(&home.run(&["migrate", "xai", "--apply"]));
    assert!(applied.contains("Updated 2 slot(s)"), "{applied}");
    let config = fs::read_to_string(home.root.join("config.yaml")).unwrap();
    assert!(config.contains("model: grok-4.3"), "{config}");
    assert!(config.contains("reasoning_effort: none"), "{config}");
    assert!(home.root.join("backups/config").is_dir());
}

#[test]
fn connector_transfer_scan_emits_gzip_envelope() {
    let home = Home::new("transfer");
    let source = home.root.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("note.txt"), "hello").unwrap();
    fs::write(source.join(".env"), "SECRET=1").unwrap();
    let mut child = Command::new(BIN)
        .arg("connector-transfer")
        .env("HERMEX_HOME", &home.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = format!(
        "{{\"operation\":\"scan\",\"path\":\"{}\",\"mode\":\"auto\"}}\n",
        source.to_string_lossy().replace('\\', "\\\\")
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    let envelope: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert!(envelope.get("hermes_transfer_gzip").is_some());
}

#[test]
fn egress_setup_and_status_manage_proxy_config() {
    let home = Home::new("egress");
    let setup = ok(&home.run_env(
        &["egress", "setup", "--tunnel-port", "9898"],
        &[("OPENAI_API_KEY", "sk-test")],
    ));
    assert!(setup.contains("iron-proxy is configured"), "{setup}");
    let yaml = fs::read_to_string(home.root.join("proxy/proxy.yaml")).unwrap();
    assert!(yaml.contains("127.0.0.1:9898"), "{yaml}");
    assert!(home.root.join("proxy/ca.crt").is_file());
    let mappings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.root.join("proxy/mappings.json")).unwrap())
            .unwrap();
    assert_eq!(mappings.as_array().unwrap().len(), 1);
    let status = ok(&home.run(&["egress", "status"]));
    assert!(status.contains("enabled: yes"), "{status}");
    assert!(status.contains("OPENAI_API_KEY"), "{status}");
    let disabled = ok(&home.run(&["egress", "disable"]));
    assert!(disabled.contains("set to false"), "{disabled}");
}

#[test]
fn proxy_forwards_loopback_with_caller_token_and_rejects_wrong_token() {
    let home = Home::new("proxy");
    let (mock_port, _join) = mock_server(|_method, path, _body| {
        if path == "/v1/chat/completions" {
            (
                200,
                r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"upstream-ok"},"finish_reason":"stop"}]}"#.to_owned(),
            )
        } else {
            (404, r#"{"error":{"message":"not found"}}"#.to_owned())
        }
    });
    fs::write(
        home.root.join("auth.json"),
        format!(
            "{{\"providers\":{{\"nous\":{{\"access_token\":\"nous-real-token\",\"inference_base_url\":\"http://127.0.0.1:{mock_port}/v1\"}}}}}}"
        ),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut child = Command::new(BIN)
        .args([
            "proxy",
            "start",
            "--provider",
            "nous",
            "--host",
            "127.0.0.1",
            "--port",
            &proxy_port.to_string(),
        ])
        .env("HERMEX_HOME", &home.root)
        .env("HERMEX_PROXY_TOKEN", "caller-secret")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", proxy_port)).is_ok() || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let unauthorized = http_get(proxy_port, "/health", None);
    assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");
    let health = http_get(proxy_port, "/health", Some("caller-secret"));
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains("\"upstream\":\"Nous Portal\""), "{health}");
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
    let body = r#"{"model":"x","messages":[{"role":"user","content":"hi"}]}"#;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{proxy_port}\r\nAuthorization: Bearer caller-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("upstream-ok"), "{response}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn send_telegram_delivers_through_loopback_bot_api() {
    let home = Home::new("send");
    let (port, _join) = mock_server(|method, path, body| {
        if method == "POST" && path.contains("/sendMessage") && body.contains("hello world") {
            (200, r#"{"ok":true,"result":{"message_id":42}}"#.to_owned())
        } else {
            (400, r#"{"ok":false,"description":"unexpected"}"#.to_owned())
        }
    });
    let api_base = format!("http://127.0.0.1:{port}");
    let output = home.run_env(
        &["send", "--to", "telegram:12345", "hello world", "--json"],
        &[
            ("TELEGRAM_BOT_TOKEN", "testtoken"),
            ("HERMEX_TELEGRAM_API_BASE", &api_base),
        ],
    );
    let text = ok(&output);
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["success"], true);
    assert_eq!(json["message_ids"][0], "42");
}

#[test]
fn browser_profiles_lists_supported_browsers_and_config_guidance() {
    let home = Home::new("browser-profiles");
    let output = home.run(&["browser", "profiles"]);
    let text = ok(&output);
    for key in ["chrome", "chromium", "brave", "brave-origin", "edge"] {
        assert!(text.contains(key), "missing browser {key}: {text}");
    }
    assert!(text.contains("Set browser.real_profile_browser"), "{text}");
    assert!(text.contains("real_profile_pin"), "{text}");

    fs::write(
        home.root.join("config.yaml"),
        "browser:\n  real_profile_browser: not-a-browser\n",
    )
    .unwrap();
    let invalid = home.run(&["browser", "profiles"]);
    assert!(!invalid.status.success());
    let err = String::from_utf8_lossy(&invalid.stderr);
    assert!(err.contains("not a supported Chromium browser"), "{err}");
}

#[test]
fn webapp_password_and_uninstall_dry_run() {
    let home = Home::new("webapp-uninstall");
    let mut child = Command::new(BIN)
        .args([
            "webapp",
            "password",
            "--username",
            "alice",
            "--password-stdin",
        ])
        .env("HERMEX_HOME", &home.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"secret123\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(ok(&output).contains("Webapp sign-in set for user 'alice'"));
    let config = fs::read_to_string(home.root.join("config.yaml")).unwrap();
    assert!(config.contains("password_hash: sha256$"), "{config}");
    assert!(!config.contains("secret123"), "{config}");
    let summary = ok(&home.run(&["uninstall", "--gui-summary"]));
    let json: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(json["data_present"], true);
    let dry = ok(&home.run(&["uninstall", "--data", "--dry-run"]));
    assert!(dry.contains("DRY_RUN no changes were made"), "{dry}");
    assert!(home.root.exists());
}
