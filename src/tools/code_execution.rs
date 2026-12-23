//! Bounded local `execute_code` capability.
//!
//! Based on the pinned oracle's `tools/code_execution_tool.py`,
//! `tools/code_execution_env.py`, and `tools/code_execution_rpc.py` at
//! `v1.0.2` (`750c82d8c6ea29fe0d431cd71d4baef86692eb64`). This candidate is
//! deliberately smaller than the oracle:
//!
//! - By default it runs exactly one Python process per call inside a fresh
//!   Linux bubblewrap sandbox with new user, IPC, PID, network, UTS, and
//!   mount namespaces. With `session_kernel` enabled, one detached kernel
//!   process persists per owner/session inside the same sandbox and serves
//!   cells over stdin/stdout framing with reset, idle reaping, LRU capacity,
//!   and per-cell RPC budgets. With a configured terminal backend,
//!   `execute_code` uses the backend's detached remote kernel and
//!   authenticated file RPC instead of the local sandbox. There is no MCP or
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
//!   name is inherited. `PATH` is fixed to the audited system utility
//!   directories. A per-call HMAC-SHA256 key and call id are delivered on the
//!   child's stdin; each request file carries only a sequence, a body string,
//!   and a per-request HMAC tag, never the reusable key. The sandboxed script
//!   can still recover the key from its own memory, and a same-uid process can
//!   use ptrace/memory access where the kernel allows it; the key is a
//!   request-integrity capability, not a secret from the script.
//! - The sandbox sees read-only runtime/interpreter mounts, a read-only
//!   private per-call directory, and a read-only explicit script workspace.
//!   Host `/home` (except the interpreter prefix), `/root`, `/etc/passwd`
//!   `/etc/shadow` and other `/etc` data (only `ld.so.cache` and `localtime`
//!   are mounted), `/proc` host state, `/sys`, host devices, host `/tmp`, and
//!   ambient network are not mounted. `/proc` is a fresh namespace procfs;
//!   `/dev` is bubblewrap's minimal device set. The only writable areas are
//!   the private `home` tmpfs, `/tmp` tmpfs, and the RPC request directory
//!   (responses are read-only); the two tmpfs mounts carry a kernel-enforced
//!   `--size` byte ceiling.
//! - A configured `HERMES_EXECUTE_CODE_CWD` must be a real, absolute, strict
//!   descendant of a trusted workspace root: `HERMES_EXECUTE_CODE_WORKSPACE_ROOT`,
//!   the bound profile's dedicated `execute-code` directory, or (test seam)
//!   the private root. The root must be owned by the effective uid (or root),
//!   not group/other-writable, not a broad system/temp/credential directory,
//!   and 0700 when under a temp root. Credential, socket, and runtime
//!   component names are rejected throughout the root, the cwd, and the
//!   private root. The workspace is opened with
//!   `openat2(NO_SYMLINKS|NO_MAGICLINKS|BENEATH)` and bind-mounted read-only with
//!   `--ro-bind-fd`, so a symlink replacement cannot redirect the mount; a
//!   symlinked cwd is refused. `/etc`, `/root`, `/run`, `/tmp`, `/var`, the
//!   host root, home roots, credential directories, and broad system/runtime
//!   trees are never accepted as a workspace.
//! - The script cannot write the host workspace directly. It mutates it only
//!   through the `write_file` RPC, which walks each component with
//!   `openat`/`openat2(O_NOFOLLOW)` from the already-open workspace directory
//!   descriptor, never re-resolves a host path, refuses symlinked or
//!   non-directory parents, and accounts bytes and new entries at write time
//!   (defaults 64 MiB and 2048, operator values are clamped to those hard
//!   ceilings). A quota breach is fatal and kills the call.
//!   `read_file`, `search_files`, and `patch` execute inside the sandbox:
//!   reads/searches use the read-only bind mount, and `patch` applies its
//!   replacement locally then sends the full new content through the same
//!   quota-accounted `write_file` RPC. There is no host-workspace
//!   `read_file`/`search_files`/`patch` RPC and no periodic quota walk.
//! - RPC requests are opened `O_NOFOLLOW|O_NONBLOCK` and must be regular
//!   files; FIFOs, devices, directories, symlinks, oversize files, replay,
//!   gaps, malformed JSON, and bad HMAC tags are refused or answered without
//!   blocking. `terminal` is a bounded foreground shell inside the same
//!   sandbox and its command line is checked by a structural lexer combined
//!   with a fixed executable allowlist: only named simple utilities are
//!   accepted, workspace/relative executables are refused, and shell
//!   metacharacters, command/parameter substitution, background operators,
//!   heredocs, process substitution, nested shells, interpreters/wrappers,
//!   signalling, persistence, namespace/privilege tools, PTY handoff tools,
//!   and redirections outside the declared writable roots are refused. The OS
//!   sandbox remains the confinement boundary; the text policy is defense in
//!   depth.
//! - The capability is not in the default production registry. A gateway
//!   session must negotiate the separate `code_execution` toolset explicitly;
//!   `clarify` never implies it. A plain `hermes tools call execute_code`
//!   remains a catalogued `not_implemented` refusal.
//! - Timeout, cancellation, output caps, tool-call budget, script size, RPC
//!   capability, request/response sizes, workspace quotas, and the private
//!   sandbox path are checked before or while the child runs. stdout/stderr
//!   are drained nonblocking on the dispatch thread; there are no detached
//!   capture readers and no internal filesystem-dispatch workers. Every
//!   execute_code child is owned by a [`ChildGuard`] that observes exit with
//!   `waitid(WNOWAIT)`, reaps it without signaling a recycled PID/PGID, and
//!   signals only the unreaped direct child through its pidfd on cancellation
//!   or timeout. The complete bubblewrap job is killed and reaped on success,
//!   error, timeout, cancellation, malformed RPC, and quota breach;
//!   `--die-with-parent` and the fresh PID namespace tear down descendants,
//!   and the synchronous dispatcher joins the execute_code worker before
//!   returning a timeout or cancellation outcome.
//!
//! This is an OS-enforced local sandbox, but it is not the oracle's full
//! approval, identity, secret-sanitizer, or container design. The explicit
//! session capability remains the authorization boundary; the local sandbox
//! or configured terminal backend is the confinement boundary. The oracle's
//! whole-script approval flow, lifecycle identity probe, web tools, and
//! general secret redaction of arbitrary script output are not implemented
//! in this wave. Persistent session kernels, lifecycle reset/idle/LRU
//! semantics, an inert-Python lifecycle guard, and remote kernels over the
//! configured terminal backend are implemented. A conservative textual
//! lifecycle guard refuses obvious gateway restart/stop and interpreter-kill
//! commands (including through `os.system`, `subprocess`, `exec`, or
//! `terminal`); redaction replaces exact key occurrences only, not split or
//! encoded forms. Same-uid ptrace/memory access to the sandboxed process is
//! not prevented.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema, MAX_WRITE_BYTES,
};
use base64::Engine as _;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::terminal::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};

#[cfg(target_os = "linux")]
use rustix::fs::{self as rfs, AtFlags, Dir, Mode, OFlags};
#[cfg(target_os = "linux")]
use rustix::process::{
    pidfd_open, pidfd_send_signal, waitid, Pid, PidfdFlags, Signal, WaitId, WaitIdOptions,
};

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

/// The complete local RPC allow-list. `read_file`, `search_files`, and
/// `patch` are implemented inside the sandbox by the stub: local reads and
/// searches use the read-only bind mount, and `patch` sends its full new
/// content through `write_file`. Only the two operations that must touch the
/// host (a quota-accounted write and a foreground shell) cross the RPC bridge.
pub const EXECUTE_CODE_LOCAL_TOOLS: &[&str] = &["terminal", "write_file"];

const STDOUT_HEAD_BYTES: usize = MAX_EXECUTE_CODE_STDOUT_BYTES * 2 / 5;
const STDERR_HEAD_BYTES: usize = MAX_EXECUTE_CODE_STDERR_BYTES * 2 / 5;
const MAX_TERMINAL_COMMAND_BYTES: usize = 8 * 1024;
const MAX_TERMINAL_SECONDS: u64 = 30;
// Enough for the 1 MiB write cap plus JSON escaping and the HMAC envelope.
const MAX_RPC_REQUEST_BYTES: usize = MAX_WRITE_BYTES * 2 + 8 * 1024;
const MAX_RPC_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_RPC_QUEUE_ENTRIES: usize = 32;
// The child has a smaller hard per-file limit than the workspace quota. This
// bounds the host-visible request queue even before the dispatcher observes it.
const MAX_RPC_QUEUE_BYTES: u64 = MAX_RPC_REQUEST_BYTES as u64 * MAX_RPC_QUEUE_ENTRIES as u64;
const RPC_POLL_INTERVAL: Duration = Duration::from_millis(5);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Cleanup allowance before the hard dispatch deadline: the execution loop
/// stops this long before the deadline so the graceful timeout result
/// (kill, capture join, sandbox removal, rendering) completes while the
/// dispatch worker is still inside its deadline. Synchronous dispatch has
/// no grace period, and capture settling alone can exceed a sub-second
/// allowance under load, which previously turned graceful timeouts with
/// preserved output into bare dispatch timeouts.
const RESULT_MARGIN: Duration = Duration::from_secs(2);
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const BACKEND_IDENTITY_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTURE_SETTLE: Duration = Duration::from_millis(150);
const MAX_TOOL_ERRORS_IN_RESULT: usize = 5;
const MAX_TOOL_ERROR_CHARS: usize = 300;
const MAX_TOOL_LOG_ENTRIES: usize = 64;
const EXECUTE_CODE_STUB: &str = include_str!("execute_code_stub.py");

/// Default per-call ceiling for bytes written through the workspace RPC.
/// This is accounting at write time, not a periodic tree sample; the per-file
/// kernel `RLIMIT_FSIZE` remains an additional hard bound.
pub const MAX_EXECUTE_CODE_WRITE_BYTES: u64 = 64 * 1024 * 1024;

/// Default per-call ceiling for new directory entries created through the
/// workspace RPC (files and parent directories).
pub const MAX_EXECUTE_CODE_WRITE_FILES: u64 = 2048;

/// Default number of live session kernels kept process-wide (oracle default).
pub const MAX_EXECUTE_CODE_SESSION_KERNELS: usize = 4;

/// Default idle time before a detached session kernel is reaped (oracle default).
pub const EXECUTE_CODE_KERNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(1800);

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
    "--ro-bind-fd",
    "--bind-fd",
    "--size",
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
    (resource.RLIMIT_FSIZE, 3 * 1024 * 1024),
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
# argv0 is a pinned /proc/self/fd path; expose the resolvable interpreter path
# as sys.executable so user code can spawn it (subprocess default close_fds
# would otherwise drop the pinned descriptor before exec).
interpreter = os.path.realpath("/proc/self/exe")
if not os.path.isfile(interpreter):
    interpreter = sys.executable
mode = sys.argv[1]
if mode == "script":
    os.execv("/proc/self/exe", [interpreter, "-B", "-u", sys.argv[2]])
elif mode == "probe":
    os.execv("/proc/self/exe", [interpreter, "-B", "-c", sys.argv[2]])
elif mode == "file":
    os.execv("/proc/self/exe", [interpreter, "-B", sys.argv[2]])
elif mode == "shell":
    os.execv("/bin/sh", ["/bin/sh", "-c", sys.argv[2]])
else:
    raise SystemExit(126)
"#;

const EXECUTE_CODE_DESCRIPTION: &str = concat!(
    "Run one bounded Python 3 script that can call a small set of Hermes tools programmatically. ",
    "Use it for logic between several read/write/search/terminal calls. By default each call ",
    "runs in a fresh sandbox; when the session kernel is enabled, one interpreter persists per ",
    "session with reset and idle/eviction lifecycle management.\n\n",
    "Available inside the script: read_file(path, offset=1, limit=2000), ",
    "write_file(path, content), search_files(pattern, target='content', path='.', ...), ",
    "patch(path, old_string, new_string, replace_all=False), and ",
    "terminal(command, timeout=None, workdir=None). Import them from hermes_tools; ",
    "json_parse, shell_quote, and retry helpers are also available. Reads and searches run ",
    "inside the sandbox against the read-only workspace mount; only write_file and terminal ",
    "cross the RPC bridge. Direct host-workspace writes from the script are refused by the ",
    "read-only mount.\n\n",
    "Scripts run in a fresh Linux bubblewrap sandbox whose backend is verified behaviorally: ",
    "private user/IPC/PID/network/UTS/mount namespaces, read-only interpreter/runtime mounts, a ",
    "read-only private per-call directory and workspace, a size-bounded private home/TMPDIR ",
    "tmpfs, and a private /tmp tmpfs. In-sandbox sentinels prove host files, host sockets, host ",
    "PIDs, /etc/passwd, /etc/shadow, /root, /sys, /dev/mem, and a host loopback listener are ",
    "unreachable, and that the workspace and runtime mounts are read-only; a shim bubblewrap or ",
    "a forged version/help string is refused before user code. A configured ",
    "HERMES_EXECUTE_CODE_CWD must be a real, symlink-free strict descendant of a trusted ",
    "workspace root (HERMES_EXECUTE_CODE_WORKSPACE_ROOT or the profile execute-code directory); ",
    "/etc, /root, /run, /tmp, /var, home roots, credential/socket components, and broad system ",
    "roots are refused. A missing configured directory falls back to the private directory with ",
    "cwd_fallback. The RPC key is per-call and request files carry only HMAC tags, but the ",
    "sandboxed script can recover the key from its own memory and same-uid ptrace is not ",
    "prevented. With HERMES_EXECUTE_CODE_SESSION_KERNEL enabled, variables survive between ",
    "calls in the session kernel and reset replaces it with a fresh interpreter; otherwise ",
    "variables do not survive calls and reset reports no state reset. With a configured ",
    "remote terminal backend (HERMES_EXECUTE_CODE_TERMINAL_BACKEND), scripts run through that ",
    "backend's detached kernel and file RPC instead of the local bubblewrap sandbox.\n\n",
    "Limits: 300 second ceiling (or the caller's shorter deadline), 50 tool calls, 50 KB stdout ",
    "and 10 KB stderr kept inline with head/tail truncation metadata, kernel-enforced CPU/file/",
    "process/fd limits, and hard write-time workspace byte/entry accounting for write_file ",
    "(defaults 64 MiB / 2048; a breach kills the call). The sandbox backend is required; if ",
    "bubblewrap, its identity/behavior probe, the namespaces, or the isolation sentinels are ",
    "unavailable, execute_code refuses before running any script. Terminal is foreground-only ",
    "with a fixed simple-utility allowlist and structural argv/operator checks (no shells, ",
    "interpreters, workspace executables, backgrounding, signalling, persistence, PTY handoff, ",
    "substitution, or host redirection). No web tools, external network, credentials, ",
    "MCP/plugins, Docker/SSH/Modal/Daytona/Vercel configuration of the remote backend beyond the ",
    "terminal backend registry, or an approval prompt are available in this candidate; ",
    "unsupported calls fail with not_implemented. Not a Windows backend and no full-parity claim."
);

/// Explicit configuration for one execute_code capability registry.
///
/// `from_env` reads only non-secret operator paths
/// (`HERMES_EXECUTE_CODE_PYTHON`, `HERMES_EXECUTE_CODE_CWD`,
/// `HERMES_EXECUTE_CODE_WORKSPACE_ROOT`, `HERMES_EXECUTE_CODE_TMPDIR`,
/// `HERMES_EXECUTE_CODE_BWRAP`). Deterministic tests construct the config
/// directly instead of mutating process environment.
#[derive(Clone)]
struct TerminalBackendSlot(Arc<dyn TerminalBackend>);

impl std::fmt::Debug for TerminalBackendSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("TerminalBackend")
            .field(&self.0.kind().as_str())
            .finish()
    }
}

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
    session_kernel: bool,
    max_session_kernels: usize,
    kernel_idle_timeout: Duration,
    terminal_backend: Option<TerminalBackendSlot>,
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
            session_kernel: env_flag("HERMES_EXECUTE_CODE_SESSION_KERNEL"),
            max_session_kernels: 0,
            kernel_idle_timeout: Duration::ZERO,
            terminal_backend: remote_backend_from_env(),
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

    /// Keep a persistent per-session Python kernel inside the verified
    /// bubblewrap sandbox instead of spawning one process per call. Off by
    /// default; `HERMES_EXECUTE_CODE_SESSION_KERNEL=1` enables it for
    /// `from_env()`. `reset=true` discards that kernel's state.
    pub fn with_session_kernel(mut self, enabled: bool) -> Self {
        self.session_kernel = enabled;
        self
    }

    /// Cap the number of live session kernels process-wide. Zero means the
    /// oracle default of four; the oldest detached kernel is evicted first.
    pub fn with_max_session_kernels(mut self, max_kernels: usize) -> Self {
        self.max_session_kernels = max_kernels;
        self
    }

    /// Reap a session kernel after this much detached idle time. Zero means
    /// the oracle default of 1800 seconds.
    pub fn with_kernel_idle_timeout(mut self, timeout: Duration) -> Self {
        self.kernel_idle_timeout = timeout;
        self
    }

    /// Route `execute_code` to a configured remote terminal backend. With
    /// `with_session_kernel(true)` the remote kernel is persistent per owner;
    /// otherwise each call gets a fresh remote kernel process.
    pub fn with_terminal_backend(mut self, backend: Arc<dyn TerminalBackend>) -> Self {
        self.terminal_backend = Some(TerminalBackendSlot(backend));
        self
    }

    fn remote_backend(&self) -> Option<&Arc<dyn TerminalBackend>> {
        self.terminal_backend.as_ref().map(|slot| &slot.0)
    }

    /// Kill every live session kernel whose owner key is `session` (the
    /// `DispatchRequest::session` value). Returns the number removed. Kernels
    /// attached to an in-flight cell are marked for teardown when that cell
    /// settles.
    pub fn shutdown_session_kernels_for_session(session: &str) -> usize {
        shutdown_session_kernels_matching(|owner| owner == session)
    }

    /// Kill every live session kernel in this process. Returns the number
    /// removed.
    pub fn shutdown_session_kernels() -> usize {
        shutdown_session_kernels_matching(|_| true)
    }

    /// Number of live session kernel entries currently registered.
    pub fn live_session_kernel_count() -> usize {
        let local = session_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .len();
        let remote = remote_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .len();
        local + remote
    }

    fn max_session_kernels_effective(&self) -> usize {
        if self.max_session_kernels == 0 {
            MAX_EXECUTE_CODE_SESSION_KERNELS
        } else {
            self.max_session_kernels
        }
    }

    fn kernel_idle_timeout_effective(&self) -> Duration {
        if self.kernel_idle_timeout.is_zero() {
            EXECUTE_CODE_KERNEL_IDLE_TIMEOUT
        } else {
            self.kernel_idle_timeout
        }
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
                self.max_write_bytes.min(MAX_EXECUTE_CODE_WRITE_BYTES)
            },
            if self.max_write_files == 0 {
                MAX_EXECUTE_CODE_WRITE_FILES
            } else {
                self.max_write_files.min(MAX_EXECUTE_CODE_WRITE_FILES)
            },
        )
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn remote_backend_from_env() -> Option<TerminalBackendSlot> {
    for name in [
        "HERMES_EXECUTE_CODE_TERMINAL_BACKEND",
        "HERMES_TERMINAL_BACKEND",
    ] {
        let Ok(value) = std::env::var(name) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let kind = BackendKind::from_name(value)?;
        if kind == BackendKind::Local {
            return None;
        }
        return Some(TerminalBackendSlot(Arc::from(kind.backend())));
    }
    None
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
            "Request a fresh kernel before running this cell. In per-call mode there is no persistent state to discard.",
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
            ToolError::invalid_argument(
                "No code provided. execute_code requires a non-empty 'code' parameter containing Python source. To run shell commands, use terminal(command=...) instead.",
            )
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
    if let Some(backend) = config.remote_backend() {
        return execute_code_remote_kernel(config, context, backend, reset, code);
    }
    if config.session_kernel {
        return execute_code_session_kernel(config, context, reset, code);
    }

    // The backend identity is checked before the private directory exists;
    // namespace/mount/network behavior is proven with in-sandbox sentinels
    // after the workspace is opened and before any user code or configurable
    // interpreter code executes. The interpreter and bubblewrap fds are
    // pinned at verification time and executed through /proc/self/fd, so a
    // pathname replacement after verification cannot redirect execution.
    let backend = SandboxBackend::resolve(config, context)?;
    context.check()?;
    let sandbox = Sandbox::create(config, &backend, code)?;
    let (cwd, cwd_source, cwd_fallback, trusted_root) =
        resolve_script_cwd(config, &sandbox, context)?;
    let workspace = match &trusted_root {
        Some(root) => Workspace::open_under(root, &cwd)?,
        None => Workspace::open(&cwd)?,
    };
    let interpreter = resolve_interpreter_and_verify(config, &sandbox, &workspace, context)?;
    context.check()?;

    let tool_root = cwd.clone();
    let (max_write_bytes, max_write_files) = config.write_quota();
    let mut sequence = RpcSequence::new();
    let mut rpc = RpcService::new(
        context,
        &sandbox,
        &workspace,
        tool_root,
        interpreter.clone(),
        RpcLimits {
            max_calls: config.tool_call_budget(),
            max_write_bytes,
            max_write_files,
        },
        &mut sequence,
    );

    let mut command = sandbox.command(&interpreter, &workspace, SandboxMode::Script)?;
    command.stdin(Stdio::piped());
    let spawn_fds = sandbox.spawn_fds(&workspace, &interpreter);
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
                child.kill_job();
                return Err(ToolError::handler(format!(
                    "execute_code could not deliver the sandbox RPC capability: {error}"
                )));
            }
        }
    } else {
        child.kill_job();
        return Err(ToolError::internal(
            "execute_code lost its capability stdin pipe",
        ));
    }

    let stdout = match child.take_stdout() {
        Some(stdout) => stdout,
        None => {
            child.kill_job();
            return Err(ToolError::internal("execute_code lost its stdout pipe"));
        }
    };
    let stderr = match child.take_stderr() {
        Some(stderr) => stderr,
        None => {
            child.kill_job();
            return Err(ToolError::internal("execute_code lost its stderr pipe"));
        }
    };
    let mut stdout_pump =
        match CapturePump::new(stdout, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES) {
            Ok(pump) => pump,
            Err(error) => {
                child.kill_job();
                return Err(error);
            }
        };
    let mut stderr_pump =
        match CapturePump::new(stderr, MAX_EXECUTE_CODE_STDERR_BYTES, STDERR_HEAD_BYTES) {
            Ok(pump) => pump,
            Err(error) => {
                child.kill_job();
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
            child.kill_job();
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "execute_code cancelled; the sandbox job was killed",
            ));
        }
        match child.poll_exited() {
            Ok(true) => {
                // The child has exited but is still a zombie: its PID cannot
                // be recycled before the direct child is reaped. Normal
                // completion does not signal its old process group.
                match child.finish_exited() {
                    Ok(status) => break Some(status),
                    Err(error) => {
                        return Err(ToolError::handler(format!(
                            "execute_code could not reap the sandboxed interpreter: {error}"
                        )))
                    }
                }
            }
            Ok(false) => {}
            Err(error) => {
                child.kill_job();
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for the sandboxed interpreter: {error}"
                )));
            }
        }
        if Instant::now() + RESULT_MARGIN >= deadline {
            timed_out = true;
            child.kill_job();
            break None;
        }
        if let Err(error) = rpc.service() {
            child.kill_job();
            return Err(error);
        }
        thread::sleep(RPC_POLL_INTERVAL);
    };

    let (stdout_capture, stderr_capture) = finish_captures(stdout_pump, stderr_pump);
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
                    None::<i32>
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
            "note": "session kernels are disabled; every call starts a fresh sandboxed process"
        }
    });
    if let Value::Object(report) =
        sandbox_report(&sandbox, config, rpc.bytes_written(), rpc.entries_created())
    {
        for (key, value) in report {
            result[key] = value;
        }
    }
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

fn sandbox_report(
    sandbox: &Sandbox,
    config: &CodeExecutionConfig,
    bytes_written: u64,
    entries_created: u64,
) -> Value {
    let (max_write_bytes, max_write_files) = config.write_quota();
    json!({
        "sandbox": {
            "backend": "bubblewrap",
            "verified": true,
            "bubblewrap_version": sandbox.backend.version,
            "binary_sha256": sandbox.backend.digest,
            "binary_pinning": "verified-fd-executed-via-/proc/self/fd",
            "isolation_probe": "namespace-mount-network-pid-readonly-sentinel",
            "namespaces": ["user", "mount", "pid", "net", "ipc", "uts"],
            "network": "none",
            "host_home": "not-mounted",
            "host_workspace_write": "read-only-mount; write_file RPC only",
            "capability": "stdin-hmac-per-request",
            "capability_note": "the sandboxed script necessarily holds the HMAC key in its own memory; same-uid ptrace/memory access is not prevented and split/encoded output is only partially redacted"
        },
        "workspace_limits": {
            "max_new_bytes": max_write_bytes,
            "max_new_entries": max_write_files,
            "bytes_written": bytes_written,
            "entries_created": entries_created,
            "enforcement": "hard descriptor-relative write-time accounting in the write_file RPC; the host workspace is mounted read-only to the script, and scratch home and /tmp are kernel size-bounded tmpfs mounts",
            "metering": "none (no periodic tree walk)"
        },
        "rpc_queue": {
            "max_entries": MAX_RPC_QUEUE_ENTRIES,
            "max_bytes": MAX_RPC_QUEUE_BYTES,
            "max_request_bytes": MAX_RPC_REQUEST_BYTES,
            "enforcement": "child preflight and parent descriptor enumeration before dispatch; no periodic host-tree metering"
        },
        "file_rpc": {
            "surface": EXECUTE_CODE_LOCAL_TOOLS,
            "read_file": "sandbox-local (read-only workspace mount)",
            "search_files": "sandbox-local (read-only workspace mount)",
            "patch": "sandbox-local read plus quota-accounted write_file RPC",
            "write_file": "descriptor-relative no-follow parent walk with write-time byte/entry accounting",
            "terminal": "foreground shell in the same sandbox with a fixed simple-utility allowlist"
        }
    })
}

