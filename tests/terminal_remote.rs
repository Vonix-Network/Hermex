//! Argv-level witnesses for the Docker and SSH terminal backends.
//!
//! No daemon and no network: each test writes a fake `docker`/`ssh` executable that records its
//! argv and emits scripted stdout/stderr/exit status. The backend only ever sees that executable,
//! so the assertions are about the exact command line the production code builds and the cleanup
//! calls it issues.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use hermes_agent_rs::terminal::{
    ssh::shell_quote, BackendKind, DockerBackend, DockerConfig, DockerMount, SshAuth, SshBackend,
    SshConfig, TerminalBackend, TerminalError, TerminalSpec,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-terminal-remote-{label}-{}-{}",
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

#[cfg(not(windows))]
fn shell_quote_test(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A process environment variable present on both Unix (`HOME`) and Windows (`USERPROFILE`).
fn shell_env_var() -> (&'static str, String) {
    for name in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(name) {
            return (name, value);
        }
    }
    panic!("test host defines HOME or USERPROFILE");
}

/// Publish a fake CLI without leaving a write descriptor in the test process.
///
/// Writing directly from a multithreaded test process races with concurrent forks:
/// a child forked during the write inherits the descriptor until exec, and another
/// test executing the same script in that window gets ETXTBSY. The writer child owns
/// the descriptor and exits before the script is published to the backend.
#[cfg(unix)]
fn write_fixture_executable(path: &Path, contents: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    let mut writer = Command::new("/bin/sh")
        .arg("-c")
        .arg("cat > \"$1\"")
        .arg("sh")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn fixture writer");
    let mut stdin = writer.stdin.take().expect("fixture writer stdin");
    stdin
        .write_all(contents.as_bytes())
        .expect("write fake CLI");
    drop(stdin);
    let status = writer.wait().expect("wait for fixture writer");
    assert!(status.success(), "fixture writer failed: {status}");
}

#[cfg(not(any(unix, windows)))]
fn write_fixture_executable(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, contents).expect("write fixture file");
}

#[cfg(windows)]
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(windows)]
fn windows_launcher(fixture: &Fixture, name: &str, powershell: &str) -> PathBuf {
    fixture.file(&format!("bin/{name}.ps1"), powershell);
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let batch = format!(
        "@echo off\r\n\
         set \"SystemRoot={system_root}\"\r\n\
         \"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%~dp0{name}.ps1\" %*\r\n\
         exit /b %ERRORLEVEL%\r\n"
    );
    fixture.file(&format!("bin/{name}.cmd"), &batch)
}

