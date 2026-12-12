//! Bounded local `execute_code` capability.
//!
//! Based on the pinned oracle's `tools/code_execution_tool.py`,
//! `tools/code_execution_env.py`, and `tools/code_execution_rpc.py` at
//! `v1.0.2` (`750c82d8c6ea29fe0d431cd71d4baef86692eb64`). This candidate is
//! deliberately smaller than the oracle:
//!
//! - It runs exactly one Python process per call inside a fresh Linux
//!   bubblewrap sandbox with new user, IPC, PID, network, UTS, and mount
//!   namespaces. There is no persistent kernel, no remote backend, no MCP or
//!   plugin loading, no PTY, and no background terminal. Bubblewrap is
//!   mandatory: if `/usr/bin/bwrap` (or the explicitly configured binary) is
//!   missing, cannot create the required namespaces, or the sandboxed
//!   interpreter probe fails, the call is refused before any script runs.
//!   Unsupported platforms fail closed; this is not a Windows backend.
//! - The child environment is rebuilt from an explicit non-secret allowlist.
//!   No ambient `HERMES_*`, provider key, token, password, or other credential
//!   name is inherited. `PATH` is rebuilt from the mounted interpreter/runtime
//!   directories. The RPC capability is delivered on the child's stdin as a
//!   one-call configuration line, not through an environment variable or a
//!   readable path.
//! - The sandbox sees read-only runtime/interpreter mounts, the private
//!   per-call directory, and the explicit script workspace (the operator's
//!   `HERMES_EXECUTE_CODE_CWD`, or the private directory). Host `/home` (except
//!   the interpreter prefix), `/root`, `/etc` credential data, `/proc` host
//!   state, `/sys`, devices, and the ambient network are not mounted. `/proc`
//!   is a fresh namespace procfs; `/dev` is bubblewrap's minimal device set.
//! - Scripts may call `read_file`, `write_file`, `search_files`, `patch`, and
//!   foreground `terminal` through a private file-based RPC bridge. The file
//!   tools are the existing Rust handlers confined to the script's working
//!   directory; `terminal` is a bounded foreground shell inside the same
//!   sandbox. Web stubs return a structured `not_implemented` result and never
//!   touch the network.
//! - The capability is not in the default production registry. A gateway
//!   session must negotiate the separate `code_execution` toolset explicitly;
//!   `clarify` never implies it. A plain `hermes tools call execute_code`
//!   remains a catalogued `not_implemented` refusal.
//! - Timeout, cancellation, output caps, tool-call budget, script size, RPC
//!   capability, request/response sizes, and the private sandbox path are
//!   checked before or while the child runs. The complete bubblewrap job is
//!   killed and reaped on success, error, timeout, cancellation, and malformed
//!   RPC; capture readers are joined deterministically. `--die-with-parent`
//!   and a process group bound every exit path, including normal parent exit.
//!
//! This is an OS-enforced local sandbox, but it is not the oracle's full
//! approval, identity, secret-sanitizer, container, or remote-backend design.
//! The explicit session capability remains the authorization boundary; the
//! sandbox is the confinement boundary. The oracle's whole-script approval
//! flow, lifecycle identity probe, persistent kernel, remote/container
//! backends, web tools, and general secret redaction of arbitrary script
//! output are not implemented in this wave. A conservative textual lifecycle
//! guard refuses obvious gateway restart/stop and interpreter-kill commands
//! (including through `os.system`, `subprocess`, `exec`, or `terminal`), and a
//! strict terminal policy refuses background/persistence/signalling commands
//! and absolute paths outside the mounted workspace; those text checks are
//! defense in depth, not the confinement boundary.

use super::{
    filesystem, DispatchLimits, DispatchRequest, DispatchStatus, PropertySchema, RegistryError,
    Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry, ToolRuntime, ToolSchema,
};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[cfg(target_os = "linux")]
use rustix::fs::{self as rfs, AtFlags, Dir, Mode, OFlags};
#[cfg(target_os = "linux")]
use rustix::process::{kill_process_group, Pid, Signal};

/// The explicit gateway session capability for this lane. It is intentionally
/// separate from [`super::CLARIFY_TOOLSET`].
pub const CODE_EXECUTION_TOOLSET: &str = "code_execution";

/// Longest accepted script, in bytes. The dispatch argument cap is the outer
/// bound; this keeps the handler's contract explicit.
pub const MAX_EXECUTE_CODE_SCRIPT_BYTES: usize = 12 * 1024;

/// Oracle default (and maximum in this candidate) wall time for one call.
pub const EXECUTE_CODE_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum tool calls a script may dispatch.
pub const MAX_EXECUTE_CODE_TOOL_CALLS: usize = 50;

/// Maximum stdout bytes kept inline (head/tail split).
pub const MAX_EXECUTE_CODE_STDOUT_BYTES: usize = 50_000;

/// Maximum stderr bytes kept inline (head/tail split).
pub const MAX_EXECUTE_CODE_STDERR_BYTES: usize = 10_000;

/// The complete local RPC allow-list. Sorted for deterministic errors.
pub const EXECUTE_CODE_LOCAL_TOOLS: &[&str] = &[
    "patch",
    "read_file",
    "search_files",
    "terminal",
    "write_file",
];

const STDOUT_HEAD_BYTES: usize = MAX_EXECUTE_CODE_STDOUT_BYTES * 2 / 5;
const STDERR_HEAD_BYTES: usize = MAX_EXECUTE_CODE_STDERR_BYTES * 2 / 5;
const MAX_TERMINAL_COMMAND_BYTES: usize = 8 * 1024;
const MAX_TERMINAL_SECONDS: u64 = 30;
const MAX_RPC_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RPC_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_RPC_QUEUE_ENTRIES: usize = 32;
const RPC_POLL_INTERVAL: Duration = Duration::from_millis(5);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const RESULT_MARGIN: Duration = Duration::from_millis(75);
const INTERPRETER_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TOOL_ERRORS_IN_RESULT: usize = 5;
const MAX_TOOL_ERROR_CHARS: usize = 300;
const MAX_TOOL_LOG_ENTRIES: usize = 64;
const EXECUTE_CODE_STUB: &str = include_str!("execute_code_stub.py");

/// Hard per-process resource limits installed by the sandbox wrapper before
/// the interpreter or shell is exec'd. The wrapper and the kernel enforce
/// these; a script cannot raise the hard limits.
const SANDBOX_RUNTIME_WRAPPER: &str = r#"import os, resource, sys
LIMITS = (
    (resource.RLIMIT_CPU, 300),
    (resource.RLIMIT_FSIZE, 128 * 1024 * 1024),
    (resource.RLIMIT_CORE, 0),
    (resource.RLIMIT_NOFILE, 256),
    (resource.RLIMIT_NPROC, 128),
)
for limit, value in LIMITS:
    try:
        resource.setrlimit(limit, (value, value))
    except (OSError, ValueError) as error:
        sys.stderr.write("HERMES_SANDBOX_LIMIT_ERROR: " + str(error) + "\n")
        raise SystemExit(125)
mode = sys.argv[1]
if mode == "script":
    os.execv(sys.executable, [sys.executable, "-B", "-u", sys.argv[2]])
elif mode == "probe":
    os.execv(sys.executable, [sys.executable, "-B", "-c", sys.argv[2]])
elif mode == "shell":
    os.execv("/bin/sh", ["/bin/sh", "-c", sys.argv[2]])
else:
    raise SystemExit(126)
"#;

const SANDBOX_PROBE_CODE: &str = concat!(
    "import sys\n",
    "print('HERMES_SANDBOX_OK' if sys.version_info >= (3, 8) else 'HERMES_SANDBOX_OLD')\n",
    "raise SystemExit(0 if sys.version_info >= (3, 8) else 1)\n",
);

const EXECUTE_CODE_DESCRIPTION: &str = concat!(
    "Run one bounded Python 3 script that can call a small set of Hermes tools programmatically. ",
    "Use it for logic between several read/write/search/terminal calls, not as a persistent kernel.\n\n",
    "Available inside the script: read_file(path, offset=1, limit=2000), ",
    "write_file(path, content), search_files(pattern, target='content', path='.', ...), ",
    "patch(path, old_string, new_string, replace_all=False), and ",
    "terminal(command, timeout=None, workdir=None). Import them from hermes_tools; ",
    "json_parse, shell_quote, and retry helpers are also available. ",
    "File tools are confined to the script's working directory; terminal is foreground-only ",
    "and runs inside the same sandbox.\n\n",
    "Scripts run in a fresh Linux bubblewrap sandbox with private user/IPC/PID/network/UTS/mount ",
    "namespaces, read-only interpreter/runtime mounts, a private per-call directory, and the ",
    "explicit script workspace as the only writable host path. Host home (except the interpreter ",
    "prefix), credentials, devices, ambient network, and other host paths are not mounted. ",
    "When the operator sets HERMES_EXECUTE_CODE_CWD, that existing directory (resolved ",
    "canonically) is used; if it is missing, the private directory is used and the result reports ",
    "cwd_fallback. There is no persistent state: variables do not survive calls and reset is a no-op.\n\n",
    "Limits: 300 second ceiling (or the caller's shorter deadline), 50 tool calls, 50 KB stdout ",
    "and 10 KB stderr kept inline with head/tail truncation metadata, and kernel-enforced CPU/file/",
    "process/fd limits. The sandbox backend is required; if bubblewrap or the namespaces are ",
    "unavailable on this platform, execute_code refuses before running any script. No web tools, ",
    "external network, credentials, MCP/plugins, PTY/background terminal, remote backend, or ",
    "approval prompt are available in this candidate; unsupported calls fail with not_implemented. ",
    "This is not a Windows backend and does not claim full oracle parity."
);

