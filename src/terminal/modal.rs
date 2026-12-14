//! Sandbox backends for Modal, Daytona and Vercel, driven through their CLIs.
//!
//! The oracle talks to each provider's Python SDK. This port has no SDK dependency and may not add
//! one, so the lifecycle is expressed as an argv contract against the provider CLI:
//!
//! ```text
//! <exe> sandbox create --image <image> --name <name> --timeout <secs> --workdir <cwd>
//! <exe> sandbox exec <sandbox-id> -- /bin/bash -c <command>
//! <exe> sandbox terminate <sandbox-id>     # Daytona: delete, Vercel: rm
//! ```
//!
//! `create` is expected to print the new sandbox id as its last non-empty stdout line. The argv
//! builders are one function per phase, and the tests drive them with a fake executable, so a
//! provider CLI spelling change is a one-place edit.
//!
//! Fail-closed and cost rules:
//! * a missing CLI is [`TerminalError::BackendUnavailable`]; nothing is created and nothing runs
//!   on this host instead;
//! * one sandbox per backend instance, reused by every `run`, so a loop of commands cannot create
//!   a sandbox per command;
//! * the provider lifetime, our hard lifetime ceiling, per-file transfer size, and command count
//!   are checked before the call. [`SandboxBackend::teardown`] and `Drop` both terminate.
//!
//! File transfer uses the same exec channel: `base64 -d > <path>` for upload and `base64 < <path>`
//! for download. A password or credential never appears in argv; the provider's own token
//! variables are forwarded to the CLI from this process, and nothing else from the environment.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;

use super::local::{drain_readers, map_status, terminate_group};
use super::streams::{lock_mutex, spawn_reader, BoundedCapture, StreamStats};
use super::sync::sanitize_task_id_for_path;
use super::{
    BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec,
    DEFAULT_OUTPUT_LIMIT_BYTES,
};

/// Hard ceiling on a sandbox's lifetime as far as this process is concerned.
pub const MAX_SANDBOX_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Hard ceiling on one file transfer through the exec channel.
pub const MAX_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;
const CREATE_TIMEOUT_GRACE: Duration = Duration::from_secs(30);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(15);
const MIN_POLL: Duration = Duration::from_millis(2);
const MAX_POLL: Duration = Duration::from_millis(100);

/// The three CLI sandbox providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SandboxProvider {
    Modal,
    Daytona,
    Vercel,
}

impl SandboxProvider {
    pub fn from_kind(kind: BackendKind) -> Option<Self> {
        match kind {
            BackendKind::Modal => Some(Self::Modal),
            BackendKind::Daytona => Some(Self::Daytona),
            BackendKind::Vercel => Some(Self::Vercel),
            _ => None,
        }
    }

    pub const fn kind(self) -> BackendKind {
        match self {
            Self::Modal => BackendKind::Modal,
            Self::Daytona => BackendKind::Daytona,
            Self::Vercel => BackendKind::Vercel,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Modal => "modal",
            Self::Daytona => "daytona",
            Self::Vercel => "vercel",
        }
    }

    const fn env_prefix(self) -> &'static str {
        match self {
            Self::Modal => "HERMES_MODAL",
            Self::Daytona => "HERMES_DAYTONA",
            Self::Vercel => "HERMES_VERCEL",
        }
    }

    const fn default_executable(self) -> &'static str {
        self.as_str()
    }

    const fn default_cwd(self) -> &'static str {
        match self {
            Self::Modal => "/root",
            Self::Daytona => "/home/daytona",
            Self::Vercel => "/vercel/sandbox",
        }
    }

    /// Credential names the provider CLI reads from the environment.
    const fn credential_env(self) -> &'static [&'static str] {
        match self {
            Self::Modal => &["MODAL_TOKEN_ID", "MODAL_TOKEN_SECRET", "MODAL_PROFILE"],
            Self::Daytona => &["DAYTONA_API_KEY", "DAYTONA_API_URL", "DAYTONA_TARGET"],
            Self::Vercel => &["VERCEL_TOKEN", "VERCEL_PROJECT_ID", "VERCEL_TEAM_ID"],
        }
    }
}