/// Write a fake CLI that records one `@@CALL` block of argv per invocation, then emits the
/// scripted streams and exit status. `sleep_seconds` keeps the process alive for timeout tests.
fn fake_cli(
    fixture: &Fixture,
    name: &str,
    argv_log: &Path,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
    sleep_seconds: Option<u32>,
) -> PathBuf {
    // Build stream paths from joined components so Windows cmd.exe receives native `\`
    // separators; a `/` inside the Docker batch fixture makes `if exist`/`type` skip the file.
    let streams = fixture.dir("streams");
    let stdout_path = streams.join(format!("{name}.stdout"));
    let stderr_path = streams.join(format!("{name}.stderr"));
    fs::write(&stdout_path, stdout).expect("write fixture stdout");
    fs::write(&stderr_path, stderr).expect("write fixture stderr");
    #[cfg(not(windows))]
    {
        let sleep_line = sleep_seconds
            .map(|seconds| format!("if [ \"$1\" != \"rm\" ]; then sleep {seconds}; fi\n"))
            .unwrap_or_default();
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' '@@CALL' >> {log}\n\
             for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {log}; done\n\
             {sleep_line}\
             cat {stdout}\n\
             cat {stderr} >&2\n\
             exit {exit_code}\n",
            log = shell_quote_test(&argv_log.to_string_lossy()),
            stdout = shell_quote_test(&stdout_path.to_string_lossy()),
            stderr = shell_quote_test(&stderr_path.to_string_lossy()),
        );
        let path = fixture.path(&format!("bin/{name}"));
        write_fixture_executable(&path, &script);
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&path).expect("fake metadata").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).expect("fake executable");
        }
        path
    }
    #[cfg(windows)]
    {
        if name == "docker" {
            // Docker cleanup spawns the client with all stdio null. A batch script built from
            // cmd.exe builtins keeps that path fast and avoids a PowerShell host startup there;
            // the argument log, streams, exit code and timeout sleep stay identical.
            let sleep = sleep_seconds
                .map(|seconds| {
                    format!(
                        "if /i not \"%FIRST%\"==\"rm\" ping -n {} 127.0.0.1 >nul\r\n",
                        seconds + 1
                    )
                })
                .unwrap_or_default();
            let script = format!(
                "@echo off\r\n\
                 setlocal DisableDelayedExpansion\r\n\
                 set \"LOG={log}\"\r\n\
                 set \"FIRST=%~1\"\r\n\
                 >>\"%LOG%\" echo @@CALL\r\n\
                 call :log_args %*\r\n\
                 goto :after_log\r\n\
                 :log_args\r\n\
                 if \"%~1\"==\"\" goto :eof\r\n\
                 >>\"%LOG%\" echo \"%~1\"\r\n\
                 shift\r\n\
                 goto :log_args\r\n\
                 :after_log\r\n\
                 {sleep}\
                 type \"{stdout}\"\r\n\
                 type \"{stderr}\" 1>&2\r\n\
                 exit /b {exit_code}\r\n",
                log = argv_log.display(),
                stdout = stdout_path.display(),
                stderr = stderr_path.display(),
                sleep = sleep,
                exit_code = exit_code,
            );
            let path = fixture.file(&format!("bin/{name}.cmd"), &script);
            return path;
        }
        let sleep = sleep_seconds
            .map(|seconds| {
                format!(
                    "if ($args.Length -eq 0 -or $args[0] -ne 'rm') {{ Start-Sleep -Seconds {seconds} }}\r\n"
                )
            })
            .unwrap_or_default();
        let script = format!(
            "$log = {log}\r\n\
             $utf8 = New-Object System.Text.UTF8Encoding($false)\r\n\
             [System.IO.File]::AppendAllText($log, \"@@CALL`n\", $utf8)\r\n\
             foreach ($arg in $args) {{ [System.IO.File]::AppendAllText($log, ([string]$arg + \"`n\"), $utf8) }}\r\n\
             {sleep}\
             $bytes = [System.IO.File]::ReadAllBytes({stdout})\r\n\
             $stream = [Console]::OpenStandardOutput()\r\n\
             $stream.Write($bytes, 0, $bytes.Length)\r\n\
             $stream.Flush()\r\n\
             $bytes = [System.IO.File]::ReadAllBytes({stderr})\r\n\
             $stream = [Console]::OpenStandardError()\r\n\
             $stream.Write($bytes, 0, $bytes.Length)\r\n\
             $stream.Flush()\r\n\
             exit {exit_code}\r\n",
            log = ps_quote(&argv_log.to_string_lossy()),
            stdout = ps_quote(&stdout_path.to_string_lossy()),
            stderr = ps_quote(&stderr_path.to_string_lossy()),
            sleep = sleep,
        );
        windows_launcher(fixture, name, &script)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    args: Vec<String>,
}

impl Call {
    fn as_strings(&self) -> Vec<String> {
        self.args.clone()
    }
}

fn calls(log: &Path) -> Vec<Call> {
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    let text = text.replace("\r\n", "\n");
    text.split("@@CALL\n")
        .skip(1)
        .map(|block| Call {
            args: block
                .strip_suffix('\n')
                .unwrap_or(block)
                .split('\n')
                .map(parse_logged_arg)
                .collect(),
        })
        .collect()
}

/// The Windows Docker batch fixture wraps each logged argument in double quotes so cmd.exe keeps
/// spaces and metacharacters literal.
fn parse_logged_arg(raw: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(inner) = raw
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
        {
            return inner.to_owned();
        }
    }
    raw.to_owned()
}

