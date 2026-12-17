//! The `device` terminal backend: commands run on the user's paired computer through the desktop
//! bridge.
//!
//! Ported from `terminal_backends/device.py` and `tools/user_device/paths.py`. There is no local
//! subprocess and no fallback to this host: a backend without a paired descriptor is constructed
//! successfully and every `run` returns [`TerminalError::DeviceNotPaired`].
//!
//! Wire contract (shared with `tools/desktop_bridge.rs`): one Unix-socket connection per request,
//! a single JSON line `{"tool":"device.exec","arguments":{...}}`, answered by a single JSON object
//! line. The request carries the device id, a fresh exec id, the command, its timeout and the grant
//! the desktop app minted for this call. An `{"error": ...}` answer or an unreachable socket is a
//! typed [`TerminalError::BackendUnavailable`]; an app refusal is never reported as command output.
//!
//! Paths resolve on the user's computer, never with this host's semantics: `~` is the descriptor's
//! home, a relative path is joined to the device cwd, and a Windows drive path is expressed the way
//! Git Bash sees it (`C:\Users\a\x` ⇄ `/c/Users/a/x`).

use std::env;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::docker::validate_common_spec;
use super::ssh::shell_quote;
use super::streams::BoundedCapture;
use super::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};

/// How every `device.exec` the app never ran begins. Never a process's own output.
pub const NOT_RUN_PREFIX: &str = "[the user's computer did not run this";
/// Extra seconds the app may take to start and answer an exec beyond its own timeout.
const EXEC_GRACE: Duration = Duration::from_secs(30);
const MAX_EXEC_TIMEOUT: u64 = 86_400;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DESCRIPTOR_BYTES: u64 = 64 * 1024;

/// The paired computer as the agent sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDescriptor {
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub home: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub temp_dir: String,
    #[serde(default)]
    pub shell: String,
    #[serde(default)]
    pub shell_available: bool,
}

impl DeviceDescriptor {
    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            device_id: device_id.into(),
            ..Self::default()
        }
    }

    pub fn windows(&self) -> bool {
        self.os.eq_ignore_ascii_case("windows")
    }
}

/// Path resolution on the paired computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePathMap {
    descriptor: DeviceDescriptor,
}

impl DevicePathMap {
    pub fn new(descriptor: DeviceDescriptor) -> Self {
        Self { descriptor }
    }

    pub fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    /// `text` in the device shell's form: a Windows drive maps to `/<drive>/...`, backslashes
    /// become `/`.
    pub fn shell_path(&self, text: &str) -> String {
        shell_path(text, self.descriptor.windows())
    }

    /// A shell-form path as a program on that computer opens it: `/c/Users/a` → `C:/Users/a`.
    pub fn native_path(&self, text: &str) -> String {
        native_path(text, self.descriptor.windows())
    }

    /// Resolve `filepath` on the device: `~` against its home, a relative path against `cwd` (or
    /// the descriptor's cwd/home), normalized without touching this host.
    pub fn resolve(&self, filepath: &str, cwd: Option<&str>) -> String {
        let windows = self.descriptor.windows();
        let home = shell_path(&self.descriptor.home, windows)
            .trim_end_matches('/')
            .to_owned();
        let mut text = shell_path(filepath.trim(), windows);
        if !home.is_empty() && (text == "~" || text.starts_with("~/")) {
            text = format!("{home}{}", &text[1..]);
        }
        if !text.starts_with('/') && !text.starts_with('~') {
            let base_source = cwd
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(&self.descriptor.cwd);
            let base = shell_path(base_source, windows);
            let base = if base.is_empty() { "/" } else { &base };
            text = posix_join(base, &text);
        }
        if text.starts_with('/') {
            normalize_posix(&text)
        } else {
            text
        }
    }
}

