//! Docker terminal backend: one `docker run --rm -i` per command.
//!
//! The backend is deliberately bounded to the lifecycle an agent command needs:
//!
//! * the workspace is bind-mounted at a container path, read-write unless
//!   [`DockerConfig::read_only`] asks for `:ro`;
//! * extra mounts are refused unless their host path resolves inside the workspace root and their
//!   container path neither shadows `/proc`, `/sys`, `/dev`, the container root nor the workspace
//!   mount point;
//! * egress defaults to `--network none`; [`DockerConfig::network`] opts into one named network,
//!   and `host` networking is refused outright;
//! * the container runs as the host uid:gid (`--user`) so bind-mount writes are not root-owned;
//!   a workspace entry that still ends up owned by uid 0 is reported as an error, never chowned;
//! * the container name is deterministic for a command, so a stale container from a killed run is
//!   reaped by the next run, and a guard issues `docker rm -f` on every exit path including a
//!   timeout.
//!
//! No daemon is contacted here: every operation is a `docker` CLI argv executed through
//! [`std::process`]. A missing CLI is the typed [`TerminalError::BackendUnavailable`].
//!
//! The `run_command`/`allowlisted_environment` helpers are shared with [`super::ssh`] so both
//! remote backends have identical spawn, timeout, capture and missing-binary behavior.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
#[cfg(not(unix))]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use super::local::{drain_readers, kill_group_now, map_status, terminate_group};
use super::streams::{lock_mutex, spawn_reader, BoundedCapture, StreamStats};
use super::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};
use crate::util::path_safety;

pub(crate) const PATH_FALLBACK: &str = "/usr/local/bin:/usr/bin:/bin";
pub(crate) const MIN_POLL: Duration = Duration::from_millis(2);
pub(crate) const MAX_POLL: Duration = Duration::from_millis(100);
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Ceiling on entries inspected by the post-run ownership certificate.
const MAX_OWNERSHIP_ENTRIES: usize = 100_000;

pub(crate) const CONTAINER_SHELL: &str = "/bin/sh";

