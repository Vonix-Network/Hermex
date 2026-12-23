//! Differential witnesses for the self-owned `process_manage` / `terminal`
//! process runtime (foreground supervision plus tracked background children).
//!
//! `tests/fixtures/process_manage_oracle.json` records the pinned v1.0.2
//! oracle schema and the candidate's documented limits; every assertion
//! enters through the exported `ToolRuntime::dispatch` production path. Live
//! process cases use one runtime per test so ownership is explicit; the
//! global registry is shared by the test process but every query is filtered
//! to the calling runtime's opaque owner id.

use hermes_agent_rs::tools::{
    oracle_tool, production_registry, CancelToken, CatalogueClass, DispatchLimits, DispatchOutcome,
    DispatchRequest, DispatchStatus, OracleRoute, Scope, ToolErrorCode, ToolRuntime, ORACLE_COMMIT,
    ORACLE_TAG,
};
use serde_json::{json, Value};
use std::fs;
#[cfg(windows)]
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const FIXTURE: &str = include_str!("fixtures/process_manage_oracle.json");
const TERMINAL_FIXTURE: &str = include_str!("fixtures/terminal_background_oracle.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("process_manage fixture is valid JSON")
}

fn terminal_fixture() -> Value {
    serde_json::from_str(TERMINAL_FIXTURE).expect("terminal fixture is valid JSON")
}

fn process_definition(runtime: &ToolRuntime) -> Value {
    runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "process_manage")
        .expect("process_manage definition is served")
}

fn terminal_definition(runtime: &ToolRuntime) -> Value {
    runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "terminal")
        .expect("terminal definition is served")
}

fn dispatch_tool(runtime: &ToolRuntime, tool: &str, arguments: &Value) -> DispatchOutcome {
    let raw = serde_json::to_string(arguments).expect("test arguments serialize");
    runtime.dispatch(DispatchRequest::new(tool, &raw))
}

fn dispatch(runtime: &ToolRuntime, arguments: &Value) -> DispatchOutcome {
    dispatch_tool(runtime, "process_manage", arguments)
}

fn dispatch_json(runtime: &ToolRuntime, arguments: &Value) -> (DispatchOutcome, Value) {
    let outcome = dispatch(runtime, arguments);
    let parsed = serde_json::from_str(&outcome.content).expect("tool result is JSON");
    (outcome, parsed)
}

fn dispatch_ok(runtime: &ToolRuntime, arguments: &Value) -> Value {
    let (outcome, parsed) = dispatch_json(runtime, arguments);
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "unexpected error: {}",
        outcome.content
    );
    parsed
}

fn spawn(runtime: &ToolRuntime, command: &str) -> (String, u64) {
    let (outcome, parsed) = {
        let outcome = dispatch_tool(
            runtime,
            "terminal",
            &json!({"command": command, "background": true}),
        );
        let parsed: Value =
            serde_json::from_str(&outcome.content).expect("terminal result is JSON");
        (outcome, parsed)
    };
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "terminal failed: {}",
        outcome.content
    );
    assert_eq!(parsed["output"], "Background process started");
    assert_eq!(parsed["exit_code"], 0);
    assert_eq!(parsed["error"], Value::Null);
    let session_id = parsed["session_id"]
        .as_str()
        .expect("terminal returns session_id");
    assert!(session_id.starts_with("proc_"), "{session_id}");
    assert_eq!(session_id.len(), "proc_".len() + 16);
    let pid = parsed["pid"].as_u64().expect("terminal returns pid");
    assert!(pid > 0);
    (session_id.to_owned(), pid)
}

fn poll(runtime: &ToolRuntime, session_id: &str) -> Value {
    dispatch_ok(
        runtime,
        &json!({"action": "poll", "session_id": session_id}),
    )
}

