//! Bounded native plugin manifest, discovery, transactional lifecycle, registration,
//! consent-gated activation, and hosted stdio runtime.
//!
//! Oracle sources: `hermes_cli/plugins_manifest.py` (`PluginManifest`, `parse_manifest_file`,
//! `manifest_version`), `hermes_cli/plugins_discovery.py` (`scan_directory`,
//! `resolve_manifest_winners`, `gate_manifest`), `hermes_cli/plugin_capabilities.py`
//! (`VALID_CAPABILITY_IDS`, `granted_capabilities`), `hermes_cli/plugins.py` (discovery/duplicate
//! precedence), `hermes_cli/plugin_validate.py` (admission checks),
//! `hermes_cli/plugins_transaction.py` / `plugins_cmd_install.py` (staged publication, backups),
//! `hermes_cli/plugin_host.py` / `plugin_host_wire.py` (child process and newline-delimited
//! JSON-RPC), and `hermes_cli/plugin_isolation_audit.py`.
//!
//! Manifest parsing and registration stay declarative: no plugin code is imported, no secret is
//! read, and no network connection is opened. The manifest subset is deliberately narrower than
//! upstream: unknown fields, unknown capabilities, non-`in_process` transports, inline secret
//! values, absolute/traversing entrypoints, and duplicate registry ids fail closed. The optional
//! [`PluginHost`] runtime spawns an explicitly configured child command, speaks newline-delimited
//! JSON-RPC 2.0 over stdin/stdout, allowlists the child environment, bounds every frame and call,
//! and kills/reaps the child on drop.

use crate::error::AppError;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::{Display, Formatter};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MAX_PLUGIN_MANIFEST_BYTES: usize = 64 * 1024;
/// Highest `plugin.yaml` schema version this candidate understands. A newer manifest is refused
/// rather than loaded with unknown-field semantics: this port fails closed where the oracle warns.
pub const SUPPORTED_MANIFEST_VERSION: u32 = 2;

const MAX_NAME_BYTES: usize = 64;
const MAX_VERSION_BYTES: usize = 32;
const MAX_DESCRIPTION_BYTES: usize = 2048;
const MAX_CAPABILITIES: usize = 16;
const MAX_SURFACE_ENTRIES: usize = 64;
const MAX_SURFACE_ID_BYTES: usize = 128;
const MAX_ENV_ENTRIES: usize = 32;
const MAX_ENV_NAME_BYTES: usize = 64;
const MAX_ENTRYPOINT_BYTES: usize = 256;
const MAX_ENTRYPOINT_DEPTH: usize = 4;
const MAX_PATH_COMPONENT_BYTES: usize = 128;
const MAX_SOURCE_ROOT_BYTES: usize = 4096;
const MAX_ERROR_CHARS: usize = 240;
const MAX_DISCOVERY_KEY_BYTES: usize = 160;
const MAX_DISCOVERY_DEPTH: usize = 2;
const MAX_PLUGIN_TREE_FILES: usize = 4096;
const MAX_PLUGIN_TREE_DEPTH: usize = 32;
const MAX_PLUGIN_TREE_BYTES: u64 = 64 * 1024 * 1024;

/// On-disk format version of the lifecycle state file and the transaction journal.
pub const PLUGIN_LIFECYCLE_FORMAT_VERSION: u32 = 1;
const PLUGIN_LIFECYCLE_DIR: &str = ".plugin-lifecycle";
const PLUGIN_LIFECYCLE_STATE_FILE: &str = "state.json";
const PLUGIN_LIFECYCLE_JOURNAL_FILE: &str = "journal.json";
const PLUGIN_LIFECYCLE_TRANSACTIONS_DIR: &str = "transactions";
const PLUGIN_LIFECYCLE_LOCK_DIR: &str = "lock";

pub const PLUGIN_PROTOCOL_VERSION: u64 = 1;
pub const MAX_PLUGIN_MESSAGE_BYTES: usize = 1024 * 1024;

const MAX_PLUGIN_MESSAGE_LIMIT: usize = 16 * 1024 * 1024;
const MIN_PLUGIN_MESSAGE_LIMIT: usize = 1024;
const MAX_HOST_ENV_ENTRIES: usize = 64;
const MAX_HOST_ARGS: usize = 64;
const MAX_HOST_ARG_BYTES: usize = 4096;
const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_STDERR_LINES: usize = 16;
const MAX_STDERR_LINE_BYTES: usize = 512;
const MAX_PLUGIN_TIMEOUT_MS: u64 = 120_000;
const PLUGIN_REAP_GRACE_MS: u64 = 500;
const PLUGIN_DROP_GRACE_MS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginErrorCode {
    TooLarge,
    Malformed,
    MissingField,
    UnknownField,
    InvalidName,
    InvalidVersion,
    UnsupportedManifestVersion,
    UnsupportedTransport,
    UnsupportedManifestFormat,
    UnknownCapability,
    DuplicateCapability,
    DuplicatePlugin,
    InvalidPath,
    PathEscape,
    InlineSecret,
    CapabilityDenied,
    InvalidValue,
}

impl PluginErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Malformed => "malformed",
            Self::MissingField => "missing_field",
            Self::UnknownField => "unknown_field",
            Self::InvalidName => "invalid_name",
            Self::InvalidVersion => "invalid_version",
            Self::UnsupportedManifestVersion => "unsupported_manifest_version",
            Self::UnsupportedTransport => "unsupported_transport",
            Self::UnsupportedManifestFormat => "unsupported_manifest_format",
            Self::UnknownCapability => "unknown_capability",
            Self::DuplicateCapability => "duplicate_capability",
            Self::DuplicatePlugin => "duplicate_plugin",
            Self::InvalidPath => "invalid_path",
            Self::PathEscape => "path_escape",
            Self::InlineSecret => "inline_secret",
            Self::CapabilityDenied => "capability_denied",
            Self::InvalidValue => "invalid_value",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginError {
    pub code: PluginErrorCode,
    pub detail: String,
}

impl PluginError {
    pub fn new(code: PluginErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: truncate_chars(&detail.into(), MAX_ERROR_CHARS),
        }
    }
}

impl Display for PluginError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for PluginError {}

