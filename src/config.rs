use crate::error::AppError;
use crate::home::ProfileHome;
use serde_yaml::{Mapping, Value};
use std::collections::BTreeSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Pinned `_config_version` of the v1.0.4 oracle (`hermes_cli/config_defaults.py`).
pub const CONFIG_VERSION: u64 = 69;
pub const CONFIG_VERSION_KEY: &str = "_config_version";

const DEFAULT_CONFIG_YAML: &str = include_str!("config_defaults.yaml");

/// The bounded schema `hermes config check` reports missing keys against.
/// The full default tree is much larger; materialising every leaf in a
/// "new options available" report would drown the signal, and the existing
/// CLI contract predates the expanded schema.
const CHECK_DEFAULT_CONFIG_YAML: &str = "model: ''\nproviders: {}\nfallback_providers: []\ntoolsets:\n  - hermes-cli\ndatabase:\n  journal_mode: wal\nagent:\n  max_turns: null\n";

fn key(name: &str) -> Value {
    Value::String(name.to_owned())
}

fn map_get<'a>(map: &'a Mapping, name: &str) -> Option<&'a Value> {
    map.get(Value::String(name.to_owned()))
}

fn map_get_mut<'a>(map: &'a mut Mapping, name: &str) -> Option<&'a mut Value> {
    map.get_mut(Value::String(name.to_owned()))
}

fn map_get_str<'a>(map: &'a Mapping, name: &str) -> Option<&'a str> {
    map_get(map, name)?.as_str()
}

/// The complete v1.0.3 default tree, including `_config_version: 58`.
static DEFAULT_CONFIG_VALUE: LazyLock<Value> = LazyLock::new(|| {
    serde_yaml::from_str(DEFAULT_CONFIG_YAML)
        .expect("built-in configuration defaults are valid YAML")
});

static CHECK_DEFAULT_CONFIG_VALUE: LazyLock<Value> = LazyLock::new(|| {
    serde_yaml::from_str(CHECK_DEFAULT_CONFIG_YAML).expect("built-in check defaults are valid YAML")
});

pub fn default_config() -> Value {
    DEFAULT_CONFIG_VALUE.clone()
}

/// The compact default set used by the legacy `config check` missing-key report.
pub fn check_default_config() -> Value {
    CHECK_DEFAULT_CONFIG_VALUE.clone()
}

pub fn load(home: &ProfileHome, ignore_user: bool) -> Result<Value, AppError> {
    let mut config = load_unexpanded(home, ignore_user)?;
    // MCP declarations keep `${VAR}` references unresolved: validating or
    // expanding them here would read credentials before an explicit activation.
    // Every other configuration subtree retains the existing expansion behavior.
    if let Value::Mapping(map) = &mut config {
        for (key, value) in map.iter_mut() {
            if key.as_str() == Some("mcp_servers") {
                continue;
            }
            expand_environment(value)?;
        }
    }
    Ok(config)
}

/// Load the merged configuration without resolving `${VAR}` references.
/// This is the read path for declarative manifests that must preserve
/// environment references instead of resolving or validating them.
///
/// The layer order is built-in defaults, user config, then the managed
/// overlay (`$HERMES_MANAGED_DIR` or `/etc/hermes`) when present.
pub fn load_unexpanded(home: &ProfileHome, ignore_user: bool) -> Result<Value, AppError> {
    let mut config = default_config();
    merge_values(&mut config, load_explicit(home, ignore_user)?);
    Ok(config)
}

/// User and managed layers without built-in defaults. Readers that must
/// distinguish "explicitly configured" from "schema default" use this rather
/// than [`load_unexpanded`].
pub fn load_explicit(home: &ProfileHome, ignore_user: bool) -> Result<Value, AppError> {
    let mut config = Value::Mapping(Mapping::new());
    if !ignore_user && home.config_path().exists() {
        merge_values(&mut config, parse_config_mapping(&home.config_path())?);
    }
    if let Some(managed) = load_managed_config()? {
        merge_values(&mut config, managed);
    }
    Ok(config)
}

pub fn get<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = config;
    for part in split_key(key)? {
        current = current.as_mapping()?.get(Value::String(part.to_owned()))?;
    }
    Some(current)
}

pub fn set(home: &ProfileHome, key: &str, raw_value: &str) -> Result<Value, AppError> {
    let mut current: Value = if home.config_path().exists() {
        parse_config_mapping(&home.config_path())?
    } else {
        Value::Mapping(Mapping::new())
    };
    if !current.is_mapping() {
        return Err(AppError::Config("config root must be a mapping".into()));
    }
    let value: Value = serde_yaml::from_str(raw_value)
        .map_err(|error| AppError::InvalidInput(format!("invalid YAML scalar/value: {error}")))?;
    set_value(&mut current, key, value)?;
    atomic_write(&home.config_path(), &current)?;
    Ok(current)
}

pub fn unset(home: &ProfileHome, key: &str) -> Result<bool, AppError> {
    if !home.config_path().exists() {
        return Ok(false);
    }
    let mut current = parse_config_mapping(&home.config_path())?;
    let removed = remove_value(&mut current, key)?;
    if removed {
        atomic_write(&home.config_path(), &current)?;
    }
    Ok(removed)
}

pub fn atomic_write(path: &Path, value: &Value) -> Result<(), AppError> {
    let parent = path.parent().ok_or_else(|| {
        AppError::Config(format!("config path has no parent: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let bytes = serde_yaml::to_string(value)
        .map_err(|error| AppError::Config(format!("cannot serialize config: {error}")))?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let result = (|| {
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(AppError::Io)
}

pub fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_else(|_| "null\n".into())
            .trim_end()
            .into(),
    }
}

// ---- Strict reads -------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigValueKind {
    Null,
    Bool,
    Number,
    String,
    Sequence,
    Mapping,
}

impl ConfigValueKind {
    pub fn of(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            Value::Sequence(_) => Self::Sequence,
            Value::Mapping(_) => Self::Mapping,
            Value::Tagged(_) => Self::Mapping,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "a boolean",
            Self::Number => "a number",
            Self::String => "a string",
            Self::Sequence => "a list",
            Self::Mapping => "a mapping",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigTypeError {
    pub path: String,
    pub expected: ConfigValueKind,
    pub found: ConfigValueKind,
}

impl std::fmt::Display for ConfigTypeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "configuration key {:?} must be {}, found {}",
            self.path,
            self.expected.as_str(),
            self.found.as_str()
        )
    }
}

impl std::error::Error for ConfigTypeError {}

/// Walk `key`, distinguishing an absent path (`Ok(None)`) from a path that
/// crosses a non-mapping value (`Err`). A final value is returned untyped;
/// use [`strict_get_as`] or the typed accessors for a schema expectation.
pub fn strict_get<'a>(config: &'a Value, key: &str) -> Result<Option<&'a Value>, ConfigTypeError> {
    let Some(parts) = split_key(key) else {
        return Ok(None);
    };
    let mut current = config;
    let mut walked = String::new();
    for part in &parts {
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(part);
        let Some(map) = current.as_mapping() else {
            return Err(ConfigTypeError {
                path: walked,
                expected: ConfigValueKind::Mapping,
                found: ConfigValueKind::of(current),
            });
        };
        let Some(next) = map.get(Value::String((*part).to_owned())) else {
            return Ok(None);
        };
        current = next;
    }
    Ok(Some(current))
}

pub fn strict_get_as<'a>(
    config: &'a Value,
    key: &str,
    expected: ConfigValueKind,
) -> Result<Option<&'a Value>, ConfigTypeError> {
    match strict_get(config, key)? {
        None => Ok(None),
        Some(value) if ConfigValueKind::of(value) == expected => Ok(Some(value)),
        Some(value) => Err(ConfigTypeError {
            path: key.to_owned(),
            expected,
            found: ConfigValueKind::of(value),
        }),
    }
}

pub fn strict_string<'a>(config: &'a Value, key: &str) -> Result<Option<&'a str>, ConfigTypeError> {
    Ok(strict_get_as(config, key, ConfigValueKind::String)?.and_then(Value::as_str))
}

pub fn strict_bool(config: &Value, key: &str) -> Result<Option<bool>, ConfigTypeError> {
    Ok(strict_get_as(config, key, ConfigValueKind::Bool)?.and_then(Value::as_bool))
}

pub fn strict_i64(config: &Value, key: &str) -> Result<Option<i64>, ConfigTypeError> {
    let Some(value) = strict_get_as(config, key, ConfigValueKind::Number)? else {
        return Ok(None);
    };
    match value.as_i64() {
        Some(number) => Ok(Some(number)),
        None => Err(ConfigTypeError {
            path: key.to_owned(),
            expected: ConfigValueKind::Number,
            found: ConfigValueKind::of(value),
        }),
    }
}

pub fn strict_sequence<'a>(
    config: &'a Value,
    key: &str,
) -> Result<Option<&'a Vec<Value>>, ConfigTypeError> {
    Ok(strict_get_as(config, key, ConfigValueKind::Sequence)?.and_then(Value::as_sequence))
}

pub fn strict_mapping<'a>(
    config: &'a Value,
    key: &str,
) -> Result<Option<&'a Mapping>, ConfigTypeError> {
    Ok(strict_get_as(config, key, ConfigValueKind::Mapping)?.and_then(Value::as_mapping))
}

// ---- Merge semantics ----------------------------------------------------

/// Deep merge `overlay` into `base`: mappings recurse, lists replace, and
/// `null` over an existing mapping is ignored (an empty YAML section).
/// A bare root `model: "x"` is promoted to `model: {default: "x"}` when the
/// other side holds a model mapping, so a provider override cannot drop the
/// selected model id.
pub fn merge_values(base: &mut Value, mut overlay: Value) {
    promote_model_keys(base, &mut overlay);
    match overlay {
        Value::Mapping(overlay_map) => {
            if !base.is_mapping() {
                *base = Value::Mapping(overlay_map);
                return;
            }
            let base_map = base
                .as_mapping_mut()
                .expect("mapping checked immediately above");
            for (name, value) in overlay_map {
                if let Some(existing) = base_map.get_mut(&name) {
                    merge_values(existing, value);
                } else {
                    base_map.insert(name, value);
                }
            }
        }
        Value::Null => {
            if !base.is_mapping() {
                *base = Value::Null;
            }
        }
        value => *base = value,
    }
}

