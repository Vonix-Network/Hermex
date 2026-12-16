//! SSH backend witnesses: host configuration, key/agent auth, workspace sync and reconnect.
//!
//! No network: every test writes a fake `ssh` executable that records its argv and, for the sync
//! tests, executes the remote command with the host shell; the backend only ever sees that
//! executable, so the assertions are about the exact argv, environment and bytes it produces.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use hermes_agent_rs::terminal::ssh::{
    SshAuth, SshBackend, SshConfig, SshSyncTransport, SshWorkspaceSync,
};
use hermes_agent_rs::terminal::{
    BackendKind, FileSync, Mapping, SyncTransport, TerminalBackend, TerminalError, TerminalSpec,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-terminal-ssh-{label}-{}-{}",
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

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(path).expect("fake metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("fake executable");
    }
}

fn fake_script(fixture: &Fixture, name: &str, script: &str) -> PathBuf {
    let path = fixture.file(&format!("bin/{name}"), script);
    make_executable(&path);
    path
}

/// A fake ssh that records one `@@CALL` block of argv per invocation, then emits the scripted
/// streams and exit status.
fn fake_ssh(
    fixture: &Fixture,
    name: &str,
    log: &Path,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
) -> PathBuf {
    let stdout_path = fixture.file(&format!("streams/{name}.stdout"), stdout);
    let stderr_path = fixture.file(&format!("streams/{name}.stderr"), stderr);
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' '@@CALL' >> {log}\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {log}; done\n\
         cat {stdout}\n\
         cat {stderr} >&2\n\
         exit {exit_code}\n",
        log = shell_quote(&log.to_string_lossy()),
        stdout = shell_quote(&stdout_path.to_string_lossy()),
        stderr = shell_quote(&stderr_path.to_string_lossy()),
    );
    fake_script(fixture, name, &script)
}

/// A fake ssh that records argv and runs the remote command (its last argv element) through the
/// local shell. The test's remote root is a local fixture directory, so the workspace sync
/// transport exercises its real commands and byte flow.
fn fake_ssh_executor(fixture: &Fixture, log: &Path) -> PathBuf {
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' '@@CALL' >> {log}\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {log}; done\n\
         for last; do :; done\n\
         exec /bin/sh -c \"$last\"\n",
        log = shell_quote(&log.to_string_lossy()),
    );
    fake_script(fixture, "ssh", &script)
}

/// A fake ssh for ControlMaster lifecycle tests. `-O check` succeeds; the first non-control
/// invocation fails with a connection error unless `state/fail-first` is absent; subsequent
/// invocations succeed.
fn fake_ssh_control(fixture: &Fixture, log: &Path, state: &Path) -> PathBuf {
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' '@@CALL' >> {log}\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {log}; done\n\
         if [ \"$1\" = '-O' ]; then\n\
           if [ \"$2\" = 'check' ]; then exit 0; fi\n\
           exit 0\n\
         fi\n\
         n=$(cat {counter} 2>/dev/null || echo 0)\n\
         n=$((n + 1))\n\
         printf '%s' \"$n\" > {counter}\n\
         if [ -e {fail_flag} ] && [ \"$n\" -lt 2 ]; then\n\
           printf '%s\\n' 'ssh: connect to host example.test port 2222: Connection refused' >&2\n\
           exit 255\n\
         fi\n\
         printf '%s\\n' 'SSH connection established'\n\
         exit 0\n",
        log = shell_quote(&log.to_string_lossy()),
        counter = shell_quote(&state.join("count").to_string_lossy()),
        fail_flag = shell_quote(&state.join("fail-first").to_string_lossy()),
    );
    fake_script(fixture, "ssh", &script)
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    args: Vec<String>,
}

fn calls(log: &Path) -> Vec<Call> {
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    text.split("@@CALL\n")
        .skip(1)
        .map(|block| Call {
            args: block
                .strip_suffix('\n')
                .unwrap_or(block)
                .split('\n')
                .map(str::to_owned)
                .collect(),
        })
        .collect()
}

