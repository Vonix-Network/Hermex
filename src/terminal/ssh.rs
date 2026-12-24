//! SSH terminal backend: one `ssh` client process per command.
//!
//! The invocation is built only from validated fields, with
//! `-o BatchMode=yes -o ConnectTimeout=N` so the client can never stop for a password prompt or a
//! dead peer. Agent and key-file authentication are the only supported modes: a
//! [`SshAuth::Password`] requirement is refused before any process is started, and no password is
//! ever placed on the command line.
//!
//! The remote command is `cd '<workspace>' && env NAME='value' ... <command>`: the workspace is
//! shell-quoted, the environment prefix carries only names the spec allowlists and this process
//! actually defines, and the whole string is one argument after `-- user@host`. The client's own
//! environment carries only `PATH`, `HOME`, the agent socket when that auth mode is selected and
//! the allowlisted names; values are never formatted into client argv.
//!
//! Exit codes are propagated faithfully. SSH reserves 255 for its own transport failures, so a 255
//! becomes a typed error (distinct from a remote command exiting nonzero, which is an outcome).

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::docker::{
    allowlisted_environment, client_path, run_command, validate_common_spec, MAX_POLL, MAX_TIMEOUT,
    MIN_POLL,
};
use super::local::{drain_readers, map_status, terminate_group};
use super::streams::{lock_mutex, spawn_reader, BoundedCapture, StreamStats};
use super::sync::{FileSync, Mapping, RemoteFile, SyncError, SyncReport, SyncTransport};
use super::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};

/// How the SSH client authenticates.
#[derive(Clone, PartialEq, Eq)]
pub enum SshAuth {
    /// Use `ssh-agent` (requires `SSH_AUTH_SOCK` in the gateway environment).
    Agent,
    /// Use one private-key file (`-i <path>`).
    Key(PathBuf),
    /// Refused before spawn: this backend never supplies passwords or runs `sshpass`.
    Password(String),
}

impl fmt::Debug for SshAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent => f.write_str("Agent"),
            Self::Key(path) => f.debug_tuple("Key").field(path).finish(),
            Self::Password(_) => f.write_str("Password([REDACTED])"),
        }
    }
}

/// SSH backend configuration. Build it directly for embedded use, or with
/// [`SshConfig::from_env`] for the `BackendKind::Ssh` wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfig {
    /// SSH CLI executable (bare name resolves through the process PATH).
    pub executable: PathBuf,
    pub host: String,
    pub user: String,
    /// Destination port; `22` omits `-p`.
    pub port: u16,
    /// Remote directory the command `cd`s into.
    pub workspace: String,
    /// Passed as `-o ConnectTimeout=<seconds>`; must be at least one second.
    pub connect_timeout: Duration,
    pub auth: SshAuth,
}

impl SshConfig {
    pub fn new(
        host: impl Into<String>,
        user: impl Into<String>,
        workspace: impl Into<String>,
    ) -> Self {
        Self {
            executable: PathBuf::from("ssh"),
            host: host.into(),
            user: user.into(),
            port: 22,
            workspace: workspace.into(),
            connect_timeout: Duration::from_secs(10),
            auth: SshAuth::Agent,
        }
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_identity(mut self, path: impl Into<PathBuf>) -> Self {
        self.auth = SshAuth::Key(path.into());
        self
    }

    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.auth = SshAuth::Password(password.into());
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Configuration from the gateway environment.
    ///
    /// The terminal tool's `TERMINAL_SSH_*` host configuration takes precedence over the older
    /// `HERMES_SSH_*` names. Required: host, user, workspace. Optional: executable, port, key
    /// (`TERMINAL_SSH_KEY` / `HERMES_SSH_IDENTITY`), workspace, connect timeout, and the legacy
    /// `HERMES_SSH_PASSWORD` (accepted here but refused by `run`).
    pub fn from_env() -> Result<Self, String> {
        let host = required_env_any(&["TERMINAL_SSH_HOST", "HERMES_SSH_HOST"])?;
        let user = required_env_any(&["TERMINAL_SSH_USER", "HERMES_SSH_USER"])?;
        let workspace = required_env_any(&["TERMINAL_SSH_WORKSPACE", "HERMES_SSH_WORKSPACE"])?;
        let mut config = Self::new(host, user, workspace);
        if let Some(value) = nonempty_env("HERMES_SSH_EXECUTABLE") {
            config.executable = PathBuf::from(value);
        }
        if let Some(value) = nonempty_env_any(&["TERMINAL_SSH_PORT", "HERMES_SSH_PORT"]) {
            config.port = value
                .parse()
                .map_err(|_| format!("TERMINAL_SSH_PORT {value:?} is not a port number"))?;
        }
        if let Some(value) = nonempty_env_any(&["TERMINAL_SSH_KEY", "HERMES_SSH_IDENTITY"]) {
            config.auth = SshAuth::Key(PathBuf::from(value));
        }
        if let Some(value) = nonempty_env("HERMES_SSH_PASSWORD") {
            config.auth = SshAuth::Password(value);
        }
        if let Some(value) =
            nonempty_env_any(&["TERMINAL_SSH_CONNECT_TIMEOUT", "HERMES_SSH_CONNECT_TIMEOUT"])
        {
            let seconds = value.parse::<u64>().map_err(|_| {
                format!("TERMINAL_SSH_CONNECT_TIMEOUT {value:?} is not a number of seconds")
            })?;
            config.connect_timeout = Duration::from_secs(seconds);
        }
        Ok(config)
    }
}

/// SSH environment knobs parsed from `terminal_backends.backends._build_ssh_env` (v1.0.5).
/// Separate from [`SshConfig`] so existing direct config literals stay source compatible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshEnvironmentOptions {
    pub host: String,
    pub user: String,
    pub allow_empty_user: bool,
    pub sync_files: bool,
    pub passthrough_env: bool,
}