/// Sandbox cost bounds. Checked before the provider is asked to do anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxLimits {
    /// `--timeout` passed to `sandbox create`, and the provider's own lifetime.
    pub lifetime: Duration,
    /// Hard local ceiling: an existing sandbox older than this is refused.
    pub max_lifetime: Duration,
    /// Largest file `put_file`/`get_file` will move.
    pub max_file_bytes: u64,
    /// Largest number of commands one sandbox may serve.
    pub max_execs: u64,
    /// Per-stream capture cap.
    pub max_output_bytes: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_secs(3600),
            max_lifetime: Duration::from_secs(24 * 60 * 60),
            max_file_bytes: 64 * 1024 * 1024,
            max_execs: 10_000,
            max_output_bytes: DEFAULT_OUTPUT_LIMIT_BYTES,
        }
    }
}

/// Sandbox backend configuration. Build directly for embedded use or with
/// [`SandboxConfig::from_env`] for [`super::BackendKind::backend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub provider: SandboxProvider,
    /// Provider CLI (a bare name resolves through `PATH`).
    pub executable: PathBuf,
    /// Image reference passed to `sandbox create`.
    pub image: String,
    /// Remote working directory for `sandbox create --workdir`.
    pub cwd: String,
    /// Task id used in the deterministic sandbox name.
    pub task_id: String,
    pub limits: SandboxLimits,
}

impl SandboxConfig {
    pub fn new(provider: SandboxProvider, image: impl Into<String>) -> Self {
        Self {
            provider,
            executable: PathBuf::from(provider.default_executable()),
            image: image.into(),
            cwd: provider.default_cwd().to_owned(),
            task_id: "default".to_owned(),
            limits: SandboxLimits::default(),
        }
    }

    /// Configuration from the gateway environment.
    ///
    /// Required: `HERMES_MODAL_IMAGE`, `HERMES_DAYTONA_IMAGE`, or `HERMES_VERCEL_IMAGE` (matching
    /// the kind). Optional: `HERMES_<PROVIDER>_EXECUTABLE`, `HERMES_<PROVIDER>_CWD`,
    /// `HERMES_TASK_ID`, `HERMES_SANDBOX_LIFETIME_SECS`, `HERMES_SANDBOX_MAX_LIFETIME_SECS`,
    /// `HERMES_SANDBOX_MAX_FILE_BYTES`, `HERMES_SANDBOX_MAX_EXECS`.
    pub fn from_env(kind: BackendKind) -> Result<Self, String> {
        let provider = SandboxProvider::from_kind(kind)
            .ok_or_else(|| format!("{kind} is not a sandbox provider"))?;
        let prefix = provider.env_prefix();
        let image_name = format!("{prefix}_IMAGE");
        let image = nonempty_env(&image_name).ok_or_else(|| format!("{image_name} is not set"))?;
        let mut config = Self::new(provider, image);
        if let Some(value) = nonempty_env(&format!("{prefix}_EXECUTABLE")) {
            config.executable = PathBuf::from(value);
        }
        if let Some(value) = nonempty_env(&format!("{prefix}_CWD")) {
            config.cwd = value;
        }
        if let Some(value) = nonempty_env("HERMES_TASK_ID") {
            config.task_id = value;
        }
        if let Some(seconds) = parse_u64("HERMES_SANDBOX_LIFETIME_SECS") {
            config.limits.lifetime = Duration::from_secs(seconds);
        }
        if let Some(seconds) = parse_u64("HERMES_SANDBOX_MAX_LIFETIME_SECS") {
            config.limits.max_lifetime = Duration::from_secs(seconds);
        }
        if let Some(bytes) = parse_u64("HERMES_SANDBOX_MAX_FILE_BYTES") {
            config.limits.max_file_bytes = bytes;
        }
        if let Some(execs) = parse_u64("HERMES_SANDBOX_MAX_EXECS") {
            config.limits.max_execs = execs;
        }
        if let Some(bytes) = parse_u64("HERMES_SANDBOX_OUTPUT_LIMIT_BYTES") {
            config.limits.max_output_bytes = bytes as usize;
        }
        config.validate().map_err(|error| error.to_string())?;
        Ok(config)
    }

    pub fn with_executable(mut self, executable: impl AsRef<Path>) -> Self {
        self.executable = executable.as_ref().to_path_buf();
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = task_id.into();
        self
    }

