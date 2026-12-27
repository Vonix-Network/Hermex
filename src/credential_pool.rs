//! Credential pool: pooled credentials, selection, cooldowns, persistence and seeding.
//!
//! Mirrors upstream `agent/credential_pool/*`, `credential_pool_selection.py`,
//! `credential_pool_admin.py`, `credential_pool_errors.py`,
//! `credential_pool_model_cooldowns.py`, and `credential_persistence.py`.

use crate::error::AppError;
use crate::home::ProfileHome;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const STATUS_OK: &str = "ok";
pub const STATUS_EXHAUSTED: &str = "exhausted";
pub const STATUS_DEAD: &str = "dead";

pub const AUTH_TYPE_API_KEY: &str = "api_key";
pub const AUTH_TYPE_OAUTH: &str = "oauth";

pub const SOURCE_MANUAL: &str = "manual";
pub const SOURCE_MANUAL_DEVICE_CODE: &str = "manual:device_code";

pub const STRATEGY_FILL_FIRST: &str = "fill_first";
pub const STRATEGY_ROUND_ROBIN: &str = "round_robin";
pub const STRATEGY_RANDOM: &str = "random";
pub const STRATEGY_LEAST_USED: &str = "least_used";
pub const SUPPORTED_POOL_STRATEGIES: &[&str] = &[
    STRATEGY_FILL_FIRST,
    STRATEGY_ROUND_ROBIN,
    STRATEGY_RANDOM,
    STRATEGY_LEAST_USED,
];

pub const CREDENTIAL_PERSIST_FAILED_REASON: &str = "credential_persist_failed";
pub const DEAD_MANUAL_PRUNE_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;
pub const EXHAUSTED_TTL_401_SECONDS: i64 = 5 * 60;
pub const EXHAUSTED_TTL_429_SECONDS: i64 = 60 * 60;
pub const EXHAUSTED_TTL_DEFAULT_SECONDS: i64 = 60 * 60;
pub const EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS: i64 = 60;
pub const NO_AVAILABLE_ENTRIES_LOG_THROTTLE_SECONDS: f64 = 60.0;
pub const CUSTOM_POOL_PREFIX: &str = "custom:";
pub const DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL: usize = 1;

pub const FAILURE_REASON_BILLING: &str = "billing";
pub const FAILURE_REASON_BILLING_UNVERIFIED: &str = "billing_unverified";
pub const FAILURE_REASON_USAGE_WINDOW: &str = "usage_window";

pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

pub const COOLDOWN_KIND_WINDOW: &str = "window";
pub const COOLDOWN_KIND_QUOTA: &str = "quota";
pub const COOLDOWN_KIND_TRANSIENT: &str = "transient";
pub const COOLDOWN_KIND_ENTITLEMENT: &str = "entitlement";
pub const TRANSIENT_BACKOFF_SECONDS: [i64; 3] = [30, 120, 300];
pub const TRANSIENT_STREAK_RESET_SECONDS: f64 = 15.0 * 60.0;

pub const MODEL_ENTITLEMENT_BENCH_SECONDS: f64 = 365.0 * 24.0 * 60.0 * 60.0;
pub const MODEL_WINDOW_COOLDOWN_CAP_SECONDS: f64 = 8.0 * 24.0 * 60.0 * 60.0;
pub const MODEL_USAGE_WINDOW_CAP_SECONDS: f64 = 32.0 * 24.0 * 60.0 * 60.0;

const TERMINAL_AUTH_REASONS: &[&str] = &[
    "token_invalidated",
    "token_revoked",
    "invalid_token",
    "invalid_grant",
    "unauthorized_client",
    "refresh_token_reused",
];

const PERSISTABLE_PROVIDER_SOURCES: &[(&str, &str)] = &[
    ("anthropic", "hermes_pkce"),
    ("minimax-oauth", "oauth"),
    ("openai-codex", "device_code"),
    ("xai-oauth", "device_code"),
];

const SAFE_SECRETISH_METADATA_KEYS: &[&str] = &[
    "secret_fingerprint",
    "secret_source",
    "token_type",
    "scope",
    "client_id",
    "agent_key_id",
    "agent_key_expires_at",
    "agent_key_expires_in",
    "agent_key_reused",
    "agent_key_obtained_at",
    "expires_at",
    "expires_at_ms",
    "expires_in",
    "last_refresh",
    "last_status",
    "last_status_at",
    "last_error_code",
    "last_error_reason",
    "last_error_message",
    "last_error_reset_at",
];

const SECRET_VALUE_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "agent_key",
    "api_key",
    "apikey",
    "api_token",
    "auth_token",
    "authorization",
    "bearer_token",
    "client_secret",
    "credential",
    "credentials",
    "id_token",
    "oauth_token",
    "private_key",
    "secret_key",
    "session_token",
    "password",
    "secret",
    "token",
    "tokens",
];

const SECRET_VALUE_SUFFIXES: &[&str] = &[
    "_api_key",
    "_api_token",
    "_access_token",
    "_auth_token",
    "_refresh_token",
    "_bearer_token",
    "_client_secret",
    "_id_token",
    "_oauth_token",
    "_private_key",
    "_session_token",
    "_secret_key",
    "_password",
    "_secret",
    "_token",
    "_key",
];

const POOL_STATUS_FIELDS: &[&str] = &[
    "last_status",
    "last_status_at",
    "last_error_code",
    "last_error_reason",
    "last_error_message",
    "last_error_reset_at",
];
const POOL_STATUS_EXTRA_FIELDS: &[&str] = &[
    "failure_reason",
    "cooldown_kind",
    "transient_strikes",
    "transient_at",
];

/// Current UNIX epoch seconds.
pub fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Parse an absolute timestamp: numeric epoch seconds or ISO-8601.
pub fn parse_absolute_timestamp(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()).map(|v| {
            // Millisecond epochs from some providers.
            if v > 1_000_000_000_000.0 {
                v / 1000.0
            } else {
                v
            }
        }),
        Value::String(text) => {
            let t = text.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(epoch) = t.parse::<f64>() {
                return Some(if epoch > 1_000_000_000_000.0 {
                    epoch / 1000.0
                } else {
                    epoch
                });
            }
            chrono::DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|dt| dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9)
                .or_else(|| {
                    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f")
                        .ok()
                        .map(|dt| dt.and_utc().timestamp() as f64)
                })
        }
        _ => None,
    }
}

fn normalize_key(key: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = key.trim().chars().collect();
    for (idx, ch) in chars.iter().enumerate() {
        if idx > 0
            && (chars[idx - 1].is_ascii_lowercase() || chars[idx - 1].is_ascii_digit())
            && ch.is_ascii_uppercase()
        {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out.replace('-', "_").replace('.', "_")
}

fn is_secret_payload_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    if normalized.is_empty() || SAFE_SECRETISH_METADATA_KEYS.contains(&normalized.as_str()) {
        return false;
    }
    if SECRET_VALUE_KEYS.contains(&normalized.as_str()) {
        return true;
    }
    SECRET_VALUE_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}

/// Non-reversible `sha256:<16 hex>` fingerprint of one secret value.
pub fn fingerprint_secret_value(value: Option<&Value>) -> Option<String> {
    let text = match value? {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.is_empty() {
        return None;
    }
    let digest = Sha256::digest(text.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("sha256:{}", &hex[..16]))
}

/// Return true when *source* points at a borrowed/reference-only secret.
pub fn is_borrowed_credential_source(source: &str, provider_id: Option<&str>) -> bool {
    let source = source.trim().to_ascii_lowercase();
    if source.is_empty() || source == SOURCE_MANUAL || source.starts_with("manual:") {
        return false;
    }
    let provider = provider_id.unwrap_or("").trim().to_ascii_lowercase();
    !PERSISTABLE_PROVIDER_SOURCES.contains(&(provider.as_str(), source.as_str()))
}

fn credential_secret_fingerprint(payload: &Map<String, Value>) -> Option<String> {
    let preferred = [
        "agent_key",
        "access_token",
        "refresh_token",
        "api_key",
        "token",
        "secret",
    ];
    for key in preferred {
        if let Some(fp) = payload
            .get(key)
            .and_then(|v| fingerprint_secret_value(Some(v)))
        {
            return Some(fp);
        }
    }
    for (key, value) in payload {
        if is_secret_payload_key(key) {
            if let Some(fp) = fingerprint_secret_value(Some(value)) {
                return Some(fp);
            }
        }
    }
    payload
        .get("secret_fingerprint")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("sha256:"))
        .map(str::to_string)
}

/// Strip raw secrets from borrowed pool rows before they reach `auth.json`.
pub fn sanitize_borrowed_credential_payload(
    payload: &Map<String, Value>,
    provider_id: Option<&str>,
) -> Map<String, Value> {
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    if !is_borrowed_credential_source(source, provider_id) {
        return payload.clone();
    }
    let fingerprint = credential_secret_fingerprint(payload);
    let mut sanitized: Map<String, Value> = payload
        .iter()
        .filter(|(k, _)| !is_secret_payload_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(fp) = fingerprint {
        sanitized.insert("secret_fingerprint".into(), Value::String(fp));
    }
    sanitized
}

fn decode_jwt_claims(token: &str) -> Option<Map<String, Value>> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.as_object().cloned()
}

/// `(chatgpt_account_id, principal)` of a Codex access token.
pub fn codex_principal_identity(access_token: &str) -> Option<(String, String)> {
    let claims = decode_jwt_claims(access_token)?;
    let auth = claims
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)?;
    let account = auth
        .get("chatgpt_account_id")
        .and_then(Value::as_str)?
        .trim();
    let user = auth
        .get("chatgpt_user_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let subject = if !user.is_empty() {
        user
    } else {
        claims.get("sub").and_then(Value::as_str)?.trim()
    };
    if account.is_empty() || subject.is_empty() {
        return None;
    }
    Some((account.to_string(), subject.to_string()))
}

/// Human label from JWT claims (`email`, `preferred_username`, `upn`) or fallback.
pub fn label_from_token(token: &str, fallback: &str) -> String {
    if let Some(claims) = decode_jwt_claims(token) {
        for key in ["email", "preferred_username", "upn"] {
            if let Some(value) = claims.get(key).and_then(Value::as_str) {
                if !value.trim().is_empty() {
                    return value.trim().to_string();
                }
            }
        }
    }
    fallback.to_string()
}

