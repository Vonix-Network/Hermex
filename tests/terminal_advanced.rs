//! Advanced terminal witnesses: sandbox lifecycle, device bridge, sudo askpass, pty and sync.
//!
//! Every external command is either a real host tool (`script`, `stty`, `sh`, `base64`) or a fake
//! executable written by the test, so the assertions are about the exact argv and bytes the
//! production code produces. No provider account, daemon, or paired device is required.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;

use hermes_agent_rs::terminal::{
    sanitize_task_id_for_path, unique_parent_dirs, BackendKind, DeviceBackend, DeviceBridgeConfig,
    DeviceDescriptor, DevicePathMap, FileSync, LocalDirTransport, Mapping, PtyBackend, PtySession,
    PtySize, SandboxBackend, SandboxConfig, SandboxLimits, SandboxProvider, SudoConfig, SudoError,
    SyncAction, SyncError, TerminalBackend, TerminalError, TerminalSpec, NOT_RUN_PREFIX,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-terminal-advanced-{label}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).expect("create fixture root");
        Self { root }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.path(relative);
        fs::create_dir_all(&path).expect("create fixture directory");
        path
    }

    fn file(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(&path, contents).expect("write fixture file");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
fn executable(path: &Path) {
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("executable");
}

#[cfg(unix)]
fn shell_quote_test(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn spec(command: &str) -> TerminalSpec {
    TerminalSpec::new(command).with_timeout(Duration::from_secs(10))
}

// ── Sandbox ─────────────────────────────────────────────────────────────────

#[cfg(unix)]
fn fake_sandbox(fixture: &Fixture) -> (PathBuf, PathBuf, PathBuf) {
    let calls = fixture.path("sandbox-calls.log");
    let stdin = fixture.path("sandbox-stdin.log");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' '@@CALL' >> {calls}\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {calls}; done\n\
         case \"$1:$2\" in\n\
           sandbox:create) printf 'sb-123\\n'; exit 0 ;;\n\
           sandbox:terminate|sandbox:delete|sandbox:rm) exit 0 ;;\n\
           sandbox:exec)\n\
             cat >> {stdin}\n\
             case \"$7\" in\n\
               \"base64 <\"*) printf 'cmVtb3RlLWJ5dGVz\\n' ;;\n\
               *) printf 'modal-ok\\n' ;;\n\
             esac\n\
             exit 0 ;;\n\
         esac\n\
         exit 1\n",
        calls = shell_quote_test(&calls.to_string_lossy()),
        stdin = shell_quote_test(&stdin.to_string_lossy()),
    );
    let path = fixture.path("bin/fake-sandbox");
    fs::create_dir_all(path.parent().expect("parent")).expect("bin");
    fs::write(&path, script).expect("fake sandbox");
    executable(&path);
    (path, calls, stdin)
}

#[cfg(unix)]
fn calls(log: &Path) -> Vec<Vec<String>> {
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    text.split("@@CALL\n")
        .skip(1)
        .map(|block| block.lines().map(str::to_owned).collect())
        .collect()
}

#[cfg(unix)]
#[test]
fn sandbox_create_exec_put_get_and_teardown_are_argv_exact() {
    let fixture = Fixture::new("sandbox");
    let (executable_path, call_log, stdin_log) = fake_sandbox(&fixture);
    let config = SandboxConfig::new(SandboxProvider::Modal, "python:3.11")
        .with_executable(&executable_path)
        .with_cwd("/root")
        .with_task_id("task-1");
    let backend = SandboxBackend::new(config);

    assert_eq!(backend.ensure_sandbox().expect("create"), "sb-123");
    let outcome = backend
        .exec("printf 'ok\\n'", Duration::from_secs(5), None)
        .expect("exec");
    assert_eq!(outcome.stdout, "modal-ok\n");
    assert!(outcome.succeeded());

    let host = fixture.file("upload.txt", "hello\n");
    backend.put_file(&host, "/root/up.txt").expect("upload");
    let downloaded = fixture.path("download.txt");
    backend
        .get_file("/root/down.txt", &downloaded)
        .expect("download");
    assert_eq!(
        fs::read_to_string(&downloaded).expect("bytes"),
        "remote-bytes"
    );

    backend.teardown().expect("teardown");
    assert!(backend.sandbox_id().is_none());
    // A second teardown is a no-op and sends nothing.
    backend.teardown().expect("idempotent teardown");

    let recorded = calls(&call_log);
    assert_eq!(recorded.len(), 5, "{recorded:?}");
    assert_eq!(recorded[0][0], "sandbox");
    assert_eq!(recorded[0][1], "create");
    assert!(recorded[0]
        .windows(2)
        .any(|pair| pair[0] == "--image" && pair[1] == "python:3.11"));
    assert!(recorded[0]
        .windows(2)
        .any(|pair| pair[0] == "--workdir" && pair[1] == "/root"));
    assert!(recorded[0]
        .iter()
        .any(|arg| arg.starts_with("hermes-task-1-")));
    assert_eq!(
        recorded[1],
        strings(&[
            "sandbox",
            "exec",
            "sb-123",
            "--",
            "/bin/bash",
            "-c",
            "printf 'ok\\n'"
        ])
    );
    assert!(recorded[2][6].starts_with("mkdir -p"));
    assert_eq!(
        recorded[3],
        strings(&[
            "sandbox",
            "exec",
            "sb-123",
            "--",
            "/bin/bash",
            "-c",
            "base64 < '/root/down.txt'"
        ])
    );
    assert_eq!(recorded[4], strings(&["sandbox", "terminate", "sb-123"]));
    assert!(fs::read_to_string(&stdin_log)
        .expect("stdin log")
        .contains("aGVsbG8K"));
}

#[cfg(unix)]
#[test]
fn sandbox_missing_cli_and_cost_bounds_fail_closed() {
    let fixture = Fixture::new("sandbox-limits");
    let missing = fixture.path("bin/does-not-exist");
    let backend = SandboxBackend::new(
        SandboxConfig::new(SandboxProvider::Modal, "img").with_executable(missing),
    );
    match backend.ensure_sandbox().expect_err("missing CLI") {
        TerminalError::BackendUnavailable {
            backend: BackendKind::Modal,
            reason,
        } => assert!(reason.contains("was not found"), "{reason}"),
        other => panic!("unexpected error: {other}"),
    }

    let (executable_path, _calls_log, _stdin_log) = fake_sandbox(&fixture);
    let mut limits = SandboxLimits {
        max_execs: 1,
        ..SandboxLimits::default()
    };
    let backend = SandboxBackend::new(
        SandboxConfig::new(SandboxProvider::Modal, "img")
            .with_executable(&executable_path)
            .with_limits(limits.clone()),
    );
    backend
        .exec("true", Duration::from_secs(5), None)
        .expect("first exec");
    match backend
        .exec("true", Duration::from_secs(5), None)
        .expect_err("exec cap")
    {
        TerminalError::CostGuard { backend, reason } => {
            assert_eq!(backend, BackendKind::Modal);
            assert!(reason.contains("command ceiling"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }
    backend.teardown().expect("teardown");

    limits.max_execs = 10;
    limits.lifetime = Duration::from_millis(1);
    limits.max_lifetime = Duration::from_millis(1);
    let backend = SandboxBackend::new(
        SandboxConfig::new(SandboxProvider::Modal, "img")
            .with_executable(&executable_path)
            .with_limits(limits),
    );
    backend.ensure_sandbox().expect("create");
    std::thread::sleep(Duration::from_millis(10));
    match backend.ensure_sandbox().expect_err("lifetime cap") {
        TerminalError::CostGuard { reason, .. } => {
            assert!(reason.contains("exceeded"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }

    let small = fixture.file("big.txt", "three");
    let backend = SandboxBackend::new(
        SandboxConfig::new(SandboxProvider::Modal, "img")
            .with_executable(&executable_path)
            .with_limits(SandboxLimits {
                max_file_bytes: 2,
                ..SandboxLimits::default()
            }),
    );
    match backend
        .put_file(&small, "/root/big.txt")
        .expect_err("file cap")
    {
        TerminalError::CostGuard { reason, .. } => {
            assert!(reason.contains("transfer cap"), "{reason}")
        }
        other => panic!("unexpected error: {other}"),
    }
}

// ── Device ──────────────────────────────────────────────────────────────────

#[test]
fn device_paths_resolve_on_the_paired_computer() {
    let windows = DeviceDescriptor {
        device_id: "dev-1".to_owned(),
        os: "windows".to_owned(),
        home: "C:\\Users\\ada".to_owned(),
        cwd: "C:\\work".to_owned(),
        ..DeviceDescriptor::default()
    };
    let map = DevicePathMap::new(windows);
    assert_eq!(
        map.shell_path("C:\\Users\\ada\\a.txt"),
        "/c/Users/ada/a.txt"
    );
    assert_eq!(map.native_path("/c/Users/ada/a.txt"), "C:/Users/ada/a.txt");
    assert_eq!(map.resolve("a.txt", None), "/c/work/a.txt");
    assert_eq!(map.resolve("~", None), "/c/Users/ada");

    let posix = DevicePathMap::new(DeviceDescriptor {
        home: "/home/ada".to_owned(),
        cwd: "/work".to_owned(),
        ..DeviceDescriptor::new("dev-2")
    });
    assert_eq!(posix.resolve("~/x", None), "/home/ada/x");
    assert_eq!(posix.resolve("a/../b", Some("/other")), "/other/b");
}

#[test]
fn device_unpaired_refusal_is_typed() {
    let backend = DeviceBackend::unpaired("no device is paired");
    match backend
        .run(&spec("printf 'must not run'"))
        .expect_err("refuse")
    {
        TerminalError::DeviceNotPaired { reason } => {
            assert!(reason.contains("no device is paired"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[cfg(unix)]
fn short_socket_path(label: &str) -> PathBuf {
    // A Unix socket path must fit in `sun_path` (108 bytes on Linux). `TMPDIR` can be deeper than
    // the rest of the fixture, so sockets live directly under `/tmp`.
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    base.join(format!(
        "hermes-{label}-{}-{:08x}.sock",
        std::process::id(),
        rand::random::<u32>()
    ))
}

#[cfg(unix)]
fn serve_once(socket: &Path, response: String) -> std::thread::JoinHandle<serde_json::Value> {
    let listener = UnixListener::bind(socket).expect("bind bridge socket");
    listener
        .set_nonblocking(true)
        .expect("nonblocking bridge socket");
    std::thread::spawn(move || {
        // Bound the accept so a backend that fails before connecting fails the test instead of
        // parking the suite on a blocking accept.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(accepted) => break accepted,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "device bridge client did not connect"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept device bridge connection: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read request");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("request JSON");
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        request
    })
}

#[cfg(unix)]
#[test]
fn device_exec_round_trips_through_the_bridge_contract() {
    let socket = short_socket_path("device");
    let server = serve_once(
        &socket,
        "{\"output\":\"device-ok\\n\",\"exit_code\":0}\n".to_owned(),
    );
    let config = DeviceBridgeConfig::new(
        &socket,
        DeviceDescriptor {
            device_id: "dev-1".to_owned(),
            os: "linux".to_owned(),
            home: "/home/ada".to_owned(),
            cwd: "/work".to_owned(),
            ..DeviceDescriptor::default()
        },
    )
    .with_grant("grant-1");
    let backend = DeviceBackend::paired(config);
    let outcome = backend
        .run(
            &spec("printf hi")
                .with_cwd("/work/project")
                .with_timeout(Duration::from_secs(5)),
        )
        .expect("device exec");
    assert_eq!(outcome.stdout, "device-ok\n");
    assert_eq!(outcome.exit_code, 0);

    let request = server.join().expect("server");
    assert_eq!(request["tool"], "device.exec");
    let arguments = &request["arguments"];
    assert_eq!(arguments["device_id"], "dev-1");
    assert_eq!(arguments["command"], "cd '/work/project' && printf hi");
    assert_eq!(arguments["grant"], "grant-1");
    assert_eq!(arguments["login"], false);
    assert_eq!(arguments["timeout_s"], 5);
    assert_eq!(
        arguments["exec_id"].as_str().expect("exec id").len(),
        32,
        "exec id is 32 hex characters"
    );
    let _ = fs::remove_file(&socket);
}

#[cfg(unix)]
#[test]
fn device_bridge_refusal_is_not_command_output() {
    let socket = short_socket_path("device-refused");
    let server = serve_once(
        &socket,
        "{\"error\":\"not allowed by the user\",\"code\":4403}\n".to_owned(),
    );
    let backend = DeviceBackend::paired(DeviceBridgeConfig::new(
        &socket,
        DeviceDescriptor::new("dev-1"),
    ));
    match backend.run(&spec("id")).expect_err("refused") {
        TerminalError::BackendUnavailable {
            backend: BackendKind::Device,
            reason,
        } => {
            assert!(reason.contains("refused"), "{reason}");
            assert!(reason.contains("not allowed by the user"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }
    let _ = server.join().expect("server");
    let _ = fs::remove_file(&socket);

    let mut outcome_stub = hermes_agent_rs::terminal::TerminalOutcome {
        stdout: format!("{NOT_RUN_PREFIX}: it has not allowed this action]"),
        stderr: String::new(),
        exit_code: 126,
        signal: None,
        timed_out: false,
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_bytes: 0,
        stderr_bytes: 0,
        duration: Duration::ZERO,
    };
    assert!(DeviceBackend::not_run(&outcome_stub));
    outcome_stub.exit_code = 0;
    assert!(!DeviceBackend::not_run(&outcome_stub));
}

// ── Sudo ────────────────────────────────────────────────────────────────────

#[cfg(unix)]
fn fake_sudo(fixture: &Fixture) -> (PathBuf, PathBuf, PathBuf) {
    let argv_log = fixture.path("sudo-argv.log");
    let password_log = fixture.path("sudo-password.log");
    let env_log = fixture.path("sudo-env.log");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' '@@ARGV' >> {argv}\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {argv}; done\n\
         printf '%s' \"${{SUDO_ASKPASS:-}}\" > {env_log}\n\
         if [ -n \"${{SUDO_ASKPASS:-}}\" ]; then\n\
           \"$SUDO_ASKPASS\" >> {password_log} 2>/dev/null\n\
         fi\n\
         exit 0\n",
        argv = shell_quote_test(&argv_log.to_string_lossy()),
        password_log = shell_quote_test(&password_log.to_string_lossy()),
        env_log = shell_quote_test(&env_log.to_string_lossy()),
    );
    let dir = fixture.dir("sudo-bin");
    let path = dir.join("sudo");
    fs::write(&path, script).expect("fake sudo");
    executable(&path);
    (path, argv_log, password_log)
}

#[cfg(unix)]
#[test]
fn sudo_askpass_delivers_the_password_without_putting_it_in_argv() {
    let fixture = Fixture::new("sudo");
    let (fake, argv_log, password_log) = fake_sudo(&fixture);
    let config = SudoConfig::without_password()
        .with_password("hunter2")
        .with_temp_root(fixture.dir("sudo-tmp"));
    let plan = config.prepare("sudo -u root true").expect("prepared");
    assert!(plan.is_rewritten());
    assert!(!plan.command().contains("hunter2"));
    assert!(plan.command().contains("sudo -A"));
    let helper = plan.askpass_path().expect("helper").to_path_buf();
    let helper_text = fs::read_to_string(&helper).expect("helper text");
    assert!(!helper_text.contains("hunter2"));
    assert_eq!(
        fs::metadata(&helper)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(plan.command())
        .env(
            "PATH",
            format!(
                "{}:/usr/local/bin:/usr/bin:/bin",
                fake.parent().expect("bin dir").display()
            ),
        )
        .status()
        .expect("run rewritten command");
    assert!(status.success());
    let recorded = fs::read_to_string(&argv_log).expect("argv log");
    let recorded: Vec<&str> = recorded.lines().collect();
    assert_eq!(recorded.first(), Some(&"@@ARGV"));
    assert_eq!(recorded[1..].to_vec(), vec!["-A", "-u", "root", "true"]);
    assert!(!recorded.iter().any(|arg| arg.contains("hunter2")));
    assert_eq!(
        fs::read_to_string(&password_log).expect("password log"),
        "hunter2\n"
    );
    drop(plan);
    assert!(
        !helper.exists(),
        "helper directory is removed with the plan"
    );
}

#[cfg(unix)]
#[test]
fn sudo_counts_every_invocation_and_refuses_without_configuration() {
    let fixture = Fixture::new("sudo-count");
    let (fake, argv_log, password_log) = fake_sudo(&fixture);
    let config = SudoConfig::without_password()
        .with_password("hunter2")
        .with_temp_root(fixture.dir("sudo-tmp"));
    let plan = config.prepare("sudo true && sudo false").expect("prepared");
    assert_eq!(plan.command().matches(" -A").count(), 2);
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(plan.command())
        .env(
            "PATH",
            format!(
                "{}:/usr/local/bin:/usr/bin:/bin",
                fake.parent().expect("bin dir").display()
            ),
        )
        .status()
        .expect("run");
    // The second fake sudo exits 0 even for `false`; the shell status is the last command.
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(&argv_log)
            .expect("argv log")
            .matches("@@ARGV")
            .count(),
        2
    );
    assert_eq!(
        fs::read_to_string(&password_log)
            .expect("password log")
            .matches("hunter2")
            .count(),
        2
    );

    let error = SudoConfig::without_password()
        .prepare("sudo true")
        .expect_err("no askpass");
    match error {
        SudoError::NoAskpass { count } => assert_eq!(count, 1),
        other => panic!("unexpected error: {other}"),
    }
    let error = SudoConfig::without_password()
        .with_password("hunter2")
        .prepare("sudo -S true")
        .expect_err("conflicting option");
    assert!(
        matches!(error, SudoError::ConflictingOption { .. }),
        "{error}"
    );

    let rewritten =
        hermes_agent_rs::terminal::sudo::headless_sudo_tip("sudo: a password is required", true);
    assert!(rewritten.contains("SUDO_PASSWORD"));
    assert_eq!(
        hermes_agent_rs::terminal::sudo::headless_sudo_tip("ok", true),
        "ok"
    );
}

// ── PTY ─────────────────────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn pty_echoes_input_and_resizes_a_live_shell() {
    let mut session = PtySession::spawn(
        &TerminalSpec::new("exec sh").with_timeout(Duration::from_secs(10)),
        PtySize::default(),
    )
    .expect("spawn pty shell");
    session.submit("printf 'RESULT-%s\\n' ok").expect("submit");
    // `wait_for` returns as soon as the marker appears, which can be one PTY chunk before
    // the command's trailing newline; wait for the line to complete before asserting it.
    let _ = session
        .wait_for("RESULT-ok\r\n", Duration::from_secs(5))
        .or_else(|_| session.wait_for("RESULT-ok\n", Duration::from_secs(5)));
    let text = session
        .wait_for("RESULT-ok", Duration::from_secs(5))
        .expect("output");
    // The terminal echoed the line as typed (with the literal %s and backslash-n)...
    assert!(
        text.contains("printf 'RESULT-%s\\n' ok"),
        "expected echo in {text:?}"
    );
    // ...and the command's own output is separate.
    assert!(
        text.contains("RESULT-ok\r\n") || text.contains("RESULT-ok\n"),
        "{text:?}"
    );

    session.submit("stty size").expect("size query");
    session
        .wait_for("30 120", Duration::from_secs(5))
        .expect("initial size");
    session.resize(PtySize::new(40, 100)).expect("resize");
    assert_eq!(session.size(), PtySize::new(40, 100));
    session.submit("stty size").expect("size query");
    session
        .wait_for("40 100", Duration::from_secs(5))
        .expect("resized output");

    session.submit("exit 0").expect("exit");
    let exit = session.wait(Duration::from_secs(5)).expect("wait");
    assert_eq!(exit.exit_code, 0);
    assert!(!exit.timed_out);
}

#[cfg(unix)]
#[test]
fn pty_answers_a_cursor_position_query_and_strips_it() {
    let backend = PtyBackend::new(PtySize::new(24, 80));
    let outcome = backend
        .run(&TerminalSpec::new(
            "stty -echo -icanon; printf 'alpha\\033[6n'; dd bs=1 count=6 2>/dev/null; printf '\\nok'",
        )
        .with_tty(true)
        .with_timeout(Duration::from_secs(10)))
        .expect("pty run");
    assert_eq!(outcome.exit_code, 0, "{outcome:?}");
    assert!(
        !outcome.stdout.contains("\u{1b}[6n"),
        "{:?}",
        outcome.stdout
    );
    assert!(outcome.stdout.contains("alpha"), "{:?}", outcome.stdout);
    assert!(outcome.stdout.contains("ok"), "{:?}", outcome.stdout);
}

#[cfg(unix)]
#[test]
fn pty_timeout_kills_the_tree_and_reports_124() {
    let backend = PtyBackend::new(PtySize::new(24, 80));
    let outcome = backend
        .run(
            &TerminalSpec::new("sleep 5")
                .with_tty(true)
                .with_timeout(Duration::from_millis(200)),
        )
        .expect("pty run");
    assert!(outcome.timed_out);
    assert_eq!(outcome.exit_code, 124);
}

// ── File sync ───────────────────────────────────────────────────────────────

#[test]
fn sync_dry_run_lists_work_without_touching_files() {
    let fixture = Fixture::new("sync-dry");
    let local = fixture.file("local/a.txt", "one");
    let remote = fixture.dir("remote");
    let mapping = Mapping::new(&local, "/a.txt").expect("mapping");
    let mut sync = FileSync::new(vec![mapping]).expect("engine");
    let mut transport = LocalDirTransport::new(&remote);

    let report = sync.sync(&mut transport, true).expect("dry run");
    assert!(report.dry_run);
    assert_eq!(report.push_count(), 1);
    assert_eq!(report.count(SyncAction::Unchanged), 0);
    assert!(
        report.summary().starts_with("dry-run:"),
        "{}",
        report.summary()
    );
    assert!(!remote.join("a.txt").exists());
    assert!(sync.pushed().is_empty());

    let report = sync.sync(&mut transport, false).expect("apply");
    assert!(!report.dry_run);
    assert_eq!(
        fs::read_to_string(remote.join("a.txt")).expect("remote bytes"),
        "one"
    );
    assert_eq!(sync.pushed().len(), 1);
}

#[test]
fn sync_pulls_remote_changes_and_resolves_both_changed_newest_wins() {
    let fixture = Fixture::new("sync-newest");
    let local = fixture.file("local/a.txt", "one");
    let remote_root = fixture.dir("remote");
    let mapping = Mapping::new(&local, "/a.txt").expect("mapping");
    let mut sync = FileSync::new(vec![mapping]).expect("engine");
    let mut transport = LocalDirTransport::new(&remote_root);
    sync.sync(&mut transport, false).expect("initial push");

    std::thread::sleep(Duration::from_millis(20));
    fs::write(remote_root.join("a.txt"), "two").expect("remote edit");
    let report = sync.sync(&mut transport, false).expect("pull");
    assert_eq!(report.pull_count(), 1);
    assert_eq!(fs::read_to_string(&local).expect("local"), "two");

    // Both changed: remote first, local later, so the local copy is newer.
    fs::write(remote_root.join("a.txt"), "remote-three").expect("remote edit");
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&local, "local-three").expect("local edit");
    let report = sync.sync(&mut transport, false).expect("push newer");
    assert_eq!(report.push_count(), 1, "{}", report.summary());
    assert_eq!(
        fs::read_to_string(remote_root.join("a.txt")).expect("remote"),
        "local-three"
    );

    // Both changed again: local first, remote later, so the remote copy is newer.
    fs::write(&local, "local-four").expect("local edit");
    std::thread::sleep(Duration::from_millis(20));
    fs::write(remote_root.join("a.txt"), "remote-four").expect("remote edit");
    let report = sync.sync(&mut transport, false).expect("pull newer");
    assert_eq!(report.pull_count(), 1, "{}", report.summary());
    assert_eq!(fs::read_to_string(&local).expect("local"), "remote-four");
}

#[test]
fn sync_refuses_ambiguous_first_contact_and_leaves_both_copies() {
    let fixture = Fixture::new("sync-ambiguous");
    let local = fixture.file("local/a.txt", "local-copy");
    let remote_root = fixture.dir("remote");
    fs::write(remote_root.join("a.txt"), "remote-copy").expect("remote");
    let mapping = Mapping::new(&local, "/a.txt").expect("mapping");
    let sync = FileSync::new(vec![mapping]).expect("engine");
    let transport = LocalDirTransport::new(&remote_root);
    match sync.plan(&transport).expect_err("ambiguous") {
        SyncError::AmbiguousConflict { remote, reason } => {
            assert_eq!(remote, "/a.txt");
            assert!(reason.contains("first contact"), "{reason}");
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(fs::read_to_string(&local).expect("local"), "local-copy");
    assert_eq!(
        fs::read_to_string(remote_root.join("a.txt")).expect("remote"),
        "remote-copy"
    );
}

#[test]
fn sync_deletion_removes_the_remote_copy_and_dry_run_shows_it() {
    let fixture = Fixture::new("sync-delete");
    let local = fixture.file("local/a.txt", "one");
    let remote_root = fixture.dir("remote");
    let mapping = Mapping::new(&local, "/a.txt").expect("mapping");
    let mut sync = FileSync::new(vec![mapping]).expect("engine");
    let mut transport = LocalDirTransport::new(&remote_root);
    sync.sync(&mut transport, false).expect("push");
    fs::remove_file(&local).expect("remove local");

    let report = sync.sync(&mut transport, true).expect("dry run");
    assert_eq!(report.remove_count(), 1);
    assert!(remote_root.join("a.txt").exists());
    let report = sync.sync(&mut transport, false).expect("apply");
    assert_eq!(report.remove_count(), 1);
    assert!(!remote_root.join("a.txt").exists());
    assert!(sync.pushed().is_empty());
}

#[test]
fn sync_pulls_a_new_remote_file_and_ignores_unmapped_remote_files() {
    let fixture = Fixture::new("sync-new-remote");
    let local = fixture.path("local/new.txt");
    let remote_root = fixture.dir("remote");
    fs::write(remote_root.join("new.txt"), "from-remote").expect("remote new");
    fs::write(remote_root.join("foreign.txt"), "untouched").expect("remote foreign");
    let mapping = Mapping::new(&local, "/new.txt").expect("mapping");
    let mut sync = FileSync::new(vec![mapping]).expect("engine");
    let mut transport = LocalDirTransport::new(&remote_root);
    let report = sync.sync(&mut transport, false).expect("pull new");
    assert_eq!(report.pull_count(), 1);
    assert_eq!(
        fs::read_to_string(&local).expect("local new"),
        "from-remote"
    );
    assert_eq!(
        fs::read_to_string(remote_root.join("foreign.txt")).expect("foreign"),
        "untouched"
    );
    assert_eq!(report.remove_count(), 0);
}

#[test]
fn sync_rejects_duplicate_mappings_and_quotes_remote_commands() {
    let fixture = Fixture::new("sync-mapping");
    let a = fixture.file("a", "a");
    let b = fixture.file("b", "b");
    let first = Mapping::new(&a, "/same").expect("mapping");
    let second = Mapping::new(&b, "/same").expect("mapping");
    assert!(FileSync::new(vec![first, second]).is_err());
    assert!(Mapping::new(&a, "relative").is_err());
    assert!(Mapping::new(&a, "/traversal/../x").is_err());

    let paths = vec!["/root/it's here".to_owned()];
    assert_eq!(
        hermes_agent_rs::terminal::sync::quoted_rm_command(&paths),
        "rm -f '/root/it'\\''s here'"
    );
    assert_eq!(
        hermes_agent_rs::terminal::sync::quoted_mkdir_command(&["/a b".to_owned()]),
        "mkdir -p '/a b'"
    );
    assert_eq!(
        unique_parent_dirs(&[
            ("h1".to_owned(), "/root/a/x".to_owned()),
            ("h2".to_owned(), "/root/a/y".to_owned()),
            ("h3".to_owned(), "/root/b/z".to_owned()),
        ]),
        vec!["/root/a", "/root/b"]
    );
    assert_eq!(sanitize_task_id_for_path("abc"), "abc");
    assert_ne!(
        sanitize_task_id_for_path("a:b"),
        sanitize_task_id_for_path("a_b")
    );
}