/// Explicit configuration for one execute_code capability registry.
///
/// `from_env` reads only non-secret operator paths
/// (`HERMES_EXECUTE_CODE_PYTHON`, `HERMES_EXECUTE_CODE_CWD`,
/// `HERMES_EXECUTE_CODE_TMPDIR`, `HERMES_EXECUTE_CODE_BWRAP`). Deterministic
/// tests construct the config directly instead of mutating process
/// environment.
#[derive(Clone, Debug, Default)]
pub struct CodeExecutionConfig {
    python: Option<PathBuf>,
    cwd: Option<PathBuf>,
    private_root: Option<PathBuf>,
    bwrap: Option<PathBuf>,
    max_tool_calls: usize,
}

impl CodeExecutionConfig {
    /// Read the explicit operator path seams. Empty values count as unset.
    pub fn from_env() -> Self {
        Self {
            python: env_path("HERMES_EXECUTE_CODE_PYTHON"),
            cwd: env_path("HERMES_EXECUTE_CODE_CWD"),
            private_root: env_path("HERMES_EXECUTE_CODE_TMPDIR"),
            bwrap: env_path("HERMES_EXECUTE_CODE_BWRAP"),
            max_tool_calls: MAX_EXECUTE_CODE_TOOL_CALLS,
        }
    }

    /// Use an explicit interpreter. It must be an absolute executable path and
    /// must pass the Python 3.8+ probe inside the sandbox; there is no fallback
    /// to PATH.
    pub fn with_python(mut self, path: impl Into<PathBuf>) -> Self {
        self.python = Some(path.into());
        self
    }

    /// Start scripts in this directory (canonicalized). A missing directory
    /// falls back to the private per-call directory and is reported.
    pub fn with_cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.cwd = Some(path.into());
        self
    }

    /// Create the private per-call directory under this existing base. This is
    /// an operator/test seam; the sandbox itself is always a fresh 0700 child.
    pub fn with_private_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.private_root = Some(path.into());
        self
    }

    /// Use an explicit bubblewrap binary. It must be an absolute executable
    /// path and pass a real namespace probe; there is no fallback.
    pub fn with_bwrap(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap = Some(path.into());
        self
    }

    /// Lower the tool-call budget for this runtime. Values above the oracle
    /// ceiling are clamped; zero means the default.
    pub fn with_max_tool_calls(mut self, max_tool_calls: usize) -> Self {
        self.max_tool_calls = max_tool_calls;
        self
    }

    fn tool_call_budget(&self) -> usize {
        if self.max_tool_calls == 0 {
            MAX_EXECUTE_CODE_TOOL_CALLS
        } else {
            self.max_tool_calls.min(MAX_EXECUTE_CODE_TOOL_CALLS)
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Register `execute_code` in an explicit capability registry.
///
/// The tool is not part of [`super::production_registry`]; only
/// [`super::gateway_registry_for_toolsets`] calls this after the authenticated
/// session negotiated [`CODE_EXECUTION_TOOLSET`]. The schema and `Scope::Local`
/// check run before the handler, and the handler independently validates the
/// script, sandbox backend, interpreter, cwd, timeout, output caps, and RPC
/// surface.
pub fn register_code_execution_tool(
    registry: &mut ToolRegistry,
    config: CodeExecutionConfig,
) -> Result<(), RegistryError> {
    let schema = ToolSchema::new()
        .property_documented(
            "code",
            PropertySchema::string(1, MAX_EXECUTE_CODE_SCRIPT_BYTES),
            "Python source to execute. Print the result you need to stdout.",
        )
        .property_default(
            "reset",
            PropertySchema::boolean(),
            "Accepted for oracle-shape compatibility; this candidate has no persistent state to discard.",
            json!(false),
        )
        .require("code");
    let config = Arc::new(config);
    registry.register_with_timeout(
        "execute_code",
        EXECUTE_CODE_DESCRIPTION,
        schema,
        &[Scope::Local],
        move |context, arguments| execute_code_handler(&config, context, arguments),
        Some(EXECUTE_CODE_TIMEOUT),
    )?;
    registry.set_timeout_ceiling("execute_code", EXECUTE_CODE_TIMEOUT)
}

fn execute_code_handler(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let code = arguments
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ToolError::invalid_argument("execute_code requires a string 'code' parameter")
        })?;
    if code.trim().is_empty() {
        return Err(ToolError::invalid_argument(
            "No code provided. execute_code requires a non-empty 'code' parameter containing Python source. To run shell commands, use terminal(command=...) instead.",
        ));
    }
    if code.len() > MAX_EXECUTE_CODE_SCRIPT_BYTES {
        return Err(ToolError::new(
            ToolErrorCode::ArgumentLimit,
            format!("execute_code script exceeds the {MAX_EXECUTE_CODE_SCRIPT_BYTES} byte limit"),
        ));
    }
    if let Some(message) = lifecycle_rejection(code) {
        return Err(ToolError::handler(message));
    }
    let reset = arguments
        .get("reset")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // The backend is resolved and probed before the private directory or any
    // interpreter is spawned. There is no unsandboxed fallback.
    let backend = SandboxBackend::resolve(config, context)?;
    context.check()?;
    let sandbox = Sandbox::create(config, &backend, code)?;
    let (cwd, cwd_source, cwd_fallback) = resolve_script_cwd(config, &sandbox)?;
    let interpreter = resolve_interpreter(config, &sandbox, context)?;
    context.check()?;

    let tool_root = cwd.clone();
    let internal = build_internal_runtime(&tool_root)?;
    let mut rpc = RpcService::new(
        context,
        internal,
        &sandbox,
        tool_root,
        interpreter.clone(),
        config.tool_call_budget(),
    );

    let mut command = sandbox.command(&interpreter, &cwd, SandboxMode::Script)?;
    command.stdin(Stdio::piped());
    let mut child = ChildGuard::spawn(command).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not start the sandboxed interpreter: {error}"
        ))
    })?;
    if let Some(mut stdin) = child.take_stdin() {
        let config_line = sandbox.rpc_config_line();
        let written = stdin
            .write_all(config_line.as_bytes())
            .and_then(|()| stdin.flush());
        drop(stdin);
        if let Err(error) = written {
            // A script that fails to parse can exit before importing
            // hermes_tools and before reading stdin. That is a script error,
            // not a sandbox failure: keep the child's captured stderr.
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                child.terminate();
                return Err(ToolError::handler(format!(
                    "execute_code could not deliver the sandbox RPC capability: {error}"
                )));
            }
        }
    } else {
        child.terminate();
        return Err(ToolError::internal(
            "execute_code lost its capability stdin pipe",
        ));
    }

    let stdout = match child.take_stdout() {
        Some(stdout) => stdout,
        None => {
            child.terminate();
            return Err(ToolError::internal("execute_code lost its stdout pipe"));
        }
    };
    let stderr = match child.take_stderr() {
        Some(stderr) => stderr,
        None => {
            child.terminate();
            return Err(ToolError::internal("execute_code lost its stderr pipe"));
        }
    };
    let stdout_reader = match spawn_capture_reader(
        "execute-code-stdout",
        stdout,
        MAX_EXECUTE_CODE_STDOUT_BYTES,
        STDOUT_HEAD_BYTES,
    ) {
        Ok(reader) => reader,
        Err(error) => {
            child.terminate();
            return Err(error);
        }
    };
    let stderr_reader = match spawn_capture_reader(
        "execute-code-stderr",
        stderr,
        MAX_EXECUTE_CODE_STDERR_BYTES,
        STDERR_HEAD_BYTES,
    ) {
        Ok(reader) => reader,
        Err(error) => {
            child.terminate();
            let _ = stdout_reader.join();
            return Err(error);
        }
    };

    let exec_start = Instant::now();
    let deadline = exec_start
        + context
            .remaining()
            .min(EXECUTE_CODE_TIMEOUT)
            .max(Duration::from_millis(1));
    let mut timed_out = false;
    let exit_status = loop {
        if context.is_cancelled() {
            child.terminate();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "execute_code cancelled; the sandbox job was killed",
            ));
        }
        match child.try_wait() {
            Ok(Some(_status)) => {
                child.reap();
                break Some(_status);
            }
            Ok(None) => {}
            Err(error) => {
                child.terminate();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for the sandboxed interpreter: {error}"
                )));
            }
        }
        if Instant::now() + RESULT_MARGIN >= deadline {
            timed_out = true;
            child.terminate();
            break None;
        }
        if let Err(error) = rpc.service() {
            child.terminate();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(error);
        }
        thread::sleep(RPC_POLL_INTERVAL);
    };

    let stdout_capture = stdout_reader.join();
    let stderr_capture = stderr_reader.join();
    let stdout_rendered = render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
    let stderr_rendered = render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
    let mut output = stdout_rendered.text;
    if !stderr_rendered.text.is_empty() {
        output.push_str("\n--- stderr ---\n");
        output.push_str(&stderr_rendered.text);
    }

    let duration_seconds = round_seconds(exec_start.elapsed());
    let (status, exit_code, error) = if timed_out {
        let timeout_seconds = round_seconds(deadline.saturating_duration_since(exec_start));
        let message = format!("Script timed out after {timeout_seconds}s and was killed.");
        let notice = format!("\n\n⏰ {message}");
        if output.is_empty() {
            output = format!("⏰ {message}");
        } else {
            output.push_str(&notice);
        }
        ("timeout", -1i64, Some(message))
    } else {
        let status = exit_status;
        let exit_code = status.and_then(|status| status.code()).unwrap_or(-1) as i64;
        if exit_code == 0 {
            ("success", exit_code, None)
        } else {
            let message = match status.and_then(|status| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal()
                }
                #[cfg(not(unix))]
                {
                    let _ = status;
                    None
                }
            }) {
                Some(signal) => format!("Script terminated by signal {signal}"),
                None => format!("Script exited with code {exit_code}"),
            };
            ("error", exit_code, Some(message))
        }
    };

    redact_in_place(&mut output, &sandbox.token);
    let mut errors = std::mem::take(&mut rpc.errors);
    for error in &mut errors {
        redact_json_value(error, &sandbox.token);
    }

    let mut result = json!({
        "status": status,
        "output": output,
        "exit_code": exit_code,
        "tool_calls_made": rpc.calls,
        "duration_seconds": duration_seconds,
        "stdout_truncated": stdout_rendered.truncated,
        "stdout_bytes_captured": stdout_rendered.captured,
        "stdout_bytes_total": stdout_rendered.total,
        "stdout_bytes_omitted": stdout_rendered.omitted,
        "stderr_truncated": stderr_rendered.truncated,
        "stderr_bytes_captured": stderr_rendered.captured,
        "stderr_bytes_total": stderr_rendered.total,
        "stderr_bytes_omitted": stderr_rendered.omitted,
        "cwd": cwd.to_string_lossy(),
        "cwd_source": cwd_source,
        "sandbox": {
            "backend": "bubblewrap",
            "namespaces": ["user", "mount", "pid", "net", "ipc", "uts"],
            "network": "none",
            "host_home": "not-mounted",
            "capability": "stdin-one-call"
        },
        "kernel": {
            "persistent": false,
            "reused": false,
            "mode": "per-call",
            "state_reset": false,
            "reset_requested": reset,
            "note": "this candidate has no persistent kernel; every call starts a fresh sandboxed process"
        }
    });
    if let Some(message) = error {
        result["error"] = json!(message);
    }
    if let Some(fallback) = cwd_fallback {
        result["cwd_fallback"] = json!(fallback);
    }
    if !errors.is_empty() {
        result["tool_errors"] = json!(errors);
    }
    redact_json_value(&mut result, &sandbox.token);
    Ok(result)
}

