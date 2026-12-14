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
}

impl PluginManifest {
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
        let params = json!({
            "protocol": PLUGIN_PROTOCOL_VERSION,
            "capabilities": capabilities,
        });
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
    let requires_env = parse_requires_env(raw.requires_env.unwrap_or_default())?;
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