impl Default for SshEnvironmentOptions {
    fn default() -> Self {
        Self {
            host: String::new(),
            user: String::new(),
            allow_empty_user: false,
            sync_files: true,
            passthrough_env: true,
        }
    }
}

impl SshEnvironmentOptions {
    /// Parse a JSON SSH backend block; absent boolean keys keep the oracle defaults.
    pub fn from_json(config: &serde_json::Value) -> Self {
        let string = |key: &str| {
            config
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let boolean = |key: &str, default: bool| {
            config
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        let host = {
            let value = string("host");
            if value.trim().is_empty() {
                string("ssh_host")
            } else {
                value
            }
        };
        let user = {
            let value = string("user");
            if value.trim().is_empty() {
                string("ssh_user")
            } else {
                value
            }
        };
        Self {
            host,
            user,
            allow_empty_user: boolean("allow_empty_user", false),
            sync_files: boolean("sync_files", true),
            passthrough_env: boolean("passthrough_env", true),
        }
    }

    /// Oracle gate: SSH requires a host and either a user or `allow_empty_user`.
    pub fn validate(&self) -> Result<(), String> {
        if self.host.trim().is_empty() {
            return Err(
                "SSH environment requires ssh_host and ssh_user to be configured".to_owned(),
            );
        }
        if self.user.trim().is_empty() && !self.allow_empty_user {
            return Err(
                "SSH environment requires ssh_host and ssh_user to be configured".to_owned(),
            );
        }
        Ok(())
    }
}

/// A private ControlMaster socket directory for one SSH configuration.
///
/// Shared by every command for the same destination so TCP and authentication setup happen once;
/// `ssh -O check` / `ssh -O exit` manage the master without touching the remote host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshControlMaster {
    control_dir: PathBuf,
    control_socket: PathBuf,
}

impl SshControlMaster {
    pub fn control_dir(&self) -> &Path {
        &self.control_dir
    }

