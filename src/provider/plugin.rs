//! Provider plugins (oracle: `providers/plugin_reload.py` and
//! `hermes_cli/plugin_provider_requests.py`).
//!
//! Three seams live here:
//!
//! 1. Reloadable provider trees: every Python plugin tree is fingerprinted, copied to a frozen
//!    snapshot and imported under a versioned module name. A complete import publishes into a home
//!    layer; a failed import leaves the previous version serving. Registrations and aliases owned by
//!    one plugin are swapped whole and a reload never takes a name another plugin owns.
//! 2. Credentialed provider requests made BY core FOR a plugin: the plugin never reads the auth
//!    store or sees the token. Hermes resolves the credential itself, attaches the auth headers,
//!    sends only to the provider's origin allowlist, never follows redirects and returns status,
//!    headers and body.
//! 3. External-process provider logins: the `login_args` profile seam that resolves a provider's
//!    CLI, builds its scrubbed login environment, runs it under a timeout/cancel contract, parses
//!    its sign-in URL without publishing split reads, and maps exit codes and failures into the
//!    OAuth web routes' session poll shape. Secret values from the login environment are redacted
//!    from output and error messages.
//!
//! Unlike the Python module this port models imports as explicit data (`ProviderStagingLayer`) so
//! the publish/retain rules are testable without an interpreter. The on-disk tree fingerprint is a
//! truncated SHA-256 rather than SHA-1; the value is opaque and only compared within the process.