fn round_seconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

// ── Sandbox backend and mounts ──────────────────────────────────────────────

#[derive(Clone, Debug)]
struct SandboxBackend {
    bwrap: PathBuf,
}

impl SandboxBackend {
    fn resolve(config: &CodeExecutionConfig, context: &ToolContext) -> Result<Self, ToolError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, context);
            return Err(ToolError::handler(
                "execute_code has no OS-enforced sandbox on this platform. It refuses to run unsandboxed; a Linux bubblewrap backend is required and no Windows job/app-container backend is implemented.",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let path = resolve_backend_path(config)?;
            let backend = Self { bwrap: path };
            backend.probe(context)?;
            Ok(backend)
        }
    }

    #[cfg(target_os = "linux")]
    fn probe(&self, context: &ToolContext) -> Result<(), ToolError> {
        let mut command = Command::new(&self.bwrap);
        push_namespace_args(&mut command);
        command.arg("--ro-bind").arg("/usr").arg("/usr");
        if Path::new("/usr/bin").is_dir() {
            command.arg("--symlink").arg("usr/bin").arg("/bin");
        }
        if Path::new("/usr/sbin").is_dir() {
            command.arg("--symlink").arg("usr/sbin").arg("/sbin");
        }
        if Path::new("/usr/lib").is_dir() {
            command.arg("--symlink").arg("usr/lib").arg("/lib");
        }
        if Path::new("/usr/lib64").is_dir() {
            command.arg("--symlink").arg("usr/lib64").arg("/lib64");
        }
        if Path::new("/etc/ld.so.cache").is_file() {
            command
                .arg("--ro-bind")
                .arg("/etc/ld.so.cache")
                .arg("/etc/ld.so.cache");
        }
        command.args(["--proc", "/proc", "--dev", "/dev", "--"]);
        command.arg("/bin/true");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        let mut child = ChildGuard::spawn(command).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not execute bubblewrap '{}': {error}",
                self.bwrap.display()
            ))
        })?;
        let stderr = match child.take_stderr() {
            Some(stderr) => stderr,
            None => {
                child.terminate();
                return Err(ToolError::internal(
                    "execute_code lost the bubblewrap probe stderr pipe",
                ));
            }
        };
        let reader = match spawn_capture_reader(
            "execute-code-bwrap-probe",
            stderr,
            MAX_EXECUTE_CODE_STDERR_BYTES,
            STDERR_HEAD_BYTES,
        ) {
            Ok(reader) => reader,
            Err(error) => {
                child.terminate();
                return Err(error);
            }
        };
        let window = SANDBOX_PROBE_TIMEOUT.min(context.remaining().saturating_sub(RESULT_MARGIN));
        if window.is_zero() {
            child.terminate();
            let _ = reader.join();
            return Err(ToolError::new(
                ToolErrorCode::Timeout,
                "execute_code has no remaining deadline to probe the sandbox backend",
            ));
        }
        let deadline = Instant::now() + window;
        let status = loop {
            if let Err(error) = context.check() {
                child.terminate();
                let _ = reader.join();
                return Err(error);
            }
            match child.try_wait() {
                Ok(Some(_status)) => {
                    child.reap();
                    break Some(_status);
                }
                Ok(None) => {}
                Err(error) => {
                    child.terminate();
                    let _ = reader.join();
                    return Err(ToolError::handler(format!(
                        "execute_code could not wait for the bubblewrap probe: {error}"
                    )));
                }
            }
            if Instant::now() >= deadline {
                child.terminate();
                break None;
            }
            thread::sleep(WAIT_POLL_INTERVAL);
        };
        let capture = reader.join();
        let detail = String::from_utf8_lossy(&capture.bytes()).into_owned();
        match status {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(ToolError::handler(format!(
                "execute_code refuses to run: bubblewrap cannot create the required user/mount/PID/network namespaces (probe exit {}): {}",
                status.code().unwrap_or(-1),
                truncate_chars(detail.trim(), 500)
            ))),
            None => Err(ToolError::handler(format!(
                "execute_code refuses to run: the bubblewrap sandbox probe timed out after {}s",
                window.as_secs()
            ))),
        }
    }
}

fn resolve_backend_path(config: &CodeExecutionConfig) -> Result<PathBuf, ToolError> {
    if let Some(explicit) = &config.bwrap {
        if !explicit.is_absolute() {
            return Err(ToolError::handler(format!(
                "HERMES_EXECUTE_CODE_BWRAP '{}' must be an absolute path",
                explicit.display()
            )));
        }
        return validate_sandbox_binary(explicit);
    }
    for candidate in ["/usr/bin/bwrap", "/usr/local/bin/bwrap"] {
        let path = Path::new(candidate);
        if path.exists() {
            return validate_sandbox_binary(path);
        }
    }
    Err(ToolError::handler(
        "execute_code requires the bubblewrap sandbox binary (default /usr/bin/bwrap, or the absolute HERMES_EXECUTE_CODE_BWRAP path). It refuses to run unsandboxed and does not search PATH.",
    ))
}

fn validate_sandbox_binary(path: &Path) -> Result<PathBuf, ToolError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code sandbox binary '{}' is unavailable: {error}; refusing to run unsandboxed",
            path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ToolError::handler(format!(
            "execute_code sandbox binary '{}' is unavailable: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "execute_code sandbox binary '{}' is not a regular file",
            canonical.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ToolError::handler(format!(
                "execute_code sandbox binary '{}' is not executable",
                canonical.display()
            )));
        }
    }
    Ok(canonical)
}

fn push_namespace_args(command: &mut Command) {
    command.args([
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-uts",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--hostname",
        "hermes-execute-code",
    ]);
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .and_then(|path| fs::canonicalize(path).ok())
}

fn validate_bind_root(root: &Path) -> Result<(), ToolError> {
    if !root.is_absolute() || root == Path::new("/") {
        return Err(ToolError::handler(format!(
            "execute_code refuses to mount unsafe read-only root '{}'",
            root.display()
        )));
    }
    if let Some(home) = home_directory() {
        if root == home || home.starts_with(root) {
            return Err(ToolError::handler(format!(
                "execute_code refuses to mount '{}' because it exposes the host home directory",
                root.display()
            )));
        }
    }
    for sensitive in [
        "/home", "/root", "/etc", "/var", "/tmp", "/run", "/proc", "/sys", "/dev", "/boot",
    ] {
        if root == Path::new(sensitive) {
            return Err(ToolError::handler(format!(
                "execute_code refuses to mount broad host root '{}'",
                root.display()
            )));
        }
    }
    Ok(())
}

fn validate_workspace_bind(path: &Path) -> Result<(), ToolError> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(ToolError::handler(
            "execute_code refuses to bind the host root as its writable workspace",
        ));
    }
    if let Some(home) = home_directory() {
        if path == home || home.starts_with(path) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace '{}' because it exposes the host home directory; choose a project subdirectory",
                path.display()
            )));
        }
    }
    for sensitive in ["/proc", "/sys", "/dev", "/boot"] {
        if path == Path::new(sensitive) || path.starts_with(sensitive) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace '{}' inside a host system tree",
                path.display()
            )));
        }
    }
    Ok(())
}

fn interpreter_mount_roots(interpreter: &Path) -> Result<Vec<PathBuf>, ToolError> {
    let parent = interpreter
        .parent()
        .ok_or_else(|| ToolError::handler("execute_code interpreter has no parent directory"))?;
    let mut roots = vec![parent.to_path_buf()];
    let prefix = if parent.file_name().and_then(|name| name.to_str()) == Some("bin") {
        parent.parent().unwrap_or(parent).to_path_buf()
    } else {
        parent.to_path_buf()
    };
    roots.push(prefix.clone());
    if let Ok(contents) = fs::read_to_string(prefix.join("pyvenv.cfg")) {
        for line in contents.lines() {
            let Some(raw) = line
                .strip_prefix("home = ")
                .or_else(|| line.strip_prefix("home="))
            else {
                continue;
            };
            let home = raw.trim();
            if home.is_empty() {
                continue;
            }
            let home = PathBuf::from(home);
            let base = home
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(|| home.parent().map(Path::to_path_buf));
            if let Some(base) = base {
                roots.push(base);
            }
        }
    }
    let mut canonical = Vec::new();
    for root in roots {
        let root = fs::canonicalize(&root).map_err(|error| {
            ToolError::handler(format!(
                "execute_code cannot mount interpreter runtime '{}': {error}",
                root.display()
            ))
        })?;
        validate_bind_root(&root)?;
        canonical.push(root);
    }
    canonical.sort_by_key(|path| path.components().count());
    canonical.dedup();
    let mut pruned: Vec<PathBuf> = Vec::new();
    for root in canonical {
        if pruned.iter().any(|existing| root.starts_with(existing)) {
            continue;
        }
        pruned.push(root);
    }
    Ok(pruned)
}

