//! Bounded native plugin manifest, registration, consent-gated activation, and hosted stdio runtime.
//!
//! Oracle sources: `hermes_cli/plugins_manifest.py` (`PluginManifest`, `parse_manifest_file`),
//! `hermes_cli/plugin_capabilities.py` (`VALID_CAPABILITY_IDS`, `granted_capabilities`),
//! `hermes_cli/plugins.py` (discovery/duplicate precedence), `hermes_cli/plugin_validate.py`
//! (admission checks), `hermes_cli/plugin_host.py` / `plugin_host_wire.py` (child process and
//! newline-delimited JSON-RPC), and `hermes_cli/plugin_isolation_audit.py`.
//!
//! Manifest parsing and registration stay declarative: no plugin code is imported, no secret is
//! read, and no network connection is opened. The manifest subset is deliberately narrower than
//! upstream: unknown fields, unknown capabilities, non-`in_process` transports, inline secret
//! values, absolute/traversing entrypoints, and duplicate registry ids fail closed. The optional
//! [`PluginHost`] runtime spawns an explicitly configured child command, speaks newline-delimited
//! JSON-RPC 2.0 over stdin/stdout, allowlists the child environment, bounds every frame and call,
//! and kills/reaps the child on drop.

use crate::error::AppError;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
    UnsupportedTransport,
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
            Self::UnsupportedTransport => "unsupported_transport",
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

/// One tool definition contributed by a hosted plugin.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredPlugin {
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
