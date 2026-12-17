//! What `model.options` knows about subscription usage without waiting on the network.
//! Mirrors upstream `agent/account_usage_cache.py`.

use crate::credential_pool::{
    codex_principal_identity, env_source_var, now_seconds, read_auth_store, PooledCredential,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

// A picker opened again within this long reuses what it has; usage windows move in minutes, not seconds.
pub const REFRESH_AFTER_S: f64 = 120.0;
// A snapshot older than this renders as state `unknown` instead of a confident gauge.
pub const SNAPSHOT_STALE_AFTER_S: f64 = 15.0 * 60.0;
// After a failed or throttled refresh, the last good reading of the single-account slot is still
// shown as a dated reference (never as a live gauge) for at most this long.
pub const LAST_KNOWN_MAX_AGE_S: f64 = 6.0 * 3600.0;

pub const AMBIGUOUS: &str = "ambiguous";
pub const UNCAPTURED: &str = "";

/// Built-in usage fetchers available in the crate.
pub const BUILTIN_USAGE_FETCHERS: &[&str] = &["openai-codex", "anthropic", "openrouter"];

/// One normalized usage window (mirrors `AccountUsageWindow`).
#[derive(Clone, Debug, PartialEq)]
pub struct AccountUsageWindow {
    pub label: String,
    pub used_percent: Option<f64>,
    pub reset_at: Option<f64>,
    pub detail: Option<String>,
}

impl AccountUsageWindow {
    pub fn new(label: impl Into<String>, used_percent: Option<f64>, reset_at: Option<f64>) -> Self {
        Self {
            label: label.into(),
            used_percent,
            reset_at,
            detail: None,
        }
    }
}

/// One account usage reading (mirrors `AccountUsageSnapshot`).
#[derive(Clone, Debug, PartialEq)]
pub struct AccountUsageSnapshot {
    pub provider: String,
    pub source: String,
    pub fetched_at: f64,
    pub title: String,
    pub plan: Option<String>,
    pub windows: Vec<AccountUsageWindow>,
    pub details: Vec<String>,
    pub unavailable_reason: Option<String>,
    pub identity: Option<String>,
    pub raw: Option<Map<String, Value>>,
    pub available: bool,
}

impl AccountUsageSnapshot {
    pub fn new(
        provider: impl Into<String>,
        fetched_at: f64,
        windows: Vec<AccountUsageWindow>,
    ) -> Self {
        Self {
            provider: provider.into(),
            source: String::new(),
            fetched_at,
            title: "Account limits".into(),
            plan: None,
            windows,
            details: Vec::new(),
            unavailable_reason: None,
            identity: None,
            raw: None,
            available: true,
        }
    }

    pub fn unavailable(
        provider: impl Into<String>,
        fetched_at: f64,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            source: String::new(),
            fetched_at,
            title: "Account limits".into(),
            plan: None,
            windows: Vec::new(),
            details: Vec::new(),
            unavailable_reason: Some(reason.into()),
            identity: None,
            raw: None,
            available: false,
        }
    }
}

/// Cache slot key: `(home, provider, identity_id, endpoint_hash)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UsageKey {
    pub home: String,
    pub provider: String,
    pub identity_id: String,
    pub endpoint: String,
}

#[derive(Default)]
struct CacheState {
    snapshots: BTreeMap<UsageKey, AccountUsageSnapshot>,
    started: BTreeMap<UsageKey, f64>,
    last_try: BTreeMap<UsageKey, f64>,
    rate_limited_until: BTreeMap<UsageKey, f64>,
    inflight: BTreeSet<UsageKey>,
    failed: BTreeMap<UsageKey, f64>,
}

static CACHE: LazyLock<Mutex<CacheState>> = LazyLock::new(|| Mutex::new(CacheState::default()));

fn cache() -> std::sync::MutexGuard<'static, CacheState> {
    CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clear all slots (tests / profile teardown).
pub fn clear_account_usage_cache() {
    let mut state = cache();
    *state = CacheState::default();
}

pub fn hermes_home_key(home: &crate::home::ProfileHome) -> String {
    home.home.to_string_lossy().to_string()
}

