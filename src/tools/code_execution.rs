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
//!   mandatory and is accepted only after both binary identity checks and a
//!   behavioral sentinel probe: the candidate version must have the expected
//!   `bubblewrap N.N.N` shape, advertise the required options, refuse an
//!   unknown option, and, inside a real sandbox, hide a host file and AF_UNIX
//!   socket, keep `/etc/passwd`, `/etc/shadow`, `/root`, host PIDs, `/sys`,
//!   `/dev/mem`, and a host loopback listener unreachable, show a private PID
//!   namespace, keep `/usr` read-only, and make only the declared workspace
//!   and private TMPDIR writable. A `/bin/true`-style shim or a shim that
//!   strips the sandbox arguments and runs unsandboxed is refused before user
//!   code. Unsupported platforms fail closed; this is not a Windows backend.
//! - The child environment is rebuilt from an explicit non-secret allowlist.
//!   No ambient `HERMES_*`, provider key, token, password, or other credential
//!   name is inherited. `PATH` is rebuilt from the mounted interpreter/runtime
//!   directories. A per-call HMAC-SHA256 key and call id are delivered on the
//!   child's stdin; each request file carries only a sequence, a body string,
//!   and a per-request HMAC tag, never the reusable key. The sandboxed script
//!   can still recover the key from its own memory, and a same-uid process can
//!   use ptrace/memory access where the kernel allows it; the key is a
//!   request-integrity capability, not a secret from the script.
//! - The sandbox sees read-only runtime/interpreter mounts, the private
//!   per-call directory, and the explicit script workspace. Host `/home`
//!   (except the interpreter prefix), `/root`, `/etc/passwd`/`/etc/shadow` and
//!   other `/etc` data (only `ld.so.cache` and `localtime` are mounted),
//!   `/proc` host state, `/sys`, host devices, host `/tmp`, and ambient
//!   network are not mounted. `/proc` is a fresh namespace procfs; `/dev` is
//!   bubblewrap's minimal device set; `/tmp` is a private tmpfs.
//! - A configured `HERMES_EXECUTE_CODE_CWD` must be a real, absolute, strict
//!   descendant of a trusted workspace root: `HERMES_EXECUTE_CODE_WORKSPACE_ROOT`,
//!   the bound profile's dedicated `execute-code` directory, or (test seam)
//!   the private root. The root must be owned by the effective uid (or root),
//!   not group/other-writable, not a broad system/temp/credential directory,
//!   and 0700 when under a temp root. The workspace is opened with
//!   `openat2(NO_SYMLINKS|NO_MAGICLINKS)` and bind-mounted with `--bind-fd`, so
//!   a symlink replacement cannot redirect the mount; a symlinked cwd is
//!   refused. `/etc`, `/root`, `/run`, `/tmp`, `/var`, the host root, home
//!   roots, credential directories, and broad system/runtime trees are never
//!   accepted as a workspace.
//! - Per-call write limits combine kernel `RLIMIT_FSIZE` (64 MiB per file)
//!   with parent-side metering of the workspace: new aggregate bytes and new
//!   entries are bounded (defaults 64 MiB and 2048) and a quota breach kills
//!   the job. Metering is a periodic tree walk plus a final check, so a
//!   transient write/delete burst is only approximately counted; the kernel
//!   per-file bound remains the hard limit.
//! - Scripts may call `read_file`, `write_file`, `search_files`, `patch`, and
//!   foreground `terminal` through a private file-based RPC bridge. Requests
//!   are opened `O_NOFOLLOW|O_NONBLOCK` and must be regular files; FIFOs,
//!   devices, directories, symlinks, oversize files, replay, gaps, malformed
//!   JSON, and bad HMAC tags are refused or answered without blocking. The file
//!   tools are the existing Rust handlers confined to the script's working
//!   directory. `terminal` is a bounded foreground shell inside the same
//!   sandbox and its command line is checked by a structural lexer, not a
//!   token filter: shell metacharacters, command/parameter substitution,
//!   background operators, heredocs, process substitution, nested shells,
//!   interpreters/wrappers, signalling, persistence, namespace/privilege
//!   tools, PTY handoff tools, and redirections outside the workspace are
//!   refused. Forbidden program basenames are matched after absolute paths, so
//!   `/usr/bin/kill`, `/usr/bin/setsid`, and `/bin/nohup` fail closed. The OS
//!   sandbox remains the confinement boundary; text policy is defense in
//!   depth and cannot inspect arbitrary programs/scripts that a permitted
//!   executable might run.
//! - The capability is not in the default production registry. A gateway
//!   session must negotiate the separate `code_execution` toolset explicitly;
//!   `clarify` never implies it. A plain `hermes tools call execute_code`
//!   remains a catalogued `not_implemented` refusal.
//! - Timeout, cancellation, output caps, tool-call budget, script size, RPC
//!   capability, request/response sizes, workspace quotas, and the private
//!   sandbox path are checked before or while the child runs. stdout/stderr
//!   are drained nonblocking on the dispatch thread; there are no detached
//!   capture readers. The complete bubblewrap job is killed and reaped on
//!   success, error, timeout, cancellation, malformed RPC, and quota breach;
//!   `--die-with-parent` and a process group bound every exit path, and the
//!   synchronous dispatcher joins the execute_code worker before returning a
//!   timeout or cancellation outcome.
//!
//! This is an OS-enforced local sandbox, but it is not the oracle's full
//! approval, identity, secret-sanitizer, container, or remote-backend design.
//! The explicit session capability remains the authorization boundary; the
//! sandbox is the confinement boundary. The oracle's whole-script approval
//! flow, lifecycle identity probe, persistent kernel, remote/container
//! backends, web tools, and general secret redaction of arbitrary script
//! output are not implemented in this wave. A conservative textual lifecycle
//! guard refuses obvious gateway restart/stop and interpreter-kill commands
//! (including through `os.system`, `subprocess`, `exec`, or `terminal`);
//! redaction replaces exact key occurrences only, not split or encoded forms.
//! Same-uid ptrace/memory access to the sandboxed process is not prevented.

use super::{
    filesystem, DispatchLimits, DispatchRequest, DispatchStatus, PropertySchema, RegistryError,
    Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry, ToolRuntime, ToolSchema,
};
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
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
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const BACKEND_IDENTITY_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTURE_SETTLE: Duration = Duration::from_millis(150);
const MAX_TOOL_ERRORS_IN_RESULT: usize = 5;
const MAX_TOOL_ERROR_CHARS: usize = 300;
const MAX_TOOL_LOG_ENTRIES: usize = 64;
const EXECUTE_CODE_STUB: &str = include_str!("execute_code_stub.py");

/// Default per-call ceiling for bytes newly written to the configured host
/// workspace. `RLIMIT_FSIZE` bounds each file; this bounds the whole call.
pub const MAX_EXECUTE_CODE_WRITE_BYTES: u64 = 64 * 1024 * 1024;

/// Default per-call ceiling for new directory entries created in the
/// configured host workspace.
pub const MAX_EXECUTE_CODE_WRITE_FILES: u64 = 2048;

/// Refuse a configured host workspace that is too large to meter within one
/// bounded walk; the private per-call directory is always small.
const MAX_WORKSPACE_METER_ENTRIES: u64 = 250_000;
const WORKSPACE_QUOTA_INTERVAL: Duration = Duration::from_millis(500);

/// Required bubblewrap command-line surface. Presence is checked against
/// `bwrap --help` and, more importantly, every option is exercised by the
/// behavioral isolation probe (a shim that merely prints this list still fails
/// to run the sentinel script).
const REQUIRED_BWRAP_OPTIONS: &[&str] = &[
    "--unshare-user",
    "--unshare-ipc",
    "--unshare-pid",
    "--unshare-net",
    "--unshare-uts",
    "--die-with-parent",
    "--cap-drop",
    "--hostname",
    "--ro-bind",
    "--bind-fd",
    "--tmpfs",
    "--proc",
    "--dev",
    "--chdir",
];

/// Hard per-process resource limits installed by the sandbox wrapper before
/// the interpreter or shell is exec'd. The wrapper and the kernel enforce
/// these; a script cannot raise the hard limits.
const SANDBOX_RUNTIME_WRAPPER: &str = r#"import os, resource, sys
LIMITS = (
    (resource.RLIMIT_CPU, 300),
    (resource.RLIMIT_FSIZE, 64 * 1024 * 1024),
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
elif mode == "file":
    os.execv(sys.executable, [sys.executable, "-B", sys.argv[2]])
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
    "Scripts run in a fresh Linux bubblewrap sandbox whose backend is verified behaviorally: ",
    "private user/IPC/PID/network/UTS/mount namespaces, read-only interpreter/runtime mounts, a ",
    "private per-call directory, a private /tmp tmpfs, and only the declared script workspace ",
    "writable. In-sandbox sentinels prove host files, host sockets, host PIDs, /etc/passwd, ",
    "/etc/shadow, /root, /sys, /dev/mem, and a host loopback listener are unreachable; a shim ",
    "bubblewrap or a forged version/help string is refused before user code. A configured ",
    "HERMES_EXECUTE_CODE_CWD must be a real, symlink-free strict descendant of a trusted ",
    "workspace root (HERMES_EXECUTE_CODE_WORKSPACE_ROOT or the profile execute-code directory); ",
    "/etc, /root, /run, /tmp, /var, home roots, and broad system roots are refused. A missing ",
    "configured directory falls back to the private directory with cwd_fallback. The RPC key is ",
    "per-call and request files carry only HMAC tags, but the sandboxed script can recover the ",
    "key from its own memory and same-uid ptrace is not prevented. There is no persistent state: ",
    "variables do not survive calls and reset is a no-op.\n\n",
    "Limits: 300 second ceiling (or the caller's shorter deadline), 50 tool calls, 50 KB stdout ",
    "and 10 KB stderr kept inline with head/tail truncation metadata, kernel-enforced CPU/file/",
    "process/fd limits, and per-call workspace byte/entry quotas. The sandbox backend is required; ",
    "if bubblewrap, its identity/behavior probe, the namespaces, or the isolation sentinels are ",
    "unavailable, execute_code refuses before running any script. Terminal is foreground-only ",
    "with structural argv/operator checks (no shells, interpreters, backgrounding, signalling, ",
    "persistence, PTY handoff, substitution, or host redirection). No web tools, external network, ",
    "credentials, MCP/plugins, remote backend, or approval prompt are available in this candidate; ",
    "unsupported calls fail with not_implemented. Not a Windows backend and no full-parity claim."
);

