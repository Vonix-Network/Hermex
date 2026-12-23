//! Scope-bound secret storage (v1.0.5 `hermes_secret_port` + `plugins/secret_store`).
//!
//! The local provider stores agent-level environment keys in the profile `.env`
//! and provider auth records in the profile `auth.json`. Every operation checks
//! the profile pin against the currently bound scope (or the ambient home when
//! no scope is bound), and writes also require the ambient home to match.

use crate::config;
use crate::home::ProfileHome;
use crate::memory_providers::{save_env_value, validate_env_var_name_for_write};
use crate::provider::auth::{atomic_write_private, read_auth_json, read_auth_json_for_update};
use crate::util::dotenv::DotEnv;
use crate::util::scope::LOCAL_TENANT;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::env;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const LEVELS: [&str; 3] = ["agent", "owner", "tenant"];
pub const LOCAL_PROVIDER_LEVELS: [&str; 1] = ["agent"];

const LEVELS_MESSAGE: &str =
    "not a secret level; the secret levels are 'agent', 'owner' and 'tenant'";
const ADMIN_REFUSED_MESSAGE: &str = "this scope may not administer this agent's credentials";
const LEVEL_REFUSED_MESSAGE: &str = "the local secret store holds the agent level only";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    PinRefused(&'static str),
    AdminRefused(&'static str),
    LevelRefused(&'static str),
    InvalidLevel,
    /// Validation / policy refusal (`ValueError` in the oracle).
    Refusal(String),
    Lookup(String),
    WriteFailed {
        operation: &'static str,
        key: String,
    },
}

impl SecretError {
    pub fn is_write_failed(&self) -> bool {
        matches!(self, SecretError::WriteFailed { .. })
    }
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::PinRefused(message) => write!(f, "{message}"),
            SecretError::AdminRefused(message) => write!(f, "{message}"),
            SecretError::LevelRefused(message) => write!(f, "{message}"),
            SecretError::InvalidLevel => write!(f, "{LEVELS_MESSAGE}"),
            SecretError::Refusal(message) => write!(f, "{message}"),
            SecretError::Lookup(message) => write!(f, "{message}"),
            SecretError::WriteFailed { operation, key } => {
                write!(
                    f,
                    "the credential write failed: {operation} {}",
                    python_repr(key)
                )
            }
        }
    }
}

impl std::error::Error for SecretError {}

/// Build a clean replacement error from the operation and key alone.
pub fn write_failure(operation: &'static str, key: &str) -> SecretError {
    SecretError::WriteFailed {
        operation,
        key: key.to_owned(),
    }
}

fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ---------------------------------------------------------------------------
// Bound scope seam
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub tenant: String,
    pub agent: PathBuf,
    pub can_administer: bool,
}

impl Scope {
    pub fn for_profile(home: impl Into<PathBuf>) -> Self {
        Self {
            tenant: LOCAL_TENANT.to_owned(),
            agent: home.into(),
            can_administer: true,
        }
    }

    pub fn hosted(home: impl Into<PathBuf>) -> Self {
        Self {
            tenant: "hosted".to_owned(),
            agent: home.into(),
            can_administer: true,
        }
    }

    pub fn with_admin(mut self, can_administer: bool) -> Self {
        self.can_administer = can_administer;
        self
    }
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static AMBIENT_HOME_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

fn current_scope() -> Option<Scope> {
    SCOPE.with(|cell| cell.borrow().clone())
}

fn ambient_home() -> PathBuf {
    if let Some(path) = AMBIENT_HOME_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return path;
    }
    if let Some(value) = crate::home::profile_home_env() {
        let text = value.to_string_lossy();
        if !text.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    ProfileHome::resolve(None)
        .map(|home| home.home)
        .unwrap_or_else(|_| {
            env::var_os("HOME")
                .or_else(|| {
                    if cfg!(windows) {
                        env::var_os("USERPROFILE")
                    } else {
                        None
                    }
                })
                .map(|home| crate::home::default_profile_root(&PathBuf::from(home), cfg!(windows)))
                .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { ".hermex" } else { ".hermes" }))
        })
}

