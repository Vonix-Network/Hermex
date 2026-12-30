//! MiniMax OAuth user-code flow (mirrors `hermes_cli/auth_minimax.py`).
//!
//! Hermex does not bundle the upstream public MiniMax CLI client ID. The operator supplies
//! their own provider-issued client ID through `HERMEX_MINIMAX_OAUTH_CLIENT_ID`, the profile
//! `.env`, or `--client-id`; missing client IDs fail before any network request.

use super::auth::{
    now_epoch, oauth_client_id_from_env, Environment, OAuthError, OAuthHttp, OAuthTokens, Pkce,
};
use serde_json::Value;
use std::time::Duration;

pub const MINIMAX_OAUTH_CLIENT_ID_ENV: &str = "HERMEX_MINIMAX_OAUTH_CLIENT_ID";
pub const MINIMAX_OAUTH_SCOPE: &str = "group_id profile model.completion";
pub const MINIMAX_OAUTH_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:user_code";
pub const MINIMAX_OAUTH_GLOBAL_BASE: &str = "https://api.minimax.io";
pub const MINIMAX_OAUTH_GLOBAL_INFERENCE: &str = "https://api.minimax.io/anthropic";
pub const MINIMAX_OAUTH_CN_BASE: &str = "https://api.minimaxi.com";
pub const MINIMAX_OAUTH_CN_INFERENCE: &str = "https://api.minimaxi.com/anthropic";
pub const MINIMAX_OAUTH_REFRESH_SKEW_SECONDS: i64 = 60;

const PORTAL_URL_ENV: &str = "HERMEX_MINIMAX_OAUTH_PORTAL_URL";
const INFERENCE_URL_ENV: &str = "HERMEX_MINIMAX_OAUTH_INFERENCE_URL";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiniMaxOAuthConfig {
    pub portal_base_url: String,
    pub inference_base_url: String,
    pub client_id: String,
    pub scope: String,
    pub request_timeout: Duration,
}

impl MiniMaxOAuthConfig {
    pub fn global(client_id: impl Into<String>) -> Self {
        Self {
            portal_base_url: MINIMAX_OAUTH_GLOBAL_BASE.to_owned(),
            inference_base_url: MINIMAX_OAUTH_GLOBAL_INFERENCE.to_owned(),
            client_id: client_id.into(),
            scope: MINIMAX_OAUTH_SCOPE.to_owned(),
            request_timeout: Duration::from_secs(15),
        }
    }

    pub fn from_env(client_id: Option<&str>, env: &dyn Environment) -> Result<Self, OAuthError> {
        let client_id = client_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| oauth_client_id_from_env(env, MINIMAX_OAUTH_CLIENT_ID_ENV))
            .ok_or_else(|| {
                OAuthError::with_code(
                    format!(
                        "MiniMax OAuth requires your own MiniMax-issued OAuth client ID. Set {MINIMAX_OAUTH_CLIENT_ID_ENV} in the profile .env or process environment and restart Hermex (or pass --client-id), or use MINIMAX_API_KEY instead."
                    ),
                    "oauth_client_not_configured",
                )
            })?;
        let portal = env
            .get(PORTAL_URL_ENV)
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| MINIMAX_OAUTH_GLOBAL_BASE.to_owned());
        let inference = env
            .get(INFERENCE_URL_ENV)
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| MINIMAX_OAUTH_GLOBAL_INFERENCE.to_owned());
        Ok(Self {
            portal_base_url: portal,
            inference_base_url: inference,
            client_id,
            scope: MINIMAX_OAUTH_SCOPE.to_owned(),
            request_timeout: Duration::from_secs(15),
        })
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        if !scope.trim().is_empty() {
            self.scope = scope.trim().to_owned();
        }
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn token_url(&self) -> String {
        format!("{}/oauth/token", self.portal_base_url.trim_end_matches('/'))
    }

    fn code_url(&self) -> String {
        format!("{}/oauth/code", self.portal_base_url.trim_end_matches('/'))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiniMaxAuthorization {
    pub user_code: String,
    pub verification_uri: String,
    pub expired_in: i64,
    pub interval_ms: u64,
    pub state: String,
}

fn response_json(response: &super::auth::HttpResponse, context: &str) -> Result<Value, OAuthError> {
    serde_json::from_slice(&response.body).map_err(|_| {
        OAuthError::with_code(
            format!("{context} returned invalid JSON."),
            "invalid_response",
        )
    })
}

fn required_string(
    payload: &Value,
    field: &str,
    context: &str,
    code: &str,
) -> Result<String, OAuthError> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            OAuthError::with_code(
                format!("{context} response missing required field '{field}'."),
                code,
            )
        })
}

fn required_i64(payload: &Value, field: &str, context: &str) -> Result<i64, OAuthError> {
    payload
        .get(field)
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().map(|number| number as i64))
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .ok_or_else(|| {
            OAuthError::with_code(
                format!("{context} response missing required field '{field}'."),
                "authorization_incomplete",
            )
        })
}

/// `expired_in` is either a Unix-ms absolute timestamp (upstream MiniMax behavior) or a TTL in
/// seconds. Return a Unix-seconds expiry.
pub fn minimax_expiry_epoch(expired_in: i64) -> i64 {
    let now = now_epoch();
    if expired_in > now.saturating_mul(1000) / 2 {
        expired_in / 1000
    } else {
        now.saturating_add(expired_in.max(1))
    }
}