/// Explicit configuration for one execute_code capability registry.
///
/// `from_env` reads only non-secret operator paths
/// (`HERMES_EXECUTE_CODE_PYTHON`, `HERMES_EXECUTE_CODE_CWD`,
/// `HERMES_EXECUTE_CODE_WORKSPACE_ROOT`, `HERMES_EXECUTE_CODE_TMPDIR`,
/// `HERMES_EXECUTE_CODE_BWRAP`). Deterministic tests construct the config
/// directly instead of mutating process environment.
#[derive(Clone, Debug, Default)]
pub struct CodeExecutionConfig {
    python: Option<PathBuf>,
    cwd: Option<PathBuf>,
    private_root: Option<PathBuf>,
    workspace_root: Option<PathBuf>,
    bwrap: Option<PathBuf>,
    max_tool_calls: usize,
    max_write_bytes: u64,
    max_write_files: u64,
}

impl CodeExecutionConfig {
    /// Read the explicit operator path seams. Empty values count as unset.
    pub fn from_env() -> Self {
        Self {
            python: env_path("HERMES_EXECUTE_CODE_PYTHON"),
            cwd: env_path("HERMES_EXECUTE_CODE_CWD"),
            private_root: env_path("HERMES_EXECUTE_CODE_TMPDIR"),
            workspace_root: env_path("HERMES_EXECUTE_CODE_WORKSPACE_ROOT"),
            bwrap: env_path("HERMES_EXECUTE_CODE_BWRAP"),
            max_tool_calls: MAX_EXECUTE_CODE_TOOL_CALLS,
            max_write_bytes: MAX_EXECUTE_CODE_WRITE_BYTES,
            max_write_files: MAX_EXECUTE_CODE_WRITE_FILES,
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
    /// path, must pass binary identity checks, and must pass the behavioral
    /// namespace/mount/network sentinel probe; there is no fallback.
    pub fn with_bwrap(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap = Some(path.into());
        self
    }

    /// The only directory tree from which a configured
    /// `HERMES_EXECUTE_CODE_CWD` may be selected. Without this (or a bound
    /// profile home) a configured cwd is refused; the private per-call
    /// directory remains available.
    pub fn with_workspace_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(path.into());
        self
    }

    /// Set the trusted workspace root only when the operator did not provide
    /// `HERMES_EXECUTE_CODE_WORKSPACE_ROOT`. The gateway uses this to bind the
    /// profile's dedicated `execute-code` directory.
    pub fn with_default_workspace_root(mut self, path: impl Into<PathBuf>) -> Self {
        if self.workspace_root.is_none() {
            self.workspace_root = Some(path.into());
        }
        self
    }

    /// Lower the tool-call budget for this runtime. Values above the oracle
    /// ceiling are clamped; zero means the default.
    pub fn with_max_tool_calls(mut self, max_tool_calls: usize) -> Self {
        self.max_tool_calls = max_tool_calls;
        self
    }

    /// Set the per-call workspace write quota. Zero means the default.
    pub fn with_write_quota(mut self, max_bytes: u64, max_files: u64) -> Self {
        self.max_write_bytes = max_bytes;
        self.max_write_files = max_files;
        self
    }

    fn tool_call_budget(&self) -> usize {
        if self.max_tool_calls == 0 {
            MAX_EXECUTE_CODE_TOOL_CALLS
        } else {
            self.max_tool_calls.min(MAX_EXECUTE_CODE_TOOL_CALLS)
        }
    }

    fn write_quota(&self) -> (u64, u64) {
        (
            if self.max_write_bytes == 0 {
                MAX_EXECUTE_CODE_WRITE_BYTES
            } else {
                self.max_write_bytes
            },
            if self.max_write_files == 0 {
                MAX_EXECUTE_CODE_WRITE_FILES
            } else {
                self.max_write_files
            },
        )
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
    registry.set_timeout_ceiling("execute_code", EXECUTE_CODE_TIMEOUT)?;
    registry.set_cleanup_join("execute_code")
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

    // The backend identity is checked before the private directory exists;
    // namespace/mount/network behavior is proven with in-sandbox sentinels
    // after the interpreter and workspace are resolved and before user code.
    let backend = SandboxBackend::resolve(config, context)?;
    context.check()?;
    let sandbox = Sandbox::create(config, &backend, code)?;
    let (cwd, cwd_source, cwd_fallback, trusted_root) =
        resolve_script_cwd(config, &sandbox, context)?;
    let workspace = match &trusted_root {
        Some(root) => Workspace::open_under(root, &cwd)?,
        None => Workspace::open(&cwd)?,
    };
    let interpreter = resolve_interpreter(config, &sandbox, &workspace, context)?;
    verify_sandbox_isolation(&sandbox, &workspace, &interpreter, context)?;
    context.check()?;

    let tool_root = cwd.clone();
    let internal = build_internal_runtime(&tool_root)?;
    let (max_write_bytes, max_write_files) = config.write_quota();
    let mut rpc = RpcService::new(
        context,
        internal,
        &sandbox,
        tool_root,
        interpreter.clone(),
        config.tool_call_budget(),
        WorkspaceQuota::new(&cwd, max_write_bytes, max_write_files)?,
    );

    let mut command = sandbox.command(&interpreter, &workspace, SandboxMode::Script)?;
    command.stdin(Stdio::piped());
    let spawn_fds = sandbox.spawn_fds(&workspace);
    let mut child = spawn_sandboxed(command, &spawn_fds).map_err(|error| {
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
    let mut stdout_pump =
        match CapturePump::new(stdout, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES) {
            Ok(pump) => pump,
            Err(error) => {
                child.terminate();
                return Err(error);
            }
        };
    let mut stderr_pump =
        match CapturePump::new(stderr, MAX_EXECUTE_CODE_STDERR_BYTES, STDERR_HEAD_BYTES) {
            Ok(pump) => pump,
            Err(error) => {
                child.terminate();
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
        stdout_pump.pump();
        stderr_pump.pump();
        if context.is_cancelled() {
            child.terminate();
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
            return Err(error);
        }
        if let Err(error) = rpc.check_quota() {
            child.terminate();
            return Err(error);
        }
        thread::sleep(RPC_POLL_INTERVAL);
    };

    let (stdout_capture, stderr_capture) = finish_captures(stdout_pump, stderr_pump);
    rpc.check_quota_now()?;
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

    redact_in_place(&mut output, &sandbox.key);
    let mut errors = std::mem::take(&mut rpc.errors);
    for error in &mut errors {
        redact_json_value(error, &sandbox.key);
    }

    let (max_write_bytes, max_write_files) = config.write_quota();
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
            "verified": true,
            "bubblewrap_version": sandbox.backend.version,
            "binary_sha256": sandbox.backend.digest,
            "isolation_probe": "namespace-mount-network-pid-sentinel",
            "namespaces": ["user", "mount", "pid", "net", "ipc", "uts"],
            "network": "none",
            "host_home": "not-mounted",
            "capability": "stdin-hmac-per-request",
            "capability_note": "the sandboxed script necessarily holds the HMAC key in its own memory; same-uid ptrace/memory access is not prevented and split/encoded output is only partially redacted"
        },
        "workspace_limits": {
            "max_new_bytes": max_write_bytes,
            "max_new_entries": max_write_files,
            "enforcement": "kernel RLIMIT_FSIZE per file plus parent-side tree metering"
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
    redact_json_value(&mut result, &sandbox.key);
    Ok(result)
}

fn round_seconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

// ── Sandbox backend and mounts ──────────────────────────────────────────────

#[derive(Clone, Debug)]
struct SandboxBackend {
    bwrap: PathBuf,
    version: String,
    digest: String,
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
            let (path, explicit) = resolve_backend_path(config)?;
            let path = validate_sandbox_binary(&path, explicit)?;
            let digest = sha256_file(&path)?;
            let backend = Self {
                bwrap: path,
                version: String::new(),
                digest,
            };
            backend
                .clone()
                .verify_identity(context)
                .map(|version| Self { version, ..backend })
        }
    }

    /// Identity checks beyond the basename: version shape, required option
    /// surface, and refusal of an unknown option. `/bin/true`-style shims exit
    /// zero for all of these arguments and fail here; a shim that forges the
    /// text still has to pass the behavioral sentinel probe.
    #[cfg(target_os = "linux")]
    fn verify_identity(&self, context: &ToolContext) -> Result<String, ToolError> {
        let (version_status, version_stdout, version_stderr) = run_capture(
            self.plain_command(["--version"]),
            context,
            BACKEND_IDENTITY_TIMEOUT,
            "bubblewrap --version",
        )?;
        let version_text = format!(
            "{}{}",
            String::from_utf8_lossy(&version_stdout.bytes()),
            String::from_utf8_lossy(&version_stderr.bytes())
        );
        let version = parse_bubblewrap_version(&version_text).ok_or_else(|| {
            ToolError::handler(format!(
                "execute_code refuses a non-bubblewrap sandbox binary '{}': --version did not report a bubblewrap version (exit {}): {}",
                self.bwrap.display(),
                version_status.and_then(|status| status.code()).unwrap_or(-1),
                truncate_chars(version_text.trim(), 300)
            ))
        })?;
        if !version_status.is_some_and(|status| status.success()) {
            return Err(ToolError::handler(format!(
                "execute_code refuses sandbox binary '{}': --version exited non-zero",
                self.bwrap.display()
            )));
        }

        let (help_status, help_stdout, help_stderr) = run_capture(
            self.plain_command(["--help"]),
            context,
            BACKEND_IDENTITY_TIMEOUT,
            "bubblewrap --help",
        )?;
        let help_text = format!(
            "{}{}",
            String::from_utf8_lossy(&help_stdout.bytes()),
            String::from_utf8_lossy(&help_stderr.bytes())
        );
        if !help_status.is_some_and(|status| status.success()) {
            return Err(ToolError::handler(format!(
                "execute_code refuses sandbox binary '{}': --help exited non-zero",
                self.bwrap.display()
            )));
        }
        let missing: Vec<&str> = REQUIRED_BWRAP_OPTIONS
            .iter()
            .copied()
            .filter(|option| !help_text.contains(option))
            .collect();
        if !missing.is_empty() {
            return Err(ToolError::handler(format!(
                "execute_code refuses sandbox binary '{}': it does not advertise required bubblewrap options {}",
                self.bwrap.display(),
                missing.join(", ")
            )));
        }

        let (bogus_status, bogus_stdout, bogus_stderr) = run_capture(
            self.plain_command(["--hermes-execute-code-unsupported-option"]),
            context,
            BACKEND_IDENTITY_TIMEOUT,
            "bubblewrap unknown-option probe",
        )?;
        match bogus_status {
            Some(status) if !status.success() => {}
            Some(status) => {
                return Err(ToolError::handler(format!(
                    "execute_code refuses sandbox binary '{}': it accepted an unknown bubblewrap option with exit {} (a shim that ignores arguments is not bubblewrap): {}{}",
                    self.bwrap.display(),
                    status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&bogus_stdout.bytes()).trim(),
                    String::from_utf8_lossy(&bogus_stderr.bytes()).trim()
                )))
            }
            None => {
                return Err(ToolError::handler(format!(
                    "execute_code refuses sandbox binary '{}': the unknown-option probe timed out; a real bubblewrap rejects unknown options immediately",
                    self.bwrap.display()
                )))
            }
        }
        Ok(version)
    }

    #[cfg(target_os = "linux")]
    fn plain_command<const N: usize>(&self, args: [&str; N]) -> Command {
        let mut command = Command::new(&self.bwrap);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    #[cfg(not(target_os = "linux"))]
    fn verify_identity(&self, _context: &ToolContext) -> Result<String, ToolError> {
        Err(ToolError::handler(
            "execute_code has no Linux bubblewrap identity probe on this platform",
        ))
    }
}

fn parse_bubblewrap_version(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    let raw = line.strip_prefix("bubblewrap ")?;
    let mut parts = raw.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(format!("{major}.{minor}.{patch}"))
}

fn resolve_backend_path(config: &CodeExecutionConfig) -> Result<(PathBuf, bool), ToolError> {
    if let Some(explicit) = &config.bwrap {
        if !explicit.is_absolute() {
            return Err(ToolError::handler(format!(
                "HERMES_EXECUTE_CODE_BWRAP '{}' must be an absolute path",
                explicit.display()
            )));
        }
        return Ok((explicit.clone(), true));
    }
    for candidate in ["/usr/bin/bwrap", "/usr/local/bin/bwrap"] {
        let path = Path::new(candidate);
        if path.exists() {
            return Ok((path.to_path_buf(), false));
        }
    }
    Err(ToolError::handler(
        "execute_code requires the bubblewrap sandbox binary (default /usr/bin/bwrap, or the absolute HERMES_EXECUTE_CODE_BWRAP path). It refuses to run unsandboxed and does not search PATH.",
    ))
}

fn validate_sandbox_binary(path: &Path, explicit: bool) -> Result<PathBuf, ToolError> {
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
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.len() > 16 * 1024 * 1024 {
            return Err(ToolError::handler(format!(
                "execute_code refuses implausibly large sandbox binary '{}'",
                canonical.display()
            )));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(ToolError::handler(format!(
                "execute_code refuses group/other-writable sandbox binary '{}'",
                canonical.display()
            )));
        }
        let effective = rustix::process::geteuid().as_raw();
        let owner = metadata.uid();
        if owner != 0 && !(explicit && owner == effective) {
            return Err(ToolError::handler(format!(
                "execute_code refuses sandbox binary '{}' owned by uid {owner}; the implicit path must be root-owned and an explicit path must be owned by root or the effective uid",
                canonical.display()
            )));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = explicit;
    }
    Ok(canonical)
}

fn sha256_file(path: &Path) -> Result<String, ToolError> {
    let mut file = fs::File::open(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not hash sandbox binary '{}': {error}",
            path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not hash sandbox binary '{}': {error}",
                path.display()
            ))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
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

/// Broad system/runtime roots that can never be a writable workspace or a
/// trusted workspace root. Temporary roots are handled separately: a private
/// mode-0700 descendant is allowed, the root itself is not.
const DENIED_WORKSPACE_ROOTS: &[&str] = &[
    "/",
    "/home",
    "/root",
    "/etc",
    "/var",
    "/var/tmp",
    "/var/run",
    "/run",
    "/run/user",
    "/tmp",
    "/dev",
    "/dev/shm",
    "/proc",
    "/sys",
    "/boot",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/srv",
    "/mnt",
    "/media",
    "/lost+found",
];

const DENIED_WORKSPACE_PREFIXES: &[&str] = &[
    "/etc", "/root", "/run", "/proc", "/sys", "/dev", "/boot", "/usr", "/bin", "/sbin", "/lib",
    "/lib64", "/var",
];

fn canonical_temp_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    let temp = std::env::temp_dir();
    if let Ok(canonical) = fs::canonicalize(&temp) {
        if !dirs.contains(&canonical) {
            dirs.push(canonical);
        }
    }
    dirs
}

fn is_private_temp_root(path: &Path) -> bool {
    canonical_temp_dirs()
        .iter()
        .any(|temp| temp != path && path.starts_with(temp))
}

#[cfg(unix)]
fn validate_trusted_workspace_root(root: &Path) -> Result<PathBuf, ToolError> {
    use std::os::unix::fs::MetadataExt;

    if !root.is_absolute() || root == Path::new("/") {
        return Err(ToolError::handler(format!(
            "execute_code refuses unsafe workspace root '{}'",
            root.display()
        )));
    }
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(ToolError::handler(format!(
            "execute_code refuses workspace root '{}' containing relative components",
            root.display()
        )));
    }
    let metadata = fs::symlink_metadata(root).map_err(|error| {
        ToolError::handler(format!(
            "execute_code workspace root '{}' is unavailable: {error}",
            root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ToolError::handler(format!(
            "execute_code refuses workspace root '{}': it must be a real directory, not a symlink",
            root.display()
        )));
    }
    let canonical = fs::canonicalize(root).map_err(|error| {
        ToolError::handler(format!(
            "execute_code cannot canonicalize workspace root '{}': {error}",
            root.display()
        ))
    })?;
    if canonical == Path::new("/") {
        return Err(ToolError::handler(
            "execute_code refuses the host root as a workspace root",
        ));
    }
    for denied in DENIED_WORKSPACE_ROOTS {
        if canonical == Path::new(denied) {
            return Err(ToolError::handler(format!(
                "execute_code refuses broad system/runtime directory '{}' as a workspace root",
                canonical.display()
            )));
        }
    }
    for denied in DENIED_WORKSPACE_PREFIXES {
        if *denied == "/var"
            && canonical.starts_with("/var/tmp")
            && is_private_temp_root(&canonical)
        {
            // A dedicated mode-0700 root under /var/tmp is the same class as
            // one under /tmp; the mode check below still applies.
            continue;
        }
        if canonical.starts_with(denied) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace root '{}' inside a host system/runtime tree",
                canonical.display()
            )));
        }
    }
    if let Some(home) = home_directory() {
        if canonical == home || home.starts_with(&canonical) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace root '{}' because it is or contains the host home directory",
                canonical.display()
            )));
        }
        for credential in [".ssh", ".gnupg", ".aws", ".config", ".kube", ".docker"] {
            let protected = home.join(credential);
            if canonical == protected || canonical.starts_with(&protected) {
                return Err(ToolError::handler(format!(
                    "execute_code refuses workspace root '{}' inside a host credential directory",
                    canonical.display()
                )));
            }
        }
    }
    // Reject a home root even when HOME is unset or spoofed: the canonical
    // shape `/home/<user>` (or `/Users/<user>`) is still a credential and
    // configuration root on the common layouts.
    let components = canonical.components().count();
    if components == 3 && (canonical.starts_with("/home") || canonical.starts_with("/Users")) {
        return Err(ToolError::handler(format!(
            "execute_code refuses home directory '{}' as a workspace root; choose a project subdirectory",
            canonical.display()
        )));
    }
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ToolError::handler(format!(
            "execute_code cannot inspect workspace root '{}': {error}",
            canonical.display()
        ))
    })?;
    #[cfg(target_os = "linux")]
    let effective = rustix::process::geteuid().as_raw();
    #[cfg(not(target_os = "linux"))]
    let effective = metadata.uid();
    if metadata.uid() != effective && metadata.uid() != 0 {
        return Err(ToolError::handler(format!(
            "execute_code refuses workspace root '{}' owned by uid {} (effective uid is {effective})",
            canonical.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(ToolError::handler(format!(
            "execute_code refuses group/other-writable workspace root '{}'",
            canonical.display()
        )));
    }
    if is_private_temp_root(&canonical) && metadata.mode() & 0o077 != 0 {
        return Err(ToolError::handler(format!(
            "execute_code workspace root '{}' under a temporary directory must be mode 0700",
            canonical.display()
        )));
    }
    Ok(canonical)
}

#[cfg(not(unix))]
fn validate_trusted_workspace_root(_root: &Path) -> Result<PathBuf, ToolError> {
    Err(ToolError::handler(
        "execute_code trusted workspace roots require the Linux bubblewrap backend",
    ))
}

fn ensure_profile_workspace_root(home: &crate::home::ProfileHome) -> Result<PathBuf, ToolError> {
    let candidate = home.home.join("execute-code");
    match fs::symlink_metadata(&candidate) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ToolError::handler(format!(
                    "execute_code profile workspace '{}' must be a real directory",
                    candidate.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&candidate).map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not create its profile workspace '{}': {error}",
                    candidate.display()
                ))
            })?;
        }
        Err(error) => {
            return Err(ToolError::handler(format!(
                "execute_code could not inspect its profile workspace '{}': {error}",
                candidate.display()
            )))
        }
    }
    let canonical_home = fs::canonicalize(&home.home).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not canonicalize the profile home '{}': {error}",
            home.home.display()
        ))
    })?;
    let canonical = fs::canonicalize(&candidate).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not canonicalize its profile workspace '{}': {error}",
            candidate.display()
        ))
    })?;
    if !canonical.starts_with(&canonical_home) {
        return Err(ToolError::handler(
            "execute_code profile workspace resolved outside the profile home",
        ));
    }
    validate_trusted_workspace_root(&canonical)
}

