//! CLI parity wave 1: bare invocation defaults to chat and upstream
//! top-level/chat flags are accepted (no clap "unexpected argument" errors).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const BIN: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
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
            "hermex-cli-parity-{label}-{}-{unique}",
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
        Command::new(BIN)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_HOME")
            .env_remove("HERMEX_IGNORE_USER_CONFIG")
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("hermex binary failed to start")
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

#[test]
fn bare_invocation_defaults_to_chat_instead_of_printing_help() {
    let _guard = serial();
    let home = TempHome::new("bare-chat");
    let output = home.run(&[]);
    let err = stderr(&output);
    let out = stdout(&output);
    assert!(
        !out.contains("Use `hermes --help` for help"),
        "bare invocation must not print the legacy one-line help:\n{out}"
    );
    // No TTY and no query: chat's non-interactive contract fires instead of clap help.
    assert_eq!(output.status.code(), Some(1), "stderr:\n{err}");
    assert!(
        err.contains("chat requires -q/--query or --query-file"),
        "bare invocation did not route to chat:\n{err}"
    );
}

#[test]
fn bare_invocation_accepts_upstream_top_level_flags() {
    let _guard = serial();
    let home = TempHome::new("bare-flags");
    let cases: &[&[&str]] = &[
        &["--resume", "latest"],
        &["-r", "latest"],
        &["-c"],
        &["--continue"],
        &["--tui"],
        &["--native"],
        &["--cli"],
        &["--yolo"],
        &["--checkpoints"],
        &["--safe-mode"],
        &["--ignore-rules"],
        &["--accept-hooks"],
        &["--pass-session-id"],
        &["--no-restore-cwd"],
        &["--reasoning", "high"],
        &["-m", "mock"],
        &["--provider", "mock"],
        &["-t", "web"],
        &["-s", "foo"],
        &["--in", "."],
        &["--source", "cli"],
        &["--usage-file", "/tmp/unused.json"],
        &["--cpu-profile", "/tmp/unused.prof"],
    ];
    for args in cases {
        let output = home.run(args);
        let err = stderr(&output);
        assert!(
            !err.contains("unexpected argument"),
            "top-level flags {args:?} were rejected by clap:\n{err}"
        );
        assert_ne!(
            output.status.code(),
            Some(2),
            "top-level flags {args:?} produced a usage error (exit 2):\n{err}"
        );
    }
}

#[test]
fn chat_accepts_upstream_flags() {
    let _guard = serial();
    let home = TempHome::new("chat-flags");
    let output = home.run(&[
        "chat",
        "-q",
        "hi",
        "--provider",
        "mock",
        "--reasoning",
        "high",
        "-t",
        "web",
        "-s",
        "foo,bar",
        "--tui",
        "--max-turns",
        "2",
        "--run-budget",
        "30",
        "--yolo",
        "--checkpoints",
        "--no-restore-cwd",
        "--ignore-rules",
        "--source",
        "cli",
        "--pass-session-id",
        "--accept-hooks",
        "--verbose",
        "-Q",
    ]);
    let err = stderr(&output);
    assert!(
        output.status.success(),
        "chat with upstream flags failed:\n{err}\n{}",
        stdout(&output)
    );
    assert_eq!(stdout(&output), "mock: hi\n");
}

#[test]
fn chat_rejects_invalid_reasoning_level() {
    let _guard = serial();
    let home = TempHome::new("chat-reasoning");
    let output = home.run(&[
        "chat",
        "-q",
        "hi",
        "--provider",
        "mock",
        "--reasoning",
        "bogus",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("invalid --reasoning level: bogus"),
        "stderr:\n{}",
        stderr(&output)
    );
}

#[test]
fn continue_without_matching_session_reports_clear_error() {
    let _guard = serial();
    let home = TempHome::new("continue-missing");
    let output = home.run(&["--continue", "does-not-exist"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("no session to continue"),
        "stderr:\n{}",
        stderr(&output)
    );
}
