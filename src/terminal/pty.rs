//! Pseudo-terminal execution, resize, key encoding and terminal-query replies.
//!
//! The crate forbids `unsafe` and this lane may not add dependencies, so allocation goes through
//! util-linux `script(1)`: `script -q -e -c <command> /dev/null` runs the command on a real pty
//! and returns its exit status. Resize uses the slave device's path (found through
//! `/proc/<script>/task/<script>/children` on Linux) with `stty -F <slave> rows R cols C`, which
//! is the same `TIOCSWINSZ` ioctl a native implementation would issue.
//!
//! Programs inside the pty probe their terminal with ANSI queries (`ESC[5n`, `ESC[18t`,
//! `ESC[6n`, `ESC[?<mode>$p`). There is no emulator on the master side, so
//! [`PtyQueryResponder`] strips each handled query from captured output and returns the bounded
//! reply to write back. Everything else — colours, partial UTF-8 — passes through untouched.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::docker::{allowlisted_environment, client_path, validate_common_spec};
use super::local::{drain_readers, kill_group_now, map_status, terminate_group};
use super::streams::{lock_mutex, spawn_reader, BoundedCapture, StreamStats};
use super::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};

/// Rows and columns clamp, matching the dashboard PTY bridge (`_MAX_ROWS`, `_MAX_COLS`).
pub const MAX_PTY_ROWS: u32 = 1000;
pub const MAX_PTY_COLS: u32 = 2000;
/// Spawn dimensions used by the oracle's process registry (`dimensions=(30, 120)`).
pub const DEFAULT_PTY_ROWS: u16 = 30;
pub const DEFAULT_PTY_COLS: u16 = 120;

const DRAIN_GRACE: Duration = Duration::from_millis(300);
const SLAVE_DISCOVERY_ATTEMPTS: usize = 50;
const SLAVE_DISCOVERY_PAUSE: Duration = Duration::from_millis(10);
/// Longest handled DEC private-mode query: `ESC [ ? <digits> $ p`.
const MAX_MODE_DIGITS: usize = 10;
const MAX_QUERY_BYTES: usize = MAX_MODE_DIGITS + 5;

/// A pty's text-area dimensions, clamped to a range a real terminal can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
}

impl PtySize {
    pub fn new(rows: u32, cols: u32) -> Self {
        Self {
            rows: rows.clamp(1, MAX_PTY_ROWS) as u16,
            cols: cols.clamp(1, MAX_PTY_COLS) as u16,
        }
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            rows: DEFAULT_PTY_ROWS,
            cols: DEFAULT_PTY_COLS,
        }
    }
}

/// One logical key, encoded as the bytes a terminal emulator sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Right,
    Left,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    Enter,
    Tab,
    BackTab,
    Backspace,
    Escape,
    Space,
    Ctrl(char),
    Char(char),
}

impl Key {
    /// Append this key's bytes to `out`.
    pub fn encode_into(self, out: &mut Vec<u8>) {
        match self {
            Self::Up => out.extend_from_slice(b"\x1b[A"),
            Self::Down => out.extend_from_slice(b"\x1b[B"),
            Self::Right => out.extend_from_slice(b"\x1b[C"),
            Self::Left => out.extend_from_slice(b"\x1b[D"),
            Self::Home => out.extend_from_slice(b"\x1b[H"),
            Self::End => out.extend_from_slice(b"\x1b[F"),
            Self::PageUp => out.extend_from_slice(b"\x1b[5~"),
            Self::PageDown => out.extend_from_slice(b"\x1b[6~"),
            Self::Insert => out.extend_from_slice(b"\x1b[2~"),
            Self::Delete => out.extend_from_slice(b"\x1b[3~"),
            Self::Enter => out.push(b'\r'),
            Self::Tab => out.push(b'\t'),
            Self::BackTab => out.extend_from_slice(b"\x1b[Z"),
            Self::Backspace => out.push(0x7f),
            Self::Escape => out.push(0x1b),
            Self::Space => out.push(b' '),
            Self::Ctrl(ch) => out.push(ctrl_byte(ch)),
            Self::Char(ch) => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }

    /// This key's bytes.
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        self.encode_into(&mut out);
        out
    }
}