fn resolve_trusted_workspace_root(
    config: &CodeExecutionConfig,
    context: &ToolContext,
) -> Result<Option<PathBuf>, ToolError> {
    if let Some(root) = &config.workspace_root {
        return Ok(Some(validate_trusted_workspace_root(root)?));
    }
    if let Some(home) = context.profile_home() {
        return Ok(Some(ensure_profile_workspace_root(&home)?));
    }
    if let Some(root) = &config.private_root {
        return Ok(Some(validate_trusted_workspace_root(root)?));
    }
    Ok(None)
}

fn validate_workspace_bind(path: &Path) -> Result<(), ToolError> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(ToolError::handler(
            "execute_code refuses to bind the host root as its writable workspace",
        ));
    }
    for denied in DENIED_WORKSPACE_ROOTS {
        if path == Path::new(denied) {
            return Err(ToolError::handler(format!(
                "execute_code refuses broad host path '{}' as a writable workspace",
                path.display()
            )));
        }
    }
    for denied in DENIED_WORKSPACE_PREFIXES {
        if *denied == "/var" && path.starts_with("/var/tmp") && is_private_temp_root(path) {
            continue;
        }
        if path.starts_with(denied) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace '{}' inside a host system/runtime tree",
                path.display()
            )));
        }
    }
    if let Some(home) = home_directory() {
        if path == home || home.starts_with(path) {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace '{}' because it exposes the host home directory; choose a project subdirectory",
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
    workspace: &Workspace,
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
        match probe_interpreter(sandbox, workspace, &canonical, context)? {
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
    workspace: &Workspace,
    interpreter: &Path,
    context: &ToolContext,
) -> Result<InterpreterProbe, ToolError> {
    let command = sandbox.command(
        interpreter,
        workspace,
        SandboxMode::Probe(SANDBOX_PROBE_CODE),
    )?;
    let window = INTERPRETER_PROBE_TIMEOUT.min(context.remaining().saturating_sub(RESULT_MARGIN));
    if window.is_zero() {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "execute_code has no remaining deadline to probe the interpreter",
        ));
    }
    let (status, stdout_capture, stderr_capture) = run_capture_with_fds(
        command,
        &sandbox.spawn_fds(workspace),
        context,
        window,
        "sandboxed interpreter probe",
    )?;
    let stdout_text = String::from_utf8_lossy(&stdout_capture.bytes()).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_capture.bytes()).into_owned();
    let usable =
        status.is_some_and(|status| status.success()) && stdout_text.contains("HERMES_SANDBOX_OK");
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