/// Merge explicit layers in precedence order: user < managed < profile.
/// Callers that need built-in defaults should start from [`effective_config`].
pub fn merge_layers(user: Value, managed: Value, profile: Value) -> Value {
    let mut merged = Value::Mapping(Mapping::new());
    merge_values(&mut merged, user);
    merge_values(&mut merged, managed);
    merge_values(&mut merged, profile);
    merged
}

/// The full effective view: defaults < user < managed < profile.
pub fn effective_config(user: Value, managed: Value, profile: Value) -> Value {
    let mut merged = default_config();
    merge_values(&mut merged, user);
    merge_values(&mut merged, managed);
    merge_values(&mut merged, profile);
    merged
}

fn model_string(value: &Value) -> Option<String> {
    value
        .as_mapping()
        .and_then(|map| map_get(map, "model"))
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .map(str::to_owned)
}

fn model_is_mapping(value: &Value) -> bool {
    value
        .as_mapping()
        .and_then(|map| map_get(map, "model"))
        .is_some_and(Value::is_mapping)
}

fn promote_bare_model(value: &mut Value, model: String) {
    let Some(map) = value.as_mapping_mut() else {
        return;
    };
    let mut promoted = Mapping::new();
    promoted.insert(key("default"), Value::String(model));
    map.insert(key("model"), Value::Mapping(promoted));
}

fn promote_model_keys(base: &mut Value, overlay: &mut Value) {
    if let (Some(base_model), true) = (model_string(base), model_is_mapping(overlay)) {
        promote_bare_model(base, base_model);
    }
    if let (Some(overlay_model), true) = (model_string(overlay), model_is_mapping(base)) {
        promote_bare_model(overlay, overlay_model);
    }
}

// ---- Managed scope ------------------------------------------------------

/// Resolve the managed-scope directory. `$HERMEX_MANAGED_DIR` (legacy
/// `$HERMES_MANAGED_DIR`) is an IT-only override and wins when it names an
/// existing directory; otherwise POSIX hosts check `/etc/hermex` then
/// `/etc/hermes` when present.
pub fn managed_config_dir() -> Option<PathBuf> {
    for key in ["HERMEX_MANAGED_DIR", "HERMES_MANAGED_DIR"] {
        if let Some(value) = env::var_os(key) {
            if value.is_empty() {
                return None;
            }
            let path = PathBuf::from(value);
            return path.is_dir().then_some(path);
        }
    }
    for path in ["/etc/hermex", "/etc/hermes"] {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    None
}

pub fn load_managed_config() -> Result<Option<Value>, AppError> {
    match managed_config_dir() {
        // Oracle behavior: a malformed managed file is ignored (loudly in
        // the oracle) so admin policy cannot brick every config read.
        Some(dir) => Ok(load_managed_config_from(&dir).ok().flatten()),
        None => Ok(None),
    }
}

pub fn load_managed_config_from(dir: &Path) -> Result<Option<Value>, AppError> {
    let path = dir.join("config.yaml");
    if !path.exists() {
        return Ok(None);
    }
    let value = parse_mapping_file(&path, "managed configuration")?;
    Ok(Some(value))
}

/// Merge the managed overlay onto an already-built config.
pub fn apply_managed_overlay(config: &mut Value) -> Result<(), AppError> {
    if let Some(managed) = load_managed_config()? {
        merge_values(config, managed);
    }
    Ok(())
}

// ---- Environment and secret references ---------------------------------

/// Expand `${VAR}` and `${VAR:-default}` references in place using the
/// process environment. `${env:VAR}` is accepted as the explicit spelling.
/// An unset reference without a default is an error, matching the previous
/// candidate behavior; MCP callers use [`load_unexpanded`] instead.
pub fn expand_environment(value: &mut Value) -> Result<(), AppError> {
    expand_environment_with(value, |name| env::var(name).ok())
}

pub fn expand_environment_with<F>(value: &mut Value, mut lookup: F) -> Result<(), AppError>
where
    F: FnMut(&str) -> Option<String>,
{
    expand_environment_in_place(value, &mut lookup)
}

fn expand_environment_in_place<F>(value: &mut Value, lookup: &mut F) -> Result<(), AppError>
where
    F: FnMut(&str) -> Option<String>,
{
    match value {
        Value::String(text) => *text = expand_text(text, lookup)?,
        Value::Sequence(items) => {
            for item in items {
                expand_environment_in_place(item, lookup)?;
            }
        }
        Value::Mapping(map) => {
            for item in map.values_mut() {
                expand_environment_in_place(item, lookup)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn expand_text<F>(text: &str, lookup: &mut F) -> Result<String, AppError>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(AppError::Config(format!(
                "unterminated environment reference in {text:?}"
            )));
        };
        let inner = after[..end].trim();
        if inner.is_empty() {
            return Err(AppError::Config(format!(
                "empty environment reference in {text:?}"
            )));
        }
        if inner.contains("://") {
            // External secret sources are intentionally left verbatim here;
            // secret resolution has its own trait and injectable backend.
            output.push_str("${");
            output.push_str(&after[..end]);
            output.push('}');
            rest = &after[end + 1..];
            continue;
        }
        let (raw_name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        let name = raw_name.strip_prefix("env:").unwrap_or(raw_name).trim();
        if name.is_empty() {
            return Err(AppError::Config(format!(
                "empty environment reference in {text:?}"
            )));
        }
        match (lookup(name), default) {
            (Some(value), _) if !value.is_empty() => output.push_str(&value),
            (Some(_), Some(default)) => output.push_str(default),
            (Some(value), None) => output.push_str(&value),
            (None, Some(default)) => output.push_str(default),
            (None, None) => {
                return Err(AppError::Config(format!(
                    "environment variable {name:?} is not set"
                )))
            }
        }
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    Environment,
    OnePassword,
    Bitwarden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretReference<'a> {
    pub kind: SecretKind,
    pub reference: &'a str,
}

/// A resolved secret. `Debug` and `Display` are deliberately redacted; the
/// plaintext is only available through the explicitly named [`expose`].
///
/// [`expose`]: SecretValue::expose
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicit plaintext access for a provider/client boundary.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretValue([REDACTED])")
    }
}

impl std::fmt::Display for SecretValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

pub trait SecretResolver {
    fn resolve(&self, reference: SecretReference<'_>) -> Result<Option<String>, AppError>;
}

/// Resolves plain environment references only. `op://` and `bws://` are
/// left to an injected backend; this process never shells out implicitly.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessSecretResolver;

impl SecretResolver for ProcessSecretResolver {
    fn resolve(&self, reference: SecretReference<'_>) -> Result<Option<String>, AppError> {
        match reference.kind {
            SecretKind::Environment => Ok(env::var(reference.reference).ok()),
            SecretKind::OnePassword | SecretKind::Bitwarden => Ok(None),
        }
    }
}

impl SecretResolver for std::collections::BTreeMap<String, String> {
    fn resolve(&self, reference: SecretReference<'_>) -> Result<Option<String>, AppError> {
        Ok(self
            .get(reference.reference)
            .or_else(|| self.get(&format!("${{{}}}", reference.reference)))
            .cloned())
    }
}

pub fn parse_secret_reference(text: &str) -> Option<SecretReference<'_>> {
    let trimmed = text.trim();
    if trimmed.starts_with("op://") {
        return Some(SecretReference {
            kind: SecretKind::OnePassword,
            reference: trimmed,
        });
    }
    if trimmed.starts_with("bws://") {
        return Some(SecretReference {
            kind: SecretKind::Bitwarden,
            reference: trimmed,
        });
    }
    if let Some(inner) = trimmed
        .strip_prefix("${")
        .and_then(|value| value.strip_suffix('}'))
    {
        let inner = inner.trim();
        if inner.starts_with("op://") {
            return Some(SecretReference {
                kind: SecretKind::OnePassword,
                reference: inner,
            });
        }
        if inner.starts_with("bws://") {
            return Some(SecretReference {
                kind: SecretKind::Bitwarden,
                reference: inner,
            });
        }
        if inner.contains("://") {
            return None;
        }
        let name = inner.strip_prefix("env:").unwrap_or(inner).trim();
        let name = name
            .split_once(":-")
            .map_or(name, |(name, _default)| name.trim());
        if name.is_empty() {
            return None;
        }
        return Some(SecretReference {
            kind: SecretKind::Environment,
            reference: name,
        });
    }
    if let Some(name) = trimmed.strip_prefix("env:") {
        let name = name.trim();
        if !name.is_empty() {
            return Some(SecretReference {
                kind: SecretKind::Environment,
                reference: name,
            });
        }
    }
    None
}

pub fn resolve_secret_reference<R: SecretResolver + ?Sized>(
    text: &str,
    resolver: &R,
) -> Result<Option<SecretValue>, AppError> {
    let Some(reference) = parse_secret_reference(text) else {
        return Ok(None);
    };
    Ok(resolver.resolve(reference)?.map(SecretValue::new))
}

/// A config whose secret references have been resolved. Its `Debug`,
/// `Display`, and [`redacted`] output never contain a resolved value; the
/// plaintext view is only available through the explicitly named
/// [`config`].
///
/// [`redacted`]: ResolvedConfig::redacted
/// [`config`]: ResolvedConfig::config
#[derive(Clone, PartialEq)]
pub struct ResolvedConfig {
    config: Value,
    secret_paths: BTreeSet<String>,
}

impl ResolvedConfig {
    pub fn config(&self) -> &Value {
        &self.config
    }

    pub fn into_config(self) -> Value {
        self.config
    }

    pub fn secret_paths(&self) -> &BTreeSet<String> {
        &self.secret_paths
    }

    pub fn redacted(&self) -> Value {
        let mut redacted = redacted_config(&self.config);
        mask_secret_paths(&mut redacted, "", &self.secret_paths);
        redacted
    }
}

impl std::fmt::Debug for ResolvedConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ResolvedConfig")
            .field(&self.redacted())
            .finish()
    }
}