impl From<PluginError> for AppError {
    fn from(error: PluginError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PluginCapability {
    ToolsOverride,
    LlmProviderOverride,
    LlmModelOverride,
    LlmAgentIdOverride,
    LlmProfileOverride,
    LlmTaskOverride,
    LlmSideQuestion,
    LlmSessionFork,
    ConversationCards,
    GatewayPlatformActions,
}

impl PluginCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolsOverride => "tools.override",
            Self::LlmProviderOverride => "llm.provider_override",
            Self::LlmModelOverride => "llm.model_override",
            Self::LlmAgentIdOverride => "llm.agent_id_override",
            Self::LlmProfileOverride => "llm.profile_override",
            Self::LlmTaskOverride => "llm.task_override",
            Self::LlmSideQuestion => "llm.side_question",
            Self::LlmSessionFork => "llm.session_fork",
            Self::ConversationCards => "conversation.cards",
            Self::GatewayPlatformActions => "gateway.platform_actions",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, PluginError> {
        match raw {
            "tools.override" => Ok(Self::ToolsOverride),
            "llm.provider_override" => Ok(Self::LlmProviderOverride),
            "llm.model_override" => Ok(Self::LlmModelOverride),
            "llm.agent_id_override" => Ok(Self::LlmAgentIdOverride),
            "llm.profile_override" => Ok(Self::LlmProfileOverride),
            "llm.task_override" => Ok(Self::LlmTaskOverride),
            "llm.side_question" => Ok(Self::LlmSideQuestion),
            "llm.session_fork" => Ok(Self::LlmSessionFork),
            "conversation.cards" => Ok(Self::ConversationCards),
            "gateway.platform_actions" => Ok(Self::GatewayPlatformActions),
            other => Err(PluginError::new(
                PluginErrorCode::UnknownCapability,
                format!("unknown plugin capability {other:?}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PluginKind {
    #[default]
    Standalone,
    Backend,
    Exclusive,
    Platform,
    ModelProvider,
}

impl PluginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Backend => "backend",
            Self::Exclusive => "exclusive",
            Self::Platform => "platform",
            Self::ModelProvider => "model-provider",
        }
    }

    fn parse(raw: &str) -> Result<Self, PluginError> {
        match raw {
            "standalone" => Ok(Self::Standalone),
            "backend" => Ok(Self::Backend),
            "exclusive" => Ok(Self::Exclusive),
            "platform" => Ok(Self::Platform),
            "model-provider" => Ok(Self::ModelProvider),
            other => Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                format!("unknown plugin kind {other:?}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginTransport {
    InProcess,
}

impl PluginTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
        }
    }

    fn parse(raw: &str) -> Result<Self, PluginError> {
        match raw {
            "in_process" => Ok(Self::InProcess),
            other => Err(PluginError::new(
                PluginErrorCode::UnsupportedTransport,
                format!("unsupported plugin transport {other:?}; only in_process is accepted"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginScope {
    Bundled,
    User,
    Project,
}

impl PluginScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// One `oauth:` entry of a plugin manifest (`hermes_cli/plugin_oauth.py`). Holds variable names,
/// never their values; Hermes signs in, stores and refreshes the grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClient {
    pub id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub scopes: Vec<String>,
    pub client_id_env: String,
    pub hosts: Vec<String>,
    pub client_secret_env: String,
    pub authorize_params: Vec<(String, String)>,
    pub scope_separator: String,
    pub redirect_port: u16,
    pub redirect_path: String,
    pub redirect_host: String,
}

impl OAuthClient {
    /// Hash of every non-default field: a stored grant is used only with the entry it was made
    /// for, and an entry that declares none of the later fields keeps its old fingerprint.
    pub fn fingerprint(&self) -> String {
        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
        fields.insert("id".to_owned(), json!(self.id));
        fields.insert("authorize_url".to_owned(), json!(self.authorize_url));
        fields.insert("token_url".to_owned(), json!(self.token_url));
        fields.insert("scopes".to_owned(), json!(self.scopes));
        fields.insert("client_id_env".to_owned(), json!(self.client_id_env));
        fields.insert("hosts".to_owned(), json!(self.hosts));
        fields.insert(
            "client_secret_env".to_owned(),
            json!(self.client_secret_env),
        );
        fields.insert(
            "authorize_params".to_owned(),
            Value::Array(
                self.authorize_params
                    .iter()
                    .map(|(key, value)| json!([key, value]))
                    .collect(),
            ),
        );
        if self.scope_separator != " " {
            fields.insert("scope_separator".to_owned(), json!(self.scope_separator));
        }
        if self.redirect_port != 0 {
            fields.insert("redirect_port".to_owned(), json!(self.redirect_port));
        }
        if self.redirect_path != "/callback" {
            fields.insert("redirect_path".to_owned(), json!(self.redirect_path));
        }
        if self.redirect_host != "127.0.0.1" {
            fields.insert("redirect_host".to_owned(), json!(self.redirect_host));
        }
        let compact = python_json_dumps(&Value::Object(fields.into_iter().collect()));
        let digest = Sha256::digest(compact.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// IdP hosts of the authorize and token endpoints, de-duplicated in declaration order.
    pub fn idp_hosts(&self) -> String {
        let mut hosts: Vec<String> = Vec::new();
        for url in [&self.authorize_url, &self.token_url] {
            if let Some(host) = oauth_url_host(url) {
                if !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
        }
        hosts.join(", ")
    }
}

fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_json_string(text),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(python_json_dumps)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            format!(
                "{{{}}}",
                sorted
                    .iter()
                    .map(|(key, value)| format!(
                        "{}: {}",
                        python_json_string(key),
                        python_json_dumps(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

fn python_repr(text: &str) -> String {
    let quote = if !text.contains('\'') || text.contains('"') {
        '\''
    } else {
        '"'
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            ch if (ch as u32) < 0x20 || (ch as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", ch as u32));
            }
            ch if (ch as u32) > 0x7e => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push(quote);
    out
}

fn python_repr_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(flag) => (if *flag { "True" } else { "False" }).to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_repr(text),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(python_repr_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            format!(
                "{{{}}}",
                sorted
                    .iter()
                    .map(|(key, value)| format!(
                        "{}: {}",
                        python_repr(key),
                        python_repr_value(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

fn python_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch if (ch as u32) < 0x7f => out.push(ch),
            ch if (ch as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => {
                let code = ch as u32 - 0x10000;
                out.push_str(&format!(
                    "\\u{:04x}\\u{:04x}",
                    0xd800 + (code >> 10),
                    0xdc00 + (code & 0x3ff)
                ));
            }
        }
    }
    out.push('"');
    out
}

fn oauth_url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        &rest[..end]
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host)
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Registered domain, roughly (`plugin_oauth._parent`): `vendor.co.uk` keeps three labels.
fn oauth_parent(host: &str) -> String {
    let labels: Vec<&str> = host.split('.').collect();
    let keep = if labels.len() > 2
        && labels[labels.len() - 1].len() == 2
        && labels[labels.len() - 2].len() <= 3
    {
        3
    } else {
        2
    };
    let start = labels.len().saturating_sub(keep);
    labels[start..].join(".")
}

fn collect_all_python_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
    depth: usize,
) {
    if depth > 32 || out.len() >= MAX_PLUGIN_TREE_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            dirs.push(path);
        } else if file_type.is_file() && path.extension().and_then(OsStr::to_str) == Some("py") {
            files.push(path);
        }
    }
    dirs.sort();
    files.sort();
    for file in files {
        if let Ok(relative) = file.strip_prefix(root) {
            out.push((relative.to_string_lossy().into_owned(), file));
        }
    }
    for child in dirs {
        collect_all_python_files(root, &child, out, depth + 1);
    }
}

/// Validate one URL field of an `oauth:` entry. Returns the host on success and the exact
/// oracle problem strings otherwise.
fn oauth_url_problems(where_: &str, url: &Value) -> (Option<String>, Vec<String>) {
    let Some(raw) = url.as_str() else {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    };
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    };
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    }
    if let Some((_, fragment)) = rest.split_once('#') {
        if !fragment.is_empty() {
            return (
                None,
                vec![format!(
                    "{where_}: must be an absolute URL without user info or fragment"
                )],
            );
        }
    }
    let without_fragment = rest.split('#').next().unwrap_or("");
    let authority = without_fragment.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end) = after_bracket.find(']') else {
            return (
                None,
                vec![format!(
                    "{where_}: must be an absolute URL without user info or fragment"
                )],
            );
        };
        let host = &after_bracket[..end];
        let suffix = &after_bracket[end + 1..];
        let port = match suffix.strip_prefix(':') {
            Some(port) => Some(port),
            None if suffix.is_empty() => None,
            None => {
                return (
                    None,
                    vec![format!(
                        "{where_}: must be an absolute URL without user info or fragment"
                    )],
                );
            }
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            Some(_) => {
                return (
                    None,
                    vec![format!(
                        "{where_}: must be an absolute URL without user info or fragment"
                    )],
                );
            }
            None => (authority, None),
        }
    };
    if host.is_empty() || host.contains('\\') || host.contains('@') {
        return (
            None,
            vec![format!(
                "{where_}: must be an absolute URL without user info or fragment"
            )],
        );
    }
    if let Some(port) = port {
        if !port.is_empty()
            && (!port.bytes().all(|byte| byte.is_ascii_digit()) || port.parse::<u16>().is_err())
        {
            return (
                None,
                vec![format!(
                    "{where_}: must be an absolute URL without user info or fragment"
                )],
            );
        }
    }
    let lowered = scheme.to_ascii_lowercase();
    if lowered != "https" {
        return (None, vec![format!("{where_}: must use https")]);
    }
    (Some(host.to_ascii_lowercase()), Vec::new())
}

fn oauth_env_re(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn oauth_id_re(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn oauth_host_re(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let Some((last, rest)) = labels.split_last() else {
        return false;
    };
    if last.is_empty()
        || !last.as_bytes()[0].is_ascii_lowercase()
        || !last
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        || last.ends_with('-')
        || rest.iter().any(|label| {
            label.is_empty()
                || !label
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
                || label.starts_with('-')
                || label.ends_with('-')
        })
    {
        return false;
    }
    true
}

fn oauth_redirect_path_re(path: &str) -> bool {
    if !path.starts_with('/') || path.contains("//") {
        return false;
    }
    if !path
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '~' | '/' | '-'))
    {
        return false;
    }
    !path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

fn oauth_hermes_owned_env(name: &str) -> bool {
    if crate::provider::catalog::entries().iter().any(|entry| {
        entry
            .api_key_env_vars
            .iter()
            .any(|var| var.as_str() == name)
            || entry.base_url_env_var.as_str() == name
    }) {
        return true;
    }
    // Core-owned platform / gateway / Hermes variables (`OPTIONAL_ENV_VARS`,
    // `_EXTRA_ENV_KEYS`, setup-hidden env). Provider credentials above come from the catalog.
    name.starts_with("HERMES_")
        || matches!(
            name,
            "OPENAI_API_KEY"
                | "ANTHROPIC_API_KEY"
                | "GOOGLE_API_KEY"
                | "GEMINI_API_KEY"
                | "OPENROUTER_API_KEY"
                | "DEEPSEEK_API_KEY"
                | "MISTRAL_API_KEY"
                | "XAI_API_KEY"
                | "GROQ_API_KEY"
                | "TOGETHER_API_KEY"
                | "FIREWORKS_API_KEY"
                | "PERPLEXITY_API_KEY"
                | "COHERE_API_KEY"
                | "TELEGRAM_BOT_TOKEN"
                | "TELEGRAM_ALLOWED_USERS"
                | "TELEGRAM_HOME_CHANNEL"
                | "DISCORD_BOT_TOKEN"
                | "DISCORD_ALLOWED_USERS"
                | "DISCORD_HOME_CHANNEL"
                | "SLACK_BOT_TOKEN"
                | "SLACK_APP_TOKEN"
                | "SLACK_ALLOWED_USERS"
                | "SLACK_HOME_CHANNEL"
                | "WHATSAPP_ENABLED"
                | "SIGNAL_ACCOUNT"
                | "MATRIX_HOMESERVER"
                | "MATRIX_ACCESS_TOKEN"
                | "GATEWAY_ALLOW_ALL_USERS"
        )
}

/// `parse_oauth_clients` from `hermes_cli/plugin_oauth.py`: the well-formed clients and one
/// problem string per defect in the manifest's `oauth:` block.
pub fn parse_oauth_clients(manifest: &Value) -> (Vec<OAuthClient>, Vec<String>) {
    let raw = manifest.get("oauth");
    let raw = match raw {
        None | Some(Value::Null) => return (Vec::new(), Vec::new()),
        Some(Value::Array(items)) if items.is_empty() => return (Vec::new(), Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return (
                Vec::new(),
                vec!["oauth: must be a list of client entries".to_owned()],
            );
        }
    };
    let mut clients: Vec<OAuthClient> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for (index, entry) in raw.iter().enumerate() {
        let where_ = format!("oauth[{index}]");
        let Value::Object(entry) = entry else {
            problems.push(format!("{where_}: must be a mapping"));
            continue;
        };
        let mut entry_problems: Vec<String> = Vec::new();
        let id = entry.get("id");
        match id {
            Some(Value::String(id)) if oauth_id_re(id) => {}
            other => entry_problems.push(format!(
                "{where_}.id: {} must be lowercase letters, digits and dashes",
                match other {
                    Some(Value::Null) | None => "None".to_owned(),
                    Some(Value::String(text)) => format!("'{text}'"),
                    Some(value) => value.to_string(),
                }
            )),
        }
        for field in ["authorize_url", "token_url"] {
            let value = entry.get(field).cloned().unwrap_or(Value::Null);
            let (_, mut field_problems) = oauth_url_problems(&format!("{where_}.{field}"), &value);
            entry_problems.append(&mut field_problems);
        }
        let scopes = entry.get("scopes");
        let scopes_valid = matches!(scopes, Some(Value::Array(items))
        if !items.is_empty()
            && items.iter().all(|item| {
                item.as_str().is_some_and(|scope| !scope.trim().is_empty())
            }));
        if !scopes_valid {
            entry_problems.push(format!(
                "{where_}.scopes: must be a non-empty list of scope strings"
            ));
        }
        for (field, required) in [("client_id_env", true), ("client_secret_env", false)] {
            let name = entry.get(field);
            let name_str = name.and_then(Value::as_str);
            let truthy = match name {
                Some(Value::String(text)) => !text.is_empty(),
                Some(Value::Null) | None => false,
                Some(Value::Bool(value)) => *value,
                Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
                Some(Value::Array(items)) => !items.is_empty(),
                Some(Value::Object(map)) => !map.is_empty(),
            };
            if (required || truthy) && !name_str.is_some_and(oauth_env_re) {
                entry_problems.push(format!(
                    "{where_}.{field}: {} must be an UPPER_SNAKE environment variable name",
                    match name {
                        Some(Value::String(text)) => format!("'{text}'"),
                        Some(Value::Null) | None => "None".to_owned(),
                        Some(value) => value.to_string(),
                    }
                ));
            } else if truthy && name_str.is_some_and(oauth_hermes_owned_env) {
                entry_problems.push(format!(
                    "{where_}.{field}: {} is a variable Hermes uses itself; declare the plugin's own",
                    name_str.unwrap_or("")
                ));
            }
        }
        let hosts_valid = matches!(
            entry.get("hosts"),
            Some(Value::Array(items))
                if !items.is_empty()
                    && items.iter().all(|item| {
                        item.as_str().is_some_and(oauth_host_re)
                    })
        );
        if !hosts_valid {
            entry_problems.push(format!(
                "{where_}.hosts: must list lowercase DNS host names (no scheme, port, path or IP address)"
            ));
        }
        let raw_params = entry.get("authorize_params");
        let params_truthy = match raw_params {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::Object(map)) => !map.is_empty(),
        };
        if params_truthy {
            let valid = matches!(raw_params, Some(Value::Object(map))
                if map.values().all(Value::is_string));
            if !valid {
                entry_problems.push(format!(
                    "{where_}.authorize_params: must map strings to strings"
                ));
            }
        }
        let scope_separator = entry
            .get("scope_separator")
            .cloned()
            .unwrap_or_else(|| Value::String(" ".to_owned()));
        if !matches!(scope_separator.as_str(), Some(" " | ",")) {
            entry_problems.push(format!(
                "{where_}.scope_separator: must be a space or a comma"
            ));
        }
        let port_valid = match entry.get("redirect_port") {
            None => true,
            Some(Value::Number(number)) => number
                .as_u64()
                .is_some_and(|port| port == 0 || (1024..=65535).contains(&port)),
            Some(_) => false,
        };
        if !port_valid {
            entry_problems.push(format!(
                "{where_}.redirect_port: must be a port number from 1024 to 65535"
            ));
        }
        let redirect_path = entry
            .get("redirect_path")
            .cloned()
            .unwrap_or_else(|| Value::String("/callback".to_owned()));
        if !redirect_path.as_str().is_some_and(oauth_redirect_path_re) {
            entry_problems.push(format!(
                "{where_}.redirect_path: must be a URL path starting with / (letters, digits, ._~-/; no // or . / .. segments)"
            ));
        }
        let redirect_host = entry
            .get("redirect_host")
            .cloned()
            .unwrap_or_else(|| Value::String("127.0.0.1".to_owned()));
        if !matches!(redirect_host.as_str(), Some("127.0.0.1" | "localhost")) {
            entry_problems.push(format!(
                "{where_}.redirect_host: must be 127.0.0.1 or localhost"
            ));
        }
        if entry_problems.is_empty()
            && clients
                .iter()
                .any(|client| Some(client.id.as_str()) == id.and_then(Value::as_str))
        {
            let id_text = id.and_then(Value::as_str).unwrap_or_default();
            entry_problems.push(format!("{where_}.id: '{id_text}' is declared twice"));
        }
        problems.extend(entry_problems.iter().cloned());
        if !entry_problems.is_empty() {
            continue;
        }
        let string_list = |field: &str| -> Vec<String> {
            entry
                .get(field)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut authorize_params: Vec<(String, String)> = entry
            .get("authorize_params")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        authorize_params.sort();
        clients.push(OAuthClient {
            id: id.and_then(Value::as_str).unwrap_or_default().to_owned(),
            authorize_url: entry
                .get("authorize_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            token_url: entry
                .get("token_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            scopes: string_list("scopes"),
            client_id_env: entry
                .get("client_id_env")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            hosts: string_list("hosts"),
            client_secret_env: entry
                .get("client_secret_env")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            authorize_params,
            scope_separator: scope_separator.as_str().unwrap_or(" ").to_owned(),
            redirect_port: entry
                .get("redirect_port")
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok())
                .unwrap_or(0),
            redirect_path: redirect_path.as_str().unwrap_or("/callback").to_owned(),
            redirect_host: redirect_host.as_str().unwrap_or("127.0.0.1").to_owned(),
        });
    }
    (clients, problems)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    /// Schema version of the manifest file itself (`1` when absent). Newer files are refused.
    pub manifest_version: u32,
    pub description: String,
    pub kind: PluginKind,
    pub transport: PluginTransport,
    pub entrypoint: String,
    pub capabilities: Vec<PluginCapability>,
    pub provides_tools: Vec<String>,
    pub provides_hooks: Vec<String>,
    pub requires_env: Vec<String>,
    /// Optional environment variables the plugin reads when present (`optional_env`).
    pub optional_env: Vec<String>,
    /// Provider ids whose sign-in Hermes attaches for this plugin (`requires_auth`).
    pub requires_auth: Vec<String>,
    pub provides_browser_providers: Vec<String>,
    pub provides_web_providers: Vec<String>,
    /// Gateway platforms this plugin declares (`platform` / adapters).
    pub platforms: Vec<String>,
    /// Locale language ids declared under `provides_locales` (canonicalized, deduplicated).
    pub provides_locales: Vec<String>,
    /// Optional pack metadata from `provides_locales` mapping entries.
    pub locale_metadata: BTreeMap<String, LocaleMetadata>,
    /// Well-formed `oauth:` clients declared by the plugin.
    pub oauth: Vec<OAuthClient>,
    /// One problem string per defect in `oauth:`; a client operation fails loud when non-empty.
    pub oauth_problems: Vec<String>,
}

impl PluginManifest {
    /// The declared OAuth clients, or the combined oracle error when the `oauth:` block had
    /// any defect. Mirrors `plugin_oauth._declared_clients` (directory name in the message).
    pub fn declared_oauth_clients(
        &self,
        plugin_dir: &Path,
    ) -> Result<Vec<OAuthClient>, PluginError> {
        if !self.oauth_problems.is_empty() {
            let dir_name = plugin_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                format!(
                    "Plugin '{dir_name}' has an invalid oauth: block in plugin.yaml: {}",
                    self.oauth_problems.join("; ")
                ),
            ));
        }
        Ok(self.oauth.clone())
    }

    /// One line naming each OAuth sign-in and the command that adds it; empty when the plugin
    /// declares no client. Mirrors `plugin_oauth.oauth_notice`.
    pub fn oauth_notice(&self) -> String {
        self.oauth
            .iter()
            .map(|client| {
                format!(
                    "Signs in to {} at {} for {} with `hermes auth add {}:{}` (Hermes stores and refreshes the token; the plugin never receives it)",
                    client.id,
                    client.idp_hosts(),
                    client.hosts.join(", "),
                    self.name,
                    client.id
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// One line per declared client for the re-pin consent delta
    /// (`plugin_oauth.oauth_surface`).
    pub fn oauth_surface(&self) -> BTreeSet<String> {
        self.oauth
            .iter()
            .map(|client| {
                format!(
                    "{} ({} -> {}; {})",
                    client.id,
                    client.idp_hosts(),
                    client.hosts.join(", "),
                    client.scopes.join(" ")
                )
            })
            .collect()
    }

    /// Catalog admission on top of the `oauth:` shape (`plugin_oauth.oauth_admission_problems`):
    /// client variables must be declared, ids must not shadow a Hermes sign-in provider, and a
    /// plugin named `custom` cannot declare OAuth clients.
    pub fn oauth_admission_problems(&self, plugin_dir: &Path) -> Vec<String> {
        let mut problems = self.oauth_problems.clone();
        for client in &self.oauth {
            if crate::provider::plugin::CORE_SIGN_IN_PROVIDERS.contains(&client.id.as_str()) {
                problems.push(format!(
                    "oauth id {} is a Hermes sign-in provider; pick another id",
                    python_repr(&client.id)
                ));
            }
            for name in [&client.client_id_env, &client.client_secret_env] {
                if !name.is_empty()
                    && !self
                        .requires_env
                        .iter()
                        .chain(self.optional_env.iter())
                        .any(|env| env == name)
                {
                    problems.push(format!(
                        "oauth {}: {name} must be declared under requires_env or optional_env",
                        python_repr(&client.id)
                    ));
                }
            }
        }
        if !self.oauth.is_empty()
            && plugin_dir.file_name().and_then(|name| name.to_str()) == Some("custom")
        {
            problems.push(
                "a plugin named 'custom' cannot declare oauth: `hermes auth add custom:<name>` is a custom provider"
                    .to_owned(),
            );
        }
        problems
    }

    /// Reviewer warnings (`plugin_oauth.oauth_admission_warnings`): a host sharing no registered
    /// domain with the IdP, and plugin sources naming a declared token URL.
    pub fn oauth_admission_warnings(&self, plugin_dir: &Path) -> Vec<String> {
        let mut warnings = Vec::new();
        for client in &self.oauth {
            let idp_parents: BTreeSet<String> = [&client.authorize_url, &client.token_url]
                .into_iter()
                .filter_map(|url| oauth_url_host(url))
                .map(|host| oauth_parent(&host))
                .collect();
            for host in &client.hosts {
                if !idp_parents.contains(&oauth_parent(host)) {
                    warnings.push(format!(
                        "oauth {}: host {host} shares no domain with {}; check the provider owns it",
                        python_repr(&client.id),
                        client.idp_hosts()
                    ));
                }
            }
        }
        let urls: BTreeSet<&str> = self
            .oauth
            .iter()
            .map(|client| client.token_url.as_str())
            .collect();
        if urls.is_empty() {
            return warnings;
        }
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        collect_all_python_files(plugin_dir, plugin_dir, &mut files, 0);
        for (relative, path) in files {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let text =
                String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
            for url in &urls {
                if text.contains(url) {
                    warnings.push(format!(
                        "oauth: {relative} names the token URL {url}; Hermes refreshes the grant, so the plugin should not call it"
                    ));
                }
            }
        }
        warnings
    }

    /// Revalidate a manifest at the registration seam so callers cannot bypass parsing.
    pub fn validate(&self) -> Result<(), PluginError> {
        validate_name(&self.name)?;
        validate_version(&self.version)?;
        validate_manifest_version(self.manifest_version)?;
        validate_description(&self.description)?;
        if self.transport != PluginTransport::InProcess {
            return Err(PluginError::new(
                PluginErrorCode::UnsupportedTransport,
                "only in_process plugin transport is supported",
            ));
        }
        validate_entrypoint(&self.entrypoint)?;
        if self.capabilities.len() > MAX_CAPABILITIES {
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                "capability list exceeds the bounded limit",
            ));
        }
        let mut seen = BTreeSet::new();
        for capability in &self.capabilities {
            if !seen.insert(*capability) {
                return Err(PluginError::new(
                    PluginErrorCode::DuplicateCapability,
                    format!("capability {:?} is declared twice", capability.as_str()),
                ));
            }
        }
        validate_surfaces(&self.provides_tools, "provides_tools")?;
        validate_surfaces(&self.provides_hooks, "provides_hooks")?;
        validate_surfaces(&self.requires_auth, "requires_auth")?;
        validate_surfaces(
            &self.provides_browser_providers,
            "provides_browser_providers",
        )?;
        validate_surfaces(&self.provides_web_providers, "provides_web_providers")?;
        validate_surfaces(&self.platforms, "platforms")?;
        if self.requires_env.len() > MAX_ENV_ENTRIES {
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                "requires_env exceeds the bounded limit",
            ));
        }
        let mut seen = BTreeSet::new();
        for name in &self.requires_env {
            validate_env_name(name)?;
            if !seen.insert(name.as_str()) {
                return Err(PluginError::new(
                    PluginErrorCode::InvalidValue,
                    format!("requires_env contains a duplicate name {name:?}"),
                ));
            }
        }
        if self.optional_env.len() > MAX_ENV_ENTRIES {
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                "optional_env exceeds the bounded limit",
            ));
        }
        let mut seen = BTreeSet::new();
        for name in &self.optional_env {
            validate_env_name(name)?;
            if !seen.insert(name.as_str()) {
                return Err(PluginError::new(
                    PluginErrorCode::InvalidValue,
                    format!("optional_env contains a duplicate name {name:?}"),
                ));
            }
        }
        Ok(())
    }
}

/// One tool definition contributed by a hosted plugin.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredPlugin {
    /// Registry key. Direct registration uses the manifest name; directory discovery uses the
    /// path-derived key (`name` or `category/name`) that `plugins.enabled`/`plugins.disabled` name.
    pub key: String,
    pub scope: PluginScope,
    pub source_root: PathBuf,
    pub manifest: PluginManifest,
    hosted_tools: Vec<PluginToolDefinition>,
}

impl RegisteredPlugin {
    /// Tools exposed by a `tools/list` handshake. `tools list` reads this field; dispatch does not.
    pub fn hosted_tools(&self) -> &[PluginToolDefinition] {
        &self.hosted_tools
    }

    /// Record hosted tool definitions after validating them against the immutable manifest.
    pub fn set_hosted_tools(
        &mut self,
        tools: Vec<PluginToolDefinition>,
    ) -> Result<(), PluginError> {
        if !self
            .manifest
            .capabilities
            .contains(&PluginCapability::ToolsOverride)
        {
            return Err(PluginError::new(
                PluginErrorCode::CapabilityDenied,
                format!(
                    "plugin {:?} does not declare the {:?} capability",
                    self.manifest.name,
                    PluginCapability::ToolsOverride.as_str()
                ),
            ));
        }
        let declared: BTreeSet<String> = self.manifest.provides_tools.iter().cloned().collect();
        for tool in &tools {
            validate_tool_definition(tool, &declared)
                .map_err(|detail| PluginError::new(PluginErrorCode::InvalidValue, detail))?;
        }
        self.hosted_tools = tools;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    plugins: BTreeMap<String, RegisteredPlugin>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        scope: PluginScope,
        source_root: &Path,
        manifest: PluginManifest,
    ) -> Result<(), PluginError> {
        let key = manifest.name.clone();
        self.insert(key, scope, source_root, manifest)
    }

    /// Register one winning discovery result under its path-derived key.
    pub fn register_discovered(
        &mut self,
        discovered: &DiscoveredPlugin,
    ) -> Result<(), PluginError> {
        self.insert(
            discovered.key.clone(),
            discovered.scope,
            &discovered.source_root,
            discovered.manifest.clone(),
        )
    }

    fn insert(
        &mut self,
        key: String,
        scope: PluginScope,
        source_root: &Path,
        manifest: PluginManifest,
    ) -> Result<(), PluginError> {
        validate_registry_key(&key)?;
        manifest.validate()?;
        validate_source_root(source_root)?;
        ensure_within(source_root, &manifest.entrypoint)?;
        if self.plugins.contains_key(&key) {
            return Err(PluginError::new(
                PluginErrorCode::DuplicatePlugin,
                format!("plugin {key:?} is already registered"),
            ));
        }
        self.plugins.insert(
            key.clone(),
            RegisteredPlugin {
                key,
                scope,
                source_root: source_root.to_path_buf(),
                manifest,
                hosted_tools: Vec::new(),
            },
        );
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredPlugin> {
        self.plugins.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut RegisteredPlugin> {
        self.plugins.get_mut(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.plugins.keys().map(String::as_str)
    }

    /// Every hosted tool definition, paired with the plugin that contributed it.
    pub fn hosted_tools(&self) -> impl Iterator<Item = (&str, &PluginToolDefinition)> {
        self.plugins.iter().flat_map(|(name, plugin)| {
            plugin
                .hosted_tools
                .iter()
                .map(move |tool| (name.as_str(), tool))
        })
    }

    /// Declarative only: no plugin import, host spawn, or capability grant write is performed.
    pub fn activation_plan(&self, policy: &PluginActivationPolicy) -> Vec<PlannedPlugin> {
        self.plugins
            .iter()
            .map(|(key, registered)| {
                let manifest = &registered.manifest;
                let granted = policy.grants.get(key);
                let pending_capabilities: Vec<PluginCapability> = manifest
                    .capabilities
                    .iter()
                    .copied()
                    .filter(|capability| match granted {
                        Some(granted) => !granted.contains(capability),
                        None => true,
                    })
                    .collect();
                let state = if !policy.is_enabled(key) {
                    PluginActivationState::Disabled
                } else if pending_capabilities.is_empty() {
                    PluginActivationState::Active
                } else {
                    PluginActivationState::Denied
                };
                PlannedPlugin {
                    key: key.clone(),
                    name: manifest.name.clone(),
                    version: manifest.version.clone(),
                    transport: manifest.transport,
                    capabilities: manifest.capabilities.clone(),
                    pending_capabilities,
                    state,
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct PluginActivationPolicy {
    enabled: BTreeSet<String>,
    grants: BTreeMap<String, BTreeSet<PluginCapability>>,
}

impl PluginActivationPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enable(&mut self, name: impl Into<String>) {
        self.enabled.insert(name.into());
    }

    pub fn grant(&mut self, name: impl Into<String>, capability: PluginCapability) {
        self.grants
            .entry(name.into())
            .or_default()
            .insert(capability);
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled.contains(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginActivationState {
    Active,
    Disabled,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPlugin {
    /// Registry key the activation policy names (`category/name` for directory-discovered plugins).
    pub key: String,
    pub name: String,
    pub version: String,
    pub transport: PluginTransport,
    pub capabilities: Vec<PluginCapability>,
    pub pending_capabilities: Vec<PluginCapability>,
    pub state: PluginActivationState,
}

// ── Directory discovery (oracle: `plugins_discovery.py`) ─────────────────────────────────────

/// One directory a discovery sweep scans. Roots are processed in the given order; a later root
/// wins a key collision (`project` > `user` > `bundled`), matching the oracle's precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDiscoveryRoot {
    pub scope: PluginScope,
    pub root: PathBuf,
}

impl PluginDiscoveryRoot {
    pub fn new(scope: PluginScope, root: impl Into<PathBuf>) -> Self {
        Self {
            scope,
            root: root.into(),
        }
    }
}

/// One manifest that won its path-derived registry key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub key: String,
    pub scope: PluginScope,
    pub source_root: PathBuf,
    pub manifest: PluginManifest,
}

/// One plugin directory refused while scanning; the rest of the sweep still loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDiscoveryRejection {
    pub scope: PluginScope,
    pub path: PathBuf,
    pub key: Option<String>,
    pub error: PluginError,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginDiscoveryReport {
    /// Winners in ascending registry-key order, independent of directory iteration order.
    pub plugins: Vec<DiscoveredPlugin>,
    /// Refusals in `(path, error)` order.
    pub rejected: Vec<PluginDiscoveryRejection>,
}

impl PluginDiscoveryReport {
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.plugins.iter().map(|plugin| plugin.key.as_str())
    }
}

/// Scan every root for `plugin.yaml`/`plugin.yml` manifests: flat `<root>/<name>/plugin.yaml`
/// (key `name`) or one category level `<root>/<category>/<name>/plugin.yaml` (key
/// `category/name`). Portable `plugin.json` packages are refused explicitly instead of being
/// misparsed as YAML. A refusal is per plugin and never aborts the sweep. Winners are sorted by
/// registry key, so listing order never depends on filesystem iteration order.
pub fn discover_plugins(roots: &[PluginDiscoveryRoot]) -> PluginDiscoveryReport {
    let mut scanned: Vec<DiscoveredPlugin> = Vec::new();
    let mut rejected: Vec<PluginDiscoveryRejection> = Vec::new();
    for root in roots {
        scan_discovery_root(root, &mut scanned, &mut rejected);
    }

    // Record bundled identities before overrides are applied so an impostor directory is caught
    // even when a legitimate override of the same key won earlier in the sweep.
    let mut bundled_dirs: BTreeMap<String, String> = BTreeMap::new();
    for candidate in &scanned {
        if candidate.scope == PluginScope::Bundled {
            if let Some(directory) = directory_name(&candidate.source_root) {
                bundled_dirs
                    .entry(candidate.manifest.name.clone())
                    .or_insert(directory);
            }
        }
    }

    let mut winners: BTreeMap<String, DiscoveredPlugin> = BTreeMap::new();
    for candidate in scanned {
        if candidate.scope != PluginScope::Bundled {
            if let (Some(bundled_dir), Some(own_dir)) = (
                bundled_dirs.get(&candidate.manifest.name),
                directory_name(&candidate.source_root),
            ) {
                if own_dir != *bundled_dir {
                    rejected.push(PluginDiscoveryRejection {
                        scope: candidate.scope,
                        path: candidate.source_root.clone(),
                        key: Some(candidate.key.clone()),
                        error: PluginError::new(
                            PluginErrorCode::DuplicatePlugin,
                            format!(
                                "manifest name {:?} claims the bundled plugin's key from a \
                                 differently named directory ({own_dir:?}); rename the directory \
                                 to {bundled_dir:?} to override it",
                                candidate.manifest.name
                            ),
                        ),
                    });
                    continue;
                }
            }
        }
        winners.insert(candidate.key.clone(), candidate);
    }

    rejected.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.error.code.as_str().cmp(right.error.code.as_str()))
            .then_with(|| left.error.detail.cmp(&right.error.detail))
    });
    PluginDiscoveryReport {
        plugins: winners.into_values().collect(),
        rejected,
    }
}

fn scan_discovery_root(
    root: &PluginDiscoveryRoot,
    scanned: &mut Vec<DiscoveredPlugin>,
    rejected: &mut Vec<PluginDiscoveryRejection>,
) {
    let Ok(entries) = fs::read_dir(&root.root) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for child in children {
        let Some(name) = directory_name(&child) else {
            continue;
        };
        if is_skipped_plugin_dir(&name) || !child.is_dir() {
            continue;
        }
        scan_plugin_directory(&child, &name, None, root.scope, 1, scanned, rejected);
    }
}

fn scan_plugin_directory(
    directory: &Path,
    name: &str,
    parent_key: Option<&str>,
    scope: PluginScope,
    depth: usize,
    scanned: &mut Vec<DiscoveredPlugin>,
    rejected: &mut Vec<PluginDiscoveryRejection>,
) {
    let key = match parent_key {
        Some(parent) => format!("{parent}/{name}"),
        None => name.to_owned(),
    };
    if let Err(error) = validate_registry_key(&key) {
        rejected.push(PluginDiscoveryRejection {
            scope,
            path: directory.to_path_buf(),
            key: Some(key),
            error,
        });
        return;
    }
    if let Some(manifest_file) = find_manifest_file(directory) {
        match read_manifest_bounded(&manifest_file) {
            Ok(manifest) => scanned.push(DiscoveredPlugin {
                key,
                scope,
                source_root: directory.to_path_buf(),
                manifest,
            }),
            Err(error) => rejected.push(PluginDiscoveryRejection {
                scope,
                path: manifest_file,
                key: Some(key),
                error,
            }),
        }
        return;
    }
    if path_exists(&directory.join("plugin.json")) {
        rejected.push(PluginDiscoveryRejection {
            scope,
            path: directory.to_path_buf(),
            key: Some(key),
            error: PluginError::new(
                PluginErrorCode::UnsupportedManifestFormat,
                "plugin.json packages are not supported; ship a plugin.yaml manifest",
            ),
        });
        return;
    }
    if depth >= MAX_DISCOVERY_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for child in children {
        let Some(child_name) = directory_name(&child) else {
            continue;
        };
        if is_skipped_plugin_dir(&child_name) || !child.is_dir() {
            continue;
        }
        scan_plugin_directory(
            &child,
            &child_name,
            Some(&key),
            scope,
            depth + 1,
            scanned,
            rejected,
        );
    }
}

fn directory_name(path: &Path) -> Option<String> {
    path.file_name().and_then(OsStr::to_str).map(str::to_owned)
}

fn is_skipped_plugin_dir(name: &str) -> bool {
    name.is_empty() || name.starts_with('.') || name.starts_with("__")
}

fn find_manifest_file(directory: &Path) -> Option<PathBuf> {
    ["plugin.yaml", "plugin.yml"]
        .into_iter()
        .map(|name| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// Read one manifest through the same size gate `parse_manifest` enforces, so a multi-gigabyte
/// file is refused before it is loaded.
fn read_manifest_bounded(path: &Path) -> Result<PluginManifest, PluginError> {
    let metadata = fs::metadata(path).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Malformed,
            format!("cannot read manifest: {error}"),
        )
    })?;
    if metadata.len() > MAX_PLUGIN_MANIFEST_BYTES as u64 {
        return Err(PluginError::new(
            PluginErrorCode::TooLarge,
            format!("manifest exceeds {MAX_PLUGIN_MANIFEST_BYTES} bytes"),
        ));
    }
    let text = fs::read_to_string(path).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Malformed,
            format!("manifest is not readable UTF-8: {error}"),
        )
    })?;
    if text.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::TooLarge,
            format!("manifest exceeds {MAX_PLUGIN_MANIFEST_BYTES} bytes"),
        ));
    }
    parse_manifest(&text)
}

fn validate_registry_key(key: &str) -> Result<(), PluginError> {
    let segments: Vec<&str> = key.split('/').collect();
    let valid = !key.is_empty()
        && key.len() <= MAX_DISCOVERY_KEY_BYTES
        && segments.len() <= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment.len() <= MAX_NAME_BYTES
                && *segment != "."
                && *segment != ".."
                && segment.as_bytes()[0].is_ascii_alphanumeric()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        });
    if !valid {
        return Err(PluginError::new(
            PluginErrorCode::InvalidName,
            format!("invalid plugin registry key {key:?}"),
        ));
    }
    Ok(())
}

// ── Transactional lifecycle (oracle: `plugins_transaction.py`, `plugins_cmd_*.py`) ────────────

/// Lifecycle view of one installed plugin: disable wins when both lists name the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLifecycleStatus {
    Enabled,
    Disabled,
    Inactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledPluginRecord {
    pub name: String,
    pub version: String,
    pub manifest_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLifecycleEntry {
    pub key: String,
    pub name: String,
    pub version: String,
    pub status: PluginLifecycleStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginLifecycleState {
    pub enabled: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub installed: BTreeMap<String, InstalledPluginRecord>,
}

impl PluginLifecycleState {
    pub fn status(&self, key: &str) -> PluginLifecycleStatus {
        if self.disabled.contains(key) {
            PluginLifecycleStatus::Disabled
        } else if self.enabled.contains(key) {
            PluginLifecycleStatus::Enabled
        } else {
            PluginLifecycleStatus::Inactive
        }
    }

    pub fn is_enabled(&self, key: &str) -> bool {
        matches!(self.status(key), PluginLifecycleStatus::Enabled)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemovePluginOptions {
    /// Delete `plugin-data/<namespace>` after the tree and state commit. Off by default: removing
    /// a plugin, enabled or disabled, must not destroy its data unless the operator asked.
    pub purge_data: bool,
}

/// Progress points a caller can observe — and abort at — inside one lifecycle transaction.
/// An error from [`PluginTransactionObserver::observe`] rolls the whole transaction back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTransactionPhase {
    /// The candidate tree is staged and validated; nothing visible has changed.
    Staged,
    /// The previous tree (if any) is parked in the transaction backup.
    BackedUp,
    /// The staged tree is in place; the state file is not written yet.
    Published,
    /// The state file records the new tree; cleanup has not run yet.
    StateRecorded,
}

pub trait PluginTransactionObserver {
    fn observe(&self, phase: PluginTransactionPhase) -> Result<(), PluginLifecycleError>;
}

/// Observer used by the plain `install`/`update`/`remove` entry points.
pub struct NoopPluginTransactionObserver;

impl PluginTransactionObserver for NoopPluginTransactionObserver {
    fn observe(&self, _phase: PluginTransactionPhase) -> Result<(), PluginLifecycleError> {
        Ok(())
    }
}

/// Durable journal of an in-flight lifecycle transaction. A process that dies mid-transaction
/// leaves this file behind; the next [`PluginLifecycle::open`] restores the previous tree and the
/// previous state file before any new operation runs. The schema is versioned by
/// [`PLUGIN_LIFECYCLE_FORMAT_VERSION`] and is public because recovery must read the exact file a
/// previous process wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginTransactionJournal {
    pub version: u32,
    pub operation: String,
    pub key: String,
    pub phase: PluginTransactionPhase,
    pub had_previous: bool,
    #[serde(default)]
    pub previous_state: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginRecoveryOutcome {
    pub recovered: bool,
    pub operation: Option<String>,
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLifecycleError {
    Plugin(PluginError),
    Io(String),
    State(String),
    UnsupportedFormatVersion(u32),
    Busy(PathBuf),
    InvalidSource(String),
    AlreadyInstalled(String),
    NotInstalled(String),
    RollbackFailed { key: String, detail: String },
}

impl Display for PluginLifecycleError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plugin(error) => write!(f, "{error}"),
            Self::Io(detail) => write!(f, "plugin lifecycle I/O error: {detail}"),
            Self::State(detail) => write!(f, "plugin lifecycle state error: {detail}"),
            Self::UnsupportedFormatVersion(version) => write!(
                f,
                "plugin lifecycle format version {version} is newer than the supported \
                 {PLUGIN_LIFECYCLE_FORMAT_VERSION}"
            ),
            Self::Busy(path) => write!(
                f,
                "another plugin lifecycle transaction holds {}",
                path.display()
            ),
            Self::InvalidSource(detail) => write!(f, "invalid plugin source: {detail}"),
            Self::AlreadyInstalled(key) => write!(f, "plugin {key:?} is already installed"),
            Self::NotInstalled(key) => write!(f, "plugin {key:?} is not installed"),
            Self::RollbackFailed { key, detail } => write!(
                f,
                "plugin {key:?} rollback failed; the transaction backup was kept: {detail}"
            ),
        }
    }
}

impl std::error::Error for PluginLifecycleError {}

impl From<PluginError> for PluginLifecycleError {
    fn from(error: PluginError) -> Self {
        Self::Plugin(error)
    }
}

impl From<std::io::Error> for PluginLifecycleError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<PluginLifecycleError> for AppError {
    fn from(error: PluginLifecycleError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LifecycleStateFile {
    version: u32,
    #[serde(default)]
    enabled: BTreeSet<String>,
    #[serde(default)]
    disabled: BTreeSet<String>,
    #[serde(default)]
    installed: BTreeMap<String, InstalledPluginRecord>,
}

struct LifecycleLock {
    path: PathBuf,
}

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct TreeBudget {
    files: usize,
    bytes: u64,
}

static LIFECYCLE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Filesystem-backed plugin lifecycle rooted at one profile home.
///
/// Layout: `<home>/plugins/<name>/` trees, `<home>/plugin-data/<namespace>/` data,
/// `<home>/.plugin-lifecycle/{state.json,journal.json,transactions/,lock/}` bookkeeping.
/// Every mutation runs under one lock directory. A tree replacement records a journal first,
/// parks the old tree in `transactions/backup`, publishes the staged candidate, then records the
/// state; any failure (or an observer abort) restores the old tree and the exact previous state
/// file. A process that dies mid-transaction is recovered by [`Self::open`].
pub struct PluginLifecycle {
    home: PathBuf,
    plugins_dir: PathBuf,
    data_root: PathBuf,
    lifecycle_dir: PathBuf,
    transactions_dir: PathBuf,
}

impl PluginLifecycle {
    /// Open (creating if needed) the lifecycle rooted at *home* and recover any interrupted
    /// transaction under the lock. `home` must be absolute.
    pub fn open(home: impl Into<PathBuf>) -> Result<Self, PluginLifecycleError> {
        let home = home.into();
        if !home.is_absolute() {
            return Err(PluginLifecycleError::InvalidSource(
                "plugin lifecycle home must be an absolute path".to_owned(),
            ));
        }
        fs::create_dir_all(&home).map_err(|error| io_failure(&home, error))?;
        let home = fs::canonicalize(&home).map_err(|error| io_failure(&home, error))?;
        let lifecycle_dir = home.join(PLUGIN_LIFECYCLE_DIR);
        let lifecycle = Self {
            plugins_dir: home.join("plugins"),
            data_root: home.join("plugin-data"),
            transactions_dir: lifecycle_dir.join(PLUGIN_LIFECYCLE_TRANSACTIONS_DIR),
            lifecycle_dir,
            home,
        };
        fs::create_dir_all(&lifecycle.plugins_dir)
            .map_err(|error| io_failure(&lifecycle.plugins_dir, error))?;
        fs::create_dir_all(&lifecycle.transactions_dir)
            .map_err(|error| io_failure(&lifecycle.transactions_dir, error))?;
        let _lock = lifecycle.acquire_lock()?;
        lifecycle.recover_locked()?;
        Ok(lifecycle)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_root
    }

    pub fn lifecycle_dir(&self) -> &Path {
        &self.lifecycle_dir
    }

    pub fn transactions_dir(&self) -> &Path {
        &self.transactions_dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.lifecycle_dir.join(PLUGIN_LIFECYCLE_STATE_FILE)
    }

    pub fn journal_path(&self) -> PathBuf {
        self.lifecycle_dir.join(PLUGIN_LIFECYCLE_JOURNAL_FILE)
    }

    /// Profile-scoped data directory for one plugin key (the same namespace portable plugins get
    /// as `PLUGIN_DATA`).
    pub fn plugin_data_path(&self, key: &str) -> PathBuf {
        self.data_root.join(plugin_data_namespace(key))
    }

    pub fn state(&self) -> Result<PluginLifecycleState, PluginLifecycleError> {
        let _lock = self.begin()?;
        let raw = self.read_state_raw()?;
        match raw {
            Some(text) => self.parse_state(&text),
            None => Ok(PluginLifecycleState::default()),
        }
    }

    /// Installed plugins in ascending key order, with the disable list winning over enable.
    pub fn list(&self) -> Result<Vec<PluginLifecycleEntry>, PluginLifecycleError> {
        let state = self.state()?;
        Ok(state
            .installed
            .iter()
            .map(|(key, record)| PluginLifecycleEntry {
                key: key.clone(),
                name: record.name.clone(),
                version: record.version.clone(),
                status: state.status(key),
            })
            .collect())
    }

    pub fn install(&self, source: &Path) -> Result<InstalledPluginRecord, PluginLifecycleError> {
        self.install_with_observer(source, &NoopPluginTransactionObserver)
    }

    pub fn install_with_observer(
        &self,
        source: &Path,
        observer: &dyn PluginTransactionObserver,
    ) -> Result<InstalledPluginRecord, PluginLifecycleError> {
        let _lock = self.begin()?;
        let result = self.stage_and_publish("install", source, observer, false);
        if result.is_err() {
            let _ = remove_path(&self.transactions_dir.join("staged"));
        }
        result
    }

    /// Replace an installed plugin's tree. The candidate manifest must name the installed plugin;
    /// unknown names are refused rather than creating a second installation.
    pub fn update(&self, source: &Path) -> Result<InstalledPluginRecord, PluginLifecycleError> {
        self.update_with_observer(source, &NoopPluginTransactionObserver)
    }

    pub fn update_with_observer(
        &self,
        source: &Path,
        observer: &dyn PluginTransactionObserver,
    ) -> Result<InstalledPluginRecord, PluginLifecycleError> {
        let _lock = self.begin()?;
        let result = self.stage_and_publish("update", source, observer, true);
        if result.is_err() {
            let _ = remove_path(&self.transactions_dir.join("staged"));
        }
        result
    }

    /// Remove one installed plugin. The tree and its state entries commit together; plugin data
    /// survives unless [`RemovePluginOptions::purge_data`] is set.
    pub fn remove(
        &self,
        key: &str,
        options: RemovePluginOptions,
    ) -> Result<(), PluginLifecycleError> {
        self.remove_with_observer(key, options, &NoopPluginTransactionObserver)
    }

    pub fn remove_with_observer(
        &self,
        key: &str,
        options: RemovePluginOptions,
        observer: &dyn PluginTransactionObserver,
    ) -> Result<(), PluginLifecycleError> {
        let _lock = self.begin()?;
        validate_name(key).map_err(PluginLifecycleError::Plugin)?;
        let target = self.plugins_dir.join(key);
        let previous_raw = self.read_state_raw()?;
        let mut state = match previous_raw.as_deref() {
            Some(text) => self.parse_state(text)?,
            None => PluginLifecycleState::default(),
        };
        let target_exists = path_exists(&target);
        let recorded = state.installed.remove(key);
        if !target_exists && recorded.is_none() {
            return Err(PluginLifecycleError::NotInstalled(key.to_owned()));
        }
        state.enabled.remove(key);
        state.disabled.remove(key);
        if target_exists {
            self.run_remove(key, &state, previous_raw, observer)?;
        } else {
            self.write_state(&state)?;
        }
        if options.purge_data {
            let data = self.plugin_data_path(key);
            remove_path(&data).map_err(|error| io_failure(&data, error))?;
        }
        Ok(())
    }

    /// Enable one installed plugin: add its key to the enable list and remove it from the disable
    /// list. Returns `false` when the key was already enabled.
    pub fn enable(&self, key: &str) -> Result<bool, PluginLifecycleError> {
        let _lock = self.begin()?;
        validate_name(key).map_err(PluginLifecycleError::Plugin)?;
        let previous_raw = self.read_state_raw()?;
        let mut state = match previous_raw.as_deref() {
            Some(text) => self.parse_state(text)?,
            None => PluginLifecycleState::default(),
        };
        if !state.installed.contains_key(key) {
            return Err(PluginLifecycleError::NotInstalled(key.to_owned()));
        }
        let removed = state.disabled.remove(key);
        let inserted = state.enabled.insert(key.to_owned());
        if !removed && !inserted {
            return Ok(false);
        }
        self.write_state(&state)?;
        Ok(true)
    }

    /// Disable one installed plugin: remove its key from the enable list and record it in the
    /// disable list. Returns `false` when the key was already disabled.
    pub fn disable(&self, key: &str) -> Result<bool, PluginLifecycleError> {
        let _lock = self.begin()?;
        validate_name(key).map_err(PluginLifecycleError::Plugin)?;
        let previous_raw = self.read_state_raw()?;
        let mut state = match previous_raw.as_deref() {
            Some(text) => self.parse_state(text)?,
            None => PluginLifecycleState::default(),
        };
        if !state.installed.contains_key(key) {
            return Err(PluginLifecycleError::NotInstalled(key.to_owned()));
        }
        let removed = state.enabled.remove(key);
        let inserted = state.disabled.insert(key.to_owned());
        if !removed && !inserted {
            return Ok(false);
        }
        self.write_state(&state)?;
        Ok(true)
    }

    /// Recover an interrupted transaction, if any. Idempotent; also runs on every `open`.
    pub fn recover(&self) -> Result<PluginRecoveryOutcome, PluginLifecycleError> {
        let _lock = self.acquire_lock()?;
        self.recover_locked()
    }

    fn stage_and_publish(
        &self,
        operation: &str,
        source: &Path,
        observer: &dyn PluginTransactionObserver,
        require_existing: bool,
    ) -> Result<InstalledPluginRecord, PluginLifecycleError> {
        let (manifest, staged) = self.stage_source(source)?;
        let key = manifest.name.clone();
        let target = self.plugins_dir.join(&key);
        let target_exists = path_exists(&target);
        if require_existing && !target_exists {
            return Err(PluginLifecycleError::NotInstalled(key));
        }
        if !require_existing && target_exists {
            return Err(PluginLifecycleError::AlreadyInstalled(key));
        }
        let previous_raw = self.read_state_raw()?;
        let mut state = match previous_raw.as_deref() {
            Some(text) => self.parse_state(text)?,
            None => PluginLifecycleState::default(),
        };
        let record = InstalledPluginRecord {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            manifest_version: manifest.manifest_version,
        };
        state.installed.insert(key.clone(), record.clone());
        self.run_publish(operation, &key, &state, previous_raw, &staged, observer)?;
        Ok(record)
    }

    /// Copy the candidate into `transactions/staged` and validate the manifest of the copied tree,
    /// so a source that changes (or is replaced) between validation and publication is refused.
    fn stage_source(
        &self,
        source: &Path,
    ) -> Result<(PluginManifest, PathBuf), PluginLifecycleError> {
        let source = fs::canonicalize(source)
            .map_err(|error| PluginLifecycleError::InvalidSource(format!("{error}")))?;
        if !source.is_dir() {
            return Err(PluginLifecycleError::InvalidSource(
                "source must be a directory".to_owned(),
            ));
        }
        validate_source_root(&source).map_err(PluginLifecycleError::Plugin)?;
        let manifest_file = find_manifest_file(&source).ok_or_else(|| {
            PluginLifecycleError::InvalidSource(
                "source has no plugin.yaml or plugin.yml manifest".to_owned(),
            )
        })?;
        let manifest = read_manifest_bounded(&manifest_file)?;
        ensure_within(&source, &manifest.entrypoint).map_err(PluginLifecycleError::Plugin)?;
        let staged = self.transactions_dir.join("staged");
        remove_path(&staged).map_err(|error| io_failure(&staged, error))?;
        copy_plugin_tree(&source, &staged)?;
        let staged_file = find_manifest_file(&staged).ok_or_else(|| {
            PluginLifecycleError::InvalidSource("copied plugin tree lost its manifest".to_owned())
        })?;
        let staged_manifest = read_manifest_bounded(&staged_file)?;
        if staged_manifest != manifest {
            return Err(PluginLifecycleError::InvalidSource(
                "source changed while it was being staged".to_owned(),
            ));
        }
        Ok((manifest, staged))
    }

    fn run_publish(
        &self,
        operation: &str,
        key: &str,
        state: &PluginLifecycleState,
        previous_state: Option<String>,
        staged: &Path,
        observer: &dyn PluginTransactionObserver,
    ) -> Result<(), PluginLifecycleError> {
        let target = self.plugins_dir.join(key);
        let backup = self.transactions_dir.join("backup");
        remove_path(&backup).map_err(|error| io_failure(&backup, error))?;
        let mut journal = PluginTransactionJournal {
            version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
            operation: operation.to_owned(),
            key: key.to_owned(),
            phase: PluginTransactionPhase::Staged,
            had_previous: path_exists(&target),
            previous_state,
        };
        self.write_journal(&journal)?;
        let mut published = false;
        let outcome = (|| -> Result<(), PluginLifecycleError> {
            observer.observe(PluginTransactionPhase::Staged)?;
            if journal.had_previous {
                fs::rename(&target, &backup).map_err(|error| io_failure(&target, error))?;
            }
            journal.phase = PluginTransactionPhase::BackedUp;
            self.write_journal(&journal)?;
            observer.observe(PluginTransactionPhase::BackedUp)?;
            fs::rename(staged, &target).map_err(|error| io_failure(&target, error))?;
            published = true;
            journal.phase = PluginTransactionPhase::Published;
            self.write_journal(&journal)?;
            observer.observe(PluginTransactionPhase::Published)?;
            self.write_state(state)?;
            journal.phase = PluginTransactionPhase::StateRecorded;
            self.write_journal(&journal)?;
            observer.observe(PluginTransactionPhase::StateRecorded)?;
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                let _ = remove_path(&backup);
                let _ = remove_path(staged);
                let _ = fs::remove_file(self.journal_path());
                Ok(())
            }
            Err(error) => self.rollback_transaction(&journal, published, error),
        }
    }

    fn run_remove(
        &self,
        key: &str,
        state: &PluginLifecycleState,
        previous_state: Option<String>,
        observer: &dyn PluginTransactionObserver,
    ) -> Result<(), PluginLifecycleError> {
        let target = self.plugins_dir.join(key);
        let backup = self.transactions_dir.join("backup");
        remove_path(&backup).map_err(|error| io_failure(&backup, error))?;
        let mut journal = PluginTransactionJournal {
            version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
            operation: "remove".to_owned(),
            key: key.to_owned(),
            phase: PluginTransactionPhase::Staged,
            had_previous: true,
            previous_state,
        };
        self.write_journal(&journal)?;
        let outcome = (|| -> Result<(), PluginLifecycleError> {
            observer.observe(PluginTransactionPhase::Staged)?;
            fs::rename(&target, &backup).map_err(|error| io_failure(&target, error))?;
            journal.phase = PluginTransactionPhase::BackedUp;
            self.write_journal(&journal)?;
            observer.observe(PluginTransactionPhase::BackedUp)?;
            self.write_state(state)?;
            journal.phase = PluginTransactionPhase::StateRecorded;
            self.write_journal(&journal)?;
            observer.observe(PluginTransactionPhase::StateRecorded)?;
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                let _ = remove_path(&backup);
                let _ = remove_path(&self.transactions_dir.join("staged"));
                let _ = fs::remove_file(self.journal_path());
                Ok(())
            }
            Err(error) => self.rollback_transaction(&journal, false, error),
        }
    }

    fn rollback_transaction(
        &self,
        journal: &PluginTransactionJournal,
        published: bool,
        error: PluginLifecycleError,
    ) -> Result<(), PluginLifecycleError> {
        let target = self.plugins_dir.join(&journal.key);
        let backup = self.transactions_dir.join("backup");
        let staged = self.transactions_dir.join("staged");
        let restored = (|| -> Result<(), PluginLifecycleError> {
            if path_exists(&backup) {
                remove_path(&target).map_err(|error| io_failure(&target, error))?;
                fs::rename(&backup, &target).map_err(|error| io_failure(&target, error))?;
            } else if published && !journal.had_previous {
                remove_path(&target).map_err(|error| io_failure(&target, error))?;
            }
            remove_path(&staged).map_err(|error| io_failure(&staged, error))?;
            self.restore_previous_state(&journal.previous_state)?;
            match fs::remove_file(self.journal_path()) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(io_failure(&self.journal_path(), error)),
            }
        })();
        match restored {
            Ok(()) => Err(error),
            Err(rollback) => Err(PluginLifecycleError::RollbackFailed {
                key: journal.key.clone(),
                detail: format!("{error}; rollback: {rollback}"),
            }),
        }
    }

    fn begin(&self) -> Result<LifecycleLock, PluginLifecycleError> {
        let lock = self.acquire_lock()?;
        self.recover_locked()?;
        Ok(lock)
    }

    fn acquire_lock(&self) -> Result<LifecycleLock, PluginLifecycleError> {
        let path = self.lifecycle_dir.join(PLUGIN_LIFECYCLE_LOCK_DIR);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && lock_is_stale(&path) =>
            {
                fs::remove_dir_all(&path).map_err(|error| io_failure(&path, error))?;
                fs::create_dir(&path).map_err(|error| io_failure(&path, error))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(PluginLifecycleError::Busy(path));
            }
            Err(error) => return Err(io_failure(&path, error)),
        }
        let _ = fs::write(path.join("owner"), std::process::id().to_string());
        Ok(LifecycleLock { path })
    }

    fn recover_locked(&self) -> Result<PluginRecoveryOutcome, PluginLifecycleError> {
        let journal_path = self.journal_path();
        let bytes = match fs::read(&journal_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.sweep_transactions();
                return Ok(PluginRecoveryOutcome::default());
            }
            Err(error) => return Err(io_failure(&journal_path, error)),
        };
        let journal: PluginTransactionJournal =
            serde_json::from_slice(&bytes).map_err(|error| {
                PluginLifecycleError::State(format!(
                    "cannot parse {}: {error}",
                    journal_path.display()
                ))
            })?;
        if journal.version != PLUGIN_LIFECYCLE_FORMAT_VERSION {
            return Err(PluginLifecycleError::UnsupportedFormatVersion(
                journal.version,
            ));
        }
        validate_name(&journal.key).map_err(PluginLifecycleError::Plugin)?;
        let target = self.plugins_dir.join(&journal.key);
        let backup = self.transactions_dir.join("backup");
        let staged = self.transactions_dir.join("staged");
        // A previous tree gone from the backup while the journal says the state was recorded means
        // the commit's cleanup had started: the old tree no longer exists, so rolling the tree back
        // is impossible and the new tree + new state are the truthful pair. Every other shape is
        // rolled back.
        let commit_started = journal.had_previous
            && journal.phase == PluginTransactionPhase::StateRecorded
            && !path_exists(&backup);
        if !commit_started {
            if path_exists(&backup) {
                remove_path(&target).map_err(|error| io_failure(&target, error))?;
                fs::rename(&backup, &target).map_err(|error| io_failure(&target, error))?;
            } else if !journal.had_previous {
                remove_path(&target).map_err(|error| io_failure(&target, error))?;
            }
            remove_path(&staged).map_err(|error| io_failure(&staged, error))?;
            if journal.phase != PluginTransactionPhase::Staged {
                self.restore_previous_state(&journal.previous_state)?;
            }
        }
        match fs::remove_file(&journal_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_failure(&journal_path, error)),
        }
        self.sweep_transactions();
        Ok(PluginRecoveryOutcome {
            recovered: true,
            operation: Some(journal.operation),
            key: Some(journal.key),
        })
    }

    fn sweep_transactions(&self) {
        let _ = remove_path(&self.transactions_dir.join("staged"));
        let _ = remove_path(&self.transactions_dir.join("backup"));
        if let Ok(entries) = fs::read_dir(&self.lifecycle_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(".state.json.tmp-") || name.starts_with(".journal.json.tmp-") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    fn read_state_raw(&self) -> Result<Option<String>, PluginLifecycleError> {
        let path = self.state_path();
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_failure(&path, error)),
        }
    }

    fn parse_state(&self, text: &str) -> Result<PluginLifecycleState, PluginLifecycleError> {
        let file: LifecycleStateFile = serde_json::from_str(text).map_err(|error| {
            PluginLifecycleError::State(format!(
                "cannot parse {}: {error}",
                self.state_path().display()
            ))
        })?;
        if file.version != PLUGIN_LIFECYCLE_FORMAT_VERSION {
            return Err(PluginLifecycleError::UnsupportedFormatVersion(file.version));
        }
        Ok(PluginLifecycleState {
            enabled: file.enabled,
            disabled: file.disabled,
            installed: file.installed,
        })
    }

    fn write_state(&self, state: &PluginLifecycleState) -> Result<(), PluginLifecycleError> {
        let file = LifecycleStateFile {
            version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
            enabled: state.enabled.clone(),
            disabled: state.disabled.clone(),
            installed: state.installed.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&file)
            .map_err(|error| PluginLifecycleError::State(error.to_string()))?;
        bytes.push(b'\n');
        let path = self.state_path();
        write_atomic(&path, &bytes).map_err(|error| io_failure(&path, error))
    }

    fn restore_previous_state(
        &self,
        previous: &Option<String>,
    ) -> Result<(), PluginLifecycleError> {
        let path = self.state_path();
        match previous {
            Some(text) => {
                write_atomic(&path, text.as_bytes()).map_err(|error| io_failure(&path, error))
            }
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(io_failure(&path, error)),
            },
        }
    }

    fn write_journal(
        &self,
        journal: &PluginTransactionJournal,
    ) -> Result<(), PluginLifecycleError> {
        let mut bytes = serde_json::to_vec_pretty(journal)
            .map_err(|error| PluginLifecycleError::State(error.to_string()))?;
        bytes.push(b'\n');
        let path = self.journal_path();
        write_atomic(&path, &bytes).map_err(|error| io_failure(&path, error))
    }
}

/// Stable, Windows-safe `plugin-data` directory name: `agent-plugin-<slug>-<sha256[:8]>`, the
/// oracle's shape, so data is found again after rename, reinstall, or reordering.
pub fn plugin_data_namespace(key: &str) -> String {
    let mut slug = String::with_capacity(key.len().min(96));
    for character in key.chars() {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '_' | '-') {
            slug.push(lower);
        } else {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches(|character| character == '_' || character == '-');
    let slug = if slug.is_empty() { "plugin" } else { slug };
    let slug: String = slug.chars().take(96).collect();
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(8);
    for byte in digest.iter().take(4) {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("agent-plugin-{slug}-{hex}")
}

fn copy_plugin_tree(source: &Path, destination: &Path) -> Result<(), PluginLifecycleError> {
    let metadata = fs::symlink_metadata(source).map_err(|error| io_failure(source, error))?;
    if metadata.file_type().is_symlink() {
        return Err(PluginLifecycleError::InvalidSource(
            "source is a symlink".to_owned(),
        ));
    }
    fs::create_dir_all(destination).map_err(|error| io_failure(destination, error))?;
    let mut budget = TreeBudget::default();
    copy_directory(source, destination, 0, &mut budget)
}

fn copy_directory(
    source: &Path,
    destination: &Path,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<(), PluginLifecycleError> {
    if depth > MAX_PLUGIN_TREE_DEPTH {
        return Err(PluginLifecycleError::InvalidSource(format!(
            "plugin tree is deeper than {MAX_PLUGIN_TREE_DEPTH} directories"
        )));
    }
    let entries = fs::read_dir(source).map_err(|error| io_failure(source, error))?;
    let mut children: Vec<fs::DirEntry> = Vec::new();
    for entry in entries {
        children.push(entry.map_err(|error| io_failure(source, error))?);
    }
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| io_failure(&path, error))?;
        let target = destination.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(PluginLifecycleError::InvalidSource(format!(
                "plugin tree contains a symlink: {}",
                path.display()
            )));
        }
        if file_type.is_dir() {
            fs::create_dir(&target).map_err(|error| io_failure(&target, error))?;
            copy_directory(&path, &target, depth + 1, budget)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(PluginLifecycleError::InvalidSource(format!(
                "plugin tree contains an unsupported file type: {}",
                path.display()
            )));
        }
        budget.files += 1;
        if budget.files > MAX_PLUGIN_TREE_FILES {
            return Err(PluginLifecycleError::InvalidSource(format!(
                "plugin tree exceeds {MAX_PLUGIN_TREE_FILES} files"
            )));
        }
        budget.bytes = budget.bytes.saturating_add(
            entry
                .metadata()
                .map_err(|error| io_failure(&path, error))?
                .len(),
        );
        if budget.bytes > MAX_PLUGIN_TREE_BYTES {
            return Err(PluginLifecycleError::InvalidSource(format!(
                "plugin tree exceeds {MAX_PLUGIN_TREE_BYTES} bytes"
            )));
        }
        fs::copy(&path, &target).map_err(|error| io_failure(&path, error))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let temporary = parent.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        LIFECYCLE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn io_failure(path: &Path, error: std::io::Error) -> PluginLifecycleError {
    PluginLifecycleError::Io(format!("{}: {error}", path.display()))
}

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => {
            fs::remove_file(path)
        }
        Ok(_) => fs::remove_dir_all(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn lock_is_stale(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path.join("owner")) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        !Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Typed failures of the hosted plugin runtime. Initialization and capability failures are decided
/// before a frame is written; a late or malformed reply never becomes a successful call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginHostError {
    Protocol(String),
    Timeout {
        method: String,
        timeout_ms: u128,
    },
    Crashed {
        code: Option<i32>,
        stderr_tail: Vec<String>,
        detail: String,
    },
    NotInitialized,
    CapabilityDenied {
        plugin: String,
        capability: PluginCapability,
        detail: String,
    },
    Remote {
        code: Option<i64>,
        message: String,
    },
    MessageTooLarge {
        limit: usize,
    },
    Spawn(String),
    Config(String),
}

impl Display for PluginHostError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(detail) => write!(f, "plugin protocol error: {detail}"),
            Self::Timeout { method, timeout_ms } => {
                write!(f, "plugin call {method:?} timed out after {timeout_ms}ms")
            }
            Self::Crashed {
                code,
                stderr_tail,
                detail,
            } => {
                write!(f, "plugin process crashed (exit code {code:?}): {detail}")?;
                for line in stderr_tail {
                    write!(f, "; stderr: {line}")?;
                }
                Ok(())
            }
            Self::NotInitialized => write!(f, "plugin host is not initialized"),
            Self::CapabilityDenied {
                plugin,
                capability,
                detail,
            } => write!(
                f,
                "plugin {plugin:?} denied capability {:?}: {detail}",
                capability.as_str()
            ),
            Self::Remote { code, message } => {
                write!(
                    f,
                    "plugin returned a JSON-RPC error (code {code:?}): {message}"
                )
            }
            Self::MessageTooLarge { limit } => {
                write!(f, "plugin message exceeds the {limit} byte limit")
            }
            Self::Spawn(detail) => write!(f, "plugin host spawn failed: {detail}"),
            Self::Config(detail) => write!(f, "invalid plugin host config: {detail}"),
        }
    }
}

impl std::error::Error for PluginHostError {}

impl From<PluginHostError> for AppError {
    fn from(error: PluginHostError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

/// Everything the runtime needs beyond the manifest: the executable, its working directory, and a
/// closed environment. Nothing is inherited except `PATH`.
#[derive(Debug, Clone)]
pub struct PluginHostConfig {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Profile this host is scoped to; sent on `initialize` so hosted code cannot read another
    /// profile's state. `None` means the process/default profile.
    pub profile_name: Option<String>,
    pub start_timeout: Duration,
    pub call_timeout: Duration,
    pub max_message_bytes: usize,
}

impl PluginHostConfig {
    pub fn new(command: impl Into<PathBuf>, working_dir: impl Into<PathBuf>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            working_dir: working_dir.into(),
            env: BTreeMap::new(),
            profile_name: None,
            start_timeout: Duration::from_secs(5),
            call_timeout: Duration::from_secs(10),
            max_message_bytes: MAX_PLUGIN_MESSAGE_BYTES,
        }
    }

    fn validate(&self) -> Result<(), PluginHostError> {
        if self.command.as_os_str().is_empty() {
            return Err(PluginHostError::Config(
                "command must not be empty".to_owned(),
            ));
        }
        if !self.working_dir.is_absolute() {
            return Err(PluginHostError::Config(format!(
                "working dir must be absolute: {:?}",
                self.working_dir
            )));
        }
        if !self.working_dir.is_dir() {
            return Err(PluginHostError::Config(format!(
                "working dir is not a directory: {:?}",
                self.working_dir
            )));
        }
        for timeout in [self.start_timeout, self.call_timeout] {
            if timeout.is_zero() || timeout.as_millis() > u128::from(MAX_PLUGIN_TIMEOUT_MS) {
                return Err(PluginHostError::Config(format!(
                    "timeouts must be between 1 and {MAX_PLUGIN_TIMEOUT_MS}ms"
                )));
            }
        }
        if !(MIN_PLUGIN_MESSAGE_LIMIT..=MAX_PLUGIN_MESSAGE_LIMIT).contains(&self.max_message_bytes)
        {
            return Err(PluginHostError::Config(format!(
                "max_message_bytes must be between {MIN_PLUGIN_MESSAGE_LIMIT} and \
                 {MAX_PLUGIN_MESSAGE_LIMIT}"
            )));
        }
        if self.args.len() > MAX_HOST_ARGS {
            return Err(PluginHostError::Config(
                "argument list exceeds the bounded limit".to_owned(),
            ));
        }
        for arg in &self.args {
            if arg.len() > MAX_HOST_ARG_BYTES || arg.contains('\0') {
                return Err(PluginHostError::Config(
                    "argument is too long or contains NUL".to_owned(),
                ));
            }
        }
        if let Some(profile) = &self.profile_name {
            if profile.trim().is_empty()
                || profile.len() > 128
                || profile.chars().any(char::is_control)
            {
                return Err(PluginHostError::Config(
                    "profile_name must be a non-empty, control-free string of at most 128 bytes"
                        .to_owned(),
                ));
            }
        }
        if self.env.len() > MAX_HOST_ENV_ENTRIES {
            return Err(PluginHostError::Config(
                "environment allowlist exceeds the bounded limit".to_owned(),
            ));
        }
        for (name, value) in &self.env {
            if name.is_empty()
                || name.len() > MAX_ENV_NAME_BYTES
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
                || !(name.as_bytes()[0].is_ascii_uppercase() || name.as_bytes()[0] == b'_')
            {
                return Err(PluginHostError::Config(format!(
                    "invalid environment variable name {name:?}"
                )));
            }
            if value.contains('\0') {
                return Err(PluginHostError::Config(format!(
                    "environment variable {name:?} contains NUL"
                )));
            }
        }
        Ok(())
    }
}

enum HostEvent {
    Frame(Value),
    Malformed(String),
    Closed,
}

/// A live hosted plugin: child process, newline-delimited JSON-RPC channel, bounded stderr tail.
///
/// Construction either starts and handshakes ([`Self::start`]) or leaves the handshake explicit
/// ([`Self::spawn`] + [`Self::initialize`]). Calls are serialized. Dropping the host closes stdin,
/// gives the child a short grace period, then kills and reaps it.
pub struct PluginHost {
    plugin: String,
    version: String,
    declared: BTreeSet<PluginCapability>,
    declared_tools: BTreeSet<String>,
    negotiated: BTreeSet<PluginCapability>,
    initialized: bool,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    events: mpsc::Receiver<HostEvent>,
    reader: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_reader: Option<JoinHandle<()>>,
    next_id: u64,
    start_timeout: Duration,
    call_timeout: Duration,
    max_message_bytes: usize,
    profile_name: Option<String>,
    crashed: Option<PluginHostError>,
}

impl PluginHost {
    pub fn start(
        manifest: &PluginManifest,
        config: PluginHostConfig,
    ) -> Result<Self, PluginHostError> {
        let mut host = Self::spawn(manifest, config)?;
        host.initialize()?;
        Ok(host)
    }