fn round_seconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

fn python_identifier(part: &str) -> bool {
    let mut chars = part.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '_' && !first.is_alphabetic() {
        return false;
    }
    chars.all(|character| character == '_' || character.is_alphanumeric())
}

const MAX_SPILLED_STDOUT_CHARS: usize = 5_000_000;

fn sanitize_output_text(text: &str) -> String {
    let stripped = crate::util::text::strip_ansi(text);
    crate::util::redact::redact_shapes(&stripped)
}

fn merge_warning(existing: Option<&str>, added: Option<String>) -> Option<String> {
    match (
        existing.filter(|value| !value.is_empty()),
        added.filter(|value| !value.is_empty()),
    ) {
        (Some(existing), Some(added)) => Some(format!("{existing} {added}")),
        (Some(existing), None) => Some(existing.to_owned()),
        (None, Some(added)) => Some(added),
        (None, None) => None,
    }
}

fn truncate_spill_text(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_SPILLED_STDOUT_CHARS {
        return text.to_owned();
    }
    let end = text
        .char_indices()
        .nth(MAX_SPILLED_STDOUT_CHARS)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    format!(
        "{}\n\n[... spill capped at {} bytes ...]",
        &text[..end],
        format_number(MAX_SPILLED_STDOUT_CHARS as u64)
    )
}

#[cfg(target_os = "linux")]
fn spill_full_stdout(text: &str, secret: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let mut body = truncate_spill_text(text);
    redact_in_place(&mut body, secret);
    let digest = hex_encode(&Sha256::digest(body.as_bytes()));
    let digest = &digest[..12];
    let layout = crate::home::HomeLayout::active().ok()?;
    let dir = layout.exec_cache_dir();
    fs::create_dir_all(&dir).ok()?;
    let dir_fd = open_directory_no_symlinks(&dir, OFlags::PATH | OFlags::DIRECTORY).ok()?;
    let _ = rfs::fchmod(&dir_fd, Mode::RUSR | Mode::WUSR | Mode::XUSR);
    let file_name = format!("stdout-{digest}.txt");
    let fd = rfs::openat(
        &dir_fd,
        file_name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .ok()?;
    let mut file = File::from(fd);
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    file.write_all(body.as_bytes()).ok()?;
    let _ = file.sync_all();
    // Keep the published directory owner-only, matching the spill file.
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Some(dir.join(file_name).to_string_lossy().into_owned())
}

#[cfg(not(target_os = "linux"))]
fn spill_full_stdout(_text: &str, _secret: &str) -> Option<String> {
    None
}

fn stdout_spill_warning(path: Option<&str>) -> String {
    match path {
        Some(path) => format!(
            "execute_code stdout was truncated (head/tail shown); the script did run. FULL output saved to {path} — page it with read_file(path=\"{path}\", offset=...) instead of re-running."
        ),
        None => "execute_code stdout was truncated; the script did run, but only the captured head/tail output is included. Re-run only with narrower output if the omitted data is required.".to_owned(),
    }
}

fn stale_modules_warning(payload: &Value) -> Option<String> {
    let names: Vec<&str> = payload
        .get("stale_modules")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| {
            name.chars().count() <= 200
                && !name.is_empty()
                && name.split('.').all(python_identifier)
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let mut shown = names.iter().take(8).copied().collect::<Vec<_>>().join(", ");
    if names.len() > 8 {
        shown.push_str(&format!(" and {} more", names.len() - 8));
    }
    let shown = sanitize_output_text(&shown);
    Some(format!(
        "Edited on disk after this kernel imported it: {shown}. If this cell used it without reloading, it ran the OLD code. Run importlib.reload(<module>) (and re-import any names taken from it), or call again with reset=true to start from fresh imports."
    ))
}

const SANDBOX_FAILURE_HINT_WINDOW_CHARS: usize = 4000;
const SANDBOX_HINT_AVAILABLE_TOOLS: &str =
    "patch, read_file, search_files, terminal, web_extract, web_search, write_file";

fn quoted_token_before<'a>(window: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let mut search_from = 0usize;
    while let Some(offset) = window[search_from..].find(prefix) {
        let start = search_from + offset + prefix.len();
        let Some(end_offset) = window[start..].find('\'') else {
            return None;
        };
        let end = start + end_offset;
        let token = &window[start..end];
        if !token.is_empty() && window[end + 1..].starts_with(suffix) {
            return Some(token);
        }
        search_from = end + 1;
        if search_from >= window.len() {
            break;
        }
    }
    None
}

/// Map well-known sandbox script failures to one actionable recovery
/// hint. Bounded scan of the first 4000 characters, first rule wins,
/// never panics.
fn sandbox_failure_hint(traceback: &str) -> Option<String> {
    if traceback.is_empty() {
        return None;
    }
    let window = match traceback
        .char_indices()
        .nth(SANDBOX_FAILURE_HINT_WINDOW_CHARS)
    {
        Some((index, _)) => &traceback[..index],
        None => traceback,
    };
    if let Some(missing) =
        quoted_token_before(window, "cannot import name '", " from 'hermes_tools'")
    {
        if missing
            .chars()
            .all(|character| character == '_' || character.is_alphanumeric())
        {
            if matches!(missing, "json_parse" | "shell_quote" | "retry") {
                return Some(format!(
                    "Import helpers with `from hermes_tools import {missing}`. If that import failed, the generated module may be stale or another hermes_tools may be first on sys.path. Check hermes_tools.__file__ and retry with reset=true."
                ));
            }
            return Some(format!(
                "'{missing}' is not available inside the execute_code sandbox. Importable tools here: {SANDBOX_HINT_AVAILABLE_TOOLS}. For anything else, use the normal tool call instead of execute_code."
            ));
        }
    }
    if let Some(name) = quoted_token_before(window, "NameError: name '", " is not defined") {
        if matches!(name, "json_parse" | "shell_quote" | "retry") {
            return Some(format!(
                "Import {name} before calling it: from hermes_tools import {name}"
            ));
        }
    }
    if let Some(module) = quoted_token_before(window, "ModuleNotFoundError: No module named '", "")
    {
        if module
            .chars()
            .all(|character| character == '_' || character == '.' || character.is_alphanumeric())
        {
            return Some(format!(
                "'{module}' is not installed in the sandbox interpreter. Use Python stdlib inside execute_code, or run the code via terminal() with the project venv's python instead."
            ));
        }
    }
    if window.contains("TypeError: string indices must be integers")
        || window.contains("AttributeError: 'str' object has no attribute 'get'")
    {
        return Some(
            "Tool functions in the sandbox return DICTS (already parsed) — do not json.loads() them or index them like strings. Example: read_file(path)['content'].".to_owned(),
        );
    }
    None
}

// ── Persistent session kernels ──────────────────────────────────────────────

const MAX_KERNEL_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Bounded registry memory for pending state-loss reasons: owners that never
/// come back must not grow the map for the host's life.
const LOST_KEYS_LIMIT: usize = 256;

/// Why a kernel's state is gone, mirroring the oracle's `_LOST_STATE_NOTES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LostState {
    Evicted,
    Idle,
    Died,
    Failed,
    Gone,
}

impl LostState {
    fn note(self) -> &'static str {
        match self {
            LostState::Evicted => {
                "The previous session kernel was evicted to stay under code_execution.max_session_kernels (other sessions needed kernels); state from earlier calls was lost and a fresh kernel was started."
            }
            LostState::Idle => {
                "The previous session kernel was reaped after code_execution.kernel_idle_timeout seconds idle; state from earlier calls was lost and a fresh kernel was started."
            }
            LostState::Died => {
                "The previous session kernel had exited; state from earlier calls was lost and a fresh kernel was started."
            }
            LostState::Failed => {
                "The previous session kernel was discarded after an internal error; state from earlier calls was lost and a fresh kernel was started."
            }
            LostState::Gone => {
                "The previous remote kernel was gone (transport drop, container restart, or idle self-exit); state from earlier calls was lost and a fresh kernel was started."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct KernelKey {
    owner: String,
    python: Option<PathBuf>,
    cwd: Option<PathBuf>,
    private_root: Option<PathBuf>,
    workspace_root: Option<PathBuf>,
    bwrap: Option<PathBuf>,
}

struct SessionKernel {
    #[allow(dead_code)]
    id: u64,
    attached: AtomicUsize,
    inner: Mutex<Option<KernelInner>>,
}

struct KernelEntry {
    kernel: Arc<SessionKernel>,
    last_used: Instant,
    idle_timeout: Duration,
}

struct KernelRegistry {
    next_id: u64,
    entries: HashMap<KernelKey, KernelEntry>,
    /// key -> why the registry dropped that key's kernel on its own (cap
    /// eviction, idle reap, death). The owner's next call reports the loss
    /// instead of silently starting fresh. Insertion-ordered and bounded.
    lost: VecDeque<(KernelKey, LostState)>,
}

impl KernelRegistry {
    fn mark_lost(&mut self, key: &KernelKey, why: LostState) {
        self.lost.retain(|(existing, _)| existing != key);
        self.lost.push_back((key.clone(), why));
        while self.lost.len() > LOST_KEYS_LIMIT {
            self.lost.pop_front();
        }
    }

    fn take_lost(&mut self, key: &KernelKey) -> Option<LostState> {
        let index = self.lost.iter().position(|(existing, _)| existing == key)?;
        self.lost.remove(index).map(|(_, why)| why)
    }
}

fn session_kernel_registry() -> &'static Mutex<KernelRegistry> {
    static REGISTRY: OnceLock<Mutex<KernelRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(KernelRegistry {
            next_id: 0,
            entries: HashMap::new(),
            lost: VecDeque::new(),
        })
    })
}

fn session_kernel_condvar() -> &'static Condvar {
    static CONDVAR: OnceLock<Condvar> = OnceLock::new();
    CONDVAR.get_or_init(Condvar::new)
}

fn ensure_session_kernel_reaper() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("hermes-kernel-idle-reaper".to_owned())
            .spawn(|| loop {
                let doomed = {
                    let mut registry = session_kernel_registry()
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    loop {
                        let now = Instant::now();
                        let expired: Vec<KernelKey> = registry
                            .entries
                            .iter()
                            .filter(|(_, entry)| {
                                entry.kernel.attached.load(Ordering::SeqCst) == 0
                                    && now.saturating_duration_since(entry.last_used)
                                        >= entry.idle_timeout
                            })
                            .map(|(key, _)| key.clone())
                            .collect();
                        if !expired.is_empty() {
                            let mut doomed = Vec::new();
                            for key in expired {
                                if let Some(entry) = registry.entries.remove(&key) {
                                    registry.mark_lost(&key, LostState::Idle);
                                    doomed.push(entry.kernel);
                                }
                            }
                            break doomed;
                        }
                        let wait = registry
                            .entries
                            .iter()
                            .filter(|(_, entry)| entry.kernel.attached.load(Ordering::SeqCst) == 0)
                            .map(|(_, entry)| {
                                entry
                                    .idle_timeout
                                    .saturating_sub(now.saturating_duration_since(entry.last_used))
                            })
                            .min()
                            .unwrap_or(Duration::from_secs(30))
                            .min(Duration::from_secs(30))
                            .max(Duration::from_millis(50));
                        let (guard, _) = session_kernel_condvar()
                            .wait_timeout(registry, wait)
                            .unwrap_or_else(|error| error.into_inner());
                        registry = guard;
                    }
                };
                for kernel in doomed {
                    teardown_session_kernel(&kernel);
                }
            });
    });
}

fn kernel_key(config: &CodeExecutionConfig, context: &ToolContext) -> KernelKey {
    KernelKey {
        owner: context
            .session_key()
            .map(str::to_owned)
            .unwrap_or_else(|| context.owner_id().to_owned()),
        python: config.python.clone(),
        cwd: config.cwd.clone(),
        private_root: config.private_root.clone(),
        workspace_root: config.workspace_root.clone(),
        bwrap: config.bwrap.clone(),
    }
}

fn teardown_session_kernel(kernel: &Arc<SessionKernel>) {
    let taken = {
        let mut guard = kernel
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        guard.take()
    };
    drop(taken);
}

fn shutdown_session_kernels_matching(mut predicate: impl FnMut(&str) -> bool) -> usize {
    let doomed: Vec<Arc<SessionKernel>> = {
        let mut registry = session_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let keys: Vec<KernelKey> = registry
            .entries
            .keys()
            .filter(|key| predicate(&key.owner))
            .cloned()
            .collect();
        // A deliberate disposal also drops pending loss reports for those
        // owners, so the next call starts quietly instead of reporting a loss.
        registry.lost.retain(|(key, _)| !predicate(&key.owner));
        keys.into_iter()
            .filter_map(|key| registry.entries.remove(&key).map(|entry| entry.kernel))
            .collect()
    };
    let mut count = doomed.len();
    for kernel in doomed {
        teardown_session_kernel(&kernel);
    }
    count += shutdown_remote_kernels_matching(|owner| predicate(owner));
    count
}

struct KernelLease {
    key: KernelKey,
    kernel: Arc<SessionKernel>,
}

impl Drop for KernelLease {
    fn drop(&mut self) {
        let orphaned = {
            let mut registry = session_kernel_registry()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let previous = self.kernel.attached.fetch_sub(1, Ordering::SeqCst);
            let remaining = previous.saturating_sub(1);
            let registered = registry
                .entries
                .get_mut(&self.key)
                .filter(|entry| Arc::ptr_eq(&entry.kernel, &self.kernel))
                .map(|entry| {
                    entry.last_used = Instant::now();
                })
                .is_some();
            !registered && remaining == 0
        };
        session_kernel_condvar().notify_all();
        if orphaned {
            teardown_session_kernel(&self.kernel);
        }
    }
}

fn acquire_session_kernel(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    reset: bool,
) -> Result<(KernelLease, bool, bool, Option<LostState>), ToolError> {
    let key = kernel_key(config, context);
    let idle = config.kernel_idle_timeout_effective();
    let max_live = config.max_session_kernels_effective();
    let now = Instant::now();
    let mut doomed: Vec<Arc<SessionKernel>> = Vec::new();
    let mut state_reset = false;
    let mut reused = false;
    let mut lease_kernel: Option<Arc<SessionKernel>> = None;
    let mut lost_why: Option<LostState>;
    {
        let mut registry = session_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let expired: Vec<KernelKey> = registry
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.kernel.attached.load(Ordering::SeqCst) == 0
                    && now.saturating_duration_since(entry.last_used) >= idle
            })
            .map(|(key, _)| key.clone())
            .collect();
        for expired_key in expired {
            if let Some(entry) = registry.entries.remove(&expired_key) {
                registry.mark_lost(&expired_key, LostState::Idle);
                doomed.push(entry.kernel);
            }
        }
        lost_why = registry.take_lost(&key);
        if reset {
            lost_why = None;
            if let Some(entry) = registry.entries.remove(&key) {
                state_reset = true;
                if entry.kernel.attached.load(Ordering::SeqCst) == 0 {
                    doomed.push(entry.kernel);
                }
            }
        } else if let Some(entry) = registry.entries.get_mut(&key) {
            entry.kernel.attached.fetch_add(1, Ordering::SeqCst);
            entry.last_used = now;
            entry.idle_timeout = idle;
            reused = true;
            // A marker only describes the kernel a NEW one replaces.
            lost_why = None;
            lease_kernel = Some(Arc::clone(&entry.kernel));
        }
        if lease_kernel.is_none() {
            while registry.entries.len() >= max_live {
                let victim = registry
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.kernel.attached.load(Ordering::SeqCst) == 0)
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(key, _)| key.clone());
                let Some(victim) = victim else {
                    break;
                };
                if let Some(entry) = registry.entries.remove(&victim) {
                    registry.mark_lost(&victim, LostState::Evicted);
                    doomed.push(entry.kernel);
                }
            }
            registry.next_id = registry.next_id.wrapping_add(1);
            let id = registry.next_id;
            let kernel = Arc::new(SessionKernel {
                id,
                attached: AtomicUsize::new(1),
                inner: Mutex::new(None),
            });
            registry.entries.insert(
                key.clone(),
                KernelEntry {
                    kernel: Arc::clone(&kernel),
                    last_used: now,
                    idle_timeout: idle,
                },
            );
            lease_kernel = Some(kernel);
        }
    }
    session_kernel_condvar().notify_all();
    ensure_session_kernel_reaper();
    for kernel in doomed {
        teardown_session_kernel(&kernel);
    }
    let kernel = lease_kernel.expect("a session kernel lease is always selected");
    Ok((
        KernelLease {
            key,
            kernel: Arc::clone(&kernel),
        },
        reused,
        state_reset,
        lost_why,
    ))
}

fn remove_session_kernel_entry(
    key: &KernelKey,
    kernel: &Arc<SessionKernel>,
    lost: Option<LostState>,
) {
    let mut registry = session_kernel_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(entry) = registry.entries.get(key) {
        if Arc::ptr_eq(&entry.kernel, kernel) {
            registry.entries.remove(key);
            if let Some(why) = lost {
                registry.mark_lost(key, why);
            }
        }
    }
}

/// Keeps the thread that spawned a persistent kernel alive for as long as the
/// kernel lives. Bubblewrap's `--die-with-parent` installs `PR_SET_PDEATHSIG`,
/// which Linux ties to the spawning *thread*; tool dispatch runs each call on
/// a fresh worker thread, so the kernel must be spawned from a supervisor
/// thread owned by the kernel itself rather than from the dispatch worker.
struct KernelSupervisor {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

struct KernelSpawn {
    sandbox: Sandbox,
    workspace: Workspace,
    interpreter: Interpreter,
    child: ChildGuard,
}

impl KernelSupervisor {
    fn spawn(
        sandbox: Sandbox,
        workspace: Workspace,
        interpreter: Interpreter,
    ) -> Result<(Self, KernelSpawn), ToolError> {
        let (spawn_tx, spawn_rx) = std::sync::mpsc::channel::<Result<KernelSpawn, ToolError>>();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("hermes-kernel-supervisor".to_owned())
            .spawn(move || {
                let spawned = (|| -> Result<KernelSpawn, ToolError> {
                    let mut command =
                        sandbox.command(&interpreter, &workspace, SandboxMode::Kernel)?;
                    command.stdin(Stdio::piped());
                    let spawn_fds = sandbox.spawn_fds(&workspace, &interpreter);
                    let child = spawn_sandboxed(command, &spawn_fds).map_err(|error| {
                        ToolError::handler(format!(
                            "execute_code could not start the sandboxed session kernel: {error}"
                        ))
                    })?;
                    Ok(KernelSpawn {
                        sandbox,
                        workspace,
                        interpreter,
                        child,
                    })
                })();
                let waiting = spawned.is_ok();
                if spawn_tx.send(spawned).is_ok() && waiting {
                    let _ = stop_rx.recv();
                }
            })
            .map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not start the session kernel supervisor: {error}"
                ))
            })?;
        match spawn_rx.recv() {
            Ok(Ok(parts)) => Ok((
                Self {
                    stop: Some(stop_tx),
                    thread: Some(thread),
                },
                parts,
            )),
            Ok(Err(error)) => {
                drop(stop_tx);
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                drop(stop_tx);
                let _ = thread.join();
                Err(ToolError::internal(
                    "session kernel supervisor exited before spawning the kernel",
                ))
            }
        }
    }
}

impl Drop for KernelSupervisor {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct KernelInner {
    child: ChildGuard,
    supervisor: KernelSupervisor,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
    parser: KernelStdoutParser,
    sequence: RpcSequence,
    execution_count: u64,
    sandbox: Sandbox,
    #[allow(dead_code)]
    workspace: Workspace,
    #[allow(dead_code)]
    interpreter: Interpreter,
    cwd: PathBuf,
    cwd_source: &'static str,
    cwd_fallback: Option<String>,
}

struct KernelStdoutParser {
    pending: Vec<u8>,
    frames: std::collections::VecDeque<Result<Vec<u8>, String>>,
    raw: Capture,
    marker: Vec<u8>,
}

impl KernelStdoutParser {
    fn new(sentinel: &str) -> Self {
        Self {
            pending: Vec::new(),
            frames: std::collections::VecDeque::new(),
            raw: Capture::default(),
            marker: format!("\n{sentinel} ").into_bytes(),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        loop {
            let Some(position) = find_subslice(&self.pending, &self.marker) else {
                let keep = self.marker.len().saturating_sub(1);
                if self.pending.len() > keep {
                    let drain = self.pending.len() - keep;
                    let raw = self.pending[..drain].to_vec();
                    self.raw
                        .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
                    self.pending.drain(..drain);
                }
                return;
            };
            let digits_start = position + self.marker.len();
            let Some(newline) = self.pending[digits_start..]
                .iter()
                .position(|byte| *byte == b'\n')
            else {
                if self.pending.len().saturating_sub(digits_start) > 20 {
                    let raw = self.pending[..digits_start].to_vec();
                    self.raw
                        .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
                    self.pending.drain(..digits_start);
                    continue;
                }
                if position > 0 {
                    let raw = self.pending[..position].to_vec();
                    self.raw
                        .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
                    self.pending.drain(..position);
                }
                return;
            };
            let digits_end = digits_start + newline;
            let length = std::str::from_utf8(&self.pending[digits_start..digits_end])
                .ok()
                .and_then(|text| text.parse::<usize>().ok());
            let Some(length) = length else {
                let raw = self.pending[..=digits_end].to_vec();
                self.raw
                    .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
                self.pending.drain(..=digits_end);
                continue;
            };
            if length > MAX_KERNEL_FRAME_BYTES {
                self.frames.push_back(Err(format!(
                    "the session kernel sent an oversized result frame ({length} bytes)"
                )));
                self.pending.clear();
                return;
            }
            let body_start = digits_end + 1;
            if self.pending.len() < body_start.saturating_add(length) {
                if position > 0 {
                    let raw = self.pending[..position].to_vec();
                    self.raw
                        .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
                    self.pending.drain(..position);
                }
                return;
            }
            if position > 0 {
                let raw = self.pending[..position].to_vec();
                self.raw
                    .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
            }
            let body = self.pending[body_start..body_start + length].to_vec();
            self.pending.drain(..body_start + length);
            self.frames.push_back(Ok(body));
        }
    }

    fn take_frame(&mut self) -> Option<Result<Vec<u8>, String>> {
        self.frames.pop_front()
    }

    fn flush_trailing_raw(&mut self) {
        if !self.pending.is_empty() {
            let raw = std::mem::take(&mut self.pending);
            self.raw
                .push(&raw, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES);
        }
    }

    fn drain_raw(&mut self) -> Capture {
        self.flush_trailing_raw();
        self.frames.clear();
        std::mem::take(&mut self.raw)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(target_os = "linux")]
fn make_pipe_nonblocking<T: AsFd>(pipe: &T) -> Result<(), ToolError> {
    let flags = rfs::fcntl_getfl(pipe).map_err(|error| {
        ToolError::internal(format!(
            "execute_code could not inspect its session kernel pipe: {error}"
        ))
    })?;
    rfs::fcntl_setfl(pipe, flags | OFlags::NONBLOCK).map_err(|error| {
        ToolError::internal(format!(
            "execute_code could not make its session kernel pipe nonblocking: {error}"
        ))
    })?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn make_pipe_nonblocking<T>(_pipe: &T) -> Result<(), ToolError> {
    Err(ToolError::handler(
        "execute_code session kernels require the Linux bubblewrap backend",
    ))
}

fn pump_kernel_stdout(
    parser: &mut KernelStdoutParser,
    stdout: &mut ChildStdout,
) -> Result<(), ToolError> {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match stdout.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => parser.push(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ToolError::handler(format!(
                    "execute_code could not read the session kernel stdout: {error}"
                )))
            }
        }
    }
}

fn pump_kernel_stderr(capture: &mut Capture, stderr: &mut ChildStderr) -> Result<(), ToolError> {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => capture.push(
                &buffer[..read],
                MAX_EXECUTE_CODE_STDERR_BYTES,
                STDERR_HEAD_BYTES,
            ),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ToolError::handler(format!(
                    "execute_code could not read the session kernel stderr: {error}"
                )))
            }
        }
    }
}

