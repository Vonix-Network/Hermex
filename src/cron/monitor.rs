//! Monitor-mode cron support and the per-job durable notepad.
//!
//! A monitor job attaches a cheap source (`monitor_script` / `monitor_url`) to
//! an agent-backed cron job. Each tick runs the source FIRST and hashes its
//! output (SHA-256 over the exact UTF-8 bytes) against the hash from the last
//! agent-triggering tick: unchanged output suppresses the agent run (a silent
//! `no_change` tick), changed output (or the first run) produces a context
//! block injected into the prompt, and a source failure is an error alert —
//! never a change, and the stored hash is left untouched.
//!
//! State mirrors `cron/monitor.py`: `job["monitor_state"]` in `jobs.json`
//! (hash + `last_changed_at`) and
//! `<profile HERMES_HOME>/cron/output/<job_id>/monitor_last_output.txt` (the
//! snapshot used for the diff).
//!
//! The notepad submodule ports `cron/notepad.py`: a profile-local SQLite KV
//! store at `cron/notepad.db` whose non-empty rendering is prepended to the
//! job prompt on each run.

use chrono::Utc;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{profile_zone, store, Zone};
use crate::home::ProfileHome;

/// Prompt-injection caps, mirroring the oracle.
pub const MAX_DIFF_CHARS: usize = 4000;
pub const MAX_OUTPUT_CHARS: usize = 8000;
pub const URL_TIMEOUT_SECONDS: u64 = 30;
pub const MAX_URL_BYTES: usize = 262_144;
pub const MAX_URL_REDIRECTS: usize = 5;

/// Defensive bound on a monitor script's captured stdout.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;

const SNAPSHOT_FILENAME: &str = "monitor_last_output.txt";
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Result of one monitor-source evaluation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorOutcome {
    pub ok: bool,
    pub changed: bool,
    pub first_run: bool,
    pub context_block: Option<String>,
    pub error: Option<String>,
}