use crate::home::ProfileHome;
use crate::plugins::{parse_manifest, PluginManifest, MAX_PLUGIN_MANIFEST_BYTES};
use crate::provider::auth::{
    ensure_fresh_tokens, oauth_client_id_from_env, resolve_provider_credential, Environment,
    OAuthHttp, OAuthTokenStore, ProviderCredentialRequest, RefreshConfig, TokenLayout,
    CODEX_OAUTH_CLIENT_ID_ENV,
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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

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

/// Digest of the plugin's Python files and manifest (`path:size:mtime_ns:content_digest`,
/// sorted, top 12 hex chars). Content is included because Windows filesystem timestamps have
/// coarse granularity: a same-size rewrite inside one tick keeps size and mtime but still moves
/// the fingerprint. Moves whenever an update rewrites code or manifest, however installed.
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
            let content_digest = match fs::read(&path) {
                Ok(bytes) => {
                    let digest = Sha256::digest(&bytes);
                    let mut hex = String::with_capacity(16);
                    for byte in digest.iter().take(8) {
                        hex.push_str(&format!("{byte:02x}"));
                    }
                    hex
                }
                Err(_) => String::new(),
            };
            entries.push(format!(
                "{relative}:{}:{modified_ns}:{content_digest}",
                metadata.len()
            ));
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
    let caller_headers: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let auth_headers: Vec<(String, String)> = auth
        .auth_headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let outbound: BTreeMap<String, String> =
        super::merge_headers_ci(&[&caller_headers, &auth_headers])
            .into_iter()
            .collect();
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
        let client_id =
            oauth_client_id_from_env(env, CODEX_OAUTH_CLIENT_ID_ENV).unwrap_or_default();
        Self {
            home,
            env,
            oauth_http,
            refresh_config: RefreshConfig::new(CODEX_OAUTH_TOKEN_URL, client_id),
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

    /// The stored Sign in with ChatGPT registration, when the account signed in
    /// through the plan lane.
    fn siwc_registration(
        &self,
    ) -> Result<Option<crate::provider::siwc::SiwcRegistration>, ProviderRequestError> {
        let provider = crate::provider::siwc::provider_id();
        crate::provider::siwc::read_registration(&self.home.home, &provider)
            .map_err(|error| {
                ProviderRequestError::Transport(format!(
                    "cannot read the stored ChatGPT registration: {}",
                    error.message()
                ))
            })
    }

    /// Resolve the plan lane: the stored access token, refreshed with the
    /// account's issued client id.
    ///
    /// No API key is ever substituted here: an OpenAI API key cannot serve the
    /// ChatGPT plan models, and the plan lane must not silently bill the API.
    fn resolve_siwc(
        &self,
        registration: &crate::provider::siwc::SiwcRegistration,
    ) -> Result<CredentialedAuth, ProviderRequestError> {
        let provider = crate::provider::siwc::provider_id();
        let store = OAuthTokenStore::new(self.home, &provider, TokenLayout::Nested);
        let tokens = store
            .load()
            .map_err(|error| {
                ProviderRequestError::Transport(format!(
                    "cannot read the stored ChatGPT tokens: {}",
                    error.message()
                ))
            })?
            .ok_or_else(|| ProviderRequestError::NotSignedIn(CODEX_NOT_SIGNED_IN.to_owned()))?;
        let Some(issued_client_id) = registration
            .issued_client_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(ProviderRequestError::NotSignedIn(
                crate::provider::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned(),
            ));
        };
        let token = if tokens.is_expiring(
            CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
            crate::provider::auth::now_epoch(),
        ) {
            let Some(refresh_token) = tokens.refresh_token() else {
                return Err(ProviderRequestError::NotSignedIn(
                    crate::provider::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned(),
                ));
            };
            let response =
                crate::provider::siwc::refresh(self.oauth_http, issued_client_id, refresh_token)
                    .map_err(|error| {
                        if crate::provider::auth::is_unusable_refresh_code(error.code()) {
                            let _ =
                                crate::provider::runtime::siwc_clear_tokens(self.home, &provider);
                            ProviderRequestError::NotSignedIn(
                                crate::provider::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned(),
                            )
                        } else {
                            ProviderRequestError::Transport(format!(
                                "ChatGPT token refresh failed: {}",
                                error.message()
                            ))
                        }
                    })?;
            store.save(&response.tokens).map_err(|error| {
                ProviderRequestError::Transport(format!(
                    "cannot store the refreshed ChatGPT tokens: {}",
                    error.message()
                ))
            })?;
            response.tokens.access_token().expose().to_owned()
        } else {
            tokens.access_token().expose().to_owned()
        };
        let token = token.trim().to_owned();
        if token.is_empty() {
            return Err(ProviderRequestError::NotSignedIn(
                CODEX_NOT_SIGNED_IN.to_owned(),
            ));
        }
        let mut auth_headers = BTreeMap::new();
        auth_headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
        Ok(CredentialedAuth {
            auth_headers,
            credential_base: self.siwc_credential_base(),
        })
    }

    /// The plan lane calls the public Responses API, not the ChatGPT backend.
    fn siwc_credential_base(&self) -> String {
        self.base_url
            .clone()
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .unwrap_or_else(|| crate::provider::siwc::SIWC_RESOURCE.to_owned())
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

        // The Sign in with ChatGPT lane stores its own registration next to the
        // tokens. When it is present the account is on the plan lane: refresh it
        // with the issued client id and never substitute another credential.
        if let Some(registration) = self.siwc_registration()? {
            return self.resolve_siwc(&registration);
        }

        let store = OAuthTokenStore::new(self.home, CODEX_PROVIDER, TokenLayout::Nested);
        let expired_without_client_id = self.refresh_config.client_id.trim().is_empty()
            && matches!(
                store.load(),
                Ok(Some(tokens))
                    if tokens.is_expiring(
                        CODEX_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
                        crate::provider::auth::now_epoch(),
                    )
            );
        if expired_without_client_id {
            return Err(ProviderRequestError::Transport(format!(
                "Codex OAuth token expired and no OAuth client ID is configured. Set {CODEX_OAUTH_CLIENT_ID_ENV} in the profile .env or process environment, sign in again, or use OPENAI_API_KEY."
            )));
        }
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

// ---------------------------------------------------------------------------
// External-process provider profiles and the `login_args` CLI seam
// ---------------------------------------------------------------------------

/// OAuth session flow name for an external-process provider sign-in.
pub const CLI_LOGIN_FLOW: &str = "cli_login";
/// Default account id: the profile's own login.
pub const CLI_LOGIN_PRIMARY: &str = "primary";
/// Account id that mints a fresh login directory under `cli-logins/<provider>/`.
pub const CLI_LOGIN_NEW: &str = "new";
/// Poll response fields shared with the dashboard URL flow.
pub const CLI_LOGIN_EXPIRES_IN: u64 = 15 * 60;
/// Dashboard poll cadence in seconds.
pub const CLI_LOGIN_POLL_INTERVAL: f64 = 1.0;
/// Output retained from the sign-in process (characters).
pub const CLI_LOGIN_OUTPUT_CAP: usize = 16_384;
/// Raw output retained before ANSI stripping so escape sequences split across reads still parse.
const RAW_OUTPUT_CAP: usize = 65_536;
/// Default time a sign-in process may run before it is killed.
pub const CLI_LOGIN_DEFAULT_TIMEOUT_MS: u64 = CLI_LOGIN_EXPIRES_IN * 1000;

/// External-process fields of a provider profile, parsed from plugin/profile data.
///
/// The existing [`ProviderProfileRegistration`] already carries the auth-independent fields
/// (`login_dir_env_var`, `serves_cli_logins`, `missing_command_hint`, `login_env`); its extensible
/// `fields` map carries the process/login keys (`auth_type`, `process_command`, `process_args`,
/// `process_command_env_vars`, `process_args_env_var`, `login_args`, `base_url`,
/// `base_url_env_var`, ...). Keeping this as its own value avoids changing that public struct's
/// literal shape while giving the web routes one typed view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalProcessProfile {
    pub provider_id: String,
    pub display_name: String,
    pub auth_type: String,
    pub process_command: String,
    pub process_args: Vec<String>,
    pub process_command_env_vars: Vec<String>,
    pub process_args_env_var: String,
    pub login_args: Vec<String>,
    pub login_dir_env_var: String,
    pub login_env: BTreeMap<String, String>,
    pub missing_command_hint: Option<String>,
    pub base_url: String,
    pub base_url_env_var: String,
    pub serves_cli_logins: Vec<String>,
    pub aliases: Vec<String>,
    pub secret_env_vars: Vec<String>,
    pub login_timeout: Duration,
}

impl Default for ExternalProcessProfile {
    fn default() -> Self {
        Self {
            provider_id: String::new(),
            display_name: String::new(),
            auth_type: "api_key".to_owned(),
            process_command: String::new(),
            process_args: Vec::new(),
            process_command_env_vars: Vec::new(),
            process_args_env_var: String::new(),
            login_args: Vec::new(),
            login_dir_env_var: String::new(),
            login_env: BTreeMap::new(),
            missing_command_hint: None,
            base_url: String::new(),
            base_url_env_var: String::new(),
            serves_cli_logins: Vec::new(),
            aliases: Vec::new(),
            secret_env_vars: Vec::new(),
            login_timeout: Duration::from_millis(CLI_LOGIN_DEFAULT_TIMEOUT_MS),
        }
    }
}

impl ExternalProcessProfile {
    /// True when this profile declares the external-process sign-in CLI Hermes can run.
    pub fn has_cli_login(&self) -> bool {
        self.auth_type == "external_process" && !self.login_args.is_empty()
    }

    /// Build the typed external-process view from an existing registration.
    pub fn from_registration(registration: &ProviderProfileRegistration) -> Self {
        let fields: serde_json::Map<String, Value> = registration
            .fields
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let field_str = |key: &str| value_string(fields.get(key), key).ok().flatten();
        let mut profile = Self::from_fields_object(&fields, &registration.name);
        if let Some(display_name) = field_str("display_name") {
            profile.display_name = display_name;
        }
        if let Some(login_dir_env_var) = &registration.login_dir_env_var {
            let trimmed = login_dir_env_var.trim();
            if !trimmed.is_empty() {
                profile.login_dir_env_var = trimmed.to_owned();
            }
        }
        if !registration.serves_cli_logins.is_empty() {
            profile.serves_cli_logins = registration.serves_cli_logins.clone();
        }
        if registration.missing_command_hint.is_some() {
            profile.missing_command_hint = registration.missing_command_hint.clone();
        }
        if !registration.login_env.is_empty() {
            profile.login_env = registration.login_env.clone();
        }
        if let Some(Value::Object(extra)) = fields.get("login_env") {
            for (key, value) in extra {
                if let Some(value) = value.as_str() {
                    profile.login_env.insert(key.clone(), value.to_owned());
                }
            }
        }
        profile
    }

    /// Parse a profile from a JSON object, accepting fields either at the top level or nested under
    /// `fields` (the plugin profile layout).
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "provider profile must be a JSON object".to_owned())?;
        let mut merged = serde_json::Map::new();
        if let Some(Value::Object(fields)) = object.get("fields") {
            for (key, value) in fields {
                merged.insert(key.clone(), value.clone());
            }
        }
        for (key, value) in object {
            if key != "fields" {
                merged.insert(key.clone(), value.clone());
            }
        }
        let merged = Value::Object(merged);
        let provider_id = merged
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| merged.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "provider profile requires a non-empty name".to_owned())?
            .to_owned();
        let fields = merged
            .as_object()
            .ok_or_else(|| "provider profile must be a JSON object".to_owned())?;
        for key in [
            "process_args",
            "process_command_env_vars",
            "login_args",
            "serves_cli_logins",
            "aliases",
            "secret_env_vars",
        ] {
            value_string_list(fields.get(key), key)?;
        }
        for key in [
            "auth_type",
            "process_command",
            "process_args_env_var",
            "base_url",
            "base_url_env_var",
        ] {
            value_string(fields.get(key), key)?;
        }
        let mut profile = Self::from_fields_object(fields, &provider_id);
        if let Some(name) = value_string(fields.get("display_name"), "display_name")? {
            profile.display_name = name;
        }
        for key in ["missing_command_hint", "login_dir_env_var"] {
            if let Some(value) = value_string(fields.get(key), key)? {
                if key == "missing_command_hint" {
                    profile.missing_command_hint = Some(value);
                } else {
                    profile.login_dir_env_var = value;
                }
            }
        }
        if let Some(Value::Object(env)) = fields.get("login_env") {
            for (key, value) in env {
                let value = value
                    .as_str()
                    .ok_or_else(|| format!("login_env.{key} must be a string"))?;
                profile.login_env.insert(key.clone(), value.to_owned());
            }
        }
        if let Some(timeout) = numeric_value(fields.get("login_timeout_ms")) {
            profile.login_timeout = Duration::from_millis(timeout);
        }
        Ok(profile)
    }

    fn from_fields_object(fields: &serde_json::Map<String, Value>, provider_id: &str) -> Self {
        let mut profile = Self {
            provider_id: provider_id.to_owned(),
            display_name: provider_id.to_owned(),
            ..Self::default()
        };
        let explicit_auth = value_string(fields.get("auth_type"), "auth_type")
            .ok()
            .flatten();
        let process_hint =
            fields.contains_key("process_command") || fields.contains_key("login_args");
        profile.auth_type = explicit_auth.unwrap_or_else(|| {
            if process_hint {
                "external_process".to_owned()
            } else {
                "api_key".to_owned()
            }
        });
        if let Some(command) = value_string(fields.get("process_command"), "process_command")
            .ok()
            .flatten()
        {
            profile.process_command = command;
        }
        profile.process_args =
            value_string_list(fields.get("process_args"), "process_args").unwrap_or_default();
        profile.process_command_env_vars = value_string_list(
            fields.get("process_command_env_vars"),
            "process_command_env_vars",
        )
        .unwrap_or_default();
        profile.process_args_env_var =
            value_string(fields.get("process_args_env_var"), "process_args_env_var")
                .ok()
                .flatten()
                .unwrap_or_default();
        profile.login_args =
            value_string_list(fields.get("login_args"), "login_args").unwrap_or_default();
        profile.login_dir_env_var =
            value_string(fields.get("login_dir_env_var"), "login_dir_env_var")
                .ok()
                .flatten()
                .unwrap_or_default();
        profile.missing_command_hint =
            value_string(fields.get("missing_command_hint"), "missing_command_hint")
                .ok()
                .flatten();
        profile.base_url = value_string(fields.get("base_url"), "base_url")
            .ok()
            .flatten()
            .unwrap_or_default();
        profile.base_url_env_var = value_string(fields.get("base_url_env_var"), "base_url_env_var")
            .ok()
            .flatten()
            .unwrap_or_default();
        profile.serves_cli_logins =
            value_string_list(fields.get("serves_cli_logins"), "serves_cli_logins")
                .unwrap_or_default();
        profile.aliases = value_string_list(fields.get("aliases"), "aliases").unwrap_or_default();
        profile.secret_env_vars =
            value_string_list(fields.get("secret_env_vars"), "secret_env_vars").unwrap_or_default();
        if let Some(timeout) = numeric_value(fields.get("login_timeout_ms")) {
            profile.login_timeout = Duration::from_millis(timeout);
        }
        profile
    }
}