fn spawn_kernel_inner(
    config: &CodeExecutionConfig,
    context: &ToolContext,
) -> Result<KernelInner, ToolError> {
    let backend = SandboxBackend::resolve(config, context)?;
    context.check()?;
    let sandbox = Sandbox::create(config, &backend, "")?;
    let (cwd, cwd_source, cwd_fallback, trusted_root) =
        resolve_script_cwd(config, &sandbox, context)?;
    let workspace = match &trusted_root {
        Some(root) => Workspace::open_under(root, &cwd)?,
        None => Workspace::open(&cwd)?,
    };
    let interpreter = resolve_interpreter_and_verify(config, &sandbox, &workspace, context)?;
    context.check()?;
    let (
        supervisor,
        KernelSpawn {
            sandbox,
            workspace,
            interpreter,
            mut child,
        },
    ) = KernelSupervisor::spawn(sandbox, workspace, interpreter)?;
    let mut stdin = match child.take_stdin() {
        Some(stdin) => stdin,
        None => {
            child.kill_job();
            return Err(ToolError::internal(
                "execute_code lost its session kernel capability stdin pipe",
            ));
        }
    };
    let config_line = sandbox.rpc_config_line();
    if let Err(error) = stdin
        .write_all(config_line.as_bytes())
        .and_then(|()| stdin.flush())
    {
        child.kill_job();
        return Err(ToolError::handler(format!(
            "execute_code could not deliver the sandbox RPC capability to the session kernel: {error}"
        )));
    }
    let stdout = match child.take_stdout() {
        Some(stdout) => stdout,
        None => {
            child.kill_job();
            return Err(ToolError::internal(
                "execute_code lost its session kernel stdout pipe",
            ));
        }
    };
    let stderr = match child.take_stderr() {
        Some(stderr) => stderr,
        None => {
            child.kill_job();
            return Err(ToolError::internal(
                "execute_code lost its session kernel stderr pipe",
            ));
        }
    };
    make_pipe_nonblocking(&stdout)?;
    make_pipe_nonblocking(&stderr)?;
    let parser = KernelStdoutParser::new(&sandbox.sentinel);
    Ok(KernelInner {
        child,
        supervisor,
        stdin,
        stdout,
        stderr,
        parser,
        sequence: RpcSequence::new(),
        execution_count: 0,
        sandbox,
        workspace,
        interpreter,
        cwd,
        cwd_source,
        cwd_fallback,
    })
}

enum KernelCellOutcome {
    Reply,
    Timeout { seconds: f64, window_seconds: f64 },
    Dead(String),
    Cancelled,
}

struct KernelCellRun {
    outcome: KernelCellOutcome,
    payload: Value,
    raw_stdout: Capture,
    raw_stderr: Capture,
    tool_calls_made: usize,
    tool_errors: Vec<Value>,
    bytes_written: u64,
    entries_created: u64,
    execution_count_after: u64,
}

fn run_kernel_cell(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    inner: &mut KernelInner,
    code: &str,
) -> Result<KernelCellRun, ToolError> {
    let KernelInner {
        child,
        stdin,
        stdout,
        stderr,
        parser,
        sequence,
        execution_count,
        sandbox,
        workspace,
        interpreter,
        cwd,
        ..
    } = inner;
    // Raw output leaked between cells belongs to no cell.
    let _ = parser.drain_raw();
    let mut stderr_discard = Capture::default();
    pump_kernel_stderr(&mut stderr_discard, stderr)?;

    let cell_start = Instant::now();
    let window = context.remaining().min(EXECUTE_CODE_TIMEOUT);
    let window_seconds = round_seconds(window);
    let deadline = cell_start + window.max(Duration::from_millis(1));
    let exec_number = *execution_count + 1;
    let request_line = {
        let mut line = serde_json::to_string(&json!({
            "id": format!("cell-{exec_number}"),
            "code": code,
        }))
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not encode a session kernel cell: {error}"
            ))
        })?;
        line.push('\n');
        line
    };
    let (max_write_bytes, max_write_files) = config.write_quota();
    let mut rpc = RpcService::new(
        context,
        sandbox,
        workspace,
        cwd.clone(),
        interpreter.clone(),
        RpcLimits {
            max_calls: config.tool_call_budget(),
            max_write_bytes,
            max_write_files,
        },
        sequence,
    );

    let outcome;

    let mut payload = Value::Null;
    let mut raw_stderr = Capture::default();
    let write_result = stdin
        .write_all(request_line.as_bytes())
        .and_then(|()| stdin.flush());
    if let Err(error) = write_result {
        outcome = KernelCellOutcome::Dead(if error.kind() == std::io::ErrorKind::BrokenPipe {
            "the session kernel exited before accepting the cell".to_owned()
        } else {
            format!("the cell could not be delivered to the session kernel: {error}")
        });
    } else {
        loop {
            pump_kernel_stdout(parser, stdout)?;
            pump_kernel_stderr(&mut raw_stderr, stderr)?;
            if let Some(frame) = parser.take_frame() {
                match frame {
                    Ok(body) => match serde_json::from_slice::<Value>(&body) {
                        Ok(value) => {
                            payload = value;
                            outcome = KernelCellOutcome::Reply;
                        }
                        Err(error) => {
                            outcome = KernelCellOutcome::Dead(format!(
                                "the session kernel returned malformed result JSON: {error}"
                            ));
                        }
                    },
                    Err(problem) => outcome = KernelCellOutcome::Dead(problem),
                }
                break;
            }
            if context.is_cancelled() {
                outcome = KernelCellOutcome::Cancelled;
                break;
            }
            match child.poll_exited() {
                Ok(true) => {
                    // The cell may have written its reply and then exited
                    // (SystemExit) between the pump above and this probe.
                    pump_kernel_stdout(parser, stdout)?;
                    pump_kernel_stderr(&mut raw_stderr, stderr)?;
                    if let Some(frame) = parser.take_frame() {
                        match frame {
                            Ok(body) => match serde_json::from_slice::<Value>(&body) {
                                Ok(value) => {
                                    payload = value;
                                    outcome = KernelCellOutcome::Reply;
                                }
                                Err(error) => {
                                    outcome = KernelCellOutcome::Dead(format!(
                                        "the session kernel returned malformed result JSON: {error}"
                                    ));
                                }
                            },
                            Err(problem) => outcome = KernelCellOutcome::Dead(problem),
                        }
                    } else {
                        outcome = KernelCellOutcome::Dead(
                            "the session kernel died while running the cell".to_owned(),
                        );
                    }
                    break;
                }
                Ok(false) => {}
                Err(error) => {
                    outcome = KernelCellOutcome::Dead(format!(
                        "the session kernel could not be waited for: {error}"
                    ));
                    break;
                }
            }
            if Instant::now() + RESULT_MARGIN >= deadline {
                outcome = KernelCellOutcome::Timeout {
                    seconds: round_seconds(deadline.saturating_duration_since(cell_start)),
                    window_seconds,
                };
                break;
            }
            rpc.service()?;
            thread::sleep(RPC_POLL_INTERVAL);
        }
        pump_kernel_stderr(&mut raw_stderr, stderr)?;
        pump_kernel_stdout(parser, stdout)?;
    }
    parser.flush_trailing_raw();
    let raw_stdout = parser.drain_raw();

    let tool_calls_made = rpc.calls;
    let mut tool_errors = std::mem::take(&mut rpc.errors);
    let bytes_written = rpc.bytes_written();
    let entries_created = rpc.entries_created();
    drop(rpc);

    let execution_count_after = payload
        .get("execution_count")
        .and_then(Value::as_u64)
        .unwrap_or(exec_number);
    *execution_count = execution_count_after;
    for error in &mut tool_errors {
        redact_json_value(error, &sandbox.key);
    }

    Ok(KernelCellRun {
        outcome,
        payload,
        raw_stdout,
        raw_stderr,
        tool_calls_made,
        tool_errors,
        bytes_written,
        entries_created,
        execution_count_after,
    })
}

fn discard_kernel_handle(
    lease: &KernelLease,
    inner_guard: &mut Option<KernelInner>,
    lost: Option<LostState>,
) {
    inner_guard.take();
    remove_session_kernel_entry(&lease.key, &lease.kernel, lost);
}

fn format_timeout_seconds(seconds: f64) -> String {
    if (seconds - seconds.round()).abs() < f64::EPSILON {
        format!("{}", seconds.round() as u64)
    } else {
        format!("{seconds:.2}")
    }
}

fn execute_code_session_kernel(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    reset: bool,
    code: &str,
) -> Result<Value, ToolError> {
    let mut reset_argument = reset;
    let mut lost_why: Option<LostState> = None;
    let mut attempts = 0u8;
    loop {
        attempts += 1;
        let (lease, reused, acquired_state_reset, acquired_lost_why) =
            acquire_session_kernel(config, context, reset_argument)?;
        if acquired_lost_why.is_some() {
            lost_why = acquired_lost_why;
        }
        reset_argument = false;
        if let Err(error) = context.check() {
            if let Some(why) = lost_why {
                // Keep the pending report for the next call; this call never
                // reached the kernel, so it must not consume the reason.
                session_kernel_registry()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .mark_lost(&lease.key, why);
            }
            return Err(error);
        }
        let mut inner_guard = lease
            .kernel
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // A kernel can die while detached (killed outside, OOM). Probe it
        // before accepting a cell; a dead kernel is a reset, like the oracle.
        if inner_guard.is_some() {
            let dead = inner_guard
                .as_mut()
                .map(|inner| inner.child.poll_exited().unwrap_or(true))
                .unwrap_or(true);
            if dead {
                inner_guard.take();
                remove_session_kernel_entry(&lease.key, &lease.kernel, Some(LostState::Died));
                lost_why = Some(LostState::Died);
                if attempts == 1 {
                    drop(inner_guard);
                    drop(lease);
                    continue;
                }
                drop(inner_guard);
                drop(lease);
                return Err(ToolError::handler(
                    "execute_code session kernel exited before a cell could run",
                ));
            }
        }
        if inner_guard.is_none() {
            match spawn_kernel_inner(config, context) {
                Ok(inner) => *inner_guard = Some(inner),
                Err(error) => {
                    remove_session_kernel_entry(&lease.key, &lease.kernel, lost_why);
                    drop(inner_guard);
                    drop(lease);
                    return Err(error);
                }
            }
        }
        let state_reset = acquired_state_reset;
        let sandbox_key = inner_guard
            .as_ref()
            .map(|inner| inner.sandbox.key.clone())
            .expect("session kernel was spawned above");
        let sandbox_report = {
            let inner = inner_guard
                .as_ref()
                .expect("session kernel was spawned above");
            sandbox_report(&inner.sandbox, config, 0, 0)
        };
        let cwd = inner_guard
            .as_ref()
            .map(|inner| inner.cwd.clone())
            .expect("session kernel was spawned above");
        let cwd_source = inner_guard
            .as_ref()
            .map(|inner| inner.cwd_source)
            .expect("session kernel was spawned above");
        let cwd_fallback = inner_guard
            .as_ref()
            .and_then(|inner| inner.cwd_fallback.clone());

        let started = Instant::now();
        let run_result = run_kernel_cell(
            config,
            context,
            inner_guard
                .as_mut()
                .expect("session kernel was spawned above"),
            code,
        );
        let run = match run_result {
            Ok(run) => run,
            Err(error) => {
                let discard_lost = if lost_why.is_some() || reused {
                    Some(lost_why.unwrap_or(LostState::Failed))
                } else {
                    None
                };
                discard_kernel_handle(&lease, &mut inner_guard, discard_lost);
                drop(inner_guard);
                drop(lease);
                return Err(error);
            }
        };
        let duration_seconds = round_seconds(started.elapsed());

        if matches!(run.outcome, KernelCellOutcome::Cancelled) {
            discard_kernel_handle(&lease, &mut inner_guard, None);
            drop(inner_guard);
            drop(lease);
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "execute_code cancelled; the session kernel was killed and its state was lost",
            ));
        }

        let payload_status = run
            .payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let payload_stdout = run
            .payload
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("");
        let payload_stderr = run
            .payload
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or("");
        let traceback = run
            .payload
            .get("traceback")
            .and_then(Value::as_str)
            .unwrap_or("");

        let raw_stdout_bytes = run.raw_stdout.bytes();
        let raw_stderr_bytes = run.raw_stderr.bytes();
        let full_stdout = sanitize_output_text(&format!(
            "{payload_stdout}{}",
            String::from_utf8_lossy(&raw_stdout_bytes)
        ));
        let full_stderr = sanitize_output_text(&format!(
            "{payload_stderr}{}",
            String::from_utf8_lossy(&raw_stderr_bytes)
        ));
        let clean_traceback = sanitize_output_text(traceback);
        let full_stderr_with_trace = if payload_status == "error" && !clean_traceback.is_empty() {
            format!("{full_stderr}{clean_traceback}")
        } else {
            full_stderr.clone()
        };

        let mut stdout_capture = Capture::default();
        if !full_stdout.is_empty() {
            stdout_capture.push(
                full_stdout.as_bytes(),
                MAX_EXECUTE_CODE_STDOUT_BYTES,
                STDOUT_HEAD_BYTES,
            );
        }
        let mut stderr_capture = Capture::default();
        if !full_stderr_with_trace.is_empty() {
            stderr_capture.push(
                full_stderr_with_trace.as_bytes(),
                MAX_EXECUTE_CODE_STDERR_BYTES,
                STDERR_HEAD_BYTES,
            );
        }
        let stdout_rendered =
            render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
        let stderr_rendered =
            render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
        let mut output = stdout_rendered.text.clone();
        if !stderr_rendered.text.is_empty() {
            output.push_str("\n--- stderr ---\n");
            output.push_str(&stderr_rendered.text);
        }

        let mut ended = false;
        let mut state_lost = false;
        let mut discard = false;
        let (status, exit_code, error_message): (&str, i64, Option<String>) = match run.outcome {
            KernelCellOutcome::Timeout {
                seconds,
                window_seconds,
            } => {
                let _ = seconds;
                let display = format_timeout_seconds(window_seconds);
                let message = format!(
                    "Cell timed out after {display}s; the session kernel was killed and its state was lost. The next execute_code call starts a fresh kernel."
                );
                output = if stdout_rendered.text.is_empty() {
                    format!("⏰ {message}")
                } else {
                    format!("{}\n\n⏰ {message}", stdout_rendered.text)
                };
                ended = true;
                state_lost = true;
                discard = true;
                ("timeout", -1, Some(message))
            }
            KernelCellOutcome::Dead(_detail) => {
                let stderr_text = full_stderr.trim().to_owned();
                let message = if stderr_text.is_empty() {
                    "The session kernel died while running the cell.".to_owned()
                } else {
                    format!("The session kernel died while running the cell: {stderr_text}")
                };
                output = stdout_rendered.text.clone();
                ended = true;
                state_lost = true;
                discard = true;
                ("error", -1, Some(message))
            }
            KernelCellOutcome::Cancelled => unreachable!("handled above"),
            KernelCellOutcome::Reply => match payload_status {
                "error" => {
                    let message = if clean_traceback.is_empty() {
                        "Cell raised an exception.".to_owned()
                    } else {
                        clean_traceback.trim_end().to_owned()
                    };
                    ("error", 1, Some(message))
                }
                "exit" => {
                    ended = true;
                    discard = true;
                    ("success", 0, None)
                }
                _ => ("success", 0, None),
            },
        };
        if discard {
            discard_kernel_handle(&lease, &mut inner_guard, None);
        }
        drop(inner_guard);
        drop(lease);

        let max_live = config.max_session_kernels_effective();
        let mut result = json!({
            "status": status,
            "output": output,
            "exit_code": exit_code,
            "tool_calls_made": run.tool_calls_made,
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
                "persistent": true,
                "reused": reused,
                "mode": "session",
                "state_reset": state_reset,
                "state_lost": state_lost || lost_why.is_some(),
                "reset_requested": reset,
                "execution_count": run.execution_count_after,
                "ended": ended,
                "note": lost_why.map(LostState::note).unwrap_or(
                    "one verified bubblewrap sandbox per session; cells share interpreter state and the authenticated file RPC, and each cell gets a fresh tool budget"
                )
            }
        });
        if let Value::Object(report) = sandbox_report {
            for (key, value) in report {
                result[key] = value;
            }
        }
        result["workspace_limits"]["bytes_written"] = json!(run.bytes_written);
        result["workspace_limits"]["entries_created"] = json!(run.entries_created);
        result["workspace_limits"]["max_kernels"] = json!(max_live);
        if let Some(message) = error_message {
            result["error"] = json!(message);
        }
        if payload_status == "error" {
            if let Some(hint) = sandbox_failure_hint(&clean_traceback) {
                result["hint"] = json!(hint);
            }
        }
        if let Some(fallback) = cwd_fallback {
            result["cwd_fallback"] = json!(fallback);
        }
        if !run.tool_errors.is_empty() {
            result["tool_errors"] = json!(run.tool_errors);
        }
        let spill_path = if stdout_rendered.truncated {
            spill_full_stdout(&full_stdout, &sandbox_key)
        } else {
            None
        };
        if let Some(path) = &spill_path {
            result["stdout_spill_path"] = json!(path);
        }
        let spill_warning = if stdout_rendered.truncated {
            Some(stdout_spill_warning(spill_path.as_deref()))
        } else {
            None
        };
        if let Some(warning) = merge_warning(
            spill_warning.as_deref(),
            stale_modules_warning(&run.payload),
        ) {
            result["warning"] = json!(warning);
        }
        redact_in_place(&mut output, &sandbox_key);
        result["output"] = json!(output);
        redact_json_value(&mut result, &sandbox_key);
        return Ok(result);
    }
}

// ── Remote session kernels (terminal backends) ──────────────────────────────

const REMOTE_CELL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const REMOTE_CAPTURE_LIMIT: usize = 4 * 1024 * 1024;

const REMOTE_RUNNER_SOURCE: &str = r#"
"""Auto-generated Hermes remote session-kernel runner (file cell protocol)."""
import contextlib
import io
import json
import os
import sys
import time
import traceback

KDIR = os.environ["HERMES_KERNEL_DIR"]
CELLS = os.path.join(KDIR, "cells")
_CAPTURE_LIMIT = __CAPTURE__
IDLE_EXIT_SECONDS = __IDLE__


def _clip(text):
    if len(text) <= _CAPTURE_LIMIT:
        return text, False
    return text[:_CAPTURE_LIMIT], True


GLOBALS = {"__name__": "__main__", "__builtins__": __builtins__}
_MODULE_RECORDS = {}
_STDLIB_PREFIX = os.path.dirname(os.__file__) + os.sep
_INSTALLED_MARKERS = (os.sep + "site-packages" + os.sep, os.sep + "dist-packages" + os.sep)


def _edited_modules(report):
    edited = []
    for name, module in list(sys.modules.items()):
        try:
            fields = object.__getattribute__(module, "__dict__")
            path, spec = fields.get("__file__"), fields.get("__spec__")
            if (
                not isinstance(name, str)
                or not isinstance(path, str)
                or not path.endswith(".py")
                or path.startswith(_STDLIB_PREFIX)
                or any(marker in path for marker in _INSTALLED_MARKERS)
            ):
                continue
            mtime = os.stat(path).st_mtime_ns
        except Exception:
            continue
        seen = _MODULE_RECORDS.get(name)
        if report and seen is not None and seen[0] != mtime and seen[1] is spec:
            edited.append(name)
        if report or seen is None or seen[1] is not spec:
            _MODULE_RECORDS[name] = (mtime, spec)
    return sorted(edited)


def _scan_edited_modules(report):
    try:
        return _edited_modules(report)
    except Exception:
        return []


def run_cell(request, execution_count):
    out, err = io.StringIO(), io.StringIO()
    status, trace = "ok", ""
    stale_modules = _scan_edited_modules(True)
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            exec(compile(request.get("code", ""), "<cell>", "exec"), GLOBALS)
    except SystemExit as exc:
        status, trace = "exit", "SystemExit: " + repr(exc.code)
    except BaseException:
        status, trace = "error", traceback.format_exc()
    _scan_edited_modules(False)
    stdout_text, stdout_clipped = _clip(out.getvalue())
    stderr_text, stderr_clipped = _clip(err.getvalue())
    return {
        "id": request.get("id", ""),
        "status": status,
        "stale_modules": stale_modules,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "stdout_clipped": stdout_clipped,
        "stderr_clipped": stderr_clipped,
        "traceback": trace,
        "execution_count": execution_count,
    }


def main():
    cwd = os.environ.get("HERMES_KERNEL_CWD", "")
    if cwd:
        try:
            os.chdir(cwd)
        except OSError:
            pass
    execution_count = 0
    last_activity = time.time()
    while True:
        pending = sorted(
            name for name in os.listdir(CELLS)
            if name.startswith("cell_req_") and name.endswith(".json")
        )
        if not pending:
            if time.time() - last_activity > IDLE_EXIT_SECONDS:
                return
            time.sleep(0.02)
            continue
        for name in pending:
            req_path = os.path.join(CELLS, name)
            try:
                with open(req_path, "r", encoding="utf-8") as handle:
                    request = json.load(handle)
            except Exception:
                continue
            try:
                os.remove(req_path)
            except OSError:
                pass
            last_activity = time.time()
            execution_count += 1
            payload = run_cell(request, execution_count)
            res_name = name.replace("cell_req_", "cell_res_")
            tmp = os.path.join(CELLS, res_name + ".tmp")
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                json.dump(payload, handle, ensure_ascii=False)
            os.replace(tmp, os.path.join(CELLS, res_name))
            if payload.get("status") == "exit":
                return


if __name__ == "__main__":
    main()
"#;

struct RemoteKernel {
    backend: Arc<dyn TerminalBackend>,
    kind: BackendKind,
    kernel_dir: String,
    pid: String,
    rpc_key: String,
    call_id: String,
    workspace: String,
    state: Mutex<RemoteKernelState>,
    run_lock: Mutex<()>,
}

struct RemoteKernelState {
    attached: usize,
    last_used: Instant,
    cell_seq: u64,
    sequence_next: u64,
    execution_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RemoteKernelKey {
    owner: String,
    kind: String,
    backend: usize,
}

struct RemoteKernelRegistry {
    entries: HashMap<RemoteKernelKey, Arc<RemoteKernel>>,
    /// Pending state-loss reasons for remote kernels the registry dropped on
    /// its own (idle reap, cap eviction, transport loss); bounded like local.
    lost: VecDeque<(RemoteKernelKey, LostState)>,
}

impl RemoteKernelRegistry {
    fn mark_lost(&mut self, key: &RemoteKernelKey, why: LostState) {
        self.lost.retain(|(existing, _)| existing != key);
        self.lost.push_back((key.clone(), why));
        while self.lost.len() > LOST_KEYS_LIMIT {
            self.lost.pop_front();
        }
    }

    fn take_lost(&mut self, key: &RemoteKernelKey) -> Option<LostState> {
        let index = self.lost.iter().position(|(existing, _)| existing == key)?;
        self.lost.remove(index).map(|(_, why)| why)
    }
}

fn remote_kernel_registry() -> &'static Mutex<RemoteKernelRegistry> {
    static REGISTRY: OnceLock<Mutex<RemoteKernelRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(RemoteKernelRegistry {
            entries: HashMap::new(),
            lost: VecDeque::new(),
        })
    })
}

fn remote_hex(byte_count: usize) -> String {
    let mut out = String::with_capacity(byte_count * 2);
    while out.len() < byte_count * 2 {
        out.push_str(&format!("{:016x}", rand::random::<u64>()));
    }
    out.truncate(byte_count * 2);
    out
}

fn remote_shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn remote_error(error: TerminalError) -> ToolError {
    ToolError::handler(format!("execute_code remote backend failed: {error}"))
}

fn remote_run(
    backend: &Arc<dyn TerminalBackend>,
    command: &str,
    timeout: Duration,
) -> Result<TerminalOutcome, TerminalError> {
    let spec = TerminalSpec::new(command)
        .with_timeout(timeout.min(Duration::from_secs(120)))
        .with_output_limit(MAX_KERNEL_FRAME_BYTES);
    backend.run(&spec)
}

fn remote_sh(
    backend: &Arc<dyn TerminalBackend>,
    command: &str,
    timeout: Duration,
) -> Result<String, ToolError> {
    let outcome = remote_run(backend, command, timeout).map_err(remote_error)?;
    if outcome.stdout.is_empty() && !outcome.stderr.is_empty() {
        Ok(outcome.stderr)
    } else {
        Ok(outcome.stdout)
    }
}

fn remote_checked(
    backend: &Arc<dyn TerminalBackend>,
    command: &str,
    timeout: Duration,
) -> Result<String, ToolError> {
    let outcome = remote_run(backend, command, timeout).map_err(remote_error)?;
    if outcome.timed_out {
        return Err(ToolError::handler(format!(
            "execute_code remote command timed out after {}s",
            timeout.as_secs()
        )));
    }
    if outcome.exit_code != 0 {
        let detail = format!("{}{}", outcome.stderr, outcome.stdout);
        let detail = truncate_chars(detail.trim(), 500);
        return Err(ToolError::handler(format!(
            "execute_code remote command failed (exit {}): {detail}",
            outcome.exit_code
        )));
    }
    Ok(outcome.stdout)
}