// ── Interpreter and cwd resolution ──────────────────────────────────────────

fn resolve_interpreter(
    config: &CodeExecutionConfig,
    sandbox: &Sandbox,
    context: &ToolContext,
) -> Result<PathBuf, ToolError> {
    let explicit = config.python.is_some();
    let candidates: Vec<PathBuf> = if let Some(candidate) = &config.python {
        vec![candidate.clone()]
    } else {
        let mut candidates = Vec::new();
        for name in ["python3", "python"] {
            if let Some(candidate) = find_on_path(name) {
                candidates.push(candidate);
            }
        }
        candidates
    };
    if candidates.is_empty() {
        return Err(ToolError::handler(
            "execute_code requires a Python 3.8+ interpreter; set HERMES_EXECUTE_CODE_PYTHON to an absolute path or place python3 on PATH",
        ));
    }
    let mut last_detail = String::new();
    for candidate in candidates {
        let canonical = match validate_interpreter(&candidate) {
            Ok(canonical) => canonical,
            Err(error) if explicit => return Err(error),
            Err(_) => continue,
        };
        match probe_interpreter(sandbox, &canonical, context)? {
            InterpreterProbe::Usable => return Ok(canonical),
            InterpreterProbe::Unusable(detail) => last_detail = detail,
        }
    }
    let detail = if last_detail.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", truncate_chars(last_detail.trim(), 500))
    };
    Err(ToolError::handler(format!(
        "execute_code interpreter is not a usable Python 3.8+ runtime inside the required bubblewrap sandbox{detail}"
    )))
}

fn validate_interpreter(path: &Path) -> Result<PathBuf, ToolError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code interpreter '{}' is unavailable: {error}",
            path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ToolError::handler(format!(
            "execute_code interpreter '{}' is unavailable: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "execute_code interpreter '{}' is not a regular file",
            canonical.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ToolError::handler(format!(
                "execute_code interpreter '{}' is not executable",
                canonical.display()
            )));
        }
    }
    Ok(canonical)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

enum InterpreterProbe {
    Usable,
    Unusable(String),
}

fn probe_interpreter(
    sandbox: &Sandbox,
    interpreter: &Path,
    context: &ToolContext,
) -> Result<InterpreterProbe, ToolError> {
    let command = sandbox.command(
        interpreter,
        &sandbox.root,
        SandboxMode::Probe(SANDBOX_PROBE_CODE),
    )?;
    let mut child = ChildGuard::spawn(command).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not start the sandboxed interpreter probe: {error}"
        ))
    })?;
    let stdout = match child.take_stdout() {
        Some(stdout) => stdout,
        None => {
            child.terminate();
            return Err(ToolError::internal(
                "execute_code lost the interpreter probe stdout pipe",
            ));
        }
    };
    let stderr = match child.take_stderr() {
        Some(stderr) => stderr,
        None => {
            child.terminate();
            return Err(ToolError::internal(
                "execute_code lost the interpreter probe stderr pipe",
            ));
        }
    };
    let stdout_reader = match spawn_capture_reader(
        "execute-code-probe-stdout",
        stdout,
        MAX_EXECUTE_CODE_STDOUT_BYTES,
        STDOUT_HEAD_BYTES,
    ) {
        Ok(reader) => reader,
        Err(error) => {
            child.terminate();
            return Err(error);
        }
    };
    let stderr_reader = match spawn_capture_reader(
        "execute-code-probe-stderr",
        stderr,
        MAX_EXECUTE_CODE_STDERR_BYTES,
        STDERR_HEAD_BYTES,
    ) {
        Ok(reader) => reader,
        Err(error) => {
            child.terminate();
            let _ = stdout_reader.join();
            return Err(error);
        }
    };
    let window = INTERPRETER_PROBE_TIMEOUT.min(context.remaining().saturating_sub(RESULT_MARGIN));
    if window.is_zero() {
        child.terminate();
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "execute_code has no remaining deadline to probe the interpreter",
        ));
    }
    let deadline = Instant::now() + window;
    let status = loop {
        if let Err(error) = context.check() {
            child.terminate();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(_status)) => {
                child.reap();
                break Some(_status);
            }
            Ok(None) => {}
            Err(error) => {
                child.terminate();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for the sandboxed interpreter probe: {error}"
                )));
            }
        }
        if Instant::now() >= deadline {
            child.terminate();
            break None;
        }
        thread::sleep(WAIT_POLL_INTERVAL);
    };
    let stdout_capture = stdout_reader.join();
    let stderr_capture = stderr_reader.join();
    let stdout_text = String::from_utf8_lossy(&stdout_capture.bytes()).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_capture.bytes()).into_owned();
    let usable = status.map(|status| status.success()).unwrap_or(false)
        && stdout_text.contains("HERMES_SANDBOX_OK");
    if usable {
        Ok(InterpreterProbe::Usable)
    } else {
        let detail = if stderr_text.trim().is_empty() {
            stdout_text
        } else {
            format!("{stdout_text}\n{stderr_text}")
        };
        Ok(InterpreterProbe::Unusable(detail))
    }
}

fn resolve_script_cwd(
    config: &CodeExecutionConfig,
    sandbox: &Sandbox,
) -> Result<(PathBuf, &'static str, Option<String>), ToolError> {
    let Some(configured) = &config.cwd else {
        return Ok((sandbox.root.clone(), "private", None));
    };
    if !configured.is_absolute() {
        return Err(ToolError::handler(format!(
            "HERMES_EXECUTE_CODE_CWD '{}' must be an absolute path",
            configured.display()
        )));
    }
    if let Ok(metadata) = fs::metadata(configured) {
        if metadata.is_dir() {
            if let Ok(canonical) = fs::canonicalize(configured) {
                if canonical.is_dir() {
                    validate_workspace_bind(&canonical)?;
                    return Ok((canonical, "configured", None));
                }
            }
        }
    }
    Ok((
        sandbox.root.clone(),
        "private",
        Some(configured.to_string_lossy().into_owned()),
    ))
}

// ── Private sandbox ─────────────────────────────────────────────────────────

struct Sandbox {
    root: PathBuf,
    requests: PathBuf,
    responses: PathBuf,
    home: PathBuf,
    script: PathBuf,
    token: String,
    call_id: String,
    backend: SandboxBackend,
    #[cfg(target_os = "linux")]
    requests_dir: std::fs::File,
    #[cfg(target_os = "linux")]
    responses_dir: std::fs::File,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    fn create(
        config: &CodeExecutionConfig,
        backend: &SandboxBackend,
        code: &str,
    ) -> Result<Self, ToolError> {
        let base = config
            .private_root
            .clone()
            .unwrap_or_else(std::env::temp_dir);
        let base = fs::canonicalize(&base).map_err(|error| {
            ToolError::handler(format!(
                "execute_code cannot use private temp root '{}': {error}",
                base.display()
            ))
        })?;
        if !fs::metadata(&base)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false)
        {
            return Err(ToolError::handler(format!(
                "execute_code private temp root '{}' is not a directory",
                base.display()
            )));
        }
        let root = create_random_private_dir(&base, "hermes-execute-code")?;
        let canonical_root = match fs::canonicalize(&root) {
            Ok(path) => path,
            Err(error) => {
                let _ = fs::remove_dir_all(&root);
                return Err(ToolError::handler(format!(
                    "execute_code could not canonicalize its private directory: {error}"
                )));
            }
        };
        if !canonical_root.starts_with(&base) {
            let _ = fs::remove_dir_all(&root);
            return Err(ToolError::handler(
                "execute_code private directory resolved outside its temp root",
            ));
        }
        if !fs::symlink_metadata(&canonical_root)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir_all(&root);
            return Err(ToolError::handler(
                "execute_code private directory is not a real directory",
            ));
        }
        let created = (|| -> Result<Sandbox, ToolError> {
            let rpc = create_private_subdir(&canonical_root, "rpc")?;
            let requests = create_private_subdir(&rpc, "requests")?;
            let responses = create_private_subdir(&rpc, "responses")?;
            let home = create_private_subdir(&canonical_root, "home")?;
            let script = canonical_root.join("script.py");
            write_private_file(&script, code.as_bytes())?;
            write_private_file(
                &canonical_root.join("hermes_tools.py"),
                EXECUTE_CODE_STUB.as_bytes(),
            )?;
            Ok(Sandbox {
                root: canonical_root.clone(),
                requests,
                responses,
                home,
                script,
                token: format!("{:032x}", rand::random::<u128>()),
                call_id: format!("{:032x}", rand::random::<u128>()),
                backend: backend.clone(),
                #[cfg(target_os = "linux")]
                requests_dir: open_rpc_dir(&canonical_root.join("rpc").join("requests"))?,
                #[cfg(target_os = "linux")]
                responses_dir: open_rpc_dir(&canonical_root.join("rpc").join("responses"))?,
            })
        })();
        if created.is_err() {
            let _ = fs::remove_dir_all(&root);
        }
        created
    }

    fn rpc_config_line(&self) -> String {
        let config = json!({
            "token": self.token,
            "call": self.call_id,
            "requests": self.requests.to_string_lossy(),
            "responses": self.responses.to_string_lossy(),
            "timeout": EXECUTE_CODE_TIMEOUT.as_secs(),
        });
        let mut line = serde_json::to_string(&config)
            .unwrap_or_else(|_| String::from("{\"error\":\"rpc config\"}"));
        line.push('\n');
        line
    }

    fn command(
        &self,
        interpreter: &Path,
        cwd: &Path,
        mode: SandboxMode<'_>,
    ) -> Result<Command, ToolError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (interpreter, cwd, mode);
            return Err(ToolError::handler(
                "execute_code has no OS-enforced sandbox on this platform",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            if !cwd.is_absolute() {
                return Err(ToolError::handler(
                    "execute_code sandbox cwd must be absolute",
                ));
            }
            let mut command = Command::new(&self.backend.bwrap);
            push_namespace_args(&mut command);
            let mut ro_roots = Vec::new();
            if Path::new("/usr").is_dir() {
                ro_roots.push(PathBuf::from("/usr"));
            }
            ro_roots.extend(interpreter_mount_roots(interpreter)?);
            ro_roots.sort_by_key(|path| path.components().count());
            ro_roots.dedup();
            let mut pruned: Vec<PathBuf> = Vec::new();
            for root in ro_roots {
                if pruned.iter().any(|existing| root.starts_with(existing)) {
                    continue;
                }
                validate_bind_root(&root)?;
                pruned.push(root);
            }
            for root in pruned {
                command.arg("--ro-bind").arg(&root).arg(&root);
            }
            if Path::new("/usr/bin").is_dir() {
                command.arg("--symlink").arg("usr/bin").arg("/bin");
            }
            if Path::new("/usr/sbin").is_dir() {
                command.arg("--symlink").arg("usr/sbin").arg("/sbin");
            }
            if Path::new("/usr/lib").is_dir() {
                command.arg("--symlink").arg("usr/lib").arg("/lib");
            }
            if Path::new("/usr/lib64").is_dir() {
                command.arg("--symlink").arg("usr/lib64").arg("/lib64");
            }
            if Path::new("/etc/ld.so.cache").is_file() {
                command
                    .arg("--ro-bind")
                    .arg("/etc/ld.so.cache")
                    .arg("/etc/ld.so.cache");
            }
            if Path::new("/etc/localtime").is_file() {
                command
                    .arg("--ro-bind")
                    .arg("/etc/localtime")
                    .arg("/etc/localtime");
            }
            command.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
            command.arg("--bind").arg(&self.root).arg(&self.root);
            if cwd != self.root {
                command.arg("--bind").arg(cwd).arg(cwd);
            }
            command.arg("--chdir").arg(cwd);
            command.arg("--").arg(interpreter).arg("-c");
            command.arg(SANDBOX_RUNTIME_WRAPPER);
            match mode {
                SandboxMode::Script => {
                    command.arg("script").arg(&self.script);
                }
                SandboxMode::Probe(code) => {
                    command.arg("probe").arg(code);
                }
                SandboxMode::Shell(command_text) => {
                    command.arg("shell").arg(command_text);
                }
            }
            command
                .current_dir(&self.root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            configure_child_env(&mut command, &self.home, &self.root, interpreter);
            #[cfg(unix)]
            command.process_group(0);
            Ok(command)
        }
    }
}

