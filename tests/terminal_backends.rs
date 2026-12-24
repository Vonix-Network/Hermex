//! Real-spawn witnesses for the terminal backends and process registry.
//!
//! Every test that exercises execution starts an actual shell and observes its process state;
//! no backend is mocked. Ownership cases use independent registries so the assertions are not
//! affected by other tests in the same binary.

use hermes_agent_rs::terminal::{
    BackendKind, LocalBackend, ProcessRegistry, TerminalBackend, TerminalError, TerminalOutcome,
    TerminalSpec,
};
use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn spec(command: &str) -> TerminalSpec {
    TerminalSpec::new(command).with_timeout(Duration::from_secs(10))
}

fn run(command: &str) -> TerminalOutcome {
    LocalBackend::new()
        .run(&spec(command))
        .unwrap_or_else(|error| panic!("command {command:?} failed: {error}"))
}

fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
                .is_some_and(|field| field.trim().trim_matches('"') == wanted.as_str())
        })
    }
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn echo_loop(payload: &str, lines: usize) -> String {
    format!("for /l %i in (1,1,{lines}) do @echo {payload}")
}

fn long_running_command() -> &'static str {
    if cfg!(windows) {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    }
}

#[test]
fn echo_stdout_stderr_and_exit_code() {
    let command = if cfg!(windows) {
        // Put the handle redirect before the command: `echo err 1>&2` would leave a
        // trailing space in the echoed text, and `echo err1>&2` is not parsed as a
        // handle redirect by cmd.exe (it echoes the literal `err1`).
        "echo out&>&2 echo err&exit 7"
    } else {
        "printf 'out\\n'; printf 'err\\n' >&2; exit 7"
    };
    let outcome = run(command);
    let (expected_stdout, expected_stderr) = if cfg!(windows) {
        ("out\r\n", "err\r\n")
    } else {
        ("out\n", "err\n")
    };
    assert_eq!(outcome.stdout, expected_stdout);
    assert_eq!(outcome.stderr, expected_stderr);
    assert_eq!(outcome.exit_code, 7);
    assert_eq!(outcome.signal, None);
    assert!(!outcome.timed_out);
    assert!(!outcome.stdout_truncated);
    assert!(!outcome.stderr_truncated);
    assert_eq!(outcome.stdout_bytes, expected_stdout.len() as u64);
    assert_eq!(outcome.stderr_bytes, expected_stderr.len() as u64);
    assert!(!outcome.succeeded());
}

#[test]
fn ansi_escapes_pass_through_unchanged() {
    let command = if cfg!(windows) {
        format!("echo \u{1b}[31mred\u{1b}[0m")
    } else {
        "printf '\\033[31mred\\033[0m\\n'".to_owned()
    };
    let outcome = run(&command);
    let expected = if cfg!(windows) {
        "\u{1b}[31mred\u{1b}[0m\r\n"
    } else {
        "\u{1b}[31mred\u{1b}[0m\n"
    };
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.stdout, expected);
    assert!(outcome.succeeded());
}