fn remote_write_bytes(
    backend: &Arc<dyn TerminalBackend>,
    path: &str,
    bytes: &[u8],
    atomic: bool,
    mode: u32,
) -> Result<(), ToolError> {
    let target = if atomic {
        format!("{path}.{}.tmp", rand::random::<u64>())
    } else {
        path.to_owned()
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    if encoded.is_empty() {
        let command = format!(": > {}", remote_shell_quote(&target));
        remote_checked(backend, &command, Duration::from_secs(15))?;
    } else {
        let mut first = true;
        for chunk in encoded.as_bytes().chunks(24_000) {
            let chunk = std::str::from_utf8(chunk).unwrap_or("");
            let redirect = if first { ">" } else { ">>" };
            let command = format!(
                "printf '%s' {} | base64 -d {redirect} {}",
                remote_shell_quote(chunk),
                remote_shell_quote(&target)
            );
            remote_checked(backend, &command, Duration::from_secs(15))?;
            first = false;
        }
    }
    let chmod = format!("chmod {:o} {}", mode, remote_shell_quote(&target));
    remote_checked(backend, &chmod, Duration::from_secs(15))?;
    if atomic {
        let publish = format!(
            "mv -f {} {}",
            remote_shell_quote(&target),
            remote_shell_quote(path)
        );
        remote_checked(backend, &publish, Duration::from_secs(15))?;
    }
    Ok(())
}

fn remote_kernel_key(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    backend: &Arc<dyn TerminalBackend>,
) -> RemoteKernelKey {
    let _ = config;
    RemoteKernelKey {
        owner: context
            .session_key()
            .map(str::to_owned)
            .unwrap_or_else(|| context.owner_id().to_owned()),
        kind: backend.kind().as_str().to_owned(),
        backend: Arc::as_ptr(backend) as *const () as usize,
    }
}

fn kill_remote_kernel(kernel: &Arc<RemoteKernel>) {
    let pid = remote_shell_quote(&kernel.pid);
    let dir = remote_shell_quote(&kernel.kernel_dir);
    let _ = remote_run(
        &kernel.backend,
        &format!("(pkill -TERM -P {pid} 2>/dev/null || true); kill {pid} 2>/dev/null || true"),
        Duration::from_secs(10),
    );
    let _ = remote_run(
        &kernel.backend,
        &format!("rm -rf {dir}"),
        Duration::from_secs(10),
    );
}

fn discard_remote_kernel(
    key: &RemoteKernelKey,
    kernel: &Arc<RemoteKernel>,
    lost: Option<LostState>,
) {
    {
        let mut registry = remote_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = registry.entries.get(key) {
            if Arc::ptr_eq(existing, kernel) {
                registry.entries.remove(key);
                if let Some(why) = lost {
                    registry.mark_lost(key, why);
                }
            }
        }
    }
    kill_remote_kernel(kernel);
}

fn shutdown_remote_kernels_matching(mut predicate: impl FnMut(&str) -> bool) -> usize {
    let doomed: Vec<Arc<RemoteKernel>> = {
        let mut registry = remote_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let keys: Vec<RemoteKernelKey> = registry
            .entries
            .keys()
            .filter(|key| predicate(&key.owner))
            .cloned()
            .collect();
        registry.lost.retain(|(key, _)| !predicate(&key.owner));
        keys.into_iter()
            .filter_map(|key| registry.entries.remove(&key))
            .collect()
    };
    let count = doomed.len();
    for kernel in doomed {
        kill_remote_kernel(&kernel);
    }
    count
}

fn spawn_remote_kernel(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    backend: &Arc<dyn TerminalBackend>,
) -> Result<Arc<RemoteKernel>, ToolError> {
    let kind = backend.kind();
    let probe = remote_run(
        backend,
        "command -v python3 >/dev/null 2>&1 && echo OK",
        Duration::from_secs(15),
    )
    .map_err(remote_error)?;
    if !probe.stdout.contains("OK") {
        return Err(ToolError::handler(format!(
            "Python 3 is not available in the {} terminal environment. Install Python to use execute_code with remote backends.",
            kind.as_str()
        )));
    }
    let workspace = remote_sh(backend, "pwd", Duration::from_secs(15))?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
        .unwrap_or("")
        .to_owned();
    if !workspace.starts_with('/') {
        return Err(ToolError::handler(format!(
            "execute_code remote backend {} did not report an absolute workspace",
            kind.as_str()
        )));
    }
    let kernel_dir = remote_checked(
        backend,
        "mktemp -d /tmp/hermes_rkernel_XXXXXX",
        Duration::from_secs(15),
    )?
    .trim()
    .to_owned();
    if !kernel_dir.starts_with("/tmp/hermes_rkernel_") || kernel_dir.contains('\'') {
        return Err(ToolError::handler(
            "execute_code remote kernel could not create a private directory",
        ));
    }
    let q_dir = remote_shell_quote(&kernel_dir);
    let setup = format!(
        "umask 077 && mkdir -p {q_dir}/cells {q_dir}/rpc && chmod 700 {q_dir} {q_dir}/cells {q_dir}/rpc"
    );
    if let Err(error) = remote_checked(backend, &setup, Duration::from_secs(15)) {
        let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
        return Err(error);
    }
    let rpc_key = remote_hex(32);
    let call_id = remote_hex(16);
    let idle_seconds = config.kernel_idle_timeout_effective().as_secs().max(1);
    let runner = REMOTE_RUNNER_SOURCE
        .replace("__CAPTURE__", &REMOTE_CAPTURE_LIMIT.to_string())
        .replace("__IDLE__", &idle_seconds.to_string());
    if let Err(error) = remote_write_bytes(
        backend,
        &format!("{kernel_dir}/kernel_runner.py"),
        runner.as_bytes(),
        true,
        0o600,
    )
    .and_then(|()| {
        remote_write_bytes(
            backend,
            &format!("{kernel_dir}/hermes_tools.py"),
            EXECUTE_CODE_STUB.as_bytes(),
            true,
            0o600,
        )
    }) {
        let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
        return Err(error);
    }
    let rpc_config = serde_json::to_string(&json!({
        "key": rpc_key,
        "call": call_id,
        "requests": format!("{kernel_dir}/rpc"),
        "responses": format!("{kernel_dir}/rpc"),
        "timeout": 300,
        "sentinel": "",
    }))
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not serialize remote RPC config: {error}"
        ))
    })?;
    let env_file = format!(
        "export HERMES_KERNEL_DIR={}\nexport HERMES_KERNEL_CWD={}\nexport HERMES_KERNEL_IDLE={}\nexport HERMES_EXECUTE_CODE_RPC_CONFIG={}\nexport PYTHONPATH={}\n",
        remote_shell_quote(&kernel_dir),
        remote_shell_quote(&workspace),
        remote_shell_quote(&idle_seconds.to_string()),
        remote_shell_quote(&rpc_config),
        remote_shell_quote(&kernel_dir),
    );
    if let Err(error) = remote_write_bytes(
        backend,
        &format!("{kernel_dir}/kernel.env"),
        env_file.as_bytes(),
        false,
        0o600,
    ) {
        let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
        return Err(error);
    }
    let launch = format!(
        "( cd {} && . ./kernel.env && rm -f ./kernel.env && touch runner.log && chmod 600 runner.log && {{ nohup python3 kernel_runner.py > runner.log 2>&1 & echo \"PID:$!\"; }} )",
        q_dir
    );
    let started = match remote_sh(backend, &launch, Duration::from_secs(20)) {
        Ok(started) => started,
        Err(error) => {
            let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
            return Err(error);
        }
    };
    let pid = started
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("PID:"))
        .map(str::trim)
        .find(|value| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .to_owned();
    if pid.is_empty() {
        let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
        return Err(ToolError::handler(
            "execute_code remote session kernel launch returned no PID",
        ));
    }
    let alive = remote_sh(
        backend,
        &format!(
            "kill -0 {} 2>/dev/null && echo ALIVE",
            remote_shell_quote(&pid)
        ),
        Duration::from_secs(15),
    )
    .unwrap_or_default();
    if !alive.contains("ALIVE") {
        let log = remote_sh(
            backend,
            &format!("cat {q_dir}/runner.log 2>/dev/null"),
            Duration::from_secs(10),
        )
        .unwrap_or_default();
        let _ = remote_run(backend, &format!("rm -rf {q_dir}"), Duration::from_secs(10));
        return Err(ToolError::handler(format!(
            "execute_code remote session kernel died at spawn: {}",
            truncate_chars(log.trim(), 500)
        )));
    }
    context.check()?;
    Ok(Arc::new(RemoteKernel {
        backend: Arc::clone(backend),
        kind,
        kernel_dir,
        pid,
        rpc_key,
        call_id,
        workspace,
        state: Mutex::new(RemoteKernelState {
            attached: 1,
            last_used: Instant::now(),
            cell_seq: 0,
            sequence_next: 1,
            execution_count: 0,
        }),
        run_lock: Mutex::new(()),
    }))
}

fn remote_kernel_alive(kernel: &Arc<RemoteKernel>) -> bool {
    let command = format!(
        "kill -0 {} 2>/dev/null && echo ALIVE",
        remote_shell_quote(&kernel.pid)
    );
    remote_sh(&kernel.backend, &command, Duration::from_secs(15))
        .map(|text| text.contains("ALIVE"))
        .unwrap_or(false)
}

struct RemoteKernelLease {
    key: RemoteKernelKey,
    kernel: Arc<RemoteKernel>,
}

impl Drop for RemoteKernelLease {
    fn drop(&mut self) {
        let orphaned = {
            let registry = remote_kernel_registry()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let registered = registry
                .entries
                .get(&self.key)
                .map(|entry| Arc::ptr_eq(entry, &self.kernel))
                .unwrap_or(false);
            let mut state = self
                .kernel
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let remaining = state.attached.saturating_sub(1);
            state.attached = remaining;
            state.last_used = Instant::now();
            !registered && remaining == 0
        };
        if orphaned {
            kill_remote_kernel(&self.kernel);
        }
    }
}

fn acquire_remote_kernel(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    backend: &Arc<dyn TerminalBackend>,
    reset: bool,
) -> Result<(RemoteKernelLease, bool, bool, Option<LostState>), ToolError> {
    let key = remote_kernel_key(config, context, backend);
    let idle = config.kernel_idle_timeout_effective();
    let max_live = config.max_session_kernels_effective();
    let now = Instant::now();
    let mut doomed: Vec<Arc<RemoteKernel>> = Vec::new();
    let mut state_reset = false;
    let mut reused = false;
    let mut chosen: Option<Arc<RemoteKernel>> = None;
    let mut lost_why: Option<LostState>;
    {
        let mut registry = remote_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let expired: Vec<RemoteKernelKey> = registry
            .entries
            .iter()
            .filter(|(_, kernel)| {
                let state = kernel
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.attached == 0 && now.duration_since(state.last_used) >= idle
            })
            .map(|(key, _)| key.clone())
            .collect();
        for expired_key in expired {
            if let Some(kernel) = registry.entries.remove(&expired_key) {
                registry.mark_lost(&expired_key, LostState::Idle);
                doomed.push(kernel);
            }
        }
        lost_why = registry.take_lost(&key);
        if reset {
            lost_why = None;
            if let Some(kernel) = registry.entries.remove(&key) {
                state_reset = true;
                let attached = kernel
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .attached;
                if attached == 0 {
                    doomed.push(kernel);
                }
            }
        } else if let Some(kernel) = registry.entries.get(&key) {
            let mut state = kernel
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.attached += 1;
            state.last_used = now;
            reused = true;
            // A marker only describes the kernel a NEW one replaces.
            lost_why = None;
            chosen = Some(Arc::clone(kernel));
        }
    }
    for kernel in doomed {
        kill_remote_kernel(&kernel);
    }
    if let Some(kernel) = chosen.as_ref() {
        if !remote_kernel_alive(kernel) {
            let mut state = kernel
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.attached = state.attached.saturating_sub(1);
            drop(state);
            discard_remote_kernel(&key, kernel, None);
            lost_why = Some(LostState::Gone);
            reused = false;
            chosen = None;
        }
    }
    if chosen.is_none() {
        let kernel = match spawn_remote_kernel(config, context, backend) {
            Ok(kernel) => kernel,
            Err(error) => {
                // Fail-open/error runs no kernel report; keep a pending loss
                // reason for the next call instead of dropping it.
                if let Some(why) = lost_why {
                    let mut registry = remote_kernel_registry()
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if !registry.entries.contains_key(&key) {
                        registry.mark_lost(&key, why);
                    }
                }
                return Err(error);
            }
        };
        let inserted = {
            let mut registry = remote_kernel_registry()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = registry.entries.get(&key) {
                let mut state = existing
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.attached += 1;
                state.last_used = Instant::now();
                reused = true;
                lost_why = None;
                let existing = Arc::clone(existing);
                drop(state);
                Some(existing)
            } else {
                registry.entries.insert(key.clone(), Arc::clone(&kernel));
                None
            }
        };
        if let Some(existing) = inserted {
            kill_remote_kernel(&kernel);
            chosen = Some(existing);
        } else {
            chosen = Some(kernel);
        }
    }
    let kernel = chosen.expect("remote kernel is selected above");
    let mut evicted: Vec<Arc<RemoteKernel>> = Vec::new();
    {
        let mut registry = remote_kernel_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if registry.entries.len() > max_live {
            let mut victims: Vec<RemoteKernelKey> = registry
                .entries
                .iter()
                .filter(|(entry_key, entry)| {
                    **entry_key != key && {
                        let state = entry
                            .state
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        state.attached == 0
                    }
                })
                .map(|(entry_key, _)| entry_key.clone())
                .collect();
            victims.sort_by_key(|entry_key| {
                registry
                    .entries
                    .get(entry_key)
                    .and_then(|entry| entry.state.lock().ok().map(|state| state.last_used))
                    .unwrap_or(now)
            });
            let over = registry.entries.len().saturating_sub(max_live);
            for victim_key in victims.into_iter().take(over) {
                if let Some(victim) = registry.entries.remove(&victim_key) {
                    registry.mark_lost(&victim_key, LostState::Evicted);
                    evicted.push(victim);
                }
            }
        }
    }
    for victim in evicted {
        kill_remote_kernel(&victim);
    }
    Ok((
        RemoteKernelLease {
            key,
            kernel: Arc::clone(&kernel),
        },
        reused,
        state_reset,
        lost_why,
    ))
}

struct RemoteRpcState<'a> {
    backend: &'a Arc<dyn TerminalBackend>,
    kernel_dir: &'a str,
    workspace: &'a str,
    key: &'a str,
    call_id: &'a str,
    sequence: RpcSequence,
    context: &'a ToolContext,
    calls: usize,
    max_calls: usize,
    bytes_written: u64,
    entries_created: u64,
    max_write_bytes: u64,
    max_write_files: u64,
    errors: Vec<Value>,
    log_entries: usize,
}

fn remote_resolve_path(workspace: &str, raw: &str, allow_root: bool) -> Result<String, String> {
    if raw.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if raw.contains('\0') {
        return Err("path must not contain NUL bytes".to_owned());
    }
    if raw.starts_with('~') {
        return Err("path does not expand '~'; use a path under the workspace".to_owned());
    }
    fn normalize(path: &Path) -> Result<PathBuf, String> {
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::RootDir => out.push("/"),
                Component::CurDir => {}
                Component::Normal(part) => out.push(part),
                Component::ParentDir => {
                    return Err("path must not contain '..'".to_owned());
                }
                Component::Prefix(_) => {
                    return Err("path has an unsupported prefix".to_owned());
                }
            }
        }
        if !out.is_absolute() {
            return Err("path is not absolute".to_owned());
        }
        Ok(out)
    }
    let base = normalize(Path::new(workspace))?;
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    let resolved = normalize(&candidate)?;
    if resolved != base && !resolved.starts_with(&base) {
        return Err("path resolves outside the remote workspace".to_owned());
    }
    if !allow_root && resolved == base {
        return Err("path does not name a file".to_owned());
    }
    Ok(resolved.to_string_lossy().into_owned())
}

impl<'a> RemoteRpcState<'a> {
    fn poll(&mut self) -> Result<(), ToolError> {
        let rpc_dir = format!("{}/rpc", self.kernel_dir);
        let listing = remote_sh(
            self.backend,
            &format!("ls -1 {} 2>/dev/null", remote_shell_quote(&rpc_dir)),
            Duration::from_secs(15),
        )
        .unwrap_or_default();
        let names: Vec<String> = listing
            .lines()
            .map(str::trim)
            .filter(|name| name.starts_with("req_") && name.ends_with(".json"))
            .map(str::to_owned)
            .collect();
        for name in names {
            let path = format!("{rpc_dir}/{name}");
            let outcome = match remote_run(
                self.backend,
                &format!("cat {} 2>/dev/null", remote_shell_quote(&path)),
                Duration::from_secs(15),
            ) {
                Ok(outcome) => outcome,
                Err(_) => continue,
            };
            if !outcome.succeeded() || outcome.stdout.trim().is_empty() {
                continue;
            }
            let _ = remote_run(
                self.backend,
                &format!("rm -f {}", remote_shell_quote(&path)),
                Duration::from_secs(10),
            );
            if outcome.stdout.len() > MAX_RPC_REQUEST_BYTES {
                continue;
            }
            let body = outcome.stdout.trim().to_owned();
            let Ok(envelope) = serde_json::from_str::<Value>(&body) else {
                continue;
            };
            let Some(sequence) = envelope.get("seq").and_then(Value::as_u64) else {
                continue;
            };
            if let Err(message) = self.sequence.check(sequence) {
                let _ = self.respond(sequence, rpc_error(&message, "invalid_arguments"));
                self.sequence.advance(sequence);
                continue;
            }
            let Some(body) = envelope.get("body").and_then(Value::as_str) else {
                let _ = self.respond(
                    sequence,
                    rpc_error(
                        "RPC request is missing its authenticated body",
                        "invalid_arguments",
                    ),
                );
                self.sequence.advance(sequence);
                continue;
            };
            let expected = request_auth(self.key, self.call_id, sequence, body);
            if !constant_time_eq(
                envelope.get("auth").and_then(Value::as_str).unwrap_or(""),
                &expected,
            ) {
                let _ = self.respond(
                    sequence,
                    rpc_error("unauthorized RPC request", "unauthorized"),
                );
                self.sequence.advance(sequence);
                continue;
            }
            let Ok(request) = serde_json::from_str::<Value>(body) else {
                let _ = self.respond(
                    sequence,
                    rpc_error("invalid authenticated RPC body JSON", "invalid_arguments"),
                );
                self.sequence.advance(sequence);
                continue;
            };
            if request.get("seq").and_then(Value::as_u64) != Some(sequence) {
                let _ = self.respond(
                    sequence,
                    rpc_error("RPC body sequence mismatch", "invalid_arguments"),
                );
                self.sequence.advance(sequence);
                continue;
            }
            let tool = request
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
            let Some(args) = args.as_object() else {
                let _ = self.respond(
                    sequence,
                    rpc_error("RPC tool arguments must be an object", "invalid_arguments"),
                );
                self.sequence.advance(sequence);
                continue;
            };
            let result = self.dispatch(&tool, args);
            self.record_result(&tool, &result);
            self.respond(sequence, result)?;
            self.sequence.advance(sequence);
        }
        Ok(())
    }

    fn respond(&self, sequence: u64, result: Value) -> Result<(), ToolError> {
        let mut envelope = json!({"result": result});
        let mut raw = serde_json::to_vec(&envelope).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not serialize a remote RPC response: {error}"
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
                    "execute_code could not serialize a capped remote RPC response: {error}"
                ))
            })?;
        }
        let path = format!("{}/rpc/res_{sequence:06}.json", self.kernel_dir);
        remote_write_bytes(self.backend, &path, &raw, true, 0o600)
    }

    fn dispatch(&mut self, tool: &str, args: &Map<String, Value>) -> Value {
        if tool == "web_search" || tool == "web_extract" {
            return rpc_error(
                "web tools are not available inside execute_code in this candidate: no web provider or external network credential is loaded",
                "not_implemented",
            );
        }
        if !EXECUTE_CODE_LOCAL_TOOLS.contains(&tool) {
            return rpc_error(
                &format!(
                    "tool '{tool}' is not available in execute_code. Available: {}",
                    EXECUTE_CODE_LOCAL_TOOLS.join(", ")
                ),
                "not_implemented",
            );
        }
        if self.calls >= self.max_calls {
            return rpc_error(
                &format!(
                    "Tool call limit reached ({}). No more tool calls allowed in this execution.",
                    self.max_calls
                ),
                "limit_reached",
            );
        }
        self.calls += 1;
        if tool == "terminal" {
            self.terminal(args)
        } else {
            self.write_file(args)
        }
    }

    fn terminal(&mut self, args: &Map<String, Value>) -> Value {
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
        let workdir = match args.get("workdir") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) if raw.is_empty() => {
                return rpc_error("terminal() workdir must not be empty", "invalid_arguments")
            }
            Some(Value::String(raw)) => {
                if !Path::new(raw).is_absolute() {
                    return rpc_error(
                        "terminal() workdir must be an absolute path inside the script directory",
                        "invalid_arguments",
                    );
                }
                match remote_resolve_path(self.workspace, raw, true) {
                    Ok(path) => Some(path),
                    Err(message) => return rpc_error(&message, "path_escape"),
                }
            }
            Some(_) => {
                return rpc_error(
                    "terminal() workdir must be a string path",
                    "invalid_arguments",
                )
            }
        };
        if let Some(message) = terminal_policy_rejection(
            command_text,
            Path::new(self.workspace),
            Path::new(self.kernel_dir),
        ) {
            return rpc_error(&message, "blocked");
        }
        let remaining = self
            .context
            .remaining()
            .saturating_sub(RESULT_MARGIN)
            .max(Duration::from_millis(1));
        let timeout = Duration::from_secs(requested_seconds).min(remaining);
        let command = match workdir {
            Some(dir) => format!("cd {} && {}", remote_shell_quote(&dir), command_text),
            None => command_text.to_owned(),
        };
        let spec = TerminalSpec::new(command)
            .with_timeout(timeout)
            .with_output_limit(MAX_EXECUTE_CODE_STDOUT_BYTES);
        let outcome = match self.backend.run(&spec) {
            Ok(outcome) => outcome,
            Err(error) => {
                return rpc_error(
                    &format!("terminal() remote backend failed: {error}"),
                    "handler_error",
                )
            }
        };
        let mut output = outcome.stdout.clone();
        if !outcome.stderr.is_empty() {
            if !output.is_empty() {
                output.push_str("\n--- stderr ---\n");
            }
            output.push_str(&outcome.stderr);
        }
        redact_in_place(&mut output, self.key);
        if outcome.timed_out {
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
                "exit_code": outcome.exit_code as i64,
                "timed_out": true,
                "error": message,
                "code": "timeout",
                "stdout_truncated": outcome.stdout_truncated,
                "stderr_truncated": outcome.stderr_truncated,
            });
        }
        json!({
            "output": output,
            "exit_code": outcome.exit_code as i64,
            "timed_out": false,
            "stdout_truncated": outcome.stdout_truncated,
            "stderr_truncated": outcome.stderr_truncated,
        })
    }

    fn write_file(&mut self, args: &Map<String, Value>) -> Value {
        for key in args.keys() {
            if !matches!(key.as_str(), "path" | "content") {
                return rpc_error(
                    "write_file() inside execute_code accepts only path and content",
                    "invalid_arguments",
                );
            }
        }
        let Some(raw) = args.get("path").and_then(Value::as_str) else {
            return rpc_error("write_file() requires a string path", "invalid_arguments");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return rpc_error(
                "write_file() requires a string content",
                "invalid_arguments",
            );
        };
        if content.contains('\0') {
            return rpc_error(
                "write_file() content contains NUL bytes and appears to be binary; refusing",
                "invalid_arguments",
            );
        }
        if content.len() > MAX_WRITE_BYTES {
            return rpc_error(
                &format!(
                    "write_file() content is {} bytes, exceeding the {MAX_WRITE_BYTES} byte write cap",
                    content.len()
                ),
                "argument_limit",
            );
        }
        let resolved = match remote_resolve_path(self.workspace, raw, false) {
            Ok(path) => path,
            Err(message) => return rpc_error(&message, "path_escape"),
        };
        let next_bytes = self.bytes_written.saturating_add(content.len() as u64);
        let next_entries = self.entries_created.saturating_add(1);
        if next_bytes > self.max_write_bytes {
            return rpc_error(
                &format!(
                    "execute_code workspace write quota exceeded: {} bytes requested, {} allowed",
                    next_bytes, self.max_write_bytes
                ),
                "limit_reached",
            );
        }
        if next_entries > self.max_write_files {
            return rpc_error(
                &format!(
                    "execute_code workspace entry quota exceeded: {} entries requested, {} allowed",
                    next_entries, self.max_write_files
                ),
                "limit_reached",
            );
        }
        if let Some(parent) = Path::new(&resolved).parent() {
            let parent = parent.to_string_lossy().into_owned();
            if let Err(error) = remote_checked(
                self.backend,
                &format!(
                    "mkdir -p {} && chmod 700 {}",
                    remote_shell_quote(&parent),
                    remote_shell_quote(&parent)
                ),
                Duration::from_secs(15),
            ) {
                return rpc_error(&error.message, "handler_error");
            }
        }
        if let Err(error) =
            remote_write_bytes(self.backend, &resolved, content.as_bytes(), true, 0o600)
        {
            return rpc_error(&error.message, "handler_error");
        }
        self.bytes_written = next_bytes;
        self.entries_created = next_entries;
        json!({
            "bytes_written": content.len(),
            "dirs_created": 0,
            "verified": true,
            "resolved_path": resolved,
            "files_modified": [resolved],
        })
    }

    fn record_result(&mut self, tool: &str, result: &Value) {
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
        self.errors.push(json!({
            "tool": tool,
            "error": truncate_chars(error, MAX_TOOL_ERROR_CHARS),
        }));
    }
}