/// Prove the configured executable is behaviorally bubblewrap: the sentinel
/// script runs only inside the mounted sandbox, sees no host sentinel/socket,
/// cannot reach a host loopback listener, has its own PID namespace, and sees
/// the declared writable workspace/TMPDIR. A shim that exits zero without
/// applying the mounts never produces the success token.
fn verify_sandbox_isolation(
    sandbox: &Sandbox,
    workspace: &Workspace,
    interpreter: &Path,
    context: &ToolContext,
) -> Result<(), ToolError> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sandbox, workspace, interpreter, context);
        return Err(ToolError::handler(
            "execute_code isolation sentinels require the Linux bubblewrap backend",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let temp = fs::canonicalize(std::env::temp_dir()).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not canonicalize the host temp directory for its probe: {error}"
            ))
        })?;
        let probe_base = create_random_private_dir(&temp, "hermes-execute-code-probe")?;
        let _cleanup = ProbeCleanup(probe_base.clone());
        let outside_file = probe_base.join("outside-sentinel.txt");
        write_private_file(&outside_file, b"HOST-SENTINEL")?;
        // AF_UNIX paths are limited to ~108 bytes; the private sandbox root
        // can be longer, so use a short host /tmp name for the sentinel.
        let outside_socket = PathBuf::from(format!("/tmp/hx-{:016x}.sock", rand::random::<u64>()));
        let _socket_cleanup = PathCleanup(outside_socket.clone());
        let _unix_listener =
            std::os::unix::net::UnixListener::bind(&outside_socket).map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not create its host socket sentinel: {error}"
                ))
            })?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not bind its network sentinel listener: {error}"
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not read its network sentinel address: {error}"
                ))
            })?
            .port();
        let host_home = home_directory().unwrap_or_default();
        let parent_pid = std::process::id();
        let script_path = sandbox.root.join(".hermes-isolation-probe.py");
        let script = isolation_probe_script(
            &outside_file,
            &outside_socket,
            &workspace.path,
            &host_home,
            parent_pid,
            port,
        );
        write_private_file(&script_path, script.as_bytes())?;
        let command =
            sandbox.command(interpreter, workspace, SandboxMode::ProbeFile(&script_path))?;
        let window = SANDBOX_PROBE_TIMEOUT.min(context.remaining().saturating_sub(RESULT_MARGIN));
        if window.is_zero() {
            let _ = fs::remove_file(&script_path);
            return Err(ToolError::new(
                ToolErrorCode::Timeout,
                "execute_code has no remaining deadline for the sandbox isolation probe",
            ));
        }
        let (status, stdout_capture, stderr_capture) = run_capture_with_fds(
            command,
            &sandbox.spawn_fds(workspace),
            context,
            window,
            "sandbox isolation sentinel probe",
        )?;
        let _ = fs::remove_file(&script_path);
        let stdout_text = String::from_utf8_lossy(&stdout_capture.bytes()).into_owned();
        let stderr_text = String::from_utf8_lossy(&stderr_capture.bytes()).into_owned();
        let verified = status.is_some_and(|status| status.success())
            && stdout_text.contains("HERMES_SANDBOX_ISOLATION_OK");
        if verified {
            return Ok(());
        }
        let failures: Vec<&str> = stdout_text
            .lines()
            .filter(|line| line.starts_with("FAIL "))
            .take(8)
            .collect();
        let detail = if failures.is_empty() {
            format!(
                "{}{}",
                truncate_chars(stdout_text.trim(), 600),
                truncate_chars(stderr_text.trim(), 600)
            )
        } else {
            failures.join("; ")
        };
        Err(ToolError::handler(format!(
            "execute_code refuses to run: the sandbox isolation sentinel probe failed (exit {}): {}",
            status.and_then(|status| status.code()).unwrap_or(-1),
            detail
        )))
    }
}

struct ProbeCleanup(PathBuf);

impl Drop for ProbeCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PathCleanup(PathBuf);

impl Drop for PathCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "linux")]
fn isolation_probe_script(
    outside_file: &Path,
    outside_socket: &Path,
    workspace: &Path,
    host_home: &Path,
    parent_pid: u32,
    port: u16,
) -> String {
    let outside_file = serde_json::to_string(&outside_file.to_string_lossy()).unwrap_or_default();
    let outside_socket =
        serde_json::to_string(&outside_socket.to_string_lossy()).unwrap_or_default();
    let workspace = serde_json::to_string(&workspace.to_string_lossy()).unwrap_or_default();
    let host_home = serde_json::to_string(&host_home.to_string_lossy()).unwrap_or_default();
    format!(
        r#"import os, socket, sys
outside_file = {outside_file}
outside_socket = {outside_socket}
workspace = {workspace}
host_home = {host_home}
parent_pid = {parent_pid}
port = {port}
failures = []

def check(name, condition, detail=""):
    if condition:
        print("OK " + name)
    else:
        failures.append(name)
        print("FAIL " + name + ((" " + detail) if detail else ""))

def hidden(path):
    return not os.path.lexists(path)

def writable(path):
    try:
        with open(path, "w", encoding="utf-8") as handle:
            handle.write("probe")
        os.unlink(path)
        return True
    except OSError:
        return False

check("cwd", os.path.realpath(os.getcwd()) == os.path.realpath(workspace))
check("workspace_writable", writable(os.path.join(workspace, ".hermes-probe-write")))
check("tmpdir_writable", writable(os.path.join(os.environ.get("TMPDIR") or "/tmp", ".hermes-probe-write")))
check("host_file_hidden", hidden(outside_file))
check("host_socket_hidden", hidden(outside_socket))
check("etc_passwd_hidden", hidden("/etc/passwd"))
check("etc_shadow_hidden", hidden("/etc/shadow"))
check("root_hidden", hidden("/root"))
check("host_home_hidden", hidden(os.path.join(host_home, ".bashrc")) if host_home else True)
check("dev_mem_hidden", hidden("/dev/mem"))
check("sys_kernel_hidden", hidden("/sys/kernel"))
check("usr_read_only", not writable("/usr/.hermes-probe-write"))

parent_visible = os.path.exists("/proc/%d" % parent_pid)
numeric = sorted(int(entry) for entry in os.listdir("/proc") if entry.isdigit())
check("pid_namespace", os.getppid() in (0, 1) and not parent_visible and parent_pid not in numeric)
check("pid_namespace_ids", len(numeric) <= 3)

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.settimeout(1.0)
try:
    sock.connect(("127.0.0.1", port))
    network_denied = False
except OSError:
    network_denied = True
finally:
    sock.close()
check("network_denied", network_denied)

print("HERMES_SANDBOX_ISOLATION_OK" if not failures else "HERMES_SANDBOX_ISOLATION_FAIL")
sys.exit(0 if not failures else 1)
"#
    )
}

