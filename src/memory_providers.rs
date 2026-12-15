//! Memory provider discovery, config, setup, profile cloning and core→plugin migration.
//!
//! Ported from the v1.0.4 oracle's `agent/memory_provider.py`, `plugins/memory/{__init__,config_schema}.py`,
//! `hermes_cli/{memory_setup,profile_memory_config,memory_provider_migration}.py`. The Rust port never
//! imports plugin Python code: discovery uses the same cheap text heuristic over `__init__.py` and
//! top-level modules; installation is a caller-supplied closure.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use serde_yaml::Value as YamlValue;

/// `memory.provider` values that mean the built-in store, not an external plugin.
pub const CORE_MEMORY_PROVIDER_SENTINELS: &[&str] = &["", "default", "builtin", "built-in", "none"];

/// Providers that moved out of core into the plugin catalog.
pub const LEFT_CORE_PROVIDERS: &[&str] = &[
    "hindsight",
    "honcho",
    "mem0",
    "supermemory",
    "openviking",
    "retaindb",
    "byterover",
    "holographic",
];

/// First startup retry window after a failed automatic install; doubles per failure.
pub const STARTUP_RETRY_SECONDS: u64 = 3600;
/// Cap on the startup retry window (one week).
pub const STARTUP_RETRY_MAX_SECONDS: u64 = 7 * 24 * 3600;

/// Configuration schema field kinds understood by the generic renderer.
pub const KIND_TEXT: &str = "text";
pub const KIND_SELECT: &str = "select";
pub const KIND_SECRET: &str = "secret";
pub const KIND_BOOL: &str = "bool";
pub const KIND_NUMBER: &str = "number";
pub const KIND_JSON: &str = "json";

pub const STORAGE_FLAT_JSON: &str = "flat_json";
pub const STORAGE_PROVIDER: &str = "provider";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    InvalidProviderName(String),
    EnvVarNotWritable(String),
    Io(String),
    Config(String),
}

impl Display for MemoryError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            MemoryError::InvalidProviderName(name) => {
                write!(f, "Invalid memory provider name: {name:?}")
            }
            MemoryError::EnvVarNotWritable(detail) => write!(f, "{detail}"),
            MemoryError::Io(message) => write!(f, "{message}"),
            MemoryError::Config(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for MemoryError {}

fn io_err(err: io::Error) -> MemoryError {
    MemoryError::Io(err.to_string())
}

/// True when `memory.provider` selects the built-in store rather than an external plugin.
pub fn is_core_memory_provider(name: Option<&str>) -> bool {
    let lowered = name.unwrap_or("").trim().to_ascii_lowercase();
    CORE_MEMORY_PROVIDER_SENTINELS.contains(&lowered.as_str())
}

/// True for a usable external provider name (`^[A-Za-z0-9_.-]+$`, not `.`/`..`).
pub fn is_valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn validate_provider_name(name: &str) -> Result<(), MemoryError> {
    if is_valid_provider_name(name) {
        Ok(())
    } else {
        Err(MemoryError::InvalidProviderName(name.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSource {
    Bundled,
    User,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDir {
    pub name: String,
    pub path: PathBuf,
    pub source: ProviderSource,
}

fn read_head(path: &Path, limit: usize) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(limit)]).into_owned();
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// Strip comments and triple-quoted docstrings enough that prose naming the contract does not count.
fn strip_python_comments(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut in_doc: Option<&str> = None;
    for line in query.lines() {
        let trimmed = line.trim_start();
        if let Some(quote) = in_doc {
            if let Some(idx) = line.find(quote) {
                out.push_str(&line[idx + quote.len()..]);
                out.push('\n');
                in_doc = None;
            }
            continue;
        }
        if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
            let quote = if trimmed.starts_with("\"\"\"") {
                "\"\"\""
            } else {
                "'''"
            };
            let rest = &trimmed[3..];
            if !rest.contains(quote) {
                in_doc = Some(quote);
                continue;
            }
        }
        let code = match line.find('#') {
            Some(idx) => &line[..idx],
            None => line,
        };
        out.push_str(code);
        out.push('\n');
    }
    out
}

/// Text heuristic over top-level modules: a `register_memory_provider(...)` call or a
/// `MemoryProvider` subclass. Docstrings/comments naming the contract do not count.
pub fn defines_memory_provider(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("py"))
        .collect();
    files.sort();
    for module in files {
        let Some(text) = read_head(&module, 4 * 1024 * 1024) else {
            continue;
        };
        let code = strip_python_comments(&text);
        let mut bases: BTreeSet<String> = BTreeSet::from(["MemoryProvider".to_string()]);
        for line in code.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("from ") {
                if let Some((_, names)) = rest.split_once(" import ") {
                    for part in names.split(',') {
                        let mut bits = part.split_whitespace();
                        let original = bits.next().unwrap_or("");
                        if original == "MemoryProvider" {
                            if let Some(alias) = bits.next() {
                                bases.insert(alias.to_string());
                            }
                        }
                    }
                }
            }
        }
        for line in code.lines() {
            let trimmed = line.trim();
            if trimmed.contains("register_memory_provider(") {
                return true;
            }
            if let Some(rest) = trimmed.strip_prefix("class ") {
                if let Some((_, bases_text)) = rest.split_once('(') {
                    let bases_text = bases_text.split(')').next().unwrap_or("");
                    if bases_text
                        .split(',')
                        .any(|b| bases.contains(b.trim().split('.').next_back().unwrap_or("")))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Cheap contract check for a provider directory (`__init__.py` first 8 KB, then top-level parse).
pub fn is_memory_provider_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let init = path.join("__init__.py");
    if !init.is_file() {
        return false;
    }
    if let Some(head) = read_head(&init, 8192) {
        if head.contains("register_memory_provider") || head.contains("MemoryProvider") {
            return true;
        }
    }
    defines_memory_provider(path)
}

fn bundled_child(bundled_dir: &Path) -> Vec<ProviderDir> {
    let Ok(entries) = fs::read_dir(bundled_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            path.is_dir()
                && e.file_name()
                    .to_str()
                    .map(|n| !n.starts_with('.'))
                    .unwrap_or(false)
                && path.join("__init__.py").is_file()
        })
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.into_iter()
        .map(|(name, path)| ProviderDir {
            name,
            path,
            source: ProviderSource::Bundled,
        })
        .collect()
}

fn external_children(root: Option<&Path>, source: ProviderSource) -> Vec<ProviderDir> {
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut children: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, path)| {
            !name.starts_with('_')
                && !name.starts_with('.')
                && path.is_dir()
                && is_memory_provider_dir(path)
        })
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));
    children
        .into_iter()
        .map(|(name, path)| ProviderDir { name, path, source })
        .collect()
}