fn shell_path(text: &str, windows: bool) -> String {
    if !windows {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'));
    let mut value = if drive {
        let letter = (bytes[0] as char).to_ascii_lowercase();
        let rest = text[2..].trim_start_matches(['\\', '/']);
        format!("/{letter}/{rest}")
    } else {
        text.to_owned()
    };
    value = value.replace('\\', "/");
    value
}

fn native_path(text: &str, windows: bool) -> String {
    if !windows {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        let letter = (bytes[1] as char).to_ascii_uppercase();
        let tail = if bytes.len() > 3 { &text[3..] } else { "" };
        return format!("{letter}:/{tail}");
    }
    text.to_owned()
}

fn posix_join(base: &str, relative: &str) -> String {
    if base == "/" {
        format!("/{relative}")
    } else {
        format!("{}/{relative}", base.trim_end_matches('/'))
    }
}

fn normalize_posix(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Desktop-bridge endpoint plus the paired device descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceBridgeConfig {
    pub socket: PathBuf,
    pub descriptor: DeviceDescriptor,
    /// Grant minted by the app for the current tool call or a standing grant.
    pub grant: Option<String>,
}

impl DeviceBridgeConfig {
    pub fn new(socket: impl AsRef<std::path::Path>, descriptor: DeviceDescriptor) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
            descriptor,
            grant: None,
        }
    }

    pub fn with_grant(mut self, grant: impl Into<String>) -> Self {
        let grant = grant.into();
        self.grant = if grant.trim().is_empty() {
            None
        } else {
            Some(grant)
        };
        self
    }

    /// Resolve from `HERMES_DEVICE_DESCRIPTOR` (inline JSON) or
    /// `HERMES_DEVICE_DESCRIPTOR_FILE`, plus the desktop-bridge socket and `HERMES_DEVICE_GRANT`.
    pub fn from_env() -> Result<Self, String> {
        let descriptor = descriptor_from_env()?.ok_or_else(|| {
            "no device is paired with this profile: set HERMES_DEVICE_DESCRIPTOR or HERMES_DEVICE_DESCRIPTOR_FILE (written when the desktop app pairs); nothing runs on this host instead"
                .to_owned()
        })?;
        if descriptor.device_id.trim().is_empty() {
            return Err(
                "the paired device descriptor has no device_id; nothing runs on this host instead"
                    .to_owned(),
            );
        }
        let grant = env::var("HERMES_DEVICE_GRANT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Ok(Self {
            socket: default_socket_path(),
            descriptor,
            grant,
        })
    }
}

fn descriptor_from_env() -> Result<Option<DeviceDescriptor>, String> {
    if let Some(text) = env::var("HERMES_DEVICE_DESCRIPTOR")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return serde_json::from_str(&text).map(Some).map_err(|error| {
            format!("HERMES_DEVICE_DESCRIPTOR is not a device descriptor: {error}")
        });
    }
    let Some(path) = env::var("HERMES_DEVICE_DESCRIPTOR_FILE")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    let metadata = std::fs::metadata(&path).map_err(|error| {
        format!(
            "device descriptor {} cannot be read: {error}",
            path.display()
        )
    })?;
    if metadata.len() > MAX_DESCRIPTOR_BYTES {
        return Err(format!(
            "device descriptor {} exceeds {MAX_DESCRIPTOR_BYTES} bytes",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "device descriptor {} cannot be read: {error}",
            path.display()
        )
    })?;
    serde_json::from_str(&text).map(Some).map_err(|error| {
        format!(
            "device descriptor {} is not valid JSON: {error}",
            path.display()
        )
    })
}