type ResolvedCwd = (PathBuf, &'static str, Option<String>, Option<PathBuf>);

fn resolve_script_cwd(
    config: &CodeExecutionConfig,
    sandbox: &Sandbox,
    context: &ToolContext,
) -> Result<ResolvedCwd, ToolError> {
    let Some(configured) = &config.cwd else {
        return Ok((sandbox.root.clone(), "private", None, None));
    };
    if !configured.is_absolute() {
        return Err(ToolError::handler(format!(
            "HERMES_EXECUTE_CODE_CWD '{}' must be an absolute path",
            configured.display()
        )));
    }
    let metadata = match fs::symlink_metadata(configured) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                sandbox.root.clone(),
                "private",
                Some(configured.to_string_lossy().into_owned()),
                None,
            ));
        }
        Err(error) => {
            return Err(ToolError::handler(format!(
                "execute_code could not inspect configured cwd '{}': {error}",
                configured.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(ToolError::handler(format!(
            "execute_code refuses a symlinked configured cwd '{}'; choose a real directory",
            configured.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(ToolError::handler(format!(
            "execute_code configured cwd '{}' is not a directory",
            configured.display()
        )));
    }
    let Some(root) = resolve_trusted_workspace_root(config, context)? else {
        return Err(ToolError::handler(format!(
            "execute_code refuses configured cwd '{}': no trusted workspace root is configured (set HERMES_EXECUTE_CODE_WORKSPACE_ROOT or bind a profile home)",
            configured.display()
        )));
    };
    let relative = configured.strip_prefix(&root).map_err(|_| {
        ToolError::handler(format!(
            "execute_code refuses configured cwd '{}': it is not lexically under the trusted workspace root '{}'",
            configured.display(),
            root.display()
        ))
    })?;
    if relative.as_os_str().is_empty() {
        return Err(ToolError::handler(format!(
            "execute_code refuses configured cwd '{}': it is the trusted workspace root itself, not a strict descendant",
            configured.display()
        )));
    }
    let mut walked = root.clone();
    for component in relative.components() {
        match component {
            Component::Normal(name) => walked.push(name),
            _ => {
                return Err(ToolError::handler(format!(
                    "execute_code refuses configured cwd '{}': relative components are not allowed",
                    configured.display()
                )))
            }
        }
        let metadata = fs::symlink_metadata(&walked).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not inspect configured cwd component '{}': {error}",
                walked.display()
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(ToolError::handler(format!(
                "execute_code refuses configured cwd '{}': component '{}' is a symlink",
                configured.display(),
                walked.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(ToolError::handler(format!(
                "execute_code configured cwd '{}': component '{}' is not a directory",
                configured.display(),
                walked.display()
            )));
        }
    }
    let canonical = fs::canonicalize(configured).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not canonicalize configured cwd '{}': {error}",
            configured.display()
        ))
    })?;
    if canonical != walked {
        return Err(ToolError::handler(format!(
            "execute_code refuses configured cwd '{}': it resolved to '{}' instead of the verified symlink-free path '{}'",
            configured.display(),
            canonical.display(),
            walked.display()
        )));
    }
    validate_workspace_bind(&canonical)?;
    Ok((canonical, "configured", None, Some(root)))
}

// ── Private sandbox and workspace handles ───────────────────────────────────

struct Workspace {
    path: PathBuf,
    fd: std::fs::File,
}

impl Workspace {
    /// Open a directory for `--bind-fd` without following a symlink in the
    /// final component. The private per-call directory is created by this
    /// process and is safe for this path.
    fn open(path: &Path) -> Result<Self, ToolError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            return Err(ToolError::handler(
                "execute_code workspace descriptors require the Linux bubblewrap backend",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let fd = rfs::open(
                path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not open its workspace '{}' safely: {error}",
                    path.display()
                ))
            })?;
            let file = std::fs::File::from(fd);
            let metadata = file.metadata().map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not inspect its workspace '{}': {error}",
                    path.display()
                ))
            })?;
            if !metadata.is_dir() {
                return Err(ToolError::handler(format!(
                    "execute_code workspace '{}' is not a directory",
                    path.display()
                )));
            }
            Ok(Self {
                path: path.to_path_buf(),
                fd: file,
            })
        }
    }

    /// Open a strict descendant of `root` with `openat2(NO_SYMLINKS)`, so no
    /// component below the trusted root can be redirected by a symlink swap
    /// between validation and mount.
    #[cfg(target_os = "linux")]
    fn open_under(root: &Path, path: &Path) -> Result<Self, ToolError> {
        let relative = path.strip_prefix(root).map_err(|_| {
            ToolError::handler(format!(
                "execute_code refuses workspace '{}' outside '{}'",
                path.display(),
                root.display()
            ))
        })?;
        if relative.as_os_str().is_empty() {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace root '{}' itself as the configured cwd",
                root.display()
            )));
        }
        let root_fd = rfs::open(
            root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not open trusted workspace root '{}': {error}",
                root.display()
            ))
        })?;
        let fd = rfs::openat2(
            &root_fd,
            relative,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            rfs::ResolveFlags::NO_SYMLINKS | rfs::ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code refused workspace '{}': openat2 with NO_SYMLINKS failed: {error}",
                path.display()
            ))
        })?;
        let file = std::fs::File::from(fd);
        let metadata = file.metadata().map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not inspect workspace '{}': {error}",
                path.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(ToolError::handler(format!(
                "execute_code workspace '{}' is not a directory",
                path.display()
            )));
        }
        Ok(Self {
            path: path.to_path_buf(),
            fd: file,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open_under(_root: &Path, _path: &Path) -> Result<Self, ToolError> {
        Err(ToolError::handler(
            "execute_code workspace descriptors require the Linux bubblewrap backend",
        ))
    }
}

struct Sandbox {
    root: PathBuf,
    requests: PathBuf,
    responses: PathBuf,
    home: PathBuf,
    script: PathBuf,
    key: String,
    call_id: String,
    backend: SandboxBackend,
    #[cfg(target_os = "linux")]
    root_fd: std::fs::File,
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
                key: random_hex(32),
                call_id: random_hex(16),
                backend: backend.clone(),
                #[cfg(target_os = "linux")]
                root_fd: open_bind_dir(&canonical_root)?,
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
            "key": self.key,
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

    #[cfg(target_os = "linux")]
    fn spawn_fds<'a>(&'a self, workspace: &'a Workspace) -> Vec<&'a std::fs::File> {
        let mut fds = vec![&self.root_fd];
        if workspace.path != self.root {
            fds.push(&workspace.fd);
        }
        fds
    }

    #[cfg(not(target_os = "linux"))]
    fn spawn_fds<'a>(&'a self, _workspace: &'a Workspace) -> Vec<&'a std::fs::File> {
        Vec::new()
    }

    fn command(
        &self,
        interpreter: &Path,
        workspace: &Workspace,
        mode: SandboxMode<'_>,
    ) -> Result<Command, ToolError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (interpreter, workspace, mode);
            return Err(ToolError::handler(
                "execute_code has no OS-enforced sandbox on this platform",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            if !workspace.path.is_absolute() || !self.root.is_absolute() {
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
            for (target, host_source, link_target) in [
                ("/bin", "/usr/bin", "usr/bin"),
                ("/sbin", "/usr/sbin", "usr/sbin"),
                ("/lib", "/usr/lib", "usr/lib"),
                ("/lib64", "/usr/lib64", "usr/lib64"),
            ] {
                if fs::symlink_metadata(target)
                    .map(|metadata| metadata.file_type().is_dir())
                    .unwrap_or(false)
                {
                    validate_bind_root(Path::new(target))?;
                    command.arg("--ro-bind").arg(target).arg(target);
                } else if Path::new(host_source).is_dir() {
                    command.arg("--symlink").arg(link_target).arg(target);
                }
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
            command
                .arg("--bind-fd")
                .arg(self.root_fd.as_raw_fd().to_string())
                .arg(&self.root);
            if workspace.path != self.root {
                command
                    .arg("--bind-fd")
                    .arg(workspace.fd.as_raw_fd().to_string())
                    .arg(&workspace.path);
            }
            command.arg("--chdir").arg(&workspace.path);
            command.arg("--").arg(interpreter).arg("-c");
            command.arg(SANDBOX_RUNTIME_WRAPPER);
            match mode {
                SandboxMode::Script => {
                    command.arg("script").arg(&self.script);
                }
                SandboxMode::Probe(code) => {
                    command.arg("probe").arg(code);
                }
                SandboxMode::ProbeFile(path) => {
                    command.arg("file").arg(path);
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
    ProbeFile(&'a Path),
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

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(target_os = "linux")]
fn open_bind_dir(path: &Path) -> Result<std::fs::File, ToolError> {
    let fd = rfs::open(
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not open its sandbox directory '{}' safely: {error}",
            path.display()
        ))
    })?;
    Ok(std::fs::File::from(fd))
}

/// Temporarily clear `FD_CLOEXEC` on exactly the directory descriptors that
/// bubblewrap must inherit for `--bind-fd`. The guard restores the flag as soon
/// as `spawn` returns, so no other child keeps these descriptors.
#[cfg(target_os = "linux")]
struct InheritedFds<'a> {
    fds: Vec<&'a std::fs::File>,
}

#[cfg(target_os = "linux")]
impl<'a> InheritedFds<'a> {
    fn enable(fds: &[&'a std::fs::File]) -> std::io::Result<Self> {
        let mut enabled: Vec<&'a std::fs::File> = Vec::new();
        for fd in fds {
            if let Err(error) = rustix::io::fcntl_setfd(*fd, rustix::io::FdFlags::empty()) {
                for previous in &enabled {
                    let _ = rustix::io::fcntl_setfd(*previous, rustix::io::FdFlags::CLOEXEC);
                }
                return Err(error.into());
            }
            enabled.push(fd);
        }
        Ok(Self { fds: enabled })
    }
}

#[cfg(target_os = "linux")]
impl Drop for InheritedFds<'_> {
    fn drop(&mut self) {
        for fd in &self.fds {
            let _ = rustix::io::fcntl_setfd(*fd, rustix::io::FdFlags::CLOEXEC);
        }
    }
}

fn spawn_sandboxed(command: Command, fds: &[&std::fs::File]) -> std::io::Result<ChildGuard> {
    #[cfg(target_os = "linux")]
    {
        let _inherit = InheritedFds::enable(fds)?;
        ChildGuard::spawn(command)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fds;
        ChildGuard::spawn(command)
    }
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

// ── Request authentication and workspace metering ───────────────────────────

fn decode_hex(raw: &str) -> Option<Vec<u8>> {
    if raw.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(raw.len() / 2);
    let chars: Vec<char> = raw.chars().collect();
    for pair in chars.chunks_exact(2) {
        let high = pair[0].to_digit(16)?;
        let low = pair[1].to_digit(16)?;
        bytes.push(((high << 4) | low) as u8);
    }
    Some(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut normalized = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        normalized[..digest.len()].copy_from_slice(&digest);
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut inner_key = [0u8; BLOCK];
    let mut outer_key = [0u8; BLOCK];
    for index in 0..BLOCK {
        inner_key[index] = normalized[index] ^ 0x36;
        outer_key[index] = normalized[index] ^ 0x5c;
    }
    inner.update(inner_key);
    inner.update(message);
    let inner = inner.finalize();
    outer.update(outer_key);
    outer.update(inner);
    let outer = outer.finalize();
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&outer);
    tag
}

fn request_auth(key_hex: &str, call_id: &str, sequence: u64, body: &str) -> String {
    let Some(key) = decode_hex(key_hex) else {
        return String::new();
    };
    let message = format!("{call_id}\n{sequence}\n{body}");
    hex_encode(&hmac_sha256(&key, message.as_bytes()))
}

/// Parent-side metering of the configured writable workspace. `RLIMIT_FSIZE`
/// is the kernel bound per file; this bounds the call's aggregate new bytes
/// and entries. The walk intentionally does not follow symlinks and fails
/// closed when a workspace is too large to meter.
struct WorkspaceQuota {
    root: PathBuf,
    baseline_bytes: u64,
    baseline_entries: u64,
    max_bytes: u64,
    max_entries: u64,
    last_check: Instant,
}

impl WorkspaceQuota {
    fn new(root: &Path, max_bytes: u64, max_entries: u64) -> Result<Self, ToolError> {
        let (baseline_bytes, baseline_entries) = meter_workspace(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            baseline_bytes,
            baseline_entries,
            max_bytes,
            max_entries,
            last_check: Instant::now(),
        })
    }

    fn check(&mut self, force: bool) -> Result<(), ToolError> {
        if !force && self.last_check.elapsed() < WORKSPACE_QUOTA_INTERVAL {
            return Ok(());
        }
        self.last_check = Instant::now();
        let (bytes, entries) = meter_workspace(&self.root)?;
        let new_bytes = bytes.saturating_sub(self.baseline_bytes);
        let new_entries = entries.saturating_sub(self.baseline_entries);
        if new_bytes > self.max_bytes {
            return Err(ToolError::handler(format!(
                "execute_code workspace write quota exceeded: {new_bytes} new bytes (limit {}) in '{}'",
                self.max_bytes,
                self.root.display()
            )));
        }
        if new_entries > self.max_entries {
            return Err(ToolError::handler(format!(
                "execute_code workspace entry quota exceeded: {new_entries} new entries (limit {}) in '{}'",
                self.max_entries,
                self.root.display()
            )));
        }
        Ok(())
    }
}

fn meter_workspace(root: &Path) -> Result<(u64, u64), ToolError> {
    let mut bytes = 0u64;
    let mut entries = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let read = fs::read_dir(&directory).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not meter workspace directory '{}': {error}",
                directory.display()
            ))
        })?;
        for entry in read {
            let entry = entry.map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not meter a workspace entry in '{}': {error}",
                    directory.display()
                ))
            })?;
            entries = entries.saturating_add(1);
            if entries > MAX_WORKSPACE_METER_ENTRIES {
                return Err(ToolError::handler(format!(
                    "execute_code workspace '{}' exceeds the {MAX_WORKSPACE_METER_ENTRIES}-entry metering cap; choose a smaller workspace",
                    root.display()
                )));
            }
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(ToolError::handler(format!(
                        "execute_code could not meter workspace entry '{}': {error}",
                        path.display()
                    )))
                }
            };
            if metadata.file_type().is_dir() {
                stack.push(path);
            } else if metadata.file_type().is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    Ok((bytes, entries))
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
    quota: WorkspaceQuota,
}