pub fn request_user_code(
    http: &dyn OAuthHttp,
    config: &MiniMaxOAuthConfig,
    pkce: &Pkce,
    state: &str,
) -> Result<MiniMaxAuthorization, OAuthError> {
    let challenge = pkce.challenge();
    let form = [
        ("response_type", "code"),
        ("client_id", config.client_id.as_str()),
        ("scope", config.scope.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("state", state),
    ];
    let response = http.post_form(&config.code_url(), &form, config.request_timeout)?;
    if response.status != 200 {
        return Err(OAuthError::with_code(
            format!(
                "MiniMax OAuth authorization failed (HTTP {}).",
                response.status
            ),
            "authorization_failed",
        ));
    }
    let payload = response_json(&response, "MiniMax OAuth authorization")?;
    let user_code = required_string(
        &payload,
        "user_code",
        "MiniMax OAuth authorization",
        "authorization_incomplete",
    )?;
    let verification_uri = required_string(
        &payload,
        "verification_uri",
        "MiniMax OAuth authorization",
        "authorization_incomplete",
    )?;
    let expired_in = required_i64(&payload, "expired_in", "MiniMax OAuth authorization")?;
    let returned_state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if returned_state != state {
        return Err(OAuthError::with_code(
            "MiniMax OAuth state mismatch (possible CSRF).",
            "state_mismatch",
        ));
    }
    let interval_ms = payload
        .get("interval")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .unwrap_or(2000);
    Ok(MiniMaxAuthorization {
        user_code,
        verification_uri,
        expired_in,
        interval_ms,
        state: state.to_owned(),
    })
}

pub fn poll_token(
    http: &dyn OAuthHttp,
    config: &MiniMaxOAuthConfig,
    user_code: &str,
    code_verifier: &str,
    expired_in: i64,
    interval_ms: u64,
) -> Result<OAuthTokens, OAuthError> {
    let deadline = minimax_expiry_epoch(expired_in);
    let interval = Duration::from_millis(interval_ms.max(2000));
    let url = config.token_url();
    loop {
        if now_epoch() >= deadline {
            return Err(OAuthError::with_code(
                "MiniMax OAuth timed out before authorization completed.",
                "timeout",
            ));
        }
        let form = [
            ("grant_type", MINIMAX_OAUTH_GRANT_TYPE),
            ("client_id", config.client_id.as_str()),
            ("user_code", user_code),
            ("code_verifier", code_verifier),
        ];
        let response = http.post_form(&url, &form, config.request_timeout)?;
        if response.status != 200 {
            return Err(OAuthError::with_code(
                format!("MiniMax OAuth error (HTTP {}).", response.status),
                "token_exchange_failed",
            ));
        }
        let payload = response_json(&response, "MiniMax OAuth token exchange")?;
        match payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "success" => {
                let access = required_string(
                    &payload,
                    "access_token",
                    "MiniMax OAuth token exchange",
                    "token_incomplete",
                )?;
                let refresh = required_string(
                    &payload,
                    "refresh_token",
                    "MiniMax OAuth token exchange",
                    "token_incomplete",
                )?;
                let expires_in =
                    required_i64(&payload, "expired_in", "MiniMax OAuth token exchange")?;
                let token_type = payload
                    .get("token_type")
                    .and_then(Value::as_str)
                    .unwrap_or("Bearer");
                return Ok(OAuthTokens::new(
                    access,
                    Some(refresh),
                    Some(minimax_expiry_epoch(expires_in)),
                )
                .with_token_type(token_type)
                .with_scope(Some(config.scope.clone())));
            }
            "error" => {
                return Err(OAuthError::with_code(
                    "MiniMax OAuth reported an error. Please try again later.",
                    "authorization_denied",
                ));
            }
            _ => {
                std::thread::sleep(interval);
            }
        }
    }
}

pub fn refresh_tokens(
    http: &dyn OAuthHttp,
    config: &MiniMaxOAuthConfig,
    refresh_token: &str,
) -> Result<OAuthTokens, OAuthError> {
    if refresh_token.trim().is_empty() {
        return Err(OAuthError::with_code(
            "MiniMax OAuth state has no refresh_token; please re-login.",
            "no_refresh_token",
        ));
    }
    let url = config.token_url();
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", config.client_id.as_str()),
        ("refresh_token", refresh_token),
    ];
    let response = http.post_form(&url, &form, config.request_timeout)?;
    if response.status != 200 {
        return Err(OAuthError::with_code(
            format!("MiniMax OAuth refresh failed (HTTP {}).", response.status),
            "refresh_failed",
        ));
    }
    let payload = response_json(&response, "MiniMax OAuth refresh")?;
    if payload.get("status").and_then(Value::as_str) != Some("success") {
        return Err(OAuthError::with_code(
            "MiniMax OAuth refresh did not return success.",
            "refresh_failed",
        ));
    }
    let access = required_string(
        &payload,
        "access_token",
        "MiniMax OAuth refresh",
        "token_incomplete",
    )?;
    let refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(refresh_token)
        .to_owned();
    let expires_in = required_i64(&payload, "expired_in", "MiniMax OAuth refresh")?;
    let token_type = payload
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("Bearer");
    Ok(OAuthTokens::new(
        access,
        Some(refresh),
        Some(minimax_expiry_epoch(expires_in)),
    )
    .with_token_type(token_type)
    .with_scope(Some(config.scope.clone())))
}

/// Small state generator for the OAuth CSRF token (URL-safe, no padding).
pub fn random_state() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Remaining seconds until an authorization expires, for UI poll metadata.
pub fn expires_in_seconds(expired_in: i64) -> u64 {
    (minimax_expiry_epoch(expired_in) - now_epoch()).max(0) as u64
}

/// Poll interval in seconds (minimum 2s, matching upstream's visible cadence).
pub fn poll_interval_seconds(interval_ms: u64) -> u64 {
    (interval_ms / 1000).max(2)
}
