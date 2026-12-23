//! Real scheduler execution tests: due selection, claim, script/no-agent
//! semantics, prompt routing, cancellation, and restart reconciliation.
//!
//! Every fixture lives in a temp profile home. Scripts are real subprocesses
//! (shell on Unix, Python on Windows) so timeout, cancellation, and
//! process-group teardown are exercised end to end.

use hermes_agent_rs::cron::{RunRecord, RunStatus, RunTrigger, Scheduler};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);
/// Tool dispatch caps a call at 5s. This suite runs real subprocesses, so keep
/// one test in flight at a time: under a loaded build host, parallel cases
/// starve each other past that wall-clock deadline.
static SUITE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static SERIAL: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) };
}

fn serial() {
    SERIAL.with(|slot| {
        if slot.borrow().is_none() {
            *slot.borrow_mut() = Some(
                SUITE_LOCK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
        }
    });
}

fn temp_home(label: &str) -> ProfileHome {
    serial();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-cron-sched-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn runtime_for(home: &ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home.clone())
}

fn call(runtime: &ToolRuntime, args: Value) -> (DispatchStatus, Value) {
    let outcome = runtime.dispatch(
        DispatchRequest::new("cronjob_manage", &args.to_string()).timeout(Duration::from_secs(30)),
    );
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed)
}

fn call_ok(runtime: &ToolRuntime, args: Value) -> Value {
    let (status, body) = call(runtime, args);
    assert_eq!(status, DispatchStatus::Ok, "call failed: {body}");
    assert_eq!(body["success"], json!(true), "action failed: {body}");
    body
}

fn scripts_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("scripts")
}

fn script_file(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.py")
    } else {
        format!("{stem}.sh")
    }
}

fn echo_script(text: &str) -> String {
    if cfg!(windows) {
        format!("print({text:?})\n")
    } else {
        format!("echo {text}\n")
    }
}

fn silent_script() -> String {
    if cfg!(windows) {
        "pass\n".to_owned()
    } else {
        ":\n".to_owned()
    }
}

fn fail_script() -> String {
    if cfg!(windows) {
        "import sys\nprint(\"boom\", file=sys.stderr)\nsys.exit(3)\n".to_owned()
    } else {
        "echo boom >&2\nexit 3\n".to_owned()
    }
}

fn sleep_script() -> String {
    if cfg!(windows) {
        "import time\ntime.sleep(30)\n".to_owned()
    } else {
        "sleep 30\n".to_owned()
    }
}

fn python_path_literal(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    format!("{text:?}")
}

fn append_script(path: &std::path::Path, line: &str) -> String {
    if cfg!(windows) {
        format!(
            "with open({}, \"a\", encoding=\"utf-8\") as handle:\n    handle.write({line:?} + \"\\n\")\n",
            python_path_literal(path)
        )
    } else {
        format!("echo {line} >> {}\n", path.display())
    }
}

fn live_script(pid_file: &std::path::Path, sleeper_file: &std::path::Path) -> String {
    if cfg!(windows) {
        format!(
            "import os, subprocess, sys\n\
with open({}, \"w\", encoding=\"utf-8\") as handle:\n    handle.write(str(os.getpid()))\n\
child = subprocess.Popen([sys.executable, \"-c\", \"import time; time.sleep(30)\"])\n\
with open({}, \"w\", encoding=\"utf-8\") as handle:\n    handle.write(str(child.pid))\n\
sys.exit(child.wait())\n",
            python_path_literal(pid_file),
            python_path_literal(sleeper_file)
        )
    } else {
        format!(
            "echo $$ > {}\nsleep 30 &\necho $! > {}\nwait\n",
            pid_file.display(),
            sleeper_file.display()
        )
    }
}