fn wait_for_output(runtime: &ToolRuntime, session_id: &str, needle: &str) -> Value {
    // Generous on purpose: these loops wait for a real child process, and a 2s window failed
    // whenever another lane was compiling alongside the suite.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let value = poll(runtime, session_id);
        if value["output_preview"]
            .as_str()
            .unwrap_or_default()
            .contains(needle)
        {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "output {needle:?} did not appear for {session_id}: {value}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(runtime: &ToolRuntime, session_id: &str) -> Value {
    // Generous on purpose: these loops wait for a real child process, and a 2s window failed
    // whenever another lane was compiling alongside the suite.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let value = poll(runtime, session_id);
        if value["status"] == "exited" {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "process {session_id} did not exit: {value}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn kill(runtime: &ToolRuntime, session_id: &str) -> Value {
    dispatch_ok(
        runtime,
        &json!({"action": "kill", "session_id": session_id}),
    )
}

/// Pick the command spelling for the shell the runtime actually uses:
/// `/bin/sh -c` on Unix, `cmd.exe /C` on Windows.
fn platform_command(unix: &str, windows: &str) -> String {
    if cfg!(windows) {
        windows.to_owned()
    } else {
        unix.to_owned()
    }
}

/// Portable shell delay. The sanitized Windows PATH has no Unix `sleep`.
fn delay_command(seconds: u64) -> String {
    platform_command(
        &format!("sleep {seconds}"),
        &format!("ping -n {} 127.0.0.1 >nul", seconds + 1),
    )
}

#[test]
fn process_schema_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    assert_eq!(fixture["oracle"]["tag"], ORACLE_TAG);
    assert_eq!(fixture["oracle"]["commit"], ORACLE_COMMIT);
    let oracle = &fixture["oracle"]["schema"];

    let runtime = ToolRuntime::production();
    let definition = process_definition(&runtime);
    let function = &definition["function"];
    assert_eq!(function["name"], oracle["name"]);
    assert_eq!(function["description"], oracle["description"]);
    assert_eq!(
        function["parameters"]["properties"],
        oracle["parameters"]["properties"]
    );
    assert_eq!(
        function["parameters"]["required"],
        oracle["parameters"]["required"]
    );
    // The runtime's fail-closed wrapper is stricter than the oracle's
    // warn-and-run argument check; the declared properties are identical.
    assert_eq!(function["parameters"]["additionalProperties"], false);
    assert_eq!(definition["type"], "function");
}

#[test]
fn terminal_schema_matches_the_pinned_oracle_fixture() {
    let fixture = terminal_fixture();
    assert_eq!(fixture["oracle"]["tag"], ORACLE_TAG);
    assert_eq!(fixture["oracle"]["commit"], ORACLE_COMMIT);
    let oracle = &fixture["oracle"]["schema"];
    let runtime = ToolRuntime::production();
    let definition = terminal_definition(&runtime);
    let function = &definition["function"];
    assert_eq!(function["name"], oracle["name"]);
    assert_eq!(function["description"], oracle["description"]);
    assert_eq!(
        function["parameters"]["required"],
        oracle["parameters"]["required"]
    );
    assert_eq!(function["parameters"]["additionalProperties"], false);
    let properties = &function["parameters"]["properties"];
    let expected = &oracle["parameters"]["properties"];
    for name in [
        "command",
        "background",
        "timeout",
        "workdir",
        "pty",
        "notify",
        "heartbeat",
        "persist_on_release",
    ] {
        assert!(properties[name].is_object(), "property {name}");
    }
    assert_eq!(properties["background"]["default"], false);
    assert_eq!(
        properties["background"]["description"],
        expected["background"]["description"]
    );
    assert_eq!(
        properties["workdir"]["description"],
        expected["workdir"]["description"]
    );
    assert_eq!(properties["notify"]["anyOf"][0]["type"], "boolean");
    assert_eq!(properties["notify"]["anyOf"][1]["type"], "array");
    assert_eq!(properties["notify"]["anyOf"][1]["maxItems"], 16);
    assert_eq!(properties["pty"]["default"], false);
    assert_eq!(properties["persist_on_release"]["default"], false);
    assert_eq!(properties["heartbeat"]["minimum"], 0);
    assert_eq!(properties["timeout"]["minimum"], 1);
    assert_eq!(fixture["candidate"]["foreground"]["capture_bytes"], 50_000);
}

#[test]
fn fixture_cases_match() {
    let fixture = fixture();
    for case in fixture["cases"]
        .as_array()
        .expect("fixture cases are an array")
    {
        let name = case["name"].as_str().expect("case name");
        let runtime = ToolRuntime::production();
        let (outcome, actual) = dispatch_json(&runtime, &case["arguments"]);
        assert_eq!(
            outcome.status,
            DispatchStatus::Ok,
            "case {name}: unexpected error {}",
            outcome.content
        );
        assert_eq!(outcome.code, None, "case {name}");
        assert!(!outcome.truncated, "case {name}");
        assert_eq!(&actual, &case["result"], "case {name}");
    }
}

#[test]
fn implemented_actions_are_self_owned_and_handoff_is_refused() {
    let fixture = fixture();
    let implemented = fixture["oracle"]["implemented_actions"]
        .as_array()
        .expect("implemented actions")
        .iter()
        .map(|action| action.as_str().expect("action"))
        .collect::<Vec<_>>();
    assert_eq!(
        implemented,
        ["list", "poll", "log", "wait", "kill", "write", "submit", "close"]
    );
    let unsupported = fixture["oracle"]["unsupported_actions"]["actions"]
        .as_array()
        .expect("unsupported actions");
    assert_eq!(unsupported, &vec![json!("handoff")]);

    // The oracle answers handoff from a non-subagent with a tool-result error
    // body (dispatch itself succeeds); the candidate keeps that shape and the
    // oracle's sentence verbatim.
    let runtime = ToolRuntime::production();
    let (outcome, parsed) = dispatch_json(
        &runtime,
        &json!({"action": "handoff", "session_id": "proc_4dae56ca81f6", "data": "purpose"}),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(outcome.code, None);
    assert_eq!(
        parsed["error"],
        "handoff is only available to a running subagent with a live parent; you are not one."
    );
    let (outcome, parsed) = dispatch_json(&runtime, &json!({"action": "handoff"}));
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(parsed["error"], "session_id is required for handoff");
}

#[test]
fn malformed_arguments_are_rejected_before_handler_work() {
    let runtime = ToolRuntime::production();
    let cases = [
        (json!({}), ToolErrorCode::MissingArgument),
        (
            json!({"action": "not-an-action"}),
            ToolErrorCode::ArgumentRange,
        ),
        (json!({"action": 7}), ToolErrorCode::ArgumentType),
        (
            json!({"action": "list", "unexpected": true}),
            ToolErrorCode::UnknownArgument,
        ),
        (
            json!({"action": "wait", "timeout": 0}),
            ToolErrorCode::ArgumentRange,
        ),
        (
            json!({"action": "list", "acknowledge": "yes"}),
            ToolErrorCode::ArgumentType,
        ),
        (
            json!({"action": "list", "offset": "start"}),
            ToolErrorCode::ArgumentType,
        ),
        (json!({"action": "poll"}), ToolErrorCode::InvalidArguments),
        (
            json!({"action": "poll", "session_id": ""}),
            ToolErrorCode::InvalidArguments,
        ),
    ];
    for (arguments, code) in cases {
        let outcome = dispatch(&runtime, &arguments);
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "arguments {arguments}: {}",
            outcome.content
        );
        assert_eq!(outcome.code, Some(code), "arguments {arguments}");
    }

    let outcome = runtime.dispatch(DispatchRequest::new("process_manage", "{"));
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::InvalidArguments));
}