/// Bind a full profile scope with the ambient home pinned to `home`.
pub fn with_profile_scope<R>(home: &Path, f: impl FnOnce() -> R) -> R {
    let previous_scope = SCOPE.with(|cell| cell.replace(Some(Scope::for_profile(home))));
    let previous_home = AMBIENT_HOME_OVERRIDE.with(|cell| cell.replace(Some(home.to_path_buf())));
    let result = f();
    SCOPE.with(|cell| *cell.borrow_mut() = previous_scope);
    AMBIENT_HOME_OVERRIDE.with(|cell| *cell.borrow_mut() = previous_home);
    result
}

/// Bind a scope alone. With `home_override`, the ambient home follows the scope's
/// agent; without it, the ambient home stays where it was (a partial bind).
pub fn with_scope<R>(scope: Scope, home_override: bool, f: impl FnOnce() -> R) -> R {
    let previous_scope = SCOPE.with(|cell| cell.replace(Some(scope.clone())));
    let previous_home = home_override
        .then(|| AMBIENT_HOME_OVERRIDE.with(|cell| cell.replace(Some(scope.agent.clone()))));
    let result = f();
    SCOPE.with(|cell| *cell.borrow_mut() = previous_scope);
    if let Some(previous_home) = previous_home {
        AMBIENT_HOME_OVERRIDE.with(|cell| *cell.borrow_mut() = previous_home);
    }
    result
}

// ---------------------------------------------------------------------------
// Path identity
// ---------------------------------------------------------------------------

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolved_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let resolved = fs::canonicalize(&absolute).unwrap_or_else(|_| lexical_normalize(&absolute));
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

fn home_key(path: &Path) -> String {
    resolved_path(path).to_string_lossy().into_owned()
}

fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
}

// ---------------------------------------------------------------------------
// Provider / store traits
// ---------------------------------------------------------------------------

pub trait SecretStore {
    fn home(&self) -> &Path;
    fn get(&self, name: &str) -> Result<Option<String>, SecretError>;
    fn names(&self) -> Result<Vec<String>, SecretError>;
    fn set(&self, name: &str, value: &str, level: &str) -> Result<(), SecretError>;
    fn delete(&self, name: &str, level: &str) -> Result<bool, SecretError>;
    fn get_auth(&self, provider: &str) -> Result<Option<Map<String, Value>>, SecretError>;
    fn set_auth(&self, provider: &str, record: Map<String, Value>) -> Result<(), SecretError>;
}

pub trait SecretStoreProvider {
    fn name(&self) -> &str;
    fn levels(&self) -> &'static [&'static str];
    fn is_available(&self) -> bool {
        true
    }
    fn open(&self, home: Option<&Path>) -> Result<Box<dyn SecretStore>, SecretError>;
    fn assert_isolating(&self) -> Result<(), SecretError>;
}

/// Resolve a selected provider. Named resolution never falls back to local files.
pub fn resolve_secret_store(name: &str) -> Result<Box<dyn SecretStoreProvider>, SecretError> {
    if name.is_empty() || name == "local" {
        return Ok(Box::new(LocalSecretStoreProvider::new()));
    }
    // This port has no Python plugin runtime for secret store plugins; a named
    // provider is therefore either unknown or unavailable, never local.
    Err(SecretError::Lookup(format!(
        "secret store {name:?}: no such secret store provider"
    )))
}

pub fn levels() -> std::collections::BTreeSet<&'static str> {
    LEVELS.into_iter().collect()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LocalSecretStoreProvider;

impl LocalSecretStoreProvider {
    pub fn new() -> Self {
        Self
    }