/// The desktop bridge socket, resolved the same way as `tools/desktop_bridge.rs`.
pub fn default_socket_path() -> PathBuf {
    if let Some(socket) = env::var_os("HERMEX_DESKTOP_BRIDGE_SOCKET")
        .or_else(|| {
            if cfg!(windows) {
                None
            } else {
                env::var_os("HERMES_DESKTOP_BRIDGE_SOCKET")
            }
        })
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(socket);
    }
    let home = crate::home::profile_home_env()
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .or_else(|| {
                    if cfg!(windows) {
                        env::var_os("USERPROFILE")
                    } else {
                        None
                    }
                })
                .filter(|value| !value.is_empty())
                .map(|home| crate::home::default_profile_root(&PathBuf::from(home), cfg!(windows)))
        })
        .unwrap_or_else(|| env::temp_dir().join("hermex-agent-rs"));
    home.join("desktop-bridge").join("host.sock")
}

/// One `device.*` round trip.
pub trait DeviceTransport: Send + Sync {
    fn request(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, DeviceTransportError>;
}

/// Typed transport failures. A refusal is never returned as a command result.
#[derive(Debug)]
pub enum DeviceTransportError {
    /// No live bridge connection accepted the request.
    Unreachable(String),
    /// The app answered with an explicit refusal.
    Refused { code: i32, message: String },
    /// The answer was malformed or the connection ended early.
    Protocol(String),
}

impl fmt::Display for DeviceTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(message) => write!(f, "device bridge unreachable: {message}"),
            Self::Refused { code, message } => {
                write!(f, "device bridge refused ({code}): {message}")
            }
            Self::Protocol(message) => write!(f, "device bridge protocol error: {message}"),
        }
    }
}

impl std::error::Error for DeviceTransportError {}

/// Unix-socket implementation of the desktop bridge contract.
#[derive(Debug, Clone)]
pub struct SocketDeviceTransport {
    socket: PathBuf,
}

impl SocketDeviceTransport {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }
}

#[cfg(unix)]
impl DeviceTransport for SocketDeviceTransport {
    fn request(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, DeviceTransportError> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixStream;

        let unreachable = |message: String| DeviceTransportError::Unreachable(message);
        let mut stream = UnixStream::connect(&self.socket).map_err(|error| {
            unreachable(format!(
                "could not connect to {}: {error}",
                self.socket.display()
            ))
        })?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(|error| unreachable(format!("could not bound bridge I/O: {error}")))?;
        let request = json!({"tool": method, "arguments": params});
        let mut line = serde_json::to_vec(&request)
            .map_err(|error| DeviceTransportError::Protocol(error.to_string()))?;
        line.push(b'\n');
        stream
            .write_all(&line)
            .map_err(|error| unreachable(format!("could not send the request: {error}")))?;
        let mut reader = BufReader::new(stream);
        let mut response = String::new();
        reader
            .by_ref()
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_line(&mut response)
            .map_err(|error| unreachable(format!("no answer within the deadline: {error}")))?;
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(DeviceTransportError::Protocol(
                "response exceeds the size limit".to_owned(),
            ));
        }
        let trimmed = response.trim();
        if trimmed.is_empty() {
            return Err(DeviceTransportError::Protocol("empty response".to_owned()));
        }
        let value: Value = serde_json::from_str(trimmed).map_err(|error| {
            DeviceTransportError::Protocol(format!("answer is not JSON: {error}"))
        })?;
        let Value::Object(object) = value else {
            return Err(DeviceTransportError::Protocol(
                "answer is not a JSON object".to_owned(),
            ));
        };
        if let Some(message) = object.get("error").and_then(Value::as_str) {
            let code = object
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            return Err(DeviceTransportError::Refused {
                code,
                message: message.to_owned(),
            });
        }
        Ok(Value::Object(object))
    }
}

#[cfg(not(unix))]
impl DeviceTransport for SocketDeviceTransport {
    fn request(
        &self,
        _method: &str,
        _params: &Value,
        _timeout: Duration,
    ) -> Result<Value, DeviceTransportError> {
        Err(DeviceTransportError::Unreachable(
            "the device bridge uses a Unix socket, which this host does not provide".to_owned(),
        ))
    }
}

