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
//!
//! The OAuth half mirrors `hermes_cli/auth_device_flow.py`, `auth_nous.py`,
//! `auth_codex.py`, `auth_xai.py`, `auth_qwen.py`, `auth_minimax.py` and
//! `auth_openrouter.py`: RFC 8628 device-code polling (with PKCE S256), a
//! 0600 `auth.json` token store under the profile home, refresh before expiry,
//! and one stored-token resolver per provider family. Tokens stay inside
//! [`Secret`]; [`OAuthTokens`] and [`DeviceAuthorization`] redact them in
//! `Debug`, and protocol errors carry only status/error codes, never a body.

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::tls::HttpStream;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde_json::{json, Map};
use serde_yaml::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::{self, Debug, Formatter};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Environment variable names for provider-issued OAuth clients. Hermex does not bundle
/// public third-party CLI OAuth client IDs; users must supply their own provider-issued
/// client ID (or use the provider's API-key path).
pub const CODEX_OAUTH_CLIENT_ID_ENV: &str = "HERMEX_CODEX_OAUTH_CLIENT_ID";
pub const XAI_OAUTH_CLIENT_ID_ENV: &str = "HERMEX_XAI_OAUTH_CLIENT_ID";

/// Read a trimmed, non-empty OAuth client ID from an injected environment.
pub fn oauth_client_id_from_env(env: &dyn Environment, key: &str) -> Option<String> {
    env.get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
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
    let mut candidates = Vec::with_capacity(2);
    if let Some(tokens) = value.get("tokens").filter(|value| value.is_object()) {
        candidates.push(tokens);
    }
    candidates.push(value);
    for candidate in candidates {
        if let Some(secret) = ["api_key", "access_token", "runtime_api_key"]
            .iter()
            .filter_map(|field| candidate.get(field).and_then(serde_json::Value::as_str))
            .find_map(usable_secret)
        {
            return Some(secret);
        }
    }
    None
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

// ── OAuth device flow ─────────────────────────────────────────────────────────

/// RFC 8628 grant type used by the token poll.
pub const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Poll at most once a second, matching `DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS`.
pub const DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS: u64 = 1;
/// Refresh this long before an access token expires.
pub const ACCESS_TOKEN_REFRESH_SKEW_SECONDS: i64 = 120;

const MAX_OAUTH_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_HEADER_BYTES: usize = 64 * 1024;
const MAX_DEVICE_POLL_INTERVAL_SECONDS: u64 = 30;
const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 5;

/// Device-flow / refresh failure. The message holds a status or OAuth error code;
/// it never contains a token, device code, or response body.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthError {
    message: String,
    code: Option<String>,
}

impl OAuthError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    pub(crate) fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Stable protocol error code (`access_denied`, `expired_token`, ...).
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    fn from_auth(error: AuthError) -> Self {
        Self::new(error.message)
    }
}

impl Debug for OAuthError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthError")
            .field("message", &self.message)
            .field("code", &self.code)
            .finish()
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for OAuthError {}

/// One OAuth token set. Access and refresh tokens are [`Secret`] values, so
/// `Debug` cannot print them.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthTokens {
    access_token: Secret,
    refresh_token: Option<Secret>,
    token_type: String,
    scope: Option<String>,
    expires_at_epoch: Option<i64>,
}

impl OAuthTokens {
    pub fn new(
        access_token: impl Into<String>,
        refresh_token: Option<String>,
        expires_at_epoch: Option<i64>,
    ) -> Self {
        Self {
            access_token: Secret::new(access_token),
            refresh_token: refresh_token.map(Secret::new),
            token_type: "Bearer".into(),
            scope: None,
            expires_at_epoch,
        }
    }

    pub fn with_token_type(mut self, token_type: impl Into<String>) -> Self {
        let value = token_type.into();
        if !value.trim().is_empty() {
            self.token_type = value.trim().to_owned();
        }
        self
    }

    pub fn with_scope(mut self, scope: Option<String>) -> Self {
        self.scope = scope.filter(|value| !value.trim().is_empty());
        self
    }

    pub fn access_token(&self) -> &Secret {
        &self.access_token
    }

    pub fn refresh_token(&self) -> Option<&Secret> {
        self.refresh_token.as_ref()
    }

    pub fn token_type(&self) -> &str {
        &self.token_type
    }

    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    pub fn expires_at_epoch(&self) -> Option<i64> {
        self.expires_at_epoch
    }

    /// True when the token is at or inside the refresh window.
    pub fn is_expiring(&self, skew_seconds: i64, now_epoch: i64) -> bool {
        self.expires_at_epoch
            .is_some_and(|expires_at| now_epoch.saturating_add(skew_seconds.max(0)) >= expires_at)
    }
}

impl Debug for OAuthTokens {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthTokens")
            .field("access_token", &self.access_token)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "Secret(<redacted>)"),
            )
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_at_epoch", &self.expires_at_epoch)
            .finish()
    }
}

// ── PKCE ──────────────────────────────────────────────────────────────────────

/// PKCE verifier/challenge pair (RFC 7636 S256). `Debug` never prints the
/// verifier.
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    verifier: String,
}

impl Pkce {
    /// Generate a 64-byte random verifier, base64url-encoded without padding
    /// (86 characters), as upstream `_pkce_code_verifier` does.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 64];
        rand::thread_rng().fill_bytes(&mut bytes);
        Self {
            verifier: URL_SAFE_NO_PAD.encode(bytes),
        }
    }

    /// Validate and wrap a known verifier (43-128 unreserved characters).
    pub fn from_verifier(verifier: impl Into<String>) -> Result<Self, OAuthError> {
        let verifier = verifier.into();
        let valid_length = (43..=128).contains(&verifier.len());
        let valid_chars = verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'));
        if !valid_length || !valid_chars {
            return Err(OAuthError::with_code(
                "PKCE verifier must be 43-128 unreserved characters.",
                "invalid_pkce_verifier",
            ));
        }
        Ok(Self { verifier })
    }

    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    /// `BASE64URL(SHA256(verifier))` without padding.
    pub fn challenge(&self) -> String {
        Self::s256(&self.verifier)
    }

    pub fn s256(verifier: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }
}

impl Debug for Pkce {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("Pkce(<redacted>)")
    }
}