impl<'a> RpcService<'a> {
    fn new(
        context: &'a ToolContext,
        runtime: ToolRuntime,
        sandbox: &'a Sandbox,
        root: PathBuf,
        interpreter: PathBuf,
        max_calls: usize,
        quota: WorkspaceQuota,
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
            quota,
        }
    }

    fn check_quota(&mut self) -> Result<(), ToolError> {
        self.quota.check(false)
    }

    fn check_quota_now(&mut self) -> Result<(), ToolError> {
        self.quota.check(true)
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
        let envelope: Value = match serde_json::from_slice(&raw) {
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
        if envelope.get("seq").and_then(Value::as_u64) != Some(sequence) {
            self.respond(
                sequence,
                rpc_error("RPC request sequence mismatch", "invalid_arguments"),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        let Some(body) = envelope.get("body").and_then(Value::as_str) else {
            self.respond(
                sequence,
                rpc_error(
                    "RPC request is missing its authenticated body",
                    "invalid_arguments",
                ),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        };
        let expected = request_auth(&self.sandbox.key, &self.sandbox.call_id, sequence, body);
        if !constant_time_eq(
            envelope.get("auth").and_then(Value::as_str).unwrap_or(""),
            &expected,
        ) {
            self.respond(
                sequence,
                rpc_error("unauthorized RPC request", "unauthorized"),
            )?;
            self.sequence.advance(sequence);
            return Ok(());
        }
        let request: Value = match serde_json::from_str(body) {
            Ok(value) => value,
            Err(_) => {
                self.respond(
                    sequence,
                    rpc_error("invalid authenticated RPC body JSON", "invalid_arguments"),
                )?;
                self.sequence.advance(sequence);
                return Ok(());
            }
        };
        if request.get("seq").and_then(Value::as_u64) != Some(sequence) {
            self.respond(
                sequence,
                rpc_error("RPC body sequence mismatch", "invalid_arguments"),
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
            self.terminal(args)?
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

    fn terminal(&mut self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        for key in args.keys() {
            if !matches!(key.as_str(), "command" | "timeout" | "workdir") {
                return Ok(rpc_error(
                    "terminal() inside execute_code accepts only command, timeout, and workdir; background, pty, notify, handoff, and persistent parameters are not available",
                    "not_implemented",
                ));
            }
        }
        let Some(command_text) = args.get("command").and_then(Value::as_str) else {
            return Ok(rpc_error(
                "terminal() requires a string command",
                "invalid_arguments",
            ));
        };
        if command_text.trim().is_empty() {
            return Ok(rpc_error(
                "terminal() command must not be empty",
                "invalid_arguments",
            ));
        }
        if command_text.len() > MAX_TERMINAL_COMMAND_BYTES {
            return Ok(rpc_error(
                &format!("terminal() command exceeds the {MAX_TERMINAL_COMMAND_BYTES} byte limit"),
                "argument_limit",
            ));
        }
        if let Some(message) =
            terminal_policy_rejection(command_text, &self.root, &self.sandbox.root)
        {
            return Ok(rpc_error(&message, "blocked"));
        }
        let requested_seconds = match args.get("timeout") {
            Some(Value::Null) | None => MAX_TERMINAL_SECONDS,
            Some(value) => match value.as_i64() {
                Some(seconds) if seconds > 0 => (seconds as u64).min(MAX_TERMINAL_SECONDS),
                _ => {
                    return Ok(rpc_error(
                        "terminal() timeout must be a positive integer number of seconds",
                        "invalid_arguments",
                    ))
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
                return Ok(rpc_error(
                    "terminal() workdir must not be empty",
                    "invalid_arguments",
                ))
            }
            Some(Value::String(raw)) => {
                let path = PathBuf::from(raw);
                if !path.is_absolute() {
                    return Ok(rpc_error(
                        "terminal() workdir must be an absolute path inside the script directory",
                        "invalid_arguments",
                    ));
                }
                let Ok(canonical) = fs::canonicalize(&path) else {
                    return Ok(rpc_error(
                        &format!("terminal() workdir '{}' does not exist", path.display()),
                        "invalid_arguments",
                    ));
                };
                if !canonical.is_dir() || !canonical.starts_with(&self.root) {
                    return Ok(rpc_error(
                        "terminal() workdir resolves outside the script directory; refusing",
                        "path_escape",
                    ));
                }
                canonical
            }
            Some(_) => {
                return Ok(rpc_error(
                    "terminal() workdir must be a string path",
                    "invalid_arguments",
                ))
            }
        };
        let workspace = if workdir == self.root {
            Workspace::open(&workdir)?
        } else {
            Workspace::open_under(&self.root, &workdir)?
        };
        let mut command = match self.sandbox.command(
            &self.interpreter,
            &workspace,
            SandboxMode::Shell(command_text),
        ) {
            Ok(command) => command,
            Err(error) => return Ok(rpc_error(&error.message, "sandbox_error")),
        };
        command.stdin(Stdio::null());
        let mut child = match spawn_sandboxed(command, &self.sandbox.spawn_fds(&workspace)) {
            Ok(child) => child,
            Err(error) => {
                return Ok(rpc_error(
                    &format!("terminal() could not start the sandboxed shell: {error}"),
                    "handler_error",
                ))
            }
        };
        let Some(stdout) = child.take_stdout() else {
            child.terminate();
            return Ok(rpc_error(
                "terminal() lost its stdout pipe",
                "handler_error",
            ));
        };
        let Some(stderr) = child.take_stderr() else {
            child.terminate();
            return Ok(rpc_error(
                "terminal() lost its stderr pipe",
                "handler_error",
            ));
        };
        let mut stdout_pump =
            match CapturePump::new(stdout, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES) {
                Ok(pump) => pump,
                Err(error) => {
                    child.terminate();
                    return Ok(rpc_error(&error.message, "handler_error"));
                }
            };
        let mut stderr_pump =
            match CapturePump::new(stderr, MAX_EXECUTE_CODE_STDERR_BYTES, STDERR_HEAD_BYTES) {
                Ok(pump) => pump,
                Err(error) => {
                    child.terminate();
                    return Ok(rpc_error(&error.message, "handler_error"));
                }
            };
        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            stdout_pump.pump();
            stderr_pump.pump();
            if self.context.is_cancelled() {
                child.terminate();
                return Ok(rpc_error(
                    "terminal() cancelled with the execute_code call",
                    "cancelled",
                ));
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    child.reap();
                    break Some(status);
                }
                Ok(None) => {}
                Err(error) => {
                    child.terminate();
                    return Ok(rpc_error(
                        &format!("terminal() could not wait for the sandboxed shell: {error}"),
                        "handler_error",
                    ));
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                child.terminate();
                break None;
            }
            if let Err(error) = self.quota.check(false) {
                child.terminate();
                return Err(error);
            }
            thread::sleep(RPC_POLL_INTERVAL);
        };
        let (stdout_capture, stderr_capture) = finish_captures(stdout_pump, stderr_pump);
        let stdout_rendered =
            render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
        let stderr_rendered =
            render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
        let mut output = stdout_rendered.text;
        if !stderr_rendered.text.is_empty() {
            output.push_str("\n--- stderr ---\n");
            output.push_str(&stderr_rendered.text);
        }
        redact_in_place(&mut output, &self.sandbox.key);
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
            return Ok(json!({
                "output": output,
                "exit_code": exit_code,
                "timed_out": true,
                "error": message,
                "code": "timeout",
                "stdout_truncated": stdout_rendered.truncated,
                "stderr_truncated": stderr_rendered.truncated,
            }));
        }
        Ok(json!({
            "output": output,
            "exit_code": exit_code,
            "timed_out": false,
            "stdout_truncated": stdout_rendered.truncated,
            "stderr_truncated": stderr_rendered.truncated,
        }))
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
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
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

/// Nonblocking capture pump. The parent itself drains stdout/stderr on the
/// same thread that waits for the child, so timeout and cancellation never
/// leave a detached reader thread holding a pipe or a sandbox alive.
struct CapturePump {
    reader: Option<Box<dyn Read + Send>>,
    capture: Capture,
    cap: usize,
    head_cap: usize,
    eof: bool,
}

impl CapturePump {
    #[cfg(target_os = "linux")]
    fn new<R: Read + AsFd + Send + 'static>(
        reader: R,
        cap: usize,
        head_cap: usize,
    ) -> Result<Self, ToolError> {
        let flags = rfs::fcntl_getfl(&reader).map_err(|error| {
            ToolError::internal(format!(
                "execute_code could not inspect its capture pipe: {error}"
            ))
        })?;
        rfs::fcntl_setfl(&reader, flags | OFlags::NONBLOCK).map_err(|error| {
            ToolError::internal(format!(
                "execute_code could not make its capture pipe nonblocking: {error}"
            ))
        })?;
        Ok(Self {
            reader: Some(Box::new(reader)),
            capture: Capture::default(),
            cap,
            head_cap,
            eof: false,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn new<R: Read + Send + 'static>(
        _reader: R,
        _cap: usize,
        _head_cap: usize,
    ) -> Result<Self, ToolError> {
        Err(ToolError::handler(
            "execute_code capture requires the Linux bubblewrap backend",
        ))
    }

    fn pump(&mut self) {
        if self.eof {
            return;
        }
        let Some(reader) = self.reader.as_mut() else {
            self.eof = true;
            return;
        };
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    self.eof = true;
                    self.reader = None;
                    break;
                }
                Ok(read) => self.capture.push(&buffer[..read], self.cap, self.head_cap),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.eof = true;
                    self.reader = None;
                    break;
                }
            }
        }
    }

    fn finish(self) -> Capture {
        self.capture
    }
}

fn finish_captures(mut stdout: CapturePump, mut stderr: CapturePump) -> (Capture, Capture) {
    let deadline = Instant::now() + CAPTURE_SETTLE;
    loop {
        stdout.pump();
        stderr.pump();
        if (stdout.eof && stderr.eof) || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    (stdout.finish(), stderr.finish())
}

fn run_capture(
    command: Command,
    context: &ToolContext,
    window: Duration,
    label: &str,
) -> Result<(Option<ExitStatus>, Capture, Capture), ToolError> {
    run_capture_with_fds(command, &[], context, window, label)
}

fn run_capture_with_fds(
    command: Command,
    fds: &[&std::fs::File],
    context: &ToolContext,
    window: Duration,
    label: &str,
) -> Result<(Option<ExitStatus>, Capture, Capture), ToolError> {
    let mut child = spawn_sandboxed(command, fds).map_err(|error| {
        ToolError::handler(format!("execute_code could not start {label}: {error}"))
    })?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| ToolError::internal(format!("execute_code lost {label} stdout")))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| ToolError::internal(format!("execute_code lost {label} stderr")))?;
    let mut stdout_pump =
        CapturePump::new(stdout, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES)?;
    let mut stderr_pump =
        CapturePump::new(stderr, MAX_EXECUTE_CODE_STDERR_BYTES, STDERR_HEAD_BYTES)?;
    let deadline = Instant::now() + window;
    let status = loop {
        stdout_pump.pump();
        stderr_pump.pump();
        context.check()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                child.reap();
                break Some(status);
            }
            Ok(None) => {}
            Err(error) => {
                child.terminate();
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for {label}: {error}"
                )));
            }
        }
        if Instant::now() >= deadline {
            child.terminate();
            break None;
        }
        thread::sleep(WAIT_POLL_INTERVAL);
    };
    let (stdout_capture, stderr_capture) = finish_captures(stdout_pump, stderr_pump);
    Ok((status, stdout_capture, stderr_capture))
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

