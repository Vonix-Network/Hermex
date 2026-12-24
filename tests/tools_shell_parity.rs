//! Oracle-witnesses for the shell/process capabilities the self-owned runtime
//! used to refuse: `handoff`, PTY background sessions, completion/watch
//! notifications, heartbeat, and `persist_on_release`.
//!
//! Every case enters through `ToolRuntime::dispatch`, the same path the agent
//! loop uses, and asserts either the implemented outcome or the exact
//! model-facing sentence the pinned oracle returns when the capability cannot
//! exist in this runtime.

use hermes_agent_rs::tools::{DispatchOutcome, DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::thread;
use std::time::{Duration, Instant};

/// Pinned oracle wording for a session that cannot receive an async
/// completion (`tools/terminal_tool_background.py`, `_ASYNC_UNSUPPORTED_NOTE`).
const ASYNC_UNSUPPORTED_NOTE: &str = concat!(
    "notify_on_complete / watch_patterns are not available in this session — it cannot receive ",
    "an async completion after the turn ends (a one-shot runner such as `hermes -z`, a /bg ",
    "background task, a cron job, a Kanban worker, a hosted agent, or a stateless HTTP endpoint). The process is running in the ",
    "background; block on its result with process_manage(action='wait', session_id=..., timeout=120), ",
    "repeating the wait while it runs, instead of polling."
);

/// Pinned oracle wording for a heartbeat that has no delivery path.
const HEARTBEAT_UNSUPPORTED_NOTE: &str =
    "heartbeat needs notify=true delivery, which this session cannot receive";

/// Pinned oracle wording for handoff from a caller that is not a subagent.
const HANDOFF_SUBAGENT_ONLY: &str =
    "handoff is only available to a running subagent with a live parent; you are not one.";

fn dispatch_json(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: &Value,
    session: Option<&str>,
) -> (DispatchOutcome, Value) {
    let raw = arguments.to_string();
    let mut request = DispatchRequest::new(tool, &raw);
    if let Some(session) = session {
        request = request.session(session);
    }
    let outcome = runtime.dispatch(request);
    let parsed = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome, parsed)
}

fn dispatch_ok(runtime: &ToolRuntime, tool: &str, arguments: &Value) -> Value {
    let (outcome, parsed) = dispatch_json(runtime, tool, arguments, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "{}: {}",
        tool,
        outcome.content
    );
    parsed
}

fn spawn_terminal(runtime: &ToolRuntime, arguments: Value) -> Value {
    let value = dispatch_ok(runtime, "terminal", &arguments);
    assert_eq!(value["output"], "Background process started", "{value}");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["error"], Value::Null, "{value}");
    value
}

fn poll(runtime: &ToolRuntime, session_id: &str) -> Value {
    dispatch_ok(
        runtime,
        "process_manage",
        &json!({"action": "poll", "session_id": session_id}),
    )
}

