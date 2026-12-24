//! Bounded native MCP manifest, registration, activation, and JSON-RPC framing lane.
//!
//! Oracle sources: `tools/mcp/models.py` (`ServerSpec`, `TransportIdentity`, `ViewPolicy`),
//! `tools/mcp/transport.py` (`_load_mcp_config`, `_stdio_launch`, `_http_endpoint`),
//! `tools/mcp/schema.py` (name/schema normalization), and `hermes_cli/mcp_security.py`
//! (`validate_mcp_server_entry`).
//!
//! This module is metadata-only. It parses and validates synthetic manifests, registers them,
//! and produces an activation plan. It never spawns a child, opens a socket, resolves DNS, reads
//! credentials, or executes a tool. `enabled` and the activation policy are both required, so a
//! manifest alone can never activate a server.

use crate::error::AppError;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::path::{Component, Path, PathBuf};

pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

const MAX_SERVERS: usize = 64;
const MAX_NAME_BYTES: usize = 64;
const MAX_VERSION_BYTES: usize = 32;
const MAX_CAPABILITIES: usize = 16;
const MAX_COMMAND_BYTES: usize = 256;
const MAX_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 1024;
const MAX_ENV_ENTRIES: usize = 32;
const MAX_ENV_KEY_BYTES: usize = 64;
const MAX_ENV_VALUE_BYTES: usize = 2048;
const MAX_HEADERS: usize = 32;
const MAX_PATH_BYTES: usize = 512;
const MAX_PATH_DEPTH: usize = 8;
const MAX_PATH_COMPONENT_BYTES: usize = 128;
const MAX_SOURCE_ROOT_BYTES: usize = 4096;
const MAX_URL_BYTES: usize = 2048;
const MAX_TOOL_PATTERNS: usize = 64;
const MAX_TOOL_PATTERN_BYTES: usize = 128;
const MAX_METHOD_BYTES: usize = 128;
const MAX_ID_BYTES: usize = 128;
const MAX_ERROR_CHARS: usize = 240;
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;
const MAX_TIMEOUT_SECONDS: u64 = 3600;

const SECRET_KEY_MARKERS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "credential",
    "private_key",
    "private-key",
];
const SECRET_VALUE_MARKERS: &[&str] = &[
    "ghp_",
    "gho_",
    "xoxb-",
    "xoxp-",
    "akia",
    "-----begin",
    "bearer ",
];
const SECRET_ASSIGNMENTS: &[&str] = &[
    "token=",
    "secret=",
    "password=",
    "passwd=",
    "api_key=",
    "api-key=",
    "apikey=",
    "authorization:",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpErrorCode {
    TooLarge,
    Malformed,
    MissingField,
    UnknownField,
    InvalidName,
    InvalidVersion,
    UnsupportedTransport,
    ConflictingTransport,
    UnsupportedAuth,
    UnknownCapability,
    DuplicateCapability,
    DuplicateServer,
    InvalidPath,
    PathEscape,
    InlineSecret,
    InvalidValue,
}

impl McpErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Malformed => "malformed",
            Self::MissingField => "missing_field",
            Self::UnknownField => "unknown_field",
            Self::InvalidName => "invalid_name",
            Self::InvalidVersion => "invalid_version",
            Self::UnsupportedTransport => "unsupported_transport",
            Self::ConflictingTransport => "conflicting_transport",
            Self::UnsupportedAuth => "unsupported_auth",
            Self::UnknownCapability => "unknown_capability",
            Self::DuplicateCapability => "duplicate_capability",
            Self::DuplicateServer => "duplicate_server",
            Self::InvalidPath => "invalid_path",
            Self::PathEscape => "path_escape",
            Self::InlineSecret => "inline_secret",
            Self::InvalidValue => "invalid_value",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpError {
    pub code: McpErrorCode,
    pub detail: String,
}

impl McpError {
    pub fn new(code: McpErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: truncate_chars(&detail.into(), MAX_ERROR_CHARS),
        }
    }
}

