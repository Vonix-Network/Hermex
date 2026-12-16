//! External-process provider profiles, the `login_args` CLI seam, and OAuth route wiring (L16-12).

use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::plugin::{
    cli_login_profile, external_process_command_and_path, external_process_remote_acp_configured,
    last_meaningful_line, missing_command_message, parse_provider_profiles, redact_secrets,
    register_external_profile, register_provider_profile, registered_external_profile,
    resolve_external_process_command, start_cli_login, CliLoginError, ExternalLoginSession,
    ExternalProcessProfile, LoginPoll, ProviderProfileRegistration, CLI_LOGIN_NEW,
    CLI_LOGIN_PRIMARY,
};
use hermes_agent_rs::web_server::{ShutdownToken, WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::time::timeout;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "hermes-oauth-seam-{}-{}-{sequence}",
            std::process::id(),
            label
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn profile_home(label: &str) -> (ProfileHome, TempRoot) {
    let root = TempRoot::new(label);
    let home = ProfileHome {
        root: root.path.clone(),
        home: root.path.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod script");
}

#[cfg(unix)]
fn test_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
    env
}

#[cfg(unix)]
fn wait_until(label: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {label}");
}

#[cfg(unix)]
fn wait_for_status(session: &ExternalLoginSession, status: &str) -> LoginPoll {
    let mut last = session.poll();
    wait_until(status, || {
        last = session.poll();
        last.status == status
    });
    last
}

#[test]
fn profile_parsing_accepts_registration_fields_and_json_value() {
    let fields: BTreeMap<String, Value> = serde_json::from_value(json!({
        "auth_type": "external_process",
        "display_name": "Parse CLI",
        "process_command": "/usr/bin/parse-cli",
        "process_args": ["--profile"],
        "process_command_env_vars": ["PARSE_CLI_BIN", "PARSE_CLI_ALT"],
        "process_args_env_var": "PARSE_CLI_ARGS",
        "login_args": ["login", "--device"],
        "login_env": {"PARSE_EXTRA": "1"},
        "base_url": "https://parse.example/v1",
        "base_url_env_var": "PARSE_BASE_URL",
        "aliases": ["parse-alias"],
        "secret_env_vars": ["PARSE_EXTRA_SECRET"],
        "login_timeout_ms": 2500,
    }))
    .expect("fields map");
    let registration = ProviderProfileRegistration {
        name: "parse-registration-cli".to_owned(),
        provider: "parse".to_owned(),
        api_mode: None,
        base_url: None,
        models: vec!["parse-model".to_owned()],
        env_vars: Vec::new(),
        ambient_credentials: false,
        hosted: false,
        login_dir_env_var: Some("PARSE_LOGIN_DIR".to_owned()),
        serves_cli_logins: vec!["parse_code".to_owned()],
        missing_command_hint: Some("Install parse-cli first.".to_owned()),
        login_env: BTreeMap::from([("PARSE_MODE".to_owned(), "login".to_owned())]),
        fields,
    };
    let parsed = ExternalProcessProfile::from_registration(&registration);
    assert_eq!(parsed.provider_id, "parse-registration-cli");
    assert_eq!(parsed.display_name, "Parse CLI");
    assert_eq!(parsed.auth_type, "external_process");
    assert_eq!(parsed.process_command, "/usr/bin/parse-cli");
    assert_eq!(parsed.process_args, vec!["--profile"]);
    assert_eq!(
        parsed.process_command_env_vars,
        vec!["PARSE_CLI_BIN", "PARSE_CLI_ALT"]
    );
    assert_eq!(parsed.process_args_env_var, "PARSE_CLI_ARGS");
    assert_eq!(parsed.login_args, vec!["login", "--device"]);
    assert_eq!(parsed.login_dir_env_var, "PARSE_LOGIN_DIR");
    assert_eq!(
        parsed.login_env.get("PARSE_MODE").map(String::as_str),
        Some("login")
    );
    assert_eq!(
        parsed.login_env.get("PARSE_EXTRA").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        parsed.missing_command_hint.as_deref(),
        Some("Install parse-cli first.")
    );
    assert_eq!(parsed.serves_cli_logins, vec!["parse_code"]);
    assert_eq!(parsed.aliases, vec!["parse-alias"]);
    assert_eq!(parsed.secret_env_vars, vec!["PARSE_EXTRA_SECRET"]);
    assert_eq!(parsed.login_timeout, Duration::from_millis(2500));
    assert!(parsed.has_cli_login());
    assert_eq!(parsed.base_url, "https://parse.example/v1");
    assert_eq!(parsed.base_url_env_var, "PARSE_BASE_URL");

    let value = json!({
        "name": "parse-json-cli",
        "fields": {
            "auth_type": "external_process",
            "display_name": "JSON CLI",
            "process_command": "/opt/json-cli",
            "login_args": ["login"],
            "login_dir_env_var": "JSON_CLI_DIR",
            "login_env": {"JSON_TOKEN": "json-secret"},
            "aliases": ["json-alias"],
            "login_timeout_ms": 300
        }
    });
    let from_json = ExternalProcessProfile::from_value(&value).expect("json profile");
    assert_eq!(from_json.provider_id, "parse-json-cli");
    assert_eq!(from_json.display_name, "JSON CLI");
    assert_eq!(from_json.login_args, vec!["login"]);
    assert_eq!(from_json.login_dir_env_var, "JSON_CLI_DIR");
    assert_eq!(
        from_json.login_env.get("JSON_TOKEN").map(String::as_str),
        Some("json-secret")
    );
    assert_eq!(from_json.login_timeout, Duration::from_millis(300));
    assert!(from_json.has_cli_login());

    let list = parse_provider_profiles(&json!({"providers": [value]})).expect("providers list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].provider_id, "parse-json-cli");
    let map = parse_provider_profiles(&json!({
        "parse-map-cli": {"auth_type": "external_process", "process_command": "/bin/true", "login_args": ["login"]}
    }))
    .expect("providers map");
    assert_eq!(map[0].provider_id, "parse-map-cli");
    assert!(
        ExternalProcessProfile::from_value(&json!({"name": "parse-bad", "login_args": 5})).is_err()
    );

    register_provider_profile(&registration);
    assert_eq!(
        registered_external_profile("parse-alias")
            .expect("alias lookup")
            .provider_id,
        "parse-registration-cli"
    );
    assert!(cli_login_profile("parse-registration-cli").is_some());

    register_external_profile(from_json);
    assert_eq!(
        registered_external_profile("json-alias")
            .expect("json alias")
            .provider_id,
        "parse-json-cli"
    );

    let manual = ExternalProcessProfile::from_value(&json!({
        "name": "parse-manual-cli",
        "auth_type": "external_process",
        "process_command": "/bin/true"
    }))
    .expect("manual profile");
    assert!(!manual.has_cli_login());
    register_external_profile(manual);
    assert!(cli_login_profile("parse-manual-cli").is_none());
}

#[cfg(unix)]
#[test]
fn command_resolution_falls_back_from_stale_override_and_messages_explain_the_fix() {
    let temp = TempRoot::new("resolve");
    let script = temp.path().join("fake-cli");
    write_script(&script, "#!/bin/sh\nexit 0\n");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let profile = ExternalProcessProfile::from_value(&json!({
        "name": "resolve-cli",
        "auth_type": "external_process",
        "display_name": "Resolve CLI",
        "process_command": script.to_string_lossy().into_owned(),
        "process_command_env_vars": ["RESOLVE_CLI_BIN"],
        "login_args": ["login"],
        "base_url_env_var": "RESOLVE_ENDPOINT"
    }))
    .unwrap();

    let mut env = test_env();
    let missing_override = temp.path().join("missing-override");
    env.insert(
        "RESOLVE_CLI_BIN".to_owned(),
        missing_override.to_string_lossy().into_owned(),
    );
    let (command, resolved, stale) = external_process_command_and_path(&profile, &env);
    assert_eq!(command, script.to_string_lossy());
    assert_eq!(resolved.as_deref(), Some(script.as_path()));
    assert_eq!(
        stale,
        Some((
            "RESOLVE_CLI_BIN".to_owned(),
            missing_override.to_string_lossy().into_owned()
        ))
    );
    let message = missing_command_message(&profile, "resolve-cli", &env, &home);
    assert!(message.contains("RESOLVE_CLI_BIN points at"), "{message}");
    assert!(message.contains("which isn't there"), "{message}");
    assert!(
        message.contains(&script.to_string_lossy().to_string()),
        "{message}"
    );
    assert!(message.contains("/.env"), "{message}");
    assert!(
        message.contains("Install it, or set RESOLVE_CLI_BIN to its full path, then try again."),
        "{message}"
    );

    let mut no_override = profile.clone();
    no_override.process_command_env_vars.clear();
    no_override.missing_command_hint = None;
    let empty_env = BTreeMap::new();
    let normal = missing_command_message(&no_override, "resolve-cli", &empty_env, &home);
    assert_eq!(
        normal,
        format!(
            "Resolve CLI needs the `{}` command, and Hermes can't find it. Install it, then try again.",
            script.display()
        )
    );

    let mut hinted = no_override.clone();
    hinted.process_command_env_vars = vec!["RESOLVE_CLI_BIN".to_owned()];
    let hinted_message = missing_command_message(&hinted, "resolve-cli", &empty_env, &home);
    assert!(hinted_message
        .contains("Install it, or set RESOLVE_CLI_BIN to its full path, then try again."));

    let by_name = temp.path().join("path-only-cli");
    write_script(&by_name, "#!/bin/sh\nexit 0\n");
    let mut path_env = BTreeMap::new();
    path_env.insert(
        "PATH".to_owned(),
        temp.path().to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_external_process_command("path-only-cli", &path_env).as_deref(),
        Some(by_name.as_path())
    );
    assert_eq!(
        resolve_external_process_command("path-only-cli", &BTreeMap::new()),
        None
    );

    let mut endpoint_env = test_env();
    endpoint_env.insert(
        "RESOLVE_ENDPOINT".to_owned(),
        "acp+tcp://127.0.0.1:7000".to_owned(),
    );
    assert!(external_process_remote_acp_configured(
        &profile,
        &endpoint_env
    ));
    endpoint_env.insert(
        "RESOLVE_ENDPOINT".to_owned(),
        "https://not-acp.example".to_owned(),
    );
    assert!(!external_process_remote_acp_configured(
        &profile,
        &endpoint_env
    ));

    assert_eq!(
        last_meaningful_line(
            "first line\nhttps://login.example/authorize?state=abc\nUsing provider:\n",
            &[]
        ),
        Some("first line".to_owned())
    );
    assert_eq!(
        last_meaningful_line("prompt> Code received: 123456\n", &["123456".to_owned()]),
        Some("Code received: [REDACTED]".to_owned())
    );
    assert_eq!(
        redact_secrets("Authorization: Bearer abc.def", &[]),
        "Authorization: Bearer [REDACTED]"
    );
    assert_eq!(
        redact_secrets(
            "token=super-secret-value",
            &["super-secret-value".to_owned()]
        ),
        "token=[REDACTED]"
    );
    assert!(redact_secrets("token=other", &["super-secret-value".to_owned()]).contains("other"));
}

#[cfg(unix)]
#[test]
fn login_spawns_with_login_args_env_new_account_callback_and_submit() {
    let (home, temp) = profile_home("spawn");
    let script = temp.path().join("login-cli");
    let output = temp.path().join("invocation.log");
    write_script(
        &script,
        r#"#!/bin/sh
out="$1"
printf 'binary:%s\n' "$0" >> "$out"
printf 'arg:%s\n' "$@" >> "$out"
printf 'cwd:%s\n' "$PWD" >> "$out"
printf 'login_dir:%s\n' "$FAKE_LOGIN_DIR" >> "$out"
printf 'token:%s\n' "$CLI_TOKEN" >> "$out"
printf 'Starting sign-in\n'
printf '\033[32mVisit: https://login.example/authorize?state=abc123\033[0m\n'
"$BROWSER" 'https://callback.example/done'
IFS= read -r code
printf 'Code accepted: %s\n' "$code"
sleep 0.25
exit 0
"#,
    );
    let profile = ExternalProcessProfile::from_value(&json!({
        "name": "spawn-cli",
        "auth_type": "external_process",
        "process_command": script.to_string_lossy().into_owned(),
        "login_args": [
            output.to_string_lossy().into_owned(),
            "--mode",
            "device"
        ],
        "login_dir_env_var": "FAKE_LOGIN_DIR",
        "login_env": {
            "FAKE_LOGIN_DIR": "/wrong",
            "CLI_TOKEN": "s3cret-token"
        }
    }))
    .unwrap();
    let env = test_env();
    let session = start_cli_login(&profile, "spawn-cli", CLI_LOGIN_NEW, &home.home, Some(&env))
        .expect("start session");
    assert_eq!(session.provider(), "spawn-cli");
    assert_eq!(session.account(), CLI_LOGIN_NEW);
    let login_dir = session
        .login_dir()
        .expect("new account login dir")
        .to_path_buf();
    assert!(login_dir.starts_with(home.home.join("cli-logins").join("spawn-cli")));

    wait_until("sign-in URL and callback", || {
        let poll = session.poll();
        poll.auth_url.is_some() && poll.callback_url.is_some()
    });
    let polled = session.poll();
    assert_eq!(polled.status, "pending");
    assert_eq!(
        polled.auth_url.as_deref(),
        Some("https://login.example/authorize?state=abc123")
    );
    assert_eq!(
        polled.callback_url.as_deref(),
        Some("https://callback.example/done")
    );

    wait_until("invocation log", || {
        fs::read_to_string(&output)
            .map(|text| text.contains("token:s3cret-token"))
            .unwrap_or(false)
    });
    let invocation = fs::read_to_string(&output).expect("invocation log");
    assert!(invocation.contains(&format!("binary:{}", script.display())));
    let args: Vec<String> = invocation
        .lines()
        .filter_map(|line| line.strip_prefix("arg:").map(str::to_owned))
        .collect();
    assert_eq!(
        args,
        vec![
            output.to_string_lossy().into_owned(),
            "--mode".to_owned(),
            "device".to_owned()
        ]
    );
    assert!(invocation.contains("cwd:"));
    assert!(invocation
        .lines()
        .any(|line| line.contains("hermes-cli-login-")));
    assert_eq!(
        invocation
            .lines()
            .find_map(|line| line.strip_prefix("login_dir:"))
            .unwrap_or(""),
        login_dir.to_string_lossy()
    );

    let empty = session.submit("   ").err().expect("empty code refused");
    assert_eq!(empty.status_code(), 409);
    assert_eq!(
        empty.detail(),
        "The sign-in is no longer waiting for a code"
    );
    session.submit("654321").expect("submit code");
    let approved = wait_for_status(&session, "approved");
    assert_eq!(approved.account, CLI_LOGIN_NEW);
    assert!(approved
        .cli_message
        .as_deref()
        .unwrap_or("")
        .contains("Code accepted: 654321"));
    assert!(login_dir.is_dir(), "successful new login dir is kept");
    let after_exit = session
        .submit("111111")
        .err()
        .expect("exited process refuses");
    assert_eq!(after_exit.status_code(), 409);

    let unknown = start_cli_login(&profile, "spawn-cli", "row-unknown", &home.home, Some(&env))
        .err()
        .expect("unknown account refused");
    assert_eq!(unknown.status_code(), 404);
    assert_eq!(
        unknown.detail(),
        "That account has no sign-in folder Hermes can use"
    );

    let mut no_dir = profile.clone();
    no_dir.login_dir_env_var.clear();
    let refusal = start_cli_login(&no_dir, "spawn-cli", CLI_LOGIN_NEW, &home.home, Some(&env))
        .err()
        .expect("account add without login_dir refused");
    assert_eq!(refusal.status_code(), 400);
    assert_eq!(
        refusal.detail(),
        "spawn-cli keeps one login per profile; it cannot add accounts"
    );

    let missing = ExternalProcessProfile::from_value(&json!({
        "name": "spawn-missing-cli",
        "auth_type": "external_process",
        "display_name": "Spawn Missing",
        "process_command": temp.path().join("missing-cli").to_string_lossy().into_owned(),
        "login_args": ["login"]
    }))
    .unwrap();
    let missing_error = start_cli_login(
        &missing,
        "spawn-missing-cli",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .err()
    .expect("missing command refused");
    assert_eq!(missing_error.status_code(), 400);
    assert!(missing_error.detail().contains("Spawn Missing needs the"));
    assert!(missing_error
        .detail()
        .contains("Install it, then try again."));
}

#[cfg(unix)]
#[test]
fn split_url_stays_unpublished_until_a_following_character_arrives() {
    let (home, temp) = profile_home("split-url");
    let script = temp.path().join("split-cli");
    write_script(
        &script,
        r#"#!/bin/sh
printf 'Visit https://login.example/partial'
sleep 0.6
printf '?state=split123\n'
sleep 0.05
exit 0
"#,
    );
    let profile = ExternalProcessProfile::from_value(&json!({
        "name": "split-cli",
        "auth_type": "external_process",
        "process_command": script.to_string_lossy().into_owned(),
        "login_args": ["login"]
    }))
    .unwrap();
    let env = test_env();
    let session = start_cli_login(
        &profile,
        "split-cli",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .expect("start split session");
    let early = session.poll();
    assert_eq!(early.auth_url, None, "split URL must not publish");
    wait_until("complete split URL", || session.poll().auth_url.is_some());
    let complete = session.poll().auth_url.expect("complete URL");
    assert_eq!(complete, "https://login.example/partial?state=split123");
    assert!(complete.starts_with("https://login.example/partial"));
    wait_for_status(&session, "approved");
}

#[cfg(unix)]
#[test]
fn timeout_cancel_failure_and_redaction_map_to_session_states() {
    let (home, temp) = profile_home("failure");
    let env = test_env();

    let timeout_script = temp.path().join("timeout-cli");
    write_script(
        &timeout_script,
        "#!/bin/sh\nprintf 'waiting for browser\\n'\nsleep 5\nexit 0\n",
    );
    let timeout_profile = ExternalProcessProfile::from_value(&json!({
        "name": "timeout-cli",
        "auth_type": "external_process",
        "process_command": timeout_script.to_string_lossy().into_owned(),
        "login_args": ["login"],
        "login_dir_env_var": "TIMEOUT_LOGIN_DIR",
        "login_timeout_ms": 80
    }))
    .unwrap();
    let timeout_session = start_cli_login(
        &timeout_profile,
        "timeout-cli",
        CLI_LOGIN_NEW,
        &home.home,
        Some(&env),
    )
    .expect("start timeout session");
    let timeout_dir = timeout_session
        .login_dir()
        .expect("created dir")
        .to_path_buf();
    let timed_out = wait_for_status(&timeout_session, "error");
    assert_eq!(
        timed_out.error_message.as_deref(),
        Some("The sign-in timed out. Start it again.")
    );
    assert!(!timeout_dir.exists(), "failed new login dir is removed");

    let cancel_script = temp.path().join("cancel-cli");
    write_script(
        &cancel_script,
        "#!/bin/sh\nprintf 'waiting for browser\\n'\nsleep 5\nexit 0\n",
    );
    let cancel_profile = ExternalProcessProfile::from_value(&json!({
        "name": "cancel-cli",
        "auth_type": "external_process",
        "process_command": cancel_script.to_string_lossy().into_owned(),
        "login_args": ["login"],
        "login_timeout_ms": 5000
    }))
    .unwrap();
    let cancel_session = start_cli_login(
        &cancel_profile,
        "cancel-cli",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .expect("start cancel session");
    assert_eq!(cancel_session.poll().status, "pending");
    let started = Instant::now();
    cancel_session.cancel();
    let cancelled = wait_for_status(&cancel_session, "cancelled");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(cancelled.error_message, None);
    let late_submit = cancel_session
        .submit("123456")
        .err()
        .expect("cancelled refuses");
    assert_eq!(late_submit.status_code(), 409);

    let fail_script = temp.path().join("fail-cli");
    write_script(
        &fail_script,
        r#"#!/bin/sh
printf 'Sign-in failed for super-secret-value https://login.example/auth?state=secret123\n'
exit 3
"#,
    );
    let fail_profile = ExternalProcessProfile::from_value(&json!({
        "name": "fail-cli",
        "auth_type": "external_process",
        "process_command": fail_script.to_string_lossy().into_owned(),
        "login_args": ["login"],
        "login_env": {"CLI_TOKEN": "super-secret-value"}
    }))
    .unwrap();
    let fail_session = start_cli_login(
        &fail_profile,
        "fail-cli",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .expect("start fail session");
    let failed = wait_for_status(&fail_session, "error");
    let message = failed.error_message.as_deref().unwrap_or("");
    assert_eq!(message, "Sign-in failed for [REDACTED]");
    assert!(!message.contains("super-secret-value"));
    assert!(!message.contains("https://"));
    assert!(!message.contains("secret123"));
    assert!(!message.contains("state="));

    let bare_fail_script = temp.path().join("bare-fail-cli");
    write_script(
        &bare_fail_script,
        "#!/bin/sh\nprintf 'https://login.example/auth\\n'\nexit 4\n",
    );
    let bare_profile = ExternalProcessProfile::from_value(&json!({
        "name": "bare-fail-cli",
        "auth_type": "external_process",
        "process_command": bare_fail_script.to_string_lossy().into_owned(),
        "login_args": ["login"]
    }))
    .unwrap();
    let bare_session = start_cli_login(
        &bare_profile,
        "bare-fail-cli",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .expect("start bare fail session");
    let bare_failed = wait_for_status(&bare_session, "error");
    assert_eq!(
        bare_failed.error_message.as_deref(),
        Some("The sign-in did not finish (exit code 4).")
    );

    let not_supported = start_cli_login(
        &ExternalProcessProfile::from_value(
            &json!({"name": "none", "process_command": "/bin/true"}),
        )
        .unwrap(),
        "none",
        CLI_LOGIN_PRIMARY,
        &home.home,
        Some(&env),
    )
    .err()
    .expect("no login_args refused");
    assert_eq!(not_supported.status_code(), 400);
    assert_eq!(not_supported.detail(), "none has no sign-in Hermes can run");
    assert_eq!(CliLoginError::Conflict("x".to_owned()).status_code(), 409);
}

#[cfg(unix)]
struct HttpHarness {
    addr: SocketAddr,
    token: String,
    shutdown: ShutdownToken,
    join: tokio::task::JoinHandle<Result<(), AppError>>,
}

#[cfg(unix)]
impl HttpHarness {
    async fn start(home: ProfileHome) -> Self {
        let mut config = WebServerConfig::new(home);
        config.read_timeout = Duration::from_secs(5);
        config.turn_timeout = Duration::from_secs(20);
        let server = WebServer::new(config);
        let token = server.token().to_owned();
        let runtime = server.bind().await.expect("bind");
        let addr = runtime.local_addr();
        let shutdown = runtime.shutdown_handle();
        let join =
            tokio::spawn(async move { runtime.run_until(std::future::pending::<()>()).await });
        Self {
            addr,
            token,
            shutdown,
            join,
        }
    }

    async fn stop(self) {
        self.shutdown.shutdown();
        let _ = timeout(Duration::from_secs(5), self.join).await;
    }
}

#[cfg(unix)]
struct HttpResult {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[cfg(unix)]
impl HttpResult {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON response")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[cfg(unix)]
async fn http_request(
    harness: &HttpHarness,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResult {
    let body_bytes = body
        .map(|value| serde_json::to_vec(value).expect("JSON body"))
        .unwrap_or_default();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut raw = request.into_bytes();
    raw.extend_from_slice(&body_bytes);
    let bytes = timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(harness.addr).await.expect("connect");
        stream.write_all(&raw).await.expect("write request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read response");
        response
    })
    .await
    .expect("HTTP response timed out");
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response header terminator");
    let head = std::str::from_utf8(&bytes[..split]).expect("UTF-8 head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split(' ')
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    HttpResult {
        status,
        headers,
        body: bytes[split + 4..].to_vec(),
    }
}

#[cfg(unix)]
async fn http_json(
    harness: &HttpHarness,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value, Vec<(String, String)>) {
    let result = http_request(harness, method, path, Some(&harness.token), body).await;
    let json = result.json();
    (result.status, json, result.headers)
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_routes_start_poll_submit_cancel_accounts_and_compat() {
    let (home, temp) = profile_home("routes");
    let script = temp.path().join("route-cli");
    write_script(
        &script,
        r#"#!/bin/sh
printf 'Visit https://login.example/route?state=route123\n'
"$BROWSER" 'https://callback.example/route'
IFS= read -r code
printf 'Entered: %s\n' "$code"
sleep 0.15
exit 0
"#,
    );
    register_external_profile(
        ExternalProcessProfile::from_value(&json!({
            "name": "seam-route-cli",
            "auth_type": "external_process",
            "display_name": "Seam Route CLI",
            "process_command": script.to_string_lossy().into_owned(),
            "login_args": ["login"],
            "login_dir_env_var": "SEAM_ROUTE_DIR"
        }))
        .unwrap(),
    );

    let cancel_script = temp.path().join("route-cancel-cli");
    write_script(
        &cancel_script,
        "#!/bin/sh\nprintf 'Waiting...\\n'\nsleep 5\nexit 0\n",
    );
    register_external_profile(
        ExternalProcessProfile::from_value(&json!({
            "name": "seam-route-cancel",
            "auth_type": "external_process",
            "process_command": cancel_script.to_string_lossy().into_owned(),
            "login_args": ["login"],
            "login_timeout_ms": 5000
        }))
        .unwrap(),
    );

    let missing_script = temp.path().join("route-missing-cli");
    register_external_profile(
        ExternalProcessProfile::from_value(&json!({
            "name": "seam-route-missing",
            "auth_type": "external_process",
            "display_name": "Missing Route CLI",
            "process_command": missing_script.to_string_lossy().into_owned(),
            "login_args": ["login"]
        }))
        .unwrap(),
    );

    register_external_profile(
        ExternalProcessProfile::from_value(&json!({
            "name": "seam-route-manual",
            "auth_type": "external_process",
            "process_command": "/bin/true"
        }))
        .unwrap(),
    );

    let harness = HttpHarness::start(home).await;

    let catalog = http_request(
        &harness,
        "GET",
        "/api/providers/oauth",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(
        catalog.status,
        200,
        "catalog: {}",
        String::from_utf8_lossy(&catalog.body)
    );
    let catalog_json = catalog.json();
    let card = catalog_json["providers"]
        .as_array()
        .expect("providers array")
        .iter()
        .find(|card| card["id"] == json!("seam-route-cli"))
        .expect("route card");
    assert_eq!(card["name"], json!("Seam Route CLI"));
    assert_eq!(card["flow"], json!("external"));
    assert_eq!(card["cli_login"]["accounts"], json!(true));
    assert!(card.get("cli_missing").is_none());
    let missing_card = catalog_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["id"] == json!("seam-route-missing"))
        .expect("missing card");
    assert!(missing_card["cli_missing"]
        .as_str()
        .unwrap_or("")
        .contains("Missing Route CLI needs the"));

    let accounts = http_request(
        &harness,
        "GET",
        "/api/providers/oauth/seam-route-cli/accounts",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(accounts.status, 200);
    assert_eq!(
        accounts.json(),
        json!({"provider": "seam-route-cli", "accounts": []})
    );
    let remove_unknown = http_request(
        &harness,
        "DELETE",
        "/api/providers/oauth/seam-route-cli/accounts/row-1",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(remove_unknown.status, 404);
    assert_eq!(remove_unknown.json()["detail"], json!("No such account"));

    let (start_status, start_json, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-cli/start",
        Some(&json!({})),
    )
    .await;
    assert_eq!(start_status, 200, "start: {start_json}");
    assert_eq!(start_json["flow"], json!("cli_login"));
    assert_eq!(start_json["account"], json!("primary"));
    assert_eq!(start_json["expires_in"], json!(900));
    assert_eq!(start_json["poll_interval"], json!(1));
    let session_id = start_json["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let poll_path = format!("/api/providers/oauth/seam-route-cli/poll/{session_id}");
    let mut poll_json = json!({});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let (status, body, _) = http_json(&harness, "GET", &poll_path, None).await;
        assert_eq!(status, 200, "poll: {body}");
        poll_json = body;
        if poll_json["auth_url"].as_str().is_some() && poll_json["callback_url"].as_str().is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "poll never published URLs: {poll_json}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(poll_json["status"], json!("pending"));
    assert_eq!(
        poll_json["auth_url"],
        json!("https://login.example/route?state=route123")
    );
    assert_eq!(
        poll_json["callback_url"],
        json!("https://callback.example/route")
    );

    let (submit_status, submit_json, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-cli/submit",
        Some(&json!({"session_id": session_id, "code": "654321"})),
    )
    .await;
    assert_eq!(submit_status, 200, "submit: {submit_json}");
    assert_eq!(submit_json, json!({"ok": true, "status": "pending"}));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let (status, body, _) = http_json(&harness, "GET", &poll_path, None).await;
        assert_eq!(status, 200, "poll: {body}");
        poll_json = body;
        if poll_json["status"] == json!("approved") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session never approved: {poll_json}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(poll_json["cli_message"]
        .as_str()
        .unwrap_or("")
        .contains("Entered: 654321"));
    assert!(poll_json["error_message"].is_null());

    let (late_status, late_json, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-cli/submit",
        Some(&json!({"session_id": session_id, "code": "111111"})),
    )
    .await;
    assert_eq!(late_status, 409);
    assert_eq!(
        late_json["detail"],
        json!("The sign-in is no longer waiting for a code")
    );

    let remove = http_request(
        &harness,
        "DELETE",
        &format!("/api/providers/oauth/sessions/{session_id}"),
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(remove.status, 200);
    assert_eq!(remove.json()["ok"], json!(true));
    let remove_again = http_request(
        &harness,
        "DELETE",
        &format!("/api/providers/oauth/sessions/{session_id}"),
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(remove_again.status, 200);
    assert_eq!(remove_again.json()["ok"], json!(false));
    assert_eq!(remove_again.json()["message"], json!("session not found"));

    let (cancel_start_status, cancel_start, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-cancel/start",
        None,
    )
    .await;
    assert_eq!(cancel_start_status, 200, "cancel start: {cancel_start}");
    let cancel_id = cancel_start["session_id"].as_str().unwrap().to_owned();
    let cancel_delete = http_request(
        &harness,
        "DELETE",
        &format!("/api/providers/oauth/sessions/{cancel_id}"),
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(cancel_delete.status, 200);
    assert_eq!(cancel_delete.json()["ok"], json!(true));
    let gone = http_request(
        &harness,
        "GET",
        &format!("/api/providers/oauth/seam-route-cancel/poll/{cancel_id}"),
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(gone.status, 404);
    assert_eq!(gone.json()["detail"], json!("Session not found or expired"));

    let (missing_status, missing_json, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-missing/start",
        Some(&json!({})),
    )
    .await;
    assert_eq!(missing_status, 400, "missing start: {missing_json}");
    assert!(missing_json["detail"]
        .as_str()
        .unwrap_or("")
        .contains("Missing Route CLI needs the"));

    let manual_accounts = http_request(
        &harness,
        "GET",
        "/api/providers/oauth/seam-route-manual/accounts",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(manual_accounts.status, 400);
    assert_eq!(
        manual_accounts.json()["detail"],
        json!("seam-route-manual has no sign-in Hermes can run")
    );
    let (manual_start_status, manual_start, _) = http_json(
        &harness,
        "POST",
        "/api/providers/oauth/seam-route-manual/start",
        Some(&json!({})),
    )
    .await;
    assert_eq!(manual_start_status, 400);
    assert!(manual_start["detail"]
        .as_str()
        .unwrap_or("")
        .contains("uses an external CLI; run `hermes auth add seam-route-manual` manually"));

    let unregistered = http_request(
        &harness,
        "GET",
        "/api/providers/oauth/no-profile-seam/accounts",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(unregistered.status, 400);
    assert_eq!(
        unregistered.json()["detail"],
        json!("no-profile-seam has no sign-in Hermes can run")
    );
    let unregistered_delete = http_request(
        &harness,
        "DELETE",
        "/api/providers/oauth/no-profile-seam/accounts/row-1",
        Some(&harness.token),
        None,
    )
    .await;
    assert_eq!(unregistered_delete.status, 400);
    assert_eq!(
        unregistered_delete.json()["detail"],
        json!("no-profile-seam has no sign-in Hermes can run")
    );
    let wrong_method = http_request(
        &harness,
        "POST",
        "/api/providers/oauth/no-profile-seam/accounts",
        Some(&harness.token),
        Some(&json!({})),
    )
    .await;
    assert_eq!(wrong_method.status, 405);
    assert_eq!(wrong_method.header("allow"), Some("GET"));
    let no_auth = http_request(
        &harness,
        "GET",
        "/api/providers/oauth/no-profile-seam/accounts",
        None,
        None,
    )
    .await;
    assert_eq!(no_auth.status, 401);

    harness.stop().await;
}