/// Parse a list (or map) of profile objects into external-process profiles.
pub fn parse_provider_profiles(value: &Value) -> Result<Vec<ExternalProcessProfile>, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(ExternalProcessProfile::from_value)
            .collect(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("providers") {
                return items
                    .iter()
                    .map(ExternalProcessProfile::from_value)
                    .collect();
            }
            if map.contains_key("name") || map.contains_key("id") || map.contains_key("fields") {
                return Ok(vec![ExternalProcessProfile::from_value(value)?]);
            }
            let mut profiles = Vec::new();
            for (name, entry) in map {
                let mut entry = entry.clone();
                let Some(object) = entry.as_object_mut() else {
                    return Err(format!("provider profile {name} must be an object"));
                };
                if !object.contains_key("name") && !object.contains_key("id") {
                    object.insert("name".to_owned(), Value::String(name.clone()));
                }
                profiles.push(ExternalProcessProfile::from_value(&entry)?);
            }
            Ok(profiles)
        }
        _ => Err("provider profiles must be an array or object".to_owned()),
    }
}

fn value_string(value: Option<&Value>, key: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn value_string_list(value: Option<&Value>, key: &str) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![text.clone()])
            }
        }
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key}[{index}] must be a string"))
            })
            .collect(),
        Some(_) => Err(format!("{key} must be a string or array of strings")),
    }
}