// ── HTTP transport ────────────────────────────────────────────────────────────

/// One HTTP response, bounded in size. Header names are lower-cased.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

impl Debug for HttpResponse {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// Form POST transport for OAuth endpoints. Injected so tests can drive a
/// loopback identity provider and production can use the verified TLS client.
pub trait OAuthHttp {
    fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError>;

    /// GET a JSON document, optionally with a bearer credential.
    ///
    /// The SIWC plan model list uses this to read the account's catalog.
    fn get(
        &self,
        url: &str,
        bearer: Option<&str>,
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let _ = (url, bearer, timeout);
        Err(OAuthError::with_code(
            "This OAuth transport does not support GET requests.",
            "unsupported_transport",
        ))
    }
}

/// The real transport: HTTP/1.1 over the scheme-aware [`HttpStream`] (plain
/// TCP for `http`, verified rustls for `https`). Requests use
/// `application/x-www-form-urlencoded`; responses are capped at 1 MiB.
pub struct HttpOAuthTransport;

impl OAuthHttp for HttpOAuthTransport {
    fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let parsed = parse_http_url(url)?;
        let body = encode_form(form);
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs/1.0.3\r\nAccept: application/json\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            parsed.request_target,
            parsed.authority,
            body.len()
        );

        let addresses = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|error| OAuthError::new(format!("cannot resolve {url}: {error}")))?;
        let mut last_error = None;
        let mut tcp = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            OAuthError::new(format!(
                "cannot connect to {url}: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address resolved".into())
            ))
        })?;
        let mut stream = HttpStream::establish(parsed.secure, tcp, &parsed.host, timeout, None)
            .map_err(|error| OAuthError::new(format!("cannot establish {url}: {error}")))?;
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.write_all(body.as_bytes()))
            .and_then(|()| stream.flush())
            .map_err(|error| OAuthError::new(format!("cannot send request to {url}: {error}")))?;

        read_http_response(BufReader::new(stream), url)
    }
}

impl HttpOAuthTransport {
    /// JSON POST transport for OpenAI Codex device-code login (verified TLS for https).
    pub fn post_json(
        &self,
        url: &str,
        json_body: &str,
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let parsed = parse_http_url(url)?;
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs/{}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            parsed.request_target,
            parsed.authority,
            env!("CARGO_PKG_VERSION"),
            json_body.len()
        );
        let addresses = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|error| OAuthError::new(format!("cannot resolve {url}: {error}")))?;
        let mut last_error = None;
        let mut tcp = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            OAuthError::new(format!(
                "cannot connect to {url}: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address resolved".into())
            ))
        })?;
        let mut stream = HttpStream::establish(parsed.secure, tcp, &parsed.host, timeout, None)
            .map_err(|error| OAuthError::new(format!("cannot establish {url}: {error}")))?;
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.write_all(json_body.as_bytes()))
            .and_then(|()| stream.flush())
            .map_err(|error| OAuthError::new(format!("cannot send request to {url}: {error}")))?;

        read_http_response(BufReader::new(stream), url)
    }

    /// GET with explicit request headers (e.g. Codex `/models` account headers).
    pub fn get_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let parsed = parse_http_url(url)?;
        let mut request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\n",
            parsed.request_target, parsed.authority
        );
        for (name, value) in headers {
            request.push_str(name);
            request.push_str(": ");
            request.push_str(value);
            request.push_str("\r\n");
        }
        request.push_str("Connection: close\r\n\r\n");
        let addresses = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|error| OAuthError::new(format!("cannot resolve {url}: {error}")))?;
        let mut last_error = None;
        let mut tcp = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            OAuthError::new(format!(
                "cannot connect to {url}: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address resolved".into())
            ))
        })?;
        let mut stream = HttpStream::establish(parsed.secure, tcp, &parsed.host, timeout, None)
            .map_err(|error| OAuthError::new(format!("cannot establish {url}: {error}")))?;
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|error| OAuthError::new(format!("cannot send request to {url}: {error}")))?;

        read_http_response(BufReader::new(stream), url)
    }

    /// Minimal GET JSON transport for endpoint validation/discovery (verified TLS for https).
    pub fn get(
        &self,
        url: &str,
        bearer: Option<&str>,
        timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let parsed = parse_http_url(url)?;
        let auth = bearer
            .filter(|value| !value.trim().is_empty())
            .map(|value| format!("Authorization: Bearer {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs/{}\r\nAccept: application/json\r\n{}Connection: close\r\n\r\n",
            parsed.request_target, parsed.authority, env!("CARGO_PKG_VERSION"), auth
        );
        let addresses = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|error| OAuthError::new(format!("cannot resolve {url}: {error}")))?;
        let mut last_error = None;
        let mut tcp = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            OAuthError::new(format!(
                "cannot connect to {url}: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address resolved".into())
            ))
        })?;
        let mut stream = HttpStream::establish(parsed.secure, tcp, &parsed.host, timeout, None)
            .map_err(|error| OAuthError::new(format!("cannot establish {url}: {error}")))?;
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|error| OAuthError::new(format!("cannot send request to {url}: {error}")))?;
        read_http_response(BufReader::new(stream), url)
    }
}

struct ParsedHttpUrl {
    secure: bool,
    host: String,
    port: u16,
    authority: String,
    request_target: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, OAuthError> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| OAuthError::new(format!("OAuth endpoint {url} must include a scheme")))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => {
            return Err(OAuthError::new(format!(
                "OAuth endpoint {url} must use http or https"
            )))
        }
    };
    if rest.contains('@') {
        return Err(OAuthError::new(
            "OAuth endpoint URLs must not contain userinfo",
        ));
    }
    let (authority, request_target) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".into()),
    };
    if authority.is_empty() {
        return Err(OAuthError::new(format!("OAuth endpoint {url} has no host")));
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| {
            OAuthError::new(format!("OAuth endpoint {url} has an invalid IPv6 host"))
        })?;
        let port = match tail.strip_prefix(':') {
            Some(port) => parse_oauth_port(port, url)?,
            None => {
                if secure {
                    443
                } else {
                    80
                }
            }
        };
        (host.to_owned(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host.to_owned(), parse_oauth_port(port, url)?)
    } else {
        (authority.to_owned(), if secure { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err(OAuthError::new(format!("OAuth endpoint {url} has no host")));
    }
    Ok(ParsedHttpUrl {
        secure,
        host,
        port,
        authority: authority.to_owned(),
        request_target,
    })
}

fn parse_oauth_port(value: &str, url: &str) -> Result<u16, OAuthError> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| OAuthError::new(format!("OAuth endpoint {url} has an invalid port")))
}