enum RemoteCellOutcome {
    Reply {
        payload: Value,
        tool_calls_made: usize,
        tool_errors: Vec<Value>,
        bytes_written: u64,
        entries_created: u64,
    },
    Timeout,
    ProtocolError(String),
}

fn run_remote_kernel_cell(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    kernel: &Arc<RemoteKernel>,
    code: &str,
) -> Result<RemoteCellOutcome, ToolError> {
    let _run_guard = kernel
        .run_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (seq, sequence_next) = {
        let mut state = kernel
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.cell_seq += 1;
        (state.cell_seq, state.sequence_next)
    };
    let stem = format!("{seq:06}");
    let request_path = format!("{}/cells/cell_req_{stem}.json", kernel.kernel_dir);
    let response_path = format!("{}/cells/cell_res_{stem}.json", kernel.kernel_dir);
    let request = serde_json::to_vec(&json!({"id": stem, "code": code})).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not serialize remote cell request: {error}"
        ))
    })?;
    let rpc_dir = format!("{}/rpc", kernel.kernel_dir);
    let _ = remote_run(
        &kernel.backend,
        &format!(
            "rm -f {}/req_* {}/res_*",
            remote_shell_quote(&rpc_dir),
            remote_shell_quote(&rpc_dir)
        ),
        Duration::from_secs(10),
    );
    remote_write_bytes(&kernel.backend, &request_path, &request, true, 0o600)?;
    let remaining = context
        .remaining()
        .saturating_sub(RESULT_MARGIN)
        .max(Duration::from_millis(1));
    let deadline = Instant::now() + remaining;
    let (max_write_bytes, max_write_files) = config.write_quota();
    let mut sequence = RpcSequence::new();
    sequence.next = sequence_next;
    let mut rpc = RemoteRpcState {
        backend: &kernel.backend,
        kernel_dir: &kernel.kernel_dir,
        workspace: &kernel.workspace,
        key: &kernel.rpc_key,
        call_id: &kernel.call_id,
        sequence,
        context,
        calls: 0,
        max_calls: config.tool_call_budget(),
        bytes_written: 0,
        entries_created: 0,
        max_write_bytes,
        max_write_files,
        errors: Vec::new(),
        log_entries: 0,
    };
    loop {
        context.check()?;
        if let Err(error) = rpc.poll() {
            let next_sequence = rpc.sequence.next;
            {
                let mut state = kernel
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.sequence_next = next_sequence;
            }
            return Err(error);
        }
        let outcome = remote_run(
            &kernel.backend,
            &format!("cat {} 2>/dev/null", remote_shell_quote(&response_path)),
            Duration::from_secs(15),
        );
        if let Ok(outcome) = outcome {
            let body = outcome.stdout.trim();
            if !body.is_empty() {
                let next_sequence = rpc.sequence.next;
                {
                    let mut state = kernel
                        .state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    state.sequence_next = next_sequence;
                }
                let _ = remote_run(
                    &kernel.backend,
                    &format!("rm -f {}", remote_shell_quote(&response_path)),
                    Duration::from_secs(10),
                );
                match serde_json::from_str::<Value>(body) {
                    Ok(payload) => {
                        if let Some(count) = payload.get("execution_count").and_then(Value::as_u64)
                        {
                            let mut state = kernel
                                .state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            state.execution_count = count;
                        }
                        return Ok(RemoteCellOutcome::Reply {
                            payload,
                            tool_calls_made: rpc.calls,
                            tool_errors: rpc.errors,
                            bytes_written: rpc.bytes_written,
                            entries_created: rpc.entries_created,
                        });
                    }
                    Err(error) => {
                        return Ok(RemoteCellOutcome::ProtocolError(format!(
                            "invalid remote cell result JSON: {error}"
                        )))
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            let next_sequence = rpc.sequence.next;
            {
                let mut state = kernel
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.sequence_next = next_sequence;
            }
            return Ok(RemoteCellOutcome::Timeout);
        }
        thread::sleep(REMOTE_CELL_POLL_INTERVAL);
    }
}

fn execute_code_remote_kernel(
    config: &CodeExecutionConfig,
    context: &ToolContext,
    backend: &Arc<dyn TerminalBackend>,
    reset: bool,
    code: &str,
) -> Result<Value, ToolError> {
    let persistent = config.session_kernel;
    let started = Instant::now();
    let requested_timeout_seconds = round_seconds(context.remaining().min(EXECUTE_CODE_TIMEOUT));
    let mut lease: Option<RemoteKernelLease> = None;
    let mut reused = false;
    let mut state_reset = false;
    let mut lost_why: Option<LostState> = None;
    let kernel = if persistent {
        let (acquired, was_reused, was_reset, lost) =
            acquire_remote_kernel(config, context, backend, reset)?;
        reused = was_reused;
        state_reset = was_reset;
        lost_why = lost;
        let kernel = Arc::clone(&acquired.kernel);
        lease = Some(acquired);
        kernel
    } else {
        spawn_remote_kernel(config, context, backend)?
    };
    let outcome = match run_remote_kernel_cell(config, context, &kernel, code) {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Some(lease) = lease.take() {
                let discard_lost = if lost_why.is_some() || reused {
                    Some(lost_why.unwrap_or(LostState::Failed))
                } else {
                    None
                };
                discard_remote_kernel(&lease.key, &lease.kernel, discard_lost);
            } else {
                kill_remote_kernel(&kernel);
            }
            return Err(error);
        }
    };
    let duration_seconds = round_seconds(started.elapsed());
    let max_live = config.max_session_kernels_effective();
    let (max_write_bytes, max_write_files) = config.write_quota();
    let mut ended = false;
    let mut cell_lost = false;
    let mut discard = false;
    let mut cell_lost_note: Option<String> = None;
    let mut stale_warning: Option<String> = None;
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut stdout_bytes_captured = 0u64;
    let mut stdout_bytes_total = 0u64;
    let mut stdout_bytes_omitted = 0u64;
    let mut stderr_bytes_captured = 0u64;
    let mut stderr_bytes_total = 0u64;
    let mut stderr_bytes_omitted = 0u64;
    let mut stdout_clipped = false;
    let mut stderr_clipped = false;
    let mut spill_path: Option<String> = None;
    let (
        status,
        exit_code,
        error_message,
        output,
        tool_calls_made,
        tool_errors,
        bytes_written,
        entries_created,
        execution_count,
    ): (
        &str,
        i64,
        Option<String>,
        String,
        usize,
        Vec<Value>,
        u64,
        u64,
        u64,
    ) = match outcome {
        RemoteCellOutcome::Timeout => {
            let display = format_timeout_seconds(requested_timeout_seconds);
            let message = format!(
                "Cell timed out after {display}s; the remote session kernel was killed and its state was lost. The next call starts fresh."
            );
            cell_lost_note = Some(
                "Cell timed out; the remote session kernel was killed and its state was lost. The next call starts a fresh kernel."
                    .to_owned(),
            );
            ended = true;
            cell_lost = true;
            discard = true;
            (
                "timeout",
                -1,
                Some(message.clone()),
                format!("⏰ {message}"),
                0,
                Vec::new(),
                0,
                0,
                0,
            )
        }
        RemoteCellOutcome::ProtocolError(_detail) => {
            let message = "Remote kernel protocol failure; kernel killed, state lost.";
            cell_lost_note = Some(message.to_owned());
            ended = true;
            cell_lost = true;
            discard = true;
            ("error", -1, None, String::new(), 0, Vec::new(), 0, 0, 0)
        }
        RemoteCellOutcome::Reply {
            payload,
            tool_calls_made,
            tool_errors,
            bytes_written,
            entries_created,
        } => {
            let payload_status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let payload_stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            let payload_stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
            let traceback = payload
                .get("traceback")
                .and_then(Value::as_str)
                .unwrap_or("");
            let full_stdout = sanitize_output_text(payload_stdout);
            let full_stderr = sanitize_output_text(payload_stderr);
            let clean_traceback = sanitize_output_text(traceback);
            let full_stderr_with_trace = if clean_traceback.is_empty() {
                full_stderr
            } else {
                format!("{full_stderr}{clean_traceback}")
            };
            let mut stdout_capture = Capture::default();
            if !full_stdout.is_empty() {
                stdout_capture.push(
                    full_stdout.as_bytes(),
                    MAX_EXECUTE_CODE_STDOUT_BYTES,
                    STDOUT_HEAD_BYTES,
                );
            }
            let mut stderr_capture = Capture::default();
            if !full_stderr_with_trace.is_empty() {
                stderr_capture.push(
                    full_stderr_with_trace.as_bytes(),
                    MAX_EXECUTE_CODE_STDERR_BYTES,
                    STDERR_HEAD_BYTES,
                );
            }
            let stdout_rendered =
                render_capture(&stdout_capture, MAX_EXECUTE_CODE_STDOUT_BYTES, "STDOUT");
            let stderr_rendered =
                render_capture(&stderr_capture, MAX_EXECUTE_CODE_STDERR_BYTES, "STDERR");
            stdout_truncated = stdout_rendered.truncated;
            stderr_truncated = stderr_rendered.truncated;
            stdout_bytes_captured = stdout_rendered.captured;
            stdout_bytes_total = stdout_rendered.total;
            stdout_bytes_omitted = stdout_rendered.omitted;
            stderr_bytes_captured = stderr_rendered.captured;
            stderr_bytes_total = stderr_rendered.total;
            stderr_bytes_omitted = stderr_rendered.omitted;
            stdout_clipped = payload
                .get("stdout_clipped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            stderr_clipped = payload
                .get("stderr_clipped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if stdout_truncated {
                spill_path = spill_full_stdout(&full_stdout, &kernel.rpc_key);
            }
            let mut output = stdout_rendered.text.clone();
            if !stderr_rendered.text.is_empty() {
                output.push_str("\n--- stderr ---\n");
                output.push_str(&stderr_rendered.text);
            }
            let traceback_line = clean_traceback
                .trim()
                .rsplit('\n')
                .next()
                .filter(|line| !line.is_empty())
                .map(str::to_owned);
            let (status, exit_code, error_message) = match payload_status {
                "error" => ("error", 1, traceback_line),
                "exit" => {
                    ended = true;
                    discard = true;
                    ("success", 0, None)
                }
                "ok" => ("success", 0, None),
                _ => ("error", 1, None),
            };
            let execution_count = match payload.get("execution_count") {
                None | Some(Value::Null) => 0,
                Some(Value::Number(number)) => number
                    .as_u64()
                    .or_else(|| {
                        number
                            .as_i64()
                            .filter(|value| *value >= 0)
                            .map(|value| value as u64)
                    })
                    .unwrap_or(0),
                Some(Value::String(text)) => text.trim().parse::<u64>().unwrap_or(0),
                _ => 0,
            };
            stale_warning = stale_modules_warning(&payload);
            (
                status,
                exit_code,
                error_message,
                output,
                tool_calls_made,
                tool_errors,
                bytes_written,
                entries_created,
                execution_count,
            )
        }
    };
    if discard {
        if let Some(lease) = lease.take() {
            discard_remote_kernel(&lease.key, &lease.kernel, None);
        } else {
            kill_remote_kernel(&kernel);
        }
    } else if !persistent {
        kill_remote_kernel(&kernel);
    }
    drop(lease);
    let state_lost = lost_why.is_some() || cell_lost;
    let mut result = json!({
        "status": status,
        "output": output,
        "exit_code": exit_code,
        "tool_calls_made": tool_calls_made,
        "duration_seconds": duration_seconds,
        "stdout_truncated": stdout_truncated,
        "stdout_clipped": stdout_clipped,
        "stdout_bytes_captured": stdout_bytes_captured,
        "stdout_bytes_total": stdout_bytes_total,
        "stdout_bytes_omitted": stdout_bytes_omitted,
        "stderr_truncated": stderr_truncated,
        "stderr_clipped": stderr_clipped,
        "stderr_bytes_captured": stderr_bytes_captured,
        "stderr_bytes_total": stderr_bytes_total,
        "stderr_bytes_omitted": stderr_bytes_omitted,
        "cwd": kernel.workspace.clone(),
        "cwd_source": "remote_backend",
        "kernel": {
            "persistent": persistent,
            "reused": reused,
            "mode": if persistent { "session" } else { "remote-per-call" },
            "remote": true,
            "backend": kernel.kind.as_str(),
            "state_reset": state_reset,
            "state_lost": state_lost,
            "reset_requested": reset,
            "execution_count": execution_count,
            "ended": ended,
            "note": if persistent {
                "one detached remote kernel per owner; cells share interpreter state and the authenticated file RPC, and each cell gets a fresh tool budget"
            } else {
                "fresh detached remote kernel per call; state does not persist between calls"
            }
        },
        "workspace_limits": {
            "max_new_bytes": max_write_bytes,
            "max_new_entries": max_write_files,
            "bytes_written": bytes_written,
            "entries_created": entries_created,
            "max_kernels": max_live,
        },
        "rpc_queue": {
            "max_entries": MAX_RPC_QUEUE_ENTRIES,
            "max_bytes": MAX_RPC_QUEUE_BYTES,
            "max_request_bytes": MAX_RPC_REQUEST_BYTES,
        },
        "file_rpc": {
            "surface": EXECUTE_CODE_LOCAL_TOOLS,
            "transport": "remote-file-rpc",
        }
    });
    if let Some(note) = cell_lost_note {
        result["kernel"]["note"] = json!(note);
    } else if let Some(why) = lost_why {
        result["kernel"]["note"] = json!(why.note());
    }
    if let Some(message) = error_message {
        result["error"] = json!(message);
    }
    if !tool_errors.is_empty() {
        result["tool_errors"] = json!(tool_errors);
    }
    if let Some(path) = &spill_path {
        result["stdout_spill_path"] = json!(path);
    }
    if let Some(stale) = &stale_warning {
        result["kernel"]["warning"] = json!(stale);
    }
    let spill_warning = if stdout_truncated {
        Some(stdout_spill_warning(spill_path.as_deref()))
    } else {
        None
    };
    if let Some(warning) = merge_warning(spill_warning.as_deref(), stale_warning) {
        result["warning"] = json!(warning);
    }
    redact_json_value(&mut result, &kernel.rpc_key);
    Ok(result)
}

// ── Sandbox backend and mounts ──────────────────────────────────────────────

#[derive(Clone, Debug)]
struct SandboxBackend {
    /// Canonical path used only for diagnostics and mount decisions.
    bwrap: PathBuf,
    /// The verified inode. The pathname is never executed again: every spawn
    /// uses `/proc/self/fd/<fd>`, which the kernel resolves to this inode.
    bwrap_file: Arc<File>,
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
            let pinned = pin_sandbox_binary(&path, explicit)?;
            let digest = sha256_reader(&pinned.file, &pinned.path, "sandbox binary")?;
            let backend = Self {
                bwrap: pinned.path,
                bwrap_file: pinned.file,
                version: String::new(),
                digest,
            };
            backend
                .clone()
                .verify_identity(context)
                .map(|version| Self { version, ..backend })
        }
    }

    fn exec_path(&self) -> String {
        pinned_exec_path(&self.bwrap_file)
    }

    /// Identity checks beyond the basename: version shape, required option
    /// surface, and refusal of an unknown option. `/bin/true`-style shims exit
    /// zero for all of these arguments and fail here; a shim that forges the
    /// text still has to pass the behavioral sentinel probe.
    #[cfg(target_os = "linux")]
    fn verify_identity(&self, context: &ToolContext) -> Result<String, ToolError> {
        let (version_status, version_stdout, version_stderr) = run_capture_with_fds(
            self.plain_command(["--version"]),
            &[self.bwrap_file.as_ref()],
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

        let (help_status, help_stdout, help_stderr) = run_capture_with_fds(
            self.plain_command(["--help"]),
            &[self.bwrap_file.as_ref()],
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

        let (bogus_status, bogus_stdout, bogus_stderr) = run_capture_with_fds(
            self.plain_command(["--hermes-execute-code-unsupported-option"]),
            &[self.bwrap_file.as_ref()],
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
        let mut command = Command::new(self.exec_path());
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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

/// A verified executable inode. `file` is opened once and every execution
/// goes through `/proc/self/fd/<fd>`, so replacing the pathname after
/// verification cannot substitute a different program.
struct PinnedExecutable {
    path: PathBuf,
    file: Arc<File>,
}

fn pinned_exec_path(file: &File) -> String {
    #[cfg(unix)]
    {
        format!("/proc/self/fd/{}", file.as_raw_fd())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        String::new()
    }
}

fn open_pinned_executable(path: &Path, label: &str) -> Result<PinnedExecutable, ToolError> {
    if !path.is_absolute() {
        return Err(ToolError::handler(format!(
            "execute_code {label} '{}' must be an absolute path",
            path.display()
        )));
    }
    let before = fs::metadata(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code {label} '{}' is unavailable: {error}",
            path.display()
        ))
    })?;
    let canonical = fs::canonicalize(path).map_err(|error| {
        ToolError::handler(format!(
            "execute_code {label} '{}' is unavailable: {error}",
            path.display()
        ))
    })?;
    #[cfg(target_os = "linux")]
    let fd = {
        let parent = canonical.parent().ok_or_else(|| {
            ToolError::handler(format!(
                "execute_code {label} '{}' has no parent directory",
                canonical.display()
            ))
        })?;
        let name = canonical.file_name().ok_or_else(|| {
            ToolError::handler(format!(
                "execute_code {label} '{}' has no file name",
                canonical.display()
            ))
        })?;
        let parent_fd = open_directory_no_symlinks(parent, OFlags::PATH)?;
        rfs::openat(
            &parent_fd,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code {label} '{}' is unavailable: {error}",
                canonical.display()
            ))
        })?
    };
    #[cfg(not(target_os = "linux"))]
    let fd = File::open(&canonical).map_err(|error| {
        ToolError::handler(format!(
            "execute_code {label} '{}' is unavailable: {error}",
            canonical.display()
        ))
    })?;
    let file = Arc::new(File::from(fd));
    let metadata = file.metadata().map_err(|error| {
        ToolError::handler(format!(
            "execute_code {label} '{}' is unavailable: {error}",
            canonical.display()
        ))
    })?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != metadata.dev() || before.ino() != metadata.ino() {
            return Err(ToolError::handler(format!(
                "execute_code {label} '{}' changed during descriptor acquisition",
                path.display()
            )));
        }
    }
    if !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "execute_code {label} '{}' is not a regular file",
            canonical.display()
        )));
    }
    Ok(PinnedExecutable {
        path: canonical,
        file,
    })
}

fn pin_sandbox_binary(path: &Path, explicit: bool) -> Result<PinnedExecutable, ToolError> {
    let pinned = open_pinned_executable(path, "sandbox binary")?;
    let canonical = &pinned.path;
    let metadata = pinned.file.metadata().map_err(|error| {
        ToolError::handler(format!(
            "execute_code sandbox binary '{}' is unavailable: {error}",
            canonical.display()
        ))
    })?;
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
    Ok(pinned)
}

fn sha256_reader(file: &File, path: &Path, label: &str) -> Result<String, ToolError> {
    let mut reader = file;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not hash {label} '{}': {error}",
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
    require_no_denied_components(root, "to mount read-only")?;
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

/// Credential, configuration, and runtime component names that are never
/// accepted anywhere in a trusted workspace root, a configured cwd, a private
/// root, or a write_file path. Matching is component-wise after
/// canonicalization, so a directory that merely contains the word (for example
/// `project-ssh-docs`) is not rejected.
const DENIED_PATH_COMPONENTS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".config",
    ".password-store",
    ".pki",
    ".netrc",
];

fn denied_component(path: &Path) -> Option<String> {
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if DENIED_PATH_COMPONENTS.contains(&lower.as_str()) || lower.ends_with(".sock") {
            return Some(lower);
        }
    }
    None
}

fn require_no_denied_components(path: &Path, what: &str) -> Result<(), ToolError> {
    if let Some(component) = denied_component(path) {
        return Err(ToolError::handler(format!(
            "execute_code refuses {what} '{}': component '{component}' is a credential, socket, or runtime path",
            path.display()
        )));
    }
    Ok(())
}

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
    if canonical != root {
        return Err(ToolError::handler(format!(
            "execute_code refuses workspace root '{}': every path component must be symlink-free",
            root.display()
        )));
    }
    if canonical == Path::new("/") {
        return Err(ToolError::handler(
            "execute_code refuses the host root as a workspace root",
        ));
    }
    require_no_denied_components(&canonical, "workspace root")?;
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

/// Validate the base under which the per-call private directory is created.
/// This base is not itself a sandbox mount, but a symlinked, world-writable,
/// credential, home, device, socket, or broad system/runtime base would let a
/// hostile host actor redirect or expose the private tree, so it gets the same
/// ownership/mode/component checks as a trusted workspace root. Exact host
/// temporary directories (`/tmp`, `/var/tmp`, `$TMPDIR`) are allowed as bases;
/// the 0700 random child is the isolation unit.
#[cfg(unix)]
fn validate_private_root(root: &Path) -> Result<PathBuf, ToolError> {
    use std::os::unix::fs::MetadataExt;

    if !root.is_absolute() || root == Path::new("/") {
        return Err(ToolError::handler(format!(
            "execute_code private temp root '{}' must be an absolute non-root directory",
            root.display()
        )));
    }
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(ToolError::handler(format!(
            "execute_code private temp root '{}' contains relative components",
            root.display()
        )));
    }
    let metadata = fs::symlink_metadata(root).map_err(|error| {
        ToolError::handler(format!(
            "execute_code cannot use private temp root '{}': {error}",
            root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ToolError::handler(format!(
            "execute_code private temp root '{}' must be a real directory, not a symlink or special file",
            root.display()
        )));
    }
    let canonical = fs::canonicalize(root).map_err(|error| {
        ToolError::handler(format!(
            "execute_code cannot canonicalize private temp root '{}': {error}",
            root.display()
        ))
    })?;
    if canonical != root {
        return Err(ToolError::handler(format!(
            "execute_code refuses private temp root '{}': every path component must be symlink-free",
            root.display()
        )));
    }
    if canonical == Path::new("/") {
        return Err(ToolError::handler(
            "execute_code refuses the host root as its private temp root",
        ));
    }
    require_no_denied_components(&canonical, "private temp root")?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ToolError::handler(format!(
            "execute_code cannot inspect private temp root '{}': {error}",
            canonical.display()
        ))
    })?;
    #[cfg(target_os = "linux")]
    let effective = rustix::process::geteuid().as_raw();
    #[cfg(not(target_os = "linux"))]
    let effective = metadata.uid();
    if metadata.uid() != effective && metadata.uid() != 0 {
        return Err(ToolError::handler(format!(
            "execute_code refuses private temp root '{}' owned by uid {} (effective uid is {effective})",
            canonical.display(),
            metadata.uid()
        )));
    }
    let is_temp_root = canonical_temp_dirs().iter().any(|temp| temp == &canonical);
    if !is_temp_root {
        for denied in DENIED_WORKSPACE_ROOTS {
            if canonical == Path::new(denied) {
                return Err(ToolError::handler(format!(
                    "execute_code refuses broad system/runtime directory '{}' as its private temp root",
                    canonical.display()
                )));
            }
        }
        for denied in DENIED_WORKSPACE_PREFIXES {
            if *denied == "/var"
                && canonical.starts_with("/var/tmp")
                && is_private_temp_root(&canonical)
            {
                continue;
            }
            if canonical.starts_with(denied) {
                return Err(ToolError::handler(format!(
                    "execute_code refuses private temp root '{}' inside a host system/runtime tree",
                    canonical.display()
                )));
            }
        }
        if let Some(home) = home_directory() {
            if canonical == home || home.starts_with(&canonical) {
                return Err(ToolError::handler(format!(
                    "execute_code refuses private temp root '{}' because it is or contains the host home directory",
                    canonical.display()
                )));
            }
        }
    }
    if !is_temp_root && metadata.mode() & 0o077 != 0 {
        return Err(ToolError::handler(format!(
            "execute_code private temp root '{}' must be mode 0700 and not group/other-accessible",
            canonical.display()
        )));
    }
    Ok(canonical)
}