#[test]
fn malformed_process_identifiers_are_refused() {
    let runtime = ToolRuntime::production();
    let long_identifier = "a".repeat(257);
    for session_id in [
        "../etc/passwd",
        "proc/4dae",
        "proc 4dae",
        "proc_4dae\n",
        long_identifier.as_str(),
    ] {
        let outcome = dispatch(
            &runtime,
            &json!({"action": "kill", "session_id": session_id}),
        );
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "session_id {session_id:?}: {}",
            outcome.content
        );
        assert_eq!(
            outcome.code,
            Some(ToolErrorCode::InvalidArguments),
            "session_id {session_id:?}"
        );
        assert!(
            outcome.content.contains("session_id must be"),
            "{}",
            outcome.content
        );
    }
}

#[test]
fn oversized_arguments_are_rejected_by_the_runtime_cap() {
    let limits = DispatchLimits::new(
        64,
        1024,
        Duration::from_millis(100),
        Duration::from_millis(200),
    )
    .expect("bounded test limits");
    let runtime = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("bounded runtime");
    let outcome = dispatch(
        &runtime,
        &json!({"action": "list", "session_id": "a".repeat(200)}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));
}

#[test]
fn hosted_scope_is_refused_before_the_handler() {
    let runtime = ToolRuntime::production();
    let outcome = runtime.dispatch(
        DispatchRequest::new("process_manage", r#"{"action":"list"}"#).scope(Scope::Hosted),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::UnauthorizedScope));
    assert!(outcome.content.contains("not available in hosted scope"));

    let outcome = runtime.dispatch(
        DispatchRequest::new("terminal", r#"{"command":"true","background":true}"#)
            .scope(Scope::Hosted),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::UnauthorizedScope));
}

#[test]
fn pre_cancelled_dispatch_is_refused() {
    let runtime = ToolRuntime::production();
    let cancel = CancelToken::new();
    cancel.cancel();
    let outcome = runtime
        .dispatch(DispatchRequest::new("process_manage", r#"{"action":"list"}"#).cancel(cancel));
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
    assert_eq!(outcome.code, Some(ToolErrorCode::Cancelled));
}

#[test]
fn catalogue_and_registry_record_the_integrated_policy() {
    let entry = oracle_tool("process_manage").expect("process_manage is catalogued");
    assert_eq!(entry.toolset, "terminal");
    assert_eq!(entry.required, &["action"]);
    assert_eq!(entry.class, CatalogueClass::UserPathIntegrated);
    assert_eq!(entry.oracle_route, OracleRoute::Registry);

    let entry = oracle_tool("terminal").expect("terminal is catalogued");
    assert_eq!(entry.class, CatalogueClass::UserPathIntegrated);
    assert_eq!(entry.oracle_route, OracleRoute::Registry);

    let runtime = ToolRuntime::production();
    assert!(runtime.registry().contains("process_manage"));
    assert!(runtime.registry().contains("terminal"));
    assert!(production_registry().contains("process_manage"));
    assert!(production_registry().contains("terminal"));
}

#[test]
fn terminal_background_spawn_list_poll_log_and_wait() {
    let runtime = ToolRuntime::production();
    let (session_id, pid) = spawn(
        &runtime,
        &platform_command(
            "printf 'alpha\\n'; sleep 0.15; printf 'omega\\n'",
            "echo alpha&ping -n 2 127.0.0.1 >nul&echo omega",
        ),
    );

    let listed = dispatch_ok(&runtime, &json!({"action": "list"}));
    let entries = listed["processes"].as_array().expect("process list");
    assert_eq!(entries.len(), 1, "{listed}");
    assert_eq!(entries[0]["session_id"], session_id);
    assert_eq!(entries[0]["pid"], pid);
    assert!(entries[0]["command"]
        .as_str()
        .expect("command")
        .contains("alpha"));

    let value = wait_for_output(&runtime, &session_id, "alpha");
    assert_eq!(value["pid"], pid);
    assert_eq!(value["status"], "running");

    let logged = dispatch_ok(
        &runtime,
        &json!({"action": "log", "session_id": session_id, "offset": 0, "limit": 10}),
    );
    assert_eq!(logged["status"], "running");
    assert!(logged["output"]
        .as_str()
        .expect("log output")
        .contains("alpha"));
    assert_eq!(logged["total_lines"], 1);

    let waited = dispatch_ok(
        &runtime,
        &json!({"action": "wait", "session_id": session_id, "timeout": 2}),
    );
    assert_eq!(waited["status"], "exited");
    assert_eq!(waited["exit_code"], 0);
    assert_eq!(waited["completion_reason"], "exited");
    assert!(waited["output"]
        .as_str()
        .expect("wait output")
        .contains("omega"));

    let value = poll(&runtime, &session_id);
    assert_eq!(value["status"], "exited");
    assert_eq!(value["exit_code"], 0);

    let logged = dispatch_ok(
        &runtime,
        &json!({"action": "log", "session_id": session_id}),
    );
    assert_eq!(logged["status"], "exited");
    let output = logged["output"].as_str().expect("log output");
    assert!(output.contains("alpha"), "{output}");
    assert!(output.contains("omega"), "{output}");

    let listed = dispatch_ok(&runtime, &json!({"action": "list"}));
    let entries = listed["processes"].as_array().expect("process list");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["status"], "exited");
    assert_eq!(entries[0]["exit_code"], 0);
}

#[test]
fn write_submit_and_close_drive_stdin() {
    let runtime = ToolRuntime::production();
    let (session_id, _) = spawn(
        &runtime,
        &platform_command(
            "IFS= read -r line; printf 'got:%s\\n' \"$line\"; IFS= read -r rest; printf 'rest:%s\\n' \"$rest\"; printf 'done\\n'",
            "setlocal enabledelayedexpansion\r\nset /p \"line=\"\r\necho got:!line!\r\nset /p \"rest=\"\r\necho rest:!rest!\r\necho done\r\nexit /b 0",
        ),
    );

    let written = dispatch_ok(
        &runtime,
        &json!({"action": "write", "session_id": session_id, "data": "part"}),
    );
    assert_eq!(written["status"], "ok");
    assert_eq!(written["bytes_written"], 4);
    let value = poll(&runtime, &session_id);
    assert!(!value["output_preview"]
        .as_str()
        .expect("preview")
        .contains("got:"));

    let submitted = dispatch_ok(
        &runtime,
        &json!({"action": "submit", "session_id": session_id, "data": "ial"}),
    );
    assert_eq!(submitted["status"], "ok");
    assert_eq!(submitted["bytes_written"], 4);
    wait_for_output(&runtime, &session_id, "got:partial");

    let submitted = dispatch_ok(
        &runtime,
        &json!({"action": "submit", "session_id": session_id, "data": "end"}),
    );
    assert_eq!(submitted["status"], "ok");
    wait_for_output(&runtime, &session_id, "rest:end");
    let value = wait_for_exit(&runtime, &session_id);
    assert_eq!(value["exit_code"], 0);
    assert!(value["output_preview"]
        .as_str()
        .expect("preview")
        .contains("done"));

    let (closed_id, _) = spawn(
        &runtime,
        &platform_command(
            "IFS= read -r line; printf 'eof:%s\\n' \"$line\"",
            "setlocal enabledelayedexpansion\r\nset /p \"line=\"\r\necho eof:!line!\r\nexit /b 0",
        ),
    );
    let closed = dispatch_ok(
        &runtime,
        &json!({"action": "close", "session_id": closed_id}),
    );
    assert_eq!(closed["status"], "ok");
    assert_eq!(closed["message"], "stdin closed");
    let closed = dispatch_ok(
        &runtime,
        &json!({"action": "close", "session_id": closed_id}),
    );
    assert_eq!(closed["status"], "ok");
    let value = wait_for_exit(&runtime, &closed_id);
    assert_eq!(value["exit_code"], 0);

    let error = dispatch_ok(
        &runtime,
        &json!({"action": "write", "session_id": closed_id, "data": "late"}),
    );
    assert_eq!(error["status"], "already_exited");
    assert!(error["error"]
        .as_str()
        .expect("error")
        .contains("already exited"));
}

#[test]
fn write_after_close_is_refused_while_the_process_runs() {
    let runtime = ToolRuntime::production();
    let (session_id, _) = spawn(
        &runtime,
        &platform_command(
            "IFS= read -r line; sleep 0.4",
            "setlocal enabledelayedexpansion\r\nset /p \"line=\"\r\nping -n 4 127.0.0.1 >nul",
        ),
    );
    let closed = dispatch_ok(
        &runtime,
        &json!({"action": "close", "session_id": session_id}),
    );
    assert_eq!(closed["status"], "ok");
    let refused = dispatch_ok(
        &runtime,
        &json!({"action": "write", "session_id": session_id, "data": "x"}),
    );
    assert_eq!(refused["status"], "error");
    assert!(refused["error"]
        .as_str()
        .expect("error")
        .contains("stdin is closed"));
    let value = wait_for_exit(&runtime, &session_id);
    assert_eq!(value["exit_code"], 0);
}

#[test]
fn kill_targets_only_the_owned_child_and_is_retained() {
    // Unix reports the SIGKILL signal as -9; Windows TerminateProcess exits 1.
    let killed_exit_code = if cfg!(windows) { 1 } else { -9 };
    let runtime = ToolRuntime::production();
    let delay = delay_command(5);
    let (first, _) = spawn(&runtime, &delay);
    let (second, _) = spawn(&runtime, &delay);

    let killed = kill(&runtime, &first);
    assert_eq!(killed["status"], "killed");
    assert_eq!(killed["completion_reason"], "killed");
    assert_eq!(killed["termination_source"], "process.kill");
    assert_eq!(killed["exit_code"], killed_exit_code);

    let value = poll(&runtime, &first);
    assert_eq!(value["status"], "exited");
    assert_eq!(value["completion_reason"], "killed");

    let value = poll(&runtime, &second);
    assert_eq!(value["status"], "running", "sibling must keep running");

    let killed = kill(&runtime, &second);
    assert_eq!(killed["status"], "killed");

    let killed = kill(&runtime, &first);
    assert_eq!(killed["status"], "already_exited");
    assert_eq!(killed["exit_code"], killed_exit_code);

    let logged = dispatch_ok(
        &runtime,
        &json!({"action": "log", "session_id": first, "offset": 0}),
    );
    assert_eq!(logged["status"], "exited");
}

#[cfg(windows)]
#[test]
fn windows_kill_terminates_the_descendant_tree() {
    let runtime = ToolRuntime::production();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("hermes-tree-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir for tree test");
    let pid_file = dir.join("grandchild.pid");
    let script_file = dir.join("grandchild.ps1");
    let pid_path = pid_file.to_string_lossy().replace('\'', "''");
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let ping_path = system_root.join("System32").join("ping.exe");
    let ping_path = ping_path.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         $child = Start-Process -FilePath '{ping_path}' -ArgumentList '-n','30','127.0.0.1' -WindowStyle Hidden -PassThru\n\
         [System.IO.File]::WriteAllText('{pid_path}', [string]$child.Id)\n\
         $child.WaitForExit()\n"
    );
    fs::write(&script_file, script).expect("write helper script");

    let powershell = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let powershell = if powershell.is_file() {
        powershell.to_string_lossy().into_owned()
    } else {
        "powershell.exe".to_owned()
    };

    // The managed child is cmd.exe -> powershell.exe -> ping.exe. Killing only
    // the cmd.exe wrapper would leave the grandchild (and its handles) alive.
    let command = format!(
        "{} -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {}",
        shell_quote(&powershell),
        shell_quote(&script_file.to_string_lossy())
    );
    let (session_id, wrapper_pid) = spawn(&runtime, &command);

    let deadline = Instant::now() + Duration::from_secs(30);
    let grandchild_pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = text.trim().parse::<u64>() {
                break pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "grandchild pid file was not written"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(grandchild_pid, wrapper_pid);
    assert!(
        process_exists(grandchild_pid),
        "grandchild {grandchild_pid} was not running before kill"
    );

    let killed = kill(&runtime, &session_id);
    assert_eq!(killed["status"], "killed");
    assert_eq!(killed["completion_reason"], "killed");

    let deadline = Instant::now() + Duration::from_secs(30);
    while process_exists(grandchild_pid) {
        assert!(
            Instant::now() < deadline,
            "grandchild {grandchild_pid} survived process_manage kill"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_timeout_is_bounded_and_reports_partial_output() {
    let runtime = ToolRuntime::production();
    let (session_id, _) = spawn(
        &runtime,
        &platform_command(
            "printf 'start\\n'; sleep 3",
            "echo start&ping -n 4 127.0.0.1 >nul",
        ),
    );
    let started = Instant::now();
    let waited = dispatch_ok(
        &runtime,
        &json!({"action": "wait", "session_id": session_id, "timeout": 1}),
    );
    let elapsed = started.elapsed();
    assert_eq!(waited["status"], "timeout");
    assert_eq!(waited["process_running"], true);
    assert!(waited["output"].as_str().expect("output").contains("start"));
    assert!(waited["timeout_note"]
        .as_str()
        .expect("note")
        .contains("still running"));
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    assert_eq!(kill(&runtime, &session_id)["status"], "killed");
}

#[test]
fn wait_clamps_to_the_candidate_and_dispatch_limits() {
    let limits = DispatchLimits::new(
        16 * 1024,
        64 * 1024,
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .expect("two-second test limits");
    let runtime = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("bounded wait runtime");
    let (session_id, _) = spawn(&runtime, &delay_command(3));
    let started = Instant::now();
    let waited = dispatch_ok(
        &runtime,
        &json!({"action": "wait", "session_id": session_id, "timeout": 180}),
    );
    let elapsed = started.elapsed();
    assert_eq!(waited["status"], "timeout");
    let note = waited["timeout_note"].as_str().expect("note");
    assert!(
        note.contains("clamped to the candidate limit of 4s"),
        "{note}"
    );
    assert!(note.contains("dispatch deadline"), "{note}");
    assert!(
        elapsed >= Duration::from_millis(1_500) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    assert_eq!(kill(&runtime, &session_id)["status"], "killed");
}

#[test]
fn cancellation_interrupts_wait_without_killing_the_process() {
    let runtime = ToolRuntime::production();
    let (session_id, _) = spawn(&runtime, &delay_command(5));
    let cancel = CancelToken::new();
    let signal = cancel.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        signal.cancel();
    });
    let started = Instant::now();
    let raw = json!({"action": "wait", "session_id": session_id, "timeout": 4}).to_string();
    let outcome = runtime.dispatch(DispatchRequest::new("process_manage", &raw).cancel(cancel));
    let elapsed = started.elapsed();
    canceller.join().expect("canceller");
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
    assert_eq!(outcome.code, Some(ToolErrorCode::Cancelled));
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert_eq!(poll(&runtime, &session_id)["status"], "running");
    assert_eq!(kill(&runtime, &session_id)["status"], "killed");
}

#[test]
fn foreign_and_arbitrary_ids_are_not_enumerable_or_actionable() {
    let owner = ToolRuntime::production();
    let (session_id, pid) = spawn(&owner, &delay_command(5));
    let suffix = session_id
        .strip_prefix("proc_")
        .expect("generated id has the proc_ prefix")
        .to_owned();
    let foreign = ToolRuntime::production();

    let listed = dispatch_ok(&foreign, &json!({"action": "list"}));
    assert_eq!(listed["processes"], json!([]));

    for action in ["poll", "log", "wait", "kill", "write", "submit", "close"] {
        for candidate in [
            session_id.clone(),
            suffix.clone(),
            format!("proc_{pid}"),
            pid.to_string(),
        ] {
            let arguments = json!({
                "action": action,
                "session_id": candidate,
                "data": "foreign input",
                "timeout": 1,
            });
            let (outcome, parsed) = dispatch_json(&foreign, &arguments);
            assert_eq!(
                outcome.status,
                DispatchStatus::Ok,
                "action {action} / id {candidate}: {}",
                outcome.content
            );
            assert_eq!(
                parsed,
                json!({
                    "status": "not_found",
                    "error": format!("No process with ID {candidate}"),
                }),
                "action {action} / id {candidate}"
            );
        }
    }

    let value = poll(&owner, &session_id);
    assert_eq!(value["status"], "running");
    assert_eq!(kill(&owner, &session_id)["status"], "killed");
}

#[test]
fn stdin_and_log_bounds_are_enforced() {
    let runtime = ToolRuntime::production();
    let (session_id, _) = spawn(
        &runtime,
        &platform_command("cat >/dev/null", "set /p \"line=\""),
    );
    let oversized = "x".repeat(9_000);
    let outcome = dispatch(
        &runtime,
        &json!({"action": "write", "session_id": session_id, "data": oversized}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));
    assert_eq!(kill(&runtime, &session_id)["status"], "killed");

    let logs_command = if cfg!(windows) {
        format!("for /L %i in (1,1,300) do @echo {}", "x".repeat(100))
    } else {
        "i=0; while [ \"$i\" -lt 300 ]; do printf '%0100d\\n' \"$i\"; i=$((i + 1)); done".to_owned()
    };
    let (logs_id, _) = spawn(&runtime, &logs_command);
    let value = wait_for_exit(&runtime, &logs_id);
    assert_eq!(value["exit_code"], 0);
    let (outcome, logged) = dispatch_json(
        &runtime,
        &json!({"action": "log", "session_id": logs_id, "limit": 2000}),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert!(!outcome.truncated, "handler must keep the result parseable");
    assert_eq!(logged["total_lines"], 300);
    assert_eq!(logged["truncated"], true);
    let output = logged["output"].as_str().expect("log output");
    assert!(output.len() <= 16 * 1024 + 32, "{}", output.len());
    assert!(output.ends_with("[truncated]"));

    let outcome = dispatch(
        &runtime,
        &json!({"action": "log", "session_id": logs_id, "offset": -1}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::InvalidArguments));

    let preview = poll(&runtime, &logs_id);
    assert!(preview["output_preview"].as_str().expect("preview").len() <= 1_000);
    let waited = dispatch_ok(
        &runtime,
        &json!({"action": "wait", "session_id": logs_id, "timeout": 1}),
    );
    assert_eq!(waited["status"], "exited");
    assert!(waited["output"].as_str().expect("output").len() <= 2_000);
}

#[test]
fn terminal_output_and_environment_are_bounded() {
    let secret = "sup3r-secret-value";
    let runtime = ToolRuntime::production().with_secret_value(secret);
    let (session_id, _) = spawn(&runtime, &format!("printf 'value=%s\\n' '{secret}'"));
    let value = wait_for_exit(&runtime, &session_id);
    assert!(value["output_preview"]
        .as_str()
        .expect("preview")
        .contains("[REDACTED]"));
    let logged = dispatch_ok(
        &runtime,
        &json!({"action": "log", "session_id": session_id}),
    );
    let output = logged["output"].as_str().expect("log output");
    assert!(output.contains("[REDACTED]"), "{output}");
    assert!(!output.contains(secret), "{output}");

    let (env_id, _) = spawn(&runtime, "env");
    let _ = wait_for_exit(&runtime, &env_id);
    let logged = dispatch_ok(&runtime, &json!({"action": "log", "session_id": env_id}));
    let environment = logged["output"].as_str().expect("environment output");
    assert!(
        !environment.contains("CARGO_MANIFEST_DIR="),
        "{environment}"
    );
    assert!(!environment.contains("CARGO_PKG_NAME="), "{environment}");
    assert!(environment.contains("PATH="), "{environment}");
    assert!(environment.contains("HOME="), "{environment}");
}

#[test]
fn terminal_refuses_unsupported_modes_and_ephemeral_backgrounds() {
    let runtime = ToolRuntime::production();
    let cases = [
        (
            json!({"command": "   ", "background": true}),
            ToolErrorCode::InvalidArguments,
            "must not be empty",
        ),
        (
            json!({"command": "true", "background": true, "workdir": "relative"}),
            ToolErrorCode::InvalidArguments,
            "absolute",
        ),
        (
            json!({"command": "true", "background": true, "workdir": "/definitely/not/here"}),
            ToolErrorCode::InvalidArguments,
            "does not exist",
        ),
    ];
    for (arguments, code, needle) in cases {
        let outcome = dispatch_tool(&runtime, "terminal", &arguments);
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "arguments {arguments}: {}",
            outcome.content
        );
        assert_eq!(outcome.code, Some(code), "arguments {arguments}");
        assert!(
            outcome.content.contains(needle),
            "arguments {arguments}: {}",
            outcome.content
        );
    }
    assert_eq!(
        dispatch_ok(&runtime, &json!({"action": "list"}))["processes"],
        json!([])
    );

    let outcome = dispatch_tool(
        &runtime,
        "terminal",
        &json!({"command": "x".repeat(9_000), "background": true}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));

    let ephemeral = ToolRuntime::production().without_background_processes();
    let outcome = dispatch_tool(
        &ephemeral,
        "terminal",
        &json!({"command": "true", "background": true}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ProviderUnavailable));
    assert!(outcome.content.contains("persistent agent runtime"));
    assert!(outcome.content.contains("hermes chat --tools"));
}

#[test]
fn terminal_foreground_returns_the_oracle_envelope() {
    let runtime = ToolRuntime::production();
    let (outcome, parsed) = dispatch_json_tool(
        &runtime,
        "terminal",
        &json!({
            "command": platform_command(
                "printf 'hello\\n'; printf 'oops\\n' >&2; exit 3",
                "echo hello&echo oops 1>&2&exit /b 3",
            )
        }),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(parsed["exit_code"], 3);
    assert_eq!(parsed["error"], Value::Null);
    let output = parsed["output"].as_str().expect("output");
    assert!(output.contains("hello"), "{output}");
    assert!(output.contains("oops"), "{output}");
}

#[test]
fn terminal_foreground_tracks_cwd_per_session() {
    let runtime = ToolRuntime::production();
    let root = std::env::temp_dir().join(format!(
        "hermes-terminal-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("temp cwd");
    let root_text = root.to_string_lossy().into_owned();

    let change_dir = platform_command(
        &format!("cd {} && pwd", shell_quote(&root_text)),
        &format!("cd /d {} && cd", shell_quote(&root_text)),
    );
    let print_cwd = if cfg!(windows) { "cd" } else { "pwd" };
    let first = runtime.dispatch(
        DispatchRequest::new("terminal", &json!({"command": change_dir}).to_string())
            .session("session-a"),
    );
    let first: Value = serde_json::from_str(&first.content).expect("first result");
    assert_eq!(first["exit_code"], 0, "{first}");
    assert_eq!(first["cwd"], json!(root_text), "{first}");

    let second = runtime.dispatch(
        DispatchRequest::new("terminal", &json!({"command": print_cwd}).to_string())
            .session("session-a"),
    );
    let second: Value = serde_json::from_str(&second.content).expect("second result");
    assert_eq!(second["exit_code"], 0, "{second}");
    assert!(second["output"]
        .as_str()
        .expect("output")
        .contains(&root_text));

    let other = runtime.dispatch(
        DispatchRequest::new("terminal", &json!({"command": print_cwd}).to_string())
            .session("session-b"),
    );
    let other: Value = serde_json::from_str(&other.content).expect("other result");
    assert!(!other["output"]
        .as_str()
        .expect("output")
        .contains(&root_text));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn terminal_foreground_timeout_returns_124_and_partial_output() {
    let runtime = ToolRuntime::production();
    let started = Instant::now();
    let (outcome, parsed) = dispatch_json_tool(
        &runtime,
        "terminal",
        &json!({
            "command": platform_command(
                "printf 'before\\n'; sleep 5",
                "echo before&ping -n 6 127.0.0.1 >nul",
            ),
            "timeout": 1,
        }),
    );
    let elapsed = started.elapsed();
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(parsed["exit_code"], 124);
    assert_eq!(parsed["status"], "error");
    assert!(parsed["error"]
        .as_str()
        .expect("error")
        .contains("timed out after 1 seconds"));
    assert!(parsed["output"]
        .as_str()
        .expect("output")
        .contains("before"));
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
}

#[test]
fn terminal_foreground_truncates_head_and_tail() {
    let runtime = ToolRuntime::production();
    let command = if cfg!(windows) {
        // cmd has no /dev/zero; 600 lines of 100 bytes exceed the 50 KB capture window.
        // Multi-line Windows commands run as a batch file, so the FOR variable is %%i.
        format!(
            "for /L %%i in (1,1,600) do @echo {}\r\necho END",
            "a".repeat(100)
        )
    } else {
        "head -c 60000 /dev/zero | tr '\\0' 'a'; printf 'END\\n'".to_owned()
    };
    let (outcome, parsed) = dispatch_json_tool(&runtime, "terminal", &json!({"command": command}));
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let output = parsed["output"].as_str().expect("output");
    assert!(output.contains("[OUTPUT TRUNCATED"), "{}", output.len());
    assert!(output.contains("chars omitted out of"), "{}", output.len());
    assert!(output.ends_with("END"), "{}", output.len());
    assert!(output.len() <= 50_200, "{}", output.len());
}

#[test]
fn terminal_foreground_runs_on_an_ephemeral_runtime() {
    let runtime = ToolRuntime::production().without_background_processes();
    let (outcome, parsed) = dispatch_json_tool(
        &runtime,
        "terminal",
        &json!({"command": "printf 'ephemeral\\n'"}),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(parsed["exit_code"], 0);
    assert!(parsed["output"]
        .as_str()
        .expect("output")
        .contains("ephemeral"));
}

fn shell_quote(value: &str) -> String {
    if cfg!(windows) {
        format!("\"{value}\"")
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn dispatch_json_tool(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: &Value,
) -> (DispatchOutcome, Value) {
    let outcome = dispatch_tool(runtime, tool, arguments);
    let parsed = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome, parsed)
}

#[cfg(unix)]
fn process_exists(pid: u64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(windows)]
fn process_exists(pid: u64) -> bool {
    let filter = format!("PID eq {pid}");
    let output = std::process::Command::new("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .output();
    let Ok(output) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let wanted = pid.to_string();
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        line.split(',')
            .nth(1)
            .map(|field| field.trim_matches('"') == wanted)
            .unwrap_or(false)
    })
}

#[cfg(not(any(unix, windows)))]
fn process_exists(_pid: u64) -> bool {
    false
}

#[test]
fn dropping_the_runtime_reaps_owned_children() {
    let runtime = ToolRuntime::production();
    let command = platform_command("sleep 5", "ping -n 6 127.0.0.1 >nul");
    let (_, pid) = spawn(&runtime, &command);
    assert!(
        process_exists(pid),
        "child {pid} was not running before drop"
    );
    drop(runtime);
    // Generous on purpose: these loops wait for a real child process, and a 2s window failed
    // whenever another lane was compiling alongside the suite.
    let deadline = Instant::now() + Duration::from_secs(30);
    while process_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "child {pid} survived runtime drop"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