pub fn normalize_pool_auth_type(
    provider: &str,
    token: Option<&str>,
    auth_type: Option<&str>,
) -> String {
    if provider == "anthropic" && token.is_some_and(|t| t.starts_with("sk-ant-oat")) {
        return AUTH_TYPE_OAUTH.to_string();
    }
    auth_type
        .filter(|s| !s.is_empty())
        .unwrap_or(AUTH_TYPE_API_KEY)
        .to_string()
}

pub fn is_manual_source(source: &str) -> bool {
    let normalized = source.trim().to_ascii_lowercase();
    normalized == SOURCE_MANUAL || normalized.starts_with("manual:")
}

#[derive(Clone, Debug, PartialEq)]
pub struct PooledCredential {
    pub provider: String,
    pub id: String,
    pub label: String,
    pub auth_type: String,
    pub priority: i64,
    pub source: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub last_status: Option<String>,
    pub last_status_at: Option<f64>,
    pub last_error_code: Option<i64>,
    pub last_error_reason: Option<String>,
    pub last_error_message: Option<String>,
    pub last_error_reset_at: Option<f64>,
    pub status_cleared_at: Option<f64>,
    pub base_url: Option<String>,
    pub expires_at: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub last_refresh: Option<String>,
    pub inference_base_url: Option<String>,
    pub agent_key: Option<String>,
    pub agent_key_expires_at: Option<String>,
    pub request_count: u64,
    pub model_cooldowns: Option<BTreeMap<String, f64>>,
    pub model_cooldown_kinds: Option<BTreeMap<String, String>>,
    pub extra: BTreeMap<String, Value>,
}

impl Default for PooledCredential {
    fn default() -> Self {
        Self {
            provider: String::new(),
            id: String::new(),
            label: String::new(),
            auth_type: AUTH_TYPE_API_KEY.into(),
            priority: 0,
            source: SOURCE_MANUAL.into(),
            access_token: String::new(),
            refresh_token: None,
            last_status: None,
            last_status_at: None,
            last_error_code: None,
            last_error_reason: None,
            last_error_message: None,
            last_error_reset_at: None,
            status_cleared_at: None,
            base_url: None,
            expires_at: None,
            expires_at_ms: None,
            last_refresh: None,
            inference_base_url: None,
            agent_key: None,
            agent_key_expires_at: None,
            request_count: 0,
            model_cooldowns: None,
            model_cooldown_kinds: None,
            extra: BTreeMap::new(),
        }
    }
}

fn str_field(payload: &Map<String, Value>, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}
fn i64_field(payload: &Map<String, Value>, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}
fn f64_field(payload: &Map<String, Value>, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}
fn map_f64(payload: &Map<String, Value>, key: &str) -> Option<BTreeMap<String, f64>> {
    let obj = payload.get(key)?.as_object()?;
    let map: BTreeMap<String, f64> = obj
        .iter()
        .filter_map(|(k, v)| v.as_f64().map(|n| (k.clone(), n)))
        .collect();
    (!map.is_empty()).then_some(map)
}
fn map_str(payload: &Map<String, Value>, key: &str) -> Option<BTreeMap<String, String>> {
    let obj = payload.get(key)?.as_object()?;
    let map: BTreeMap<String, String> = obj
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    (!map.is_empty()).then_some(map)
}

const KNOWN_FIELDS: &[&str] = &[
    "id",
    "label",
    "auth_type",
    "priority",
    "source",
    "access_token",
    "refresh_token",
    "last_status",
    "last_status_at",
    "last_error_code",
    "last_error_reason",
    "last_error_message",
    "last_error_reset_at",
    "status_cleared_at",
    "base_url",
    "expires_at",
    "expires_at_ms",
    "last_refresh",
    "inference_base_url",
    "agent_key",
    "agent_key_expires_at",
    "request_count",
    "model_cooldowns",
    "model_cooldown_kinds",
    "extra",
];

impl PooledCredential {
    pub fn new(
        provider: impl Into<String>,
        id: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Self {
        let provider = provider.into();
        let access_token = access_token.into();
        Self {
            provider: provider.clone(),
            id: id.into(),
            label: String::new(),
            auth_type: normalize_pool_auth_type(&provider, Some(&access_token), None),
            priority: 0,
            source: SOURCE_MANUAL.into(),
            access_token,
            ..Self::default()
        }
    }

    pub fn from_dict(provider: &str, payload: &Map<String, Value>) -> Self {
        let access_token = str_field(payload, "access_token").unwrap_or_default();
        let mut extra = BTreeMap::new();
        if let Some(nested) = payload.get("extra").and_then(Value::as_object) {
            for (k, v) in nested {
                if !v.is_null() {
                    extra.insert(k.clone(), v.clone());
                }
            }
        }
        for (k, v) in payload {
            if k == "provider" || KNOWN_FIELDS.contains(&k.as_str()) || v.is_null() {
                continue;
            }
            extra.insert(k.clone(), v.clone());
        }
        let last_status_at = payload
            .get("last_status_at")
            .and_then(|value| parse_absolute_timestamp(Some(value)));
        let last_error_reset_at = payload
            .get("last_error_reset_at")
            .and_then(|value| parse_absolute_timestamp(Some(value)));
        let status_cleared_at = payload
            .get("status_cleared_at")
            .and_then(|value| parse_absolute_timestamp(Some(value)));
        let mut credential = Self {
            provider: provider.to_string(),
            id: str_field(payload, "id").unwrap_or_else(random_id),
            label: str_field(payload, "label").unwrap_or_else(|| {
                str_field(payload, "source").unwrap_or_else(|| provider.to_string())
            }),
            auth_type: normalize_pool_auth_type(
                provider,
                Some(&access_token),
                str_field(payload, "auth_type").as_deref(),
            ),
            priority: i64_field(payload, "priority").unwrap_or(0),
            source: str_field(payload, "source").unwrap_or_else(|| SOURCE_MANUAL.to_string()),
            access_token,
            refresh_token: str_field(payload, "refresh_token"),
            last_status: str_field(payload, "last_status"),
            last_status_at,
            last_error_code: i64_field(payload, "last_error_code"),
            last_error_reason: str_field(payload, "last_error_reason"),
            last_error_message: str_field(payload, "last_error_message"),
            last_error_reset_at,
            status_cleared_at,
            base_url: str_field(payload, "base_url"),
            expires_at: str_field(payload, "expires_at"),
            expires_at_ms: i64_field(payload, "expires_at_ms"),
            last_refresh: str_field(payload, "last_refresh"),
            inference_base_url: str_field(payload, "inference_base_url"),
            agent_key: str_field(payload, "agent_key"),
            agent_key_expires_at: str_field(payload, "agent_key_expires_at"),
            request_count: payload
                .get("request_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            model_cooldowns: map_f64(payload, "model_cooldowns"),
            model_cooldown_kinds: map_str(payload, "model_cooldown_kinds"),
            extra,
        };
        credential.normalize_auth_type();
        credential
    }

    fn normalize_auth_type(&mut self) {
        self.auth_type = normalize_pool_auth_type(
            &self.provider,
            Some(&self.access_token),
            Some(&self.auth_type),
        );
    }

    pub fn to_dict(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("id".into(), Value::String(self.id.clone()));
        out.insert("label".into(), Value::String(self.label.clone()));
        out.insert("auth_type".into(), Value::String(self.auth_type.clone()));
        out.insert("priority".into(), json!(self.priority));
        out.insert("source".into(), Value::String(self.source.clone()));
        out.insert(
            "access_token".into(),
            Value::String(self.access_token.clone()),
        );
        if let Some(v) = &self.refresh_token {
            out.insert("refresh_token".into(), Value::String(v.clone()));
        }
        for (key, value) in [
            ("last_status", self.last_status.clone().map(Value::String)),
            (
                "last_error_reason",
                self.last_error_reason.clone().map(Value::String),
            ),
            (
                "last_error_message",
                self.last_error_message.clone().map(Value::String),
            ),
            ("base_url", self.base_url.clone().map(Value::String)),
            ("expires_at", self.expires_at.clone().map(Value::String)),
            ("last_refresh", self.last_refresh.clone().map(Value::String)),
            (
                "inference_base_url",
                self.inference_base_url.clone().map(Value::String),
            ),
            ("agent_key", self.agent_key.clone().map(Value::String)),
            (
                "agent_key_expires_at",
                self.agent_key_expires_at.clone().map(Value::String),
            ),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), v);
            }
        }
        for (key, value) in [
            ("last_status_at", self.last_status_at),
            ("last_error_reset_at", self.last_error_reset_at),
            ("status_cleared_at", self.status_cleared_at),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(v) = self.last_error_code {
            out.insert("last_error_code".into(), json!(v));
        }
        if let Some(v) = self.expires_at_ms {
            out.insert("expires_at_ms".into(), json!(v));
        }
        if self.request_count != 0 {
            out.insert("request_count".into(), json!(self.request_count));
        }
        if let Some(cooldowns) = &self.model_cooldowns {
            out.insert("model_cooldowns".into(), json!(cooldowns));
        }
        if let Some(kinds) = &self.model_cooldown_kinds {
            out.insert("model_cooldown_kinds".into(), json!(kinds));
        }
        for (k, v) in &self.extra {
            if !v.is_null() {
                out.insert(k.clone(), v.clone());
            }
        }
        sanitize_borrowed_credential_payload(&out, Some(&self.provider))
    }

    pub fn extra_str(&self, key: &str) -> Option<&str> {
        self.extra.get(key).and_then(Value::as_str)
    }

    pub fn failure_reason(&self) -> Option<&str> {
        self.extra_str("failure_reason")
    }

    pub fn cooldown_kind(&self) -> Option<&str> {
        self.extra_str("cooldown_kind")
    }

    pub fn transient_strikes(&self) -> Option<i64> {
        self.extra.get("transient_strikes").and_then(Value::as_i64)
    }

    pub fn runtime_api_key(&self) -> String {
        self.access_token.clone()
    }

