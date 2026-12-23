use hermes_agent_rs::plugins::{
    self, PluginCapability, PluginHost, PluginHostConfig, PluginHostError, PluginManifest,
    PluginRegistry, PluginScope,
};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hermes-plugin-host-{}-{label}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp dir must be creatable");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn yaml_list(values: &[&str]) -> String {
    if values.is_empty() {
        "[]".to_owned()
    } else {
        format!("[{}]", values.join(", "))
    }
}

fn manifest(capabilities: &[&str], tools: &[&str]) -> PluginManifest {
    let yaml = format!(
        r#"
name: plugin-echo
version: "0.1.0"
description: "Hermetic stdio plugin host fixture."
kind: standalone
transport: in_process
entrypoint: plugin_echo.py
capabilities: {}
provides_tools: {}
provides_hooks: []
requires_env: []
"#,
        yaml_list(capabilities),
        yaml_list(tools)
    );
    plugins::parse_manifest(&yaml).expect("fixture manifest must parse")
}

fn config(dir: &Path, extra_env: &[(&str, &str)]) -> PluginHostConfig {
    let fixture = if cfg!(windows) {
        "plugin-echo.cmd"
    } else {
        "plugin-echo.sh"
    };
    let mut config = PluginHostConfig::new(fixture_root().join(fixture), dir);
    config.env.insert(
        "FIXTURE_LOG".to_owned(),
        dir.join("methods.log").display().to_string(),
    );
    config.env.insert(
        "FIXTURE_PID_FILE".to_owned(),
        dir.join("child.pid").display().to_string(),
    );
    config.env.insert(
        "FIXTURE_ENV_FILE".to_owned(),
        dir.join("child.env").display().to_string(),
    );
    config.env.insert(
        "FIXTURE_CWD_FILE".to_owned(),
        dir.join("child.cwd").display().to_string(),
    );
    config
        .env
        .insert("FIXTURE_ALLOWED".to_owned(), "yes".to_owned());
    // The Windows fixture runs through cmd.exe and powershell.exe, which expect the OS root in
    // the closed environment. It is explicitly allowlisted, not inherited.
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            // Host env names are validated uppercase; Windows resolves them case-insensitively.
            config
                .env
                .insert("SYSTEMROOT".to_owned(), root.to_string_lossy().into_owned());
        }
    }
    for (name, value) in extra_env {
        config.env.insert((*name).to_owned(), (*value).to_owned());
    }
    config
}

fn read_pid(dir: &Path) -> u32 {
    fs::read_to_string(dir.join("child.pid"))
        .expect("fixture must write its pid")
        .trim()
        .parse()
        .expect("fixture pid must be numeric")
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let pid_text = pid.to_string();
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        line.split(',')
            .nth(1)
            .map(|field| field.trim().trim_matches('"') == pid_text.as_str())
            .unwrap_or(false)
    })
}

fn wait_pid_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "child {pid} survived the host shutdown"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn logged_methods(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("methods.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn handshake_accepts_the_declared_capabilities() {
    let dir = TempDir::new("handshake");
    let mut host = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[]),
    )
    .expect("handshake must succeed");

    assert!(host.is_initialized());
    assert_eq!(host.plugin_name(), "plugin-echo");
    assert!(host.has_capability(PluginCapability::ToolsOverride));
    assert_eq!(
        host.negotiated_capabilities()
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![PluginCapability::ToolsOverride]
    );

    let error = host
        .call("does/not/exist", json!({}))
        .expect_err("unknown methods must surface as a remote JSON-RPC error");
    match error {
        PluginHostError::Remote {
            code: Some(-32601),
            message,
        } => assert!(message.contains("unknown method")),
        other => panic!("expected a remote method-not-found error, got {other:?}"),
    }
}

#[test]
fn protocol_mismatch_is_refused_and_the_child_is_reaped() {
    let dir = TempDir::new("protocol");
    let error = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[("FIXTURE_PROTOCOL", "2")]),
    )
    .expect_err("a protocol mismatch must fail the handshake");
    match error {
        PluginHostError::Protocol(detail) => {
            assert!(detail.contains("protocol mismatch"), "{detail}")
        }
        other => panic!("expected a protocol error, got {other:?}"),
    }
    wait_pid_gone(read_pid(&dir.path));
}