/// Hash the monitor output as exact UTF-8 bytes (no normalization).
pub fn hash_monitor_output(output: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(output.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// True when the job attaches a monitor source.
pub fn job_has_monitor(job: &Map<String, Value>) -> bool {
    !field(job, "monitor_script").is_empty() || !field(job, "monitor_url").is_empty()
}

fn field<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

/// Run the monitor source and decide whether the agent should run.
///
/// On change (or the first run) the new hash + snapshot are persisted BEFORE
/// the agent runs — detection time is the state boundary, so a failed agent
/// run does not re-alert on the same content forever. On failure nothing is
/// persisted.
pub fn check_monitor(home: &ProfileHome, job: &Map<String, Value>) -> MonitorOutcome {
    let ok_output = run_monitor_source(home, job);
    let output = match ok_output {
        Ok(output) => output,
        Err(error) => {
            return MonitorOutcome {
                ok: false,
                error: Some(error),
                ..MonitorOutcome::default()
            }
        }
    };

    let new_hash = hash_monitor_output(&output);
    let job_id = job.get("id").and_then(Value::as_str).unwrap_or("");
    let last_hash = job
        .get("monitor_state")
        .and_then(Value::as_object)
        .and_then(|state| state.get("last_output_hash"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if let Some(last_hash) = &last_hash {
        if *last_hash == new_hash {
            return MonitorOutcome {
                ok: true,
                changed: false,
                ..MonitorOutcome::default()
            };
        }
    }

    let first_run = last_hash.is_none();
    let old_output = if first_run {
        String::new()
    } else {
        read_last_output(home, job_id)
    };

    let shown_output = clip(&output, MAX_OUTPUT_CHARS, "output");
    let current = format!("### Current output\n\n```\n{shown_output}\n```");
    let context_block = if first_run {
        format!(
            "## Monitor Baseline (first run)\n\n\
             This is the first observation of the monitored source — there is \
             no previous output to diff against.\n\n{current}"
        )
    } else {
        let diff = build_monitor_diff(&old_output, &output);
        format!(
            "## MONITOR CHANGE DETECTED\n\n\
             The monitored source's output changed since the last run.\n\n\
             ### Diff (previous → current)\n\n```diff\n{diff}\n```\n\n{current}"
        )
    };

    write_last_output(home, job_id, &output);
    persist_monitor_state(home, job_id, &new_hash);
    MonitorOutcome {
        ok: true,
        changed: true,
        first_run,
        context_block: Some(context_block),
        error: None,
    }
}

/// Failure alert text the run ledger delivers (never silently swallowed).
pub fn failure_alert(job_name: &str, error: &str, zone: &Zone) -> String {
    let stamp = match zone {
        Zone::Named(tz) => Utc::now()
            .with_timezone(tz)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        Zone::Local => Utc::now()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    };
    format!("⚠ Cron monitor '{job_name}' source failed\n\n{error}\n\nTime: {stamp}")
}

fn clip(text: &str, max_chars: usize, label: &str) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\n... [{label} truncated]")
}

fn snapshot_dir(home: &ProfileHome, job_id: &str) -> PathBuf {
    home.home.join("cron").join("output").join(job_id)
}

fn read_last_output(home: &ProfileHome, job_id: &str) -> String {
    let path = snapshot_dir(home, job_id).join(SNAPSHOT_FILENAME);
    match store::read_bounded_text(&path, MAX_SCRIPT_BYTES) {
        Ok(Some(text)) => text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
        _ => String::new(),
    }
}

fn write_last_output(home: &ProfileHome, job_id: &str, output: &str) {
    if job_id.is_empty() {
        return;
    }
    let dir = snapshot_dir(home, job_id);
    let cron = home.home.join("cron");
    let output_root = cron.join("output");
    if store::ensure_private_dir(&cron).is_err()
        || store::ensure_private_dir(&output_root).is_err()
        || store::ensure_private_dir(&dir).is_err()
    {
        return;
    }
    let path = dir.join(SNAPSHOT_FILENAME);
    if fs::write(&path, output).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

fn persist_monitor_state(home: &ProfileHome, job_id: &str, hash: &str) {
    if job_id.is_empty() {
        return;
    }
    let Ok(_guard) = store::store_guard(home) else {
        return;
    };
    let Ok(mut jobs) = store::read_jobs(home) else {
        return;
    };
    let zone = profile_zone(home);
    let changed_at = zone.format_iso(Utc::now());
    let mut found = false;
    for job in jobs.iter_mut() {
        if job.get("id").and_then(Value::as_str) == Some(job_id) {
            job.insert(
                "monitor_state".to_owned(),
                json!({
                    "last_output_hash": hash,
                    "last_changed_at": changed_at,
                }),
            );
            found = true;
        }
    }
    if found {
        let _ = store::save_jobs(home, &jobs);
    }
}

// ── Monitor sources ────────────────────────────────────────────────────────

/// Run the job's monitor source (script or URL). `Ok(output)` is the source's
/// exact output; `Err(message)` is caller-facing failure copy.
fn run_monitor_source(home: &ProfileHome, job: &Map<String, Value>) -> Result<String, String> {
    let monitor_script = field(job, "monitor_script");
    if !monitor_script.is_empty() {
        return run_monitor_script(home, job, monitor_script);
    }
    let monitor_url = field(job, "monitor_url");
    if !monitor_url.is_empty() {
        return fetch_monitor_url(home, monitor_url);
    }
    Err("monitor job has neither monitor_script nor monitor_url".to_owned())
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

fn render_script_path(path: &Path) -> Result<String, String> {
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

fn script_argv(job: &Map<String, Value>, path: &Path) -> Result<Vec<String>, String> {
    let rendered = render_script_path(path)?;
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "sh" || extension == "bash" {
        #[cfg(windows)]
        {
            let bash = resolve_windows_bash().ok_or_else(|| {
                let name = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or(rendered.as_str());
                format!(
                    "Cannot run .sh/.bash script '{name}': bash not found on PATH. \
                     On Windows, install Git for Windows (which ships Git Bash) or \
                     rewrite the script as Python (.py)."
                )
            })?;
            return Ok(vec![bash, rendered.replace('\\', "/")]);
        }
        #[cfg(not(windows))]
        {
            return Ok(vec!["bash".to_owned(), rendered]);
        }
    }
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
        if extension == "cmd" || extension == "bat" {
            return Ok(vec![
                "cmd.exe".to_owned(),
                "/D".to_owned(),
                "/S".to_owned(),
                "/C".to_owned(),
                rendered,
            ]);
        }
    }
    #[cfg(windows)]
    let python = "python";
    #[cfg(not(windows))]
    let python = "python3";
    Ok(vec![python.to_owned(), rendered])
}

#[cfg(windows)]
fn resolve_windows_bash() -> Option<String> {
    let mut candidates = Vec::new();
    for variable in [
        "ProgramFiles",
        "ProgramW6432",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
    ] {
        let Some(base) = std::env::var_os(variable) else {
            continue;
        };
        let base = PathBuf::from(base);
        for relative in [
            "Git/bin/bash.exe",
            "Git/usr/bin/bash.exe",
            "Programs/Git/bin/bash.exe",
            "Programs/Git/usr/bin/bash.exe",
        ] {
            candidates.push(base.join(relative));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let lower = directory.to_string_lossy().to_ascii_lowercase();
            if lower.contains("\\windows\\system32") || lower.contains("\\microsoft\\windowsapps") {
                continue;
            }
            candidates.push(directory.join("bash.exe"));
            if let Some(parent) = directory.parent() {
                candidates.push(parent.join("bin/bash.exe"));
                candidates.push(parent.join("usr/bin/bash.exe"));
            }
        }
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

fn script_command(argv: &[String]) -> Command {
    #[cfg(windows)]
    {
        if argv.len() == 5 && argv[0].eq_ignore_ascii_case("cmd.exe") {
            use std::os::windows::process::CommandExt;
            let mut command = Command::new("cmd.exe");
            command.raw_arg(format!("/D /S /C \"\"{}\"\"", argv[4]));
            return command;
        }
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

fn run_monitor_script(
    home: &ProfileHome,
    job: &Map<String, Value>,
    script: &str,
) -> Result<String, String> {
    let path = resolve_script_path(home, script)?;
    let argv = script_argv(job, &path)?;
    let mut command = script_command(&argv);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HERMES_HOME", &home.home)
        .env("HERMEX_HOME", &home.home)
        .env("HERMES_PROFILE", &home.name);
    let cwd = job
        .get("workdir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| path.parent().map(Path::to_path_buf));
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        format!(
            "Script execution failed: cannot start {}: {error}",
            path.display()
        )
    })?;
    let pid = child.id();
    let stdout_reader = child.stdout.take().map(spawn_reader);
    let stderr_reader = child.stderr.take().map(spawn_reader);
    let timeout = super::script_timeout(job);
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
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
    let (_, stdout_raw) = join_reader(stdout_reader);
    let (_, stderr_raw) = join_reader(stderr_reader);
    let stdout = String::from_utf8_lossy(&stdout_raw).trim().to_owned();
    let stderr = String::from_utf8_lossy(&stderr_raw).trim().to_owned();
    if timed_out {
        return Err(format!(
            "Script timed out after {}s: {}",
            timeout.as_secs(),
            path.display()
        ));
    }
    let code = status.as_ref().and_then(|status| status.code());
    if status.as_ref().is_some_and(|status| status.success()) {
        return Ok(stdout);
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
    Err(parts.join("\n"))
}

fn terminate(_child: &mut Child, pid: u32) {
    super::cancel::terminate_process_group(pid);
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

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        let mut kept: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if kept.len() < MAX_SCRIPT_BYTES {
                        let room = MAX_SCRIPT_BYTES - kept.len();
                        kept.extend_from_slice(&buffer[..read.min(room)]);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        kept
    })
}

fn join_reader(handle: Option<thread::JoinHandle<Vec<u8>>>) -> (u64, Vec<u8>) {
    match handle {
        Some(handle) => {
            let bytes = handle.join().unwrap_or_default();
            (bytes.len() as u64, bytes)
        }
        None => (0, Vec::new()),
    }
}

// ── monitor_url fetching ───────────────────────────────────────────────────

struct MonitorUrl {
    scheme: String,
    host: String,
    port: u16,
    target: String,
}

impl MonitorUrl {
    fn secure(&self) -> bool {
        self.scheme == "https"
    }

    fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default = if self.secure() { 443 } else { 80 };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host_header())
    }
}

fn fetch_monitor_url(home: &ProfileHome, raw: &str) -> Result<String, String> {
    if !raw.to_ascii_lowercase().starts_with("http://")
        && !raw.to_ascii_lowercase().starts_with("https://")
    {
        return Err(format!("monitor_url must be http(s): {raw:?}"));
    }
    let allow_private = allow_private_urls(home);
    let mut current = raw.trim().to_owned();
    for _ in 0..=MAX_URL_REDIRECTS {
        let parsed = parse_monitor_url(&current)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
        if !crate::util::url_safety::is_safe_url(&current, allow_private) {
            return Err(blocked_message());
        }
        let addresses = resolve_checked(&parsed, allow_private)?;
        let (status, location, body) = get_once(&parsed, &addresses)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = location else {
                return Err("monitor_url redirect without a Location header".to_owned());
            };
            current = join_url(&current, &location)?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("monitor_url fetch failed: HTTP {status}"));
        }
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    Err(format!(
        "monitor_url exceeded {MAX_URL_REDIRECTS} redirects"
    ))
}

fn blocked_message() -> String {
    "monitor_url blocked: private/internal or unsafe destination \
     (intranet monitors need security.allow_private_urls: true)"
        .to_owned()
}

fn allow_private_urls(home: &ProfileHome) -> bool {
    crate::config::load(home, false)
        .ok()
        .and_then(|config| {
            config
                .get("security")
                .and_then(|security| security.get("allow_private_urls"))
                .and_then(|value| value.as_bool())
        })
        .unwrap_or(false)
}

fn parse_monitor_url(raw: &str) -> Result<MonitorUrl, String> {
    let raw = raw.trim();
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| "URL has no scheme".to_owned())?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme {scheme:?}"));
    }
    let (authority, target) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return Err("URL carries credentials in its authority".to_owned());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped
            .split_once(']')
            .ok_or_else(|| "URL host is invalid".to_owned())?;
        let port = tail
            .strip_prefix(':')
            .map(|value| value.parse::<u16>())
            .transpose()
            .map_err(|_| "URL port is invalid".to_owned())?
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        (host.to_owned(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if port.chars().all(|character| character.is_ascii_digit()) {
            (
                host.to_owned(),
                port.parse::<u16>()
                    .map_err(|_| "URL port is invalid".to_owned())?,
            )
        } else {
            (authority.to_owned(), 443)
        }
    } else {
        (
            authority.to_owned(),
            if scheme == "https" { 443 } else { 80 },
        )
    };
    if host.is_empty() {
        return Err("URL has no host".to_owned());
    }
    let target = if target.is_empty() || target == "#" {
        "/".to_owned()
    } else if target.starts_with('/') {
        target.to_owned()
    } else {
        format!("/{target}")
    };
    Ok(MonitorUrl {
        scheme,
        host: host.to_ascii_lowercase(),
        port,
        target,
    })
}

fn resolve_checked(url: &MonitorUrl, allow_private: bool) -> Result<Vec<SocketAddr>, String> {
    let addresses: Vec<SocketAddr> = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|error| format!("monitor_url fetch failed: {error}"))?
        .collect();
    if addresses.is_empty() {
        return Err("monitor_url fetch failed: host did not resolve".to_owned());
    }
    let policy = crate::util::url_safety::UrlPolicy {
        allow_local: allow_private,
    };
    let allowed: Vec<SocketAddr> = addresses
        .into_iter()
        .filter(|address| {
            let probe = match address {
                SocketAddr::V4(address) => format!("http://{}:{}/", address.ip(), address.port()),
                SocketAddr::V6(address) => {
                    format!("http://[{}]:{}/", address.ip(), address.port())
                }
            };
            crate::util::url_safety::check_url(&probe, policy).is_ok()
        })
        .collect();
    if allowed.is_empty() {
        return Err(blocked_message());
    }
    Ok(allowed)
}

fn get_once(
    url: &MonitorUrl,
    addresses: &[SocketAddr],
) -> Result<(u16, Option<String>, Vec<u8>), String> {
    let budget = Duration::from_secs(URL_TIMEOUT_SECONDS);
    let deadline = Instant::now() + budget;
    let mut stream: Option<TcpStream> = None;
    let mut last_error = String::new();
    for address in addresses {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("monitor_url fetch failed: timed out".to_owned());
        }
        match TcpStream::connect_timeout(address, remaining) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_error = error.to_string(),
        }
    }
    let tcp = stream.ok_or_else(|| {
        format!(
            "monitor_url fetch failed: connect failed{}",
            if last_error.is_empty() {
                String::new()
            } else {
                format!(": {last_error}")
            }
        )
    })?;
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let mut stream =
        crate::tls::HttpStream::establish(url.secure(), tcp, &url.host, remaining, None)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-cron-monitor\r\n\
         Accept-Encoding: identity\r\nConnection: close\r\n\r\n",
        url.target,
        url.host_header()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let (status, headers) = read_status_and_headers(&mut reader)?;
    let body = read_body(&mut reader, &headers)?;
    let location = headers
        .iter()
        .find(|(name, _)| name == "location")
        .map(|(_, value)| value.clone());
    Ok((status, location, body))
}

fn read_status_and_headers(
    reader: &mut impl BufRead,
) -> Result<(u16, Vec<(String, String)>), String> {
    let mut headers = Vec::new();
    let mut status = None;
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
        if read == 0 {
            return Err("monitor_url fetch failed: response ended before headers".to_owned());
        }
        total += read;
        if total > 64 * 1024 {
            return Err("monitor_url fetch failed: headers exceed the size limit".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if status.is_none() {
            let code = trimmed
                .split_whitespace()
                .nth(1)
                .ok_or_else(|| "monitor_url fetch failed: malformed status line".to_owned())?;
            status = Some(
                code.parse::<u16>()
                    .map_err(|_| "monitor_url fetch failed: malformed status line".to_owned())?,
            );
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    Ok((status.unwrap_or(0), headers))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn read_body(reader: &mut impl BufRead, headers: &[(String, String)]) -> Result<Vec<u8>, String> {
    let chunked = header(headers, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        return read_chunked(reader);
    }
    let mut body = Vec::new();
    if let Some(length) = header(headers, "content-length") {
        let length = length
            .parse::<usize>()
            .map_err(|_| "monitor_url fetch failed: invalid Content-Length".to_owned())?;
        let mut limited = reader.take(length.min(MAX_URL_BYTES) as u64);
        limited
            .read_to_end(&mut body)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
        return Ok(body);
    }
    let mut limited = reader.take(MAX_URL_BYTES as u64);
    limited
        .read_to_end(&mut body)
        .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
    Ok(body)
}

fn read_chunked(reader: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
        let size_text = line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "monitor_url fetch failed: malformed chunk size".to_owned())?;
        if size == 0 {
            break;
        }
        let remaining = MAX_URL_BYTES.saturating_sub(body.len());
        let mut chunk = vec![0u8; size.min(remaining)];
        reader
            .read_exact(&mut chunk)
            .map_err(|error| format!("monitor_url fetch failed: {error}"))?;
        body.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
        if body.len() >= MAX_URL_BYTES {
            break;
        }
    }
    Ok(body)
}

fn join_url(base: &str, location: &str) -> Result<String, String> {
    let location = location.trim();
    if location.is_empty() {
        return Err("monitor_url redirect without a Location header".to_owned());
    }
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_owned());
    }
    let parsed = parse_monitor_url(base)?;
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{}://{rest}", parsed.scheme));
    }
    if location.starts_with('/') {
        return Ok(format!("{}{}", parsed.origin(), location));
    }
    let path = parsed.target.split('?').next().unwrap_or("/");
    let directory = match path.rfind('/') {
        Some(index) => &path[..=index],
        None => "/",
    };
    Ok(format!("{}{}{}", parsed.origin(), directory, location))
}