/// Slot key for a usage reading.
pub fn key(
    home_key: &str,
    provider: &str,
    identity_id: Option<&str>,
    base_url: Option<&str>,
) -> UsageKey {
    UsageKey {
        home: home_key.to_string(),
        provider: provider.trim().to_ascii_lowercase(),
        identity_id: identity_id.unwrap_or("").trim().to_string(),
        endpoint: crate::allowance::endpoint_id(provider, base_url),
    }
}

/// Whether *provider* can report usage windows at all.
pub fn has_account_usage(provider: &str) -> bool {
    BUILTIN_USAGE_FETCHERS.contains(&provider.trim().to_ascii_lowercase().as_str())
}

/// Stable non-secret account id of one pool entry.
pub fn identity_id_for(provider: &str, entry: &PooledCredential) -> String {
    let token = entry.runtime_api_key();
    let token = token.trim();
    if token.is_empty() {
        return format!("entry:{}", entry.id);
    }
    token_identity(provider, token)
}

/// Stable non-secret identity for one token.
pub fn token_identity(provider: &str, token: &str) -> String {
    if provider == "openai-codex" {
        if let Some((account, principal)) = codex_principal_identity(token) {
            return format!("codex:{account}:{principal}");
        }
    }
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("fp:{}", &hex[..16])
}

/// Non-secret single-login identity, re-read after env reloads and external sign-ins.
pub fn login_id(home: &crate::home::ProfileHome, provider: &str) -> Option<String> {
    let provider = provider.trim().to_ascii_lowercase();
    if provider == "anthropic" {
        return crate::allowance::anthropic_usage_token(home, None, false)
            .map(|token| token_identity(&provider, &token))
            .or_else(|| Some(AMBIGUOUS.to_string()));
    }
    let rows = crate::credential_pool::read_credential_pool(home, Some(&provider)).ok()?;
    let rows = rows.get(&provider).cloned().unwrap_or_default();
    if rows.len() > 1 {
        return Some(AMBIGUOUS.to_string());
    }
    let Some(row) = rows.first().and_then(Value::as_object) else {
        if provider == "openai-codex" {
            let store = read_auth_store(home).ok()?;
            let token = store
                .get("providers")
                .and_then(|p| p.get("openai-codex"))
                .and_then(|s| s.get("tokens"))
                .and_then(|t| t.get("access_token"))
                .and_then(Value::as_str)?;
            return Some(token_identity(&provider, token));
        }
        let env_name = match provider.as_str() {
            "openrouter" => "OPENROUTER_API_KEY",
            "xai-oauth" => "XAI_API_KEY",
            _ => return None,
        };
        let token = env_prefer(home, env_name)?;
        return Some(token_identity(&provider, &token));
    };
    let mut entry = PooledCredential::from_dict(&provider, row);
    if let Some(var) = env_source_var(&entry.source) {
        let Some(token) = env_prefer(home, var) else {
            return Some(AMBIGUOUS.to_string());
        };
        return Some(token_identity(&provider, &token));
    }
    entry.provider = provider.clone();
    if entry.runtime_api_key().trim().is_empty() {
        return Some(AMBIGUOUS.to_string());
    }
    Some(identity_id_for(&provider, &entry))
}

