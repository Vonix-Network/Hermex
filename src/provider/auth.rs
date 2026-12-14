//! Provider credential resolution.
//!
//! Resolution order mirrors upstream `hermes_cli/auth.py` /
//! `hermes_cli/runtime_provider.py`: an explicit config value, the
//! provider-specific env vars (in declared priority order), the generic
//! `MODEL_API_KEY`, then a stored credential under the profile home
//! (`auth.json`, read exactly like `_resolve_api_key_provider_secret` reads its
//! credential pool).
//!
//! Secrets are held in [`Secret`], whose `Debug` is redacted, and no error
//! variant carries a credential value. Environment access and the stored
//! credential source are injected so tests never mutate the process
//! environment or write a credential to disk.

use crate::error::AppError;
use crate::home::ProfileHome;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::fmt::{self, Debug, Formatter};
use std::fs;

/// Generic fallback env var consulted after the provider-specific names.
pub const MODEL_API_KEY_ENV: &str = "MODEL_API_KEY";

const MAX_SECRET_BYTES: usize = 4096;
const PLACEHOLDER_SECRET_VALUES: &[&str] = &[
    "*",
    "**",
    "***",
    "changeme",
    "your_api_key",
    "your_api_key_here",
    "your-api-key",
    "placeholder",
    "example",
    "dummy",
    "null",
    "none",
];

/// A credential value that cannot be printed by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a raw value. Callers that need the upstream "usable secret" gate use
    /// [`has_usable_secret`] first; the resolver does this automatically.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw value. Only the wire-auth boundary should call this.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Debug for Secret {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret(<redacted>)")
    }
}

/// Where a resolved credential came from. Never contains the credential.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CredentialSource {
    ExplicitConfig,
    ProviderConfig(String),
    ModelConfig,
    Env(String),
    GenericEnv,
    AuthFile,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResolvedCredential {
    pub key: Secret,
    pub source: CredentialSource,
}

/// A credential-resolution failure. The message never contains a secret.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AuthError {
    message: String,
}

impl AuthError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The upstream-shaped refusal: provider name plus the variable(s) consulted.
    pub fn missing_credential(provider: &str, env_names: &[&str]) -> Self {
        let mut names = Vec::with_capacity(env_names.len() + 1);
        for name in env_names {
            if !name.trim().is_empty() && !names.iter().any(|known| known == name) {
                names.push(*name);
            }
        }
        if !names.iter().any(|name| *name == MODEL_API_KEY_ENV) {
            names.push(MODEL_API_KEY_ENV);
        }
        Self::new(format!(
            "No usable credentials found for provider '{}'. Set {}.",
            provider.trim(),
            names.join(", ")
        ))
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AuthError {}

impl From<AuthError> for AppError {
    fn from(error: AuthError) -> Self {
        AppError::Provider(error.message)
    }
}

/// Environment access used by the resolution ladder.
pub trait Environment {
    fn get(&self, name: &str) -> Option<String>;
}

/// The real process environment.
pub struct ProcessEnv;

impl Environment for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// Deterministic in-memory environment for tests. `Debug` lists names only.
#[derive(Clone, Default)]
pub struct MapEnvironment {
    values: BTreeMap<String, String>,
}

impl MapEnvironment {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(name.into(), value.into());
        self
    }
}

impl Debug for MapEnvironment {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MapEnvironment")
            .field("names", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Environment for MapEnvironment {
    fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

/// Stored-credential access under the profile home.
pub trait StoredCredentialSource {
    fn load(&self, provider: &str) -> Result<Option<Secret>, AuthError>;
}

/// `auth.json` under a profile home, matching upstream `_auth_file_path` and
/// `_resolve_api_key_provider_secret`.
pub struct AuthFileStore<'a> {
    pub home: &'a ProfileHome,
}

impl StoredCredentialSource for AuthFileStore<'_> {
    fn load(&self, provider: &str) -> Result<Option<Secret>, AuthError> {
        let path = self.home.home.join("auth.json");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(AuthError::new(format!(
                    "cannot read stored credentials at {}: {error}",
                    path.display()
                )))
            }
        };
        parse_auth_store(&text, provider)
    }
}

/// Parse an `auth.json` store payload for one provider.
///
/// A corrupt store yields no credential (upstream starts from an empty store),
/// while a readable store is searched for `providers.<provider>.api_key` /
/// `access_token` and then `credential_pool.<provider>[].access_token` /
/// `runtime_api_key` / `api_key`.
pub fn parse_auth_store(text: &str, provider: &str) -> Result<Option<Secret>, AuthError> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    if let Some(state) = value
        .get("providers")
        .and_then(|providers| providers.get(provider))
    {
        if let Some(secret) = entry_secret(state) {
            return Ok(Some(secret));
        }
    }
    if let Some(entries) = value
        .get("credential_pool")
        .and_then(|pool| pool.get(provider))
        .and_then(serde_json::Value::as_array)
    {
        for entry in entries {
            if let Some(secret) = entry_secret(entry) {
                return Ok(Some(secret));
            }
        }
    }
    Ok(None)
}