    pub fn socket_path(&self) -> &Path {
        &self.control_socket
    }
}

/// SSH terminal backend. Every `run` is an independent client process; with a control master
/// configured, commands share one persistent connection and can inspect or close it explicitly.
#[derive(Debug, Clone)]
pub struct SshBackend {
    config: SshConfig,
    multiplex: Option<SshControlMaster>,
}

impl SshBackend {
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            multiplex: None,
        }
    }

    pub fn from_env() -> Result<Self, String> {
        let config = SshConfig::from_env()?;
        let mut backend = Self::new(config);
        #[cfg(unix)]
        if ssh_persistent_enabled() {
            if let Ok(control_dir) = prepare_control_dir(&default_control_dir()) {
                let control_socket =
                    control_dir.join(format!("{}.sock", control_socket_id(&backend.config)));
                backend.multiplex = Some(SshControlMaster {
                    control_dir,
                    control_socket,
                });
            }
        }
        Ok(backend)
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    /// Enable a private ControlMaster under `control_dir` (created 0700 when absent).
    pub fn with_control_master(
        mut self,
        control_dir: impl AsRef<Path>,
    ) -> Result<Self, TerminalError> {
        let control_dir = prepare_control_dir(control_dir.as_ref())?;
        let control_socket = control_dir.join(format!("{}.sock", control_socket_id(&self.config)));
        self.multiplex = Some(SshControlMaster {
            control_dir,
            control_socket,
        });
        Ok(self)
    }

    pub fn control_socket(&self) -> Option<&Path> {
        self.multiplex
            .as_ref()
            .map(|master| master.control_socket.as_path())
    }

    pub fn control_master(&self) -> Option<&SshControlMaster> {
        self.multiplex.as_ref()
    }

    /// `ssh` argv for one command (the program itself is not included).
    pub fn argv(&self, spec: &TerminalSpec) -> Result<Vec<String>, TerminalError> {
        self.ssh_argv_for_remote(self.remote_command(spec))
    }

    /// `ssh` argv carrying a raw remote command, without the workspace `cd` or env prefix.
    fn ssh_argv_for_remote(&self, remote_command: String) -> Result<Vec<String>, TerminalError> {
        let mut argv = Vec::new();
        if let Some(master) = &self.multiplex {
            argv.push("-o".to_owned());
            argv.push(format!("ControlPath={}", master.control_socket.display()));
            argv.push("-o".to_owned());
            argv.push("ControlMaster=auto".to_owned());
            argv.push("-o".to_owned());
            argv.push("ControlPersist=300".to_owned());
        }
        argv.push("-o".to_owned());
        argv.push("BatchMode=yes".to_owned());
        if self.multiplex.is_some() {
            argv.push("-o".to_owned());
            argv.push("StrictHostKeyChecking=accept-new".to_owned());
        }
        argv.push("-o".to_owned());
        argv.push(format!(
            "ConnectTimeout={}",
            self.config.connect_timeout.as_secs().max(1)
        ));
        if self.multiplex.is_some() {
            argv.push("-o".to_owned());
            argv.push("ServerAliveInterval=15".to_owned());
            argv.push("-o".to_owned());
            argv.push("ServerAliveCountMax=3".to_owned());
        }
        if self.config.port != 22 {
            argv.push("-p".to_owned());
            argv.push(self.config.port.to_string());
        }
        if let SshAuth::Key(path) = &self.config.auth {
            argv.push("-i".to_owned());
            argv.push(
                path.to_str()
                    .ok_or_else(|| {
                        TerminalError::InvalidSpec("ssh identity path is not UTF-8".to_owned())
                    })?
                    .to_owned(),
            );
        }
        // End option parsing before the destination so neither a host nor a remote command can be
        // mistaken for an ssh option.
        argv.push("--".to_owned());
        argv.push(format!("{}@{}", self.config.user, self.config.host));
        argv.push(remote_command);
        Ok(argv)
    }

    /// Remote shell command: `cd <workspace> && env <allowlisted assignments> <command>`.
    pub fn remote_command(&self, spec: &TerminalSpec) -> String {
        let mut assignments = String::new();
        for (name, value) in allowlisted_environment(spec) {
            let Ok(value) = value.into_string() else {
                // A non-UTF-8 value cannot be placed in a remote shell string safely.
                continue;
            };
            assignments.push_str(&format!("{}={} ", name, shell_quote(&value)));
        }
        let env_prefix = if assignments.is_empty() {
            String::new()
        } else {
            format!("env {assignments}")
        };
        format!(
            "cd {} && {env_prefix}{}",
            shell_quote(&self.config.workspace),
            spec.command
        )
    }

    fn validate_endpoint(&self) -> Result<(), TerminalError> {
        validate_peer(&self.config.host, "host")?;
        validate_peer(&self.config.user, "user")?;
        if self.config.user.contains('@') || self.config.user.contains(':') {
            return Err(TerminalError::InvalidSpec(format!(
                "ssh user {:?} must not contain '@' or ':'",
                self.config.user
            )));
        }
        if self.config.workspace.trim().is_empty()
            || self.config.workspace.chars().any(char::is_control)
        {
            return Err(TerminalError::InvalidSpec(
                "ssh workspace must be a non-empty path without control characters".to_owned(),
            ));
        }
        if self.config.port == 0 {
            return Err(TerminalError::InvalidSpec(
                "ssh port must be between 1 and 65535".to_owned(),
            ));
        }
        if self.config.connect_timeout.is_zero() || self.config.connect_timeout > MAX_TIMEOUT {
            return Err(TerminalError::InvalidSpec(format!(
                "ssh connect timeout must be between 1 and {} seconds",
                MAX_TIMEOUT.as_secs()
            )));
        }
        match &self.config.auth {
            SshAuth::Agent => {}
            SshAuth::Key(path) => {
                if path.as_os_str().is_empty() {
                    return Err(TerminalError::InvalidSpec(
                        "ssh identity path must not be empty".to_owned(),
                    ));
                }
                let text = path.to_string_lossy();
                if text.chars().any(char::is_control) {
                    return Err(TerminalError::InvalidSpec(
                        "ssh identity path contains control characters".to_owned(),
                    ));
                }
                if text.starts_with('-') {
                    return Err(TerminalError::InvalidSpec(
                        "ssh identity path must not start with '-' (it would be parsed as an ssh option)"
                            .to_owned(),
                    ));
                }
            }
            SshAuth::Password(_) => {
                return Err(TerminalError::Unsupported {
                    backend: BackendKind::Ssh,
                    feature: "password authentication",
                    reason: "the ssh backend uses agent or key-file authentication only; configure an identity file (`SshAuth::Key`) or ssh-agent, or install the key on the host host — passwords are never passed on the command line"
                        .to_owned(),
                })
            }
        }
        Ok(())
    }

    fn validate_config(&self, spec: &TerminalSpec) -> Result<(), TerminalError> {
        self.validate_endpoint()?;
        for name in &spec.env_allowlist {
            if !valid_env_name(name) {
                return Err(TerminalError::InvalidSpec(format!(
                    "ssh environment name {name:?} is not a shell identifier"
                )));
            }
        }
        Ok(())
    }

    fn client_command(&self, spec: &TerminalSpec) -> Command {
        let mut command = Command::new(&self.config.executable);
        command.env_clear().env("PATH", client_path());
        // The client, not the remote command, needs HOME for known_hosts/config and the agent
        // socket for agent auth. Neither is forwarded into the remote environment.
        if let Some(home) = env::var_os("HOME") {
            command.env("HOME", home);
        }
        if matches!(self.config.auth, SshAuth::Agent) {
            if let Some(socket) = env::var_os("SSH_AUTH_SOCK") {
                command.env("SSH_AUTH_SOCK", socket);
            }
        }
        for (name, value) in allowlisted_environment(spec) {
            command.env(name, value);
        }
        command
    }

    fn control_argv(&self, operation: &str) -> Result<Vec<String>, TerminalError> {
        self.validate_endpoint()?;
        let master = self.multiplex.as_ref().ok_or_else(|| {
            TerminalError::InvalidSpec(
                "ssh control commands require a control master; call with_control_master first"
                    .to_owned(),
            )
        })?;
        Ok(vec![
            "-O".to_owned(),
            operation.to_owned(),
            "-o".to_owned(),
            format!("ControlPath={}", master.control_socket.display()),
            "--".to_owned(),
            format!("{}@{}", self.config.user, self.config.host),
        ])
    }

    fn run_control(
        &self,
        operation: &str,
        timeout: Duration,
    ) -> Result<TerminalOutcome, TerminalError> {
        let argv = self.control_argv(operation)?;
        let spec = TerminalSpec::new(format!("ssh-control-{operation}")).with_timeout(timeout);
        let mut command = self.client_command(&spec);
        command.args(&argv);
        run_command(command, &spec, BackendKind::Ssh, &self.config.executable)
    }

    /// Ask the control master whether the multiplexed connection is live.
    pub fn is_connected(&self) -> Result<bool, TerminalError> {
        let outcome = self.run_control("check", Duration::from_secs(5))?;
        Ok(!outcome.timed_out && outcome.exit_code == 0)
    }

    /// Close the control master (if its socket exists) and remove the socket file.
    pub fn disconnect(&self) -> Result<(), TerminalError> {
        let Some(master) = &self.multiplex else {
            return Ok(());
        };
        if master.control_socket.exists() {
            let _ = self.run_control("exit", Duration::from_secs(5));
        }
        match fs::remove_file(&master.control_socket) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(TerminalError::Io(error)),
        }
        Ok(())
    }

    /// Drop any stale control master, then probe the destination with `echo`.
    ///
    /// Returns the probe outcome so callers can confirm a fresh connection; any ssh transport
    /// failure is returned as the usual typed error.
    pub fn reconnect(&self) -> Result<TerminalOutcome, TerminalError> {
        self.disconnect()?;
        let probe = TerminalSpec::new("echo 'SSH connection established'")
            .with_env_allowlist(Vec::<String>::new())
            .with_timeout(Duration::from_secs(15));
        self.run(&probe)
    }

    /// A sync transport rooted at an absolute remote POSIX directory.
    pub fn sync_transport(
        &self,
        remote_root: impl Into<String>,
    ) -> Result<SshSyncTransport, SyncError> {
        SshSyncTransport::new(self.clone(), remote_root)
    }

    /// Run one remote shell command without the workspace `cd` or env prefix; sync commands carry
    /// their own absolute paths. `stdin_data` is fed to the ssh client's stdin.
    fn run_raw(
        &self,
        remote_command: String,
        stdin_data: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<TerminalOutcome, TerminalError> {
        self.validate_endpoint()?;
        let spec = TerminalSpec::new("ssh-sync")
            .with_env_allowlist(Vec::<String>::new())
            .with_timeout(timeout);
        let argv = self.ssh_argv_for_remote(remote_command)?;
        let mut command = self.client_command(&spec);
        command.args(&argv);
        match stdin_data {
            None => run_command(command, &spec, BackendKind::Ssh, &self.config.executable),
            Some(bytes) => run_command_with_stdin(
                command,
                &spec,
                BackendKind::Ssh,
                &self.config.executable,
                bytes,
            ),
        }
    }

    fn classify_transport_failure(&self, outcome: &TerminalOutcome) -> TerminalError {
        let detail = if !outcome.stderr.trim().is_empty() {
            outcome.stderr.trim()
        } else {
            outcome.stdout.trim()
        };
        let detail = truncate(detail, 2000);
        let lower = detail.to_ascii_lowercase();
        let (kind, advice) = if lower.contains("permission denied")
            || lower.contains("publickey")
            || lower.contains("authentication")
            || lower.contains("too many authentication failures")
        {
            (
                io::ErrorKind::PermissionDenied,
                "verify the identity file or ssh-agent has a key the host accepts",
            )
        } else if lower.contains("host key verification failed")
            || lower.contains("remote host identification has changed")
            || lower.contains("host key")
        {
            (
                io::ErrorKind::InvalidData,
                "the host key changed or is not trusted; review known_hosts before retrying",
            )
        } else {
            (
                io::ErrorKind::ConnectionRefused,
                "verify the host is reachable, sshd is running on that port, and key or agent authentication is configured",
            )
        };
        let message = if kind == io::ErrorKind::PermissionDenied {
            format!(
                "ssh authentication to {}@{}:{} failed (exit 255): {detail}; {advice}",
                self.config.user, self.config.host, self.config.port
            )
        } else {
            format!(
                "ssh connection to {}@{}:{} failed (exit 255): {detail}; {advice}",
                self.config.user, self.config.host, self.config.port
            )
        };
        TerminalError::Spawn {
            shell: self.config.executable.clone(),
            source: io::Error::new(kind, message),
        }
    }
}