    pub fn runtime_base_url(&self) -> Option<String> {
        if self.provider == "openai-codex" {
            if let Ok(override_url) = std::env::var("HERMES_CODEX_BASE_URL") {
                let trimmed = override_url.trim().trim_end_matches('/');
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        self.base_url.clone()
    }
}

pub fn random_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ (seq.wrapping_mul(0x9e3779b97f4a7c15));
    format!("{:06x}", mixed & 0xff_ffff)
}

pub fn next_priority(entries: &[PooledCredential]) -> i64 {
    entries.iter().map(|e| e.priority).max().unwrap_or(-1) + 1
}

/// `(kind, reset_at, extra)` for a bench.
pub fn bench_kind(
    status_code: Option<i64>,
    normalized_error: &Map<String, Value>,
    failure_reason: Option<&str>,
) -> Option<&'static str> {
    if normalized_error
        .get("account_window_open")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(COOLDOWN_KIND_TRANSIENT);
    }
    if normalized_error
        .get("reset_at")
        .is_some_and(|v| parse_absolute_timestamp(Some(v)).is_some())
    {
        return Some(COOLDOWN_KIND_WINDOW);
    }
    if failure_reason == Some(FAILURE_REASON_BILLING_UNVERIFIED) {
        return None;
    }
    if status_code == Some(402)
        || matches!(
            failure_reason,
            Some(FAILURE_REASON_BILLING | FAILURE_REASON_USAGE_WINDOW)
        )
    {
        return Some(COOLDOWN_KIND_QUOTA);
    }
    let throttle_reason = matches!(failure_reason, Some("rate_limit" | "overloaded"));
    if status_code != Some(429) && !throttle_reason {
        return None;
    }
    let text = format!(
        "{} {}",
        normalized_error
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
        normalized_error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .to_ascii_lowercase();
    if names_quota_exhaustion(&text) {
        Some(COOLDOWN_KIND_QUOTA)
    } else {
        Some(COOLDOWN_KIND_TRANSIENT)
    }
}

fn names_quota_exhaustion(text: &str) -> bool {
    const TOKENS: &[&str] = &[
        "quota",
        "usage limit",
        "usage_limit",
        "insufficient_quota",
        "key limit exceeded",
        "billing hard limit",
        "spending limit",
        "credit balance",
        "out of credits",
        "allowance",
        "monthly limit",
        "plan limit",
    ];
    let lower = text.to_ascii_lowercase();
    TOKENS.iter().any(|token| lower.contains(token))
}

pub fn next_transient_strike(extra: &BTreeMap<String, Value>, now: f64) -> i64 {
    let last_at = extra.get("transient_at").and_then(Value::as_f64);
    let strikes = extra.get("transient_strikes").and_then(Value::as_i64);
    match (last_at, strikes) {
        (Some(last), Some(strikes)) if now - last <= TRANSIENT_STREAK_RESET_SECONDS => strikes + 1,
        _ => 1,
    }
}

pub fn transient_bench_seconds(strikes: Option<i64>) -> i64 {
    let step = strikes.filter(|n| *n > 0).unwrap_or(1) as usize;
    TRANSIENT_BACKOFF_SECONDS[step.min(TRANSIENT_BACKOFF_SECONDS.len()) - 1]
}

/// `(kind, reset_at, extra)` for a bench.
pub fn bench_fields(
    row_extra: &BTreeMap<String, Value>,
    status_code: Option<i64>,
    normalized_error: &Map<String, Value>,
    failure_reason: Option<&str>,
) -> (Option<String>, Option<f64>, BTreeMap<String, Value>) {
    let now = now_seconds();
    let mut extra = row_extra.clone();
    let kind = bench_kind(status_code, normalized_error, failure_reason).map(str::to_string);
    for (key, value) in [
        ("failure_reason", failure_reason),
        ("cooldown_kind", kind.as_deref()),
    ] {
        if let Some(value) = value {
            extra.insert(key.into(), Value::String(value.into()));
        } else {
            extra.remove(key);
        }
    }
    let mut reset_at = normalized_error
        .get("reset_at")
        .and_then(|v| parse_absolute_timestamp(Some(v)));
    if kind.as_deref() == Some(COOLDOWN_KIND_TRANSIENT) {
        let strikes = next_transient_strike(row_extra, now);
        extra.insert("transient_strikes".into(), json!(strikes));
        extra.insert("transient_at".into(), json!(now));
        if reset_at.is_some_and(|r| r > now + transient_bench_seconds(Some(strikes)) as f64) {
            reset_at = None;
        }
    }
    (kind, reset_at, extra)
}

/// `(kind, reset_at, extra)` using an explicit clock for deterministic callers.
pub fn bench_fields_at(
    row_extra: &BTreeMap<String, Value>,
    status_code: Option<i64>,
    normalized_error: &Map<String, Value>,
    failure_reason: Option<&str>,
    now: f64,
) -> (Option<String>, Option<f64>, BTreeMap<String, Value>) {
    let _ = now;
    bench_fields(row_extra, status_code, normalized_error, failure_reason)
}

/// Mask a row's own secrets and common secret patterns in error text.
pub fn redact_error_text(text: &str, known_secrets: &[Option<&str>]) -> String {
    let secrets: BTreeSet<&str> = known_secrets
        .iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| s.len() >= 8)
        .collect();
    let mut ordered: Vec<&str> = secrets.into_iter().collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = text.to_string();
    for secret in ordered {
        out = out.replace(secret, "***");
    }
    redact_patterns(&out)
}

fn redact_patterns(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    for ch in text.chars() {
        if ch.is_whitespace() {
            out.push_str(&redact_token(&token));
            token.clear();
            out.push(ch);
        } else {
            token.push(ch);
        }
    }
    out.push_str(&redact_token(&token));
    out
}

fn redact_token(token: &str) -> String {
    let prefixes = [
        "sk-",
        "sk-ant-",
        "sk-or-",
        "Bearer",
        "bearer",
        "token=",
        "api_key=",
        "password=",
    ];
    if token.len() >= 12 && prefixes.iter().any(|p| token.contains(p)) {
        return "***".to_string();
    }
    if token.len() >= 32 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        return "***".to_string();
    }
    token.to_string()
}

pub fn normalize_error_context(
    error_context: Option<&Map<String, Value>>,
    known_secrets: &[Option<&str>],
) -> Map<String, Value> {
    let mut normalized = Map::new();
    let Some(context) = error_context else {
        return normalized;
    };
    for key in ["reason", "message"] {
        if let Some(value) = context.get(key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                normalized.insert(
                    key.into(),
                    Value::String(redact_error_text(trimmed, known_secrets)),
                );
            }
        }
    }
    if context.get("account_window_open").and_then(Value::as_bool) == Some(true) {
        normalized.insert("account_window_open".into(), Value::Bool(true));
    }
    let reset_raw = context
        .get("reset_at")
        .or_else(|| context.get("resets_at"))
        .or_else(|| context.get("retry_until"));
    if let Some(reset_at) = parse_absolute_timestamp(reset_raw) {
        normalized.insert("reset_at".into(), json!(reset_at));
    }
    normalized
}

pub fn model_cooldown_until(entry: &PooledCredential, model: Option<&str>) -> Option<f64> {
    let cooldowns = entry.model_cooldowns.as_ref()?;
    let now = now_seconds();
    let until = match model {
        Some(model) => cooldowns.get(model).copied(),
        None => cooldowns
            .iter()
            .filter(|(m, until)| !is_entitlement_bench(entry, m, **until, now))
            .map(|(_, until)| *until)
            .fold(None, |acc: Option<f64>, u| {
                Some(acc.map_or(u, |a| a.max(u)))
            }),
    };
    until.filter(|u| *u > now)
}

pub fn is_entitlement_bench(entry: &PooledCredential, model: &str, until: f64, now: f64) -> bool {
    if let Some(kind) = entry
        .model_cooldown_kinds
        .as_ref()
        .and_then(|k| k.get(model))
    {
        return kind == COOLDOWN_KIND_ENTITLEMENT;
    }
    until - now > MODEL_USAGE_WINDOW_CAP_SECONDS
}

/// `(failover run reason)` mapped to the pool's failure reason.
pub fn pool_failure_reason(
    reason: &str,
    error_context: Option<&Map<String, Value>>,
    billing_unverified: bool,
) -> String {
    if reason == FAILURE_REASON_BILLING
        && error_context
            .and_then(|c| c.get("usage_window"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        return FAILURE_REASON_USAGE_WINDOW.to_string();
    }
    if reason == FAILURE_REASON_BILLING && billing_unverified {
        return FAILURE_REASON_BILLING_UNVERIFIED.to_string();
    }
    reason.to_string()
}

pub fn account_window_spent(error_context: Option<&Map<String, Value>>) -> bool {
    let window = error_context
        .and_then(|c| c.get("subscription_window"))
        .and_then(Value::as_str);
    matches!(window, Some("five_hour" | "seven_day"))
}

pub fn usage_allowance_spent(error_context: Option<&Map<String, Value>>) -> bool {
    let Some(ctx) = error_context else {
        return false;
    };
    if ctx
        .get("subscription_window")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return true;
    }
    let reason = ctx
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let message = ctx
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    ["usage_limit_reached", "gousagelimit"]
        .iter()
        .any(|t| reason.contains(t))
        || ["usage limit reached", "usage limit has been reached"]
            .iter()
            .any(|t| message.contains(t))
}

pub fn exhausted_ttl(
    error_code: Option<i64>,
    sole_credential: bool,
    failure_reason: Option<&str>,
    cooldown_kind: Option<&str>,
    transient_strikes: Option<i64>,
) -> i64 {
    if error_code == Some(401) {
        return EXHAUSTED_TTL_401_SECONDS;
    }
    if cooldown_kind == Some(COOLDOWN_KIND_TRANSIENT) {
        let brief = transient_bench_seconds(transient_strikes);
        return if sole_credential {
            brief.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS)
        } else {
            brief
        };
    }
    let base = if error_code == Some(429) {
        EXHAUSTED_TTL_429_SECONDS
    } else {
        EXHAUSTED_TTL_DEFAULT_SECONDS
    };
    if failure_reason == Some(FAILURE_REASON_BILLING_UNVERIFIED) && error_code != Some(402) {
        return base.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS);
    }
    let is_billing = error_code == Some(402) || failure_reason == Some(FAILURE_REASON_BILLING);
    if sole_credential && !is_billing {
        return base.min(EXHAUSTED_TTL_SOLE_CREDENTIAL_SECONDS);
    }
    base
}

pub fn exhausted_until(entry: &PooledCredential, sole_credential: bool) -> Option<f64> {
    if entry.last_status.as_deref() != Some(STATUS_EXHAUSTED) {
        return None;
    }
    if let Some(reset_at) = entry.last_error_reset_at {
        return Some(reset_at);
    }
    entry.last_status_at.map(|at| {
        at + exhausted_ttl(
            entry.last_error_code,
            sole_credential,
            entry.failure_reason(),
            entry.cooldown_kind(),
            entry.transient_strikes(),
        ) as f64
    })
}