fn encode_form(form: &[(&str, &str)]) -> String {
    let mut encoded = String::new();
    for (index, (name, value)) in form.iter().enumerate() {
        if index > 0 {
            encoded.push('&');
        }
        percent_encode_into(name, &mut encoded);
        encoded.push('=');
        percent_encode_into(value, &mut encoded);
    }
    encoded
}

fn percent_encode_into(value: &str, output: &mut String) {
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(byte as char);
        } else if byte == b' ' {
            output.push('+');
        } else {
            output.push('%');
            output.push_str(&format!("{byte:02X}"));
        }
    }
}

fn read_http_response(
    mut reader: BufReader<HttpStream>,
    url: &str,
) -> Result<HttpResponse, OAuthError> {
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|error| OAuthError::new(format!("cannot read response from {url}: {error}")))?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| OAuthError::new(format!("{url} returned an invalid HTTP status line")))?;
    if !version.starts_with("HTTP/") {
        return Err(OAuthError::new(format!(
            "{url} returned an invalid HTTP protocol"
        )));
    }

    let mut headers = BTreeMap::new();
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| OAuthError::new(format!("cannot read headers from {url}: {error}")))?;
        if read == 0 {
            return Err(OAuthError::new(format!(
                "{url} returned an incomplete response"
            )));
        }
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > MAX_OAUTH_HEADER_BYTES {
            return Err(OAuthError::new(format!(
                "{url} returned response headers that are too large"
            )));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked_body(&mut reader, url)?
    } else if let Some(length) = headers.get("content-length") {
        let length = length
            .parse::<usize>()
            .map_err(|_| OAuthError::new(format!("{url} returned an invalid content length")))?;
        if length > MAX_OAUTH_RESPONSE_BYTES {
            return Err(OAuthError::new(format!(
                "{url} returned a response body that is too large"
            )));
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).map_err(|error| {
            OAuthError::new(format!("cannot read response from {url}: {error}"))
        })?;
        body
    } else {
        let mut body = Vec::new();
        reader
            .take(MAX_OAUTH_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|error| {
                OAuthError::new(format!("cannot read response from {url}: {error}"))
            })?;
        if body.len() > MAX_OAUTH_RESPONSE_BYTES {
            return Err(OAuthError::new(format!(
                "{url} returned a response body that is too large"
            )));
        }
        body
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_chunked_body(reader: &mut impl BufRead, url: &str) -> Result<Vec<u8>, OAuthError> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|error| OAuthError::new(format!("cannot read chunk from {url}: {error}")))?;
        let size_text = line
            .trim()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let size = usize::from_str_radix(&size_text, 16)
            .map_err(|_| OAuthError::new(format!("{url} returned an invalid chunk size")))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let read = reader.read_line(&mut trailer).map_err(|error| {
                    OAuthError::new(format!("cannot read chunk trailer from {url}: {error}"))
                })?;
                if read == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        if body.len().saturating_add(size) > MAX_OAUTH_RESPONSE_BYTES {
            return Err(OAuthError::new(format!(
                "{url} returned a response body that is too large"
            )));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| OAuthError::new(format!("cannot read chunk from {url}: {error}")))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|error| OAuthError::new(format!("cannot read chunk from {url}: {error}")))?;
    }
}

fn response_json(response: &HttpResponse) -> Result<serde_json::Value, OAuthError> {
    serde_json::from_slice(&response.body).map_err(|_| {
        OAuthError::with_code(
            "OAuth endpoint returned a non-JSON response.",
            "invalid_oauth_response",
        )
    })
}

// ── Device flow ───────────────────────────────────────────────────────────────

pub const XAI_OAUTH_DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub const XAI_OAUTH_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const XAI_OAUTH_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

/// One device authorization request: the IdP endpoints, client id and scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceFlowConfig {
    pub device_authorization_url: String,
    pub token_url: String,
    pub client_id: String,
    pub scope: Option<String>,
    pub request_timeout: Duration,
}

impl DeviceFlowConfig {
    pub fn new(
        device_authorization_url: impl Into<String>,
        token_url: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Self {
        Self {
            device_authorization_url: device_authorization_url.into(),
            token_url: token_url.into(),
            client_id: client_id.into(),
            scope: None,
            request_timeout: Duration::from_secs(20),
        }
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        self.scope = (!scope.trim().is_empty()).then_some(scope);
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// xAI's RFC 8628 device endpoint pair (`auth_xai.py`). Requires a caller-supplied or
    /// `HERMEX_XAI_OAUTH_CLIENT_ID` provider-issued client ID; the upstream public CLI client
    /// ID is intentionally not bundled (provider terms compliance).
    pub fn xai_with_client_id(
        client_id: Option<&str>,
        env: &dyn Environment,
    ) -> Result<Self, OAuthError> {
        let client_id = client_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| oauth_client_id_from_env(env, XAI_OAUTH_CLIENT_ID_ENV))
            .ok_or_else(|| {
                OAuthError::with_code(
                    format!(
                        "xAI OAuth requires your own xAI-issued OAuth client ID. Set {XAI_OAUTH_CLIENT_ID_ENV} in the profile .env or process environment and restart Hermex (or pass --client-id), or use XAI_API_KEY instead."
                    ),
                    "oauth_client_not_configured",
                )
            })?;
        Ok(
            Self::new(XAI_OAUTH_DEVICE_CODE_URL, XAI_OAUTH_TOKEN_URL, client_id)
                .with_scope(XAI_OAUTH_SCOPE),
        )
    }
}

/// Monotonic clock plus sleep. Tests inject a clock that advances on `sleep`
/// so interval/expiry behavior is asserted without real waiting.
pub trait DeviceClock: Send + Sync {
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}

/// Wall-clock implementation used by real logins.
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceClock for SystemClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// Parsed device authorization response. `Debug` redacts the device code.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    device_code: Secret,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

impl DeviceAuthorization {
    pub fn device_code(&self) -> &Secret {
        &self.device_code
    }