fn numeric_value(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

// --- Registered external-process profiles -----------------------------------

#[derive(Default)]
struct ExternalProfileRegistry {
    profiles: BTreeMap<String, ExternalProcessProfile>,
    aliases: BTreeMap<String, String>,
}

static EXTERNAL_PROFILES: LazyLock<RwLock<ExternalProfileRegistry>> =
    LazyLock::new(|| RwLock::new(ExternalProfileRegistry::default()));

/// Register an external-process profile and its aliases.
pub fn register_external_profile(profile: ExternalProcessProfile) {
    if profile.provider_id.trim().is_empty() {
        return;
    }
    let provider_id = profile.provider_id.clone();
    let mut registry = EXTERNAL_PROFILES
        .write()
        .expect("external profile registry");
    registry.aliases.retain(|_, target| target != &provider_id);
    for alias in &profile.aliases {
        let alias = alias.trim();
        if !alias.is_empty() && alias != provider_id {
            registry
                .aliases
                .insert(alias.to_owned(), provider_id.clone());
        }
    }
    registry.profiles.insert(provider_id, profile);
}

/// Register the external-process view of an existing provider profile registration.
pub fn register_provider_profile(registration: &ProviderProfileRegistration) {
    register_external_profile(ExternalProcessProfile::from_registration(registration));
}

/// Remove a profile and every alias pointing at it.
pub fn unregister_external_profile(provider_id: &str) {
    let mut registry = EXTERNAL_PROFILES
        .write()
        .expect("external profile registry");
    registry.profiles.remove(provider_id);
    registry.aliases.retain(|_, target| target != provider_id);
}

/// Clear the registry (tests and plugin reload teardown).
pub fn clear_external_profiles() {
    let mut registry = EXTERNAL_PROFILES
        .write()
        .expect("external profile registry");
    registry.profiles.clear();
    registry.aliases.clear();
}

/// Look up any registered external-process profile by id or alias.
pub fn registered_external_profile(provider_id: &str) -> Option<ExternalProcessProfile> {
    let registry = EXTERNAL_PROFILES.read().expect("external profile registry");
    if let Some(profile) = registry.profiles.get(provider_id) {
        return Some(profile.clone());
    }
    let canonical = registry.aliases.get(provider_id)?;
    registry.profiles.get(canonical).cloned()
}

/// Look up the profile only when it declares a runnable CLI login.
pub fn cli_login_profile(provider_id: &str) -> Option<ExternalProcessProfile> {
    registered_external_profile(provider_id).filter(ExternalProcessProfile::has_cli_login)
}

/// All registered external-process profiles in deterministic id order.
pub fn registered_external_profiles() -> Vec<ExternalProcessProfile> {
    EXTERNAL_PROFILES
        .read()
        .expect("external profile registry")
        .profiles
        .values()
        .cloned()
        .collect()
}

// --- Command resolution and login errors -----------------------------------

/// Resolve the configured command from its profile/env overrides, falling back to the profile's
/// default when a pinned override is stale.
pub fn external_process_command(
    profile: &ExternalProcessProfile,
    env: &BTreeMap<String, String>,
) -> String {
    for name in &profile.process_command_env_vars {
        if let Some(value) = env.get(name).map(|value| value.trim()) {
            if !value.is_empty() {
                return value.to_owned();
            }
        }
    }
    profile.process_command.clone()
}

/// Resolve an executable path: explicit paths are checked directly, bare names are searched on
/// `PATH` and the user-local bin directory.
pub fn resolve_external_process_command(
    command: &str,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let expanded = expand_command_path(command, env);
    if expanded.components().count() > 1 || expanded.is_absolute() {
        let path = if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(expanded)
        };
        return is_executable_file(&path).then_some(path);
    }
    let mut directories: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = env.get("PATH") {
        for entry in std::env::split_paths(path_var) {
            if !entry.as_os_str().is_empty() {
                directories.push(entry);
            }
        }
    } else if let Ok(path_var) = std::env::var("PATH") {
        directories.extend(std::env::split_paths(&path_var));
    }
    if let Some(home) = env
        .get("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    {
        let local_bin = home.join(".local").join("bin");
        if !directories.contains(&local_bin) {
            directories.push(local_bin);
        }
    }
    directories
        .into_iter()
        .map(|directory| directory.join(&expanded))
        .find(|candidate| is_executable_file(candidate))
}