fn ssh_config(executable: PathBuf) -> SshConfig {
    SshConfig {
        executable,
        host: "example.test".to_owned(),
        user: "alice".to_owned(),
        port: 2222,
        workspace: "/srv/work".to_owned(),
        connect_timeout: Duration::from_secs(7),
        auth: SshAuth::Key(PathBuf::from("/keys/id_ed25519")),
    }
}

fn assert_invalid_spec(error: TerminalError, needle: &str) {
    match error {
        TerminalError::InvalidSpec(message) => {
            assert!(
                message.contains(needle),
                "message {message:?} lacks {needle:?}"
            )
        }
        other => panic!("expected InvalidSpec, got {other}"),
    }
}

// One test mutates process environment; serialize it so parallel tests see a stable snapshot.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SSH_ENV_KEYS: &[&str] = &[
    "TERMINAL_SSH_HOST",
    "TERMINAL_SSH_USER",
    "TERMINAL_SSH_PORT",
    "TERMINAL_SSH_KEY",
    "TERMINAL_SSH_WORKSPACE",
    "TERMINAL_SSH_CONNECT_TIMEOUT",
    "HERMES_SSH_HOST",
    "HERMES_SSH_USER",
    "HERMES_SSH_PORT",
    "HERMES_SSH_IDENTITY",
    "HERMES_SSH_WORKSPACE",
    "HERMES_SSH_PASSWORD",
    "HERMES_SSH_CONNECT_TIMEOUT",
    "HERMES_SSH_EXECUTABLE",
];

fn clear_ssh_env() {
    for key in SSH_ENV_KEYS {
        std::env::remove_var(key);
    }
}

#[test]
fn ssh_config_from_env_reads_terminal_host_config_and_key_auth() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_ssh_env();
    std::env::set_var("TERMINAL_SSH_HOST", "env.example");
    std::env::set_var("TERMINAL_SSH_USER", "bob");
    std::env::set_var("TERMINAL_SSH_PORT", "2200");
    std::env::set_var("TERMINAL_SSH_KEY", "/keys/env_key");
    std::env::set_var("TERMINAL_SSH_WORKSPACE", "/srv/env work");
    std::env::set_var("TERMINAL_SSH_CONNECT_TIMEOUT", "12");

    let config = SshConfig::from_env().expect("environment host config");
    clear_ssh_env();

    assert_eq!(config.host, "env.example");
    assert_eq!(config.user, "bob");
    assert_eq!(config.port, 2200);
    assert_eq!(config.workspace, "/srv/env work");
    assert_eq!(config.connect_timeout, Duration::from_secs(12));
    assert_eq!(config.auth, SshAuth::Key(PathBuf::from("/keys/env_key")));
}

#[test]
fn ssh_config_from_env_keeps_hermes_fallbacks_and_defaults_to_agent() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_ssh_env();
    std::env::set_var("HERMES_SSH_HOST", "legacy.example");
    std::env::set_var("HERMES_SSH_USER", "carol");
    std::env::set_var("HERMES_SSH_WORKSPACE", "/legacy/work");

    let config = SshConfig::from_env().expect("legacy environment host config");
    clear_ssh_env();

    assert_eq!(config.host, "legacy.example");
    assert_eq!(config.user, "carol");
    assert_eq!(config.port, 22);
    assert_eq!(config.workspace, "/legacy/work");
    assert_eq!(config.auth, SshAuth::Agent);
}