enum SandboxMode<'a> {
    Script,
    Probe(&'a str),
    Shell(&'a str),
}

fn create_random_private_dir(base: &Path, prefix: &str) -> Result<PathBuf, ToolError> {
    for _ in 0..16 {
        let path = base.join(format!("{prefix}-{:016x}", rand::random::<u64>()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(ToolError::handler(format!(
                    "execute_code could not create a private directory under '{}': {error}",
                    base.display()
                )))
            }
        }
    }
    Err(ToolError::handler(
        "execute_code could not create a private directory after 16 attempts",
    ))
}

fn create_private_subdir(parent: &Path, name: &str) -> Result<PathBuf, ToolError> {
    let path = parent.join(name);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not create private directory '{}': {error}",
            path.display()
        ))
    })?;
    Ok(path)
}

#[cfg(target_os = "linux")]
fn open_rpc_dir(path: &Path) -> Result<std::fs::File, ToolError> {
    let fd = rfs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not open its RPC directory '{}' safely: {error}",
            path.display()
        ))
    })?;
    Ok(std::fs::File::from(fd))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not write '{}': {error}",
            path.display()
        ))
    })?;
    file.write_all(bytes).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not write '{}': {error}",
            path.display()
        ))
    })
}

fn configure_child_env(command: &mut Command, home: &Path, root: &Path, interpreter: &Path) {
    command.env_clear();
    let mut path_entries: Vec<PathBuf> = Vec::new();
    if let Some(parent) = interpreter.parent() {
        path_entries.push(parent.to_path_buf());
    }
    for entry in ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        path_entries.push(PathBuf::from(entry));
    }
    if let Ok(joined) = std::env::join_paths(path_entries) {
        command.env("PATH", joined);
    } else {
        command.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    command.env("HOME", home);
    command.env("TMPDIR", home);
    command.env("TMP", home);
    command.env("TEMP", home);
    command.env("USER", "hermes");
    command.env("LOGNAME", "hermes");
    command.env("SHELL", "/bin/sh");
    command.env("TERM", "dumb");
    for key in ["LANG", "LC_ALL", "LC_CTYPE", "TZ"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("PYTHONPATH", root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONUNBUFFERED", "1");
}

// ── RPC service ─────────────────────────────────────────────────────────────

struct RpcService<'a> {
    context: &'a ToolContext,
    runtime: ToolRuntime,
    sandbox: &'a Sandbox,
    root: PathBuf,
    interpreter: PathBuf,
    max_calls: usize,
    calls: usize,
    errors: Vec<Value>,
    log_entries: usize,
    sequence: RpcSequence,
}

impl<'a> RpcService<'a> {
    fn new(
        context: &'a ToolContext,
        runtime: ToolRuntime,
        sandbox: &'a Sandbox,
        root: PathBuf,
        interpreter: PathBuf,
        max_calls: usize,
    ) -> Self {
        Self {
            context,
            runtime,
            sandbox,
            root,
            interpreter,
            max_calls,
            calls: 0,
            errors: Vec::new(),
            log_entries: 0,
            sequence: RpcSequence::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn service(&mut self) -> Result<(), ToolError> {
        let dir = Dir::read_from(&self.sandbox.requests_dir).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not enumerate its RPC requests directory: {error}"
            ))
        })?;
        let mut entries = 0usize;
        for entry in dir {
            entries += 1;
            if entries > MAX_RPC_QUEUE_ENTRIES {
                return Err(ToolError::handler(format!(
                    "execute_code RPC queue exceeded {MAX_RPC_QUEUE_ENTRIES} entries; refusing unbounded enumeration"
                )));
            }
            let entry = entry.map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not read an RPC queue entry: {error}"
                ))
            })?;
            let name = match entry.file_name().to_str() {
                Ok(name) => name,
                Err(_) => continue,
            };
            if name.starts_with('.') {
                continue;
            }
            let Some(sequence) = request_sequence(name) else {
                continue;
            };
            if let Err(error) = self.sequence.check(sequence) {
                return Err(ToolError::handler(format!(
                    "execute_code rejected a non-monotonic RPC request: {error}"
                )));
            }
            return self.handle_request(sequence, name);
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn service(&mut self) -> Result<(), ToolError> {
        Err(ToolError::handler(
            "execute_code RPC is unavailable without the Linux bubblewrap backend",
        ))
    }

    #[cfg(target_os = "linux")]
    fn handle_request(&mut self, sequence: u64, name: &str) -> Result<(), ToolError> {
        let raw = self.read_request(name)?;
        if let Err(error) = rfs::unlinkat(&self.sandbox.requests_dir, name, AtFlags::empty()) {
            return Err(ToolError::handler(format!(
                "execute_code could not remove RPC request '{name}' after reading it: {error}; refusing replay"
            )));
        }
        let request: Value = match serde_json::from_slice(&raw) {
            Ok(value) => value,
            Err(_) => {
                self.respond(
                    sequence,
                    rpc_error("invalid RPC request JSON", "invalid_arguments"),
                )?;
                self.sequence.advance(sequence);
                return Ok(());
            }
        };
        let authorized = constant_time_eq(
            request.get("token").and_then(Value::as_str).unwrap_or(""),
            &self.sandbox.token,
        ) && constant_time_eq(
            request.get("call").and_then(Value::as_str).unwrap_or(""),
            &self.sandbox.call_id,
        );
        if !authorized {
            self.respond(
                sequence,
                rpc_error("unauthorized RPC request", "unauthorized"),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        if request.get("seq").and_then(Value::as_u64) != Some(sequence) {
            self.respond(
                sequence,
                rpc_error("RPC request sequence mismatch", "invalid_arguments"),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        let tool = request
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
        let Some(args) = args.as_object() else {
            self.respond(
                sequence,
                rpc_error("RPC tool arguments must be an object", "invalid_arguments"),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        };
        if tool == "web_search" || tool == "web_extract" {
            self.respond(
                sequence,
                rpc_error(
                    "web tools are not available inside execute_code in this candidate: no web provider or external network credential is loaded",
                    "not_implemented",
                ),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        if !EXECUTE_CODE_LOCAL_TOOLS.contains(&tool.as_str()) {
            self.respond(
                sequence,
                rpc_error(
                    &format!(
                        "tool '{tool}' is not available in execute_code. Available: {}",
                        EXECUTE_CODE_LOCAL_TOOLS.join(", ")
                    ),
                    "not_implemented",
                ),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        if self.calls >= self.max_calls {
            self.respond(
                sequence,
                rpc_error(
                    &format!(
                        "Tool call limit reached ({}). No more tool calls allowed in this execution.",
                        self.max_calls
                    ),
                    "limit_reached",
                ),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        self.calls += 1;
        let started = Instant::now();
        let result = if tool == "terminal" {
            self.terminal(args)
        } else {
            self.dispatch_tool(&tool, args)
        };
        self.record_result(&tool, &result, started.elapsed());
        self.respond(sequence, result)?;
        self.sequence.advance(sequence);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn read_request(&self, name: &str) -> Result<Vec<u8>, ToolError> {
        read_request_at(&self.sandbox.requests_dir, name)
    }

    #[cfg(target_os = "linux")]
    fn respond(&self, sequence: u64, result: Value) -> Result<(), ToolError> {
        let mut envelope = json!({"result": result});
        let mut raw = serde_json::to_vec(&envelope).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not serialize an RPC response: {error}"
            ))
        })?;
        if raw.len() > MAX_RPC_RESPONSE_BYTES {
            envelope = json!({
                "result": {
                    "error": "tool result exceeded the sandbox RPC response cap",
                    "code": "result_too_large"
                }
            });
            raw = serde_json::to_vec(&envelope).map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not serialize a capped RPC response: {error}"
                ))
            })?;
        }
        publish_response(&self.sandbox.responses_dir, sequence, &raw)
    }

    #[cfg(not(target_os = "linux"))]
    fn respond(&self, _sequence: u64, _result: Value) -> Result<(), ToolError> {
        Err(ToolError::handler(
            "execute_code RPC is unavailable without the Linux bubblewrap backend",
        ))
    }

    fn dispatch_tool(&self, tool: &str, args: &Map<String, Value>) -> Value {
        if self.context.is_cancelled() {
            return rpc_error(
                "tool call cancelled with the execute_code call",
                "cancelled",
            );
        }
        let args_json = match serde_json::to_string(args) {
            Ok(raw) => raw,
            Err(error) => {
                return rpc_error(
                    &format!("tool arguments could not be serialized: {error}"),
                    "invalid_arguments",
                )
            }
        };
        let timeout = self
            .context
            .remaining()
            .saturating_sub(RESULT_MARGIN)
            .min(Duration::from_secs(5));
        if timeout.is_zero() {
            return rpc_error("no remaining deadline for the tool call", "timeout");
        }
        let outcome = self.runtime.dispatch(
            DispatchRequest::new(tool, &args_json)
                .scope(Scope::Local)
                .cancel(self.context.cancel_token())
                .timeout(timeout),
        );
        if outcome.status != DispatchStatus::Ok {
            return parse_rpc_result(&outcome.content);
        }
        if outcome.truncated {
            return rpc_error(
                "tool result exceeded the sandbox RPC result cap; narrow the request (use offset/limit or a smaller path)",
                "result_too_large",
            );
        }
        parse_rpc_result(&outcome.content)
    }

    fn terminal(&self, args: &Map<String, Value>) -> Value {
        for key in args.keys() {
            if !matches!(key.as_str(), "command" | "timeout" | "workdir") {
                return rpc_error(
                    "terminal() inside execute_code accepts only command, timeout, and workdir; background, pty, notify, handoff, and persistent parameters are not available",
                    "not_implemented",
                );
            }
        }
        let Some(command_text) = args.get("command").and_then(Value::as_str) else {
            return rpc_error("terminal() requires a string command", "invalid_arguments");
        };
        if command_text.trim().is_empty() {
            return rpc_error("terminal() command must not be empty", "invalid_arguments");
        }
        if command_text.len() > MAX_TERMINAL_COMMAND_BYTES {
            return rpc_error(
                &format!("terminal() command exceeds the {MAX_TERMINAL_COMMAND_BYTES} byte limit"),
                "argument_limit",
            );
        }
        if let Some(message) =
            terminal_policy_rejection(command_text, &self.root, &self.sandbox.root)
        {
            return rpc_error(&message, "blocked");
        }
        let requested_seconds = match args.get("timeout") {
            Some(Value::Null) | None => MAX_TERMINAL_SECONDS,
            Some(value) => match value.as_i64() {
                Some(seconds) if seconds > 0 => (seconds as u64).min(MAX_TERMINAL_SECONDS),
                _ => {
                    return rpc_error(
                        "terminal() timeout must be a positive integer number of seconds",
                        "invalid_arguments",
                    )
                }
            },
        };
        let timeout = Duration::from_secs(requested_seconds).min(
            self.context
                .remaining()
                .saturating_sub(RESULT_MARGIN)
                .max(Duration::from_millis(1)),
        );
        let workdir = match args.get("workdir") {
            None | Some(Value::Null) => self.root.clone(),
            Some(Value::String(raw)) if raw.is_empty() => {
                return rpc_error("terminal() workdir must not be empty", "invalid_arguments")
            }
            Some(Value::String(raw)) => {
                let path = PathBuf::from(raw);
                if !path.is_absolute() {
                    return rpc_error(
                        "terminal() workdir must be an absolute path inside the script directory",
                        "invalid_arguments",
                    );
                }
                let Ok(canonical) = fs::canonicalize(&path) else {
                    return rpc_error(
                        &format!("terminal() workdir '{}' does not exist", path.display()),
                        "invalid_arguments",
                    );
                };
                if !canonical.is_dir() || !canonical.starts_with(&self.root) {
                    return rpc_error(
                        "terminal() workdir resolves outside the script directory; refusing",
                        "path_escape",
                    );
                }
                canonical
            }
            Some(_) => {
                return rpc_error(
                    "terminal() workdir must be a string path",
                    "invalid_arguments",
                )
            }
        };
        let mut command = match self.sandbox.command(
            &self.interpreter,
            &workdir,
            SandboxMode::Shell(command_text),
        ) {
            Ok(command) => command,
            Err(error) => return rpc_error(&error.message, "sandbox_error"),
        };
        command.stdin(Stdio::null());
        let mut child = match ChildGuard::spawn(command) {
            Ok(child) => child,
            Err(error) => {
                return rpc_error(
                    &format!("terminal() could not start the sandboxed shell: {error}"),
                    "handler_error",
                )
            }
        };
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        let stdout_rx = stdout.map(|stream| {
            spawn_capture_reader(
                "execute-code-terminal-stdout",
                stream,
                MAX_EXECUTE_CODE_STDOUT_BYTES,
                STDOUT_HEAD_BYTES,
            )
        });
        let stderr_rx = stderr.map(|stream| {
            spawn_capture_reader(
                "execute-code-terminal-stderr",
                stream,
                MAX_EXECUTE_CODE_STDERR_BYTES,
                STDERR_HEAD_BYTES,
            )
        });
        let stdout_rx = match stdout_rx {
            Some(Ok(reader)) => Some(reader),
            Some(Err(error)) => {
                child.terminate();
                return rpc_error(&error.message, "handler_error");
            }
            None => None,
        };
        let stderr_rx = match stderr_rx {
            Some(Ok(reader)) => Some(reader),
            Some(Err(error)) => {
                child.terminate();
                if let Some(reader) = stdout_rx {
                    let _ = reader.join();
                }
                return rpc_error(&error.message, "handler_error");
            }
            None => None,
        };
        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            if self.context.is_cancelled() {
                child.terminate();
                if let Some(reader) = stdout_rx {
                    let _ = reader.join();
                }
                if let Some(reader) = stderr_rx {
                    let _ = reader.join();
                }
                return rpc_error(
                    "terminal() cancelled with the execute_code call",
                    "cancelled",
                );
            }
            match child.try_wait() {
                Ok(Some(_status)) => {
                    child.reap();
                    break Some(_status);
                }
                Ok(None) => {}
                Err(error) => {
                    child.terminate();
                    if let Some(reader) = stdout_rx {
                        let _ = reader.join();
                    }
                    if let Some(reader) = stderr_rx {
                        let _ = reader.join();
                    }
                    return rpc_error(
                        &format!("terminal() could not wait for the sandboxed shell: {error}"),
                        "handler_error",
                    );
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                child.terminate();
                break None;
            }
            thread::sleep(RPC_POLL_INTERVAL);
        };
        let stdout_capture = stdout_rx.map(CaptureReader::join).unwrap_or_default();
        let stderr_capture = stderr_rx.map(CaptureReader::join).unwrap_or_default();
        let stdout_rendered =
            render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
        let stderr_rendered =
            render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
        let mut output = stdout_rendered.text;
        if !stderr_rendered.text.is_empty() {
            output.push_str("\n--- stderr ---\n");
            output.push_str(&stderr_rendered.text);
        }
        redact_in_place(&mut output, &self.sandbox.token);
        let exit_code: i64 = exit_status
            .and_then(|status| status.code())
            .unwrap_or(-1)
            .into();
        if timed_out {
            let message = format!(
                "terminal() command timed out after {}s and was killed",
                timeout.as_secs()
            );
            let notice = format!("\n\n⏰ {message}");
            if output.is_empty() {
                output = format!("⏰ {message}");
            } else {
                output.push_str(&notice);
            }
            return json!({
                "output": output,
                "exit_code": exit_code,
                "timed_out": true,
                "error": message,
                "code": "timeout",
                "stdout_truncated": stdout_rendered.truncated,
                "stderr_truncated": stderr_rendered.truncated,
            });
        }
        json!({
            "output": output,
            "exit_code": exit_code,
            "timed_out": false,
            "stdout_truncated": stdout_rendered.truncated,
            "stderr_truncated": stderr_rendered.truncated,
        })
    }

    fn record_result(&mut self, tool: &str, result: &Value, elapsed: Duration) {
        let Some(error) = result.get("error").and_then(Value::as_str) else {
            return;
        };
        if self.log_entries >= MAX_TOOL_LOG_ENTRIES {
            return;
        }
        self.log_entries += 1;
        if self.errors.len() >= MAX_TOOL_ERRORS_IN_RESULT {
            return;
        }
        let _ = elapsed;
        let error = truncate_chars(error, MAX_TOOL_ERROR_CHARS);
        self.errors.push(json!({"tool": tool, "error": error}));
    }
}

struct RpcSequence {
    next: u64,
}

impl RpcSequence {
    fn new() -> Self {
        Self { next: 1 }
    }

    fn check(&self, sequence: u64) -> Result<(), String> {
        if sequence < self.next {
            return Err(format!(
                "replayed or duplicate sequence {sequence}; expected {}",
                self.next
            ));
        }
        if sequence > self.next {
            return Err(format!(
                "sequence gap: received {sequence}, expected {}",
                self.next
            ));
        }
        Ok(())
    }

    fn advance(&mut self, sequence: u64) {
        if sequence == self.next {
            self.next += 1;
        }
    }
}

#[cfg(target_os = "linux")]
fn read_request_at(requests_dir: &std::fs::File, name: &str) -> Result<Vec<u8>, ToolError> {
    let fd = rfs::openat(
        requests_dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code rejected unreadable RPC request '{name}': {error}"
        ))
    })?;
    let file = std::fs::File::from(fd);
    let metadata = file.metadata().map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not inspect RPC request '{name}': {error}"
        ))
    })?;
    if !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "execute_code rejected RPC request '{name}': not a regular file"
        )));
    }
    if metadata.len() > MAX_RPC_REQUEST_BYTES as u64 {
        return Err(ToolError::handler(format!(
            "execute_code rejected RPC request '{name}': exceeds the {MAX_RPC_REQUEST_BYTES} byte cap"
        )));
    }
    let mut raw = Vec::new();
    file.take((MAX_RPC_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not read RPC request '{name}': {error}"
            ))
        })?;
    if raw.len() > MAX_RPC_REQUEST_BYTES {
        return Err(ToolError::handler(format!(
            "execute_code rejected RPC request '{name}': grew past the byte cap while reading"
        )));
    }
    Ok(raw)
}

