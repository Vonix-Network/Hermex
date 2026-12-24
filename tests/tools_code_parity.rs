//! Functional and adversarial tests for the persistent per-session
//! `execute_code` kernel: state persistence, reset, exceptions, `sys.exit`,
//! timeout state loss, per-cell RPC continuity, per-owner isolation,
//! idle reaping, LRU capacity, and explicit shutdown. Every case enters
//! through `ToolRuntime::dispatch` with an explicit interpreter and private
//! root; the kernel runs inside the same verified bubblewrap sandbox as the
//! per-call path.

#![cfg(unix)]

use hermes_agent_rs::tools::{
    gateway_registry_for_toolsets_with_code_config, CodeExecutionConfig, DispatchOutcome,
    DispatchRequest, DispatchStatus, ToolRuntime, CODE_EXECUTION_TOOLSET,
};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use hermes_agent_rs::terminal::{
    BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec,
};
use std::os::unix::process::ExitStatusExt;

/// Session kernels share one process-wide registry (capacity is process-wide,
/// like the oracle), so these tests serialize on one mutex. Other test files
/// run in separate processes and do not enable session kernels.
static KERNEL_TESTS: Mutex<()> = Mutex::new(());

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hermes-rs-code-parity-{}-{label}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut builder = fs::DirBuilder::new();
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).expect("test root");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn python_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HERMES_EXECUTE_CODE_PYTHON") {
        return fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(path));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for name in ["python3", "python"] {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(name);
            if candidate.is_file() {
                if let Ok(canonical) = fs::canonicalize(&candidate) {
                    return canonical;
                }
            }
        }
    }
    panic!("python3 is required for execute_code tests");
}

fn kernel_config(root: &TestRoot) -> CodeExecutionConfig {
    CodeExecutionConfig::default()
        .with_python(python_path())
        .with_private_root(root.path())
        .with_session_kernel(true)
        .with_max_session_kernels(4)
        .with_kernel_idle_timeout(Duration::from_secs(600))
}

fn runtime_with(config: CodeExecutionConfig) -> ToolRuntime {
    let registry = gateway_registry_for_toolsets_with_code_config(
        &[CODE_EXECUTION_TOOLSET.to_owned()],
        config,
    )
    .expect("code_execution registry");
    ToolRuntime::from_registry(registry).expect("runtime")
}

fn unique_session(label: &str) -> String {
    format!("parity-{label}-{}", rand::random::<u64>())
}

fn session_guard(sessions: &[String]) -> impl Drop {
    struct Guard {
        sessions: Vec<String>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            for session in &self.sessions {
                CodeExecutionConfig::shutdown_session_kernels_for_session(session);
            }
        }
    }
    Guard {
        sessions: sessions.to_vec(),
    }
}

fn dispatch_code(
    runtime: &ToolRuntime,
    session: &str,
    code: &str,
    reset: bool,
    timeout: Option<Duration>,
) -> (DispatchOutcome, Value) {
    let arguments = json!({"code": code, "reset": reset}).to_string();
    let mut request = DispatchRequest::new("execute_code", &arguments).session(session);
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    let outcome = runtime.dispatch(request);
    let body = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome, body)
}

fn ok_code(
    runtime: &ToolRuntime,
    session: &str,
    code: &str,
    reset: bool,
    timeout: Option<Duration>,
) -> Value {
    let (outcome, body) = dispatch_code(runtime, session, code, reset, timeout);
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "dispatch failed: {}",
        outcome.content
    );
    body
}

fn lock_kernel_tests() -> MutexGuard<'static, ()> {
    KERNEL_TESTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

