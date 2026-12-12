//! Adversarial and functional tests for the capability-gated `execute_code`
//! lane. Every assertion goes through the exported tools/runtime surface; the
//! tests construct an explicit interpreter/cwd/private-root configuration
//! instead of relying on ambient provider or workspace settings.
#![cfg(unix)]

use hermes_agent_rs::tools::{
    gateway_registry_for_toolsets, gateway_registry_for_toolsets_with_code_config,
    production_registry, CancelToken, CodeExecutionConfig, DispatchOutcome, DispatchRequest,
    DispatchStatus, RegistryError, ToolErrorCode, ToolRuntime, CLARIFY_TOOLSET,
    CODE_EXECUTION_TOOLSET, MAX_EXECUTE_CODE_SCRIPT_BYTES,
};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hermes-rs-execute-code-{}-{label}-{:016x}",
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

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

fn python_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HERMES_EXECUTE_CODE_PYTHON") {
        return std::fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(path));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for name in ["python3", "python"] {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return std::fs::canonicalize(&candidate).unwrap_or(candidate);
            }
        }
    }
    panic!("execute_code tests require python3 on PATH");
}

fn config(root: &TestRoot) -> CodeExecutionConfig {
    CodeExecutionConfig::default()
        .with_python(python_path())
        .with_private_root(root.path())
}

fn runtime_with(config: CodeExecutionConfig) -> ToolRuntime {
    let registry = gateway_registry_for_toolsets_with_code_config(
        &[CODE_EXECUTION_TOOLSET.to_owned()],
        config,
    )
    .expect("code_execution registry");
    ToolRuntime::from_registry(registry).expect("runtime")
}

fn call_code(runtime: &ToolRuntime, code: &str, timeout: Option<Duration>) -> DispatchOutcome {
    let arguments = json!({"code": code}).to_string();
    let mut request = DispatchRequest::new("execute_code", &arguments);
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    runtime.dispatch(request)
}

fn result(outcome: &DispatchOutcome) -> Value {
    serde_json::from_str(&outcome.content).expect("execute_code JSON result")
}

#[test]
fn capability_surface_is_explicit_and_default_registry_has_no_execute_code() {
    let code = gateway_registry_for_toolsets(&[CODE_EXECUTION_TOOLSET.to_owned()])
        .expect("code_execution registry");
    assert_eq!(code.names().collect::<Vec<_>>(), vec!["execute_code"]);
    for absent in [
        "clarify",
        "read_file",
        "write_file",
        "search_files",
        "patch",
        "terminal",
        "process_manage",
        "web_search",
        "web_extract",
        "jina_extract",
    ] {
        assert!(
            !code.contains(absent),
            "{absent} must not be in the capability"
        );
    }

    let clarify =
        gateway_registry_for_toolsets(&[CLARIFY_TOOLSET.to_owned()]).expect("clarify registry");
    assert_eq!(clarify.names().collect::<Vec<_>>(), vec!["clarify"]);
    assert!(!clarify.contains("execute_code"));

    let both = gateway_registry_for_toolsets(&[
        CLARIFY_TOOLSET.to_owned(),
        CODE_EXECUTION_TOOLSET.to_owned(),
    ])
    .expect("combined registry");
    assert_eq!(
        both.names().collect::<Vec<_>>(),
        vec!["clarify", "execute_code"]
    );

    match gateway_registry_for_toolsets(&["web".to_owned()]) {
        Err(RegistryError::UnsupportedToolset(toolset)) => assert_eq!(toolset, "web"),
        Err(other) => panic!("unknown capability must fail closed: {other}"),
        Ok(_) => panic!("unknown capability must not register"),
    }

    assert!(production_registry().get("execute_code").is_none());
    let default = ToolRuntime::production();
    let outcome = default.dispatch(DispatchRequest::new(
        "execute_code",
        &json!({"code": "print('must-not-run')"}).to_string(),
    ));
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::NotImplemented));
    assert!(result(&outcome)["error"]
        .as_str()
        .expect("error text")
        .contains("catalogued but not implemented"));
}

#[test]
fn script_runs_with_a_rebuilt_non_secret_environment() {
    let root = TestRoot::new("env");
    let _sentinel = EnvGuard::set(
        "HERMES_EXECUTE_CODE_TEST_SECRET_TOKEN",
        "sentinel-token-value",
    );
    let runtime = runtime_with(config(&root));
    let code = concat!(
        "import os\n",
        "print('sentinel=' + os.environ.get('HERMES_EXECUTE_CODE_TEST_SECRET_TOKEN', 'ABSENT'))\n",
        "print('cwd=' + os.getcwd())\n",
        "print('home=' + os.environ.get('HOME', ''))\n",
        "print('tmp=' + os.environ.get('TMPDIR', ''))\n",
        "print('path=' + ('set' if os.environ.get('PATH') else 'missing'))\n",
        "print('pythonpath=' + os.environ.get('PYTHONPATH', ''))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success");
    assert_eq!(body["exit_code"], 0);
    assert_eq!(body["tool_calls_made"], 0);
    assert_eq!(body["stdout_truncated"], false);
    assert_eq!(body["kernel"]["persistent"], false);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("sentinel=ABSENT"), "{output}");
    assert!(!output.contains("sentinel-token-value"));
    assert!(output.contains("path=set"), "{output}");
    let cwd = body["cwd"].as_str().expect("cwd");
    assert!(Path::new(cwd).starts_with(root.path()));
    assert_eq!(body["cwd_source"], "private");
    let home_line = output
        .lines()
        .find_map(|line| line.strip_prefix("home="))
        .expect("home line");
    assert!(Path::new(home_line).starts_with(cwd));
    assert!(home_line.ends_with("/home"), "{home_line}");
    let pythonpath = output
        .lines()
        .find_map(|line| line.strip_prefix("pythonpath="))
        .expect("pythonpath line");
    assert_eq!(pythonpath, cwd);
}