/// The host's `uid:gid`, or `None` on a platform without POSIX ids.
#[cfg(target_os = "linux")]
pub fn host_user_spec() -> Option<String> {
    Some(format!(
        "{}:{}",
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw()
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn host_user_spec() -> Option<String> {
    None
}

/// One extra bind mount alongside the workspace mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerMount {
    /// Host path; must resolve inside [`DockerConfig::workspace`].
    pub host: PathBuf,
    /// Absolute container path; `/proc`, `/sys`, `/dev`, `/` and the workspace mount are reserved.
    pub container: PathBuf,
    pub read_only: bool,
}

impl DockerMount {
    pub fn new(host: impl Into<PathBuf>, container: impl Into<PathBuf>) -> Self {
        Self {
            host: host.into(),
            container: container.into(),
            read_only: false,
        }
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// Docker backend configuration. Build it directly for embedded use, or with
/// [`DockerConfig::from_env`] for the `BackendKind::Docker` wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerConfig {
    /// Docker CLI executable (bare name resolves through the process PATH).
    pub executable: PathBuf,
    /// Image reference passed as the `docker run` positional argument.
    pub image: String,
    /// Host directory bind-mounted into the container and used as the ownership boundary for
    /// every other mount.
    pub workspace: PathBuf,
    /// Container mount point for [`DockerConfig::workspace`].
    pub container_workspace: PathBuf,
    /// Mount the workspace read-only.
    pub read_only: bool,
    /// `None` is `--network none`; `Some(name)` opts into that Docker network. `host` is refused.
    pub network: Option<String>,
    /// `--user` value; defaults to the host uid:gid.
    pub user: Option<String>,
    /// Additional bind mounts, all guarded.
    pub mounts: Vec<DockerMount>,
    /// Report (do not repair) uid-0 entries left in a writable workspace after a successful run.
    pub verify_ownership: bool,
}

impl DockerConfig {
    pub fn new(image: impl Into<String>, workspace: impl Into<PathBuf>) -> Self {
        Self {
            executable: PathBuf::from("docker"),
            image: image.into(),
            workspace: workspace.into(),
            container_workspace: PathBuf::from("/workspace"),
            read_only: false,
            network: None,
            user: host_user_spec(),
            mounts: Vec::new(),
            verify_ownership: true,
        }
    }

    /// Configuration from the gateway environment.
    ///
    /// Required: `HERMES_DOCKER_IMAGE`, `HERMES_DOCKER_WORKSPACE`.
    /// Optional: `HERMES_DOCKER_EXECUTABLE`, `HERMES_DOCKER_CONTAINER_WORKSPACE`,
    /// `HERMES_DOCKER_NETWORK`, `HERMES_DOCKER_USER`, `HERMES_DOCKER_READ_ONLY`,
    /// `HERMES_DOCKER_VERIFY_OWNERSHIP`.
    pub fn from_env() -> Result<Self, String> {
        let image = required_env("HERMES_DOCKER_IMAGE")?;
        let workspace = PathBuf::from(required_env("HERMES_DOCKER_WORKSPACE")?);
        let mut config = Self::new(image, workspace);
        if let Some(value) = nonempty_env("HERMES_DOCKER_EXECUTABLE") {
            config.executable = PathBuf::from(value);
        }
        if let Some(value) = nonempty_env("HERMES_DOCKER_CONTAINER_WORKSPACE") {
            config.container_workspace = PathBuf::from(value);
        }
        if let Ok(value) = env::var("HERMES_DOCKER_NETWORK") {
            config.network = if value.trim().is_empty() {
                None
            } else {
                Some(value.trim().to_owned())
            };
        }
        if let Some(value) = nonempty_env("HERMES_DOCKER_USER") {
            config.user = Some(value);
        }
        if let Ok(value) = env::var("HERMES_DOCKER_READ_ONLY") {
            config.read_only = truthy(&value);
        }
        if let Ok(value) = env::var("HERMES_DOCKER_VERIFY_OWNERSHIP") {
            config.verify_ownership = truthy(&value);
        }
        Ok(config)
    }
}

/// Docker terminal backend. Stateless per run; container identity is derived from the command.
#[derive(Debug, Clone)]
pub struct DockerBackend {
    config: DockerConfig,
}

impl DockerBackend {
    pub fn new(config: DockerConfig) -> Self {
        Self { config }
    }

    pub fn from_env() -> Result<Self, String> {
        DockerConfig::from_env().map(Self::new)
    }

    pub fn config(&self) -> &DockerConfig {
        &self.config
    }

    /// Deterministic container name for one command, so a leftover container from a killed run can
    /// be removed by name before the next attempt.
    pub fn container_name(&self, spec: &TerminalSpec) -> String {
        let container_workspace = self.config.container_workspace.to_string_lossy();
        let workspace = self.config.workspace.to_string_lossy();
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for field in [
            self.config.image.as_str(),
            container_workspace.as_ref(),
            workspace.as_ref(),
            spec.command.as_str(),
        ] {
            for byte in field.as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("hermes-{hash:016x}")
    }

    fn argv(&self, spec: &TerminalSpec) -> Result<Vec<String>, TerminalError> {
        let container_workspace =
            container_path(&self.config.container_workspace, "workspace mount")?;

        let network = match self.config.network.as_deref().map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("host") => {
                return Err(TerminalError::InvalidSpec(
                    "docker backend refuses host networking; use `--network none` or a dedicated bridge network"
                        .to_owned(),
                ))
            }
            Some("") | None => "none".to_owned(),
            Some(value) if value.starts_with('-') || has_control(value) => {
                return Err(TerminalError::InvalidSpec(format!(
                    "docker network name {value:?} is not usable"
                )))
            }
            Some(value) => value.to_owned(),
        };

        validate_workspace(&self.config.workspace)?;
        let workspace_text = host_mount_path_text(&self.config.workspace, "workspace")?;

        if self.config.image.trim().is_empty() {
            return Err(TerminalError::InvalidSpec(
                "docker image must not be empty".to_owned(),
            ));
        }

        if let Some(user) = &self.config.user {
            let user = user.trim();
            if user.is_empty()
                || user.starts_with('-')
                || user.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(TerminalError::InvalidSpec(format!(
                    "docker --user value {user:?} is not usable"
                )));
            }
        }

        let name = self.container_name(spec);
        let mut argv: Vec<String> = vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "-i".to_owned(),
            "--name".to_owned(),
            name,
            "--network".to_owned(),
            network,
        ];
        if let Some(user) = &self.config.user {
            argv.push("--user".to_owned());
            argv.push(user.trim().to_owned());
        }
        argv.push("-v".to_owned());
        argv.push(format!(
            "{workspace_text}:{container_workspace}{}",
            if self.config.read_only { ":ro" } else { "" }
        ));
        for mount in &self.config.mounts {
            let host = host_mount_path_text(&mount.host, "mount host")?;
            if !mount.host.is_absolute() {
                return Err(TerminalError::InvalidSpec(format!(
                    "docker mount host {} must be absolute",
                    mount.host.display()
                )));
            }
            validate_mount_host(&mount.host, &self.config.workspace).map_err(|error| {
                TerminalError::InvalidSpec(format!(
                    "docker mount {} -> {} is refused: host path is not inside workspace {}: {error}",
                    mount.host.display(),
                    mount.container.display(),
                    self.config.workspace.display()
                ))
            })?;
            let container = container_path(&mount.container, "mount target")?;
            if posix_path_starts_with(&container_workspace, &container) {
                return Err(TerminalError::InvalidSpec(format!(
                    "docker mount target {container} would shadow the workspace mount {container_workspace}"
                )));
            }
            argv.push("-v".to_owned());
            argv.push(format!(
                "{host}:{container}{}",
                if mount.read_only { ":ro" } else { "" }
            ));
        }

        argv.push("-w".to_owned());
        argv.push(container_workspace);
        for (name, _) in allowlisted_environment(spec) {
            // Name-only: the value rides the docker client's environment, never its argv.
            argv.push("-e".to_owned());
            argv.push(name);
        }
        argv.push(self.config.image.clone());
        argv.push(CONTAINER_SHELL.to_owned());
        argv.push("-c".to_owned());
        argv.push(spec.command.clone());
        Ok(argv)
    }
}

impl TerminalBackend for DockerBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Docker
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if spec.tty {
            return Err(TerminalError::Unsupported {
                backend: BackendKind::Docker,
                feature: "tty",
                reason: "docker pseudo-terminal allocation is not ported in this build; the command was not run with a pty"
                    .to_owned(),
            });
        }
        validate_common_spec(spec)?;
        let argv = self.argv(spec)?;
        let name = self.container_name(spec);

        // A previous run killed before its guard could fire leaves a container under this name.
        cleanup_container(&self.config.executable, &name);
        let _guard = ContainerGuard {
            executable: self.config.executable.clone(),
            name: name.clone(),
        };

        let mut command = Command::new(&self.config.executable);
        command.args(&argv).env_clear().env("PATH", client_path());
        for (name, value) in allowlisted_environment(spec) {
            command.env(name, value);
        }
        let outcome = run_command(command, spec, BackendKind::Docker, &self.config.executable)?;

        if outcome.succeeded() && !self.config.read_only && self.config.verify_ownership {
            if let Some(container_uid) = self.container_uid() {
                if let Some(path) = root_owned_entry(&self.config.workspace, container_uid)? {
                    return Err(TerminalError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "docker backend: workspace {} contains {} owned by uid 0 although the container ran as uid {}; outputs are never chowned automatically",
                            self.config.workspace.display(),
                            path.display(),
                            container_uid
                        ),
                    )));
                }
            }
        }
        Ok(outcome)
    }
}