fn ctrl_byte(ch: char) -> u8 {
    match ch {
        'a'..='z' => ch as u8 - b'a' + 1,
        'A'..='Z' => ch as u8 - b'A' + 1,
        '@' => 0,
        '[' => 27,
        '\\' => 28,
        ']' => 29,
        '^' => 30,
        '_' => 31,
        '?' => 127,
        other => {
            let mut buffer = [0u8; 4];
            other.encode_utf8(&mut buffer).as_bytes()[0]
        }
    }
}

/// Incremental scanner for terminal queries in a pty output stream.
///
/// Feed raw chunks through [`PtyQueryResponder::process`]; it returns the chunk with handled
/// queries removed plus the reply bytes to write to the subprocess. [`PtyQueryResponder::flush`]
/// recovers a trailing partial sequence at end of stream.
#[derive(Debug, Clone)]
pub struct PtyQueryResponder {
    rows: u16,
    cols: u16,
    pending: Vec<u8>,
}

impl PtyQueryResponder {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            rows: rows.clamp(1, MAX_PTY_ROWS as u16),
            cols: cols.clamp(1, MAX_PTY_COLS as u16),
            pending: Vec::with_capacity(MAX_QUERY_BYTES),
        }
    }

    pub fn with_size(size: PtySize) -> Self {
        Self::new(size.rows, size.cols)
    }

    /// Scan `data`; return `(output, replies)`.
    pub fn process(&mut self, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        if self.pending.is_empty() && !data.contains(&0x1b) {
            return (data.to_vec(), Vec::new());
        }
        let mut output = Vec::with_capacity(data.len());
        let mut replies = Vec::new();
        for &byte in data {
            if self.pending.is_empty() && byte != 0x1b {
                output.push(byte);
                continue;
            }
            if byte == 0x1b {
                output.append(&mut self.pending);
            }
            self.pending.push(byte);
            if self.pending.len() == 1
                || self.pending.as_slice() == b"\x1b["
                || (self.pending.get(1) == Some(&b'[')
                    && !(0x40..=0x7e).contains(&byte)
                    && self.pending.len() < MAX_QUERY_BYTES)
            {
                continue;
            }
            let sequence = std::mem::take(&mut self.pending);
            if let Some(reply) = self.reply_for(&sequence) {
                replies.extend_from_slice(&reply);
                continue;
            }
            if let Some(mode) = dec_mode_query(&sequence) {
                replies.extend_from_slice(b"\x1b[?");
                replies.extend_from_slice(mode);
                replies.extend_from_slice(b";0$y");
                continue;
            }
            output.extend_from_slice(&sequence);
        }
        (output, replies)
    }

    /// Return any incomplete trailing sequence held back by the scanner.
    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    fn reply_for(&self, sequence: &[u8]) -> Option<Vec<u8>> {
        match sequence {
            b"\x1b[5n" => Some(b"\x1b[0n".to_vec()),
            b"\x1b[6n" => Some(b"\x1b[1;1R".to_vec()),
            b"\x1b[18t" => Some(self.window_reply()),
            _ => None,
        }
    }

    fn window_reply(&self) -> Vec<u8> {
        format!("\x1b[8;{};{}t", self.rows, self.cols).into_bytes()
    }
}

fn dec_mode_query(sequence: &[u8]) -> Option<&[u8]> {
    if !sequence.starts_with(b"\x1b[?") || !sequence.ends_with(b"$p") || sequence.len() < 5 {
        return None;
    }
    let mode = &sequence[3..sequence.len() - 2];
    if mode.is_empty() || mode.len() > MAX_MODE_DIGITS || !mode.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(mode)
}

/// Result of a completed pty run.
#[derive(Debug, Clone)]
pub struct PtyExit {
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Query reply bytes written back to the pty.
    pub query_replies: u64,
}

struct CaptureState {
    capture: BoundedCapture,
    closed: bool,
}

struct SharedOutput {
    state: Mutex<CaptureState>,
    changed: Condvar,
    replies: Mutex<u64>,
}

