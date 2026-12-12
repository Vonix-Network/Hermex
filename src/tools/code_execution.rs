//! Bounded local `execute_code` capability.
//!
//! Based on the pinned oracle's `tools/code_execution_tool.py`,
//! `tools/code_execution_env.py`, and `tools/code_execution_rpc.py` at
//! `v1.0.2` (`750c82d8c6ea29fe0d431cd71d4baef86692eb64`). This candidate is
//! deliberately smaller than the oracle:
//!
//! - It runs exactly one Python process per call in a private mode-0700
//!   directory. There is no persistent kernel, no remote backend, no MCP or
//!   plugin loading, no PTY, and no background terminal.
//! - The child environment is rebuilt from an explicit non-secret allowlist.
//!   No ambient `HERMES_*`, provider key, token, password, or other credential
//!   name is inherited. `PATH` is the only ambient value reused.
//! - Scripts may call `read_file`, `write_file`, `search_files`, `patch`, and
//!   foreground `terminal` through a private file-based RPC bridge. The file
//!   tools are the existing Rust handlers confined to the script's working
//!   directory; `terminal` is a bounded foreground shell owned by this
//!   handler. Web stubs return a structured `not_implemented` result and never
//!   touch the network.
//! - The capability is not in the default production registry. A gateway
//!   session must negotiate the separate `code_execution` toolset explicitly;
//!   `clarify` never implies it. A plain `hermes tools call execute_code`
//!   remains a catalogued `not_implemented` refusal.
//! - Timeout, cancellation, output caps, tool-call budget, script size, RPC
//!   token, request/response sizes, and the private sandbox path are checked
//!   before or while the child runs. The child is killed as a process group
//!   on deadline or cancellation and its private directory is removed.
//!
//! This is a process-level bound, **not** an OS isolation jail. Arbitrary
//! Python still runs as the same user and can open host paths the way the
//! oracle's `project` mode can. The explicit session capability is the
//! authorization boundary; the RPC file tools are the confined surface.
//!
//! The oracle's whole-script approval flow, lifecycle identity probe,
//! persistent kernel, remote/container backends, web tools, and secret
//! redaction of arbitrary script output are not implemented in this wave.
//! A conservative textual lifecycle guard refuses obvious gateway
//! restart/stop and interpreter-kill commands (including through
//! `os.system`, `subprocess`, `exec`, or `terminal`), but it is not a security
//! boundary.

use super::{
    filesystem, DispatchLimits, DispatchRequest, DispatchStatus, PropertySchema, RegistryError,
    Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry, ToolRuntime, ToolSchema,
};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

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
const RPC_POLL_INTERVAL: Duration = Duration::from_millis(5);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const RESULT_MARGIN: Duration = Duration::from_millis(75);
const INTERPRETER_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TOOL_ERRORS_IN_RESULT: usize = 5;
const MAX_TOOL_ERROR_CHARS: usize = 300;
const MAX_TOOL_LOG_ENTRIES: usize = 64;
const EXECUTE_CODE_STUB: &str = include_str!("execute_code_stub.py");

const EXECUTE_CODE_DESCRIPTION: &str = concat!(
    "Run one bounded Python 3 script that can call a small set of Hermes tools programmatically. ",
    "Use it for logic between several read/write/search/terminal calls, not as a persistent kernel.\n\n",
    "Available inside the script: read_file(path, offset=1, limit=2000), ",
    "write_file(path, content), search_files(pattern, target='content', path='.', ...), ",
    "patch(path, old_string, new_string, replace_all=False), and ",
    "terminal(command, timeout=None, workdir=None). Import them from hermes_tools; ",
    "json_parse, shell_quote, and retry helpers are also available. ",
    "File tools are confined to the script's working directory; terminal is foreground-only ",
    "and also confined to that directory.\n\n",
    "Scripts run in a private per-call directory by default. When the operator sets ",
    "HERMES_EXECUTE_CODE_CWD, that existing directory (resolved canonically) is used; if it is ",
    "missing, the private directory is used and the result reports cwd_fallback. There is no ",
    "persistent state: variables do not survive calls and reset is a no-op.\n\n",
    "Limits: 300 second ceiling (or the caller's shorter deadline), 50 tool calls, 50 KB stdout ",
    "and 10 KB stderr kept inline with head/tail truncation metadata. No web tools, external ",
    "network, credentials, MCP/plugins, PTY/background terminal, remote backend, or approval ",
    "prompt are available in this candidate; unsupported calls fail with not_implemented. ",
    "This is a process-level bound, not an OS isolation jail, so the explicit code_execution ",
    "session capability is the authorization boundary."
);