/// Provider directories in documented precedence order: bundled, caller's user plugins, project
/// plugins. First-seen wins (a project directory never shadows a shipped provider).
pub fn discover_provider_dirs(
    bundled_dir: &Path,
    user_plugins_dir: Option<&Path>,
    project_plugins_dir: Option<&Path>,
) -> Vec<ProviderDir> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in bundled_child(bundled_dir)
        .into_iter()
        .chain(external_children(user_plugins_dir, ProviderSource::User))
        .chain(external_children(
            project_plugins_dir,
            ProviderSource::Project,
        ))
    {
        if seen.insert(dir.name.clone()) {
            out.push(dir);
        }
    }
    out
}

/// Provider name -> directory with bundled > user > project precedence.
pub fn find_provider_dir(
    name: &str,
    bundled_dir: &Path,
    user_plugins_dir: Option<&Path>,
    project_plugins_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !is_valid_provider_name(name) {
        return None;
    }
    let bundled = bundled_dir.join(name);
    if bundled.is_dir() && bundled.join("__init__.py").is_file() {
        return Some(bundled);
    }
    for root in [user_plugins_dir, project_plugins_dir]
        .into_iter()
        .flatten()
    {
        let candidate = root.join(name);
        if candidate.is_dir() && is_memory_provider_dir(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Provider names from discovery, in precedence order.
pub fn list_memory_provider_names(
    bundled_dir: &Path,
    user_plugins_dir: Option<&Path>,
    project_plugins_dir: Option<&Path>,
) -> Vec<String> {
    discover_provider_dirs(bundled_dir, user_plugins_dir, project_plugins_dir)
        .into_iter()
        .map(|d| d.name)
        .collect()
}

/// Parse a memory-plugin catalog YAML entry (`plugin-catalog/<name>.yaml`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub capabilities: Option<serde_yaml::Value>,
}

pub fn parse_catalog_entry(yaml: &str) -> Result<CatalogEntry, MemoryError> {
    let value: YamlValue =
        serde_yaml::from_str(yaml).map_err(|e| MemoryError::Config(e.to_string()))?;
    let mapping = value
        .as_mapping()
        .ok_or_else(|| MemoryError::Config("catalog entry must be a mapping".to_string()))?;
    let get = |key: &str| mapping.get(&YamlValue::String(key.to_string())).cloned();
    let name = get("name")
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| MemoryError::Config("catalog entry is missing a name".to_string()))?;
    validate_provider_name(&name)?;
    let string_field = |key: &str| {
        get(key).and_then(|v| match v {
            YamlValue::String(s) => Some(s),
            YamlValue::Number(n) => Some(n.to_string()),
            _ => None,
        })
    };
    Ok(CatalogEntry {
        name,
        description: string_field("description").unwrap_or_default(),
        repo: string_field("repo"),
        category: string_field("category"),
        tier: string_field("tier"),
        version: string_field("version"),
        capabilities: get("capabilities"),
    })
}

// ---------------------------------------------------------------------------
// `memory.provider` and plugin selection
// ---------------------------------------------------------------------------

/// Side-effect-free read of one home's `memory.provider` and plugin lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginChoice {
    pub selected: String,
    pub enabled: Vec<String>,
    pub disabled: Vec<String>,
}

