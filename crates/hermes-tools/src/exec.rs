//! Run a shell command with the workspace as its working directory.
//!
//! The shell program and prefix (`cmd.exe /C` or `sh -c`) come from [`ExecShell`].
//! Output is capped per stream. On timeout the process tree is terminated via the
//! Windows job object and `taskkill /T`, so a sleeping grandchild is not left behind.

use crate::jail;
use crate::outcome::{self, failure, invalid, success};
use crate::runtime::block_on;
use crate::shell::{self, ExecShell};
use crate::winutil;
use crate::ToolContext;
use crate::{Tool, ToolDispatchError};
use async_trait::async_trait;
use hermes_core::tool_contract::{ResultMetadata, ToolCall, ToolDefinition, ToolResult};
use serde_json::json;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TOOL: &str = "exec";
/// Captured stdout and stderr are each capped at 100 KiB. Further bytes are discarded.
pub const STREAM_BYTE_CAP: usize = 100 * 1024;

#[derive(Debug, Clone)]
pub struct ExecTool {
    shell: ExecShell,
}

impl ExecTool {
    pub fn new(shell: ExecShell) -> Self {
        Self { shell }
    }

    pub fn shell(&self) -> &ExecShell {
        &self.shell
    }
}

#[async_trait]
impl Tool for ExecTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            TOOL,
            "Run a shell command with the workspace as the working directory. stdout and stderr are captured and the exit status is returned. Refuses when writes are disabled.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": {"type": "string", "description": "Command line passed to the configured shell"}
                }
            }),
        )
        .expect("exec definition is valid")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let call_id = call.id.clone();
        let arguments = call.arguments.clone();
        let workspace = ctx.workspace.clone();
        let timeout = ctx.timeout;
        let write_allowed = ctx.write_allowed;
        let shell = self.shell.clone();
        block_on(TOOL, move || {
            exec_command(
                &shell,
                &call_id,
                &arguments,
                &workspace,
                timeout,
                write_allowed,
            )
        })
        .await
    }
}

fn exec_command(
    shell: &ExecShell,
    call_id: &str,
    arguments: &serde_json::Value,
    workspace: &std::path::Path,
    timeout: Duration,
    write_allowed: bool,
) -> Result<ToolResult, ToolDispatchError> {
    let args = crate::args::Arguments::parse(TOOL, arguments)?;
    args.reject_unknown(TOOL, &["command"])?;
    let command = args.require_str(TOOL, "command")?;
    if command.trim().is_empty() {
        return Err(invalid(TOOL, "command must not be empty"));
    }
    if shell.program().as_os_str().is_empty() {
        return Err(invalid(TOOL, "exec shell program is empty"));
    }
    // Refuse before spawning so a disabled exec cannot create files or processes.
    if !write_allowed {
        return Err(invalid(
            TOOL,
            "writes are disabled for this context; exec did not run the command",
        ));
    }

    let resolved =
        jail::canonicalize_workspace(workspace).map_err(|error| jail::map_resolve(TOOL, error))?;
    let cwd = jail::strip_verbatim(&resolved);
    let started = Instant::now();
    let finished = run_command(shell, &command, &cwd, timeout)
        .map_err(|message| outcome::execution(TOOL, message))?;
    render_result(call_id, &finished, started.elapsed())
}

struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
    total: u64,
}

struct Finished {
    timed_out: bool,
    exit_code: Option<i32>,
    stdout: Captured,
    stderr: Captured,
}

fn run_command(
    shell: &ExecShell,
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
) -> Result<Finished, String> {
    if timeout.is_zero() {
        return Ok(Finished {
            timed_out: true,
            exit_code: None,
            stdout: empty_capture(),
            stderr: empty_capture(),
        });
    }

    let mut process = Command::new(shell.program());
    process.args(shell.args());
    process.arg(command);
    process.current_dir(cwd);
    process.stdin(Stdio::null());
    process.stdout(Stdio::piped());
    process.stderr(Stdio::piped());
    shell::configure_command(&mut process, shell.program(), cwd);
    prepare_process(&mut process);

    let mut child = process
        .spawn()
        .map_err(|error| format!("failed to spawn shell: {error}"))?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_rx = spawn_reader(stdout);
    let stderr_rx = spawn_reader(stderr);

    #[cfg(windows)]
    let job: Option<JobHandle> = winutil::Job::create();
    #[cfg(not(windows))]
    let job: Option<JobHandle> = None;
    // The shell is still suspended. If it cannot be placed in a job, kill it
    // before resume so a later timeout cannot leave an MSYS grandchild behind.
    // taskkill /T does not reach those grandchildren; TerminateJobObject does.
    #[cfg(windows)]
    if !job.as_ref().is_some_and(|job| job.assign_pid(pid)) {
        kill_tree(pid, job.as_ref(), &mut child);
        let _ = recv_capture(stdout_rx);
        let _ = recv_capture(stderr_rx);
        drop(job);
        return Err(
            "failed to assign the shell to a job object; the command was not started".to_string(),
        );
    }

    if let Err(error) = winutil::resume_process(pid) {
        kill_tree(pid, job_ref(&job), &mut child);
        let _ = recv_capture(stdout_rx);
        let _ = recv_capture(stderr_rx);
        return Err(error);
    }

    let status = wait_timeout(&mut child, timeout)
        .map_err(|error| format!("failed while waiting for the command: {error}"))?;
    let timed_out = status.is_none();
    if timed_out {
        kill_tree(pid, job_ref(&job), &mut child);
        let _ = wait_timeout(&mut child, Duration::from_secs(2));
    }
    let stdout = recv_capture(stdout_rx);
    let stderr = recv_capture(stderr_rx);
    // The job drops here and kills any grandchild still assigned to it.
    #[cfg(windows)]
    drop(job);
    #[cfg(not(windows))]
    let _ = job;
    Ok(Finished {
        timed_out,
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
    })
}