    pub fn open_local(&self, home: Option<&Path>) -> Result<LocalSecretStore, SecretError> {
        let path = match home {
            Some(path) => expand_tilde(path),
            None => ambient_home(),
        };
        Ok(LocalSecretStore::new(path))
    }
}

impl SecretStoreProvider for LocalSecretStoreProvider {
    fn name(&self) -> &str {
        "local"
    }

    fn levels(&self) -> &'static [&'static str] {
        &LOCAL_PROVIDER_LEVELS
    }

    fn open(&self, home: Option<&Path>) -> Result<Box<dyn SecretStore>, SecretError> {
        Ok(Box::new(self.open_local(home)?))
    }

    fn assert_isolating(&self) -> Result<(), SecretError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Managed env + .env helpers
// ---------------------------------------------------------------------------

fn managed_env_path() -> Option<PathBuf> {
    config::managed_config_dir().map(|dir| dir.join(".env"))
}

fn dotenv_keys(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    match DotEnv::parse(&text) {
        Ok(parsed) => parsed.keys().map(str::to_owned).collect(),
        Err(_) => Vec::new(),
    }
}

fn is_env_managed_in(dir: &Path, key: &str) -> bool {
    dotenv_keys(&dir.join(".env"))
        .iter()
        .any(|name| name == key)
}

fn env_write_refusal(
    managed_dir: Option<&Path>,
    key: &str,
    action: &str,
) -> Result<(), SecretError> {
    if let Some(dir) = managed_dir {
        if is_env_managed_in(dir, key) {
            let source = dir.join(".env");
            return Err(SecretError::Refusal(format!(
                "Cannot {action} {key}: it is managed by your administrator ({}) and cannot be changed.",
                source.display()
            )));
        }
    }
    Ok(())
}

fn require_env_writable(key: &str, action: &str) -> Result<(), SecretError> {
    env_write_refusal(config::managed_config_dir().as_deref(), key, action)
}

fn read_dotenv_values(path: &Path) -> std::collections::BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Default::default();
    };
    let Ok(parsed) = DotEnv::parse(&text) else {
        return Default::default();
    };
    parsed
        .resolve(&|name| env::var(name).ok(), false)
        .unwrap_or_default()
}

fn owner_secret_scope(home: &Path) -> std::collections::BTreeMap<String, String> {
    // The administrator-managed layer wins over the profile's own .env.
    let mut resolved = managed_env_path()
        .map(|managed| read_dotenv_values(&managed))
        .unwrap_or_default();
    for (key, value) in read_dotenv_values(&home.join(".env")) {
        resolved.entry(key).or_insert(value);
    }
    resolved
}

fn env_line_defines_key(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    let trimmed = trimmed
        .strip_prefix("export")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    rest.trim_start().starts_with('=') || rest.is_empty() || rest.trim_start().starts_with('#')
}

fn quote_state_change(text: &str, mut quote: Option<char>) -> Option<char> {
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = None;
                }
            }
            Some(other) => {
                if ch == other {
                    quote = None;
                }
            }
            None => match ch {
                '\\' => escaped = true,
                '"' | '\'' => quote = Some(ch),
                '#' => break,
                _ => {}
            },
        }
    }
    quote
}

fn remove_assignments(text: &str, key: &str) -> (String, bool) {
    let mut kept = Vec::new();
    let mut found = false;
    let mut skipping_quote: Option<char> = None;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if let Some(quote) = skipping_quote {
            skipping_quote = quote_state_change(line, Some(quote));
            continue;
        }
        if env_line_defines_key(line, key) {
            found = true;
            let quote = quote_state_change(line, None);
            // An unclosed quote carries the assignment over following lines.
            if quote.is_some() {
                skipping_quote = quote;
            }
            continue;
        }
        kept.push(line.to_owned());
    }
    (kept.concat(), found)
}