// ── Unified diff ───────────────────────────────────────────────────────────

/// Unified diff of old vs new monitor output, capped at [`MAX_DIFF_CHARS`].
pub fn build_monitor_diff(old: &str, new: &str) -> String {
    let diff = unified_diff(old, new);
    if diff.chars().count() > MAX_DIFF_CHARS {
        let head: String = diff.chars().take(MAX_DIFF_CHARS).collect();
        return format!("{head}\n... [diff truncated]");
    }
    diff
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal,
    Delete,
    Insert,
}

fn unified_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let ops = diff_ops(&old_lines, &new_lines);
    if ops.is_empty() {
        return String::new();
    }

    let context = 3usize;
    let (mut old_start, mut new_start) = (1usize, 1usize);
    let mut index = 0usize;
    while index < ops.len() && ops[index].0 == DiffOp::Equal {
        index += 1;
        old_start += 1;
        new_start += 1;
    }
    if index == ops.len() {
        return String::new();
    }

    let mut output = String::new();
    output.push_str("--- previous\n+++ current\n");
    output.push_str(&format!(
        "@@ -{old_start},{} +{new_start},{} @@\n",
        old_lines.len().max(1),
        new_lines.len().max(1)
    ));

    let lead = index.saturating_sub(context);
    for (op, line) in &ops[lead..] {
        match op {
            DiffOp::Equal => output.push_str(&format!(" {line}\n")),
            DiffOp::Delete => output.push_str(&format!("-{line}\n")),
            DiffOp::Insert => output.push_str(&format!("+{line}\n")),
        }
    }
    output.trim_end_matches('\n').to_owned()
}