#[test]
fn cwd_is_honored() {
    let dir = std::env::temp_dir().join(format!(
        "hermes-terminal-cwd-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    fs::create_dir_all(&dir).expect("create cwd fixture");
    let expected = fs::canonicalize(&dir).expect("canonicalize fixture");
    let command = if cfg!(windows) { "cd" } else { "pwd" };
    let outcome = LocalBackend::new()
        .run(&spec(command).with_cwd(dir.clone()))
        .expect("cwd command runs");
    let observed = fs::canonicalize(outcome.stdout.trim()).expect("cwd output is a path");
    assert_eq!(observed, expected);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn missing_cwd_is_a_typed_error() {
    let missing = std::env::temp_dir().join(format!(
        "hermes-terminal-missing-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let command = if cfg!(windows) { "exit /b 0" } else { "true" };
    let error = LocalBackend::new()
        .run(&spec(command).with_cwd(missing.clone()))
        .expect_err("missing cwd must not spawn");
    match error {
        TerminalError::InvalidCwd { path, .. } => assert_eq!(path, missing),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn environment_allowlist_controls_inheritance() {
    let (name, value) = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().map(|value| (name, value)))
            .expect("test host defines USERPROFILE or HOME")
    } else {
        (
            "HOME",
            std::env::var("HOME").expect("test host defines HOME"),
        )
    };
    let allowed_command = if cfg!(windows) {
        format!("echo %{name}%")
    } else {
        "printf '%s' \"$HOME\"".to_owned()
    };
    let allowed = LocalBackend::new()
        .run(&spec(&allowed_command).with_env_allowlist([name]))
        .expect("allowed command runs");
    let expected_allowed = if cfg!(windows) {
        format!("{value}\r\n")
    } else {
        value
    };
    assert_eq!(allowed.stdout, expected_allowed);

    let denied_command = if cfg!(windows) {
        format!("if defined {name} (echo set) else (echo unset)")
    } else {
        "printf '%s' \"${HOME-<unset>}\"".to_owned()
    };
    let denied = LocalBackend::new()
        .run(&spec(&denied_command).with_env_allowlist(Vec::<String>::new()))
        .expect("restricted command runs");
    let expected_denied = if cfg!(windows) {
        "unset\r\n"
    } else {
        "<unset>"
    };
    assert_eq!(denied.stdout, expected_denied);
}

#[test]
fn timeout_kills_and_reports_124() {
    let started = Instant::now();
    let outcome = LocalBackend::new()
        .run(&spec(long_running_command()).with_timeout(Duration::from_millis(150)))
        .expect("timeout is an outcome, not an error");
    assert!(outcome.timed_out);
    assert_eq!(outcome.exit_code, 124);
    assert!(!outcome.succeeded());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took {:?}",
        started.elapsed()
    );
}

#[test]
fn large_output_is_capped_with_an_explicit_flag() {
    // Windows: 98 'x' + CRLF = 100 bytes per line; 2000 lines = 200,000 bytes.
    let command = if cfg!(windows) {
        echo_loop(&"x".repeat(98), 2000)
    } else {
        "yes x | head -c 200000".to_owned()
    };
    let outcome = LocalBackend::new()
        .run(&spec(&command).with_output_limit(4096))
        .expect("large output command runs");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stdout_truncated);
    assert_eq!(outcome.stdout_bytes, 200_000);
    assert!(
        outcome.stdout.len() <= 4096 + 128,
        "retained {} bytes",
        outcome.stdout.len()
    );
    assert!(
        outcome.stdout.contains("bytes truncated"),
        "missing truncation marker"
    );
    assert!(outcome.stdout.starts_with('x'));
}

#[test]
fn remote_backends_fail_closed_without_spawning() {
    for kind in [BackendKind::Docker, BackendKind::Ssh, BackendKind::Modal] {
        let error = kind
            .backend()
            .run(&spec("printf 'must not run'"))
            .expect_err("unavailable backend must refuse");
        match error {
            TerminalError::BackendUnavailable { backend, reason } => {
                assert_eq!(backend, kind);
                assert!(reason.contains("not ported"), "{reason}");
                assert!(reason.contains(kind.as_str()), "{reason}");
            }
            other => panic!("unexpected error for {kind}: {other}"),
        }
    }
}

#[test]
fn tty_is_refused_instead_of_silently_using_pipes() {
    let error = LocalBackend::new()
        .run(&spec("printf hi").with_tty(true))
        .expect_err("tty must fail closed");
    match error {
        TerminalError::Unsupported {
            backend,
            feature,
            reason,
        } => {
            assert_eq!(backend, BackendKind::Local);
            assert_eq!(feature, "tty");
            assert!(reason.contains("not ported"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn registry_registers_waits_and_lists_by_owner() {
    let registry = ProcessRegistry::new();
    let command = if cfg!(windows) {
        "echo first&ping -n 2 127.0.0.1 >nul&echo second".to_owned()
    } else {
        "printf 'first\\n'; sleep 0.15; printf 'second\\n'".to_owned()
    };
    let id = registry
        .register("owner-a", spec(&command))
        .expect("register background job");
    assert!(id.starts_with("proc_"), "{id}");
    assert_eq!(id.len(), "proc_".len() + 16);

    let waited = registry
        .wait("owner-a", &id, Some(Duration::from_secs(5)))
        .expect("wait for job");
    assert!(!waited.timed_out);
    assert!(!waited.process.running);
    assert_eq!(waited.process.exit_code, Some(0));
    assert!(waited.process.stdout.contains("first"));
    assert!(waited.process.stdout.contains("second"));

    let listed = registry.list("owner-a");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert!(registry.list("owner-b").is_empty());
    assert!(matches!(
        registry.get("owner-b", &id),
        Err(TerminalError::ProcessNotFound(_))
    ));

    registry
        .remove("owner-a", &id)
        .expect("finished record is removable");
    assert!(matches!(
        registry.get("owner-a", &id),
        Err(TerminalError::ProcessNotFound(_))
    ));
}

#[test]
fn registry_ids_are_unique() {
    let registry = ProcessRegistry::new();
    let (first_command, second_command) = if cfg!(windows) {
        ("echo a", "echo b")
    } else {
        ("printf a", "printf b")
    };
    let first = registry
        .register("owner", spec(first_command))
        .expect("first job");
    let second = registry
        .register("owner", spec(second_command))
        .expect("second job");
    assert_ne!(first, second);
    registry
        .wait("owner", &first, Some(Duration::from_secs(5)))
        .expect("wait first");
    registry
        .wait("owner", &second, Some(Duration::from_secs(5)))
        .expect("wait second");
}

#[test]
fn registry_wait_reports_a_live_process_then_kill_reaps_it() {
    let registry = ProcessRegistry::new();
    let id = registry
        .register("owner", spec(long_running_command()))
        .expect("register long job");
    let pid = registry.get("owner", &id).expect("get job").pid;

    let waited = registry
        .wait("owner", &id, Some(Duration::from_millis(50)))
        .expect("bounded wait");
    assert!(waited.timed_out);
    assert!(waited.process.running);
    assert_eq!(waited.process.exit_code, None);

    assert!(matches!(
        registry.kill("intruder", &id),
        Err(TerminalError::ProcessNotFound(_))
    ));
    assert!(process_alive(pid), "foreign kill must not touch the job");

    let killed = registry.kill("owner", &id).expect("owner can kill");
    assert!(!killed.running);
    assert!(killed.killed);
    assert!(killed.exit_code.is_some());
    assert!(!process_alive(pid), "pid {pid} survived kill");

    let after = registry
        .wait("owner", &id, Some(Duration::from_secs(1)))
        .expect("wait after kill");
    assert!(!after.timed_out);
    assert!(!after.process.running);
}

#[test]
fn registry_drop_reaps_running_jobs() {
    let pid = {
        let registry = ProcessRegistry::new();
        let id = registry
            .register("owner", spec(long_running_command()))
            .expect("register dropped job");
        registry.get("owner", &id).expect("get dropped job").pid
    };
    assert!(!process_alive(pid), "pid {pid} survived registry drop");
}

#[test]
fn registry_output_log_is_bounded_and_counted() {
    // Windows: 48 'x' + CRLF = 50 bytes per line; 2000 lines = 100,000 bytes.
    let command = if cfg!(windows) {
        echo_loop(&"x".repeat(48), 2000)
    } else {
        "yes x | head -c 100000".to_owned()
    };
    let registry = ProcessRegistry::new();
    let id = registry
        .register("owner", spec(&command).with_output_limit(2048))
        .expect("register chatty job");
    let waited = registry
        .wait("owner", &id, Some(Duration::from_secs(10)))
        .expect("wait for chatty job");
    assert!(!waited.process.running);
    assert!(waited.process.stdout_truncated);
    assert_eq!(waited.process.stdout_bytes, 100_000);
    assert!(
        waited.process.stdout.len() <= 2048 + 128,
        "retained {} bytes",
        waited.process.stdout.len()
    );
    assert!(waited.process.stdout.contains("bytes truncated"));
    assert!(
        waited.process.stdout_lines > 1000,
        "line accounting: {}",
        waited.process.stdout_lines
    );
}

#[test]
fn registry_redacts_secret_shaped_assignments() {
    let command = if cfg!(windows) {
        "set HERMES_TEST_API_TOKEN=supersecret-value&echo ok"
    } else {
        "HERMES_TEST_API_TOKEN=supersecret-value; printf ok"
    };
    let registry = ProcessRegistry::new();
    let id = registry
        .register("owner", spec(command))
        .expect("register redaction job");
    let waited = registry
        .wait("owner", &id, Some(Duration::from_secs(5)))
        .expect("wait for redaction job");
    assert!(waited.process.stdout.contains("ok"));
    assert!(waited.process.command.contains("[REDACTED]"));
    assert!(
        !waited.process.command.contains("supersecret-value"),
        "secret value persisted: {}",
        waited.process.command
    );
}