#[test]
fn tool_stubs_stay_confined_to_the_script_directory() {
    let root = TestRoot::new("tools");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("secret.txt"), "OUTSIDE-SENTINEL").expect("outside file");
    std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link.txt"))
        .expect("symlink");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "from hermes_tools import patch, read_file, search_files, terminal, write_file\n",
        "print('write', write_file('note.txt', 'alpha\\nbeta\\n')['bytes_written'])\n",
        "print('read', 'alpha' in read_file('note.txt')['content'])\n",
        "print('patch', patch('note.txt', 'beta', 'gamma')['success'])\n",
        "print('search', len(search_files('gamma')['matches']) >= 1)\n",
        "print('terminal', terminal('printf terminal-ok')['output'].strip())\n",
        "print('escape', read_file('../outside/secret.txt').get('code', 'no-code'))\n",
        "print('symlink', read_file('link.txt').get('code', 'no-code'))\n",
        "print('absolute', read_file('/etc/passwd').get('code', 'no-code'))\n",
        "print('write_escape', write_file('../escaped.txt', 'x').get('code', 'no-code'))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{}", body);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("write 11"), "{output}");
    assert!(output.contains("read True"), "{output}");
    assert!(output.contains("patch True"), "{output}");
    assert!(output.contains("search True"), "{output}");
    assert!(output.contains("terminal terminal-ok"), "{output}");
    assert!(output.contains("escape handler_error"), "{output}");
    assert!(output.contains("symlink handler_error"), "{output}");
    assert!(output.contains("absolute handler_error"), "{output}");
    assert!(output.contains("write_escape handler_error"), "{output}");
    assert_eq!(
        fs::read_to_string(workspace.join("note.txt")).unwrap(),
        "alpha\ngamma\n"
    );
    assert!(!workspace.join("escaped.txt").exists());
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "OUTSIDE-SENTINEL"
    );
    assert_eq!(body["tool_calls_made"], 9);
    let errors = body["tool_errors"].as_array().expect("tool errors");
    assert!(errors.len() >= 4, "{errors:?}");
    assert!(!outcome.content.contains("OUTSIDE-SENTINEL"));
}

#[test]
fn oversized_script_is_rejected_before_interpreter_resolution() {
    let root = TestRoot::new("oversized");
    let runtime =
        runtime_with(config(&root).with_python(root.path().join("definitely-not-a-python")));
    let code = "x".repeat(MAX_EXECUTE_CODE_SCRIPT_BYTES + 1);
    let outcome = call_code(&runtime, &code, None);
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert!(
        matches!(
            outcome.code,
            Some(ToolErrorCode::InvalidArguments)
                | Some(ToolErrorCode::ArgumentLimit)
                | Some(ToolErrorCode::ArgumentRange)
        ),
        "unexpected code {:?}: {}",
        outcome.code,
        outcome.content
    );
    assert!(
        !outcome.content.contains("interpreter"),
        "{}",
        outcome.content
    );
}

#[test]
fn missing_interpreter_fails_closed_without_running() {
    let root = TestRoot::new("missing-python");
    let missing = root.path().join("definitely-not-a-python");
    let runtime = runtime_with(config(&root).with_python(&missing));
    let outcome = call_code(&runtime, "print('must-not-run')", None);
    assert_eq!(outcome.status, DispatchStatus::Failed);
    assert_eq!(outcome.code, Some(ToolErrorCode::HandlerError));
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("unavailable"), "{error}");
    assert!(!error.contains("must-not-run"));
}

#[test]
fn timeout_kills_the_process_group_and_reports_metadata() {
    let root = TestRoot::new("timeout");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import time\n",
        "print('before-timeout', flush=True)\n",
        "time.sleep(2)\n",
        "open('survivor.txt', 'w', encoding='utf-8').write('still alive')\n",
    );
    let started = Instant::now();
    let outcome = call_code(&runtime, code, Some(Duration::from_millis(900)));
    let elapsed = started.elapsed();
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let body = result(&outcome);
    assert_eq!(body["status"], "timeout", "{}", body);
    assert!(body["error"].as_str().expect("error").contains("timed out"));
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("before-timeout"), "{output}");
    assert!(output.contains("⏰"), "{output}");
    assert_eq!(body["exit_code"], -1);
    assert_eq!(body["sandbox"]["backend"], "bubblewrap");
    assert_eq!(body["sandbox"]["network"], "none");
    thread::sleep(Duration::from_millis(1_500));
    assert!(
        !workspace.join("survivor.txt").exists(),
        "timeout left a descendant that wrote to the workspace"
    );
    let sandboxes = fs::read_dir(root.path())
        .expect("private root")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("hermes-execute-code-")
        })
        .count();
    assert_eq!(sandboxes, 0, "timeout left its private sandbox directory");
}