fn yaml_owner_list(plugins: Option<&YamlValue>, key: &str) -> Vec<String> {
    let Some(YamlValue::Mapping(map)) = plugins else {
        return Vec::new();
    };
    match map.get(&YamlValue::String(key.to_string())) {
        Some(YamlValue::Sequence(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Config value → `PluginChoice`. A `${VAR}` provider reference leaves the selection empty,
/// because expansion belongs to the profile's agent start.
pub fn plugin_choice_from_config(config: &YamlValue, raw_provider: Option<&str>) -> PluginChoice {
    let memory = config
        .as_mapping()
        .and_then(|map| map.get(&YamlValue::String("memory".to_string())));
    let plugins = config
        .as_mapping()
        .and_then(|map| map.get(&YamlValue::String("plugins".to_string())));
    let selected = match memory
        .and_then(|m| m.as_mapping())
        .and_then(|map| map.get(&YamlValue::String("provider".to_string())))
    {
        Some(YamlValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    let raw = raw_provider.unwrap_or(selected.as_str());
    let selected = if raw.contains("${") {
        String::new()
    } else {
        selected
    };
    PluginChoice {
        selected,
        enabled: yaml_owner_list(plugins, "enabled"),
        disabled: yaml_owner_list(plugins, "disabled"),
    }
}

/// Read `home/config.yaml` and produce its plugin choice. Malformed/missing config selects nothing.
pub fn plugin_choice(home: &Path) -> PluginChoice {
    let path = home.join("config.yaml");
    let Ok(text) = fs::read_to_string(&path) else {
        return PluginChoice::default();
    };
    let Ok(config) = serde_yaml::from_str::<YamlValue>(&text) else {
        return PluginChoice::default();
    };
    plugin_choice_from_config(&config, None)
}

/// The configured external provider (`None` for core sentinels or an unusable name).
pub fn active_memory_provider(config: &YamlValue) -> Option<String> {
    let selected = plugin_choice_from_config(config, None).selected;
    let name = selected.trim();
    if is_core_memory_provider(Some(name)) || !is_valid_provider_name(name) {
        None
    } else {
        Some(name.to_string())
    }
}

// ---------------------------------------------------------------------------
// Config schema and setup wizard
// ---------------------------------------------------------------------------

/// Normalize a schema field map: `key`, `label`, `kind` (defaults to `text`), `secret`, `env_var`,
/// `env_key`, `default`, `default_from`, `when`, `choices`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldSchema {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub default: JsonValue,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub env_var: Option<String>,
    #[serde(default)]
    pub choices: Vec<String>,
    #[serde(default)]
    pub default_from: Option<DefaultFrom>,
    #[serde(default)]
    pub when: Option<BTreeMap<String, JsonValue>>,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub options: Vec<FieldOption>,
}

fn default_kind() -> String {
    KIND_TEXT.to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DefaultFrom {
    pub field: String,
    #[serde(default)]
    pub map: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldOption {
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
}

impl FieldSchema {
    pub fn is_secret(&self) -> bool {
        self.secret || self.kind == KIND_SECRET
    }

    pub fn env_key(&self) -> Option<&str> {
        self.env_var.as_deref()
    }

    pub fn allowed_values(&self) -> BTreeSet<String> {
        let mut values: BTreeSet<String> = self.options.iter().map(|o| o.value.clone()).collect();
        values.extend(self.choices.iter().cloned());
        values
    }
}

/// Parse a provider's declared config schema: a JSON array of fields (or `{"fields": [...]}`).
pub fn parse_schema(payload: &str) -> Result<Vec<FieldSchema>, MemoryError> {
    let value: JsonValue =
        serde_json::from_str(payload).map_err(|e| MemoryError::Config(e.to_string()))?;
    let array = match &value {
        JsonValue::Array(items) => items.clone(),
        JsonValue::Object(map) => match map.get("fields") {
            Some(JsonValue::Array(items)) => items.clone(),
            _ => {
                return Err(MemoryError::Config(
                    "schema must be an array or {fields: []}".into(),
                ))
            }
        },
        _ => {
            return Err(MemoryError::Config(
                "schema must be an array or {fields: []}".into(),
            ))
        }
    };
    let mut fields = Vec::with_capacity(array.len());
    for item in array {
        let field: FieldSchema =
            serde_json::from_value(item).map_err(|e| MemoryError::Config(e.to_string()))?;
        if field.key.is_empty() {
            return Err(MemoryError::Config("schema field is missing key".into()));
        }
        fields.push(field);
    }
    Ok(fields)
}

/// Apply `default_from` to a field's static default using current provider config values.
pub fn field_default(
    field: &FieldSchema,
    provider_config: &JsonMap<String, JsonValue>,
) -> JsonValue {
    if let Some(default_from) = &field.default_from {
        let current = provider_config.get(&default_from.field);
        if let Some(value) = current {
            if !value.is_null() {
                let key = match value {
                    JsonValue::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if let Some(mapped) = default_from.map.get(&key) {
                    return mapped.clone();
                }
            }
        }
    }
    field.default.clone()
}

/// `when` condition: every listed key equals the provider config value.
pub fn field_visible(field: &FieldSchema, provider_config: &JsonMap<String, JsonValue>) -> bool {
    match &field.when {
        None => true,
        Some(when) => when
            .iter()
            .all(|(k, v)| provider_config.get(k).map(|c| c == v).unwrap_or(false)),
    }
}

/// Setup hint for a provider schema, matching the oracle's three cases: secret-only wizard,
/// mixed wizard, or local/no-setup.
pub fn provider_setup_hint(schema: &[FieldSchema]) -> &'static str {
    let has_non_secrets = schema.iter().any(|f| !f.is_secret());
    let has_secrets = schema.iter().any(FieldSchema::is_secret);
    if has_non_secrets && has_secrets {
        "API key / local"
    } else if has_secrets {
        "requires API key"
    } else if has_non_secrets {
        "local"
    } else {
        "no setup needed"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SetupPlan {
    pub provider_config: JsonMap<String, JsonValue>,
    pub env_writes: BTreeMap<String, String>,
    pub cancelled: bool,
}

/// Resolve a provider schema into config values and secret env writes. `answers` supplies user
/// input keyed by field key (or env key); empty input keeps existing secret values untouched.
pub fn resolve_setup(
    schema: &[FieldSchema],
    existing_config: &JsonMap<String, JsonValue>,
    existing_env: &BTreeMap<String, String>,
    answers: &BTreeMap<String, String>,
) -> SetupPlan {
    let mut provider_config = existing_config.clone();
    let mut env_writes = BTreeMap::new();
    let cancelled = false;
    for field in schema {
        if !field_visible(field, &provider_config) {
            continue;
        }
        let default = field_default(field, &provider_config);
        let default_string = match &default {
            JsonValue::Null => String::new(),
            JsonValue::String(s) => s.clone(),
            other => other.to_string(),
        };
        let answer = answers
            .get(&field.key)
            .or_else(|| field.env_key().and_then(|k| answers.get(k)))
            .cloned()
            .unwrap_or_default();
        if field.is_secret() {
            let value = if answer.is_empty() {
                field
                    .env_key()
                    .and_then(|k| existing_env.get(k).cloned())
                    .unwrap_or(default_string)
            } else {
                answer
            };
            if field.env_key().is_none() {
                provider_config.insert(field.key.clone(), JsonValue::String(value));
            } else if !value.is_empty() {
                env_writes.insert(field.env_key().unwrap().to_string(), value);
            }
            continue;
        }
        let allowed = field.allowed_values();
        if !allowed.is_empty() {
            let current = provider_config
                .get(&field.key)
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let candidate = if answer.is_empty() { current } else { answer };
            let selected = if candidate.is_empty() || !allowed.contains(&candidate) {
                if allowed.contains(&default_string) {
                    default_string
                } else {
                    allowed.iter().next().cloned().unwrap_or_default()
                }
            } else {
                candidate
            };
            provider_config.insert(field.key.clone(), JsonValue::String(selected));
            continue;
        }
        let value = if answer.is_empty() {
            if provider_config.contains_key(&field.key) {
                provider_config.get(&field.key).cloned().unwrap_or(default)
            } else {
                default
            }
        } else if field.kind == KIND_BOOL {
            JsonValue::Bool(matches!(
                answer.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            ))
        } else if field.kind == KIND_NUMBER {
            answer
                .parse::<f64>()
                .ok()
                .and_then(|n| serde_json::Number::from_f64(n).map(JsonValue::Number))
                .unwrap_or(JsonValue::String(answer))
        } else if matches!(field.kind.as_str(), KIND_JSON) {
            serde_json::from_str(&answer).unwrap_or(JsonValue::String(answer))
        } else {
            JsonValue::String(answer)
        };
        provider_config.insert(field.key.clone(), value.clone());
        if let Some(env_key) = field.env_key() {
            if let JsonValue::String(s) = &value {
                if !s.is_empty() {
                    env_writes.insert(env_key.to_string(), s.clone());
                }
            }
        }
    }
    if cancelled {
        env_writes.clear();
    }
    SetupPlan {
        provider_config,
        env_writes,
        cancelled,
    }
}

// ---------------------------------------------------------------------------
// Env writer (name validation + denylist)
// ---------------------------------------------------------------------------

pub const ENV_VAR_DENY_PREFIXES: &[&str] = &["LD_", "DYLD_", "GIT_CONFIG_"];

pub const ENV_VAR_DENYLIST: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_FALLBACK_FRAMEWORK_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "PYTHONEXECUTABLE",
    "PYTHONNOUSERSITE",
    "PYTHONBREAKPOINT",
    "PYTHONCASEOK",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "CLASSPATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "GOFLAGS",
    "RUSTFLAGS",
    "PATH",
    "SHELL",
    "BROWSER",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_SHELL",
    "GIT_SSH",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "GIT_TEMPLATE_DIR",
    "GIT_DIR",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "VIMINIT",
    "EXINIT",
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_CONFIG_PATH",
    "HERMES_ENV_PATH",
    "HERMES_OPTIONAL_MCPS",
    "HERMES_YOLO_MODE",
    "HERMES_ACCEPT_HOOKS",
    "HERMES_REDACT_SECRETS",
    "HERMES_INTERACTIVE",
    "HERMES_EXEC_ASK",
    "HERMES_GATEWAY_SESSION",
    "HERMES_CRON_SESSION",
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_SESSION_KEY",
    "HERMES_SESSION_PLATFORM",
];

/// Validate an env var name before a persistence write. Mirrors the oracle's writer denylist.
pub fn validate_env_var_name_for_write(key: &str) -> Result<(), MemoryError> {
    let mut chars = key.chars();
    let valid = match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if !valid {
        return Err(MemoryError::InvalidProviderName(key.to_string()));
    }
    let denied = ENV_VAR_DENYLIST.contains(&key)
        || ENV_VAR_DENY_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix));
    if denied {
        return Err(MemoryError::EnvVarNotWritable(format!(
            "Environment variable {key:?} is on the writer denylist. Names that influence subprocess \
             execution (LD_PRELOAD, PYTHONPATH, PATH, EDITOR, ...) or Hermes runtime location and \
             security policy (HERMES_HOME, HERMES_YOLO_MODE, ...) cannot be persisted via the env writer."
        )));
    }
    Ok(())
}

fn quote_env_value(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@' | '+' | '=')
        })
    {
        return value.to_string();
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

// A lightweight quote-preserving line scanner is enough for env files: a value starts at `=`
// (after optional `export `) and runs to an unquoted newline. That is one full logical line in
// DOTENV syntax, so splitting the physical line at its first `=` is exact for every key that
// has no embedded newline (env files cannot express one as a bare value anyway).
fn env_line_defines_key(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
    body.strip_prefix(key)
        .map(|rest| rest.trim_start().starts_with('='))
        .unwrap_or(false)
}

/// Persist one env value to `<home>/.env`, preserving owner-only permissions.
pub fn save_env_value(home: &Path, key: &str, value: &str) -> Result<(), MemoryError> {
    validate_env_var_name_for_write(key)?;
    fs::create_dir_all(home).map_err(io_err)?;
    let env_path = home.join(".env");
    let existing = fs::read_to_string(&env_path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let serialized = format!("{key}={}\n", quote_env_value(value));
    if let Some(idx) = lines
        .iter()
        .position(|line| env_line_defines_key(line, key))
    {
        lines[idx] = serialized.trim_end_matches('\n').to_string();
    } else {
        lines.push(serialized.trim_end_matches('\n').to_string());
    }
    let mut body = lines.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    let temp = env_path.with_extension("env.tmp");
    fs::write(&temp, body).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temp, &env_path).map_err(io_err)?;
    Ok(())
}

/// Save every secret from a setup plan to `<home>/.env`.
pub fn save_setup_env(home: &Path, plan: &SetupPlan) -> Result<Vec<String>, MemoryError> {
    let mut written = Vec::new();
    for (key, value) in &plan.env_writes {
        save_env_value(home, key, value)?;
        written.push(key.clone());
    }
    Ok(written)
}

// ---------------------------------------------------------------------------
// Profile cloning
// ---------------------------------------------------------------------------

fn copy_file_0600(src: &Path, dest: &Path) -> Result<(), MemoryError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    fs::copy(src, dest).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o600)).map_err(io_err)?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), MemoryError> {
    fs::create_dir_all(dest).map_err(io_err)?;
    let entries = fs::read_dir(src).map_err(io_err)?;
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let file_type = entry.file_type().map_err(io_err)?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to).map_err(io_err)?;
        }
    }
    Ok(())
}