#[cfg(not(unix))]
fn validate_private_root(_root: &Path) -> Result<PathBuf, ToolError> {
    Err(ToolError::handler(
        "execute_code private temp roots require the Linux bubblewrap backend",
    ))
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
    require_no_denied_components(path, "workspace")?;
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

/// A verified interpreter inode. As with bubblewrap, the canonical path is
/// retained for mount selection and diagnostics, while every execution uses
/// `/proc/self/fd/<fd>` so replacing the pathname after validation cannot
/// substitute a different interpreter.
#[derive(Clone, Debug)]
struct Interpreter {
    path: PathBuf,
    file: Arc<File>,
}

impl Interpreter {
    fn exec_path(&self) -> String {
        pinned_exec_path(&self.file)
    }
}

/// Resolve an interpreter candidate, pin it, and prove the complete behavioral
/// isolation sentinel before any user code or configurable interpreter code
/// runs. For an implicit PATH candidate that is not a usable Python, the next
/// candidate is tried; an explicit operator path fails immediately.
fn resolve_interpreter_and_verify(
    config: &CodeExecutionConfig,
    sandbox: &Sandbox,
    workspace: &Workspace,
    context: &ToolContext,
) -> Result<Interpreter, ToolError> {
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
        let interpreter = match pin_interpreter(&candidate) {
            Ok(interpreter) => interpreter,
            Err(error) if explicit => return Err(error),
            Err(_) => continue,
        };
        match verify_sandbox_isolation(sandbox, workspace, &interpreter, context) {
            Ok(()) => return Ok(interpreter),
            Err(error) if explicit => return Err(error),
            Err(error) => last_detail = error.message,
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

fn pin_interpreter(path: &Path) -> Result<Interpreter, ToolError> {
    let pinned = open_pinned_executable(path, "interpreter")?;
    let metadata = pinned.file.metadata().map_err(|error| {
        ToolError::handler(format!(
            "execute_code interpreter '{}' is unavailable: {error}",
            pinned.path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "execute_code interpreter '{}' is not a regular file",
            pinned.path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ToolError::handler(format!(
                "execute_code interpreter '{}' is not executable",
                pinned.path.display()
            )));
        }
    }
    Ok(Interpreter {
        path: pinned.path,
        file: pinned.file,
    })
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

/// Prove the configured executable is behaviorally bubblewrap: the sentinel
/// script runs only inside the mounted sandbox, sees no host sentinel/socket,
/// cannot reach a host loopback listener, has its own PID namespace, sees the
/// declared workspace/runtime mounts as read-only, and sees the private home,
/// `/tmp`, and the RPC request directory as writable (responses read-only). A shim that exits zero
/// without applying the mounts never produces the success token. The script
/// also requires Python 3.8+, so this is the first configurable-interpreter
/// code executed and user code only starts after it succeeds.
fn verify_sandbox_isolation(
    sandbox: &Sandbox,
    workspace: &Workspace,
    interpreter: &Interpreter,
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
        let temp = validate_private_root(&std::env::temp_dir())?;
        let (probe_base, probe_name, probe_parent, probe_dir) =
            create_random_private_dir_with_fd(&temp, "hermes-execute-code-probe")?;
        let _cleanup = ProbeCleanup {
            parent: probe_parent,
            name: probe_name,
            directory: probe_dir,
        };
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
        let mut bound_fds = vec![
            sandbox.root_fd.as_raw_fd() as u32,
            sandbox.requests_dir.as_raw_fd() as u32,
            sandbox.responses_dir.as_raw_fd() as u32,
        ];
        if workspace.path != sandbox.root {
            bound_fds.push(workspace.fd.as_raw_fd() as u32);
        }
        let script = isolation_probe_script(
            IsolationProbePaths {
                outside_file: &outside_file,
                outside_socket: &outside_socket,
                workspace: &workspace.path,
                home: &sandbox.home,
                requests: &sandbox.requests,
                responses: &sandbox.responses,
                host_home: &host_home,
                bound_fds: &bound_fds,
            },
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
            &sandbox.spawn_fds(workspace, interpreter),
            context,
            window,
            "sandbox isolation sentinel probe",
        )?;
        let _ = fs::remove_file(&script_path);
        let stdout_text = String::from_utf8_lossy(&stdout_capture.bytes()).into_owned();
        let stderr_text = String::from_utf8_lossy(&stderr_capture.bytes()).into_owned();
        if stdout_text.contains("HERMES_SANDBOX_OLD") {
            return Err(ToolError::handler(
                "execute_code interpreter is older than Python 3.8 inside the sandbox",
            ));
        }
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

#[cfg(target_os = "linux")]
struct ProbeCleanup {
    parent: std::fs::File,
    name: OsString,
    directory: std::fs::File,
}

#[cfg(target_os = "linux")]
impl Drop for ProbeCleanup {
    fn drop(&mut self) {
        cleanup_private_tree(&self.directory);
        let same_directory = self
            .directory
            .metadata()
            .ok()
            .and_then(|metadata| {
                use std::os::unix::fs::MetadataExt;
                rfs::statat(&self.parent, &self.name, AtFlags::SYMLINK_NOFOLLOW)
                    .ok()
                    .map(|stat| stat.st_dev == metadata.dev() && stat.st_ino == metadata.ino())
            })
            .unwrap_or(false);
        if same_directory {
            let _ = rfs::unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR);
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct ProbeCleanup(PathBuf);

#[cfg(not(target_os = "linux"))]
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
struct IsolationProbePaths<'a> {
    outside_file: &'a Path,
    outside_socket: &'a Path,
    workspace: &'a Path,
    home: &'a Path,
    requests: &'a Path,
    responses: &'a Path,
    host_home: &'a Path,
    bound_fds: &'a [u32],
}

#[cfg(target_os = "linux")]
fn isolation_probe_script(paths: IsolationProbePaths<'_>, parent_pid: u32, port: u16) -> String {
    let IsolationProbePaths {
        outside_file,
        outside_socket,
        workspace,
        home,
        requests,
        responses,
        host_home,
        bound_fds,
    } = paths;
    let outside_file = serde_json::to_string(&outside_file.to_string_lossy()).unwrap_or_default();
    let outside_socket =
        serde_json::to_string(&outside_socket.to_string_lossy()).unwrap_or_default();
    let workspace = serde_json::to_string(&workspace.to_string_lossy()).unwrap_or_default();
    let home = serde_json::to_string(&home.to_string_lossy()).unwrap_or_default();
    let requests = serde_json::to_string(&requests.to_string_lossy()).unwrap_or_default();
    let responses = serde_json::to_string(&responses.to_string_lossy()).unwrap_or_default();
    let host_home = serde_json::to_string(&host_home.to_string_lossy()).unwrap_or_default();
    let bound_fds = serde_json::to_string(bound_fds).unwrap_or_else(|_| "[]".to_owned());
    format!(
        r#"import os, socket, sys
outside_file = {outside_file}
outside_socket = {outside_socket}
workspace = {workspace}
home = {home}
requests = {requests}
responses = {responses}
host_home = {host_home}
bound_fds = {bound_fds}
parent_pid = {parent_pid}
port = {port}
failures = []

if sys.version_info < (3, 8):
    print("HERMES_SANDBOX_OLD")
    sys.exit(1)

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
        with open(os.path.join(path, ".hermes-probe-write"), "w", encoding="utf-8") as handle:
            handle.write("probe")
        os.unlink(os.path.join(path, ".hermes-probe-write"))
        return True
    except OSError:
        return False

check("cwd", os.path.realpath(os.getcwd()) == os.path.realpath(workspace))
check("workspace_read_only", not writable(workspace))
check("home_writable", writable(os.environ.get("HOME") or home))
check("tmpdir_writable", writable(os.environ.get("TMPDIR") or home))
check("requests_writable", writable(requests))
check("responses_read_only", not writable(responses))
check("var_tmp_writable", writable("/tmp"))
check("host_file_hidden", hidden(outside_file))
check("host_socket_hidden", hidden(outside_socket))
check("etc_passwd_hidden", hidden("/etc/passwd"))
check("etc_shadow_hidden", hidden("/etc/shadow"))
check("root_hidden", hidden("/root"))
check("host_home_hidden", hidden(os.path.join(host_home, ".bashrc")) if host_home else True)
check("dev_mem_hidden", hidden("/dev/mem"))
check("sys_kernel_hidden", hidden("/sys/kernel"))
check("usr_read_only", not writable("/usr"))
for fd in bound_fds:
    check("bind_fd_closed_%d" % fd, not os.path.lexists("/proc/self/fd/%d" % fd))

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
#[cfg(target_os = "linux")]
fn open_directory_no_symlinks(path: &Path, flags: OFlags) -> Result<std::fs::File, ToolError> {
    if !path.is_absolute() {
        return Err(ToolError::handler(format!(
            "execute_code directory '{}' must be absolute",
            path.display()
        )));
    }
    let mut current = std::fs::File::from(
        rfs::open(
            Path::new("/"),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not open the filesystem root safely: {error}"
            ))
        })?,
    );
    for component in path.components() {
        let Component::Normal(name) = component else {
            if matches!(component, Component::RootDir) {
                continue;
            }
            return Err(ToolError::handler(format!(
                "execute_code directory '{}' contains a relative component",
                path.display()
            )));
        };
        let fd = rfs::openat(
            &current,
            name,
            flags | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not open directory '{}' without following symlinks: {error}",
                path.display()
            ))
        })?;
        current = std::fs::File::from(fd);
    }
    if !current
        .metadata()
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not inspect directory '{}': {error}",
                path.display()
            ))
        })?
        .is_dir()
    {
        return Err(ToolError::handler(format!(
            "execute_code path '{}' is not a directory",
            path.display()
        )));
    }
    Ok(current)
}

#[cfg(target_os = "linux")]
fn same_directory_identity(expected: &std::fs::Metadata, actual: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    expected.dev() == actual.dev() && expected.ino() == actual.ino()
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
            let file = open_directory_no_symlinks(path, OFlags::PATH)?;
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
        let expected_root = fs::metadata(root).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not inspect trusted workspace root '{}': {error}",
                root.display()
            ))
        })?;
        let root_fd = open_directory_no_symlinks(root, OFlags::PATH)?;
        let actual_root = root_fd.metadata().map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not inspect trusted workspace root '{}': {error}",
                root.display()
            ))
        })?;
        if !same_directory_identity(&expected_root, &actual_root) {
            return Err(ToolError::handler(
                "execute_code trusted workspace root changed during descriptor acquisition",
            ));
        }
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err(ToolError::handler(format!(
                "execute_code refuses workspace '{}': relative components are not allowed",
                path.display()
            )));
        }
        let fd = rfs::openat2(
            &root_fd,
            relative,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            rfs::ResolveFlags::NO_SYMLINKS
                | rfs::ResolveFlags::NO_MAGICLINKS
                | rfs::ResolveFlags::BENEATH,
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

    /// Duplicate the already-open root descriptor. Used when the requested
    /// workdir is exactly the workspace root, so no host path is re-resolved.
    fn duplicate(&self) -> Result<Self, ToolError> {
        #[cfg(target_os = "linux")]
        {
            let fd = rustix::io::dup(&self.fd).map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not duplicate its workspace descriptor: {error}"
                ))
            })?;
            Ok(Self {
                path: self.path.clone(),
                fd: File::from(fd),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ToolError::handler(
                "execute_code workspace descriptors require the Linux bubblewrap backend",
            ))
        }
    }

    /// Open a strict descendant relative to the already-open workspace
    /// descriptor with `openat2(NO_SYMLINKS|NO_MAGICLINKS)`. The path string is
    /// used only to compute the relative components; the actual resolution is
    /// anchored at the pinned directory fd.
    fn descend(&self, path: &Path) -> Result<Self, ToolError> {
        let relative = path.strip_prefix(&self.path).map_err(|_| {
            ToolError::handler(format!(
                "execute_code refuses workdir '{}' outside the script directory '{}'",
                path.display(),
                self.path.display()
            ))
        })?;
        if relative.as_os_str().is_empty() {
            return self.duplicate();
        }
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err(ToolError::handler(format!(
                "execute_code refuses workdir '{}': relative, '.', and '..' components are not allowed",
                path.display()
            )));
        }
        #[cfg(target_os = "linux")]
        {
            let fd = rfs::openat2(
                &self.fd,
                relative,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                rfs::ResolveFlags::NO_SYMLINKS
                    | rfs::ResolveFlags::NO_MAGICLINKS
                    | rfs::ResolveFlags::BENEATH,
            )
            .map_err(|error| {
                ToolError::handler(format!(
                    "execute_code refused workdir '{}': openat2 with NO_SYMLINKS relative to the workspace descriptor failed: {error}",
                    path.display()
                ))
            })?;
            let file = File::from(fd);
            let metadata = file.metadata().map_err(|error| {
                ToolError::handler(format!(
                    "execute_code could not inspect workdir '{}': {error}",
                    path.display()
                ))
            })?;
            if !metadata.is_dir() {
                return Err(ToolError::handler(format!(
                    "execute_code workdir '{}' is not a directory",
                    path.display()
                )));
            }
            Ok(Self {
                path: path.to_path_buf(),
                fd: file,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = relative;
            Err(ToolError::handler(
                "execute_code workspace descriptors require the Linux bubblewrap backend",
            ))
        }
    }
}

struct Sandbox {
    root: PathBuf,
    requests: PathBuf,
    responses: PathBuf,
    home: PathBuf,
    script: PathBuf,
    kernel_script: PathBuf,
    scratch_bytes: u64,
    key: String,
    call_id: String,
    sentinel: String,
    backend: SandboxBackend,
    #[cfg(target_os = "linux")]
    root_fd: std::fs::File,
    #[cfg(target_os = "linux")]
    requests_dir: std::fs::File,
    #[cfg(target_os = "linux")]
    root_parent: std::fs::File,
    #[cfg(target_os = "linux")]
    root_name: OsString,
    #[cfg(target_os = "linux")]
    responses_dir: std::fs::File,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            cleanup_private_tree(&self.root_fd);
            let same_root = self
                .root_fd
                .metadata()
                .ok()
                .and_then(|metadata| {
                    use std::os::unix::fs::MetadataExt;
                    rfs::statat(
                        &self.root_parent,
                        &self.root_name,
                        AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .ok()
                    .map(|stat| stat.st_dev == metadata.dev() && stat.st_ino == metadata.ino())
                })
                .unwrap_or(false);
            if same_root {
                let _ = rfs::unlinkat(&self.root_parent, &self.root_name, AtFlags::REMOVEDIR);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

impl Sandbox {
    fn create(
        config: &CodeExecutionConfig,
        backend: &SandboxBackend,
        code: &str,
    ) -> Result<Self, ToolError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, backend, code);
            return Err(ToolError::handler(
                "execute_code private sandboxes require the Linux bubblewrap backend",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let base = config
                .private_root
                .clone()
                .unwrap_or_else(std::env::temp_dir);
            let base = validate_private_root(&base)?;
            let (root, root_name, parent_fd, directory_fd) =
                create_random_private_dir_with_fd(&base, "hermes-execute-code")?;
            let mut directory_fd = Some(directory_fd);
            let mut parent_fd = Some(parent_fd);
            let created = (|| -> Result<Sandbox, ToolError> {
                let directory = directory_fd
                    .as_ref()
                    .expect("private directory descriptor is present");
                ensure_private_directory(directory, "sandbox root")?;
                let (rpc, rpc_fd) = create_private_subdir_at(directory, &root, "rpc")?;
                let (requests, _) = create_private_subdir_at(&rpc_fd, &rpc, "requests")?;
                let (responses, _) = create_private_subdir_at(&rpc_fd, &rpc, "responses")?;
                let (home, _) = create_private_subdir_at(directory, &root, "home")?;
                let script = root.join("script.py");
                let kernel_script = root.join("kernel.py");
                write_private_file_at(directory, "script.py", code.as_bytes())?;
                write_private_file_at(
                    directory,
                    "kernel.py",
                    b"import hermes_tools\nhermes_tools._hermes_session_loop()\n",
                )?;
                write_private_file_at(directory, "hermes_tools.py", EXECUTE_CODE_STUB.as_bytes())?;
                let requests_dir = open_rpc_dir_at(&rpc_fd, "requests")?;
                let responses_dir = open_rpc_dir_at(&rpc_fd, "responses")?;
                Ok(Sandbox {
                    root: root.clone(),
                    requests,
                    responses,
                    home,
                    script,
                    kernel_script,
                    scratch_bytes: config.write_quota().0.max(1),
                    key: random_hex(32),
                    call_id: random_hex(16),
                    sentinel: format!("@@HERMES-KERNEL-{}@@", random_hex(16)),
                    backend: backend.clone(),
                    root_fd: directory_fd
                        .take()
                        .expect("private directory descriptor is present"),
                    requests_dir,
                    responses_dir,
                    root_parent: parent_fd
                        .take()
                        .expect("private parent descriptor is present"),
                    root_name: root_name.clone(),
                })
            })();
            match created {
                Ok(sandbox) => Ok(sandbox),
                Err(error) => {
                    if let Some(directory) = directory_fd.as_ref() {
                        cleanup_private_tree(directory);
                    }
                    if let Some(parent) = parent_fd.as_ref() {
                        let _ = rfs::unlinkat(parent, &root_name, AtFlags::REMOVEDIR);
                    }
                    Err(error)
                }
            }
        }
    }

    fn rpc_config_line(&self) -> String {
        let config = json!({
            "key": self.key,
            "call": self.call_id,
            "requests": self.requests.to_string_lossy(),
            "sentinel": self.sentinel,
            "responses": self.responses.to_string_lossy(),
            "timeout": EXECUTE_CODE_TIMEOUT.as_secs(),
        });
        let mut line = serde_json::to_string(&config)
            .unwrap_or_else(|_| String::from("{\"error\":\"rpc config\"}"));
        line.push('\n');
        line
    }

    #[cfg(target_os = "linux")]
    fn spawn_fds<'a>(
        &'a self,
        workspace: &'a Workspace,
        interpreter: &'a Interpreter,
    ) -> Vec<&'a std::fs::File> {
        let mut fds = vec![
            self.backend.bwrap_file.as_ref(),
            &self.root_fd,
            &self.requests_dir,
            &self.responses_dir,
            interpreter.file.as_ref(),
        ];
        if workspace.path != self.root {
            fds.push(&workspace.fd);
        }
        fds
    }

    #[cfg(not(target_os = "linux"))]
    fn spawn_fds<'a>(
        &'a self,
        _workspace: &'a Workspace,
        _interpreter: &'a Interpreter,
    ) -> Vec<&'a std::fs::File> {
        Vec::new()
    }

    fn command(
        &self,
        interpreter: &Interpreter,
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
            let mut command = Command::new(self.backend.exec_path());
            push_namespace_args(&mut command);
            let mut ro_roots = Vec::new();
            if Path::new("/usr").is_dir() {
                ro_roots.push(PathBuf::from("/usr"));
            }
            ro_roots.extend(interpreter_mount_roots(&interpreter.path)?);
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
            // The private directory and configured workspace may live under
            // the host /tmp; the private tmpfs must be mounted before the
            // read-only bind-fd re-exposes those subtree paths.
            command
                .args(["--proc", "/proc", "--dev", "/dev"])
                .arg("--size")
                .arg(self.scratch_bytes.to_string())
                .args(["--tmpfs", "/tmp"]);
            command
                .arg("--ro-bind-fd")
                .arg(self.root_fd.as_raw_fd().to_string())
                .arg(&self.root);
            command
                .arg("--bind-fd")
                .arg(self.requests_dir.as_raw_fd().to_string())
                .arg(&self.requests);
            command
                .arg("--ro-bind-fd")
                .arg(self.responses_dir.as_raw_fd().to_string())
                .arg(&self.responses);
            command
                .arg("--size")
                .arg(self.scratch_bytes.to_string())
                .arg("--tmpfs")
                .arg(&self.home);
            if workspace.path != self.root {
                command
                    .arg("--ro-bind-fd")
                    .arg(workspace.fd.as_raw_fd().to_string())
                    .arg(&workspace.path);
            }
            command.arg("--chdir").arg(&workspace.path);
            command.arg("--").arg(interpreter.exec_path()).arg("-c");
            command.arg(SANDBOX_RUNTIME_WRAPPER);
            match mode {
                SandboxMode::Script => {
                    command.arg("script").arg(&self.script);
                }
                SandboxMode::Kernel => {
                    command.arg("script").arg(&self.kernel_script);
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
            configure_child_env(&mut command, &self.home, &self.root, &interpreter.path);
            Ok(command)
        }
    }
}

enum SandboxMode<'a> {
    Script,
    Kernel,
    ProbeFile(&'a Path),
    Shell(&'a str),
}

#[cfg(target_os = "linux")]
fn create_random_private_dir_with_fd(
    base: &Path,
    prefix: &str,
) -> Result<(PathBuf, OsString, std::fs::File, std::fs::File), ToolError> {
    let parent = open_directory_no_symlinks(base, OFlags::PATH)?;
    for _ in 0..16 {
        let name = OsString::from(format!("{prefix}-{:016x}", rand::random::<u64>()));
        match rfs::mkdirat(&parent, &name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => {
                let fd = match rfs::openat(
                    &parent,
                    &name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(error) => {
                        let _ = rfs::unlinkat(&parent, &name, AtFlags::REMOVEDIR);
                        return Err(ToolError::handler(format!(
                            "execute_code could not open private directory under '{}': {error}",
                            base.display()
                        )));
                    }
                };
                return Ok((base.join(&name), name, parent, std::fs::File::from(fd)));
            }
            Err(error) if error == rustix::io::Errno::EXIST => continue,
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

#[cfg(test)]
fn create_random_private_dir(base: &Path, prefix: &str) -> Result<PathBuf, ToolError> {
    #[cfg(target_os = "linux")]
    {
        let (path, _, _, _) = create_random_private_dir_with_fd(base, prefix)?;
        Ok(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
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
}

#[cfg(target_os = "linux")]
fn ensure_private_directory(directory: &std::fs::File, label: &str) -> Result<(), ToolError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = directory.metadata().map_err(|error| {
        ToolError::handler(format!("execute_code could not inspect {label}: {error}"))
    })?;
    let effective = rustix::process::geteuid().as_raw();
    if !metadata.is_dir()
        || (metadata.uid() != effective && metadata.uid() != 0)
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(ToolError::handler(format!(
            "execute_code refuses {label}: it must be an effective-uid/root-owned mode-0700 directory"
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn create_private_subdir_at(
    parent: &std::fs::File,
    parent_path: &Path,
    name: &str,
) -> Result<(PathBuf, std::fs::File), ToolError> {
    rfs::mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not create private directory '{}': {error}",
            parent_path.join(name).display()
        ))
    })?;
    let fd = rfs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not open private directory '{}': {error}",
            parent_path.join(name).display()
        ))
    })?;
    let file = std::fs::File::from(fd);
    ensure_private_directory(
        &file,
        &format!("private directory '{}'", parent_path.join(name).display()),
    )?;
    Ok((parent_path.join(name), file))
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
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
fn open_rpc_dir_at(parent: &std::fs::File, name: &str) -> Result<std::fs::File, ToolError> {
    let fd = rfs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not open its RPC directory '{name}' safely: {error}"
        ))
    })?;
    Ok(std::fs::File::from(fd))
}

#[cfg(all(test, target_os = "linux"))]
fn open_rpc_dir(path: &Path) -> Result<std::fs::File, ToolError> {
    open_directory_no_symlinks(path, OFlags::RDONLY)
}

#[cfg(target_os = "linux")]
fn write_private_file_at(
    parent: &std::fs::File,
    name: &str,
    bytes: &[u8],
) -> Result<(), ToolError> {
    let fd = rfs::openat(
        parent,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not write private file '{name}': {error}"
        ))
    })?;
    let mut file = File::from(fd);
    file.write_all(bytes).map_err(|error| {
        ToolError::handler(format!(
            "execute_code could not write private file '{name}': {error}"
        ))
    })
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    #[cfg(target_os = "linux")]
    {
        let parent = path.parent().ok_or_else(|| {
            ToolError::handler(format!(
                "execute_code private file '{}' has no parent",
                path.display()
            ))
        })?;
        let name = path.file_name().ok_or_else(|| {
            ToolError::handler(format!(
                "execute_code private file '{}' has no name",
                path.display()
            ))
        })?;
        let directory = open_directory_no_symlinks(parent, OFlags::PATH)?;
        let fd = rfs::openat(
            &directory,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not write '{}': {error}",
                path.display()
            ))
        })?;
        let mut file = File::from(fd);
        file.write_all(bytes).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not write '{}': {error}",
                path.display()
            ))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut file = fs::File::create(path).map_err(|error| {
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
}
#[cfg(target_os = "linux")]
fn cleanup_private_tree(directory: &std::fs::File) {
    let Ok(entries) = Dir::read_from(directory) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        match rfs::openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let child = std::fs::File::from(fd);
                cleanup_private_tree(&child);
                let _ = rfs::unlinkat(directory, name, AtFlags::REMOVEDIR);
            }
            Err(_) => {
                let _ = rfs::unlinkat(directory, name, AtFlags::empty());
            }
        }
    }
}