    /// The server's interval capped at one second, as upstream polls.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(
            self.interval
                .max(1)
                .min(DEVICE_AUTH_POLL_INTERVAL_CAP_SECONDS),
        )
    }
}

impl Debug for DeviceAuthorization {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceAuthorization")
            .field("device_code", &self.device_code)
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("verification_uri_complete", &self.verification_uri_complete)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

/// RFC 8628 device-code client. `run` = authorize + poll.
pub struct DeviceFlow<'a> {
    config: DeviceFlowConfig,
    http: &'a dyn OAuthHttp,
    clock: Arc<dyn DeviceClock>,
    pkce: Option<Pkce>,
}

impl<'a> DeviceFlow<'a> {
    pub fn new(config: DeviceFlowConfig, http: &'a dyn OAuthHttp) -> Self {
        Self {
            config,
            http,
            clock: Arc::new(SystemClock::new()),
            pkce: None,
        }
    }

    /// Send the PKCE challenge in the device authorization request and the
    /// verifier in every token poll.
    pub fn with_pkce(mut self, pkce: Pkce) -> Self {
        self.pkce = Some(pkce);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn DeviceClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn authorize(&self) -> Result<DeviceAuthorization, OAuthError> {
        let mut form: Vec<(&str, &str)> = vec![("client_id", self.config.client_id.as_str())];
        if let Some(scope) = self.config.scope.as_deref() {
            form.push(("scope", scope));
        }
        let challenge = self.pkce.as_ref().map(Pkce::challenge);
        if let Some(challenge) = challenge.as_deref() {
            form.push(("code_challenge", challenge));
            form.push(("code_challenge_method", "S256"));
        }
        let response = self.http.post_form(
            &self.config.device_authorization_url,
            &form,
            self.config.request_timeout,
        )?;
        if response.status != 200 {
            return Err(OAuthError::with_code(
                format!(
                    "Device authorization endpoint returned HTTP {}.",
                    response.status
                ),
                "device_code_request_failed",
            ));
        }
        let payload = response_json(&response)?;
        let device_code = payload
            .get("device_code")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= MAX_SECRET_BYTES)
            .map(Secret::new)
            .ok_or_else(|| {
                OAuthError::with_code(
                    "Device authorization response is missing device_code.",
                    "invalid_device_code_response",
                )
            })?;
        let user_code = required_string(&payload, "user_code")?;
        let verification_uri = required_string(&payload, "verification_uri")?;
        let verification_uri_complete = payload
            .get("verification_uri_complete")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let expires_in = optional_u64(&payload, "expires_in").ok_or_else(|| {
            OAuthError::with_code(
                "Device authorization response is missing expires_in.",
                "invalid_device_code_response",
            )
        })?;
        let interval = optional_u64(&payload, "interval").unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS);
        Ok(DeviceAuthorization {
            device_code,
            user_code,
            verification_uri,
            verification_uri_complete,
            expires_in,
            interval,
        })
    }

    pub fn poll(&self, authorization: &DeviceAuthorization) -> Result<OAuthTokens, OAuthError> {
        let deadline = Duration::from_secs(authorization.expires_in.max(1));
        let mut interval = authorization.poll_interval();
        let mut edge_backoff = Duration::ZERO;

        loop {
            let now = self.clock.now();
            if now >= deadline {
                return Err(OAuthError::with_code(
                    "Device authorization expired before approval.",
                    "expired_token",
                ));
            }
            let mut form: Vec<(&str, &str)> = vec![
                ("grant_type", DEVICE_CODE_GRANT_TYPE),
                ("client_id", self.config.client_id.as_str()),
                ("device_code", authorization.device_code.expose()),
            ];
            if let Some(pkce) = self.pkce.as_ref() {
                form.push(("code_verifier", pkce.verifier()));
            }
            let response =
                self.http
                    .post_form(&self.config.token_url, &form, self.config.request_timeout)?;

            if response.status == 200 {
                let payload = response_json(&response)?;
                return parse_oauth_tokens(&payload, None, now_epoch());
            }

            let payload = match response_json(&response) {
                Ok(payload) => payload,
                Err(_) => {
                    if is_transient_oauth_status(response.status) {
                        edge_backoff = match retry_after_seconds(&response) {
                            Some(retry_after) => {
                                Duration::from_secs(retry_after.max(interval.as_secs()).min(60))
                            }
                            None => edge_backoff
                                .max(interval)
                                .max(Duration::from_secs(5))
                                .saturating_mul(2)
                                .min(Duration::from_secs(60)),
                        };
                        self.clock
                            .sleep(edge_backoff.min(deadline.saturating_sub(self.clock.now())));
                        continue;
                    }
                    return Err(OAuthError::with_code(
                        format!("Device token endpoint returned HTTP {}.", response.status),
                        "token_endpoint_error",
                    ));
                }
            };
            edge_backoff = Duration::ZERO;
            match protocol_error_code(
                &payload,
                &[
                    "authorization_pending",
                    "slow_down",
                    "access_denied",
                    "expired_token",
                ],
            ) {
                Some("authorization_pending") => {
                    let remaining = deadline.saturating_sub(self.clock.now());
                    self.clock.sleep(interval.min(remaining));
                }
                Some("slow_down") => {
                    interval = Duration::from_secs(
                        interval
                            .as_secs()
                            .saturating_add(1)
                            .min(MAX_DEVICE_POLL_INTERVAL_SECONDS),
                    );
                    let remaining = deadline.saturating_sub(self.clock.now());
                    self.clock.sleep(interval.min(remaining));
                }
                Some("access_denied") => {
                    return Err(OAuthError::with_code(
                        "Device authorization was denied.",
                        "access_denied",
                    ))
                }
                Some("expired_token") => {
                    return Err(OAuthError::with_code(
                        "Device code expired before authorization.",
                        "expired_token",
                    ))
                }
                _ => {
                    return Err(OAuthError::with_code(
                        "Device authorization failed.",
                        "oauth_error",
                    ))
                }
            }
        }
    }

    pub fn run(&self) -> Result<OAuthTokens, OAuthError> {
        let authorization = self.authorize()?;
        self.poll(&authorization)
    }
}

