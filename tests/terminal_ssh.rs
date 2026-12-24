//! SSH backend witnesses: host configuration, key/agent auth, workspace sync and reconnect.
//!
//! No network: every test writes a fake `ssh` executable that records its argv and, for the sync
//! tests, executes the remote command with the host shell; the backend only ever sees that
//! executable, so the assertions are about the exact argv, environment and bytes it produces.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use hermes_agent_rs::terminal::ssh::{
    SshAuth, SshBackend, SshConfig, SshSyncTransport, SshWorkspaceSync,
};
use hermes_agent_rs::terminal::{
    BackendKind, SyncTransport, TerminalBackend, TerminalError, TerminalSpec,
};
use hermes_agent_rs::terminal::{FileSync, Mapping};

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

#[cfg(unix)]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    let mut permissions = fs::metadata(path).expect("fake metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("fake executable");
}

#[cfg(unix)]
fn fake_script(fixture: &Fixture, name: &str, script: &str) -> PathBuf {
    let path = fixture.file(&format!("bin/{name}"), script);
    make_executable(&path);
    path
}

/// Windows cannot execute shebang scripts directly; a `.cmd` launcher runs the generated
/// PowerShell script, which receives the same arguments through `%*`.
#[cfg(windows)]
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(windows)]
fn windows_launcher(fixture: &Fixture, name: &str, powershell: &str) -> PathBuf {
    fixture.file(&format!("bin/{name}.ps1"), powershell);
    // `SshBackend::run_raw` deliberately forwards no environment to the client; seed the OS root
    // so cmd.exe can resolve and start the Windows PowerShell host.
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let batch = format!(
        "@echo off\r\n\
         set \"SystemRoot={system_root}\"\r\n\
         \"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%~dp0{name}.ps1\" %*\r\n\
         exit /b %ERRORLEVEL%\r\n"
    );
    fixture.file(&format!("bin/{name}.cmd"), &batch)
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
    #[cfg(unix)]
    {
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
    #[cfg(windows)]
    {
        let log_ps = ps_quote(&log.to_string_lossy());
        let stdout_ps = ps_quote(&stdout_path.to_string_lossy());
        let stderr_ps = ps_quote(&stderr_path.to_string_lossy());
        let script = format!(
            "$utf8 = New-Object System.Text.UTF8Encoding($false)\r\n\
             function Append-Line([string]$text) {{ [System.IO.File]::AppendAllText({log}, $text + \"`n\", $utf8) }}\r\n\
             Append-Line '@@CALL'\r\n\
             $dash = [Array]::IndexOf($args, '--')\r\n\
             if ($dash -ge 0 -and $args.Length -gt ($dash + 2)) {{\r\n\
               for ($i = 0; $i -le ($dash + 1); $i++) {{ Append-Line $args[$i] }}\r\n\
               Append-Line (($args[($dash + 2)..($args.Length - 1)]) -join ' ')\r\n\
             }} else {{ foreach ($arg in $args) {{ Append-Line $arg }} }}\r\n\
             [Console]::Out.Write([System.IO.File]::ReadAllText({stdout}))\r\n\
             [Console]::Out.Flush()\r\n\
             [Console]::Error.Write([System.IO.File]::ReadAllText({stderr}))\r\n\
             [Console]::Error.Flush()\r\n\
             exit {exit_code}\r\n",
            log = log_ps,
            stdout = stdout_ps,
            stderr = stderr_ps,
        );
        windows_launcher(fixture, name, &script)
    }
}

/// A fake ssh that records argv and runs the remote command (its last argv element) through the
/// local shell. The test's remote root is a local fixture directory, so the workspace sync
/// transport exercises its real commands and byte flow.
///
/// Windows has no POSIX shell, so the launcher emulates the remote shell for the fixed sync
/// protocol: POSIX paths under `/srv/work` map onto `remote_root` and the list/read/write/remove
/// commands operate on that fixture directory.
fn fake_ssh_executor(fixture: &Fixture, log: &Path, remote_root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        let _ = remote_root;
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
    #[cfg(windows)]
    {
        let template = r#"$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::AppendAllText(__LOG__, "@@CALL`n", $utf8)
function Append-Line([string]$text) { [System.IO.File]::AppendAllText(__LOG__, $text + "`n", $utf8) }
$dash = [Array]::IndexOf($args, '--')
if ($dash -ge 0 -and $args.Length -gt ($dash + 2)) {
  for ($i = 0; $i -le ($dash + 1); $i++) { Append-Line $args[$i] }
  $cmd = ($args[($dash + 2)..($args.Length - 1)]) -join ' '
} else {
  foreach ($arg in $args) { Append-Line $arg }
  $cmd = $args[$args.Length - 1]
}
$remotePrefix = '/srv/work'
$localRoot = __ROOT__
function Convert-Remote([string]$p) {
  if ($p -eq $remotePrefix) { return $localRoot }
  if ($p.StartsWith($remotePrefix + '/')) {
    $relative = $p.Substring($remotePrefix.Length + 1).Replace('/', '\')
    return (Join-Path $localRoot $relative)
  }
  if ($p -match '^[A-Za-z]:') { return $p }
  return $p
}
if ($cmd -match '^if \[ -d ') {
  if (Test-Path -LiteralPath $localRoot -PathType Container) {
    $epoch = [DateTime]::new(1970, 1, 1, 0, 0, 0, [DateTimeKind]::Utc)
    $rootFull = (Get-Item -LiteralPath $localRoot).FullName.TrimEnd('\')
    $files = Get-ChildItem -LiteralPath $localRoot -Recurse -Force -File | Sort-Object FullName
    $output = New-Object System.Text.StringBuilder
    foreach ($file in $files) {
      $relative = $file.FullName.Substring($rootFull.Length).TrimStart('\').Replace('\', '/')
      $size = $file.Length
      $modified = [int64][Math]::Floor(($file.LastWriteTimeUtc - $epoch).TotalSeconds)
      $digest = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
      [void]$output.AppendLine("$size`t$modified`t$digest`t$relative")
    }
    [Console]::Out.Write($output.ToString())
    [Console]::Out.Flush()
  }
  exit 0
} elseif ($cmd -match "^base64 < '([^']*)'$") {
  $path = Convert-Remote $Matches[1]
  $bytes = [System.IO.File]::ReadAllBytes($path)
  [Console]::Out.Write([Convert]::ToBase64String($bytes))
  [Console]::Out.Flush()
  exit 0
} elseif ($cmd -match "^mkdir -p '([^']*)' && base64 -d > '([^']*)' && mv -f '([^']*)' '([^']*)'$") {
  $parent = Convert-Remote $Matches[1]
  $tmp = Convert-Remote $Matches[2]
  $target = Convert-Remote $Matches[4]
  $text = [Console]::In.ReadToEnd()
  $bytes = [Convert]::FromBase64String($text)
  New-Item -ItemType Directory -Force -Path $parent | Out-Null
  [System.IO.File]::WriteAllBytes($tmp, $bytes)
  Move-Item -LiteralPath $tmp -Destination $target -Force
  exit 0
} elseif ($cmd -match "^rm -f '([^']*)'$") {
  $path = Convert-Remote $Matches[1]
  if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
  exit 0
}
[Console]::Error.WriteLine("fake ssh cannot execute: $cmd")
[Console]::Error.Flush()
exit 127
"#;
        let script = template
            .replace("__LOG__", &ps_quote(&log.to_string_lossy()))
            .replace("__ROOT__", &ps_quote(&remote_root.to_string_lossy()));
        windows_launcher(fixture, "ssh", &script)
    }
}

/// A fake ssh for ControlMaster lifecycle tests. `-O check` succeeds; the first non-control
/// invocation fails with a connection error unless `state/fail-first` is absent; subsequent
/// invocations succeed.
fn fake_ssh_control(fixture: &Fixture, log: &Path, state: &Path) -> PathBuf {
    #[cfg(unix)]
    {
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
    #[cfg(windows)]
    {
        let log_ps = ps_quote(&log.to_string_lossy());
        let counter_ps = ps_quote(&state.join("count").to_string_lossy());
        let fail_ps = ps_quote(&state.join("fail-first").to_string_lossy());
        let script = format!(
            "$utf8 = New-Object System.Text.UTF8Encoding($false)\r\n\
             function Append-Line([string]$text) {{ [System.IO.File]::AppendAllText({log}, $text + \"`n\", $utf8) }}\r\n\
             Append-Line '@@CALL'\r\n\
             $dash = [Array]::IndexOf($args, '--')\r\n\
             if ($dash -ge 0 -and $args.Length -gt ($dash + 2)) {{\r\n\
               for ($i = 0; $i -le ($dash + 1); $i++) {{ Append-Line $args[$i] }}\r\n\
               Append-Line (($args[($dash + 2)..($args.Length - 1)]) -join ' ')\r\n\
             }} else {{ foreach ($arg in $args) {{ Append-Line $arg }} }}\r\n\
             if ($args.Length -ge 1 -and $args[0] -ceq '-O') {{ exit 0 }}\r\n\
             $n = 0\r\n\
             if ([System.IO.File]::Exists({counter})) {{\r\n\
               $text = [System.IO.File]::ReadAllText({counter}).Trim()\r\n\
               if ($text.Length -gt 0) {{ $n = [int]$text }}\r\n\
             }}\r\n\
             $n = $n + 1\r\n\
             [System.IO.File]::WriteAllText({counter}, \"$n\", $utf8)\r\n\
             if ([System.IO.File]::Exists({fail}) -and $n -lt 2) {{\r\n\
               [Console]::Error.WriteLine('ssh: connect to host example.test port 2222: Connection refused')\r\n\
               [Console]::Error.Flush()\r\n\
               exit 255\r\n\
             }}\r\n\
             [Console]::Out.WriteLine('SSH connection established')\r\n\
             [Console]::Out.Flush()\r\n\
             exit 0\r\n",
            log = log_ps,
            counter = counter_ps,
            fail = fail_ps,
        );
        windows_launcher(fixture, "ssh", &script)
    }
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
    let remote_root = fixture.dir("remote");
    let remote_root_text = if cfg!(windows) {
        "/srv/work".to_owned()
    } else {
        remote_root.to_string_lossy().into_owned()
    };
    let executable = fake_ssh_executor(&fixture, &log, &remote_root);
    let local = fixture.file("local/a.txt", "alpha");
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
    let executable = fake_ssh(&fixture, "ssh", &log, "", "", 0);
    let mut transport = SshSyncTransport::new(SshBackend::new(ssh_config(executable)), "/srv/work")
        .expect("transport");
    assert_eq!(transport.remote_root(), "/srv/work");

    let error = transport
        .write("/other/escape.txt", b"nope")
        .expect_err("path outside remote root must be refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(calls(&log).is_empty(), "no process may start");
}

#[test]
fn ssh_sync_transport_drives_the_remote_protocol_through_ssh_argv() {
    let digest = "0123456789abcdef".repeat(4);
    let fixture = Fixture::new("ssh-sync-list");
    let log = fixture.path("ssh.argv");
    let listing = format!("5\t1700000000\t{digest}\ttop.txt\n");
    let executable = fake_ssh(&fixture, "ssh", &log, &listing, "", 0);
    let transport = SshSyncTransport::new(SshBackend::new(ssh_config(executable)), "/srv/work")
        .expect("transport");
    let files = transport.list().expect("list over ssh");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "/srv/work/top.txt");
    assert_eq!(files[0].size, 5);
    assert_eq!(
        files[0].modified,
        Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
    );
    assert_eq!(files[0].digest.as_deref(), Some(digest.as_str()));
    let list_args = calls(&log).remove(0).args;
    let list_command = list_args.last().expect("list remote command");
    assert!(list_command.contains("find . -type f"), "{list_command}");
    assert!(list_command.contains("'/srv/work'"), "{list_command}");

    let fixture = Fixture::new("ssh-sync-read");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh(&fixture, "ssh", &log, "YWxwaGE=\n", "", 0);
    let transport = SshSyncTransport::new(SshBackend::new(ssh_config(executable)), "/srv/work")
        .expect("transport");
    assert_eq!(
        transport.read("/srv/work/a.txt").expect("read over ssh"),
        b"alpha"
    );
    let read_args = calls(&log).remove(0).args;
    assert_eq!(
        read_args.last().map(String::as_str),
        Some("base64 < '/srv/work/a.txt'")
    );

    let fixture = Fixture::new("ssh-sync-write");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh(&fixture, "ssh", &log, "", "", 0);
    let mut transport = SshSyncTransport::new(SshBackend::new(ssh_config(executable)), "/srv/work")
        .expect("transport");
    transport
        .write("/srv/work/nested/a.txt", b"beta")
        .expect("write over ssh");
    let write_args = calls(&log).remove(0).args;
    assert_eq!(
        write_args.last().map(String::as_str),
        Some(
            "mkdir -p '/srv/work/nested' && base64 -d > '/srv/work/nested/a.txt.hermes-sync.tmp' && mv -f '/srv/work/nested/a.txt.hermes-sync.tmp' '/srv/work/nested/a.txt'"
        )
    );

    let fixture = Fixture::new("ssh-sync-remove");
    let log = fixture.path("ssh.argv");
    let executable = fake_ssh(&fixture, "ssh", &log, "", "", 0);
    let mut transport = SshSyncTransport::new(SshBackend::new(ssh_config(executable)), "/srv/work")
        .expect("transport");
    transport
        .remove("/srv/work/a.txt")
        .expect("remove over ssh");
    let remove_args = calls(&log).remove(0).args;
    assert_eq!(
        remove_args.last().map(String::as_str),
        Some("rm -f '/srv/work/a.txt'")
    );
}

#[test]
fn ssh_workspace_sync_maps_local_tree_under_remote_root() {
    let fixture = Fixture::new("ssh-workspace-sync");
    let log = fixture.path("ssh.argv");
    let local_root = fixture.dir("local");
    fs::create_dir_all(local_root.join("nested")).expect("nested");
    fs::write(local_root.join("top.txt"), "top").expect("top");
    fs::write(local_root.join("nested/child.txt"), "child").expect("child");
    let remote_root = fixture.dir("remote");
    // The remote side is always POSIX, including when the test host is Windows.
    let remote_root_text = if cfg!(windows) {
        "/srv/work".to_owned()
    } else {
        remote_root.to_string_lossy().into_owned()
    };
    let executable = fake_ssh_executor(&fixture, &log, &remote_root);

    let mut sync = SshWorkspaceSync::new(
        SshBackend::new(ssh_config(executable)),
        &local_root,
        remote_root_text.clone(),
    )
    .expect("workspace sync");

    let mut mapped: Vec<&str> = sync
        .mappings()
        .iter()
        .map(|mapping| mapping.remote.as_str())
        .collect();
    mapped.sort();
    let mut expected = vec![
        format!("{remote_root_text}/nested/child.txt"),
        format!("{remote_root_text}/top.txt"),
    ];
    expected.sort();
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(mapped, expected);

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

#[cfg(unix)]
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

#[cfg(unix)]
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