/// Copy the active external provider's config from the source home/plugins into a new profile's
/// home: `<provider>/` tree (owner-only files) plus `<provider>.json`. Returns false when there is
/// nothing to copy.
pub fn clone_memory_provider_config(
    source_plugins_dir: &Path,
    profile_plugins_dir: &Path,
    provider: Option<&str>,
) -> Result<bool, MemoryError> {
    let provider = provider.unwrap_or("");
    if is_core_memory_provider(Some(provider)) {
        return Ok(false);
    }
    let provider = provider.trim();
    validate_provider_name(provider)?;
    let mut copied = false;
    let src_dir = source_plugins_dir.join(provider);
    if src_dir.is_dir() {
        let dest_dir = profile_plugins_dir.join(provider);
        copy_dir_recursive(&src_dir, &dest_dir)?;
        copied = true;
    }
    let src_json = source_plugins_dir.join(format!("{provider}.json"));
    if src_json.is_file() {
        let dest_json = profile_plugins_dir.join(format!("{provider}.json"));
        copy_file_0600(&src_json, &dest_json)?;
        copied = true;
    }
    Ok(copied)
}

/// Clone provider config for a profile using the active provider read from its config.yaml.
pub fn clone_active_memory_provider_config(
    source_home: &Path,
    profile_home: &Path,
) -> Result<bool, MemoryError> {
    let config_text = fs::read_to_string(source_home.join("config.yaml")).unwrap_or_default();
    let config: YamlValue = serde_yaml::from_str(&config_text).unwrap_or(YamlValue::Null);
    let provider = active_memory_provider(&config);
    clone_memory_provider_config(
        &source_home.join("plugins"),
        &profile_home.join("plugins"),
        provider.as_deref(),
    )
}

