//! Cron job execution: scripts and agent-backed prompt jobs.
//!
//! Scripts run in their own process group with the profile home in the
//! environment, the job's workdir (or the script's directory) as cwd, and a
//! bounded timeout. stdout/stderr are drained concurrently so a chatty child
//! cannot deadlock on a full pipe; the ledger keeps byte counts and a capped
//! tail. Cancellation checks the shared token every poll and kills the whole
//! process group.
//!
//! `no_agent` semantics follow the oracle: non-empty stdout is the delivery
//! payload, empty stdout is a silent success, and a non-zero exit or timeout
//! produces an error-alert payload. Agent jobs run through the crate's
//! [`Agent`] with the job's provider route and timeout.

use chrono::Utc;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::agent::{Agent, AgentToolOptions};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::ProviderRoute;
use crate::tools::Scope;

use super::cancel::{self, LiveRun};
use super::{agent_timeout, script_timeout, RunStatus};

const MAX_CAPTURE_BYTES: usize = 16 * 1024;
const MAX_TAIL_CHARS: usize = 2048;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(crate) struct ExecutionOutput {
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub error: Option<String>,
    pub delivery_payload: Option<String>,
    pub delivery_kind: String,
    pub silent: bool,
    stdout: String,
}

impl ExecutionOutput {
    pub fn failure(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            status: RunStatus::Error,
            exit_code: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            error: Some(message),
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: false,
            stdout: String::new(),
        }
    }

    fn cancelled() -> Self {
        Self {
            status: RunStatus::Cancelled,
            exit_code: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            error: Some(cancel::REASON.to_owned()),
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: true,
            stdout: String::new(),
        }
    }

    fn silent_success() -> Self {
        Self {
            status: RunStatus::Ok,
            exit_code: Some(0),
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            error: None,
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: true,
            stdout: String::new(),
        }
    }
}

/// Execute one job. `route` is the resolved provider route for agent jobs; it
/// is `None` for `no_agent` jobs and for the scheduler's route-resolution
/// failure path (which records an error without pretending to answer).
pub(crate) fn execute(
    home: &ProfileHome,
    job: &Map<String, Value>,
    extra_prompt: Option<&str>,
    route: Option<ProviderRoute>,
    live: &LiveRun,
) -> ExecutionOutput {
    let no_agent = job
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script = text_field(job, "script");

    let mut script_output: Option<ExecutionOutput> = None;
    if !script.trim().is_empty() {
        let output = run_script(home, script, job, live);
        if matches!(output.status, RunStatus::Cancelled | RunStatus::Timeout) {
            return if no_agent {
                no_agent_result(job, output)
            } else {
                output
            };
        }
        if no_agent {
            return no_agent_result(job, output);
        }
        script_output = Some(output);
    } else if no_agent {
        return ExecutionOutput::failure(
            "no_agent=True requires a script — with no agent and no script there is \
             nothing for the job to run.",
        );
    }

    if let Some(output) = &script_output {
        if output.status == RunStatus::Ok && is_wake_gate_false(&output.stdout) {
            return ExecutionOutput::silent_success();
        }
    }

    let Some(prompt) = build_prompt(job, script_output.as_ref(), extra_prompt) else {
        return ExecutionOutput::silent_success();
    };
    let Some(route) = route else {
        return ExecutionOutput::failure(
            "No provider route is configured for this cron job; the job was not run \
             and no answer was produced.",
        );
    };
    run_agent(home, job, &prompt, route, live)
}