#[test]
fn session_kernel_persists_state_and_reset_clears_it() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("persist");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("persist");
    let _guard = session_guard(std::slice::from_ref(&session));

    let first = ok_code(
        &runtime,
        &session,
        "counter = 40\nprint('seed')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert!(
        first["output"].as_str().unwrap_or("").contains("seed"),
        "{first}"
    );
    assert_eq!(first["kernel"]["persistent"], true, "{first}");
    assert_eq!(first["kernel"]["mode"], "session", "{first}");
    assert_eq!(first["kernel"]["reused"], false, "{first}");
    assert_eq!(first["kernel"]["execution_count"], 1, "{first}");
    assert_eq!(first["kernel"]["state_reset"], false, "{first}");

    let second = ok_code(
        &runtime,
        &session,
        "counter += 2\nprint(counter)\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert!(
        second["output"].as_str().unwrap_or("").contains("42"),
        "{second}"
    );
    assert_eq!(second["kernel"]["reused"], true, "{second}");
    assert_eq!(second["kernel"]["execution_count"], 2, "{second}");

    let reset = ok_code(
        &runtime,
        &session,
        "print('fresh-after-reset')\n",
        true,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(reset["status"], "success", "{reset}");
    assert_eq!(reset["kernel"]["reset_requested"], true, "{reset}");
    assert_eq!(reset["kernel"]["state_reset"], true, "{reset}");
    assert_eq!(reset["kernel"]["reused"], false, "{reset}");
    assert_eq!(reset["kernel"]["execution_count"], 1, "{reset}");

    let after = ok_code(
        &runtime,
        &session,
        "print('counter' in globals())\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(after["status"], "success", "{after}");
    assert!(
        after["output"].as_str().unwrap_or("").contains("False"),
        "{after}"
    );
    assert_eq!(after["kernel"]["reused"], true, "{after}");
    assert_eq!(after["kernel"]["execution_count"], 2, "{after}");
}

#[test]
fn session_kernel_survives_exceptions_and_sys_exit_ends_it() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("errors");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("errors");
    let _guard = session_guard(std::slice::from_ref(&session));

    let seeded = ok_code(
        &runtime,
        &session,
        "value = 7\nprint('seeded')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(seeded["status"], "success", "{seeded}");

    let failed = ok_code(
        &runtime,
        &session,
        "raise ValueError('cell boom')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(failed["status"], "error", "{failed}");
    assert_eq!(failed["exit_code"], 1, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap_or("")
            .contains("ValueError: cell boom"),
        "{failed}"
    );
    assert_eq!(failed["kernel"]["reused"], true, "{failed}");
    assert_eq!(failed["kernel"]["execution_count"], 2, "{failed}");

    let still = ok_code(
        &runtime,
        &session,
        "print(value)\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(still["status"], "success", "{still}");
    assert!(
        still["output"].as_str().unwrap_or("").contains("7"),
        "{still}"
    );
    assert_eq!(still["kernel"]["reused"], true, "{still}");
    assert_eq!(still["kernel"]["execution_count"], 3, "{still}");

    let exited = ok_code(
        &runtime,
        &session,
        "import sys\nprint('leaving')\nsys.exit(7)\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(exited["status"], "success", "{exited}");
    assert_eq!(exited["kernel"]["ended"], true, "{exited}");
    assert_eq!(exited["kernel"]["execution_count"], 4, "{exited}");

    let next = ok_code(
        &runtime,
        &session,
        "print('value' in globals())\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(next["status"], "success", "{next}");
    assert!(
        next["output"].as_str().unwrap_or("").contains("False"),
        "{next}"
    );
    assert_eq!(next["kernel"]["reused"], false, "{next}");
    assert_eq!(next["kernel"]["execution_count"], 1, "{next}");
}

#[test]
fn session_kernel_rpc_sequence_and_tool_budget_span_cells() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("rpc");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("rpc");
    let _guard = session_guard(std::slice::from_ref(&session));

    let first = ok_code(
        &runtime,
        &session,
        "from hermes_tools import write_file\nres = write_file('kernel-note.txt', 'alpha')\nprint(res['bytes_written'])\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(first["tool_calls_made"], 1, "{first}");
    assert!(
        first["output"].as_str().unwrap_or("").contains("5"),
        "{first}"
    );
    assert_eq!(first["workspace_limits"]["bytes_written"], 5, "{first}");
    assert_eq!(first["workspace_limits"]["entries_created"], 1, "{first}");

    let second = ok_code(
        &runtime,
        &session,
        "from hermes_tools import read_file, write_file\nprint(read_file('kernel-note.txt')['content'])\nwrite_file('kernel-second.txt', 'beta')\nprint('wrote')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(second["kernel"]["reused"], true, "{second}");
    assert_eq!(second["kernel"]["execution_count"], 2, "{second}");
    assert_eq!(second["tool_calls_made"], 1, "{second}");
    assert!(
        second["output"].as_str().unwrap_or("").contains("alpha"),
        "{second}"
    );
    assert!(
        second["output"].as_str().unwrap_or("").contains("wrote"),
        "{second}"
    );
    assert_eq!(second["workspace_limits"]["bytes_written"], 4, "{second}");
    assert_eq!(second["workspace_limits"]["entries_created"], 1, "{second}");
}

#[test]
fn session_kernel_timeout_kills_kernel_and_reports_lost_state() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("timeout");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("timeout");
    let _guard = session_guard(std::slice::from_ref(&session));

    let warm = ok_code(
        &runtime,
        &session,
        "print('warm')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(warm["status"], "success", "{warm}");

    let started = Instant::now();
    let timed_out = ok_code(
        &runtime,
        &session,
        "import time\nkept = 'state'\nprint('before-timeout', flush=True)\ntime.sleep(30)\n",
        false,
        Some(Duration::from_secs(5)),
    );
    let elapsed = started.elapsed();
    assert_eq!(timed_out["status"], "timeout", "{timed_out}");
    assert_eq!(timed_out["exit_code"], -1, "{timed_out}");
    let error = timed_out["error"].as_str().unwrap_or("");
    assert!(error.contains("Cell timed out"), "{timed_out}");
    assert!(error.contains("state was lost"), "{timed_out}");
    assert_eq!(timed_out["kernel"]["state_lost"], true, "{timed_out}");
    assert_eq!(timed_out["kernel"]["ended"], true, "{timed_out}");
    assert!(
        elapsed < Duration::from_secs(25),
        "timeout took too long: {elapsed:?}"
    );

    let fresh = ok_code(
        &runtime,
        &session,
        "print('kept' in globals())\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(fresh["status"], "success", "{fresh}");
    assert!(
        fresh["output"].as_str().unwrap_or("").contains("False"),
        "{fresh}"
    );
    assert_eq!(fresh["kernel"]["reused"], false, "{fresh}");
    assert_eq!(fresh["kernel"]["execution_count"], 1, "{fresh}");
}

#[test]
fn session_kernel_isolated_by_config_and_shutdown_by_session() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("owners");
    let other_root = TestRoot::new("owners-other");
    let session = unique_session("owners");
    let _guard = session_guard(std::slice::from_ref(&session));

    let runtime_a = runtime_with(kernel_config(&root));
    let runtime_b = runtime_with(kernel_config(&root));
    let runtime_other = runtime_with(kernel_config(&other_root));

    let seeded = ok_code(
        &runtime_a,
        &session,
        "token = 'shared'\nprint('seeded')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(seeded["status"], "success", "{seeded}");

    let shared = ok_code(
        &runtime_b,
        &session,
        "print(token)\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(shared["status"], "success", "{shared}");
    assert!(
        shared["output"].as_str().unwrap_or("").contains("shared"),
        "{shared}"
    );
    assert_eq!(shared["kernel"]["reused"], true, "{shared}");
    assert_eq!(shared["kernel"]["execution_count"], 2, "{shared}");

    let isolated = ok_code(
        &runtime_other,
        &session,
        "print('token' in globals())\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(isolated["status"], "success", "{isolated}");
    assert!(
        isolated["output"].as_str().unwrap_or("").contains("False"),
        "{isolated}"
    );
    assert_eq!(isolated["kernel"]["reused"], false, "{isolated}");
    assert_eq!(isolated["kernel"]["execution_count"], 1, "{isolated}");
    assert!(CodeExecutionConfig::live_session_kernel_count() >= 2);

    let stopped = CodeExecutionConfig::shutdown_session_kernels_for_session(&session);
    assert!(stopped >= 2, "expected both kernels stopped, got {stopped}");
    assert_eq!(CodeExecutionConfig::live_session_kernel_count(), 0);

    let fresh = ok_code(
        &runtime_a,
        &session,
        "print('token' in globals())\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(fresh["status"], "success", "{fresh}");
    assert!(
        fresh["output"].as_str().unwrap_or("").contains("False"),
        "{fresh}"
    );
    assert_eq!(fresh["kernel"]["reused"], false, "{fresh}");
    assert_eq!(fresh["kernel"]["execution_count"], 1, "{fresh}");
}

#[test]
fn session_kernel_registry_evicts_lru_and_reaps_idle() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("capacity");
    let sessions: Vec<String> = ["lru-one", "lru-two", "lru-three", "idle-one", "idle-two"]
        .iter()
        .map(|label| unique_session(label))
        .collect();
    let _guard = session_guard(&sessions);

    let bounded = kernel_config(&root)
        .with_max_session_kernels(2)
        .with_kernel_idle_timeout(Duration::from_secs(60));
    let runtime = runtime_with(bounded);

    for (session, code) in [
        (&sessions[0], "print('one')\n"),
        (&sessions[1], "print('two')\n"),
        (&sessions[2], "print('three')\n"),
    ] {
        let body = ok_code(
            &runtime,
            session,
            code,
            false,
            Some(Duration::from_secs(120)),
        );
        assert_eq!(body["status"], "success", "{body}");
    }
    assert_eq!(
        CodeExecutionConfig::live_session_kernel_count(),
        2,
        "LRU cap must bound live kernels"
    );
    let evicted = ok_code(
        &runtime,
        &sessions[0],
        "print('reborn')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(evicted["kernel"]["reused"], false, "{evicted}");
    assert_eq!(
        CodeExecutionConfig::live_session_kernel_count(),
        2,
        "spawning after eviction must stay at the cap"
    );

    for session in &sessions[..3] {
        CodeExecutionConfig::shutdown_session_kernels_for_session(session);
    }
    assert_eq!(CodeExecutionConfig::live_session_kernel_count(), 0);

    let short = kernel_config(&root).with_kernel_idle_timeout(Duration::from_millis(250));
    let idle_runtime = runtime_with(short);
    let first = ok_code(
        &idle_runtime,
        &sessions[3],
        "print('idle-one')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(CodeExecutionConfig::live_session_kernel_count(), 1);
    thread::sleep(Duration::from_millis(700));
    let second = ok_code(
        &idle_runtime,
        &sessions[4],
        "print('idle-two')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(
        CodeExecutionConfig::live_session_kernel_count(),
        1,
        "idle-expired kernels must be swept when a new kernel is acquired"
    );
    let reborn = ok_code(
        &idle_runtime,
        &sessions[3],
        "print('idle-reborn')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(reborn["kernel"]["reused"], false, "{reborn}");
}

struct FakeRemoteBackend {
    workspace: PathBuf,
}

impl TerminalBackend for FakeRemoteBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Ssh
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        use std::process::{Command, Stdio};
        let started = Instant::now();
        if spec.command.trim() == "pwd" {
            return Ok(TerminalOutcome {
                stdout: format!("{}\n", self.workspace.display()),
                stderr: String::new(),
                exit_code: 0,
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_bytes: self.workspace.display().to_string().len() as u64,
                stderr_bytes: 0,
                duration: started.elapsed(),
            });
        }
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&spec.command)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(TerminalError::Io)?;
        let deadline = Instant::now() + spec.timeout;
        let mut timed_out = false;
        loop {
            if child.try_wait().map_err(TerminalError::Io)?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let output = if timed_out {
            return Ok(TerminalOutcome {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 124,
                signal: None,
                timed_out: true,
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_bytes: 0,
                stderr_bytes: 0,
                duration: started.elapsed(),
            });
        } else {
            child.wait_with_output().map_err(TerminalError::Io)?
        };
        let stdout_bytes = output.stdout.len() as u64;
        let stderr_bytes = output.stderr.len() as u64;
        let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let mut stdout_truncated = false;
        let mut stderr_truncated = false;
        if stdout.len() > spec.output_limit_bytes {
            stdout.truncate(spec.output_limit_bytes);
            stdout_truncated = true;
        }
        if stderr.len() > spec.output_limit_bytes {
            stderr.truncate(spec.output_limit_bytes);
            stderr_truncated = true;
        }
        Ok(TerminalOutcome {
            stdout,
            stderr,
            exit_code: output
                .status
                .code()
                .unwrap_or(128 + output.status.signal().unwrap_or(0)),
            signal: output.status.signal(),
            timed_out: false,
            stdout_truncated,
            stderr_truncated,
            stdout_bytes,
            stderr_bytes,
            duration: started.elapsed(),
        })
    }
}

#[test]
fn remote_session_kernel_persists_state_rpc_and_reset() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("remote");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).expect("remote workspace");
    let backend: Arc<dyn TerminalBackend> = Arc::new(FakeRemoteBackend {
        workspace: workspace.clone(),
    });
    let config = CodeExecutionConfig::default()
        .with_terminal_backend(backend)
        .with_session_kernel(true)
        .with_max_session_kernels(2)
        .with_kernel_idle_timeout(Duration::from_secs(60));
    let runtime = runtime_with(config);
    let session = unique_session("remote");
    let _guard = session_guard(std::slice::from_ref(&session));

    let first = ok_code(
        &runtime,
        &session,
        "counter = 40\nprint('remote-seed')\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(first["kernel"]["remote"], true, "{first}");
    assert_eq!(first["kernel"]["persistent"], true, "{first}");
    assert_eq!(first["kernel"]["mode"], "session", "{first}");
    assert_eq!(first["kernel"]["reused"], false, "{first}");
    assert_eq!(first["kernel"]["execution_count"], 1, "{first}");
    assert!(
        first["output"]
            .as_str()
            .unwrap_or("")
            .contains("remote-seed"),
        "{first}"
    );

    let second = ok_code(
        &runtime,
        &session,
        "counter += 2\nprint(counter)\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert!(
        second["output"].as_str().unwrap_or("").contains("42"),
        "{second}"
    );
    assert_eq!(second["kernel"]["reused"], true, "{second}");
    assert_eq!(second["kernel"]["execution_count"], 2, "{second}");

    let rpc = ok_code(
        &runtime,
        &session,
        "from hermes_tools import write_file, terminal\nprint(write_file('remote-note.txt', 'alpha')['bytes_written'])\nprint(terminal('printf remote-ok')['output'])\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(rpc["status"], "success", "{rpc}");
    assert_eq!(rpc["tool_calls_made"], 2, "{rpc}");
    assert_eq!(rpc["workspace_limits"]["bytes_written"], 5, "{rpc}");
    assert_eq!(rpc["workspace_limits"]["entries_created"], 1, "{rpc}");
    assert!(
        rpc["output"].as_str().unwrap_or("").contains("remote-ok"),
        "{rpc}"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("remote-note.txt")).unwrap_or_default(),
        "alpha"
    );

    let reset = ok_code(
        &runtime,
        &session,
        "print('counter' in globals())\n",
        true,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(reset["status"], "success", "{reset}");
    assert_eq!(reset["kernel"]["state_reset"], true, "{reset}");
    assert_eq!(reset["kernel"]["reused"], false, "{reset}");
    assert_eq!(reset["kernel"]["execution_count"], 1, "{reset}");
    assert!(
        reset["output"].as_str().unwrap_or("").contains("False"),
        "{reset}"
    );

    let stopped = CodeExecutionConfig::shutdown_session_kernels_for_session(&session);
    assert!(stopped >= 1, "remote kernel should shut down: {stopped}");
    assert_eq!(CodeExecutionConfig::live_session_kernel_count(), 0);
}

#[test]
fn session_kernel_spills_oversized_stdout_with_sanitized_file() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("spill");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("spill");
    let _guard = session_guard(std::slice::from_ref(&session));
    let code = concat!(
        "import sys\n",
        "sys.stdout.write('\\x1b[31mghp_' + '0123456789abcdef' + '\\x1b[0m\\n' + '漢' * 2_000_000 + '\\nTAIL\\n')\n",
    );
    let result = ok_code(
        &runtime,
        &session,
        code,
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(result["status"], "success", "{result}");
    assert_eq!(result["stdout_truncated"], true, "{result}");
    let output = result["output"].as_str().unwrap_or("");
    assert!(!output.contains("ghp_0123456789abcdef"), "{output}");
    assert!(!output.contains('\u{1b}'), "{output}");
    let spill = result["stdout_spill_path"].as_str().unwrap_or("");
    assert!(!spill.is_empty(), "{result}");
    let body = fs::read_to_string(spill).expect("spill file");
    assert!(
        !body.contains("ghp_0123456789abcdef"),
        "secret leaked to spill"
    );
    assert!(!body.contains('\u{1b}'), "ANSI leaked to spill");
    assert!(body.contains("TAIL"), "tail missing from spill");
    assert!(
        body.len() > 5_900_000,
        "multi-byte chars were cut by byte cap: {}",
        body.len()
    );
    assert!(
        result["warning"].as_str().unwrap_or("").contains(spill),
        "{result}"
    );
    let _ = fs::remove_file(spill);
}

#[test]
fn session_kernel_reports_eviction_idle_reset_and_shutdown_loss_reasons() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("lost-reasons");
    let sessions: Vec<String> = ["evict-a", "evict-b", "idle-reason", "shutdown-clear"]
        .iter()
        .map(|label| unique_session(label))
        .collect();
    let _guard = session_guard(&sessions);

    let bounded = kernel_config(&root)
        .with_max_session_kernels(1)
        .with_kernel_idle_timeout(Duration::from_secs(60));
    let runtime = runtime_with(bounded);

    let first = ok_code(
        &runtime,
        &sessions[0],
        "print('a-one')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(first["kernel"]["state_lost"], false, "{first}");

    let second = ok_code(
        &runtime,
        &sessions[1],
        "print('b-one')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(second["kernel"]["reused"], false, "{second}");
    assert_eq!(second["kernel"]["state_lost"], false, "{second}");

    let evicted = ok_code(
        &runtime,
        &sessions[0],
        "print('a-two')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(evicted["status"], "success", "{evicted}");
    assert_eq!(evicted["kernel"]["reused"], false, "{evicted}");
    assert_eq!(evicted["kernel"]["state_lost"], true, "{evicted}");
    assert!(
        evicted["kernel"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("evicted to stay under code_execution.max_session_kernels"),
        "{evicted}"
    );

    let reset = ok_code(
        &runtime,
        &sessions[0],
        "print('a-reset')\n",
        true,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(reset["status"], "success", "{reset}");
    assert_eq!(reset["kernel"]["state_reset"], true, "{reset}");
    assert_eq!(reset["kernel"]["state_lost"], false, "{reset}");
    assert!(
        !reset["kernel"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("state from earlier calls was lost"),
        "{reset}"
    );

    // Deliberate disposal (session shutdown) clears a pending loss report.
    let _ = ok_code(
        &runtime,
        &sessions[3],
        "print('c-one')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    let _ = ok_code(
        &runtime,
        &sessions[1],
        "print('b-two')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    CodeExecutionConfig::shutdown_session_kernels_for_session(&sessions[3]);
    let after_shutdown = ok_code(
        &runtime,
        &sessions[3],
        "print('c-two')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(after_shutdown["status"], "success", "{after_shutdown}");
    assert_eq!(
        after_shutdown["kernel"]["state_lost"], false,
        "{after_shutdown}"
    );

    let idle_runtime =
        runtime_with(kernel_config(&root).with_kernel_idle_timeout(Duration::from_millis(250)));
    let idle_first = ok_code(
        &idle_runtime,
        &sessions[2],
        "print('idle-first')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(idle_first["status"], "success", "{idle_first}");
    thread::sleep(Duration::from_millis(800));
    let idle_reborn = ok_code(
        &idle_runtime,
        &sessions[2],
        "print('idle-reborn')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(idle_reborn["status"], "success", "{idle_reborn}");
    assert_eq!(idle_reborn["kernel"]["reused"], false, "{idle_reborn}");
    assert_eq!(idle_reborn["kernel"]["state_lost"], true, "{idle_reborn}");
    assert!(
        idle_reborn["kernel"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("reaped after code_execution.kernel_idle_timeout seconds idle"),
        "{idle_reborn}"
    );
}

#[test]
fn remote_session_kernel_eviction_reports_lost_reason() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("remote-lost");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).expect("remote workspace");
    let backend: Arc<dyn TerminalBackend> = Arc::new(FakeRemoteBackend {
        workspace: workspace.clone(),
    });
    let config = CodeExecutionConfig::default()
        .with_terminal_backend(backend)
        .with_session_kernel(true)
        .with_max_session_kernels(1)
        .with_kernel_idle_timeout(Duration::from_secs(60));
    let runtime = runtime_with(config);
    let sessions = vec![
        unique_session("remote-lost-a"),
        unique_session("remote-lost-b"),
    ];
    let _guard = session_guard(&sessions);

    let first = ok_code(
        &runtime,
        &sessions[0],
        "print('ra')\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(first["kernel"]["state_lost"], false, "{first}");

    let second = ok_code(
        &runtime,
        &sessions[1],
        "print('rb')\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(second["kernel"]["state_lost"], false, "{second}");

    let evicted = ok_code(
        &runtime,
        &sessions[0],
        "print('ra-two')\n",
        false,
        Some(Duration::from_secs(60)),
    );
    assert_eq!(evicted["status"], "success", "{evicted}");
    assert_eq!(evicted["kernel"]["reused"], false, "{evicted}");
    assert_eq!(evicted["kernel"]["state_lost"], true, "{evicted}");
    assert!(
        evicted["kernel"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("evicted to stay under code_execution.max_session_kernels"),
        "{evicted}"
    );
}

#[test]
fn session_kernel_sys_executable_is_spawnable_and_raw_fd_output_is_captured() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("subproc");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("subproc");
    let _guard = session_guard(std::slice::from_ref(&session));
    let code = concat!(
        "import subprocess, sys\n",
        "print('exe-ok', '/proc/self/fd/' not in sys.executable)\n",
        "subprocess.run([sys.executable, '-c', \"print('raw-passthrough')\"], check=True)\n",
    );
    let result = ok_code(
        &runtime,
        &session,
        code,
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(result["status"], "success", "{result}");
    let output = result["output"].as_str().unwrap_or("");
    assert!(output.contains("exe-ok True"), "{output}");
    assert!(output.contains("raw-passthrough"), "{output}");
}

#[test]
fn session_kernel_error_results_include_sandbox_failure_hints() {
    let _lock = lock_kernel_tests();
    let root = TestRoot::new("hints");
    let runtime = runtime_with(kernel_config(&root));
    let session = unique_session("hints");
    let _guard = session_guard(std::slice::from_ref(&session));

    let unknown_tool = ok_code(
        &runtime,
        &session,
        "from hermes_tools import bogus_tool\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(unknown_tool["status"], "error", "{unknown_tool}");
    assert_eq!(
        unknown_tool["hint"].as_str().unwrap_or(""),
        "'bogus_tool' is not available inside the execute_code sandbox. Importable tools here: patch, read_file, search_files, terminal, web_extract, web_search, write_file. For anything else, use the normal tool call instead of execute_code.",
        "{unknown_tool}"
    );

    let helper_name_error = ok_code(
        &runtime,
        &session,
        "json_parse('{}')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(helper_name_error["status"], "error", "{helper_name_error}");
    assert_eq!(
        helper_name_error["hint"].as_str().unwrap_or(""),
        "Import json_parse before calling it: from hermes_tools import json_parse",
        "{helper_name_error}"
    );
    assert_eq!(
        helper_name_error["kernel"]["reused"], true,
        "{helper_name_error}"
    );

    let missing_module = ok_code(
        &runtime,
        &session,
        "import hermes_missing_sandbox_dep\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(missing_module["status"], "error", "{missing_module}");
    assert_eq!(
        missing_module["hint"].as_str().unwrap_or(""),
        "'hermes_missing_sandbox_dep' is not installed in the sandbox interpreter. Use Python stdlib inside execute_code, or run the code via terminal() with the project venv's python instead.",
        "{missing_module}"
    );

    let dict_misuse = ok_code(
        &runtime,
        &session,
        "value = 'text'\nvalue['key']\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(dict_misuse["status"], "error", "{dict_misuse}");
    assert_eq!(
        dict_misuse["hint"].as_str().unwrap_or(""),
        "Tool functions in the sandbox return DICTS (already parsed) — do not json.loads() them or index them like strings. Example: read_file(path)['content'].",
        "{dict_misuse}"
    );

    let attribute_misuse = ok_code(
        &runtime,
        &session,
        "value = 'text'\nvalue.get('key')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(attribute_misuse["status"], "error", "{attribute_misuse}");
    assert_eq!(
        attribute_misuse["hint"].as_str().unwrap_or(""),
        "Tool functions in the sandbox return DICTS (already parsed) — do not json.loads() them or index them like strings. Example: read_file(path)['content'].",
        "{attribute_misuse}"
    );

    let healthy = ok_code(
        &runtime,
        &session,
        "print('still-alive')\n",
        false,
        Some(Duration::from_secs(120)),
    );
    assert_eq!(healthy["status"], "success", "{healthy}");
    assert!(healthy.get("hint").is_none(), "{healthy}");
    assert_eq!(healthy["kernel"]["reused"], true, "{healthy}");
}
