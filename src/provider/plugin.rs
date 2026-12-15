//! Provider plugins (oracle: `providers/plugin_reload.py` and
//! `hermes_cli/plugin_provider_requests.py`).
//!
//! Two seams live here:
//!
//! 1. Reloadable provider trees: every Python plugin tree is fingerprinted, copied to a frozen
//!    snapshot and imported under a versioned module name. A complete import publishes into a home
//!    layer; a failed import leaves the previous version serving. Registrations and aliases owned by
//!    one plugin are swapped whole and a reload never takes a name another plugin owns.
//! 2. Credentialed provider requests made BY core FOR a plugin: the plugin never reads the auth
//!    store or sees the token. Hermes resolves the credential itself, attaches the auth headers,
//!    sends only to the provider's origin allowlist, never follows redirects and returns status,
//!    headers and body.
//!
//! Unlike the Python module this port models imports as explicit data (`ProviderStagingLayer`) so
//! the publish/retain rules are testable without an interpreter. The on-disk tree fingerprint is a
//! truncated SHA-256 rather than SHA-1; the value is opaque and only compared within the process.

use crate::home::ProfileHome;
use crate::plugins::{parse_manifest, PluginManifest, MAX_PLUGIN_MANIFEST_BYTES};
use crate::provider::auth::{
    ensure_fresh_tokens, resolve_provider_credential, Environment, OAuthHttp, OAuthTokenStore,
    ProviderCredentialRequest, RefreshConfig, TokenLayout,
};
use crate::tls::HttpStream;
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Formatter};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    ".git",
    "node_modules",
    "tests",
    "evals",
    ".venv",
];
const SNAPSHOT_SKIP_DIRS: &[&str] = &["__pycache__", ".git", "node_modules", ".venv"];
const SNAPSHOT_PREFIX: &str = "owned-";

static SNAPSHOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// ── Frozen snapshots and tree fingerprints ─────────────────────────────────────────────────────────

/// Per-process parent of frozen copies under `<hermes_root>/runtime/provider-plugins`.
pub fn provider_snapshot_root(default_hermes_root: &Path) -> PathBuf {
    default_hermes_root.join("runtime").join("provider-plugins")
}

/// This process's snapshot root. Copies are removed on drop; a crashed process leaves its root,
/// which a later process may reclaim by name.
pub struct ProviderPluginSnapshots {
    root: PathBuf,
}

impl ProviderPluginSnapshots {
    pub fn open(parent: &Path) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        let sequence = SNAPSHOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = parent.join(format!(
            "{SNAPSHOT_PREFIX}{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A frozen copy of `plugin_dir` for `module_name`, named like the original. The tree is copied
    /// into a private directory and published by one rename, so a concurrent reader never sees a
    /// half-written copy. An already-published target is reused.
    pub fn snapshot(&self, plugin_dir: &Path, module_name: &str) -> io::Result<PathBuf> {
        if module_name.is_empty()
            || module_name.contains('/')
            || module_name.contains('\\')
            || module_name == "."
            || module_name == ".."
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid snapshot module name",
            ));
        }
        let Some(name) = plugin_dir.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "plugin directory has no file name",
            ));
        };
        let parent = self.root.join(module_name);
        let target = parent.join(name);
        if target.is_dir() {
            return Ok(target);
        }
        fs::create_dir_all(&parent)?;
        let sequence = SNAPSHOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let private = parent.join(format!(".copy-{}-{sequence}", std::process::id()));
        fs::create_dir(&private)?;
        let copied = private.join(name);
        let result = copy_tree(plugin_dir, &copied).and_then(|()| fs::rename(&copied, &target));
        let _ = fs::remove_dir_all(&private);
        match result {
            Ok(()) => Ok(target),
            Err(_) if target.is_dir() => Ok(target),
            Err(error) => Err(error),
        }
    }
}