/// Platform handle used to terminate a whole process tree.
///
/// Windows gets a kill-on-close job object. Other platforms use the process
/// group created by `prepare_process`, so the handle itself is empty and
/// `taskkill_tree` signals the group.
#[cfg(windows)]
type JobHandle = winutil::Job;
#[cfg(not(windows))]
type JobHandle = ();

#[cfg(windows)]
fn job_ref(job: &Option<JobHandle>) -> Option<&JobHandle> {
    job.as_ref()
}

#[cfg(not(windows))]
fn job_ref(_job: &Option<JobHandle>) -> Option<&JobHandle> {
    None
}

#[cfg(windows)]
fn prepare_process(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(winutil::creation_flags());
}

#[cfg(unix)]
fn prepare_process(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(any(windows, unix)))]
fn prepare_process(_command: &mut Command) {}

fn kill_tree(pid: u32, job: Option<&JobHandle>, child: &mut Child) {
    #[cfg(windows)]
    if let Some(job) = job {
        job.terminate();
    }
    #[cfg(not(windows))]
    let _ = job;
    winutil::taskkill_tree(pid);
    let _ = child.kill();
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_reader(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Captured> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let captured = match pipe {
            Some(pipe) => read_capped(pipe, STREAM_BYTE_CAP),
            None => empty_capture(),
        };
        let _ = tx.send(captured);
    });
    rx
}

fn recv_capture(rx: mpsc::Receiver<Captured>) -> Captured {
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or(Captured {
        bytes: Vec::new(),
        truncated: true,
        total: 0,
    })
}

fn read_capped(mut reader: impl Read, cap: usize) -> Captured {
    let mut bytes = Vec::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                total = total.saturating_add(count as u64);
                if bytes.len() < cap {
                    let room = cap - bytes.len();
                    if count > room {
                        bytes.extend_from_slice(&buffer[..room]);
                    } else {
                        bytes.extend_from_slice(&buffer[..count]);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    Captured {
        truncated: total > bytes.len() as u64,
        bytes,
        total,
    }
}

fn empty_capture() -> Captured {
    Captured {
        bytes: Vec::new(),
        truncated: false,
        total: 0,
    }
}

fn render_result(
    call_id: &str,
    finished: &Finished,
    elapsed: Duration,
) -> Result<ToolResult, ToolDispatchError> {
    let stdout = String::from_utf8_lossy(&finished.stdout.bytes).into_owned();
    let stderr = String::from_utf8_lossy(&finished.stderr.bytes).into_owned();
    let truncated = finished.stdout.truncated || finished.stderr.truncated;
    let mut metadata = ResultMetadata {
        content_type: Some("text/plain".into()),
        truncated,
        bytes: Some(finished.stdout.total.saturating_add(finished.stderr.total)),
        duration_ms: Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
        exit_code: finished.exit_code,
        ..ResultMetadata::default()
    };
    metadata
        .extensions
        .insert("stdout_truncated".into(), json!(finished.stdout.truncated));
    metadata
        .extensions
        .insert("stderr_truncated".into(), json!(finished.stderr.truncated));
    let body = render_body(finished.exit_code, truncated, &stdout, &stderr);
    if finished.timed_out {
        metadata.extensions.insert("timed_out".into(), json!(true));
        metadata.exit_code = None;
        let message = format!("command timed out after {}ms\n{body}", elapsed.as_millis());
        return failure(TOOL, call_id, "timeout", message, true, metadata);
    }
    success(TOOL, call_id, body, metadata)
}

fn render_body(exit_code: Option<i32>, truncated: bool, stdout: &str, stderr: &str) -> String {
    let mut body = String::new();
    if let Some(code) = exit_code {
        body.push_str(&format!("[exit {code}]\n"));
    }
    if truncated {
        body.push_str("[truncated]\n");
    }
    body.push_str("[stdout]\n");
    body.push_str(stdout);
    if !stdout.is_empty() && !stdout.ends_with('\n') {
        body.push('\n');
    }
    body.push_str("[stderr]\n");
    body.push_str(stderr);
    body
}