#[test]
fn cancellation_kills_the_child_without_waiting_for_the_script() {
    let root = TestRoot::new("cancel");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let pid_file = workspace.join("child.pid");
    let pid_literal = serde_json::to_string(pid_file.to_str().expect("utf-8 path")).unwrap();
    let code = format!(
        "import os, time\nopen({pid_literal}, 'w', encoding='utf-8').write(str(os.getpid()))\ntime.sleep(2)\nopen('survivor.txt', 'w', encoding='utf-8').write('still alive')\n"
    );
    let cancel = CancelToken::default();
    let worker_cancel = cancel.clone();
    let worker_runtime = runtime.clone();
    let worker = thread::spawn(move || {
        let arguments = json!({"code": code}).to_string();
        worker_runtime
            .dispatch(DispatchRequest::new("execute_code", &arguments).cancel(worker_cancel))
    });
    wait_for_pid(&pid_file);
    let started = Instant::now();
    cancel.cancel();
    let outcome = worker.join().expect("dispatch worker");
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(3));
    thread::sleep(Duration::from_millis(1_500));
    assert!(
        !workspace.join("survivor.txt").exists(),
        "cancellation left a descendant that wrote to the workspace"
    );
}

#[test]
fn deleted_configured_cwd_falls_back_to_private_directory() {
    let root = TestRoot::new("deleted-cwd");
    let gone = root.path().join("gone");
    fs::create_dir_all(&gone).expect("gone dir");
    fs::remove_dir_all(&gone).expect("remove gone");
    let runtime = runtime_with(config(&root).with_cwd(&gone));
    let outcome = call_code(&runtime, "import os\nprint(os.getcwd())", None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success");
    assert_eq!(body["cwd_source"], "private");
    let cwd = body["cwd"].as_str().expect("cwd");
    assert!(Path::new(cwd).starts_with(root.path()));
    assert_ne!(Path::new(cwd), gone.as_path());
    assert_eq!(
        body["cwd_fallback"].as_str().expect("fallback"),
        gone.to_string_lossy()
    );
    assert_eq!(body["output"].as_str().unwrap().trim(), cwd);
}

#[test]
fn symlinked_configured_cwd_is_refused() {
    let root = TestRoot::new("symlink-cwd");
    let real = root.path().join("real");
    fs::create_dir_all(&real).expect("real");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("cwd symlink");
    let runtime = runtime_with(config(&root).with_cwd(&link));
    let outcome = call_code(&runtime, "print('must-not-run')", None);
    assert_eq!(outcome.status, DispatchStatus::Failed);
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("symlink"), "{error}");
    assert!(!error.contains("must-not-run"), "{error}");

    // A symlink in an intermediate component is refused too.
    let nested_real = root.path().join("nested-real");
    fs::create_dir_all(nested_real.join("child")).expect("nested real");
    let nested_link = root.path().join("nested-link");
    std::os::unix::fs::symlink(&nested_real, &nested_link).expect("nested symlink");
    let runtime = runtime_with(config(&root).with_cwd(nested_link.join("child")));
    let outcome = call_code(&runtime, "print('must-not-run')", None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("symlink"), "{error}");
}

#[test]
fn unsafe_configured_cwd_roots_are_refused() {
    let root = TestRoot::new("unsafe-cwd");
    for path in ["/etc", "/root", "/run", "/tmp", "/var", "/"] {
        let candidate = PathBuf::from(path);
        if !candidate.is_dir() {
            continue;
        }
        let runtime = runtime_with(config(&root).with_cwd(&candidate));
        let outcome = call_code(&runtime, "print('must-not-run')", None);
        assert_eq!(
            outcome.status,
            DispatchStatus::Failed,
            "{path}: {}",
            outcome.content
        );
        let error = result(&outcome)["error"]
            .as_str()
            .expect("error")
            .to_owned();
        assert!(
            error.contains("workspace") || error.contains("refuses"),
            "{path}: {error}"
        );
        assert!(!error.contains("must-not-run"), "{path}: {error}");
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home.is_dir() {
            let runtime = runtime_with(config(&root).with_cwd(&home));
            let outcome = call_code(&runtime, "print('must-not-run')", None);
            assert_eq!(outcome.status, DispatchStatus::Failed);
            let error = result(&outcome)["error"]
                .as_str()
                .expect("error")
                .to_owned();
            assert!(
                error.contains("home") || error.contains("workspace"),
                "{error}"
            );
        }
    }
}

#[test]
fn broad_workspace_roots_are_refused_even_when_configured() {
    let root = TestRoot::new("broad-root");
    let mut candidates = vec![
        (PathBuf::from("/usr"), PathBuf::from("/usr/bin")),
        (PathBuf::from("/etc"), PathBuf::from("/etc")),
        (PathBuf::from("/var"), PathBuf::from("/var/tmp")),
        (PathBuf::from("/tmp"), PathBuf::from("/tmp")),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates.push((home.clone(), home));
    }
    for (workspace_root, cwd) in candidates {
        if !workspace_root.is_dir() || !cwd.is_dir() {
            continue;
        }
        let runtime = runtime_with(
            config(&root)
                .with_workspace_root(&workspace_root)
                .with_cwd(&cwd),
        );
        let outcome = call_code(&runtime, "print('must-not-run')", None);
        assert_eq!(
            outcome.status,
            DispatchStatus::Failed,
            "{} / {}: {}",
            workspace_root.display(),
            cwd.display(),
            outcome.content
        );
        let error = result(&outcome)["error"]
            .as_str()
            .expect("error")
            .to_owned();
        assert!(
            error.contains("workspace") || error.contains("home") || error.contains("refuses"),
            "{}: {error}",
            workspace_root.display()
        );
        assert!(!error.contains("must-not-run"), "{error}");
    }
}