fn no_agent_result(job: &Map<String, Value>, output: ExecutionOutput) -> ExecutionOutput {
    if matches!(output.status, RunStatus::Cancelled) {
        return output;
    }
    if output.status == RunStatus::Ok {
        let stdout = output.stdout.trim().to_owned();
        if stdout.is_empty() {
            return ExecutionOutput::silent_success();
        }
        let tail = tail_chars(&stdout, MAX_TAIL_CHARS);
        return ExecutionOutput {
            delivery_payload: Some(stdout.clone()),
            delivery_kind: "stdout".to_owned(),
            silent: false,
            stdout_tail: tail,
            stdout_bytes: output.stdout_bytes.max(stdout.len() as u64),
            ..output
        };
    }
    let name = text_field(job, "name").trim();
    let name = if name.is_empty() { "cron job" } else { name };
    let detail = output
        .error
        .clone()
        .unwrap_or_else(|| "script failed".to_owned());
    let alert = format!(
        "⚠ Cron watchdog '{name}' script failed\n\n{detail}\n\nTime: {}",
        Utc::now().to_rfc3339()
    );
    ExecutionOutput {
        delivery_payload: Some(alert),
        delivery_kind: "error_alert".to_owned(),
        silent: false,
        ..output
    }
}

fn build_prompt(
    job: &Map<String, Value>,
    script: Option<&ExecutionOutput>,
    extra_prompt: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let skills = canonical_skills(job);
    if !skills.is_empty() {
        parts.push(format!(
            "Use the skill_view tool to load these skills before answering: {}.",
            skills.join(", ")
        ));
    }
    let prompt = text_field(job, "prompt").trim();
    if !prompt.is_empty() {
        parts.push(prompt.to_owned());
    }
    if let Some(output) = script {
        let context = if output.status == RunStatus::Ok {
            output.stdout.trim()
        } else {
            output.error.as_deref().unwrap_or("")
        };
        if !context.is_empty() {
            parts.push(format!(
                "Pre-run script output for this run (context, not a user message):\n{context}"
            ));
        }
    }
    if let Some(extra) = extra_prompt
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!(
            "Additional context for this run (transient, not stored):\n{extra}"
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn run_agent(
    home: &ProfileHome,
    job: &Map<String, Value>,
    prompt: &str,
    route: ProviderRoute,
    live: &LiveRun,
) -> ExecutionOutput {
    let agent = match Agent::open(home.clone(), route) {
        Ok(agent) => agent,
        Err(error) => {
            return ExecutionOutput::failure(format!("cannot open the cron agent: {error}"))
        }
    };
    let mut options = AgentToolOptions::default();
    options.scope = Scope::Local;
    options.cancel = Some(live.cancel.clone());
    options.deadline = agent_timeout(job).map(|timeout| Instant::now() + timeout);
    let title = {
        let name = text_field(job, "name").trim();
        if name.is_empty() {
            "Cron job".to_owned()
        } else {
            format!("Cron: {name}")
        }
    };
    match agent.chat_with_tools_options(prompt, None, Some(&title), &options) {
        Ok((_session, content)) => {
            if live.is_cancelled() {
                return ExecutionOutput::cancelled();
            }
            let content = content.trim().to_owned();
            let silent = content.is_empty();
            ExecutionOutput {
                status: RunStatus::Ok,
                exit_code: None,
                stdout_bytes: content.len() as u64,
                stderr_bytes: 0,
                stdout_tail: tail_chars(&content, MAX_TAIL_CHARS),
                stderr_tail: String::new(),
                error: None,
                delivery_payload: (!silent).then(|| content.clone()),
                delivery_kind: if silent { "none" } else { "agent_response" }.to_owned(),
                silent,
                stdout: content,
            }
        }
        Err(error) => {
            if live.is_cancelled() {
                return ExecutionOutput::cancelled();
            }
            let deadline_hit = matches!(error, AppError::Deadline(_))
                || options
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline);
            if deadline_hit {
                let mut output = ExecutionOutput::failure(format!("Agent run timed out: {error}"));
                output.status = RunStatus::Timeout;
                return output;
            }
            ExecutionOutput::failure(format!("Agent run failed: {error}"))
        }
    }
}

// ── Script execution ───────────────────────────────────────────────────────

fn run_script(
    home: &ProfileHome,
    script: &str,
    job: &Map<String, Value>,
    live: &LiveRun,
) -> ExecutionOutput {
    let path = match resolve_script_path(home, script) {
        Ok(path) => path,
        Err(error) => return ExecutionOutput::failure(error),
    };
    let argv = match script_argv(job, &path) {
        Ok(argv) => argv,
        Err(error) => return ExecutionOutput::failure(error),
    };
    if live.is_cancelled() {
        return ExecutionOutput::cancelled();
    }

    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HERMES_HOME", &home.home)
        .env("HERMEX_HOME", &home.home)
        .env("HERMES_PROFILE", &home.name);
    let cwd = configured_workdir(job).or_else(|| path.parent().map(Path::to_path_buf));
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ExecutionOutput::failure(format!(
                "Script execution failed: cannot start {}: {error}",
                path.display()
            ))
        }
    };
    let pid = child.id();
    live.set_pid(pid);
    let stdout_reader = child.stdout.take().map(spawn_reader);
    let stderr_reader = child.stderr.take().map(spawn_reader);

    let deadline = Instant::now() + script_timeout(job);
    let mut timed_out = false;
    let mut cancelled = false;
    let exit_status = loop {
        if live.is_cancelled() {
            cancelled = true;
            terminate(&mut child, pid);
            break child.wait().ok();
        }
        if Instant::now() >= deadline {
            timed_out = true;
            terminate(&mut child, pid);
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(_) => {
                terminate(&mut child, pid);
                break child.wait().ok();
            }
        }
    };
    let (stdout_bytes, stdout_kept) = join_reader(stdout_reader);
    let (stderr_bytes, stderr_kept) = join_reader(stderr_reader);
    let stdout_text = String::from_utf8_lossy(&stdout_kept);
    let stderr_text = String::from_utf8_lossy(&stderr_kept);
    let stdout = stdout_text.trim().to_owned();
    let stderr = stderr_text.trim().to_owned();
    let stdout_tail = tail_chars(&stdout, MAX_TAIL_CHARS);
    let stderr_tail = tail_chars(&stderr, MAX_TAIL_CHARS);

    if cancelled {
        return ExecutionOutput {
            status: RunStatus::Cancelled,
            exit_code: exit_status.as_ref().and_then(|status| status.code()),
            stdout_bytes,
            stderr_bytes,
            stdout_tail,
            stderr_tail,
            error: Some(cancel::REASON.to_owned()),
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: true,
            stdout,
        };
    }

    if timed_out {
        return ExecutionOutput {
            status: RunStatus::Timeout,
            exit_code: exit_status.as_ref().and_then(|status| status.code()),
            stdout_bytes,
            stderr_bytes,
            stdout_tail,
            stderr_tail,
            error: Some(format!(
                "Script timed out after {}s: {}",
                script_timeout(job).as_secs(),
                path.display()
            )),
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: false,
            stdout,
        };
    }

    let code = exit_status.as_ref().and_then(|status| status.code());
    let success = exit_status.as_ref().is_some_and(|status| status.success());
    if success {
        return ExecutionOutput {
            status: RunStatus::Ok,
            exit_code: code,
            stdout_bytes,
            stderr_bytes,
            stdout_tail,
            stderr_tail,
            error: None,
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: stdout.is_empty(),
            stdout,
        };
    }

    let mut parts = Vec::new();
    match code {
        Some(code) => parts.push(format!("Script exited with code {code}")),
        None => parts.push("Script terminated by a signal".to_owned()),
    }
    if !stderr.is_empty() {
        parts.push(format!("stderr:\n{stderr}"));
    }
    if !stdout.is_empty() {
        parts.push(format!("stdout:\n{stdout}"));
    }
    ExecutionOutput {
        status: RunStatus::Error,
        exit_code: code,
        stdout_bytes,
        stderr_bytes,
        stdout_tail,
        stderr_tail,
        error: Some(parts.join("\n")),
        delivery_payload: None,
        delivery_kind: "none".to_owned(),
        silent: false,
        stdout,
    }
}