fn required_string(payload: &serde_json::Value, field: &str) -> Result<String, OAuthError> {
    payload
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            OAuthError::with_code(
                format!("Device authorization response is missing {field}."),
                "invalid_device_code_response",
            )
        })
}

fn optional_u64(payload: &serde_json::Value, field: &str) -> Option<u64> {
    payload.get(field).and_then(|value| {
        value.as_u64().or_else(|| {
            value
                .as_str()
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
    })
}

fn retry_after_seconds(response: &HttpResponse) -> Option<u64> {
    response
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn is_transient_oauth_status(status: u16) -> bool {
    matches!(status, 408 | 429) || status >= 500
}

/// Only recognized OAuth error codes cross into an [`OAuthError`]; a malformed or
/// hostile `error` value can never echo a credential into a message.
fn protocol_error_code<'a>(payload: &serde_json::Value, known: &[&'a str]) -> Option<&'a str> {
    let raw = payload.get("error")?.as_str()?;
    known.iter().copied().find(|code| *code == raw)
}

fn parse_oauth_tokens(
    payload: &serde_json::Value,
    fallback_refresh: Option<&Secret>,
    now_epoch: i64,
) -> Result<OAuthTokens, OAuthError> {
    parse_token_response_payload_at(payload, fallback_refresh, now_epoch)
}

/// Parse a token-endpoint payload into tokens. Shared with the SIWC lane, which
/// also needs the granted scopes and the identity token from the same response.
pub(crate) fn parse_token_response_payload(
    payload: &serde_json::Value,
) -> Result<OAuthTokens, OAuthError> {
    parse_token_response_payload_at(payload, None, now_epoch())
}

fn parse_token_response_payload_at(
    payload: &serde_json::Value,
    fallback_refresh: Option<&Secret>,
    now_epoch: i64,
) -> Result<OAuthTokens, OAuthError> {
    let access_token = payload
        .get("access_token")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_SECRET_BYTES)
        .ok_or_else(|| {
            OAuthError::with_code(
                "OAuth token response is missing access_token.",
                "invalid_token_response",
            )
        })?;
    let refresh_token = payload
        .get("refresh_token")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_SECRET_BYTES)
        .map(str::to_owned)
        .or_else(|| fallback_refresh.map(|secret| secret.expose().to_owned()));
    let expires_at_epoch = optional_u64(payload, "expires_in")
        .map(|seconds| now_epoch.saturating_add(seconds as i64))
        .or_else(|| payload.get("expires_at").and_then(parse_epoch_value));
    let token_type = payload
        .get("token_type")
        .and_then(|value| value.as_str())
        .unwrap_or("Bearer");
    let scope = payload
        .get("scope")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    Ok(
        OAuthTokens::new(access_token, refresh_token, expires_at_epoch)
            .with_token_type(token_type)
            .with_scope(scope),
    )
}

/// Refresh request configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshConfig {
    pub token_url: String,
    pub client_id: String,
    pub scope: Option<String>,
    pub request_timeout: Duration,
}

impl RefreshConfig {
    pub fn new(token_url: impl Into<String>, client_id: impl Into<String>) -> Self {
        Self {
            token_url: token_url.into(),
            client_id: client_id.into(),
            scope: None,
            request_timeout: Duration::from_secs(20),
        }
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        self.scope = (!scope.trim().is_empty()).then_some(scope);
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
}

/// Exchange a refresh token. A rotated refresh token replaces the old one; an
/// omitted one is retained.
pub fn refresh_tokens(
    http: &dyn OAuthHttp,
    config: &RefreshConfig,
    tokens: &OAuthTokens,
) -> Result<OAuthTokens, OAuthError> {
    if config.client_id.trim().is_empty() {
        return Err(OAuthError::with_code(
            "OAuth client ID is not configured; set your own provider-issued OAuth client ID before refreshing.",
            "oauth_client_not_configured",
        ));
    }
    let refresh_token = tokens.refresh_token().ok_or_else(|| {
        OAuthError::with_code(
            "No refresh token is available; run the login again.",
            "missing_refresh_token",
        )
    })?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.expose()),
        ("client_id", config.client_id.as_str()),
    ];
    if let Some(scope) = config.scope.as_deref() {
        form.push(("scope", scope));
    }
    let response = http.post_form(&config.token_url, &form, config.request_timeout)?;
    if response.status != 200 {
        let code = response_json(&response)
            .ok()
            .and_then(|payload| {
                protocol_error_code(
                    &payload,
                    &[
                        "invalid_request",
                        "invalid_client",
                        "invalid_grant",
                        "invalid_token",
                        "unauthorized_client",
                        "unsupported_grant_type",
                        "access_denied",
                        "expired_token",
                    ],
                )
            })
            .unwrap_or("token_endpoint_error");
        return Err(OAuthError::with_code(
            format!("Token refresh returned HTTP {}.", response.status),
            code,
        ));
    }
    let payload = response_json(&response)?;
    parse_oauth_tokens(&payload, Some(refresh_token), now_epoch())
}

pub(crate) fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// OAuth error codes that mean the stored refresh token can no longer be used.
///
/// The caller must clear the unusable tokens and ask the user to sign in again;
/// no other credential may be substituted.
pub fn is_unusable_refresh_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    )
}

// ── Token store ───────────────────────────────────────────────────────────────

/// Provider state shape in `auth.json`: upstream stores Codex/xAI tokens under
/// `tokens`, while Nous and MiniMax keep flat token fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenLayout {
    Flat,
    Nested,
}

/// `auth.json` token store under the profile home. Writes are atomic, create
/// the file as 0600 and tighten the profile directory to 0700.
pub struct OAuthTokenStore<'a> {
    home: &'a ProfileHome,
    provider: &'a str,
    layout: TokenLayout,
}

impl<'a> OAuthTokenStore<'a> {
    pub fn new(home: &'a ProfileHome, provider: &'a str, layout: TokenLayout) -> Self {
        Self {
            home,
            provider,
            layout,
        }
    }

    pub fn path(&self) -> PathBuf {
        self.home.home.join("auth.json")
    }