#[test]
fn stdout_and_stderr_truncation_metadata_is_exact() {
    let root = TestRoot::new("truncation");
    let runtime = runtime_with(config(&root));
    let code = concat!(
        "import sys\n",
        "sys.stdout.write('a' * 60000 + 'END')\n",
        "sys.stderr.write('e' * 12000)\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(
        !outcome.truncated,
        "outer result cap must not rewrite the JSON"
    );
    let body = result(&outcome);
    assert_eq!(body["stdout_truncated"], true);
    assert_eq!(body["stdout_bytes_captured"], 50_000);
    assert_eq!(body["stdout_bytes_total"], 60_003);
    assert_eq!(body["stdout_bytes_omitted"], 10_003);
    assert_eq!(body["stderr_truncated"], true);
    assert_eq!(body["stderr_bytes_captured"], 10_000);
    assert_eq!(body["stderr_bytes_total"], 12_000);
    assert_eq!(body["stderr_bytes_omitted"], 2_000);
    let output = body["output"].as_str().expect("output");
    assert!(
        output.contains("... [STDOUT TRUNCATED - 10,003 bytes omitted out of 60,003 total] ...")
    );
    assert!(output.contains("... [STDERR TRUNCATED - 2,000 bytes omitted out of 12,000 total] ..."));
    assert!(output.starts_with("aaaa"));
    assert!(output.contains("--- stderr ---"));
}

#[test]
fn tool_call_budget_is_enforced_without_dispatching_the_overflow() {
    let root = TestRoot::new("budget");
    let runtime = runtime_with(config(&root).with_max_tool_calls(2));
    let code = concat!(
        "from hermes_tools import read_file\n",
        "for index in range(3):\n",
        "    print(index, read_file('missing.txt').get('code'))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["tool_calls_made"], 2);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("0 handler_error"), "{output}");
    assert!(output.contains("1 handler_error"), "{output}");
    assert!(output.contains("2 limit_reached"), "{output}");
    assert_eq!(body["tool_errors"].as_array().expect("errors").len(), 2);
}

#[test]
fn unsupported_web_stubs_return_not_implemented_without_network() {
    let root = TestRoot::new("web");
    let runtime = runtime_with(config(&root));
    let code = concat!(
        "from hermes_tools import web_extract, web_search\n",
        "print(web_search('anything')['code'])\n",
        "print(web_extract(['http://127.0.0.1:1/'])['code'])\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["tool_calls_made"], 0);
    assert_eq!(
        body["output"].as_str().expect("output").trim(),
        "not_implemented\nnot_implemented"
    );
}

#[test]
fn lifecycle_guard_refuses_commands_but_not_documentation() {
    let root = TestRoot::new("lifecycle");
    let missing = root.path().join("definitely-not-a-python");
    let refusing = runtime_with(config(&root).with_python(&missing));

    let service = call_code(
        &refusing,
        "import os\nos.system('sudo systemctl restart hermes-gateway.service')",
        None,
    );
    assert_eq!(service.status, DispatchStatus::Failed);
    let error = result(&service)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("cannot restart or stop the gateway"),
        "{error}"
    );
    assert!(
        error.contains("systemctl restart hermes-gateway"),
        "{error}"
    );

    let kill = call_code(&refusing, "import os\nos.system('pkill -9 python3')", None);
    assert_eq!(kill.status, DispatchStatus::Failed);
    let error = result(&kill)["error"].as_str().expect("error").to_owned();
    assert!(error.contains("proc_"), "{error}");
    assert!(error.contains("explicit PID"), "{error}");

    let documentation = call_code(
        &runtime_with(config(&root)),
        "print('runbook: sudo systemctl restart hermes-gateway.service')",
        None,
    );
    assert_eq!(
        documentation.status,
        DispatchStatus::Ok,
        "{}",
        documentation.content
    );
    let body = result(&documentation);
    assert_eq!(body["status"], "success");
    assert!(body["output"]
        .as_str()
        .expect("output")
        .contains("restart hermes-gateway"));
}

#[test]
fn reset_is_accepted_but_there_is_no_persistent_state() {
    let root = TestRoot::new("reset");
    let runtime = runtime_with(config(&root));
    let arguments = json!({"code": "print('ok')", "reset": true}).to_string();
    let outcome = runtime.dispatch(DispatchRequest::new("execute_code", &arguments));
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["kernel"]["reset_requested"], true);
    assert_eq!(body["kernel"]["state_reset"], false);
    assert_eq!(body["kernel"]["persistent"], false);
    assert_eq!(body["output"].as_str().unwrap().trim(), "ok");
}

#[test]
fn private_root_must_exist_and_be_a_directory() {
    let root = TestRoot::new("bad-private-root");
    let missing = root.path().join("missing-base");
    let runtime = runtime_with(config(&root).with_private_root(&missing));
    let outcome = call_code(&runtime, "print('must-not-run')", None);
    assert_eq!(outcome.status, DispatchStatus::Failed);
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("private temp root"), "{error}");
}