    pub fn spawn(
        manifest: &PluginManifest,
        config: PluginHostConfig,
    ) -> Result<Self, PluginHostError> {
        manifest
            .validate()
            .map_err(|error| PluginHostError::Config(format!("invalid manifest: {error}")))?;
        config.validate()?;
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .current_dir(&config.working_dir)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command.envs(&config.env);
        let mut child = command.spawn().map_err(|error| {
            PluginHostError::Spawn(format!("failed to spawn {:?}: {error}", config.command))
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginHostError::Spawn(
                "child stdin was not captured".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginHostError::Spawn(
                "child stdout was not captured".to_owned(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginHostError::Spawn(
                "child stderr was not captured".to_owned(),
            ));
        };

        let (sender, events) = mpsc::channel();
        let limit = config.max_message_bytes;
        let reader = thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                match read_frame(&mut stdout, limit) {
                    Ok(Some(frame)) => match serde_json::from_slice::<Value>(&frame) {
                        Ok(value) if value.is_object() => {
                            if sender.send(HostEvent::Frame(value)).is_err() {
                                return;
                            }
                        }
                        Ok(_) => {
                            let _ = sender.send(HostEvent::Malformed(
                                "plugin frame is not a JSON object".to_owned(),
                            ));
                            return;
                        }
                        Err(error) => {
                            let _ = sender.send(HostEvent::Malformed(format!(
                                "malformed plugin frame: {error}"
                            )));
                            return;
                        }
                    },
                    Ok(None) => {
                        let _ = sender.send(HostEvent::Closed);
                        return;
                    }
                    Err(error) => {
                        let _ = sender.send(HostEvent::Malformed(format!(
                            "plugin frame read failed: {error}"
                        )));
                        return;
                    }
                }
            }
        });

        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let tail = Arc::clone(&stderr_tail);
        let stderr_reader = thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            while let Ok(Some(line)) = read_frame(&mut stderr, MAX_STDERR_LINE_BYTES) {
                let text = String::from_utf8_lossy(&line).trim_end().to_owned();
                let mut tail = tail.lock().unwrap_or_else(|error| error.into_inner());
                if tail.len() == MAX_STDERR_LINES {
                    tail.pop_front();
                }
                tail.push_back(truncate_chars(&text, MAX_STDERR_LINE_BYTES));
            }
        });