fn terminate(_child: &mut Child, pid: u32) {
    cancel::terminate_process_group(pid);
    #[cfg(windows)]
    {
        let pid = pid.to_string();
        let _ = crate::util::hidden_command("taskkill")
            .args(["/PID", pid.as_str(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = _child.kill();
    }
}

fn resolve_script_path(home: &ProfileHome, script: &str) -> Result<PathBuf, String> {
    let raw = script.trim();
    if raw.is_empty() {
        return Err("cron job has no script configured".to_owned());
    }
    if raw.starts_with('/') || raw.starts_with('~') || raw.as_bytes().get(1) == Some(&b':') {
        return Err(format!(
            "Blocked: script path must be relative to {}/scripts/: {raw:?}",
            home.home.display()
        ));
    }
    if raw.contains('\\') || raw.chars().any(char::is_control) {
        return Err(format!(
            "Blocked: script path escapes the scripts directory via traversal: {raw:?}"
        ));
    }
    let relative = Path::new(raw);
    if relative.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) | Component::CurDir
        )
    }) {
        return Err(format!(
            "Blocked: script path escapes the scripts directory via traversal: {raw:?}"
        ));
    }
    let scripts = home.home.join("scripts");
    let canonical_root = scripts.canonicalize().map_err(|error| {
        format!(
            "Script not found: {}. Cron scripts are looked up only in this profile's \
             folder ({}): {error}",
            scripts.join(raw).display(),
            scripts.display()
        )
    })?;
    let path = scripts.join(raw).canonicalize().map_err(|error| {
        format!(
            "Script not found: {}. Cron scripts are looked up only in this profile's \
             folder ({}): {error}",
            scripts.join(raw).display(),
            scripts.display()
        )
    })?;
    if !path.starts_with(&canonical_root) {
        return Err(format!(
            "Blocked: script path resolves outside the scripts directory ({}): {raw:?}",
            canonical_root.display()
        ));
    }
    if !path.is_file() {
        return Err(format!("Script path is not a file: {}", path.display()));
    }
    Ok(path)
}