    pub fn load(&self) -> Result<Option<OAuthTokens>, AuthError> {
        let path = self.path();
        let Some(store) = read_auth_json(&path)? else {
            return Ok(None);
        };
        let Some(state) = store
            .get("providers")
            .and_then(|providers| providers.get(self.provider))
        else {
            return Ok(None);
        };
        Ok(tokens_from_state(state))
    }

    pub fn save(&self, tokens: &OAuthTokens) -> Result<PathBuf, AuthError> {
        let path = self.path();
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            if metadata.file_type().is_symlink() {
                return Err(AuthError::new(format!(
                    "refusing to write stored credentials through a symlink at {}",
                    path.display()
                )));
            }
        }
        let mut store = read_auth_json_for_update(&path)?.unwrap_or_default();
        store.insert("version".into(), json!(1));
        let updated_at = rfc3339_now();
        store.insert("updated_at".into(), json!(updated_at));
        let providers = store
            .entry("providers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AuthError::new(format!(
                    "stored credentials at {} have a non-object providers field",
                    path.display()
                ))
            })?;
        let state = providers
            .entry(self.provider.to_owned())
            .or_insert_with(|| json!({}));
        let state = state.as_object_mut().ok_or_else(|| {
            AuthError::new(format!(
                "stored credentials at {} have a non-object provider state",
                path.display()
            ))
        })?;
        match self.layout {
            TokenLayout::Nested => {
                state.insert("tokens".into(), nested_token_value(tokens));
            }
            TokenLayout::Flat => {
                state.remove("tokens");
                state.insert("access_token".into(), json!(tokens.access_token.expose()));
                if let Some(refresh_token) = tokens.refresh_token() {
                    state.insert("refresh_token".into(), json!(refresh_token.expose()));
                }
                state.insert("token_type".into(), json!(tokens.token_type()));
                if let Some(scope) = tokens.scope() {
                    state.insert("scope".into(), json!(scope));
                }
                if let Some(expires_at) = tokens.expires_at_epoch() {
                    state.insert("expires_at".into(), json!(rfc3339_from_epoch(expires_at)));
                    state.insert("obtained_at".into(), json!(updated_at));
                } else {
                    state.remove("expires_at");
                    state.remove("expires_in");
                    state.remove("obtained_at");
                }
            }
        }
        state.insert("last_refresh".into(), json!(updated_at));

        let bytes =
            serde_json::to_vec_pretty(&serde_json::Value::Object(store)).map_err(|error| {
                AuthError::new(format!("cannot encode stored credentials: {error}"))
            })?;
        atomic_write_private(&path, &bytes)?;
        Ok(path)
    }
}

fn nested_token_value(tokens: &OAuthTokens) -> serde_json::Value {
    let mut value = Map::new();
    value.insert("access_token".into(), json!(tokens.access_token.expose()));
    if let Some(refresh_token) = tokens.refresh_token() {
        value.insert("refresh_token".into(), json!(refresh_token.expose()));
    }
    value.insert("token_type".into(), json!(tokens.token_type()));
    if let Some(scope) = tokens.scope() {
        value.insert("scope".into(), json!(scope));
    }
    if let Some(expires_at) = tokens.expires_at_epoch() {
        value.insert("expires_at".into(), json!(rfc3339_from_epoch(expires_at)));
        value.insert("obtained_at".into(), json!(rfc3339_now()));
    }
    serde_json::Value::Object(value)
}

fn tokens_from_state(state: &serde_json::Value) -> Option<OAuthTokens> {
    let mut candidates = Vec::new();
    if let Some(tokens) = state.get("tokens").filter(|value| value.is_object()) {
        candidates.push(tokens);
    }
    candidates.push(state);
    for candidate in candidates {
        let Some(access_token) = candidate
            .get("access_token")
            .or_else(|| candidate.get("api_key"))
            .or_else(|| candidate.get("runtime_api_key"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= MAX_SECRET_BYTES)
        else {
            continue;
        };
        let refresh_token = candidate
            .get("refresh_token")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= MAX_SECRET_BYTES)
            .map(str::to_owned);
        let token_type = candidate
            .get("token_type")
            .and_then(|value| value.as_str())
            .unwrap_or("Bearer");
        let scope = candidate
            .get("scope")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let expires_at_epoch = candidate
            .get("expires_at")
            .and_then(parse_epoch_value)
            .or_else(|| {
                candidate
                    .get("expires_in")
                    .and_then(json_u64)
                    .and_then(|seconds| {
                        let obtained = candidate.get("obtained_at").and_then(parse_epoch_value)?;
                        Some(obtained.saturating_add(seconds as i64))
                    })
            })
            .or_else(|| jwt_expiry(access_token));
        return Some(
            OAuthTokens::new(access_token.to_owned(), refresh_token, expires_at_epoch)
                .with_token_type(token_type)
                .with_scope(scope),
        );
    }
    None
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_str()
            .and_then(|value| value.trim().parse::<u64>().ok())
    })
}

fn parse_epoch_value(value: &serde_json::Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(if number > 100_000_000_000 {
            number / 1000
        } else {
            number
        });
    }
    let text = value.as_str()?.trim();
    if let Ok(number) = text.parse::<i64>() {
        return Some(if number > 100_000_000_000 {
            number / 1000
        } else {
            number
        });
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.timestamp())
}

fn rfc3339_now() -> String {
    rfc3339_from_epoch(now_epoch())
}

fn rfc3339_from_epoch(epoch: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(epoch, 0)
        .map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

pub(crate) fn jwt_expiry(access_token: &str) -> Option<i64> {
    let payload = access_token.split('.').nth(1)?;
    let padded = format!("{payload}{}", "=".repeat((4 - payload.len() % 4) % 4));
    let decoded = base64::engine::general_purpose::URL_SAFE
        .decode(padded)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get("exp")
        .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|v| v as i64)))
}

pub(crate) fn read_auth_json(path: &Path) -> Result<Option<serde_json::Value>, AuthError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AuthError::new(format!(
                "cannot read stored credentials at {}: {error}",
                path.display()
            )))
        }
    };
    match serde_json::from_str(&text) {
        Ok(value) => Ok(Some(value)),
        Err(_) => Ok(None),
    }
}