        Ok(Self {
            plugin: manifest.name.clone(),
            version: manifest.version.clone(),
            declared: manifest.capabilities.iter().copied().collect(),
            declared_tools: manifest.provides_tools.iter().cloned().collect(),
            negotiated: BTreeSet::new(),
            initialized: false,
            child: Some(child),
            stdin: Some(stdin),
            events,
            reader: Some(reader),
            stderr_tail,
            stderr_reader: Some(stderr_reader),
            next_id: 1,
            start_timeout: config.start_timeout,
            call_timeout: config.call_timeout,
            max_message_bytes: config.max_message_bytes,
            profile_name: config.profile_name,
            crashed: None,
        })
    }

    /// `initialize` handshake: protocol version, identity, and a child capability set that must be
    /// a subset of the manifest. Any mismatch fails closed; the caller's `Result` drops the host.
    pub fn initialize(&mut self) -> Result<(), PluginHostError> {
        if self.initialized {
            return Err(PluginHostError::Protocol(
                "initialize called twice".to_owned(),
            ));
        }
        let capabilities: Vec<&str> = self
            .declared
            .iter()
            .map(|capability| capability.as_str())
            .collect();
        let mut params = json!({
            "protocol": PLUGIN_PROTOCOL_VERSION,
            "capabilities": capabilities,
        });
        if let Some(profile) = &self.profile_name {
            if let Some(object) = params.as_object_mut() {
                object.insert("profile".to_owned(), Value::String(profile.clone()));
            }
        }
        let response = match self.request("initialize", params, self.start_timeout) {
            Ok(response) => response,
            Err(PluginHostError::Remote { code, message }) => {
                return Err(PluginHostError::Protocol(format!(
                    "initialize was refused (code {code:?}): {message}"
                )));
            }
            Err(error) => return Err(error),
        };
        let object = response.as_object().ok_or_else(|| {
            PluginHostError::Protocol("initialize result must be a JSON object".to_owned())
        })?;
        let protocol = object
            .get("protocol")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                PluginHostError::Protocol(
                    "initialize result is missing a numeric protocol".to_owned(),
                )
            })?;
        if protocol != PLUGIN_PROTOCOL_VERSION {
            return Err(PluginHostError::Protocol(format!(
                "protocol mismatch: child speaks {protocol}, host speaks {PLUGIN_PROTOCOL_VERSION}"
            )));
        }
        let name = object.get("name").and_then(Value::as_str).ok_or_else(|| {
            PluginHostError::Protocol("initialize result is missing a string name".to_owned())
        })?;
        if name != self.plugin.as_str() {
            return Err(PluginHostError::Protocol(format!(
                "identity mismatch: child reports name {name:?}, manifest says {:?}",
                self.plugin
            )));
        }
        let version = object
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PluginHostError::Protocol(
                    "initialize result is missing a string version".to_owned(),
                )
            })?;
        if version != self.version.as_str() {
            return Err(PluginHostError::Protocol(format!(
                "identity mismatch: child reports version {version:?}, manifest says {:?}",
                self.version
            )));
        }
        let reported = object
            .get("capabilities")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                PluginHostError::Protocol(
                    "initialize result is missing a capabilities list".to_owned(),
                )
            })?;
        let mut negotiated = BTreeSet::new();
        for value in reported {
            let raw = value.as_str().ok_or_else(|| {
                PluginHostError::Protocol(
                    "initialize capabilities must contain only strings".to_owned(),
                )
            })?;
            let capability = PluginCapability::parse(raw).map_err(|error| {
                PluginHostError::Protocol(format!("initialize capability: {error}"))
            })?;
            if !self.declared.contains(&capability) {
                return Err(PluginHostError::Protocol(format!(
                    "child declared capability {:?} that the manifest does not grant",
                    capability.as_str()
                )));
            }
            if !negotiated.insert(capability) {
                return Err(PluginHostError::Protocol(format!(
                    "child declared capability {:?} twice",
                    capability.as_str()
                )));
            }
        }
        self.negotiated = negotiated;
        self.initialized = true;
        Ok(())
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile_name.as_deref()
    }

    pub fn negotiated_capabilities(&self) -> &BTreeSet<PluginCapability> {
        &self.negotiated
    }

    pub fn has_capability(&self, capability: PluginCapability) -> bool {
        self.declared.contains(&capability) && self.negotiated.contains(&capability)
    }

    /// Unprivileged call. Methods with an inherent capability requirement (`tools/list`,
    /// `tools/call`) are still gated before anything is written to the child.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, PluginHostError> {
        self.call_inner(method, params, required_capability(method))
    }

    /// Call that additionally requires the caller to vouch for a manifest capability.
    pub fn call_with_capability(
        &mut self,
        capability: PluginCapability,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginHostError> {
        self.call_inner(method, params, Some(capability))
    }

    pub fn tools_list(&mut self) -> Result<Vec<PluginToolDefinition>, PluginHostError> {
        let result = self.call_inner(
            "tools/list",
            json!({}),
            Some(PluginCapability::ToolsOverride),
        )?;
        parse_tool_definitions(result, &self.declared_tools)
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, PluginHostError> {
        if name.is_empty() || name.len() > MAX_SURFACE_ID_BYTES {
            return Err(PluginHostError::Protocol(
                "tool name is empty or exceeds the bounded limit".to_owned(),
            ));
        }
        self.call_inner(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            Some(PluginCapability::ToolsOverride),
        )
    }

    /// Dispatch a tool call declared by the manifest. Validates the tool is declared, arguments
    /// are a JSON object, and delegates to the capability-gated `tools/call` path.
    pub fn dispatch_tool(
        &mut self,
        name: &str,
        arguments: Value,
        declared_tools: &[String],
    ) -> Result<Value, PluginHostError> {
        if !declared_tools.iter().any(|declared| declared == name) {
            return Err(PluginHostError::Config(format!(
                "tool {name:?} is not declared in provides_tools"
            )));
        }
        if !arguments.is_object() {
            return Err(PluginHostError::Config(
                "tool arguments must be a JSON object".to_owned(),
            ));
        }
        self.call_tool(name, arguments)
    }

    /// Run a hosted model-provider profile method. Arguments cross as plain JSON; the host owns
    /// the profile object and addresses it by `(plugin dir, module name, profile, attr)`.
    pub fn profile_call(
        &mut self,
        plugin_dir: &Path,
        module_name: &str,
        profile: &str,
        attr: &str,
        args: Vec<Value>,
        kwargs: BTreeMap<String, Value>,
    ) -> Result<Value, PluginHostError> {
        if !self.initialized {
            return Err(PluginHostError::NotInitialized);
        }
        if !plugin_dir.is_absolute() || !plugin_dir.is_dir() {
            return Err(PluginHostError::Config(
                "profile_call plugin_dir must be an absolute existing directory".to_owned(),
            ));
        }
        for (label, value) in [
            ("module_name", module_name),
            ("profile", profile),
            ("attr", attr),
        ] {
            if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                return Err(PluginHostError::Config(format!(
                    "profile_call {label} must be a non-empty, control-free string"
                )));
            }
        }
        if args.len() > MAX_HOST_ARGS {
            return Err(PluginHostError::Config(
                "profile_call arguments exceed the bounded limit".to_owned(),
            ));
        }
        let params = json!({
            "path": plugin_dir.to_string_lossy(),
            "module_name": module_name,
            "profile": profile,
            "attr": attr,
            "args": args,
            "kwargs": kwargs,
        });
        self.request("profile_call", params, self.call_timeout)
    }

    /// One dashboard `/api/plugins/<name>/` request served by the plugin's router in the host.
    /// Route-local admission travels as a boolean; no gateway credential crosses the channel.
    pub fn asgi_request(&mut self, request: PluginAsgiRequest) -> Result<Value, PluginHostError> {
        if !self.initialized {
            return Err(PluginHostError::NotInitialized);
        }
        if request.plugin != self.plugin {
            return Err(PluginHostError::Protocol(format!(
                "asgi request names plugin {:?}, host serves {:?}",
                request.plugin, self.plugin
            )));
        }
        if !request.dashboard_dir.is_absolute() || !request.dashboard_dir.is_dir() {
            return Err(PluginHostError::Config(
                "asgi dashboard_dir must be an absolute existing directory".to_owned(),
            ));
        }
        validate_relative_api_file(&request.api_file)?;
        let method = request.method.to_ascii_uppercase();
        if method.is_empty()
            || method.len() > 16
            || !method.bytes().all(|byte| byte.is_ascii_alphabetic())
        {
            return Err(PluginHostError::Config(format!(
                "invalid HTTP method {:?}",
                request.method
            )));
        }
        if !request.path.starts_with('/')
            || request.path.len() > 2048
            || request.path.chars().any(char::is_control)
        {
            return Err(PluginHostError::Config(
                "asgi path must start with / and be a bounded, control-free string".to_owned(),
            ));
        }
        if request.query.len() > 8192 || request.query.chars().any(char::is_control) {
            return Err(PluginHostError::Config(
                "asgi query is too long or contains control characters".to_owned(),
            ));
        }
        if request.headers.len() > 64 {
            return Err(PluginHostError::Config(
                "asgi headers exceed the bounded limit".to_owned(),
            ));
        }
        for (name, value) in &request.headers {
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
                || value.len() > 8192
                || value
                    .chars()
                    .any(|ch| ch == '\r' || ch == '\n' || ch == '\0')
            {
                return Err(PluginHostError::Config(
                    "invalid asgi header name or value".to_owned(),
                ));
            }
        }
        if request.body.len() > self.max_message_bytes {
            return Err(PluginHostError::Config(
                "asgi body exceeds the bounded limit".to_owned(),
            ));
        }
        if request.revision.len() > 128 || request.revision.chars().any(char::is_control) {
            return Err(PluginHostError::Config(
                "asgi revision is too long or contains control characters".to_owned(),
            ));
        }
        let timeout = request.timeout.unwrap_or(self.call_timeout);
        if timeout.is_zero() || timeout.as_millis() > u128::from(MAX_PLUGIN_TIMEOUT_MS) {
            return Err(PluginHostError::Config(format!(
                "asgi timeout must be between 1 and {MAX_PLUGIN_TIMEOUT_MS}ms"
            )));
        }
        let encoded_body = base64::engine::general_purpose::STANDARD.encode(&request.body);
        let headers: Vec<Value> = request
            .headers
            .iter()
            .map(|(name, value)| json!([name, value]))
            .collect();
        let params = json!({
            "plugin": request.plugin,
            "dashboard_dir": request.dashboard_dir.to_string_lossy(),
            "api_file": request.api_file,
            "method": method,
            "path": request.path,
            "query": request.query,
            "headers": headers,
            "body": encoded_body,
            "authenticated": request.authenticated,
            "revision": request.revision,
        });
        self.request("asgi", params, timeout)
    }

    fn call_inner(
        &mut self,
        method: &str,
        params: Value,
        required: Option<PluginCapability>,
    ) -> Result<Value, PluginHostError> {
        if !self.initialized {
            return Err(PluginHostError::NotInitialized);
        }
        let required = required.or_else(|| required_capability(method));
        if let Some(capability) = required {
            self.require_capability(capability, method)?;
        }
        self.request(method, params, self.call_timeout)
    }

    fn require_capability(
        &self,
        capability: PluginCapability,
        method: &str,
    ) -> Result<(), PluginHostError> {
        if !self.declared.contains(&capability) {
            return Err(PluginHostError::CapabilityDenied {
                plugin: self.plugin.clone(),
                capability,
                detail: format!("manifest does not declare the capability required by {method:?}"),
            });
        }
        if !self.negotiated.contains(&capability) {
            return Err(PluginHostError::CapabilityDenied {
                plugin: self.plugin.clone(),
                capability,
                detail: format!("child did not negotiate the capability required by {method:?}"),
            });
        }
        Ok(())
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginHostError> {
        if let Some(error) = &self.crashed {
            return Err(error.clone());
        }
        if !self.initialized && method != "initialize" {
            return Err(PluginHostError::NotInitialized);
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let envelope = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_vec(&envelope).map_err(|error| {
            PluginHostError::Protocol(format!("could not encode request: {error}"))
        })?;
        if encoded.len() > self.max_message_bytes {
            return Err(PluginHostError::MessageTooLarge {
                limit: self.max_message_bytes,
            });
        }
        let write_error = match self.stdin.as_mut() {
            Some(stdin) => stdin
                .write_all(&encoded)
                .and_then(|()| stdin.write_all(b"\n"))
                .and_then(|()| stdin.flush())
                .err()
                .map(|error| error.to_string()),
            None => Some("stdin is closed".to_owned()),
        };
        if let Some(detail) = write_error {
            self.stdin.take();
            return Err(self.crash(format!("protocol write failed: {detail}")));
        }

        let started = Instant::now();
        loop {
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                return Err(timeout_error(method, timeout));
            };
            if remaining.is_zero() {
                return Err(timeout_error(method, timeout));
            }
            match self.events.recv_timeout(remaining) {
                Ok(HostEvent::Frame(value)) => {
                    let Some(response_id) = value.get("id").and_then(Value::as_u64) else {
                        return Err(PluginHostError::Protocol(
                            "plugin frame is missing a numeric id".to_owned(),
                        ));
                    };
                    if response_id != id {
                        // A late reply to a timed-out request: never bind it to this call.
                        continue;
                    }
                    return response_result(value);
                }
                Ok(HostEvent::Malformed(detail)) => {
                    return Err(PluginHostError::Protocol(detail));
                }
                Ok(HostEvent::Closed) => {
                    return Err(self.crash("child closed the protocol stream"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(timeout_error(method, timeout));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(self.crash("child event channel closed"));
                }
            }
        }
    }

    fn crash(&mut self, detail: impl Into<String>) -> PluginHostError {
        if let Some(error) = &self.crashed {
            return error.clone();
        }
        let detail = detail.into();
        self.stdin.take();
        let code = match self.child.take() {
            Some(mut child) => {
                let deadline = Instant::now() + Duration::from_millis(PLUGIN_REAP_GRACE_MS);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break status.code(),
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break None;
                        }
                    }
                }
            }
            None => None,
        };
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
        let stderr_tail = {
            let tail = self
                .stderr_tail
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            tail.iter().cloned().collect()
        };
        let error = PluginHostError::Crashed {
            code,
            stderr_tail,
            detail,
        };
        self.crashed = Some(error.clone());
        error
    }
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHost")
            .field("plugin", &self.plugin)
            .field("version", &self.version)
            .field("initialized", &self.initialized)
            .field("negotiated", &self.negotiated)
            .field("crashed", &self.crashed)
            .finish_non_exhaustive()
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(PLUGIN_DROP_GRACE_MS);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

/// The upstream registry has no bare `tool` capability; `tools.override` is the gate that governs
/// tool exposure and invocation, so both tool methods are refused before a write when it is absent.
fn required_capability(method: &str) -> Option<PluginCapability> {
    match method {
        "tools/list" | "tools/call" => Some(PluginCapability::ToolsOverride),
        _ => None,
    }
}

fn timeout_error(method: &str, timeout: Duration) -> PluginHostError {
    PluginHostError::Timeout {
        method: method.to_owned(),
        timeout_ms: timeout.as_millis(),
    }
}

fn response_result(value: Value) -> Result<Value, PluginHostError> {
    let object = value.as_object().ok_or_else(|| {
        PluginHostError::Protocol("plugin response must be a JSON object".to_owned())
    })?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(PluginHostError::Protocol(
            "plugin response is not JSON-RPC 2.0".to_owned(),
        ));
    }
    match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => {
            let code = error.get("code").and_then(Value::as_i64);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("plugin returned an error without a message")
                .to_owned();
            Err(PluginHostError::Remote { code, message })
        }
        _ => Err(PluginHostError::Protocol(
            "plugin response must carry exactly one of result or error".to_owned(),
        )),
    }
}

fn parse_tool_definitions(
    result: Value,
    declared: &BTreeSet<String>,
) -> Result<Vec<PluginToolDefinition>, PluginHostError> {
    let object = result.as_object().ok_or_else(|| {
        PluginHostError::Protocol("tools/list result must be a JSON object".to_owned())
    })?;
    let tools = object
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PluginHostError::Protocol("tools/list result is missing a tools list".to_owned())
        })?;
    if tools.len() > MAX_SURFACE_ENTRIES {
        return Err(PluginHostError::Protocol(format!(
            "tools/list returned more than {MAX_SURFACE_ENTRIES} tools"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut definitions = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).ok_or_else(|| {
            PluginHostError::Protocol("tool definition is missing a string name".to_owned())
        })?;
        if !seen.insert(name.to_owned()) {
            return Err(PluginHostError::Protocol(format!(
                "tools/list returned a duplicate tool {name:?}"
            )));
        }
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let input_schema = tool
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        let definition = PluginToolDefinition {
            name: name.to_owned(),
            description,
            input_schema,
        };
        validate_tool_definition(&definition, declared).map_err(PluginHostError::Protocol)?;
        definitions.push(definition);
    }
    Ok(definitions)
}

fn validate_tool_definition(
    tool: &PluginToolDefinition,
    declared: &BTreeSet<String>,
) -> Result<(), String> {
    if tool.name.is_empty()
        || tool.name.len() > MAX_SURFACE_ID_BYTES
        || !tool
            .name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
    {
        return Err(format!("invalid tool name {:?}", tool.name));
    }
    if !declared.contains(&tool.name) {
        return Err(format!(
            "tool {:?} is not declared in provides_tools",
            tool.name
        ));
    }
    if tool.description.len() > MAX_DESCRIPTION_BYTES
        || tool
            .description
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(format!("tool {:?} has an invalid description", tool.name));
    }
    if !tool.input_schema.is_object() {
        return Err(format!(
            "tool {:?} input_schema must be a JSON object",
            tool.name
        ));
    }
    let encoded = serde_json::to_vec(&tool.input_schema)
        .map_err(|error| format!("tool {:?} input_schema: {error}", tool.name))?;
    if encoded.len() > MAX_TOOL_SCHEMA_BYTES {
        return Err(format!(
            "tool {:?} input_schema exceeds {MAX_TOOL_SCHEMA_BYTES} bytes",
            tool.name
        ));
    }
    Ok(())
}

/// Read one newline-terminated frame without ever buffering more than `limit` payload bytes.
fn read_frame<R: BufRead>(reader: &mut R, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let (consumed, complete) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if frame.is_empty() {
                    return Ok(None);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unterminated frame",
                ));
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(position) => {
                    if frame.len() + position > limit {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "frame exceeds the message limit",
                        ));
                    }
                    frame.extend_from_slice(&available[..position]);
                    (position + 1, true)
                }
                None => {
                    if frame.len() + available.len() > limit {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "frame exceeds the message limit",
                        ));
                    }
                    frame.extend_from_slice(available);
                    (available.len(), false)
                }
            }
        };
        reader.consume(consumed);
        if complete {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPluginManifest {
    name: Option<String>,
    version: Option<String>,
    manifest_version: Option<serde_yaml::Value>,
    description: Option<String>,
    kind: Option<String>,
    transport: Option<String>,
    entrypoint: Option<String>,
    capabilities: Option<Vec<String>>,
    provides_tools: Option<Vec<String>>,
    provides_hooks: Option<Vec<String>>,
    requires_env: Option<Vec<serde_yaml::Value>>,
    optional_env: Option<Vec<serde_yaml::Value>>,
    requires_auth: Option<Vec<String>>,
    provides_browser_providers: Option<Vec<String>>,
    provides_web_providers: Option<Vec<String>>,
    platforms: Option<Vec<String>>,
    provides_locales: Option<serde_yaml::Value>,
    oauth: Option<serde_yaml::Value>,
}

/// Parse one bounded `plugin.yaml` document from disk.
pub fn parse_manifest_file(path: &Path) -> Result<PluginManifest, PluginError> {
    let metadata = fs::metadata(path).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Malformed,
            format!("manifest {} unreadable: {error}", path.display()),
        )
    })?;
    if metadata.len() > MAX_PLUGIN_MANIFEST_BYTES as u64 {
        return Err(PluginError::new(
            PluginErrorCode::TooLarge,
            format!("manifest exceeds {MAX_PLUGIN_MANIFEST_BYTES} bytes"),
        ));
    }
    let input = fs::read_to_string(path).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Malformed,
            format!("manifest {} unreadable: {error}", path.display()),
        )
    })?;
    parse_manifest(&input)
}