fn env_prefer(home: &crate::home::ProfileHome, name: &str) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(home.env_path()) {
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
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Read exactly the supplied session/pool slot, or preview the profile's current route.
pub fn reading_key(
    home: &crate::home::ProfileHome,
    provider: &str,
    identity_id: Option<&str>,
    base_url: Option<&str>,
) -> UsageKey {
    let home_key = hermes_home_key(home);
    if identity_id.is_some() {
        return key(&home_key, provider, identity_id, base_url);
    }
    let endpoint = base_url.map(str::to_string).or_else(|| {
        crate::allowance::ambient_endpoint(home, provider)
            .ok()
            .flatten()
    });
    match login_id(home, provider) {
        Some(login) => key(&home_key, provider, Some(&login), endpoint.as_deref()),
        None if matches!(
            provider.trim().to_ascii_lowercase().as_str(),
            "openrouter" | "openai-codex"
        ) =>
        {
            key(&home_key, provider, Some(AMBIGUOUS), endpoint.as_deref())
        }
        None => key(&home_key, provider, None, endpoint.as_deref()),
    }
}

/// Land the result under the fetched credential, never another login selected mid-fetch.
pub fn remember_account_usage(
    home: &crate::home::ProfileHome,
    provider: Option<&str>,
    snapshot: Option<&AccountUsageSnapshot>,
    identity_id: Option<&str>,
    base_url: Option<&str>,
    started_monotonic: Option<f64>,
    login_id: Option<&str>,
) -> bool {
    let Some(provider) = provider.filter(|p| !p.trim().is_empty()) else {
        return false;
    };
    let Some(snapshot) = snapshot else {
        return false;
    };
    if !snapshot.available || snapshot.windows.is_empty() {
        return false;
    }
    let started = started_monotonic.unwrap_or_else(now_seconds);
    let captured_login = match login_id {
        None => self::login_id(home, provider),
        Some(value) => Some(value.to_string()),
    };
    let account = snapshot
        .identity
        .clone()
        .or_else(|| identity_id.map(str::to_string))
        .or(captured_login);
    let Some(account) = account.filter(|a| a != AMBIGUOUS) else {
        return false;
    };
    let slot = key(&hermes_home_key(home), provider, Some(&account), base_url);
    let mut state = cache();
    if state
        .started
        .get(&slot)
        .is_some_and(|existing| *existing > started)
    {
        return false;
    }
    state.snapshots.insert(slot.clone(), snapshot.clone());
    state.started.insert(slot.clone(), started);
    if state
        .failed
        .get(&slot)
        .is_some_and(|failed| *failed <= started)
    {
        state.failed.remove(&slot);
    }
    true
}

/// Use the same account slot whether the login is alone or one member of a pool.
pub fn cached_account_usage(
    home: &crate::home::ProfileHome,
    provider: &str,
    identity_id: Option<&str>,
    base_url: Option<&str>,
    session: bool,
) -> Option<AccountUsageSnapshot> {
    let slot = reading_key(home, provider, identity_id, base_url);
    if slot.identity_id == AMBIGUOUS {
        return None;
    }
    let state = cache();
    if identity_id.is_some() && !session && state.failed.contains_key(&slot) {
        return None;
    }
    state.snapshots.get(&slot).cloned()
}

#[derive(Clone, Debug, PartialEq)]
pub struct LastKnownUsage {
    pub snapshot: AccountUsageSnapshot,
    /// `"throttled"` or `"failed"`.
    pub reason: String,
    /// Wall clock of the next background refresh the cache will allow.
    pub retry_at: f64,
}

/// A dated reference for display only when a later refresh failed and the reading is not too old.
pub fn last_known_account_usage(
    home: &crate::home::ProfileHome,
    provider: &str,
    snapshot: Option<&AccountUsageSnapshot>,
    identity_id: Option<&str>,
    base_url: Option<&str>,
) -> Option<LastKnownUsage> {
    let snapshot = snapshot?;
    let slot = reading_key(home, provider, identity_id, base_url);
    let now = now_seconds();
    let (failed, limited_until, retry_mono) = {
        let state = cache();
        let failed = *state.failed.get(&slot)?;
        if failed <= *state.started.get(&slot).unwrap_or(&f64::NEG_INFINITY) {
            return None;
        }
        let limited_until = *state
            .rate_limited_until
            .get(&slot)
            .unwrap_or(&f64::NEG_INFINITY);
        let last_try = *state.last_try.get(&slot).unwrap_or(&f64::NEG_INFINITY);
        (
            failed,
            limited_until,
            (last_try + REFRESH_AFTER_S).max(limited_until),
        )
    };
    let age = now - snapshot.fetched_at;
    if !age.is_finite() || age < 0.0 || age > LAST_KNOWN_MAX_AGE_S {
        return None;
    }
    Some(LastKnownUsage {
        snapshot: snapshot.clone(),
        reason: if limited_until >= failed {
            "throttled"
        } else {
            "failed"
        }
        .to_string(),
        retry_at: now + (retry_mono - now).max(0.0),
    })
}

/// Whether the latest background refresh failed after the cached snapshot's fetch started.
pub fn account_usage_refresh_failed(
    home: &crate::home::ProfileHome,
    provider: &str,
    identity_id: Option<&str>,
    base_url: Option<&str>,
) -> bool {
    let slot = reading_key(home, provider, identity_id, base_url);
    let state = cache();
    let Some(failed) = state.failed.get(&slot) else {
        return false;
    };
    now_seconds() - *failed <= SNAPSHOT_STALE_AFTER_S
        && *failed > *state.started.get(&slot).unwrap_or(&f64::NEG_INFINITY)
}

/// True when the snapshot is too old to render as a live gauge.
pub fn snapshot_is_stale(snapshot: Option<&AccountUsageSnapshot>) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    let age = now_seconds() - snapshot.fetched_at;
    !age.is_finite() || age < 0.0 || age > SNAPSHOT_STALE_AFTER_S
}

