//! Terminal backend contracts ported from Hermes Agent v1.0.3 `terminal_backends/`.
//!
//! The local, Docker, SSH, sandbox (Modal/Daytona/Vercel CLI) and device backends are implemented
//! here. Each is selected by environment configuration in [`BackendKind::backend`]; a backend
//! whose CLI/config is absent fails closed through [`UnavailableBackend`] (or, for the device
//! backend, [`device::DeviceBackend`]'s typed [`TerminalError::DeviceNotPaired`]). Asking for an
//! unconfigured remote backend never falls back to executing on the host.
//!
//! PTY execution, sudo askpass delivery and file sync live in [`pty`], [`sudo`] and [`sync`]; they
//! are deliberately separate from the pipe-based backends so no backend silently substitutes
//! pipes for a terminal.
//!
//! Security rules enforced here:
//! - child environments start empty and inherit only names listed on the spec (plus `PATH`),
//!   so a secret that is present in the parent environment does not leak by default;
//! - environment values are never logged or persisted by this module;
//! - command strings stored by the process registry redact `NAME=value` assignments whose name
//!   looks like a credential (see [`redact_secrets_in_command`]);
//! - a sudo password never appears on a command line, in a helper script, or in a log line: the
//!   askpass helper reads it from a 0600 FIFO inside a 0700 directory that is removed afterwards.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub mod device;
pub mod docker;
pub mod local;
pub mod modal;
pub mod pty;
pub mod registry;
pub mod ssh;
pub mod streams;
pub mod sudo;
pub mod sync;

pub use device::{
    DeviceBackend, DeviceBridgeConfig, DeviceDescriptor, DevicePathMap, DeviceTransport,
    SocketDeviceTransport, NOT_RUN_PREFIX,
};
pub use docker::{DockerBackend, DockerConfig, DockerMount};
pub use local::LocalBackend;
pub use modal::{SandboxBackend, SandboxConfig, SandboxLimits, SandboxProvider};
pub use pty::{PtyBackend, PtyExit, PtyQueryResponder, PtySession, PtySize};
pub use registry::{global_registry, ProcessRegistry, ProcessSnapshot, WaitOutcome};
pub use ssh::{SshAuth, SshBackend, SshConfig, SshEnvironmentOptions};
pub use streams::{BoundedCapture, StreamStats, DEFAULT_OUTPUT_LIMIT_BYTES};
pub use sudo::{SudoConfig, SudoError, SudoPlan, SudoSecret};
pub use sync::{
    decide as decide_sync_action, quoted_mkdir_command, quoted_rm_command,
    sanitize_task_id_for_path, unique_parent_dirs, FileSync, LocalDirTransport, LocalFile, Mapping,
    RemoteFile, SyncAction, SyncDecision, SyncError, SyncOperation, SyncReport, SyncTransport,
};

/// Bound backend a task's overrides pin (`terminal_backends.backends.bound_env_type`).
pub fn bound_env_type(overrides: &serde_json::Value) -> Option<&'static str> {
    let env_type = overrides
        .get("env_type")
        .and_then(serde_json::Value::as_str);
    if env_type == Some("device") {
        return Some("device");
    }
    if env_type == Some("ssh")
        && overrides
            .get("ssh_host")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|host| !host.trim().is_empty())
    {
        return Some("ssh");
    }
    None
}

