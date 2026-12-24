//! Sudo password plumbing: quote-aware sudo scanning and askpass delivery.
//!
//! Ported from `terminal_backends/sudo.py` and `terminal_backends/sudo_askpass.py`. The password
//! is never placed on a command line, in a helper script, or in a log line:
//!
//! * the counted `sudo` words are rewritten to `sudo -A` (askpass), not to `sudo -S` (which the
//!   approval layer refuses as password guessing through stdin);
//! * each rewritten word is prefixed with `SUDO_ASKPASS=<helper>`, so the helper reaches sudo even
//!   through `env`, a wrapper, or a backend that clears the child environment;
//! * the helper reads one password line from a 0600 FIFO inside a 0700 directory that is removed
//!   when the plan is dropped. The FIFO's writer holds it open so a helper that starts first still
//!   blocks for its line instead of reading EOF.
//!
//! A command that mentions sudo while no password is configured is refused with
//! [`SudoError::NoAskpass`] before anything runs. A command whose sudo already carries `-S`,
//! `-A`, `--stdin` or `--askpass` is refused rather than silently forced onto another input
//! channel.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::terminal::ssh::shell_quote;

/// A sudo password that never renders in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SudoSecret(String);

impl SudoSecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The plaintext, for the one place that writes it to the askpass FIFO.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SudoSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SudoSecret([REDACTED])")
    }
}

/// Typed sudo refusals. None of them carries the password value.
#[derive(Debug)]
pub enum SudoError {
    /// The command counts at least one sudo word, but no password source is configured.
    NoAskpass {
        count: usize,
    },
    /// A counted sudo already chooses its own stdin/askpass channel; forcing another would be a
    /// surprise (and `sudo -A` together with `-S` is rejected by sudo itself).
    ConflictingOption {
        reason: String,
    },
    /// A sudo word cannot be inspected without expanding shell text.
    UnverifiableWord {
        word: String,
    },
    /// The configured password cannot be transported as one line.
    InvalidPassword {
        reason: String,
    },
    /// The helper directory, FIFO, or helper script could not be prepared.
    HelperSetup {
        path: PathBuf,
        reason: String,
    },
    /// Askpass delivery is only implemented on POSIX hosts.
    Unsupported {
        reason: String,
    },
    Io(io::Error),
}

impl fmt::Display for SudoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAskpass { count } => write!(
                f,
                "sudo password needed for {count} invocation(s) but no askpass helper is configured: \
                 set SUDO_PASSWORD in the environment, or use a NOPASSWD sudoers rule; the command was not run"
            ),
            Self::ConflictingOption { reason } => {
                write!(f, "sudo command kept its own input channel: {reason}")
            }
            Self::UnverifiableWord { word } => write!(
                f,
                "sudo word {word:?} contains expansion text, so its invocation cannot be verified"
            ),
            Self::InvalidPassword { reason } => {
                write!(f, "sudo password cannot be delivered: {reason}")
            }
            Self::HelperSetup { path, reason } => write!(
                f,
                "sudo askpass helper at {} could not be prepared: {reason}",
                path.display()
            ),
            Self::Unsupported { reason } => write!(f, "sudo askpass is unavailable: {reason}"),
            Self::Io(error) => write!(f, "sudo askpass io error: {error}"),
        }
    }
}

impl std::error::Error for SudoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for SudoError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Sudo configuration. Build with [`SudoConfig::from_env`] for the gateway, or with an explicit
/// password for embedded callers and tests.
#[derive(Clone, Debug)]
pub struct SudoConfig {
    password: Option<SudoSecret>,
    temp_root: PathBuf,
}

impl SudoConfig {
    pub fn new(password: Option<SudoSecret>) -> Self {
        Self {
            password,
            temp_root: std::env::temp_dir(),
        }
    }

    /// `SUDO_PASSWORD` when it is set and non-empty. The value is never echoed.
    pub fn from_env() -> Self {
        let password = std::env::var("SUDO_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty())
            .map(SudoSecret::new);
        Self::new(password)
    }

    pub fn without_password() -> Self {
        Self::new(None)
    }

    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(SudoSecret::new(password));
        self
    }