fn remove_env_value(home: &Path, key: &str) -> Result<bool, SecretError> {
    validate_env_var_name_for_write(key)
        .map_err(|error| SecretError::Refusal(error.to_string()))?;
    let env_path = home.join(".env");
    let existing = match fs::read_to_string(&env_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(SecretError::Refusal(format!(
                "cannot read {}: {error}",
                env_path.display()
            )))
        }
    };
    let (body, found) = remove_assignments(&existing, key);
    if !found {
        return Ok(false);
    }
    let temp = env_path.with_extension("env.tmp");
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &env_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|_| write_failure("delete", key))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Guest handoff (minimal writer for the Nous profile replacement hook)
// ---------------------------------------------------------------------------

fn infer_profile_root(home: &Path) -> PathBuf {
    if home
        .parent()
        .is_some_and(|parent| parent.ends_with("profiles"))
    {
        home.parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.to_path_buf())
    } else {
        home.to_path_buf()
    }
}

fn handoff_path_for(home: &Path) -> PathBuf {
    if let Ok(dir) = env::var("HERMES_SHARED_AUTH_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("guest_handoff.json");
        }
    }
    let root = match env::var_os("HERMES_HOME") {
        Some(value) if !value.is_empty() => infer_profile_root(Path::new(&value)),
        _ => infer_profile_root(home),
    };
    root.join("shared").join("guest_handoff.json")
}

fn token_key(anon_token: &str) -> String {
    let digest = Sha256::digest(anon_token.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..32].to_owned()
}

fn now_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

fn is_guest_state(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|object| object.get("auth_method"))
        .and_then(Value::as_str)
        == Some("anonymous")
}

fn note_replacement(
    home_key_value: &str,
    previous: Option<&Map<String, Value>>,
    new_record: &Map<String, Value>,
) -> Result<(), SecretError> {
    let new_value = Value::Object(new_record.clone());
    let Some(previous) = previous else {
        return Ok(());
    };
    if !is_guest_state(&Value::Object(previous.clone())) || is_guest_state(&new_value) {
        return Ok(());
    }
    let Some(anon_token) = previous
        .get("anon_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return Ok(());
    };
    let path = handoff_path_for(Path::new(home_key_value));
    write_handoff_record(&path, anon_token, home_key_value)
        .map_err(|_| write_failure("set_auth", "nous"))
}

fn write_handoff_record(path: &Path, anon_token: &str, home: &str) -> std::io::Result<()> {
    let mut data: Value = match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| default_handoff_data()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => default_handoff_data(),
        Err(error) => return Err(error),
    };
    let object = data
        .as_object_mut()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid handoff"))?;
    let records = object
        .entry("records")
        .or_insert_with(|| Value::Object(Map::new()));
    let records = records
        .as_object_mut()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid records"))?;
    let key = token_key(anon_token);
    let now = now_stamp();
    let record = records.entry(key).or_insert_with(|| {
        let mut record = Map::new();
        record.insert("state".to_owned(), Value::String("pending".to_owned()));
        record.insert(
            "anon_token".to_owned(),
            Value::String(anon_token.to_owned()),
        );
        record.insert("attempts".to_owned(), Value::from(0));
        record.insert("profiles".to_owned(), Value::Array(Vec::new()));
        record.insert("created_at".to_owned(), Value::String(now.clone()));
        Value::Object(record)
    });
    let record = record
        .as_object_mut()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid record"))?;
    record.insert("updated_at".to_owned(), Value::String(now));
    let profiles = record
        .entry("profiles")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(profiles) = profiles.as_array_mut() {
        if !profiles.iter().any(|entry| entry.as_str() == Some(home)) {
            profiles.push(Value::String(home.to_owned()));
        }
    }
    let bytes = serde_json::to_vec(&data)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
    atomic_write_private(path, &bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "handoff write failed"))
}

fn default_handoff_data() -> Value {
    let mut root = Map::new();
    root.insert("_schema".to_owned(), Value::from(1));
    root.insert("records".to_owned(), Value::Object(Map::new()));
    Value::Object(root)
}