/// Backend a task runs on: its bound override, else the configured backend.
pub fn task_env_type(config: &serde_json::Value, overrides: &serde_json::Value) -> Option<String> {
    if let Some(bound) = bound_env_type(overrides) {
        return Some(bound.to_owned());
    }
    config
        .get("env_type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Default foreground deadline when a spec does not choose one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Environment names inherited by default when a [`TerminalSpec`] is built with [`TerminalSpec::new`].
///
/// `PATH` is always inherited by the local backend (with a safe fallback) so commands resolve.
/// Credential-shaped names are deliberately absent: callers that need one must name it explicitly.
pub const DEFAULT_ENV_ALLOWLIST: &[&str] = &[
    "HOME", "TERM", "LANG", "LC_ALL", "LC_CTYPE", "USER", "LOGNAME", "TMPDIR",
];

/// Which terminal backend a spec is aimed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Local,
    Docker,
    Ssh,
    Modal,
    Daytona,
    Vercel,
    Device,
}

impl BackendKind {
    pub const ALL: [BackendKind; 7] = [
        BackendKind::Local,
        BackendKind::Docker,
        BackendKind::Ssh,
        BackendKind::Modal,
        BackendKind::Daytona,
        BackendKind::Vercel,
        BackendKind::Device,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Docker => "docker",
            Self::Ssh => "ssh",
            Self::Modal => "modal",
            Self::Daytona => "daytona",
            Self::Vercel => "vercel",
            Self::Device => "device",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "docker" => Some(Self::Docker),
            "ssh" => Some(Self::Ssh),
            "modal" => Some(Self::Modal),
            "daytona" => Some(Self::Daytona),
            "vercel" => Some(Self::Vercel),
            "device" => Some(Self::Device),
            _ => None,
        }
    }

    /// Why this backend cannot run in this build, or `None` for the implemented local backend.
    ///
    /// The text is stable and specific: a caller can surface it as the refusal reason.
    pub const fn unavailable_reason(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::Docker => Some(
                "docker terminal backend is not configured (set HERMES_DOCKER_IMAGE and HERMES_DOCKER_WORKSPACE); it is not ported as a host fallback and no container runtime is contacted",
            ),
            Self::Ssh => Some(
                "ssh terminal backend is not configured (set HERMES_SSH_HOST, HERMES_SSH_USER and HERMES_SSH_WORKSPACE); it is not ported as a local fallback and no remote connection is attempted",
            ),
            Self::Modal => Some(
                "modal terminal backend is not configured or its CLI was not found; it is not ported as a host fallback, and no sandbox is created (set HERMES_MODAL_IMAGE and install the modal CLI)",
            ),
            Self::Daytona => Some(
                "daytona terminal backend is not configured or its CLI was not found; it is not ported as a host fallback, and no sandbox is created (set HERMES_DAYTONA_IMAGE and install the daytona CLI)",
            ),
            Self::Vercel => Some(
                "vercel terminal backend is not configured or its CLI was not found; it is not ported as a host fallback, and no sandbox is created (set HERMES_VERCEL_IMAGE and install the vercel CLI)",
            ),
            Self::Device => Some(
                "device terminal backend has no paired device; the user's computer is not connected to this chat, so nothing is executed on this host instead",
            ),
        }
    }

    /// Build a backend for this kind.
    ///
    /// Docker and SSH read their connection settings from the environment
    /// ([`DockerConfig::from_env`], [`SshConfig::from_env`]). The sandbox kinds read their image,
    /// executable and limits from the environment ([`SandboxConfig::from_env`]). A kind that is
    /// not configured returns an [`UnavailableBackend`] whose `run` fails with
    /// [`TerminalError::BackendUnavailable`]; it never executes the command locally. The device
    /// kind always returns a [`DeviceBackend`] so an unpaired device fails with the typed
    /// [`TerminalError::DeviceNotPaired`] instead of a generic refusal.
    pub fn backend(self) -> Box<dyn TerminalBackend> {
        match self {
            Self::Local => Box::new(LocalBackend::new()),
            Self::Docker => match DockerBackend::from_env() {
                Ok(backend) => Box::new(backend),
                Err(_) => Box::new(UnavailableBackend::new(Self::Docker)),
            },
            Self::Ssh => match SshBackend::from_env() {
                Ok(backend) => Box::new(backend),
                Err(_) => Box::new(UnavailableBackend::new(Self::Ssh)),
            },
            Self::Modal | Self::Daytona | Self::Vercel => match SandboxConfig::from_env(self) {
                Ok(config) => Box::new(SandboxBackend::new(config)),
                Err(_) => Box::new(UnavailableBackend::new(self)),
            },
            Self::Device => Box::new(DeviceBackend::from_env()),
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One command to execute in a terminal backend.
#[derive(Clone)]
pub struct TerminalSpec {
    /// Shell command line (run with `<shell> -c` by the local backend).
    pub command: String,
    /// Working directory. `None` means the gateway process working directory.
    pub cwd: Option<PathBuf>,
    /// Parent environment names the child may inherit, in addition to `PATH`.
    pub env_allowlist: Vec<String>,
    /// Foreground deadline. The local backend kills the process group at expiry and reports 124.
    pub timeout: Duration,
    /// Request a pseudo-terminal. The local backend refuses this instead of silently using pipes.
    pub tty: bool,
    /// Per-stream capture cap (stdout and stderr are each capped independently).
    pub output_limit_bytes: usize,
}

impl TerminalSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            cwd: None,
            env_allowlist: DEFAULT_ENV_ALLOWLIST
                .iter()
                .map(|n| (*n).to_owned())
                .collect(),
            timeout: DEFAULT_TIMEOUT,
            tty: false,
            output_limit_bytes: DEFAULT_OUTPUT_LIMIT_BYTES,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_tty(mut self, tty: bool) -> Self {
        self.tty = tty;
        self
    }

    pub fn with_output_limit(mut self, bytes: usize) -> Self {
        self.output_limit_bytes = bytes;
        self
    }

    /// Replace the inherited-name list. Empty means only `PATH` reaches the child.
    pub fn with_env_allowlist<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.env_allowlist = names.into_iter().map(Into::into).collect();
        self
    }
}