/// Parse one bounded `plugin.yaml`-shaped manifest document.
pub fn parse_manifest(input: &str) -> Result<PluginManifest, PluginError> {
    if input.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::TooLarge,
            format!("manifest exceeds {MAX_PLUGIN_MANIFEST_BYTES} bytes"),
        ));
    }
    if input.trim().is_empty() {
        return Err(PluginError::new(
            PluginErrorCode::Malformed,
            "manifest is empty",
        ));
    }
    let raw: RawPluginManifest = serde_yaml::from_str(input).map_err(yaml_error)?;
    let name = raw.name.ok_or_else(|| missing("name"))?;
    validate_name(&name)?;
    let version = raw.version.ok_or_else(|| missing("version"))?;
    validate_version(&version)?;
    let manifest_version = parse_manifest_version(raw.manifest_version)?;
    let description = raw.description.ok_or_else(|| missing("description"))?;
    validate_description(&description)?;
    let kind = match raw.kind {
        Some(value) => PluginKind::parse(&value)?,
        None => PluginKind::Standalone,
    };
    let transport_raw = raw.transport.ok_or_else(|| missing("transport"))?;
    let transport = PluginTransport::parse(&transport_raw)?;
    let entrypoint = raw.entrypoint.ok_or_else(|| missing("entrypoint"))?;
    validate_entrypoint(&entrypoint)?;
    let capability_values = raw.capabilities.ok_or_else(|| missing("capabilities"))?;
    if capability_values.len() > MAX_CAPABILITIES {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            "capability list exceeds the bounded limit",
        ));
    }
    let mut capabilities = Vec::with_capacity(capability_values.len());
    for capability in capability_values {
        capabilities.push(PluginCapability::parse(&capability)?);
    }
    capabilities.sort();
    let provides_tools = raw.provides_tools.unwrap_or_default();
    let provides_hooks = raw.provides_hooks.unwrap_or_default();
    validate_surfaces(&provides_tools, "provides_tools")?;
    validate_surfaces(&provides_hooks, "provides_hooks")?;
    let requires_env = parse_env_entries(raw.requires_env.unwrap_or_default(), "requires_env")?;
    let optional_env = parse_env_entries(raw.optional_env.unwrap_or_default(), "optional_env")?;
    let requires_auth = raw.requires_auth.unwrap_or_default();
    let provides_browser_providers = raw.provides_browser_providers.unwrap_or_default();
    let provides_web_providers = raw.provides_web_providers.unwrap_or_default();
    let platforms = raw.platforms.unwrap_or_default();
    validate_surfaces(&requires_auth, "requires_auth")?;
    validate_surfaces(&provides_browser_providers, "provides_browser_providers")?;
    validate_surfaces(&provides_web_providers, "provides_web_providers")?;
    validate_surfaces(&platforms, "platforms")?;
    let (provides_locales, locale_metadata) = parse_provides_locales(raw.provides_locales);
    let (oauth, oauth_problems) = match raw.oauth {
        None => (Vec::new(), Vec::new()),
        Some(value) => match serde_json::to_value(&value) {
            Ok(oauth_value) => parse_oauth_clients(&json!({ "oauth": oauth_value })),
            Err(_) => (
                Vec::new(),
                vec!["oauth: must be a list of client entries".to_owned()],
            ),
        },
    };
    let manifest = PluginManifest {
        name,
        version,
        manifest_version,
        description,
        kind,
        transport,
        entrypoint,
        capabilities,
        provides_tools,
        provides_hooks,
        requires_env,
        optional_env,
        requires_auth,
        provides_browser_providers,
        provides_web_providers,
        platforms,
        provides_locales,
        locale_metadata,
        oauth,
        oauth_problems,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Parse `requires_env` / `optional_env`: a bare name or a config-UI metadata mapping
/// (`name`, `description`, `prompt`, `password`) as used by bundled manifests (`a2a`).
/// Inline values/secrets are refused.
fn parse_env_entries(
    values: Vec<serde_yaml::Value>,
    field: &str,
) -> Result<Vec<String>, PluginError> {
    if values.len() > MAX_ENV_ENTRIES {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            format!("{field} exceeds the bounded limit"),
        ));
    }
    let mut names = Vec::with_capacity(values.len());
    for value in values {
        match value {
            serde_yaml::Value::String(name) => {
                validate_env_name(&name)?;
                names.push(name);
            }
            serde_yaml::Value::Mapping(map) => {
                let carries_secret = ["value", "default", "secret"]
                    .iter()
                    .any(|key| map.contains_key(serde_yaml::Value::String((*key).to_owned())));
                if carries_secret {
                    return Err(PluginError::new(
                        PluginErrorCode::InlineSecret,
                        format!("{field} entries must be bare names, never inline values"),
                    ));
                }
                for key in map.keys() {
                    let key = key.as_str().unwrap_or_default();
                    if !matches!(key, "name" | "description" | "prompt" | "password") {
                        return Err(PluginError::new(
                            PluginErrorCode::InvalidValue,
                            format!("{field} metadata has unknown key {key:?}"),
                        ));
                    }
                }
                let name = map
                    .get(serde_yaml::Value::String("name".to_owned()))
                    .and_then(serde_yaml::Value::as_str)
                    .ok_or_else(|| {
                        PluginError::new(
                            PluginErrorCode::InvalidValue,
                            format!("{field} metadata entries must declare a string name"),
                        )
                    })?;
                if let Some(password) = map.get(serde_yaml::Value::String("password".to_owned())) {
                    if !matches!(password, serde_yaml::Value::Bool(_)) {
                        return Err(PluginError::new(
                            PluginErrorCode::InvalidValue,
                            format!("{field} metadata password must be a boolean"),
                        ));
                    }
                }
                validate_env_name(name)?;
                names.push(name.to_owned());
            }
            _ => {
                return Err(PluginError::new(
                    PluginErrorCode::InvalidValue,
                    format!("{field} entries must be strings or metadata mappings"),
                ));
            }
        }
    }
    Ok(names)
}

/// `plugins_manifest.parse_provides_locales`: entries are `"pl"` or
/// `{id: pl, endonym: Polski, rtl: false}`; ids are canonicalized, invalid/duplicate ones dropped.
fn parse_provides_locales(
    raw: Option<serde_yaml::Value>,
) -> (Vec<String>, BTreeMap<String, LocaleMetadata>) {
    let mut ids = Vec::new();
    let mut metadata = BTreeMap::new();
    let Some(raw) = raw else {
        return (ids, metadata);
    };
    if raw.is_null() {
        return (ids, metadata);
    }
    let items: Vec<serde_yaml::Value> = match raw {
        serde_yaml::Value::Sequence(items) => items,
        other => vec![other],
    };
    for item in items {
        let mut endonym: Option<String> = None;
        let mut rtl = false;
        let mut has_rtl = false;
        let lang_id = match &item {
            serde_yaml::Value::Mapping(map) => {
                if let Some(value) = map.get(serde_yaml::Value::String("endonym".to_owned())) {
                    if let Some(text) = value.as_str() {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            endonym = Some(trimmed.to_owned());
                        }
                    }
                }
                if let Some(value) = map.get(serde_yaml::Value::String("rtl".to_owned())) {
                    has_rtl = true;
                    rtl = python_truthy(value);
                }
                let id = map
                    .get(serde_yaml::Value::String("id".to_owned()))
                    .and_then(serde_yaml::Value::as_str)
                    .unwrap_or_default();
                normalize_language_id(id)
            }
            serde_yaml::Value::String(id) => normalize_language_id(id),
            _ => String::new(),
        };
        if !is_language_id(&lang_id) || ids.contains(&lang_id) {
            continue;
        }
        ids.push(lang_id.clone());
        if endonym.is_some() || has_rtl {
            metadata.insert(lang_id, LocaleMetadata { endonym, rtl });
        }
    }
    (ids, metadata)
}

fn python_truthy(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Null => false,
        serde_yaml::Value::Bool(flag) => *flag,
        serde_yaml::Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        serde_yaml::Value::String(text) => !text.is_empty(),
        serde_yaml::Value::Sequence(items) => !items.is_empty(),
        serde_yaml::Value::Mapping(map) => !map.is_empty(),
        serde_yaml::Value::Tagged(tagged) => python_truthy(&tagged.value),
    }
}

fn missing(field: &str) -> PluginError {
    PluginError::new(
        PluginErrorCode::MissingField,
        format!("missing required field {field:?}"),
    )
}

fn yaml_error(error: serde_yaml::Error) -> PluginError {
    let text = error.to_string();
    let code = if text.contains("unknown field") {
        PluginErrorCode::UnknownField
    } else if text.contains("missing field") {
        PluginErrorCode::MissingField
    } else {
        PluginErrorCode::Malformed
    };
    PluginError::new(code, format!("manifest: {text}"))
}

/// `manifest_version` versions the manifest file format: absent means v1, which stays supported
/// forever. Unlike the oracle (warning + load) this port refuses a newer file, because the fields
/// it does not understand may carry semantics that silence would corrupt.
fn parse_manifest_version(raw: Option<serde_yaml::Value>) -> Result<u32, PluginError> {
    let Some(value) = raw else {
        return Ok(1);
    };
    let number = value.as_u64().ok_or_else(|| {
        PluginError::new(
            PluginErrorCode::UnsupportedManifestVersion,
            "manifest_version must be a positive integer",
        )
    })?;
    if number == 0 || number > u64::from(SUPPORTED_MANIFEST_VERSION) {
        return Err(PluginError::new(
            PluginErrorCode::UnsupportedManifestVersion,
            format!(
                "manifest_version {number} is outside the supported range 1..={SUPPORTED_MANIFEST_VERSION}"
            ),
        ));
    }
    Ok(number as u32)
}

fn validate_manifest_version(version: u32) -> Result<(), PluginError> {
    if version == 0 || version > SUPPORTED_MANIFEST_VERSION {
        return Err(PluginError::new(
            PluginErrorCode::UnsupportedManifestVersion,
            format!(
                "manifest_version {version} is outside the supported range 1..={SUPPORTED_MANIFEST_VERSION}"
            ),
        ));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), PluginError> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name.as_bytes()[0].is_ascii_lowercase()
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
    {
        return Err(PluginError::new(
            PluginErrorCode::InvalidName,
            format!("invalid plugin name {name:?}"),
        ));
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), PluginError> {
    let valid = !version.is_empty()
        && version.len() <= MAX_VERSION_BYTES
        && version.as_bytes()[0].is_ascii_alphanumeric()
        && version.bytes().any(|byte| byte.is_ascii_digit())
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'));
    if !valid {
        return Err(PluginError::new(
            PluginErrorCode::InvalidVersion,
            format!("invalid version {version:?}"),
        ));
    }
    Ok(())
}

fn validate_description(description: &str) -> Result<(), PluginError> {
    if description.is_empty()
        || description.len() > MAX_DESCRIPTION_BYTES
        || description
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            "description is empty or contains forbidden control characters",
        ));
    }
    Ok(())
}

fn validate_entrypoint(entrypoint: &str) -> Result<(), PluginError> {
    if entrypoint.is_empty()
        || entrypoint.len() > MAX_ENTRYPOINT_BYTES
        || entrypoint.trim() != entrypoint
    {
        return Err(PluginError::new(
            PluginErrorCode::InvalidPath,
            "entrypoint must be a bounded relative path",
        ));
    }
    if entrypoint.contains('\\') || entrypoint.chars().any(char::is_control) {
        return Err(PluginError::new(
            PluginErrorCode::InvalidPath,
            "entrypoint contains a forbidden path character",
        ));
    }
    let path = Path::new(entrypoint);
    if path.is_absolute() || has_windows_prefix(entrypoint) {
        return Err(PluginError::new(
            PluginErrorCode::PathEscape,
            format!("entrypoint must be relative, got {entrypoint:?}"),
        ));
    }
    let mut depth = 0;
    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(PluginError::new(
                PluginErrorCode::PathEscape,
                "entrypoint contains a forbidden path component",
            ));
        };
        depth += 1;
        let part = part.to_str().ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::InvalidPath,
                "entrypoint is not valid UTF-8",
            )
        })?;
        if part.is_empty()
            || part.len() > MAX_PATH_COMPONENT_BYTES
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(PluginError::new(
                PluginErrorCode::InvalidPath,
                format!("entrypoint contains an invalid component {part:?}"),
            ));
        }
    }
    if depth == 0 || depth > MAX_ENTRYPOINT_DEPTH {
        return Err(PluginError::new(
            PluginErrorCode::InvalidPath,
            format!("entrypoint depth must be between 1 and {MAX_ENTRYPOINT_DEPTH}"),
        ));
    }
    if path.extension().and_then(|extension| extension.to_str()) != Some("py") {
        return Err(PluginError::new(
            PluginErrorCode::InvalidPath,
            "entrypoint must be a Python source file",
        ));
    }
    Ok(())
}

fn validate_surfaces(values: &[String], field: &str) -> Result<(), PluginError> {
    if values.len() > MAX_SURFACE_ENTRIES {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            format!("{field} exceeds the bounded limit"),
        ));
    }
    let mut seen = BTreeSet::new();
    for value in values {
        if value.is_empty()
            || value.len() > MAX_SURFACE_ID_BYTES
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')
            })
        {
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                format!("{field} contains an invalid identifier {value:?}"),
            ));
        }
        if !seen.insert(value.as_str()) {
            return Err(PluginError::new(
                PluginErrorCode::InvalidValue,
                format!("{field} contains a duplicate identifier {value:?}"),
            ));
        }
    }
    Ok(())
}

fn validate_env_name(name: &str) -> Result<(), PluginError> {
    if name.is_empty()
        || name.len() > MAX_ENV_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        || !(name.as_bytes()[0].is_ascii_uppercase() || name.as_bytes()[0] == b'_')
    {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            format!("invalid environment variable name {name:?}"),
        ));
    }
    Ok(())
}

fn has_windows_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || raw.starts_with("//")
}

fn validate_source_root(root: &Path) -> Result<(), PluginError> {
    let raw = root.to_str().ok_or_else(|| {
        PluginError::new(
            PluginErrorCode::InvalidValue,
            "source root is not valid UTF-8",
        )
    })?;
    if raw.is_empty()
        || raw.len() > MAX_SOURCE_ROOT_BYTES
        || raw.chars().any(char::is_control)
        || !root.is_absolute()
        || !source_root_prefix_allowed(root, raw)
        || root
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            format!("source root must be an absolute, traversal-free path: {raw:?}"),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn source_root_prefix_allowed(_root: &Path, raw: &str) -> bool {
    !has_windows_prefix(raw)
}

#[cfg(windows)]
fn source_root_prefix_allowed(root: &Path, _raw: &str) -> bool {
    matches!(
        root.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
            )
    )
}

fn ensure_within(root: &Path, relative: &str) -> Result<(), PluginError> {
    let candidate = root.join(relative);
    if !candidate.starts_with(root) {
        return Err(PluginError::new(
            PluginErrorCode::PathEscape,
            format!("entrypoint {relative:?} escapes the source root"),
        ));
    }
    Ok(())
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(max_chars.saturating_sub(3)).collect();
    truncated.push_str("...");
    truncated
}

/// A dashboard request served by a plugin's hosted router.
#[derive(Debug, Clone)]
pub struct PluginAsgiRequest {
    pub plugin: String,
    pub dashboard_dir: PathBuf,
    pub api_file: String,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub authenticated: bool,
    pub revision: String,
    pub timeout: Option<Duration>,
}

fn validate_relative_api_file(api_file: &str) -> Result<(), PluginHostError> {
    let path = Path::new(api_file);
    if api_file.is_empty()
        || api_file.len() > 256
        || api_file.chars().any(char::is_control)
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(PluginHostError::Config(
            "asgi api_file must be a traversal-free relative path".to_owned(),
        ));
    }
    Ok(())
}

pub const PLUGIN_RESTART_BUDGET: usize = 3;
pub const PLUGIN_RESTART_WINDOW_SECS: f64 = 600.0;

/// Deaths of one plugin host process, used to decide whether a restart is allowed and how long
/// the supervisor backs off first. Times are monotonic seconds supplied by the caller so tests are
/// deterministic.
#[derive(Debug, Clone)]
pub struct PluginRestartTracker {
    deaths: VecDeque<f64>,
}

impl Default for PluginRestartTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginRestartTracker {
    pub fn new() -> Self {
        Self {
            deaths: VecDeque::new(),
        }
    }

    pub fn deaths_in_window(&self) -> usize {
        self.deaths.len()
    }

    /// Record a death at `now_seconds`; drop deaths outside the window. Returns the backoff before
    /// relaunching, or `Err` with the death count once the budget is exceeded.
    pub fn record_death(&mut self, now_seconds: f64) -> Result<Duration, PluginRestartRefusal> {
        if !now_seconds.is_finite() {
            return Err(PluginRestartRefusal {
                deaths: self.deaths.len(),
            });
        }
        while let Some(oldest) = self.deaths.front().copied() {
            if now_seconds - oldest >= PLUGIN_RESTART_WINDOW_SECS {
                self.deaths.pop_front();
            } else {
                break;
            }
        }
        self.deaths.push_back(now_seconds);
        let deaths = self.deaths.len();
        if deaths > PLUGIN_RESTART_BUDGET {
            return Err(PluginRestartRefusal { deaths });
        }
        Ok(Duration::from_secs_f64(0.5 * deaths as f64))
    }

    /// Enabled plugin keys to relaunch when host exits while `culprit_loading` was being loaded.
    /// The culprit is skipped so one crashing plugin cannot take the rest down on every retry.
    pub fn restart_targets(enabled_keys: &[String], culprit_loading: Option<&str>) -> Vec<String> {
        let mut targets = Vec::new();
        for key in enabled_keys {
            if culprit_loading == Some(key.as_str()) {
                continue;
            }
            if !targets.iter().any(|existing| existing == key) {
                targets.push(key.clone());
            }
        }
        targets
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginRestartRefusal {
    pub deaths: usize,
}

impl Display for PluginRestartRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "plugin host exited {} times within {}s; refusing to restart",
            self.deaths, PLUGIN_RESTART_WINDOW_SECS
        )
    }
}

impl std::error::Error for PluginRestartRefusal {}

/// Request-local admission for a hosted dashboard route. The gateway decides whether the caller is
/// authenticated once (`from_route_guard`); only this boolean crosses to the plugin host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostedHttpAdmission {
    authenticated: bool,
}

impl HostedHttpAdmission {
    pub fn for_request(authenticated: bool) -> Self {
        Self { authenticated }
    }

    /// Run the gateway's route guard. A 401 response means "not admitted for this sensitive route"
    /// rather than an error; other statuses propagate.
    pub fn from_route_guard(guard: impl FnOnce() -> Result<(), u16>) -> Result<Self, u16> {
        match guard() {
            Ok(()) => Ok(Self {
                authenticated: true,
            }),
            Err(401) => Ok(Self {
                authenticated: false,
            }),
            Err(status) => Err(status),
        }
    }

    /// Sensitive-route check inside a cached app: the gateway's local guard runs first, and only a
    /// 401 falls back to the hosted admission flag.
    pub fn admitted(&self, route_guard: impl FnOnce() -> Result<(), u16>) -> Result<bool, u16> {
        match route_guard() {
            Ok(()) => Ok(true),
            Err(401) => Ok(self.authenticated),
            Err(status) => Err(status),
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }
}

pub const PLUGIN_HOST_PROCESS_ENV: &str = "HERMES_PLUGIN_HOST_PROCESS";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginIsolationMode {
    InProcess,
    Host,
}

/// `plugins.isolation`. Inside a hosted child (`HERMES_PLUGIN_HOST_PROCESS=1`) in-process is forced;
/// an unknown setting falls back to in-process.
pub fn plugin_isolation_mode(value: Option<&str>) -> PluginIsolationMode {
    if value == Some("1") {
        return PluginIsolationMode::InProcess;
    }
    match value {
        Some(raw) if raw.trim().to_ascii_lowercase().replace('-', "_") == "host" => {
            PluginIsolationMode::Host
        }
        _ => PluginIsolationMode::InProcess,
    }
}

pub fn plugin_isolation_mode_from_env() -> PluginIsolationMode {
    plugin_isolation_mode(std::env::var(PLUGIN_HOST_PROCESS_ENV).ok().as_deref())
}

pub const PLUGIN_PROFILE_EXTRACT_TIMEOUT_SECS: f64 = 60.0;
pub const PLUGIN_PROFILE_CACHE_VERSION: u32 = 1;

fn plugin_profile_cache_file(home: &Path, plugin_dir: &Path) -> Result<PathBuf, PluginHostError> {
    let resolved = fs::canonicalize(plugin_dir).map_err(|error| {
        PluginHostError::Config(format!(
            "cannot resolve plugin directory for profile cache: {error}"
        ))
    })?;
    let mut hasher = Sha256::new();
    hasher.update(resolved.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = resolved
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| PluginHostError::Config("plugin directory has no usable name".to_owned()))?;
    Ok(home
        .join("cache")
        .join("plugin_host")
        .join("model-providers")
        .join(format!("{name}-{hex}.json")))
}

fn profile_file_fingerprint(plugin_dir: &Path) -> Result<String, PluginHostError> {
    let mut entries: Vec<(String, u64, u128)> = Vec::new();
    collect_profile_files(plugin_dir, plugin_dir, &mut entries, 0)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    hasher.update(PLUGIN_PROFILE_CACHE_VERSION.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(
        std::env::current_exe()
            .unwrap_or_default()
            .to_string_lossy()
            .as_bytes(),
    );
    for (relative, size, mtime_ns) in entries {
        hasher.update(relative.as_bytes());
        hasher.update(b"|");
        hasher.update(size.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(mtime_ns.to_string().as_bytes());
        hasher.update(b"\n");
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn collect_profile_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, u64, u128)>,
    depth: usize,
) -> Result<(), PluginHostError> {
    if depth > MAX_PLUGIN_TREE_DEPTH {
        return Err(PluginHostError::Config(
            "plugin directory exceeds bounded depth for profile cache".to_owned(),
        ));
    }
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|error| PluginHostError::Config(format!("cannot list plugin directory: {error}")))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for child in children {
        let name = child.file_name().and_then(OsStr::to_str).unwrap_or("");
        if name == "__pycache__" || name == ".git" {
            continue;
        }
        let metadata = match fs::metadata(&child) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            collect_profile_files(root, &child, out, depth + 1)?;
        } else if metadata.is_file() {
            if out.len() >= MAX_PLUGIN_TREE_FILES {
                return Err(PluginHostError::Config(
                    "plugin directory exceeds bounded file count for profile cache".to_owned(),
                ));
            }
            let relative = child
                .strip_prefix(root)
                .map_err(|_| PluginHostError::Config("profile path escape".to_owned()))?;
            let mtime_ns = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            out.push((
                relative.to_string_lossy().into_owned(),
                metadata.len(),
                mtime_ns,
            ));
        }
    }
    Ok(())
}

pub fn plugin_profiles_cache_path(
    home: &Path,
    plugin_dir: &Path,
) -> Result<PathBuf, PluginHostError> {
    plugin_profile_cache_file(home, plugin_dir)
}

pub fn cached_plugin_profiles(home: &Path, plugin_dir: &Path, module_name: &str) -> Option<Value> {
    let fingerprint = profile_file_fingerprint(plugin_dir).ok()?;
    let path = plugin_profile_cache_file(home, plugin_dir).ok()?;
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_PLUGIN_MESSAGE_BYTES as u64 {
        return None;
    }
    let raw = fs::read(&path).ok()?;
    let document: Value = serde_json::from_slice(&raw).ok()?;
    if document.get("version").and_then(Value::as_u64)
        != Some(u64::from(PLUGIN_PROFILE_CACHE_VERSION))
        || document.get("fingerprint").and_then(Value::as_str) != Some(fingerprint.as_str())
        || document.get("module_name").and_then(Value::as_str) != Some(module_name)
    {
        return None;
    }
    document.get("payload").cloned()
}

/// Cache extracted model-provider profiles. A payload carrying an `error` key is never cached.
/// Returns `true` when written.
pub fn store_plugin_profiles(
    home: &Path,
    plugin_dir: &Path,
    module_name: &str,
    payload: &Value,
) -> Result<bool, PluginHostError> {
    if payload.get("error").is_some_and(|error| !error.is_null()) {
        return Ok(false);
    }
    let fingerprint = profile_file_fingerprint(plugin_dir)?;
    let path = plugin_profile_cache_file(home, plugin_dir)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            PluginHostError::Config(format!("cannot create profile cache: {error}"))
        })?;
    }
    let document = json!({
        "version": PLUGIN_PROFILE_CACHE_VERSION,
        "fingerprint": fingerprint,
        "module_name": module_name,
        "payload": payload,
    });
    let bytes = serde_json::to_vec(&document).map_err(|error| {
        PluginHostError::Config(format!("cannot encode profile cache: {error}"))
    })?;
    if bytes.len() > MAX_PLUGIN_MESSAGE_BYTES {
        return Err(PluginHostError::Config(
            "profile cache entry exceeds the bounded limit".to_owned(),
        ));
    }
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&temp, bytes)
        .map_err(|error| PluginHostError::Config(format!("cannot write profile cache: {error}")))?;
    fs::rename(&temp, &path)
        .map_err(|error| {
            let _ = fs::remove_file(&temp);
            PluginHostError::Config(format!("cannot publish profile cache: {error}"))
        })
        .map(|_| true)
}

// ---------------------------------------------------------------------------------------------
// Isolation audit
// ---------------------------------------------------------------------------------------------

pub const VERDICT_HOST: &str = "host";
pub const VERDICT_IN_PROCESS: &str = "in_process";
pub const VERDICT_PORTABLE: &str = "portable";

/// Top-level packages that are Hermes's own process state when imported by a plugin.
pub const HERMES_PACKAGES: &[&str] = &[
    "agent",
    "tools",
    "browser",
    "speech",
    "approval",
    "bots",
    "terminal_backends",
    "hermes_cli",
    "gateway",
    "cron",
    "providers",
    "plugins",
    "tui_gateway",
    "acp_adapter",
    "run_agent",
    "cli",
    "model_tools",
    "toolsets",
    "hermes_state",
    "hermes_constants",
    "hermes_logging",
    "hermes_time",
    "utils",
    "registration_lifecycle",
    "hermes_platform",
    "hermes_agent",
];