impl SharedOutput {
    fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(CaptureState {
                capture: BoundedCapture::new(limit),
                closed: false,
            }),
            changed: Condvar::new(),
            replies: Mutex::new(0),
        }
    }

    fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = lock_mutex(&self.state);
        state.capture.push(bytes);
        drop(state);
        self.changed.notify_all();
    }

    fn close(&self) {
        let mut state = lock_mutex(&self.state);
        state.closed = true;
        drop(state);
        self.changed.notify_all();
    }

    fn snapshot(&self) -> (String, StreamStats, bool) {
        let state = lock_mutex(&self.state);
        let stats = state.capture.stats();
        let text = state.capture.render();
        (text, stats, state.closed)
    }

    fn add_replies(&self, count: usize) {
        let mut replies = lock_mutex(&self.replies);
        *replies = replies.saturating_add(count as u64);
    }

    fn reply_count(&self) -> u64 {
        *lock_mutex(&self.replies)
    }
}

/// A live process attached to a pseudo-terminal.
///
/// The reader thread answers terminal queries and keeps the bounded output capture in sync; the
/// caller writes keys with [`PtySession::write`] or lines with [`PtySession::submit`], optionally
/// resizes with [`PtySession::resize`], and collects the exit with [`PtySession::wait`].
pub struct PtySession {
    child: Child,
    pid: u32,
    stdin: Arc<Mutex<ChildStdin>>,
    output: Arc<SharedOutput>,
    stderr: Arc<Mutex<BoundedCapture>>,
    readers: Vec<JoinHandle<()>>,
    slave: Option<PathBuf>,
    size: PtySize,
    result: Option<PtyExit>,
}

impl fmt::Debug for PtySession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PtySession")
            .field("pid", &self.pid)
            .field("size", &self.size)
            .field("slave", &self.slave)
            .finish_non_exhaustive()
    }
}