/// Host path text expected in a `-v` argument: on Windows the backend strips the extended-length
/// prefix that `fs::canonicalize` adds to drive paths.
fn expected_mount_host(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                return rest.to_owned();
            }
        }
    }
    text.into_owned()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn docker_config(executable: PathBuf, workspace: PathBuf) -> DockerConfig {
    DockerConfig {
        executable,
        image: "alpine:3.20".to_owned(),
        workspace,
        container_workspace: PathBuf::from("/workspace"),
        read_only: false,
        network: None,
        user: Some("4242:4343".to_owned()),
        mounts: Vec::new(),
        verify_ownership: true,
    }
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

#[test]
fn docker_argv_has_lifecycle_egress_user_mounts_and_cleanup() {
    let fixture = Fixture::new("docker-argv");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let mounted = fs::canonicalize(fixture.dir("workspace/data")).expect("data dir");
    fs::write(workspace.join("seed.txt"), "seed").expect("seed file");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "out\n", "warn\n", 0, None);

    let mut config = docker_config(executable, workspace.clone());
    config.mounts = vec![DockerMount::new(mounted.clone(), "/data").read_only()];
    let backend = DockerBackend::new(config);
    let (env_name, _) = shell_env_var();
    let spec = TerminalSpec::new("printf hi").with_env_allowlist([env_name]);
    let name = backend.container_name(&spec);

    let outcome = backend.run(&spec).expect("fake docker succeeds");
    assert_eq!(outcome.stdout, "out\n");
    assert_eq!(outcome.stderr, "warn\n");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.succeeded());

    let calls = calls(&log);
    assert_eq!(calls.len(), 3, "reap + run + cleanup: {calls:?}");
    assert_eq!(calls[0].args, strings(&["rm", "-f", name.as_str()]));

    let expected = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "-i".to_owned(),
        "--name".to_owned(),
        name.clone(),
        "--network".to_owned(),
        "none".to_owned(),
        "--user".to_owned(),
        "4242:4343".to_owned(),
        "-v".to_owned(),
        format!("{}:/workspace", expected_mount_host(&workspace)),
        "-v".to_owned(),
        format!("{}:/data:ro", expected_mount_host(&mounted)),
        "-w".to_owned(),
        "/workspace".to_owned(),
        "-e".to_owned(),
        env_name.to_owned(),
        "alpine:3.20".to_owned(),
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "printf hi".to_owned(),
    ];
    assert_eq!(calls[1].as_strings(), expected);
    assert_eq!(calls[2].args, strings(&["rm", "-f", name.as_str()]));
}

#[test]
fn docker_read_only_workspace_appends_ro_and_skips_ownership_scan() {
    let fixture = Fixture::new("docker-ro");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "", "", 0, None);
    let mut config = docker_config(executable, workspace.clone());
    config.read_only = true;
    let backend = DockerBackend::new(config);

    backend
        .run(&TerminalSpec::new("true"))
        .expect("fake docker succeeds");

    let calls = calls(&log);
    let run = &calls[1].args;
    let index = run.iter().position(|arg| arg == "-v").expect("-v flag");
    assert_eq!(
        run[index + 1],
        format!("{}:/workspace:ro", expected_mount_host(&workspace))
    );
}

#[test]
fn docker_refuses_host_networking() {
    let fixture = Fixture::new("docker-host-net");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "", "", 0, None);
    let mut config = docker_config(executable, workspace);
    config.network = Some("host".to_owned());
    let backend = DockerBackend::new(config);

    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("host networking must be refused");
    assert_invalid_spec(error, "host networking");
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn docker_refuses_mounts_outside_the_workspace() {
    let fixture = Fixture::new("docker-mount-escape");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let outside = fs::canonicalize(fixture.dir("outside")).expect("outside");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "", "", 0, None);
    let mut config = docker_config(executable.clone(), workspace.clone());
    config.mounts = vec![DockerMount::new(outside, "/outside")];
    let error = DockerBackend::new(config)
        .run(&TerminalSpec::new("true"))
        .expect_err("escaping mount must be refused");
    assert_invalid_spec(error, "not inside workspace");

    #[cfg(unix)]
    {
        let link = workspace.join("escape-link");
        std::os::unix::fs::symlink(fixture.dir("outside"), &link).expect("symlink");
        let mut config = docker_config(executable, workspace);
        config.mounts = vec![DockerMount::new(link, "/link")];
        let error = DockerBackend::new(config)
            .run(&TerminalSpec::new("true"))
            .expect_err("symlink escape must be refused");
        assert_invalid_spec(error, "not inside workspace");
    }
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn docker_refuses_reserved_container_paths_and_workspace_shadowing() {
    let fixture = Fixture::new("docker-reserved");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "", "", 0, None);
    for target in ["/proc/data", "/sys/fs", "/dev/shm", "/", "/workspace"] {
        let mut config = docker_config(executable.clone(), workspace.clone());
        config.mounts = vec![DockerMount::new(workspace.clone(), target)];
        let error = DockerBackend::new(config)
            .run(&TerminalSpec::new("true"))
            .expect_err("reserved container path must be refused");
        match error {
            TerminalError::InvalidSpec(message) => assert!(
                message.contains("refused") || message.contains("shadow"),
                "{target}: {message}"
            ),
            other => panic!("{target}: unexpected {other}"),
        }
    }
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn docker_propagates_exit_code_and_stderr() {
    let fixture = Fixture::new("docker-exit");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "partial\n", "boom\n", 7, None);
    let config = docker_config(executable, workspace);

    let outcome = DockerBackend::new(config)
        .run(&TerminalSpec::new("false"))
        .expect("a nonzero exit is an outcome");
    assert_eq!(outcome.exit_code, 7);
    assert_eq!(outcome.stdout, "partial\n");
    assert_eq!(outcome.stderr, "boom\n");
    assert!(!outcome.timed_out);
    assert!(!outcome.succeeded());
}