#[test]
fn identity_mismatch_is_refused() {
    let dir = TempDir::new("identity");
    let error = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[("FIXTURE_PLUGIN_NAME", "someone-else")]),
    )
    .expect_err("an identity mismatch must fail the handshake");
    match error {
        PluginHostError::Protocol(detail) => {
            assert!(detail.contains("identity mismatch"), "{detail}")
        }
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

#[test]
fn capability_denial_happens_before_the_child_sees_the_call() {
    let dir = TempDir::new("denial");
    let mut host = PluginHost::start(&manifest(&[], &["echo"]), config(&dir.path, &[]))
        .expect("handshake must succeed without capabilities");

    let error = host
        .call_tool("echo", json!({"text": "hello"}))
        .expect_err("tools/call must be denied when the manifest lacks the tool capability");
    assert_eq!(
        error,
        PluginHostError::CapabilityDenied {
            plugin: "plugin-echo".to_owned(),
            capability: PluginCapability::ToolsOverride,
            detail: "manifest does not declare the capability required by \"tools/call\""
                .to_owned(),
        }
    );
    let error = host
        .tools_list()
        .expect_err("tools/list must be denied when the manifest lacks the tool capability");
    assert!(matches!(
        error,
        PluginHostError::CapabilityDenied {
            capability: PluginCapability::ToolsOverride,
            ..
        }
    ));

    let methods = logged_methods(&dir.path);
    assert!(
        !methods.iter().any(|method| method.starts_with("tools/")),
        "capability denial must not reach the child: {methods:?}"
    );
}

#[test]
fn a_hung_call_times_out_and_drop_kills_the_child() {
    let dir = TempDir::new("timeout");
    let mut settings = config(&dir.path, &[]);
    settings.call_timeout = Duration::from_millis(200);
    let mut host = PluginHost::start(&manifest(&["tools.override"], &["echo"]), settings)
        .expect("handshake must succeed");
    let pid = read_pid(&dir.path);

    let error = host
        .call("hang", json!({}))
        .expect_err("a hung call must time out");
    match error {
        PluginHostError::Timeout { method, timeout_ms } => {
            assert_eq!(method, "hang");
            assert_eq!(timeout_ms, 200);
        }
        other => panic!("expected a timeout, got {other:?}"),
    }

    drop(host);
    wait_pid_gone(pid);
}

#[test]
fn a_crash_reports_the_exit_code_and_the_bounded_stderr_tail() {
    let dir = TempDir::new("crash");
    let mut host = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[("FIXTURE_CRASH_ON", "tools/call")]),
    )
    .expect("handshake must succeed");

    let error = host
        .call_tool("echo", json!({"text": "hello"}))
        .expect_err("the crashed call must fail");
    match error {
        PluginHostError::Crashed {
            code, stderr_tail, ..
        } => {
            assert_eq!(code, Some(7));
            assert!(
                stderr_tail
                    .iter()
                    .any(|line| line.contains("intentional crash on tools/call")),
                "stderr tail was {stderr_tail:?}"
            );
        }
        other => panic!("expected a crash, got {other:?}"),
    }

    let error = host
        .call_tool("echo", json!({"text": "again"}))
        .expect_err("a crashed host must stay failed");
    assert!(matches!(error, PluginHostError::Crashed { .. }));
}

#[test]
fn drop_terminates_and_reaps_the_child() {
    let dir = TempDir::new("drop");
    let host = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[]),
    )
    .expect("handshake must succeed");
    let pid = read_pid(&dir.path);
    assert!(process_exists(pid));

    drop(host);
    wait_pid_gone(pid);
}