impl PtySession {
    /// Spawn `spec.command` on a new pty with `size` as its initial text area.
    pub fn spawn(spec: &TerminalSpec, size: PtySize) -> Result<Self, TerminalError> {
        validate_common_spec(spec)?;
        let size = PtySize::new(u32::from(size.rows), u32::from(size.cols));
        let wrapped = format!(
            "stty rows {} cols {} 2>/dev/null; {}",
            size.rows, size.cols, spec.command
        );

        let mut command = Command::new("script");
        command
            .arg("-q")
            .arg("-e")
            .arg("-c")
            .arg(&wrapped)
            .arg("/dev/null")
            .env_clear()
            .env("PATH", client_path())
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        for (name, value) in allowlisted_environment(spec) {
            command.env(name, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(TerminalError::BackendUnavailable {
                    backend: BackendKind::Local,
                    reason: "the pty allocator `script` was not found; install util-linux script(1) or use the pipe backend without tty"
                        .to_owned(),
                })
            }
            Err(source) => {
                return Err(TerminalError::Spawn {
                    shell: PathBuf::from("script"),
                    source,
                })
            }
        };
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("stdin was piped")));
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr_pipe = child.stderr.take().expect("stderr was piped");
        let output = Arc::new(SharedOutput::new(spec.output_limit_bytes.max(1)));
        let stderr = Arc::new(Mutex::new(BoundedCapture::new(
            spec.output_limit_bytes.max(1),
        )));

        let mut readers = Vec::with_capacity(2);
        let reader_output = Arc::clone(&output);
        let reader_stdin = Arc::clone(&stdin);
        let mut responder = PtyQueryResponder::with_size(size);
        let pty_reader = thread::Builder::new()
            .name(format!("hermes-pty-out-{pid}"))
            .spawn(move || pty_reader_loop(stdout, reader_output, reader_stdin, &mut responder))
            .map_err(|error| {
                terminate_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                TerminalError::Io(error)
            })?;
        readers.push(pty_reader);
        match spawn_reader(
            stderr_pipe,
            Arc::clone(&stderr),
            format!("hermes-pty-err-{pid}"),
        ) {
            Ok(reader) => readers.push(reader),
            Err(error) => {
                terminate_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                drain_readers(readers);
                return Err(TerminalError::Io(error));
            }
        }

        Ok(Self {
            child,
            pid,
            stdin,
            output,
            stderr,
            readers,
            slave: None,
            size,
            result: None,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn size(&self) -> PtySize {
        self.size
    }

    /// The pseudo-terminal slave device, discovered on first use.
    pub fn slave_path(&mut self) -> Option<&PathBuf> {
        if self.slave.is_none() {
            self.slave = find_slave(self.pid);
        }
        self.slave.as_ref()
    }

    /// Resize the pty and update [`PtySession::size`].
    pub fn resize(&mut self, size: PtySize) -> Result<(), TerminalError> {
        let size = PtySize::new(u32::from(size.rows), u32::from(size.cols));
        let slave = match self.slave_path() {
            Some(path) => path.clone(),
            None => {
                return Err(TerminalError::Unsupported {
                    backend: BackendKind::Local,
                    feature: "pty resize",
                    reason: format!(
                        "the pty slave for process {} could not be located; the process may have exited",
                        self.pid
                    ),
                })
            }
        };
        #[cfg(target_os = "linux")]
        let file_flag = "-F";
        #[cfg(not(target_os = "linux"))]
        let file_flag = "-f";
        let output = Command::new("stty")
            .arg(file_flag)
            .arg(&slave)
            .arg("rows")
            .arg(size.rows.to_string())
            .arg("cols")
            .arg(size.cols.to_string())
            .stdin(Stdio::null())
            .output()
            .map_err(TerminalError::Io)?;
        if !output.status.success() {
            return Err(TerminalError::Io(io::Error::other(format!(
                "stty could not resize {}: {}",
                slave.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))));
        }
        self.size = size;
        Ok(())
    }

    /// Write raw bytes to the pty (through `script`'s stdin).
    pub fn write(&self, data: &[u8]) -> Result<(), TerminalError> {
        let mut stdin = lock_mutex(&self.stdin);
        stdin.write_all(data).map_err(TerminalError::Io)?;
        stdin.flush().map_err(TerminalError::Io)
    }

    /// Write `line` plus the carriage return a keyboard's Enter sends.
    pub fn submit(&self, line: &str) -> Result<(), TerminalError> {
        let mut data = Vec::with_capacity(line.len() + 1);
        data.extend_from_slice(line.as_bytes());
        data.push(b'\r');
        self.write(&data)
    }

    /// Snapshot the captured output (queries already stripped).
    pub fn output(&self) -> String {
        self.output.snapshot().0
    }

    /// Wait until captured output contains `needle`, returning the whole capture.
    pub fn wait_for(&self, needle: &str, timeout: Duration) -> Result<String, TerminalError> {
        let deadline = Instant::now() + timeout;
        loop {
            let (text, _stats, closed) = self.output.snapshot();
            if text.contains(needle) {
                return Ok(text);
            }
            if closed {
                return Err(TerminalError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("pty output ended before {needle:?} appeared"),
                )));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(TerminalError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("pty output did not contain {needle:?} within {timeout:?}"),
                )));
            }
            let remaining = deadline.saturating_duration_since(now);
            let state = lock_mutex(&self.output.state);
            let _ = self
                .output
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Wait for the process to exit, killing it at `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> Result<PtyExit, TerminalError> {
        if let Some(result) = &self.result {
            return Ok(result.clone());
        }
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    self.kill_tree();
                    let _ = self.child.wait();
                    self.finish_readers();
                    return Err(TerminalError::Io(error));
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                self.kill_tree();
                let status = self.child.wait().map_err(TerminalError::Io)?;
                break status;
            }
            thread::sleep(Duration::from_millis(5));
        };
        self.finish_readers();
        let (exit_code, signal) = map_status(&status);
        let (stdout, stdout_stats, _closed) = self.output.snapshot();
        let stderr_stats = {
            let capture = lock_mutex(&self.stderr);
            capture.stats()
        };
        let stderr = {
            let capture = lock_mutex(&self.stderr);
            capture.render()
        };
        let result = PtyExit {
            exit_code: if timed_out { 124 } else { exit_code },
            signal,
            timed_out,
            stdout,
            stderr,
            stdout_bytes: stdout_stats.total_bytes,
            stderr_bytes: stderr_stats.total_bytes,
            stdout_truncated: stdout_stats.truncated,
            stderr_truncated: stderr_stats.truncated,
            query_replies: self.output.reply_count(),
        };
        self.result = Some(result.clone());
        Ok(result)
    }

    /// Kill the pty process tree without waiting.
    pub fn kill(&mut self) {
        self.kill_tree();
    }

    fn kill_tree(&mut self) {
        for pid in child_pids(self.pid) {
            kill_group_now(pid);
        }
        terminate_group(self.pid);
    }

    fn finish_readers(&mut self) {
        let readers = std::mem::take(&mut self.readers);
        let deadline = Instant::now() + DRAIN_GRACE;
        for reader in readers {
            while !reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        self.output.close();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.result.is_none() {
            self.kill_tree();
            let _ = self.child.wait();
            self.finish_readers();
        }
    }
}

fn pty_reader_loop(
    mut stdout: impl Read,
    output: Arc<SharedOutput>,
    stdin: Arc<Mutex<ChildStdin>>,
    responder: &mut PtyQueryResponder,
) {
    let mut buffer = [0u8; 4096];
    loop {
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let (clean, replies) = responder.process(&buffer[..read]);
                if !replies.is_empty() {
                    output.add_replies(replies.len());
                    let mut stdin = lock_mutex(&stdin);
                    let _ = stdin.write_all(&replies);
                    let _ = stdin.flush();
                }
                output.push(&clean);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let tail = responder.flush();
    output.push(&tail);
    output.close();
}

fn find_slave(pid: u32) -> Option<PathBuf> {
    for _ in 0..SLAVE_DISCOVERY_ATTEMPTS {
        for child in child_pids(pid) {
            for fd in 0..=2 {
                let link = format!("/proc/{child}/fd/{fd}");
                if let Ok(path) = std::fs::read_link(&link) {
                    let text = path.to_string_lossy();
                    if text.starts_with("/dev/pts/") || text.starts_with("/dev/tty") {
                        return Some(path);
                    }
                }
            }
        }
        thread::sleep(SLAVE_DISCOVERY_PAUSE);
    }
    None
}

fn child_pids(pid: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/task/{pid}/children");
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        text.split_whitespace()
            .filter_map(|value| value.parse().ok())
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Vec::new()
    }
}

/// Result returned by the Windows ConPTY helper (`packaging/windows/conpty-helper.ps1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConptyResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