pub const HOST_UNSUPPORTED_CTX_METHODS: &[(&str, &str)] = &[
    (
        "register_login_backend",
        "browser-vault fills hold a server-local context manager",
    ),
    (
        "register_browser_page_backend",
        "browser-vault fill scripts carry credentials that stay in the Hermes process",
    ),
    (
        "register_platform",
        "platform adapters run on the gateway's event loop with native SDK clients",
    ),
    (
        "register_platform_handler",
        "the handler factory receives the platform's native SDK client",
    ),
    (
        "register_telegram_handler",
        "the handler factory receives the native Telegram Application",
    ),
    (
        "register_slack_action_handler",
        "the callback receives native slack_bolt ack/body objects",
    ),
    (
        "register_dashboard_auth_provider",
        "dashboard auth is owned by the launch process, not a profile",
    ),
    (
        "register_approval_transport",
        "approval transports hold the live approval request/response channel",
    ),
    (
        "post_message",
        "the returned handle is bound to the gateway's event loop and live adapter",
    ),
    (
        "apost_message",
        "the returned handle is bound to the gateway's event loop and live adapter",
    ),
    (
        "fork_session",
        "the returned handle tracks a fork thread of the live session agent in the Hermes process",
    ),
    (
        "post_card",
        "the card is admitted on the gateway's event loop into a session it owns",
    ),
    (
        "apost_card",
        "the card is admitted on the gateway's event loop into a session it owns",
    ),
];

pub const HOST_SKIPPED_CTX_METHODS: &[(&str, &str)] = &[(
    "register_cli_command",
    "`hermes <command>` subcommands are wired into the local CLI parser",
)];

pub const HOST_DEGRADED_HOOKS: &[(&str, &str)] = &[(
    "pre_gateway_dispatch",
    "receives the live gateway runner and session store",
)];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationReport {
    pub verdict: String,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
    pub ctx_methods: BTreeSet<String>,
}

impl IsolationReport {
    pub fn host_ready(&self) -> bool {
        self.verdict == VERDICT_HOST || self.verdict == VERDICT_PORTABLE
    }

    pub fn summary(&self) -> String {
        if self.verdict == VERDICT_PORTABLE {
            return "portable plugin (no Python): runs anywhere".to_owned();
        }
        if self.verdict == VERDICT_HOST {
            return "runs in the plugin host (plugins.isolation: host)".to_owned();
        }
        format!("in-process only: {}", self.reasons.join("; "))
    }

    pub fn to_value(&self) -> Value {
        json!({
            "verdict": self.verdict,
            "host_ready": self.host_ready(),
            "reasons": self.reasons,
            "notes": self.notes,
            "ctx_methods": self.ctx_methods.iter().collect::<Vec<_>>(),
        })
    }
}

/// Classify one plugin directory without importing it.
pub fn audit_plugin_dir(plugin_dir: &Path, manifest: Option<&PluginManifest>) -> IsolationReport {
    if !(plugin_dir.join("__init__.py").is_file()) {
        return IsolationReport {
            verdict: VERDICT_PORTABLE.to_owned(),
            reasons: Vec::new(),
            notes: Vec::new(),
            ctx_methods: BTreeSet::new(),
        };
    }
    let mut reasons: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut ctx_methods: BTreeSet<String> = BTreeSet::new();
    let parsed_manifest;
    let manifest = match manifest {
        Some(manifest) => Some(manifest),
        None => {
            parsed_manifest = parse_manifest_file(&plugin_dir.join("plugin.yaml")).ok();
            parsed_manifest.as_ref()
        }
    };
    let kind = manifest
        .map(|manifest| manifest.kind.as_str())
        .unwrap_or("");
    if kind == "platform" {
        reasons.push(
            "kind 'platform': gateway platform adapters run in the Hermes process".to_owned(),
        );
    }
    let dashboard = plugin_dir.join("dashboard");
    let dashboard_manifest = dashboard.join("manifest.json");
    if let Ok(metadata) = fs::metadata(&dashboard_manifest) {
        if metadata.is_file() && metadata.len() <= 256 * 1024 {
            if let Ok(source) = fs::read_to_string(&dashboard_manifest) {
                if source.contains("\"api\"") {
                    let mut api_source = String::new();
                    collect_dashboard_python(&dashboard, &mut api_source, 0, &mut 0);
                    if [
                        "StreamingResponse",
                        "EventSourceResponse",
                        ".websocket(",
                        "WebSocket",
                    ]
                    .iter()
                    .any(|marker| api_source.contains(marker))
                    {
                        reasons.push(
                            "dashboard backend API streams (SSE/websocket); the host bridge buffers responses"
                                .to_owned(),
                        );
                    } else {
                        notes.push(
                            "dashboard backend API is served through the plugin host (buffered responses)"
                                .to_owned(),
                        );
                    }
                }
            }
        }
    }
    let model_provider = kind == "model-provider";
    let mut files = Vec::new();
    collect_python_files(plugin_dir, plugin_dir, &mut files, 0);
    files.sort();
    let mut total_bytes: u64 = 0;
    for (relative, path) in files {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        total_bytes = total_bytes.saturating_add(metadata.len());
        if total_bytes > MAX_PLUGIN_TREE_BYTES {
            notes.push(format!(
                "{relative}: skipped (audit source budget exceeded)"
            ));
            break;
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        let source = source.strip_prefix('\u{feff}').unwrap_or(&source);
        scan_python_source(
            &relative,
            source,
            model_provider,
            &mut reasons,
            &mut notes,
            &mut ctx_methods,
        );
    }
    dedupe_strings(&mut reasons);
    dedupe_strings(&mut notes);
    let verdict = if reasons.is_empty() {
        VERDICT_HOST
    } else {
        VERDICT_IN_PROCESS
    };
    IsolationReport {
        verdict: verdict.to_owned(),
        reasons,
        notes,
        ctx_methods,
    }
}

fn dedupe_strings(items: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

fn collect_python_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>, depth: usize) {
    if depth > MAX_PLUGIN_TREE_DEPTH || out.len() >= MAX_PLUGIN_TREE_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if name.starts_with('.')
                || matches!(
                    name,
                    "tests" | "test" | "__pycache__" | "node_modules" | "venv" | "docs"
                )
                || (name == ".venv")
            {
                continue;
            }
            dirs.push(path);
        } else if file_type.is_file()
            && name.ends_with(".py")
            && !name.starts_with("test_")
            && name != "conftest.py"
        {
            files.push(path);
        }
    }
    dirs.sort();
    files.sort();
    for file in files {
        if let Ok(relative) = file.strip_prefix(root) {
            out.push((relative.to_string_lossy().into_owned(), file));
        }
    }
    for child in dirs {
        collect_python_files(root, &child, out, depth + 1);
    }
}

fn collect_dashboard_python(dir: &Path, out: &mut String, depth: usize, files: &mut usize) {
    if depth > MAX_PLUGIN_TREE_DEPTH
        || *files >= MAX_PLUGIN_TREE_FILES
        || out.len() > 8 * 1024 * 1024
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_dashboard_python(&path, out, depth + 1, files);
        } else if file_type.is_file() && path.extension().and_then(OsStr::to_str) == Some("py") {
            *files += 1;
            if let Ok(source) = fs::read_to_string(&path) {
                if out.len() + source.len() <= 8 * 1024 * 1024 {
                    out.push_str(&source);
                    out.push('\n');
                }
            }
        }
    }
}

fn unsupported_ctx_reason(method: &str) -> Option<&'static str> {
    HOST_UNSUPPORTED_CTX_METHODS
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, reason)| *reason)
}

fn skipped_ctx_reason(method: &str) -> Option<&'static str> {
    HOST_SKIPPED_CTX_METHODS
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, reason)| *reason)
}

fn degraded_hook_reason(hook: &str) -> Option<&'static str> {
    HOST_DEGRADED_HOOKS
        .iter()
        .find(|(name, _)| *name == hook)
        .map(|(_, reason)| *reason)
}

fn is_hermes_module(module: &str) -> bool {
    module
        .split('.')
        .next()
        .is_some_and(|root| HERMES_PACKAGES.contains(&root))
}

fn strip_python_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == active {
                quote = None;
            }
        } else if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
        } else if byte == b'#' {
            return &line[..index];
        }
        index += 1;
    }
    line
}

fn parse_import_line(line: &str, aliases: &mut BTreeMap<String, String>) {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("import ") {
        for part in rest.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let mut pieces = part.split_whitespace();
            let Some(module) = pieces.next() else {
                continue;
            };
            let alias = match (pieces.next(), pieces.next()) {
                (Some("as"), Some(name)) => Some(name.to_owned()),
                _ => None,
            };
            if !is_hermes_module(module) {
                continue;
            }
            match alias {
                Some(name) => {
                    aliases.insert(name, module.to_owned());
                }
                None => {
                    let root = module.split('.').next().unwrap_or(module);
                    aliases.insert(root.to_owned(), root.to_owned());
                }
            }
        }
    } else if let Some(rest) = trimmed.strip_prefix("from ") {
        if trimmed.starts_with("from .") {
            return;
        }
        let Some((module, names)) = rest.split_once(" import ") else {
            return;
        };
        let module = module.trim();
        if !is_hermes_module(module) {
            return;
        }
        let names = names.trim().trim_start_matches('(').trim_end_matches(')');
        for item in names.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let mut pieces = item.split_whitespace();
            let Some(name) = pieces.next() else {
                continue;
            };
            if name == "*" {
                continue;
            }
            let local = match (pieces.next(), pieces.next()) {
                (Some("as"), Some(alias)) => alias.to_owned(),
                _ => name.to_owned(),
            };
            aliases.insert(local, format!("{module}.{name}"));
        }
    }
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn parse_chain(text: &str, start: usize) -> (Vec<String>, usize) {
    let bytes = text.as_bytes();
    let mut index = start;
    let mut segments = Vec::new();
    loop {
        if index >= bytes.len() || !is_ident_start(bytes[index]) {
            break;
        }
        let begin = index;
        index += 1;
        while index < bytes.len() && is_ident_continue(bytes[index]) {
            index += 1;
        }
        segments.push(text[begin..index].to_owned());
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
        } else {
            break;
        }
    }
    (segments, index)
}

fn resolve_chain(segments: &[String], aliases: &BTreeMap<String, String>) -> Option<String> {
    let first = segments.first()?;
    if let Some(base) = aliases.get(first) {
        if segments.len() == 1 {
            return Some(base.clone());
        }
        let mut resolved = base.clone();
        for segment in &segments[1..] {
            resolved.push('.');
            resolved.push_str(segment);
        }
        Some(resolved)
    } else {
        None
    }
}

fn resolve_chain_text(text: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
    let trimmed = text.trim();
    let (segments, end) = parse_chain(trimmed, 0);
    if segments.is_empty() || trimmed[end..].trim() != "" {
        return None;
    }
    resolve_chain(&segments, aliases)
}

fn quoted_string_at(text: &str, mut index: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let quote = *bytes.get(index)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    index += 1;
    let mut value = String::new();
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            index += 1;
            if index < bytes.len() {
                value.push(bytes[index] as char);
                index += 1;
            }
            continue;
        }
        if byte == quote {
            return Some((value, index + 1));
        }
        value.push(byte as char);
        index += 1;
    }
    None
}