/// Notification line a profile switcher prints when cloning config; `None` for core/no copy.
pub fn notify_memory_provider(provider: Option<&str>, cloned: bool) -> Option<String> {
    let provider = provider?;
    if is_core_memory_provider(Some(provider)) {
        return None;
    }
    if cloned {
        Some(format!(
            "  ✓ Copied {provider} memory provider config to this profile"
        ))
    } else {
        Some(format!(
            "  ⚠ {provider} memory provider is configured but has no config to copy; configure it in this profile"
        ))
    }
}

// ---------------------------------------------------------------------------
// Core → plugin migration and startup recovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Present,
    Failed,
    Busy,
    NotWanted,
    Refused,
    BackedOff,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallResult {
    pub ok: bool,
    pub kept_disabled: bool,
    pub raced: bool,
    pub error: Option<String>,
}

impl InstallResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

/// One-line Labs notice for providers that moved to the unsupported Hermes Labs repo.
pub fn labs_notice(name: &str) -> Option<&'static str> {
    match name {
        "byterover" => Some(
            " ByteRover is now a Hermes Labs plugin: built by Nous Research, not supported, and likely not maintained going forward. Fixes from the community are welcome.",
        ),
        "retaindb" => Some(
            " RetainDB is now a Hermes Labs plugin: built by Nous Research, not supported, and likely not maintained going forward. Fixes from the community are welcome.",
        ),
        _ => None,
    }
}