    pub fn with_temp_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.temp_root = root.into();
        self
    }

    pub fn password_configured(&self) -> bool {
        self.password
            .as_ref()
            .is_some_and(|password| !password.is_empty())
    }

    /// Rewrite every counted sudo word to the askpass form and prepare its helper.
    ///
    /// A command with no sudo word is returned unchanged and allocates nothing. A command with a
    /// sudo word and no configured password is refused before any helper is created.
    pub fn prepare(&self, command: &str) -> Result<SudoPlan, SudoError> {
        let invocations = find_sudo_invocations(command);
        if invocations.is_empty() {
            return Ok(SudoPlan {
                command: command.to_owned(),
                askpass: None,
            });
        }
        let password = match self.password.as_ref().filter(|p| !p.is_empty()) {
            Some(password) => password,
            None => {
                return Err(SudoError::NoAskpass {
                    count: invocations.len(),
                })
            }
        };
        if password.expose().contains(['\n', '\r']) {
            return Err(SudoError::InvalidPassword {
                reason: "the password contains a line break, which the one-line askpass protocol cannot carry"
                    .to_owned(),
            });
        }
        if let Some(reason) = own_input_option(command)? {
            return Err(SudoError::ConflictingOption { reason });
        }

        let askpass = Askpass::create(&self.temp_root, password, invocations.len())?;
        let rewritten = rewrite_sudo(command, Some(askpass.path()));
        if rewritten.count != invocations.len() {
            return Err(SudoError::HelperSetup {
                path: askpass.path().to_path_buf(),
                reason: "the sudo scanner disagreed with itself while rewriting".to_owned(),
            });
        }
        Ok(SudoPlan {
            command: rewritten.command,
            askpass: Some(Arc::new(askpass)),
        })
    }
}

/// One prepared sudo command.
///
/// Hold the plan until the command has finished: dropping it removes the helper directory. The
/// transformed command carries its own `SUDO_ASKPASS=...` assignment, so [`SudoPlan::environment`]
/// is only needed by callers that build the child environment themselves and want the variable
/// visible to nested shells too.
#[derive(Debug)]
pub struct SudoPlan {
    command: String,
    askpass: Option<Arc<Askpass>>,
}

impl SudoPlan {
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The helper path, or `None` for a command without counted sudo words.
    pub fn askpass_path(&self) -> Option<&Path> {
        self.askpass.as_ref().map(|askpass| askpass.path())
    }

    /// Environment pairs that belong with [`SudoPlan::command`].
    pub fn environment(&self) -> Vec<(String, String)> {
        match self.askpass_path() {
            Some(path) => vec![("SUDO_ASKPASS".to_owned(), path.display().to_string())],
            None => Vec::new(),
        }
    }

    /// True when at least one sudo word was rewritten.
    pub fn is_rewritten(&self) -> bool {
        self.askpass.is_some()
    }
}

#[derive(Debug)]
struct Askpass {
    dir: PathBuf,
    helper: PathBuf,
    writer: Mutex<Option<JoinHandle<()>>>,
    shutdown: Mutex<Option<Sender<()>>>,
}

impl Askpass {
    fn path(&self) -> &Path {
        &self.helper
    }

    #[cfg(unix)]
    fn create(root: &Path, password: &SudoSecret, count: usize) -> Result<Self, SudoError> {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(root).map_err(|error| SudoError::HelperSetup {
            path: root.to_path_buf(),
            reason: error.to_string(),
        })?;
        let dir = create_private_dir(root)?;
        let fifo = dir.join("p");
        let helper = dir.join("a");
        let result = (|| -> Result<(), SudoError> {
            create_fifo(&fifo)?;
            // Run a harmless helper first: a writable but noexec temp directory would otherwise
            // fail only after a real sudo tried to run the helper.
            let probe = "#!/bin/sh\nexit 0\n";
            fs::write(&helper, probe).map_err(|error| SudoError::HelperSetup {
                path: helper.clone(),
                reason: error.to_string(),
            })?;
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).map_err(|error| {
                SudoError::HelperSetup {
                    path: helper.clone(),
                    reason: error.to_string(),
                }
            })?;
            let probe = std::process::Command::new(&helper)
                .arg("--probe")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_err(|error| SudoError::HelperSetup {
                    path: helper.clone(),
                    reason: format!("the helper could not be executed: {error}"),
                })?;
            if !probe.success() {
                return Err(SudoError::HelperSetup {
                    path: helper.clone(),
                    reason:
                        "the probe helper exited nonzero (is the temp directory mounted noexec?)"
                            .to_owned(),
                });
            }

            let script = format!(
                "#!/bin/sh\nIFS= read -r __hermes_sudo_pw < {} || exit 1\nprintf '%s\\n' \"$__hermes_sudo_pw\"\n",
                shell_quote(&fifo.display().to_string())
            );
            fs::write(&helper, script).map_err(|error| SudoError::HelperSetup {
                path: helper.clone(),
                reason: error.to_string(),
            })?;
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).map_err(|error| {
                SudoError::HelperSetup {
                    path: helper.clone(),
                    reason: error.to_string(),
                }
            })?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_dir_all(&dir);
            return Err(error);
        }