impl TerminalBackend for SshBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Ssh
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if spec.tty {
            return Err(TerminalError::Unsupported {
                backend: BackendKind::Ssh,
                feature: "tty",
                reason: "ssh pseudo-terminal allocation (-t) is not used by this backend; the command was not run with a pty"
                    .to_owned(),
            });
        }
        validate_common_spec(spec)?;
        self.validate_config(spec)?;
        let argv = self.argv(spec)?;

        let mut command = self.client_command(spec);
        command.args(&argv);

        let outcome = run_command(command, spec, BackendKind::Ssh, &self.config.executable)?;
        if !outcome.timed_out && outcome.exit_code == 255 {
            return Err(self.classify_transport_failure(&outcome));
        }
        Ok(outcome)
    }
}

fn run_command_with_stdin(
    mut command: Command,
    spec: &TerminalSpec,
    backend: BackendKind,
    executable: &Path,
    stdin_data: &[u8],
) -> Result<TerminalOutcome, TerminalError> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let started = Instant::now();
    let deadline = started + spec.timeout;
    let mut busy_attempts = 0;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(source)
                if source.kind() == io::ErrorKind::ExecutableFileBusy && busy_attempts < 20 =>
            {
                // A concurrently written/replaced executable (or a sibling test process holding
                // a writable descriptor across fork) yields ETXTBSY briefly. Retry instead of
                // surfacing a spurious transport failure.
                busy_attempts += 1;
                thread::sleep(Duration::from_millis(25));
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(TerminalError::BackendUnavailable {
                    backend,
                    reason: format!(
                        "{backend} executable {} was not found; install it and make it available on PATH",
                        executable.display()
                    ),
                })
            }
            Err(source) => {
                return Err(TerminalError::Spawn {
                    shell: executable.to_path_buf(),
                    source,
                })
            }
        }
    };
    let pid = child.id();
    let limit = spec.output_limit_bytes.max(1);
    let stdout = Arc::new(Mutex::new(BoundedCapture::new(limit)));
    let stderr = Arc::new(Mutex::new(BoundedCapture::new(limit)));

    let mut input = child.stdin.take();
    let bytes = stdin_data.to_vec();
    let writer = thread::spawn(move || {
        if let Some(mut stream) = input.take() {
            let _ = stream.write_all(&bytes);
        }
    });

    let mut readers = Vec::with_capacity(2);
    let reader_result = (|| -> io::Result<()> {
        if let Some(stream) = child.stdout.take() {
            readers.push(spawn_reader(
                stream,
                Arc::clone(&stdout),
                format!("hermes-terminal-{backend}-out-{pid}"),
            )?);
        }
        if let Some(stream) = child.stderr.take() {
            readers.push(spawn_reader(
                stream,
                Arc::clone(&stderr),
                format!("hermes-terminal-{backend}-err-{pid}"),
            )?);
        }
        Ok(())
    })();
    if let Err(error) = reader_result {
        terminate_group(pid);
        #[cfg(not(unix))]
        let _ = child.kill();
        let _ = child.wait();
        drain_readers(readers);
        let _ = writer.join();
        return Err(TerminalError::Io(error));
    }

    let mut pause = MIN_POLL;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                terminate_group(pid);
                #[cfg(not(unix))]
                let _ = child.kill();
                let _ = child.wait();
                drain_readers(readers);
                let _ = writer.join();
                return Err(TerminalError::Io(error));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            terminate_group(pid);
            #[cfg(not(unix))]
            let _ = child.kill();
            let status = child.wait().map_err(TerminalError::Io)?;
            break status;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(MAX_POLL);
    };

    let _ = writer.join();
    drain_readers(readers);
    let (exit_code, signal) = map_status(&status);
    let (stdout, stdout_stats) = capture_stream(&stdout);
    let (stderr, stderr_stats) = capture_stream(&stderr);

    Ok(TerminalOutcome {
        stdout,
        stderr,
        exit_code: if timed_out { 124 } else { exit_code },
        signal,
        timed_out,
        stdout_truncated: stdout_stats.truncated,
        stderr_truncated: stderr_stats.truncated,
        stdout_bytes: stdout_stats.total_bytes,
        stderr_bytes: stderr_stats.total_bytes,
        duration: started.elapsed(),
    })
}