fn expand_command_path(command: &str, env: &BTreeMap<String, String>) -> PathBuf {
    let mut text = command.to_owned();
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = env.get("HOME") {
            text = format!("{home}/{rest}");
        }
    }
    if let Some(rest) = text.strip_prefix('$') {
        if let Some((name, suffix)) = rest.split_once('/') {
            if let Some(value) = env.get(name) {
                text = format!("{value}/{suffix}");
            }
        } else if let Some(value) = env.get(rest) {
            text = value.clone();
        }
    }
    PathBuf::from(text)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve the effective execution command and its path. Returns the selected command, resolved
/// executable, and stale override `(var, value)` when a pinned override fell back.
pub fn external_process_command_and_path(
    profile: &ExternalProcessProfile,
    env: &BTreeMap<String, String>,
) -> (String, Option<PathBuf>, Option<(String, String)>) {
    let command = external_process_command(profile, env);
    if let Some(path) = resolve_external_process_command(&command, env) {
        return (command, Some(path), None);
    }
    let default = profile.process_command.trim();
    if default.is_empty() || default == command {
        return (command, None, None);
    }
    if let Some(path) = resolve_external_process_command(default, env) {
        let stale = profile.process_command_env_vars.iter().find_map(|name| {
            env.get(name)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(|value| (name.clone(), value.to_owned()))
        });
        return (default.to_owned(), Some(path), stale);
    }
    (command, None, None)
}

/// Oracle-compatible refusal text when the sign-in CLI cannot be found.
pub fn missing_command_message(
    profile: &ExternalProcessProfile,
    provider_id: &str,
    env: &BTreeMap<String, String>,
    hermes_home: &Path,
) -> String {
    let label = if profile.display_name.trim().is_empty() {
        provider_id
    } else {
        profile.display_name.trim()
    };
    let default = if profile.process_command.trim().is_empty() {
        "(none configured)".to_owned()
    } else {
        profile.process_command.trim().to_owned()
    };
    let hint = profile
        .missing_command_hint
        .as_deref()
        .map(str::trim)
        .filter(|hint| !hint.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if let Some(first) = profile.process_command_env_vars.first() {
                format!("Install it, or set {first} to its full path, then try again.")
            } else {
                "Install it, then try again.".to_owned()
            }
        });
    let stale = profile.process_command_env_vars.iter().find_map(|name| {
        env.get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| (name.clone(), value.to_owned()))
    });
    if let Some((name, value)) = stale {
        let home = display_hermes_home(hermes_home);
        format!(
            "{name} points at {value}, which isn't there, and Hermes can't find `{default}` either. Remove {name} from {home}/.env (or point it at the new path). {hint}"
        )
    } else {
        format!("{label} needs the `{default}` command, and Hermes can't find it. {hint}")
    }
}

fn display_hermes_home(home: &Path) -> String {
    if let Some(home_dir) = std::env::var_os("HOME") {
        let home_dir = PathBuf::from(home_dir);
        if let Ok(relative) = home.relative_to(&home_dir) {
            if relative.as_os_str().is_empty() {
                return "~".to_owned();
            }
            return format!("~/{}", relative.to_string_lossy().replace('\\', "/"));
        }
    }
    home.display().to_string()
}

trait PathRelativeTo {
    fn relative_to(&self, base: &Path) -> Result<PathBuf, ()>;
}

impl PathRelativeTo for Path {
    fn relative_to(&self, base: &Path) -> Result<PathBuf, ()> {
        self.strip_prefix(base)
            .map(Path::to_path_buf)
            .map_err(|_| ())
    }
}

/// True when the profile configures a remote `acp+tcp://` endpoint through `base_url_env_var`; such
/// a provider is configured and must not be reported `cli_missing`.
pub fn external_process_remote_acp_configured(
    profile: &ExternalProcessProfile,
    env: &BTreeMap<String, String>,
) -> bool {
    !profile.base_url_env_var.trim().is_empty()
        && env
            .get(profile.base_url_env_var.trim())
            .map(|value| value.trim().starts_with("acp+tcp://"))
            .unwrap_or(false)
}

/// Status-bearing login seam errors, mapped to HTTP status codes by the web routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliLoginError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    MissingCommand(String),
    NotSupported(String),
    Spawn { command: String, message: String },
}

impl CliLoginError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::BadRequest(_)
            | Self::MissingCommand(_)
            | Self::NotSupported(_)
            | Self::Spawn { .. } => 400,
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::BadRequest(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::MissingCommand(message)
            | Self::NotSupported(message) => message.clone(),
            Self::Spawn { command, message } => {
                format!("Could not start `{command}`: {message}")
            }
        }
    }
}