/// Explicit configuration for one execute_code capability registry.
///
/// `from_env` reads only non-secret operator paths
/// (`HERMES_EXECUTE_CODE_PYTHON`, `HERMES_EXECUTE_CODE_CWD`,
/// `HERMES_EXECUTE_CODE_TMPDIR`). Deterministic tests construct the config
/// directly instead of mutating process environment.
#[derive(Clone, Debug, Default)]
pub struct CodeExecutionConfig {
    python: Option<PathBuf>,
    cwd: Option<PathBuf>,
    private_root: Option<PathBuf>,
    max_tool_calls: usize,
}

impl CodeExecutionConfig {
    /// Read the explicit operator path seams. Empty values count as unset.
    pub fn from_env() -> Self {
        Self {
            python: env_path("HERMES_EXECUTE_CODE_PYTHON"),
            cwd: env_path("HERMES_EXECUTE_CODE_CWD"),
            private_root: env_path("HERMES_EXECUTE_CODE_TMPDIR"),
            max_tool_calls: MAX_EXECUTE_CODE_TOOL_CALLS,
        }
    }

    /// Use an explicit interpreter. It must be an absolute executable path and
    /// must pass the Python 3.8+ probe; there is no fallback to PATH.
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
/// script, interpreter, cwd, timeout, output caps, and RPC surface.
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
    let interpreter = resolve_interpreter(config, context)?;
    context.check()?;
    let sandbox = Sandbox::create(config, code)?;
    let (cwd, cwd_source, cwd_fallback) = resolve_script_cwd(config, &sandbox)?;
    let tool_root = cwd.clone();
    let internal = build_internal_runtime(&tool_root)?;
    let mut rpc = RpcService::new(
        context,
        internal,
        tool_root,
        sandbox.requests.clone(),
        sandbox.responses.clone(),
        sandbox.home.clone(),
        sandbox.token.clone(),
        config.tool_call_budget(),
    );

    let mut command = Command::new(&interpreter);
    command
        .arg("-B")
        .arg("-u")
        .arg(&sandbox.script)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let rpc_env = RpcEnv {
        root: &sandbox.root,
        requests: &sandbox.requests,
        responses: &sandbox.responses,
        token: &sandbox.token,
        timeout_seconds: EXECUTE_CODE_TIMEOUT.as_secs(),
    };
    configure_child_env(&mut command, &sandbox.home, Some(&rpc_env));
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(ToolError::handler(format!(
                "execute_code could not start the Python interpreter: {error}"
            )))
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::internal("execute_code lost its stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::internal("execute_code lost its stderr pipe"))?;
    let stdout_rx = spawn_capture_reader(
        "execute-code-stdout",
        stdout,
        MAX_EXECUTE_CODE_STDOUT_BYTES,
        STDOUT_HEAD_BYTES,
    );
    let stderr_rx = spawn_capture_reader(
        "execute-code-stderr",
        stderr,
        MAX_EXECUTE_CODE_STDERR_BYTES,
        STDERR_HEAD_BYTES,
    );

    let exec_start = Instant::now();
    let deadline = exec_start
        + context
            .remaining()
            .min(EXECUTE_CODE_TIMEOUT)
            .max(Duration::from_millis(1));
    let mut timed_out = false;
    let exit_status = loop {
        if context.is_cancelled() {
            terminate_tree(&mut child);
            let _ = join_capture(stdout_rx, Duration::from_millis(500));
            let _ = join_capture(stderr_rx, Duration::from_millis(500));
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "execute_code cancelled; the sandbox child process group was killed",
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                terminate_tree(&mut child);
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for the Python child: {error}"
                )));
            }
        }
        if Instant::now() + RESULT_MARGIN >= deadline {
            timed_out = true;
            terminate_tree(&mut child);
            break None;
        }
        rpc.service();
        thread::sleep(RPC_POLL_INTERVAL);
    };

    let stdout_capture = join_capture(stdout_rx, Duration::from_millis(1_000));
    let stderr_capture = join_capture(stderr_rx, Duration::from_millis(1_000));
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
        "kernel": {
            "persistent": false,
            "reused": false,
            "mode": "per-call",
            "state_reset": false,
            "reset_requested": reset,
            "note": "this candidate has no persistent kernel; every call starts a fresh process"
        }
    });
    if let Some(message) = error {
        result["error"] = json!(message);
    }
    if let Some(fallback) = cwd_fallback {
        result["cwd_fallback"] = json!(fallback);
    }
    if !rpc.errors.is_empty() {
        result["tool_errors"] = json!(rpc.errors);
    }
    Ok(result)
}

fn round_seconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

// ── Interpreter and cwd resolution ──────────────────────────────────────────