fn capture_stream(capture: &Arc<Mutex<BoundedCapture>>) -> (String, StreamStats) {
    let capture = lock_mutex(capture);
    (capture.render(), capture.stats())
}

fn control_socket_id(config: &SshConfig) -> String {
    let destination = format!("{}@{}:{}", config.user, config.host, config.port);
    let digest: [u8; 32] = Sha256::digest(destination.as_bytes()).into();
    let mut id = String::with_capacity(16);
    for byte in &digest[..8] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

#[cfg(unix)]
fn default_control_dir() -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let uid = rustix::process::getuid().as_raw();
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(runtime);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && meta.uid() == uid {
                return path.join("hermex-ssh");
            }
        }
    }
    env::temp_dir().join(format!("hermex-ssh-{uid}"))
}

fn prepare_control_dir(dir: &Path) -> Result<PathBuf, TerminalError> {
    if dir.as_os_str().is_empty() {
        return Err(TerminalError::InvalidSpec(
            "ssh control directory must not be empty".to_owned(),
        ));
    }
    fs::create_dir_all(dir).map_err(TerminalError::Io)?;
    let meta = fs::symlink_metadata(dir).map_err(TerminalError::Io)?;
    if !meta.is_dir() {
        return Err(TerminalError::InvalidSpec(format!(
            "ssh control directory {} is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let uid = rustix::process::getuid().as_raw();
        if meta.uid() != uid {
            return Err(TerminalError::InvalidSpec(format!(
                "ssh control directory {} is owned by uid {} (expected {uid})",
                dir.display(),
                meta.uid()
            )));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            let mut permissions = meta.permissions();
            permissions.set_mode(0o700);
            fs::set_permissions(dir, permissions).map_err(TerminalError::Io)?;
        }
    }
    Ok(dir.to_path_buf())
}

/// File-sync transport that runs every operation over the ssh backend's remote shell.
#[derive(Debug, Clone)]
pub struct SshSyncTransport {
    backend: SshBackend,
    remote_root: String,
}

impl SshSyncTransport {
    pub fn new(backend: SshBackend, remote_root: impl Into<String>) -> Result<Self, SyncError> {
        let raw = remote_root.into();
        if raw.is_empty() || !raw.starts_with('/') {
            return Err(SyncError::InvalidMapping {
                mapping: raw,
                reason: "the remote sync root must be an absolute POSIX path".to_owned(),
            });
        }
        if raw.chars().any(char::is_control)
            || raw
                .split('/')
                .any(|component| component == ".." || component == ".")
        {
            return Err(SyncError::InvalidMapping {
                mapping: raw,
                reason: "the remote sync root contains an unsafe path component".to_owned(),
            });
        }
        let mut root = raw;
        while root.len() > 1 && root.ends_with('/') {
            root.pop();
        }
        Ok(Self {
            backend,
            remote_root: root,
        })
    }

    pub fn remote_root(&self) -> &str {
        &self.remote_root
    }

    pub fn backend(&self) -> &SshBackend {
        &self.backend
    }

    /// Validate and normalize one absolute remote path under the sync root.
    fn checked_remote(&self, remote: &str) -> io::Result<String> {
        if remote.is_empty() || !remote.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote paths are POSIX and absolute",
            ));
        }
        if remote.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote path contains a control character",
            ));
        }
        let mut parts = Vec::new();
        for component in remote.split('/') {
            match component {
                "" | "." => continue,
                ".." => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "remote path contains a traversal component",
                    ))
                }
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote path must name a file under the sync root",
            ));
        }
        let normalized = format!("/{}", parts.join("/"));
        if self.remote_root != "/" && !normalized.starts_with(&format!("{}/", self.remote_root)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "remote path {normalized} is outside the sync root {}",
                    self.remote_root
                ),
            ));
        }
        Ok(normalized)
    }

    fn join_remote(&self, relative: &str) -> String {
        if self.remote_root == "/" {
            format!("/{relative}")
        } else {
            format!("{}/{relative}", self.remote_root)
        }
    }

    fn run_sync(
        &self,
        command: String,
        stdin_data: Option<&[u8]>,
        timeout: Duration,
    ) -> io::Result<TerminalOutcome> {
        let outcome = self
            .backend
            .run_raw(command, stdin_data, timeout)
            .map_err(terminal_error_to_io)?;
        if outcome.timed_out || outcome.exit_code != 0 {
            let detail = if !outcome.stderr.trim().is_empty() {
                outcome.stderr.trim()
            } else {
                outcome.stdout.trim()
            };
            let detail = truncate(detail, 1000);
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "ssh sync command failed (exit {}): {detail}",
                    if outcome.timed_out {
                        124
                    } else {
                        outcome.exit_code
                    }
                ),
            ));
        }
        Ok(outcome)
    }
}