        let (shutdown, receiver) = mpsc::channel::<()>();
        let writer = match spawn_writer(fifo.clone(), password.clone(), count, receiver) {
            Ok(writer) => writer,
            Err(error) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(error);
            }
        };
        Ok(Self {
            dir,
            helper,
            writer: Mutex::new(Some(writer)),
            shutdown: Mutex::new(Some(shutdown)),
        })
    }

    #[cfg(not(unix))]
    fn create(_root: &Path, _password: &SudoSecret, _count: usize) -> Result<Self, SudoError> {
        Err(SudoError::Unsupported {
            reason: "askpass delivery is implemented for POSIX hosts only".to_owned(),
        })
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        if let Ok(mut sender) = self.shutdown.lock() {
            if let Some(sender) = sender.take() {
                let _ = sender.send(());
            }
        }
        if let Ok(mut writer) = self.writer.lock() {
            if let Some(handle) = writer.take() {
                let _ = handle.join();
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
fn create_private_dir(root: &Path) -> Result<PathBuf, SudoError> {
    use std::os::unix::fs::DirBuilderExt;

    for _ in 0..16 {
        let dir = root.join(format!(
            "hermes-sudo-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(SudoError::HelperSetup {
                    path: dir,
                    reason: error.to_string(),
                })
            }
        }
    }
    Err(SudoError::HelperSetup {
        path: root.to_path_buf(),
        reason: "could not allocate a unique private helper directory".to_owned(),
    })
}

#[cfg(target_os = "linux")]
fn create_fifo(path: &Path) -> Result<(), SudoError> {
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .map_err(|error| SudoError::HelperSetup {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn create_fifo(path: &Path) -> Result<(), SudoError> {
    let status = std::process::Command::new("mkfifo")
        .arg("-m")
        .arg("600")
        .arg(path)
        .status()
        .map_err(|error| SudoError::HelperSetup {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(SudoError::HelperSetup {
            path: path.to_path_buf(),
            reason: format!("mkfifo exited with {status}"),
        })
    }
}

#[cfg(unix)]
fn spawn_writer(
    fifo: PathBuf,
    password: SudoSecret,
    count: usize,
    shutdown: Receiver<()>,
) -> Result<JoinHandle<()>, SudoError> {
    let mut line = Vec::with_capacity(password.expose().len() + 1);
    line.extend_from_slice(password.expose().as_bytes());
    line.push(b'\n');
    let payload = line.repeat(count.max(1));
    let thread_fifo = fifo.clone();
    thread::Builder::new()
        .name("hermes-sudo-askpass".to_owned())
        .spawn(move || {
            // O_RDWR never blocks on a FIFO and keeps the pipe (and its buffered lines) alive
            // until every helper has had a chance to read.
            let Ok(mut writer) = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&thread_fifo)
            else {
                return;
            };
            let _ = writer.write_all(&payload);
            let _ = writer.flush();
            let _ = shutdown.recv();
        })
        .map_err(|error| SudoError::HelperSetup {
            path: fifo,
            reason: format!("the askpass writer thread could not start: {error}"),
        })
}

/// Append the headless sudo tip when sudo failed and nobody can answer a prompt.
///
/// Mirrors `sudo.py::_handle_sudo_failure`: only a gateway/single-query context is told about
/// `SUDO_PASSWORD`; ordinary interactive failures are returned unchanged.
pub fn headless_sudo_tip(output: &str, headless: bool) -> String {
    const FAILURES: [&str; 3] = [
        "sudo: a password is required",
        "sudo: no tty present",
        "sudo: a terminal is required",
    ];
    if !headless || !FAILURES.iter().any(|needle| output.contains(needle)) {
        return output.to_owned();
    }
    format!(
        "{output}\n\n💡 Tip: This session cannot prompt for a sudo password. Add SUDO_PASSWORD to the agent profile's .env file, or run the command without sudo."
    )
}

// ── Shell scanning ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Whitespace,
    Op,
    Word,
    Comment,
}

#[derive(Debug, Clone, Copy)]
struct ShellToken {
    kind: TokenKind,
    start: usize,
    end: usize,
    at_command_start: bool,
}

/// Quote-aware tokenizer shared by the sudo scanner.
fn scan_shell(command: &str) -> Vec<ShellToken> {
    let bytes = command.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut at_start = true;
    while index < bytes.len() {
        let was_start = at_start;
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            let end = index + 1;
            if byte == b'\n' {
                at_start = true;
            }
            tokens.push(ShellToken {
                kind: TokenKind::Whitespace,
                start: index,
                end,
                at_command_start: was_start,
            });
            index = end;
            continue;
        }
        if byte == b'#' {
            let end = command[index..]
                .find('\n')
                .map(|offset| index + offset)
                .unwrap_or(command.len());
            tokens.push(ShellToken {
                kind: TokenKind::Comment,
                start: index,
                end,
                at_command_start: was_start,
            });
            index = end;
            continue;
        }
        if command[index..].starts_with(";;") {
            tokens.push(ShellToken {
                kind: TokenKind::Op,
                start: index,
                end: index + 2,
                at_command_start: was_start,
            });
            at_start = true;
            index += 2;
            continue;
        }
        if command[index..].starts_with("&&") || command[index..].starts_with("||") {
            tokens.push(ShellToken {
                kind: TokenKind::Op,
                start: index,
                end: index + 2,
                at_command_start: was_start,
            });
            at_start = true;
            index += 2;
            continue;
        }
        if matches!(byte, b';' | b'|' | b'&' | b'(' | b')') {
            tokens.push(ShellToken {
                kind: TokenKind::Op,
                start: index,
                end: index + 1,
                at_command_start: was_start,
            });
            at_start = byte != b')';
            index += 1;
            continue;
        }
        let end = read_shell_word(command, index);
        if end == index {
            // Defensive: consume one char so a malformed byte cannot stall the scan.
            let ch = command[index..].chars().next().expect("valid boundary");
            index += ch.len_utf8();
            continue;
        }
        let text = &command[index..end];
        let is_assignment = looks_like_env_assignment(text);
        tokens.push(ShellToken {
            kind: TokenKind::Word,
            start: index,
            end,
            at_command_start: at_start,
        });
        at_start = at_start && is_assignment;
        index = end;
    }
    tokens
}

fn read_shell_word(command: &str, start: usize) -> usize {
    let bytes = command.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'\'' {
                    index += 1;
                }
                if index < bytes.len() {
                    index += 1;
                }
            }
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' && index + 1 < bytes.len() {
                        index += 2;
                    } else if bytes[index] == b'"' {
                        index += 1;
                        break;
                    } else {
                        index += 1;
                    }
                }
            }
            b'\\' => {
                index = (index + 2).min(bytes.len());
            }
            b';' | b'|' | b'&' | b'(' | b')' => break,
            _ => {
                let ch = command[index..].chars().next().expect("valid boundary");
                if ch.is_whitespace() {
                    break;
                }
                index += ch.len_utf8();
            }
        }
    }
    index
}