fn wait_for_output(runtime: &ToolRuntime, session_id: &str, needle: &str) -> Value {
    // Windows CI runs many tests in parallel; PowerShell startup for the process-tree fixture
    // can take well over 30s on a loaded runner, so allow a generous bounded wait.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let value = poll(runtime, session_id);
        if value["output_preview"]
            .as_str()
            .unwrap_or_default()
            .contains(needle)
        {
            return value;
        }
        if value["status"] == "exited" {
            panic!("process exited before output {needle:?}: {value}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?}: {value}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_exit(runtime: &ToolRuntime, session_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let value = poll(runtime, session_id);
        if value["status"] == "exited" {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {session_id} to exit: {value}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(windows))]
fn pid_running(pid: u64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(windows)]
fn pid_running(pid: u64) -> bool {
    let filter = format!("PID eq {pid}");
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
        .unwrap_or_else(|error| panic!("could not run tasklist to check pid {pid}: {error}"));
    let needle = format!(",\"{pid}\",");
    String::from_utf8_lossy(&output.stdout).contains(&needle)
}

fn wait_for_pid_gone(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while pid_running(pid) {
        assert!(Instant::now() < deadline, "child {pid} survived its kill");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A long-running command that keeps the shell wrapper alive and spawns a
/// grandchild, printing the grandchild PID as `child_pid=<pid>`.
#[cfg(not(windows))]
fn long_running_tree_command() -> &'static str {
    "sleep 30 & echo child_pid=$!; wait"
}

/// Same contract on Windows: `cmd.exe` wrapper -> `powershell.exe` ->
/// `ping.exe`, so `taskkill /T` must walk a real process tree.
#[cfg(windows)]
fn long_running_tree_command() -> &'static str {
    "powershell.exe -NoProfile -NonInteractive -Command \"$p = Start-Process -FilePath ping.exe -ArgumentList '-n','120','127.0.0.1' -PassThru -WindowStyle Hidden; Write-Output ('child_pid=' + $p.Id); Wait-Process -Id $p.Id\""
}

fn parse_marked_pid(value: &Value, marker: &str) -> u64 {
    let preview = value["output_preview"]
        .as_str()
        .unwrap_or_else(|| panic!("poll has no output preview: {value}"));
    let start = preview
        .find(marker)
        .unwrap_or_else(|| panic!("missing {marker:?} in {value}"))
        + marker.len();
    let digits: String = preview[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("malformed pid after {marker:?} in {value}"))
}

#[test]
fn handoff_returns_the_oracle_subagent_only_error() {
    let runtime = ToolRuntime::production();
    let (outcome, parsed) = dispatch_json(
        &runtime,
        "process_manage",
        &json!({
            "action": "handoff",
            "session_id": "proc_4dae56ca81f6",
            "data": "purpose sentence",
        }),
        None,
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(outcome.code, None);
    assert_eq!(parsed["error"], HANDOFF_SUBAGENT_ONLY);

    let (outcome, parsed) = dispatch_json(
        &runtime,
        "process_manage",
        &json!({"action": "handoff"}),
        None,
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(parsed["error"], "session_id is required for handoff");
}

/// The production PTY path is util-linux `script`, which only exists on Linux.
#[cfg(target_os = "linux")]
#[test]
fn pty_background_session_has_a_terminal_and_takes_input() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({
            "command": "if [ -t 0 ] && [ -t 1 ]; then echo PTY_TTY; else echo PTY_PIPE; fi; read line; echo GOT:$line",
            "background": true,
            "pty": true,
        }),
    );
    assert_eq!(
        started["pty_fallback"],
        Value::Null,
        "no PTY backend: {started}"
    );
    let session_id = started["session_id"].as_str().expect("session id");
    wait_for_output(&runtime, session_id, "PTY_TTY");
    let submitted = dispatch_ok(
        &runtime,
        "process_manage",
        &json!({"action": "submit", "session_id": session_id, "data": "hello"}),
    );
    assert_eq!(submitted["status"], "ok", "{submitted}");
    wait_for_output(&runtime, session_id, "GOT:hello");
    let exited = wait_for_exit(&runtime, session_id);
    assert_eq!(exited["exit_code"], 0, "{exited}");
}

/// Windows has no winpty/pywinpty backend wired into this runtime, so
/// `pty=true` must truthfully report the pipe fallback instead of claiming a
/// terminal, while still keeping the oracle's silent-background hint.
#[cfg(windows)]
#[test]
fn pty_background_reports_the_pipe_fallback_on_windows() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({
            "command": "exit /b 0",
            "background": true,
            "pty": true,
        }),
    );
    assert_eq!(
        started["pty_fallback"], "the PTY library (ptyprocess/pywinpty) is not installed",
        "pty=true must report the missing Windows PTY backend: {started}"
    );
    let hint = started["hint"]
        .as_str()
        .expect("silent-background hint on fallback");
    assert!(
        hint.contains("runs SILENTLY"),
        "fallback keeps the oracle's silent-background hint: {started}"
    );
    let session_id = started["session_id"].as_str().expect("session id");
    let exited = wait_for_exit(&runtime, session_id);
    assert_eq!(exited["exit_code"], 0, "{exited}");
}

/// A real Windows pipe-backed background process must still accept `submit`
/// input even though it has no pseudo-terminal.
#[cfg(windows)]
#[test]
fn pipe_background_session_takes_submit_on_windows() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({
            "command": "setlocal enabledelayedexpansion\r\nset /p \"line=\"\r\necho GOT:!line!\r\nexit /b 0",
            "background": true,
        }),
    );
    assert!(
        started.get("pty_fallback").is_none(),
        "a pipe background process must not report a PTY fallback: {started}"
    );
    let session_id = started["session_id"].as_str().expect("session id");
    let submitted = dispatch_ok(
        &runtime,
        "process_manage",
        &json!({"action": "submit", "session_id": session_id, "data": "hello"}),
    );
    assert_eq!(submitted["status"], "ok", "{submitted}");
    wait_for_output(&runtime, session_id, "GOT:hello");
    let exited = wait_for_exit(&runtime, session_id);
    assert_eq!(exited["exit_code"], 0, "{exited}");
}

#[test]
fn pty_close_sends_eof_and_ends_the_session() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({"command": "cat", "background": true, "pty": true}),
    );
    let session_id = started["session_id"].as_str().expect("session id");
    dispatch_ok(
        &runtime,
        "process_manage",
        &json!({"action": "write", "session_id": session_id, "data": "hello\n"}),
    );
    wait_for_output(&runtime, session_id, "hello");
    let closed = dispatch_ok(
        &runtime,
        "process_manage",
        &json!({"action": "close", "session_id": session_id}),
    );
    assert_eq!(closed["status"], "ok", "{closed}");
    let exited = wait_for_exit(&runtime, session_id);
    assert_eq!(exited["exit_code"], 0, "{exited}");
}