fn terminal_error_to_io(error: TerminalError) -> io::Error {
    match error {
        TerminalError::InvalidSpec(message) => io::Error::new(io::ErrorKind::InvalidInput, message),
        TerminalError::Spawn { source, .. } => source,
        TerminalError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::Other, other.to_string()),
    }
}

impl SyncTransport for SshSyncTransport {
    fn list(&self) -> io::Result<Vec<RemoteFile>> {
        let root = shell_quote(&self.remote_root);
        let script = "for f; do p=${f#./}; s=$(wc -c < \"$f\" | tr -d \" \"); m=$(stat -c %Y \"$f\" 2>/dev/null) || m=$(stat -f %m \"$f\" 2>/dev/null) || m=0; d=$(sha256sum \"$f\" 2>/dev/null | cut -d\" \" -f1); [ -n \"$d\" ] || d=$(shasum -a 256 \"$f\" 2>/dev/null | cut -d\" \" -f1); printf '%s\\t%s\\t%s\\t%s\\n' \"$s\" \"$m\" \"$d\" \"$p\"; done";
        let command = format!(
            "if [ -d {root} ]; then cd {root} && find . -type f -exec sh -c {script} sh {{}} +; fi",
            script = shell_quote(script),
        );
        let outcome = self.run_sync(command, None, Duration::from_secs(60))?;
        let mut files = Vec::new();
        for line in outcome.stdout.lines() {
            if line.is_empty() {
                continue;
            }
            let mut fields = line.splitn(4, '\t');
            let size = fields.next().unwrap_or_default();
            let modified = fields.next().unwrap_or_default();
            let digest = fields.next().unwrap_or_default();
            let relative = fields.next().unwrap_or_default();
            if relative.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ssh sync list returned a malformed entry",
                ));
            }
            let size = size.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("ssh sync list returned an invalid size {size:?}"),
                )
            })?;
            let modified = modified
                .parse::<i64>()
                .ok()
                .filter(|seconds| *seconds >= 0)
                .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64)));
            let digest = if digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()) {
                Some(digest.to_ascii_lowercase())
            } else {
                None
            };
            files.push(RemoteFile {
                path: self.join_remote(relative),
                size,
                modified,
                digest,
            });
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }

    fn read(&self, remote: &str) -> io::Result<Vec<u8>> {
        let remote = self.checked_remote(remote)?;
        let outcome = self.run_sync(
            format!("base64 < {}", shell_quote(&remote)),
            None,
            Duration::from_secs(60),
        )?;
        let encoded: String = outcome
            .stdout
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("ssh sync read returned invalid base64: {error}"),
                )
            })
    }

    fn write(&mut self, remote: &str, bytes: &[u8]) -> io::Result<()> {
        let remote = self.checked_remote(remote)?;
        let parent = match remote.rfind('/') {
            Some(0) => "/",
            Some(index) => &remote[..index],
            None => "/",
        };
        let temporary = format!("{remote}.hermes-sync.tmp");
        let command = format!(
            "mkdir -p {parent} && base64 -d > {tmp} && mv -f {tmp} {target}",
            parent = shell_quote(parent),
            tmp = shell_quote(&temporary),
            target = shell_quote(&remote),
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.run_sync(command, Some(encoded.as_bytes()), Duration::from_secs(60))?;
        Ok(())
    }

    fn remove(&mut self, remote: &str) -> io::Result<()> {
        let remote = self.checked_remote(remote)?;
        self.run_sync(
            format!("rm -f {}", shell_quote(&remote)),
            None,
            Duration::from_secs(60),
        )?;
        Ok(())
    }
}