/// Words that may not appear anywhere in a terminal command, matched on the
/// basename so `/usr/bin/kill`, `./setsid`, and `bin/nohup` are all refused.
/// Shells and command wrappers are included because a nested `sh -c '... &'`
/// or `xargs kill` would otherwise bypass a token-level operator check.
const FORBIDDEN_TERMINAL_PROGRAMS: &[&str] = &[
    "sh",
    "bash",
    "dash",
    "zsh",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "busybox",
    "toybox",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "nodejs",
    "php",
    "lua",
    "awk",
    "gawk",
    "mawk",
    "setsid",
    "nohup",
    "disown",
    "daemon",
    "daemonize",
    "start-stop-daemon",
    "systemd-run",
    "systemd-nspawn",
    "systemctl",
    "service",
    "initctl",
    "rc-service",
    "supervisorctl",
    "sv",
    "runsv",
    "launchctl",
    "chkconfig",
    "update-rc.d",
    "at",
    "atd",
    "batch",
    "crontab",
    "anacron",
    "schtasks",
    "unshare",
    "nsenter",
    "chroot",
    "bwrap",
    "bubblewrap",
    "firejail",
    "proot",
    "sudo",
    "su",
    "doas",
    "pkexec",
    "setpriv",
    "capsh",
    "machinectl",
    "kill",
    "killall",
    "killall5",
    "pkill",
    "xkill",
    "skill",
    "tmux",
    "screen",
    "byobu",
    "script",
    "expect",
    "socat",
    "ssh",
    "mosh",
    "telnet",
    "nc",
    "ncat",
    "netcat",
    "env",
    "nice",
    "ionice",
    "chrt",
    "taskset",
    "timeout",
    "stdbuf",
    "xargs",
    "parallel",
    "watch",
    "eval",
    "exec",
    "command",
    "builtin",
    "source",
    "alias",
    "unalias",
    "trap",
    "wait",
    "jobs",
    "bg",
    "fg",
    "mount",
    "umount",
    "pivot_root",
    "swapon",
    "swapoff",
];

#[derive(Debug)]
struct TerminalWord {
    text: String,
    is_redirect_target: bool,
    is_command_start: bool,
}