impl Drop for ProviderPluginSnapshots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Digest of the plugin's Python files and manifest (`path:size:mtime_ns`, sorted, top 12 hex
/// chars). Moves whenever an update rewrites code or manifest, however the plugin was installed.
pub fn tree_fingerprint(plugin_dir: &Path) -> io::Result<String> {
    let mut entries = Vec::new();
    collect_fingerprint_entries(plugin_dir, plugin_dir, &mut entries)?;
    entries.sort();
    let mut hasher = Sha256::new();
    hasher.update(entries.join("\n").as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn collect_fingerprint_entries(
    base: &Path,
    directory: &Path,
    entries: &mut Vec<String>,
) -> io::Result<()> {
    let mut children: Vec<_> = fs::read_dir(directory)?.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let path = child.path();
        let name = child.file_name();
        let name = name.to_string_lossy();
        let file_type = child.file_type()?;
        if file_type.is_dir() {
            if SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            collect_fingerprint_entries(base, &path, entries)?;
        } else if file_type.is_file()
            && (name.ends_with(".py") || name == "plugin.yaml" || name == "plugin.yml")
        {
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let relative = path.strip_prefix(base).unwrap_or(&path);
            let relative = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let modified_ns = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            entries.push(format!("{relative}:{}:{modified_ns}", metadata.len()));
        }
    }
    Ok(())
}

fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    let mut children: Vec<_> = fs::read_dir(source)?.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let name = child.file_name();
        let name = name.to_string_lossy();
        if SNAPSHOT_SKIP_DIRS.contains(&name.as_ref()) {
            continue;
        }
        let path = child.path();
        let file_type = child.file_type()?;
        let destination = target.join(&*name);
        if file_type.is_dir() {
            copy_tree(&path, &destination)?;
        } else if file_type.is_file() {
            fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}

// ── Home layer staging and publication ─────────────────────────────────────────────────────────────

/// One provider profile registration contributed by a model-provider plugin.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProfileRegistration {
    pub name: String,
    pub provider: String,
    pub api_mode: Option<String>,
    pub base_url: Option<String>,
    pub models: Vec<String>,
    pub env_vars: Vec<String>,
    pub ambient_credentials: bool,
    pub hosted: bool,
    /// Env var naming a separate per-account login directory this profile's CLI keeps
    /// (`login_dir_env_var`, e.g. `CLAUDE_CONFIG_DIR`).
    pub login_dir_env_var: Option<String>,
    /// CLI-login credential source ids this provider serves itself
    /// (`serves_cli_logins`), e.g. `claude_code`.
    pub serves_cli_logins: Vec<String>,
    /// Next step shown when the provider's external command is missing
    /// (`missing_command_hint`), pure text (no subprocess).
    pub missing_command_hint: Option<String>,
    /// Env assignments the provider's own sign-in needs for this profile's login
    /// (`login_env`), shown before the binary in sign-in hints.
    pub login_env: BTreeMap<String, String>,
    pub fields: BTreeMap<String, Value>,
}

/// Everything the import of one tree registered, before it is published.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderStagingLayer {
    pub registry: BTreeMap<String, ProviderProfileRegistration>,
    pub aliases: BTreeMap<String, String>,
    /// Versioned module names whose provider profiles are hosted (run in the plugin host process).
    pub hosted: BTreeSet<String>,
    /// `plugin dir name -> reason` for import failures or profiles a hosted plugin refused.
    pub errors: BTreeMap<String, String>,
}

/// Result of loading one tree: whether the module became loadable, and what it registered.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderImport {
    pub module_loaded: bool,
    pub staging: ProviderStagingLayer,
}

/// The profile's live provider-plugin layer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderPluginLayer {
    registry: BTreeMap<String, ProviderProfileRegistration>,
    owner: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    hosted: BTreeSet<String>,
    /// `base plugin name -> (tree fingerprint, versioned module name)`
    trees: BTreeMap<String, (String, String)>,
    pub errors: BTreeMap<String, String>,
    generation: u64,
}