    pub fn with_limits(mut self, limits: SandboxLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Check every bound before a process is spawned.
    pub fn validate(&self) -> Result<(), TerminalError> {
        let backend = self.provider.kind();
        if self.executable.as_os_str().is_empty() {
            return Err(TerminalError::InvalidSpec(format!(
                "{backend} executable must not be empty"
            )));
        }
        if self.image.trim().is_empty() || self.image.chars().any(char::is_control) {
            return Err(TerminalError::InvalidSpec(format!(
                "{backend} image must be a non-empty reference without control characters"
            )));
        }
        validate_remote_path(&self.cwd, "workdir")?;
        if self.limits.lifetime.is_zero() {
            return Err(TerminalError::InvalidSpec(
                "sandbox lifetime must be greater than zero".to_owned(),
            ));
        }
        if self.limits.max_lifetime.is_zero()
            || self.limits.max_lifetime > MAX_SANDBOX_LIFETIME
            || self.limits.lifetime > self.limits.max_lifetime
        {
            return Err(TerminalError::InvalidSpec(format!(
                "sandbox lifetime must be positive and at most its max lifetime, and max lifetime at most {} seconds",
                MAX_SANDBOX_LIFETIME.as_secs()
            )));
        }
        if self.limits.max_file_bytes == 0 || self.limits.max_file_bytes > MAX_TRANSFER_BYTES {
            return Err(TerminalError::InvalidSpec(format!(
                "sandbox transfer cap must be between 1 and {MAX_TRANSFER_BYTES} bytes"
            )));
        }
        if self.limits.max_output_bytes == 0 || self.limits.max_execs == 0 {
            return Err(TerminalError::InvalidSpec(
                "sandbox output cap and exec cap must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }

    fn create_argv(&self, name: &str) -> Vec<String> {
        let mut argv = vec![
            "sandbox".to_owned(),
            "create".to_owned(),
            "--image".to_owned(),
            self.image.clone(),
            "--name".to_owned(),
            name.to_owned(),
            "--timeout".to_owned(),
            self.limits.lifetime.as_secs().to_string(),
            "--workdir".to_owned(),
            self.cwd.clone(),
        ];
        if self.provider == SandboxProvider::Daytona {
            argv.push("--auto-stop".to_owned());
            argv.push("0".to_owned());
        }
        argv
    }

    fn exec_argv(&self, sandbox: &str, command: &str) -> Vec<String> {
        vec![
            "sandbox".to_owned(),
            "exec".to_owned(),
            sandbox.to_owned(),
            "--".to_owned(),
            "/bin/bash".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ]
    }

    fn terminate_argv(&self, sandbox: &str) -> Vec<String> {
        let verb = match self.provider {
            SandboxProvider::Modal => "terminate",
            SandboxProvider::Daytona => "delete",
            SandboxProvider::Vercel => "rm",
        };
        vec!["sandbox".to_owned(), verb.to_owned(), sandbox.to_owned()]
    }
}

fn parse_u64(name: &str) -> Option<u64> {
    env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn validate_remote_path(path: &str, what: &str) -> Result<(), TerminalError> {
    if !path.starts_with('/') {
        return Err(TerminalError::InvalidSpec(format!(
            "sandbox {what} {path:?} must be an absolute POSIX path"
        )));
    }
    if path.len() > 4096 || path.chars().any(char::is_control) {
        return Err(TerminalError::InvalidSpec(format!(
            "sandbox {what} is too long or contains control characters"
        )));
    }
    if Path::new(path)
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(TerminalError::InvalidSpec(format!(
            "sandbox {what} {path:?} contains a traversal component"
        )));
    }
    Ok(())
}

#[derive(Debug)]
struct SandboxHandle {
    id: String,
    created: Instant,
    execs: u64,
}

/// A sandbox lifecycle backend. One sandbox per instance, created on first use.
#[derive(Debug)]
pub struct SandboxBackend {
    config: SandboxConfig,
    handle: Mutex<Option<SandboxHandle>>,
    /// Serializes creation so concurrent first commands cannot create two sandboxes.
    create_lock: Mutex<()>,
}

impl SandboxBackend {
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            config,
            handle: Mutex::new(None),
            create_lock: Mutex::new(()),
        }
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// The live sandbox id, if one was created and not torn down.
    pub fn sandbox_id(&self) -> Option<String> {
        lock_mutex(&self.handle)
            .as_ref()
            .map(|handle| handle.id.clone())
    }

    /// Create the sandbox if needed and return its id.
    pub fn ensure_sandbox(&self) -> Result<String, TerminalError> {
        self.config.validate()?;
        {
            let mut state = lock_mutex(&self.handle);
            if let Some(handle) = state.as_ref() {
                if handle.created.elapsed() > self.config.limits.max_lifetime {
                    let id = handle.id.clone();
                    *state = None;
                    drop(state);
                    let _ = self.terminate_id(&id);
                    return Err(TerminalError::CostGuard {
                        backend: self.config.provider.kind(),
                        reason: format!(
                            "sandbox {id} exceeded the {} second local lifetime; it was terminated",
                            self.config.limits.max_lifetime.as_secs()
                        ),
                    });
                }
                return Ok(handle.id.clone());
            }
        }

        let _creating = lock_mutex(&self.create_lock);
        {
            let state = lock_mutex(&self.handle);
            if let Some(handle) = state.as_ref() {
                return Ok(handle.id.clone());
            }
        }
        let name = format!(
            "hermes-{}-{:08x}",
            sanitize_task_id_for_path(&self.config.task_id),
            rand::random::<u32>()
        );
        let argv = self.config.create_argv(&name);
        let outcome = self.run_cli(
            &argv,
            None,
            self.config.limits.lifetime + CREATE_TIMEOUT_GRACE,
            self.config.limits.max_output_bytes,
        )?;
        if !outcome.succeeded() {
            return Err(TerminalError::Io(io::Error::other(format!(
                "{} sandbox create failed (exit {}): {}",
                self.config.provider.as_str(),
                outcome.exit_code,
                first_detail(&outcome)
            ))));
        }
        let id = parse_sandbox_id(&outcome.stdout)?;
        let mut state = lock_mutex(&self.handle);
        *state = Some(SandboxHandle {
            id: id.clone(),
            created: Instant::now(),
            execs: 0,
        });
        Ok(id)
    }

    /// Run one command inside the sandbox.
    pub fn exec(
        &self,
        command: &str,
        timeout: Duration,
        stdin: Option<Vec<u8>>,
    ) -> Result<TerminalOutcome, TerminalError> {
        if command.trim().is_empty() {
            return Err(TerminalError::InvalidSpec(
                "command must not be empty".to_owned(),
            ));
        }
        if timeout.is_zero() {
            return Err(TerminalError::InvalidSpec(
                "timeout must be greater than zero".to_owned(),
            ));
        }
        self.exec_with_limit(command, timeout, stdin, self.config.limits.max_output_bytes)
    }

    fn exec_with_limit(
        &self,
        command: &str,
        timeout: Duration,
        stdin: Option<Vec<u8>>,
        output_limit: usize,
    ) -> Result<TerminalOutcome, TerminalError> {
        if command.trim().is_empty() {
            return Err(TerminalError::InvalidSpec(
                "command must not be empty".to_owned(),
            ));
        }
        if timeout.is_zero() {
            return Err(TerminalError::InvalidSpec(
                "timeout must be greater than zero".to_owned(),
            ));
        }
        let sandbox = self.ensure_sandbox()?;
        {
            let mut state = lock_mutex(&self.handle);
            if let Some(handle) = state.as_mut() {
                if handle.id == sandbox {
                    if handle.execs >= self.config.limits.max_execs {
                        return Err(TerminalError::CostGuard {
                            backend: self.config.provider.kind(),
                            reason: format!(
                                "sandbox {sandbox} reached the {} command ceiling; call teardown and start a new sandbox",
                                self.config.limits.max_execs
                            ),
                        });
                    }
                    handle.execs += 1;
                }
            }
        }
        let argv = self.config.exec_argv(&sandbox, command);
        self.run_cli(&argv, stdin, timeout, output_limit.max(1))
    }

    /// Upload one host file to an absolute remote path.
    pub fn put_file(
        &self,
        host_path: impl AsRef<Path>,
        remote_path: &str,
    ) -> Result<(), TerminalError> {
        let host_path = host_path.as_ref();
        validate_remote_path(remote_path, "file path")?;
        let metadata = fs::metadata(host_path).map_err(TerminalError::Io)?;
        if !metadata.is_file() {
            return Err(TerminalError::InvalidSpec(format!(
                "sandbox upload source {} is not a regular file",
                host_path.display()
            )));
        }
        if metadata.len() > self.config.limits.max_file_bytes {
            return Err(TerminalError::CostGuard {
                backend: self.config.provider.kind(),
                reason: format!(
                    "{} is {} bytes, above the {} byte transfer cap",
                    host_path.display(),
                    metadata.len(),
                    self.config.limits.max_file_bytes
                ),
            });
        }
        let bytes = fs::read(host_path).map_err(TerminalError::Io)?;
        if bytes.len() as u64 > self.config.limits.max_file_bytes {
            return Err(TerminalError::CostGuard {
                backend: self.config.provider.kind(),
                reason: format!(
                    "{} grew past the {} byte transfer cap while being read",
                    host_path.display(),
                    self.config.limits.max_file_bytes
                ),
            });
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let parent = remote_parent(remote_path);
        let command = format!(
            "mkdir -p {} && base64 -d > {}",
            super::ssh::shell_quote(&parent),
            super::ssh::shell_quote(remote_path)
        );
        let output_limit = usize::try_from(
            self.config
                .limits
                .max_file_bytes
                .saturating_mul(4)
                .saturating_div(3)
                .saturating_add(4096),
        )
        .unwrap_or(usize::MAX)
        .min(128 * 1024 * 1024);
        let outcome = self.exec_with_limit(
            &command,
            Duration::from_secs(120),
            Some(encoded.into_bytes()),
            output_limit,
        )?;
        if !outcome.succeeded() {
            return Err(TerminalError::Io(io::Error::other(format!(
                "sandbox upload to {remote_path} failed (exit {}): {}",
                outcome.exit_code,
                first_detail(&outcome)
            ))));
        }
        Ok(())
    }

    /// Download one remote file to a host path.
    pub fn get_file(
        &self,
        remote_path: &str,
        host_path: impl AsRef<Path>,
    ) -> Result<(), TerminalError> {
        let host_path = host_path.as_ref();
        validate_remote_path(remote_path, "file path")?;
        let command = format!("base64 < {}", super::ssh::shell_quote(remote_path));
        let output_limit = usize::try_from(
            self.config
                .limits
                .max_file_bytes
                .saturating_mul(4)
                .saturating_div(3)
                .saturating_add(4096),
        )
        .unwrap_or(usize::MAX)
        .min(128 * 1024 * 1024);
        let outcome =
            self.exec_with_limit(&command, Duration::from_secs(120), None, output_limit)?;
        if !outcome.succeeded() {
            return Err(TerminalError::Io(io::Error::other(format!(
                "sandbox download of {remote_path} failed (exit {}): {}",
                outcome.exit_code,
                first_detail(&outcome)
            ))));
        }
        let compact: Vec<u8> = outcome
            .stdout
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&compact)
            .map_err(|error| {
                TerminalError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("sandbox download of {remote_path} was not valid base64: {error}"),
                ))
            })?;
        if bytes.len() as u64 > self.config.limits.max_file_bytes {
            return Err(TerminalError::CostGuard {
                backend: self.config.provider.kind(),
                reason: format!(
                    "downloaded file is {} bytes, above the {} byte transfer cap",
                    bytes.len(),
                    self.config.limits.max_file_bytes
                ),
            });
        }
        if let Some(parent) = host_path.parent() {
            fs::create_dir_all(parent).map_err(TerminalError::Io)?;
        }
        fs::write(host_path, bytes).map_err(TerminalError::Io)
    }

    /// Terminate the sandbox. Idempotent.
    ///
    /// A failed terminate keeps the handle so a retry (or `Drop`) can try again.
    pub fn teardown(&self) -> Result<(), TerminalError> {
        // Wait for an in-flight creation so teardown cannot race it into leaking a sandbox.
        let _creating = lock_mutex(&self.create_lock);
        let handle = lock_mutex(&self.handle).take();
        match handle {
            Some(handle) => match self.terminate_id(&handle.id) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let mut state = lock_mutex(&self.handle);
                    if state.is_none() {
                        *state = Some(handle);
                    }
                    Err(error)
                }
            },
            None => Ok(()),
        }
    }