fn entry_secret(value: &serde_json::Value) -> Option<Secret> {
    ["api_key", "access_token", "runtime_api_key"]
        .iter()
        .filter_map(|field| value.get(field).and_then(serde_json::Value::as_str))
        .find_map(usable_secret)
}

/// One credential-resolution request.
pub struct CredentialRequest<'a> {
    pub provider: &'a str,
    pub explicit_api_key: Option<&'a str>,
    pub config: Option<&'a Value>,
    /// Provider-specific env vars, in the provider's declared priority order.
    pub env_names: &'a [&'a str],
    pub env: &'a dyn Environment,
    pub store: Option<&'a dyn StoredCredentialSource>,
}

/// Run the resolution ladder. `Ok(None)` means every rung was consulted and no
/// usable credential exists; callers that require one use
/// [`require_credential`] to obtain the upstream-shaped refusal.
pub fn resolve_credential(
    request: &CredentialRequest<'_>,
) -> Result<Option<ResolvedCredential>, AuthError> {
    if let Some(secret) = request.explicit_api_key.and_then(usable_secret) {
        return Ok(Some(ResolvedCredential {
            key: secret,
            source: CredentialSource::ExplicitConfig,
        }));
    }
    if let Some(config) = request.config {
        if let Some((secret, source)) = config_credential(config, request.provider) {
            return Ok(Some(ResolvedCredential {
                key: secret,
                source,
            }));
        }
    }
    for name in request.env_names {
        if let Some(secret) = request
            .env
            .get(name)
            .and_then(|value| usable_secret(&value))
        {
            return Ok(Some(ResolvedCredential {
                key: secret,
                source: CredentialSource::Env((*name).to_owned()),
            }));
        }
    }
    if let Some(secret) = request
        .env
        .get(MODEL_API_KEY_ENV)
        .and_then(|value| usable_secret(&value))
    {
        return Ok(Some(ResolvedCredential {
            key: secret,
            source: CredentialSource::GenericEnv,
        }));
    }
    if let Some(store) = request.store {
        if let Some(secret) = store.load(request.provider)? {
            return Ok(Some(ResolvedCredential {
                key: secret,
                source: CredentialSource::AuthFile,
            }));
        }
    }
    Ok(None)
}

/// Resolve a credential or produce the upstream-shaped refusal.
pub fn require_credential(
    request: &CredentialRequest<'_>,
) -> Result<ResolvedCredential, AuthError> {
    resolve_credential(request)?
        .ok_or_else(|| AuthError::missing_credential(request.provider, request.env_names))
}

/// True when a configured value looks like a real secret rather than an empty,
/// placeholder, or documentation-shaped value. Mirrors upstream
/// `has_usable_secret` and its placeholder table.
pub fn has_usable_secret(value: &str) -> bool {
    let cleaned = value.trim();
    if cleaned.len() < 4 || cleaned.len() > MAX_SECRET_BYTES {
        return false;
    }
    let lowered = cleaned.to_ascii_lowercase();
    if PLACEHOLDER_SECRET_VALUES.contains(&lowered.as_str()) {
        return false;
    }
    if lowered.starts_with("your_") && lowered.ends_with("_here") {
        return false;
    }
    for prefix in ["sk-", "ghp_", "hf_"] {
        if let Some(tail) = lowered.strip_prefix(prefix) {
            if !tail.is_empty() && tail.bytes().all(|byte| byte == b'x') {
                return false;
            }
        }
    }
    let stripped: String = lowered
        .chars()
        .filter(|character| !matches!(character, ' ' | '-' | '_'))
        .collect();
    !(stripped.is_empty() || stripped.bytes().all(|byte| byte == b'x'))
}

fn usable_secret(value: &str) -> Option<Secret> {
    has_usable_secret(value).then(|| Secret::new(value.trim()))
}

fn config_credential(config: &Value, provider: &str) -> Option<(Secret, CredentialSource)> {
    let providers = lookup(config, "providers");
    if let Some(entry) = providers.and_then(|providers| lookup(providers, provider)) {
        if let Some(secret) = lookup(entry, "api_key")
            .and_then(Value::as_str)
            .and_then(usable_secret)
        {
            return Some((secret, CredentialSource::ProviderConfig(provider.into())));
        }
    }
    let model = lookup(config, "model")?;
    let configured_provider = lookup(model, "provider").and_then(Value::as_str);
    let provider_matches = configured_provider
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            name.eq_ignore_ascii_case(provider)
                || name.eq_ignore_ascii_case("auto")
                || (name.eq_ignore_ascii_case("custom") && provider.eq_ignore_ascii_case("custom"))
        })
        .unwrap_or(true);
    if !provider_matches {
        return None;
    }
    lookup(model, "api_key")
        .and_then(Value::as_str)
        .and_then(usable_secret)
        .map(|secret| (secret, CredentialSource::ModelConfig))
}

fn lookup<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_mapping()?.get(Value::String(key.to_owned()))
}