// --- Login session state and output parsing --------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPoll {
    pub status: String,
    pub account: String,
    pub auth_url: Option<String>,
    pub callback_url: Option<String>,
    pub cli_message: Option<String>,
    pub error_message: Option<String>,
}

struct LoginRuntimeState {
    raw_output: String,
    output: String,
    reply: Option<String>,
    ended: bool,
    auth_url: Option<String>,
    callback_url: Option<String>,
    status: String,
    error_message: Option<String>,
}

/// One running external-process sign-in. The process runs in its own group, is read on background
/// threads, and is killed on timeout or [`Self::cancel`].
pub struct ExternalLoginSession {
    provider: String,
    account: String,
    login_dir: Option<PathBuf>,
    workdir: PathBuf,
    record_path: Option<PathBuf>,
    state: Arc<Mutex<LoginRuntimeState>>,
    stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
    cancelled: Arc<AtomicBool>,
    secrets: Vec<String>,
}

impl ExternalLoginSession {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn login_dir(&self) -> Option<&Path> {
        self.login_dir.as_deref()
    }

    /// Snapshot the poll fields, first refreshing the `BROWSER` callback recorder.
    pub fn poll(&self) -> LoginPoll {
        self.refresh_callback_url();
        let state = self.state.lock().expect("login state");
        let cli_message = state
            .reply
            .as_deref()
            .and_then(|reply| last_meaningful_line(reply, &self.secrets));
        let error_message = state
            .error_message
            .as_deref()
            .map(|message| redact_secrets(message, &self.secrets));
        LoginPoll {
            status: state.status.clone(),
            account: self.account.clone(),
            auth_url: state.auth_url.clone(),
            callback_url: state.callback_url.clone(),
            cli_message,
            error_message,
        }
    }

    /// Feed a verification code to the waiting process' stdin and reset its reply buffer.
    pub fn submit(&self, code: &str) -> Result<(), CliLoginError> {
        let code = code.trim();
        if code.is_empty() {
            return Err(CliLoginError::Conflict(
                "The sign-in is no longer waiting for a code".to_owned(),
            ));
        }
        let mut stdin = self.stdin.lock().expect("login stdin");
        {
            let state = self.state.lock().expect("login state");
            if state.status != "pending" {
                return Err(CliLoginError::Conflict(
                    "The sign-in is no longer waiting for a code".to_owned(),
                ));
            }
        }
        let Some(pipe) = stdin.as_mut() else {
            return Err(CliLoginError::Conflict(
                "The sign-in is no longer waiting for a code".to_owned(),
            ));
        };
        {
            let mut state = self.state.lock().expect("login state");
            state.reply = Some(String::new());
        }
        if pipe.write_all(code.as_bytes()).is_err()
            || pipe.write_all(b"\n").is_err()
            || pipe.flush().is_err()
        {
            return Err(CliLoginError::Conflict(
                "The sign-in is no longer waiting for a code".to_owned(),
            ));
        }
        Ok(())
    }

    /// Cancel the sign-in; the process group is killed and the session becomes `cancelled`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn refresh_callback_url(&self) {
        let Some(path) = &self.record_path else {
            return;
        };
        let Ok(contents) = fs::read_to_string(path) else {
            return;
        };
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let Some(line) = contents.lines().next() else {
            return;
        };
        let line = line.trim();
        if is_full_url(line) {
            let mut state = self.state.lock().expect("login state");
            if state.callback_url.is_none() {
                state.callback_url = Some(line.to_owned());
            }
        }
    }
}

impl Drop for ExternalLoginSession {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.workdir);
    }
}

