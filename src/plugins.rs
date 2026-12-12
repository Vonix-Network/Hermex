//! Bounded native plugin manifest, registration, and consent-gated activation lane.
//!
//! Oracle sources: `hermes_cli/plugins_manifest.py` (`PluginManifest`, `parse_manifest_file`),
//! `hermes_cli/plugin_capabilities.py` (`VALID_CAPABILITY_IDS`, `granted_capabilities`),
//! `hermes_cli/plugins.py` (discovery/duplicate precedence), `hermes_cli/plugin_validate.py`
//! (admission checks), and `hermes_cli/plugin_isolation_audit.py`.
//!
//! This module is declarative. It never imports plugin code, creates a plugin host, reads a
//! secret, or opens a network connection. The manifest subset is deliberately narrower than
//! upstream: unknown fields, unknown capabilities, non-`in_process` transports, inline secret
//! values, absolute/traversing entrypoints, and duplicate registry ids fail closed.

use crate::error::AppError;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::path::{Component, Path, PathBuf};

pub const MAX_PLUGIN_MANIFEST_BYTES: usize = 64 * 1024;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginErrorCode {
    TooLarge,
    Malformed,
    MissingField,
    UnknownField,
    InvalidName,
    InvalidVersion,
    UnsupportedTransport,
    UnknownCapability,
    DuplicateCapability,
    DuplicatePlugin,
    InvalidPath,
    PathEscape,
    InlineSecret,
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
            Self::UnsupportedTransport => "unsupported_transport",
            Self::UnknownCapability => "unknown_capability",
            Self::DuplicateCapability => "duplicate_capability",
            Self::DuplicatePlugin => "duplicate_plugin",
            Self::InvalidPath => "invalid_path",
            Self::PathEscape => "path_escape",
            Self::InlineSecret => "inline_secret",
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub kind: PluginKind,
    pub transport: PluginTransport,
    pub entrypoint: String,
    pub capabilities: Vec<PluginCapability>,
    pub provides_tools: Vec<String>,
    pub provides_hooks: Vec<String>,
    pub requires_env: Vec<String>,
}

impl PluginManifest {
    /// Revalidate a manifest at the registration seam so callers cannot bypass parsing.
    pub fn validate(&self) -> Result<(), PluginError> {
        validate_name(&self.name)?;
        validate_version(&self.version)?;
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
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredPlugin {
    pub scope: PluginScope,
    pub source_root: PathBuf,
    pub manifest: PluginManifest,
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
        manifest.validate()?;
        validate_source_root(source_root)?;
        ensure_within(source_root, &manifest.entrypoint)?;
        if self.plugins.contains_key(&manifest.name) {
            return Err(PluginError::new(
                PluginErrorCode::DuplicatePlugin,
                format!("plugin {:?} is already registered", manifest.name),
            ));
        }
        self.plugins.insert(
            manifest.name.clone(),
            RegisteredPlugin {
                scope,
                source_root: source_root.to_path_buf(),
                manifest,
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

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.plugins.keys().map(String::as_str)
    }

    /// Declarative only: no plugin import, host spawn, or capability grant write is performed.
    pub fn activation_plan(&self, policy: &PluginActivationPolicy) -> Vec<PlannedPlugin> {
        self.plugins
            .values()
            .map(|registered| {
                let manifest = &registered.manifest;
                let granted = policy.grants.get(&manifest.name);
                let pending_capabilities: Vec<PluginCapability> = manifest
                    .capabilities
                    .iter()
                    .copied()
                    .filter(|capability| match granted {
                        Some(granted) => !granted.contains(capability),
                        None => true,
                    })
                    .collect();
                let state = if !policy.is_enabled(&manifest.name) {
                    PluginActivationState::Disabled
                } else if pending_capabilities.is_empty() {
                    PluginActivationState::Active
                } else {
                    PluginActivationState::Denied
                };
                PlannedPlugin {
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
    pub name: String,
    pub version: String,
    pub transport: PluginTransport,
    pub capabilities: Vec<PluginCapability>,
    pub pending_capabilities: Vec<PluginCapability>,
    pub state: PluginActivationState,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPluginManifest {
    name: Option<String>,
    version: Option<String>,
    description: Option<String>,
    kind: Option<String>,
    transport: Option<String>,
    entrypoint: Option<String>,
    capabilities: Option<Vec<String>>,
    provides_tools: Option<Vec<String>>,
    provides_hooks: Option<Vec<String>>,
    requires_env: Option<Vec<serde_yaml::Value>>,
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
    let requires_env = parse_requires_env(raw.requires_env.unwrap_or_default())?;
    let manifest = PluginManifest {
        name,
        version,
        description,
        kind,
        transport,
        entrypoint,
        capabilities,
        provides_tools,
        provides_hooks,
        requires_env,
    };
    manifest.validate()?;
    Ok(manifest)
}

fn parse_requires_env(values: Vec<serde_yaml::Value>) -> Result<Vec<String>, PluginError> {
    if values.len() > MAX_ENV_ENTRIES {
        return Err(PluginError::new(
            PluginErrorCode::InvalidValue,
            "requires_env exceeds the bounded limit",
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
                let code = if carries_secret {
                    PluginErrorCode::InlineSecret
                } else {
                    PluginErrorCode::InvalidValue
                };
                return Err(PluginError::new(
                    code,
                    "requires_env entries must be bare names, never inline values",
                ));
            }
            _ => {
                return Err(PluginError::new(
                    PluginErrorCode::InvalidValue,
                    "requires_env entries must be strings",
                ));
            }
        }
    }
    Ok(names)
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
        || has_windows_prefix(raw)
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