impl std::fmt::Display for ResolvedConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text =
            serde_yaml::to_string(&self.redacted()).unwrap_or_else(|_| "[[REDACTED]]".into());
        formatter.write_str(&text)
    }
}

pub fn resolve_secret_references<R: SecretResolver + ?Sized>(
    value: &Value,
    resolver: &R,
) -> Result<ResolvedConfig, AppError> {
    let mut config = value.clone();
    let mut secret_paths = BTreeSet::new();
    resolve_secrets_in_place(&mut config, "", resolver, &mut secret_paths)?;
    Ok(ResolvedConfig {
        config,
        secret_paths,
    })
}

fn resolve_secrets_in_place<R: SecretResolver + ?Sized>(
    value: &mut Value,
    path: &str,
    resolver: &R,
    secret_paths: &mut BTreeSet<String>,
) -> Result<(), AppError> {
    match value {
        Value::String(text) => {
            if let Some(secret) = resolve_secret_reference(text, resolver)? {
                *text = secret.expose().to_owned();
                secret_paths.insert(path.to_owned());
            }
        }
        Value::Sequence(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                resolve_secrets_in_place(
                    item,
                    &format!("{path}[{index}]"),
                    resolver,
                    secret_paths,
                )?;
            }
        }
        Value::Mapping(map) => {
            for (name, item) in map.iter_mut() {
                let segment = name
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{name:?}"));
                let child = if path.is_empty() {
                    segment
                } else {
                    format!("{path}.{segment}")
                };
                resolve_secrets_in_place(item, &child, resolver, secret_paths)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn redacted_config(value: &Value) -> Value {
    match value {
        Value::Mapping(map) => {
            let mut redacted = Mapping::new();
            for (name, item) in map {
                let secret_key = name.as_str().is_some_and(is_secret_key);
                let redacted_item = if secret_key && !is_reference_value(item) {
                    match item {
                        Value::Null => Value::Null,
                        Value::String(text) if text.is_empty() => Value::String(String::new()),
                        _ => Value::String("***".into()),
                    }
                } else {
                    redacted_config(item)
                };
                redacted.insert(name.clone(), redacted_item);
            }
            Value::Mapping(redacted)
        }
        Value::Sequence(items) => Value::Sequence(items.iter().map(redacted_config).collect()),
        other => other.clone(),
    }
}

fn is_secret_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "api_key"
            | "apikey"
            | "key"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "authorization"
            | "private_key"
            | "bearer"
            | "jwt"
    ) {
        return true;
    }
    [
        "_api_key",
        "_token",
        "_secret",
        "_password",
        "_key",
        "_access_key",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix) && !lower.ends_with("_key_env"))
}

fn is_reference_value(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        let text = text.trim();
        (text.starts_with("${") && text.ends_with('}'))
            || text.starts_with("op://")
            || text.starts_with("bws://")
            || text.starts_with("env:")
    })
}

fn mask_secret_paths(value: &mut Value, path: &str, paths: &BTreeSet<String>) {
    if paths.contains(path) {
        *value = Value::String("***".into());
        return;
    }
    match value {
        Value::Sequence(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                mask_secret_paths(item, &format!("{path}[{index}]"), paths);
            }
        }
        Value::Mapping(map) => {
            for (name, item) in map.iter_mut() {
                let segment = name
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{name:?}"));
                let child = if path.is_empty() {
                    segment
                } else {
                    format!("{path}.{segment}")
                };
                mask_secret_paths(item, &child, paths);
            }
        }
        _ => {}
    }
}

// ---- Route guard --------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
}

/// Refuse an incomplete or unknown model route with the oracle's message
/// shape. A bare root `model: "x"` is treated as provider `auto`; a
/// `custom` (or `custom:<name>`) route additionally requires `base_url`.
pub fn validate_model_route(config: &Value) -> Result<ModelRoute, AppError> {
    let route_map = config.get("model").and_then(Value::as_mapping);
    let bare_model = config.get("model").and_then(Value::as_str);
    let root_map = config.as_mapping();

    let provider = route_map
        .and_then(|map| map_get_str(map, "provider"))
        .or_else(|| root_map.and_then(|map| map_get_str(map, "provider")))
        .or(if bare_model.is_some() {
            Some("auto")
        } else {
            None
        })
        .unwrap_or("")
        .trim()
        .to_owned();
    let model = route_map
        .and_then(|map| map_get_str(map, "default").or_else(|| map_get_str(map, "model")))
        .or_else(|| root_map.and_then(|map| map_get_str(map, "default")))
        .or(bare_model)
        .unwrap_or("")
        .trim()
        .to_owned();
    let base_url = route_map
        .and_then(|map| map_get_str(map, "base_url"))
        .or_else(|| root_map.and_then(|map| map_get_str(map, "base_url")))
        .unwrap_or("")
        .trim()
        .to_owned();

    if provider.is_empty() {
        return Err(AppError::Config(
            "model is missing 'provider' field. Add: provider: openrouter (or another provider)"
                .into(),
        ));
    }
    if model.is_empty() {
        return Err(AppError::Config(
            "model is missing 'model' field. Add: model: anthropic/claude-sonnet-4 (or another model)"
                .into(),
        ));
    }
    let normalized = provider.to_ascii_lowercase();
    if normalized == "custom" || normalized.starts_with("custom:") {
        if base_url.is_empty() {
            return Err(AppError::Config(
                "model is missing 'base_url' field. Add: base_url: https://api.example.com/v1"
                    .into(),
            ));
        }
    } else if !known_provider(&normalized)
        && crate::custom_endpoints::provider_entry_from_config(config, &normalized).is_none()
    {
        return Err(AppError::Config(format!(
            "Unknown provider '{provider}'. Check 'hermes model' for available providers."
        )));
    }

    Ok(ModelRoute {
        provider,
        model,
        base_url: (!base_url.is_empty()).then_some(base_url),
    })
}

/// Alias with the name used by the lane checklist.
pub fn validate_route(config: &Value) -> Result<ModelRoute, AppError> {
    validate_model_route(config)
}

fn known_provider(provider: &str) -> bool {
    if matches!(
        provider,
        "auto"
            | "mock"
            | "local"
            | "ollama"
            | "openai-compatible"
            | "openai-responses"
            | "llamacpp"
            | "vllm"
            | "lmstudio"
            | "azure"
            | "bedrock"
            | "vertex"
    ) {
        return true;
    }
    crate::provider::catalog::find(provider).is_some()
}

// ---- Diagnostics --------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IssueSeverity {
    Error,
    Warning,
}

impl IssueSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    pub code: String,
    pub path: String,
    pub message: String,
    pub severity: IssueSeverity,
}

fn issue(
    severity: IssueSeverity,
    code: &str,
    path: &str,
    message: impl Into<String>,
) -> ConfigIssue {
    ConfigIssue {
        code: code.to_owned(),
        path: path.to_owned(),
        message: message.into(),
        severity,
    }
}

/// Deterministic structural diagnostics, sorted by path then code. Secret
/// values are never included in a message.
pub fn diagnostics(config: &Value) -> Vec<ConfigIssue> {
    let Some(root) = config.as_mapping() else {
        return vec![issue(
            IssueSeverity::Error,
            "config.root",
            "",
            "config root must be a mapping",
        )];
    };

    let mut issues = Vec::new();
    check_version(root, &mut issues);
    check_route(config, &mut issues);
    check_custom_providers(root, &mut issues);
    check_fallback_model(root, &mut issues);
    check_voice(root, &mut issues);
    check_timezone(root, &mut issues);
    check_misplaced_roots(root, &mut issues);
    check_env_references(config, "", &mut issues);
    check_quoted_containers(config, &mut issues);
    issues.extend(crate::config_schema::validate_registered_sections(config));

    issues.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.code.cmp(&right.code))
            .then_with(|| left.message.cmp(&right.message))
    });
    issues
}

pub fn check(config: &Value) -> Vec<ConfigIssue> {
    diagnostics(config)
}

pub fn check_config(config: &Value) -> Vec<ConfigIssue> {
    diagnostics(config)
}

pub fn diagnostics_exit_code(issues: &[ConfigIssue]) -> i32 {
    if issues
        .iter()
        .any(|issue| issue.severity == IssueSeverity::Error)
    {
        1
    } else {
        0
    }
}

fn check_version(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    match map_get(root, CONFIG_VERSION_KEY) {
        None => issues.push(issue(
            IssueSeverity::Warning,
            "config.version.missing",
            CONFIG_VERSION_KEY,
            "config._config_version is missing; run `hermes config migrate`",
        )),
        Some(value) => {
            let version = coerce_config_version(value);
            if version > CONFIG_VERSION {
                issues.push(issue(
                    IssueSeverity::Error,
                    "config.version.newer",
                    CONFIG_VERSION_KEY,
                    format!(
                        "configuration version {version} is newer than supported version {CONFIG_VERSION}"
                    ),
                ));
            } else if !matches!(value, Value::Number(_) | Value::String(_)) {
                issues.push(issue(
                    IssueSeverity::Warning,
                    "config.version.type",
                    CONFIG_VERSION_KEY,
                    "config._config_version is not an integer",
                ));
            }
        }
    }
}