fn script_argv(job: &Map<String, Value>, path: &Path) -> Result<Vec<String>, String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "sh" || extension == "bash" {
        return Ok(vec![bash_interpreter()?, bash_script_path(path)?]);
    }
    let rendered = rendered_script_path(path)?;
    if let Some(interpreter) = job
        .get("interpreter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(vec![interpreter.to_owned(), rendered]);
    }
    #[cfg(windows)]
    {
        match extension.as_str() {
            "ps1" => {
                return Ok(vec![
                    "powershell.exe".to_owned(),
                    "-NoLogo".to_owned(),
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-ExecutionPolicy".to_owned(),
                    "Bypass".to_owned(),
                    "-File".to_owned(),
                    rendered.clone(),
                ]);
            }
            "cmd" | "bat" => {
                return Ok(vec![
                    "cmd.exe".to_owned(),
                    "/D".to_owned(),
                    "/S".to_owned(),
                    "/C".to_owned(),
                    rendered.clone(),
                ]);
            }
            _ => {}
        }
    }
    Ok(vec![python_interpreter()?, rendered])
}

fn rendered_script_path(path: &Path) -> Result<String, String> {
    let Some(text) = path.to_str() else {
        return Err(format!(
            "Script path is not valid UTF-8: {}",
            path.display()
        ));
    };
    #[cfg(windows)]
    {
        // `canonicalize` returns a verbatim `\\?\` path; strip it so Python,
        // PowerShell, and cmd all receive an ordinary drive/UNC path.
        if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
            return Ok(format!("\\\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            return Ok(rest.to_owned());
        }
    }
    Ok(text.to_owned())
}

fn bash_script_path(path: &Path) -> Result<String, String> {
    let rendered = rendered_script_path(path)?;
    #[cfg(windows)]
    {
        // Git Bash (MSYS) accepts drive paths with forward slashes directly.
        return Ok(rendered.replace('\\', "/"));
    }
    #[cfg(not(windows))]
    {
        Ok(rendered)
    }
}

fn bash_interpreter() -> Result<String, String> {
    #[cfg(windows)]
    {
        windows_bash()
            .map(|path| path.to_string_lossy().into_owned())
            .ok_or_else(|| {
                "Cannot run .sh/.bash script: bash was not found. WSL's bash is not usable \
                 on Windows; install Git for Windows (Git Bash) or use a Python (.py) script."
                    .to_owned()
            })
    }
    #[cfg(not(windows))]
    {
        Ok("bash".to_owned())
    }
}

fn python_interpreter() -> Result<String, String> {
    #[cfg(windows)]
    {
        windows_python()
            .map(|path| path.to_string_lossy().into_owned())
            .ok_or_else(|| {
                "Cannot run Python cron script: no Python interpreter was found (looked for \
                 py.exe, python.exe, and python3.exe on PATH). Install Python or set the \
                 job interpreter."
                    .to_owned()
            })
    }
    #[cfg(not(windows))]
    {
        Ok("python3".to_owned())
    }
}

#[cfg(windows)]
fn find_program_on_path(candidates: &[&str], accept: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        // Microsoft Store execution aliases open the Store instead of running.
        if directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("WindowsApps"))
        {
            continue;
        }
        for candidate in candidates {
            let program = directory.join(candidate);
            if program.is_file() && accept(&program) {
                return Some(program);
            }
        }
    }
    None
}