/// Locate the ConPTY helper script.
///
/// A non-empty `env_override` (`HERMES_CONPTY_HELPER`) is authoritative and must exist;
/// otherwise `conpty-helper.ps1` next to the executable is used. `exists` is injected so the
/// same lookup logic is testable on every host.
pub fn conpty_helper_lookup<F>(
    env_override: Option<&Path>,
    executable_dir: Option<&Path>,
    exists: F,
) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    if let Some(path) = env_override {
        if !path.as_os_str().is_empty() {
            return if exists(path) {
                Some(path.to_path_buf())
            } else {
                None
            };
        }
    }
    let dir = executable_dir?;
    let candidate = dir.join("conpty-helper.ps1");
    if exists(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

#[derive(serde::Deserialize)]
struct ConptyWire {
    stdout_b64: String,
    stderr_b64: String,
    exit_code: i32,
    #[serde(default)]
    signal: Option<i32>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    stdout_bytes: Option<u64>,
    #[serde(default)]
    stderr_bytes: Option<u64>,
    #[serde(default)]
    stdout_truncated: Option<bool>,
    #[serde(default)]
    stderr_truncated: Option<bool>,
}

fn decode_conpty_stream(label: &str, encoded: &str) -> Result<Vec<u8>, TerminalError> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|error| {
            TerminalError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("conpty-helper.ps1 returned invalid base64 for {label}: {error}"),
            ))
        })
}