fn route_is_configured(config: &Value) -> bool {
    if config
        .as_mapping()
        .and_then(|map| map_get_str(map, "provider"))
        .is_some_and(|provider| !provider.trim().is_empty())
    {
        return true;
    }
    match config.get("model") {
        Some(Value::Mapping(map)) => {
            map_get_str(map, "provider").is_some_and(|value| !value.trim().is_empty())
                || map_get_str(map, "default").is_some_and(|value| !value.trim().is_empty())
                || map_get_str(map, "model").is_some_and(|value| !value.trim().is_empty())
        }
        Some(Value::String(value)) => !value.trim().is_empty(),
        _ => false,
    }
}

fn check_route(config: &Value, issues: &mut Vec<ConfigIssue>) {
    if !route_is_configured(config) {
        return;
    }
    let Err(error) = validate_model_route(config) else {
        return;
    };
    let message = match error {
        AppError::Config(message)
        | AppError::Provider(message)
        | AppError::InvalidInput(message) => message,
        other => other.to_string(),
    };
    let (code, path) = if message.contains("missing 'provider'") {
        ("model.provider.missing", "model.provider")
    } else if message.contains("missing 'model'") {
        ("model.model.missing", "model.default")
    } else if message.contains("missing 'base_url'") {
        ("model.base_url.missing", "model.base_url")
    } else {
        ("model.provider.unknown", "model.provider")
    };
    issues.push(issue(IssueSeverity::Error, code, path, message));
}

fn check_custom_providers(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    let Some(value) = map_get(root, "custom_providers") else {
        return;
    };
    match value {
        Value::Mapping(_) => issues.push(issue(
            IssueSeverity::Error,
            "custom_providers.type",
            "custom_providers",
            "custom_providers is a dict - it must be a YAML list (items prefixed with '-')",
        )),
        Value::Sequence(entries) => {
            for (index, entry) in entries.iter().enumerate() {
                let path = format!("custom_providers[{index}]");
                let Some(entry) = entry.as_mapping() else {
                    issues.push(issue(
                        IssueSeverity::Warning,
                        "custom_providers.entry",
                        &path,
                        "custom_providers entry is not a dict",
                    ));
                    continue;
                };
                for field in ["name", "base_url"] {
                    if map_get_str(entry, field).is_none_or(|value| value.trim().is_empty()) {
                        issues.push(issue(
                            IssueSeverity::Warning,
                            "custom_providers.field",
                            &format!("{path}.{field}"),
                            format!("{path} is missing '{field}' field"),
                        ));
                    }
                }
            }
        }
        other => issues.push(issue(
            IssueSeverity::Error,
            "custom_providers.type",
            "custom_providers",
            format!(
                "custom_providers is {} - it must be a YAML list (items prefixed with '-')",
                ConfigValueKind::of(other).as_str()
            ),
        )),
    }
}

fn check_fallback_model(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    let Some(value) = map_get(root, "fallback_model") else {
        return;
    };
    match value {
        Value::Mapping(entry) => {
            for field in ["provider", "model"] {
                if map_get_str(entry, field).is_none_or(|value| value.trim().is_empty()) {
                    issues.push(issue(
                        IssueSeverity::Warning,
                        "fallback_model.field",
                        &format!("fallback_model.{field}"),
                        format!(
                            "fallback_model is missing '{field}' field - fallback will be disabled"
                        ),
                    ));
                }
            }
        }
        Value::Sequence(entries) => {
            for (index, entry) in entries.iter().enumerate() {
                let path = format!("fallback_model[{index}]");
                let Some(entry) = entry.as_mapping() else {
                    issues.push(issue(
                        IssueSeverity::Error,
                        "fallback_model.entry",
                        &path,
                        "fallback_model entry should be a dict, got a non-dict value",
                    ));
                    continue;
                };
                for field in ["provider", "model"] {
                    if map_get_str(entry, field).is_none_or(|value| value.trim().is_empty()) {
                        issues.push(issue(
                            IssueSeverity::Warning,
                            "fallback_model.field",
                            &format!("{path}.{field}"),
                            format!("{path} is missing '{field}' field"),
                        ));
                    }
                }
            }
        }
        other => issues.push(issue(
            IssueSeverity::Error,
            "fallback_model.type",
            "fallback_model",
            format!(
                "fallback_model should be a dict with 'provider' and 'model', got {}",
                ConfigValueKind::of(other).as_str()
            ),
        )),
    }
}

fn check_voice(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    let Some(voice) = map_get(root, "voice").and_then(Value::as_mapping) else {
        return;
    };
    if let Some(mode) = map_get_str(voice, "auto_tts_mode") {
        if !matches!(
            mode.trim().to_ascii_lowercase().as_str(),
            "all" | "voice_only"
        ) {
            issues.push(issue(
                IssueSeverity::Error,
                "voice.auto_tts_mode",
                "voice.auto_tts_mode",
                format!("voice.auto_tts_mode must be 'all' or 'voice_only', got {mode:?}"),
            ));
        }
    }
    if let Some(mode) = map_get_str(voice, "submit_mode") {
        if !matches!(
            mode.trim().to_ascii_lowercase().as_str(),
            "direct" | "draft"
        ) {
            issues.push(issue(
                IssueSeverity::Error,
                "voice.submit_mode",
                "voice.submit_mode",
                format!("voice.submit_mode must be 'direct' or 'draft', got {mode:?}"),
            ));
        }
    }
}

fn check_timezone(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    let Some(value) = map_get(root, "timezone") else {
        return;
    };
    let Some(name) = value.as_str() else {
        issues.push(issue(
            IssueSeverity::Error,
            "timezone.type",
            "timezone",
            "timezone must be an IANA zone name string",
        ));
        return;
    };
    let name = name.trim();
    if !name.is_empty() && name.parse::<chrono_tz::Tz>().is_err() {
        issues.push(issue(
            IssueSeverity::Error,
            "timezone.invalid",
            "timezone",
            format!("timezone {name:?} is not a valid IANA zone name"),
        ));
    }
}

fn check_misplaced_roots(root: &Mapping, issues: &mut Vec<ConfigIssue>) {
    for name in ["base_url", "api_key", "api_mode", "rate_limit_delay"] {
        if map_get(root, name).is_some() {
            issues.push(issue(
                IssueSeverity::Warning,
                "config.misplaced_root",
                name,
                format!(
                    "Root-level key '{name}' looks misplaced - should it be under 'model:' or inside a 'custom_providers' entry?"
                ),
            ));
        }
    }
}

fn check_env_references(value: &Value, path: &str, issues: &mut Vec<ConfigIssue>) {
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(start) = rest.find("${") {
                let after = &rest[start + 2..];
                let Some(end) = after.find('}') else {
                    issues.push(issue(
                        IssueSeverity::Error,
                        "config.env_ref.unterminated",
                        path,
                        "unterminated environment reference",
                    ));
                    return;
                };
                rest = &after[end + 1..];
            }
        }
        Value::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                check_env_references(item, &format!("{path}[{index}]"), issues);
            }
        }
        Value::Mapping(map) => {
            for (name, item) in map {
                let Some(name) = name.as_str() else {
                    continue;
                };
                let child = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}.{name}")
                };
                check_env_references(item, &child, issues);
            }
        }
        _ => {}
    }
}

fn check_quoted_containers(config: &Value, issues: &mut Vec<ConfigIssue>) {
    let defaults = default_config();
    let mut slots = Vec::new();
    collect_container_slots(&defaults, "", &mut slots);
    for slot in slots {
        let Ok(Some(Value::String(text))) = strict_get(config, &slot) else {
            continue;
        };
        let trimmed = text.trim_start();
        if !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
            continue;
        }
        let Ok(parsed) = serde_yaml::from_str::<Value>(text) else {
            continue;
        };
        if parsed.is_sequence() || parsed.is_mapping() {
            issues.push(issue(
                IssueSeverity::Warning,
                "config.quoted_container",
                &slot,
                format!(
                    "{slot} is the quoted string {text:?} - Hermes expects a YAML {} here",
                    if parsed.is_sequence() {
                        "list"
                    } else {
                        "mapping"
                    }
                ),
            ));
        }
    }
}

fn collect_container_slots(value: &Value, prefix: &str, slots: &mut Vec<String>) {
    let Some(map) = value.as_mapping() else {
        return;
    };
    for (name, item) in map {
        let Some(name) = name.as_str() else {
            continue;
        };
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        match item {
            Value::Mapping(_) => {
                slots.push(path.clone());
                collect_container_slots(item, &path, slots);
            }
            Value::Sequence(_) => slots.push(path),
            _ => {}
        }
    }
}

// ---- Migrations ---------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub from_version: u64,
    pub to_version: u64,
    pub applied: Vec<u64>,
    pub backup: Option<PathBuf>,
    pub changed: bool,
}

/// Run the forward migration ladder on an in-memory document. The stamp is
/// the only change for a document without `_config_version` (the oracle
/// treats an unversioned file as current-schema content). Refuses a stamp
/// newer than [`CONFIG_VERSION`].
pub fn migrate_value(config: &mut Value) -> Result<MigrationReport, AppError> {
    if !config.is_mapping() {
        return Err(AppError::Config("config root must be a mapping".into()));
    }
    let original = config.clone();
    let raw_version = config.get(CONFIG_VERSION_KEY);
    let missing = raw_version.is_none();
    let from_version = raw_version.map(coerce_config_version).unwrap_or(0);
    if from_version > CONFIG_VERSION {
        return Err(AppError::Config(format!(
            "configuration version {from_version} is newer than supported version {CONFIG_VERSION}; refusing to downgrade"
        )));
    }

    let applied = if missing {
        Vec::new()
    } else {
        ((from_version + 1)..=CONFIG_VERSION).collect()
    };
    if !missing {
        for version in (from_version + 1)..=CONFIG_VERSION {
            apply_migration(version, config);
        }
    }
    if missing || from_version != CONFIG_VERSION {
        config
            .as_mapping_mut()
            .expect("mapping checked at entry")
            .insert(
                key(CONFIG_VERSION_KEY),
                Value::Number(serde_yaml::Number::from(CONFIG_VERSION)),
            );
    }

    Ok(MigrationReport {
        from_version,
        to_version: CONFIG_VERSION,
        applied,
        backup: None,
        changed: *config != original,
    })
}