impl ProviderPluginLayer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn registry(&self) -> &BTreeMap<String, ProviderProfileRegistration> {
        &self.registry
    }

    pub fn get(&self, name: &str) -> Option<&ProviderProfileRegistration> {
        self.registry.get(name)
    }

    pub fn owner(&self, name: &str) -> Option<&str> {
        self.owner.get(name).map(String::as_str)
    }

    pub fn aliases(&self) -> &BTreeMap<String, String> {
        &self.aliases
    }

    pub fn resolve_alias<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if let Some(target) = self.aliases.get(name) {
            return self
                .registry
                .contains_key(target)
                .then_some(target.as_str());
        }
        self.registry.contains_key(name).then_some(name)
    }

    pub fn hosted(&self) -> &BTreeSet<String> {
        &self.hosted
    }

    pub fn tree(&self, base_name: &str) -> Option<&(String, String)> {
        self.trees.get(base_name)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Swap `base_name`'s registrations for `staging`'s. A first import keeps scan order; a reload
    /// only overwrites names this plugin already owns and never steals another plugin's name.
    /// Aliases of removed registrations are dropped; an alias into a name the plugin keeps is
    /// replaced whole.
    pub fn publish(
        &mut self,
        base_name: &str,
        module_name: &str,
        fingerprint: &str,
        staging: &ProviderStagingLayer,
        replacing: bool,
    ) {
        let previous: BTreeSet<String> = self
            .owner
            .iter()
            .filter(|(_, owner)| owner.as_str() == base_name)
            .map(|(name, _)| name.clone())
            .collect();
        for (name, profile) in &staging.registry {
            if replacing
                && self
                    .owner
                    .get(name)
                    .map(String::as_str)
                    .unwrap_or(base_name)
                    != base_name
            {
                continue;
            }
            self.registry.insert(name.clone(), profile.clone());
            self.owner.insert(name.clone(), base_name.to_owned());
        }
        let mut aliases: BTreeMap<String, String> = self
            .aliases
            .iter()
            .filter(|(_, target)| !previous.contains(*target))
            .map(|(alias, target)| (alias.clone(), target.clone()))
            .collect();
        for (alias, target) in &staging.aliases {
            if self.owner.get(target).map(String::as_str) == Some(base_name) {
                aliases.insert(alias.clone(), target.clone());
            }
        }
        self.aliases = aliases;
        for name in previous.iter() {
            if !staging.registry.contains_key(name) {
                self.registry.remove(name);
                self.owner.remove(name);
            }
        }
        if let Some((_, previous_module)) = self.trees.get(base_name) {
            self.hosted.remove(previous_module);
        }
        self.hosted.extend(staging.hosted.iter().cloned());
        self.trees.insert(
            base_name.to_owned(),
            (fingerprint.to_owned(), module_name.to_owned()),
        );
        self.generation += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderPluginLoad {
    Unchanged,
    Published { changed: bool, module_name: String },
    Failed { error: String },
}

/// A home layer plus this process's snapshot parent. Imports are an injected closure so the
/// publish/retain contract does not depend on a Python runtime.
pub struct ProviderPluginRuntime {
    pub layer: ProviderPluginLayer,
    snapshots: ProviderPluginSnapshots,
}

impl ProviderPluginRuntime {
    pub fn open(snapshot_parent: &Path) -> io::Result<Self> {
        Ok(Self {
            layer: ProviderPluginLayer::new(),
            snapshots: ProviderPluginSnapshots::open(snapshot_parent)?,
        })
    }

    pub fn snapshots(&self) -> &ProviderPluginSnapshots {
        &self.snapshots
    }

    pub fn layer(&self) -> &ProviderPluginLayer {
        &self.layer
    }

    /// Load `plugin_dir` as `base_name` unless that exact tree is already live. `load` receives the
    /// versioned module name and the snapshot parent it may freeze its copy under.
    pub fn load(
        &mut self,
        base_name: &str,
        plugin_dir: &Path,
        load: impl FnOnce(&str, &Path) -> Result<ProviderImport, String>,
    ) -> ProviderPluginLoad {
        let some_name = plugin_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let dir_name = some_name.unwrap_or_else(|| base_name.to_owned());
        let fingerprint = match tree_fingerprint(plugin_dir) {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                let error = format!("{error}");
                self.layer.errors.insert(dir_name, error.clone());
                return ProviderPluginLoad::Failed { error };
            }
        };
        let live = self.layer.trees.get(base_name).cloned();
        if live.as_ref().map(|(live_fp, _)| live_fp.as_str()) == Some(fingerprint.as_str()) {
            return ProviderPluginLoad::Unchanged;
        }
        let module_name = format!("{base_name}_{fingerprint}");
        let replacing = live.is_some();
        match load(&module_name, self.snapshots.root()) {
            Ok(outcome) if outcome.module_loaded => {
                self.layer.publish(
                    base_name,
                    &module_name,
                    &fingerprint,
                    &outcome.staging,
                    replacing,
                );
                if let Some(refused) = outcome.staging.errors.get(&dir_name) {
                    self.layer.errors.insert(dir_name, refused.clone());
                } else {
                    self.layer.errors.remove(&dir_name);
                }
                ProviderPluginLoad::Published {
                    changed: replacing,
                    module_name,
                }
            }
            Ok(outcome) => {
                if let Some(error) = outcome.staging.errors.get(&dir_name) {
                    self.layer.errors.insert(dir_name.clone(), error.clone());
                    ProviderPluginLoad::Failed {
                        error: error.clone(),
                    }
                } else {
                    let error = format!("provider plugin {dir_name} failed to import");
                    self.layer.errors.insert(dir_name, error.clone());
                    ProviderPluginLoad::Failed { error }
                }
            }
            Err(error) => {
                self.layer.errors.insert(dir_name, error.clone());
                ProviderPluginLoad::Failed { error }
            }
        }
    }
}

// ── Credentialed provider requests ──────────────────────────────────────────────────────────────────

/// The user has no usable sign-in for the provider in this profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderNotSignedIn(pub String);

impl fmt::Display for ProviderNotSignedIn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProviderNotSignedIn {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl ProviderResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRequestError {
    PermissionDenied(String),
    NotSignedIn(String),
    InvalidProvider(String),
    InvalidRequest(String),
    Transport(String),
}

impl fmt::Display for ProviderRequestError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied(message)
            | Self::NotSignedIn(message)
            | Self::InvalidProvider(message)
            | Self::InvalidRequest(message)
            | Self::Transport(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ProviderRequestError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProviderOrigin {
    pub scheme: &'static str,
    pub host: String,
    pub port: u16,
}

pub const CODEX_PROVIDER: &str = "openai-codex";

/// Keys of `plugin_provider_requests._PROVIDERS`: provider ids whose sign-in Hermes owns.
pub const CORE_SIGN_IN_PROVIDERS: &[&str] = &[CODEX_PROVIDER];

/// Origins a provider's token may be sent to.
pub fn provider_origins(provider: &str) -> Option<Vec<ProviderOrigin>> {
    match provider {
        CODEX_PROVIDER => Some(vec![
            ProviderOrigin {
                scheme: "https",
                host: "chatgpt.com".to_owned(),
                port: 443,
            },
            ProviderOrigin {
                scheme: "https",
                host: "api.openai.com".to_owned(),
                port: 443,
            },
        ]),
        _ => None,
    }
}

/// `(scheme, lowercase host, port)` of an absolute URL, with the scheme's default port filled in.
/// User info, fragments, non-http(s) schemes and unreadable hosts/ports are refused.
pub fn url_origin(url: &str) -> Option<ProviderOrigin> {
    if url.is_empty()
        || url.bytes().any(|byte| byte <= b' ' || byte == 0x7f)
        || url.contains('@')
        || url.contains('#')
    {
        return None;
    }
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        ("http", rest)
    } else {
        return None;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let (host, port_text) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let suffix = &rest[end + 1..];
        let port = match suffix.strip_prefix(':') {
            Some(port) => Some(port),
            None if suffix.is_empty() => None,
            None => return None,
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'))
    {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = match port_text {
        Some(text) => {
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let port: u16 = text.parse().ok()?;
            if port == 0 {
                return None;
            }
            port
        }
        None => default_port,
    };
    Some(ProviderOrigin {
        scheme: if scheme == "https" { "https" } else { "http" },
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// One resolution of the provider credential. `auth_headers` are inserted after caller headers
/// with the same names are removed; `credential_base` must be on the provider's allowlist too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialedAuth {
    pub auth_headers: BTreeMap<String, String>,
    pub credential_base: String,
}

pub trait ProviderAuthResolver {
    fn resolve(&self, provider: &str, url: &str) -> Result<CredentialedAuth, ProviderRequestError>;
}

/// The single outbound request sent with a credential attached. Redirects are never followed; a
/// 3xx response is returned to the plugin as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundProviderRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
}

pub trait ProviderHttpTransport {
    fn send(
        &self,
        request: OutboundProviderRequest,
    ) -> Result<ProviderResponse, ProviderRequestError>;
}

/// Build the outbound request after every attribution/declaration/origin check. Never runs the
/// transport; returns the request with credentials attached.
pub fn prepare_credentialed_request(
    manifest: &PluginManifest,
    plugin_dir: &Path,
    provider: &str,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
    resolver: &dyn ProviderAuthResolver,
) -> Result<OutboundProviderRequest, ProviderRequestError> {
    if method.is_empty()
        || method.len() > 32
        || !method
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
    {
        return Err(ProviderRequestError::InvalidRequest(format!(
            "invalid HTTP method {method:?}"
        )));
    }
    let plugin_clients = manifest
        .declared_oauth_clients(plugin_dir)
        .map_err(|error| ProviderRequestError::InvalidRequest(error.to_string()))?;
    let plugin_client = plugin_clients.iter().find(|client| client.id == provider);
    let origins: Vec<ProviderOrigin> = if let Some(client) = plugin_client {
        // A plugin's own `oauth:` entry wins over a core provider under the same id.
        client
            .hosts
            .iter()
            .map(|host| ProviderOrigin {
                scheme: "https",
                host: host.to_ascii_lowercase(),
                port: 443,
            })
            .collect()
    } else {
        let Some(origins) = provider_origins(provider) else {
            return Err(ProviderRequestError::InvalidProvider(format!(
                "No signed-in requests for provider '{provider}' (supported: {CODEX_PROVIDER}, \
                 or an id the plugin declares under oauth: in plugin.yaml)"
            )));
        };
        if !manifest
            .requires_auth
            .iter()
            .any(|declared| declared == provider)
        {
            return Err(ProviderRequestError::PermissionDenied(format!(
                "Plugin '{}' must declare `requires_auth: [{provider}]` in plugin.yaml",
                plugin_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| manifest.name.clone())
            )));
        }
        origins
    };
    if plugin_client.is_some() && url.contains('@') {
        return Err(ProviderRequestError::PermissionDenied(format!(
            "Refusing to send the {provider} sign-in to a URL with user info"
        )));
    }
    let Some(origin) = url_origin(url) else {
        return Err(ProviderRequestError::PermissionDenied(format!(
            "Refusing to send the {provider} sign-in to {url:?}"
        )));
    };
    if !origins.contains(&origin) {
        return Err(ProviderRequestError::PermissionDenied(format!(
            "Refusing to send the {provider} sign-in to {}",
            origin.host
        )));
    }
    let auth = resolver.resolve(provider, url)?;
    let credential_origin = url_origin(&auth.credential_base);
    if !credential_origin.is_some_and(|origin| origins.contains(&origin)) {
        return Err(ProviderRequestError::PermissionDenied(format!(
            "This profile's {provider} credential routes to a custom endpoint; refusing"
        )));
    }
    let mut outbound = headers.clone();
    for name in auth.auth_headers.keys() {
        let lower = name.to_ascii_lowercase();
        outbound.retain(|key, _| key.to_ascii_lowercase() != lower);
    }
    for (name, value) in &auth.auth_headers {
        outbound.insert(name.clone(), value.clone());
    }
    Ok(OutboundProviderRequest {
        method: method.to_ascii_uppercase(),
        url: url.to_owned(),
        headers: outbound,
        body,
    })
}

/// Resolve the installed plugin directory whose code is at `caller_file`: the nearest ancestor
/// under one of `plugin_roots` containing `plugin.yaml`/`plugin.yml`, else the root's first path
/// component. `None` means the caller is not plugin code.
pub fn calling_plugin_dir(caller_file: &Path, plugin_roots: &[PathBuf]) -> Option<PathBuf> {
    let absolute = absolute_path(caller_file);
    let resolved = fs::canonicalize(&absolute).unwrap_or_else(|_| absolute.clone());
    for candidate in [absolute, resolved] {
        for root in plugin_roots {
            let root_abs = absolute_path(root);
            let root_resolved = fs::canonicalize(&root_abs).unwrap_or_else(|_| root_abs.clone());
            for root in [root_abs, root_resolved] {
                let Ok(relative) = candidate.strip_prefix(&root) else {
                    continue;
                };
                if relative.as_os_str().is_empty() {
                    continue;
                }
                let mut current = candidate.parent();
                while let Some(parent) = current {
                    if parent == root {
                        break;
                    }
                    if parent.join("plugin.yaml").is_file() || parent.join("plugin.yml").is_file() {
                        return Some(parent.to_path_buf());
                    }
                    current = parent.parent();
                }
                if let Some(first) = relative.components().next() {
                    if let Component::Normal(part) = first {
                        return Some(root.join(part));
                    }
                }
            }
        }
    }
    None
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn read_manifest_at(plugin_dir: &Path) -> Result<PluginManifest, ProviderRequestError> {
    for name in ["plugin.yaml", "plugin.yml"] {
        let path = plugin_dir.join(name);
        if !path.is_file() {
            continue;
        }
        let metadata = fs::metadata(&path).map_err(|error| {
            ProviderRequestError::PermissionDenied(format!(
                "plugin manifest is unreadable: {error}"
            ))
        })?;
        if metadata.len() > MAX_PLUGIN_MANIFEST_BYTES as u64 {
            return Err(ProviderRequestError::PermissionDenied(
                "plugin manifest exceeds the bounded limit".to_owned(),
            ));
        }
        let text = fs::read_to_string(&path).map_err(|error| {
            ProviderRequestError::PermissionDenied(format!(
                "plugin manifest is unreadable: {error}"
            ))
        })?;
        return parse_manifest(&text).map_err(|error| {
            ProviderRequestError::PermissionDenied(format!("plugin manifest is invalid: {error}"))
        });
    }
    Err(ProviderRequestError::PermissionDenied(
        "installed plugin has no plugin.yaml".to_owned(),
    ))
}

/// The full credentialed request seam: attribute the caller to an installed plugin, read its
/// manifest, check the declaration and origins, resolve the credential, attach it and send once.
/// The token never appears in the returned response or in an error.
#[allow(clippy::too_many_arguments)]
pub fn credentialed_provider_request(
    caller_file: &Path,
    plugin_roots: &[PathBuf],
    provider: &str,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
    resolver: &dyn ProviderAuthResolver,
    transport: &dyn ProviderHttpTransport,
) -> Result<ProviderResponse, ProviderRequestError> {
    let Some(plugin_dir) = calling_plugin_dir(caller_file, plugin_roots) else {
        return Err(ProviderRequestError::PermissionDenied(
            "credentialed_provider_request must be called from an installed plugin's code"
                .to_owned(),
        ));
    };
    let manifest = read_manifest_at(&plugin_dir)?;
    let outbound = prepare_credentialed_request(
        &manifest,
        &plugin_dir,
        provider,
        method,
        url,
        headers,
        body,
        resolver,
    )?;
    transport.send(outbound)
}

pub fn declared_auth_providers(manifest: &PluginManifest) -> Vec<String> {
    manifest
        .requires_auth
        .iter()
        .map(|provider| provider.trim().to_owned())
        .filter(|provider| !provider.is_empty())
        .collect()
}

/// One line for install/show surfaces; empty when the plugin declares no sign-in use.
pub fn requires_auth_notice(manifest: &PluginManifest) -> String {
    let providers = declared_auth_providers(manifest);
    let sign_in = if providers.is_empty() {
        String::new()
    } else {
        format!(
            "Uses your sign-in for: {} (Hermes sends the requests; the plugin never receives the token)",
            providers.join(", ")
        )
    };
    [sign_in, manifest.oauth_notice()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

// Keep `ProviderNotSignedIn` constructible from resolvers without leaking internals.
impl From<ProviderNotSignedIn> for ProviderRequestError {
    fn from(error: ProviderNotSignedIn) -> Self {
        Self::NotSignedIn(error.0)
    }
}

// ── Codex credential resolver (real auth-store seam) ────────────────────────────────────────────

pub const CODEX_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECONDS: i64 = 120;
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

const CODEX_NOT_SIGNED_IN: &str = "Not signed in to Codex in Hermes. Run `hermes auth add openai-codex --type oauth` or sign in to OpenAI Codex under Providers in the Hermes desktop app.";

/// `codex_account_headers` from `agent/codex_headers.py`: workspace headers derived from the OAuth
/// JWT. A malformed token drops the headers rather than failing.
pub fn codex_account_headers(access_token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let token = access_token.trim();
    if token.is_empty() {
        return headers;
    }
    let Some(payload) = token.split('.').nth(1) else {
        return headers;
    };
    let payload = payload.trim_end_matches('=');
    let Ok(decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        return headers;
    };
    let Ok(claims) = serde_json::from_slice::<Value>(&decoded) else {
        return headers;
    };
    let Some(auth) = claims.get("https://api.openai.com/auth") else {
        return headers;
    };
    if let Some(account_id) = auth.get("chatgpt_account_id").and_then(Value::as_str) {
        if !account_id.is_empty() {
            headers.insert("ChatGPT-Account-ID".to_owned(), account_id.to_owned());
        }
    }
    let residency = auth
        .get("chatgpt_data_residency")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            auth.get("chatgpt_compute_residency")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        });
    if let Some(residency) = residency {
        headers.insert(
            "x-openai-internal-codex-residency".to_owned(),
            residency.trim().to_owned(),
        );
    }
    headers
}

/// Production Codex resolver: locks the profile's auth store, refreshes an expiring token through
/// the injected OAuth transport, falls back to the credential pool, and returns the bearer (plus
/// JWT-derived account headers for `chatgpt.com`). Tokens never appear in errors.
pub struct CodexCredentialResolver<'a> {
    pub home: &'a ProfileHome,
    pub env: &'a dyn Environment,
    pub oauth_http: &'a dyn OAuthHttp,
    pub refresh_config: RefreshConfig,
    pub base_url: Option<String>,
}

impl<'a> CodexCredentialResolver<'a> {
    pub fn new(
        home: &'a ProfileHome,
        env: &'a dyn Environment,
        oauth_http: &'a dyn OAuthHttp,
    ) -> Self {
        Self {
            home,
            env,
            oauth_http,
            refresh_config: RefreshConfig::new(CODEX_OAUTH_TOKEN_URL, CODEX_OAUTH_CLIENT_ID),
            base_url: None,
        }
    }

    pub fn with_refresh_config(mut self, config: RefreshConfig) -> Self {
        self.refresh_config = config;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    fn credential_base(&self) -> String {
        self.base_url
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                self.env
                    .get("HERMES_CODEX_BASE_URL")
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_CODEX_BASE_URL.to_owned())
            .trim()
            .trim_end_matches('/')
            .to_owned()
    }
}

impl ProviderAuthResolver for CodexCredentialResolver<'_> {
    fn resolve(&self, provider: &str, url: &str) -> Result<CredentialedAuth, ProviderRequestError> {
        if provider != CODEX_PROVIDER {
            return Err(ProviderRequestError::InvalidProvider(format!(
                "No signed-in requests for provider {provider:?} (supported: {CODEX_PROVIDER}, \
                 or an id the plugin declares under oauth: in plugin.yaml)"
            )));
        }
        // Hold the same profile auth lock the rest of Hermes uses while reading, refreshing and
        // saving, so two processes cannot rotate one refresh token.
        fs::create_dir_all(&self.home.home).map_err(|error| {
            ProviderRequestError::Transport(format!("cannot prepare profile home: {error}"))
        })?;
        let lock_path = self.home.home.join("auth.lock");
        let lock = open_auth_lock(&lock_path)?;
        acquire_auth_lock(&lock)?;

        let store = OAuthTokenStore::new(self.home, CODEX_PROVIDER, TokenLayout::Nested);
        let token = match ensure_fresh_tokens(
            &store,
            self.oauth_http,
            &self.refresh_config,
            CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
        ) {
            Ok(Some(tokens)) => tokens.access_token().expose().to_owned(),
            Ok(None) => {
                let request = ProviderCredentialRequest {
                    provider: CODEX_PROVIDER,
                    env: self.env,
                    home: Some(self.home),
                    qwen_token_path: None,
                };
                match resolve_provider_credential(&request) {
                    Ok(credential) => credential.key.expose().to_owned(),
                    Err(error) => {
                        let message = error.message();
                        if message.contains("No Codex credentials stored") {
                            return Err(ProviderRequestError::NotSignedIn(
                                CODEX_NOT_SIGNED_IN.to_owned(),
                            ));
                        }
                        return Err(ProviderRequestError::Transport(format!(
                            "Codex credential resolution failed: {message}"
                        )));
                    }
                }
            }
            Err(error) => {
                return Err(ProviderRequestError::Transport(format!(
                    "Codex credential refresh failed: {}",
                    error.message()
                )));
            }
        };
        drop(lock);
        let token = token.trim().to_owned();
        if token.is_empty() {
            return Err(ProviderRequestError::NotSignedIn(
                CODEX_NOT_SIGNED_IN.to_owned(),
            ));
        }
        let mut auth_headers = if url_origin(url).is_some_and(|origin| origin.host == "chatgpt.com")
        {
            codex_account_headers(&token)
        } else {
            BTreeMap::new()
        };
        auth_headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
        Ok(CredentialedAuth {
            auth_headers,
            credential_base: self.credential_base(),
        })
    }
}

fn open_auth_lock(path: &Path) -> Result<fs::File, ProviderRequestError> {
    let mut options = fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path).map_err(|error| {
        ProviderRequestError::Transport(format!("cannot open profile auth lock: {error}"))
    })
}

fn acquire_auth_lock(file: &fs::File) -> Result<(), ProviderRequestError> {
    #[cfg(unix)]
    {
        rustix::fs::flock(file, rustix::fs::FlockOperation::LockExclusive).map_err(|error| {
            ProviderRequestError::Transport(format!("cannot lock profile auth store: {error}"))
        })?;
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

// ── Bounded single-request TLS transport ────────────────────────────────────────────────────────

const MAX_PROVIDER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROVIDER_HEADER_BYTES: usize = 64 * 1024;

/// Real HTTP/1.1 transport for credentialed provider requests. One request, `Connection: close`,
/// bounded response, never follows redirects (a 3xx is returned to the plugin as-is).
pub struct TlsProviderTransport {
    pub timeout: Duration,
}

impl Default for TlsProviderTransport {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
        }
    }
}

struct ProviderEndpoint {
    secure: bool,
    host: String,
    port: u16,
    host_header: String,
    request_target: String,
}

fn parse_provider_endpoint(url: &str) -> Result<ProviderEndpoint, ProviderRequestError> {
    let origin = url_origin(url).ok_or_else(|| {
        ProviderRequestError::InvalidRequest("unreadable provider request URL".into())
    })?;
    if url.is_empty()
        || url.bytes().any(|byte| byte <= b' ' || byte == 0x7f)
        || url.contains('@')
        || url.contains('#')
    {
        return Err(ProviderRequestError::InvalidRequest(
            "unreadable provider request URL".into(),
        ));
    }
    let rest = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else {
        return Err(ProviderRequestError::InvalidRequest(
            "unreadable provider request URL".into(),
        ));
    };
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    let request_target = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    if request_target
        .bytes()
        .any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(ProviderRequestError::InvalidRequest(
            "invalid provider request target".into(),
        ));
    }
    let host_header = authority.to_owned();
    Ok(ProviderEndpoint {
        secure: origin.scheme == "https",
        host: origin.host,
        port: origin.port,
        host_header,
        request_target,
    })
}

fn header_is_valid(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
}

impl ProviderHttpTransport for TlsProviderTransport {
    fn send(
        &self,
        request: OutboundProviderRequest,
    ) -> Result<ProviderResponse, ProviderRequestError> {
        if request.method.is_empty()
            || request.method.len() > 32
            || !request
                .method
                .bytes()
                .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
        {
            return Err(ProviderRequestError::InvalidRequest(format!(
                "invalid HTTP method {:?}",
                request.method
            )));
        }
        let endpoint = parse_provider_endpoint(&request.url)?;
        for (name, value) in &request.headers {
            if !header_is_valid(name, value) {
                return Err(ProviderRequestError::InvalidRequest(
                    "provider request contains an invalid header".into(),
                ));
            }
        }
        let addresses: Vec<_> = (endpoint.host.as_str(), endpoint.port)
            .to_socket_addrs()
            .map_err(|error| {
                ProviderRequestError::Transport(format!("cannot resolve provider host: {error}"))
            })?
            .collect();
        if addresses.is_empty() {
            return Err(ProviderRequestError::Transport(
                "provider host resolved no address".into(),
            ));
        }
        if !endpoint.secure && addresses.iter().any(|address| !address.ip().is_loopback()) {
            return Err(ProviderRequestError::InvalidRequest(
                "plain http provider URL resolved outside loopback".into(),
            ));
        }
        let mut tcp = None;
        let mut last_error = None;
        for address in &addresses {
            match TcpStream::connect_timeout(address, self.timeout) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            ProviderRequestError::Transport(format!(
                "cannot connect to provider: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address available".to_owned())
            ))
        })?;
        let mut stream =
            HttpStream::establish(endpoint.secure, tcp, &endpoint.host, self.timeout, None)
                .map_err(|error| {
                    ProviderRequestError::Transport(format!(
                        "provider TLS handshake failed: {error}"
                    ))
                })?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|error| {
                ProviderRequestError::Transport(format!(
                    "provider read timeout setup failed: {error}"
                ))
            })?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|error| {
                ProviderRequestError::Transport(format!(
                    "provider write timeout setup failed: {error}"
                ))
            })?;

        let body = request.body.unwrap_or_default();
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            request.method, endpoint.request_target, endpoint.host_header
        );
        for (name, value) in &request.headers {
            if !header_is_valid(name, value) {
                return Err(ProviderRequestError::InvalidRequest(
                    "provider request contains an invalid header".into(),
                ));
            }
            let lower = name.to_ascii_lowercase();
            if lower == "host" {
                continue;
            }
            if matches!(
                lower.as_str(),
                "connection" | "content-length" | "transfer-encoding" | "expect"
            ) {
                continue;
            }
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        if !body.is_empty() || matches!(request.method.as_str(), "POST" | "PUT" | "PATCH") {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .and_then(|_| stream.write_all(&body))
            .and_then(|_| stream.shutdown(std::net::Shutdown::Write))
            .map_err(|error| {
                ProviderRequestError::Transport(format!("provider request write failed: {error}"))
            })?;
        let mut response = Vec::new();
        stream
            .take((MAX_PROVIDER_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut response)
            .map_err(|error| {
                ProviderRequestError::Transport(format!("provider response read failed: {error}"))
            })?;
        if response.len() > MAX_PROVIDER_RESPONSE_BYTES {
            return Err(ProviderRequestError::Transport(
                "provider response exceeds the bounded limit".into(),
            ));
        }
        parse_provider_response(&response)
    }
}

fn parse_provider_response(response: &[u8]) -> Result<ProviderResponse, ProviderRequestError> {
    let (head_len, separator_len) = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| (position, 4))
        .or_else(|| {
            response
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|position| (position, 2))
        })
        .ok_or_else(|| {
            ProviderRequestError::Transport("provider returned an incomplete HTTP response".into())
        })?;
    if head_len > MAX_PROVIDER_HEADER_BYTES {
        return Err(ProviderRequestError::Transport(
            "provider response headers exceed the bounded limit".into(),
        ));
    }
    let head = std::str::from_utf8(&response[..head_len]).map_err(|_| {
        ProviderRequestError::Transport("provider returned invalid HTTP headers".into())
    })?;
    let mut lines = head.lines();
    let status_line = lines.next().ok_or_else(|| {
        ProviderRequestError::Transport("provider returned an empty HTTP status line".into())
    })?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(ProviderRequestError::Transport(
            "provider returned an invalid HTTP status line".into(),
        ));
    }
    let status: u16 = parts
        .next()
        .and_then(|code| code.parse().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| {
            ProviderRequestError::Transport("provider returned an invalid HTTP status".into())
        })?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ProviderRequestError::Transport(
                "provider returned a malformed HTTP header".into(),
            ));
        };
        let name = name.trim().to_ascii_lowercase();
        if !header_is_valid(&name, value.trim()) {
            return Err(ProviderRequestError::Transport(
                "provider returned an invalid HTTP header".into(),
            ));
        }
        headers.insert(name, value.trim().to_owned());
    }
    let raw_body = &response[head_len + separator_len..];
    let chunked = headers.get("transfer-encoding").is_some_and(|value| {
        value
            .to_ascii_lowercase()
            .split(',')
            .any(|part| part.trim() == "chunked")
    });
    let body = if chunked {
        decode_chunked_provider_body(raw_body)?
    } else if let Some(length) = headers.get("content-length") {
        let length: usize = length.parse().map_err(|_| {
            ProviderRequestError::Transport("provider returned an invalid content-length".into())
        })?;
        if raw_body.len() < length {
            return Err(ProviderRequestError::Transport(
                "provider response body was shorter than content-length".into(),
            ));
        }
        raw_body[..length].to_vec()
    } else {
        raw_body.to_vec()
    };
    Ok(ProviderResponse {
        status,
        headers,
        body,
    })
}

fn decode_chunked_provider_body(mut body: &[u8]) -> Result<Vec<u8>, ProviderRequestError> {
    let mut decoded = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") else {
            return Err(ProviderRequestError::Transport(
                "provider returned a truncated chunked body".into(),
            ));
        };
        let line = std::str::from_utf8(&body[..line_end]).map_err(|_| {
            ProviderRequestError::Transport("provider returned an invalid chunk size".into())
        })?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            ProviderRequestError::Transport("provider returned an invalid chunk size".into())
        })?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(decoded);
        }
        if decoded.len().saturating_add(size) > MAX_PROVIDER_RESPONSE_BYTES {
            return Err(ProviderRequestError::Transport(
                "provider chunked body exceeds the bounded limit".into(),
            ));
        }
        if body.len() < size + 2 {
            return Err(ProviderRequestError::Transport(
                "provider returned a truncated chunk".into(),
            ));
        }
        decoded.extend_from_slice(&body[..size]);
        if &body[size..size + 2] != b"\r\n" {
            return Err(ProviderRequestError::Transport(
                "provider returned a malformed chunk terminator".into(),
            ));
        }
        body = &body[size + 2..];
    }
}