#[cfg(target_os = "linux")]
fn publish_response(
    responses_dir: &std::fs::File,
    sequence: u64,
    raw: &[u8],
) -> Result<(), ToolError> {
    let final_name = format!("res_{sequence:06}.json");
    let temp_name = format!(".res_{sequence:06}.{:016x}.tmp", rand::random::<u64>());
    let fd = rfs::openat(
        responses_dir,
        temp_name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not create an atomic RPC response: {error}"
        ))
    })?;
    let mut file = std::fs::File::from(fd);
    let written = file.write_all(raw).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = rfs::unlinkat(responses_dir, temp_name.as_str(), AtFlags::empty());
        return Err(ToolError::handler(format!(
            "execute_code could not write the atomic RPC response: {error}"
        )));
    }
    if let Err(error) = rfs::renameat(
        responses_dir,
        temp_name.as_str(),
        responses_dir,
        final_name.as_str(),
    ) {
        let _ = rfs::unlinkat(responses_dir, temp_name.as_str(), AtFlags::empty());
        return Err(ToolError::handler(format!(
            "execute_code could not publish the atomic RPC response: {error}"
        )));
    }
    Ok(())
}

fn build_internal_runtime(root: &Path) -> Result<ToolRuntime, ToolError> {
    let mut registry = ToolRegistry::new();
    filesystem::register_filesystem_tools(&mut registry, Some(root.to_path_buf())).map_err(
        |error| {
            ToolError::internal(format!(
                "execute_code could not build its confined file registry: {error}"
            ))
        },
    )?;
    let limits = DispatchLimits::new(
        super::DEFAULT_MAX_ARGUMENT_BYTES,
        super::DEFAULT_MAX_RESULT_BYTES,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .map_err(|error| ToolError::internal(format!("execute_code dispatch limits: {error}")))?;
    ToolRuntime::from_registry_with_limits(registry, limits)
        .map_err(|error| ToolError::internal(format!("execute_code runtime: {error}")))
}

fn request_sequence(name: &str) -> Option<u64> {
    let stem = name.strip_prefix("req_")?.strip_suffix(".json")?;
    if stem.len() < 6 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let sequence = stem.parse().ok()?;
    (sequence > 0).then_some(sequence)
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (lhs, rhs) in left.iter().zip(right.iter()) {
        difference |= lhs ^ rhs;
    }
    difference == 0
}

fn rpc_error(message: &str, code: &str) -> Value {
    json!({"error": message, "code": code})
}

fn parse_rpc_result(content: &str) -> Value {
    serde_json::from_str(content).unwrap_or_else(|_| json!(content))
}

fn redact_in_place(text: &mut String, secret: &str) {
    if secret.is_empty() {
        return;
    }
    if text.contains(secret) {
        *text = text.replace(secret, "[REDACTED]");
    }
}

fn redact_json_value(value: &mut Value, secret: &str) {
    if secret.is_empty() {
        return;
    }
    match value {
        Value::String(text) => redact_in_place(text, secret),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item, secret);
            }
        }
        Value::Object(object) => {
            for item in object.values_mut() {
                redact_json_value(item, secret);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

// ── Output capture and truncation ───────────────────────────────────────────

#[derive(Clone, Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
}

impl Capture {
    fn push(&mut self, mut bytes: &[u8], cap: usize, head_cap: usize) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        if self.head.len() < head_cap && !bytes.is_empty() {
            let take = (head_cap - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if bytes.is_empty() {
            return;
        }
        let tail_cap = cap.saturating_sub(head_cap);
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > tail_cap {
            let excess = self.tail.len() - tail_cap;
            self.tail.drain(0..excess);
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len());
        bytes.extend_from_slice(&self.head);
        bytes.extend_from_slice(&self.tail);
        bytes
    }
}

struct RenderedCapture {
    text: String,
    truncated: bool,
    captured: u64,
    total: u64,
    omitted: u64,
}

fn render_capture(capture: &Capture, cap: usize, label: &str) -> RenderedCapture {
    let total = capture.total;
    let captured = total.min(cap as u64);
    if total <= cap as u64 {
        return RenderedCapture {
            text: String::from_utf8_lossy(&capture.bytes()).into_owned(),
            truncated: false,
            captured,
            total,
            omitted: 0,
        };
    }
    let omitted = total - captured;
    let head = String::from_utf8_lossy(&capture.head);
    let tail = String::from_utf8_lossy(&capture.tail);
    let notice = format!(
        "\n\n... [{label} TRUNCATED - {} bytes omitted out of {} total] ...\n\n",
        format_number(omitted),
        format_number(total)
    );
    RenderedCapture {
        text: format!("{head}{notice}{tail}"),
        truncated: true,
        captured,
        total,
        omitted,
    }
}

fn format_number(value: u64) -> String {
    let raw = value.to_string();
    let mut formatted = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, character) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index) % 3 == 0 {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

struct CaptureReader {
    handle: JoinHandle<Capture>,
}

impl CaptureReader {
    fn join(self) -> Capture {
        self.handle.join().unwrap_or_default()
    }
}

fn spawn_capture_reader<R: Read + Send + 'static>(
    name: &str,
    mut reader: R,
    cap: usize,
    head_cap: usize,
) -> Result<CaptureReader, ToolError> {
    let handle = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let mut capture = Capture::default();
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => capture.push(&buffer[..read], cap, head_cap),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            capture
        })
        .map_err(|error| {
            ToolError::internal(format!(
                "execute_code could not start its capture reader: {error}"
            ))
        })?;
    Ok(CaptureReader { handle })
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push_str("... [truncated]");
    truncated
}