/// Migrate the profile's config.yaml, writing `config.yaml.bak` before the
/// first byte changes. A second run over an already-current file is a no-op.
pub fn migrate(home: &ProfileHome) -> Result<MigrationReport, AppError> {
    let path = home.config_path();
    if !path.exists() {
        return Ok(MigrationReport {
            from_version: CONFIG_VERSION,
            to_version: CONFIG_VERSION,
            applied: Vec::new(),
            backup: None,
            changed: false,
        });
    }
    let mut config = parse_config_mapping(&path)?;
    let mut report = migrate_value(&mut config)?;
    if report.changed {
        let backup = backup_path(&path);
        if !backup.exists() {
            fs::copy(&path, &backup)?;
        }
        atomic_write(&path, &config)?;
        report.backup = Some(backup);
    }
    Ok(report)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn apply_migration(version: u64, config: &mut Value) -> bool {
    match version {
        12 => migrate_custom_providers(config),
        14 => migrate_stt_model(config),
        16 => migrate_tool_progress_overrides(config),
        17 => migrate_compression_summaries(config),
        21 => migrate_plugins_opt_in(config),
        23 => migrate_seed_curator(config),
        25 => rewrite_scalar(config, "model_catalog", "ttl_hours", &number(24), number(1)),
        29 => migrate_write_mode(config),
        31 => migrate_verify_on_stop(config, false),
        32 => migrate_verify_on_stop(config, true),
        33 => migrate_max_async_children(config),
        35 => rewrite_scalar(
            config,
            "display",
            "background_process_notifications",
            &Value::String("all".into()),
            Value::String("concise".into()),
        ),
        36 => rewrite_scalar(
            config,
            "delegation",
            "max_iterations",
            &number(50),
            number(250),
        ),
        37 => rewrite_scalar(
            config,
            "delegation",
            "max_concurrent_children",
            &number(3),
            number(10),
        ),
        38 => migrate_relay_plugins(config),
        39 => migrate_retired_bfl(config),
        40 => migrate_model_catalog_ttl(config),
        42 => remove_section_key(config, "cron", "model_drift_guard"),
        43 => remove_section_key(config, "gateway", "multiplex_profile_allowlist"),
        44 => {
            let stale = rewrite_scalar(
                config,
                "curator",
                "stale_after_days",
                &number(30),
                number(14),
            );
            let archive = rewrite_scalar(
                config,
                "curator",
                "archive_after_days",
                &number(90),
                number(30),
            );
            stale | archive
        }
        46 => migrate_mcp_disabled(config),
        47 => remove_matching_value(config, "compression", "threshold_tokens", &number(256000)),
        48 => migrate_legacy_sandbox_images(config),
        49 => remove_matching_value(
            config,
            "terminal",
            "vercel_runtime",
            &Value::String("node24".into()),
        ),
        50 => migrate_tirith(config),
        51 => remove_section_key(config, "cron", "bot_chat_delivery_timeout_seconds"),
        53 => rewrite_scalar(
            config,
            "agent",
            "clarify_timeout",
            &number(3600),
            number(90),
        ),
        56 => migrate_moa_codex_model(config),
        57 => remove_matching_value(config, "delegation", "max_iterations", &number(250)),
        58 => migrate_voice_mode(config),
        59 => migrate_gpt_live_model(config),
        60 => {
            // Upstream v1.1.2/v1.1.3: older writers persisted the LSP defaults (enabled
            // true, install_strategy auto); reset them once so background language
            // servers stay off and downloads stay manual.
            let enabled = rewrite_scalar(
                config,
                "lsp",
                "enabled",
                &Value::Bool(true),
                Value::Bool(false),
            );
            let strategy = rewrite_scalar(
                config,
                "lsp",
                "install_strategy",
                &Value::String("auto".into()),
                Value::String("manual".into()),
            );
            enabled | strategy
        }
        61 => remove_nested_string(config, &["voice", "gpt_live"], "model", "gpt-live-1.1"),
        62 => remove_nested_string(
            config,
            &["tts", "gemini"],
            "model",
            "gemini-2.5-flash-preview-tts",
        ),
        63 => {
            let threshold =
                rewrite_top_scalar(config, "paste_collapse_threshold", &number(5), number(50));
            let fallback = rewrite_top_scalar(
                config,
                "paste_collapse_threshold_fallback",
                &number(5),
                number(50),
            );
            let chars = rewrite_top_scalar(
                config,
                "paste_collapse_char_threshold",
                &number(2000),
                number(10000),
            );
            threshold | fallback | chars
        }
        64 => {
            // Only when compression is still enabled: with it off the limit is the
            // only cap on what a turn sends.
            let compression_enabled = section_mut(config, "compression")
                .and_then(|compression| map_get(compression, "enabled"))
                .map(|value| match value {
                    Value::Bool(value) => *value,
                    Value::String(text) => {
                        matches!(text.to_ascii_lowercase().as_str(), "true" | "1" | "yes")
                    }
                    Value::Number(number) => number.as_u64().is_some_and(|value| value != 0),
                    _ => true,
                })
                .unwrap_or(true);
            compression_enabled
                && remove_matching_value(
                    config,
                    "compression",
                    "hygiene_hard_message_limit",
                    &number(400),
                )
        }
        // 65 (SOUL.md default upgrade) is a file effect queued by the migration
        // planner; the document step itself changes nothing.
        65 => false,
        // 66/68 record core-era labs-platform use in a separate file upstream;
        // Hermex has no left-core migration ledger, so the stamp advances.
        66 => false,
        67 => drop_seeded_local_stt_model(config),
        68 => false,
        69 => drop_seeded_nous_stt(config),
        // 13, 15, 18-20, 22, 24, 26-28, 30, 34, 41, 45, 52, 54, 55 either only
        // touch files/schema defaults or require file provenance this candidate
        // not own; the version stamp still advances.
        _ => false,
    }
}

/// Run one migration step on a private document; kept for the migration planner.
pub(crate) fn apply_migration_step(version: u64, config: &mut Value) -> bool {
    apply_migration(version, config)
}

fn number(value: u64) -> Value {
    Value::Number(serde_yaml::Number::from(value))
}

fn section_mut<'a>(config: &'a mut Value, name: &str) -> Option<&'a mut Mapping> {
    config
        .as_mapping_mut()?
        .get_mut(key(name))?
        .as_mapping_mut()
}

fn ensure_section_mut<'a>(config: &'a mut Value, name: &str) -> Option<&'a mut Mapping> {
    let root = config.as_mapping_mut()?;
    let entry = root
        .entry(key(name))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !entry.is_mapping() {
        *entry = Value::Mapping(Mapping::new());
    }
    entry.as_mapping_mut()
}

fn ensure_mapping_child<'a>(map: &'a mut Mapping, name: &str) -> &'a mut Mapping {
    let entry = map
        .entry(key(name))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !entry.is_mapping() {
        *entry = Value::Mapping(Mapping::new());
    }
    entry
        .as_mapping_mut()
        .expect("mapping checked immediately above")
}

fn rewrite_scalar(config: &mut Value, section: &str, name: &str, old: &Value, new: Value) -> bool {
    let Some(map) = section_mut(config, section) else {
        return false;
    };
    let Some(current) = map_get(map, name) else {
        return false;
    };
    if current != old {
        return false;
    }
    map.insert(key(name), new);
    true
}

fn rewrite_top_scalar(config: &mut Value, name: &str, old: &Value, new: Value) -> bool {
    let Some(map) = config.as_mapping_mut() else {
        return false;
    };
    if map_get(map, name) != Some(old) {
        return false;
    }
    map.insert(key(name), new);
    true
}

/// Remove `key` under `path` when its string value equals `expected`.
fn remove_nested_string(config: &mut Value, path: &[&str], name: &str, expected: &str) -> bool {
    let cursor = {
        let Some(mut current) = config.as_mapping_mut() else {
            return false;
        };
        for part in path {
            let Some(next) = map_get_mut(current, part).and_then(Value::as_mapping_mut) else {
                return false;
            };
            current = next;
        }
        current
    };
    if map_get(cursor, name) != Some(&Value::String(expected.into())) {
        return false;
    }
    cursor.remove(key(name)).is_some()
}

/// Upstream v67: drop the installer-seeded `stt.local.model: base` so the
/// config follows the default (TinyASR upstream; Hermex keeps its local default
/// until the TinyASR engine is ported).
fn drop_seeded_local_stt_model(config: &mut Value) -> bool {
    let Some(stt) = section_mut(config, "stt") else {
        return false;
    };
    let Some(local) = stt.get_mut(key("local")).and_then(Value::as_mapping_mut) else {
        return false;
    };
    if map_get(local, "model") != Some(&Value::String("base".into())) {
        return false;
    }
    local.remove(key("model"));
    if local.is_empty() {
        stt.remove(key("local"));
    }
    true
}

fn truthy_yaml(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        Value::Number(number) => number.as_u64().is_some_and(|value| value != 0),
        _ => false,
    }
}