/// Parse the single JSON object emitted by `conpty-helper.ps1`.
pub fn parse_conpty_result(json: &str) -> Result<ConptyResult, TerminalError> {
    let wire: ConptyWire = serde_json::from_str(json.trim()).map_err(|error| {
        TerminalError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("conpty-helper.ps1 returned invalid JSON: {error}"),
        ))
    })?;
    let stdout_raw = decode_conpty_stream("stdout_b64", &wire.stdout_b64)?;
    let stderr_raw = decode_conpty_stream("stderr_b64", &wire.stderr_b64)?;
    let stdout = String::from_utf8_lossy(&stdout_raw).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_raw).into_owned();
    Ok(ConptyResult {
        stdout,
        stderr,
        exit_code: wire.exit_code,
        signal: wire.signal,
        timed_out: wire.timed_out,
        stdout_truncated: wire.stdout_truncated.unwrap_or(wire.truncated),
        stderr_truncated: wire.stderr_truncated.unwrap_or(wire.truncated),
        stdout_bytes: wire.stdout_bytes.unwrap_or(stdout_raw.len() as u64),
        stderr_bytes: wire.stderr_bytes.unwrap_or(stderr_raw.len() as u64),
    })
}

/// Build the `-Spec` JSON document sent to `conpty-helper.ps1` for `spec` and `size`.
pub fn conpty_spec_json(spec: &TerminalSpec, size: PtySize, shell: &Path) -> String {
    let mut environment = serde_json::Map::new();
    environment.insert(
        "PATH".to_owned(),
        serde_json::Value::String(client_path().to_string_lossy().into_owned()),
    );
    for (name, value) in allowlisted_environment(spec) {
        environment.insert(
            name,
            serde_json::Value::String(value.to_string_lossy().into_owned()),
        );
    }
    let timeout_ms = u64::try_from(spec.timeout.as_millis()).unwrap_or(u64::MAX);
    serde_json::json!({
        "command": spec.command,
        "cwd": spec.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
        "shell": shell.to_string_lossy(),
        "env": serde_json::Value::Object(environment),
        "rows": size.rows,
        "cols": size.cols,
        "timeout_ms": timeout_ms,
        "output_limit_bytes": spec.output_limit_bytes,
    })
    .to_string()
}

#[cfg(windows)]
fn conpty_helper_path() -> Option<PathBuf> {
    let env_override = std::env::var_os("HERMEX_CONPTY_HELPER")
        .or_else(|| std::env::var_os("HERMES_CONPTY_HELPER"))
        .map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    conpty_helper_lookup(env_override.as_deref(), exe_dir, |path| path.is_file())
}

/// Local pty backend. Unlike [`super::local::LocalBackend`], this one requires `spec.tty`.
#[derive(Debug, Default, Clone, Copy)]
pub struct PtyBackend {
    size: PtySize,
}

impl PtyBackend {
    pub fn new(size: PtySize) -> Self {
        Self { size }
    }

    pub fn with_default_size() -> Self {
        Self {
            size: PtySize::default(),
        }
    }
}

impl TerminalBackend for PtyBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        #[cfg(windows)]
        {
            return self.run_conpty(spec);
        }
        #[cfg(not(any(unix, windows)))]
        {
            return Err(TerminalError::Unsupported {
                backend: BackendKind::Local,
                feature: "tty",
                reason:
                    "pseudo-terminal allocation is implemented for POSIX and Windows hosts only"
                        .to_owned(),
            });
        }
        #[cfg(unix)]
        {
            if !spec.tty {
                return Err(TerminalError::InvalidSpec(
                    "PtyBackend requires tty=true; use LocalBackend for a pipe-backed command"
                        .to_owned(),
                ));
            }
            validate_common_spec(spec)?;
            let started = Instant::now();
            let mut session = PtySession::spawn(spec, self.size)?;
            let exit = session.wait(spec.timeout)?;
            Ok(TerminalOutcome {
                stdout: exit.stdout,
                stderr: exit.stderr,
                exit_code: exit.exit_code,
                signal: exit.signal,
                timed_out: exit.timed_out,
                stdout_truncated: exit.stdout_truncated,
                stderr_truncated: exit.stderr_truncated,
                stdout_bytes: exit.stdout_bytes,
                stderr_bytes: exit.stderr_bytes,
                duration: started.elapsed(),
            })
        }
    }
}