fn public_handoff_view(record: &Value) -> Value {
    let object = record.as_object();
    let get = |key: &str| {
        object
            .and_then(|map| map.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut view = Map::new();
    view.insert(
        "state".to_owned(),
        object
            .and_then(|map| map.get("state"))
            .cloned()
            .unwrap_or_else(|| Value::String("idle".to_owned())),
    );
    view.insert("updated_at".to_owned(), get("updated_at"));
    view.insert("attempts".to_owned(), get("attempts"));
    Value::Object(view)
}

/// Status of one free-tier credential's handoff record at an explicit path.
pub fn guest_handoff_record_status_at(path: &Path, anon_token: &str) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let record = data.get("records")?.get(token_key(anon_token))?;
    Some(public_handoff_view(record))
}

/// Status of one free-tier credential's handoff record in the default shared
/// handoff store (`HERMES_SHARED_AUTH_DIR`, else `<default root>/shared`).
pub fn guest_handoff_record_status(anon_token: &str) -> Option<Value> {
    let home = ambient_home();
    guest_handoff_record_status_at(&handoff_path_for(&home), anon_token)
}

// ---------------------------------------------------------------------------
// Local store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LocalSecretStore {
    home: PathBuf,
    frozen_home_key: String,
}

impl LocalSecretStore {
    pub fn new(home: impl AsRef<Path>) -> Self {
        let resolved = resolved_path(home.as_ref());
        let key = resolved.to_string_lossy().into_owned();
        Self {
            home: resolved,
            frozen_home_key: key,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn pin(&self, administering: bool) -> Result<(), SecretError> {
        let scope = current_scope();
        if let Some(scope) = &scope {
            if scope.tenant != LOCAL_TENANT {
                return Err(SecretError::PinRefused(
                    "a local secret store serves only the local tenant",
                ));
            }
        }
        let agent = match &scope {
            Some(scope) => scope.agent.clone(),
            None => ambient_home(),
        };
        if home_key(&agent) != self.frozen_home_key {
            return Err(SecretError::PinRefused(
                "the bound agent is not this secret store's profile",
            ));
        }
        if !administering {
            return Ok(());
        }
        if home_key(&ambient_home()) != self.frozen_home_key {
            return Err(SecretError::PinRefused(
                "the bound home is not this secret store's profile",
            ));
        }
        if let Some(scope) = &scope {
            if !scope.can_administer {
                return Err(SecretError::AdminRefused(ADMIN_REFUSED_MESSAGE));
            }
        }
        Ok(())
    }

    fn resolved(&self) -> std::collections::BTreeMap<String, String> {
        owner_secret_scope(&self.home)
    }

    fn require_agent_level(level: &str) -> Result<(), SecretError> {
        if !LEVELS.contains(&level) {
            return Err(SecretError::InvalidLevel);
        }
        if level != "agent" {
            return Err(SecretError::LevelRefused(LEVEL_REFUSED_MESSAGE));
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        self.pin(false)?;
        Ok(self.resolved().get(name).cloned())
    }

    pub fn names(&self) -> Result<Vec<String>, SecretError> {
        self.pin(false)?;
        Ok(self.resolved().into_keys().collect())
    }

    pub fn set(&self, name: &str, value: &str, level: &str) -> Result<(), SecretError> {
        // Drop plaintext from local error frames by never storing it.
        let result = (|| {
            self.pin(true)?;
            Self::require_agent_level(level)?;
            require_env_writable(name, "set")?;
            save_env_value(&self.home, name, value).map_err(|_| write_failure("set", name))
        })();
        result
    }

    pub fn delete(&self, name: &str, level: &str) -> Result<bool, SecretError> {
        self.pin(true)?;
        Self::require_agent_level(level)?;
        require_env_writable(name, "remove")?;
        let had = self.resolved().contains_key(name);
        remove_env_value(&self.home, name).map_err(|error| match error {
            SecretError::WriteFailed { .. } => error,
            _ => write_failure("delete", name),
        })?;
        Ok(had && !self.resolved().contains_key(name))
    }

    pub fn get_auth(&self, provider: &str) -> Result<Option<Map<String, Value>>, SecretError> {
        self.pin(false)?;
        let path = self.home.join("auth.json");
        let store =
            read_auth_json(&path).map_err(|error| SecretError::Refusal(error.to_string()))?;
        Ok(store
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|object| object.get("providers"))
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(provider))
            .and_then(Value::as_object)
            .cloned())
    }

    pub fn set_auth(&self, provider: &str, record: Map<String, Value>) -> Result<(), SecretError> {
        self.pin(true)?;
        self.write_auth(provider, record)
            .map_err(|_| write_failure("set_auth", provider))
    }

    fn write_auth(&self, provider: &str, record: Map<String, Value>) -> Result<(), SecretError> {
        let path = self.home.join("auth.json");
        let mut store = read_auth_json_for_update(&path)
            .map_err(|_| write_failure("set_auth", provider))?
            .unwrap_or_default();
        let previous = store
            .get("providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(provider))
            .and_then(Value::as_object)
            .cloned();
        if provider == "nous" {
            note_replacement(&self.frozen_home_key, previous.as_ref(), &record)?;
        }
        let providers = store
            .entry("providers".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !providers.is_object() {
            *providers = Value::Object(Map::new());
        }
        providers
            .as_object_mut()
            .expect("providers is an object")
            .insert(provider.to_owned(), Value::Object(record));
        let bytes = serde_json::to_vec(&Value::Object(store))
            .map_err(|_| write_failure("set_auth", provider))?;
        atomic_write_private(&path, &bytes).map_err(|_| write_failure("set_auth", provider))
    }
}

impl SecretStore for LocalSecretStore {
    fn home(&self) -> &Path {
        &self.home
    }

    fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        LocalSecretStore::get(self, name)
    }

    fn names(&self) -> Result<Vec<String>, SecretError> {
        LocalSecretStore::names(self)
    }

    fn set(&self, name: &str, value: &str, level: &str) -> Result<(), SecretError> {
        LocalSecretStore::set(self, name, value, level)
    }

    fn delete(&self, name: &str, level: &str) -> Result<bool, SecretError> {
        LocalSecretStore::delete(self, name, level)
    }

    fn get_auth(&self, provider: &str) -> Result<Option<Map<String, Value>>, SecretError> {
        LocalSecretStore::get_auth(self, provider)
    }

    fn set_auth(&self, provider: &str, record: Map<String, Value>) -> Result<(), SecretError> {
        LocalSecretStore::set_auth(self, provider, record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_home(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "hermes-secret-port-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const KEY: &str = "PORT_TEST_KEY";
    const MARKER: &str = "private-test-value";

    #[test]
    fn local_crud_and_sorted_names() {
        let home = temp_home("crud");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || {
            assert_eq!(store.get(KEY).unwrap(), None);
            store.set(KEY, "first", "agent").unwrap();
            assert_eq!(store.get(KEY).unwrap().as_deref(), Some("first"));
            store.set(KEY, "second", "agent").unwrap();
            assert_eq!(store.get(KEY).unwrap().as_deref(), Some("second"));
            store.set("A_KEY", "a", "agent").unwrap();
            assert_eq!(
                store.names().unwrap(),
                vec![KEY.to_owned(), "A_KEY".to_owned()]
                    .into_iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            assert!(store.delete(KEY, "agent").unwrap());
            assert_eq!(store.get(KEY).unwrap(), None);
            assert!(!store.delete(KEY, "agent").unwrap());
        });
    }

    #[test]
    fn auth_and_guest_handoff_use_profile_only() {
        let root = temp_home("auth");
        let home = root.join("profiles").join("one");
        fs::create_dir_all(&home).unwrap();
        let store = LocalSecretStore::new(&home);
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let guest = || -> Map<String, Value> {
            let mut map = Map::new();
            map.insert("auth_method".to_owned(), Value::from("anonymous"));
            map.insert("anon_token".to_owned(), Value::from("profile-guest"));
            map
        };
        let account = || -> Map<String, Value> {
            let mut map = Map::new();
            map.insert("id".to_owned(), Value::from("signed-in"));
            map
        };
        with_profile_scope(&home, || {
            assert_eq!(store.get_auth("nous").unwrap(), None);
            store
                .set_auth(
                    "other",
                    [("id".to_owned(), Value::from("kept"))]
                        .into_iter()
                        .collect(),
                )
                .unwrap();
            let handoff = handoff_path_for(&home);
            let _ = fs::remove_file(&handoff);
            store.set_auth("nous", account()).unwrap();
            store.set_auth("nous", guest()).unwrap();
            store.set_auth("nous", account()).unwrap();
            let status =
                guest_handoff_record_status_at(&handoff, "profile-guest").expect("handoff record");
            assert_eq!(status.get("state").and_then(Value::as_str), Some("pending"));
            assert_eq!(store.get_auth("nous").unwrap(), Some(account()));
            assert_eq!(
                store.get_auth("other").unwrap(),
                Some(
                    [("id".to_owned(), Value::from("kept"))]
                        .into_iter()
                        .collect()
                )
            );
        });
    }

    #[test]
    fn pin_is_checked_on_every_operation() {
        let home = temp_home("pin-home");
        let other = temp_home("pin-other");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || store.set(KEY, "one", "agent").unwrap());
        for tenant in [LOCAL_TENANT.to_owned(), "hosted".to_owned()] {
            let mut scope = Scope::for_profile(if tenant == "hosted" { &home } else { &other });
            scope.tenant = tenant;
            with_scope(scope, true, || {
                assert!(matches!(store.get(KEY), Err(SecretError::PinRefused(_))));
                assert!(matches!(store.names(), Err(SecretError::PinRefused(_))));
                assert!(matches!(
                    store.get_auth("other"),
                    Err(SecretError::PinRefused(_))
                ));
                assert!(matches!(
                    store.set(KEY, MARKER, "agent"),
                    Err(SecretError::PinRefused(_))
                ));
            });
        }
    }

    #[test]
    fn partial_bind_allows_reads_and_refuses_writes() {
        let home = temp_home("partial-home");
        let other = temp_home("partial-other");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || store.set(KEY, "one", "agent").unwrap());
        with_profile_scope(&other, || {
            let scope = Scope::for_profile(&home);
            with_scope(scope, false, || {
                assert_eq!(store.get(KEY).unwrap().as_deref(), Some("one"));
                assert!(matches!(
                    store.set(KEY, MARKER, "agent"),
                    Err(SecretError::PinRefused(_))
                ));
                assert!(matches!(
                    store.delete(KEY, "agent"),
                    Err(SecretError::PinRefused(_))
                ));
                assert!(matches!(
                    store.set_auth("other", Map::new()),
                    Err(SecretError::PinRefused(_))
                ));
            });
        });
        assert!(!other.join(".env").exists());
        assert!(!other.join("auth.json").exists());
    }

    #[test]
    fn non_admin_reads_but_cannot_write() {
        let home = temp_home("admin");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || {
            store.set(KEY, "one", "agent").unwrap();
            with_scope(Scope::for_profile(&home).with_admin(false), true, || {
                assert_eq!(store.get(KEY).unwrap().as_deref(), Some("one"));
                assert!(matches!(
                    store.set(KEY, MARKER, "agent"),
                    Err(SecretError::AdminRefused(_))
                ));
                assert!(matches!(
                    store.delete(KEY, "agent"),
                    Err(SecretError::AdminRefused(_))
                ));
                assert!(matches!(
                    store.set_auth("other", Map::new()),
                    Err(SecretError::AdminRefused(_))
                ));
            });
        });
    }

    #[test]
    fn levels_are_enforced_without_echoing_input() {
        let home = temp_home("levels");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || {
            for level in ["owner", "tenant"] {
                assert!(matches!(
                    store.set(KEY, MARKER, level),
                    Err(SecretError::LevelRefused(_))
                ));
                assert!(matches!(
                    store.delete(KEY, level),
                    Err(SecretError::LevelRefused(_))
                ));
            }
            assert_eq!(store.get(KEY).unwrap(), None);
            let error = store.set(KEY, MARKER, MARKER).unwrap_err();
            assert_eq!(error.to_string(), LEVELS_MESSAGE);
            assert!(!error.to_string().contains(MARKER));
        });
    }

    #[test]
    fn managed_key_refusal_is_not_write_failed() {
        let dir = temp_home("managed");
        fs::write(dir.join(".env"), format!("{KEY}=managed\n")).unwrap();
        assert!(is_env_managed_in(&dir, KEY));
        assert!(!is_env_managed_in(&dir, "OTHER_KEY"));
        let error = env_write_refusal(Some(&dir), KEY, "set").unwrap_err();
        assert!(matches!(error, SecretError::Refusal(_)));
        assert!(error.to_string().contains("managed"));
        assert!(!error.to_string().contains(MARKER));
        let delete_error = env_write_refusal(Some(&dir), KEY, "remove").unwrap_err();
        assert!(matches!(delete_error, SecretError::Refusal(_)));
        assert_eq!(env_write_refusal(Some(&dir), "OTHER_KEY", "set"), Ok(()));
    }

    #[test]
    fn write_failures_are_clean_and_name_operation() {
        let home = temp_home("fail");
        let store = LocalSecretStore::new(&home);
        with_profile_scope(&home, || {
            fs::create_dir_all(home.join(".env")).unwrap();
            let error = store.set(KEY, MARKER, "agent").unwrap_err();
            assert!(matches!(error, SecretError::WriteFailed { .. }));
            assert_eq!(
                error.to_string(),
                format!("the credential write failed: set '{KEY}'")
            );
            assert!(!error.to_string().contains(MARKER));
        });
    }

    #[test]
    fn resolve_local_and_named_never_falls_back() {
        assert_eq!(
            LEVELS
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            ["agent", "owner", "tenant"].into_iter().collect()
        );
        for name in ["", "local"] {
            let provider = resolve_secret_store(name).unwrap();
            assert_eq!(provider.name(), "local");
            assert_eq!(provider.levels(), &["agent"]);
            provider.assert_isolating().unwrap();
        }
        for name in ["missing", "refused", "unavailable"] {
            let error = resolve_secret_store(name).err().unwrap();
            assert!(error.to_string().contains(name));
            assert!(matches!(error, SecretError::Lookup(_)));
        }
    }

    #[test]
    fn unbound_store_pins_ambient_home_at_open() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let first = temp_home("ambient-a");
        let second = temp_home("ambient-b");
        // Windows deliberately ignores HERMES_HOME; HERMEX_HOME is the supported override there.
        let env_key = if cfg!(windows) {
            "HERMEX_HOME"
        } else {
            "HERMES_HOME"
        };
        let previous = env::var_os(env_key);
        env::set_var(env_key, &first);
        let provider = resolve_secret_store("local").unwrap();
        let store = provider.open(None).unwrap();
        assert_eq!(store.get_auth("other").unwrap(), None);
        env::set_var(env_key, &second);
        assert!(matches!(
            store.get_auth("other"),
            Err(SecretError::PinRefused(_))
        ));
        match previous {
            Some(value) => env::set_var(env_key, value),
            None => env::remove_var(env_key),
        }
    }
}