fn terminal_policy_rejection(
    command: &str,
    workspace: &Path,
    private_root: &Path,
) -> Option<String> {
    if command.contains('\0') {
        return Some("terminal() refused: NUL bytes are not allowed in a command".to_owned());
    }
    if command.contains('\n') || command.contains('\r') {
        return Some(
            "terminal() refused: newlines are not allowed; input one foreground command line"
                .to_owned(),
        );
    }
    if let Some(message) = terminal_lifecycle_rejection(command) {
        return Some(message);
    }
    let words = match lex_terminal(command) {
        Ok(words) => words,
        Err(message) => return Some(message),
    };
    for word in &words {
        if word.is_redirect_target {
            if !terminal_redirect_target_allowed(&word.text, workspace, private_root) {
                return Some(format!(
                    "terminal() refused: redirection target '{}' is outside the mounted workspace, uses '..', or is a host path",
                    word.text
                ));
            }
            continue;
        }
        let text = word.text.trim();
        if text.is_empty() || text.starts_with('-') {
            continue;
        }
        if word.is_command_start && text == "." {
            return Some(
                "terminal() refused: sourcing shell scripts is not allowed inside execute_code"
                    .to_owned(),
            );
        }
        if text.starts_with('/') && !terminal_command_path_allowed(text, workspace, private_root) {
            return Some(format!(
                "terminal() refused: absolute path '{}' is outside the mounted workspace/runtime; host paths are not visible",
                text
            ));
        }
        let basename = text.rsplit('/').next().unwrap_or(text);
        if FORBIDDEN_TERMINAL_PROGRAMS.contains(&basename) {
            return Some(format!(
                "terminal() refused: '{basename}' backgrounding, signalling, persistence, PTY, interpreter, namespace, or privilege command is not allowed inside execute_code"
            ));
        }
    }
    None
}

fn lex_terminal(command: &str) -> Result<Vec<TerminalWord>, String> {
    let chars: Vec<char> = command.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut pending_redirect = false;
    let mut at_command_start = true;
    let mut index = 0usize;

    fn flush(
        words: &mut Vec<TerminalWord>,
        current: &mut String,
        pending_redirect: &mut bool,
        at_command_start: &mut bool,
    ) {
        if current.is_empty() {
            return;
        }
        let text = std::mem::take(current);
        let is_target = *pending_redirect;
        let next_command_start = !is_target && is_assignment_word(&text);
        words.push(TerminalWord {
            is_redirect_target: is_target,
            is_command_start: *at_command_start && !is_target,
            text,
        });
        *pending_redirect = false;
        *at_command_start = next_command_start;
    }

    fn is_assignment_word(text: &str) -> bool {
        let Some((name, _)) = text.split_once('=') else {
            return false;
        };
        let mut chars = name.chars();
        matches!(chars.next(), Some(character) if character == '_' || character.is_ascii_alphabetic())
            && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
    }

    while index < chars.len() {
        let character = chars[index];
        if let Some(active) = quote {
            if character == active {
                quote = None;
                index += 1;
                continue;
            }
            if active == '"' && (character == '$' || character == '`') {
                return Err(
                    "terminal() refused: parameter and command substitution are not allowed"
                        .to_owned(),
                );
            }
            current.push(character);
            index += 1;
            continue;
        }
        match character {
            '\'' | '"' => {
                quote = Some(character);
                index += 1;
            }
            '\\' => {
                index += 1;
                let Some(next) = chars.get(index) else {
                    return Err("terminal() refused: trailing escape".to_owned());
                };
                current.push(*next);
                index += 1;
            }
            '$' | '`' => {
                return Err(
                    "terminal() refused: parameter and command substitution are not allowed"
                        .to_owned(),
                )
            }
            ' ' | '\t' => {
                flush(
                    &mut words,
                    &mut current,
                    &mut pending_redirect,
                    &mut at_command_start,
                );
                index += 1;
            }
            ';' | '|' | '&' => {
                flush(
                    &mut words,
                    &mut current,
                    &mut pending_redirect,
                    &mut at_command_start,
                );
                if pending_redirect {
                    return Err("terminal() refused: redirection is missing its target".to_owned());
                }
                at_command_start = true;
                if character == '&' {
                    if chars.get(index + 1) == Some(&'&') {
                        index += 2;
                        continue;
                    }
                    return Err(
                        "terminal() refused: shell backgrounding ('&') is not allowed; commands must run and finish inside the sandbox"
                            .to_owned(),
                    );
                }
                if character == '|' {
                    if chars.get(index + 1) == Some(&'&') {
                        return Err(
                            "terminal() refused: '|&' background piping is not allowed".to_owned()
                        );
                    }
                    if chars.get(index + 1) == Some(&'|') {
                        index += 1;
                    }
                }
                index += 1;
            }
            '(' | ')' => {
                return Err(
                    "terminal() refused: subshells and process substitution are not allowed"
                        .to_owned(),
                )
            }
            '<' | '>' => {
                flush(
                    &mut words,
                    &mut current,
                    &mut pending_redirect,
                    &mut at_command_start,
                );
                if pending_redirect {
                    return Err("terminal() refused: redirection is missing its target".to_owned());
                }
                let doubled = chars.get(index + 1) == Some(&character);
                if doubled {
                    if character == '<' {
                        return Err(
                            "terminal() refused: heredocs are not supported by the strict terminal policy"
                                .to_owned(),
                        );
                    }
                    index += 1;
                }
                if chars.get(index + 1) == Some(&'(') {
                    return Err(
                        "terminal() refused: process substitution is not allowed".to_owned()
                    );
                }
                if chars.get(index + 1) == Some(&'&') {
                    index += 2;
                    let mut fd = String::new();
                    while let Some(next) = chars.get(index) {
                        if next.is_ascii_digit() || *next == '-' {
                            fd.push(*next);
                            index += 1;
                        } else {
                            break;
                        }
                    }
                    if fd.is_empty() || !(fd == "-" || fd.chars().all(|c| c.is_ascii_digit())) {
                        return Err(
                            "terminal() refused: malformed file-descriptor redirection".to_owned()
                        );
                    }
                    continue;
                }
                pending_redirect = true;
                index += 1;
            }
            _ => {
                current.push(character);
                index += 1;
            }
        }
    }
    if quote.is_some() {
        return Err("terminal() refused: unterminated quote".to_owned());
    }
    flush(
        &mut words,
        &mut current,
        &mut pending_redirect,
        &mut at_command_start,
    );
    if pending_redirect {
        return Err("terminal() refused: redirection is missing its target".to_owned());
    }
    Ok(words)
}

fn terminal_command_path_allowed(word: &str, workspace: &Path, private_root: &Path) -> bool {
    let path = Path::new(word);
    if path.starts_with(workspace) || path.starts_with(private_root) {
        return true;
    }
    if matches!(
        word,
        "/dev/null"
            | "/dev/zero"
            | "/dev/random"
            | "/dev/urandom"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
    ) {
        return true;
    }
    if word.starts_with("/proc/self/") || word.starts_with("/proc/thread-self/") {
        return true;
    }
    path == Path::new("/usr")
        || path == Path::new("/bin")
        || path == Path::new("/sbin")
        || path.starts_with("/usr/")
        || path.starts_with("/bin/")
        || path.starts_with("/sbin/")
        || path.starts_with("/lib/")
        || path.starts_with("/lib64/")
}

fn terminal_redirect_target_allowed(target: &str, workspace: &Path, private_root: &Path) -> bool {
    if target.is_empty() || target.starts_with('~') || target.starts_with('$') {
        return false;
    }
    let path = Path::new(target);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    if !target.starts_with('/') {
        return true;
    }
    if path.starts_with(workspace) || path.starts_with(private_root) {
        return true;
    }
    matches!(
        target,
        "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
    ) || target.starts_with("/proc/self/fd/")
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

    #[test]
    fn request_auth_binds_call_id_sequence_and_exact_body() {
        let key = "ab".repeat(32);
        let tag = request_auth(&key, "call-id", 7, r#"{"tool":"read_file"}"#);
        assert_eq!(tag.len(), 64);
        assert_eq!(
            tag,
            request_auth(&key, "call-id", 7, r#"{"tool":"read_file"}"#)
        );
        assert_ne!(
            tag,
            request_auth(&key, "other-call", 7, r#"{"tool":"read_file"}"#)
        );
        assert_ne!(
            tag,
            request_auth(&key, "call-id", 8, r#"{"tool":"read_file"}"#)
        );
        assert_ne!(
            tag,
            request_auth(&key, "call-id", 7, r#"{"tool":"write_file"}"#)
        );
        assert_ne!(tag, request_auth("not-hex", "call-id", 7, "body"));
    }

    #[test]
    fn redaction_is_exact_string_only_and_documented_as_partial() {
        let mut output = "full=SECRET split=SEC RET encoded=U0VDUkVU".to_owned();
        redact_in_place(&mut output, "SECRET");
        assert!(output.contains("full=[REDACTED]"), "{output}");
        assert!(
            output.starts_with("full=[REDACTED] split=SEC RET"),
            "{output}"
        );
        assert!(output.contains("encoded=U0VDUkVU"), "{output}");
    }

    #[test]
    fn bubblewrap_version_shape_is_exact() {
        assert_eq!(
            parse_bubblewrap_version("bubblewrap 0.11.0\n"),
            Some("0.11.0".to_owned())
        );
        assert_eq!(parse_bubblewrap_version("bubblewrap 0.11"), None);
        assert_eq!(parse_bubblewrap_version("fake 0.11.0"), None);
        assert_eq!(parse_bubblewrap_version("bubblewrap 0.11.0.1"), None);
    }

    #[test]
    fn terminal_policy_is_structural_for_direct_paths_and_nested_shells() {
        let root = temp_dir("hermes-terminal-policy");
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        for command in [
            "sh -c 'sleep 10 &'",
            "/usr/bin/kill -0 1",
            "/usr/bin/setsid /bin/sleep 1",
            "/bin/nohup /bin/sleep 1",
            "echo $(sleep 1 &)",
            "echo `sleep 1 &`",
            "find . -exec sh -c 'sleep 10 &' ;",
            "trap 'sleep 10 &' EXIT",
            ". ./payload.sh",
            "alias run='sleep 10 &'; run",
            "echo x > /tmp/out",
            "echo x > ../out",
            "cat < /etc/passwd",
        ] {
            assert!(
                terminal_policy_rejection(command, &workspace, &root).is_some(),
                "{command} must be refused"
            );
        }
        assert!(terminal_policy_rejection(
            "printf ok; echo allowed > inside.txt",
            &workspace,
            &root
        )
        .is_none());
        assert!(terminal_policy_rejection("/usr/bin/printf ok", &workspace, &root).is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