fn resolve_interpreter(
    config: &CodeExecutionConfig,
    context: &ToolContext,
) -> Result<PathBuf, ToolError> {
    if let Some(candidate) = &config.python {
        if !candidate.is_absolute() {
            return Err(ToolError::handler(format!(
                "execute_code interpreter '{}' must be an absolute path",
                candidate.display()
            )));
        }
        let canonical = validate_interpreter(candidate)?;
        if probe_interpreter(&canonical, context)? {
            return Ok(canonical);
        }
        return Err(ToolError::handler(format!(
            "execute_code interpreter '{}' is not a usable Python 3.8+ runtime",
            canonical.display()
        )));
    }
    for name in ["python3", "python"] {
        let Some(candidate) = find_on_path(name) else {
            continue;
        };
        let Ok(canonical) = validate_interpreter(&candidate) else {
            continue;
        };
        if probe_interpreter(&canonical, context)? {
            return Ok(canonical);
        }
    }
    Err(ToolError::handler(
        "execute_code requires a Python 3.8+ interpreter; set HERMES_EXECUTE_CODE_PYTHON to an absolute path or place python3 on PATH",
    ))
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

fn probe_interpreter(path: &Path, context: &ToolContext) -> Result<bool, ToolError> {
    let home = std::env::temp_dir();
    let mut command = Command::new(path);
    command
        .arg("-c")
        .arg("import sys; raise SystemExit(0 if sys.version_info >= (3, 8) else 1)")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_child_env(&mut command, &home, None);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return Ok(false),
    };
    let window = INTERPRETER_PROBE_TIMEOUT.min(context.remaining().saturating_sub(RESULT_MARGIN));
    if window.is_zero() {
        terminate_tree(&mut child);
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "execute_code has no remaining deadline to probe the interpreter",
        ));
    }
    let deadline = Instant::now() + window;
    loop {
        context.check()?;
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {}
            Err(_) => {
                terminate_tree(&mut child);
                return Ok(false);
            }
        }
        if Instant::now() >= deadline {
            terminate_tree(&mut child);
            return Ok(false);
        }
        thread::sleep(WAIT_POLL_INTERVAL);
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
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    fn create(config: &CodeExecutionConfig, code: &str) -> Result<Self, ToolError> {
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
            })
        })();
        if created.is_err() {
            let _ = fs::remove_dir_all(&root);
        }
        created
    }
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

fn configure_child_env(command: &mut Command, home: &Path, rpc: Option<&RpcEnv<'_>>) {
    command.env_clear();
    let path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    command.env("PATH", path);
    command.env("HOME", home);
    command.env("TMPDIR", home);
    command.env("TMP", home);
    command.env("TEMP", home);
    for key in [
        "LANG", "LC_ALL", "LC_CTYPE", "TERM", "USER", "LOGNAME", "SHELL", "TZ",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONUNBUFFERED", "1");
    if let Some(rpc) = rpc {
        command
            .env("PYTHONPATH", rpc.root)
            .env("HERMES_RPC_DIR", rpc.requests)
            .env("HERMES_RPC_RESPONSE_DIR", rpc.responses)
            .env("HERMES_RPC_TOKEN", rpc.token)
            .env("HERMES_RPC_TIMEOUT", rpc.timeout_seconds.to_string());
    }
}

struct RpcEnv<'a> {
    root: &'a Path,
    requests: &'a Path,
    responses: &'a Path,
    token: &'a str,
    timeout_seconds: u64,
}

// ── RPC service ─────────────────────────────────────────────────────────────

struct RpcService<'a> {
    context: &'a ToolContext,
    runtime: ToolRuntime,
    root: PathBuf,
    requests: PathBuf,
    responses: PathBuf,
    home: PathBuf,
    token: String,
    max_calls: usize,
    calls: usize,
    errors: Vec<Value>,
    log_entries: usize,
}