/// Upstream v69: drop the Nous speech-to-text selection older versions wrote for
/// signed-in subscribers when nothing next to it is a user choice.
fn drop_seeded_nous_stt(config: &mut Value) -> bool {
    let Some(stt) = section_mut(config, "stt") else {
        return false;
    };
    let enabled = map_get(stt, "enabled").map(truthy_yaml).unwrap_or(true);
    if !enabled {
        return false;
    }
    let provider = map_get(stt, "provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let use_gateway = map_get(stt, "use_gateway")
        .map(truthy_yaml)
        .unwrap_or(false);
    let on_nous =
        provider == "nous" || (provider.is_empty() || provider == "openai") && use_gateway;
    if !on_nous {
        return false;
    }
    let openai = stt.get(key("openai")).and_then(Value::as_mapping);
    let nous = stt.get(key("nous")).and_then(Value::as_mapping);
    if openai
        .and_then(|map| map_get(map, "base_url"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || openai
            .and_then(|map| map_get(map, "api_key"))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    {
        return false;
    }
    let model_ok = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(|text| matches!(text.trim(), "" | "whisper-1" | "base"))
            .unwrap_or(true)
    };
    let models = [
        openai.and_then(|map| map_get(map, "model")),
        nous.and_then(|map| map_get(map, "model")),
        map_get(stt, "model"),
    ];
    if !models.into_iter().all(model_ok) {
        return false;
    }
    let mut removed = false;
    for key_name in ["provider", "use_gateway"] {
        if stt.remove(key(key_name)).is_some() {
            removed = true;
        }
    }
    removed
}

fn remove_section_key(config: &mut Value, section: &str, name: &str) -> bool {
    let Some(map) = section_mut(config, section) else {
        return false;
    };
    map.remove(key(name)).is_some()
}

fn remove_matching_value(config: &mut Value, section: &str, name: &str, old: &Value) -> bool {
    let Some(map) = section_mut(config, section) else {
        return false;
    };
    if map_get(map, name) != Some(old) {
        return false;
    }
    map.remove(key(name)).is_some()
}

fn slugify(name: &str) -> String {
    let mut output = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            output.push(character.to_ascii_lowercase());
        } else if !output.ends_with('-') {
            output.push('-');
        }
    }
    output.trim_matches('-').to_owned()
}

fn migrate_custom_providers(config: &mut Value) -> bool {
    let Some(entries) = config
        .get("custom_providers")
        .and_then(Value::as_sequence)
        .filter(|entries| !entries.is_empty())
        .cloned()
    else {
        return false;
    };
    let mut providers = config
        .get("providers")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    let mut migrated = 0usize;
    for entry in entries {
        let Some(entry) = entry.as_mapping() else {
            continue;
        };
        let name = map_get_str(entry, "name").unwrap_or("");
        let base_url = map_get_str(entry, "base_url")
            .or_else(|| map_get_str(entry, "url"))
            .or_else(|| map_get_str(entry, "api"))
            .unwrap_or("");
        if base_url.is_empty() {
            continue;
        }
        let mut provider = entry.clone();
        if map_get(&provider, "base_url").is_none() {
            provider.insert(key("base_url"), Value::String(base_url.to_owned()));
        }
        let mut slug = slugify(name);
        if slug.is_empty() {
            slug = slugify(
                base_url
                    .split("://")
                    .nth(1)
                    .unwrap_or(base_url)
                    .split('/')
                    .next()
                    .unwrap_or("endpoint"),
            );
        }
        if slug.is_empty() {
            slug = format!("endpoint-{migrated}");
        }
        let mut candidate = slug.clone();
        let mut suffix = migrated;
        while providers.contains_key(key(&candidate)) {
            candidate = format!("{slug}-{suffix}");
            suffix += 1;
        }
        providers.insert(key(&candidate), Value::Mapping(provider));
        migrated += 1;
    }
    if migrated == 0 {
        return false;
    }
    let root = config
        .as_mapping_mut()
        .expect("config root checked at migration entry");
    root.insert(key("providers"), Value::Mapping(providers));
    root.remove(key("custom_providers"));
    true
}

fn is_local_whisper_model(model: &str) -> bool {
    matches!(
        model,
        "tiny.en"
            | "tiny"
            | "base.en"
            | "base"
            | "small.en"
            | "small"
            | "medium.en"
            | "medium"
            | "large-v1"
            | "large-v2"
            | "large-v3"
            | "large"
            | "distil-large-v2"
            | "distil-medium.en"
            | "distil-small.en"
            | "distil-large-v3"
            | "distil-large-v3.5"
            | "large-v3-turbo"
            | "turbo"
    )
}

fn migrate_stt_model(config: &mut Value) -> bool {
    let Some(stt) = section_mut(config, "stt") else {
        return false;
    };
    let Some(Value::String(model)) = stt.remove(key("model")) else {
        return false;
    };
    let provider = map_get_str(stt, "provider")
        .unwrap_or("local")
        .trim()
        .to_owned();
    if matches!(provider.as_str(), "local" | "local_command") && !is_local_whisper_model(&model) {
        return true;
    }
    let target_name = if matches!(provider.as_str(), "local" | "local_command") {
        "local"
    } else {
        provider.as_str()
    };
    let target = ensure_mapping_child(stt, target_name);
    target.insert(key("model"), Value::String(model));
    true
}

fn migrate_tool_progress_overrides(config: &mut Value) -> bool {
    let Some(display) = section_mut(config, "display") else {
        return false;
    };
    let Some(overrides) = display
        .remove(key("tool_progress_overrides"))
        .and_then(|value| value.as_mapping().cloned())
    else {
        return false;
    };
    if overrides.is_empty() {
        return false;
    }
    let platforms = ensure_mapping_child(display, "platforms");
    for (name, mode) in overrides {
        let Some(name) = name.as_str() else {
            continue;
        };
        let target = ensure_mapping_child(platforms, name);
        target.entry(key("tool_progress")).or_insert(mode);
    }
    true
}

fn migrate_compression_summaries(config: &mut Value) -> bool {
    let mut values = Vec::new();
    let mut removed_any = false;
    if let Some(compression) = section_mut(config, "compression") {
        for name in ["model", "provider", "base_url"] {
            let full = format!("summary_{name}");
            if let Some(value) = compression.remove(key(&full)) {
                removed_any = true;
                let text = value.as_str().unwrap_or("").trim().to_owned();
                if !text.is_empty() && !(name == "provider" && text == "auto") {
                    values.push((name.to_owned(), Value::String(text)));
                }
            }
        }
    }
    if !values.is_empty() {
        let Some(auxiliary) = ensure_section_mut(config, "auxiliary") else {
            return removed_any;
        };
        let compression = ensure_mapping_child(auxiliary, "compression");
        for (name, value) in values {
            let replace = match map_get(compression, &name).and_then(Value::as_str) {
                None => true,
                Some(current) => {
                    current.trim().is_empty() || (name == "provider" && current == "auto")
                }
            };
            if replace {
                compression.insert(key(&name), value);
            }
        }
    }
    removed_any
}

fn migrate_plugins_opt_in(config: &mut Value) -> bool {
    let Some(plugins) = ensure_section_mut(config, "plugins") else {
        return false;
    };
    if plugins.contains_key(key("enabled")) {
        return false;
    }
    plugins.insert(key("enabled"), Value::Sequence(Vec::new()));
    true
}

fn seed_missing(mapping: &mut Mapping, defaults: &Mapping) -> bool {
    let mut changed = false;
    for (name, value) in defaults {
        if !mapping.contains_key(name) {
            mapping.insert(name.clone(), value.clone());
            changed = true;
        }
    }
    changed
}

fn migrate_seed_curator(config: &mut Value) -> bool {
    let defaults = default_config();
    let mut changed = false;
    if let Some(default_curator) = defaults.get("curator").and_then(Value::as_mapping) {
        if let Some(curator) = ensure_section_mut(config, "curator") {
            changed |= seed_missing(curator, default_curator);
        }
    }
    if let Some(default_aux_curator) = defaults
        .get("auxiliary")
        .and_then(Value::as_mapping)
        .and_then(|auxiliary| map_get(auxiliary, "curator"))
        .and_then(Value::as_mapping)
    {
        if let Some(auxiliary) = ensure_section_mut(config, "auxiliary") {
            let curator = ensure_mapping_child(auxiliary, "curator");
            changed |= seed_missing(curator, default_aux_curator);
        }
    }
    changed
}

fn migrate_write_mode(config: &mut Value) -> bool {
    let mut changed = false;
    for subsystem in ["memory", "skills"] {
        let Some(section) = section_mut(config, subsystem) else {
            continue;
        };
        let Some(value) = section.remove(key("write_mode")) else {
            continue;
        };
        let approve = value
            .as_str()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("approve"));
        section.insert(key("write_approval"), Value::Bool(approve));
        changed = true;
    }
    changed
}

fn migrate_verify_on_stop(config: &mut Value, only_literal_true: bool) -> bool {
    let Some(agent) = ensure_section_mut(config, "agent") else {
        return false;
    };
    let current = map_get(agent, "verify_on_stop");
    let rewrite = if only_literal_true {
        current == Some(&Value::Bool(true))
    } else {
        match current {
            None => true,
            Some(Value::Bool(true)) => true,
            Some(Value::String(value)) => value.trim().eq_ignore_ascii_case("auto"),
            _ => false,
        }
    };
    if !rewrite {
        return false;
    }
    agent.insert(key("verify_on_stop"), Value::Bool(false));
    true
}

fn migrate_max_async_children(config: &mut Value) -> bool {
    let Some(delegation) = section_mut(config, "delegation") else {
        return false;
    };
    let Some(old) = delegation.remove(key("max_async_children")) else {
        return false;
    };
    let Some(old) = old.as_i64() else {
        return true;
    };
    if old > 3 {
        let current = map_get(delegation, "max_concurrent_children")
            .and_then(Value::as_i64)
            .unwrap_or(3);
        if old > current {
            delegation.insert(
                key("max_concurrent_children"),
                Value::Number(serde_yaml::Number::from(old)),
            );
        }
    }
    true
}

fn is_relay_plugin(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("nemo_relay") || name == "relay"
}

fn migrate_relay_plugins(config: &mut Value) -> bool {
    let Some(enabled) = section_mut(config, "plugins")
        .and_then(|plugins| map_get_mut(plugins, "enabled"))
        .and_then(Value::as_sequence_mut)
    else {
        return false;
    };
    let before = enabled.len();
    enabled.retain(|value| value.as_str().is_none_or(|name| !is_relay_plugin(name)));
    enabled.len() != before
}