/// `hermes [-p profile] plugins install <name>` aimed at a calling home.
pub fn install_command(name: &str, profile: Option<&str>) -> String {
    match profile {
        Some(p) if p != "default" => format!("hermes -p {p} plugins install {name}"),
        _ => format!("hermes plugins install {name}"),
    }
}

fn profile_command(command: &str, profile: Option<&str>) -> String {
    match profile {
        Some(p) if p != "default" => format!("hermes -p {p} {command}"),
        _ => format!("hermes {command}"),
    }
}

pub fn kept_off_sentence(name: &str, home: &Path, profile: Option<&str>) -> String {
    let disabled = plugin_choice(home).disabled;
    let listed = disabled
        .iter()
        .find(|n| n.as_str() == name)
        .map(String::as_str)
        .unwrap_or(name);
    let enable = install_command(name, profile).replace(" plugins install ", " plugins enable ");
    format!("plugins.disabled lists '{listed}', so it is installed but off: run `{enable}` to turn it on.")
}

pub fn lazy_installs_off_line(name: &str, profile: Option<&str>) -> String {
    format!(
        "  ⚠ Memory provider '{name}' is not installed: security.allow_lazy_installs is off, so Hermes did \
         not fetch it. Run `{}`.{}",
        install_command(name, profile),
        labs_notice(name).unwrap_or("")
    )
}

pub fn busy_line(name: &str, profile: Option<&str>) -> String {
    format!(
        "  ⚠ Memory provider '{name}': another Hermes process is still installing plugins, so its plugin was \
         not installed now. Run `{}`.{}",
        install_command(name, profile),
        labs_notice(name).unwrap_or("")
    )
}

pub fn failed_recently_line(name: &str, profile: Option<&str>) -> String {
    format!(
        "⚠ Memory provider '{name}' is not installed, so external memory is off for this session. Its \
         automatic install failed recently: run `{}`.",
        install_command(name, profile)
    )
}