#[cfg(windows)]
impl PtyBackend {
    fn run_conpty(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if !spec.tty {
            return Err(TerminalError::InvalidSpec(
                "PtyBackend requires tty=true; use LocalBackend for a pipe-backed command"
                    .to_owned(),
            ));
        }
        validate_common_spec(spec)?;
        let helper = conpty_helper_path().ok_or_else(|| TerminalError::BackendUnavailable {
            backend: BackendKind::Local,
            reason: "the ConPTY helper `conpty-helper.ps1` was not found next to the executable and HERMES_CONPTY_HELPER is not set to an existing script".to_owned(),
        })?;
        let shell = super::local::shell_path();
        let spec_json = conpty_spec_json(spec, self.size, &shell);
        let started = Instant::now();
        let output = crate::util::hidden_command("powershell.exe")
            .arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&helper)
            .arg("-Spec")
            .arg(&spec_json)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| {
                if source.kind() == io::ErrorKind::NotFound {
                    TerminalError::BackendUnavailable {
                        backend: BackendKind::Local,
                        reason: "powershell.exe was not found; the ConPTY helper `conpty-helper.ps1` requires Windows PowerShell 5.1".to_owned(),
                    }
                } else {
                    TerminalError::Spawn {
                        shell: PathBuf::from("powershell.exe"),
                        source,
                    }
                }
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if !stderr.trim().is_empty() {
                stderr.trim().to_owned()
            } else {
                stdout.trim().to_owned()
            };
            return Err(TerminalError::Io(io::Error::other(format!(
                "conpty-helper.ps1 failed ({}): {detail}",
                output.status
            ))));
        }
        let result = parse_conpty_result(&String::from_utf8_lossy(&output.stdout))?;
        Ok(TerminalOutcome {
            stdout: result.stdout,
            stderr: result.stderr,
            exit_code: result.exit_code,
            signal: result.signal,
            timed_out: result.timed_out,
            stdout_truncated: result.stdout_truncated,
            stderr_truncated: result.stderr_truncated,
            stdout_bytes: result.stdout_bytes,
            stderr_bytes: result.stderr_bytes,
            duration: started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_output_passes_through() {
        let mut responder = PtyQueryResponder::new(24, 80);
        let (out, replies) = responder.process(b"hello world\n");
        assert_eq!(out, b"hello world\n".to_vec());
        assert!(replies.is_empty());
    }

    #[test]
    fn device_status_report_is_answered_and_stripped() {
        let mut responder = PtyQueryResponder::new(24, 80);
        let (out, replies) = responder.process(b"before\x1b[5nafter");
        assert_eq!(out, b"beforeafter".to_vec());
        assert_eq!(replies, b"\x1b[0n".to_vec());
    }

    #[test]
    fn cursor_position_report_is_home() {
        let mut responder = PtyQueryResponder::new(24, 80);
        let (out, replies) = responder.process(b"\x1b[6n");
        assert!(out.is_empty());
        assert_eq!(replies, b"\x1b[1;1R".to_vec());
    }

    #[test]
    fn window_size_query_reports_the_spawn_dimensions() {
        let mut responder = PtyQueryResponder::new(30, 120);
        let (out, replies) = responder.process(b"\x1b[18t");
        assert!(out.is_empty());
        assert_eq!(replies, b"\x1b[8;30;120t".to_vec());
    }

    #[test]
    fn dec_private_mode_query_is_reported_unrecognized() {
        let mut responder = PtyQueryResponder::new(24, 80);
        let (out, replies) = responder.process(b"\x1b[?1049$p");
        assert!(out.is_empty());
        assert_eq!(replies, b"\x1b[?1049;0$y".to_vec());
    }

    #[test]
    fn keys_encode_like_a_terminal() {
        assert_eq!(Key::Up.encode(), b"\x1b[A".to_vec());
        assert_eq!(Key::Enter.encode(), b"\r".to_vec());
        assert_eq!(Key::Ctrl('c').encode(), b"\x03".to_vec());
        assert_eq!(Key::Backspace.encode(), b"\x7f".to_vec());
        assert_eq!(Key::Char('é').encode(), "é".as_bytes());
    }

    #[test]
    fn sizes_clamp() {
        assert_eq!(PtySize::new(0, 0), PtySize { rows: 1, cols: 1 });
        assert_eq!(
            PtySize::new(9_999, 9_999),
            PtySize {
                rows: MAX_PTY_ROWS as u16,
                cols: MAX_PTY_COLS as u16
            }
        );
    }
}