/// Device terminal backend. Construct with [`DeviceBackend::from_env`] or an explicit paired
/// configuration; [`DeviceBackend::unpaired`] is the typed-refusal form.
#[derive(Clone)]
pub struct DeviceBackend {
    config: Option<DeviceBridgeConfig>,
    unpaired_reason: String,
    transport: Arc<dyn DeviceTransport>,
}

impl fmt::Debug for DeviceBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceBackend")
            .field(
                "device_id",
                &self
                    .config
                    .as_ref()
                    .map(|config| &config.descriptor.device_id),
            )
            .field("paired", &self.config.is_some())
            .finish_non_exhaustive()
    }
}

impl DeviceBackend {
    /// A backend that refuses every command because no device is paired.
    pub fn unpaired(reason: impl Into<String>) -> Self {
        Self {
            config: None,
            unpaired_reason: reason.into(),
            transport: Arc::new(SocketDeviceTransport::new(default_socket_path())),
        }
    }

    pub fn paired(config: DeviceBridgeConfig) -> Self {
        let transport = Arc::new(SocketDeviceTransport::new(config.socket.clone()));
        Self {
            config: Some(config),
            unpaired_reason: String::new(),
            transport,
        }
    }

    pub fn with_transport(config: DeviceBridgeConfig, transport: Arc<dyn DeviceTransport>) -> Self {
        Self {
            config: Some(config),
            unpaired_reason: String::new(),
            transport,
        }
    }

    /// Build from the gateway environment. Never falls back to this host.
    pub fn from_env() -> Self {
        match DeviceBridgeConfig::from_env() {
            Ok(config) => Self::paired(config),
            Err(reason) => Self::unpaired(reason),
        }
    }

    pub fn config(&self) -> Option<&DeviceBridgeConfig> {
        self.config.as_ref()
    }

    pub fn descriptor(&self) -> Option<&DeviceDescriptor> {
        self.config.as_ref().map(|config| &config.descriptor)
    }

    /// True when a standing grant lets work outside a tool call proceed without asking.
    pub fn can_run_unasked(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.grant.is_some())
    }

    /// True when an `execute` result is the app's refusal, not the command's own output.
    pub fn not_run(outcome: &TerminalOutcome) -> bool {
        outcome.exit_code == 126 && outcome.stdout.trim_start().starts_with(NOT_RUN_PREFIX)
    }

    fn resolve_cwd(&self, config: &DeviceBridgeConfig, spec: &TerminalSpec) -> Option<String> {
        let cwd = spec.cwd.as_ref()?;
        let map = DevicePathMap::new(config.descriptor.clone());
        Some(map.resolve(&cwd.to_string_lossy(), None))
    }
}

