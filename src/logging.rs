//! Structured logging, redaction, rotation, panic capture and diagnostics bundles.
//!
//! One stream (`<profile logs>/hermex.log`, JSON lines by default, human-readable via
//! `logging.format: human`) carries backend, web server, gateway, provider/tool and desktop
//! /frontend events so a single run can be traced with session/request/provider/tool-call
//! correlation ids. Records are redacted by default (API keys, OAuth tokens, Authorization
//! headers, cookies, prompt/message content). The writer is a bounded `sync_channel` drained by
//! one background thread: a full queue drops and counts records instead of blocking a caller,
//! so logging can never re-introduce the renderer/gateway saturation stalls.
//!
//! Panics are written synchronously (bypassing the queue) with a backtrace before the previous
//! hook runs. Rotated files are bounded by size, age and a hard total-bytes cap.

use chrono::Utc;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_SIZE_MB: u64 = 5;
const DEFAULT_BACKUP_COUNT: usize = 5;
const DEFAULT_MAX_AGE_DAYS: u64 = 7;
const DEFAULT_MAX_TOTAL_MB: u64 = 25;
const DEFAULT_QUEUE_CAPACITY: usize = 4096;
const LOG_FILE_NAME: &str = "hermex.log";
pub const REDACTED: &str = "[REDACTED]";

/// Severity for structured records (ordered so `>=` filters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(name: &str) -> Self {
        match name.trim().to_ascii_uppercase().as_str() {
            "DEBUG" | "TRACE" => LogLevel::Debug,
            "WARNING" | "WARN" => LogLevel::Warn,
            "ERROR" | "CRITICAL" | "FATAL" => LogLevel::Error,
            _ => LogLevel::Info,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Human,
}

impl LogFormat {
    pub fn parse(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "human" | "text" | "plain" | "console" => LogFormat::Human,
            _ => LogFormat::Json,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LogFormat::Json => "json",
            LogFormat::Human => "human",
        }
    }
}

/// Resolved logging configuration (`config.yaml` `logging:` section + env overrides).
#[derive(Debug, Clone, PartialEq)]
pub struct LogConfig {
    pub level: LogLevel,
    pub format: LogFormat,
    pub path: PathBuf,
    pub max_size_bytes: u64,
    pub backup_count: usize,
    pub max_age_days: u64,
    pub max_total_bytes: u64,
    pub verbose: bool,
    pub queue_capacity: usize,
}