fn configure_child_env(command: &mut Command, home: &Path, root: &Path, interpreter: &Path) {
    command.env_clear();
    // The terminal policy accepts only these mounted system directories. Do
    // not put an operator-selected interpreter directory first: it may contain
    // an executable named like an allow-listed utility.
    command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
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
        // Expose the mounted interpreter path (not the /proc/self/fd launch
        // path) as sys.executable, so user subprocesses can exec it after
        // Python's default close_fds sweep.
        .env("PYTHONEXECUTABLE", interpreter)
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

// ── RPC service ─────────────────────────────────────────────────────────────

/// Hard quota accounting owned by the single RPC service thread. Bytes are
/// charged before each write chunk is issued and entries before a new
/// directory/file name is created, so an overwrite or delete burst cannot
/// outrun a sampler: there is no sampler. A breach is fatal and aborts the
/// call, which kills and reaps the sandbox job.
struct WriteQuota {
    max_bytes: u64,
    max_entries: u64,
    bytes_written: u64,
    entries_created: u64,
}

impl WriteQuota {
    fn new(max_bytes: u64, max_entries: u64) -> Self {
        Self {
            max_bytes,
            max_entries,
            bytes_written: 0,
            entries_created: 0,
        }
    }

    fn charge_entry(&mut self) -> Result<(), ToolError> {
        if self.entries_created >= self.max_entries {
            return Err(ToolError::handler(format!(
                "execute_code workspace entry quota exceeded: {} new entries (limit {})",
                self.entries_created, self.max_entries
            )));
        }
        self.entries_created += 1;
        Ok(())
    }

    fn charge_bytes(&mut self, bytes: u64) -> Result<(), ToolError> {
        let next = self.bytes_written.saturating_add(bytes);
        if next > self.max_bytes {
            return Err(ToolError::handler(format!(
                "execute_code workspace write quota exceeded: {} bytes written (limit {})",
                next, self.max_bytes
            )));
        }
        self.bytes_written = next;
        Ok(())
    }
}

/// One `write_file` outcome: a normal value, a structured refusal returned to
/// the script, or a fatal quota/internal error that aborts the call.
enum WriteResult {
    Written(Value),
    Rejected(Value),
    Fatal(ToolError),
}

fn rejected(message: impl Into<String>, code: &str) -> WriteResult {
    WriteResult::Rejected(rpc_error(&message.into(), code))
}

/// File basenames refused even inside a trusted workspace. The component list
/// above covers credential directories; this covers individual secret files.
const DENIED_FILE_NAMES: &[&str] = &[
    "auth.json",
    "auth.lock",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".envrc",
    "credentials",
    ".anthropic_oauth.json",
    "google_oauth.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
];

fn denied_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if DENIED_FILE_NAMES.contains(&lower.as_str()) {
        return true;
    }
    if lower == ".env" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix(".env.") {
        return !matches!(rest, "example" | "sample" | "template" | "dist");
    }
    false
}

/// Convert a script-supplied write path into components rooted at the pinned
/// workspace. Absolute paths are accepted only when lexically under the
/// workspace path; `..`, `.`, root prefixes, and credential/socket components
/// are refused. The returned components are used with openat from a directory
/// fd, never re-joined into a host path.
fn workspace_components(root: &Path, raw: &str) -> Result<Vec<OsString>, String> {
    if raw.trim().is_empty() {
        return Err("write_file() path must not be empty".to_owned());
    }
    if raw.contains('\0') {
        return Err("write_file() path must not contain NUL bytes".to_owned());
    }
    if raw.starts_with('~') {
        return Err("write_file() does not expand '~'; use a path inside the workspace".to_owned());
    }
    let path = Path::new(raw);
    let relative = if path.is_absolute() {
        path.strip_prefix(root).map_err(|_| {
            format!(
                "write_file() refuses '{}': the absolute path is outside the script workspace",
                raw
            )
        })?
    } else {
        path
    };
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                let text = name.to_string_lossy();
                let lower = text.to_ascii_lowercase();
                if DENIED_PATH_COMPONENTS.contains(&lower.as_str()) || lower.ends_with(".sock") {
                    return Err(format!(
                        "write_file() refuses '{}': '{}' is a credential, socket, or runtime path",
                        raw, text
                    ));
                }
                if denied_file_name(&text) {
                    return Err(format!(
                        "write_file() refuses '{}': '{}' is a protected credential file",
                        raw, text
                    ));
                }
                components.push(name.to_os_string());
            }
            Component::CurDir => {
                continue;
            }
            _ => {
                return Err(format!(
                    "write_file() refuses '{}': '..' and root/Windows prefixes are not allowed",
                    raw
                ))
            }
        }
    }
    if components.is_empty() {
        return Err("write_file() path does not name a file".to_owned());
    }
    Ok(components)
}

struct RpcLimits {
    max_calls: usize,
    max_write_bytes: u64,
    max_write_files: u64,
}

struct RpcService<'a> {
    context: &'a ToolContext,
    sandbox: &'a Sandbox,
    workspace: &'a Workspace,
    root: PathBuf,
    interpreter: Interpreter,
    max_calls: usize,
    calls: usize,
    errors: Vec<Value>,
    log_entries: usize,
    sequence: &'a mut RpcSequence,
    quota: WriteQuota,
}

impl<'a> RpcService<'a> {
    fn new(
        context: &'a ToolContext,
        sandbox: &'a Sandbox,
        workspace: &'a Workspace,
        root: PathBuf,
        interpreter: Interpreter,
        limits: RpcLimits,
        sequence: &'a mut RpcSequence,
    ) -> Self {
        Self {
            context,
            sandbox,
            workspace,
            root,
            interpreter,
            max_calls: limits.max_calls,
            calls: 0,
            errors: Vec::new(),
            log_entries: 0,
            sequence,
            quota: WriteQuota::new(limits.max_write_bytes, limits.max_write_files),
        }
    }

    fn bytes_written(&self) -> u64 {
        self.quota.bytes_written
    }

    fn entries_created(&self) -> u64 {
        self.quota.entries_created
    }