fn migrate_retired_bfl(config: &mut Value) -> bool {
    let mut changed = false;
    for section_name in ["platform_toolsets", "known_builtin_toolsets"] {
        let Some(section) = section_mut(config, section_name) else {
            continue;
        };
        for (_platform, toolsets) in section.iter_mut() {
            let Some(toolsets) = toolsets.as_sequence_mut() else {
                continue;
            };
            let before = toolsets.len();
            toolsets.retain(|toolset| toolset.as_str() != Some("bfl"));
            changed |= toolsets.len() != before;
        }
    }
    changed
}

fn migrate_model_catalog_ttl(config: &mut Value) -> bool {
    let Some(section) = section_mut(config, "model_catalog") else {
        return false;
    };
    if map_get(section, "ttl_hours") != Some(&number(1)) {
        return false;
    }
    section.remove(key("ttl_hours"));
    if !section.contains_key(key("ttl_minutes")) {
        section.insert(key("ttl_minutes"), number(20));
    }
    true
}

fn parse_boolish(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_i64().is_some_and(|value| value != 0),
        Value::String(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "1" | "on"
        ),
        _ => false,
    }
}

fn migrate_mcp_disabled(config: &mut Value) -> bool {
    let Some(servers) = section_mut(config, "mcp_servers") else {
        return false;
    };
    let mut changed = false;
    for (_name, server) in servers.iter_mut() {
        let Some(server) = server.as_mapping_mut() else {
            continue;
        };
        let Some(disabled) = server.remove(key("disabled")) else {
            continue;
        };
        if parse_boolish(&disabled) {
            server.insert(key("enabled"), Value::Bool(false));
            changed = true;
        }
    }
    changed
}

fn migrate_legacy_sandbox_images(config: &mut Value) -> bool {
    const LEGACY: [&str; 2] = [
        "nikolaik/python-nodejs:python3.11-nodejs20",
        "nikolaik/python-nodejs:python3.14-nodejs22",
    ];
    let Some(terminal) = section_mut(config, "terminal") else {
        return false;
    };
    let mut changed = false;
    for key_name in ["docker_image", "modal_image", "daytona_image"] {
        let Some(value) = map_get_str(terminal, key_name) else {
            continue;
        };
        if LEGACY.contains(&value) {
            terminal.remove(key(key_name));
            changed = true;
        }
    }
    if let Some(value) = map_get_str(terminal, "singularity_image") {
        if LEGACY
            .iter()
            .any(|image| value == format!("docker://{image}"))
        {
            terminal.remove(key("singularity_image"));
            changed = true;
        }
    }
    changed
}

fn migrate_tirith(config: &mut Value) -> bool {
    let Some(security) = section_mut(config, "security") else {
        return false;
    };
    let mut changed = false;
    for name in [
        "tirith_enabled",
        "tirith_path",
        "tirith_timeout",
        "tirith_fail_open",
    ] {
        changed |= security.remove(key(name)).is_some();
    }
    changed
}

fn migrate_moa_codex_model(config: &mut Value) -> bool {
    let Some(moa) = section_mut(config, "moa") else {
        return false;
    };
    let mut changed = false;
    if let Some(presets) = map_get_mut(moa, "presets").and_then(Value::as_mapping_mut) {
        for (_name, preset) in presets.iter_mut() {
            changed |= rewrite_moa_preset(preset);
        }
    }
    // The legacy flat `moa:` mapping is also a preset. Rewrite a copy, then
    // copy back only the changed field so no unrelated key is reordered.
    let mut flat = Value::Mapping(moa.clone());
    if rewrite_moa_preset(&mut flat) {
        if let Some(references) = flat
            .as_mapping()
            .and_then(|flat| map_get(flat, "reference_models"))
            .cloned()
        {
            moa.insert(key("reference_models"), references);
            changed = true;
        }
    }
    changed
}

fn rewrite_moa_preset(preset: &mut Value) -> bool {
    let Some(preset) = preset.as_mapping_mut() else {
        return false;
    };
    let Some(references) = map_get_mut(preset, "reference_models").and_then(Value::as_sequence_mut)
    else {
        return false;
    };
    let mut changed = false;
    for reference in references {
        let Some(reference) = reference.as_mapping_mut() else {
            continue;
        };
        let provider = map_get_str(reference, "provider").unwrap_or("");
        let model = map_get_str(reference, "model").unwrap_or("");
        if provider == "openai-codex" && model == "gpt-5.5" {
            reference.insert(key("model"), Value::String("gpt-6.1-sol".into()));
            changed = true;
        }
    }
    changed
}

fn migrate_voice_mode(config: &mut Value) -> bool {
    let Some(voice) = ensure_section_mut(config, "voice") else {
        return false;
    };
    if map_get_str(voice, "voice_chat_mode").is_some_and(|value| !value.trim().is_empty()) {
        return false;
    }
    voice.insert(key("voice_chat_mode"), Value::String("chained".into()));
    true
}

fn migrate_gpt_live_model(config: &mut Value) -> bool {
    let Some(live) = config
        .as_mapping_mut()
        .and_then(|root| map_get_mut(root, "voice"))
        .and_then(Value::as_mapping_mut)
        .and_then(|voice| map_get_mut(voice, "gpt_live"))
        .and_then(Value::as_mapping_mut)
    else {
        return false;
    };
    if map_get(live, "model") != Some(&Value::String("gpt-live-1".into())) {
        return false;
    }
    live.remove(key("model")).is_some()
}

// ---- v1.0.4 configuration deltas ---------------------------------------

/// Sentinel for an unlimited turn budget (Python `sys.maxsize` on 64-bit).
pub const TURN_LIMIT_UNLIMITED: i64 = i64::MAX;

const UNLIMITED_SPELLINGS: &[&str] = &[
    "none",
    "null",
    "unlimited",
    "infinite",
    "infinity",
    "inf",
    "∞",
    "-1",
    "0",
];

/// Normalize a raw `agent.max_turns` value into an int iteration cap (always >= 1).
pub fn resolve_turn_limit(raw: &Value, default: i64) -> i64 {
    let parsed = match raw {
        Value::Null | Value::Bool(_) | Value::Tagged(_) => return default,
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int
            } else if let Some(uint) = number.as_u64() {
                i64::try_from(uint).unwrap_or(i64::MAX)
            } else if let Some(float) = number.as_f64() {
                if float.is_finite() {
                    float.trunc() as i64
                } else {
                    return default;
                }
            } else {
                return default;
            }
        }
        Value::String(text) => {
            let cleaned = text.trim().to_lowercase();
            if cleaned.is_empty() {
                return default;
            }
            if UNLIMITED_SPELLINGS.contains(&cleaned.as_str()) {
                return TURN_LIMIT_UNLIMITED;
            }
            if let Ok(int) = cleaned.parse::<i64>() {
                int
            } else if let Ok(float) = cleaned.parse::<f64>() {
                if float.is_finite() {
                    float.trunc() as i64
                } else {
                    return default;
                }
            } else {
                return default;
            }
        }
        Value::Sequence(_) | Value::Mapping(_) => return default,
    };
    if parsed <= 0 {
        TURN_LIMIT_UNLIMITED
    } else {
        parsed
    }
}

/// Traverse nested mapping keys safely; present `null` values are returned as-is.
pub fn cfg_get<'a>(
    cfg: Option<&'a Value>,
    keys: &[&str],
    default: Option<&'a Value>,
) -> Option<&'a Value> {
    let Some(root) = cfg else {
        return default;
    };
    if !root.is_mapping() {
        return default;
    }
    if keys.is_empty() {
        return Some(root);
    }
    let mut node = root;
    for name in keys {
        let Some(map) = node.as_mapping() else {
            return default;
        };
        let Some(next) = map_get(map, name) else {
            return default;
        };
        node = next;
    }
    Some(node)
}