pub(crate) fn read_auth_json_for_update(
    path: &Path,
) -> Result<Option<Map<String, serde_json::Value>>, AuthError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AuthError::new(format!(
                "cannot read stored credentials at {}: {error}",
                path.display()
            )))
        }
    };
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
        AuthError::new(format!(
            "stored credentials at {} are not valid JSON; refusing to overwrite them",
            path.display()
        ))
    })?;
    match value {
        serde_json::Value::Object(map) => Ok(Some(map)),
        _ => Err(AuthError::new(format!(
            "stored credentials at {} are not a JSON object; refusing to overwrite them",
            path.display()
        ))),
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), AuthError> {
    let parent = path
        .parent()
        .ok_or_else(|| AuthError::new("stored credential path has no parent directory"))?;
    ensure_private_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("auth.json"),
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), AuthError> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp).map_err(|error| {
            AuthError::new(format!(
                "cannot create stored credentials at {}: {error}",
                temp.display()
            ))
        })?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                AuthError::new(format!(
                    "cannot write stored credentials at {}: {error}",
                    temp.display()
                ))
            })?;
        drop(file);
        #[cfg(not(unix))]
        if path.exists() {
            fs::remove_file(path).map_err(|error| {
                AuthError::new(format!(
                    "cannot remove stored credentials at {}: {error}",
                    path.display()
                ))
            })?;
        }
        fs::rename(&temp, path).map_err(|error| {
            AuthError::new(format!(
                "cannot replace stored credentials at {}: {error}",
                path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
                AuthError::new(format!(
                    "cannot restrict stored credentials at {}: {error}",
                    path.display()
                ))
            })?;
        }
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn ensure_private_dir(directory: &Path) -> Result<(), AuthError> {
    if !directory.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(directory).map_err(|error| {
            AuthError::new(format!(
                "cannot create profile credential directory {}: {error}",
                directory.display()
            ))
        })?;
    }
    let metadata = fs::symlink_metadata(directory).map_err(|error| {
        AuthError::new(format!(
            "cannot inspect profile credential directory {}: {error}",
            directory.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(AuthError::new(format!(
            "profile credential directory {} is not a directory",
            directory.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
            AuthError::new(format!(
                "cannot restrict profile credential directory {}: {error}",
                directory.display()
            ))
        })?;
    }
    Ok(())
}

/// Load stored tokens and refresh them when inside `skew_seconds` of expiry.
/// Returns `None` when the provider has no stored token.
pub fn ensure_fresh_tokens(
    store: &OAuthTokenStore<'_>,
    http: &dyn OAuthHttp,
    config: &RefreshConfig,
    skew_seconds: i64,
) -> Result<Option<OAuthTokens>, OAuthError> {
    let Some(tokens) = store.load().map_err(OAuthError::from_auth)? else {
        return Ok(None);
    };
    if !tokens.is_expiring(skew_seconds, now_epoch()) {
        return Ok(Some(tokens));
    }
    let refreshed = refresh_tokens(http, config, &tokens)?;
    store.save(&refreshed).map_err(OAuthError::from_auth)?;
    Ok(Some(refreshed))
}

// ── Provider-specific auth ────────────────────────────────────────────────────

/// The provider families with a bespoke auth path in the oracle. The canonical
/// id is the registry slug; `from_id` also accepts the bare family aliases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderFamily {
    Codex,
    Xai,
    Qwen,
    Minimax,
    Zai,
    Kimi,
    Copilot,
    OpenRouter,
}

impl ProviderFamily {
    pub const ALL: [ProviderFamily; 8] = [
        ProviderFamily::Codex,
        ProviderFamily::Xai,
        ProviderFamily::Qwen,
        ProviderFamily::Minimax,
        ProviderFamily::Zai,
        ProviderFamily::Kimi,
        ProviderFamily::Copilot,
        ProviderFamily::OpenRouter,
    ];

    pub fn all() -> &'static [ProviderFamily] {
        &Self::ALL
    }

    pub fn from_id(provider: &str) -> Option<Self> {
        match provider.trim().to_ascii_lowercase().as_str() {
            "openai-codex" | "codex" => Some(Self::Codex),
            "xai-oauth" | "xai" => Some(Self::Xai),
            "qwen-oauth" | "qwen" => Some(Self::Qwen),
            "minimax-oauth" | "minimax" => Some(Self::Minimax),
            "zai" | "z-ai" | "glm" => Some(Self::Zai),
            "kimi-coding" | "kimi" | "kimi-coding-cn" | "moonshot" => Some(Self::Kimi),
            "copilot" | "github-copilot" => Some(Self::Copilot),
            "openrouter" => Some(Self::OpenRouter),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "openai-codex",
            Self::Xai => "xai-oauth",
            Self::Qwen => "qwen-oauth",
            Self::Minimax => "minimax-oauth",
            Self::Zai => "zai",
            Self::Kimi => "kimi-coding",
            Self::Copilot => "copilot",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "OpenAI Codex",
            Self::Xai => "xAI Grok OAuth",
            Self::Qwen => "Qwen OAuth",
            Self::Minimax => "MiniMax OAuth",
            Self::Zai => "Z.AI / GLM",
            Self::Kimi => "Kimi / Moonshot",
            Self::Copilot => "GitHub Copilot",
            Self::OpenRouter => "OpenRouter",
        }
    }

    /// Credential env vars in declared priority order.
    pub fn env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Codex | Self::Qwen => &[],
            Self::Xai => &["XAI_API_KEY"],
            Self::Minimax => &["MINIMAX_API_KEY"],
            Self::Zai => &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
            Self::Kimi => &["KIMI_API_KEY", "KIMI_CODING_API_KEY", "KIMI_CN_API_KEY"],
            Self::Copilot => &["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"],
            Self::OpenRouter => &["OPENROUTER_API_KEY"],
        }
    }

    /// `auth.json` provider keys to consult (canonical first, then aliases).
    pub fn auth_store_keys(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["openai-codex"],
            Self::Xai => &["xai-oauth", "xai"],
            Self::Qwen => &["qwen-oauth", "qwen"],
            Self::Minimax => &["minimax-oauth", "minimax"],
            Self::Zai => &["zai"],
            Self::Kimi => &["kimi-coding", "kimi-coding-cn"],
            Self::Copilot => &["copilot"],
            Self::OpenRouter => &["openrouter"],
        }
    }

    pub fn token_layout(self) -> TokenLayout {
        match self {
            Self::Codex | Self::Xai => TokenLayout::Nested,
            _ => TokenLayout::Flat,
        }
    }

    pub fn is_oauth(self) -> bool {
        matches!(
            self,
            Self::Codex | Self::Xai | Self::Qwen | Self::Minimax | Self::OpenRouter | Self::Copilot
        )
    }

    /// Exact upstream re-login/remedy command for this family.
    pub fn login_command(self) -> &'static str {
        match self {
            Self::Codex => "hermes auth add openai-codex --type oauth",
            Self::Xai => "hermes auth add xai-oauth --type oauth",
            Self::Qwen => "hermes model",
            Self::Minimax => "hermes auth add minimax-oauth --type oauth",
            Self::Zai => "hermes auth add zai",
            Self::Kimi => "hermes auth add kimi-coding",
            Self::Copilot => "hermes auth add copilot",
            Self::OpenRouter => "hermes auth add openrouter --type oauth",
        }
    }
}