/// Take the refresh right unless one is inflight, tried too recently, or rate-limited.
pub fn claim_refresh(slot: &UsageKey, now: f64) -> bool {
    let mut state = cache();
    if state.inflight.contains(slot) {
        return false;
    }
    if now - *state.last_try.get(slot).unwrap_or(&f64::NEG_INFINITY) < REFRESH_AFTER_S {
        return false;
    }
    if now
        < *state
            .rate_limited_until
            .get(slot)
            .unwrap_or(&f64::NEG_INFINITY)
    {
        return false;
    }
    state.inflight.insert(slot.clone());
    state.last_try.insert(slot.clone(), now);
    true
}

/// Record that *provider* answered 429: do not re-poll the slot before `retry_after_s`.
pub fn note_rate_limited(
    home: &crate::home::ProfileHome,
    provider: &str,
    retry_after_s: f64,
    identity_id: Option<&str>,
    started_monotonic: Option<f64>,
    base_url: Option<&str>,
) {
    let now = now_seconds();
    let deadline = now + retry_after_s.max(0.0);
    let started = started_monotonic.unwrap_or(now);
    let home_key = hermes_home_key(home);
    let legacy = key(&home_key, provider, None, base_url);
    let account = key(&home_key, provider, identity_id, base_url);
    let mut state = cache();
    for slot in [legacy, account.clone()] {
        let entry = state.rate_limited_until.entry(slot).or_insert(0.0);
        if deadline > *entry {
            *entry = deadline;
        }
    }
    if started > *state.started.get(&account).unwrap_or(&0.0) {
        let entry = state.failed.entry(account).or_insert(0.0);
        if started > *entry {
            *entry = started;
        }
    }
}

/// Release the refresh right, leaving the attempt recorded.
pub fn release_refresh(slot: &UsageKey) {
    cache().inflight.remove(slot);
}

/// Persist a failure timestamp for a claimed refresh that raised or returned no windows.
pub fn note_refresh_failed(slot: &UsageKey, started: f64) {
    let mut state = cache();
    if started > *state.started.get(slot).unwrap_or(&0.0) {
        let entry = state.failed.entry(slot.clone()).or_insert(0.0);
        if started > *entry {
            *entry = started;
        }
    }
}

/// Record the start of a fetch; returns false when a later fetch already landed.
pub fn begin_fetch(slot: &UsageKey, started: f64) -> bool {
    let mut state = cache();
    if state
        .started
        .get(slot)
        .is_some_and(|existing| *existing > started)
    {
        return false;
    }
    state.last_try.insert(slot.clone(), started);
    true
}

/// Providers that can currently report usage: built-in fetchers plus declared hooks.
pub fn usage_capable_providers(providers: &[String], hooks: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for provider in providers.iter().chain(hooks.iter()) {
        let slug = provider.trim().to_ascii_lowercase();
        if !slug.is_empty() && has_account_usage(&slug) && seen.insert(slug.clone()) {
            out.push(slug);
        }
    }
    out
}

/// Wire summary of a snapshot without secrets (for `session.account_usage` style payloads).
pub fn snapshot_to_json(snapshot: &AccountUsageSnapshot) -> Value {
    let windows: Vec<Value> = snapshot
        .windows
        .iter()
        .map(|window| {
            json!({
                "label": window.label,
                "used_percent": window.used_percent,
                "reset_at": window.reset_at,
                "detail": window.detail,
            })
        })
        .collect();
    json!({
        "provider": snapshot.provider,
        "source": snapshot.source,
        "fetched_at": snapshot.fetched_at,
        "title": snapshot.title,
        "plan": snapshot.plan,
        "windows": windows,
        "details": snapshot.details,
        "unavailable_reason": snapshot.unavailable_reason,
        "identity": snapshot.identity,
        "available": snapshot.available,
    })
}