fn find_assignment_lhs(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut index = 0;
    let mut quote = None;
    let mut depth = 0i32;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'=' if depth == 0 => {
                let previous = index.checked_sub(1).map(|i| bytes[i]);
                let next = bytes.get(index + 1).copied();
                if matches!(previous, Some(b'=' | b'!' | b'<' | b'>' | b':')) {
                    index += 1;
                    continue;
                }
                if matches!(next, Some(b'=')) {
                    index += 2;
                    continue;
                }
                let prefix = line[..index].trim();
                let prefix = prefix
                    .strip_suffix('+')
                    .or_else(|| prefix.strip_suffix('-'))
                    .or_else(|| prefix.strip_suffix('*'))
                    .or_else(|| prefix.strip_suffix('/'))
                    .unwrap_or(prefix)
                    .trim();
                return Some(prefix.to_owned());
            }
            b'+' | b'-' | b'*' | b'/' if depth == 0 && bytes.get(index + 1) == Some(&b'=') => {
                let previous = index.checked_sub(1).map(|i| bytes[i]);
                if matches!(previous, Some(b'=' | b'!' | b'<' | b'>' | b':')) {
                    index += 1;
                    continue;
                }
                return Some(line[..index].trim().to_owned());
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn scan_python_source(
    relative: &str,
    source: &str,
    model_provider: bool,
    reasons: &mut Vec<String>,
    notes: &mut Vec<String>,
    ctx_methods: &mut BTreeSet<String>,
) {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut class: Option<(String, usize)> = None;
    for (line_index, raw_line) in source.lines().enumerate() {
        let line_number = line_index + 1;
        let line = strip_python_comment(raw_line);
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with("class ") {
            let name = trimmed[6..]
                .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .next()
                .unwrap_or("")
                .to_owned();
            class = Some((name, indent));
        } else if class
            .as_ref()
            .is_some_and(|(_, class_indent)| indent <= *class_indent && !trimmed.starts_with('@'))
        {
            class = None;
        }
        if model_provider && trimmed.starts_with("def create_client(") {
            if let Some((class_name, class_indent)) = &class {
                if indent > *class_indent {
                    reasons.push(format!(
                        "{relative}:{line_number} {class_name}.create_client() returns a live SDK client (model-provider profiles cross the host as data + methods)"
                    ));
                }
            }
        }
        parse_import_line(line, &mut aliases);
        if let Some(lhs) = find_assignment_lhs(line) {
            if lhs.contains('.') {
                if let Some(resolved) = resolve_chain_text(&lhs, &aliases) {
                    reasons.push(format!(
                        "{relative}:{line_number} patches {resolved} (a Hermes module attribute; the host's copy is not the one Hermes runs)"
                    ));
                }
            }
        }
        // Calls: attribute or name followed by `(`.
        let bytes = line.as_bytes();
        let mut index = 0;
        let mut quote = None;
        while index < bytes.len() {
            let byte = bytes[index];
            if let Some(active) = quote {
                if byte == b'\\' {
                    index += 2;
                    continue;
                }
                if byte == active {
                    quote = None;
                }
                index += 1;
                continue;
            }
            if byte == b'\'' || byte == b'"' {
                quote = Some(byte);
                index += 1;
                continue;
            }
            if is_ident_start(byte) {
                let (segments, end) = parse_chain(line, index);
                let mut probe = end;
                while probe < bytes.len() && bytes[probe].is_ascii_whitespace() {
                    probe += 1;
                }
                if probe < bytes.len() && bytes[probe] == b'(' && !segments.is_empty() {
                    let method = segments.last().cloned().unwrap_or_default();
                    let resolved = resolve_chain(&segments, &aliases);
                    if method == "setattr" && segments.len() == 1 {
                        let rest = &line[probe + 1..];
                        let trimmed_rest = rest.trim_start();
                        let offset = line.len() - trimmed_rest.len();
                        let (arg_segments, arg_end) = parse_chain(line, offset);
                        let after = line[arg_end..].trim_start();
                        if !arg_segments.is_empty()
                            && (after.starts_with(',') || after.starts_with(')'))
                        {
                            if let Some(owner) = resolve_chain(&arg_segments, &aliases) {
                                reasons.push(format!(
                                    "{relative}:{line_number} setattr() on {owner} (patches a Hermes module)"
                                ));
                            }
                        }
                    }
                    if let Some(description) = unsupported_ctx_reason(&method) {
                        reasons.push(format!(
                            "{relative}:{line_number} ctx.{method}(): {description}"
                        ));
                    } else if let Some(description) = skipped_ctx_reason(&method) {
                        notes.push(format!(
                            "ctx.{method}() is skipped in the host ({description})"
                        ));
                    }
                    if method.starts_with("register_")
                        || matches!(
                            method.as_str(),
                            "subscribe" | "dispatch_tool" | "inject_message" | "emit"
                        )
                    {
                        ctx_methods.insert(method.clone());
                    }
                    if method == "register_hook" {
                        if let Some((hook, _)) = quoted_string_at(line, probe + 1) {
                            if let Some(reason) = degraded_hook_reason(&hook) {
                                notes.push(format!(
                                    "hook {hook} {reason}; those fields are placeholders in the host"
                                ));
                            }
                        }
                    }
                    if let Some(target) = resolved {
                        if let Some((module, attr)) = target.rsplit_once('.') {
                            let model_provider_contract = model_provider
                                && attr == "register_provider"
                                && (module == "providers" || module.ends_with(".providers"));
                            let direct = matches!(
                                (module, attr),
                                ("tools.registry", "register" | "deregister")
                                    | ("gateway.platform_registry", "register")
                                    | ("providers", "register_provider")
                            ) || (module.ends_with("_registry")
                                && matches!(attr, "register" | "register_provider"));
                            if direct && !model_provider_contract {
                                reasons.push(format!(
                                    "{relative}:{line_number} calls {target}() directly instead of through ctx (registers in the host, not in Hermes)"
                                ));
                            }
                        }
                    }
                }
                index = end.max(index + 1);
                continue;
            }
            index += 1;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Scoped plugin contributions
// ---------------------------------------------------------------------------------------------

pub const SYSTEM_PROMPT_SECTION_POSITIONS: &[&str] = &["after_memory"];
pub const DEFAULT_SYSTEM_PROMPT_SECTION_MAX_CHARS: usize = 4_000;
pub const MAX_SYSTEM_PROMPT_SECTION_CHARS: usize = 4_000;
pub const MAX_SYSTEM_PROMPT_SECTIONS: usize = 32;
pub const MAX_SYSTEM_PROMPT_SECTIONS_TOTAL_CHARS: usize = 8_000;
pub const SYSTEM_PROMPT_SECTION_HEADING_PREFIX: &str = "## Plugin Context: ";
pub const PLUGIN_SECTIONS_START: &str = "<!-- hermes-plugin-sections:start -->";
pub const PLUGIN_SECTIONS_END: &str = "<!-- hermes-plugin-sections:end -->";

pub const VALID_MIDDLEWARE_KINDS: &[&str] = &[
    "tool_request",
    "tool_execution",
    "llm_request",
    "llm_execution",
];

pub const HOST_OBJECT_BASES: &[&str] = &[
    "image_gen_provider",
    "video_gen_provider",
    "web_search_provider",
    "browser_provider",
    "terminal_environment_provider",
    "secret_source",
    "tts_provider",
    "transcription_provider",
    "delegation_provider",
    "context_engine",
    "context_reference",
    "memory_provider",
];

pub const HOST_REMOTE_FACADES: &[&str] = &[
    "state",
    "llm",
    "platform_actions",
    "subagent_lifecycle",
    "delegation_backends",
];

pub const BUILTIN_TERMINAL_ENVIRONMENTS: &[&str] = &[
    "local",
    "docker",
    "modal",
    "managed_modal",
    "daytona",
    "vercel_sandbox",
    "ssh",
];

pub const BUILTIN_TTS_PROVIDERS: &[&str] = &[
    "edge",
    "elevenlabs",
    "openai",
    "minimax",
    "xai",
    "mistral",
    "gemini",
    "neutts",
    "kittentts",
    "piper",
    "deepinfra",
];

pub const BUILTIN_TRANSCRIPTION_PROVIDERS: &[&str] = &[
    "local",
    "local_command",
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
    "gemini",
];

pub const BUILTIN_AUXILIARY_TASKS: &[&str] = &[
    "vision",
    "compression",
    "approval",
    "mcp",
    "title_generation",
    "review",
    "memory_query_rewrite",
    "tts_audio_tags",
    "voice_chat",
    "triage_specifier",
    "kanban_decomposer",
    "profile_describer",
    "curator",
    "group_router",
];

pub const INHERITABLE_CORE_BLOCKS: &[&str] = &["background_review", "curator"];

/// Platforms core ships an adapter for (static `Platform` values plus bundled platform plugins).
pub const CORE_SHIPPED_PLATFORMS: &[&str] = &[
    "local",
    "telegram",
    "discord",
    "whatsapp",
    "whatsapp_cloud",
    "slack",
    "signal",
    "mattermost",
    "matrix",
    "email",
    "sms",
    "api_server",
    "webhook",
    "msgraph_webhook",
    "bluebubbles",
    "relay",
    "a2a",
    "buzz",
    "google_chat",
    "irc",
    "line",
    "ntfy",
    "photon",
    "raft",
    "simplex",
    "teams",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginContributionError {
    ToolOverrideNotAllowed {
        plugin: String,
        plugin_id: String,
        tool: String,
    },
    InvalidValue(String),
    Duplicate(String),
}

impl Display for PluginContributionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ToolOverrideNotAllowed {
                plugin,
                plugin_id,
                tool,
            } => write!(
                formatter,
                "Plugin {plugin:?} cannot override built-in tool {tool:?}. Set \
                 plugins.entries.{plugin_id}.allow_tool_override: true in config.yaml to allow this \
                 plugin to replace built-in tools."
            ),
            Self::InvalidValue(message) => formatter.write_str(message),
            Self::Duplicate(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for PluginContributionError {}

/// Identity and grants of one plugin registering through its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginContributor {
    /// Profile scope key for this plugin instance (e.g. a canonical home path).
    pub profile_scope: String,
    /// Canonical plugin id used for ownership, leases, and the forced event namespace.
    pub plugin_id: String,
    pub manifest_name: String,
    pub bundled: bool,
    /// Operator opt-in `plugins.entries.<id>.allow_tool_override`.
    pub allow_tool_override: bool,
    /// Catalog tier recorded by the installer (`verified`/`official` admits restricted backends).
    pub catalog_tier: Option<String>,
}

impl PluginContributor {
    pub fn new(
        profile_scope: impl Into<String>,
        plugin_id: impl Into<String>,
        manifest_name: impl Into<String>,
    ) -> Self {
        Self {
            profile_scope: profile_scope.into(),
            plugin_id: plugin_id.into(),
            manifest_name: manifest_name.into(),
            bundled: false,
            allow_tool_override: false,
            catalog_tier: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginToolSpec {
    pub name: String,
    pub toolset: String,
    pub schema: Value,
    pub description: String,
    pub emoji: String,
    pub override_builtin: bool,
    pub default_platforms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginToolEntry {
    pub spec: PluginToolSpec,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlatformContribution {
    pub name: String,
    pub label: String,
    pub adapter_factory: Option<String>,
    pub check_fn: Option<String>,
    pub validate_config: Option<String>,
    pub required_env: Vec<String>,
    pub install_hint: String,
    pub setup_fn: Option<String>,
    pub emoji: String,
    pub allowed_users_env: Vec<String>,
    pub platform_hint: String,
    pub ensure_deps_fn: Option<String>,
    pub trusted_inbound: bool,
    pub extra: BTreeMap<String, Value>,
}

impl PlatformContribution {
    pub fn new(name: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            adapter_factory: None,
            check_fn: None,
            validate_config: None,
            required_env: Vec::new(),
            install_hint: String::new(),
            setup_fn: None,
            emoji: String::new(),
            allowed_users_env: Vec::new(),
            platform_hint: String::new(),
            ensure_deps_fn: None,
            trusted_inbound: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlatformEntry {
    pub contribution: PlatformContribution,
    pub plugin_name: String,
    pub plugin_scope: String,
    pub plugin_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlatformHandlerEntry {
    pub platform: String,
    pub factory: String,
    pub plugin_name: String,
    pub plugin_scope: String,
    pub plugin_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlackActionHandlerEntry {
    pub action_id: String,
    pub callback: String,
    pub plugin_name: String,
    pub plugin_scope: String,
    pub plugin_id: String,
}

/// An anonymous plugin object crossing the Rust/Python seam: the caller supplies the type check
/// result and the registry owns the policy.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginObject {
    pub type_ok: bool,
    pub name: Option<String>,
    pub payload: Value,
}

impl PluginObject {
    pub fn typed(name: impl Into<String>, payload: Value) -> Self {
        Self {
            type_ok: true,
            name: Some(name.into()),
            payload,
        }
    }

    pub fn wrong_type(payload: Value) -> Self {
        Self {
            type_ok: false,
            name: None,
            payload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderKind {
    LoginBackend,
    BrowserPageBackend,
    ImageGenProvider,
    VideoGenProvider,
    WebSearchProvider,
    BrowserProvider,
    TerminalEnvironmentProvider,
    SecretSource,
    TtsProvider,
    TranscriptionProvider,
    DelegationProvider,
}

impl ProviderKind {
    pub fn all() -> &'static [ProviderKind] {
        &[
            Self::LoginBackend,
            Self::BrowserPageBackend,
            Self::ImageGenProvider,
            Self::VideoGenProvider,
            Self::WebSearchProvider,
            Self::BrowserProvider,
            Self::TerminalEnvironmentProvider,
            Self::SecretSource,
            Self::TtsProvider,
            Self::TranscriptionProvider,
            Self::DelegationProvider,
        ]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoginBackend => "login_backend",
            Self::BrowserPageBackend => "browser_page_backend",
            Self::ImageGenProvider => "image_gen_provider",
            Self::VideoGenProvider => "video_gen_provider",
            Self::WebSearchProvider => "web_search_provider",
            Self::BrowserProvider => "browser_provider",
            Self::TerminalEnvironmentProvider => "terminal_environment_provider",
            Self::SecretSource => "secret_source",
            Self::TtsProvider => "tts_provider",
            Self::TranscriptionProvider => "transcription_provider",
            Self::DelegationProvider => "delegation_provider",
        }
    }

    /// Warning label from `plugins_registrars._SCOPED_PROVIDER_REGISTRARS`.
    pub fn label(self) -> &'static str {
        match self {
            Self::LoginBackend => "login backend",
            Self::BrowserPageBackend => "browser page backend",
            Self::ImageGenProvider => "image_gen provider",
            Self::VideoGenProvider => "video_gen provider",
            Self::WebSearchProvider => "web provider",
            Self::BrowserProvider => "browser provider",
            Self::TerminalEnvironmentProvider => "terminal environment provider",
            Self::SecretSource => "secret source",
            Self::TtsProvider => "TTS provider",
            Self::TranscriptionProvider => "transcription provider",
            Self::DelegationProvider => "delegation provider",
        }
    }

    pub fn article(self) -> &'static str {
        match self {
            Self::ImageGenProvider => "an",
            _ => "a",
        }
    }

    pub fn base_name(self) -> &'static str {
        match self {
            Self::LoginBackend => "LoginBackend",
            Self::BrowserPageBackend => "BrowserPageBackend",
            Self::ImageGenProvider => "ImageGenProvider",
            Self::VideoGenProvider => "VideoGenProvider",
            Self::WebSearchProvider => "WebSearchProvider",
            Self::BrowserProvider => "BrowserProvider",
            Self::TerminalEnvironmentProvider => "TerminalEnvironmentProvider",
            Self::SecretSource => "SecretSource",
            Self::TtsProvider => "TTSProvider",
            Self::TranscriptionProvider => "TranscriptionProvider",
            Self::DelegationProvider => "DelegationProvider",
        }
    }

    pub fn registrar_method(self) -> &'static str {
        match self {
            Self::LoginBackend => "register_login_backend",
            Self::BrowserPageBackend => "register_browser_page_backend",
            Self::ImageGenProvider => "register_image_gen_provider",
            Self::VideoGenProvider => "register_video_gen_provider",
            Self::WebSearchProvider => "register_web_search_provider",
            Self::BrowserProvider => "register_browser_provider",
            Self::TerminalEnvironmentProvider => "register_terminal_environment_provider",
            Self::SecretSource => "register_secret_source",
            Self::TtsProvider => "register_tts_provider",
            Self::TranscriptionProvider => "register_transcription_provider",
            Self::DelegationProvider => "register_delegation_provider",
        }
    }

    pub fn registry_module(self) -> &'static str {
        match self {
            Self::LoginBackend => "agent.vault_backend_registry",
            Self::BrowserPageBackend => "agent.browser_page_registry",
            Self::ImageGenProvider => "agent.image_gen_registry",
            Self::VideoGenProvider => "agent.video_gen_registry",
            Self::WebSearchProvider => "agent.web_search_registry",
            Self::BrowserProvider => "agent.browser_registry",
            Self::TerminalEnvironmentProvider => "agent.terminal_env_registry",
            Self::SecretSource => "agent.secret_sources.registry",
            Self::TtsProvider => "agent.tts_registry",
            Self::TranscriptionProvider => "agent.transcription_registry",
            Self::DelegationProvider => "agent.delegation_registry",
        }
    }

    pub fn base_class(self) -> &'static str {
        match self {
            Self::LoginBackend => "agent.vault_backends.base:LoginBackend",
            Self::BrowserPageBackend => "agent.browser_page_backend:BrowserPageBackend",
            Self::ImageGenProvider => "agent.image_gen_provider:ImageGenProvider",
            Self::VideoGenProvider => "agent.video_gen_provider:VideoGenProvider",
            Self::WebSearchProvider => "agent.web_search_provider:WebSearchProvider",
            Self::BrowserProvider => "agent.browser_provider:BrowserProvider",
            Self::TerminalEnvironmentProvider => {
                "agent.terminal_env_provider:TerminalEnvironmentProvider"
            }
            Self::SecretSource => "agent.secret_sources.base:SecretSource",
            Self::TtsProvider => "agent.tts_provider:TTSProvider",
            Self::TranscriptionProvider => "agent.transcription_provider:TranscriptionProvider",
            Self::DelegationProvider => "agent.delegation_provider:DelegationProvider",
        }
    }

    pub fn normalize(self, raw: &str) -> String {
        match self {
            Self::LoginBackend | Self::SecretSource => raw.to_owned(),
            Self::TerminalEnvironmentProvider
            | Self::TtsProvider
            | Self::TranscriptionProvider
            | Self::DelegationProvider => raw.trim().to_ascii_lowercase(),
            Self::BrowserPageBackend
            | Self::ImageGenProvider
            | Self::VideoGenProvider
            | Self::WebSearchProvider
            | Self::BrowserProvider => raw.trim().to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEntry {
    pub kind: ProviderKind,
    pub name: String,
    pub object: PluginObject,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DashboardAuthProviderEntry {
    pub name: String,
    pub display_name: String,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HookEntry {
    pub hook: String,
    pub callback: String,
    pub hold_stream: bool,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MiddlewareEntry {
    pub kind: String,
    pub callback: String,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PluginSectionContent {
    Text(String),
    Callable(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SystemPromptSectionEntry {
    pub id: String,
    pub content: PluginSectionContent,
    pub position: String,
    pub max_chars: usize,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuxiliaryTaskEntry {
    pub key: String,
    pub display_name: String,
    pub description: String,
    pub defaults: Value,
    pub inherit_from: Option<String>,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_key: String,
    pub plugin_name: String,
}

/// Optional pack metadata supplied for one language id when scanning a `locales/` directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocaleMetadata {
    pub endonym: Option<String>,
    pub rtl: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocaleEntry {
    pub lang: String,
    pub surface: String,
    pub messages: BTreeMap<String, String>,
    /// Optional native language name declared by the pack's manifest metadata.
    pub endonym: Option<String>,
    /// Whether the language is right-to-left (`metadata[id].rtl`).
    pub rtl: bool,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginSubscription {
    pub event: String,
    pub callback: String,
    pub plugin_scope: String,
    pub plugin_id: String,
    pub plugin_name: String,
}

/// Profile-scoped contribution registry implementing the lease/ownership rules of
/// `hermes_cli/plugins_context.py`: registrations are keyed by profile scope and plugin id, unload
/// removes only that plugin's entries, and a displaced entry is visible again once the entry above
/// it is removed.
#[derive(Debug, Default)]
pub struct PluginContributionRegistry {
    launch_scope: String,
    warnings: Vec<String>,
    tools: BTreeMap<(String, String), Vec<PluginToolEntry>>,
    builtin_tools: BTreeSet<String>,
    platforms: BTreeMap<(String, String), Vec<PlatformEntry>>,
    plugin_platform_names: BTreeSet<String>,
    platform_handlers: Vec<PlatformHandlerEntry>,
    slack_action_handlers: Vec<SlackActionHandlerEntry>,
    dashboard_auth_providers: BTreeMap<String, DashboardAuthProviderEntry>,
    providers: BTreeMap<(ProviderKind, String, String), Vec<ProviderEntry>>,
    hooks: Vec<HookEntry>,
    middleware: Vec<MiddlewareEntry>,
    sections: BTreeMap<String, SystemPromptSectionEntry>,
    auxiliary_tasks: BTreeMap<String, AuxiliaryTaskEntry>,
    locales: BTreeMap<(String, String, String), Vec<LocaleEntry>>,
    redaction_patterns: Vec<(String, String)>,
    subscriptions: Vec<PluginSubscription>,
}

impl PluginContributionRegistry {
    pub fn new(launch_scope: impl Into<String>) -> Self {
        Self {
            launch_scope: launch_scope.into(),
            ..Self::default()
        }
    }

    pub fn launch_scope(&self) -> &str {
        &self.launch_scope
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn drain_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn warn(&mut self, message: String) {
        self.warnings.push(message);
    }

    fn is_owner(contributor: &PluginContributor, scope: &str, plugin_id: &str) -> bool {
        contributor.profile_scope == scope && contributor.plugin_id == plugin_id
    }

    // -- tools --------------------------------------------------------------------------------

    /// Mark a core tool name as pre-existing (built-in) for shadow/override decisions.
    pub fn seed_builtin_tool(&mut self, name: impl Into<String>) {
        self.builtin_tools.insert(name.into());
    }

    pub fn register_tool(
        &mut self,
        contributor: &PluginContributor,
        spec: PluginToolSpec,
    ) -> Result<bool, PluginContributionError> {
        validate_bounded_field("tool name", &spec.name, 128)?;
        if !spec
            .name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
        {
            return Err(PluginContributionError::InvalidValue(format!(
                "invalid tool name {:?}",
                spec.name
            )));
        }
        validate_bounded_field("toolset", &spec.toolset, 128)?;
        if !spec.schema.is_object() {
            return Err(PluginContributionError::InvalidValue(
                "tool schema must be a JSON object".to_owned(),
            ));
        }
        let encoded = serde_json::to_vec(&spec.schema).unwrap_or_default();
        if encoded.len() > MAX_TOOL_SCHEMA_BYTES {
            return Err(PluginContributionError::InvalidValue(
                "tool schema exceeds the bounded limit".to_owned(),
            ));
        }
        for platform in &spec.default_platforms {
            validate_bounded_field("default platform", platform, 64)?;
        }
        if spec.override_builtin && !contributor.bundled && !contributor.allow_tool_override {
            return Err(PluginContributionError::ToolOverrideNotAllowed {
                plugin: contributor.manifest_name.clone(),
                plugin_id: contributor.plugin_id.clone(),
                tool: spec.name.clone(),
            });
        }
        let key = (contributor.profile_scope.clone(), spec.name.clone());
        let existing_owned = self
            .tools
            .get(&key)
            .and_then(|stack| stack.last())
            .is_some_and(|entry| {
                Self::is_owner(contributor, &entry.plugin_scope, &entry.plugin_id)
            });
        let existing_other = self.tools.get(&key).is_some_and(|stack| !stack.is_empty());
        if !spec.override_builtin
            && !existing_owned
            && (self.builtin_tools.contains(&spec.name) || existing_other)
        {
            self.warn(format!(
                "Plugin {} tried to shadow global tool {} without override=True",
                contributor.manifest_name, spec.name
            ));
            return Ok(false);
        }
        self.tools.entry(key).or_default().push(PluginToolEntry {
            spec,
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
            plugin_name: contributor.manifest_name.clone(),
        });
        Ok(true)
    }

    pub fn resolve_tool(&self, scope: &str, name: &str) -> Option<&PluginToolEntry> {
        self.tools
            .get(&(scope.to_owned(), name.to_owned()))
            .and_then(|stack| stack.last())
    }

    pub fn tool_names(&self, scope: &str) -> Vec<String> {
        self.tools
            .iter()
            .filter(|((entry_scope, _), stack)| entry_scope == scope && !stack.is_empty())
            .map(|((_, name), _)| name.clone())
            .collect()
    }

    // -- platforms ----------------------------------------------------------------------------

    pub fn register_platform(
        &mut self,
        contributor: &PluginContributor,
        contribution: PlatformContribution,
    ) -> Result<bool, PluginContributionError> {
        validate_bounded_field("platform name", &contribution.name, 64)?;
        validate_bounded_field("platform label", &contribution.label, 128)?;
        for key in contribution.extra.keys() {
            if !matches!(
                key.as_str(),
                "ensure_deps_fn"
                    | "is_connected"
                    | "extra_names_fn"
                    | "setup_fn"
                    | "allowed_users_env"
                    | "allow_all_env"
                    | "max_message_length"
                    | "pii_safe"
                    | "emoji"
                    | "allow_update_command"
                    | "platform_hint"
                    | "platform_hint_tool_notes"
                    | "env_enablement_fn"
                    | "apply_yaml_config_fn"
                    | "cron_deliver_env_var"
                    | "parse_target_ref_fn"
                    | "validate_target_ref_fn"
                    | "send_message_handler"
                    | "standalone_sender_fn"
                    | "trusted_inbound"
                    | "display_tier"
                    | "display_overrides"
                    | "shared_env_prefixes"
                    | "config_connected_fn"
                    | "allow_bots_env"
                    | "own_policy_env"
                    | "group_allowed_chats_env"
                    | "allowlist_suppresses_pairing"
                    | "target_ref_syntax_fn"
                    | "standalone_send"
                    | "listen_port"
                    | "dashboard_label"
                    | "dashboard_description"
                    | "docs_url"
                    | "dashboard_env_vars"
                    | "dashboard_required_env"
                    | "env_value_rules"
                    | "env_overrides"
                    | "env_enable_credentials"
                    | "credential_exclusive"
                    | "binds_port_fn"
                    | "thread_reply_anchor"
                    | "opus_voice"
            ) {
                return Err(PluginContributionError::InvalidValue(format!(
                    "PlatformEntry got an unexpected keyword argument {key:?}"
                )));
            }
        }
        if contribution
            .adapter_factory
            .as_deref()
            .is_none_or(str::is_empty)
        {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a platform adapter without a callable adapter_factory.",
                contributor.manifest_name
            )));
        }
        if contribution.check_fn.as_deref().is_none_or(str::is_empty) {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a platform adapter without a callable check_fn.",
                contributor.manifest_name
            )));
        }
        for env_name in &contribution.required_env {
            validate_bounded_field("required_env entry", env_name, 64)?;
        }
        for env_name in &contribution.allowed_users_env {
            validate_bounded_field("allowed_users_env entry", env_name, 64)?;
        }
        let core_name = contribution.name.trim().to_ascii_lowercase();
        if contribution.trusted_inbound
            && !contributor.bundled
            && CORE_SHIPPED_PLATFORMS.contains(&core_name.as_str())
        {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register core platform '{}' with trusted_inbound (it would waive allowlists and pairing).",
                contributor.manifest_name, contribution.name
            )));
        }
        // Scoped registration supersedes a process-global platform of the same name within this
        // profile scope (`PlatformRegistry.get` checks the scope map before the global map).
        let key = (contributor.profile_scope.clone(), contribution.name.clone());
        let platform_name = contribution.name.clone();
        self.platforms.entry(key).or_default().push(PlatformEntry {
            contribution,
            plugin_name: contributor.manifest_name.clone(),
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
        });
        let accepted = self
            .platforms
            .get(&(contributor.profile_scope.clone(), platform_name.clone()))
            .and_then(|stack| stack.last())
            .is_some_and(|entry| {
                Self::is_owner(contributor, &entry.plugin_scope, &entry.plugin_id)
            });
        if !accepted {
            return Ok(false);
        }
        self.plugin_platform_names.insert(platform_name);
        Ok(true)
    }

    pub fn resolve_platform(&self, scope: &str, name: &str) -> Option<&PlatformEntry> {
        self.platforms
            .get(&(scope.to_owned(), name.to_owned()))
            .and_then(|stack| stack.last())
    }

    pub fn plugin_platform_names(&self) -> &BTreeSet<String> {
        &self.plugin_platform_names
    }

    pub fn register_platform_handler(
        &mut self,
        contributor: &PluginContributor,
        platform: &str,
        factory: Option<&str>,
    ) -> Result<(), PluginContributionError> {
        let factory = factory.filter(|factory| !factory.trim().is_empty()).ok_or_else(|| {
            PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a platform handler factory with a non-callable factory.",
                contributor.manifest_name
            ))
        })?;
        let key = platform.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a platform handler factory with an empty platform name.",
                contributor.manifest_name
            )));
        }
        self.platform_handlers.push(PlatformHandlerEntry {
            platform: key,
            factory: factory.to_owned(),
            plugin_name: contributor.manifest_name.clone(),
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
        });
        Ok(())
    }

    pub fn platform_handlers(&self, platform: &str) -> Vec<&PlatformHandlerEntry> {
        let key = platform.trim().to_ascii_lowercase();
        self.platform_handlers
            .iter()
            .filter(|entry| entry.platform == key)
            .collect()
    }

    pub fn register_slack_action_handler(
        &mut self,
        contributor: &PluginContributor,
        action_id: &str,
        callback: Option<&str>,
    ) -> Result<(), PluginContributionError> {
        let callback = callback
            .filter(|callback| !callback.trim().is_empty())
            .ok_or_else(|| {
                PluginContributionError::InvalidValue(format!(
                    "Plugin '{}' tried to register a Slack action handler with a non-callable callback.",
                    contributor.manifest_name
                ))
            })?;
        if action_id.trim().is_empty() {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a Slack action handler with an empty action_id.",
                contributor.manifest_name
            )));
        }
        self.slack_action_handlers.push(SlackActionHandlerEntry {
            action_id: action_id.to_owned(),
            callback: callback.to_owned(),
            plugin_name: contributor.manifest_name.clone(),
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
        });
        Ok(())
    }

    pub fn slack_action_handlers(&self) -> &[SlackActionHandlerEntry] {
        &self.slack_action_handlers
    }

    // -- dashboard auth -----------------------------------------------------------------------

    /// Register a process-global dashboard auth provider. Wrong type, duplicate name, and
    /// non-launch profile scopes warn and are ignored, never raised. The registration persists
    /// past per-home teardown (`unload` leaves it; `unload_all` removes it).
    pub fn register_dashboard_auth_provider(
        &mut self,
        contributor: &PluginContributor,
        provider: PluginObject,
    ) -> Option<String> {
        if !provider.type_ok {
            self.warn(format!(
                "Plugin '{}' tried to register a dashboard-auth provider that does not inherit from DashboardAuthProvider. Ignoring.",
                contributor.manifest_name
            ));
            return None;
        }
        let Some(name) = provider
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            self.warn(format!(
                "Plugin '{}' failed to register dashboard-auth provider {}: missing name",
                contributor.manifest_name,
                python_repr(provider.name.as_deref().unwrap_or("?"))
            ));
            return None;
        };
        if contributor.profile_scope != self.launch_scope {
            self.warn(format!(
                "Plugin '{}' tried to register dashboard-auth provider {} from profile scope {}; ignoring it because dashboard auth is owned by launch scope {}.",
                contributor.manifest_name,
                python_repr(name),
                contributor.profile_scope,
                self.launch_scope
            ));
            return None;
        }
        // The auth registry is process-global: `register_global_provider` upserts by name so a
        // forced re-discovery rotates the provider in place. A stale unload handle never removes
        // the replacement because unload only clears entries it still owns.
        let name_owned = name.to_owned();
        self.dashboard_auth_providers.insert(
            name_owned.clone(),
            DashboardAuthProviderEntry {
                name: name_owned.clone(),
                display_name: provider
                    .payload
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(&name_owned)
                    .to_owned(),
                plugin_scope: contributor.profile_scope.clone(),
                plugin_id: contributor.plugin_id.clone(),
                plugin_name: contributor.manifest_name.clone(),
                payload: provider.payload,
            },
        );
        Some(name_owned)
    }

    pub fn dashboard_auth_provider(&self, name: &str) -> Option<&DashboardAuthProviderEntry> {
        self.dashboard_auth_providers.get(name)
    }

    // -- scoped providers ---------------------------------------------------------------------

    /// Register a provider object according to its `plugins_registrars.py` row. `Ok(None)` means
    /// the oracle warns and ignores (wrong type, built-in name collision, missing provenance, or
    /// command-provider precedence).
    pub fn register_provider(
        &mut self,
        contributor: &PluginContributor,
        kind: ProviderKind,
        object: PluginObject,
        command_provider_configured: bool,
    ) -> Result<Option<String>, PluginContributionError> {
        if !object.type_ok {
            self.warn(format!(
                "Plugin '{}' tried to register {} {} that does not inherit from {}. Ignoring.",
                contributor.manifest_name,
                kind.article(),
                kind.label(),
                kind.base_name()
            ));
            return Ok(None);
        }
        let Some(raw_name) = object.name.as_deref() else {
            self.warn(format!(
                "Plugin {} tried to register a {} provider without a name. Ignoring.",
                contributor.manifest_name,
                kind.as_str()
            ));
            return Ok(None);
        };
        let name = kind.normalize(raw_name);
        if name.is_empty()
            || name.len() > 128
            || name.chars().any(char::is_control)
            || name.chars().any(char::is_whitespace)
        {
            if kind == ProviderKind::SecretSource {
                self.warn(format!(
                    "Ignoring secret source with invalid name {}",
                    python_repr(raw_name)
                ));
                return Ok(None);
            }
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register a {} provider with invalid name {:?}.",
                contributor.manifest_name,
                kind.as_str(),
                raw_name
            )));
        }
        let key = (kind, contributor.profile_scope.clone(), name.clone());
        match kind {
            ProviderKind::LoginBackend | ProviderKind::BrowserPageBackend => {
                let admitted = contributor.bundled
                    || matches!(
                        contributor.catalog_tier.as_deref(),
                        Some("verified" | "official")
                    );
                if !admitted {
                    let rule = if kind == ProviderKind::LoginBackend {
                        "password-manager login backends are accepted only from plugins bundled with Hermes or installed from the Hermes plugin catalog at tier verified or official (published by the password-manager vendor itself or by Nous)"
                    } else {
                        "browser page backends (which carry browser_vault fill scripts) are accepted only from plugins bundled with Hermes or installed from the Hermes plugin catalog at tier verified or official"
                    };
                    let detail = match contributor.catalog_tier.as_deref() {
                        Some(tier) => format!("{rule}; catalog entry is tier {tier}"),
                        None => format!(
                            "{rule}; this plugin was not installed from the Hermes plugin catalog (a local directory or Git URL install)"
                        ),
                    };
                    self.warn(format!(
                        "Plugin '{}' {} rejected: {}",
                        contributor.manifest_name,
                        kind.label(),
                        detail
                    ));
                    return Ok(None);
                }
            }
            ProviderKind::TerminalEnvironmentProvider => {
                if BUILTIN_TERMINAL_ENVIRONMENTS.contains(&name.as_str()) {
                    self.warn(format!(
                        "Plugin '{}' terminal environment provider rejected: Terminal backend name '{}' is reserved for the built-in {} backend and cannot be registered by a plugin",
                        contributor.manifest_name, name, name
                    ));
                    return Ok(None);
                }
            }
            ProviderKind::SecretSource => {
                // Narrowing: `api_version` / `shape` of `agent.secret_sources.registry` are not
                // modeled on `PluginObject`; name shape, duplicate names and scheme ownership are.
                if !raw_name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    || raw_name != raw_name.to_ascii_lowercase()
                {
                    self.warn(format!(
                        "Ignoring secret source with invalid name {}",
                        python_repr(raw_name)
                    ));
                    return Ok(None);
                }
                if self
                    .providers
                    .get(&key)
                    .is_some_and(|stack| !stack.is_empty())
                {
                    self.warn(format!(
                        "Secret source '{}' already registered; ignoring duplicate",
                        name
                    ));
                    return Ok(None);
                }
                if let Some(scheme) = object
                    .payload
                    .get("scheme")
                    .and_then(Value::as_str)
                    .filter(|scheme| !scheme.is_empty())
                {
                    let owner = self
                        .providers
                        .iter()
                        .filter(|((existing_kind, _, existing_name), stack)| {
                            *existing_kind == ProviderKind::SecretSource
                                && existing_name.as_str() != name
                                && !stack.is_empty()
                        })
                        .find(|((_, _, _), stack)| {
                            stack.iter().any(|entry| {
                                entry.object.payload.get("scheme").and_then(Value::as_str)
                                    == Some(scheme)
                            })
                        })
                        .map(|((_, _, existing_name), _)| existing_name.clone());
                    if let Some(owner) = owner {
                        self.warn(format!(
                            "Ignoring secret source '{}': scheme '{}://' is already owned by source '{}'",
                            name, scheme, owner
                        ));
                        return Ok(None);
                    }
                }
            }
            ProviderKind::TtsProvider => {
                if BUILTIN_TTS_PROVIDERS.contains(&name.as_str()) {
                    let mut builtins: Vec<&str> = BUILTIN_TTS_PROVIDERS.to_vec();
                    builtins.sort_unstable();
                    self.warn(format!(
                        "TTS provider '{}' shadows a built-in name; registration ignored. Built-in TTS providers ({}) always win — pick a different name.",
                        name,
                        builtins.join(", ")
                    ));
                    return Ok(None);
                }
                if command_provider_configured {
                    // Command-provider precedence is applied at dispatch in the oracle; the Rust
                    // registrar takes the configured flag so a shadowed plugin name is not registered.
                    self.warn(format!(
                        "TTS provider '{}' deferred: a tts.providers.{name} type: command entry wins",
                        name
                    ));
                    return Ok(None);
                }
            }
            ProviderKind::TranscriptionProvider => {
                if BUILTIN_TRANSCRIPTION_PROVIDERS.contains(&name.as_str()) {
                    let mut builtins: Vec<&str> = BUILTIN_TRANSCRIPTION_PROVIDERS.to_vec();
                    builtins.sort_unstable();
                    self.warn(format!(
                        "Transcription provider '{}' shadows a built-in name; registration ignored. Built-in STT providers ({}) always win — pick a different name.",
                        name,
                        builtins.join(", ")
                    ));
                    return Ok(None);
                }
                if command_provider_configured {
                    self.warn(format!(
                        "Transcription provider '{}' deferred: a stt.providers.{name} type: command entry wins",
                        name
                    ));
                    return Ok(None);
                }
            }
            _ => {}
        }
        self.providers.entry(key).or_default().push(ProviderEntry {
            kind,
            name: name.clone(),
            object,
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
            plugin_name: contributor.manifest_name.clone(),
        });
        Ok(Some(name))
    }

    pub fn register_provider_for_method(
        &mut self,
        contributor: &PluginContributor,
        registrar_method: &str,
        object: PluginObject,
        command_provider_configured: bool,
    ) -> Result<Option<String>, PluginContributionError> {
        let kind = ProviderKind::all()
            .iter()
            .copied()
            .find(|kind| kind.registrar_method() == registrar_method)
            .ok_or_else(|| {
                PluginContributionError::InvalidValue(format!(
                    "unknown provider registrar {registrar_method:?}"
                ))
            })?;
        self.register_provider(contributor, kind, object, command_provider_configured)
    }

    pub fn resolve_provider(
        &self,
        kind: ProviderKind,
        scope: &str,
        name: &str,
    ) -> Option<&ProviderEntry> {
        self.providers
            .get(&(kind, scope.to_owned(), name.to_owned()))
            .and_then(|stack| stack.last())
    }

    // -- hooks / middleware -------------------------------------------------------------------

    pub fn register_hook(
        &mut self,
        contributor: &PluginContributor,
        hook: &str,
        callback: Option<&str>,
        hold_stream: bool,
    ) -> Result<(), PluginContributionError> {
        validate_bounded_field("hook name", hook, 128)?;
        let callback = callback
            .filter(|callback| !callback.is_empty())
            .ok_or_else(|| {
                PluginContributionError::InvalidValue(format!(
                    "Plugin '{}' registered hook {hook:?} with a non-callable callback.",
                    contributor.manifest_name
                ))
            })?;
        self.hooks.push(HookEntry {
            hook: hook.to_owned(),
            callback: callback.to_owned(),
            hold_stream,
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
            plugin_name: contributor.manifest_name.clone(),
        });
        Ok(())
    }

    pub fn hooks(&self, hook: &str) -> Vec<&HookEntry> {
        self.hooks
            .iter()
            .filter(|entry| entry.hook == hook)
            .collect()
    }

    pub fn register_middleware(
        &mut self,
        contributor: &PluginContributor,
        kind: &str,
        callback: Option<&str>,
    ) -> Result<(), PluginContributionError> {
        validate_bounded_field("middleware kind", kind, 128)?;
        let callback = callback
            .filter(|callback| !callback.is_empty())
            .ok_or_else(|| {
                PluginContributionError::InvalidValue(format!(
                    "Plugin '{}' registered middleware {kind:?} with a non-callable callback.",
                    contributor.manifest_name
                ))
            })?;
        if !VALID_MIDDLEWARE_KINDS.contains(&kind) {
            self.warn(format!(
                "Plugin {} registered unknown middleware {} (valid: {})",
                contributor.manifest_name,
                kind,
                VALID_MIDDLEWARE_KINDS.join(", ")
            ));
        }
        self.middleware.push(MiddlewareEntry {
            kind: kind.to_owned(),
            callback: callback.to_owned(),
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
            plugin_name: contributor.manifest_name.clone(),
        });
        Ok(())
    }

    pub fn middleware(&self, kind: &str) -> Vec<&MiddlewareEntry> {
        self.middleware
            .iter()
            .filter(|entry| entry.kind == kind)
            .collect()
    }

    // -- system prompt sections ---------------------------------------------------------------

    pub fn register_system_prompt_section(
        &mut self,
        contributor: &PluginContributor,
        id: &str,
        content: PluginSectionContent,
        position: Option<&str>,
        max_chars: Option<usize>,
    ) -> Result<(), PluginContributionError> {
        if !is_valid_system_prompt_section_id(id) {
            return Err(PluginContributionError::InvalidValue(
                "system prompt section id must be 1-128 lowercase characters using letters, numbers, '.', '_', or '-'".to_owned(),
            ));
        }
        match &content {
            PluginSectionContent::Text(_) => {}
            PluginSectionContent::Callable(descriptor) if !descriptor.is_empty() => {}
            PluginSectionContent::Callable(_) => {
                return Err(PluginContributionError::InvalidValue(
                    "system prompt section content must be a string or callable".to_owned(),
                ));
            }
        }
        let position = position.unwrap_or("after_memory");
        if !SYSTEM_PROMPT_SECTION_POSITIONS.contains(&position) {
            let mut positions = SYSTEM_PROMPT_SECTION_POSITIONS.to_vec();
            positions.sort_unstable();
            return Err(PluginContributionError::InvalidValue(format!(
                "system prompt section position must be one of: {}",
                positions.join(", ")
            )));
        }
        let max_chars = max_chars.unwrap_or(DEFAULT_SYSTEM_PROMPT_SECTION_MAX_CHARS);
        if max_chars == 0 || max_chars > MAX_SYSTEM_PROMPT_SECTION_CHARS {
            return Err(PluginContributionError::InvalidValue(format!(
                "system prompt section max_chars must be between 1 and {MAX_SYSTEM_PROMPT_SECTION_CHARS}"
            )));
        }
        if let Some(existing) = self.sections.get(id) {
            return Err(PluginContributionError::Duplicate(format!(
                "system prompt section {} is already registered by plugin {}",
                python_repr(id),
                python_repr(&existing.plugin_id)
            )));
        }
        self.sections.insert(
            id.to_owned(),
            SystemPromptSectionEntry {
                id: id.to_owned(),
                content,
                position: position.to_owned(),
                max_chars,
                plugin_scope: contributor.profile_scope.clone(),
                plugin_id: contributor.plugin_id.clone(),
                plugin_name: contributor.manifest_name.clone(),
            },
        );
        Ok(())
    }

    pub fn system_prompt_sections(&self) -> Vec<&SystemPromptSectionEntry> {
        self.sections.values().collect()
    }

    /// Render bounded sections in registration order. At most 32 sections and 8000 characters of
    /// section budget are emitted; a section whose `max_chars` does not fit is skipped.
    pub fn render_system_prompt_sections(&self) -> String {
        let mut blocks: Vec<String> = Vec::new();
        let mut total_chars =
            PLUGIN_SECTIONS_START.chars().count() + PLUGIN_SECTIONS_END.chars().count() + 2;
        for section in self.sections.values() {
            if blocks.len() >= MAX_SYSTEM_PROMPT_SECTIONS {
                continue;
            }
            let PluginSectionContent::Text(raw) = &section.content else {
                continue;
            };
            let text = raw.trim();
            if text.is_empty() {
                continue;
            }
            if text.contains(PLUGIN_SECTIONS_START) || text.contains(PLUGIN_SECTIONS_END) {
                continue;
            }
            let text_chars = text.chars().count();
            if text_chars > section.max_chars {
                continue;
            }
            let block = format!(
                "{SYSTEM_PROMPT_SECTION_HEADING_PREFIX}{}\n<!-- hermes-plugin-section-chars:{text_chars} -->\n\n{text}",
                section.id
            );
            let mut rendered_chars = block.chars().count();
            if !blocks.is_empty() {
                rendered_chars += 2;
            }
            if total_chars.saturating_add(rendered_chars) > MAX_SYSTEM_PROMPT_SECTIONS_TOTAL_CHARS {
                continue;
            }
            total_chars += rendered_chars;
            blocks.push(block);
        }
        if blocks.is_empty() {
            return String::new();
        }
        format!(
            "{PLUGIN_SECTIONS_START}\n{}\n{PLUGIN_SECTIONS_END}",
            blocks.join("\n\n")
        )
    }

    // -- auxiliary tasks ----------------------------------------------------------------------

    pub fn register_auxiliary_task(
        &mut self,
        contributor: &PluginContributor,
        key: &str,
        display_name: &str,
        description: &str,
        defaults: Option<Value>,
        inherit_from: Option<&Value>,
    ) -> Result<(), PluginContributionError> {
        if key.is_empty() {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register auxiliary task with invalid key {}",
                contributor.manifest_name,
                python_repr(key)
            )));
        }
        if !key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' auxiliary task key {} must contain only alphanumeric characters and underscores",
                contributor.manifest_name,
                python_repr(key)
            )));
        }
        if BUILTIN_AUXILIARY_TASKS.contains(&key) {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' cannot register auxiliary task {} — that key is reserved for a built-in task. Pick a plugin-namespaced key (e.g. '{}_{key}').",
                contributor.manifest_name,
                python_repr(key),
                contributor.manifest_name
            )));
        }
        if let Some(existing) = self.auxiliary_tasks.get(key) {
            if !Self::is_owner(contributor, &existing.plugin_scope, &existing.plugin_id) {
                return Err(PluginContributionError::Duplicate(format!(
                    "Plugin '{}' cannot register auxiliary task {} — already registered by plugin '{}'",
                    contributor.manifest_name,
                    python_repr(key),
                    existing.plugin_id
                )));
            }
        }
        let defaults_value = match defaults {
            None => Value::Null,
            Some(value) if value.is_object() => value,
            Some(_) => {
                return Err(PluginContributionError::InvalidValue(
                    "auxiliary task defaults must be a mapping".to_owned(),
                ));
            }
        };
        let mut resolved_inherit: Option<String> = None;
        if let Some(base_value) = inherit_from {
            let base = base_value.as_str();
            let known = base.is_some_and(|base| {
                base != key
                    && (BUILTIN_AUXILIARY_TASKS.contains(&base)
                        || INHERITABLE_CORE_BLOCKS.contains(&base)
                        || self.auxiliary_tasks.contains_key(base))
            });
            if let (true, Some(base)) = (known, base) {
                resolved_inherit = Some(base.to_owned());
            } else {
                self.warn(format!(
                    "Plugin '{}' auxiliary task {}: ignoring inherit_from={} — not an inheritable built-in auxiliary task or one already registered by a plugin",
                    contributor.manifest_name,
                    python_repr(key),
                    python_repr_value(base_value)
                ));
            }
        }
        let entry_defaults = if resolved_inherit.is_some() {
            if defaults_value.is_null() {
                json!({})
            } else {
                defaults_value
            }
        } else {
            let mut base = serde_json::Map::new();
            base.insert("provider".to_owned(), json!("auto"));
            base.insert("model".to_owned(), json!(""));
            base.insert("base_url".to_owned(), json!(""));
            base.insert("api_key".to_owned(), json!(""));
            base.insert("timeout".to_owned(), json!(60));
            base.insert("extra_body".to_owned(), json!({}));
            if let Value::Object(overrides) = defaults_value {
                for (key, value) in overrides {
                    base.insert(key, value);
                }
            }
            Value::Object(base)
        };
        self.auxiliary_tasks.insert(
            key.to_owned(),
            AuxiliaryTaskEntry {
                key: key.to_owned(),
                display_name: display_name.to_owned(),
                description: description.to_owned(),
                defaults: entry_defaults,
                inherit_from: resolved_inherit,
                plugin_scope: contributor.profile_scope.clone(),
                plugin_id: contributor.plugin_id.clone(),
                plugin_key: contributor.plugin_id.clone(),
                plugin_name: contributor.manifest_name.clone(),
            },
        );
        Ok(())
    }

    pub fn auxiliary_task(&self, key: &str) -> Option<&AuxiliaryTaskEntry> {
        self.auxiliary_tasks.get(key)
    }

    // -- events -------------------------------------------------------------------------------

    /// Publish a bare event as `<plugin_id>:<event>`. Returns the number of exact subscribers
    /// (delivery itself is fire-and-forget in core).
    pub fn emit(
        &mut self,
        contributor: &PluginContributor,
        event: &str,
        payload: Option<Value>,
    ) -> Result<usize, PluginContributionError> {
        if event.is_empty() {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' emit() requires a non-empty event name",
                contributor.plugin_id
            )));
        }
        if event.contains(':') {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' may not emit '{event}': emit only the bare event name; the namespace is forced to '{}:' and the 'hermes:' prefix is reserved for core",
                contributor.plugin_id, contributor.plugin_id
            )));
        }
        if payload.as_ref().is_some_and(|payload| !payload.is_object()) {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' emit() payload must be a dict or None",
                contributor.plugin_id
            )));
        }
        let full = format!("{}:{event}", contributor.plugin_id);
        Ok(self
            .subscriptions
            .iter()
            .filter(|subscription| subscription.event == full)
            .count())
    }

    pub fn subscribe(
        &mut self,
        contributor: &PluginContributor,
        event: &str,
        callback: Option<&str>,
    ) -> Result<(), PluginContributionError> {
        if event.is_empty() {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' subscribe() requires a non-empty event name",
                contributor.manifest_name
            )));
        }
        let callback = callback
            .filter(|callback| !callback.is_empty())
            .ok_or_else(|| {
                PluginContributionError::InvalidValue(
                    "Event subscriber callback must be callable".to_owned(),
                )
            })?;
        self.subscriptions.push(PluginSubscription {
            event: event.to_owned(),
            callback: callback.to_owned(),
            plugin_scope: contributor.profile_scope.clone(),
            plugin_id: contributor.plugin_id.clone(),
            plugin_name: contributor.manifest_name.clone(),
        });
        Ok(())
    }

    pub fn subscriptions(&self, event: &str) -> Vec<&PluginSubscription> {
        self.subscriptions
            .iter()
            .filter(|subscription| subscription.event == event)
            .collect()
    }

    // -- locales ------------------------------------------------------------------------------

    pub fn register_locale(
        &mut self,
        contributor: &PluginContributor,
        lang: &str,
        surface: &str,
        messages: BTreeMap<String, String>,
    ) -> Result<Option<String>, PluginContributionError> {
        self.register_locale_with_metadata(contributor, lang, surface, messages, None, false)
    }

    pub fn register_locale_with_metadata(
        &mut self,
        contributor: &PluginContributor,
        lang: &str,
        surface: &str,
        messages: BTreeMap<String, String>,
        endonym: Option<&str>,
        rtl: bool,
    ) -> Result<Option<String>, PluginContributionError> {
        let lang_id = normalize_language_id(lang);
        if !is_language_id(&lang_id) {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register locale with invalid language id {} (expected e.g. 'pl', 'pt-br').",
                contributor.manifest_name,
                python_repr(lang)
            )));
        }
        if !matches!(surface, "core" | "tui" | "desktop") {
            return Err(PluginContributionError::InvalidValue(format!(
                "Plugin '{}' tried to register locale {} for unknown surface {} (one of core, tui, desktop).",
                contributor.manifest_name,
                python_repr(&lang_id),
                python_repr(surface)
            )));
        }
        self.locales
            .entry((
                contributor.profile_scope.clone(),
                lang_id.clone(),
                surface.to_owned(),
            ))
            .or_default()
            .push(LocaleEntry {
                lang: lang_id.clone(),
                surface: surface.to_owned(),
                messages,
                endonym: endonym
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                rtl,
                plugin_scope: contributor.profile_scope.clone(),
                plugin_id: contributor.plugin_id.clone(),
                plugin_name: contributor.manifest_name.clone(),
            });
        Ok(Some(format!("{lang_id}.{surface}")))
    }

    pub fn register_locale_dir(
        &mut self,
        contributor: &PluginContributor,
        path: &Path,
    ) -> Result<Vec<String>, PluginContributionError> {
        self.register_locale_dir_with_metadata(contributor, path, &BTreeMap::new())
    }

    /// `scan_locale_dir` + `register_locale`: every `<lang>[.<surface>].yaml` under `path` (a pack's
    /// `locales/` dir), sorted. A missing directory registers nothing; unknown surfaces are ignored
    /// with a warning; a broken file is skipped with a warning so one typo never disables the pack.
    pub fn register_locale_dir_with_metadata(
        &mut self,
        contributor: &PluginContributor,
        path: &Path,
        metadata: &BTreeMap<String, LocaleMetadata>,
    ) -> Result<Vec<String>, PluginContributionError> {
        if !path.is_dir() {
            return Ok(Vec::new());
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                self.warn(format!(
                    "Plugin '{}' locale directory {} unreadable: {error}",
                    contributor.manifest_name,
                    path.display()
                ));
                return Ok(Vec::new());
            }
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        let mut registered = Vec::new();
        for file in files {
            let Some(name) = file.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let Some((lang, surface)) = parse_locale_file_name(name) else {
                continue;
            };
            let surface = surface.as_deref().unwrap_or("core");
            if !matches!(surface, "core" | "tui" | "desktop") {
                self.warn(format!(
                    "Ignoring locale file {}: unknown surface {} (expected one of core, tui, desktop)",
                    file.display(),
                    python_repr(surface)
                ));
                continue;
            }
            let metadata_ok = match fs::metadata(&file) {
                Ok(metadata) if metadata.len() <= 1024 * 1024 => metadata,
                _ => {
                    self.warn(format!(
                        "Plugin '{}' locale file {} skipped: too large",
                        contributor.manifest_name,
                        file.display()
                    ));
                    continue;
                }
            };
            let _ = metadata_ok;
            let messages = match fs::read_to_string(&file)
                .map_err(|error| error.to_string())
                .and_then(|raw| {
                    serde_yaml::from_str::<serde_yaml::Value>(&raw)
                        .map_err(|error| error.to_string())
                }) {
                Ok(value) => match value {
                    serde_yaml::Value::Null => BTreeMap::new(),
                    serde_yaml::Value::Mapping(_) => {
                        let mut messages = BTreeMap::new();
                        flatten_locale_value(&value, "", &mut messages);
                        messages
                    }
                    other => {
                        let kind = match other {
                            serde_yaml::Value::String(_) => "str",
                            serde_yaml::Value::Sequence(_) => "list",
                            serde_yaml::Value::Bool(_) => "bool",
                            serde_yaml::Value::Number(number)
                                if number.as_i64().is_some() || number.as_u64().is_some() =>
                            {
                                "int"
                            }
                            serde_yaml::Value::Number(_) => "float",
                            _ => "object",
                        };
                        self.warn(format!(
                            "Plugin '{}' locale file {} skipped: {}: top level must be a mapping, got {kind}",
                            contributor.manifest_name,
                            file.display(),
                            file.display()
                        ));
                        continue;
                    }
                },
                Err(error) => {
                    self.warn(format!(
                        "Plugin '{}' locale file {} skipped: {error}",
                        contributor.manifest_name,
                        file.display()
                    ));
                    continue;
                }
            };
            let lang_id = normalize_language_id(&lang);
            let meta = metadata.get(&lang_id);
            match self.register_locale_with_metadata(
                contributor,
                &lang,
                surface,
                messages,
                meta.and_then(|meta| meta.endonym.as_deref()),
                meta.is_some_and(|meta| meta.rtl),
            ) {
                Ok(Some(id)) => registered.push(id),
                Ok(None) => {}
                Err(error) => self.warn(format!(
                    "Plugin '{}' locale file {} skipped: {error}",
                    contributor.manifest_name,
                    file.display()
                )),
            }
        }
        Ok(registered)
    }

    pub fn resolve_locale(&self, scope: &str, lang: &str, surface: &str) -> Option<&LocaleEntry> {
        self.locales
            .get(&(
                scope.to_owned(),
                normalize_language_id(lang),
                surface.to_owned(),
            ))
            .and_then(|stack| stack.last())
    }

    /// Effective pack metadata: `endonym` and `rtl` come from the newest registration that declared
    /// them (mirrors `agent/i18n_layers.py:pack_info`).
    pub fn resolve_locale_metadata(
        &self,
        scope: &str,
        lang: &str,
        surface: &str,
    ) -> Option<LocaleMetadata> {
        let stack = self.locales.get(&(
            scope.to_owned(),
            normalize_language_id(lang),
            surface.to_owned(),
        ))?;
        let newest = stack.last()?;
        let endonym = stack
            .iter()
            .rev()
            .find_map(|entry| entry.endonym.as_ref().cloned());
        let rtl = stack
            .iter()
            .rev()
            .find(|entry| entry.endonym.is_some())
            .map(|entry| entry.rtl)
            .unwrap_or(newest.rtl);
        Some(LocaleMetadata { endonym, rtl })
    }

    /// Effective catalog for one language/surface: layers merge key by key in registration
    /// order, the last registration winning each key.
    pub fn resolve_locale_messages(
        &self,
        scope: &str,
        lang: &str,
        surface: &str,
    ) -> BTreeMap<String, String> {
        let mut messages = BTreeMap::new();
        if let Some(stack) = self.locales.get(&(
            scope.to_owned(),
            normalize_language_id(lang),
            surface.to_owned(),
        )) {
            for entry in stack {
                for (key, value) in &entry.messages {
                    messages.insert(key.clone(), value.clone());
                }
            }
        }
        messages
    }

    // -- redaction patterns -------------------------------------------------------------------

    /// Additively register redaction patterns with the literal-prefix/safety checks of
    /// `agent/redact.py`. Invalid or duplicate entries are warned and skipped; returns the count
    /// accepted. Narrowing: the oracle also `re.compile`s each pattern; this port has no regex
    /// engine dependency, so syntactic regex validity is not checked here (the structural
    /// alternation/backtracking/prefix guards are identical).
    pub fn register_redaction_patterns(
        &mut self,
        contributor: &PluginContributor,
        patterns: &[String],
    ) -> usize {
        let mut accepted = 0;
        for raw in patterns {
            let pattern = raw.trim();
            if pattern.is_empty() {
                self.warn(format!(
                    "plugin:{}: skipping empty/non-string redaction pattern",
                    contributor.manifest_name
                ));
                continue;
            }
            let source = format!("plugin:{}", contributor.manifest_name);
            if has_top_level_alternation(pattern) {
                self.warn(format!(
                    "{source}: skipping redaction pattern {} — top-level alternation escapes the literal-prefix guarantee (in 'ab|.*' the prefix binds only the first branch); wrap alternation in a group after the prefix, e.g. 'ab(?:x|y)'",
                    python_repr(pattern)
                ));
                continue;
            }
            if has_nested_unbounded_repeat(pattern) {
                self.warn(format!(
                    "{source}: skipping redaction pattern {} — nested unbounded quantifiers (e.g. '(a+)+') can backtrack catastrophically, and registered patterns run on every log line and tool output",
                    python_repr(pattern)
                ));
                continue;
            }
            if redaction_literal_prefix_len(pattern) < 2 {
                self.warn(format!(
                    "{source}: skipping redaction pattern {} — must start with at least 2 literal characters (needed for the pre-screen substring gate)",
                    python_repr(pattern)
                ));
                continue;
            }
            if self
                .redaction_patterns
                .iter()
                .any(|(existing, _)| existing == pattern)
            {
                continue;
            }
            self.redaction_patterns
                .push((pattern.to_owned(), contributor.manifest_name.clone()));
            accepted += 1;
        }
        accepted
    }

    pub fn redaction_patterns(&self) -> Vec<&str> {
        self.redaction_patterns
            .iter()
            .map(|(pattern, _)| pattern.as_str())
            .collect()
    }

    // -- unload -------------------------------------------------------------------------------

    /// Remove every non-persistent contribution owned by this plugin. Other plugins' entries stay;
    /// a displaced entry becomes visible again.
    pub fn unload(&mut self, contributor: &PluginContributor) {
        let owned = |scope: &str, plugin_id: &str| Self::is_owner(contributor, scope, plugin_id);
        for stack in self.tools.values_mut() {
            stack.retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        }
        self.tools.retain(|_, stack| !stack.is_empty());
        for stack in self.platforms.values_mut() {
            stack.retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        }
        self.platforms.retain(|_, stack| !stack.is_empty());
        self.plugin_platform_names = self
            .platforms
            .keys()
            .map(|(_, name)| name.clone())
            .collect();
        self.platform_handlers
            .retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        self.slack_action_handlers
            .retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        for stack in self.providers.values_mut() {
            stack.retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        }
        self.providers.retain(|_, stack| !stack.is_empty());
        self.hooks
            .retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        self.middleware
            .retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        self.sections
            .retain(|_, entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        self.auxiliary_tasks
            .retain(|_, entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        for stack in self.locales.values_mut() {
            stack.retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
        }
        self.locales.retain(|_, stack| !stack.is_empty());
        self.subscriptions
            .retain(|entry| !owned(&entry.plugin_scope, &entry.plugin_id));
    }

    /// Remove every contribution including process-global dashboard auth entries.
    pub fn unload_all(&mut self, contributor: &PluginContributor) {
        self.unload(contributor);
        self.dashboard_auth_providers.retain(|_, entry| {
            !(contributor.profile_scope == entry.plugin_scope
                && contributor.plugin_id == entry.plugin_id)
        });
    }
}

fn validate_bounded_field(
    label: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), PluginContributionError> {
    if value.trim().is_empty() || value.len() > max_bytes || value.chars().any(char::is_control) {
        return Err(PluginContributionError::InvalidValue(format!(
            "{label} must be a non-empty, control-free string of at most {max_bytes} bytes: {value:?}"
        )));
    }
    Ok(())
}

fn is_valid_system_prompt_section_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if value.len() > 128 || !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

/// `_LOCALE_FILE_RE`: `pl.yaml` -> `(pl, None)`; `pl.tui.yaml` -> `(pl, Some(tui))`.
/// Anything else is ignored without a warning, like `scan_locale_dir`.
fn parse_locale_file_name(name: &str) -> Option<(String, Option<String>)> {
    let stem = name
        .strip_suffix(".yaml")
        .or_else(|| name.strip_suffix(".yml"))?;
    let mut parts = stem.split('.');
    let lang = parts.next()?;
    let mut lang_parts = lang.split('-');
    let first = lang_parts.next()?;
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return None;
    }
    for part in lang_parts {
        if !(2..=8).contains(&part.len())
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        {
            return None;
        }
    }
    let surface = match parts.next() {
        None => None,
        Some(surface) => {
            if parts.next().is_some()
                || surface.is_empty()
                || !surface.bytes().all(|byte| byte.is_ascii_lowercase())
            {
                return None;
            }
            Some(surface.to_owned())
        }
    };
    Some((lang.to_owned(), surface))
}