impl Display for McpError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for McpError {}

impl From<McpError> for AppError {
    fn from(error: McpError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum McpCapability {
    Tools,
    Resources,
    Prompts,
    Events,
    Sampling,
    Elicitation,
}

impl McpCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Resources => "resources",
            Self::Prompts => "prompts",
            Self::Events => "events",
            Self::Sampling => "sampling",
            Self::Elicitation => "elicitation",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, McpError> {
        match raw {
            "tools" => Ok(Self::Tools),
            "resources" => Ok(Self::Resources),
            "prompts" => Ok(Self::Prompts),
            "events" => Ok(Self::Events),
            "sampling" => Ok(Self::Sampling),
            "elicitation" => Ok(Self::Elicitation),
            other => Err(McpError::new(
                McpErrorCode::UnknownCapability,
                format!("unknown MCP capability {other:?}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    Http,
}

impl McpTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }

    fn parse(raw: &str) -> Result<Self, McpError> {
        match raw {
            "stdio" => Ok(Self::Stdio),
            "http" => Ok(Self::Http),
            other => Err(McpError::new(
                McpErrorCode::UnsupportedTransport,
                format!("unsupported MCP transport {other:?}; only stdio and http are accepted"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpTrust {
    #[default]
    Untrusted,
    Full,
}

impl McpTrust {
    fn parse(raw: &str) -> Result<Self, McpError> {
        match raw {
            "untrusted" => Ok(Self::Untrusted),
            "full" => Ok(Self::Full),
            other => Err(McpError::new(
                McpErrorCode::InvalidValue,
                format!("trust must be untrusted or full, got {other:?}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpScope {
    User,
    Project,
    Plugin,
}

impl McpScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpToolFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    pub name: String,
    pub version: String,
    pub transport: McpTransport,
    pub capabilities: Vec<McpCapability>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub timeout_seconds: u64,
    pub trust: McpTrust,
    pub tools: McpToolFilter,
}

impl McpServerSpec {
    /// Revalidate a spec at the registration seam so callers cannot bypass parsing.
    pub fn validate(&self) -> Result<(), McpError> {
        validate_name(&self.name)?;
        validate_version(&self.version)?;
        if self.capabilities.len() > MAX_CAPABILITIES {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                "capability list exceeds the bounded limit",
            ));
        }
        let mut seen = BTreeSet::new();
        for capability in &self.capabilities {
            if !seen.insert(*capability) {
                return Err(McpError::new(
                    McpErrorCode::DuplicateCapability,
                    format!("capability {:?} is declared twice", capability.as_str()),
                ));
            }
        }
        if self.timeout_seconds == 0 || self.timeout_seconds > MAX_TIMEOUT_SECONDS {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                format!(
                    "timeout_seconds must be between 1 and {MAX_TIMEOUT_SECONDS}, got {}",
                    self.timeout_seconds
                ),
            ));
        }
        self.validate_transport_fields()?;
        self.validate_tools()?;
        Ok(())
    }

    fn validate_transport_fields(&self) -> Result<(), McpError> {
        match self.transport {
            McpTransport::Stdio => {
                if self.url.is_some() || !self.headers.is_empty() {
                    return Err(McpError::new(
                        McpErrorCode::ConflictingTransport,
                        "stdio server must not declare url or headers",
                    ));
                }
                let command = self.command.as_deref().ok_or_else(|| {
                    McpError::new(McpErrorCode::MissingField, "stdio server requires command")
                })?;
                validate_command(command)?;
                if let Some(cwd) = &self.cwd {
                    validate_relative_path(cwd, "cwd", MAX_PATH_BYTES, MAX_PATH_DEPTH)?;
                }
                if self.args.len() > MAX_ARGS {
                    return Err(McpError::new(
                        McpErrorCode::InvalidValue,
                        "argument list exceeds the bounded limit",
                    ));
                }
                for argument in &self.args {
                    validate_text(argument, MAX_ARG_BYTES, "argument")?;
                    if argument_has_inline_secret(argument) {
                        return Err(McpError::new(
                            McpErrorCode::InlineSecret,
                            "argument carries an inline secret; use an environment reference",
                        ));
                    }
                }
                if self.env.len() > MAX_ENV_ENTRIES {
                    return Err(McpError::new(
                        McpErrorCode::InvalidValue,
                        "env map exceeds the bounded limit",
                    ));
                }
                for (key, value) in &self.env {
                    validate_env_name(key)?;
                    validate_text(value, MAX_ENV_VALUE_BYTES, "env value")?;
                    validate_config_value(key, value)?;
                }
            }
            McpTransport::Http => {
                if self.command.is_some()
                    || !self.args.is_empty()
                    || self.cwd.is_some()
                    || !self.env.is_empty()
                {
                    return Err(McpError::new(
                        McpErrorCode::ConflictingTransport,
                        "http server must not declare command, args, cwd, or env",
                    ));
                }
                let url = self.url.as_deref().ok_or_else(|| {
                    McpError::new(McpErrorCode::MissingField, "http server requires url")
                })?;
                validate_url(url)?;
                if self.headers.len() > MAX_HEADERS {
                    return Err(McpError::new(
                        McpErrorCode::InvalidValue,
                        "header map exceeds the bounded limit",
                    ));
                }
                for (key, value) in &self.headers {
                    validate_header_name(key)?;
                    validate_text(value, MAX_ENV_VALUE_BYTES, "header value")?;
                    validate_config_value(key, value)?;
                }
            }
        }
        Ok(())
    }

    fn validate_tools(&self) -> Result<(), McpError> {
        validate_tool_patterns(&self.tools.include, "tools.include")?;
        validate_tool_patterns(&self.tools.exclude, "tools.exclude")?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredMcpServer {
    pub scope: McpScope,
    pub source_root: PathBuf,
    pub spec: McpServerSpec,
}

#[derive(Debug, Clone, Default)]
pub struct McpRegistry {
    servers: BTreeMap<String, RegisteredMcpServer>,
}

impl McpRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        scope: McpScope,
        source_root: &Path,
        spec: McpServerSpec,
    ) -> Result<(), McpError> {
        spec.validate()?;
        validate_source_root(source_root)?;
        if let Some(cwd) = &spec.cwd {
            ensure_within(source_root, cwd)?;
        }
        if self.servers.contains_key(&spec.name) {
            return Err(McpError::new(
                McpErrorCode::DuplicateServer,
                format!("MCP server {:?} is already registered", spec.name),
            ));
        }
        self.servers.insert(
            spec.name.clone(),
            RegisteredMcpServer {
                scope,
                source_root: source_root.to_path_buf(),
                spec,
            },
        );
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.servers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredMcpServer> {
        self.servers.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.servers.keys().map(String::as_str)
    }

    /// Declarative only: no child process, socket, DNS lookup, or credential read is performed.
    pub fn activation_plan(&self, policy: &ActivationPolicy) -> Vec<PlannedMcpServer> {
        self.servers
            .values()
            .map(|registered| {
                let spec = &registered.spec;
                let state = if !spec.enabled {
                    ServerActivationState::Disabled(ActivationDenial::ManifestDisabled)
                } else if !policy.is_enabled(&spec.name) {
                    ServerActivationState::Disabled(ActivationDenial::NotExplicitlyEnabled)
                } else {
                    ServerActivationState::Active
                };
                PlannedMcpServer {
                    name: spec.name.clone(),
                    transport: spec.transport,
                    capabilities: spec.capabilities.clone(),
                    trust: spec.trust,
                    external_process: spec.transport == McpTransport::Stdio,
                    network_required: spec.transport == McpTransport::Http,
                    state,
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActivationPolicy {
    enabled: BTreeSet<String>,
}

impl ActivationPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enable(&mut self, name: impl Into<String>) {
        self.enabled.insert(name.into());
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled.contains(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationDenial {
    ManifestDisabled,
    NotExplicitlyEnabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerActivationState {
    Active,
    Disabled(ActivationDenial),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedMcpServer {
    pub name: String,
    pub transport: McpTransport,
    pub capabilities: Vec<McpCapability>,
    pub trust: McpTrust,
    pub external_process: bool,
    pub network_required: bool,
    pub state: ServerActivationState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcId {
    Number(i64),
    String(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    pub id: Option<RpcId>,
    pub method: String,
    pub params: Option<Value>,
}

/// Parse one bounded JSON-RPC 2.0 request or notification frame.
pub fn parse_request_frame(frame: &[u8]) -> Result<RpcRequest, McpError> {
    if frame.len() > MAX_FRAME_BYTES {
        return Err(McpError::new(
            McpErrorCode::TooLarge,
            format!("frame exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    let text = std::str::from_utf8(frame).map_err(|error| {
        McpError::new(
            McpErrorCode::Malformed,
            format!("frame is not UTF-8: {error}"),
        )
    })?;
    let value: Value = serde_json::from_str(text).map_err(|error| {
        McpError::new(
            McpErrorCode::Malformed,
            format!("frame is not JSON: {error}"),
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| McpError::new(McpErrorCode::Malformed, "frame root must be an object"))?;
    for key in object.keys() {
        if !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params") {
            return Err(McpError::new(
                McpErrorCode::UnknownField,
                format!("unknown request field {key:?}"),
            ));
        }
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::new(
            McpErrorCode::Malformed,
            "jsonrpc must be \"2.0\"",
        ));
    }
    let id = match object.get("id") {
        None => None,
        Some(Value::Number(number)) => {
            let integer = number.as_i64().ok_or_else(|| {
                McpError::new(
                    McpErrorCode::InvalidValue,
                    "id must be an integer or string",
                )
            })?;
            Some(RpcId::Number(integer))
        }
        Some(Value::String(raw)) => {
            validate_rpc_id(raw)?;
            Some(RpcId::String(raw.clone()))
        }
        Some(_) => {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                "id must be an integer or string",
            ));
        }
    };
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::new(McpErrorCode::MissingField, "request requires method"))?;
    if method.is_empty()
        || method.len() > MAX_METHOD_BYTES
        || !method
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "method must be a bounded identifier",
        ));
    }
    let params = match object.get("params") {
        None => None,
        Some(Value::Object(map)) => Some(Value::Object(map.clone())),
        Some(_) => {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                "params must be an object when present",
            ));
        }
    };
    Ok(RpcRequest {
        id,
        method: method.to_owned(),
        params,
    })
}

/// Encode one bounded JSON-RPC result frame. Oversized output is rejected, never truncated.
pub fn encode_result_frame(id: &RpcId, result: &Value) -> Result<String, McpError> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id_value(id),
        "result": result,
    });
    let text = serde_json::to_string(&payload).map_err(|error| {
        McpError::new(
            McpErrorCode::Malformed,
            format!("cannot encode result frame: {error}"),
        )
    })?;
    enforce_frame_size(&text)?;
    Ok(text)
}

/// Encode one bounded JSON-RPC error frame; the message is truncated to a fixed budget.
pub fn encode_error_frame(
    id: Option<&RpcId>,
    code: i64,
    message: &str,
) -> Result<String, McpError> {
    let message = truncate_chars(message, MAX_ERROR_CHARS);
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id.map(id_value).unwrap_or(Value::Null),
        "error": {"code": code, "message": message},
    });
    let text = serde_json::to_string(&payload).map_err(|error| {
        McpError::new(
            McpErrorCode::Malformed,
            format!("cannot encode error frame: {error}"),
        )
    })?;
    enforce_frame_size(&text)?;
    Ok(text)
}

fn id_value(id: &RpcId) -> Value {
    match id {
        RpcId::Number(number) => Value::from(*number),
        RpcId::String(raw) => Value::String(raw.clone()),
    }
}

fn enforce_frame_size(text: &str) -> Result<(), McpError> {
    if text.len() > MAX_FRAME_BYTES {
        return Err(McpError::new(
            McpErrorCode::TooLarge,
            format!("encoded frame exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcpManifest {
    mcp_servers: BTreeMap<String, RawMcpServer>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcpServer {
    version: Option<String>,
    transport: Option<String>,
    capabilities: Option<Vec<String>>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    enabled: Option<bool>,
    timeout_seconds: Option<u64>,
    trust: Option<String>,
    auth: Option<String>,
    tools: Option<RawToolFilter>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawToolFilter {
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

/// Parse a bounded `mcp_servers` manifest. Output is sorted by server name.
pub fn parse_manifest(input: &str) -> Result<Vec<McpServerSpec>, McpError> {
    if input.len() > MAX_MANIFEST_BYTES {
        return Err(McpError::new(
            McpErrorCode::TooLarge,
            format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
        ));
    }
    if input.trim().is_empty() {
        return Err(McpError::new(McpErrorCode::Malformed, "manifest is empty"));
    }
    let raw: RawMcpManifest = serde_yaml::from_str(input).map_err(yaml_error)?;
    if raw.mcp_servers.len() > MAX_SERVERS {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "server count exceeds the bounded limit",
        ));
    }
    let mut specs = Vec::with_capacity(raw.mcp_servers.len());
    for (name, server) in raw.mcp_servers {
        specs.push(parse_server(name, server)?);
    }
    specs.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(specs)
}

fn parse_server(name: String, raw: RawMcpServer) -> Result<McpServerSpec, McpError> {
    validate_name(&name)?;
    let version = raw.version.ok_or_else(|| missing("version"))?;
    validate_version(&version)?;
    let transport_raw = raw.transport.ok_or_else(|| missing("transport"))?;
    let transport = McpTransport::parse(&transport_raw)?;
    let capability_values = raw.capabilities.ok_or_else(|| missing("capabilities"))?;
    if capability_values.len() > MAX_CAPABILITIES {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "capability list exceeds the bounded limit",
        ));
    }
    let mut capabilities = Vec::with_capacity(capability_values.len());
    for capability in capability_values {
        capabilities.push(McpCapability::parse(&capability)?);
    }
    capabilities.sort();
    if raw.auth.as_deref().unwrap_or("none") != "none" {
        return Err(McpError::new(
            McpErrorCode::UnsupportedAuth,
            "only auth: none is accepted by this bounded lane",
        ));
    }
    let trust = match raw.trust {
        Some(value) => McpTrust::parse(&value)?,
        None => McpTrust::Untrusted,
    };
    let tools = raw
        .tools
        .map(|filter| McpToolFilter {
            include: filter.include.unwrap_or_default(),
            exclude: filter.exclude.unwrap_or_default(),
        })
        .unwrap_or_default();
    let spec = McpServerSpec {
        name,
        version,
        transport,
        capabilities,
        command: raw.command,
        args: raw.args.unwrap_or_default(),
        cwd: raw.cwd,
        env: raw.env.unwrap_or_default(),
        url: raw.url,
        headers: raw.headers.unwrap_or_default(),
        enabled: raw.enabled.unwrap_or(false),
        timeout_seconds: raw.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        trust,
        tools,
    };
    spec.validate()?;
    Ok(spec)
}

fn missing(field: &str) -> McpError {
    McpError::new(
        McpErrorCode::MissingField,
        format!("missing required field {field:?}"),
    )
}

fn yaml_error(error: serde_yaml::Error) -> McpError {
    let text = error.to_string();
    let code = if text.contains("unknown field") {
        McpErrorCode::UnknownField
    } else if text.contains("missing field") {
        McpErrorCode::MissingField
    } else {
        McpErrorCode::Malformed
    };
    McpError::new(code, format!("manifest: {text}"))
}

fn validate_name(name: &str) -> Result<(), McpError> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(McpError::new(
            McpErrorCode::InvalidName,
            format!("invalid MCP server name {name:?}"),
        ));
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), McpError> {
    let valid = !version.is_empty()
        && version.len() <= MAX_VERSION_BYTES
        && version.as_bytes()[0].is_ascii_alphanumeric()
        && version.bytes().any(|byte| byte.is_ascii_digit())
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'));
    if !valid {
        return Err(McpError::new(
            McpErrorCode::InvalidVersion,
            format!("invalid version {version:?}"),
        ));
    }
    Ok(())
}

fn validate_command(command: &str) -> Result<(), McpError> {
    if command.is_empty()
        || command.len() > MAX_COMMAND_BYTES
        || command.trim() != command
        || command.contains('/')
        || command.contains('\\')
        || !command
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
    {
        return Err(McpError::new(
            McpErrorCode::InvalidPath,
            format!("command must be a bare executable name, got {command:?}"),
        ));
    }
    Ok(())
}

fn validate_text(value: &str, max_bytes: usize, field: &str) -> Result<(), McpError> {
    if value.len() > max_bytes || value.trim() != value || value.chars().any(char::is_control) {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("{field} is empty, oversized, or contains control/edge whitespace"),
        ));
    }
    Ok(())
}

fn validate_env_name(name: &str) -> Result<(), McpError> {
    if name.is_empty()
        || name.len() > MAX_ENV_KEY_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        || !(name.as_bytes()[0].is_ascii_uppercase() || name.as_bytes()[0] == b'_')
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("invalid environment variable name {name:?}"),
        ));
    }
    Ok(())
}

fn validate_header_name(name: &str) -> Result<(), McpError> {
    if name.is_empty()
        || name.len() > MAX_ENV_KEY_BYTES
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("invalid header name {name:?}"),
        ));
    }
    Ok(())
}

fn validate_config_value(key: &str, value: &str) -> Result<(), McpError> {
    if let Some(reference) = env_reference(value) {
        return validate_bounded_identifier(reference, MAX_ENV_KEY_BYTES, "environment reference");
    }
    if looks_secret_key(key) || contains_literal_secret(value) {
        return Err(McpError::new(
            McpErrorCode::InlineSecret,
            format!("configuration key {key:?} must use a ${{VAR}} environment reference"),
        ));
    }
    Ok(())
}

fn validate_rpc_id(raw: &str) -> Result<(), McpError> {
    if raw.is_empty()
        || raw.len() > MAX_ID_BYTES
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "id must be a bounded, control-free string",
        ));
    }
    Ok(())
}

fn validate_bounded_identifier(raw: &str, max_bytes: usize, field: &str) -> Result<(), McpError> {
    if raw.is_empty()
        || raw.len() > max_bytes
        || !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || !(raw.as_bytes()[0].is_ascii_alphabetic() || raw.as_bytes()[0] == b'_')
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("invalid {field} {raw:?}"),
        ));
    }
    Ok(())
}