fn looks_like_env_assignment(token: &str) -> bool {
    let Some((name, _value)) = token.split_once('=') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn decode_shell_word(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    out.push(inner);
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => match chars.peek().copied() {
                            Some(next @ ('$' | '`' | '"' | '\\' | '\n')) => {
                                chars.next();
                                out.push(next);
                            }
                            _ => out.push('\\'),
                        },
                        _ => out.push(inner),
                    }
                }
                if !closed {
                    return None;
                }
            }
            '\\' => {
                let next = chars.next()?;
                if next != '\n' {
                    out.push(next);
                }
            }
            _ => out.push(ch),
        }
    }
    Some(out)
}

fn has_expansion(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '$' | '`' | '*' | '?' | '[' | ']' | '~' | '<' | '>' | '{' | '}'
        )
    })
}

#[derive(Debug, Clone)]
struct SudoInvocation {
    start: usize,
    end: usize,
    word: String,
}

/// Every literal sudo executable word at a command position (or after `env`).
fn find_sudo_invocations(command: &str) -> Vec<SudoInvocation> {
    const VALUE_OPTIONS: [&str; 6] = ["-u", "--unset", "-C", "--chdir", "-a", "--argv0"];
    const FLAG_OPTIONS: [&str; 6] = [
        "-i",
        "--ignore-environment",
        "-0",
        "--null",
        "-v",
        "--debug",
    ];

    let mut invocations = Vec::new();
    let mut in_env = false;
    let mut env_operand = false;
    let mut env_options = false;
    for token in scan_shell(command) {
        let text = &command[token.start..token.end];
        if token.kind == TokenKind::Op || (token.kind == TokenKind::Whitespace && text == "\n") {
            in_env = false;
            env_operand = false;
            env_options = false;
        }
        if token.kind != TokenKind::Word || !(token.at_command_start || in_env) {
            continue;
        }
        let Some(word) = decode_shell_word(text) else {
            in_env = false;
            continue;
        };
        if has_expansion(text) {
            in_env = false;
            continue;
        }
        if in_env {
            if env_operand {
                env_operand = false;
                continue;
            }
            if env_options && (word == "-" || word == "--") {
                env_options = false;
                continue;
            }
            if env_options && VALUE_OPTIONS.contains(&word.as_str()) {
                env_operand = true;
                continue;
            }
            if env_options
                && (FLAG_OPTIONS.contains(&word.as_str())
                    || VALUE_OPTIONS
                        .iter()
                        .filter(|option| option.starts_with("--"))
                        .any(|option| word.starts_with(&format!("{option}=")))
                    || ["-u", "-C", "-a"]
                        .iter()
                        .any(|option| word.starts_with(option) && word.len() > 2))
            {
                continue;
            }
            if env_options && word.starts_with('-') {
                in_env = false;
                continue;
            }
            if looks_like_env_assignment(&word) {
                env_options = false;
                continue;
            }
        } else if looks_like_env_assignment(text) {
            continue;
        }
        let executable = word.rsplit('/').next().unwrap_or(&word);
        in_env = executable == "env";
        env_options = in_env;
        if executable == "sudo" {
            invocations.push(SudoInvocation {
                start: token.start,
                end: token.end,
                word,
            });
        }
    }
    invocations
}