/// The provider `home` needs from the catalog, or `None` (nothing to do, or a catalog miss has been
/// reported through `say`).
pub fn pending_provider(
    choice: &PluginChoice,
    profile: Option<&str>,
    provider_present: bool,
    catalog_has: bool,
    say: &mut dyn FnMut(&str),
) -> Option<String> {
    let name = choice.selected.as_str();
    if is_core_memory_provider(Some(name)) || provider_present {
        return None;
    }
    if choice.disabled.iter().any(|d| d == name) {
        say(&format!(
            "  ⚠ Memory provider '{name}' is turned off: plugins.disabled lists it, so Hermes did not install \
             its plugin and external memory is off (built-in memory still works). To use it, run `{}`.{}",
            install_command(name, profile),
            labs_notice(name).unwrap_or("")
        ));
        return None;
    }
    if !catalog_has {
        say(&format!(
            "  ⚠ Memory provider '{name}' is configured but not installed and not in the plugin catalog. \
             Install it with `{}` or change memory.provider.",
            profile_command("plugins install <source>", profile)
        ));
        return None;
    }
    Some(name.to_string())
}

pub fn failure_stamp(home: &Path, plugin: &str) -> PathBuf {
    home.join("cache")
        .join(format!("left-core-{plugin}.failed"))
}

fn failure_count(stamp: &Path) -> u64 {
    fs::read_to_string(stamp)
        .ok()
        .map(|text| text.trim().to_string())
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(if stamp.exists() { 1 } else { 0 })
}

/// Stamp a failed automatic install (count + current mtime).
pub fn note_failure(home: &Path, plugin: &str) {
    let stamp = failure_stamp(home, plugin);
    if let Some(parent) = stamp.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&stamp, (failure_count(&stamp) + 1).to_string());
}

/// Clear the retry stamp after a successful install.
pub fn note_success(home: &Path, plugin: &str) {
    let _ = fs::remove_file(failure_stamp(home, plugin));
}

/// Backoff window after `count` consecutive failures: 3600s doubling, capped at a week.
pub fn retry_window_seconds(count: u64) -> u64 {
    if count == 0 {
        return 0;
    }
    let mut window = STARTUP_RETRY_SECONDS;
    for _ in 1..count {
        window = window.saturating_mul(2).min(STARTUP_RETRY_MAX_SECONDS);
    }
    window
}