fn validate_relative_path(
    raw: &str,
    field: &str,
    max_bytes: usize,
    max_depth: usize,
) -> Result<(), McpError> {
    if raw.is_empty() || raw.len() > max_bytes || raw.trim() != raw {
        return Err(McpError::new(
            McpErrorCode::InvalidPath,
            format!("{field} must be a bounded relative path"),
        ));
    }
    if raw.contains('\\') || raw.chars().any(char::is_control) {
        return Err(McpError::new(
            McpErrorCode::InvalidPath,
            format!("{field} contains a forbidden path character"),
        ));
    }
    let path = Path::new(raw);
    if path.is_absolute() || has_windows_prefix(raw) {
        return Err(McpError::new(
            McpErrorCode::PathEscape,
            format!("{field} must be relative, got {raw:?}"),
        ));
    }
    let mut depth = 0;
    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(McpError::new(
                McpErrorCode::PathEscape,
                format!("{field} contains a forbidden path component"),
            ));
        };
        depth += 1;
        let part = part.to_str().ok_or_else(|| {
            McpError::new(
                McpErrorCode::InvalidPath,
                format!("{field} is not valid UTF-8"),
            )
        })?;
        if part.is_empty()
            || part.len() > MAX_PATH_COMPONENT_BYTES
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(McpError::new(
                McpErrorCode::InvalidPath,
                format!("{field} contains an invalid component {part:?}"),
            ));
        }
    }
    if depth == 0 || depth > max_depth {
        return Err(McpError::new(
            McpErrorCode::InvalidPath,
            format!("{field} depth must be between 1 and {max_depth}"),
        ));
    }
    Ok(())
}