impl TerminalBackend for DeviceBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Device
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if spec.tty {
            return Err(TerminalError::Unsupported {
                backend: BackendKind::Device,
                feature: "tty",
                reason: "the desktop app runs each exec with its POSIX shell and no pty; the command was not run"
                    .to_owned(),
            });
        }
        let Some(config) = self.config.as_ref() else {
            return Err(TerminalError::DeviceNotPaired {
                reason: self.unpaired_reason.clone(),
            });
        };
        validate_common_spec(spec)?;
        let command = match self.resolve_cwd(config, spec) {
            Some(cwd) => format!("cd {} && {}", shell_quote(&cwd), spec.command),
            None => spec.command.clone(),
        };
        let exec_id = format!(
            "{:016x}{:016x}",
            rand::random::<u64>(),
            rand::random::<u64>()
        );
        let timeout_s = spec.timeout.as_secs().clamp(1, MAX_EXEC_TIMEOUT);
        let mut params = json!({
            "device_id": config.descriptor.device_id.clone(),
            "exec_id": exec_id,
            "command": command,
            "login": false,
            "timeout_s": timeout_s,
        });
        if let Some(grant) = &config.grant {
            params["grant"] = Value::String(grant.clone());
        }
        let started = std::time::Instant::now();
        let deadline = spec.timeout.saturating_add(EXEC_GRACE);
        let answer = self
            .transport
            .request("device.exec", &params, deadline)
            .map_err(|error| match error {
                DeviceTransportError::Unreachable(reason) => TerminalError::BackendUnavailable {
                    backend: BackendKind::Device,
                    reason,
                },
                DeviceTransportError::Refused { code, message } => {
                    TerminalError::BackendUnavailable {
                        backend: BackendKind::Device,
                        reason: format!("the desktop app refused the exec ({code}): {message}"),
                    }
                }
                DeviceTransportError::Protocol(message) => TerminalError::BackendUnavailable {
                    backend: BackendKind::Device,
                    reason: message,
                },
            })?;

        let mut output = answer
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let app_truncated = answer
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if app_truncated {
            output = format!("[earlier output was cut by the Hermes Desktop app]\n{output}");
        }
        let exit_code = answer
            .get("exit_code")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let stderr = answer
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let stderr_bytes = stderr.len() as u64;

        let mut capture = BoundedCapture::new(spec.output_limit_bytes.max(1));
        capture.push(output.as_bytes());
        let stats = capture.stats();
        Ok(TerminalOutcome {
            stdout: capture.render(),
            stderr,
            exit_code,
            signal: None,
            timed_out: false,
            stdout_truncated: app_truncated || stats.truncated,
            stderr_truncated: false,
            stdout_bytes: stats.total_bytes,
            stderr_bytes,
            duration: started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_descriptor() -> DeviceDescriptor {
        DeviceDescriptor {
            device_id: "dev-1".to_owned(),
            os: "windows".to_owned(),
            home: "C:\\Users\\ada".to_owned(),
            cwd: "C:\\work".to_owned(),
            temp_dir: "C:\\Temp".to_owned(),
            shell: "bash".to_owned(),
            shell_available: true,
            ..DeviceDescriptor::default()
        }
    }

    #[test]
    fn windows_drive_paths_round_trip() {
        let map = DevicePathMap::new(windows_descriptor());
        assert_eq!(
            map.shell_path("C:\\Users\\ada\\x.txt"),
            "/c/Users/ada/x.txt"
        );
        assert_eq!(map.native_path("/c/Users/ada/x.txt"), "C:/Users/ada/x.txt");
        assert_eq!(map.resolve("x.txt", None), "/c/work/x.txt");
        assert_eq!(
            map.resolve("C:\\Users\\ada\\x.txt", None),
            "/c/Users/ada/x.txt"
        );
    }

    #[test]
    fn tilde_and_relative_paths_resolve_on_the_device() {
        let map = DevicePathMap::new(DeviceDescriptor {
            home: "/home/ada".to_owned(),
            cwd: "/work".to_owned(),
            ..DeviceDescriptor::new("dev-2")
        });
        assert_eq!(map.resolve("~/projects", None), "/home/ada/projects");
        assert_eq!(map.resolve("a/../b", None), "/work/b");
        assert_eq!(map.resolve("~/../etc", None), "/home/etc");
        assert_eq!(map.resolve("/absolute", None), "/absolute");
        assert_eq!(map.resolve("~other/x", None), "~other/x");
    }

    #[test]
    fn unpaired_backend_refuses_typed() {
        let backend = DeviceBackend::unpaired("no route");
        let error = backend
            .run(&TerminalSpec::new("true"))
            .expect_err("unpaired must refuse");
        assert!(
            matches!(error, TerminalError::DeviceNotPaired { .. }),
            "{error}"
        );
    }

    #[test]
    fn not_run_detection_is_strict() {
        let mut outcome = TerminalOutcome {
            stdout: NOT_RUN_PREFIX.to_owned() + ": it has not allowed this action]",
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
        assert!(DeviceBackend::not_run(&outcome));
        outcome.exit_code = 0;
        assert!(!DeviceBackend::not_run(&outcome));
    }
}