fn diff_ops(old: &[&str], new: &[&str]) -> Vec<(DiffOp, String)> {
    // Bound the quadratic LCS: huge outputs degrade to a coarse replace block.
    if old.len() * new.len() > 4_000_000 {
        let mut ops = Vec::with_capacity(old.len() + new.len());
        ops.extend(old.iter().map(|line| (DiffOp::Delete, (*line).to_owned())));
        ops.extend(new.iter().map(|line| (DiffOp::Insert, (*line).to_owned())));
        return ops;
    }
    let mut table = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            ops.push((DiffOp::Equal, old[i].to_owned()));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            ops.push((DiffOp::Delete, old[i].to_owned()));
            i += 1;
        } else {
            ops.push((DiffOp::Insert, new[j].to_owned()));
            j += 1;
        }
    }
    while i < old.len() {
        ops.push((DiffOp::Delete, old[i].to_owned()));
        i += 1;
    }
    while j < new.len() {
        ops.push((DiffOp::Insert, new[j].to_owned()));
        j += 1;
    }
    ops
}

// ── Per-job durable notepad ────────────────────────────────────────────────

/// Profile-local SQLite KV notepad, mirroring `cron/notepad.py`.
///
/// Caps are a documented contract: [`MAX_VALUE_BYTES`] per value and
/// [`MAX_JOB_TOTAL_BYTES`] per job (key + value). Oversized writes raise and
/// leave the store untouched.
pub mod notepad {
    use chrono::Utc;
    use rusqlite::{params, Connection, OptionalExtension};
    use std::path::PathBuf;
    use std::time::Duration;