impl fmt::Debug for TerminalSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never format inherited values: the spec stores names only, and the command may
        // contain an inline assignment. Display is safe to write to a log.
        f.debug_struct("TerminalSpec")
            .field("command", &redact_secrets_in_command(&self.command))
            .field("cwd", &self.cwd)
            .field("env_allowlist", &self.env_allowlist)
            .field("timeout", &self.timeout)
            .field("tty", &self.tty)
            .field("output_limit_bytes", &self.output_limit_bytes)
            .finish()
    }
}

/// Result of one foreground terminal run.
#[derive(Debug, Clone)]
pub struct TerminalOutcome {
    pub stdout: String,
    pub stderr: String,
    /// Shell-style exit code. A signal exit is `128 + signal`; a timeout is 124.
    pub exit_code: i32,
    /// Terminating signal when the child was killed by one.
    pub signal: Option<i32>,
    /// True when the deadline expired and the backend killed the process group.
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Bytes produced before capping (not the retained length).
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub duration: Duration,
}

impl TerminalOutcome {
    pub fn succeeded(&self) -> bool {
        !self.timed_out && self.exit_code == 0
    }
}

/// A terminal backend that can execute one command.
pub trait TerminalBackend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError>;
}

/// Typed refusal for backends this lane did not port.
#[derive(Debug, Clone, Copy)]
pub struct UnavailableBackend {
    kind: BackendKind,
}

impl UnavailableBackend {
    pub fn new(kind: BackendKind) -> Self {
        Self { kind }
    }
}

impl TerminalBackend for UnavailableBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn run(&self, _spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        Err(TerminalError::BackendUnavailable {
            backend: self.kind,
            reason: self
                .kind
                .unavailable_reason()
                .unwrap_or("terminal backend is not implemented in this build")
                .to_owned(),
        })
    }
}

/// Terminal failure modes. Every variant is actionable and machine-distinguishable.
#[derive(Debug)]
pub enum TerminalError {
    /// The requested backend is not part of this build. Nothing was executed.
    BackendUnavailable {
        backend: BackendKind,
        reason: String,
    },
    /// The user's computer is not paired with this chat; nothing ran on this host instead.
    DeviceNotPaired {
        reason: String,
    },
    /// A sandbox cost guard refused the operation before it was sent.
    CostGuard {
        backend: BackendKind,
        reason: String,
    },
    /// The backend exists but this feature (currently only `tty`) is not available.
    Unsupported {
        backend: BackendKind,
        feature: &'static str,
        reason: String,
    },
    /// The spec is malformed before any process is started.
    InvalidSpec(String),
    /// The requested working directory does not exist or is not a directory.
    InvalidCwd {
        path: PathBuf,
        reason: String,
    },
    /// The shell could not be started.
    Spawn {
        shell: PathBuf,
        source: std::io::Error,
    },
    Io(std::io::Error),
    /// The id is unknown or belongs to another owner (existence is not disclosed).
    ProcessNotFound(String),
    /// The registry reached its tracked-process ceiling; the new child was not started.
    RegistryFull {
        limit: usize,
    },
    /// SIGKILL was sent but the child could not be reaped within the bound.
    KillTimeout {
        id: String,
        pid: u32,
    },
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendUnavailable { backend, reason } => {
                write!(f, "terminal backend {backend} unavailable: {reason}")
            }
            Self::DeviceNotPaired { reason } => {
                write!(f, "no paired device can run this command: {reason}")
            }
            Self::CostGuard { backend, reason } => {
                write!(f, "terminal backend {backend} cost guard refused: {reason}")
            }
            Self::Unsupported {
                backend,
                feature,
                reason,
            } => write!(
                f,
                "terminal backend {backend} cannot provide {feature}: {reason}"
            ),
            Self::InvalidSpec(message) => write!(f, "invalid terminal spec: {message}"),
            Self::InvalidCwd { path, reason } => {
                write!(f, "terminal cwd {} is not usable: {reason}", path.display())
            }
            Self::Spawn { shell, source } => {
                write!(f, "could not start shell {}: {source}", shell.display())
            }
            Self::Io(error) => write!(f, "terminal io error: {error}"),
            Self::ProcessNotFound(id) => {
                write!(f, "process {id} was not found for this owner")
            }
            Self::RegistryFull { limit } => write!(
                f,
                "process registry is full ({limit} tracked records); kill a finished record first"
            ),
            Self::KillTimeout { id, pid } => write!(
                f,
                "process {id} (pid {pid}) was still running after SIGKILL"
            ),
        }
    }
}