impl DockerBackend {
    /// The uid the container is expected to write as, when `--user` was configured.
    fn container_uid(&self) -> Option<u32> {
        self.config
            .user
            .as_deref()?
            .split(':')
            .next()?
            .trim()
            .parse()
            .ok()
    }
}

struct ContainerGuard {
    executable: PathBuf,
    name: String,
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        cleanup_container(&self.executable, &self.name);
    }
}

/// `docker rm -f <name>`, bounded. Failures are ignored: cleanup must not turn a command result
/// into a different error, and `--rm` normally already removed the container.
fn cleanup_container(executable: &Path, name: &str) {
    let mut command = Command::new(executable);
    command
        .args(["rm", "-f", name])
        .env_clear()
        .env("PATH", client_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    kill_group_now(child.id());
    let _ = child.wait();
}

fn validate_workspace(workspace: &Path) -> Result<(), TerminalError> {
    if !workspace.is_absolute() {
        return Err(TerminalError::InvalidSpec(format!(
            "docker workspace {} must be absolute",
            workspace.display()
        )));
    }
    match fs::metadata(workspace) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(TerminalError::InvalidCwd {
            path: workspace.to_path_buf(),
            reason: "not a directory".to_owned(),
        }),
        Err(error) => Err(TerminalError::InvalidCwd {
            path: workspace.to_path_buf(),
            reason: error.to_string(),
        }),
    }
}