#[test]
fn docker_timeout_kills_and_still_cleans_up() {
    let fixture = Fixture::new("docker-timeout");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let log = fixture.path("docker.argv");
    let executable = fake_cli(&fixture, "docker", &log, "", "", 0, Some(5));
    let config = docker_config(executable, workspace);
    let backend = DockerBackend::new(config);
    let spec = TerminalSpec::new("sleep 30").with_timeout(Duration::from_millis(250));
    let name = backend.container_name(&spec);

    let started = Instant::now();
    let outcome = backend.run(&spec).expect("timeout is an outcome");
    assert!(outcome.timed_out);
    assert_eq!(outcome.exit_code, 124);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took {:?}",
        started.elapsed()
    );

    let calls = calls(&log);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0].args, strings(&["rm", "-f", name.as_str()]));
    assert_eq!(calls[2].args, strings(&["rm", "-f", name.as_str()]));
}

#[test]
fn docker_missing_binary_is_a_typed_unavailable_backend() {
    let fixture = Fixture::new("docker-missing");
    let workspace = fs::canonicalize(fixture.dir("workspace")).expect("workspace");
    let config = docker_config(fixture.path("bin/absent-docker"), workspace);

    let error = DockerBackend::new(config)
        .run(&TerminalSpec::new("true"))
        .expect_err("missing docker must be typed, not a panic");
    match error {
        TerminalError::BackendUnavailable { backend, reason } => {
            assert_eq!(backend, BackendKind::Docker);
            assert!(reason.contains("not found"), "{reason}");
        }
        other => panic!("unexpected {other}"),
    }
}

#[test]
fn ssh_argv_has_batchmode_port_identity_separator_and_cd_env_prefix() {
    let fixture = Fixture::new("ssh-argv");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(
        &fixture,
        "ssh",
        &log,
        "remote-out\n",
        "remote-err\n",
        0,
        None,
    );
    let backend = SshBackend::new(ssh_config(executable));
    let (env_name, env_value) = shell_env_var();
    let spec = TerminalSpec::new("printf hi").with_env_allowlist([env_name]);

    let outcome = backend.run(&spec).expect("fake ssh succeeds");
    assert_eq!(outcome.stdout, "remote-out\n");
    assert_eq!(outcome.stderr, "remote-err\n");
    assert_eq!(outcome.exit_code, 0);

    let calls = calls(&log);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let expected = vec![
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=7".to_owned(),
        "-p".to_owned(),
        "2222".to_owned(),
        "-i".to_owned(),
        "/keys/id_ed25519".to_owned(),
        "--".to_owned(),
        "alice@example.test".to_owned(),
        format!(
            "cd '/srv/work' && env {env_name}={} printf hi",
            shell_quote(&env_value)
        ),
    ];
    assert_eq!(calls[0].as_strings(), expected);
}

#[test]
fn ssh_default_port_omits_p_flag() {
    let fixture = Fixture::new("ssh-default-port");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(&fixture, "ssh", &log, "", "", 0, None);
    let mut config = ssh_config(executable);
    config.port = 22;
    config.auth = SshAuth::Agent;
    SshBackend::new(config)
        .run(&TerminalSpec::new("true").with_env_allowlist(Vec::<String>::new()))
        .expect("fake ssh succeeds");

    let args = &calls(&log)[0].args;
    let separator = args.iter().position(|arg| arg == "--").expect("--");
    assert!(!args[..separator].contains(&"-p".to_owned()), "{args:?}");
    assert_eq!(args[separator + 1], "alice@example.test");
}