/// Start a running CLI login session for `provider_id`/`account`.
pub fn start_cli_login(
    profile: &ExternalProcessProfile,
    provider_id: &str,
    account: &str,
    hermes_home: &Path,
    base_env: Option<&BTreeMap<String, String>>,
) -> Result<Arc<ExternalLoginSession>, CliLoginError> {
    if !profile.has_cli_login() {
        return Err(CliLoginError::NotSupported(format!(
            "{provider_id} has no sign-in Hermes can run"
        )));
    }
    let account = {
        let trimmed = account.trim();
        if trimmed.is_empty() {
            CLI_LOGIN_PRIMARY
        } else {
            trimmed
        }
    };
    let base = match base_env {
        Some(env) => env.clone(),
        None => std::env::vars().collect(),
    };
    let (command, resolved, _stale) = external_process_command_and_path(profile, &base);
    let Some(binary) = resolved else {
        return Err(CliLoginError::MissingCommand(missing_command_message(
            profile,
            provider_id,
            &base,
            hermes_home,
        )));
    };

    let sequence = CLI_LOGIN_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let workdir = std::env::temp_dir().join(format!(
        "hermes-cli-login-{}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&workdir).map_err(|error| {
        CliLoginError::BadRequest(format!("Could not prepare the sign-in workspace: {error}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&workdir, fs::Permissions::from_mode(0o700));
    }

    let mut cleanup_dirs = vec![workdir.clone()];
    let login_dir = match login_directory_for_account(profile, provider_id, account, hermes_home) {
        Ok((login_dir, created)) => {
            if let Some(created) = &created {
                cleanup_dirs.push(created.clone());
            }
            (login_dir, created)
        }
        Err(error) => {
            remove_all(&cleanup_dirs);
            return Err(error);
        }
    };
    let (login_dir, created_login_dir) = login_dir;

    let (record_path, recorder_path) = prepare_browser_recorder(&workdir);
    let mut env = base.clone();
    for (key, value) in &profile.login_env {
        env.insert(key.clone(), value.clone());
    }
    if let (Some(login_dir), var) = (&login_dir, profile.login_dir_env_var.trim()) {
        if !var.is_empty() {
            env.insert(var.to_owned(), login_dir.to_string_lossy().into_owned());
        }
    }
    if let Some(recorder) = &recorder_path {
        env.insert(
            "BROWSER".to_owned(),
            recorder.to_string_lossy().into_owned(),
        );
    }
    let secrets = collect_secret_values(profile, &env);

    let mut command_builder = std::process::Command::new(&binary);
    command_builder
        .args(&profile.login_args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .current_dir(&workdir)
        .env_clear();
    for (key, value) in &env {
        command_builder.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command_builder.process_group(0);
    }
    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            remove_all(&cleanup_dirs);
            return Err(CliLoginError::Spawn {
                command: display_command(&binary, &command),
                message: error.to_string(),
            });
        }
    };
    let pid = child.id();

    let state = Arc::new(Mutex::new(LoginRuntimeState {
        raw_output: String::new(),
        output: String::new(),
        reply: None,
        ended: false,
        auth_url: None,
        callback_url: None,
        status: "pending".to_owned(),
        error_message: None,
    }));
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let cancelled = Arc::new(AtomicBool::new(false));
    let remaining_readers = Arc::new(AtomicUsize::new(0));

    if let Some(stdout) = child.stdout.take() {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_output_reader(stdout, Arc::clone(&state), Arc::clone(&remaining_readers));
    }
    if let Some(stderr) = child.stderr.take() {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_output_reader(stderr, Arc::clone(&state), Arc::clone(&remaining_readers));
    }

    let timeout = profile.login_timeout;
    let started = Instant::now();
    let waiter_state = Arc::clone(&state);
    let waiter_cancelled = Arc::clone(&cancelled);
    let waiter_secrets = secrets.clone();
    let waiter_created_dir = created_login_dir.clone();
    std::thread::spawn(move || {
        let mut timed_out = false;
        let mut exit_code: Option<i32> = None;
        let mut success = false;
        loop {
            if waiter_cancelled.load(Ordering::SeqCst) {
                break;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    success = status.success();
                    exit_code = status.code().or_else(|| signal_exit_code(&status));
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let cancelled_now = waiter_cancelled.load(Ordering::SeqCst);
        if cancelled_now || timed_out {
            kill_child(&mut child, pid);
            let _ = child.wait();
        }
        let reader_deadline = Instant::now() + Duration::from_millis(500);
        while remaining_readers.load(Ordering::SeqCst) > 0 && Instant::now() < reader_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if cancelled_now || timed_out || !success {
            if let Some(created) = waiter_created_dir {
                let _ = fs::remove_dir_all(created);
            }
        }
        {
            let mut state = waiter_state.lock().expect("login state");
            state.ended = true;
            update_auth_url(&mut state, true);
            if cancelled_now {
                state.status = "cancelled".to_owned();
            } else if timed_out {
                state.status = "error".to_owned();
                state.error_message = Some("The sign-in timed out. Start it again.".to_owned());
            } else if success {
                state.status = "approved".to_owned();
            } else {
                let message =
                    last_meaningful_line(&state.output, &waiter_secrets).unwrap_or_else(|| {
                        match exit_code {
                            Some(code) => {
                                format!("The sign-in did not finish (exit code {code}).")
                            }
                            None => "The sign-in did not finish.".to_owned(),
                        }
                    });
                state.status = "error".to_owned();
                state.error_message = Some(redact_secrets(&message, &waiter_secrets));
            }
        }
    });

    Ok(Arc::new(ExternalLoginSession {
        provider: provider_id.to_owned(),
        account: account.to_owned(),
        login_dir,
        workdir,
        record_path,
        state,
        stdin,
        cancelled,
        secrets,
    }))
}

static CLI_LOGIN_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn signal_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        return status.signal().map(|signal| -signal);
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn display_command(binary: &Path, configured: &str) -> String {
    let binary_text = binary.to_string_lossy();
    if binary_text.as_ref() == configured.trim() {
        binary_text.into_owned()
    } else {
        format!("{binary_text} ({configured})")
    }
}

fn login_directory_for_account(
    profile: &ExternalProcessProfile,
    provider_id: &str,
    account: &str,
    hermes_home: &Path,
) -> Result<(Option<PathBuf>, Option<PathBuf>), CliLoginError> {
    if account == CLI_LOGIN_PRIMARY {
        return Ok((None, None));
    }
    if profile.login_dir_env_var.trim().is_empty() {
        return Err(CliLoginError::NotSupported(format!(
            "{provider_id} keeps one login per profile; it cannot add accounts"
        )));
    }
    if account == CLI_LOGIN_NEW {
        let root = hermes_home.join("cli-logins").join(provider_id);
        fs::create_dir_all(&root).map_err(|error| {
            CliLoginError::BadRequest(format!("Could not create the login directory: {error}"))
        })?;
        let sequence = CLI_LOGIN_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let directory = root.join(format!("account-{}-{sequence}", std::process::id()));
        match fs::create_dir(&directory) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
                }
                return Ok((Some(directory.clone()), Some(directory)));
            }
            Err(error) => {
                return Err(CliLoginError::BadRequest(format!(
                    "Could not create the login directory: {error}"
                )));
            }
        }
    }
    Err(CliLoginError::NotFound(
        "That account has no sign-in folder Hermes can use".to_owned(),
    ))
}

fn prepare_browser_recorder(workdir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    #[cfg(windows)]
    {
        let _ = workdir;
        (None, None)
    }
    #[cfg(not(windows))]
    {
        let record = workdir.join("browser-url");
        let script = workdir.join("record-browser-url.sh");
        let quoted = shell_single_quote(&record.to_string_lossy());
        let body = format!("#!/bin/sh\nprintf \"%s\\n\" \"$1\" >> {quoted}\n");
        if fs::write(&script, body).is_err() {
            return (None, None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).is_err() {
                return (None, None);
            }
        }
        (Some(record), Some(script))
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn remove_all(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_dir_all(path);
    }
}

fn looks_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "AUTH",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

fn collect_secret_values(
    profile: &ExternalProcessProfile,
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for key in profile.login_env.keys() {
        keys.insert(key.as_str());
    }
    for key in &profile.secret_env_vars {
        keys.insert(key.as_str());
    }
    for key in keys {
        let explicit = profile.secret_env_vars.iter().any(|name| name == key);
        if explicit || looks_secret_key(key) {
            if let Some(value) = env.get(key) {
                if value.len() >= 3 {
                    secrets.push(value.clone());
                }
            }
        }
    }
    secrets.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
    secrets.dedup();
    secrets
}

/// Replace every configured secret value and any `Bearer <token>` payload in `text`.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut output = text.to_owned();
    for secret in secrets {
        if secret.len() >= 3 {
            output = output.replace(secret, "[REDACTED]");
        }
    }
    redact_bearer_tokens(&output)
}

fn redact_bearer_tokens(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = find_ignore_ascii_case(rest, "bearer ") {
        output.push_str(&rest[..index + "bearer ".len()]);
        let after = &rest[index + "bearer ".len()..];
        let token_len = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        if token_len > 0 {
            output.push_str("[REDACTED]");
        }
        rest = &after[token_len..];
    }
    output.push_str(rest);
    output
}

fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle = needle.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let bytes = haystack.as_bytes();
    (0..=bytes.len().saturating_sub(needle.len())).find(|&index| {
        bytes[index..index + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

fn spawn_output_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    state: Arc<Mutex<LoginRuntimeState>>,
    remaining: Arc<AtomicUsize>,
) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let chunk = String::from_utf8_lossy(&buffer[..count]);
                    let mut state = state.lock().expect("login state");
                    append_output(&mut state, &chunk);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
            let mut state = state.lock().expect("login state");
            state.ended = true;
            update_auth_url(&mut state, true);
        }
    });
}

