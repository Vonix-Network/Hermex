//! Sign in with ChatGPT (SIWC): the ChatGPT plan OAuth lane for open-source apps.
//!
//! Protocol (OpenAI "Sign in with ChatGPT" documentation, token-sharing / open-source):
//!
//! * First-time registration sends `client_id=dynamic_agent_client`, the app's
//!   `agent_name_hint` and the host's stable `ext_agent_host_id`. The callback
//!   returns the ISSUED client id (`oaiapp_...`); that issued id — not
//!   `dynamic_agent_client` — is what the token exchange, the refresh and every
//!   later sign-in use.
//! * Authorization is a plain OAuth 2.0 authorization-code flow with PKCE
//!   (`S256`), a per-attempt `state` and `nonce`, and an HTTP loopback redirect
//!   on `127.0.0.1` whose path is exactly `/auth/callback`.
//! * The token endpoint needs no client secret: `client_id`, `code`,
//!   `code_verifier`, the same `redirect_uri` and the same `resource`.
//! * Plan usage requires the granted scope `chatgpt.tokens.use.direct`; an
//!   OpenAI API key can never serve it, so this lane never falls back to one.
//!
//! The module keeps every SIWC-specific constant, parser and step here so the
//! shared provider runtime only has to call into it. The provider id used for
//! the stored credentials is a documented alias point (see
//! [`SIWC_PROVIDER_ALIASES`]) because sharing `openai-codex` with the legacy
//! Codex device-flow lane is still an open owner decision.

use super::auth::{HttpOAuthTransport, OAuthError, OAuthHttp, OAuthTokens, Pkce, Secret};
use base64::Engine as _;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Authorization endpoint for the ChatGPT account OAuth flow.
pub const SIWC_AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
/// Token endpoint for the ChatGPT account OAuth flow.
pub const SIWC_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
/// OpenID Connect discovery document (issuer, revocation endpoint).
pub const SIWC_OIDC_CONFIG_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
/// The resource indicator every request carries.
pub const SIWC_RESOURCE: &str = "https://api.openai.com/v1";
/// First-time registration entrypoint. It is never the client id we store.
pub const SIWC_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
/// The app name shown to the user during registration.
pub const SIWC_AGENT_NAME_HINT: &str = "Hermex";
/// The scope that grants ChatGPT plan usage.
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Identity scopes plus the ChatGPT plan scopes.
pub const SIWC_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The loopback callback path. The scheme, host and path stay fixed; only the port varies.
pub const SIWC_CALLBACK_PATH: &str = "/auth/callback";
/// Plan model catalog endpoint (public Responses API).
pub const SIWC_MODELS_URL: &str = "https://api.openai.com/v1/models";
/// Plan inference endpoint (public Responses API).
pub const SIWC_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";

/// Provider ids the SIWC credential may be stored under.
///
/// `openai-codex` is the historical ChatGPT/Codex slot and the one the desktop
/// Providers screen already knows. A dedicated id is available for the case
/// where the owner decides the plan lane must not share that slot with the
/// legacy device flow. Both are accepted on read; the configured one is used
/// on write.
pub const SIWC_PROVIDER_ALIASES: &[&str] = &["openai-codex", "openai-chatgpt-siwc"];

/// Canonical provider id used for the SIWC credential record.
pub const SIWC_PROVIDER: &str = "openai-codex";

/// Environment variable that selects which provider id the SIWC credential is
/// stored under. Unset means [`SIWC_PROVIDER`].
pub const SIWC_PROVIDER_ENV: &str = "HERMEX_SIWC_PROVIDER";

/// Refusal shown when the granted scopes do not include the plan scope.
pub const SIWC_PLAN_SCOPE_REFUSAL: &str =
    "ChatGPT plan usage was not granted for this account (the authorization did not include the chatgpt.tokens.use.direct scope). Sign in again and allow ChatGPT plan usage, or configure another billing path such as your own OpenAI API key.";