    use super::store;
    use crate::home::ProfileHome;

    pub const MAX_VALUE_BYTES: usize = 16 * 1024;
    pub const MAX_KEY_CHARS: usize = 128;
    pub const MAX_JOB_TOTAL_BYTES: usize = 64 * 1024;

    /// One stored note.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Note {
        pub job_id: String,
        pub key: String,
        pub value: String,
        pub updated_at: String,
    }

    fn notepad_path(home: &ProfileHome) -> PathBuf {
        home.home.join("cron").join("notepad.db")
    }

    fn connect(home: &ProfileHome) -> Result<Connection, String> {
        let path = notepad_path(home);
        let dir = path
            .parent()
            .ok_or_else(|| "notepad path has no parent".to_owned())?;
        store::ensure_private_dir(dir)?;
        let connection = Connection::open(&path)
            .map_err(|error| format!("cannot open cron notepad {}: {error}", path.display()))?;
        let _ = connection.busy_timeout(Duration::from_millis(5000));
        let _ = connection.pragma_update(None, "journal_mode", "WAL");
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_notepad (
                     job_id TEXT NOT NULL,
                     key TEXT NOT NULL,
                     value TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     PRIMARY KEY (job_id, key)
                 )",
            )
            .map_err(|error| format!("cannot initialize cron notepad: {error}"))?;
        Ok(connection)
    }

    fn validate(job_id: &str, key: &str, value: &str) -> Result<(), String> {
        if job_id.is_empty() {
            return Err("job_id must be non-empty".to_owned());
        }
        if key.is_empty() {
            return Err("key must be non-empty".to_owned());
        }
        if key.chars().count() > MAX_KEY_CHARS {
            return Err(format!("key too long (max {MAX_KEY_CHARS} characters)"));
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(format!(
                "value too large (max {MAX_VALUE_BYTES} bytes per key)"
            ));
        }
        Ok(())
    }

    /// Upsert one key. Errors when a size cap would be exceeded.
    pub fn set_note(
        home: &ProfileHome,
        job_id: &str,
        key: &str,
        value: &str,
    ) -> Result<Note, String> {
        validate(job_id, key, value)?;
        let updated_at = super::profile_zone(home).format_iso(Utc::now());
        let mut connection = connect(home)?;
        let transaction = connection
            .transaction()
            .map_err(|error| format!("cannot write cron notepad: {error}"))?;
        let other_bytes: i64 = transaction
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(key AS BLOB)) \
                     + LENGTH(CAST(value AS BLOB))), 0) \
                 FROM cron_notepad WHERE job_id=?1 AND key<>?2",
                params![job_id, key],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot read cron notepad: {error}"))?;
        let entry_bytes = key.len() + value.len();
        if other_bytes as usize + entry_bytes > MAX_JOB_TOTAL_BYTES {
            return Err(format!(
                "notepad full: job '{job_id}' would exceed {MAX_JOB_TOTAL_BYTES} bytes total; \
                 delete unused keys first"
            ));
        }
        transaction
            .execute(
                "INSERT INTO cron_notepad (job_id, key, value, updated_at) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(job_id, key) DO UPDATE SET \
                     value=excluded.value, updated_at=excluded.updated_at",
                params![job_id, key, value, updated_at],
            )
            .map_err(|error| format!("cannot write cron notepad: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("cannot commit cron notepad: {error}"))?;
        Ok(Note {
            job_id: job_id.to_owned(),
            key: key.to_owned(),
            value: value.to_owned(),
            updated_at,
        })
    }

    pub fn get_note(home: &ProfileHome, job_id: &str, key: &str) -> Option<String> {
        if !notepad_path(home).exists() {
            return None;
        }
        let connection = connect(home).ok()?;
        connection
            .query_row(
                "SELECT value FROM cron_notepad WHERE job_id=?1 AND key=?2",
                params![job_id, key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn delete_note(home: &ProfileHome, job_id: &str, key: &str) -> bool {
        if !notepad_path(home).exists() {
            return false;
        }
        let Ok(connection) = connect(home) else {
            return false;
        };
        connection
            .execute(
                "DELETE FROM cron_notepad WHERE job_id=?1 AND key=?2",
                params![job_id, key],
            )
            .map(|rows| rows > 0)
            .unwrap_or(false)
    }

    pub fn list_notes(home: &ProfileHome, job_id: &str) -> Vec<Note> {
        if !notepad_path(home).exists() {
            return Vec::new();
        }
        let Ok(connection) = connect(home) else {
            return Vec::new();
        };
        let Ok(mut statement) = connection.prepare(
            "SELECT job_id, key, value, updated_at FROM cron_notepad \
             WHERE job_id=?1 ORDER BY key",
        ) else {
            return Vec::new();
        };
        let rows = statement.query_map(params![job_id], |row| {
            Ok(Note {
                job_id: row.get(0)?,
                key: row.get(1)?,
                value: row.get(2)?,
                updated_at: row.get(3)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Delete every key for one job. No-ops without creating the DB.
    pub fn clear_notepad(home: &ProfileHome, job_id: &str) -> usize {
        if !notepad_path(home).exists() {
            return 0;
        }
        let Ok(connection) = connect(home) else {
            return 0;
        };
        connection
            .execute("DELETE FROM cron_notepad WHERE job_id=?1", params![job_id])
            .unwrap_or(0)
    }

    /// Render the job's notepad as a prompt section. An empty notepad renders
    /// as `""` so jobs that never use the feature get a byte-identical prompt.
    pub fn render_section(home: &ProfileHome, job_id: &str) -> String {
        let notes = list_notes(home, job_id);
        if notes.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = notes
            .iter()
            .map(|note| format!("- {}: {}", note.key, note.value))
            .collect();
        format!(
            "## Job notepad (persistent across runs)\n\
             This durable scratchpad survives between scheduled runs of this \
             job. Update it via the CLI, e.g.:\n\
             `hermes cron notepad {job_id} set <key> <value>` \
             (also: get/delete/list; `hermes cron notepad {job_id} delete \
             <key>` removes an entry).\n\n{}\n\n",
            lines.join("\n")
        )
    }
}