#[cfg(windows)]
fn windows_python() -> Option<PathBuf> {
    find_program_on_path(&["python.exe", "python3.exe", "py.exe"], |_| true)
}

#[cfg(windows)]
fn windows_bash() -> Option<PathBuf> {
    if let Some(program) = find_program_on_path(&["bash.exe"], |program| !is_wsl_bash(program)) {
        return Some(program);
    }
    let mut git_roots = Vec::new();
    for variable in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(root) = std::env::var_os(variable) {
            git_roots.push(PathBuf::from(root).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        git_roots.push(PathBuf::from(local).join("Programs").join("Git"));
    }
    for root in git_roots {
        for candidate in [
            root.join("bin").join("bash.exe"),
            root.join("usr").join("bin").join("bash.exe"),
        ] {
            if candidate.is_file() && !is_wsl_bash(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
fn is_wsl_bash(path: &Path) -> bool {
    let Some(parent) = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    parent.eq_ignore_ascii_case("System32") || parent.eq_ignore_ascii_case("SysWOW64")
}

fn configured_workdir(job: &Map<String, Value>) -> Option<PathBuf> {
    let raw = job.get("workdir").and_then(Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_dir().then_some(path)
}

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<(u64, Vec<u8>)> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        let mut total = 0u64;
        let mut kept: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    total = total.saturating_add(read as u64);
                    kept.extend_from_slice(&buffer[..read]);
                    if kept.len() > MAX_CAPTURE_BYTES {
                        let excess = kept.len() - MAX_CAPTURE_BYTES;
                        kept.drain(..excess);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        (total, kept)
    })
}

fn join_reader(handle: Option<thread::JoinHandle<(u64, Vec<u8>)>>) -> (u64, Vec<u8>) {
    match handle {
        Some(handle) => handle.join().unwrap_or((0, Vec::new())),
        None => (0, Vec::new()),
    }
}

fn is_wake_gate_false(stdout: &str) -> bool {
    stdout.trim().eq_ignore_ascii_case("wakeAgent=false")
}

fn canonical_skills(job: &Map<String, Value>) -> Vec<String> {
    let value = match job.get("skills") {
        Some(Value::Array(items)) => items.iter().collect::<Vec<_>>(),
        _ => job.get("skill").into_iter().collect::<Vec<_>>(),
    };
    let mut skills = Vec::new();
    for item in value {
        let Some(skill) = item.as_str() else {
            continue;
        };
        let skill = skill.trim();
        if !skill.is_empty() && !skills.iter().any(|existing| existing == skill) {
            skills.push(skill.to_owned());
        }
    }
    skills
}

fn text_field<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let skip = text.chars().count() - max_chars;
    text.chars().skip(skip).collect()
}