fn stamp_mtime_secs(stamp: &Path) -> Option<u64> {
    let modified = fs::metadata(stamp).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// True when the failure stamp's backoff window has not elapsed at `now_secs`.
pub fn failed_recently(home: &Path, plugin: &str, now_secs: u64) -> bool {
    let stamp = failure_stamp(home, plugin);
    let count = failure_count(&stamp);
    if count == 0 {
        return false;
    }
    let Some(mtime) = stamp_mtime_secs(&stamp) else {
        return false;
    };
    now_secs.saturating_sub(mtime) < retry_window_seconds(count)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Install a pending provider under caller-held installer lock. The home is re-read to confirm the
/// provider is still wanted; caller closures supply presence, install, and output.
#[allow(clippy::too_many_arguments)]
pub fn install_pending(
    home: &Path,
    name: &str,
    profile: Option<&str>,
    provider_present: bool,
    install: &mut dyn FnMut(&str) -> InstallResult,
    say: &mut dyn FnMut(&str),
    backoff: bool,
    gated: bool,
    allow_lazy_installs: bool,
    now_secs: Option<u64>,
) -> Outcome {
    if provider_present {
        return Outcome::Present;
    }
    let choice = plugin_choice(home);
    if is_core_memory_provider(Some(&choice.selected))
        || choice.selected != name
        || choice.disabled.iter().any(|d| d == name)
    {
        return Outcome::NotWanted;
    }
    if gated && !allow_lazy_installs {
        say(&lazy_installs_off_line(name, profile));
        return Outcome::Refused;
    }
    let now = now_secs.unwrap_or_else(current_unix_secs);
    if backoff && failed_recently(home, name, now) {
        say(&failed_recently_line(name, profile));
        return Outcome::BackedOff;
    }
    match install(name) {
        result if result.kept_disabled => {
            say(&format!(
                "  ⚠ Memory provider '{name}' moved out of core — installed its plugin from the catalog, but {}",
                kept_off_sentence(name, home, profile)
            ));
            Outcome::Present
        }
        result if result.ok => {
            note_success(home, name);
            say(&format!(
                "  ✓ Memory provider '{name}' moved out of core — installed its plugin from the catalog \
                 (memory.provider and your stored memories are unchanged; check its settings with `{}`).{}",
                profile_command("memory status", profile),
                labs_notice(name).unwrap_or("")
            ));
            Outcome::Present
        }
        result => {
            if !result.raced {
                note_failure(home, name);
            }
            let error = result
                .error
                .as_deref()
                .unwrap_or("unknown error")
                .trim_end_matches(|c| c == '.' || c == ' ')
                .to_string();
            say(&format!(
                "  ⚠ Memory provider '{name}' moved out of core and could not be installed automatically: \
                 {error}. Run `{}`.{}",
                install_command(name, profile),
                labs_notice(name).unwrap_or("")
            ));
            Outcome::Failed
        }
    }
}

/// Install the configured provider's catalog plugin for `home` when the provider is gone. Returns
/// the installed name, or `None` when nothing needed doing or the install could not happen.
#[allow(clippy::too_many_arguments)]
pub fn migrate_home(
    home: &Path,
    profile: Option<&str>,
    provider_present: bool,
    catalog_has: impl Fn(&str) -> bool,
    install: &mut dyn FnMut(&str) -> InstallResult,
    say: &mut dyn FnMut(&str),
    allow_lazy_installs: bool,
    now_secs: Option<u64>,
) -> Option<String> {
    let choice = plugin_choice(home);
    let name = pending_provider(
        &choice,
        profile,
        provider_present,
        catalog_has(&choice.selected),
        say,
    )?;
    let outcome = install_pending(
        home,
        &name,
        profile,
        provider_present,
        install,
        say,
        false,
        true,
        allow_lazy_installs,
        now_secs,
    );
    (outcome == Outcome::Present).then_some(name)
}

/// `hermes update` gate: installs plugin code only when the provider shipped in core, and without a
/// terminal only when the home allows lazy installs.
pub fn update_may_install(
    name: &str,
    profile: Option<&str>,
    allow_lazy_installs: bool,
    interactive: bool,
    say: &mut dyn FnMut(&str),
) -> bool {
    if !LEFT_CORE_PROVIDERS.contains(&name) {
        say(&format!(
            "  ⚠ Memory provider '{name}' is configured but not installed. It never shipped with Hermes, so \
             `hermes update` does not install it: run `{}`.",
            install_command(name, profile)
        ));
        return false;
    }
    if !interactive && !allow_lazy_installs {
        say(&format!(
            "  ⚠ Memory provider '{name}' moved out of core and is not installed. security.allow_lazy_installs \
             is off, so `hermes update` did not fetch it: run `{}`.{}",
            install_command(name, profile),
            labs_notice(name).unwrap_or("")
        ));
        return false;
    }
    true
}

/// One attempt per (home, provider) per process, mirroring the oracle's `_attempted` set.
#[derive(Debug, Default)]
pub struct StartupRecovery {
    attempted: BTreeSet<(String, String)>,
}

impl StartupRecovery {
    pub fn new() -> Self {
        Self::default()
    }

    fn stamp_key(home: &Path, name: &str) -> (String, String) {
        (format!("{}", home.display()), name.to_string())
    }

    /// Agent-start hook for a configured provider that resolved nowhere. Honours
    /// `security.allow_lazy_installs` because it installs code. Returns true when installed now or
    /// by another process meanwhile.
    #[allow(clippy::too_many_arguments)]
    pub fn recover_at_startup(
        &mut self,
        home: &Path,
        name: &str,
        profile: Option<&str>,
        provider_present: bool,
        catalog_has: bool,
        install: &mut dyn FnMut(&str) -> InstallResult,
        say: &mut dyn FnMut(&str),
        allow_lazy_installs: bool,
        now_secs: Option<u64>,
    ) -> bool {
        let key = Self::stamp_key(home, name);
        if self.attempted.contains(&key) {
            return false;
        }
        let choice = plugin_choice(home);
        if provider_present {
            return false;
        }
        if is_core_memory_provider(Some(&choice.selected))
            || choice.selected != name
            || choice.disabled.iter().any(|d| d == name)
        {
            return false;
        }
        if !allow_lazy_installs {
            say(&format!(
                "⚠ Memory provider '{name}' is not installed, so external memory is off for this session. \
                 security.allow_lazy_installs is off, so Hermes did not fetch it: run `{}`.{}",
                install_command(name, profile),
                labs_notice(name).unwrap_or("")
            ));
            return false;
        }
        let now = now_secs.unwrap_or_else(current_unix_secs);
        if failed_recently(home, name, now) {
            say(&failed_recently_line(name, profile));
            return false;
        }
        if !catalog_has {
            say(&format!(
                "  ⚠ Memory provider '{name}' is configured but not installed and not in the plugin catalog. \
                 Install it with `{}` or change memory.provider.",
                profile_command("plugins install <source>", profile)
            ));
            return false;
        }
        self.attempted.insert(key);
        let outcome = install_pending(
            home,
            name,
            profile,
            provider_present,
            install,
            say,
            true,
            true,
            allow_lazy_installs,
            Some(now),
        );
        outcome == Outcome::Present
    }
}