/// Validate a Docker container path with POSIX rules, independently of the host OS.
///
/// Container paths always use `/`; on Windows `Path::is_absolute` and component parsing follow
/// drive/UNC semantics and would reject `/workspace` or accept Windows forms. The returned value
/// is normalized: trailing slashes, repeated separators and `.` segments are removed.
fn container_path(path: &Path, what: &str) -> Result<String, TerminalError> {
    let text = path
        .to_str()
        .ok_or_else(|| TerminalError::InvalidSpec(format!("docker {what} path is not UTF-8")))?;
    if !text.starts_with('/') {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {text} must be an absolute container path"
        )));
    }
    if let Err(error) = path_safety::refuse_windows_form(text) {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {text} is refused: {error}"
        )));
    }
    if path_safety::has_unsafe_path_chars(text) {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {text} contains control characters"
        )));
    }
    if text.contains(':') {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {text} contains ':'"
        )));
    }
    let trimmed = text.trim_end_matches('/');
    let body = trimmed.strip_prefix('/').unwrap_or("");
    let mut normalized = String::with_capacity(text.len());
    for segment in body.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(TerminalError::InvalidSpec(format!(
                "docker {what} {text} contains a traversal component"
            )));
        }
        normalized.push('/');
        normalized.push_str(segment);
    }
    if normalized.is_empty() {
        // A leading `//` was refused above, so every surviving root form (including `/` and
        // `/./`) refers to the container root.
        if let Some(refusal) = reserved_posix_path("/") {
            return Err(TerminalError::InvalidSpec(format!(
                "docker {what} / is refused: {refusal}"
            )));
        }
    }
    if let Some(refusal) = reserved_posix_path(&normalized) {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {normalized} is refused: {refusal}"
        )));
    }
    Ok(normalized)
}

/// Host mount path text; Windows drive prefixes carry a `:` that `-v` requires, while any other
/// colon would make the `host:container[:mode]` specification ambiguous.
fn host_mount_path_text(path: &Path, what: &str) -> Result<String, TerminalError> {
    let text = path
        .to_str()
        .ok_or_else(|| TerminalError::InvalidSpec(format!("docker {what} path is not UTF-8")))?;
    if host_path_has_delimiter_colon(text) {
        return Err(TerminalError::InvalidSpec(format!(
            "docker {what} {} contains ':' and cannot be expressed as a -v mount",
            path.display()
        )));
    }
    Ok(ordinary_mount_host_text(text).to_owned())
}

/// Docker's `-v` grammar on Windows takes an ordinary drive path; `fs::canonicalize` produces the
/// extended-length `\\?\C:\...` form, so strip that prefix from verbatim disk paths only.
fn ordinary_mount_host_text(text: &str) -> &str {
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                return rest;
            }
        }
    }
    text
}

fn host_path_has_delimiter_colon(text: &str) -> bool {
    #[cfg(windows)]
    {
        let candidate = text
            .strip_prefix(r"\\?\")
            .or_else(|| text.strip_prefix(r"\\.\"))
            .unwrap_or(text);
        let bytes = candidate.as_bytes();
        let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let rest = if drive { &candidate[2..] } else { candidate };
        rest.contains(':')
    }
    #[cfg(not(windows))]
    {
        text.contains(':')
    }
}

#[cfg(unix)]
fn validate_mount_host(host: &Path, workspace: &Path) -> Result<(), String> {
    path_safety::validate_within_dir(host, workspace)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn validate_mount_host(host: &Path, workspace: &Path) -> Result<(), String> {
    let Some(text) = host.to_str() else {
        return Err("host path is not UTF-8".to_owned());
    };
    if path_safety::has_unsafe_path_chars(text) {
        return Err("host path contains control characters".to_owned());
    }
    if host
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("path contains a traversal component".to_owned());
    }
    let root =
        fs::canonicalize(workspace).map_err(|error| format!("{}: {error}", workspace.display()))?;
    let resolved = resolve_host_path(host)?;
    if resolved.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "{} is outside {}",
            resolved.display(),
            root.display()
        ))
    }
}

#[cfg(not(unix))]
fn resolve_host_path(path: &Path) -> Result<PathBuf, String> {
    if let Ok(resolved) = fs::canonicalize(path) {
        return Ok(resolved);
    }
    let mut existing = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("{} is a dangling symlink", existing.display()));
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    return Err(format!("{} has no existing ancestor", path.display()));
                };
                tail.push(name.to_os_string());
                if !existing.pop() {
                    return Err(format!("{} has no existing ancestor", path.display()));
                }
            }
            Err(error) => return Err(format!("{}: {error}", existing.display())),
        }
    }
    let mut resolved =
        fs::canonicalize(&existing).map_err(|error| format!("{}: {error}", existing.display()))?;
    for component in tail.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Why a container path is reserved, or `None` when it is safe to mount.
