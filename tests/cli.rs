use hermes_agent_rs::cli;
use hermes_agent_rs::config;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn run_cli(args: &[&str]) -> Result<String, String> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    cli::parse(args)
        .map_err(|error| error.to_string())
        .and_then(|cli| cli::execute(cli).map_err(|error| error.to_string()))
}

fn temp_home(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("hermes-rs-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

struct CliFixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl CliFixtureServer {
    fn finish(self) -> Vec<Value> {
        self.join.join().expect("loopback fixture server failed");
        self.requests
            .try_iter()
            .map(|request| {
                let header_end = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .expect("captured request headers");
                serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
            })
            .collect()
    }
}

fn cli_fixture_server(responses: Vec<String>) -> CliFixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read provider request");
            sender.send(request).expect("capture provider request");
            let _ = stream.write_all(response.as_bytes());
        }
    });
    CliFixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

fn cli_http_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn cli_tool_call_body(id: &str, name: &str, arguments: &str) -> String {
    cli_http_response(
        &json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    )
}

fn cli_final_body(content: &str) -> String {
    cli_http_response(
        &json!({
            "choices": [{
                "message": {"content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    )
}

#[test]
fn project_cli_reaches_the_profile_bound_project_tool() {
    let _env_guard = env_lock();
    let root = temp_home("project-cli");
    std::env::set_var("HERMEX_HOME", &root);

    let created = run_cli(&[
        "hermes",
        "project",
        "create",
        "Rust Port",
        "--path",
        root.to_str().unwrap(),
    ])
    .unwrap();
    let created: Value = serde_json::from_str(&created).unwrap();
    assert_eq!(created["success"], true);
    assert_eq!(created["name"], "Rust Port");

    let listed = run_cli(&["hermes", "project", "list", "--json"]).unwrap();
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1);

    let slug = listed["projects"][0]["slug"].as_str().unwrap().to_owned();
    let shown = run_cli(&["hermes", "project", "show", &slug]).unwrap();
    let shown: Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown["slug"], slug);

    let switched = run_cli(&["hermes", "project", "switch", &slug]).unwrap();
    let switched: Value = serde_json::from_str(&switched).unwrap();
    assert_eq!(switched["success"], true);
    assert_eq!(switched["slug"], slug);

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn config_round_trip_and_profile_isolation() {
    let root = temp_home("config");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    let beta =
        ProfileHome::resolve_from(Some("beta"), Some(root.clone().into_os_string()), None).unwrap();
    alpha.ensure().unwrap();
    beta.ensure().unwrap();
    config::set(&alpha, "model.provider", "mock").unwrap();
    config::set(&alpha, "model.default", "alpha-model").unwrap();
    assert_eq!(
        config::get(&config::load(&alpha, false).unwrap(), "model.provider")
            .unwrap()
            .as_str(),
        Some("mock")
    );
    assert!(config::get(&config::load(&beta, false).unwrap(), "model.provider").is_none());
    assert!(config::unset(&alpha, "model.default").unwrap());
    assert!(config::get(&config::load(&alpha, false).unwrap(), "model.default").is_none());
}

#[test]
fn unsupported_provider_fails_closed() {
    let value: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: not-a-provider\n  default: gpt\n").unwrap();
    let error = provider::route(&value, None, None).unwrap_err().to_string();
    assert!(error.contains("unsupported provider"));
    // OpenAI is a supported upstream provider (catalog `openai-api`).
    let openai: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: openai\n  default: gpt-6.2-sol\n").unwrap();
    let route = provider::route(&openai, None, None).expect("openai route resolves");
    assert_eq!(route.provider, "openai-api");
    let error = provider::route_with_base_url(
        &serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        Some("custom"),
        Some("local"),
        Some("http://example.invalid:8080/v1"),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("loopback"));
}

#[test]
fn local_chat_persists_in_the_selected_profile() {
    let _env_guard = env_lock();
    let root = temp_home("chat");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    alpha.ensure().unwrap();
    assert!(
        alpha.home.is_dir(),
        "alpha home was not created: {}",
        alpha.home.display()
    );
    config::set(&alpha, "model.provider", "mock").unwrap();
    std::env::set_var("HERMEX_HOME", &root);
    let args = vec![
        OsString::from("hermes"),
        OsString::from("-p"),
        OsString::from("alpha"),
        OsString::from("chat"),
        OsString::from("-q"),
        OsString::from("hello"),
        OsString::from("--provider"),
        OsString::from("mock"),
        OsString::from("-Q"),
    ];
    let output = cli::execute(cli::parse(args).unwrap()).unwrap();
    assert_eq!(output, "mock: hello\n");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    assert!(alpha.state_path().is_file());
    assert!(!root.join("profiles/beta/state.db").exists());
    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn gateway_cli_requires_explicit_bind_and_supports_ticket_issue_flag() {
    assert!(cli::parse(["hermes", "gateway"]).is_err());
    let parsed = cli::parse([
        "hermes",
        "gateway",
        "--bind",
        "127.0.0.1:8765",
        "--control-socket",
        "/tmp/hermes-test-gateway.sock",
        "--readiness",
        "/tmp/hermes-test-readiness.json",
        "--issue-ticket",
    ])
    .unwrap();
    assert!(matches!(parsed.command, Some(cli::Command::Gateway(args)) if args.issue_ticket));
}

#[test]
fn gateway_cli_requires_provider_base_and_model_together() {
    let base = vec![
        "hermes",
        "gateway",
        "--bind",
        "127.0.0.1:8765",
        "--control-socket",
        "/tmp/hermes-test-gateway.sock",
        "--readiness",
        "/tmp/hermes-test-readiness.json",
    ];
    assert!(cli::parse(base.clone()).is_ok());
    let mut missing_model = base.clone();
    missing_model.extend(["--provider-base-url", "http://127.0.0.1:8080"]);
    assert!(cli::parse(missing_model).is_err());
    let mut missing_base = base.clone();
    missing_base.extend(["--provider-model", "gateway-fixture"]);
    assert!(cli::parse(missing_base).is_err());

    let mut configured = base;
    configured.extend([
        "--provider-base-url",
        "http://127.0.0.1:8080",
        "--provider-model",
        "gateway-fixture",
    ]);
    let parsed = cli::parse(configured).unwrap();
    match parsed.command {
        Some(cli::Command::Gateway(args)) => {
            assert_eq!(
                args.provider_base_url.as_deref(),
                Some("http://127.0.0.1:8080")
            );
            assert_eq!(args.provider_model.as_deref(), Some("gateway-fixture"));
            assert_eq!(args.provider_timeout_ms, 5000);
            assert_eq!(args.turn_timeout_ms, 60000);
        }
        _ => panic!("gateway command expected"),
    }
}

#[test]
fn gateway_issue_ticket_rejects_unprotected_cli_handoff_without_exposing_a_token() {
    let _env_guard = env_lock();
    let root = temp_home("ticket-output");
    std::env::set_var("HERMEX_HOME", &root);
    let cli = cli::parse([
        "hermes",
        "gateway",
        "--bind",
        "127.0.0.1:8765",
        "--control-socket",
        "/tmp/hermes-ticket-output.sock",
        "--readiness",
        "/tmp/hermes-ticket-output.json",
        "--issue-ticket",
    ])
    .unwrap();
    let error = cli::execute(cli).unwrap_err().to_string();
    std::env::remove_var("HERMEX_HOME");
    assert!(error.contains("no protected credential handoff"));
    assert!(!error.contains("eyJ"));
}

#[cfg(unix)]
#[test]
fn profile_marker_and_random_temp_paths_do_not_follow_symlinks() {
    let _env_guard = env_lock();
    use std::os::unix::fs::symlink;

    let root = temp_home("profile-file-safety");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    alpha.ensure().unwrap();

    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, root.join("active_profile")).unwrap();
    std::env::set_var("HERMEX_HOME", &root);
    let rejected = cli::execute(cli::parse(["hermes", "profile", "use", "alpha"]).unwrap());
    assert!(rejected.is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    fs::remove_file(root.join("active_profile")).unwrap();

    let predictable = root.join(format!(".active_profile.tmp-{}", std::process::id()));
    symlink(&outside, &predictable).unwrap();
    let output = cli::execute(cli::parse(["hermes", "profile", "use", "alpha"]).unwrap()).unwrap();
    std::env::remove_var("HERMEX_HOME");
    assert_eq!(output, "active profile: alpha\n");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert!(predictable.is_symlink());
    assert_eq!(
        fs::read_to_string(root.join("active_profile")).unwrap(),
        "alpha"
    );

    let outside_profile = root.with_file_name(format!(
        "{}-outside-profile",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&outside_profile).unwrap();
    let beta_target = root.join("profiles/beta");
    symlink(&outside_profile, &beta_target).unwrap();
    let rejected_target = cli::execute(cli::parse(["hermes", "profile", "use", "beta"]).unwrap());
    std::env::remove_var("HERMEX_HOME");
    assert!(rejected_target.is_err());
    assert!(outside_profile.is_dir());
}

#[cfg(unix)]
#[test]
fn profile_root_validation_rejects_a_symlinked_configured_root() {
    use std::os::unix::fs::symlink;

    let base = temp_home("profile-root-validation");
    let real = base.join("real");
    let alias = base.join("alias");
    fs::create_dir_all(&real).unwrap();
    symlink(&real, &alias).unwrap();
    let selected =
        ProfileHome::resolve_from(Some("alpha"), Some(alias.into_os_string()), None).unwrap();
    assert!(selected.ensure().is_err());
}

#[test]
fn tools_cli_lists_and_dispatches_through_the_production_runtime() {
    let _env_guard = env_lock();
    let root = temp_home("tools-cli");
    std::env::set_var("HERMEX_HOME", &root);

    let listed = run_cli(&["hermes", "tools", "list", "--json"]).unwrap();
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["count"], 89);
    assert!(listed["names"]
        .as_array()
        .unwrap()
        .contains(&json!("port_probe_echo")));
    assert!(listed["names"]
        .as_array()
        .unwrap()
        .contains(&json!("todo_list")));
    for web_tool in ["web_search", "web_extract", "jina_extract"] {
        assert!(listed["names"]
            .as_array()
            .unwrap()
            .contains(&json!(web_tool)));
    }
    let echo = listed["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["function"]["name"] == "port_probe_echo")
        .expect("echo definition is listed");
    assert_eq!(echo["type"], "function");
    assert_eq!(
        echo["function"]["parameters"]["additionalProperties"],
        false
    );
    assert_eq!(
        echo["function"]["parameters"]["required"],
        json!(["message"])
    );
    assert_eq!(
        echo["function"]["parameters"]["properties"]["message"]["type"],
        "string"
    );
    assert_eq!(listed["catalogue"]["oracle_tool_count"], 85);
    assert_eq!(listed["catalogue"]["classes"]["catalog_only"], 1);
    assert_eq!(listed["catalogue"]["classes"]["user_path_integrated"], 41);
    assert_eq!(
        listed["catalogue"]["classes"]["contract_complete_host_unavailable"],
        18
    );
    assert_eq!(
        listed["catalogue"]["classes"]["contract_complete_external_unavailable"],
        24
    );
    assert_eq!(listed["catalogue"]["classes"]["dispatchable"], 1);
    assert_eq!(
        listed["catalogue"]["classes"]
            .as_object()
            .expect("class counts")
            .values()
            .map(|value| value.as_u64().expect("class count"))
            .sum::<u64>(),
        85
    );

    let called = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_echo",
        "--arguments",
        r#"{"message":"hello","uppercase":true}"#,
    ])
    .unwrap();
    let called: Value = serde_json::from_str(&called).unwrap();
    assert_eq!(called["tool"], "port_probe_echo");
    assert_eq!(called["status"], "ok");
    assert_eq!(called["truncated"], false);
    let content: Value = serde_json::from_str(called["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["echo"], "HELLO");

    let todo_write = run_cli(&[
        "hermes",
        "tools",
        "call",
        "todo_list",
        "--arguments",
        r#"{"todos":[{"id":"1","content":"parity","status":"in_progress"},{"id":"2","content":"verify","status":"pending"}]}"#,
    ])
    .unwrap();
    let todo_write: Value = serde_json::from_str(&todo_write).unwrap();
    assert_eq!(todo_write["tool"], "todo_list");
    assert_eq!(todo_write["status"], "ok");
    let todo_content: Value =
        serde_json::from_str(todo_write["content"].as_str().unwrap()).unwrap();
    assert_eq!(todo_content["revision"], 1);
    assert_eq!(
        todo_content["todos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|todo| todo["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["1", "2"]
    );

    let todo_read = run_cli(&["hermes", "tools", "call", "todo_list"]).unwrap();
    let todo_read: Value = serde_json::from_str(&todo_read).unwrap();
    let todo_read_content: Value =
        serde_json::from_str(todo_read["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        todo_read_content["revision"], 0,
        "each tools call starts a fresh runtime store"
    );

    let process_list = run_cli(&[
        "hermes",
        "tools",
        "call",
        "process_manage",
        "--arguments",
        r#"{"action":"list"}"#,
    ])
    .unwrap();
    let process_list: Value = serde_json::from_str(&process_list).unwrap();
    assert_eq!(process_list["tool"], "process_manage");
    assert_eq!(process_list["status"], "ok");
    let process_content: Value =
        serde_json::from_str(process_list["content"].as_str().unwrap()).unwrap();
    assert_eq!(process_content, json!({"processes": []}));
    let process_kill = run_cli(&[
        "hermes",
        "tools",
        "call",
        "process_manage",
        "--arguments",
        r#"{"action":"kill","session_id":"proc_4dae56ca81f6"}"#,
    ])
    .unwrap();
    let process_kill: Value = serde_json::from_str(&process_kill).unwrap();
    assert_eq!(process_kill["status"], "ok");
    let process_kill_content: Value =
        serde_json::from_str(process_kill["content"].as_str().unwrap()).unwrap();
    assert_eq!(process_kill_content["status"], "not_found");
    assert_eq!(
        process_kill_content["error"],
        "No process with ID proc_4dae56ca81f6"
    );

    let error = run_cli(&["hermes", "tools", "call", "not_a_tool"]).unwrap_err();
    assert!(error.contains("unknown_tool"), "{error}");
    let error = run_cli(&["hermes", "tools", "call", "terminal"]).unwrap_err();
    assert!(error.contains("missing_argument"), "{error}");
    let error = run_cli(&[
        "hermes",
        "tools",
        "call",
        "terminal",
        "--arguments",
        r#"{"command":"true","background":true}"#,
    ])
    .unwrap_err();
    assert!(error.contains("provider_unavailable"), "{error}");
    assert!(error.contains("persistent agent runtime"), "{error}");
    let error = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_echo",
        "--arguments",
        r#"{"message":"hello","unexpected":true}"#,
    ])
    .unwrap_err();
    assert!(error.contains("unknown_argument"), "{error}");
    let error = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_echo",
        "--arguments",
        "not-json",
    ])
    .unwrap_err();
    assert!(error.contains("invalid_arguments"), "{error}");
    let error = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_secret",
        "--scope",
        "hosted",
        "--arguments",
        r#"{"token":"fixture"}"#,
    ])
    .unwrap_err();
    assert!(error.contains("unauthorized_scope"), "{error}");
    let error = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_slow",
        "--timeout-ms",
        "5",
        "--arguments",
        r#"{"millis":5000}"#,
    ])
    .unwrap_err();
    assert!(error.contains("timeout"), "{error}");

    let bounded = run_cli(&[
        "hermes",
        "tools",
        "call",
        "port_probe_big",
        "--arguments",
        r#"{"size":100000}"#,
    ])
    .unwrap();
    let bounded: Value = serde_json::from_str(&bounded).unwrap();
    assert_eq!(bounded["status"], "ok");
    assert_eq!(bounded["truncated"], true);
    assert_eq!(bounded["redacted"], true);

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn chat_tools_flag_executes_the_bounded_loop_and_persists_once() {
    let _env_guard = env_lock();
    let root = temp_home("chat-tools");
    std::env::set_var("HERMEX_HOME", &root);
    let server = cli_fixture_server(vec![
        cli_tool_call_body(
            "call_cli",
            "port_probe_echo",
            r#"{"message":"cli","uppercase":true}"#,
        ),
        cli_final_body("cli tool done"),
    ]);

    let output = run_cli(&[
        "hermes",
        "chat",
        "-q",
        "echo please",
        "--provider",
        "custom",
        "--base-url",
        &server.base_url,
        "--model",
        "fixture-model",
        "--tools",
        "--max-tool-rounds",
        "2",
        "-Q",
    ])
    .expect("chat --tools succeeds");
    assert_eq!(output, "cli tool done\n");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["messages"][2]["role"], "assistant");
    assert_eq!(requests[1]["messages"][3]["role"], "tool");
    let content: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("tool content"),
    )
    .expect("tool content JSON");
    assert_eq!(content["echo"], "CLI");

    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .unwrap();
    let store = SessionStore::open(&home).unwrap();
    let session = store.list(10).unwrap()[0].id.clone();
    let resumed = store.resume(&session).unwrap();
    assert_eq!(
        resumed
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(resumed.messages[3].content, "cli tool done");

    std::env::remove_var("HERMEX_HOME");
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn chat_tools_default_path_does_not_advertise_or_run_clarify() {
    let _env_guard = env_lock();
    let root = temp_home("chat-tools-clarify-default");
    std::env::set_var("HERMEX_HOME", &root);
    let server = cli_fixture_server(vec![
        cli_tool_call_body(
            "call_clarify",
            "clarify",
            r#"{"questions":[{"question":"Deploy?","choices":["yes","no"]}]}"#,
        ),
        cli_final_body("clarify blocked"),
    ]);

    // The provider asks for clarify on the ordinary `hermes chat --tools` path. The runtime
    // must refuse it as a catalogued-but-not-implemented tool, record the bounded error, and
    // continue the loop without parking on a control or fabricating an answer.
    let output = run_cli(&[
        "hermes",
        "chat",
        "-q",
        "ask me",
        "--provider",
        "custom",
        "--base-url",
        &server.base_url,
        "--model",
        "fixture-model",
        "--tools",
        "--max-tool-rounds",
        "2",
        "-Q",
    ])
    .expect("chat --tools completes without a clarify host");
    assert_eq!(output, "clarify blocked\n");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let definitions = requests[0]["tools"].as_array().expect("tools array");
    assert!(
        definitions
            .iter()
            .all(|definition| definition["function"]["name"] != "clarify"),
        "the default tool path must not advertise clarify"
    );
    let result: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("tool result content"),
    )
    .expect("tool result JSON");
    assert_eq!(result["code"], "not_implemented");
    assert!(result["error"].as_str().unwrap().contains("catalogued"));
    assert!(result.get("responses").is_none());

    std::env::remove_var("HERMEX_HOME");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn chat_tools_executes_todo_list_and_reads_its_state_in_the_same_turn() {
    let _env_guard = env_lock();
    let root = temp_home("chat-tools-todo");
    std::env::set_var("HERMEX_HOME", &root);
    let server = cli_fixture_server(vec![
        cli_tool_call_body(
            "call_todo_write",
            "todo_list",
            r#"{"todos":[{"id":"1","content":"plan","status":"completed"},{"id":"2","content":"verify","status":"pending"},{"id":"3","content":"ship","status":"in_progress"}]}"#,
        ),
        cli_tool_call_body("call_todo_read", "todo_list", "{}"),
        cli_final_body("todo loop done"),
    ]);

    let output = run_cli(&[
        "hermes",
        "chat",
        "-q",
        "plan it",
        "--provider",
        "custom",
        "--base-url",
        &server.base_url,
        "--model",
        "fixture-model",
        "--tools",
        "--max-tool-rounds",
        "3",
        "-Q",
    ])
    .expect("chat --tools executes todo_list");
    assert_eq!(output, "todo loop done\n");

    let requests = server.finish();
    assert_eq!(requests.len(), 3);
    let written: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("write tool content"),
    )
    .expect("write tool content JSON");
    assert_eq!(written["revision"], 1);
    assert_eq!(
        written["todos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|todo| todo["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["1", "3", "2"]
    );
    let read_back: Value = serde_json::from_str(
        requests[2]["messages"][5]["content"]
            .as_str()
            .expect("read tool content"),
    )
    .expect("read tool content JSON");
    assert_eq!(read_back, written);

    std::env::remove_var("HERMEX_HOME");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unexpanded_config_preserves_environment_references_while_load_resolves_them() {
    let _env_guard = env_lock();
    let root = temp_home("config-unexpanded");
    std::env::set_var("HERMEX_HOME", &root);
    std::env::set_var("HERMES_RS_EXPANSION_FIXTURE", "resolved-value");
    fs::write(
        root.join("config.yaml"),
        "model:\n  provider: ${HERMES_RS_EXPANSION_FIXTURE}\n",
    )
    .unwrap();
    let home = ProfileHome::resolve(None).unwrap();
    let unexpanded = config::load_unexpanded(&home, false).unwrap();
    assert_eq!(
        config::get(&unexpanded, "model.provider").unwrap().as_str(),
        Some("${HERMES_RS_EXPANSION_FIXTURE}")
    );
    let expanded = config::load(&home, false).unwrap();
    assert_eq!(
        config::get(&expanded, "model.provider").unwrap().as_str(),
        Some("resolved-value")
    );
    std::env::remove_var("HERMES_RS_EXPANSION_FIXTURE");
    std::env::remove_var("HERMES_RS_MCP_UNSET_FIXTURE");
    fs::write(
        root.join("config.yaml"),
        r#"
mcp_servers:
  fixture:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    env:
      FIXTURE_TOKEN: "${HERMES_RS_MCP_UNSET_FIXTURE}"
"#,
    )
    .unwrap();
    let loaded = config::load(&home, false).unwrap();
    assert_eq!(
        config::get(&loaded, "mcp_servers.fixture.env.FIXTURE_TOKEN")
            .unwrap()
            .as_str(),
        Some("${HERMES_RS_MCP_UNSET_FIXTURE}")
    );
    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn mcp_cli_validates_profile_config_and_requires_explicit_enablement() {
    let _env_guard = env_lock();
    let root = temp_home("mcp-cli");
    let root = fs::canonicalize(&root).expect("canonicalize MCP fixture home");
    std::env::set_var("HERMEX_HOME", &root);
    std::env::remove_var("FIXTURE_MCP_TOKEN");
    fs::write(
        root.join("config.yaml"),
        r#"
mcp_servers:
  fixture-files:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools, resources]
    command: fixture-server
    args: ["--root", "workspace", "--token=${FIXTURE_MCP_TOKEN}"]
    cwd: fixtures/files
    env:
      FIXTURE_MODE: readonly
      FIXTURE_MCP_TOKEN: "${FIXTURE_MCP_TOKEN}"
    enabled: true
    timeout_seconds: 30
    trust: untrusted
  disabled-http:
    version: "1.0.0"
    transport: http
    capabilities: [tools]
    url: "https://mcp.example.invalid/rpc"
    enabled: false
"#,
    )
    .unwrap();

    // The config read preserves ${FIXTURE_MCP_TOKEN} and never resolves it. Both
    // manifests are registered and remain inactive without an explicit enable.
    let status = run_cli(&["hermes", "mcp", "status"]).unwrap();
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["declarative"], true);
    assert_eq!(status["external_effects"], false);
    assert_eq!(status["count"], 2);
    assert_eq!(status["active"], 0);
    assert_eq!(status["servers"][0]["name"], "disabled-http");
    assert_eq!(status["servers"][0]["state"], "disabled");
    assert_eq!(status["servers"][0]["reason"], "manifest_disabled");
    assert_eq!(status["servers"][0]["network_required"], true);
    assert_eq!(status["servers"][1]["name"], "fixture-files");
    assert_eq!(status["servers"][1]["state"], "disabled");
    assert_eq!(status["servers"][1]["reason"], "not_explicitly_enabled");
    assert_eq!(status["servers"][1]["external_process"], true);

    let status = run_cli(&["hermes", "mcp", "status", "--enable", "fixture-files"]).unwrap();
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["active"], 1);
    assert_eq!(status["servers"][0]["state"], "disabled");
    assert_eq!(status["servers"][0]["reason"], "manifest_disabled");
    assert_eq!(status["servers"][1]["state"], "active");
    assert_eq!(status["servers"][1]["reason"], Value::Null);

    let error = run_cli(&["hermes", "mcp", "status", "--enable", "unknown-server"]).unwrap_err();
    assert!(error.contains("unknown MCP server"), "{error}");

    fs::write(root.join("config.yaml"), "mcp_servers: [not-a-mapping]\n").unwrap();
    let error = run_cli(&["hermes", "mcp", "status"]).unwrap_err();
    assert!(error.contains("mcp_servers must be a mapping"), "{error}");

    fs::write(
        root.join("config.yaml"),
        r#"
mcp_servers:
  leaky:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    env:
      FIXTURE_TOKEN: "literal-secret-value"
"#,
    )
    .unwrap();
    let error = run_cli(&["hermes", "mcp", "status"]).unwrap_err();
    assert!(error.contains("inline_secret"), "{error}");

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn plugin_cli_validates_registers_and_requires_explicit_consent() {
    let _env_guard = env_lock();
    let root = temp_home("plugin-cli");
    std::env::set_var("HERMEX_HOME", &root);
    let plugin_dir = root.join("fixture-plugin");
    fs::create_dir_all(plugin_dir.join("fixture_plugin")).unwrap();
    let manifest = plugin_dir.join("plugin.yaml");
    fs::write(
        &manifest,
        r#"
name: fixture-plugin
version: "0.1.0"
description: "Synthetic fixture plugin."
kind: standalone
transport: in_process
entrypoint: fixture_plugin/__init__.py
capabilities: [conversation.cards]
provides_tools: [fixture_echo]
provides_hooks: [pre_tool_call]
requires_env: [FIXTURE_TOKEN]
"#,
    )
    .unwrap();
    let manifest_path = manifest.to_str().unwrap();

    let plan = run_cli(&["hermes", "plugins", "inspect", manifest_path]).unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    assert_eq!(plan["declarative"], true);
    assert_eq!(plan["loaded"], false);
    assert_eq!(plan["imported"], false);
    assert_eq!(plan["count"], 1);
    assert_eq!(plan["active"], 0);
    assert_eq!(plan["plugins"][0]["name"], "fixture-plugin");
    assert_eq!(plan["plugins"][0]["state"], "disabled");
    assert_eq!(plan["plugins"][0]["reason"], "not_explicitly_enabled");

    let plan = run_cli(&[
        "hermes",
        "plugins",
        "inspect",
        manifest_path,
        "--enable",
        "fixture-plugin",
    ])
    .unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    assert_eq!(plan["active"], 0);
    assert_eq!(plan["plugins"][0]["state"], "denied");
    assert_eq!(plan["plugins"][0]["reason"], "capabilities_not_granted");
    assert_eq!(
        plan["plugins"][0]["pending_capabilities"],
        json!(["conversation.cards"])
    );

    let plan = run_cli(&[
        "hermes",
        "plugins",
        "inspect",
        manifest_path,
        "--enable",
        "fixture-plugin",
        "--grant",
        "fixture-plugin:conversation.cards",
    ])
    .unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    assert_eq!(plan["active"], 1);
    assert_eq!(plan["plugins"][0]["state"], "active");
    assert_eq!(plan["plugins"][0]["reason"], Value::Null);
    assert_eq!(plan["plugins"][0]["pending_capabilities"], json!([]));

    let error = run_cli(&[
        "hermes",
        "plugins",
        "inspect",
        manifest_path,
        "--grant",
        "fixture-plugin:unknown.capability",
    ])
    .unwrap_err();
    assert!(error.contains("unknown_capability"), "{error}");
    let error = run_cli(&[
        "hermes",
        "plugins",
        "inspect",
        manifest_path,
        "--enable",
        "unknown-plugin",
    ])
    .unwrap_err();
    assert!(error.contains("unknown plugin"), "{error}");
    let error = run_cli(&[
        "hermes",
        "plugins",
        "inspect",
        manifest_path,
        "--grant",
        "fixture-plugin",
    ])
    .unwrap_err();
    assert!(error.contains("<plugin>:<capability>"), "{error}");

    let leaky = plugin_dir.join("leaky.yaml");
    fs::write(
        &leaky,
        r#"
name: leaky-plugin
version: "0.1.0"
description: "Inline secret fixture."
transport: in_process
entrypoint: fixture_plugin/__init__.py
capabilities: [conversation.cards]
requires_env:
  - name: FIXTURE_TOKEN
    value: fixture-secret
"#,
    )
    .unwrap();
    let error = run_cli(&["hermes", "plugins", "inspect", leaky.to_str().unwrap()]).unwrap_err();
    assert!(error.contains("inline_secret"), "{error}");

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn operational_preflights_are_local_deterministic_and_profile_scoped() {
    let _env_guard = env_lock();
    let root = temp_home("operational-preflight");
    std::env::set_var("HERMEX_HOME", &root);

    let first = run_cli(&["hermes", "setup", "--non-interactive"]).unwrap();
    let second = run_cli(&["hermes", "setup", "--non-interactive"]).unwrap();
    assert_eq!(first, second);
    let report: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(report["schema"], "hermes-rs/preflight@1");
    assert_eq!(report["command"], "setup");
    assert_eq!(report["external_effects"], false);
    assert_eq!(report["mutations"], json!([]));
    assert_eq!(report["checks"]["config"]["status"], "missing");
    assert_eq!(report["checks"]["redaction"]["credentials_read"], false);
    assert_eq!(report["checks"]["packaging"]["status"], "ready");
    assert_eq!(report["release"]["version"], "1.1.2");
    assert_eq!(report["release"]["date"], "2026.9.24");
    assert_eq!(
        report["release"]["upstream_commit"],
        "4f19896848cf7d09d934ec99c12f1c2e6c7de6ec"
    );

    let alpha = run_cli(&[
        "hermes",
        "--profile",
        "alpha",
        "update",
        "--check",
        "--channel",
        "stable",
    ])
    .unwrap();
    let alpha: Value = serde_json::from_str(&alpha).unwrap();
    assert_eq!(alpha["command"], "update");
    assert_eq!(alpha["mode"], "check");
    assert_eq!(alpha["request"]["channel"], "stable");
    assert_eq!(alpha["checks"]["profile"]["name"], "alpha");
    assert!(root.join("profiles/alpha").is_dir());
    assert!(!root.join("config.yaml").exists());

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn update_and_pm_effects_fail_closed_without_touching_output_paths() {
    let _env_guard = env_lock();
    let root = temp_home("operational-refusal");
    std::env::set_var("HERMEX_HOME", &root);

    let error = run_cli(&["hermes", "setup"]).unwrap_err();
    assert!(error.contains("error: unsupported effect: interactive setup"));
    let error = run_cli(&["hermes", "update"]).unwrap_err();
    assert!(error.contains("error: unsupported effect: live update"));
    let output = root.join("bundle-out");
    let output_text = output.to_string_lossy().into_owned();
    let error = run_cli(&["hermes", "pm", "bundle", "--out", &output_text]).unwrap_err();
    assert!(error.contains("error: unsupported effect: package bundle staging"));
    assert!(!output.exists());

    let error = run_cli(&["hermes", "doctor", "--live"]).unwrap_err();
    assert!(error.contains("error: unsupported effect: doctor live probes"));
    assert!(cli::parse(["hermes", "update", "--check", "--channel", "bad/name"]).is_err());

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn doctor_rejects_malformed_config_without_emitting_config_values() {
    let _env_guard = env_lock();
    let root = temp_home("operational-malformed");
    std::env::set_var("HERMEX_HOME", &root);
    fs::write(
        root.join("config.yaml"),
        "model: [unclosed\nsecret: value\n",
    )
    .unwrap();

    let error = run_cli(&["hermes", "doctor"]).unwrap_err();
    assert!(error.contains("configuration is malformed"));
    assert!(!error.contains("secret"));
    assert!(!error.contains("value"));

    std::env::remove_var("HERMEX_HOME");
}

#[cfg(unix)]
#[test]
fn doctor_rejects_symlinked_profile_files() {
    let _env_guard = env_lock();
    use std::os::unix::fs::symlink;

    let root = temp_home("operational-symlink");
    let outside = root.with_file_name("hermes-rs-operational-symlink-outside");
    fs::write(&outside, "model: {}\n").unwrap();
    std::env::set_var("HERMEX_HOME", &root);
    symlink(&outside, root.join("config.yaml")).unwrap();

    let error = run_cli(&["hermes", "doctor"]).unwrap_err();
    assert!(error.contains("config path is unsafe"));
    assert_eq!(fs::read_to_string(&outside).unwrap(), "model: {}\n");

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn config_check_reports_version_missing_keys_and_emits_no_values() {
    let _env_guard = env_lock();
    let root = temp_home("config-check");
    std::env::set_var("HERMEX_HOME", &root);
    fs::write(
        root.join("config.yaml"),
        "_config_version: 12\nmodel:\n  provider: secret-provider-value\n",
    )
    .unwrap();

    let first = run_cli(&["hermes", "config", "check"]).unwrap();
    let second = run_cli(&["hermes", "config", "check"]).unwrap();
    assert_eq!(first, second, "config check output must be deterministic");
    assert!(!first.contains("secret-provider-value"));
    let report: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(report["schema"], "hermes-rs/config-check@1");
    assert_eq!(report["command"], "config");
    assert_eq!(report["mode"], "check");
    assert_eq!(report["external_effects"], false);
    assert_eq!(report["mutations"], json!([]));
    assert_eq!(report["checks"]["config"]["status"], "ok");
    assert_eq!(report["checks"]["config"]["current_version"], 12);
    assert_eq!(report["checks"]["config"]["latest_version"], 59);
    assert_eq!(report["checks"]["config"]["update_available"], true);
    assert_eq!(
        report["missing_config_keys"],
        json!([
            "providers",
            "fallback_providers",
            "toolsets",
            "database",
            "agent"
        ])
    );
    assert_eq!(
        report["checks"]["redaction"]["config_values_emitted"],
        false
    );

    // Nested mappings recurse like upstream get_missing_config_fields.
    fs::write(
        root.join("config.yaml"),
        "_config_version: 69\nmodel: ''\nproviders: {}\nfallback_providers: []\ntoolsets: []\ndatabase: {}\nagent: {}\n",
    )
    .unwrap();
    let report: Value =
        serde_json::from_str(&run_cli(&["hermes", "config", "check"]).unwrap()).unwrap();
    assert_eq!(report["checks"]["config"]["update_available"], false);
    assert_eq!(
        report["missing_config_keys"],
        json!(["database.journal_mode", "agent.max_turns"])
    );

    // A present file with no stamp reads as version 0 (legacy), and an
    // unparseable stamp coerces to 0 rather than guessing.
    fs::write(root.join("config.yaml"), "model: {}\n").unwrap();
    let report: Value =
        serde_json::from_str(&run_cli(&["hermes", "config", "check"]).unwrap()).unwrap();
    assert_eq!(report["checks"]["config"]["current_version"], 0);
    assert_eq!(report["checks"]["config"]["update_available"], true);
    fs::write(root.join("config.yaml"), "_config_version: banana\n").unwrap();
    let report: Value =
        serde_json::from_str(&run_cli(&["hermes", "config", "check"]).unwrap()).unwrap();
    assert_eq!(report["checks"]["config"]["current_version"], 0);

    // A fresh profile reads as latest/latest with nothing missing, and the
    // default profile's stale stamp never leaks into it.
    let alpha: Value = serde_json::from_str(
        &run_cli(&["hermes", "--profile", "alpha", "config", "check"]).unwrap(),
    )
    .unwrap();
    assert_eq!(alpha["checks"]["profile"]["name"], "alpha");
    assert_eq!(alpha["checks"]["config"]["status"], "missing");
    assert_eq!(alpha["checks"]["config"]["current_version"], 59);
    assert_eq!(alpha["missing_config_keys"], json!([]));

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn ignored_user_config_refuses_writes_and_never_reads_the_user_file() {
    let _env_guard = env_lock();
    let root = temp_home("config-ignored");
    std::env::set_var("HERMEX_HOME", &root);
    let malformed = "model: [unclosed\nsecret_marker: leaked\n";
    fs::write(root.join("config.yaml"), malformed).unwrap();

    // Without the flag the malformed file is a hard error.
    let error = run_cli(&["hermes", "config", "check"]).unwrap_err();
    assert!(error.contains("configuration is malformed"), "{error}");
    assert!(!error.contains("secret_marker"));

    // With --ignore-user-config the file is not opened: doctor and config
    // check serve the defaults view instead of failing or leaking.
    let doctor = run_cli(&["hermes", "--ignore-user-config", "doctor"]).unwrap();
    assert!(!doctor.contains("secret_marker"));
    let doctor: Value = serde_json::from_str(&doctor).unwrap();
    assert_eq!(doctor["checks"]["config"]["status"], "ignored");
    assert_eq!(doctor["status"], "ok");

    let check = run_cli(&["hermes", "--ignore-user-config", "config", "check"]).unwrap();
    let check: Value = serde_json::from_str(&check).unwrap();
    assert_eq!(check["checks"]["config"]["status"], "ignored");
    assert_eq!(check["checks"]["config"]["current_version"], 59);
    assert_eq!(check["missing_config_keys"], json!([]));

    // Settings-changing commands are refused, upstream-style, and the
    // malformed file is left byte-for-byte untouched.
    for args in [
        vec![
            "hermes",
            "--ignore-user-config",
            "config",
            "set",
            "model.provider",
            "mock",
        ],
        vec![
            "hermes",
            "--ignore-user-config",
            "config",
            "unset",
            "model.provider",
        ],
        vec!["hermes", "--ignore-user-config", "config", "migrate"],
        vec![
            "hermes",
            "--ignore-user-config",
            "setup",
            "--non-interactive",
        ],
        vec!["hermes", "--ignore-user-config", "update", "--check"],
        vec!["hermes", "--ignore-user-config", "pm", "status"],
        vec![
            "hermes",
            "--ignore-user-config",
            "profile",
            "create",
            "gamma",
        ],
        vec!["hermes", "--ignore-user-config", "profile", "use", "alpha"],
    ] {
        let error = run_cli(&args).unwrap_err();
        assert!(error.contains("config.yaml is ignored"), "{error}");
    }
    assert_eq!(
        fs::read_to_string(root.join("config.yaml")).unwrap(),
        malformed
    );
    assert!(
        !root.join("profiles/gamma").exists(),
        "ignored profile create must not create a profile"
    );
    // Read-only profile views still run under ignore.
    let shown = run_cli(&["hermes", "--ignore-user-config", "profile", "show"]).unwrap();
    assert!(shown.contains("name: default"), "{shown}");

    // The HERMES_IGNORE_USER_CONFIG=1 environment form gates the same way.
    std::env::set_var("HERMES_IGNORE_USER_CONFIG", "1");
    let doctor = run_cli(&["hermes", "doctor"]).unwrap();
    let doctor: Value = serde_json::from_str(&doctor).unwrap();
    assert_eq!(doctor["checks"]["config"]["status"], "ignored");
    let error = run_cli(&["hermes", "config", "set", "model.provider", "mock"]).unwrap_err();
    assert!(error.contains("config.yaml is ignored"), "{error}");
    std::env::remove_var("HERMES_IGNORE_USER_CONFIG");

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn config_edit_and_migrate_use_the_editor_and_migration_ladder() {
    let _env_guard = env_lock();
    let root = temp_home("config-edit-migrate");
    std::env::set_var("HERMEX_HOME", &root);
    fs::write(root.join("config.yaml"), "_config_version: 1\nmodel: {}\n").unwrap();

    let migrated = run_cli(&["hermes", "config", "migrate"]).unwrap();
    assert!(migrated.contains("Configuration updated"), "{migrated}");
    let text = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(text.contains("_config_version: 69"), "{text}");
    assert!(
        root.join("config.yaml.bak").is_file(),
        "migration did not keep a backup"
    );

    let noop_editor = if cfg!(windows) { "where.exe" } else { "true" };
    std::env::set_var("EDITOR", noop_editor);
    run_cli(&["hermes", "config", "edit"]).unwrap();
    assert!(root.join("config.yaml").is_file());
    std::env::remove_var("EDITOR");

    std::env::remove_var("HERMEX_HOME");
}

#[test]
fn update_branch_is_trimmed_and_option_like_values_fail_closed() {
    let _env_guard = env_lock();
    let root = temp_home("update-branch");
    std::env::set_var("HERMEX_HOME", &root);

    let blank: Value =
        serde_json::from_str(&run_cli(&["hermes", "update", "--check", "--branch", "  "]).unwrap())
            .unwrap();
    assert_eq!(blank["request"]["branch"], Value::Null);

    let trimmed: Value = serde_json::from_str(
        &run_cli(&["hermes", "update", "--check", "--branch", " feature/x "]).unwrap(),
    )
    .unwrap();
    assert_eq!(trimmed["request"]["branch"], "feature/x");

    let error = run_cli(&["hermes", "update", "--check", "--branch=-evil"]).unwrap_err();
    assert!(error.contains("invalid update branch"), "{error}");
    let error = run_cli(&["hermes", "update", "--check", "--branch", "a b"]).unwrap_err();
    assert!(error.contains("invalid update branch"), "{error}");

    std::env::remove_var("HERMEX_HOME");
}

#[cfg(unix)]
#[test]
fn config_check_rejects_a_symlinked_config_without_following_it() {
    let _env_guard = env_lock();
    use std::os::unix::fs::symlink;

    let root = temp_home("config-check-symlink");
    let outside = root.with_file_name("hermes-rs-config-check-symlink-outside");
    fs::write(&outside, "model: {}\n").unwrap();
    std::env::set_var("HERMEX_HOME", &root);
    symlink(&outside, root.join("config.yaml")).unwrap();

    let error = run_cli(&["hermes", "config", "check"]).unwrap_err();
    assert!(error.contains("config path is unsafe"), "{error}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "model: {}\n");

    std::env::remove_var("HERMEX_HOME");
}