impl<'a> RpcService<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        context: &'a ToolContext,
        runtime: ToolRuntime,
        root: PathBuf,
        requests: PathBuf,
        responses: PathBuf,
        home: PathBuf,
        token: String,
        max_calls: usize,
    ) -> Self {
        Self {
            context,
            runtime,
            root,
            requests,
            responses,
            home,
            token,
            max_calls,
            calls: 0,
            errors: Vec::new(),
            log_entries: 0,
        }
    }

    fn service(&mut self) {
        let Ok(entries) = fs::read_dir(&self.requests) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for path in paths.into_iter().take(32) {
            let Some(seq) = request_sequence(&path) else {
                continue;
            };
            let raw = match read_rpc_request(&path) {
                Ok(raw) => raw,
                Err(_) => {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            };
            let _ = fs::remove_file(&path);
            let request: Value = match serde_json::from_slice(&raw) {
                Ok(value) => value,
                Err(_) => {
                    self.respond(
                        seq,
                        rpc_error("invalid RPC request JSON", "invalid_arguments"),
                    );
                    continue;
                }
            };
            if !constant_time_eq(
                request.get("token").and_then(Value::as_str).unwrap_or(""),
                &self.token,
            ) {
                self.respond(seq, rpc_error("unauthorized RPC request", "unauthorized"));
                continue;
            }
            if request.get("seq").and_then(Value::as_u64) != Some(seq) {
                self.respond(
                    seq,
                    rpc_error("RPC request sequence mismatch", "invalid_arguments"),
                );
                continue;
            }
            let tool = request
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
            let Some(args) = args.as_object() else {
                self.respond(
                    seq,
                    rpc_error("RPC tool arguments must be an object", "invalid_arguments"),
                );
                continue;
            };
            if tool == "web_search" || tool == "web_extract" {
                self.respond(seq, rpc_error(
                    "web tools are not available inside execute_code in this candidate: no web provider or external network credential is loaded",
                    "not_implemented",
                ));
                continue;
            }
            if !EXECUTE_CODE_LOCAL_TOOLS.contains(&tool.as_str()) {
                self.respond(
                    seq,
                    rpc_error(
                        &format!(
                            "tool '{tool}' is not available in execute_code. Available: {}",
                            EXECUTE_CODE_LOCAL_TOOLS.join(", ")
                        ),
                        "not_implemented",
                    ),
                );
                continue;
            }
            if self.calls >= self.max_calls {
                self.respond(seq, rpc_error(
                    &format!(
                        "Tool call limit reached ({}). No more tool calls allowed in this execution.",
                        self.max_calls
                    ),
                    "limit_reached",
                ));
                continue;
            }
            self.calls += 1;
            let started = Instant::now();
            let result = if tool == "terminal" {
                self.terminal(args)
            } else {
                self.dispatch_tool(&tool, args)
            };
            self.record_result(&tool, &result, started.elapsed());
            self.respond(seq, result);
        }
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
        if let Some(message) = terminal_lifecycle_rejection(command_text) {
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
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(command_text)
            .current_dir(&workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child_env(&mut command, &self.home, None);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return rpc_error(
                    &format!("terminal() could not start the shell: {error}"),
                    "handler_error",
                )
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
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
        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            if self.context.is_cancelled() {
                terminate_tree(&mut child);
                return rpc_error(
                    "terminal() cancelled with the execute_code call",
                    "cancelled",
                );
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(error) => {
                    terminate_tree(&mut child);
                    return rpc_error(
                        &format!("terminal() could not wait for the shell: {error}"),
                        "handler_error",
                    );
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                terminate_tree(&mut child);
                break None;
            }
            thread::sleep(RPC_POLL_INTERVAL);
        };
        let stdout_capture = stdout_rx
            .map(|rx| join_capture(rx, Duration::from_millis(500)))
            .unwrap_or_default();
        let stderr_capture = stderr_rx
            .map(|rx| join_capture(rx, Duration::from_millis(500)))
            .unwrap_or_default();
        let stdout_rendered =
            render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
        let stderr_rendered =
            render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
        let mut output = stdout_rendered.text;
        if !stderr_rendered.text.is_empty() {
            output.push_str("\n--- stderr ---\n");
            output.push_str(&stderr_rendered.text);
        }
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

    fn respond(&self, seq: u64, result: Value) {
        let path = self.responses.join(format!("res_{seq:06}.json"));
        let mut envelope = json!({"result": result});
        let mut raw = match serde_json::to_vec(&envelope) {
            Ok(raw) => raw,
            Err(_) => return,
        };
        if raw.len() > MAX_RPC_RESPONSE_BYTES {
            envelope = json!({
                "result": {
                    "error": "tool result exceeded the sandbox RPC response cap",
                    "code": "result_too_large"
                }
            });
            raw = match serde_json::to_vec(&envelope) {
                Ok(raw) => raw,
                Err(_) => return,
            };
        }
        let _ = fs::remove_file(&path);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let Ok(mut file) = options.open(&path) else {
            return;
        };
        let _ = file.write_all(&raw);
    }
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

fn request_sequence(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("req_")?.strip_suffix(".json")?;
    if stem.len() < 6 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

fn read_rpc_request(path: &Path) -> Result<Vec<u8>, ()> {
    let metadata = fs::symlink_metadata(path).map_err(|_| ())?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_RPC_REQUEST_BYTES as u64 {
        return Err(());
    }
    fs::read(path).map_err(|_| ())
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

fn spawn_capture_reader<R: Read + Send + 'static>(
    name: &str,
    mut reader: R,
    cap: usize,
    head_cap: usize,
) -> Receiver<Capture> {
    let (sender, receiver) = mpsc::channel();
    let _ = thread::Builder::new().name(name.to_owned()).spawn(move || {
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
        let _ = sender.send(capture);
    });
    receiver
}

fn join_capture(receiver: Receiver<Capture>, timeout: Duration) -> Capture {
    receiver.recv_timeout(timeout).unwrap_or_default()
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

fn terminate_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("kill -9 -{pid}"))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ── Conservative lifecycle guard ────────────────────────────────────────────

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
