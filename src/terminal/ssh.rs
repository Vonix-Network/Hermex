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
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::docker::{
    allowlisted_environment, client_path, run_command, validate_common_spec, MAX_TIMEOUT,
};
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
    /// Required: `HERMES_SSH_HOST`, `HERMES_SSH_USER`, `HERMES_SSH_WORKSPACE`.
    /// Optional: `HERMES_SSH_EXECUTABLE`, `HERMES_SSH_PORT`, `HERMES_SSH_IDENTITY`,
    /// `HERMES_SSH_PASSWORD` (accepted here but refused by `run`), `HERMES_SSH_CONNECT_TIMEOUT`.
    pub fn from_env() -> Result<Self, String> {
        let host = required_env("HERMES_SSH_HOST")?;
        let user = required_env("HERMES_SSH_USER")?;
        let workspace = required_env("HERMES_SSH_WORKSPACE")?;
        let mut config = Self::new(host, user, workspace);
        if let Some(value) = nonempty_env("HERMES_SSH_EXECUTABLE") {
            config.executable = PathBuf::from(value);
        }
        if let Some(value) = nonempty_env("HERMES_SSH_PORT") {
            config.port = value
                .parse()
                .map_err(|_| format!("HERMES_SSH_PORT {value:?} is not a port number"))?;
        }
        if let Some(value) = nonempty_env("HERMES_SSH_IDENTITY") {
            config.auth = SshAuth::Key(PathBuf::from(value));
        }
        if let Some(value) = nonempty_env("HERMES_SSH_PASSWORD") {
            config.auth = SshAuth::Password(value);
        }
        if let Some(value) = nonempty_env("HERMES_SSH_CONNECT_TIMEOUT") {
            let seconds = value.parse::<u64>().map_err(|_| {
                format!("HERMES_SSH_CONNECT_TIMEOUT {value:?} is not a number of seconds")
            })?;
            config.connect_timeout = Duration::from_secs(seconds);
        }
        Ok(config)
    }
}

/// SSH terminal backend. Stateless; every `run` is an independent client process.
#[derive(Debug, Clone)]
pub struct SshBackend {
    config: SshConfig,
}

impl SshBackend {
    pub fn new(config: SshConfig) -> Self {
        Self { config }
    }

    pub fn from_env() -> Result<Self, String> {
        SshConfig::from_env().map(Self::new)
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    /// `ssh` argv for one command (the program itself is not included).
    pub fn argv(&self, spec: &TerminalSpec) -> Result<Vec<String>, TerminalError> {
        let mut argv = vec![
            "-o".to_owned(),
            "BatchMode=yes".to_owned(),
            "-o".to_owned(),
            format!(
                "ConnectTimeout={}",
                self.config.connect_timeout.as_secs().max(1)
            ),
        ];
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
        argv.push(self.remote_command(spec));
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

    fn validate_config(&self, spec: &TerminalSpec) -> Result<(), TerminalError> {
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
                if path.to_string_lossy().chars().any(char::is_control) {
                    return Err(TerminalError::InvalidSpec(
                        "ssh identity path contains control characters".to_owned(),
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
        for name in &spec.env_allowlist {
            if !valid_env_name(name) {
                return Err(TerminalError::InvalidSpec(format!(
                    "ssh environment name {name:?} is not a shell identifier"
                )));
            }
        }
        Ok(())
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

        let mut command = Command::new(&self.config.executable);
        command.args(&argv).env_clear().env("PATH", client_path());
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

        let outcome = run_command(command, spec, BackendKind::Ssh, &self.config.executable)?;
        if !outcome.timed_out && outcome.exit_code == 255 {
            let detail = if !outcome.stderr.trim().is_empty() {
                outcome.stderr.trim()
            } else {
                outcome.stdout.trim()
            };
            let detail = truncate(detail, 2000);
            return Err(TerminalError::Spawn {
                shell: self.config.executable.clone(),
                source: io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!(
                        "ssh connection to {}@{}:{} failed (exit 255): {detail}; verify the host is reachable, sshd is running on that port, and key or agent authentication is configured",
                        self.config.user, self.config.host, self.config.port
                    ),
                ),
            });
        }
        Ok(outcome)
    }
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

fn required_env(name: &'static str) -> Result<String, String> {
    nonempty_env(name).ok_or_else(|| format!("{name} is not set"))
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
