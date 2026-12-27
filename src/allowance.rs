//! Internal binding between a live inference route and its allowance.
//! Mirrors upstream `agent/allowance/{route,anthropic,__init__}.py`.

use crate::credential_pool::{
    credential_pool_entry_serves_endpoint, eligible_pool_entries, get_pool_strategy_from_config,
    hydrate_stored_rows, norm_url, pick_pool_entry, PooledCredential, DEFAULT_CODEX_BASE_URL,
    OPENROUTER_BASE_URL, STRATEGY_FILL_FIRST,
};
use crate::home::ProfileHome;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ANTHROPIC_API_BASE: &str = "https://api.anthropic.com";
pub const DEFAULT_NOUS_INFERENCE_URL: &str = "https://inference-api.nousresearch.com";

/// Canonical defaults share the legacy slot. Hash other endpoints (URLs can contain secrets).
pub fn endpoint_id(provider: &str, base_url: Option<&str>) -> String {
    let mut url = base_url
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if url.is_empty() || (provider == "openrouter" && url == OPENROUTER_BASE_URL) {
        return String::new();
    }
    if provider == "openai-codex" {
        url = codex_backend_url(&url);
        if url == codex_backend_url(DEFAULT_CODEX_BASE_URL) {
            return String::new();
        }
    }
    if provider == "anthropic"
        && (url == ANTHROPIC_API_BASE || url == format!("{ANTHROPIC_API_BASE}/v1"))
    {
        return String::new();
    }
    let digest = Sha256::digest(url.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Canonical Codex backend base URL (`<host>/backend-api/codex`).
pub fn codex_backend_url(url: &str) -> String {
    let mut trimmed = url.trim().trim_end_matches('/').to_string();
    for suffix in ["/responses", "/chat/completions"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            trimmed = stripped.trim_end_matches('/').to_string();
        }
    }
    if trimmed.ends_with("/backend-api/codex") {
        return trimmed;
    }
    if let Some(prefix) = trimmed.strip_suffix("/backend-api") {
        return format!("{prefix}/backend-api/codex");
    }
    if trimmed.ends_with("chatgpt.com") || trimmed.ends_with("chatgpt.com:443") {
        return format!("{trimmed}/backend-api/codex");
    }
    trimmed
}

fn env_prefer(home: Option<&ProfileHome>, name: &str) -> Option<String> {
    if let Some(home) = home {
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
    }
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn stored_singleton_state(
    home: &ProfileHome,
    provider: &str,
) -> Option<serde_json::Map<String, Value>> {
    let store = crate::credential_pool::read_auth_store(home).ok()?;
    store
        .get("providers")
        .and_then(|p| p.get(provider))
        .and_then(Value::as_object)
        .cloned()
}

fn state_access_token(state: &serde_json::Map<String, Value>) -> Option<&str> {
    state
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .or_else(|| state.get("access_token"))
        .and_then(Value::as_str)
}

/// Preview the same single-entry route as inference, never load/select a live pool.
pub fn ambient_endpoint(home: &ProfileHome, provider: &str) -> Result<Option<String>, String> {
    if provider != "openrouter" && provider != "openai-codex" {
        return Ok(None);
    }
    let rows = crate::credential_pool::read_credential_pool(home, Some(provider))
        .map_err(|error| error.to_string())?;
    let rows = rows.get(provider).cloned().unwrap_or_default();
    let entry = if rows.len() == 1 {
        let mut entries = hydrate_stored_rows(home, provider).map_err(|error| error.to_string())?;
        entries.sort_by_key(|e| e.priority);
        entries.into_iter().next()
    } else {
        None
    };
    if provider == "openai-codex" {
        let base = entry
            .as_ref()
            .and_then(|e| e.runtime_base_url())
            .unwrap_or_else(|| DEFAULT_CODEX_BASE_URL.to_string());
        return Ok(Some(codex_backend_url(&base)));
    }
    let (key, base) = openrouter_usage_route(home, entry.as_ref())?;
    if key.is_none() {
        return Err("Unconfirmed OpenRouter grant".to_string());
    }
    Ok(Some(base))
}

/// OpenRouter usage route `(api_key, base_url)`.
pub fn openrouter_usage_route(
    home: &ProfileHome,
    entry: Option<&PooledCredential>,
) -> Result<(Option<String>, String), String> {
    let base = entry
        .and_then(|e| e.runtime_base_url())
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| {
            env_prefer(Some(home), "OPENROUTER_BASE_URL")
                .unwrap_or_else(|| OPENROUTER_BASE_URL.to_string())
        });
    let base = norm_url(Some(&base));
    let key = match entry {
        Some(entry) => {
            let token = entry.runtime_api_key();
            (!token.trim().is_empty()).then_some(token)
        }
        None => env_prefer(Some(home), "OPENROUTER_API_KEY"),
    };
    // A confirmed grant requires a native endpoint.
    if endpoint_id("openrouter", Some(&base)).is_empty() {
        Ok((key, base))
    } else if entry.is_none() {
        Ok((None, base))
    } else {
        Ok((None, base))
    }
}

/// Do not infer a singleton grant's destination from a profile-wide override.
pub fn native_ambient_route(home: &ProfileHome, provider: &str) -> bool {
    match ambient_endpoint(home, provider) {
        Ok(Some(base)) => endpoint_id(provider, Some(&base)).is_empty(),
        _ => false,
    }
}

fn native_grant(home: &ProfileHome, provider: &str, token: &str) -> bool {
    if provider == "openrouter" {
        let key = env_prefer(Some(home), "OPENROUTER_API_KEY");
        let base = env_prefer(Some(home), "OPENROUTER_BASE_URL")
            .unwrap_or_else(|| OPENROUTER_BASE_URL.to_string());
        return key.as_deref() == Some(token) && endpoint_id(provider, Some(&base)).is_empty();
    }
    if provider == "openai-codex" {
        let Some(state) = stored_singleton_state(home, provider) else {
            return false;
        };
        let base = state.get("base_url").and_then(Value::as_str);
        return state_access_token(&state) == Some(token) && endpoint_id(provider, base).is_empty();
    }
    false
}

fn pool_grant(
    home: &ProfileHome,
    provider: &str,
    endpoint: &str,
    token: &str,
    row: &serde_json::Map<String, Value>,
) -> bool {
    let source = row.get("source").and_then(Value::as_str).unwrap_or("");
    let base = row.get("base_url").and_then(Value::as_str);
    if endpoint_id(provider, base) != endpoint {
        return false;
    }
    if source == "manual" || source.starts_with("manual:") {
        return row.get("access_token").and_then(Value::as_str) == Some(token);
    }
    // Resolver-seeded grants are native only.
    if !endpoint.is_empty() || base.is_none_or(|b| b.trim().is_empty()) {
        return false;
    }
    if provider == "openai-codex" {
        return source == "device_code"
            && row.get("auth_type").and_then(Value::as_str) == Some("oauth")
            && row.get("access_token").and_then(Value::as_str) == Some(token);
    }
    if provider != "openrouter" || row.get("auth_type").and_then(Value::as_str) != Some("api_key") {
        return false;
    }
    if !is_openrouter_env_source(source) {
        return false;
    }
    let binding = env_prefer(Some(home), source.trim_start_matches("env:"));
    let native_base = env_prefer(Some(home), "OPENROUTER_BASE_URL")
        .unwrap_or_else(|| OPENROUTER_BASE_URL.to_string());
    binding.as_deref() == Some(token)
        && !token.trim().is_empty()
        && endpoint_id(provider, Some(&native_base)).is_empty()
}

pub fn is_openrouter_env_source(source: &str) -> bool {
    let Some(var) = source.strip_prefix("env:") else {
        return false;
    };
    if var == "OPENROUTER_API_KEY" {
        return true;
    }
    let Some(suffix) = var.strip_prefix("OPENROUTER_API_KEY_") else {
        return false;
    };
    !suffix.is_empty()
        && !suffix.starts_with('0')
        && suffix.chars().all(|c| c.is_ascii_digit())
        && suffix.parse::<u32>().is_ok_and(|n| n >= 2)
}

fn is_https_no_secret(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && !authority.starts_with(':')
}

/// A resumed route can override either endpoint. Prove the pair in both directions.
pub fn destination_bound(
    home: &ProfileHome,
    provider: &str,
    base_url: Option<&str>,
    token: &str,
) -> bool {
    let url = base_url
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if token.is_empty() || !is_https_no_secret(&url) {
        return false;
    }
    let endpoint = endpoint_id(provider, Some(&url));
    // No configured destination mirror store in this crate; only pool/native grants prove it.
    let Ok(rows) = crate::credential_pool::read_credential_pool(home, Some(provider)) else {
        return false;
    };
    let rows = rows.get(provider).cloned().unwrap_or_default();
    if rows
        .iter()
        .filter_map(Value::as_object)
        .any(|row| pool_grant(home, provider, &endpoint, token, row))
    {
        return true;
    }
    endpoint.is_empty() && native_grant(home, provider, token)
}

/// Whether a token looks like a Claude OAuth token.
pub fn is_oauth_token(token: &str) -> bool {
    token.starts_with("sk-ant-oat")
}

pub fn is_native_anthropic_host(base_url: Option<&str>) -> bool {
    let url = norm_url(base_url);
    if url.is_empty() {
        return true;
    }
    endpoint_id("anthropic", Some(&url)).is_empty()
}

/// Whether a row's token should be skipped because it is at/near expiry.
pub fn row_is_expiring(row: &PooledCredential, unreadable: bool) -> bool {
    let now = crate::credential_pool::now_seconds();
    if let Some(ms) = row.expires_at_ms {
        let secs = ms as f64 / 1000.0;
        return secs - now <= 300.0;
    }
    if let Some(raw) = row.expires_at.as_deref() {
        if let Some(ts) =
            crate::credential_pool::parse_absolute_timestamp(Some(&Value::String(raw.to_string())))
        {
            return ts - now <= 300.0;
        }
    }
    if let Some(last) = row.last_refresh.as_deref() {
        if let Some(ts) =
            crate::credential_pool::parse_absolute_timestamp(Some(&Value::String(last.to_string())))
        {
            // Claude Code OAuth tokens last ~8h; treat older than 7.5h as expiring.
            return now - ts > 7.5 * 3600.0;
        }
    }
    unreadable && row.source == "claude_code"
}

/// A rotating pool or a spent rotation window cannot be attested by a single fetch.
pub fn entry_rotation_is_spent(row: &PooledCredential) -> bool {
    if row.source == "claude_code" {
        let Some(last) = row.last_refresh.as_deref() else {
            return false;
        };
        let Some(ts) = crate::credential_pool::parse_absolute_timestamp(Some(&Value::String(
            last.to_string(),
        ))) else {
            return false;
        };
        return crate::credential_pool::now_seconds() - ts > 8.0 * 3600.0;
    }
    false
}

/// Detached snapshot of the Anthropic pool (no writes, no counters).
pub fn anthropic_usage_rows(home: &ProfileHome) -> Result<Vec<PooledCredential>, String> {
    hydrate_stored_rows(home, "anthropic").map_err(|error| error.to_string())
}

/// Preview the pool first, including API keys, then the native runtime fallback.
/// Never picks a different login across a rotating pool or model bench.
pub fn anthropic_usage_token(
    home: &ProfileHome,
    rows: Option<&[PooledCredential]>,
    refresh: bool,
) -> Option<String> {
    let owned;
    let entries: &[PooledCredential] = match rows {
        Some(rows) => rows,
        None => {
            owned = anthropic_usage_rows(home).ok()?;
            &owned
        }
    };
    // Any active model cooldown anywhere in the pool blocks a provider-wide reading.
    if entries
        .iter()
        .any(|row| row.model_cooldowns.as_ref().is_some_and(|m| !m.is_empty()))
    {
        return None;
    }
    let available = eligible_pool_entries(entries, None, None);
    let strategy = get_pool_strategy_from_config(None, "anthropic");
    if available.len() > 1 && strategy != STRATEGY_FILL_FIRST {
        return None;
    }
    if available.is_empty() {
        // Don't revive a benched login via a second source when the entire pool is unavailable.
        if entries.is_empty() {
            return env_prefer(Some(home), "ANTHROPIC_TOKEN")
                .or_else(|| env_prefer(Some(home), "CLAUDE_CODE_OAUTH_TOKEN"))
                .or_else(|| env_prefer(Some(home), "ANTHROPIC_API_KEY"));
        }
        return None;
    }
    let entry = pick_pool_entry(&available, &strategy)?;
    if !is_native_anthropic_host(entry.runtime_base_url().as_deref())
        || entry_rotation_is_spent(&entry)
    {
        return None;
    }
    if entry.source == "claude_code" {
        if !refresh && row_is_expiring(&entry, true) {
            return None;
        }
        return Some(entry.runtime_api_key());
    }
    if !refresh && row_is_expiring(&entry, true) {
        return None;
    }
    Some(entry.runtime_api_key())
}

pub fn resolve_anthropic_usage_token(home: &ProfileHome) -> Option<String> {
    anthropic_usage_token(home, None, true)
}

/// Server-only snapshot; an unprovable live route is distinct from an ambient picker.
#[derive(Clone)]
pub struct SessionUsageRoute {
    pub provider: String,
    base_url: String,
    credential: String,
    default_query: bool,
}

impl std::fmt::Debug for SessionUsageRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Upstream marks base_url and credential repr=False: the snapshot is server-only.
        f.debug_struct("SessionUsageRoute")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl SessionUsageRoute {
    /// Never coerce a token provider into telemetry.
    pub fn capture(
        provider: &str,
        base_url: Option<&str>,
        credential: Option<&str>,
        default_query: bool,
    ) -> Self {
        let url = base_url
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_string();
        let key = if default_query {
            String::new()
        } else {
            credential.unwrap_or("").trim().to_string()
        };
        Self {
            provider: provider.trim().to_ascii_lowercase(),
            base_url: url,
            credential: key,
            default_query,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn credential(&self) -> &str {
        &self.credential
    }

    pub fn is_default_query(&self) -> bool {
        self.default_query
    }

    pub fn proven(&self, home: &ProfileHome) -> bool {
        if self.credential.is_empty() || self.base_url.is_empty() {
            return false;
        }
        let Some((scheme, host, port, has_userinfo, has_query, has_fragment)) =
            split_url(&self.base_url)
        else {
            return false;
        };
        if host.is_empty()
            || !matches!(scheme.as_str(), "http" | "https")
            || has_userinfo
            || has_query
            || has_fragment
            || port == Some(0)
        {
            return false;
        }
        if self.provider == "anthropic" {
            return endpoint_id(&self.provider, Some(&self.base_url)).is_empty()
                && is_oauth_token(&self.credential);
        }
        if self.provider == "nous" {
            // Local Nous Portal support is removed; never treat legacy credentials as a local route.
            return false;
        }
        (self.provider == "openrouter" || self.provider == "openai-codex")
            && destination_bound(home, &self.provider, Some(&self.base_url), &self.credential)
    }

    /// Portal usage is never fetched with an arbitrary agent key. Require the same stored grant.
    pub fn matches_portal(&self, home: &ProfileHome) -> bool {
        let Some(state) = stored_singleton_state(home, "nous") else {
            return false;
        };
        let endpoint = state
            .get("inference_base_url")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_NOUS_INFERENCE_URL)
            .trim_end_matches('/')
            .to_string();
        let matches_key = state.get("agent_key").and_then(Value::as_str)
            == Some(self.credential.as_str())
            || state.get("access_token").and_then(Value::as_str) == Some(self.credential.as_str());
        !self.credential.is_empty() && matches_key && self.base_url == endpoint
    }
}

/// Minimal URL splitter: `(scheme, host, port, has_userinfo, has_query, has_fragment)`.
fn split_url(url: &str) -> Option<(String, String, Option<u16>, bool, bool, bool)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path_and_rest) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let has_userinfo = authority.contains('@');
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            Some(p.parse::<u16>().ok()?)
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (host, port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), Some(p.parse::<u16>().ok()?))
            }
            Some(_) => return None,
            None => (host_port.to_string(), None),
        }
    };
    let has_query = path_and_rest.contains('?');
    let has_fragment = path_and_rest.contains('#');
    Some((scheme, host, port, has_userinfo, has_query, has_fragment))
}

/// Whether a pool entry serves the route.
pub fn entry_serves_route(entry: &PooledCredential, base_url: &str) -> bool {
    credential_pool_entry_serves_endpoint(entry, base_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_url_basics() {
        assert_eq!(
            split_url("https://example.com:8443/v1?q=1"),
            Some((
                "https".into(),
                "example.com".into(),
                Some(8443),
                false,
                true,
                false
            ))
        );
        assert!(split_url("https://user:pw@example.com").unwrap().3);
        assert!(split_url("https://example.com?x").unwrap().4);
    }
}