pub fn sole_credential(entries: &[PooledCredential]) -> bool {
    entries
        .iter()
        .filter(|e| e.last_status.as_deref() != Some(STATUS_DEAD))
        .count()
        <= 1
}

pub fn active_exhaustion(entry: &PooledCredential, now: f64, sole: bool) -> bool {
    exhausted_until(entry, sole).is_some_and(|until| now < until)
}

pub fn eligible_pool_entries(
    entries: &[PooledCredential],
    model: Option<&str>,
    ids: Option<&BTreeSet<String>>,
) -> Vec<PooledCredential> {
    let now = now_seconds();
    let sole = sole_credential(entries);
    entries
        .iter()
        .filter(|entry| ids.is_none_or(|ids| ids.contains(&entry.id)))
        .filter(|entry| {
            if entry.last_status.as_deref() == Some(STATUS_DEAD)
                || model_cooldown_until(entry, model).is_some()
                || active_exhaustion(entry, now, sole)
            {
                return false;
            }
            if entry.auth_type == AUTH_TYPE_API_KEY {
                !entry.runtime_api_key().trim().is_empty()
            } else {
                entry.auth_type != AUTH_TYPE_OAUTH || !entry.access_token.trim().is_empty()
            }
        })
        .cloned()
        .collect()
}

pub fn pick_pool_entry(available: &[PooledCredential], strategy: &str) -> Option<PooledCredential> {
    if available.is_empty() {
        return None;
    }
    match strategy {
        STRATEGY_RANDOM => {
            use rand::Rng;
            let idx = rand::thread_rng().gen_range(0..available.len());
            Some(available[idx].clone())
        }
        STRATEGY_LEAST_USED if available.len() > 1 => available
            .iter()
            .min_by_key(|entry| entry.request_count)
            .cloned(),
        _ => Some(available[0].clone()),
    }
}

pub fn normalize_custom_pool_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace(' ', "-")
}

pub fn norm_url(url: Option<&str>) -> String {
    url.unwrap_or("").trim().trim_end_matches('/').to_string()
}

/// Whether a pooled credential serves the session endpoint.
pub fn credential_pool_entry_serves_endpoint(entry: &PooledCredential, base_url: &str) -> bool {
    if base_url.is_empty() {
        return true;
    }
    let entry_url = entry.runtime_base_url().or_else(|| entry.base_url.clone());
    match entry_url {
        Some(url) if !url.trim().is_empty() => {
            normalize_route_base_url(&url) == normalize_route_base_url(base_url)
        }
        _ => true,
    }
}

pub fn normalize_route_base_url(url: &str) -> String {
    let mut trimmed = url.trim().trim_end_matches('/').to_string();
    for suffix in ["/v1/messages", "/chat/completions", "/responses"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            trimmed = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    trimmed.to_ascii_lowercase()
}

pub fn get_pool_strategy_from_config(config: Option<&Value>, provider: &str) -> String {
    config
        .and_then(|c| c.get("credential_pool_strategies"))
        .and_then(|s| s.get(provider))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| SUPPORTED_POOL_STRATEGIES.contains(&s.as_str()))
        .unwrap_or_else(|| STRATEGY_FILL_FIRST.to_string())
}

// ── Auth store boundary ────────────────────────────────────────────────────────

pub fn auth_json_path(home: &ProfileHome) -> PathBuf {
    home.home.join("auth.json")
}

fn read_json_file(path: &Path) -> Result<Value, AppError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| {
            AppError::Config(format!("invalid JSON in {}: {error}", path.display()))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(error) => Err(AppError::Io(error)),
    }
}

pub fn read_auth_store(home: &ProfileHome) -> Result<Map<String, Value>, AppError> {
    let value = read_json_file(&auth_json_path(home))?;
    Ok(value.as_object().cloned().unwrap_or_default())
}

fn lock_auth_store(path: &Path) -> Result<fs::File, AppError> {
    let lock_path = path.with_extension("json.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    #[cfg(target_os = "linux")]
    {
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).map_err(|error| {
            AppError::Io(std::io::Error::from_raw_os_error(error.raw_os_error()))
        })?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        // The auth store update is written through a temp file and atomic rename; on non-Linux
        // hosts (Windows/macOS) there is no portable flock in this crate's dependency set, so the
        // lock file is held open only to serialize same-host writers best-effort.
        let _ = &file;
    }
    Ok(file)
}