fn install_script(home: &ProfileHome, name: &str, body: &str) {
    let dir = scripts_dir(home);
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn create_no_agent(runtime: &ToolRuntime, name: &str, schedule: &str, script: &str) -> String {
    let created = call_ok(
        runtime,
        json!({
            "action": "create",
            "name": name,
            "schedule": schedule,
            "no_agent": true,
            "script": script,
        }),
    );
    created["job_id"].as_str().unwrap().to_owned()
}

fn read_jobs(home: &ProfileHome) -> Value {
    serde_json::from_str(&fs::read_to_string(home.home.join("cron/jobs.json")).unwrap()).unwrap()
}

fn job_value(home: &ProfileHome, job_id: &str) -> Value {
    read_jobs(home)["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == job_id)
        .cloned()
        .unwrap()
}

fn read_executions(home: &ProfileHome) -> Vec<Value> {
    let path = home.home.join("cron/executions.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Value>(&text)
        .unwrap()
        .get("executions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn next_run_at(home: &ProfileHome, job_id: &str) -> chrono::DateTime<chrono::Utc> {
    let job = job_value(home, job_id);
    let value = job["next_run_at"].as_str().unwrap();
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn add_job_number(home: &ProfileHome, job_id: &str, key: &str, value: i64) {
    let path = home.home.join("cron/jobs.json");
    let mut root = read_jobs(home);
    for job in root["jobs"].as_array_mut().unwrap() {
        if job["id"] == job_id {
            job[key] = json!(value);
        }
    }
    fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

fn process_gone(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        !PathBuf::from(format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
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
        let wanted = pid.to_string();
        !String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            line.split(',')
                .nth(1)
                .is_some_and(|field| field.trim_matches('"').trim() == wanted)
        })
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        !std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn read_pid(path: &PathBuf) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[test]
fn due_job_fires_once_and_retires() {
    let home = temp_home("due-once");
    let runtime = runtime_for(&home);
    let script = script_file("once");
    install_script(&home, &script, &echo_script("fired"));
    let job_id = create_no_agent(&runtime, "due once", "in 1m", &script);
    let due = next_run_at(&home, &job_id);
    let scheduler = Scheduler::new(home.clone());

    let first = scheduler.tick(due + chrono::Duration::seconds(1)).unwrap();
    assert_eq!(first.fired, 1, "{:?}", first.runs);
    assert_eq!(first.runs[0].status, RunStatus::Ok);
    assert_eq!(first.runs[0].delivery_payload.as_deref(), Some("fired"));

    let job = job_value(&home, &job_id);
    assert!(job["last_run_at"].is_string(), "{job}");
    assert_eq!(job["last_status"], "ok");
    assert_eq!(job["repeat"]["completed"], 1);
    assert_eq!(job["state"], "completed");
    assert_eq!(job["enabled"], false);
    assert!(job["next_run_at"].is_null());

    // A second tick at the same instant (and later) must not fire it again.
    let second = scheduler.tick(due + chrono::Duration::seconds(2)).unwrap();
    assert_eq!(second.fired, 0, "{:?}", second.runs);
    let executions = scheduler.executions().unwrap();
    assert_eq!(executions.len(), 1, "{executions:?}");
}

#[test]
fn paused_job_does_not_fire() {
    let home = temp_home("paused");
    let runtime = runtime_for(&home);
    let script = script_file("paused");
    install_script(&home, &script, &echo_script("should-not-run"));
    let created = call_ok(
        &runtime,
        json!({
            "action": "create",
            "name": "paused job",
            "schedule": "30m",
            "no_agent": true,
            "script": script,
            "paused": true,
        }),
    );
    let _job_id = created["job_id"].as_str().unwrap();
    assert!(created["job"]["next_run_at"].is_null());

    let scheduler = Scheduler::new(home.clone());
    let report = scheduler
        .tick(chrono::Utc::now() + chrono::Duration::hours(2))
        .unwrap();
    assert_eq!(report.fired, 0, "{:?}", report.runs);
    assert!(scheduler.executions().unwrap().is_empty());
}

#[test]
fn repeat_bookkeeping_advances_then_retires() {
    let home = temp_home("repeat");
    let runtime = runtime_for(&home);
    let script = script_file("repeat");
    install_script(&home, &script, &echo_script("tick"));
    let created = call_ok(
        &runtime,
        json!({
            "action": "create",
            "name": "repeat twice",
            "schedule": "30m",
            "repeat": 2,
            "no_agent": true,
            "script": script,
        }),
    );
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    let scheduler = Scheduler::new(home.clone());

    let first_due = next_run_at(&home, &job_id);
    let first = scheduler
        .tick(first_due + chrono::Duration::seconds(1))
        .unwrap();
    assert_eq!(first.fired, 1, "{:?}", first.runs);
    let job = job_value(&home, &job_id);
    assert_eq!(job["repeat"]["completed"], 1);
    assert_eq!(job["state"], "scheduled");

    let second_due = next_run_at(&home, &job_id);
    assert!(second_due > first_due, "next_run_at did not advance");
    let second = scheduler
        .tick(second_due + chrono::Duration::seconds(1))
        .unwrap();
    assert_eq!(second.fired, 1, "{:?}", second.runs);
    let job = job_value(&home, &job_id);
    assert_eq!(job["repeat"]["completed"], 2);
    assert_eq!(job["state"], "completed");
    assert!(job["next_run_at"].is_null());

    let third = scheduler
        .tick(second_due + chrono::Duration::hours(1))
        .unwrap();
    assert_eq!(third.fired, 0);
    assert_eq!(scheduler.executions().unwrap().len(), 2);
}

#[test]
fn script_empty_stdout_is_silent() {
    let home = temp_home("empty");
    let runtime = runtime_for(&home);
    let script = script_file("silent");
    install_script(&home, &script, &silent_script());
    let job_id = create_no_agent(&runtime, "silent", "30m", &script);
    let scheduler = Scheduler::new(home.clone());
    let outcome = scheduler.run_now(&job_id, None).unwrap();
    assert!(outcome.executed);
    let record = outcome.record.unwrap();
    assert_eq!(record.status, RunStatus::Ok);
    assert!(record.silent);
    assert!(record.delivery_payload.is_none());
    assert_eq!(record.delivery_kind, "none");
}

#[test]
fn script_nonzero_exit_records_error_alert() {
    let home = temp_home("exit");
    let runtime = runtime_for(&home);
    let script = script_file("fail");
    install_script(&home, &script, &fail_script());
    let job_id = create_no_agent(&runtime, "failing watchdog", "30m", &script);
    let scheduler = Scheduler::new(home.clone());
    let outcome = scheduler.run_now(&job_id, None).unwrap();
    let record = outcome.record.unwrap();
    assert_eq!(record.status, RunStatus::Error);
    assert_eq!(record.exit_code, Some(3));
    assert!(record
        .error
        .as_deref()
        .unwrap()
        .contains("Script exited with code 3"));
    assert!(record.error.as_deref().unwrap().contains("boom"));
    assert_eq!(record.delivery_kind, "error_alert");
    assert!(record
        .delivery_payload
        .as_deref()
        .unwrap()
        .contains("script failed"));
    assert!(record.stderr_bytes > 0);
}

#[test]
fn script_timeout_records_timeout_and_kills_process_group() {
    let home = temp_home("timeout");
    let runtime = runtime_for(&home);
    let pid_file = home.root.join("timeout.pid");
    let sleeper_file = home.root.join("timeout-sleeper.pid");
    let script = script_file("sleepy");
    install_script(&home, &script, &live_script(&pid_file, &sleeper_file));
    let job_id = create_no_agent(&runtime, "slow", "30m", &script);
    add_job_number(&home, &job_id, "timeout_seconds", 1);

    let scheduler = Scheduler::new(home.clone());
    let outcome = scheduler.run_now(&job_id, None).unwrap();
    let record = outcome.record.unwrap();
    assert_eq!(record.status, RunStatus::Timeout, "{record:?}");
    assert!(record
        .error
        .as_deref()
        .unwrap()
        .contains("Script timed out after 1s"));
    assert_eq!(record.delivery_kind, "error_alert");

    let script_pid = read_pid(&pid_file).expect("script pid");
    let sleeper_pid = read_pid(&sleeper_file).expect("sleeper pid");
    assert!(
        wait_until(
            || process_gone(script_pid) && process_gone(sleeper_pid),
            Duration::from_secs(10)
        ),
        "orphaned processes: script={script_pid} sleeper={sleeper_pid}"
    );
}

#[test]
fn cancel_live_run_records_cancelled_without_orphans() {
    let home = temp_home("cancel");
    let runtime = runtime_for(&home);
    let pid_file = home.root.join("cancel.pid");
    let sleeper_file = home.root.join("cancel-sleeper.pid");
    let script = script_file("cancel");
    install_script(&home, &script, &live_script(&pid_file, &sleeper_file));
    let job_id = create_no_agent(&runtime, "cancellable", "30m", &script);
    let scheduler = Scheduler::new(home.clone());
    let runner = {
        let scheduler = scheduler.clone();
        let job_id = job_id.clone();
        thread::spawn(move || scheduler.run_now(&job_id, None))
    };

    assert!(
        wait_until(
            || {
                !read_executions(&home).is_empty()
                    && read_pid(&pid_file).is_some()
                    && read_pid(&sleeper_file).is_some()
            },
            Duration::from_secs(20)
        ),
        "run never reached the live script"
    );
    let script_pid = read_pid(&pid_file).expect("script pid");
    let cancelled = scheduler.cancel(&job_id).unwrap();
    assert!(cancelled.cancelled, "{cancelled:?}");
    let execution_id = cancelled.execution_id.expect("execution id");
    let outcome = runner.join().unwrap().unwrap();
    assert!(outcome.executed);

    let records = scheduler.executions().unwrap();
    let record = records
        .iter()
        .find(|record| record.execution_id == execution_id)
        .expect("cancelled record");
    assert_eq!(record.status, RunStatus::Cancelled, "{record:?}");
    assert_eq!(record.delivery_kind, "none");

    let sleeper_pid = read_pid(&sleeper_file).expect("sleeper pid");
    assert!(
        wait_until(
            || process_gone(script_pid) && process_gone(sleeper_pid),
            Duration::from_secs(10)
        ),
        "orphaned processes: script={script_pid} sleeper={sleeper_pid}"
    );
}

#[test]
fn two_concurrent_ticks_fire_once() {
    let home = temp_home("concurrent");
    let runtime = runtime_for(&home);
    let counter_file = home.root.join("fires.txt");
    let script = script_file("count");
    install_script(&home, &script, &append_script(&counter_file, "fire"));
    let created = call_ok(
        &runtime,
        json!({
            "action": "create",
            "name": "single fire",
            "schedule": "in 1m",
            "no_agent": true,
            "script": script,
        }),
    );
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    let due = next_run_at(&home, &job_id) + chrono::Duration::seconds(1);
    let scheduler = Scheduler::new(home.clone());

    let left = {
        let scheduler = scheduler.clone();
        thread::spawn(move || scheduler.tick(due).unwrap())
    };
    let right = {
        let scheduler = scheduler.clone();
        thread::spawn(move || scheduler.tick(due).unwrap())
    };
    let left = left.join().unwrap();
    let right = right.join().unwrap();
    assert_eq!(
        left.fired + right.fired,
        1,
        "{:?} / {:?}",
        left.runs,
        right.runs
    );

    let fires = fs::read_to_string(&counter_file).unwrap();
    assert_eq!(
        fires.lines().count(),
        1,
        "script ran more than once: {fires:?}"
    );
    assert_eq!(scheduler.executions().unwrap().len(), 1);
    assert_eq!(job_value(&home, &job_id)["repeat"]["completed"], 1);
}

#[test]
fn restart_reconciliation_marks_orphan_interrupted() {
    let home = temp_home("restart");
    #[cfg(unix)]
    let mut child = std::process::Command::new("true").spawn().unwrap();
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "exit", "0"])
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();

    let mut record = RunRecord::new(
        "job-orphan",
        "orphan",
        "orphan-execution",
        RunTrigger::Schedule,
        "2026-01-01T00:00:00.000000+00:00",
    );
    record.status = RunStatus::Running;
    record.pid = Some(dead_pid);
    record.process_started_at = None;

    let cron_dir = home.home.join("cron");
    fs::create_dir_all(&cron_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cron_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let ledger = cron_dir.join("executions.json");
    fs::write(
        &ledger,
        serde_json::to_string_pretty(&json!({"executions": [record]})).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let scheduler = Scheduler::new(home.clone());
    let records = scheduler.executions().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, RunStatus::Interrupted, "{records:?}");
    assert!(records[0].ended_at.is_some());
    assert!(records[0].error.as_deref().unwrap().contains("interrupted"));

    // The rewrite is durable: a fresh read (and a fresh scheduler) sees the
    // same terminal status rather than a resurrected `running` row.
    let again = Scheduler::new(home).executions().unwrap();
    assert_eq!(again[0].status, RunStatus::Interrupted);
}

#[test]
fn manual_run_actions_execute_and_bookkeep() {
    for action in ["run", "run_now", "trigger"] {
        let home = temp_home(&format!("action-{action}"));
        let runtime = runtime_for(&home);
        let script = script_file("manual");
        install_script(&home, &script, &echo_script("manual-fire"));
        let job_id = create_no_agent(&runtime, "manual", "in 1m", &script);

        let body = call_ok(
            &runtime,
            json!({"action": action, "job_id": job_id, "prompt": "transient"}),
        );
        assert_eq!(body["executed"], true, "{action}: {body}");
        assert_eq!(body["execution_success"], true, "{action}: {body}");
        assert_eq!(body["run"]["status"], "ok", "{action}: {body}");
        assert_eq!(
            body["run"]["delivery_payload"], "manual-fire",
            "{action}: {body}"
        );
        let job = job_value(&home, &job_id);
        assert!(job["last_run_at"].is_string(), "{action}: {job}");
        assert_eq!(job["last_status"], "ok", "{action}: {job}");
        assert_eq!(job["repeat"]["completed"], 1, "{action}: {job}");
        assert_eq!(job["state"], "completed", "{action}: {job}");
        assert_eq!(body["job"]["state"], "completed", "{action}: {body}");
    }
}

#[test]
fn tool_cancel_stops_a_live_run() {
    let home = temp_home("tool-cancel");
    let runtime = runtime_for(&home);
    let script = script_file("tool-cancel");
    install_script(&home, &script, &sleep_script());
    let job_id = create_no_agent(&runtime, "tool cancellable", "30m", &script);
    let scheduler = Scheduler::new(home.clone());
    let runner = {
        let scheduler = scheduler.clone();
        let job_id = job_id.clone();
        thread::spawn(move || scheduler.run_now(&job_id, None))
    };
    assert!(
        wait_until(
            || !read_executions(&home).is_empty(),
            Duration::from_secs(20)
        ),
        "run never started"
    );
    let body = call_ok(&runtime, json!({"action": "cancel", "job_id": job_id}));
    assert_eq!(body["cancelled"], true, "{body}");
    assert!(body["execution_id"].is_string(), "{body}");
    let outcome = runner.join().unwrap().unwrap();
    assert_eq!(outcome.record.unwrap().status, RunStatus::Cancelled);
}

#[test]
fn prompt_job_uses_configured_provider_route() {
    let home = temp_home("prompt");
    fs::write(
        home.config_path(),
        "model:\n  default: mock\n  provider: mock\n",
    )
    .unwrap();
    let runtime = runtime_for(&home);
    let created = call_ok(
        &runtime,
        json!({"action": "create", "name": "hello", "schedule": "30m", "prompt": "hello"}),
    );
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    let scheduler = Scheduler::new(home.clone());
    let outcome = scheduler.run_now(&job_id, None).unwrap();
    assert!(outcome.executed);
    let record = outcome.record.unwrap();
    assert_eq!(record.status, RunStatus::Ok, "{record:?}");
    assert_eq!(record.delivery_kind, "agent_response");
    assert_eq!(record.delivery_payload.as_deref(), Some("mock: hello"));
}

#[test]
fn prompt_job_without_route_fails_closed_without_claim() {
    let home = temp_home("no-route");
    let runtime = runtime_for(&home);
    let created = call_ok(
        &runtime,
        json!({"action": "create", "name": "no route", "schedule": "30m", "prompt": "hello"}),
    );
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    let before = fs::read(home.home.join("cron/jobs.json")).unwrap();

    let scheduler = Scheduler::new(home.clone());
    let outcome = scheduler.run_now(&job_id, None).unwrap();
    assert!(!outcome.executed);
    assert!(outcome.provider_unavailable);
    let record = outcome.record.unwrap();
    assert_eq!(record.status, RunStatus::Error);
    assert!(record
        .error
        .as_deref()
        .unwrap()
        .contains("no provider route is configured"));

    assert_eq!(
        fs::read(home.home.join("cron/jobs.json")).unwrap(),
        before,
        "a fail-closed preflight must not claim or mutate the job"
    );
    assert_eq!(scheduler.executions().unwrap().len(), 1);

    // The tool lane fails closed with provider_unavailable for this exact
    // fail-closed case, and still does not touch jobs.json.
    let (status, body) = call(&runtime, json!({"action": "run", "job_id": job_id}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(body["code"], "provider_unavailable");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("no provider route is configured"));
    assert_eq!(fs::read(home.home.join("cron/jobs.json")).unwrap(), before);
}
