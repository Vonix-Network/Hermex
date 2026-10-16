//! Minimal durable, profile-isolated JSON-lines session storage.
//!
//! This is deliberately a bounded foundation, not parity with the official
//! Hermes SQLite `state.db`. It stores only an id and opaque payload per line;
//! richer state and SQLite compatibility remain outside this lane.

use crate::profile_scope::{ProfileScope, ProfileScopeError};
use std::{
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum SessionStoreError {
    Io(io::Error),
    Profile(ProfileScopeError),
    InvalidRecord(String),
    LockTimeout(PathBuf),
}

impl fmt::Display for SessionStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "session store I/O error: {error}"),
            Self::Profile(error) => write!(formatter, "profile scope error: {error}"),
            Self::InvalidRecord(message) => write!(formatter, "invalid session record: {message}"),
            Self::LockTimeout(path) => {
                write!(
                    formatter,
                    "timed out acquiring session store lock: {}",
                    path.display()
                )
            }
        }
    }
}

impl Error for SessionStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Profile(error) => Some(error),
            Self::InvalidRecord(_) | Self::LockTimeout(_) => None,
        }
    }
}

impl From<io::Error> for SessionStoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProfileScopeError> for SessionStoreError {
    fn from(error: ProfileScopeError) -> Self {
        Self::Profile(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub payload: String,
}

impl SessionRecord {
    pub fn new(
        id: impl Into<String>,
        payload: impl Into<String>,
    ) -> Result<Self, SessionStoreError> {
        let id = id.into();
        if id.is_empty() {
            return Err(SessionStoreError::InvalidRecord(
                "session id must not be empty".into(),
            ));
        }
        Ok(Self {
            id,
            payload: payload.into(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReadReport {
    pub records: Vec<SessionRecord>,
    pub malformed_records: usize,
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    scope: ProfileScope,
    path: PathBuf,
}

impl SessionStore {
    pub fn open(scope: ProfileScope) -> Result<Self, SessionStoreError> {
        fs::create_dir_all(scope.profile_dir())?;
        let path = scope.session_store_path();
        Ok(Self { scope, path })
    }

    pub fn scope(&self) -> &ProfileScope {
        &self.scope
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, record: &SessionRecord) -> Result<(), SessionStoreError> {
        if record.id.is_empty() {
            return Err(SessionStoreError::InvalidRecord(
                "session id must not be empty".into(),
            ));
        }

        let _lock = StoreLock::acquire(&self.lock_path())?;
        let mut contents = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        contents.extend_from_slice(encode_record(record).as_bytes());
        contents.push(b'\n');
        atomic_replace(&self.path, &contents)
    }

    pub fn create(&self, payload: impl Into<String>) -> Result<SessionRecord, SessionStoreError> {
        let record = SessionRecord::new(next_session_id(), payload)?;
        self.append(&record)?;
        Ok(record)
    }

    /// Read valid records while retaining a count of malformed JSON lines.
    /// Malformed records are isolated to their line and never prevent the
    /// remaining durable records from being recovered.
    pub fn read_report(&self) -> Result<SessionReadReport, SessionStoreError> {
        let contents = match fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };

        let mut records = Vec::new();
        let mut malformed_records = 0;
        for line in contents.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match parse_record(line) {
                Ok(record) => records.push(record),
                Err(_) => malformed_records += 1,
            }
        }
        Ok(SessionReadReport {
            records,
            malformed_records,
        })
    }

    pub fn read_all(&self) -> Result<Vec<SessionRecord>, SessionStoreError> {
        Ok(self.read_report()?.records)
    }

    fn lock_path(&self) -> PathBuf {
        self.path.with_extension("jsonl.lock")
    }
}

struct StoreLock {
    path: PathBuf,
    _file: File,
}

impl StoreLock {
    fn acquire(path: &Path) -> Result<Self, SessionStoreError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match OpenOptions::new().create_new(true).write(true).open(path) {
                Ok(file) => {
                    return Ok(Self {
                        path: path.to_path_buf(),
                        _file: file,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(SessionStoreError::LockTimeout(path.to_path_buf()));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn next_session_id() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("session-{timestamp}-{}-{sequence}", process::id())
}

fn atomic_replace(path: &Path, contents: &[u8]) -> Result<(), SessionStoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| SessionStoreError::InvalidRecord("session path has no parent".into()))?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .ok_or_else(|| SessionStoreError::InvalidRecord("session path has no file name".into()))?
        .to_string_lossy();
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}",
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    let write_result = (|| -> Result<(), io::Error> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result.map_err(SessionStoreError::Io)
}

fn encode_record(record: &SessionRecord) -> String {
    format!(
        "{{\"id\":\"{}\",\"payload\":\"{}\"}}",
        escape_json_string(&record.id),
        escape_json_string(&record.payload)
    )
}

fn escape_json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\u{08}' => escaped.push_str("\\b"),
            '\u{0c}' => escaped.push_str("\\f"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character <= '\u{1f}' => {
                use std::fmt::Write as _;
                write!(escaped, "\\u{:04x}", character as u32).expect("writing String cannot fail");
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn parse_record(line: &str) -> Result<SessionRecord, SessionStoreError> {
    let mut parser = JsonParser::new(line);
    parser.skip_whitespace();
    parser.expect('{')?;

    let mut id = None;
    let mut payload = None;
    loop {
        parser.skip_whitespace();
        if parser.consume('}') {
            break;
        }
        let key = parser.parse_string()?;
        parser.skip_whitespace();
        parser.expect(':')?;
        let value = parser.parse_string()?;
        match key.as_str() {
            "id" if id.is_none() => id = Some(value),
            "payload" if payload.is_none() => payload = Some(value),
            "id" | "payload" => return parser.error("duplicate record field"),
            _ => return parser.error("unknown record field"),
        }
        parser.skip_whitespace();
        if parser.consume('}') {
            break;
        }
        parser.expect(',')?;
        parser.skip_whitespace();
        if parser.peek() == Some('}') {
            return parser.error("trailing comma");
        }
    }

    parser.skip_whitespace();
    if !parser.at_end() {
        return parser.error("trailing data");
    }
    SessionRecord::new(
        id.ok_or_else(|| SessionStoreError::InvalidRecord("missing id".into()))?,
        payload.ok_or_else(|| SessionStoreError::InvalidRecord("missing payload".into()))?,
    )
}

struct JsonParser {
    characters: Vec<char>,
    position: usize,
}

impl JsonParser {
    fn new(input: &str) -> Self {
        Self {
            characters: input.chars().collect(),
            position: 0,
        }
    }

    fn at_end(&self) -> bool {
        self.position == self.characters.len()
    }

    fn peek(&self) -> Option<char> {
        self.characters.get(self.position).copied()
    }

    fn consume(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: char) -> Result<(), SessionStoreError> {
        if self.consume(expected) {
            Ok(())
        } else {
            self.error(format!("expected {expected:?}"))
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(' ' | '\n' | '\r' | '\t')) {
            self.position += 1;
        }
    }

    fn parse_string(&mut self) -> Result<String, SessionStoreError> {
        self.expect('"')?;
        let mut value = String::new();
        loop {
            let character = self
                .peek()
                .ok_or_else(|| SessionStoreError::InvalidRecord("unterminated string".into()))?;
            self.position += 1;
            match character {
                '"' => return Ok(value),
                '\\' => value.push_str(&self.parse_escape()?),
                character if character <= '\u{1f}' => {
                    return self.error("unescaped control character in string")
                }
                character => value.push(character),
            }
        }
    }

    fn parse_escape(&mut self) -> Result<String, SessionStoreError> {
        match self
            .peek()
            .ok_or_else(|| SessionStoreError::InvalidRecord("unterminated escape".into()))?
        {
            '"' | '\\' | '/' => {
                let escaped = self.peek().expect("peek just succeeded");
                self.position += 1;
                Ok(escaped.to_string())
            }
            'b' => {
                self.position += 1;
                Ok("\u{08}".to_string())
            }
            'f' => {
                self.position += 1;
                Ok("\u{0c}".to_string())
            }
            'n' => {
                self.position += 1;
                Ok("\n".to_string())
            }
            'r' => {
                self.position += 1;
                Ok("\r".to_string())
            }
            't' => {
                self.position += 1;
                Ok("\t".to_string())
            }
            'u' => {
                self.position += 1;
                let codepoint = self.parse_unicode_escape_code_unit()?;
                match codepoint {
                    0xD800..=0xDBFF => {
                        if !self.consume('\\') || !self.consume('u') {
                            return self.error("high surrogate must be followed by low surrogate");
                        }
                        let low = self.parse_unicode_escape_code_unit()?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return self.error("high surrogate must be followed by low surrogate");
                        }
                        let scalar = 0x1_0000
                            + ((u32::from(codepoint) - 0xD800) << 10)
                            + (u32::from(low) - 0xDC00);
                        let character = char::from_u32(scalar).ok_or_else(|| {
                            SessionStoreError::InvalidRecord("invalid unicode codepoint".into())
                        })?;
                        Ok(character.to_string())
                    }
                    0xDC00..=0xDFFF => self.error("unpaired low surrogate"),
                    codepoint => {
                        let character = char::from_u32(u32::from(codepoint)).ok_or_else(|| {
                            SessionStoreError::InvalidRecord("invalid unicode codepoint".into())
                        })?;
                        Ok(character.to_string())
                    }
                }
            }
            _ => self.error("invalid string escape"),
        }
    }

    fn parse_unicode_escape_code_unit(&mut self) -> Result<u16, SessionStoreError> {
        let mut codepoint = 0u16;
        for _ in 0..4 {
            let digit = self
                .peek()
                .ok_or_else(|| SessionStoreError::InvalidRecord("short unicode escape".into()))?;
            self.position += 1;
            codepoint = codepoint * 16
                + digit.to_digit(16).ok_or_else(|| {
                    SessionStoreError::InvalidRecord("invalid unicode escape".into())
                })? as u16;
        }
        Ok(codepoint)
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T, SessionStoreError> {
        Err(SessionStoreError::InvalidRecord(message.into()))
    }
}
