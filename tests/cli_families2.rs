use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);
static CLI_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    CLI_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempHome {
    root: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermes-cli-families2-{label}-{}-{unique}",
            std::process::id()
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
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hermes binary failed to start");
        child
            .stdin
            .as_mut()
            .expect("piped stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("hermes binary failed")
    }

    fn run_with_env(&self, args: &[&str], key: &str, value: &str) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .env(key, value)
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }

    fn profile_home(&self) -> PathBuf {
        self.root.join("profiles").join("alpha")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

#[test]
fn repl_runs_scripted_session_and_persists_history() {
    let _guard = serial();
    let home = TempHome::new("repl");
    let output = home.run_stdin(
        &["chat", "--repl", "--provider", "mock"],
        "/help\nhello world\n/model\n/history\n/exit\n",
    );
    let text = success(&output);
    assert!(text.contains("hermex> "), "missing prompt:\n{text}");
    assert!(text.contains("Slash commands:"), "missing help:\n{text}");
    assert!(
        text.contains("mock: hello world"),
        "missing response:\n{text}"
    );
    assert!(text.contains("Current model:"), "missing /model:\n{text}");
    assert!(text.contains("hello world"), "missing /history:\n{text}");
    let history = home.profile_home().join(".hermes_history");
    assert!(history.is_file(), "history file missing");
    let contents = fs::read_to_string(&history).unwrap();
    assert!(contents.contains("hello world"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&history).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn bare_invocation_defaults_to_chat_and_accepts_top_level_flags() {
    let _guard = serial();
    let home = TempHome::new("bare-chat");
    let output = home.run_stdin(
        &[
            "--provider",
            "mock",
            "--repl",
            "--tui",
            "--reasoning",
            "high",
            "--max-turns",
            "3",
            "--yolo",
            "--checkpoints",
            "--safe-mode",
            "--ignore-rules",
            "--accept-hooks",
            "--pass-session-id",
            "--no-restore-cwd",
            "--source",
            "cli",
        ],
        "hello world\n/exit\n",
    );
    let text = success(&output);
    assert!(
        text.contains("hermex> "),
        "bare chat missing prompt:\n{text}"
    );
    assert!(
        text.contains("mock: hello world"),
        "bare chat did not run a turn:\n{text}"
    );
    assert!(
        !text.contains("Use `hermes --help`"),
        "bare invocation still prints the stale help line:\n{text}"
    );
}

#[test]
fn bare_invocation_accepts_resume_continue_and_continue_alias() {
    let _guard = serial();
    let home = TempHome::new("bare-flags");
    let output = home.run_stdin(
        &["--provider", "mock", "--repl", "--resume", "latest", "-c"],
        "/exit\n",
    );
    let text = success(&output);
    assert!(text.contains("hermex> "), "missing prompt:\n{text}");
}

#[test]
fn chat_accepts_upstream_chat_flags() {
    let _guard = serial();
    let home = TempHome::new("chat-flags");
    let output = home.run_stdin(
        &[
            "chat",
            "--repl",
            "--provider",
            "mock",
            "--tui",
            "--reasoning",
            "high",
            "-t",
            "shell",
            "-s",
            "demo",
            "--image",
            "a.png",
            "--api-key",
            "test-key",
            "--max-turns",
            "4",
            "--run-budget",
            "1.5",
            "--verbose",
            "--yolo",
            "--checkpoints",
            "--safe-mode",
            "--ignore-rules",
            "--accept-hooks",
            "--pass-session-id",
            "--no-restore-cwd",
            "--source",
            "cli",
            "--cli",
            "--in",
            ".",
        ],
        "/exit\n",
    );
    let text = success(&output);
    assert!(text.contains("hermex> "), "missing prompt:\n{text}");
}

#[test]
fn repl_unknown_slash_command_and_version() {
    let _guard = serial();
    let home = TempHome::new("repl-slash");
    let output = home.run_stdin(
        &["chat", "--repl", "--provider", "mock"],
        "/bogus\n/version\n/exit\n",
    );
    let text = success(&output);
    assert!(text.contains("Unknown command: /bogus. Type /help for commands."));
    assert!(text.contains("hermex 1.1.2"));
}

#[test]
fn providers_lists_catalog_pricing_and_top_level_command() {
    let _guard = serial();
    let home = TempHome::new("providers");
    let table = success(&home.run(&["providers"]));
    assert!(table.contains("PROVIDER"), "{table}");
    assert!(table.contains("PRICING"), "{table}");
    assert!(table.contains("anthropic"), "{table}");
    let json = success(&home.run(&["providers", "--json"]));
    let value: Value = serde_json::from_str(&json).unwrap();
    let providers = value["providers"].as_array().unwrap();
    let anthropic = providers
        .iter()
        .find(|entry| entry["slug"] == "anthropic")
        .expect("anthropic entry");
    assert!(anthropic["pricing_display"]
        .as_str()
        .unwrap()
        .contains("/M in"));
    assert!(anthropic["capabilities"].is_object());

    let detail = success(&home.run(&["models", "providers", "anthropic"]));
    assert!(detail.contains("Provider:        anthropic"));
    assert!(detail.contains("Pricing:"));

    let models_json = success(&home.run(&["models", "--json"]));
    let models: Value = serde_json::from_str(&models_json).unwrap();
    assert!(models["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["provider"] == "mock"));
}

#[test]
fn model_set_show_refresh_and_picker_cache() {
    let _guard = serial();
    let home = TempHome::new("model");
    let set = success(&home.run(&["model", "set", "mock/demo-model"]));
    assert!(set.contains("mock/demo-model"), "{set}");
    let show = success(&home.run(&["model", "show"]));
    assert!(show.contains("Current model:    demo-model"), "{show}");
    assert!(show.contains("Active provider:  mock"), "{show}");

    let picker = success(&home.run_stdin(&["model", "--pick"], "mock\npicked-model\n"));
    assert!(picker.contains("mock/picked-model"), "{picker}");
    let cache = home.profile_home().join("models_picker_cache.json");
    assert!(cache.is_file(), "picker cache missing");
    let refresh = success(&home.run(&["model", "--refresh"]));
    assert!(refresh.contains("PROVIDER"), "{refresh}");
    assert!(!cache.exists(), "refresh must clear the picker cache");

    let oauth = home.run(&["model", "--no-browser"]);
    assert!(!oauth.status.success());
    assert!(stderr(&oauth).contains("unsupported effect: provider OAuth login"));
}

#[test]
fn setup_reset_and_section_configuration() {
    let _guard = serial();
    let home = TempHome::new("setup");
    let reset = success(&home.run(&["setup", "--reset"]));
    assert!(reset.contains("Setup reset"), "{reset}");
    let config_path = home.profile_home().join("config.yaml");
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(config_text.contains("model:"), "{config_text}");
    assert!(config_text.contains("telemetry:"), "{config_text}");

    fs::write(&config_path, "model:\n  provider: mock\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let section = success(&home.run(&["setup", "model", "--non-interactive"]));
    assert!(section.contains("Setup section model"), "{section}");
    let config_text = fs::read_to_string(&config_path).unwrap();
    assert!(config_text.contains("model:"), "{config_text}");

    let preflight = success(&home.run(&["setup", "--non-interactive"]));
    let value: Value = serde_json::from_str(&preflight).unwrap();
    assert_eq!(value["command"], "setup");
}

#[test]
fn doctor_fix_and_acknowledge_advisory() {
    let _guard = serial();
    let home = TempHome::new("doctor");
    let fixed = success(&home.run(&["doctor", "--fix"]));
    assert!(fixed.contains("Hermes Doctor"), "{fixed}");
    assert!(fixed.contains("Fixed"), "{fixed}");
    assert!(home.profile_home().join("sessions").is_dir());

    let acked = success(&home.run(&["doctor", "--ack", "shai-hulud-2026-05"]));
    assert!(
        acked.contains("Acknowledged advisory shai-hulud-2026-05"),
        "{acked}"
    );
    let config_text = fs::read_to_string(home.profile_home().join("config.yaml")).unwrap();
    assert!(config_text.contains("shai-hulud-2026-05"), "{config_text}");

    let unknown = home.run(&["doctor", "--ack", "nope"]);
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("Unknown advisory ID"),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn update_channel_metadata_receipt_and_rollback() {
    let _guard = serial();
    let home = TempHome::new("update");
    let id = success(&home.run(&["update", "--install-id"]));
    let id = id.trim();
    assert_eq!(id.len(), 16, "install id: {id}");
    assert!(id.chars().all(|character| character.is_ascii_hexdigit()));

    let set = success(&home.run(&["update", "--set-channel", "canary"]));
    assert!(
        set.contains(&format!("Update channel for {id}: canary")),
        "{set}"
    );
    assert!(set.contains("Canary builds can write forward-incompatible state"));
    let root_config = fs::read_to_string(home.root.join("config.yaml")).unwrap();
    assert!(root_config.contains("update:"), "{root_config}");
    assert!(root_config.contains(id), "{root_config}");
    assert!(root_config.contains("canary"), "{root_config}");

    let check = success(&home.run(&["update", "--check"]));
    let value: Value = serde_json::from_str(&check).unwrap();
    assert_eq!(value["command"], "update");
    assert_eq!(value["mode"], "check");
    assert_eq!(
        value["running_version"],
        hermes_agent_rs::operations::RELEASE_VERSION
    );
    assert_eq!(
        value["installed_version"],
        hermes_agent_rs::operations::RELEASE_VERSION
    );
    assert_eq!(value["bundleSwapPending"], false);
    assert_eq!(value["bundleOutOfSync"], false);

    let apply = success(&home.run(&["update", "--yes", "--no-gateway-restart"]));
    assert!(apply.contains("up to date"), "{apply}");
    assert!(apply.contains("Gateway restart skipped"), "{apply}");
    let latest = home.root.join("logs/update_receipts/latest-update.json");
    assert!(
        latest.is_file(),
        "update receipt missing: {}",
        latest.display()
    );
    let receipt: Value = serde_json::from_str(&fs::read_to_string(&latest).unwrap()).unwrap();
    assert_eq!(receipt["kind"], "update");
    assert_eq!(receipt["previous"]["channel"], "canary");

    let rollback = success(&home.run(&["update", "--rollback"]));
    assert!(rollback.contains("Rolling back to canary"), "{rollback}");
    assert!(rollback.contains("Rollback complete"), "{rollback}");

    let holders = success(&home.run(&["update", "--list-venv-holders"]));
    assert_eq!(holders.trim(), "[]");
}

#[test]
fn pm_local_lifecycle_and_bundle_refusal() {
    let _guard = serial();
    let home = TempHome::new("pm");
    let lock = success(&home.run(&["pm", "lock"]));
    assert!(lock.contains("Checking uv.lock"), "{lock}");
    assert!(
        lock.contains("uv.lock updated from pyproject.toml"),
        "{lock}"
    );
    let lock_again = success(&home.run(&["pm", "lock"]));
    assert!(lock_again.contains("already current"), "{lock_again}");

    let bump = success(&home.run(&["pm", "lock", "--bump", "requests", "2.32.0"]));
    assert!(bump.contains("uv.lock updated"), "{bump}");
    let lock_json: Value = serde_json::from_str(
        &fs::read_to_string(home.profile_home().join("pm/lock.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(lock_json["packages"]["requests"]["version"], "2.32.0");

    let install = success(&home.run(&["pm", "install", "requests", "--extra", "test"]));
    assert!(install.contains("recorded 1 package"), "{install}");
    let status = success(&home.run(&["pm", "status"]));
    let status_json: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status_json["kind"], "sync");

    let env = success(&home.run(&["pm", "env", "requests"]));
    let env_json: Value = serde_json::from_str(&env).unwrap();
    let env_value = env_json["HERMES_PM_ENV_REQUESTS"]
        .as_str()
        .expect("HERMES_PM_ENV_REQUESTS");
    assert!(
        Path::new(env_value).ends_with(Path::new("environments").join("requests")),
        "{env_value}"
    );

    let environment = success(&home.run(&["pm", "environment", "cli", "--extra", "root"]));
    assert!(
        Path::new(environment.trim()).ends_with(Path::new("bin").join("python")),
        "{environment}"
    );
    let both = home.run(&[
        "pm",
        "environment",
        "cli",
        "--extra",
        "root",
        "--requirement",
        "req.txt",
    ]);
    assert!(!both.status.success());
    assert!(stderr(&both).contains("pass --extra or --requirement"));

    let repair = success(&home.run(&["pm", "repair"]));
    assert!(repair.contains("Restart Hermex to use the repaired dependency environment."));
    let gc = success(&home.run(&["pm", "gc"]));
    assert!(gc.starts_with("gc: removed 0, kept "), "{gc}");
    let nothing = success(&home.run(&["pm", "update"]));
    assert!(nothing.contains("nothing to check"), "{nothing}");
    let check = success(&home.run(&["pm", "update", "requests", "--check"]));
    assert!(check.contains("uv deps: would run"), "{check}");
    assert!(check.contains("pnpm deps: would run"), "{check}");

    let bundle_out = home.root.join("bundle-out.tar");
    let bundle = home.run(&["pm", "bundle", "--out", bundle_out.to_str().unwrap()]);
    assert!(!bundle.status.success());
    assert!(stderr(&bundle).contains("unsupported effect: package bundle staging"));
    assert!(!bundle_out.exists(), "bundle output must not be created");
}

#[cfg(windows)]
#[test]
fn update_check_reports_newer_and_older_on_disk_skew_for_fixture_binary() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let _guard = serial();
    let home = TempHome::new("update-skew");
    let bin_dir = home.root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_BIN_EXE_hermex_plugin_fixture"));
    let target = bin_dir.join("hermex.exe");
    fs::copy(&fixture, &target).unwrap();

    let run_with_release = |fixture_version: &str| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock release listener");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 2048];
                let _ = stream.read(&mut buffer);
                let body = r#"{"tag_name":"v1.1.2-p99-rs","html_url":"https://example.invalid/release","assets":[]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let output = Command::new(HERMES)
            .env("HERMEX_HOME", &home.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .env("HERMEX_UPDATE_TARGET", &target)
            .env(
                "HERMEX_UPDATE_API_URL",
                format!("http://127.0.0.1:{port}/release.json"),
            )
            .env("FIXTURE_HERMEX_VERSION", fixture_version)
            .args(["update", "--check"])
            .output()
            .expect("update check against fixture binary");
        let _ = server.join();
        format!("{}{}", stdout(&output), stderr(&output))
    };

    let newer = run_with_release("1.1.2-p99-rs");
    assert!(newer.contains("already up to date"), "{newer}");
    assert!(
        newer.contains("Restart Hermex to load the update")
            || newer.contains("newer than this running build"),
        "{newer}"
    );

    let older = run_with_release("1.0.0-rs");
    assert!(
        older.contains("Update available: v1.0.0-rs -> v1.1.2-p99-rs"),
        "{older}"
    );
    assert!(
        older.contains("older than this running build")
            || older.contains("Reinstall or repair Hermex"),
        "{older}"
    );
}

#[test]
fn pm_status_without_receipt_reports_none() {
    let _guard = serial();
    let home = TempHome::new("pm-empty");
    let status = success(&home.run(&["pm", "status"]));
    assert!(status.contains("no pm sync receipt yet (no venv operation has run)"));
}

#[test]
fn skin_and_desktop_commands_are_wired() {
    let _guard = serial();
    let home = TempHome::new("skin-desktop");
    let list = success(&home.run(&["skin", "list"]));
    assert!(list.contains("default"), "{list}");
    assert!(
        list.contains("builtin") || list.contains("built-in"),
        "{list}"
    );
    let used = success(&home.run(&["skin", "use", "ares"]));
    assert!(used.contains("ares"), "{used}");
    let list_after = success(&home.run(&["skin", "list"]));
    assert!(
        list_after
            .lines()
            .any(|line| line.starts_with('*') && line.contains("ares")),
        "{list_after}"
    );
    let set = success(&home.run(&["skin", "set", "background", "#101010"]));
    assert!(set.contains("#101010"), "{set}");
    // Desktop launcher refuses cleanly when the Electron source tree is absent.
    let desktop = home.run(&["desktop", "--skip-build"]);
    assert!(!desktop.status.success());
    let message = stderr(&desktop);
    assert!(
        message.contains("Desktop GUI source not found") || message.contains("desktop"),
        "{message}"
    );
    // `gui` is an alias of `desktop`.
    let gui = home.run(&["gui", "--skip-build"]);
    assert_eq!(gui.status.code(), desktop.status.code());
}

#[test]
fn debug_bundle_exports_redacted_diagnostics_zip() {
    let _guard = serial();
    let home = TempHome::new("debug-bundle");
    // ProfileHome::ensure() requires every protected path component to be a private owned
    // directory on Unix, so create `profiles/alpha` with 0700 (create_dir_all would leave 0755).
    let profile_home = home.profile_home();
    fs::create_dir_all(&profile_home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let profiles = home.root.join("profiles");
        fs::set_permissions(&profiles, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&profile_home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        home.profile_home().join("config.yaml"),
        "model:\n  default: gpt-5.6-luna\n  provider: openai\napi_key: sk-config-secret-planted\nproviders:\n  openai:\n    api_key: sk-provider-secret-planted\nlogging:\n  level: INFO\n",
    )
    .unwrap();
    let chat = home.run(&["chat", "-q", "hello bundle", "--provider", "mock", "-Q"]);
    assert_eq!(success(&chat), "mock: hello bundle\n");
    let log_text = fs::read_to_string(home.profile_home().join("logs/hermex.log"))
        .expect("CLI chat writes structured log");
    assert!(log_text.contains("\"component\":\"cli\""), "{log_text}");
    assert!(
        !log_text.contains("hello bundle"),
        "prompt content leaked into log"
    );

    let out = home.root.join("diag.zip");
    let exported = home.run(&["debug", "bundle", "--out", out.to_str().unwrap(), "--json"]);
    let payload: Value = serde_json::from_str(&success(&exported)).expect("bundle json");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["path"], out.to_string_lossy().as_ref());
    assert!(payload["bytes"].as_u64().unwrap_or(0) > 100);
    let bytes = fs::read(&out).expect("bundle zip");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("PK\x03\x04"), "not a zip");
    assert!(text.contains("summary.json"), "missing summary");
    assert!(text.contains("logs/hermex.log"), "missing structured log");
    assert!(text.contains("frontend_version"));
    assert!(text.contains("\"os\""));
    for secret in ["sk-config-secret-planted", "sk-provider-secret-planted"] {
        assert!(!text.contains(secret), "bundle leaked {secret}");
    }
}