fn has_windows_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || raw.starts_with("//")
}

fn validate_source_root(root: &Path) -> Result<(), McpError> {
    let raw = root.to_str().ok_or_else(|| {
        McpError::new(McpErrorCode::InvalidValue, "source root is not valid UTF-8")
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
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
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

fn ensure_within(root: &Path, relative: &str) -> Result<(), McpError> {
    let candidate = root.join(relative);
    if !candidate.starts_with(root) {
        return Err(McpError::new(
            McpErrorCode::PathEscape,
            format!("declared path {relative:?} escapes the source root"),
        ));
    }
    Ok(())
}

fn validate_url(raw: &str) -> Result<(), McpError> {
    if raw.is_empty()
        || raw.len() > MAX_URL_BYTES
        || raw.trim() != raw
        || raw.chars().any(char::is_whitespace)
        || raw.chars().any(char::is_control)
    {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "url is empty, oversized, or contains whitespace",
        ));
    }
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| McpError::new(McpErrorCode::InvalidValue, "url must include a scheme"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("unsupported url scheme {scheme:?}"),
        ));
    }
    if rest.contains('@') || rest.contains('#') || rest.contains('?') {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "url must not contain userinfo, query, or fragment components",
        ));
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            "url requires a host",
        ));
    }
    if scheme == "http" {
        let host = authority
            .strip_prefix('[')
            .and_then(|value| value.split_once(']').map(|(host, _)| host))
            .unwrap_or_else(|| {
                authority
                    .rsplit_once(':')
                    .map_or(authority, |(host, _)| host)
            });
        if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                "plaintext http is limited to loopback hosts",
            ));
        }
    }
    Ok(())
}