fn append_output(state: &mut LoginRuntimeState, chunk: &str) {
    state.raw_output.push_str(chunk);
    if state.raw_output.len() > RAW_OUTPUT_CAP {
        state.raw_output = tail_chars(&state.raw_output, RAW_OUTPUT_CAP);
    }
    let clean = strip_ansi(&state.raw_output);
    state.output = tail_chars(&clean, CLI_LOGIN_OUTPUT_CAP);
    if let Some(reply) = state.reply.as_mut() {
        reply.push_str(chunk);
        if reply.len() > RAW_OUTPUT_CAP {
            *reply = tail_chars(reply, RAW_OUTPUT_CAP);
        }
    }
    let ended = state.ended;
    update_auth_url(state, ended);
}

/// Strip ANSI OSC/CSI sequences, including escapes split across output chunks (re-run over the
/// retained raw buffer).
pub fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            output.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    output
}

fn update_auth_url(state: &mut LoginRuntimeState, ended: bool) {
    if state.auth_url.is_some() {
        return;
    }
    let Some((start, end)) = find_url(&state.output) else {
        return;
    };
    if !ended && end >= state.output.len() {
        return;
    }
    state.auth_url = Some(state.output[start..end].to_owned());
}

fn find_url(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        let scheme_len = if rest.starts_with(b"https://") {
            8
        } else if rest.starts_with(b"http://") {
            7
        } else {
            index += 1;
            continue;
        };
        let start = index;
        let mut end = index + scheme_len;
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_whitespace() || matches!(byte, b'\'' | b'"' | b'<' | b'>') {
                break;
            }
            end += 1;
        }
        if end > start + scheme_len {
            return Some((start, end));
        }
        index += 1;
    }
    None
}

fn strip_urls(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, end)) = find_url(rest) {
        output.push_str(&rest[..start]);
        rest = &rest[end..];
    }
    output.push_str(rest);
    output
}

/// Last meaningful reply line: URLs removed, reverse scan, prompt prefix stripped, trailing `:` and
/// `…` lines ignored, capped at 300 chars, secrets redacted.
pub fn last_meaningful_line(text: &str, secrets: &[String]) -> Option<String> {
    let without_urls = strip_urls(text);
    for raw_line in without_urls.lines().rev() {
        let mut line = raw_line.trim();
        if let Some((_, after)) = line.split_once('>') {
            line = after.trim();
        }
        if line.is_empty() || line.ends_with(':') || line.ends_with('…') {
            continue;
        }
        let capped: String = line.chars().take(300).collect();
        return Some(redact_secrets(&capped, secrets));
    }
    None
}

fn is_full_url(value: &str) -> bool {
    (value.starts_with("http://") || value.starts_with("https://"))
        && !value.chars().any(char::is_whitespace)
        && find_url(value)
            .map(|(start, end)| start == 0 && end == value.len())
            .unwrap_or(false)
}

fn tail_chars(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_owned();
    }
    let mut start = text.len() - cap;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn kill_child(child: &mut std::process::Child, pid: u32) {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        if let Some(group) = Pid::from_raw(pid as i32) {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
    let _ = child.kill();
}