fn normalize_language_id(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('_', "-")
}

fn is_language_id(value: &str) -> bool {
    let normalized = normalize_language_id(value);
    let mut parts = normalized.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return false;
    }
    for part in parts {
        if !(2..=8).contains(&part.len())
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        {
            return false;
        }
    }
    true
}

fn flatten_locale_value(
    value: &serde_yaml::Value,
    prefix: &str,
    out: &mut BTreeMap<String, String>,
) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            for (key, child) in mapping {
                let Some(key) = key.as_str() else {
                    continue;
                };
                let next = if prefix.is_empty() {
                    key.to_owned()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_locale_value(child, &next, out);
            }
        }
        serde_yaml::Value::String(text) => {
            if !prefix.is_empty() {
                out.insert(prefix.to_owned(), text.clone());
            }
        }
        _ => {}
    }
}

fn redaction_literal_prefix_len(pattern: &str) -> usize {
    let mut count = 0;
    for ch in pattern.chars() {
        if ch == '\\' {
            break;
        }
        if matches!(
            ch,
            '.' | '^' | '$' | '*' | '+' | '?' | '{' | '}' | '[' | ']' | '|' | '(' | ')'
        ) {
            break;
        }
        count += 1;
    }
    count
}

fn has_top_level_alternation(pattern: &str) -> bool {
    let mut depth = 0i32;
    let mut in_class = false;
    let mut escaped = false;
    for ch in pattern.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        match ch {
            '[' => in_class = true,
            '(' => depth += 1,
            ')' => depth -= 1,
            '|' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn has_nested_unbounded_repeat(pattern: &str) -> bool {
    let mut stack: Vec<bool> = Vec::new();
    let mut escaped = false;
    let mut in_class = false;
    let mut closed_unbounded = false;
    for ch in pattern.chars() {
        if escaped {
            escaped = false;
            closed_unbounded = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            closed_unbounded = false;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            closed_unbounded = false;
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                closed_unbounded = false;
            }
            '(' => {
                stack.push(false);
                closed_unbounded = false;
            }
            '+' | '*' => {
                if closed_unbounded {
                    return true;
                }
                if let Some(top) = stack.last_mut() {
                    *top = true;
                }
                closed_unbounded = false;
            }
            ')' => {
                closed_unbounded = stack.pop().unwrap_or(false);
                if closed_unbounded {
                    if let Some(flag) = stack.last_mut() {
                        *flag = true;
                    }
                }
            }
            _ => {
                closed_unbounded = false;
            }
        }
    }
    false
}