fn wait_for_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "child pid file was not written");
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn assert_no_process_contains(marker: &str) {
    let needle = marker.as_bytes();
    assert!(!needle.is_empty());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut found = false;
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name
                    .to_string_lossy()
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
                {
                    continue;
                }
                let path = entry.path().join("cmdline");
                if let Ok(cmdline) = fs::read(&path) {
                    if cmdline.windows(needle.len()).any(|window| window == needle) {
                        found = true;
                        break;
                    }
                }
            }
        }
        if !found {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "process containing '{marker}' is still alive after cleanup"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn syntax_error_returns_captured_stderr_not_a_capability_failure() {
    let root = TestRoot::new("syntax-error");
    let runtime = runtime_with(config(&root));
    let outcome = call_code(&runtime, "def broken(:\n", None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "error", "{}", body);
    assert_eq!(body["exit_code"], 1);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("SyntaxError"), "{output}");
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("exited with code 1")),
        "{body}"
    );
    assert!(!outcome
        .content
        .contains("deliver the sandbox RPC capability"));
}

#[test]
fn missing_bubblewrap_refuses_before_any_script_runs() {
    let root = TestRoot::new("missing-bwrap");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let marker = workspace.join("must-not-run.txt");
    let marker_literal = serde_json::to_string(marker.to_str().expect("utf-8 path")).unwrap();
    let code = format!("open({marker_literal}, 'w', encoding='utf-8').write('ran unsandboxed')\n");
    let runtime = runtime_with(
        config(&root)
            .with_cwd(&workspace)
            .with_bwrap(root.path().join("definitely-not-bwrap")),
    );
    let outcome = call_code(&runtime, &code, None);
    assert_eq!(outcome.status, DispatchStatus::Failed);
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("sandbox binary") || error.contains("bubblewrap"),
        "{error}"
    );
    assert!(
        !marker.exists(),
        "execute_code ran a script without the required sandbox"
    );
}

#[test]
fn sandbox_denies_host_files_network_and_direct_subprocess_escape() {
    let root = TestRoot::new("sandbox-boundary");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("secret.txt"), "HOST-SENTINEL").expect("outside sentinel");
    let listener = TcpListener::bind("127.0.0.1:0").expect("parent listener");
    let port = listener.local_addr().expect("listener address").port();
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let outside_literal = serde_json::to_string(outside.to_str().expect("utf-8 path")).unwrap();
    let code = format!(
        concat!(
            "import os, socket, subprocess\n",
            "print('passwd', os.path.exists('/etc/passwd'))\n",
            "print('outside', os.path.exists({outside}))\n",
            "print('host_home', os.path.exists(os.path.join(os.path.expanduser('~'), '.bashrc')))\n",
            "print('proc_root', os.path.exists('/proc/1/root/etc/passwd'))\n",
            "print('dev_mem', os.path.exists('/dev/mem'))\n",
            "s = socket.socket()\n",
            "s.settimeout(1.0)\n",
            "try:\n",
            "    s.connect(('127.0.0.1', {port}))\n",
            "    print('network CONNECTED')\n",
            "except OSError:\n",
            "    print('network BLOCKED')\n",
            "proc = subprocess.run(['/bin/sh', '-c', 'test -e /etc/passwd'])\n",
            "print('subprocess', proc.returncode)\n",
            "try:\n",
            "    open('/etc/passwd', 'r', encoding='utf-8').read()\n",
            "    print('open_host ALLOWED')\n",
            "except OSError:\n",
            "    print('open_host BLOCKED')\n",
        ),
        outside = outside_literal,
        port = port,
    );
    let outcome = call_code(&runtime, &code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{}", body);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("passwd False"), "{output}");
    assert!(output.contains("outside False"), "{output}");
    assert!(output.contains("host_home False"), "{output}");
    assert!(output.contains("proc_root False"), "{output}");
    assert!(output.contains("dev_mem False"), "{output}");
    assert!(output.contains("network BLOCKED"), "{output}");
    assert!(!output.contains("network CONNECTED"), "{output}");
    assert!(output.contains("subprocess 1"), "{output}");
    assert!(output.contains("open_host BLOCKED"), "{output}");
    assert!(!outcome.content.contains("HOST-SENTINEL"));
    drop(listener);
}

#[test]
fn terminal_policy_refuses_background_absolute_and_signal_commands() {
    let root = TestRoot::new("terminal-policy");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "from hermes_tools import terminal\n",
        "commands = [\n",
        "    'sleep 1 &',\n",
        "    'nohup sleep 1',\n",
        "    'setsid sleep 1',\n",
        "    'kill -9 1',\n",
        "    'cat /etc/passwd',\n",
        "    'echo escaped > /tmp/escaped.txt',\n",
        "    'echo escaped > /home/escaped.txt',\n",
        "]\n",
        "for command in commands:\n",
        "    result = terminal(command)\n",
        "    print('POLICY', result.get('code'))\n",
        "allowed = terminal('printf ok; echo allowed > inside.txt')\n",
        "print('ALLOWED', allowed.get('exit_code'), allowed.get('output'))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    let output = body["output"].as_str().expect("output");
    let policy_lines = output
        .lines()
        .filter(|line| line.starts_with("POLICY "))
        .collect::<Vec<_>>();
    assert_eq!(policy_lines.len(), 7, "{output}");
    for line in policy_lines {
        assert_eq!(line, "POLICY blocked", "{output}");
    }
    assert!(output.contains("ALLOWED 0 ok"), "{output}");
    assert_eq!(
        fs::read_to_string(workspace.join("inside.txt")).expect("inside file"),
        "allowed\n"
    );
    assert!(!workspace.join("escaped.txt").exists());
}