// ── Process control ─────────────────────────────────────────────────────────

struct ChildGuard {
    child: Child,
    pid: u32,
    finished: bool,
}

impl ChildGuard {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        let child = command.spawn()?;
        let pid = child.id();
        Ok(Self {
            child,
            pid,
            finished: false,
        })
    }

    fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn terminate(&mut self) {
        if self.finished {
            return;
        }
        kill_group(self.pid);
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.finished = true;
    }

    fn reap(&mut self) {
        if self.finished {
            return;
        }
        kill_group(self.pid);
        let _ = self.child.wait();
        self.finished = true;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.finished {
            kill_group(self.pid);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn kill_group(pid: u32) {
    #[cfg(target_os = "linux")]
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("kill -9 -{pid}"))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

// ── Terminal policy and lifecycle guard ─────────────────────────────────────

fn terminal_policy_rejection(
    command: &str,
    workspace: &Path,
    private_root: &Path,
) -> Option<String> {
    if command.contains('\0') {
        return Some("terminal() refused: NUL bytes are not allowed in a command".to_owned());
    }
    if let Some(message) = terminal_lifecycle_rejection(command) {
        return Some(message);
    }
    let words = shell_words(command);
    const FORBIDDEN: &[&str] = &[
        "setsid",
        "nohup",
        "disown",
        "daemon",
        "daemonize",
        "systemd-run",
        "systemctl",
        "launchctl",
        "unshare",
        "nsenter",
        "chroot",
        "mount",
        "umount",
        "pivot_root",
        "bwrap",
        "firejail",
        "sudo",
        "su",
        "doas",
        "kill",
        "pkill",
        "killall",
        "at",
        "batch",
        "crontab",
    ];
    for word in &words {
        if FORBIDDEN.contains(&word.as_str()) {
            return Some(format!(
                "terminal() refused: '{word}' backgrounding, persistence, namespace, privilege, or signalling commands are not allowed inside execute_code"
            ));
        }
    }
    if let Some(reason) = unquoted_background_operator(command) {
        return Some(reason);
    }
    if let Some(reason) = redirection_policy(command, workspace, private_root) {
        return Some(reason);
    }
    for word in &words {
        if word.starts_with('/') && !absolute_path_allowed(word, workspace, private_root) {
            return Some(format!(
                "terminal() refused: absolute path '{word}' is outside the mounted workspace/runtime; host paths are not visible"
            ));
        }
    }
    None
}

fn absolute_path_allowed(word: &str, workspace: &Path, private_root: &Path) -> bool {
    let path = Path::new(word);
    if path.starts_with(workspace) || path.starts_with(private_root) {
        return true;
    }
    if word == "/dev/null"
        || word == "/dev/zero"
        || word == "/dev/random"
        || word == "/dev/urandom"
        || word == "/dev/stdin"
        || word == "/dev/stdout"
        || word == "/dev/stderr"
    {
        return true;
    }
    if word.starts_with("/proc/self/") || word.starts_with("/proc/thread-self/") {
        return true;
    }
    if path == Path::new("/usr")
        || path == Path::new("/bin")
        || path == Path::new("/sbin")
        || path.starts_with("/usr/")
        || path.starts_with("/bin/")
        || path.starts_with("/sbin/")
        || path.starts_with("/lib/")
        || path.starts_with("/lib64/")
    {
        return true;
    }
    false
}

fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in command.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            ' ' | '\t' | '\n' | '\r' | ';' | '|' | '&' | '(' | ')' | '<' | '>' => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn unquoted_background_operator(command: &str) -> Option<String> {
    let bytes = command.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
            index += 1;
            continue;
        }
        if byte == b'&' {
            let next = bytes.get(index + 1).copied();
            if next != Some(b'&') {
                return Some(
                    "terminal() refused: shell backgrounding ('&') is not allowed; commands must run and finish inside the sandbox".to_owned(),
                );
            }
            index += 2;
            continue;
        }
        index += 1;
    }
    None
}