/// Keep a local directory tree mirrored under an absolute remote root.
///
/// Mappings are the regular files present in `local_root` at construction (sorted, symlinks
/// skipped); `FileSync` then decides pushes, pulls and deletions.
#[derive(Debug, Clone)]
pub struct SshWorkspaceSync {
    transport: SshSyncTransport,
    engine: FileSync,
}

impl SshWorkspaceSync {
    pub fn new(
        backend: SshBackend,
        local_root: impl AsRef<Path>,
        remote_root: impl Into<String>,
    ) -> Result<Self, SyncError> {
        let transport = SshSyncTransport::new(backend, remote_root)?;
        let local_root = local_root.as_ref();
        let mut files = Vec::new();
        collect_local_files(local_root, &mut files)?;
        files.sort();
        let mut mappings = Vec::with_capacity(files.len());
        for path in files {
            let relative = path.strip_prefix(local_root).map_err(|_| {
                SyncError::Transport(format!(
                    "local path {} is outside {}",
                    path.display(),
                    local_root.display()
                ))
            })?;
            let mut components = Vec::new();
            for component in relative.components() {
                let text = component.as_os_str().to_str().ok_or_else(|| {
                    SyncError::Transport(format!(
                        "local path {} is not valid UTF-8",
                        path.display()
                    ))
                })?;
                components.push(text);
            }
            let remote = if transport.remote_root() == "/" {
                format!("/{}", components.join("/"))
            } else {
                format!("{}/{}", transport.remote_root(), components.join("/"))
            };
            mappings.push(Mapping::new(&path, remote)?);
        }
        let engine = FileSync::new(mappings)?;
        Ok(Self { transport, engine })
    }