#[test]
fn notify_spawn_succeeds_with_the_oracle_unsupported_note() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({"command": "printf 'notified\\n'", "background": true, "notify": true}),
    );
    let session_id = started["session_id"].as_str().expect("session id");
    assert_eq!(started["notify_on_complete"], false, "{started}");
    assert_eq!(started["notify_unsupported"], ASYNC_UNSUPPORTED_NOTE);
    assert!(started.get("hint").is_none(), "{started}");
    let exited = wait_for_exit(&runtime, session_id);
    assert_eq!(exited["exit_code"], 0, "{exited}");
}

#[test]
fn watch_patterns_are_dropped_with_the_same_unsupported_note() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({
            "command": "printf 'ready\\n'; sleep 0.1",
            "background": true,
            "notify": ["ready"],
        }),
    );
    let session_id = started["session_id"].as_str().expect("session id");
    assert_eq!(started["notify_on_complete"], false, "{started}");
    assert_eq!(started["notify_unsupported"], ASYNC_UNSUPPORTED_NOTE);
    assert!(started.get("watch_patterns").is_none(), "{started}");
    let _ = wait_for_exit(&runtime, session_id);
}

#[test]
fn heartbeat_is_ignored_when_completions_cannot_be_delivered() {
    let runtime = ToolRuntime::production();
    let started = spawn_terminal(
        &runtime,
        json!({"command": "sleep 0.1", "background": true, "heartbeat": 60}),
    );
    let session_id = started["session_id"].as_str().expect("session id");
    assert_eq!(started["notify_on_complete"], false, "{started}");
    assert_eq!(started["notify_unsupported"], ASYNC_UNSUPPORTED_NOTE);
    assert_eq!(started["heartbeat_ignored"], HEARTBEAT_UNSUPPORTED_NOTE);
    assert!(started.get("hint").is_none(), "{started}");
    let _ = wait_for_exit(&runtime, session_id);
}

#[test]
fn persist_on_release_survives_runtime_drop_and_can_be_killed() {
    let session = "persist-lane-test";
    let runtime = ToolRuntime::production();
    let (outcome, started) = dispatch_json(
        &runtime,
        "terminal",
        &json!({
            "command": long_running_tree_command(),
            "background": true,
            "persist_on_release": true,
        }),
        Some(session),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert_eq!(started["persist_on_release"], true, "{started}");
    let session_id = started["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let pid = started["pid"].as_u64().expect("pid");
    let tree_poll = wait_for_output(&runtime, &session_id, "child_pid=");
    let child_pid = parse_marked_pid(&tree_poll, "child_pid=");
    assert_ne!(child_pid, pid, "grandchild must be a distinct process");

    drop(runtime);

    // A later runtime in the same conversation can still observe and stop it.
    let later = ToolRuntime::production();
    let (outcome, listed) = dispatch_json(
        &later,
        "process_manage",
        &json!({"action": "list"}),
        Some(session),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let entry = listed["processes"]
        .as_array()
        .expect("process list")
        .iter()
        .find(|entry| entry["session_id"] == session_id.as_str())
        .unwrap_or_else(|| panic!("persisted process missing from list: {listed}"));
    assert_eq!(entry["persist_on_release"], true, "{entry}");
    assert_eq!(entry["status"], "running", "{entry}");

    let polled = poll(&later, &session_id);
    assert_eq!(polled["status"], "running", "{polled}");
    let killed = dispatch_ok(
        &later,
        "process_manage",
        &json!({"action": "kill", "session_id": session_id}),
    );
    assert_eq!(killed["status"], "killed", "{killed}");
    wait_for_pid_gone(pid);
    wait_for_pid_gone(child_pid);
}

#[test]
fn foreground_heartbeat_is_normalized_away() {
    let runtime = ToolRuntime::production();
    let value = dispatch_ok(
        &runtime,
        "terminal",
        &json!({"command": "printf 'foreground-ok\\n'", "heartbeat": 60}),
    );
    assert_eq!(value["exit_code"], 0, "{value}");
    assert!(value["output"]
        .as_str()
        .expect("output")
        .contains("foreground-ok"));
}

#[test]
fn promoted_foreground_timeout_says_completions_cannot_arrive() {
    let runtime = ToolRuntime::production();
    let value = dispatch_ok(
        &runtime,
        "terminal",
        &json!({"command": "printf 'promoted\\n'", "timeout": 601}),
    );
    assert_eq!(value["output"], "Background process started", "{value}");
    assert_eq!(value["notify_on_complete"], false, "{value}");
    assert_eq!(value["notify_unsupported"], ASYNC_UNSUPPORTED_NOTE);
    let note = value["promoted_from_foreground"]
        .as_str()
        .expect("promoted note");
    assert!(
        note.contains("Requested foreground timeout 601s exceeds the 600s cap"),
        "{note}"
    );
    assert!(
        note.contains("This session cannot receive completion notifications"),
        "{note}"
    );
    assert!(value.get("hint").is_none(), "{value}");
    let session_id = value["session_id"].as_str().expect("session id");
    let _ = wait_for_exit(&runtime, session_id);
}