/// Refusal shown when a refresh token can no longer be used.
pub const SIWC_SIGNED_OUT_MESSAGE: &str =
    "The ChatGPT sign-in for this account is no longer valid. Sign in again with ChatGPT to continue.";

/// Maximum time one authorization attempt may wait for the loopback callback.
pub const SIWC_CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);

/// A stable, opaque per-host identifier (`urn:uuid:<uuidv4>`).
///
/// The value identifies where the app runs, not who the user is, and is reused
/// for every sign-in on that host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiwcHostId(String);

impl SiwcHostId {
    /// Wrap an already validated `urn:uuid:` value.
    pub fn parse(value: &str) -> Result<Self, OAuthError> {
        let trimmed = value.trim();
        let Some(uuid) = trimmed.strip_prefix("urn:uuid:") else {
            return Err(OAuthError::with_code(
                "The agent host id must be a urn:uuid: value.",
                "invalid_agent_host_id",
            ));
        };
        if uuid.len() != 36 || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(OAuthError::with_code(
                "The agent host id must be a urn:uuid: value.",
                "invalid_agent_host_id",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Generate a fresh UUIDv4 host id.
    pub fn generate() -> Self {
        use rand::RngCore;
        let mut bytes = [0_u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        Self(format!("urn:uuid:{uuid}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One in-flight authorization attempt.
#[derive(Clone, Debug)]
pub struct SiwcAuthorization {
    /// The URL the browser must open.
    pub authorize_url: String,
    /// The exact loopback redirect URI sent with the authorization request.
    pub redirect_uri: String,
    /// The per-attempt state value validated on return.
    pub state: String,
    /// The per-attempt OIDC nonce.
    pub nonce: String,
    /// The PKCE verifier for this attempt.
    pub pkce: Pkce,
    /// The client id used for this attempt: `dynamic_agent_client` on first
    /// registration, otherwise the account's issued client id.
    pub client_id: String,
    /// True when this attempt is a first-time dynamic registration.
    pub is_registration: bool,
}

/// The result of parsing the loopback callback query.
#[derive(Clone, Debug)]
pub struct SiwcCallback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
    pub issued_client_id: Option<String>,
    pub scope: Option<String>,
}

/// Build the authorization URL for one attempt.
///
/// `client_id` is `dynamic_agent_client` for a first-time registration (which
/// also sends `agent_name_hint`) and the account's issued client id for every
/// later sign-in (which omits the hint).
pub fn build_authorize_url(
    client_id: &str,
    host_id: &SiwcHostId,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    pkce: &Pkce,
    is_registration: bool,
) -> String {
    let mut params: Vec<(&str, String)> = vec![
        ("client_id", client_id.to_owned()),
        ("response_type", "code".to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("scope", SIWC_SCOPES.to_owned()),
        ("resource", SIWC_RESOURCE.to_owned()),
        ("state", state.to_owned()),
        ("nonce", nonce.to_owned()),
        ("code_challenge_method", "S256".to_owned()),
        ("code_challenge", pkce.challenge()),
        ("ext_agent_host_id", host_id.as_str().to_owned()),
    ];
    if is_registration {
        params.push(("agent_name_hint", SIWC_AGENT_NAME_HINT.to_owned()));
    }
    let query = params
        .iter()
        .map(|(name, value)| format!("{}={}", name, percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{SIWC_AUTHORIZE_URL}?{query}")
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Parse the callback query string.
pub fn parse_callback(query: &str) -> SiwcCallback {
    let mut callback = SiwcCallback {
        code: None,
        state: None,
        error: None,
        error_description: None,
        issued_client_id: None,
        scope: None,
    };
    for pair in query.trim_start_matches('?').split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        match name {
            "code" => callback.code = Some(value),
            "state" => callback.state = Some(value),
            "error" => callback.error = Some(value),
            "error_description" => callback.error_description = Some(value),
            "client_id" => callback.issued_client_id = Some(value),
            "scope" => callback.scope = Some(value),
            _ => {}
        }
    }
    callback
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether the callback grants ChatGPT plan usage.
pub fn callback_has_plan_scope(callback: &SiwcCallback) -> bool {
    callback
        .scope
        .as_deref()
        .map(|scope| scope_has_plan_scope(scope))
        .unwrap_or(false)
}

/// Whether a space-separated scope list includes the ChatGPT plan scope.
pub fn scope_has_plan_scope(scope: &str) -> bool {
    scope
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .any(|item| item == SIWC_PLAN_SCOPE)
}

/// The token response of a successful SIWC exchange or refresh.
#[derive(Clone, Debug)]
pub struct SiwcTokenResponse {
    pub tokens: OAuthTokens,
    pub id_token: Option<String>,
    pub granted_scopes: Vec<String>,
    pub issued_client_id: Option<String>,
}

impl SiwcTokenResponse {
    /// True when the granted scopes allow ChatGPT plan usage.
    pub fn has_plan_scope(&self) -> bool {
        self.granted_scopes
            .iter()
            .any(|scope| scope == SIWC_PLAN_SCOPE)
    }
}

/// Exchange an authorization code for tokens.
///
/// The `client_id` must be the ISSUED client id (for a registration, the one
/// the callback returned). No client secret is sent.
pub fn exchange_code(
    http: &dyn OAuthHttp,
    issued_client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<SiwcTokenResponse, OAuthError> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", issued_client_id),
        ("code", code),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect_uri),
        ("resource", SIWC_RESOURCE),
    ];
    let response = http.post_form(SIWC_TOKEN_URL, &form, Duration::from_secs(20))?;
    parse_token_response(&response)
}

/// Refresh the stored tokens with the issued client id.
pub fn refresh(
    http: &dyn OAuthHttp,
    issued_client_id: &str,
    refresh_token: &Secret,
) -> Result<SiwcTokenResponse, OAuthError> {
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", issued_client_id),
        ("refresh_token", refresh_token.expose()),
        ("resource", SIWC_RESOURCE),
    ];
    let response = http.post_form(SIWC_TOKEN_URL, &form, Duration::from_secs(20))?;
    parse_token_response(&response)
}

/// Parse a token-endpoint response into tokens plus the granted scopes.
pub fn parse_token_response(
    response: &super::auth::HttpResponse,
) -> Result<SiwcTokenResponse, OAuthError> {
    let payload: Value = serde_json::from_slice(&response.body).map_err(|_| {
        OAuthError::with_code(
            "The ChatGPT token response was not JSON.",
            "invalid_token_response",
        )
    })?;
    if response.status != 200 {
        let code = payload
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| "token_endpoint_error".to_owned());
        return Err(OAuthError::with_code(
            format!("ChatGPT token exchange returned HTTP {}.", response.status),
            &code,
        ));
    }
    let tokens = super::auth::parse_token_response_payload(&payload)?;
    let granted_scopes = payload
        .get("scope")
        .and_then(Value::as_str)
        .map(|scope| {
            scope
                .split(|c: char| c.is_ascii_whitespace() || c == ',')
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let id_token = payload
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let issued_client_id = payload
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok(SiwcTokenResponse {
        tokens,
        id_token,
        granted_scopes,
        issued_client_id,
    })
}

/// One model in the plan catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiwcModel {
    pub slug: String,
    pub display_name: Option<String>,
}

/// Fetch the plan model catalog with the account's access token.
///
/// Only models the account may list are returned, in the server's order.
pub fn plan_models(http: &dyn OAuthHttp, access_token: &str) -> Result<Vec<SiwcModel>, OAuthError> {
    let response = http.get(SIWC_MODELS_URL, Some(access_token), Duration::from_secs(15))?;
    if response.status != 200 {
        return Err(OAuthError::with_code(
            format!("ChatGPT model list returned HTTP {}.", response.status),
            "model_list_error",
        ));
    }
    let payload: Value = serde_json::from_slice(&response.body).map_err(|_| {
        OAuthError::with_code("The ChatGPT model list was not JSON.", "invalid_model_list")
    })?;
    let models = payload
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            OAuthError::with_code(
                "The ChatGPT model list response has no models array.",
                "invalid_model_list",
            )
        })?;
    Ok(models
        .iter()
        .filter_map(|model| {
            let slug = model.get("slug").and_then(Value::as_str)?.trim().to_owned();
            if slug.is_empty() {
                return None;
            }
            let visibility = model
                .get("visibility")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("list");
            if visibility != "list" {
                return None;
            }
            let display_name = model
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            Some(SiwcModel { slug, display_name })
        })
        .collect())
}

/// Where the stable host id lives inside the profile home.
pub fn host_id_path(home: &Path) -> PathBuf {
    home.join("siwc_host.json")
}

/// Read the stored host id, or generate and persist one.
///
/// The value is stable for the lifetime of the profile home: it is written once
/// and reused for every later sign-in.
pub fn load_or_create_host_id(home: &Path) -> Result<SiwcHostId, OAuthError> {
    let path = host_id_path(home);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
            if let Some(raw) = value.get("ext_agent_host_id").and_then(Value::as_str) {
                if let Ok(host_id) = SiwcHostId::parse(raw) {
                    return Ok(host_id);
                }
            }
        }
    }
    let host_id = SiwcHostId::generate();
    let bytes = serde_json::to_vec_pretty(&json!({
        "ext_agent_host_id": host_id.as_str(),
    }))
    .map_err(|error| OAuthError::new(format!("cannot encode the agent host id: {error}")))?;
    super::auth::atomic_write_private(&path, &bytes)
        .map_err(|error| OAuthError::new(error.message().to_owned()))?;
    Ok(host_id)
}

/// The provider id the SIWC credential is stored under.
pub fn provider_id() -> String {
    std::env::var(SIWC_PROVIDER_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| SIWC_PROVIDER_ALIASES.contains(&value.as_str()))
        .unwrap_or_else(|| SIWC_PROVIDER.to_owned())
}

/// Whether a provider id addresses the SIWC credential.
pub fn is_siwc_provider(provider: &str) -> bool {
    let trimmed = provider.trim();
    SIWC_PROVIDER_ALIASES.contains(&trimmed)
}

/// The stored SIWC registration for a provider id.
#[derive(Clone, Debug, Default)]
pub struct SiwcRegistration {
    /// The issued client id (`oaiapp_...`).
    pub issued_client_id: Option<String>,
    /// The account's email, when the identity token carried one.
    pub email: Option<String>,
    /// The validated subject of the identity token.
    pub subject: Option<String>,
    /// The retained identity token, used as `id_token_hint` on a later sign-in.
    pub id_token: Option<String>,
    /// The granted scopes of the current token set.
    pub granted_scopes: Vec<String>,
    /// The base URL the plan lane calls.
    pub base_url: Option<String>,
}

impl SiwcRegistration {
    /// Read the registration from an `auth.json` provider state.
    pub fn from_state(state: &Value) -> Self {
        let text = |name: &str| {
            state
                .get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let granted_scopes = state
            .get("granted_scopes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            issued_client_id: text("issued_client_id"),
            email: text("email"),
            subject: text("subject"),
            id_token: text("id_token"),
            granted_scopes,
            base_url: text("base_url"),
        }
    }

    /// True when the account has an issued client id to reuse.
    pub fn has_issued_client_id(&self) -> bool {
        self.issued_client_id
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }
}

/// The stored credential record for one ChatGPT account.
///
/// `None` means the account is not on the plan lane. The issued client id is
/// the marker: a credential set without one belongs to the legacy Codex device
/// flow and keeps using that lane.
pub fn read_registration(
    home: &Path,
    provider: &str,
) -> Result<Option<SiwcRegistration>, OAuthError> {
    let path = home.join("auth.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(store) = serde_json::from_str::<Value>(&text) else {
        return Ok(None);
    };
    let Some(state) = store
        .get("providers")
        .and_then(|providers| providers.get(provider))
    else {
        return Ok(None);
    };
    let registration = SiwcRegistration::from_state(state);
    if !registration.has_issued_client_id() {
        return Ok(None);
    }
    Ok(Some(registration))
}

/// The loopback listener that receives the OAuth callback.
pub struct SiwcCallbackListener {
    listener: TcpListener,
    redirect_uri: String,
}

impl SiwcCallbackListener {
    /// Bind an ephemeral loopback port and derive the redirect URI.
    pub fn bind() -> Result<Self, OAuthError> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| {
            OAuthError::new(format!(
                "cannot bind the loopback callback listener: {error}"
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| {
                OAuthError::new(format!(
                    "cannot read the loopback callback address: {error}"
                ))
            })?
            .port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}{SIWC_CALLBACK_PATH}"),
        })
    }

    /// The exact redirect URI to send with the authorization request.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wait for the browser callback and return its parsed query.
    pub fn wait(&self, timeout: Duration) -> Result<SiwcCallback, OAuthError> {
        let deadline = Instant::now() + timeout;
        self.listener.set_nonblocking(true).map_err(|error| {
            OAuthError::new(format!(
                "cannot configure the loopback callback listener: {error}"
            ))
        })?;
        loop {
            if Instant::now() >= deadline {
                return Err(OAuthError::with_code(
                    "The ChatGPT sign-in timed out before the browser returned.",
                    "signin_timeout",
                ));
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buffer = [0_u8; 8192];
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let target = request.split_whitespace().nth(1).unwrap_or("");
                    let query = target.split_once('?').map(|(_, query)| query).unwrap_or("");
                    let callback = parse_callback(query);
                    let body = if callback.error.is_some() {
                        "ChatGPT sign-in was not completed. You can close this tab."
                    } else {
                        "Hermex is signed in to ChatGPT. You can close this tab."
                    };
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    );
                    let _ = stream.flush();
                    if callback.code.is_some() || callback.error.is_some() {
                        return Ok(callback);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    return Err(OAuthError::new(format!(
                        "the loopback callback listener failed: {error}"
                    )))
                }
            }
        }
    }
}

/// Start one authorization attempt against the account's registration.
///
/// A first-time registration uses `dynamic_agent_client` and sends the agent
/// name hint; a returning sign-in reuses the account's issued client id.
pub fn start_authorization(
    registration: &SiwcRegistration,
    host_id: &SiwcHostId,
    redirect_uri: &str,
) -> SiwcAuthorization {
    let is_registration = !registration.has_issued_client_id();
    let client_id = registration
        .issued_client_id
        .clone()
        .unwrap_or_else(|| SIWC_DYNAMIC_CLIENT_ID.to_owned());
    let state = random_value();
    let nonce = random_value();
    let pkce = Pkce::generate();
    let authorize_url = build_authorize_url(
        &client_id,
        host_id,
        redirect_uri,
        &state,
        &nonce,
        &pkce,
        is_registration,
    );
    SiwcAuthorization {
        authorize_url,
        redirect_uri: redirect_uri.to_owned(),
        state,
        nonce,
        pkce,
        client_id,
        is_registration,
    }
}

/// Finish a sign-in: validate the callback, exchange the code and store the
/// credentials.
///
/// The callback is rejected before the exchange when it carries an OAuth error
/// (a declined consent is never exchanged), when its state does not match the
/// attempt, or when a first-time registration did not return an issued client id.
pub fn complete_sign_in(
    home: &crate::home::ProfileHome,
    provider: &str,
    registration: &SiwcRegistration,
    authorization: &SiwcAuthorization,
    callback: &SiwcCallback,
) -> Result<SiwcTokenResponse, OAuthError> {
    if let Some(error) = callback.error.as_deref() {
        let description = callback
            .error_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("");
        if error == "access_denied" {
            return Err(OAuthError::with_code(
                "ChatGPT sign-in was declined in the browser. Nothing was saved.",
                "access_denied",
            ));
        }
        return Err(OAuthError::with_code(
            format!("ChatGPT sign-in failed ({error}). {description}"),
            error,
        ));
    }
    // The state binds the callback to this attempt.
    if callback.state.as_deref() != Some(authorization.state.as_str()) {
        return Err(OAuthError::with_code(
            "The ChatGPT sign-in callback did not match this sign-in attempt.",
            "state_mismatch",
        ));
    }
    let Some(code) = callback
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(OAuthError::with_code(
            "The ChatGPT sign-in callback carried no authorization code.",
            "missing_authorization_code",
        ));
    };
    // A first-time registration must deliver the issued client id; without it the
    // registration is incomplete and the exchange must not happen.
    let issued_client_id = match callback
        .issued_client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => value.to_owned(),
        None if authorization.is_registration => {
            return Err(OAuthError::with_code(
                "The ChatGPT registration did not return an issued client id, so the sign-in is incomplete. Try signing in again.",
                "incomplete_registration",
            ))
        }
        None => registration
            .issued_client_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                OAuthError::with_code(
                    "No issued ChatGPT client id is stored for this account. Sign in again with ChatGPT.",
                    "missing_issued_client_id",
                )
            })?,
    };
    if let Some(saved) = registration.issued_client_id.as_deref() {
        if !saved.trim().is_empty() && saved.trim() != issued_client_id {
            return Err(OAuthError::with_code(
                "The ChatGPT sign-in returned a different client id than the one stored for this account. Sign in again to select the right account.",
                "client_id_mismatch",
            ));
        }
    }
    let http = HttpOAuthTransport;
    let response = exchange_code(
        &http,
        &issued_client_id,
        code,
        authorization.pkce.verifier(),
        &authorization.redirect_uri,
    )?;
    if !response.has_plan_scope() {
        return Err(OAuthError::with_code(
            SIWC_PLAN_SCOPE_REFUSAL,
            "plan_scope_not_granted",
        ));
    }
    let stored = SiwcRegistration {
        issued_client_id: Some(issued_client_id),
        email: response
            .id_token
            .as_deref()
            .and_then(identity_email)
            .or_else(|| registration.email.clone()),
        subject: response
            .id_token
            .as_deref()
            .and_then(identity_subject)
            .or_else(|| registration.subject.clone()),
        id_token: response
            .id_token
            .clone()
            .or_else(|| registration.id_token.clone()),
        granted_scopes: response.granted_scopes.clone(),
        base_url: Some(SIWC_RESOURCE.to_owned()),
    };
    super::runtime::siwc_save_login(home, provider, &response.tokens, &stored)
        .map_err(|error| OAuthError::new(error.to_string()))?;
    let _ = super::runtime::mark_provider_active_if_unset(home, provider);
    super::runtime::select_siwc_default_model(home, response.tokens.access_token().expose());
    Ok(response)
}

/// The email claim of an identity token, when it carries one.
pub fn identity_email(id_token: &str) -> Option<String> {
    identity_claim(id_token, "email")
}

/// The subject claim of an identity token.
pub fn identity_subject(id_token: &str) -> Option<String> {
    identity_claim(id_token, "sub")
}

/// One claim of an identity token. The token's signature is not verified here,
/// so the value is only ever used as display metadata.
fn identity_claim(id_token: &str, claim: &str) -> Option<String> {
    use base64::Engine as _;
    let payload = id_token.trim().split('.').nth(1)?;
    let payload = payload.trim_end_matches('=');
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get(claim)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// A fresh random `state`/`nonce` value.
pub fn random_value() -> String {
    use rand::RngCore;
    let mut bytes = [0_u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