/// Number of literal sudo executable words in `command`.
pub fn count_sudo_invocations(command: &str) -> usize {
    find_sudo_invocations(command).len()
}

#[derive(Debug)]
struct Rewritten {
    command: String,
    count: usize,
}

/// Rewrite counted sudo words to the askpass form: `SUDO_ASKPASS=<helper> sudo -A ...`.
pub fn rewrite_for_askpass(command: &str, helper: &Path) -> String {
    rewrite_sudo(command, Some(helper)).command
}

/// Rewrite counted sudo words to `sudo -S -p ''` (one password line per invocation on stdin).
///
/// Kept for parity with the oracle's default form. The approval layer refuses `sudo -S`, so
/// [`SudoConfig::prepare`] always uses the askpass form; callers should not select this path
/// without an explicit operator decision.
pub fn rewrite_for_stdin(command: &str) -> String {
    rewrite_sudo(command, None).command
}

fn rewrite_sudo(command: &str, helper: Option<&Path>) -> Rewritten {
    let invocations = find_sudo_invocations(command);
    let count = invocations.len();
    if count == 0 {
        return Rewritten {
            command: command.to_owned(),
            count: 0,
        };
    }
    let quoted_helper = helper.map(|path| shell_quote(&path.display().to_string()));
    let mut out = String::with_capacity(command.len() + count * 64);
    let mut last = 0usize;
    for invocation in &invocations {
        out.push_str(&command[last..invocation.start]);
        if let Some(helper) = &quoted_helper {
            out.push_str("SUDO_ASKPASS=");
            out.push_str(helper);
            out.push(' ');
        }
        out.push_str(&command[invocation.start..invocation.end]);
        if helper.is_some() {
            out.push_str(" -A");
        } else {
            out.push_str(" -S -p ''");
        }
        last = invocation.end;
    }
    out.push_str(&command[last..]);
    Rewritten {
        command: out,
        count,
    }
}

/// Why a counted sudo already chooses its own input channel, if it does.
fn own_input_option(command: &str) -> Result<Option<String>, SudoError> {
    for invocation in find_sudo_invocations(command) {
        if sudo_word_carries_own_input(command, invocation.end)? {
            return Ok(Some(format!(
                "{} already carries an option that selects its stdin or askpass source",
                invocation.word
            )));
        }
    }
    Ok(None)
}