impl std::error::Error for TerminalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } => Some(source),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for TerminalError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Heuristic rejection used before a name appears in diagnostics or a redacted command.
///
/// Deliberately conservative: a false positive only hides a value that was not a credential.
pub fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_DSN")
        || upper.ends_with("_COOKIE")
        || upper.contains("_PASS")
        || upper.contains("_AUTH")
}

/// Redact inline shell assignments whose environment name looks like a credential.
///
/// `GITHUB_TOKEN=abc ssh ...` becomes `GITHUB_TOKEN=[REDACTED] ssh ...`.
/// Only assignment tokens that start a shell word are touched; ordinary arguments are
/// preserved byte-for-byte, including repeated whitespace.
pub fn redact_secrets_in_command(command: &str) -> String {
    let bytes = command.as_bytes();
    let mut out = String::with_capacity(command.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let at_word_start = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'('
            );
        if at_word_start {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            if i > start && i < bytes.len() && bytes[i] == b'=' {
                let name = &command[start..i];
                if is_secret_env_name(name) {
                    out.push_str(name);
                    out.push_str("=[REDACTED]");
                    i += 1;
                    // Consume the whole shell word: quoted values keep their spaces hidden.
                    if i < bytes.len() && (bytes[i] == b'\'' || bytes[i] == b'"') {
                        let quote = bytes[i];
                        i += 1;
                        while i < bytes.len() && bytes[i] != quote {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                    } else {
                        while i < bytes.len()
                            && !matches!(
                                bytes[i],
                                b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b')'
                            )
                        {
                            i += 1;
                        }
                    }
                    continue;
                }
            }
            if i > start {
                out.push_str(&command[start..i]);
                continue;
            }
        }
        let ch = command[i..]
            .chars()
            .next()
            .expect("index is a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secret_assignments_only() {
        assert_eq!(
            redact_secrets_in_command("API_TOKEN=abc curl  https://example.test"),
            "API_TOKEN=[REDACTED] curl  https://example.test"
        );
        assert_eq!(
            redact_secrets_in_command("FOO=bar  BAZ_TOKEN='a b' cmd"),
            "FOO=bar  BAZ_TOKEN=[REDACTED] cmd"
        );
        assert_eq!(
            redact_secrets_in_command("printf 'TOKEN=inside an argument'"),
            "printf 'TOKEN=inside an argument'"
        );
    }

    #[test]
    fn backend_kinds_are_stable() {
        assert_eq!(BackendKind::from_name("LOCAL"), Some(BackendKind::Local));
        assert_eq!(BackendKind::from_name("nope"), None);
        assert!(BackendKind::Local.unavailable_reason().is_none());
        for kind in [BackendKind::Docker, BackendKind::Ssh, BackendKind::Modal] {
            let reason = kind
                .unavailable_reason()
                .expect("remote kind is unavailable");
            assert!(reason.contains("not ported"), "{reason}");
        }
    }
}