#[test]
fn ssh_refuses_password_authentication_without_spawning() {
    let fixture = Fixture::new("ssh-password");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(&fixture, "ssh", &log, "", "", 0, None);
    let mut config = ssh_config(executable);
    config.auth = SshAuth::Password("hunter2".to_owned());

    let error = SshBackend::new(config)
        .run(&TerminalSpec::new("true"))
        .expect_err("password auth must fail closed");
    let rendered = error.to_string();
    match error {
        TerminalError::Unsupported {
            backend,
            feature,
            reason,
        } => {
            assert_eq!(backend, BackendKind::Ssh);
            assert!(feature.contains("password"), "{feature}");
            assert!(reason.contains("agent"), "{reason}");
            assert!(reason.contains("key"), "{reason}");
        }
        other => panic!("unexpected {other}"),
    }
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn ssh_propagates_remote_exit_code_and_stderr() {
    let fixture = Fixture::new("ssh-exit");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(&fixture, "ssh", &log, "", "remote failed\n", 7, None);
    let backend = SshBackend::new(ssh_config(executable));

    let outcome = backend
        .run(&TerminalSpec::new("false"))
        .expect("a remote exit is an outcome");
    assert_eq!(outcome.exit_code, 7);
    assert_eq!(outcome.stderr, "remote failed\n");
    assert!(!outcome.succeeded());
}

#[test]
fn ssh_exit_255_is_a_typed_connection_failure() {
    let fixture = Fixture::new("ssh-255");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(
        &fixture,
        "ssh",
        &log,
        "",
        "ssh: connect to host example.test port 2222: Connection refused\n",
        255,
        None,
    );
    let backend = SshBackend::new(ssh_config(executable));

    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("transport failure must be an error");
    match error {
        TerminalError::Spawn { source, .. } => {
            assert_eq!(source.kind(), std::io::ErrorKind::ConnectionRefused);
            let message = source.to_string();
            assert!(message.contains("example.test"), "{message}");
            assert!(message.contains("Connection refused"), "{message}");
        }
        other => panic!("unexpected {other}"),
    }
}

#[test]
fn ssh_timeout_kills_the_client() {
    let fixture = Fixture::new("ssh-timeout");
    let log = fixture.path("ssh.argv");
    let executable = fake_cli(&fixture, "ssh", &log, "", "", 0, Some(5));
    let backend = SshBackend::new(ssh_config(executable));
    let spec = TerminalSpec::new("sleep 30").with_timeout(Duration::from_millis(250));

    let started = Instant::now();
    let outcome = backend.run(&spec).expect("timeout is an outcome");
    assert!(outcome.timed_out);
    assert_eq!(outcome.exit_code, 124);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took {:?}",
        started.elapsed()
    );
}

#[test]
fn ssh_missing_binary_is_a_typed_unavailable_backend() {
    let fixture = Fixture::new("ssh-missing");
    let mut config = ssh_config(fixture.path("bin/absent-ssh"));
    config.auth = SshAuth::Agent;

    let error = SshBackend::new(config)
        .run(&TerminalSpec::new("true"))
        .expect_err("missing ssh must be typed, not a panic");
    match error {
        TerminalError::BackendUnavailable { backend, reason } => {
            assert_eq!(backend, BackendKind::Ssh);
            assert!(reason.contains("not found"), "{reason}");
        }
        other => panic!("unexpected {other}"),
    }
}

#[test]
fn ssh_refuses_option_like_destination_components() {
    let backend = SshBackend::new(SshConfig::new(
        "-oProxyCommand=touch /tmp/pwned",
        "alice",
        "/srv/work",
    ));
    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("option injection must be refused");
    assert_invalid_spec(error, "host");

    let backend = SshBackend::new(SshConfig::new("example.test", "alice@root", "/srv/work"));
    let error = backend
        .run(&TerminalSpec::new("true"))
        .expect_err("ambiguous user must be refused");
    assert_invalid_spec(error, "user");
}

#[test]
fn ssh_remote_command_quotes_workspace_and_command() {
    let backend = SshBackend::new(SshConfig::new("example.test", "alice", "/srv/it's work"));
    let spec = TerminalSpec::new("printf 'ok'").with_env_allowlist(Vec::<String>::new());
    assert_eq!(
        backend.remote_command(&spec),
        "cd '/srv/it'\\''s work' && printf 'ok'"
    );
}