    fn terminate_id(&self, sandbox: &str) -> Result<(), TerminalError> {
        let argv = self.config.terminate_argv(sandbox);
        let outcome = self.run_cli(
            &argv,
            None,
            TEARDOWN_TIMEOUT,
            self.config.limits.max_output_bytes,
        )?;
        if outcome.succeeded() {
            Ok(())
        } else {
            Err(TerminalError::Io(io::Error::other(format!(
                "{} sandbox terminate failed (exit {}): {}",
                self.config.provider.as_str(),
                outcome.exit_code,
                first_detail(&outcome)
            ))))
        }
    }

    fn run_cli(
        &self,
        argv: &[String],
        stdin: Option<Vec<u8>>,
        timeout: Duration,
        output_limit: usize,
    ) -> Result<TerminalOutcome, TerminalError> {
        let executable = &self.config.executable;
        let mut command = Command::new(executable);
        command.args(argv);
        command
            .env_clear()
            .env("PATH", super::docker::client_path());
        for name in ["HOME", "TMPDIR"] {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        for name in self.config.provider.credential_env() {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let started = Instant::now();
        let deadline = started + timeout;
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(TerminalError::BackendUnavailable {
                    backend: self.config.provider.kind(),
                    reason: format!(
                        "{} CLI {} was not found; install it or set {}_EXECUTABLE",
                        self.config.provider.as_str(),
                        executable.display(),
                        self.config.provider.env_prefix()
                    ),
                })
            }
            Err(source) => {
                return Err(TerminalError::Spawn {
                    shell: executable.clone(),
                    source,
                })
            }
        };
        let pid = child.id();
        let mut writer: Option<JoinHandle<()>> = None;
        if let Some(data) = stdin {
            if let Some(mut pipe) = child.stdin.take() {
                writer = thread::Builder::new()
                    .name(format!("hermes-sandbox-stdin-{pid}"))
                    .spawn(move || {
                        let _ = pipe.write_all(&data);
                        let _ = pipe.flush();
                    })
                    .ok();
            }
        }
        let limit = output_limit.max(1);
        let stdout = Arc::new(Mutex::new(BoundedCapture::new(limit)));
        let stderr = Arc::new(Mutex::new(BoundedCapture::new(limit)));
        let mut readers: Vec<JoinHandle<()>> = Vec::with_capacity(2);
        let reader_result = (|| -> io::Result<()> {
            if let Some(stream) = child.stdout.take() {
                readers.push(spawn_reader(
                    stream,
                    Arc::clone(&stdout),
                    format!("hermes-sandbox-out-{pid}"),
                )?);
            }
            if let Some(stream) = child.stderr.take() {
                readers.push(spawn_reader(
                    stream,
                    Arc::clone(&stderr),
                    format!("hermes-sandbox-err-{pid}"),
                )?);
            }
            Ok(())
        })();
        if let Err(error) = reader_result {
            terminate_group(pid);
            let _ = child.wait();
            drain_readers(readers);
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
                    let _ = child.wait();
                    drain_readers(readers);
                    return Err(TerminalError::Io(error));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                terminate_group(pid);
                let status = child.wait().map_err(TerminalError::Io)?;
                break status;
            }
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(pause.min(remaining));
            pause = (pause * 2).min(MAX_POLL);
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        drain_readers(readers);
        let (exit_code, signal) = map_status(&status);
        let (stdout, stdout_stats) = capture(&stdout);
        let (stderr, stderr_stats) = capture(&stderr);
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
}

impl Drop for SandboxBackend {
    fn drop(&mut self) {
        let handle = lock_mutex(&self.handle).take();
        if let Some(handle) = handle {
            let _ = self.terminate_id(&handle.id);
        }
    }
}

impl TerminalBackend for SandboxBackend {
    fn kind(&self) -> BackendKind {
        self.config.provider.kind()
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if spec.tty {
            return Err(TerminalError::Unsupported {
                backend: self.config.provider.kind(),
                feature: "tty",
                reason: "sandbox backends execute through non-interactive exec; no pty is allocated and the command was not run"
                    .to_owned(),
            });
        }
        super::docker::validate_common_spec(spec)?;
        self.exec_with_limit(
            &spec.command,
            spec.timeout,
            None,
            spec.output_limit_bytes.max(1),
        )
    }
}

fn capture(capture: &Arc<Mutex<BoundedCapture>>) -> (String, StreamStats) {
    let capture = lock_mutex(capture);
    (capture.render(), capture.stats())
}

fn parse_sandbox_id(stdout: &str) -> Result<String, TerminalError> {
    let id = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| {
            TerminalError::Io(io::Error::other("sandbox create printed no sandbox id"))
        })?;
    if id.chars().any(char::is_whitespace) || id.chars().any(char::is_control) || id.len() > 256 {
        return Err(TerminalError::Io(io::Error::other(format!(
            "sandbox create printed an unusable sandbox id {id:?}"
        ))));
    }
    Ok(id.to_owned())
}