    #[cfg(target_os = "linux")]
    fn service(&mut self) -> Result<(), ToolError> {
        let dir = Dir::read_from(&self.sandbox.requests_dir).map_err(|error| {
            ToolError::handler(format!(
                "execute_code could not enumerate its RPC requests directory: {error}"
            ))
        })?;
        let mut entries = 0usize;
        let mut queue_bytes = 0u64;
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
            let entry_name = entry.file_name();
            let stat = match rfs::statat(
                &self.sandbox.requests_dir,
                entry_name,
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(stat) => stat,
                // The stub publishes by renaming `req_<seq>.json.<pid>.tmp`
                // onto its final name, so an enumerated `.tmp` entry can
                // vanish before it is inspected. That is the producer's own
                // publication race, not a queue error: skip the entry and
                // let the next poll (or this loop's next entry) see the
                // final name. Mirrors the stub's `_rpc_queue_usage`, which
                // already skips entries that disappear under it.
                Err(rustix::io::Errno::NOENT) => continue,
                Err(error) => {
                    return Err(ToolError::handler(format!(
                        "execute_code could not inspect an RPC queue entry: {error}"
                    )));
                }
            };
            queue_bytes = queue_bytes.saturating_add(stat.st_size as u64);
            if queue_bytes > MAX_RPC_QUEUE_BYTES {
                return Err(ToolError::handler(format!(
                    "execute_code RPC queue exceeded its {MAX_RPC_QUEUE_BYTES} byte cap"
                )));
            }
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
        } else if tool == "write_file" {
            match self.write_file(args) {
                WriteResult::Written(value) => value,
                WriteResult::Rejected(value) => value,
                WriteResult::Fatal(error) => return Err(error),
            }
        } else {
            unreachable!("tool allow-list was checked above")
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

    fn write_file(&mut self, args: &Map<String, Value>) -> WriteResult {
        for key in args.keys() {
            if !matches!(key.as_str(), "path" | "content") {
                return rejected(
                    "write_file() inside execute_code accepts only path and content",
                    "invalid_arguments",
                );
            }
        }
        let Some(raw) = args.get("path").and_then(Value::as_str) else {
            return rejected("write_file() requires a string path", "invalid_arguments");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return rejected(
                "write_file() requires a string content",
                "invalid_arguments",
            );
        };
        if content.contains('\0') {
            return rejected(
                "write_file() content contains NUL bytes and appears to be binary; refusing",
                "invalid_arguments",
            );
        }
        if content.len() > MAX_WRITE_BYTES {
            return rejected(
                format!(
                    "write_file() content is {} bytes, exceeding the {MAX_WRITE_BYTES} byte write cap",
                    content.len()
                ),
                "argument_limit",
            );
        }
        let components = match workspace_components(&self.root, raw) {
            Ok(components) => components,
            Err(message) => return rejected(message, "path_escape"),
        };
        self.write_workspace_file(&components, raw, content.as_bytes())
    }

    #[cfg(target_os = "linux")]
    fn write_workspace_file(
        &mut self,
        components: &[OsString],
        raw: &str,
        content: &[u8],
    ) -> WriteResult {
        use rustix::io::Errno;

        if components.is_empty() {
            return rejected("write_file() path does not name a file", "path_escape");
        }
        let mut dir = match rustix::io::dup(&self.workspace.fd) {
            Ok(fd) => File::from(fd),
            Err(error) => {
                return rejected(
                    format!("execute_code could not duplicate its workspace descriptor: {error}"),
                    "handler_error",
                )
            }
        };
        let mut dirs_created = 0u64;
        let parent_count = components.len() - 1;
        for component in &components[..parent_count] {
            let name = component.as_os_str();
            match rfs::openat(
                &dir,
                name,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => dir = File::from(fd),
                Err(Errno::NOENT) => {
                    if let Err(error) = self.quota.charge_entry() {
                        return WriteResult::Fatal(error);
                    }
                    if let Err(error) = rfs::mkdirat(
                        &dir,
                        name,
                        Mode::RUSR | Mode::WUSR | Mode::XUSR,
                    ) {
                        return rejected(
                            format!(
                                "write_file() could not create parent directory '{}': {error}",
                                component.to_string_lossy()
                            ),
                            "handler_error",
                        );
                    }
                    dirs_created += 1;
                    match rfs::openat(
                        &dir,
                        name,
                        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    ) {
                        Ok(fd) => dir = File::from(fd),
                        Err(error) => {
                            return rejected(
                                format!(
                                    "write_file() could not open the new parent directory '{}': {error}",
                                    component.to_string_lossy()
                                ),
                                "handler_error",
                            )
                        }
                    }
                }
                Err(error) => {
                    return rejected(
                        format!(
                            "write_file() refuses parent component '{}': it is a symlink or not a real directory ({error})",
                            component.to_string_lossy()
                        ),
                        "path_escape",
                    )
                }
            }
        }
        let name = components[parent_count].as_os_str();
        match rfs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                if rfs::FileType::from_raw_mode(stat.st_mode) != rfs::FileType::RegularFile {
                    return rejected(
                        format!(
                            "write_file() refuses '{}': the existing target is a symlink, directory, or special file",
                            raw
                        ),
                        "path_escape",
                    );
                }
            }
            Err(Errno::NOENT) => {
                if let Err(error) = self.quota.charge_entry() {
                    return WriteResult::Fatal(error);
                }
            }
            Err(error) => {
                return rejected(
                    format!("write_file() could not inspect '{}': {error}", raw),
                    "handler_error",
                )
            }
        }
        if let Err(error) = self.quota.charge_bytes(content.len() as u64) {
            return WriteResult::Fatal(error);
        }
        let temp_name = format!(".hermes-write-{:016x}.tmp", rand::random::<u64>());
        let fd = match rfs::openat(
            &dir,
            temp_name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(error) => {
                return rejected(
                    format!("write_file() could not create an atomic temp file: {error}"),
                    "handler_error",
                )
            }
        };
        let mut file = File::from(fd);
        let written = file.write_all(content).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = written {
            let _ = rfs::unlinkat(&dir, temp_name.as_str(), AtFlags::empty());
            return rejected(
                format!("write_file() could not write '{}': {error}", raw),
                "handler_error",
            );
        }
        if let Err(error) = rfs::renameat(&dir, temp_name.as_str(), &dir, name) {
            let _ = rfs::unlinkat(&dir, temp_name.as_str(), AtFlags::empty());
            return rejected(
                format!("write_file() could not publish '{}': {error}", raw),
                "handler_error",
            );
        }
        let mut relative = PathBuf::new();
        for component in components {
            relative.push(component);
        }
        let resolved = self.root.join(relative).to_string_lossy().into_owned();
        WriteResult::Written(json!({
            "bytes_written": content.len(),
            "dirs_created": dirs_created,
            "verified": true,
            "resolved_path": resolved,
            "files_modified": [resolved],
        }))
    }

    #[cfg(not(target_os = "linux"))]
    fn write_workspace_file(
        &mut self,
        _components: &[OsString],
        _raw: &str,
        _content: &[u8],
    ) -> WriteResult {
        rejected(
            "write_file() requires the Linux bubblewrap backend",
            "not_implemented",
        )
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
        let workspace = match args.get("workdir") {
            None | Some(Value::Null) => match self.workspace.duplicate() {
                Ok(workspace) => workspace,
                Err(error) => return Ok(rpc_error(&error.message, "handler_error")),
            },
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
                match self.workspace.descend(&path) {
                    Ok(workspace) => workspace,
                    Err(error) => return Ok(rpc_error(&error.message, "path_escape")),
                }
            }
            Some(_) => {
                return Ok(rpc_error(
                    "terminal() workdir must be a string path",
                    "invalid_arguments",
                ))
            }
        };
        if let Some(message) =
            terminal_policy_rejection(command_text, &workspace.path, &self.sandbox.root)
        {
            return Ok(rpc_error(&message, "blocked"));
        }
        let mut command = match self.sandbox.command(
            &self.interpreter,
            &workspace,
            SandboxMode::Shell(command_text),
        ) {
            Ok(command) => command,
            Err(error) => return Ok(rpc_error(&error.message, "sandbox_error")),
        };
        command.stdin(Stdio::null());
        let mut child = match spawn_sandboxed(
            command,
            &self.sandbox.spawn_fds(&workspace, &self.interpreter),
        ) {
            Ok(child) => child,
            Err(error) => {
                return Ok(rpc_error(
                    &format!("terminal() could not start the sandboxed shell: {error}"),
                    "handler_error",
                ))
            }
        };
        let Some(stdout) = child.take_stdout() else {
            child.kill_job();
            return Ok(rpc_error(
                "terminal() lost its stdout pipe",
                "handler_error",
            ));
        };
        let Some(stderr) = child.take_stderr() else {
            child.kill_job();
            return Ok(rpc_error(
                "terminal() lost its stderr pipe",
                "handler_error",
            ));
        };
        let mut stdout_pump =
            match CapturePump::new(stdout, MAX_EXECUTE_CODE_STDOUT_BYTES, STDOUT_HEAD_BYTES) {
                Ok(pump) => pump,
                Err(error) => {
                    child.kill_job();
                    return Ok(rpc_error(&error.message, "handler_error"));
                }
            };
        let mut stderr_pump =
            match CapturePump::new(stderr, MAX_EXECUTE_CODE_STDERR_BYTES, STDERR_HEAD_BYTES) {
                Ok(pump) => pump,
                Err(error) => {
                    child.kill_job();
                    return Ok(rpc_error(&error.message, "handler_error"));
                }
            };
        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            stdout_pump.pump();
            stderr_pump.pump();
            if self.context.is_cancelled() {
                child.kill_job();
                return Ok(rpc_error(
                    "terminal() cancelled with the execute_code call",
                    "cancelled",
                ));
            }
            match child.poll_exited() {
                Ok(true) => match child.finish_exited() {
                    Ok(status) => break Some(status),
                    Err(error) => {
                        return Ok(rpc_error(
                            &format!("terminal() could not reap the sandboxed shell: {error}"),
                            "handler_error",
                        ))
                    }
                },
                Ok(false) => {}
                Err(error) => {
                    child.kill_job();
                    return Ok(rpc_error(
                        &format!("terminal() could not wait for the sandboxed shell: {error}"),
                        "handler_error",
                    ));
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                child.kill_job();
                break None;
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
        match child.poll_exited() {
            Ok(true) => match child.finish_exited() {
                Ok(status) => break Some(status),
                Err(error) => {
                    return Err(ToolError::handler(format!(
                        "execute_code could not reap {label}: {error}"
                    )))
                }
            },
            Ok(false) => {}
            Err(error) => {
                child.kill_job();
                return Err(ToolError::handler(format!(
                    "execute_code could not wait for {label}: {error}"
                )));
            }
        }
        if Instant::now() >= deadline {
            child.kill_job();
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

/// Owns one spawned process. On Linux, exit is observed with
/// `waitid(WNOWAIT|WNOHANG)`, so the direct child remains a zombie and its PID
/// cannot be recycled while cancellation/timeout cleanup signals its pidfd.
/// Normal completion only reaps the child; the fresh PID namespace and
/// `--die-with-parent` tear down descendants without a process-group broadcast.
struct ChildGuard {
    child: Child,
    pid: u32,
    #[cfg(target_os = "linux")]
    pidfd: Option<std::os::fd::OwnedFd>,
    state: ChildState,
    #[cfg(not(target_os = "linux"))]
    cached_status: Option<ExitStatus>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildState {
    Running,
    Reaped,
}

impl ChildGuard {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        let child = command.spawn()?;
        let pid = child.id();
        #[cfg(target_os = "linux")]
        let pidfd =
            Pid::from_raw(pid as i32).and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok());
        Ok(Self {
            child,
            pid,
            #[cfg(target_os = "linux")]
            pidfd,
            state: ChildState::Running,
            #[cfg(not(target_os = "linux"))]
            cached_status: None,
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

    /// Observe exit without reaping. On Linux this is `waitid(P_PID,
    /// WNOWAIT|WEXITED|WNOHANG)`; the zombie leader pins the PID/PGID.
    fn poll_exited(&mut self) -> std::io::Result<bool> {
        if self.state == ChildState::Reaped {
            return Ok(true);
        }
        #[cfg(target_os = "linux")]
        {
            let Some(pid) = Pid::from_raw(self.pid as i32) else {
                self.state = ChildState::Reaped;
                return Ok(true);
            };
            let status = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )?;
            Ok(status.is_some())
        }
        #[cfg(not(target_os = "linux"))]
        {
            if let Some(status) = self.child.try_wait()? {
                self.cached_status = Some(status);
                self.state = ChildState::Reaped;
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }

    /// Reap an observed zombie without signalling its old process group.
    /// Normal completion lets the bubblewrap PID namespace tear down any
    /// descendants when its init process exits; no recycled PGID is touched.
    fn finish_exited(&mut self) -> std::io::Result<ExitStatus> {
        if self.state == ChildState::Reaped {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "execute_code child was already reaped",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let status = self.child.wait();
            if status.is_ok() {
                self.state = ChildState::Reaped;
            }
            status
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.state = ChildState::Reaped;
            self.cached_status.take().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "execute_code child exit status is unavailable",
                )
            })
        }
    }

    /// Kill the owned direct child through its pidfd when available, then wait
    /// for that same child. Bubblewrap's die-with-parent and fresh PID
    /// namespace tear down descendants; no process-group broadcast can hit a
    /// recycled PGID.
    fn kill_job(&mut self) {
        if self.state == ChildState::Reaped {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(pidfd) = &self.pidfd {
                if pidfd_send_signal(pidfd, Signal::KILL).is_err() {
                    let _ = self.child.kill();
                }
            } else {
                let _ = self.child.kill();
            }
            loop {
                match self.child.wait() {
                    Ok(_) => {
                        self.state = ChildState::Reaped;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        let _ = self.child.kill();
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.child.kill();
            loop {
                match self.child.wait() {
                    Ok(_) => {
                        self.state = ChildState::Reaped;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        let _ = self.child.kill();
                    }
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.state != ChildState::Reaped {
            self.kill_job();
        }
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

/// Fixed simple-utility allowlist for `terminal`. Every command-start word
/// must be one of these basenames (optionally under an absolute /usr/bin,
/// /bin, /usr/sbin, or /sbin path). Nothing here can execute another program,
/// start a shell, background itself, signal a process, or mount/namespace;
/// workspace and relative executables are rejected before this list is
/// consulted. File writes are still bounded by the read-only workspace bind
/// and the size-limited scratch tmpfs.
const TERMINAL_ALLOWED_PROGRAMS: &[&str] = &[
    "b2sum",
    "basename",
    "cat",
    "cmp",
    "comm",
    "cut",
    "dirname",
    "echo",
    "false",
    "fold",
    "grep",
    "head",
    "join",
    "ls",
    "md5sum",
    "nl",
    "od",
    "paste",
    "printf",
    "pwd",
    "rev",
    "seq",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "sleep",
    "stat",
    "tail",
    "test",
    "[",
    "tr",
    "true",
    "uniq",
    "wc",
    "xxd",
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
            if !terminal_redirect_target_allowed(&word.text, workspace) {
                return Some(format!(
                    "terminal() refused: redirection target '{}' is outside the mounted workspace, uses '..', or is a host path",
                    word.text
                ));
            }
            continue;
        }
        let text = word.text.trim();
        if text.is_empty() {
            continue;
        }
        if is_assignment_word(text) {
            return Some(
                "terminal() refused: environment assignments are not allowed; use the fixed sandbox environment"
                    .to_owned(),
            );
        }
        if text.starts_with('-') {
            continue;
        }
        if !word.is_command_start
            && Path::new(text)
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Some(format!(
                "terminal() refused: argument '{}' uses '..' outside the declared workdir",
                text
            ));
        }
        if word.is_command_start {
            if let Some(message) = terminal_command_word_rejection(text) {
                return Some(message);
            }
            continue;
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

fn terminal_command_word_rejection(text: &str) -> Option<String> {
    let basename = text.rsplit('/').next().unwrap_or(text);
    if text == "." {
        return Some(
            "terminal() refused: sourcing shell scripts is not allowed inside execute_code"
                .to_owned(),
        );
    }
    if FORBIDDEN_TERMINAL_PROGRAMS.contains(&basename) {
        return Some(format!(
            "terminal() refused: '{basename}' backgrounding, signalling, persistence, PTY, interpreter, namespace, or privilege command is not allowed inside execute_code"
        ));
    }
    if text.contains('/') {
        let has_parent_component = Path::new(text)
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir));
        let system_path = ["/usr/bin/", "/bin/", "/usr/sbin/", "/sbin/"]
            .iter()
            .any(|prefix| text.starts_with(prefix));
        if has_parent_component || !system_path {
            return Some(format!(
                "terminal() refused: '{text}' is a workspace, relative, or path-traversal executable; only the fixed simple-utility allowlist on the mounted system paths may be executed"
            ));
        }
    }
    if !TERMINAL_ALLOWED_PROGRAMS.contains(&basename) {
        return Some(format!(
            "terminal() refused: '{basename}' is not in the fixed simple-utility allowlist (no shells, interpreters, find/xargs, cp/mv/rm, sed/awk/date, or arbitrary workspace programs)"
        ));
    }
    None
}

fn is_assignment_word(text: &str) -> bool {
    let Some((name, _)) = text.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(character) if character == '_' || character.is_ascii_alphabetic())
        && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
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
                return Err(
                    "terminal() refused: command separators, pipelines, and background operators are not allowed; submit one foreground utility"
                        .to_owned(),
                )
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
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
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

fn terminal_redirect_target_allowed(target: &str, workspace: &Path) -> bool {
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
    if path.starts_with(workspace) {
        return true;
    }
    matches!(
        target,
        "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
    ) || matches!(
        target,
        "/proc/self/fd/0"
            | "/proc/self/fd/1"
            | "/proc/self/fd/2"
            | "/proc/thread-self/fd/0"
            | "/proc/thread-self/fd/1"
            | "/proc/thread-self/fd/2"
    )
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

const INERT_PYTHON_IMPORTS: &[&str] = &[
    "base64",
    "collections",
    "csv",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "enum",
    "fractions",
    "functools",
    "hashlib",
    "html",
    "itertools",
    "json",
    "math",
    "pathlib",
    "pprint",
    "random",
    "re",
    "statistics",
    "string",
    "textwrap",
    "time",
    "unicodedata",
];

const INERT_PYTHON_BUILTINS: &[&str] = &[
    "abs",
    "all",
    "any",
    "ascii",
    "bin",
    "bool",
    "bytearray",
    "bytes",
    "chr",
    "dict",
    "divmod",
    "enumerate",
    "filter",
    "float",
    "format",
    "frozenset",
    "hash",
    "hex",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "list",
    "map",
    "max",
    "min",
    "next",
    "oct",
    "open",
    "ord",
    "pow",
    "print",
    "range",
    "repr",
    "reversed",
    "round",
    "set",
    "slice",
    "sorted",
    "str",
    "sum",
    "tuple",
    "zip",
    "None",
    "True",
    "False",
    "Exception",
    "ValueError",
    "KeyError",
    "IndexError",
    "TypeError",
    "OSError",
    "StopIteration",
    "RuntimeError",
];

const INERT_PYTHON_SINK_ATTRS: &[&str] = &[
    "os",
    "sys",
    "subprocess",
    "system",
    "popen",
    "spawn",
    "exec",
    "eval",
    "kill",
    "killpg",
    "run",
    "call",
    "check_call",
    "check_output",
    "Popen",
    "import_module",
    "builtins",
    "get_type_hints",
];

const INERT_PYTHON_SINK_PREFIXES: &[&str] = &[
    "_",
    "exec",
    "spawn",
    "posix_spawn",
    "popen",
    "kill",
    "fork",
    "startfile",
    "gi_",
    "f_",
    "tb_",
    "cr_",
    "ag_",
];

const PY_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield", "match", "case",
];

const PY_FORBIDDEN_KEYWORDS: &[&str] = &[
    "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else",
    "except", "finally", "for", "global", "if", "lambda", "nonlocal", "raise", "return", "try",
    "while", "yield", "match", "case",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum PyToken {
    Ident(String),
    Str,
    Number,
    Newline,
    Punct(String),
}

const MAX_INERT_PY_TOKENS: usize = 100_000;
const MAX_INERT_PY_DEPTH: i32 = 200;

fn lex_inert_python(code: &str) -> Option<Vec<PyToken>> {
    let bytes = code.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if tokens.len() >= MAX_INERT_PY_TOKENS {
            return None;
        }
        let byte = bytes[index];
        if byte == b'\n' {
            tokens.push(PyToken::Newline);
            index += 1;
            continue;
        }
        if byte == b'\r' || byte == b' ' || byte == b'\t' || byte == 0x0c {
            index += 1;
            continue;
        }
        if byte == b'\\' {
            if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                index += 2;
                continue;
            }
            return None;
        }
        if byte == b'#' {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            index = scan_python_string(bytes, index, false)?;
            tokens.push(PyToken::Str);
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let word = &code[start..index];
            // A string prefix (r, b, u, f and two-letter combinations) is part of the
            // literal, never a name. f-strings can hide arbitrary expressions, so they
            // are conservatively not inert.
            if index < bytes.len() && (bytes[index] == b'\'' || bytes[index] == b'"') {
                let lower = word.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "r" | "b" | "u" | "f" | "rb" | "br" | "fr" | "rf" | "ur" | "ru"
                ) && word.len() <= 2
                {
                    if lower.contains('f') {
                        return None;
                    }
                    let raw = lower.contains('r');
                    index = scan_python_string(bytes, index, raw)?;
                    tokens.push(PyToken::Str);
                    continue;
                }
            }
            tokens.push(PyToken::Ident(word.to_owned()));
            continue;
        }
        if byte.is_ascii_digit() {
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] == b'.')
            {
                index += 1;
            }
            tokens.push(PyToken::Number);
            continue;
        }
        if byte == b'@' || byte == b'`' {
            return None;
        }
        let rest = &code[index..];
        let mut matched = None;
        for operator in [
            ":=", "==", "!=", "<=", ">=", "//", "**", "->", "+=", "-=", "*=", "/=", "%=", "&=",
            "|=", "^=", "<<", ">>",
        ] {
            if rest.starts_with(operator) {
                matched = Some(operator);
                break;
            }
        }
        if let Some(operator) = matched {
            tokens.push(PyToken::Punct(operator.to_owned()));
            index += operator.len();
            continue;
        }
        if b"()[]{}:,.=+-*/%&|^~<>;".contains(&byte) {
            tokens.push(PyToken::Punct((byte as char).to_string()));
            index += 1;
            continue;
        }
        return None;
    }
    Some(tokens)
}

fn scan_python_string(bytes: &[u8], quote_index: usize, _raw: bool) -> Option<usize> {
    let quote = bytes[quote_index];
    let triple = quote_index + 2 < bytes.len()
        && bytes[quote_index + 1] == quote
        && bytes[quote_index + 2] == quote;
    let mut index = quote_index + if triple { 3 } else { 1 };
    loop {
        if index >= bytes.len() {
            return None;
        }
        if triple {
            if index + 2 < bytes.len()
                && bytes[index] == quote
                && bytes[index + 1] == quote
                && bytes[index + 2] == quote
            {
                return Some(index + 3);
            }
        } else if bytes[index] == quote {
            return Some(index + 1);
        } else if bytes[index] == b'\n' {
            return None;
        }
        if bytes[index] == b'\\' {
            index += 1;
            if index >= bytes.len() {
                return None;
            }
        }
        index += 1;
    }
}

fn split_python_statements(tokens: Vec<PyToken>) -> Option<Vec<Vec<PyToken>>> {
    let mut statements = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    for token in tokens {
        match &token {
            PyToken::Punct(punct) if matches!(punct.as_str(), "(" | "[" | "{") => {
                depth += 1;
                if depth > MAX_INERT_PY_DEPTH {
                    return None;
                }
                current.push(token);
            }
            PyToken::Punct(punct) if matches!(punct.as_str(), ")" | "]" | "}") => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
                current.push(token);
            }
            PyToken::Newline if depth == 0 => {
                if !current.is_empty() {
                    statements.push(std::mem::take(&mut current));
                }
            }
            PyToken::Newline => {}
            PyToken::Punct(punct) if punct == ";" && depth == 0 => {
                if !current.is_empty() {
                    statements.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(token),
        }
    }
    if depth != 0 {
        return None;
    }
    if !current.is_empty() {
        statements.push(current);
    }
    Some(statements)
}

fn python_attr_is_sink(attr: &str) -> bool {
    INERT_PYTHON_SINK_ATTRS.contains(&attr)
        || INERT_PYTHON_SINK_PREFIXES
            .iter()
            .any(|prefix| attr.starts_with(prefix))
}

fn python_name_is_safe(name: &str) -> bool {
    INERT_PYTHON_BUILTINS.contains(&name)
}

fn check_inert_loads(
    tokens: &[PyToken],
    bound: &HashSet<String>,
    skip_indices: &HashSet<usize>,
) -> bool {
    for (index, token) in tokens.iter().enumerate() {
        if skip_indices.contains(&index) {
            continue;
        }
        let PyToken::Ident(name) = token else {
            continue;
        };
        if index > 0 && tokens[index - 1] == PyToken::Punct(".".to_owned()) {
            if python_attr_is_sink(name) {
                return false;
            }
            continue;
        }
        if matches!(tokens.get(index + 1), Some(PyToken::Punct(punct)) if punct == "=") {
            continue;
        }
        if PY_KEYWORDS.contains(&name.as_str()) {
            if name != "and"
                && name != "or"
                && name != "not"
                && name != "is"
                && name != "in"
                && name != "as"
                && name != "with"
                && name != "pass"
                && name != "True"
                && name != "False"
                && name != "None"
            {
                return false;
            }
            continue;
        }
        if !python_name_is_safe(name) && !bound.contains(name) {
            return false;
        }
    }
    true
}

fn check_python_import(
    tokens: &[PyToken],
    start: usize,
    bound: &mut HashSet<String>,
) -> Option<()> {
    let first = match tokens.get(start) {
        Some(PyToken::Ident(name)) => name.as_str(),
        _ => return None,
    };
    let mut index = start + 1;
    if first == "from" {
        let mut root = None;
        let mut expect_name = true;
        while let Some(token) = tokens.get(index) {
            match token {
                PyToken::Ident(name) if name == "import" && root.is_some() => {
                    index += 1;
                    break;
                }
                PyToken::Ident(name) if expect_name => {
                    if root.is_none() {
                        root = Some(name.clone());
                    }
                    expect_name = false;
                    index += 1;
                }
                PyToken::Punct(punct) if punct == "." => {
                    expect_name = true;
                    index += 1;
                }
                _ => return None,
            }
        }
        let root = root?;
        if !INERT_PYTHON_IMPORTS.contains(&root.as_str()) {
            return None;
        }
        while index < tokens.len() {
            let alias = match tokens.get(index) {
                Some(PyToken::Ident(name))
                    if name != "as" && PY_KEYWORDS.contains(&name.as_str()) == false =>
                {
                    name.clone()
                }
                _ => return None,
            };
            index += 1;
            let bound_name = if let Some(PyToken::Ident(kw)) = tokens.get(index) {
                if kw == "as" {
                    let name = match tokens.get(index + 1) {
                        Some(PyToken::Ident(name)) => name.clone(),
                        _ => return None,
                    };
                    index += 2;
                    name
                } else {
                    alias
                }
            } else {
                alias
            };
            bound.insert(bound_name);
            match tokens.get(index) {
                Some(PyToken::Punct(punct)) if punct == "," => index += 1,
                None => break,
                _ => return None,
            }
        }
        return Some(());
    }
    if first != "import" {
        return None;
    }
    let mut expect_module = true;
    let mut module_root: Option<String> = None;
    let mut binding: Option<String> = None;
    let close_module = |module_root: &mut Option<String>,
                        binding: &mut Option<String>,
                        bound: &mut HashSet<String>|
     -> Option<()> {
        let root = module_root.take()?;
        if !INERT_PYTHON_IMPORTS.contains(&root.as_str()) {
            return None;
        }
        bound.insert(binding.take()?);
        Some(())
    };
    while index < tokens.len() {
        match tokens.get(index) {
            Some(PyToken::Ident(name)) if expect_module => {
                if module_root.is_none() {
                    module_root = Some(name.clone());
                }
                if binding.is_none() {
                    binding = Some(name.clone());
                }
                expect_module = false;
                index += 1;
            }
            Some(PyToken::Punct(punct)) if punct == "." && !expect_module => {
                expect_module = true;
                index += 1;
            }
            Some(PyToken::Ident(kw)) if kw == "as" && !expect_module => {
                let name = match tokens.get(index + 1) {
                    Some(PyToken::Ident(name)) => name.clone(),
                    _ => return None,
                };
                binding = Some(name);
                index += 2;
                close_module(&mut module_root, &mut binding, bound)?;
                match tokens.get(index) {
                    Some(PyToken::Punct(punct)) if punct == "," => {
                        index += 1;
                        expect_module = true;
                    }
                    None => break,
                    _ => return None,
                }
            }
            Some(PyToken::Punct(punct)) if punct == "," && !expect_module => {
                close_module(&mut module_root, &mut binding, bound)?;
                index += 1;
                expect_module = true;
            }
            None => {
                if expect_module {
                    return None;
                }
                close_module(&mut module_root, &mut binding, bound)?;
                break;
            }
            _ => return None,
        }
    }
    if expect_module {
        return None;
    }
    if module_root.is_some() {
        close_module(&mut module_root, &mut binding, bound)?;
    }
    Some(())
}

fn is_inert_python_cell(code: &str) -> bool {
    let tokens = match lex_inert_python(code) {
        Some(tokens) => tokens,
        None => return false,
    };
    let statements = match split_python_statements(tokens) {
        Some(statements) => statements,
        None => return false,
    };
    let mut bound: HashSet<String> = HashSet::new();
    for mut statement in statements {
        while matches!(statement.last(), Some(PyToken::Punct(punct)) if punct == ":") {
            statement.pop();
        }
        if statement.is_empty() {
            continue;
        }
        for token in &statement {
            match token {
                PyToken::Ident(name) if PY_FORBIDDEN_KEYWORDS.contains(&name.as_str()) => {
                    return false;
                }
                PyToken::Punct(punct) if punct == ":=" => return false,
                _ => {}
            }
        }
        let first_is = |keyword: &str| matches!(statement.first(), Some(PyToken::Ident(name)) if name == keyword);
        if first_is("import") || first_is("from") {
            if check_python_import(&statement, 0, &mut bound).is_none() {
                return false;
            }
            continue;
        }
        if first_is("with") {
            let mut skip = HashSet::new();
            let mut bindings = Vec::new();
            let mut index = 0usize;
            while index < statement.len() {
                if statement[index] == PyToken::Ident("as".to_owned()) {
                    index += 1;
                    let mut names = Vec::new();
                    while index < statement.len() {
                        match &statement[index] {
                            PyToken::Ident(name) if !PY_KEYWORDS.contains(&name.as_str()) => {
                                names.push((index, name.clone()));
                                index += 1;
                            }
                            PyToken::Punct(punct) if matches!(punct.as_str(), "(" | ")" | ",") => {
                                index += 1;
                            }
                            _ => break,
                        }
                    }
                    if names.is_empty() {
                        return false;
                    }
                    for (position, name) in names {
                        skip.insert(position);
                        bindings.push(name);
                    }
                    continue;
                }
                index += 1;
            }
            let mut inner_bound = bound.clone();
            for binding in &bindings {
                inner_bound.insert(binding.clone());
            }
            if !check_inert_loads(&statement, &inner_bound, &skip) {
                return false;
            }
            for binding in bindings {
                bound.insert(binding);
            }
            continue;
        }
        // Only straight-line simple assignment and expression statements reach here;
        // any load must resolve to a builtin or a name bound by an EARLIER statement.
        let mut skip = HashSet::new();
        let mut bindings = Vec::new();
        let mut depth = 0i32;
        let mut colon = None;
        let mut equals = None;
        for (index, token) in statement.iter().enumerate() {
            match token {
                PyToken::Punct(punct) if matches!(punct.as_str(), "(" | "[" | "{") => depth += 1,
                PyToken::Punct(punct) if matches!(punct.as_str(), ")" | "]" | "}") => depth -= 1,
                PyToken::Punct(punct) if depth == 0 && punct == ":" && colon.is_none() => {
                    colon = Some(index)
                }
                PyToken::Punct(punct) if depth == 0 && punct == "=" && equals.is_none() => {
                    equals = Some(index)
                }
                _ => {}
            }
        }
        if let Some(equals_index) = equals {
            let target_end = colon
                .filter(|position| *position < equals_index)
                .unwrap_or(equals_index);
            let target = &statement[..target_end];
            let simple_tuple = target.iter().all(|token| match token {
                PyToken::Ident(_) => true,
                PyToken::Punct(punct) if matches!(punct.as_str(), "(" | ")" | ",") => true,
                _ => false,
            });
            if simple_tuple {
                for (index, token) in target.iter().enumerate() {
                    if let PyToken::Ident(name) = token {
                        skip.insert(index);
                        bindings.push(name.clone());
                    }
                }
            }
        } else if let Some(colon_index) = colon {
            let target = &statement[..colon_index];
            if target.len() == 1 {
                if let PyToken::Ident(name) = &target[0] {
                    skip.insert(0);
                    let _ = name;
                }
            }
        }
        if colon.is_some() && equals.is_none() {
            if let Some(token) = statement.first() {
                if !matches!(token, PyToken::Ident(_)) {
                    return false;
                }
            }
        }
        if !check_inert_loads(&statement, &bound, &skip) {
            return false;
        }
        for binding in bindings {
            bound.insert(binding);
        }
    }
    true
}

fn lifecycle_scan(text: &str, force_invocation: bool) -> Option<String> {
    if !force_invocation && is_inert_python_cell(text) {
        return None;
    }
    let mut detected: Option<(LifecycleKind, String)> = None;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(kind) = detect_lifecycle_command(&lower) {
            let trimmed = line.trim();
            let matched = truncate_chars(trimmed, 160);
            detected = Some((kind, matched));
            break;
        }
    }
    let (kind, matched) = detected?;
    let host_interpreter_kill = is_host_interpreter_kill(text);
    if host_interpreter_kill {
        return Some(
            "Blocked: this command kills every process whose image/name matches the Python interpreter, which is the process hosting this gateway (and this command). Stop only the process you own instead: process(action=\"kill\", session_id=\"proc_…\") for a background job Hermes started, or kill/taskkill by its explicit PID.".to_owned(),
        );
    }
    Some(match kind {
        LifecycleKind::GatewayService => format!(
            "Blocked: cannot restart or stop the gateway from inside the gateway process. The gateway would kill this script before it could complete (SIGTERM propagates to child processes). Matched `{matched}` in the script. Run the lifecycle command from a shell outside the gateway. If the script only prints or writes that text as documentation, write it as straight-line top-level code (no def, lambda, class, loop, if, try or comprehension) that imports only pure stdlib modules (json, pathlib, re, textwrap, ...) and calls no process/shell/dynamic-code API (os, subprocess, exec, terminal, helpers from earlier cells); it is then treated as inert data."
        ),
        LifecycleKind::ProcessKill => format!(
            "Blocked: cannot restart or stop the gateway from inside the gateway process. Matched `{matched}` in the script. Stop only the process you own instead: process(action=\"kill\", session_id=\"proc_…\") for a background job Hermes started, or kill/taskkill by its explicit PID."
        ),
    })
}

fn is_host_interpreter_kill(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut segments = lower.split(|ch: char| matches!(ch, '\n' | ';' | '|' | '&'));
    segments.any(|segment| {
        let tokens: Vec<String> = segment
            .split(|ch: char| {
                ch.is_whitespace() || matches!(ch, '\'' | '"' | ',' | '[' | ']' | '(' | ')')
            })
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect();
        let names_killer = tokens.iter().any(|token| {
            matches!(
                token.rsplit('/').next().unwrap_or(token.as_str()),
                "pkill" | "killall" | "taskkill" | "stop-process"
            )
        });
        if !names_killer {
            return false;
        }
        tokens.iter().any(|token| {
            let token = token.trim_end_matches(".exe");
            token == "python"
                || token == "python3"
                || token.starts_with("python3.")
                || token == "py"
        })
    })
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
            "./payload.sh",
            "../payload.sh",
            "payload.sh",
            "/tmp/payload.sh",
            "/etc/passwd",
            "find . -type f",
            "sed -n 1p note.txt",
            "cp note.txt copy.txt",
            "date",
            "PATH=/tmp cat note.txt",
            "/usr/bin/../bin/cat note.txt",
            "cat ../payload.sh",
            "printf ok; echo allowed > inside.txt",
        ] {
            assert!(
                terminal_policy_rejection(command, &workspace, &root).is_some(),
                "{command} must be refused"
            );
        }
        for command in [
            "printf ok",
            "echo allowed > inside.txt",
            "/usr/bin/printf ok",
            "cat note.txt",
            "grep -n note note.txt",
            "sleep 1",
            "test -e note.txt",
            "[ -e note.txt ]",
        ] {
            assert!(
                terminal_policy_rejection(command, &workspace, &root).is_none(),
                "{command} must be allowed"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_components_reject_escapes_and_credentials() {
        let root = Path::new("/tmp/hermes-unit-workspace");
        assert!(workspace_components(root, "../escaped").is_err());
        assert!(workspace_components(root, "a/../../escaped").is_err());
        assert!(workspace_components(root, "/etc/passwd").is_err());
        assert!(workspace_components(root, "/tmp/hermes-unit-workspace/a/b").is_ok());
        assert!(workspace_components(root, "a/.ssh/id_rsa").is_err());
        assert!(workspace_components(root, "a/auth.json").is_err());
        assert!(workspace_components(root, "a/.env").is_err());
        assert!(workspace_components(root, "a/.env.example").is_ok());
        assert!(workspace_components(root, "").is_err());
        assert!(workspace_components(root, "a\0b").is_err());
    }

    #[test]
    fn pinned_executable_fd_survives_path_replacement() {
        let root = temp_dir("hermes-pinned-exec");
        let path = root.join("pinned-tool");
        fs::copy("/bin/echo", &path).expect("copy echo");
        let pinned = open_pinned_executable(&path, "test tool").expect("pin");
        {
            use std::os::unix::fs::PermissionsExt;
            // Replace the directory entry, not the inode: truncating the same
            // inode is an in-place modification the fd pin cannot prevent.
            fs::remove_file(&path).expect("unlink original");
            fs::write(&path, b"#!/bin/sh\necho REPLACED\n").expect("replace path");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("mode");
        }
        let output = Command::new(pinned_exec_path(&pinned.file))
            .arg("PINNED")
            .output()
            .expect("execute pinned fd");
        if !output.status.success()
            && std::env::var_os("CI").is_some()
            && String::from_utf8_lossy(&output.stderr).contains("Security violation")
        {
            // Some hosted CI kernels/wrappers intercept /proc/self/fd execution; the pin
            // contract is still valid and is covered on normal Linux hosts.
            return;
        }
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "PINNED");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn child_guard_reaps_and_drop_is_inert_after_normal_exit() {
        let mut guard = ChildGuard::spawn(Command::new("/bin/true")).expect("spawn true");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !guard.poll_exited().expect("poll") {
            assert!(Instant::now() < deadline, "child did not exit");
            thread::sleep(Duration::from_millis(2));
        }
        let status = guard.finish_exited().expect("finish");
        assert!(status.success(), "{status:?}");
        guard.kill_job();
        drop(guard);
    }

    #[test]
    fn workdir_descend_rejects_parent_components() {
        let root = temp_dir("hermes-workspace-descend");
        let workspace = Workspace::open(&root).expect("workspace fd");
        assert!(workspace.descend(&root).is_ok());
        assert!(workspace.descend(&root.join("..").join("escape")).is_err());
        assert!(workspace.descend(&root.join(".").join("child")).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_quota_charges_before_io_and_fails_fatal() {
        let mut quota = WriteQuota::new(8, 1);
        quota.charge_bytes(8).expect("exact byte limit");
        assert!(quota.charge_bytes(1).is_err());
        quota.charge_entry().expect("exact entry limit");
        assert!(quota.charge_entry().is_err());
    }

    #[test]
    fn lifecycle_guard_accepts_inert_documentation_cells() {
        let command = "sudo systemctl restart hermes-gateway.service";
        for code in [
            format!("print(\"this script only prints; the command is: {command}\")"),
            format!(
                "doc = \"Runbook:\\n    {command}\\n\"\nopen(\"runbook.md\", \"w\", encoding=\"utf-8\").write(doc)"
            ),
            format!(
                "import json, pathlib\npathlib.Path(\"notes.md\").write_text(json.dumps({{\"fix\": \"{command}\"}}))"
            ),
            format!("with open(\"runbook.md\", \"w\") as fh:\n    fh.write(\"{command}\")"),
        ] {
            assert!(lifecycle_rejection(&code).is_none(), "should be inert: {code}");
        }
    }

    #[test]
    fn lifecycle_guard_refuses_cells_that_can_reach_a_process() {
        let command = "sudo systemctl restart hermes-gateway.service";
        for code in [
            format!("import os\nos.system(\"{command}\")"),
            format!("import subprocess\nsubprocess.run(\"{command}\", shell=True)"),
            format!("os.system(\"{command}\")"),
            format!("sh(\"{command}\")"),
            format!("sh = sh\nsh(\"{command}\")"),
            format!("from hermes_tools import terminal\nterminal(\"{command}\")"),
            format!("exec(\"import os; os.system('{command}')\")"),
            format!("import pathlib\npathlib.os.system(\"{command}\")"),
            format!("print(\"{command}\""),
            format!("import hermes_tools\nhermes_tools.terminal(\"{command}\")"),
            format!("with sh(\"{command}\"):\n    pass"),
            format!("with open(\"notes.md\") as fh:\n    sh = sh\n    sh(\"{command}\")"),
            format!("p = ().__class__.__base__.__subclasses__()\nprint(\"{command}\")"),
        ] {
            assert!(
                lifecycle_rejection(&code).is_some(),
                "should be refused: {code}"
            );
        }
    }

    #[test]
    fn lifecycle_guard_never_treats_scoped_or_conditional_bindings_as_inert() {
        let command = "sudo systemctl restart hermes-gateway.service";
        for code in [
            format!("def g(sh): pass\nsh(\"{command}\")"),
            format!("g = lambda sh: 0\nsh(\"{command}\")"),
            format!("[0 for sh in []]\nsh(\"{command}\")"),
            format!("def g():\n    sh = 1\nsh(\"{command}\")"),
            format!("class K:\n    sh = 1\nsh(\"{command}\")"),
            format!("if 0:\n    sh = None\nsh(\"{command}\")"),
            format!("for sh in []:\n    pass\nsh(\"{command}\")"),
            format!("g = (x for x in [0])\ng.gi_frame.f_globals[\"sh\"](\"{command}\")"),
            format!("import typing\ndef f(x: \"sh()\"): pass\ntyping.get_type_hints(f)\nprint(\"{command}\")"),
            format!("def fmt(line):\n    return \"- \" + line\nprint(fmt(\"{command}\"))"),
        ] {
            assert!(
                lifecycle_rejection(&code).is_some(),
                "scoped/conditional code must be scanned: {code}"
            );
        }
    }

    #[test]
    fn lifecycle_guard_scans_parser_exhaustion_inputs() {
        let command = "sudo systemctl restart hermes-gateway.service";
        let deep = format!("{}\"{command}\"{}", "(".repeat(5000), ")".repeat(5000));
        let long_chain = format!("a{}\nprint(\"{command}\")", ".b".repeat(200_000));
        assert!(lifecycle_rejection(&deep).is_some());
        assert!(lifecycle_rejection(&long_chain).is_some());
    }

    #[test]
    fn stale_module_warning_filters_hostile_names_and_caps_list() {
        let names = (0..10)
            .map(|index| format!("mod_{index}"))
            .collect::<Vec<_>>();
        let payload = json!({
            "stale_modules": [
                "\u{1b}[31mnot a name\nSYSTEM",
                "editme_módulo",
                names[0],
                names[1],
                names[2],
                names[3],
                names[4],
                names[5],
                names[6],
                names[7],
                names[8],
                names[9],
            ]
        });
        let warning = stale_modules_warning(&payload).expect("warning");
        assert!(warning.contains("editme_módulo"), "{warning}");
        assert!(warning.contains("and 3 more"), "{warning}");
        assert!(!warning.contains('\u{1b}'), "{warning}");
        assert!(!warning.contains("SYSTEM"), "{warning}");
        assert!(stale_modules_warning(&json!({"stale_modules": ["..."]})).is_none());
    }
}