fn sudo_word_carries_own_input(command: &str, word_end: usize) -> Result<bool, SudoError> {
    const VALUE_SHORT: &str = "ugpCDrtUTRhc";
    const VALUE_LONG: [&str; 11] = [
        "--user",
        "--group",
        "--prompt",
        "--close-from",
        "--chdir",
        "--chroot",
        "--role",
        "--type",
        "--other-user",
        "--command-timeout",
        "--host",
    ];
    let mut skip_value = false;
    for token in scan_shell(&command[word_end..]) {
        let raw = &command[word_end + token.start..word_end + token.end];
        if token.kind == TokenKind::Op || token.kind == TokenKind::Comment {
            return Ok(false);
        }
        if token.kind == TokenKind::Whitespace {
            if raw == "\n" {
                return Ok(false);
            }
            continue;
        }
        if skip_value {
            skip_value = false;
            continue;
        }
        if is_redirection(raw) {
            skip_value = is_bare_redirection(raw);
            continue;
        }
        if raw.contains('$') || raw.contains('`') {
            return Err(SudoError::UnverifiableWord {
                word: raw.to_owned(),
            });
        }
        let Some(word) = decode_shell_word(raw) else {
            return Err(SudoError::UnverifiableWord {
                word: raw.to_owned(),
            });
        };
        if word == "--stdin" || word == "--askpass" {
            return Ok(true);
        }
        if word == "--" || word == "-" || !word.starts_with('-') {
            return Ok(false);
        }
        if let Some(long) = word.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            let canonical = format!("--{name}");
            skip_value = VALUE_LONG.contains(&canonical.as_str());
            continue;
        }
        for (index, ch) in word[1..].char_indices() {
            if ch == 'S' || ch == 'A' {
                return Ok(true);
            }
            if VALUE_SHORT.contains(ch) {
                skip_value = index + ch.len_utf8() == word[1..].len();
                break;
            }
        }
    }
    Ok(false)
}

fn is_redirection(raw: &str) -> bool {
    let rest = raw.trim_start_matches(|ch: char| ch.is_ascii_digit());
    rest.starts_with('<')
        || rest.starts_with('>')
        || (rest.starts_with('&') && rest[1..].starts_with('>'))
}

fn is_bare_redirection(raw: &str) -> bool {
    let rest = raw.trim_start_matches(|ch: char| ch.is_ascii_digit());
    matches!(rest, "<<" | "<<<" | "<<-" | "<>" | ">>" | ">|" | "<" | ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_finds_command_position_sudo_only() {
        assert_eq!(count_sudo_invocations("echo sudo"), 0);
        assert_eq!(count_sudo_invocations("'sudo' true"), 1);
        assert_eq!(count_sudo_invocations("FOO=1 sudo true"), 1);
        assert_eq!(count_sudo_invocations("env FOO=1 sudo true"), 1);
        assert_eq!(count_sudo_invocations("sudo a && sudo b"), 2);
        assert_eq!(count_sudo_invocations("printf '%s' 'sudo'"), 0);
    }

    #[cfg(unix)]
    #[test]
    fn password_is_not_in_the_rewritten_command_or_debug() {
        let config = SudoConfig::without_password().with_password("hunter2");
        let plan = config.prepare("sudo -u root true").expect("prepared");
        assert!(!plan.command().contains("hunter2"));
        assert!(!format!("{plan:?}").contains("hunter2"));
        assert!(plan.command().contains("sudo -A"));
        assert!(plan.command().starts_with("SUDO_ASKPASS="));
    }

    #[cfg(not(unix))]
    #[test]
    fn password_askpass_is_refused_without_leaking_the_secret() {
        let config = SudoConfig::without_password().with_password("hunter2");
        let error = config
            .prepare("sudo -u root true")
            .expect_err("askpass is offered without a Unix helper protocol");
        assert!(
            matches!(error, SudoError::Unsupported { .. }),
            "unexpected error: {error}"
        );
        assert!(!error.to_string().contains("hunter2"));
        assert!(!format!("{config:?}").contains("hunter2"));
    }

    #[test]
    fn no_password_refuses_before_creating_a_helper() {
        let error = SudoConfig::without_password()
            .prepare("sudo true")
            .expect_err("refused");
        assert!(matches!(error, SudoError::NoAskpass { count: 1 }));
    }

    #[test]
    fn own_stdin_or_askpass_is_refused() {
        let config = SudoConfig::without_password().with_password("x");
        for command in ["sudo -S true", "sudo --stdin true", "sudo -A true"] {
            let error = config.prepare(command).expect_err("refused");
            assert!(
                matches!(error, SudoError::ConflictingOption { .. }),
                "{command}: {error}"
            );
        }
    }

    #[test]
    fn debug_of_the_secret_is_redacted() {
        assert_eq!(
            format!("{:?}", SudoSecret::new("hunter2")),
            "SudoSecret([REDACTED])"
        );
    }
}