#[test]
fn normal_completion_kills_descendants_and_joins_captures() {
    let root = TestRoot::new("descendant-cleanup");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import subprocess, sys\n",
        "subprocess.Popen([sys.executable, '-c', \"import time; time.sleep(1); open('survivor.txt', 'w').write('x')\"])\n",
        "print('parent-done', flush=True)\n",
    );
    let started = Instant::now();
    let outcome = call_code(&runtime, code, Some(Duration::from_secs(3)));
    let elapsed = started.elapsed();
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{}", body);
    assert!(body["output"]
        .as_str()
        .expect("output")
        .contains("parent-done"));
    thread::sleep(Duration::from_millis(1_500));
    assert!(
        !workspace.join("survivor.txt").exists(),
        "a descendant outlived the completed sandbox job"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn interpreter_probe_cancellation_kills_the_delayed_probe() {
    let root = TestRoot::new("probe-cancel");
    let fake = root.path().join("slow-python-for-probe-cancel");
    fs::write(&fake, "#!/bin/sh\nsleep 30\nexec /usr/bin/python3 \"$@\"\n")
        .expect("fake interpreter");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("fake mode");
    }
    let marker = fake.to_string_lossy().into_owned();
    let runtime = runtime_with(config(&root).with_python(&fake));
    let cancel = CancelToken::default();
    let worker_cancel = cancel.clone();
    let worker_runtime = runtime.clone();
    let worker = thread::spawn(move || {
        let arguments = json!({"code": "print('must-not-run')"}).to_string();
        worker_runtime
            .dispatch(DispatchRequest::new("execute_code", &arguments).cancel(worker_cancel))
    });
    thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    cancel.cancel();
    let outcome = worker.join().expect("probe worker");
    assert_eq!(
        outcome.status,
        DispatchStatus::Cancelled,
        "{}",
        outcome.content
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_no_process_contains(&marker);
}

#[test]
fn rpc_response_symlink_is_replaced_not_followed() {
    let root = TestRoot::new("rpc-symlink");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import os, hermes_tools\n",
        "open('target.txt', 'w', encoding='utf-8').write('SAFE')\n",
        "open('note.txt', 'w', encoding='utf-8').write('note')\n",
        "link = os.path.join(hermes_tools._RPC_RESPONSE_DIR, 'res_000001.json')\n",
        "try:\n",
        "    os.unlink(link)\n",
        "except FileNotFoundError:\n",
        "    pass\n",
        "os.symlink(os.path.join(os.getcwd(), 'target.txt'), link)\n",
        "print('read', hermes_tools.read_file('note.txt').get('content', '').strip())\n",
        "print('target', open('target.txt', encoding='utf-8').read())\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{}", body);
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("read 1|note"), "{output}");
    assert!(output.contains("target SAFE"), "{output}");
    assert_eq!(
        fs::read_to_string(workspace.join("target.txt")).expect("target"),
        "SAFE"
    );
}

#[test]
fn rpc_capability_is_not_in_the_environment_or_request_files() {
    let root = TestRoot::new("rpc-token");
    let runtime = runtime_with(config(&root));
    let code = concat!(
        "import json, os, hermes_tools\n",
        "print('ENV', json.dumps(dict(os.environ), sort_keys=True))\n",
        "print('HAS_KEY_ENV', 'HERMES_RPC_KEY' in os.environ)\n",
        "try:\n",
        "    environ = open('/proc/self/environ', 'rb').read()\n",
        "except OSError:\n",
        "    environ = b''\n",
        "try:\n",
        "    cmdline = open('/proc/self/cmdline', 'rb').read()\n",
        "except OSError:\n",
        "    cmdline = b''\n",
        "print('PROC_HAS_KEY', b'HERMES_RPC_KEY' in environ or b'HERMES_RPC_KEY' in cmdline)\n",
        "print('KEY_VALUE', hermes_tools._RPC_KEY)\n",
        "request = hermes_tools._build_request(1, 'read_file', {'path': 'x'})\n",
        "print('KEY_IN_REQUEST', hermes_tools._RPC_KEY in request.decode())\n",
        "print('REQUEST_FIELDS', sorted(json.loads(request).keys()))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["sandbox"]["capability"], "stdin-hmac-per-request");
    let output = body["output"].as_str().expect("output");
    assert!(output.contains("HAS_KEY_ENV False"), "{output}");
    assert!(output.contains("PROC_HAS_KEY False"), "{output}");
    assert!(output.contains("KEY_VALUE [REDACTED]"), "{output}");
    assert!(output.contains("KEY_IN_REQUEST False"), "{output}");
    assert!(
        output.contains("REQUEST_FIELDS ['auth', 'body', 'seq']"),
        "{output}"
    );
    assert!(!output.contains("HERMES_RPC_KEY"), "{output}");
    assert!(!output.contains("HERMES_RPC_DIR"), "{output}");
}

#[test]
fn repeated_rpc_responses_are_complete_json() {
    let root = TestRoot::new("rpc-atomic");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(workspace.join("note.txt"), "atomic-note").expect("note");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "from hermes_tools import read_file\n",
        "for index in range(20):\n",
        "    result = read_file('note.txt')\n",
        "    assert 'atomic-note' in result.get('content', ''), (index, result)\n",
        "print('complete', 20)\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{}", body);
    assert_eq!(body["tool_calls_made"], 20);
    assert!(body["output"]
        .as_str()
        .expect("output")
        .contains("complete 20"));
}