fn python_str_scalar(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => {
            if *flag {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else if let Some(uint) = number.as_u64() {
                uint.to_string()
            } else if let Some(float) = number.as_f64() {
                let mut text = float.to_string();
                if !text.contains('.') && !text.contains('e') && !text.contains('E') {
                    text.push_str(".0");
                }
                text
            } else {
                String::new()
            }
        }
        Value::String(text) => text.clone(),
        Value::Sequence(_) | Value::Mapping(_) => String::new(),
        Value::Tagged(tagged) => python_str_scalar(&tagged.value),
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Sequence(items) => !items.is_empty(),
        Value::Mapping(map) => !map.is_empty(),
        Value::Tagged(tagged) => py_truthy(&tagged.value),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(flag) => {
            if *flag {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else if let Some(uint) = number.as_u64() {
                uint.to_string()
            } else if let Some(float) = number.as_f64() {
                python_str_scalar(&Value::Number(serde_yaml::Number::from(float)))
            } else {
                String::new()
            }
        }
        Value::String(text) => format!("'{text}'"),
        Value::Sequence(_) | Value::Mapping(_) => python_str_scalar(value),
        Value::Tagged(tagged) => py_repr(&tagged.value),
    }
}

/// Canonicalize `model.default`/`model.model` into `(model, provider)`.
pub fn split_model_config_default(raw_default: &Value) -> (String, String) {
    if let Some(map) = raw_default.as_mapping() {
        let provider = map_get(map, "provider")
            .filter(|value| py_truthy(value))
            .map(python_str_scalar)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let chosen = map_get(map, "model")
            .filter(|value| py_truthy(value))
            .or_else(|| map_get(map, "default").filter(|value| py_truthy(value)));
        let model = chosen
            .map(python_str_scalar)
            .unwrap_or_default()
            .trim()
            .to_owned();
        return (model, provider);
    }
    let model = if py_truthy(raw_default) {
        python_str_scalar(raw_default).trim().to_owned()
    } else {
        String::new()
    };
    (model, String::new())
}

/// Move legacy root-level `max_turns` under `agent`.
pub fn normalize_max_turns_config(config: &Value) -> Value {
    let mut out = config.clone();
    let Some(root) = out.as_mapping_mut() else {
        return out;
    };
    let mut agent = match map_get(root, "agent") {
        Some(Value::Mapping(map)) => map.clone(),
        _ => Mapping::new(),
    };
    let had_agent = map_get(root, "agent").is_some();
    if let Some(max_turns) = map_get(root, "max_turns").cloned() {
        if !agent.contains_key(key("max_turns")) {
            agent.insert(key("max_turns"), max_turns);
        }
    }
    if !agent.is_empty() || had_agent {
        root.insert(key("agent"), Value::Mapping(agent));
    }
    root.remove(key("max_turns"));
    out
}

fn coerce_provider_id(value: &Value) -> Value {
    Value::String(python_str_scalar(value).trim().to_owned())
}

/// Canonicalize root/model-section keys at the load/save chokepoint.
pub fn normalize_root_model_keys(config: &Value) -> Value {
    let Some(root_map) = config.as_mapping() else {
        return config.clone();
    };
    let model_in = map_get(root_map, "model");
    let model_provider = model_in
        .and_then(Value::as_mapping)
        .and_then(|map| map_get(map, "provider"));
    let needs_model_work = model_provider.is_some_and(|provider| !provider.is_string())
        || model_in.and_then(Value::as_mapping).is_some_and(|map| {
            ["api_base", "model", "name"]
                .iter()
                .any(|name| map_get(map, name).is_some_and(py_truthy))
                || ["default", "model", "name"]
                    .iter()
                    .any(|name| map_get(map, name).is_some_and(Value::is_mapping))
        });
    let has_root = ["provider", "base_url", "context_length", "api_base"]
        .iter()
        .any(|name| map_get(root_map, name).is_some_and(py_truthy));
    if !has_root && !needs_model_work {
        return config.clone();
    }

    let mut out = config.clone();
    let root = out.as_mapping_mut().expect("mapping checked above");
    let mut model = match map_get(root, "model") {
        Some(Value::Mapping(map)) => map.clone(),
        Some(other) if py_truthy(other) => {
            let mut map = Mapping::new();
            map.insert(key("default"), other.clone());
            map
        }
        _ => Mapping::new(),
    };

    for name in ["default", "model", "name"] {
        let nested = match map_get(&model, name) {
            Some(Value::Mapping(map)) => map.clone(),
            _ => continue,
        };
        let nested_model = map_get(&nested, "model")
            .filter(|value| py_truthy(value))
            .or_else(|| map_get(&nested, "default").filter(|value| py_truthy(value)))
            .map(python_str_scalar)
            .unwrap_or_default();
        model.insert(key(name), Value::String(nested_model.trim().to_owned()));
        let nested_provider = map_get(&nested, "provider")
            .filter(|value| py_truthy(value))
            .map(python_str_scalar)
            .unwrap_or_default();
        let nested_provider = nested_provider.trim();
        if !nested_provider.is_empty() {
            let outer = map_get(&model, "provider")
                .filter(|value| py_truthy(value))
                .map(python_str_scalar)
                .unwrap_or_default();
            let outer = outer.trim();
            if outer.is_empty() || outer == "auto" {
                model.insert(key("provider"), Value::String(nested_provider.to_owned()));
            }
        }
    }

    for name in ["provider", "base_url", "context_length"] {
        let root_val = root.get(key(name)).cloned();
        if let Some(value) = root_val {
            if py_truthy(&value) && !map_get(&model, name).is_some_and(py_truthy) {
                model.insert(key(name), value);
            }
        }
        root.remove(key(name));
    }

    if let Some(provider) = map_get(&model, "provider").cloned() {
        if !matches!(provider, Value::Null) {
            model.insert(key("provider"), coerce_provider_id(&provider));
        }
    }

    let root_api_base = root.get(key("api_base")).cloned();
    let model_api_base = model.get(key("api_base")).cloned();
    for alias in [root_api_base, model_api_base].into_iter().flatten() {
        if py_truthy(&alias) && !map_get(&model, "base_url").is_some_and(py_truthy) {
            model.insert(key("base_url"), alias);
        }
    }
    root.remove(key("api_base"));
    model.remove(key("api_base"));

    let alias = map_get(&model, "model")
        .filter(|value| py_truthy(value))
        .or_else(|| map_get(&model, "name").filter(|value| py_truthy(value)))
        .cloned();
    if !map_get(&model, "default").is_some_and(py_truthy) {
        if let Some(alias) = alias {
            model.insert(key("default"), alias);
        }
    }
    if map_get(&model, "default").is_some_and(py_truthy) {
        model.remove(key("model"));
        model.remove(key("name"));
    }

    root.insert(key("model"), Value::Mapping(model));
    out
}

/// Load/save normalization pipeline: max_turns relocation, then model-section canon.
pub fn canonicalize_config(config: &Value) -> Value {
    normalize_root_model_keys(&normalize_max_turns_config(config))
}

/// Leaf paths explicitly present in a raw config (never normalization-injected).
pub fn explicit_config_paths(config: &Value) -> BTreeSet<Vec<String>> {
    fn walk(value: &Value, path: &mut Vec<String>, paths: &mut BTreeSet<Vec<String>>) {
        if let Some(map) = value.as_mapping() {
            for (name, child) in map {
                let Some(name) = name.as_str() else {
                    continue;
                };
                path.push(name.to_owned());
                walk(child, path, paths);
                path.pop();
            }
        } else if !path.is_empty() {
            let key_refs: Vec<&str> = path.iter().map(String::as_str).collect();
            let defaults = default_config();
            let default = cfg_get(Some(&defaults), &key_refs, None);
            if !default.is_some_and(Value::is_mapping) {
                paths.insert(path.clone());
            }
        }
    }
    let mut paths = BTreeSet::new();
    let mut path = Vec::new();
    walk(config, &mut path, &mut paths);
    paths
}

/// Return `config` without values that match `defaults`; explicit paths are preserved.
pub fn strip_default_values(
    config: &Value,
    defaults: &Value,
    preserve_keys: Option<&BTreeSet<Vec<String>>>,
) -> Value {
    fn strip(
        value: &Value,
        default: Option<&Value>,
        path: &mut Vec<String>,
        preserve: &BTreeSet<Vec<String>>,
    ) -> Option<Value> {
        if preserve.contains(path) {
            return Some(value.clone());
        }
        if let Some(map) = value.as_mapping() {
            if !map.is_empty() {
                let default_map = default.and_then(Value::as_mapping);
                let mut out = Mapping::new();
                for (name, child) in map {
                    let Some(name_str) = name.as_str() else {
                        continue;
                    };
                    let default_child = default_map.and_then(|map| map_get(map, name_str));
                    path.push(name_str.to_owned());
                    if let Some(kept) = strip(child, default_child, path, preserve) {
                        out.insert(name.clone(), kept);
                    }
                    path.pop();
                }
                return if out.is_empty() {
                    None
                } else {
                    Some(Value::Mapping(out))
                };
            }
        }
        if Some(value) == default {
            None
        } else {
            Some(value.clone())
        }
    }

    let mut preserve = preserve_keys.cloned().unwrap_or_default();
    preserve.insert(vec![CONFIG_VERSION_KEY.to_owned()]);
    let mut path = Vec::new();
    strip(config, Some(defaults), &mut path, &preserve)
        .unwrap_or_else(|| Value::Mapping(Mapping::new()))
}

// ---- Version and file helpers ------------------------------------------

pub fn config_version(config: &Value) -> Option<u64> {
    config
        .as_mapping()
        .and_then(|map| map_get(map, CONFIG_VERSION_KEY))
        .map(coerce_config_version)
}

fn coerce_config_version(value: &Value) -> u64 {
    match value {
        Value::Bool(_) | Value::Null => 0,
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                u64::try_from(int).unwrap_or(0)
            } else if let Some(uint) = number.as_u64() {
                uint
            } else if let Some(float) = number.as_f64() {
                if float.is_finite() && float > 0.0 {
                    float.trunc() as u64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|int| u64::try_from(int).ok())
            .unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn parse_config_mapping(path: &Path) -> Result<Value, AppError> {
    let value = parse_mapping_file(path, "config")?;
    Ok(value)
}

fn parse_mapping_file(path: &Path, label: &str) -> Result<Value, AppError> {
    let text = fs::read_to_string(path)?;
    let value: Value = serde_yaml::from_str(&text)
        .map_err(|error| AppError::Config(format!("{}: {error}", path.display())))?;
    if !value.is_mapping() {
        return Err(AppError::Config(format!(
            "{label} root must be a mapping: {}",
            path.display()
        )));
    }
    Ok(value)
}

pub(crate) fn split_key(key: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = key.split('.').filter(|part| !part.is_empty()).collect();
    (!parts.is_empty()).then_some(parts)
}

pub(crate) fn set_value(root: &mut Value, key: &str, value: Value) -> Result<(), AppError> {
    let parts = split_key(key)
        .ok_or_else(|| AppError::InvalidInput("configuration key is empty".into()))?;
    let mut current = root
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("config root must be a mapping".into()))?;
    for part in &parts[..parts.len() - 1] {
        let child = current
            .entry(Value::String((*part).into()))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if !child.is_mapping() {
            *child = Value::Mapping(Mapping::new());
        }
        current = child.as_mapping_mut().ok_or_else(|| {
            AppError::Config(format!("configuration path {key:?} crosses a scalar"))
        })?;
    }
    current.insert(Value::String(parts[parts.len() - 1].into()), value);
    Ok(())
}

pub(crate) fn remove_value(root: &mut Value, key: &str) -> Result<bool, AppError> {
    let parts = split_key(key)
        .ok_or_else(|| AppError::InvalidInput("configuration key is empty".into()))?;
    let mut current = root
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("config root must be a mapping".into()))?;
    for part in &parts[..parts.len() - 1] {
        let Some(child) = current.get_mut(Value::String((*part).into())) else {
            return Ok(false);
        };
        let Some(map) = child.as_mapping_mut() else {
            return Ok(false);
        };
        current = map;
    }
    Ok(current
        .remove(Value::String(parts[parts.len() - 1].into()))
        .is_some())
}