    pub fn sync(&mut self, dry_run: bool) -> Result<SyncReport, SyncError> {
        self.engine.sync(&mut self.transport, dry_run)
    }

    pub fn transport(&self) -> &SshSyncTransport {
        &self.transport
    }

    pub fn mappings(&self) -> &[Mapping] {
        self.engine.mappings()
    }
}

fn collect_local_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), SyncError> {
    let entries = fs::read_dir(directory).map_err(SyncError::Io)?;
    for entry in entries {
        let entry = entry.map_err(SyncError::Io)?;
        let file_type = entry.file_type().map_err(SyncError::Io)?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_local_files(&path, files)?;
        } else if file_type.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn required_env_any(names: &[&'static str]) -> Result<String, String> {
    nonempty_env_any(names).ok_or_else(|| {
        format!(
            "{} is not set",
            names
                .iter()
                .map(|name| *name)
                .collect::<Vec<_>>()
                .join(" or ")
        )
    })
}

fn nonempty_env_any(names: &[&'static str]) -> Option<String> {
    names.iter().find_map(|name| nonempty_env(name))
}

fn validate_peer(value: &str, what: &str) -> Result<(), TerminalError> {
    if value.trim().is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(TerminalError::InvalidSpec(format!(
            "ssh {what} {value:?} is not a valid destination component"
        )));
    }
    Ok(())
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// POSIX single-quote a value for the remote shell.
pub fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_owned();
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(unix)]
fn ssh_persistent_enabled() -> bool {
    match nonempty_env_any(&["TERMINAL_SSH_PERSISTENT", "HERMES_SSH_PERSISTENT"]) {
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_embedded_single_quotes() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn env_names_must_be_identifiers() {
        assert!(valid_env_name("HOME"));
        assert!(valid_env_name("_x1"));
        assert!(!valid_env_name("1X"));
        assert!(!valid_env_name("A B"));
        assert!(!valid_env_name("A=B"));
    }

    #[test]
    fn password_debug_never_prints_the_secret() {
        let auth = SshAuth::Password("hunter2".to_owned());
        assert!(!format!("{auth:?}").contains("hunter2"));
    }
}