#[test]
fn forged_out_of_order_rpc_request_fails_closed() {
    let root = TestRoot::new("rpc-sequence");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(workspace.join("note.txt"), "note").expect("note");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import os, hermes_tools\n",
        "payload = hermes_tools._build_request(99, 'read_file', {'path': 'note.txt'})\n",
        "path = os.path.join(hermes_tools._RPC_DIR, 'req_000099.json')\n",
        "with open(path, 'wb') as handle:\n",
        "    handle.write(payload)\n",
        "print(hermes_tools.read_file('note.txt').get('content'))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("non-monotonic") || error.contains("sequence"),
        "{error}"
    );
}

fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).expect("fake executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("fake mode");
}

#[test]
fn fake_bwrap_that_ignores_arguments_is_refused() {
    let root = TestRoot::new("fake-bwrap-true");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let marker = workspace.join("must-not-run.txt");
    let fake = root.path().join("bwrap-shim");
    write_executable(&fake, "#!/bin/sh\nexit 0\n");
    let marker_literal = serde_json::to_string(marker.to_str().expect("utf-8 path")).unwrap();
    let code = format!("open({marker_literal}, 'w', encoding='utf-8').write('ran')\n");
    let runtime = runtime_with(config(&root).with_cwd(&workspace).with_bwrap(&fake));
    let outcome = call_code(&runtime, &code, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("bubblewrap") || error.contains("version"),
        "{error}"
    );
    assert!(!marker.exists(), "the shim ran user code");
}

#[test]
fn fake_bwrap_that_forges_identity_but_does_not_isolate_is_refused() {
    let root = TestRoot::new("fake-bwrap-forge");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let marker = workspace.join("must-not-run.txt");
    let fake = root.path().join("bwrap-forger");
    let script = concat!(
        "#!/bin/sh\n",
        "case \"$1\" in\n",
        "  --version) echo 'bubblewrap 0.11.0'; exit 0;;\n",
        "  --help) echo '--unshare-user --unshare-ipc --unshare-pid --unshare-net --unshare-uts --die-with-parent --cap-drop --hostname --ro-bind --bind-fd --tmpfs --proc --dev --chdir'; exit 0;;\n",
        "  --hermes-execute-code-unsupported-option) exit 1;;\n",
        "esac\n",
        "# Strip the sandbox arguments and run the command unsandboxed: this is\n",
        "# the shim the behavioral sentinel must catch.\n",
        "while [ \"$#\" -gt 0 ]; do\n",
        "  if [ \"$1\" = \"--\" ]; then shift; exec \"$@\"; fi\n",
        "  shift\n",
        "done\n",
        "exit 0\n",
    );
    write_executable(&fake, script);
    let marker_literal = serde_json::to_string(marker.to_str().expect("utf-8 path")).unwrap();
    let code = format!("open({marker_literal}, 'w', encoding='utf-8').write('ran')\n");
    let runtime = runtime_with(config(&root).with_cwd(&workspace).with_bwrap(&fake));
    let outcome = call_code(&runtime, &code, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("isolation") || error.contains("sentinel"),
        "{error}"
    );
    assert!(!marker.exists(), "the forging shim ran user code");
}

#[test]
fn result_reports_verified_sandbox_identity_and_workspace_limits() {
    let root = TestRoot::new("metadata");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(
        config(&root)
            .with_cwd(&workspace)
            .with_write_quota(123_456, 42),
    );
    let outcome = call_code(&runtime, "print('metadata-ok')", None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["sandbox"]["verified"], true, "{body}");
    assert_eq!(
        body["sandbox"]["isolation_probe"],
        "namespace-mount-network-pid-sentinel"
    );
    assert!(body["sandbox"]["bubblewrap_version"]
        .as_str()
        .is_some_and(|version| version.split('.').count() == 3));
    assert_eq!(
        body["sandbox"]["binary_sha256"]
            .as_str()
            .expect("digest")
            .len(),
        64
    );
    assert_eq!(body["workspace_limits"]["max_new_bytes"], 123_456);
    assert_eq!(body["workspace_limits"]["max_new_entries"], 42);
    assert_eq!(body["sandbox"]["capability"], "stdin-hmac-per-request");
    assert!(body["sandbox"]["capability_note"]
        .as_str()
        .expect("capability note")
        .contains("ptrace"));
}

#[test]
fn configured_cwd_requires_a_trusted_workspace_root() {
    let root = TestRoot::new("no-trusted-root");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let config = CodeExecutionConfig::default()
        .with_python(python_path())
        .with_cwd(&workspace);
    let runtime = runtime_with(config);
    let outcome = call_code(&runtime, "print('must-not-run')", None);
    assert_eq!(outcome.status, DispatchStatus::Failed);
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("trusted workspace root"), "{error}");
    assert!(!error.contains("must-not-run"), "{error}");
}

#[test]
fn fifo_rpc_request_is_refused_without_blocking() {
    let root = TestRoot::new("rpc-fifo");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import os, time, hermes_tools\n",
        "path = os.path.join(hermes_tools._RPC_DIR, 'req_000001.json')\n",
        "os.mkfifo(path)\n",
        "print('fifo-ready', flush=True)\n",
        "time.sleep(10)\n",
    );
    let started = Instant::now();
    let outcome = call_code(&runtime, code, Some(Duration::from_secs(5)));
    let elapsed = started.elapsed();
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("not a regular file") || error.contains("non-regular"),
        "{error}"
    );
}