impl LogConfig {
    /// Sane defaults rooted at the Hermex home (`<home>/logs/hermex.log`), overriding from the
    /// profile's `config.yaml` `logging:` map and `HERMEX_LOG_*` environment variables.
    pub fn load(home: &Path) -> Self {
        let mut config = Self::defaults(home);
        if let Ok(text) = fs::read_to_string(home.join("config.yaml")) {
            if let Ok(serde_yaml::Value::Mapping(root)) =
                serde_yaml::from_str::<serde_yaml::Value>(&text)
            {
                let logging = root
                    .get(serde_yaml::Value::String("logging".to_owned()))
                    .and_then(serde_yaml::Value::as_mapping)
                    .cloned()
                    .unwrap_or_default();
                let get = |key: &str| {
                    logging
                        .get(serde_yaml::Value::String(key.to_owned()))
                        .cloned()
                };
                if let Some(level) = get("level").and_then(|v| yaml_scalar_string(&v)) {
                    config.level = LogLevel::parse(&level);
                }
                if let Some(format) = get("format").and_then(|v| yaml_scalar_string(&v)) {
                    config.format = LogFormat::parse(&format);
                }
                if let Some(path) = get("path").and_then(|v| yaml_scalar_string(&v)) {
                    let trimmed = path.trim();
                    if !trimmed.is_empty() {
                        let raw = PathBuf::from(trimmed);
                        config.path = if raw.is_absolute() {
                            raw
                        } else {
                            home.join(raw)
                        };
                    }
                }
                if let Some(mb) = get("max_size_mb").and_then(|v| yaml_scalar_u64(&v)) {
                    config.max_size_bytes = mb.max(1) * 1024 * 1024;
                }
                if let Some(count) = get("backup_count").and_then(|v| yaml_scalar_u64(&v)) {
                    config.backup_count = count.min(64) as usize;
                }
                if let Some(days) = get("max_age_days").and_then(|v| yaml_scalar_u64(&v)) {
                    config.max_age_days = days;
                }
                if let Some(mb) = get("max_total_mb").and_then(|v| yaml_scalar_u64(&v)) {
                    config.max_total_bytes = mb.max(1) * 1024 * 1024;
                }
                if let Some(verbose) = get("verbose").and_then(|v| yaml_scalar_bool(&v)) {
                    config.verbose = verbose;
                }
                if let Some(capacity) = get("queue_capacity").and_then(|v| yaml_scalar_u64(&v)) {
                    config.queue_capacity = (capacity.max(1) as usize).min(1_000_000);
                }
            }
        }
        if let Ok(value) = std::env::var("HERMEX_LOG_LEVEL") {
            if !value.trim().is_empty() {
                config.level = LogLevel::parse(&value);
            }
        }
        if let Ok(value) = std::env::var("HERMEX_LOG_FORMAT") {
            if !value.trim().is_empty() {
                config.format = LogFormat::parse(&value);
            }
        }
        if let Ok(value) = std::env::var("HERMEX_LOG_PATH") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                let raw = PathBuf::from(trimmed);
                config.path = if raw.is_absolute() {
                    raw
                } else {
                    home.join(raw)
                };
            }
        }
        if let Ok(value) = std::env::var("HERMEX_LOG_VERBOSE") {
            config.verbose = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        config.max_total_bytes = config.max_total_bytes.max(config.max_size_bytes);
        config
    }

    pub fn defaults(home: &Path) -> Self {
        Self {
            level: LogLevel::Info,
            format: LogFormat::Json,
            path: home.join("logs").join(LOG_FILE_NAME),
            max_size_bytes: DEFAULT_MAX_SIZE_MB * 1024 * 1024,
            backup_count: DEFAULT_BACKUP_COUNT,
            max_age_days: DEFAULT_MAX_AGE_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_MB * 1024 * 1024,
            verbose: false,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Non-secret summary safe for diagnostics bundles and the UI.
    pub fn summary(&self) -> Value {
        json!({
            "level": self.level.as_str(),
            "format": self.format.as_str(),
            "path": self.path.to_string_lossy(),
            "max_size_mb": self.max_size_bytes / (1024 * 1024),
            "backup_count": self.backup_count,
            "max_age_days": self.max_age_days,
            "max_total_mb": self.max_total_bytes / (1024 * 1024),
            "verbose": self.verbose,
            "queue_capacity": self.queue_capacity,
        })
    }
}

fn yaml_scalar_string(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn yaml_scalar_u64(value: &serde_yaml::Value) -> Option<u64> {
    match value {
        serde_yaml::Value::Number(number) => number.as_u64(),
        serde_yaml::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn yaml_scalar_bool(value: &serde_yaml::Value) -> Option<bool> {
    match value {
        serde_yaml::Value::Bool(flag) => Some(*flag),
        serde_yaml::Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Correlation ids attached to a log record. Session and tool-call ids are hashed (or truncated
/// with opt-in verbose logging) at render time; the same id hashes identically in every component.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Correlation {
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub provider: Option<String>,
    pub tool_call_id: Option<String>,
}

impl Correlation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn session(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    pub fn request(mut self, id: impl Into<String>) -> Self {
        self.request_id = Some(id.into());
        self
    }

    pub fn provider(mut self, name: impl Into<String>) -> Self {
        self.provider = Some(name.into());
        self
    }

    pub fn tool_call(mut self, id: impl Into<String>) -> Self {
        self.tool_call_id = Some(id.into());
        self
    }

    fn merge_missing_from(&mut self, other: &Correlation) {
        if self.session_id.is_none() {
            self.session_id = other.session_id.clone();
        }
        if self.request_id.is_none() {
            self.request_id = other.request_id.clone();
        }
        if self.provider.is_none() {
            self.provider = other.provider.clone();
        }
        if self.tool_call_id.is_none() {
            self.tool_call_id = other.tool_call_id.clone();
        }
    }
}

thread_local! {
    static CURRENT_CORRELATION: std::cell::RefCell<Correlation> =
        const { std::cell::RefCell::new(Correlation { session_id: None, request_id: None, provider: None, tool_call_id: None }) };
}

pub fn current_correlation() -> Correlation {
    CURRENT_CORRELATION.with(|slot| slot.borrow().clone())
}

pub fn set_correlation(correlation: Correlation) {
    CURRENT_CORRELATION.with(|slot| *slot.borrow_mut() = correlation);
}

pub fn clear_correlation() {
    set_correlation(Correlation::default());
}

/// Run *f* with *correlation* as the ambient scope, restoring the previous scope afterwards.
pub fn with_correlation<R>(correlation: Correlation, f: impl FnOnce() -> R) -> R {
    let previous = current_correlation();
    let mut merged = correlation;
    merged.merge_missing_from(&previous);
    set_correlation(merged);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    set_correlation(previous);
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Stable, non-reversible id for logs: `sha256:<first 12 hex>`.
pub fn hash_id(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

fn short_id(raw: &str) -> String {
    raw.chars().take(12).collect()
}

/// Random request correlation id (not secret; safe to show verbatim).
pub fn new_request_id() -> String {
    crate::web_common::random_hex(6)
}

fn timestamp() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if matches!(
                character,
                '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            ) {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    let key = key.trim_start_matches("x-").replace('-', "_");
    matches!(
        key.as_str(),
        "api_key"
            | "apikey"
            | "key"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "oath_token"
            | "oauth_token"
            | "auth_token"
            | "session_token"
            | "bearer"
            | "authorization"
            | "cookie"
            | "cookies"
            | "set_cookie"
            | "password"
            | "passwd"
            | "secret"
            | "client_secret"
            | "credential"
            | "credentials"
            | "private_key"
            | "code_verifier"
            | "api_key_env"
    ) || key.ends_with("_secret")
        || key.ends_with("_password")
        || key.ends_with("_token")
        || key.ends_with("_api_key")
}

fn is_content_key(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    matches!(
        key.as_str(),
        "content"
            | "prompt"
            | "message_content"
            | "messages"
            | "text"
            | "body"
            | "arguments"
            | "tool_arguments"
    ) || key.ends_with("_content")
}

/// Mask `Cookie:` / `Set-Cookie:` header values.
fn redact_cookies(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut search = 0usize;
    while search < bytes.len() {
        let Some(offset) = lower[search..].find("cookie") else {
            break;
        };
        let start = search + offset;
        let before_ok =
            start == 0 || !bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'-';
        let after = &text[start + "cookie".len()..];
        let colon = match after.find(':') {
            Some(index) if index <= 16 => index,
            _ => {
                search = start + "cookie".len();
                continue;
            }
        };
        let value_start = start + "cookie".len() + colon + 1;
        let mut value_end = value_start;
        while value_end < bytes.len() && bytes[value_end] != b'\n' && bytes[value_end] != b'\r' {
            value_end += 1;
        }
        let mut trimmed_start = value_start;
        while trimmed_start < value_end && bytes[trimmed_start] == b' ' {
            trimmed_start += 1;
        }
        if !before_ok || trimmed_start >= value_end {
            search = start + "cookie".len();
            continue;
        }
        out.push_str(&text[copied..trimmed_start]);
        out.push_str(REDACTED);
        copied = value_end;
        search = value_end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Default redaction for arbitrary text: cookies plus the shared shape redactor (API keys,
/// OAuth tokens, JWTs, Authorization headers, URL credentials, assignments, private keys).
pub fn redact_text(text: &str) -> String {
    let cookies = redact_cookies(text);
    crate::util::redact::redact_shapes(&cookies)
}

fn sanitize_value(key: &str, value: &Value, verbose: bool) -> Value {
    if is_sensitive_key(key) {
        return Value::String(REDACTED.to_owned());
    }
    if is_content_key(key) && !verbose {
        return Value::String(format!("{} ({} chars)", REDACTED, value.to_string().len()));
    }
    match value {
        Value::String(text) => {
            if key.eq_ignore_ascii_case("session_id")
                || key.eq_ignore_ascii_case("tool_call_id")
                || key.eq_ignore_ascii_case("call_id")
                || key.eq_ignore_ascii_case("durable_session_id")
            {
                if verbose {
                    Value::String(short_id(text))
                } else {
                    Value::String(hash_id(text))
                }
            } else {
                Value::String(redact_text(text))
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_value(key, item, verbose))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (child_key, child) in map {
                out.insert(child_key.clone(), sanitize_value(child_key, child, verbose));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn sanitize_fields(fields: &[(&str, Value)], verbose: bool) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (key, value) in fields {
        out.insert((*key).to_owned(), sanitize_value(key, value, verbose));
    }
    out
}

fn render_correlation(correlation: &Correlation, verbose: bool) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(session) = correlation.session_id.as_deref().filter(|v| !v.is_empty()) {
        out.insert(
            "session_id".to_owned(),
            Value::String(if verbose {
                short_id(session)
            } else {
                hash_id(session)
            }),
        );
    }
    if let Some(request) = correlation
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        out.insert(
            "request_id".to_owned(),
            Value::String(request.chars().take(48).collect()),
        );
    }
    if let Some(provider) = correlation
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        out.insert(
            "provider".to_owned(),
            Value::String(redact_text(&provider.chars().take(80).collect::<String>())),
        );
    }
    if let Some(tool_call) = correlation
        .tool_call_id
        .as_deref()
        .filter(|v| !v.is_empty())
    {
        out.insert(
            "tool_call_id".to_owned(),
            Value::String(if verbose {
                short_id(tool_call)
            } else {
                hash_id(tool_call)
            }),
        );
    }
    out
}

fn render_record(
    level: LogLevel,
    component: &str,
    message: &str,
    fields: &[(&str, Value)],
    correlation: &Correlation,
    format: LogFormat,
    verbose: bool,
) -> String {
    let component = sanitize_text(component);
    let message = redact_text(&sanitize_text(message));
    let correlation_fields = render_correlation(correlation, verbose);
    let sanitized_fields = sanitize_fields(fields, verbose);
    match format {
        LogFormat::Json => {
            let mut object = Map::new();
            object.insert("ts".to_owned(), Value::String(timestamp()));
            object.insert("level".to_owned(), Value::String(level.as_str().to_owned()));
            object.insert("component".to_owned(), Value::String(component));
            object.insert("msg".to_owned(), Value::String(message));
            for (key, value) in &correlation_fields {
                object.insert(key.clone(), value.clone());
            }
            for (key, value) in &sanitized_fields {
                if !object.contains_key(key) {
                    object.insert(key.clone(), value.clone());
                }
            }
            serde_json::to_string(&Value::Object(object)).unwrap_or_else(|_| "{}".to_owned())
        }
        LogFormat::Human => {
            let mut line = format!("{} {} {}", timestamp(), level.as_str(), component);
            if let Some(session) = correlation_fields.get("session_id") {
                line.push_str(&format!(" [session={}]", value_text(session)));
            }
            if let Some(request) = correlation_fields.get("request_id") {
                line.push_str(&format!(" [req={}]", value_text(request)));
            }
            if let Some(provider) = correlation_fields.get("provider") {
                line.push_str(&format!(" [provider={}]", value_text(provider)));
            }
            if let Some(tool_call) = correlation_fields.get("tool_call_id") {
                line.push_str(&format!(" [tool_call={}]", value_text(tool_call)));
            }
            line.push_str(": ");
            line.push_str(&message);
            for (key, value) in &sanitized_fields {
                line.push_str(&format!(" {key}={}", value_text(value)));
            }
            line
        }
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Bounded appending writer with size/age rotation and a hard retention cap.
pub struct RotatingWriter {
    path: PathBuf,
    max_size_bytes: u64,
    backup_count: usize,
    max_age_days: u64,
    max_total_bytes: u64,
    file: Option<File>,
}

impl RotatingWriter {
    pub fn open(config: &LogConfig) -> Result<Self, String> {
        if let Some(parent) = config.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|error| {
                format!("cannot create log directory {}: {error}", parent.display())
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let mut writer = Self {
            path: config.path.clone(),
            max_size_bytes: config.max_size_bytes.max(1),
            backup_count: config.backup_count,
            max_age_days: config.max_age_days,
            max_total_bytes: config.max_total_bytes.max(config.max_size_bytes),
            file: None,
        };
        writer.file = Some(writer.open_active()?);
        writer.prune(SystemTime::now());
        Ok(writer)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_active(&self) -> Result<File, String> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&self.path)
            .map_err(|error| format!("cannot open log file {}: {error}", self.path.display()))
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        let mut raw = self.path.as_os_str().to_os_string();
        raw.push(format!(".{index}"));
        PathBuf::from(raw)
    }

    /// Rotate by age when the active file's mtime is older than `max_age_days`.
    fn rotate_if_aged(&mut self, now: SystemTime) {
        if self.max_age_days == 0 {
            return;
        }
        let max_age = Duration::from_secs(self.max_age_days.saturating_mul(86_400));
        let Ok(metadata) = fs::metadata(&self.path) else {
            return;
        };
        let Ok(modified) = metadata.modified() else {
            return;
        };
        if metadata.len() > 0 && now.duration_since(modified).is_ok_and(|age| age >= max_age) {
            self.rotate();
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        if self.backup_count == 0 {
            let _ = fs::remove_file(&self.path);
        } else {
            let _ = fs::remove_file(self.backup_path(self.backup_count));
            for index in (1..self.backup_count).rev() {
                let from = self.backup_path(index);
                let to = self.backup_path(index + 1);
                if from.exists() {
                    let _ = fs::rename(&from, &to);
                }
            }
            if self.path.exists() {
                let _ = fs::rename(&self.path, self.backup_path(1));
            }
        }
        self.file = self.open_active().ok();
    }

    /// Remove rotated files past the age limit and enforce the hard total-bytes cap.
    fn prune(&mut self, now: SystemTime) {
        let dir = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let Some(name) = self.path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let prefix = format!("{name}.");
        let max_age = Duration::from_secs(self.max_age_days.saturating_mul(86_400));
        let mut rotated: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                if !file_name.starts_with(&prefix) {
                    continue;
                }
                let suffix = &file_name[prefix.len()..];
                if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let modified = metadata.modified().unwrap_or(now);
                let path = entry.path();
                if self.max_age_days > 0
                    && now.duration_since(modified).is_ok_and(|age| age >= max_age)
                {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                rotated.push((path, modified, metadata.len()));
            }
        }
        // Drop beyond the configured backup count (oldest first).
        rotated.sort_by_key(|(path, modified, _)| {
            let index = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.rsplit('.').next())
                .and_then(|index| index.parse::<usize>().ok())
                .unwrap_or(usize::MAX);
            (index, *modified)
        });
        while rotated.len() > self.backup_count {
            let (path, _, _) = rotated.remove(0);
            let _ = fs::remove_file(path);
        }
        // Hard total-bytes cap: active + rotated must not exceed max_total_bytes.
        let active_len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let mut total: u64 = active_len + rotated.iter().map(|(_, _, len)| *len).sum::<u64>();
        while total > self.max_total_bytes && !rotated.is_empty() {
            let (path, _, len) = rotated.remove(0);
            let _ = fs::remove_file(path);
            total = total.saturating_sub(len);
        }
    }

    pub fn write_line(&mut self, line: &str, now: SystemTime) {
        self.rotate_if_aged(now);
        let current = self
            .file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map_or(0, |metadata| metadata.len());
        if current > 0 && current + line.len() as u64 + 1 > self.max_size_bytes {
            self.rotate();
            self.prune(now);
        }
        if self.file.is_none() {
            self.file = self.open_active().ok();
        }
        if let Some(file) = self.file.as_mut() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.write_all(b"\n");
            let _ = file.flush();
        }
    }
}

enum WriterMessage {
    Line(Vec<u8>),
    Flush(std::sync::mpsc::Sender<()>),
}

/// A logger writing to one rotating file through a bounded queue + background thread.
pub struct Logger {
    config: LogConfig,
    sender: SyncSender<WriterMessage>,
    dropped: Arc<AtomicU64>,
    shared_writer: Arc<Mutex<RotatingWriter>>,
}

impl Logger {
    pub fn new(config: LogConfig) -> Result<Arc<Self>, String> {
        let writer = RotatingWriter::open(&config)?;
        let shared_writer = Arc::new(Mutex::new(writer));
        let thread_writer = Arc::clone(&shared_writer);
        let (sender, receiver) = sync_channel::<WriterMessage>(config.queue_capacity.max(1));
        std::thread::Builder::new()
            .name("hermex-log-writer".to_owned())
            .spawn(move || writer_loop(receiver, thread_writer))
            .map_err(|error| format!("cannot spawn log writer: {error}"))?;
        Ok(Arc::new(Self {
            config,
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
            shared_writer,
        }))
    }

    pub fn config(&self) -> &LogConfig {
        &self.config
    }

    pub fn path(&self) -> &Path {
        &self.config.path
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Enqueue one rendered line without blocking. False when the queue is full (record dropped).
    pub fn try_enqueue(&self, line: &str) -> bool {
        match self
            .sender
            .try_send(WriterMessage::Line(line.as_bytes().to_vec()))
        {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Log one structured event with an explicit correlation (merged over the ambient scope).
    pub fn log_with(
        &self,
        component: &str,
        level: LogLevel,
        message: &str,
        fields: &[(&str, Value)],
        correlation: &Correlation,
    ) {
        if level < self.config.level {
            return;
        }
        let mut merged = correlation.clone();
        merged.merge_missing_from(&current_correlation());
        let line = render_record(
            level,
            component,
            message,
            fields,
            &merged,
            self.config.format,
            self.config.verbose,
        );
        self.try_enqueue(&line);
    }

    /// Log one structured event using the ambient thread correlation scope.
    pub fn log(&self, component: &str, level: LogLevel, message: &str, fields: &[(&str, Value)]) {
        self.log_with(component, level, message, fields, &Correlation::new());
    }

    /// Wait (bounded, never indefinitely) for the writer thread to drain what is queued.
    pub fn flush(&self) {
        let (ack_sender, ack_receiver) = std::sync::mpsc::channel();
        let mut message = WriterMessage::Flush(ack_sender);
        for _ in 0..500 {
            match self.sender.try_send(message) {
                Ok(()) => {
                    let _ = ack_receiver.recv_timeout(Duration::from_secs(2));
                    return;
                }
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }

    /// Synchronous write used by the panic hook: bypasses the queue so a crash record lands
    /// before the process exits.
    pub fn write_sync(&self, line: &str) {
        if let Ok(mut writer) = self.shared_writer.lock() {
            writer.write_line(line, SystemTime::now());
        }
    }

    /// Record a panic synchronously with a captured backtrace, then flush.
    pub fn record_panic(&self, payload: &str, location: Option<&str>, backtrace: &str) {
        let fields = vec![
            ("panic", Value::Bool(true)),
            (
                "location",
                Value::String(location.unwrap_or("unknown").to_owned()),
            ),
            ("backtrace", Value::String(redact_text(backtrace))),
        ];
        let line = render_record(
            LogLevel::Error,
            "panic",
            &format!("process panicked: {}", redact_text(payload)),
            &fields,
            &Correlation::new(),
            self.config.format,
            self.config.verbose,
        );
        self.write_sync(&line);
    }

    pub fn shutdown(&self) {
        self.flush();
    }
}

fn writer_loop(receiver: Receiver<WriterMessage>, writer: Arc<Mutex<RotatingWriter>>) {
    let mut pending: Vec<Vec<u8>> = Vec::new();
    loop {
        let message = match receiver.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                flush_pending(&writer, &mut pending);
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                flush_pending(&writer, &mut pending);
                return;
            }
        };
        match message {
            WriterMessage::Line(line) => {
                pending.push(line);
                while pending.len() < 128 {
                    match receiver.try_recv() {
                        Ok(WriterMessage::Line(line)) => pending.push(line),
                        Ok(WriterMessage::Flush(ack)) => {
                            flush_pending(&writer, &mut pending);
                            let _ = ack.send(());
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if pending.len() >= 16 {
                    flush_pending(&writer, &mut pending);
                }
            }
            WriterMessage::Flush(ack) => {
                flush_pending(&writer, &mut pending);
                let _ = ack.send(());
            }
        }
    }
}

fn flush_pending(writer: &Arc<Mutex<RotatingWriter>>, pending: &mut Vec<Vec<u8>>) {
    if pending.is_empty() {
        return;
    }
    if let Ok(mut writer) = writer.lock() {
        let now = SystemTime::now();
        for line in pending.drain(..) {
            let text = String::from_utf8_lossy(&line);
            writer.write_line(&text, now);
        }
    } else {
        pending.clear();
    }
}

static GLOBAL_LOGGER: LazyLock<Mutex<Option<Arc<Logger>>>> = LazyLock::new(|| Mutex::new(None));

fn global_slot() -> &'static Mutex<Option<Arc<Logger>>> {
    &GLOBAL_LOGGER
}

/// Initialize the process-wide logger from `<home>/config.yaml` (idempotent). Returns the active
/// logger, or an error string when the log file cannot be opened.
pub fn init(home: &Path) -> Result<Arc<Logger>, String> {
    let mut slot = global_slot()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(logger) = slot.as_ref() {
        return Ok(Arc::clone(logger));
    }
    let config = LogConfig::load(home);
    let logger = Logger::new(config)?;
    *slot = Some(Arc::clone(&logger));
    drop(slot);
    install_panic_hook();
    Ok(logger)
}

/// Initialize the process-wide logger for a resolved profile home.
pub fn init_profile(home: &crate::home::ProfileHome) -> Result<Arc<Logger>, String> {
    init(&home.home)
}

/// Replace the process-wide logger (tests and reconfiguration). Returns the previous logger.
pub fn replace_global(logger: Option<Arc<Logger>>) -> Option<Arc<Logger>> {
    let mut slot = global_slot()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    std::mem::replace(&mut *slot, logger)
}

pub fn global() -> Option<Arc<Logger>> {
    global_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(Arc::clone))
}

/// Drain the process-wide logger's queue (best-effort; called before a CLI process exits).
pub fn flush_global() {
    if let Some(logger) = global() {
        logger.flush();
    }
}

/// Emit a record on the process-wide logger (no-op when logging is not initialized).
pub fn log_event(
    component: &str,
    level: LogLevel,
    message: impl AsRef<str>,
    fields: &[(&str, Value)],
) {
    if let Some(logger) = global() {
        logger.log(component, level, message.as_ref(), fields);
    }
}

pub fn log_with_correlation(
    correlation: &Correlation,
    component: &str,
    level: LogLevel,
    message: impl AsRef<str>,
    fields: &[(&str, Value)],
) {
    if let Some(logger) = global() {
        logger.log_with(component, level, message.as_ref(), fields, correlation);
    }
}

pub fn debug(component: &str, message: impl AsRef<str>, fields: &[(&str, Value)]) {
    log_event(component, LogLevel::Debug, message, fields);
}

pub fn info(component: &str, message: impl AsRef<str>, fields: &[(&str, Value)]) {
    log_event(component, LogLevel::Info, message, fields);
}

pub fn warn(component: &str, message: impl AsRef<str>, fields: &[(&str, Value)]) {
    log_event(component, LogLevel::Warn, message, fields);
}

pub fn error(component: &str, message: impl AsRef<str>, fields: &[(&str, Value)]) {
    log_event(component, LogLevel::Error, message, fields);
}

/// Default Hermex home for a panic that happens before a profile is resolved.
fn default_home_for_panic() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HERMEX_HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(base.join(".hermex"))
}

/// Install the process-wide panic hook once: captures the panic payload, location and
/// force-captured backtrace into the structured log synchronously, then runs the previous hook.
pub fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = panic_payload_text(info.payload());
            let location = info.location().map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            });
            let backtrace = std::backtrace::Backtrace::force_capture().to_string();
            let logger =
                global().or_else(|| default_home_for_panic().and_then(|home| init(&home).ok()));
            if let Some(logger) = logger {
                logger.record_panic(&payload, location.as_deref(), &backtrace);
            }
            previous(info);
        }));
    });
}

/// Recent lines from the active structured log file (tail-bounded, re-redacted).
pub fn recent_lines(home: &Path, limit: usize) -> Vec<String> {
    let config = LogConfig::load(home);
    let Ok(bytes) = fs::read(&config.path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .take(limit.max(1))
        .map(|line| {
            let redacted = redact_text(line);
            if redacted.len() > 4000 {
                format!("{}…", &redacted[..4000])
            } else {
                redacted
            }
        })
        .collect();
    lines.reverse();
    lines
}

fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Frontend/renderer error forwarded from the desktop bridge (or any frontend). Stored in the
/// same structured stream under component `frontend`, with text redacted by the logger policy.
pub fn log_frontend(kind: &str, message: &str, at: Option<&str>) {
    let level = match kind {
        "error" | "rejection" | "console.error" | "panic" => LogLevel::Error,
        "slow-api" => LogLevel::Warn,
        _ => LogLevel::Info,
    };
    let fields = vec![
        ("kind", Value::String(kind.to_owned())),
        ("at", Value::String(at.unwrap_or("").to_owned())),
    ];
    log_event("frontend", level, message, &fields);
}

/// Desktop shell / watchdog diagnostic forwarded natively by the Tauri shell.
pub fn log_desktop(kind: &str, message: &str) {
    let level = match kind {
        "watchdog" | "watchdog-status" => LogLevel::Warn,
        "provider" | "backend" => LogLevel::Error,
        _ => LogLevel::Info,
    };
    let fields = vec![("kind", Value::String(kind.to_owned()))];
    log_event("desktop", level, message, &fields);
}

/// Diagnostics bundle export: one zip with redacted recent logs, versions, OS, and a
/// secrets-stripped config summary (provider/model names only).
pub mod diagnostics {
    use super::*;
    use crate::config;
    use crate::error::AppError;
    use crate::home::ProfileHome;

    const MAX_LOG_BYTES: u64 = 512 * 1024;
    const MAX_BUNDLE_LOG_BYTES: u64 = 1024 * 1024;

    pub fn export_bundle(
        home: &Path,
        out: Option<&Path>,
        frontend_version: Option<&str>,
    ) -> Result<PathBuf, AppError> {
        let target = out.map(Path::to_path_buf).unwrap_or_else(|| {
            let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
            home.join("logs").join(format!(
                "hermex-diagnostics-{stamp}-{}.zip",
                std::process::id()
            ))
        });
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let summary = build_summary(home, frontend_version);
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        entries.push((
            "summary.json".to_owned(),
            serde_json::to_vec_pretty(&summary)
                .map_err(|error| AppError::Config(error.to_string()))?,
        ));
        entries.push((
            "README.txt".to_owned(),
            b"Hermex diagnostics bundle\n\nsummary.json: versions, OS, redacted config summary, provider/model names.\nlogs/: recent log lines (redacted by default; prompt/message content is not included).\nAttach this zip to a bug report.\n".to_vec(),
        ));
        for (name, bytes) in collect_logs(home) {
            entries.push((format!("logs/{name}"), bytes));
        }
        write_zip(&target, &entries)?;
        Ok(target)
    }

    /// Export a bundle for a resolved profile home.
    pub fn export_for_profile(
        home: &ProfileHome,
        out: Option<&Path>,
        frontend_version: Option<&str>,
    ) -> Result<PathBuf, AppError> {
        export_bundle(&home.home, out, frontend_version)
    }

    pub fn build_summary(home: &Path, frontend_version: Option<&str>) -> Value {
        let config_value = config::load_explicit(
            &ProfileHome {
                root: home.to_path_buf(),
                home: home.to_path_buf(),
                name: "default".to_owned(),
            },
            false,
        )
        .unwrap_or(serde_yaml::Value::Null);
        let route = config::load(
            &ProfileHome {
                root: home.to_path_buf(),
                home: home.to_path_buf(),
                name: "default".to_owned(),
            },
            false,
        )
        .ok()
        .and_then(|value| crate::provider::route(&value, None, None).ok());
        let logging = LogConfig::load(home);
        json!({
            "exported_at": timestamp(),
            "app_version": crate::operations::build_version(),
            "backend_version": crate::operations::build_version(),
            "frontend_version": frontend_version
                .map(str::to_owned)
                .or_else(|| std::env::var("HERMEX_FRONTEND_VERSION").ok())
                .unwrap_or_else(|| "unknown".to_owned()),
            "release_date": crate::operations::RELEASE_DATE,
            "upstream_commit": crate::operations::UPSTREAM_COMMIT,
            "os": {
                "family": std::env::consts::FAMILY,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            },
            "home": home.to_string_lossy(),
            "config_summary": config_summary(&config_value, route.as_ref()),
            "logging": logging.summary(),
            "log_files": log_file_list(home),
            "pid": std::process::id(),
            "log_dropped": global().map(|logger| logger.dropped()).unwrap_or(0),
        })
    }

    fn config_summary(
        explicit: &serde_yaml::Value,
        route: Option<&crate::provider::ProviderRoute>,
    ) -> Value {
        let map = explicit.as_mapping();
        let provider_names: Vec<Value> = map
            .and_then(|map| map.get(serde_yaml::Value::String("providers".to_owned())))
            .and_then(serde_yaml::Value::as_mapping)
            .map(|providers| {
                let mut names: Vec<String> = providers
                    .keys()
                    .filter_map(serde_yaml::Value::as_str)
                    .map(str::to_owned)
                    .collect();
                names.sort();
                names.into_iter().map(Value::String).collect()
            })
            .unwrap_or_default();
        let custom_names: Vec<Value> = map
            .and_then(|map| map.get(serde_yaml::Value::String("custom_endpoints".to_owned())))
            .and_then(serde_yaml::Value::as_mapping)
            .map(|endpoints| {
                let mut names: Vec<String> = endpoints
                    .values()
                    .filter_map(|entry| {
                        entry
                            .get(serde_yaml::Value::String("name".to_owned()))
                            .and_then(serde_yaml::Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect();
                names.sort();
                names.into_iter().map(Value::String).collect()
            })
            .unwrap_or_default();
        let top_level_keys: Vec<String> = map
            .map(|map| {
                let mut keys: Vec<String> = map
                    .keys()
                    .filter_map(serde_yaml::Value::as_str)
                    .filter(|key| !is_sensitive_key(key))
                    .map(str::to_owned)
                    .collect();
                keys.sort();
                keys
            })
            .unwrap_or_default();
        let mcp_names: Vec<Value> = map
            .and_then(|map| map.get(serde_yaml::Value::String("mcp_servers".to_owned())))
            .and_then(serde_yaml::Value::as_mapping)
            .map(|servers| {
                let mut names: Vec<String> = servers
                    .keys()
                    .filter_map(serde_yaml::Value::as_str)
                    .map(str::to_owned)
                    .collect();
                names.sort();
                names.into_iter().map(Value::String).collect()
            })
            .unwrap_or_default();
        json!({
            "provider": route.map(|route| route.provider.clone()),
            "model": route.map(|route| route.model.clone()),
            "configured_providers": provider_names,
            "custom_endpoints": custom_names,
            "mcp_servers": mcp_names,
            "top_level_keys": top_level_keys,
            "secrets": "stripped",
        })
    }

    fn log_file_list(home: &Path) -> Vec<Value> {
        let dir = home.join("logs");
        let mut files = Vec::new();
        let Ok(entries) = fs::read_dir(&dir) else {
            return files;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains(".log") {
                continue;
            }
            files.push(json!({
                "name": name,
                "bytes": metadata.len(),
                "modified_ms": metadata.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64),
            }));
        }
        files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        files
    }

    fn collect_logs(home: &Path) -> Vec<(String, Vec<u8>)> {
        let dir = home.join("logs");
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if metadata.is_file() && entry.file_name().to_string_lossy().contains(".log") {
                    candidates.push(entry.path());
                }
            }
        }
        candidates.sort();
        let mut out = Vec::new();
        let mut total = 0u64;
        for path in candidates {
            if total >= MAX_BUNDLE_LOG_BYTES {
                break;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let start = bytes.len().saturating_sub(MAX_LOG_BYTES as usize);
            let budget = (MAX_BUNDLE_LOG_BYTES - total) as usize;
            let slice = &bytes[start..];
            let slice = &slice[slice
                .len()
                .saturating_sub(budget.min(MAX_LOG_BYTES as usize))..];
            let text = String::from_utf8_lossy(slice);
            let redacted: String = text
                .lines()
                .map(|line| {
                    let line = redact_text(line);
                    if line.len() > 2000 {
                        format!("{}…", &line[..2000])
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            total += redacted.len() as u64;
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "hermex.log".to_owned());
            out.push((name, redacted.into_bytes()));
        }
        out
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in data {
            crc ^= *byte as u32;
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    /// Minimal stored (uncompressed) zip writer: one archive, attachable to a bug report.
    fn write_zip(path: &Path, entries: &[(String, Vec<u8>)]) -> Result<(), AppError> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = crc32(data);
            let offset = out.len() as u32;
            let size = data.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method stored
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let central_offset = out.len() as u32;
        let central_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        fs::write(path, out)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::diagnostics;
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hermex-logging-{}-{label}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        root
    }

    fn test_config(root: &Path) -> LogConfig {
        let mut config = LogConfig::defaults(root);
        config.path = root.join("logs").join("hermex.log");
        config
    }

    #[test]
    fn redaction_masks_secrets_cookies_headers_and_prompt_content() {
        let text = "Authorization: Bearer sk-planted1234567890abcdef Cookie: session=abc123; sid=def456 api_key=supersecretvalue token=ghp_planted000000000000000000000000000000";
        let redacted = redact_text(text);
        for secret in [
            "sk-planted1234567890abcdef",
            "session=abc123",
            "supersecretvalue",
            "ghp_planted000000000000000000000000000000",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains(REDACTED), "{redacted}");
        let fields = sanitize_fields(
            &[
                ("api_key", json!("plain-secret-value")),
                ("cookie", json!("a=b")),
                ("authorization", json!("Bearer xyz")),
                ("content", json!("the user prompt text")),
                ("prompt", json!("another prompt")),
                ("provider", json!("openai")),
                ("model", json!("gpt-5.6-luna")),
                ("session_id", json!("raw-session-id")),
            ],
            false,
        );
        assert_eq!(fields["api_key"], REDACTED);
        assert_eq!(fields["cookie"], REDACTED);
        assert_eq!(fields["authorization"], REDACTED);
        assert!(!fields["content"].as_str().unwrap().contains("user prompt"));
        assert!(!fields["prompt"]
            .as_str()
            .unwrap()
            .contains("another prompt"));
        assert_eq!(fields["provider"], "openai");
        assert_eq!(fields["model"], "gpt-5.6-luna");
        assert_eq!(fields["session_id"], hash_id("raw-session-id"));
        assert!(!fields["session_id"]
            .as_str()
            .unwrap()
            .contains("raw-session"));
    }

    #[test]
    fn json_and_human_records_carry_correlation_and_redact() {
        let root = temp_dir("format");
        let mut config = test_config(&root);
        config.level = LogLevel::Debug;
        let logger = Logger::new(config).expect("logger");
        let correlation = Correlation::new()
            .session("session-raw")
            .request("req-123")
            .provider("openai")
            .tool_call("call-raw");
        logger.log_with(
            "gateway",
            LogLevel::Info,
            "turn started Authorization: Bearer sk-live1234567890123456",
            &[
                ("model", json!("gpt-5.6-luna")),
                ("content", json!("do not log this prompt")),
            ],
            &correlation,
        );
        logger.flush();
        let text = fs::read_to_string(logger.path()).expect("log file");
        let line = text.lines().next().expect("log line");
        let value: Value = serde_json::from_str(line).expect("json line");
        assert_eq!(value["level"], "INFO");
        assert_eq!(value["component"], "gateway");
        assert_eq!(value["request_id"], "req-123");
        assert_eq!(value["provider"], "openai");
        assert_eq!(value["session_id"], hash_id("session-raw"));
        assert_eq!(value["tool_call_id"], hash_id("call-raw"));
        assert_eq!(value["model"], "gpt-5.6-luna");
        assert!(!line.contains("session-raw"));
        assert!(!line.contains("call-raw"));
        assert!(!line.contains("sk-live1234567890123456"));
        assert!(!line.contains("do not log this prompt"));
        assert!(line.contains(REDACTED));

        // Human mode renders the same fields readably.
        let human_root = temp_dir("human");
        let mut human_config = test_config(&human_root);
        human_config.format = LogFormat::Human;
        let human_logger = Logger::new(human_config).expect("human logger");
        human_logger.log_with(
            "web",
            LogLevel::Warn,
            "slow request",
            &[("duration_ms", json!(12))],
            &correlation,
        );
        human_logger.flush();
        let human = fs::read_to_string(human_logger.path()).expect("human log");
        assert!(human.contains("WARN web"), "{human}");
        assert!(human.contains("[session="), "{human}");
        assert!(human.contains("[req=req-123]"), "{human}");
        assert!(human.contains("duration_ms=12"), "{human}");
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(human_root);
    }

    #[test]
    fn correlation_scope_propagates_and_hashes_ids_across_components() {
        let root = temp_dir("correlation");
        let mut config = test_config(&root);
        let logger = Logger::new(config.clone()).expect("logger");
        clear_correlation();
        let outer = Correlation::new()
            .session("scope-session")
            .request("scope-req");
        with_correlation(outer.clone(), || {
            assert_eq!(
                current_correlation().session_id.as_deref(),
                Some("scope-session")
            );
            logger.log("web", LogLevel::Info, "request handled", &[]);
            with_correlation(
                Correlation::new()
                    .tool_call("scope-call")
                    .provider("openai"),
                || {
                    let current = current_correlation();
                    assert_eq!(current.request_id.as_deref(), Some("scope-req"));
                    assert_eq!(current.session_id.as_deref(), Some("scope-session"));
                    assert_eq!(current.tool_call_id.as_deref(), Some("scope-call"));
                    logger.log("provider", LogLevel::Info, "tool call", &[]);
                },
            );
            assert!(current_correlation().tool_call_id.is_none());
        });
        assert!(current_correlation().session_id.is_none());
        logger.flush();
        let text = fs::read_to_string(&config.path).expect("log");
        let records: Vec<Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        assert_eq!(records.len(), 2);
        for record in &records {
            assert_eq!(record["session_id"], hash_id("scope-session"));
            assert_eq!(record["request_id"], "scope-req");
        }
        assert_eq!(records[1]["component"], "provider");
        assert_eq!(records[1]["tool_call_id"], hash_id("scope-call"));
        assert_eq!(records[1]["provider"], "openai");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rotation_enforces_size_count_age_and_total_cap() {
        let root = temp_dir("rotation");
        let mut config = test_config(&root);
        config.max_size_bytes = 200;
        config.backup_count = 2;
        config.max_age_days = 1;
        config.max_total_bytes = 1000;
        let logger = Logger::new(config.clone()).expect("logger");
        for index in 0..20 {
            logger.log(
                "test",
                LogLevel::Info,
                &format!("rotation line {index} padding padding padding padding padding"),
                &[],
            );
        }
        logger.flush();
        let dir = config.log_dir();
        let names: Vec<String> = fs::read_dir(&dir)
            .expect("log dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"hermex.log".to_owned()), "{names:?}");
        assert!(names.contains(&"hermex.log.1".to_owned()), "{names:?}");
        assert!(names.contains(&"hermex.log.2".to_owned()), "{names:?}");
        assert!(
            !names.contains(&"hermex.log.3".to_owned()),
            "backup cap exceeded: {names:?}"
        );
        for name in &names {
            let metadata = fs::metadata(dir.join(name)).expect("metadata");
            assert!(
                metadata.len() <= config.max_size_bytes + 256,
                "{name} grew past size limit: {}",
                metadata.len()
            );
        }
        // Hard total cap: shrink the cap and rotate once more; oldest backups are pruned.
        let mut writer = RotatingWriter::open(&config).expect("writer reopen");
        let old = SystemTime::now() - Duration::from_secs(3 * 86_400);
        fs::File::options()
            .write(true)
            .open(&config.path)
            .expect("active file")
            .set_modified(old)
            .expect("mtime");
        for _ in 0..10 {
            writer.write_line(
                "aged line padding padding padding padding padding padding padding",
                SystemTime::now(),
            );
        }
        let aged_dir = fs::read_dir(&dir).expect("dir").flatten().count();
        assert!(aged_dir <= 4, "retention left too many files: {aged_dir}");
        let mut tight = config.clone();
        tight.max_total_bytes = 400;
        let mut tight_writer = RotatingWriter::open(&tight).expect("tight writer");
        tight_writer.write_line(
            "tight cap line padding padding padding padding padding",
            SystemTime::now(),
        );
        let total: u64 = fs::read_dir(&dir)
            .expect("dir")
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum();
        assert!(total <= 400 + 256, "total bytes {total} exceeded hard cap");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bounded_queue_drops_instead_of_blocking_when_full() {
        let (sender, receiver) = sync_channel::<WriterMessage>(1);
        let dropped = AtomicU64::new(0);
        let push = |line: &str| match sender.try_send(WriterMessage::Line(line.as_bytes().to_vec()))
        {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        };
        assert!(push("first"));
        assert!(!push("second"));
        assert!(!push("third"));
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        assert!(matches!(receiver.try_recv(), Ok(WriterMessage::Line(_))));
    }

    #[test]
    fn panic_capture_writes_backtrace_synchronously_before_exit() {
        let root = temp_dir("panic");
        let mut config = test_config(&root);
        config.max_size_bytes = 64 * 1024;
        let logger = Logger::new(config.clone()).expect("logger");
        logger.record_panic(
            "boom: planted panic message",
            Some("src/example.rs:42:7"),
            "backtrace:\n   0: std::panicking::begin_panic\n   1: hermex::run\n",
        );
        let text = fs::read_to_string(&config.path).expect("panic log");
        let record: Value = serde_json::from_str(text.lines().next().expect("line")).expect("json");
        assert_eq!(record["level"], "ERROR");
        assert_eq!(record["component"], "panic");
        assert_eq!(record["panic"], true);
        assert_eq!(record["location"], "src/example.rs:42:7");
        assert!(record["msg"]
            .as_str()
            .unwrap()
            .contains("boom: planted panic message"));
        assert!(record["backtrace"]
            .as_str()
            .unwrap()
            .contains("begin_panic"));
        assert!(record["backtrace"]
            .as_str()
            .unwrap()
            .contains("hermex::run"));
        // A second panic still lands (synchronous write bypasses the queue).
        logger.record_panic("second panic", None, "backtrace: none");
        let text = fs::read_to_string(&config.path).expect("panic log");
        assert_eq!(text.lines().count(), 2);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn diagnostics_bundle_contains_summary_versions_os_and_redacted_logs() {
        let root = temp_dir("diagnostics");
        let mut config = test_config(&root);
        config.level = LogLevel::Debug;
        let logger = Logger::new(config.clone()).expect("logger");
        logger.log(
            "provider",
            LogLevel::Error,
            "provider call failed Authorization: Bearer sk-planted1234567890abcdef",
            &[("api_key", json!("sk-other-planted-secret"))],
        );
        logger.flush();
        fs::write(
            root.join("config.yaml"),
            "model:\n  default: gpt-5.6-luna\n  provider: openai\napi_key: sk-config-planted-secret\nproviders:\n  openai:\n    api_key: sk-provider-planted\n  anthropic:\n    api_key: sk-anthropic-planted\ncustom_endpoints:\n  acme:\n    name: Acme\n    base_url: https://user:pass@api.acme.test/v1\nlogging:\n  level: DEBUG\n",
        )
        .expect("config");
        let out = root.join("bundle.zip");
        let bundle =
            diagnostics::export_bundle(&root, Some(&out), Some("1.1.2-p4-rs")).expect("bundle");
        assert_eq!(bundle, out);
        let bytes = fs::read(&bundle).expect("zip bytes");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("PK\x03\x04"), "not a zip");
        assert!(text.contains("summary.json"), "missing summary.json");
        assert!(text.contains("logs/hermex.log"), "missing log entry");
        let summary_start = text.find("\"app_version\"").expect("summary content");
        let summary_text = &text[summary_start.saturating_sub(20)..];
        assert!(summary_text.contains("\"backend_version\""));
        assert!(summary_text.contains("\"frontend_version\": \"1.1.2-p4-rs\""));
        assert!(summary_text.contains("\"os\""));
        assert!(
            summary_text.contains("\"provider\": \"openai-api\"")
                || summary_text.contains("\"provider\": \"openai\""),
            "{summary_text}"
        );
        assert!(
            summary_text.contains("\"model\": \"gpt-5.6-luna\""),
            "{summary_text}"
        );
        assert!(summary_text.contains("\"Acme\""));
        assert!(summary_text.contains("\"anthropic\""));
        for secret in [
            "sk-planted1234567890abcdef",
            "sk-other-planted-secret",
            "sk-config-planted-secret",
            "sk-provider-planted",
            "sk-anthropic-planted",
            "user:pass@",
        ] {
            assert!(!text.contains(secret), "diagnostics bundle leaked {secret}");
        }
        assert!(text.contains(REDACTED));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn config_loads_from_yaml_and_env_defaults_under_home() {
        let root = temp_dir("config");
        let defaults = LogConfig::load(&root);
        assert_eq!(defaults.path, root.join("logs").join("hermex.log"));
        assert_eq!(defaults.level, LogLevel::Info);
        assert_eq!(defaults.format, LogFormat::Json);
        assert_eq!(defaults.max_size_bytes, 5 * 1024 * 1024);
        assert!(!defaults.verbose);
        fs::write(
            root.join("config.yaml"),
            "logging:\n  level: WARNING\n  format: human\n  path: custom/my.log\n  max_size_mb: 2\n  backup_count: 7\n  max_age_days: 3\n  verbose: true\n  queue_capacity: 64\n",
        )
        .expect("config");
        let loaded = LogConfig::load(&root);
        assert_eq!(loaded.level, LogLevel::Warn);
        assert_eq!(loaded.format, LogFormat::Human);
        assert_eq!(loaded.path, root.join("custom").join("my.log"));
        assert_eq!(loaded.max_size_bytes, 2 * 1024 * 1024);
        assert_eq!(loaded.backup_count, 7);
        assert_eq!(loaded.max_age_days, 3);
        assert!(loaded.verbose);
        assert_eq!(loaded.queue_capacity, 64);
        assert_eq!(loaded.log_dir(), root.join("custom"));
        let _ = fs::remove_dir_all(root);
    }
}