fn reserved_container_path(path: &Path) -> Option<String> {
    path.to_str().and_then(reserved_posix_path)
}

/// Component-aware POSIX reserved-path check; independent of the host `Path` implementation.
fn reserved_posix_path(text: &str) -> Option<String> {
    if !text.starts_with('/') {
        return Some("container path must be absolute".to_owned());
    }
    let mut components = text.split('/').skip(1).filter(|part| !part.is_empty());
    match components.next() {
        None => Some("the container root would hide the image filesystem".to_owned()),
        Some("proc") => Some("/proc cannot be shadowed".to_owned()),
        Some("sys") => Some("/sys cannot be shadowed".to_owned()),
        Some("dev") => Some("/dev cannot be shadowed".to_owned()),
        _ => None,
    }
}

/// True when `path` equals `prefix` or is nested beneath it, comparing POSIX components.
fn posix_path_starts_with(path: &str, prefix: &str) -> bool {
    let mut path_parts = path.split('/').filter(|part| !part.is_empty());
    for prefix_part in prefix.split('/').filter(|part| !part.is_empty()) {
        if path_parts.next() != Some(prefix_part) {
            return false;
        }
    }
    true
}

fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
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

fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `PATH` for a backend client subprocess, with the same fallback as the local backend.
pub(crate) fn client_path() -> OsString {
    env::var_os("PATH").unwrap_or_else(|| OsString::from(PATH_FALLBACK))
}

/// Names the spec allows the command to inherit, sorted and resolved from this process.
/// `PATH` is excluded: remote shells need the image/host PATH, and local `PATH` is never forwarded.
pub(crate) fn allowlisted_environment(spec: &TerminalSpec) -> Vec<(String, OsString)> {
    let mut names: Vec<&str> = spec
        .env_allowlist
        .iter()
        .map(String::as_str)
        .filter(|name| *name != "PATH")
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter_map(|name| env::var_os(name).map(|value| (name.to_owned(), value)))
        .collect()
}

/// Shared spec validation for remote backends. `tty` is refused by each backend with its own kind.
pub(crate) fn validate_common_spec(spec: &TerminalSpec) -> Result<(), TerminalError> {
    if spec.command.trim().is_empty() {
        return Err(TerminalError::InvalidSpec(
            "command must not be empty".to_owned(),
        ));
    }
    if spec.timeout > MAX_TIMEOUT {
        return Err(TerminalError::InvalidSpec(format!(
            "timeout exceeds the {} second ceiling",
            MAX_TIMEOUT.as_secs()
        )));
    }
    if spec.timeout.is_zero() {
        return Err(TerminalError::InvalidSpec(
            "timeout must be greater than zero".to_owned(),
        ));
    }
    if spec.output_limit_bytes == 0 {
        return Err(TerminalError::InvalidSpec(
            "output_limit_bytes must be greater than zero".to_owned(),
        ));
    }
    for name in &spec.env_allowlist {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(TerminalError::InvalidSpec(format!(
                "environment name {name:?} is not a valid allowlist entry"
            )));
        }
    }
    Ok(())
}

/// Spawn a backend client. On Unix a concurrently written/replaced executable (or a sibling
/// test process holding a writable descriptor across fork) can yield `ETXTBSY` briefly; retry
/// instead of surfacing a spurious transport failure.
pub(crate) fn spawn_retrying_busy(command: &mut Command) -> io::Result<Child> {
    let mut busy_attempts = 0;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(source)
                if source.kind() == io::ErrorKind::ExecutableFileBusy && busy_attempts < 20 =>
            {
                busy_attempts += 1;
                thread::sleep(Duration::from_millis(25));
            }
            Err(source) => return Err(source),
        }
    }
}

/// Spawn a backend client, enforce the deadline by killing its process group, capture both
/// streams and map the exit status. A missing executable is `BackendUnavailable`, not a panic.
pub(crate) fn run_command(
    mut command: Command,
    spec: &TerminalSpec,
    backend: BackendKind,
    executable: &Path,
) -> Result<TerminalOutcome, TerminalError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);

    let started = Instant::now();
    let deadline = started + spec.timeout;
    let mut child = match spawn_retrying_busy(&mut command) {
        Ok(child) => child,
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
    };
    let pid = child.id();
    let limit = spec.output_limit_bytes.max(1);
    let stdout = Arc::new(Mutex::new(BoundedCapture::new(limit)));
    let stderr = Arc::new(Mutex::new(BoundedCapture::new(limit)));

    let mut readers: Vec<JoinHandle<()>> = Vec::with_capacity(2);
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