#[test]
fn directory_rpc_request_is_refused() {
    let root = TestRoot::new("rpc-directory");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import os, time, hermes_tools\n",
        "os.mkdir(os.path.join(hermes_tools._RPC_DIR, 'req_000001.json'))\n",
        "print('directory-ready', flush=True)\n",
        "time.sleep(10)\n",
    );
    let started = Instant::now();
    let outcome = call_code(&runtime, code, Some(Duration::from_secs(5)));
    let elapsed = started.elapsed();
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(
        error.contains("not a regular file") || error.contains("non-regular"),
        "{error}"
    );
}

#[test]
fn invalid_request_authentication_is_answered_without_a_deadlock() {
    let root = TestRoot::new("rpc-auth");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(workspace.join("note.txt"), "note").expect("note");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "import json, os, time, hermes_tools\n",
        "payload = json.loads(hermes_tools._build_request(1, 'read_file', {'path': 'note.txt'}))\n",
        "payload['auth'] = '0' * 64\n",
        "request = os.path.join(hermes_tools._RPC_DIR, 'req_000001.json')\n",
        "temporary = request + '.test.tmp'\n",
        "with open(temporary, 'w', encoding='utf-8') as handle:\n",
        "    json.dump(payload, handle)\n",
        "os.replace(temporary, request)\n",
        "response = os.path.join(hermes_tools._RPC_RESPONSE_DIR, 'res_000001.json')\n",
        "raw = None\n",
        "for _ in range(300):\n",
        "    try:\n",
        "        with open(response, 'rb') as handle:\n",
        "            raw = handle.read()\n",
        "        break\n",
        "    except FileNotFoundError:\n",
        "        time.sleep(0.01)\n",
        "print('AUTH', json.loads(raw)['result']['code'])\n",
    );
    let outcome = call_code(&runtime, code, Some(Duration::from_secs(5)));
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    assert_eq!(body["status"], "success", "{body}");
    assert!(
        body["output"]
            .as_str()
            .expect("output")
            .contains("AUTH unauthorized"),
        "{body}"
    );
    assert_eq!(body["tool_calls_made"], 0);
}

#[test]
fn terminal_structural_policy_refuses_direct_paths_and_nested_shells() {
    let root = TestRoot::new("terminal-structural");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(config(&root).with_cwd(&workspace));
    let code = concat!(
        "from hermes_tools import terminal\n",
        "commands = [\n",
        "    \"/usr/bin/kill -0 1\",\n",
        "    \"/usr/bin/setsid /bin/sleep 1\",\n",
        "    \"/bin/nohup /bin/sleep 1\",\n",
        "    \"sh -c 'sleep 10 &'\",\n",
        "    \"bash -c 'sleep 10 &'\",\n",
        "    \"echo $(sleep 1 &)\",\n",
        "    \"echo `sleep 1 &`\",\n",
        "    \"find . -exec sh -c 'sleep 10 &' ;\",\n",
        "    \"python3 -c 'import os; os.system(\\\"sleep 1 &\\\")'\",\n",
        "    \"trap 'sleep 10 &' EXIT\",\n",
        "    \". ./payload.sh\",\n",
        "    \"alias run='sleep 10 &'; run\",\n",
        "    \"echo escaped > /tmp/escaped.txt\",\n",
        "    \"echo escaped > ../escaped.txt\",\n",
        "    \"cat < /etc/passwd\",\n",
        "]\n",
        "for command in commands:\n",
        "    result = terminal(command)\n",
        "    print('POLICY', command.split()[0], result.get('code'))\n",
        "allowed = terminal('printf ok; echo allowed > inside.txt')\n",
        "print('ALLOWED', allowed.get('exit_code'), allowed.get('output'))\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let body = result(&outcome);
    let output = body["output"].as_str().expect("output");
    let policy_lines = output
        .lines()
        .filter(|line| line.starts_with("POLICY "))
        .collect::<Vec<_>>();
    assert_eq!(policy_lines.len(), 15, "{output}");
    for line in policy_lines {
        assert!(line.ends_with(" blocked"), "{output}");
    }
    assert!(output.contains("ALLOWED 0 ok"), "{output}");
    assert_eq!(
        fs::read_to_string(workspace.join("inside.txt")).expect("inside file"),
        "allowed\n"
    );
    assert!(!workspace.join("escaped.txt").exists());
    assert!(!Path::new("/tmp/escaped.txt").exists());
}

#[test]
fn workspace_write_byte_quota_is_enforced() {
    let root = TestRoot::new("write-quota-bytes");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(
        config(&root)
            .with_cwd(&workspace)
            .with_write_quota(1024 * 1024, 1000),
    );
    let code = concat!(
        "with open('large.bin', 'wb') as handle:\n",
        "    handle.write(b'x' * (2 * 1024 * 1024))\n",
        "print('wrote', flush=True)\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("quota"), "{error}");
}

#[test]
fn workspace_write_entry_quota_is_enforced() {
    let root = TestRoot::new("write-quota-files");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let runtime = runtime_with(
        config(&root)
            .with_cwd(&workspace)
            .with_write_quota(10 * 1024 * 1024, 4),
    );
    let code = concat!(
        "for index in range(12):\n",
        "    with open('entry-' + str(index), 'w', encoding='utf-8') as handle:\n",
        "        handle.write('x')\n",
        "print('wrote', 12, flush=True)\n",
    );
    let outcome = call_code(&runtime, code, None);
    assert_eq!(
        outcome.status,
        DispatchStatus::Failed,
        "{}",
        outcome.content
    );
    let error = result(&outcome)["error"]
        .as_str()
        .expect("error")
        .to_owned();
    assert!(error.contains("quota"), "{error}");
}