pub fn write_auth_store(home: &ProfileHome, store: &Map<String, Value>) -> Result<(), AppError> {
    let path = auth_json_path(home);
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config("auth.json has no parent".into()))?;
    fs::create_dir_all(parent)?;
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(AppError::Config(format!(
                "refusing to write auth store through symlink: {}",
                path.display()
            )));
        }
    }
    let _lock = lock_auth_store(&path)?;
    let text = serde_json::to_string_pretty(&Value::Object(store.clone()))
        .map_err(|error| AppError::Config(format!("serialize auth store: {error}")))?;
    let temp = parent.join(format!(".auth.{}.{}.tmp", std::process::id(), random_id()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(text.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, &path)?;
    Ok(())
}

/// Read all pool rows from `auth.json` (`provider == None`) or one provider's rows.
pub fn read_credential_pool(
    home: &ProfileHome,
    provider: Option<&str>,
) -> Result<BTreeMap<String, Vec<Value>>, AppError> {
    let store = read_auth_store(home)?;
    let mut out = BTreeMap::new();
    let Some(pool) = store.get("credential_pool").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (key, rows) in pool {
        if provider.is_some_and(|p| p != key) {
            continue;
        }
        let rows: Vec<Value> = rows
            .as_array()
            .map(|a| a.iter().filter(|v| v.is_object()).cloned().collect())
            .unwrap_or_default();
        if provider.is_some() || !rows.is_empty() {
            out.insert(key.clone(), rows);
        }
    }
    Ok(out)
}

/// Persist pool rows for *provider*, preserving unrelated auth-store keys.
pub fn persist_pool_entries(
    home: &ProfileHome,
    provider: &str,
    rows: &[Map<String, Value>],
    removed_ids: &[String],
    status_cleared_ids: &[String],
) -> Result<Vec<Value>, AppError> {
    let path = auth_json_path(home);
    let _lock = lock_auth_store(&path)?;
    let mut store = read_json_file(&path)?
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut pool = store
        .get("credential_pool")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let existing: Vec<Value> = pool
        .get(provider)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let removed: BTreeSet<&str> = removed_ids.iter().map(String::as_str).collect();
    let cleared: BTreeSet<&str> = status_cleared_ids.iter().map(String::as_str).collect();
    let incoming: Vec<Value> = rows.iter().cloned().map(Value::Object).collect();
    let mut written: Vec<Value> = Vec::new();
    for disk in existing {
        let Some(id) = disk.get("id").and_then(Value::as_str) else {
            written.push(disk);
            continue;
        };
        if removed.contains(id) {
            continue;
        }
        let Some(local) = incoming
            .iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
        else {
            written.push(disk);
            continue;
        };
        let mut merged = local.as_object().cloned().unwrap_or_default();
        let is_cleared = cleared.contains(id);
        // Reference-only local rows never dehydrate the stored token pair.
        if merged
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
        {
            if let Some(disk_token) = disk.get("access_token").filter(|v| !v.is_null()) {
                if disk_token.as_str().is_some_and(|s| !s.is_empty()) {
                    merged.insert("access_token".into(), disk_token.clone());
                }
            }
        }
        // A peer's newer health observation wins unless this write explicitly cleared it.
        if !is_cleared {
            let disk_at = disk
                .get("last_status_at")
                .and_then(|v| parse_absolute_timestamp(Some(v)));
            let local_at = merged
                .get("last_status_at")
                .and_then(|v| parse_absolute_timestamp(Some(v)));
            if disk_at.is_some() && disk_at > local_at {
                for field in POOL_STATUS_FIELDS {
                    match disk.get(*field) {
                        Some(value) => {
                            merged.insert((*field).into(), value.clone());
                        }
                        None => {
                            merged.remove(*field);
                        }
                    }
                }
                for field in POOL_STATUS_EXTRA_FIELDS {
                    match disk.get(*field) {
                        Some(value) => {
                            merged.insert((*field).into(), value.clone());
                        }
                        None => {
                            merged.remove(*field);
                        }
                    }
                }
            }
        }
        written.push(Value::Object(merged));
    }
    for local in &incoming {
        if let Some(id) = local.get("id").and_then(Value::as_str) {
            if !written
                .iter()
                .any(|w| w.get("id").and_then(Value::as_str) == Some(id))
            {
                written.push(local.clone());
            }
        }
    }
    if written.is_empty() {
        pool.remove(provider);
    } else {
        pool.insert(provider.to_string(), Value::Array(written.clone()));
    }
    store.insert("credential_pool".into(), Value::Object(pool));
    store.insert("version".into(), json!(1));
    store.insert(
        "updated_at".into(),
        Value::String(chrono::Utc::now().to_rfc3339()),
    );
    write_auth_store_locked(&path, &store)?;
    Ok(written)
}

fn write_auth_store_locked(path: &Path, store: &Map<String, Value>) -> Result<(), AppError> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config("auth.json has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let text = serde_json::to_string_pretty(&Value::Object(store.clone()))
        .map_err(|error| AppError::Config(format!("serialize auth store: {error}")))?;
    let temp = parent.join(format!(".auth.{}.{}.tmp", std::process::id(), random_id()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(text.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)?;
    Ok(())
}

// ── Pool ────────────────────────────────────────────────────────────────────────

/// Error raised when `add_entry` wrote the pool but the store does not hold the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialNotSavedError(pub String);

impl std::fmt::Display for CredentialNotSavedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for CredentialNotSavedError {}

#[derive(Clone, Debug)]
pub struct CredentialPool {
    pub provider: String,
    entries: Vec<PooledCredential>,
    current_id: Option<String>,
    strategy: String,
    active_leases: BTreeMap<String, usize>,
    max_concurrent: usize,
    home: Option<ProfileHome>,
    unmatched_rotation_streak: usize,
    last_no_entries_log_at: Option<std::time::Instant>,
}

impl CredentialPool {
    pub fn new(provider: impl Into<String>, entries: Vec<PooledCredential>) -> Self {
        let provider = provider.into();
        let strategy = get_pool_strategy_from_config(None, &provider);
        let mut pool = Self {
            provider,
            entries,
            current_id: None,
            strategy,
            active_leases: BTreeMap::new(),
            max_concurrent: DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL,
            home: None,
            unmatched_rotation_streak: 0,
            last_no_entries_log_at: None,
        };
        pool.sort_entries();
        pool
    }

    pub fn with_home(mut self, home: ProfileHome) -> Self {
        self.home = Some(home);
        self
    }

    pub fn set_strategy(&mut self, strategy: impl Into<String>) {
        let strategy = strategy.into().to_ascii_lowercase();
        if SUPPORTED_POOL_STRATEGIES.contains(&strategy.as_str()) {
            self.strategy = strategy;
        }
    }

    pub fn strategy(&self) -> &str {
        &self.strategy
    }

    pub fn set_max_concurrent(&mut self, max: usize) {
        self.max_concurrent = max.max(1);
    }

    pub fn entries(&self) -> &[PooledCredential] {
        &self.entries
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by_key(|entry| entry.priority);
    }

    fn normalize_priorities(&mut self) -> bool {
        if self.provider != "anthropic" {
            return false;
        }
        let rank = |source: &str| match source {
            "env:ANTHROPIC_TOKEN" => 0,
            "env:CLAUDE_CODE_OAUTH_TOKEN" => 1,
            "hermes_pkce" => 2,
            "claude_code" => 3,
            "env:ANTHROPIC_API_KEY" => 4,
            _ => 5,
        };
        let mut manual: Vec<PooledCredential> = self
            .entries
            .iter()
            .filter(|e| is_manual_source(&e.source))
            .cloned()
            .collect();
        manual.sort_by_key(|e| e.priority);
        let mut seeded: Vec<PooledCredential> = self
            .entries
            .iter()
            .filter(|e| !is_manual_source(&e.source))
            .cloned()
            .collect();
        seeded.sort_by_key(|e| (rank(&e.source), e.priority, e.label.clone()));
        let mut changed = false;
        let ordered: Vec<PooledCredential> = manual.into_iter().chain(seeded).collect();
        for (idx, entry) in ordered.into_iter().enumerate() {
            if let Some(pos) = self.entries.iter().position(|e| e.id == entry.id) {
                if self.entries[pos].priority != idx as i64 {
                    self.entries[pos].priority = idx as i64;
                    changed = true;
                }
            }
        }
        self.sort_entries();
        changed
    }

    pub fn has_credentials(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn has_available(&mut self, model: Option<&str>) -> bool {
        !self.available_entries(true, model, None).is_empty()
    }

    pub fn current(&self) -> Option<&PooledCredential> {
        let id = self.current_id.as_deref()?;
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn entry_id_for_api_key(&self, api_key_hint: Option<&str>) -> Option<String> {
        let hint = api_key_hint?.trim();
        if hint.is_empty() {
            return None;
        }
        self.entries
            .iter()
            .find(|e| e.runtime_api_key() == hint)
            .map(|e| e.id.clone())
    }

    fn is_sole_credential(&self) -> bool {
        sole_credential(&self.entries)
    }

    /// Available entries, optionally clearing elapsed cooldowns and pruning aged DEAD manual rows.
    pub fn available_entries(
        &mut self,
        clear_expired: bool,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Vec<PooledCredential> {
        let now = now_seconds();
        let sole = self.is_sole_credential();
        let mut available = Vec::new();
        let mut prune_ids = Vec::new();
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.auth_type == AUTH_TYPE_API_KEY && entry.runtime_api_key().trim().is_empty() {
                continue;
            }
            if entry.last_status.as_deref() == Some(STATUS_DEAD) {
                if is_manual_source(&entry.source) {
                    let dead_at = entry.last_status_at.unwrap_or(0.0);
                    if dead_at > 0.0 && now - dead_at > DEAD_MANUAL_PRUNE_TTL_SECONDS {
                        prune_ids.push(entry.id.clone());
                        changed = true;
                    }
                }
                continue;
            }
            if model_cooldown_until(entry, model).is_some() {
                continue;
            }
            if entry.last_status.as_deref() == Some(STATUS_EXHAUSTED) {
                let until = exhausted_until(entry, sole);
                if until.is_some_and(|u| now < u) {
                    continue;
                }
                if clear_expired {
                    entry.last_status = Some(STATUS_OK.into());
                    entry.last_status_at = None;
                    entry.last_error_code = None;
                    entry.last_error_reason = None;
                    entry.last_error_message = None;
                    entry.last_error_reset_at = None;
                    changed = true;
                }
            }
            if entry.auth_type == AUTH_TYPE_OAUTH && entry.access_token.trim().is_empty() {
                continue;
            }
            if let Some(endpoint) = endpoint_url {
                if !credential_pool_entry_serves_endpoint(entry, endpoint) {
                    continue;
                }
            }
            available.push(entry.clone());
        }
        if !prune_ids.is_empty() {
            self.entries.retain(|e| !prune_ids.contains(&e.id));
            if self
                .current_id
                .as_ref()
                .is_some_and(|id| prune_ids.contains(id))
            {
                self.current_id = None;
            }
        }
        if changed {
            let _ = self.persist(&prune_ids, &[]);
            available = available
                .into_iter()
                .filter_map(|e| {
                    eligible_pool_entries(
                        &self.entries,
                        model,
                        Some(&BTreeSet::from([e.id.clone()])),
                    )
                    .into_iter()
                    .next()
                })
                .collect();
        }
        available
    }

    fn strategy_pick(&self, available: &[PooledCredential]) -> Option<PooledCredential> {
        pick_pool_entry(available, &self.strategy)
    }

    fn record_pick(
        &mut self,
        entry: PooledCredential,
        available_len: usize,
    ) -> Option<PooledCredential> {
        let id = entry.id.clone();
        if let Some(live) = self.entries.iter_mut().find(|e| e.id == id) {
            live.request_count = live.request_count.saturating_add(1);
        }
        if self.strategy == STRATEGY_ROUND_ROBIN && available_len > 1 {
            if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
                let mut rotated = self.entries.remove(pos);
                rotated.priority = i64::MAX;
                self.entries.push(rotated);
                for (idx, item) in self.entries.iter_mut().enumerate() {
                    item.priority = idx as i64;
                }
            }
        }
        self.current_id = Some(id.clone());
        let _ = self.persist(&[], &[]);
        self.entries.iter().find(|e| e.id == id).cloned()
    }

    /// Pick the best available entry (counting the use).
    pub fn select(
        &mut self,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Option<PooledCredential> {
        let available = self.available_entries(true, model, endpoint_url);
        let Some(entry) = self.strategy_pick(&available) else {
            self.current_id = None;
            self.log_no_available_entries();
            return None;
        };
        self.last_no_entries_log_at = None;
        self.unmatched_rotation_streak = 0;
        self.record_pick(entry, available.len())
    }

    /// The entry `select` would pick now, without counting or persisting.
    pub fn choose(
        &mut self,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Option<PooledCredential> {
        let available = self.available_entries(false, model, endpoint_url);
        self.strategy_pick(&available)
    }

    /// Record a `choose` result as used. None when the entry is no longer available.
    pub fn commit(
        &mut self,
        credential_id: &str,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Option<PooledCredential> {
        let available = self.available_entries(true, model, endpoint_url);
        let entry = available.into_iter().find(|e| e.id == credential_id)?;
        self.last_no_entries_log_at = None;
        self.record_pick(entry, available_len_hint(&self.entries))
    }

    /// Current entry when available, else first available; read-only.
    pub fn peek(
        &mut self,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Option<PooledCredential> {
        if let Some(current) = self.current().cloned() {
            if model.is_none()
                && endpoint_url.is_none_or(|ep| credential_pool_entry_serves_endpoint(&current, ep))
                && current.last_status.as_deref() != Some(STATUS_DEAD)
                && model_cooldown_until(&current, model).is_none()
                && !active_exhaustion(&current, now_seconds(), self.is_sole_credential())
            {
                return Some(current);
            }
        }
        let available = self.available_entries(false, model, endpoint_url);
        drop_available_first(available)
    }

    /// Entry once its cooldown lifted; never bumps counters.
    pub fn reclaim(
        &mut self,
        credential_id: &str,
        model: Option<&str>,
    ) -> Option<PooledCredential> {
        let available = self.available_entries(true, model, None);
        available.into_iter().find(|e| e.id == credential_id)
    }

    fn log_no_available_entries(&mut self) {
        let now = std::time::Instant::now();
        if let Some(last) = self.last_no_entries_log_at {
            if now.duration_since(last).as_secs_f64() < NO_AVAILABLE_ENTRIES_LOG_THROTTLE_SECONDS {
                return;
            }
        }
        self.last_no_entries_log_at = Some(now);
    }

    /// Number of entries currently available (read-only-ish; clears expired cooldowns).
    pub fn available_count(&mut self, model: Option<&str>) -> usize {
        self.available_entries(true, model, None).len()
    }

    pub fn next_available_at(
        &mut self,
        model: Option<&str>,
        endpoint_url: Option<&str>,
    ) -> Option<f64> {
        let available = self.available_entries(false, model, endpoint_url);
        if !available.is_empty() {
            return None;
        }
        let sole = self.is_sole_credential();
        let mut candidates = Vec::new();
        for entry in &self.entries {
            if endpoint_url.is_some_and(|ep| !credential_pool_entry_serves_endpoint(entry, ep)) {
                continue;
            }
            if entry.last_status.as_deref() == Some(STATUS_EXHAUSTED) {
                if let Some(until) = exhausted_until(entry, sole) {
                    candidates.push(until);
                }
            }
            if entry.last_status.as_deref() != Some(STATUS_DEAD) {
                if let Some(until) = model_cooldown_until(entry, model) {
                    candidates.push(until);
                }
            }
        }
        candidates.into_iter().reduce(f64::min)
    }

    pub fn acquire_lease(&mut self, credential_id: Option<&str>) -> Option<String> {
        if let Some(id) = credential_id {
            *self.active_leases.entry(id.to_string()).or_insert(0) += 1;
            self.current_id = Some(id.to_string());
            return Some(id.to_string());
        }
        let available = self.available_entries(true, None, None);
        if available.is_empty() {
            return None;
        }
        let below: Vec<&PooledCredential> = available
            .iter()
            .filter(|e| self.active_leases.get(&e.id).copied().unwrap_or(0) < self.max_concurrent)
            .collect();
        let chosen = below
            .into_iter()
            .min_by_key(|e| {
                (
                    self.active_leases.get(&e.id).copied().unwrap_or(0),
                    e.priority,
                )
            })
            .or_else(|| {
                available
                    .iter()
                    .min_by_key(|e| self.active_leases.get(&e.id).copied().unwrap_or(0))
            })?;
        let id = chosen.id.clone();
        *self.active_leases.entry(id.clone()).or_insert(0) += 1;
        self.current_id = Some(id.clone());
        Some(id)
    }

    pub fn release_lease(&mut self, credential_id: &str) {
        if let Some(count) = self.active_leases.get_mut(credential_id) {
            if *count <= 1 {
                self.active_leases.remove(credential_id);
            } else {
                *count -= 1;
            }
        }
    }

    /// Mark the failed entry exhausted and rotate to the next usable one.
    pub fn mark_exhausted_and_rotate(
        &mut self,
        status_code: Option<i64>,
        error_context: Option<&Map<String, Value>>,
        api_key_hint: Option<&str>,
        credential_id: Option<&str>,
        failure_reason: Option<&str>,
        model: Option<&str>,
        bench: bool,
    ) -> Option<PooledCredential> {
        let (exclude, model) = self.mark_failed_entry(
            status_code,
            error_context,
            api_key_hint,
            credential_id,
            failure_reason,
            model,
            bench,
        )?;
        self.rotate_to(&exclude, model.as_deref())
    }

    fn rotate_to(
        &mut self,
        exclude: &BTreeSet<String>,
        model: Option<&str>,
    ) -> Option<PooledCredential> {
        let available: Vec<PooledCredential> = self
            .available_entries(true, model, None)
            .into_iter()
            .filter(|e| !exclude.contains(&e.id))
            .collect();
        let Some(entry) = self.strategy_pick(&available) else {
            self.current_id = None;
            self.log_no_available_entries();
            return None;
        };
        self.last_no_entries_log_at = None;
        self.record_pick(entry, available.len())
    }

    /// Identify and bench the failed entry; returns `(skip_ids, model)` or None when nothing to rotate to.
    pub fn mark_failed_entry(
        &mut self,
        status_code: Option<i64>,
        error_context: Option<&Map<String, Value>>,
        api_key_hint: Option<&str>,
        credential_id: Option<&str>,
        failure_reason: Option<&str>,
        model: Option<&str>,
        bench: bool,
    ) -> Option<(BTreeSet<String>, Option<String>)> {
        let identity_supplied = credential_id.is_some() || api_key_hint.is_some();
        let entry = self.identify_failed_entry(credential_id, api_key_hint);
        if entry.is_none() && identity_supplied {
            return self.rotate_unmatched();
        }
        self.unmatched_rotation_streak = 0;
        let entry = entry.or_else(|| {
            self.current()
                .cloned()
                .or_else(|| self.select_without_count())
        })?;
        if self.is_model_scoped_failure(status_code, model, failure_reason, error_context) {
            if let Some(model) = model {
                self.cool_down_model(&entry.id, model, error_context, failure_reason);
            }
            self.current_id = None;
            return Some((BTreeSet::new(), model.map(str::to_string)));
        }
        let failed_key = entry.runtime_api_key();
        let siblings: Vec<String> = self
            .entries
            .iter()
            .filter(|s| {
                s.id != entry.id && !failed_key.is_empty() && s.runtime_api_key() == failed_key
            })
            .map(|s| s.id.clone())
            .collect();
        self.mark_exhausted(&entry.id, status_code, error_context, failure_reason, bench);
        let mut exclude = BTreeSet::from([entry.id.clone()]);
        if identity_supplied && !failed_key.is_empty() {
            for sibling_id in siblings {
                self.mark_exhausted(
                    &sibling_id,
                    status_code,
                    error_context,
                    failure_reason,
                    bench,
                );
                exclude.insert(sibling_id);
            }
        }
        let _ = self.persist(&[], &[]);
        self.current_id = None;
        Some((exclude, None))
    }

    fn select_without_count(&mut self) -> Option<PooledCredential> {
        let available = self.available_entries(false, None, None);
        self.strategy_pick(&available)
    }

    fn identify_failed_entry(
        &self,
        credential_id: Option<&str>,
        api_key_hint: Option<&str>,
    ) -> Option<PooledCredential> {
        let mut entry = credential_id.and_then(|id| self.entries.iter().find(|e| e.id == id));
        if let Some(found) = entry {
            if let Some(hint) = api_key_hint.filter(|h| !h.is_empty()) {
                if found.runtime_api_key() != hint {
                    entry = self.entries.iter().find(|e| e.runtime_api_key() == hint);
                }
            }
        }
        if entry.is_none() {
            if let Some(hint) = api_key_hint.filter(|h| !h.is_empty()) {
                entry = self.entries.iter().find(|e| e.runtime_api_key() == hint);
            }
        }
        entry.cloned()
    }

    fn rotate_unmatched(&mut self) -> Option<(BTreeSet<String>, Option<String>)> {
        self.unmatched_rotation_streak += 1;
        let available_count = self.available_entries(false, None, None).len();
        if self.unmatched_rotation_streak > available_count.max(1) {
            self.unmatched_rotation_streak = 0;
            self.current_id = None;
            return None;
        }
        self.current_id = None;
        if self.entries.len() == 1 {
            self.unmatched_rotation_streak = 0;
            return None;
        }
        Some((BTreeSet::new(), None))
    }

    fn is_model_scoped_failure(
        &self,
        status_code: Option<i64>,
        model: Option<&str>,
        failure_reason: Option<&str>,
        error_context: Option<&Map<String, Value>>,
    ) -> bool {
        if model.is_none_or(|m| m.is_empty()) || account_window_spent(error_context) {
            return false;
        }
        if matches!(
            failure_reason,
            Some("model_entitlement" | FAILURE_REASON_USAGE_WINDOW)
        ) {
            return true;
        }
        self.provider == "anthropic"
            && status_code == Some(429)
            && !matches!(
                failure_reason,
                Some(FAILURE_REASON_BILLING | FAILURE_REASON_BILLING_UNVERIFIED)
            )
    }

    fn cool_down_model(
        &mut self,
        entry_id: &str,
        model: &str,
        error_context: Option<&Map<String, Value>>,
        failure_reason: Option<&str>,
    ) {
        let Some(entry) = self.entries.iter().find(|e| e.id == entry_id).cloned() else {
            return;
        };
        let now = now_seconds();
        let (kind, until, strike) = if failure_reason == Some("model_entitlement") {
            (
                COOLDOWN_KIND_ENTITLEMENT.to_string(),
                now + MODEL_ENTITLEMENT_BENCH_SECONDS,
                None,
            )
        } else {
            let normalized = normalize_error_context(error_context, &[]);
            let (kind, reset_at, extra) =
                bench_fields(&entry.extra, Some(429), &normalized, failure_reason);
            let kind = kind.unwrap_or_else(|| COOLDOWN_KIND_WINDOW.to_string());
            let strike = if kind == COOLDOWN_KIND_TRANSIENT {
                extra.get("transient_strikes").and_then(Value::as_i64)
            } else {
                None
            };
            let cap = if failure_reason == Some(FAILURE_REASON_USAGE_WINDOW) {
                MODEL_USAGE_WINDOW_CAP_SECONDS
            } else {
                MODEL_WINDOW_COOLDOWN_CAP_SECONDS
            };
            let ttl = exhausted_ttl(
                Some(429),
                self.is_sole_credential(),
                failure_reason,
                Some(&kind),
                strike,
            ) as f64;
            (kind, (now + cap).min(reset_at.unwrap_or(now + ttl)), strike)
        };
        let failed_key = entry.runtime_api_key();
        for scoped in &mut self.entries {
            if scoped.id != entry_id
                && (failed_key.is_empty() || scoped.runtime_api_key() != failed_key)
            {
                continue;
            }
            let cooldowns = scoped.model_cooldowns.get_or_insert_with(BTreeMap::new);
            let existing = cooldowns.get(model).copied().unwrap_or(0.0);
            cooldowns.insert(model.to_string(), existing.max(until));
            scoped
                .model_cooldown_kinds
                .get_or_insert_with(BTreeMap::new)
                .insert(model.to_string(), kind.clone());
            if let Some(strike) = strike {
                scoped
                    .extra
                    .insert("transient_strikes".into(), json!(strike));
                scoped.extra.insert("transient_at".into(), json!(now));
            }
        }
        let _ = self.persist(&[], &[]);
    }

    fn mark_exhausted(
        &mut self,
        entry_id: &str,
        status_code: Option<i64>,
        error_context: Option<&Map<String, Value>>,
        failure_reason: Option<&str>,
        bench: bool,
    ) {
        let Some(entry) = self.entries.iter().find(|e| e.id == entry_id).cloned() else {
            return;
        };
        let secrets = [
            Some(entry.access_token.as_str()),
            entry.refresh_token.as_deref(),
            entry.agent_key.as_deref(),
        ];
        let normalized = normalize_error_context(error_context, &secrets);
        let raw_reason = normalized
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let terminal = entry.last_status.as_deref() == Some(STATUS_DEAD)
            || (!bench
                && (raw_reason == CREDENTIAL_PERSIST_FAILED_REASON
                    || (status_code == Some(401)
                        && TERMINAL_AUTH_REASONS.contains(&raw_reason.as_str()))));
        let (kind, reset_at, extra) =
            bench_fields(&entry.extra, status_code, &normalized, failure_reason);
        let now = now_seconds();
        if let Some(live) = self.entries.iter_mut().find(|e| e.id == entry_id) {
            live.last_status = Some(
                if terminal {
                    STATUS_DEAD
                } else {
                    STATUS_EXHAUSTED
                }
                .into(),
            );
            live.last_status_at = Some(now);
            live.last_error_code = status_code;
            live.last_error_reason = normalized
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string);
            live.last_error_message = normalized
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string);
            live.last_error_reset_at = reset_at;
            live.extra = extra;
            if let Some(kind) = kind {
                live.extra
                    .insert("cooldown_kind".into(), Value::String(kind));
            }
            if terminal {
                live.model_cooldowns = None;
                live.model_cooldown_kinds = None;
            }
        }
    }

    /// Whether a token is blocked by a pool cooldown for *model*.
    pub fn token_is_blocked(&self, token: &str, model: Option<&str>) -> bool {
        let now = now_seconds();
        let sole = self.is_sole_credential();
        self.entries.iter().any(|entry| {
            entry.runtime_api_key() == token
                && (model_cooldown_until(entry, model).is_some()
                    || (entry.last_error_code == Some(429)
                        && exhausted_until(entry, sole).is_some_and(|u| u > now)))
        })
    }

    pub fn token_account_reset(&self, token: &str) -> Option<f64> {
        let now = now_seconds();
        let sole = self.is_sole_credential();
        self.entries
            .iter()
            .filter(|entry| entry.runtime_api_key() == token && entry.last_error_code == Some(429))
            .filter_map(|entry| exhausted_until(entry, sole))
            .filter(|until| *until > now)
            .reduce(f64::max)
    }

    /// Picker rate-limit summary.
    pub fn limit_state(&self, models: &[String]) -> Option<Value> {
        let now = now_seconds();
        let live: Vec<&PooledCredential> = self
            .entries
            .iter()
            .filter(|e| e.last_status.as_deref() != Some(STATUS_DEAD))
            .collect();
        let sole = live.len() <= 1;
        let benched: BTreeMap<&str, f64> = live
            .iter()
            .filter_map(|e| {
                exhausted_until(e, sole)
                    .filter(|u| *u > now)
                    .map(|u| (e.id.as_str(), u))
            })
            .collect();
        if !live.is_empty() && benched.len() == live.len() {
            let resets = benched.values().copied().reduce(f64::min).unwrap_or(now);
            return Some(json!({"scope": "account", "resets_at": resets}));
        }
        let usable: Vec<&PooledCredential> = live
            .iter()
            .copied()
            .filter(|e| !benched.contains_key(e.id.as_str()))
            .collect();
        let mut cooled = Map::new();
        for model in models {
            let waits: Vec<(f64, &PooledCredential)> = usable
                .iter()
                .filter_map(|e| model_cooldown_until(e, Some(model)).map(|u| (u, *e)))
                .collect();
            if !usable.is_empty() && waits.len() == usable.len() {
                if let Some((until, entry)) = waits.into_iter().min_by(|a, b| a.0.total_cmp(&b.0)) {
                    if !is_entitlement_bench(entry, model, until, now) {
                        cooled.insert(model.clone(), json!(until));
                    }
                }
            }
        }
        if cooled.is_empty() {
            None
        } else {
            Some(json!({"scope": "models", "models": Value::Object(cooled)}))
        }
    }

    // ── Administration ──────────────────────────────────────────────────────

    fn cleared_status_copy(entry: &PooledCredential) -> PooledCredential {
        let mut cleared = entry.clone();
        cleared.last_status = None;
        cleared.last_status_at = None;
        cleared.last_error_code = None;
        cleared.last_error_reason = None;
        cleared.last_error_message = None;
        cleared.last_error_reset_at = None;
        cleared.model_cooldowns = None;
        cleared.model_cooldown_kinds = None;
        cleared.status_cleared_at = Some(now_seconds());
        cleared.extra.remove("failure_reason");
        cleared
    }

    fn marked_ok_copy(entry: &PooledCredential) -> PooledCredential {
        let mut cleared = Self::cleared_status_copy(entry);
        cleared.last_status = Some(STATUS_OK.into());
        cleared.status_cleared_at = entry.status_cleared_at;
        cleared
    }

    pub fn reset_status(&mut self, credential_id: &str) -> Option<PooledCredential> {
        let entry = self.entries.iter().find(|e| e.id == credential_id)?.clone();
        let cleared = Self::cleared_status_copy(&entry);
        if let Some(live) = self.entries.iter_mut().find(|e| e.id == credential_id) {
            *live = cleared.clone();
        }
        let _ = self.persist(&[], &[credential_id.to_string()]);
        Some(cleared)
    }

    pub fn reset_statuses(&mut self) -> usize {
        let stale_ids: Vec<String> = self
            .entries
            .iter()
            .filter(|e| {
                e.last_status.is_some()
                    || e.last_status_at.is_some()
                    || e.last_error_code.is_some()
                    || e.failure_reason().is_some()
                    || e.model_cooldowns.is_some()
            })
            .map(|e| e.id.clone())
            .collect();
        for entry in &mut self.entries {
            if stale_ids.contains(&entry.id) {
                *entry = Self::cleared_status_copy(entry);
            }
        }
        if !stale_ids.is_empty() {
            let _ = self.persist(&[], &stale_ids);
        }
        stale_ids.len()
    }

    pub fn set_extra(
        &mut self,
        credential_id: &str,
        values: &BTreeMap<String, Value>,
    ) -> Option<PooledCredential> {
        let live = self.entries.iter_mut().find(|e| e.id == credential_id)?;
        for (key, value) in values {
            live.extra.insert(key.clone(), value.clone());
        }
        let updated = live.clone();
        let _ = self.persist(&[], &[]);
        Some(updated)
    }

    pub fn remove_index(&mut self, index: usize) -> Option<PooledCredential> {
        if index == 0 || index > self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(index - 1);
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            entry.priority = idx as i64;
        }
        if self.current_id.as_deref() == Some(removed.id.as_str()) {
            self.current_id = None;
        }
        let _ = self.persist(&[removed.id.clone()], &[]);
        Some(removed)
    }

    pub fn remove_id(&mut self, credential_id: &str) -> Option<PooledCredential> {
        let idx = self.entries.iter().position(|e| e.id == credential_id)?;
        self.remove_index(idx + 1)
    }

    pub fn move_entry(&mut self, credential_id: &str, priority: i64) -> Option<PooledCredential> {
        let idx = self.entries.iter().position(|e| e.id == credential_id)?;
        let entry = self.entries.remove(idx);
        let target = priority.clamp(0, self.entries.len() as i64) as usize;
        self.entries.insert(target, entry);
        for (idx, item) in self.entries.iter_mut().enumerate() {
            item.priority = idx as i64;
        }
        self.sort_entries();
        let _ = self.persist(&[], &[]);
        self.entries.iter().find(|e| e.id == credential_id).cloned()
    }

    pub fn resolve_target(
        &self,
        target: &str,
    ) -> (Option<usize>, Option<PooledCredential>, Option<String>) {
        let raw = target.trim();
        if raw.is_empty() {
            return (None, None, Some("No credential target provided.".into()));
        }
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.id == raw {
                return (Some(idx + 1), Some(entry.clone()), None);
            }
        }
        let label_matches: Vec<(usize, &PooledCredential)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.label.trim().eq_ignore_ascii_case(raw))
            .map(|(idx, entry)| (idx + 1, entry))
            .collect();
        if raw.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(index) = raw.parse::<usize>() {
                if index >= 1 && index <= self.entries.len() {
                    return (Some(index), Some(self.entries[index - 1].clone()), None);
                }
                if !label_matches.is_empty() {
                    return (
                        None,
                        None,
                        Some(format!(
                            "No credential #{index}. A credential is labelled \"{raw}\"; a digit target always means the numbered position, so address it by entry id (see `hermes auth list`)."
                        )),
                    );
                }
                return (None, None, Some(format!("No credential #{index}.")));
            }
        }
        if label_matches.len() == 1 {
            let (idx, entry) = label_matches[0];
            return (Some(idx), Some(entry.clone()), None);
        }
        if label_matches.len() > 1 {
            return (
                None,
                None,
                Some(format!("Ambiguous credential label \"{raw}\". Use the numeric index or entry id instead.")),
            );
        }
        (
            None,
            None,
            Some(format!("No credential matching \"{raw}\".")),
        )
    }

    /// Add an entry at the end; raises when the store did not keep the row.
    pub fn add_entry(
        &mut self,
        mut entry: PooledCredential,
    ) -> Result<PooledCredential, CredentialNotSavedError> {
        entry.priority = next_priority(&self.entries);
        entry.provider = self.provider.clone();
        entry.normalize_auth_type();
        self.entries.push(entry.clone());
        let saved = self.persist(&[], &[]).and_then(|_| {
            let Some(home) = self.home.as_ref() else {
                return Ok(());
            };
            let rows = read_credential_pool(home, Some(&self.provider))
                .map_err(|error| AppError::Config(error.to_string()))?;
            let present = rows
                .get(&self.provider)
                .is_some_and(|rows| rows.iter().any(|row| row.get("id").and_then(Value::as_str) == Some(entry.id.as_str())));
            if present {
                Ok(())
            } else {
                Err(AppError::Config(format!(
                    "The {} credential was not saved: {} does not contain it after the write, so nothing was added. Check that the file is writable, then run the command again.",
                    self.provider,
                    home.home.join("auth.json").display()
                )))
            }
        });
        if let Err(error) = saved {
            self.entries.retain(|e| e.id != entry.id);
            return Err(CredentialNotSavedError(error.to_string()));
        }
        Ok(entry)
    }

    // ── Persistence ─────────────────────────────────────────────────────────

    fn persist(
        &self,
        removed_ids: &[String],
        status_cleared_ids: &[String],
    ) -> Result<(), AppError> {
        let Some(home) = self.home.as_ref() else {
            return Ok(());
        };
        let rows: Vec<Map<String, Value>> =
            self.entries.iter().map(PooledCredential::to_dict).collect();
        persist_pool_entries(home, &self.provider, &rows, removed_ids, status_cleared_ids)?;
        Ok(())
    }

    pub fn save(&self) -> Result<(), AppError> {
        self.persist(&[], &[])
    }
}

fn available_len_hint(entries: &[PooledCredential]) -> usize {
    entries.len()
}

fn drop_available_first(available: Vec<PooledCredential>) -> Option<PooledCredential> {
    available.into_iter().next()
}

// ── Seeding and loading ────────────────────────────────────────────────────────

fn env_prefer_dotenv(home: Option<&ProfileHome>, name: &str) -> Option<String> {
    if let Some(home) = home {
        if let Ok(text) = fs::read_to_string(home.env_path()) {
            for line in text.lines() {
                let line = line.trim();
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                if key.trim() == name {
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    if !value.is_empty() {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env_binding_is_current(name: &str, token: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| value == token)
}

/// The public suffix of an `env:VAR` source, or None.
pub fn env_source_var(source: &str) -> Option<&str> {
    source
        .strip_prefix("env:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Hydrate reference-only env-backed rows from their live source.
pub fn hydrate_pool_rows(
    provider: &str,
    entries: &mut [PooledCredential],
    home: Option<&ProfileHome>,
) {
    for entry in entries {
        entry.provider = provider.to_string();
        entry.normalize_auth_type();
        if let Some(var) = env_source_var(&entry.source) {
            if let Some(value) = env_prefer_dotenv(home, var) {
                entry.access_token = value;
            }
        } else if entry.source == "manual" || entry.source.starts_with("manual:") {
            // Manual rows carry their own secret.
        } else if entry.source == "claude_code" && entry.access_token.is_empty() {
            if let Some(home_dir) = std::env::var_os("HOME") {
                let path = PathBuf::from(home_dir)
                    .join(".claude")
                    .join(".credentials.json");
                if let Ok(text) = fs::read_to_string(path) {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if let Some(token) = value
                            .pointer("/claudeAiOauth/accessToken")
                            .or_else(|| value.get("accessToken"))
                            .and_then(Value::as_str)
                        {
                            entry.access_token = token.to_string();
                        }
                        if let Some(refresh) = value
                            .pointer("/claudeAiOauth/refreshToken")
                            .or_else(|| value.get("refreshToken"))
                            .and_then(Value::as_str)
                        {
                            entry.refresh_token = Some(refresh.to_string());
                        }
                    }
                }
            }
        }
    }
}

fn upsert_entry(
    entries: &mut Vec<PooledCredential>,
    provider: &str,
    source: &str,
    mut payload: Map<String, Value>,
) -> bool {
    payload.insert("source".into(), Value::String(source.to_string()));
    let matching: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.source == source)
        .map(|(idx, _)| idx)
        .collect();
    let duplicates: Vec<usize> = matching.iter().skip(1).copied().collect();
    let had_duplicates = !duplicates.is_empty();
    if had_duplicates {
        for idx in duplicates.into_iter().rev() {
            entries.remove(idx);
        }
    }
    if matching.is_empty() {
        payload
            .entry("id")
            .or_insert_with(|| Value::String(random_id()));
        payload
            .entry("priority")
            .or_insert_with(|| json!(next_priority(entries)));
        let label = payload
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(source)
            .to_string();
        payload.insert("label".into(), Value::String(label));
        entries.push(PooledCredential::from_dict(provider, &payload));
        return true;
    }
    let existing_idx = matching[0];
    let existing = entries[existing_idx].clone();
    let incoming_token = payload.get("access_token").and_then(Value::as_str);
    let mut token_changed = incoming_token.is_some_and(|t| t != existing.access_token);
    if token_changed && existing.access_token.is_empty() {
        if let Some(known) = existing.extra.get("secret_fingerprint") {
            let fp = payload
                .get("access_token")
                .and_then(|v| fingerprint_secret_value(Some(v)));
            token_changed = fp.as_ref() != known.as_str().map(str::to_string).as_ref();
        }
    }
    let mut updated = existing.clone();
    let mut changed = false;
    for (key, value) in &payload {
        if matches!(key.as_str(), "id" | "priority") || value.is_null() {
            continue;
        }
        if key == "label" && !existing.label.is_empty() {
            continue;
        }
        match key.as_str() {
            "label" => {
                if let Some(v) = value.as_str() {
                    updated.label = v.to_string();
                    changed = true;
                }
            }
            "auth_type" => {
                if let Some(v) = value.as_str() {
                    updated.auth_type = v.to_string();
                    changed = true;
                }
            }
            "access_token" => {
                if let Some(v) = value.as_str() {
                    if updated.access_token != v {
                        updated.access_token = v.to_string();
                        changed = true;
                    }
                }
            }
            "refresh_token" => {
                let v = value.as_str().map(str::to_string);
                if updated.refresh_token != v {
                    updated.refresh_token = v;
                    changed = true;
                }
            }
            "base_url" => {
                let v = value.as_str().map(str::to_string);
                if updated.base_url != v {
                    updated.base_url = v;
                    changed = true;
                }
            }
            "auth_type_ignored" => {}
            _ => {
                if updated.extra.get(key) != Some(value) {
                    updated.extra.insert(key.clone(), value.clone());
                    changed = true;
                }
            }
        }
    }
    if token_changed && (existing.last_status.is_some() || existing.model_cooldowns.is_some()) {
        updated.last_status = None;
        updated.last_status_at = None;
        updated.last_error_code = None;
        updated.last_error_reason = None;
        updated.last_error_message = None;
        updated.last_error_reset_at = None;
        updated.model_cooldowns = None;
        updated.model_cooldown_kinds = None;
        changed = true;
    }
    updated.normalize_auth_type();
    if changed {
        entries[existing_idx] = updated;
    }
    changed || had_duplicates
}

fn seed_env_rows(
    provider: &str,
    entries: &mut Vec<PooledCredential>,
    home: Option<&ProfileHome>,
) -> bool {
    let mut changed = false;
    let mut candidates: Vec<String> = Vec::new();
    match provider {
        "openrouter" => {
            candidates.push("OPENROUTER_API_KEY".into());
            for n in 2..=9 {
                candidates.push(format!("OPENROUTER_API_KEY_{n}"));
            }
            for prefix in ["OPENROUTER_API_KEY_"] {
                for (key, value) in std::env::vars() {
                    if key.starts_with(prefix) && !candidates.contains(&key) && !value.is_empty() {
                        candidates.push(key);
                    }
                }
            }
        }
        "anthropic" => {
            candidates.extend([
                "ANTHROPIC_TOKEN".into(),
                "CLAUDE_CODE_OAUTH_TOKEN".into(),
                "ANTHROPIC_API_KEY".into(),
            ]);
        }
        _ => {}
    }
    for var in candidates {
        if let Some(value) = env_prefer_dotenv(home, &var) {
            let source = format!("env:{var}");
            let auth_type = if provider == "anthropic" && value.starts_with("sk-ant-oat") {
                AUTH_TYPE_OAUTH
            } else {
                AUTH_TYPE_API_KEY
            };
            let base_url = match provider {
                "openrouter" => Some(OPENROUTER_BASE_URL),
                "anthropic" => Some("https://api.anthropic.com".into()),
                _ => None,
            };
            let mut payload = Map::new();
            payload.insert("auth_type".into(), Value::String(auth_type.into()));
            payload.insert("access_token".into(), Value::String(value.clone()));
            payload.insert(
                "label".into(),
                Value::String(label_from_token(&value, &source)),
            );
            if let Some(url) = base_url {
                payload.insert("base_url".into(), Value::String(url.to_string()));
            }
            // Disk keeps only a reference; in memory carries the secret.
            changed |= upsert_entry(entries, provider, &source, payload);
        }
    }
    changed
}

fn seed_singleton_rows(
    provider: &str,
    entries: &mut Vec<PooledCredential>,
    store: &Map<String, Value>,
) -> bool {
    let Some(state) = store
        .get("providers")
        .and_then(|p| p.get(provider))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let tokens = state.get("tokens").and_then(Value::as_object);
    let access = tokens
        .and_then(|t| t.get("access_token"))
        .or_else(|| state.get("access_token"))
        .and_then(Value::as_str);
    let Some(access) = access.filter(|t| !t.trim().is_empty()) else {
        return false;
    };
    let source = match provider {
        "anthropic" => "hermes_pkce",
        "openai-codex" | "xai-oauth" => "device_code",
        "minimax-oauth" | "qwen-oauth" => "oauth",
        _ => return false,
    };
    let refresh = tokens
        .and_then(|t| t.get("refresh_token"))
        .or_else(|| state.get("refresh_token"))
        .and_then(Value::as_str);
    let base_url = state.get("base_url").and_then(Value::as_str);
    let mut payload = Map::new();
    payload.insert("auth_type".into(), Value::String(AUTH_TYPE_OAUTH.into()));
    payload.insert("access_token".into(), Value::String(access.to_string()));
    if let Some(refresh) = refresh {
        payload.insert("refresh_token".into(), Value::String(refresh.into()));
    }
    if let Some(url) = base_url {
        payload.insert("base_url".into(), Value::String(url.into()));
    }
    payload
        .entry("label")
        .or_insert_with(|| Value::String(label_from_token(access, source)));
    upsert_entry(entries, provider, source, payload)
}

/// Load the pool for *provider* from `auth.json`, seeding env and singleton sources.
pub fn load_pool(home: &ProfileHome, provider: &str) -> Result<CredentialPool, AppError> {
    let pool_data = read_credential_pool(home, Some(provider))?;
    let store = read_auth_store(home)?;
    let rows = pool_data.get(provider).cloned().unwrap_or_default();
    let mut entries: Vec<PooledCredential> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|row| PooledCredential::from_dict(provider, row))
        .collect();
    // Preserve existing rows on disk while hydrating the in-memory secrets.
    hydrate_pool_rows(provider, &mut entries, Some(home));
    let mut changed = seed_env_rows(provider, &mut entries, Some(home));
    changed |= seed_singleton_rows(provider, &mut entries, &store);
    entries.sort_by_key(|e| e.priority);
    let mut pool = CredentialPool::new(provider, entries).with_home(home.clone());
    let reordered = pool.normalize_priorities();
    if changed || reordered {
        let _ = pool.persist(&[], &[]);
    }
    Ok(pool)
}

/// Read a single provider's rows as hydrated `PooledCredential`s.
pub fn hydrate_stored_rows(
    home: &ProfileHome,
    provider: &str,
) -> Result<Vec<PooledCredential>, AppError> {
    let raw = read_credential_pool(home, Some(provider))?;
    let rows = raw.get(provider).cloned().unwrap_or_default();
    let mut entries: Vec<PooledCredential> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|row| PooledCredential::from_dict(provider, row))
        .collect();
    hydrate_pool_rows(provider, &mut entries, Some(home));
    entries.sort_by_key(|e| e.priority);
    Ok(entries)
}

/// Whether *token* is the live value of the `env:...` binding recorded as *source*.
pub fn current_env_binding(source: &str, token: &str) -> bool {
    env_source_var(source).is_some_and(|var| env_binding_is_current(var, token))
}

/// Mode: whether a provider's state is saved as nested `tokens` or flat.
pub fn provider_state_token(state: &Map<String, Value>) -> Option<String> {
    state
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .or_else(|| state.get("access_token"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Source-free snapshot without secrets for tests/telemetry.
pub fn pool_summary(pool: &CredentialPool) -> Value {
    Value::Array(
        pool.entries()
            .iter()
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "label": entry.label,
                    "source": entry.source,
                    "priority": entry.priority,
                    "status": entry.last_status,
                    "auth_type": entry.auth_type,
                    "request_count": entry.request_count,
                })
            })
            .collect(),
    )
}