fn remote_parent(path: &str) -> String {
    match path.trim_end_matches('/').rfind('/') {
        Some(0) => "/".to_owned(),
        Some(index) => path[..index].to_owned(),
        None => "/".to_owned(),
    }
}

fn first_detail(outcome: &TerminalOutcome) -> String {
    let detail = if outcome.stderr.trim().is_empty() {
        outcome.stdout.trim()
    } else {
        outcome.stderr.trim()
    };
    if detail.is_empty() {
        "no diagnostic output".to_owned()
    } else {
        detail.chars().take(500).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_argv_is_stable() {
        let config = SandboxConfig::new(SandboxProvider::Modal, "python:3.11")
            .with_cwd("/root")
            .with_task_id("task-1");
        assert_eq!(
            config.create_argv("hermes-task-1-abc"),
            vec![
                "sandbox",
                "create",
                "--image",
                "python:3.11",
                "--name",
                "hermes-task-1-abc",
                "--timeout",
                "3600",
                "--workdir",
                "/root"
            ]
        );
        assert_eq!(
            config.exec_argv("sb-1", "echo hi"),
            vec![
                "sandbox",
                "exec",
                "sb-1",
                "--",
                "/bin/bash",
                "-c",
                "echo hi"
            ]
        );
        assert_eq!(
            config.terminate_argv("sb-1"),
            vec!["sandbox", "terminate", "sb-1"]
        );
    }

    #[test]
    fn daytona_and_vercel_spell_their_own_verbs() {
        let daytona = SandboxConfig::new(SandboxProvider::Daytona, "img");
        assert!(daytona.create_argv("n").contains(&"--auto-stop".to_owned()));
        assert_eq!(
            daytona.terminate_argv("sb"),
            vec!["sandbox", "delete", "sb"]
        );
        let vercel = SandboxConfig::new(SandboxProvider::Vercel, "img");
        assert_eq!(vercel.terminate_argv("sb"), vec!["sandbox", "rm", "sb"]);
    }

    #[test]
    fn cost_bounds_are_validated_before_spawn() {
        let mut config = SandboxConfig::new(SandboxProvider::Modal, "img");
        config.limits.max_lifetime = Duration::from_secs(1);
        config.limits.lifetime = Duration::from_secs(2);
        assert!(config.validate().is_err());
        let mut config = SandboxConfig::new(SandboxProvider::Modal, "img");
        config.limits.max_file_bytes = MAX_TRANSFER_BYTES + 1;
        assert!(config.validate().is_err());
        config.limits.max_file_bytes = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn sandbox_id_is_the_last_stdout_line() {
        assert_eq!(parse_sandbox_id("progress\nsb-123\n").unwrap(), "sb-123");
        assert!(parse_sandbox_id("\n \n").is_err());
        assert!(parse_sandbox_id("two words").is_err());
    }

    #[test]
    fn remote_parent_is_posix() {
        assert_eq!(remote_parent("/root/.hermes/a"), "/root/.hermes");
        assert_eq!(remote_parent("/a"), "/");
        assert_eq!(remote_parent("/a/b/"), "/a");
    }
}