fn redirection_policy(command: &str, workspace: &Path, private_root: &Path) -> Option<String> {
    let bytes = command.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
            index += 1;
            continue;
        }
        if byte == b'<' || byte == b'>' {
            if byte == b'<' && bytes.get(index + 1) == Some(&b'<') {
                return Some(
                    "terminal() refused: heredocs are not supported by the strict terminal policy"
                        .to_owned(),
                );
            }
            let mut target_start = index + 1;
            if byte == b'>' && bytes.get(target_start) == Some(&b'>') {
                target_start += 1;
            }
            if bytes.get(target_start) == Some(&b'&') {
                index = target_start + 1;
                continue;
            }
            while bytes
                .get(target_start)
                .is_some_and(|value| value.is_ascii_whitespace())
            {
                target_start += 1;
            }
            let mut target_end = target_start;
            while let Some(value) = bytes.get(target_end) {
                if value.is_ascii_whitespace()
                    || matches!(
                        value,
                        b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>' | b'\'' | b'"'
                    )
                {
                    break;
                }
                target_end += 1;
            }
            if target_start < target_end {
                let target = String::from_utf8_lossy(&bytes[target_start..target_end]).into_owned();
                if target.starts_with('~') || target.starts_with('$') {
                    index = target_end;
                    continue;
                }
                if target.starts_with('/')
                    && !absolute_path_allowed(&target, workspace, private_root)
                {
                    return Some(format!(
                        "terminal() refused: redirection target '{target}' is outside the mounted workspace; host paths are not visible"
                    ));
                }
            }
            index = target_end.max(index + 1);
            continue;
        }
        index += 1;
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleKind {
    GatewayService,
    ProcessKill,
}

fn lifecycle_rejection(code: &str) -> Option<String> {
    lifecycle_scan(code, false)
}

fn terminal_lifecycle_rejection(command: &str) -> Option<String> {
    lifecycle_scan(command, true)
}

fn lifecycle_scan(text: &str, force_invocation: bool) -> Option<String> {
    let invocation_tokens = [
        "os.system",
        "subprocess",
        "popen",
        "sh(",
        "exec(",
        "terminal(",
        "hermes_tools",
        "run(",
        "call(",
        "f_globals",
    ];
    let mut reflection = false;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("__subclasses__")
            || lower.contains("__base__")
            || lower.contains("f_globals")
        {
            reflection = true;
        }
        let Some(kind) = detect_lifecycle_command(&lower) else {
            continue;
        };
        let trimmed = line.trim();
        let bare = trimmed.starts_with("sudo ")
            || trimmed.starts_with("systemctl ")
            || trimmed.starts_with("hermes gateway ")
            || trimmed.starts_with("launchctl ")
            || trimmed.starts_with("pkill ")
            || trimmed.starts_with("killall ");
        let invoked = force_invocation
            || reflection
            || bare
            || invocation_tokens.iter().any(|token| lower.contains(token));
        if !invoked {
            continue;
        }
        let matched = truncate_chars(trimmed, 160);
        return Some(match kind {
            LifecycleKind::GatewayService => format!(
                "execute_code refused: the script can run a gateway lifecycle command ('{matched}'). execute_code cannot restart or stop the gateway. Use process_manage with an exact proc_ id or an explicit PID you own."
            ),
            LifecycleKind::ProcessKill => format!(
                "execute_code refused: the script can signal Hermes/Python processes ('{matched}'). Use process_manage with the exact proc_ id or an explicit PID you own."
            ),
        });
    }
    None
}

fn detect_lifecycle_command(lower: &str) -> Option<LifecycleKind> {
    let service_verbs = ["restart", "stop", "start", "disable", "enable", "kill"];
    if lower.contains("systemctl")
        && lower.contains("hermes")
        && service_verbs.iter().any(|verb| lower.contains(verb))
    {
        return Some(LifecycleKind::GatewayService);
    }
    if lower.contains("hermes gateway")
        && ["restart", "stop", "kill"]
            .iter()
            .any(|verb| lower.contains(verb))
    {
        return Some(LifecycleKind::GatewayService);
    }
    if lower.contains("launchctl")
        && lower.contains("bootout")
        && lower.contains("ai.hermes.gateway")
    {
        return Some(LifecycleKind::GatewayService);
    }
    if (lower.contains("pkill") || lower.contains("killall"))
        && (lower.contains("python") || lower.contains("hermes"))
    {
        return Some(LifecycleKind::ProcessKill);
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        let base = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
        create_random_private_dir(&base, label).expect("private test dir")
    }

    #[test]
    fn rpc_sequence_rejects_replay_duplicates_and_gaps() {
        let mut sequence = RpcSequence::new();
        assert!(sequence.check(1).is_ok());
        sequence.advance(1);
        let replay = sequence.check(1).expect_err("replay must fail");
        assert!(replay.contains("replayed"), "{replay}");
        let gap = sequence.check(3).expect_err("gap must fail");
        assert!(gap.contains("gap"), "{gap}");
        assert!(sequence.check(2).is_ok());
        sequence.advance(2);
        let duplicate = sequence.check(2).expect_err("duplicate must fail");
        assert!(duplicate.contains("replayed"), "{duplicate}");
    }

    #[test]
    fn request_names_are_strictly_sequenced() {
        assert_eq!(request_sequence("req_000001.json"), Some(1));
        assert_eq!(request_sequence("req_000002.json"), Some(2));
        assert_eq!(request_sequence("req_000000.json"), None);
        assert_eq!(request_sequence("req_1.json"), None);
        assert_eq!(request_sequence("req_000001.json.tmp"), None);
        assert_eq!(request_sequence("res_000001.json"), None);
    }

    #[test]
    fn redaction_scrubs_nested_result_values() {
        let mut value = json!({
            "output": "token=SECRET-VALUE",
            "tool_errors": ["nested SECRET-VALUE"],
        });
        redact_json_value(&mut value, "SECRET-VALUE");
        let rendered = value.to_string();
        assert!(!rendered.contains("SECRET-VALUE"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }

    #[test]
    fn response_publication_replaces_symlinks_without_following_them() {
        let root = temp_dir("hermes-rpc-publish");
        let responses = root.join("responses");
        fs::create_dir(&responses).expect("responses");
        let target = root.join("target.txt");
        fs::write(&target, b"SAFE").expect("target");
        std::os::unix::fs::symlink(&target, responses.join("res_000001.json"))
            .expect("response symlink");
        let dir = open_rpc_dir(&responses).expect("responses dir");
        let raw = br#"{"result":{"ok":true}}"#;
        publish_response(&dir, 1, raw).expect("publish");
        assert_eq!(fs::read(&target).expect("target read"), b"SAFE");
        let final_path = responses.join("res_000001.json");
        let metadata = fs::symlink_metadata(&final_path).expect("final metadata");
        assert!(
            metadata.file_type().is_file(),
            "final must be a regular file"
        );
        assert_eq!(fs::read(&final_path).expect("final read"), raw);
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn response_publication_is_atomic_under_a_concurrent_reader() {
        let root = temp_dir("hermes-rpc-atomic");
        let responses = root.join("responses");
        fs::create_dir(&responses).expect("responses");
        let dir = open_rpc_dir(&responses).expect("responses dir");
        let final_path = responses.join("res_000001.json");
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_path = final_path.clone();
        let reader = thread::spawn(move || {
            let mut reads = 0usize;
            while !reader_stop.load(Ordering::SeqCst) {
                match fs::read(&reader_path) {
                    Ok(bytes) => {
                        let value: Value =
                            serde_json::from_slice(&bytes).expect("response must be complete JSON");
                        assert!(value.get("result").is_some());
                        reads += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => panic!("response read failed: {error}"),
                }
                thread::sleep(Duration::from_micros(100));
            }
            reads
        });
        for sequence in 1..=50u64 {
            let raw = serde_json::to_vec(&json!({"result": {"sequence": sequence}}))
                .expect("serialize response");
            publish_response(&dir, 1, &raw).expect("publish");
        }
        stop.store(true, Ordering::SeqCst);
        let reads = reader.join().expect("reader");
        assert!(
            reads > 0,
            "concurrent reader observed no published response"
        );
        let final_value: Value =
            serde_json::from_slice(&fs::read(&final_path).expect("final")).expect("parse final");
        assert_eq!(final_value["result"]["sequence"], 50);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn request_reads_reject_symlinks_and_oversized_files() {
        let root = temp_dir("hermes-rpc-request");
        let requests = root.join("requests");
        fs::create_dir(&requests).expect("requests");
        let dir = open_rpc_dir(&requests).expect("requests dir");
        let target = root.join("target.json");
        fs::write(&target, br#"{"tool":"read_file"}"#).expect("target");
        std::os::unix::fs::symlink(&target, requests.join("req_000001.json")).expect("symlink");
        let error = read_request_at(&dir, "req_000001.json").expect_err("symlink must be refused");
        assert!(error.message.contains("unreadable"), "{error}");
        fs::write(
            requests.join("req_000002.json"),
            vec![b'x'; MAX_RPC_REQUEST_BYTES + 1],
        )
        .expect("oversized");
        let error = read_request_at(&dir, "req_000002.json").expect_err("oversize must be refused");
        assert!(error.message.contains("cap"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }
}