#[test]
fn ssh_refuses_dash_prefixed_identity_path_without_spawning() {
    let fixture = Fixture::new("ssh-key-dash");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh(&fixture, "ssh", &log, "", "", 0);
    let mut config = ssh_config(executable);
    config.auth = SshAuth::Key(PathBuf::from("-oProxyCommand=touch /tmp/pwned"));

    let error = SshBackend::new(config)
        .run(&TerminalSpec::new("true"))
        .expect_err("option-like identity path must be refused");
    assert_invalid_spec(error, "identity");
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn ssh_workspace_sync_pushes_pulls_and_removes_files_over_ssh() {
    let fixture = Fixture::new("ssh-sync");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh_executor(&fixture, &log);
    let local = fixture.file("local/a.txt", "alpha");
    let remote_root = fixture.dir("remote");
    let remote_root_text = remote_root.to_string_lossy().into_owned();
    let remote_file = format!("{remote_root_text}/a.txt");

    let mut sync = FileSync::new(vec![
        Mapping::new(&local, remote_file.clone()).expect("mapping")
    ])
    .expect("engine");
    let mut transport =
        SshSyncTransport::new(SshBackend::new(ssh_config(executable)), &remote_root_text)
            .expect("transport");

    let report = sync.sync(&mut transport, false).expect("initial push");
    assert_eq!(report.push_count(), 1, "{}", report.summary());
    assert_eq!(
        fs::read_to_string(remote_root.join("a.txt")).expect("remote file"),
        "alpha"
    );

    fs::write(remote_root.join("a.txt"), "beta").expect("remote edit");
    let report = sync.sync(&mut transport, false).expect("pull");
    assert_eq!(report.pull_count(), 1, "{}", report.summary());
    assert_eq!(fs::read_to_string(&local).expect("local file"), "beta");

    fs::remove_file(&local).expect("remove local");
    let report = sync.sync(&mut transport, false).expect("remove remote");
    assert_eq!(report.remove_count(), 1, "{}", report.summary());
    assert!(!remote_root.join("a.txt").exists());
}

#[test]
fn ssh_sync_transport_refuses_paths_outside_the_remote_root() {
    let fixture = Fixture::new("ssh-sync-escape");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh_executor(&fixture, &log);
    let remote_root = fixture.dir("remote");
    let mut transport = SshSyncTransport::new(
        SshBackend::new(ssh_config(executable)),
        remote_root.to_string_lossy(),
    )
    .expect("transport");

    let error = transport
        .write("/other/escape.txt", b"nope")
        .expect_err("path outside remote root must be refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn ssh_workspace_sync_maps_local_tree_under_remote_root() {
    let fixture = Fixture::new("ssh-workspace-sync");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh_executor(&fixture, &log);
    let local_root = fixture.dir("local");
    fs::create_dir_all(local_root.join("nested")).expect("nested");
    fs::write(local_root.join("top.txt"), "top").expect("top");
    fs::write(local_root.join("nested/child.txt"), "child").expect("child");
    let remote_root = fixture.dir("remote");
    let remote_root_text = remote_root.to_string_lossy().into_owned();

    let mut sync = SshWorkspaceSync::new(
        SshBackend::new(ssh_config(executable)),
        &local_root,
        &remote_root_text,
    )
    .expect("workspace sync");
    let report = sync.sync(false).expect("sync workspace");
    assert_eq!(report.push_count(), 2, "{}", report.summary());
    assert_eq!(
        fs::read_to_string(remote_root.join("top.txt")).expect("top remote"),
        "top"
    );
    assert_eq!(
        fs::read_to_string(remote_root.join("nested/child.txt")).expect("child remote"),
        "child"
    );
}

#[test]
fn ssh_multiplex_argv_is_stable_and_control_lifecycle_works() {
    let fixture = Fixture::new("ssh-mux");
    let log = fixture.path("ssh.argv");
    let state = fixture.dir("state");
    let executable = fake_ssh_control(&fixture, &log, &state);
    let control_dir = fixture.path("control");
    let backend = SshBackend::new(ssh_config(executable))
        .with_control_master(&control_dir)
        .expect("control master");
    let socket = backend.control_socket().expect("socket").to_path_buf();
    assert_eq!(socket.parent(), Some(control_dir.as_path()));
    assert_eq!(
        socket.extension().and_then(|ext| ext.to_str()),
        Some("sock")
    );
    assert_eq!(
        socket
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::len),
        Some(16)
    );
    #[cfg(unix)]
    {
        let mode = fs::metadata(&control_dir)
            .expect("control dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }
    let same = SshBackend::new(ssh_config(PathBuf::from("/other/ssh")))
        .with_control_master(&control_dir)
        .expect("second control master");
    assert_eq!(same.control_socket(), Some(socket.as_path()));

    backend
        .run(&TerminalSpec::new("true"))
        .expect("fake ssh succeeds");
    let run_args = calls(&log).remove(0).args;
    let expected_socket_option = format!("ControlPath={}", socket.display());
    assert!(run_args.contains(&expected_socket_option), "{run_args:?}");
    assert!(
        run_args.contains(&"ControlMaster=auto".to_owned()),
        "{run_args:?}"
    );
    assert!(
        run_args.contains(&"ControlPersist=300".to_owned()),
        "{run_args:?}"
    );
    assert!(
        run_args.contains(&"StrictHostKeyChecking=accept-new".to_owned()),
        "{run_args:?}"
    );
    assert!(
        run_args.contains(&"ServerAliveInterval=15".to_owned()),
        "{run_args:?}"
    );
    assert!(
        run_args.contains(&"ServerAliveCountMax=3".to_owned()),
        "{run_args:?}"
    );

    assert!(backend.is_connected().expect("check status"));
    fs::write(&socket, "stale").expect("stale socket marker");
    backend.disconnect().expect("disconnect");
    assert!(!socket.exists(), "disconnect removes the socket");

    let recorded = calls(&log);
    let check = recorded
        .iter()
        .find(|call| {
            call.args.first().map(String::as_str) == Some("-O")
                && call.args.get(1).map(String::as_str) == Some("check")
        })
        .expect("-O check call");
    assert!(
        check.args.contains(&expected_socket_option),
        "{:?}",
        check.args
    );
    let exit = recorded
        .iter()
        .find(|call| {
            call.args.first().map(String::as_str) == Some("-O")
                && call.args.get(1).map(String::as_str) == Some("exit")
        })
        .expect("-O exit call");
    assert!(
        exit.args.contains(&expected_socket_option),
        "{:?}",
        exit.args
    );
    let target = format!("{}@{}", "alice", "example.test");
    assert!(check.args.contains(&target), "{:?}", check.args);
    assert!(exit.args.contains(&target), "{:?}", exit.args);
}

#[test]
fn ssh_reconnect_closes_stale_master_and_probes_the_host() {
    let fixture = Fixture::new("ssh-reconnect");
    let log = fixture.path("ssh.argv");
    let state = fixture.dir("state");
    fs::write(state.join("fail-first"), "1").expect("fail marker");
    let executable = fake_ssh_control(&fixture, &log, &state);
    let backend = SshBackend::new(ssh_config(executable))
        .with_control_master(fixture.path("control"))
        .expect("control master");
    let socket = backend.control_socket().expect("socket").to_path_buf();

    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("first connection fails");
    match error {
        TerminalError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::ConnectionRefused);
            assert!(source.to_string().contains("example.test"));
        }
        other => panic!("unexpected {other}"),
    }

    fs::write(&socket, "stale").expect("stale socket marker");
    let outcome = backend.reconnect().expect("reconnect succeeds");
    assert_eq!(outcome.exit_code, 0);
    assert!(
        outcome.stdout.contains("SSH connection established"),
        "{outcome:?}"
    );
    assert!(!socket.exists());

    let recorded = calls(&log);
    assert_eq!(recorded.len(), 3, "{recorded:?}");
    assert_eq!(recorded[1].args.first().map(String::as_str), Some("-O"));
    assert_eq!(recorded[1].args.get(1).map(String::as_str), Some("exit"));
    let last = recorded[2].args.last().expect("remote command");
    assert!(last.contains("SSH connection established"), "{last}");
    assert_eq!(
        recorded[2].args[recorded[2].args.len() - 2],
        "alice@example.test"
    );
}

#[test]
fn ssh_255_authentication_failure_is_classified_for_the_operator() {
    let fixture = Fixture::new("ssh-auth-failure");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh(
        &fixture,
        "ssh",
        &log,
        "",
        "alice@example.test: Permission denied (publickey).\n",
        255,
    );
    let backend = SshBackend::new(ssh_config(executable));
    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("auth failure is a typed connection failure");
    let TerminalError::Spawn { source, .. } = error else {
        panic!("expected Spawn error");
    };
    let message = source.to_string();
    assert!(message.contains("authentication"), "{message}");
    assert!(message.contains("ssh-agent"), "{message}");
}

#[test]
fn ssh_backend_kind_is_ssh() {
    let fixture = Fixture::new("ssh-kind");
    let backend = SshBackend::new(ssh_config(fixture.path("bin/ssh")));
    assert_eq!(backend.kind(), BackendKind::Ssh);
}