#[test]
fn the_child_gets_only_the_allowlisted_environment_and_its_own_cwd() {
    let dir = TempDir::new("env");
    const CANARY: &str = "HERMES_PLUGIN_ENV_CANARY";
    std::env::set_var(CANARY, "must-not-leak");
    let started = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[]),
    );
    std::env::remove_var(CANARY);
    let _host = started.expect("handshake must succeed");

    let environment =
        fs::read_to_string(dir.path.join("child.env")).expect("fixture must dump its environment");
    let names: Vec<&str> = environment
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();
    let has = |key: &str| names.iter().any(|name| name.eq_ignore_ascii_case(key));
    assert!(has("PATH"), "PATH must be inherited: {names:?}");
    assert!(
        has("FIXTURE_ALLOWED"),
        "allowlisted entries must be present: {names:?}"
    );
    assert!(!has("HOME"), "HOME must not leak into the child: {names:?}");
    assert!(
        !has("CARGO_MANIFEST_DIR"),
        "test-harness env must not leak into the child: {names:?}"
    );
    assert!(
        !has(CANARY),
        "unallowlisted parent env must not leak into the child: {names:?}"
    );

    let cwd = fs::read_to_string(dir.path.join("child.cwd")).expect("fixture must dump its cwd");
    assert_eq!(
        fs::canonicalize(cwd.trim()).expect("child cwd must resolve"),
        fs::canonicalize(&dir.path).expect("temp dir must resolve")
    );
}

#[test]
fn tools_are_registered_as_contributions_without_dispatch_wiring() {
    let dir = TempDir::new("tools");
    let mut host = PluginHost::start(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[]),
    )
    .expect("handshake must succeed");

    let tools = host.tools_list().expect("tools/list must succeed");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].input_schema["type"], "object");

    let result = host
        .call_tool("echo", json!({"text": "hello"}))
        .expect("tools/call must succeed");
    assert_eq!(result["content"][0]["text"], "hello");

    let mut registry = PluginRegistry::new();
    registry
        .register(
            PluginScope::User,
            &fixture_root(),
            manifest(&["tools.override"], &["echo"]),
        )
        .expect("registration must succeed");
    registry
        .get_mut("plugin-echo")
        .expect("registered plugin must be present")
        .set_hosted_tools(tools)
        .expect("hosted tools must validate against the manifest");

    let registered = registry
        .get("plugin-echo")
        .expect("plugin must remain registered");
    assert_eq!(registered.hosted_tools().len(), 1);
    assert_eq!(registered.hosted_tools()[0].name, "echo");
    let advertised: Vec<(&str, &str)> = registry
        .hosted_tools()
        .map(|(plugin, tool)| (plugin, tool.name.as_str()))
        .collect();
    assert_eq!(advertised, vec![("plugin-echo", "echo")]);

    let mut undeclared = PluginRegistry::new();
    undeclared
        .register(PluginScope::User, &fixture_root(), manifest(&[], &["echo"]))
        .expect("registration must succeed");
    let error = undeclared
        .get_mut("plugin-echo")
        .unwrap()
        .set_hosted_tools(vec![plugins::PluginToolDefinition {
            name: "echo".to_owned(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
        }])
        .expect_err("a plugin without the tool capability cannot register tools");
    assert_eq!(error.code, plugins::PluginErrorCode::CapabilityDenied);
}

#[test]
fn calls_before_initialize_are_refused() {
    let dir = TempDir::new("not-initialized");
    let mut host = PluginHost::spawn(
        &manifest(&["tools.override"], &["echo"]),
        config(&dir.path, &[]),
    )
    .expect("spawn must succeed");
    assert_eq!(
        host.call("tools/list", json!({})).unwrap_err(),
        PluginHostError::NotInitialized
    );

    host.initialize().expect("explicit handshake must succeed");
    let result = host
        .call("tools/list", json!({}))
        .expect("a gated call must succeed after initialize");
    assert_eq!(result["tools"][0]["name"], "echo");
}

#[test]
fn oversized_messages_are_refused_before_the_child_sees_them() {
    let dir = TempDir::new("oversize");
    let mut settings = config(&dir.path, &[]);
    settings.max_message_bytes = plugins::MAX_PLUGIN_MESSAGE_BYTES.min(1024);
    let mut host = PluginHost::start(&manifest(&["tools.override"], &["echo"]), settings)
        .expect("handshake must succeed");

    let error = host
        .call("oversized", json!({"blob": "x".repeat(2048)}))
        .expect_err("an oversized request must be refused");
    assert!(matches!(
        error,
        PluginHostError::MessageTooLarge { limit: 1024 }
    ));
    assert!(
        !logged_methods(&dir.path)
            .iter()
            .any(|method| method == "oversized"),
        "the oversized frame must not reach the child"
    );
}