fn looks_secret_key(key: &str) -> bool {
    let key = key.trim_start_matches('-').to_ascii_lowercase();
    SECRET_KEY_MARKERS.iter().any(|marker| key.contains(marker))
}

fn contains_literal_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    value.trim_start().starts_with("sk-")
        || SECRET_VALUE_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
        || SECRET_ASSIGNMENTS
            .iter()
            .any(|marker| lower.contains(marker))
}

fn argument_has_inline_secret(argument: &str) -> bool {
    if let Some((key, value)) = argument.split_once('=') {
        if looks_secret_key(key) && env_reference(value).is_none() {
            return true;
        }
        if env_reference(value).is_some() {
            return false;
        }
    }
    contains_literal_secret(argument)
}

fn env_reference(value: &str) -> Option<&str> {
    let inner = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))?;
    inner.strip_prefix("env:").or(Some(inner))
}

fn validate_tool_patterns(patterns: &[String], field: &str) -> Result<(), McpError> {
    if patterns.len() > MAX_TOOL_PATTERNS {
        return Err(McpError::new(
            McpErrorCode::InvalidValue,
            format!("{field} exceeds the bounded limit"),
        ));
    }
    let mut seen = BTreeSet::new();
    for pattern in patterns {
        if pattern.is_empty()
            || pattern.len() > MAX_TOOL_PATTERN_BYTES
            || !pattern.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'-' | b'.' | b'*' | b'?' | b':')
            })
        {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                format!("{field} contains an invalid pattern {pattern:?}"),
            ));
        }
        if !seen.insert(pattern.as_str()) {
            return Err(McpError::new(
                McpErrorCode::InvalidValue,
                format!("{field} contains a duplicate pattern {pattern:?}"),
            ));
        }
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