fn capture(capture: &Arc<Mutex<BoundedCapture>>) -> (String, StreamStats) {
    let capture = lock_mutex(capture);
    (capture.render(), capture.stats())
}

#[cfg(unix)]
fn root_owned_entry(
    workspace: &Path,
    container_uid: u32,
) -> Result<Option<PathBuf>, TerminalError> {
    if container_uid == 0 {
        return Ok(None);
    }
    let mut pending = vec![workspace.to_path_buf()];
    let mut inspected = 0usize;
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            TerminalError::Io(io::Error::new(
                error.kind(),
                format!(
                    "docker backend: cannot certify workspace ownership at {}: {error}",
                    directory.display()
                ),
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(TerminalError::Io)?;
            inspected += 1;
            if inspected > MAX_OWNERSHIP_ENTRIES {
                return Err(TerminalError::Io(io::Error::new(
                    io::ErrorKind::Other,
                    format!(
                        "docker backend: workspace {} exceeds {MAX_OWNERSHIP_ENTRIES} entries; refusing to certify output ownership",
                        workspace.display()
                    ),
                )));
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(TerminalError::Io)?;
            // Symlinks are not followed: a link's target is outside this ownership boundary.
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.uid() == 0 {
                return Ok(Some(path));
            }
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(None)
}

#[cfg(not(unix))]
fn root_owned_entry(
    _workspace: &Path,
    _container_uid: u32,
) -> Result<Option<PathBuf>, TerminalError> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_name_is_stable_and_command_sensitive() {
        let config = DockerConfig {
            user: Some("1000:1000".to_owned()),
            ..DockerConfig::new("alpine", "/tmp")
        };
        let backend = DockerBackend::new(config);
        let first = backend.container_name(&TerminalSpec::new("true"));
        let second = backend.container_name(&TerminalSpec::new("true"));
        let other = backend.container_name(&TerminalSpec::new("false"));
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.starts_with("hermes-"));
        assert_eq!(first.len(), "hermes-".len() + 16);
    }

    #[test]
    fn reserved_paths_are_component_aware() {
        assert!(reserved_container_path(Path::new("/")).is_some());
        assert!(reserved_container_path(Path::new("/proc")).is_some());
        assert!(reserved_container_path(Path::new("/proc/self")).is_some());
        assert!(reserved_container_path(Path::new("/sys/fs")).is_some());
        assert!(reserved_container_path(Path::new("/dev/shm")).is_some());
        assert!(reserved_container_path(Path::new("/procfs")).is_none());
        assert!(reserved_container_path(Path::new("/workspace")).is_none());
        assert!(reserved_container_path(Path::new("workspace")).is_some());
    }

    #[test]
    fn container_paths_follow_posix_rules_on_every_host() {
        assert_eq!(
            container_path(Path::new("/workspace"), "mount target").expect("valid"),
            "/workspace"
        );
        assert_eq!(
            container_path(Path::new("/workspace/data/"), "mount target").expect("trailing slash"),
            "/workspace/data"
        );
        assert_eq!(
            container_path(Path::new("/a//./b"), "mount target").expect("normalized"),
            "/a/b"
        );
        assert!(container_path(Path::new("/procfs"), "mount target").is_ok());
        for refused in [
            "workspace",
            "/a/../b",
            "/proc/../workspace",
            "/./proc/data",
            "/",
            "/.",
            "/proc",
            "/proc/self",
            "/sys/fs",
            "/dev/shm",
            "//workspace",
            r"\workspace",
            "/work:space",
        ] {
            assert!(
                container_path(Path::new(refused), "mount target").is_err(),
                "{refused} must be refused"
            );
        }
        assert!(posix_path_starts_with("/workspace", "/workspace"));
        assert!(posix_path_starts_with("/workspace", "/"));
        assert!(!posix_path_starts_with("/workspace", "/proc"));
        assert!(!posix_path_starts_with("/workspace", "/workspace/sub"));
        assert!(!posix_path_starts_with("/workspace2", "/workspace"));
    }

    #[test]
    fn ownership_check_skips_root_containers() {
        assert_eq!(
            root_owned_entry(Path::new("/nonexistent"), 0).expect("skipped"),
            None
        );
    }
}