/// One provider-specific credential request. `qwen_token_path` points at the
/// Qwen CLI `oauth_creds.json`; callers with a user home use
/// [`qwen_cli_token_path`].
pub struct ProviderCredentialRequest<'a> {
    pub provider: &'a str,
    pub env: &'a dyn Environment,
    pub home: Option<&'a ProfileHome>,
    pub qwen_token_path: Option<&'a Path>,
}

/// Resolve a stored token or declared env key for one provider family. The
/// returned refusal always names the key(s) to set or the exact sign-in command.
pub fn resolve_provider_credential(
    request: &ProviderCredentialRequest<'_>,
) -> Result<ResolvedCredential, AuthError> {
    if let Some(message) = crate::provider::runtime::removed_provider_message(request.provider) {
        return Err(AuthError::new(message));
    }
    let family = ProviderFamily::from_id(request.provider).ok_or_else(|| {
        AuthError::new(format!(
            "unsupported provider '{}'; expected one of: {}",
            request.provider.trim(),
            ProviderFamily::ALL
                .iter()
                .map(|family| family.id())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;

    for name in family.env_vars() {
        if let Some(secret) = request
            .env
            .get(name)
            .and_then(|value| usable_secret(&value))
        {
            return Ok(ResolvedCredential {
                key: secret,
                source: CredentialSource::Env((*name).to_owned()),
            });
        }
    }

    if family == ProviderFamily::Qwen {
        if let Some(path) = request.qwen_token_path {
            if let Some(secret) = load_qwen_cli_token(path)? {
                return Ok(ResolvedCredential {
                    key: secret,
                    source: CredentialSource::AuthFile,
                });
            }
        }
    }

    if let Some(home) = request.home {
        if let Some(store) = read_auth_json(&home.home.join("auth.json"))? {
            for key in family.auth_store_keys() {
                if let Some(state) = store
                    .get("providers")
                    .and_then(|providers| providers.get(*key))
                {
                    if let Some(tokens) = tokens_from_state(state) {
                        return Ok(ResolvedCredential {
                            key: tokens.access_token,
                            source: CredentialSource::AuthFile,
                        });
                    }
                }
            }
            if let Some(secret) = credential_pool_secret(&store, family) {
                return Ok(ResolvedCredential {
                    key: secret,
                    source: CredentialSource::AuthFile,
                });
            }
        }
    }

    if matches!(
        family,
        ProviderFamily::Zai | ProviderFamily::Kimi | ProviderFamily::OpenRouter
    ) {
        if let Some(secret) = request
            .env
            .get(MODEL_API_KEY_ENV)
            .and_then(|value| usable_secret(&value))
        {
            return Ok(ResolvedCredential {
                key: secret,
                source: CredentialSource::GenericEnv,
            });
        }
    }

    Err(provider_missing_error(family, request.provider))
}

fn load_qwen_cli_token(path: &Path) -> Result<Option<Secret>, AuthError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AuthError::new(format!(
                "cannot read Qwen CLI credentials at {}: {error}",
                path.display()
            )))
        }
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(None);
    };
    Ok(tokens_from_state(&value).map(|tokens| tokens.access_token))
}

fn credential_pool_secret(store: &serde_json::Value, family: ProviderFamily) -> Option<Secret> {
    let pool = store.get("credential_pool")?;
    for key in family.auth_store_keys() {
        if let Some(entries) = pool.get(*key).and_then(|value| value.as_array()) {
            for entry in entries {
                if let Some(secret) = entry_secret(entry) {
                    return Some(secret);
                }
            }
        }
    }
    None
}

/// `~/.qwen/oauth_creds.json` for a user home (`auth_qwen.py`).
pub fn qwen_cli_token_path(user_home: &Path) -> PathBuf {
    user_home.join(".qwen").join("oauth_creds.json")
}

fn provider_missing_error(family: ProviderFamily, provider: &str) -> AuthError {
    let login = family.login_command();
    match family {
        ProviderFamily::Codex => AuthError::new(format!(
            "No Codex credentials stored. Run `{login}` to authenticate."
        )),
        ProviderFamily::Xai => AuthError::new(format!(
            "No xAI OAuth credentials stored. Run `{login}`, or set `XAI_API_KEY` and select the `xai` provider."
        )),
        ProviderFamily::Qwen => AuthError::new(format!(
            "No Qwen OAuth credentials found. Run `{login}` to pick an API-key provider; Qwen OAuth was discontinued on 2026-04-15, so set `DASHSCOPE_API_KEY` for the `alibaba` provider instead."
        )),
        ProviderFamily::Minimax => AuthError::new(format!(
            "Not logged into MiniMax OAuth. Run `{login}`, or set `MINIMAX_API_KEY`."
        )),
        ProviderFamily::Zai | ProviderFamily::Kimi | ProviderFamily::OpenRouter => {
            AuthError::missing_credential(provider, family.env_vars())
        }
        ProviderFamily::Copilot => AuthError::new(format!(
            "No GitHub Copilot credentials found. Set `COPILOT_GITHUB_TOKEN` (or `GH_TOKEN` / `GITHUB_TOKEN`), or run `{login}`."
        )),
    }
}
