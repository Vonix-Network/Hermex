//! Runtime provider resolution for every hosted provider in the catalog.
//!
//! The deterministic `default_provider_registry()` (mock/custom/anthropic/gemini/
//! ollama/openai-responses, loopback-only) stays the fixture contract for tests.
//! Real CLI/desktop/gateway turns resolve through this module instead: providers
//! are looked up in `assets/provider_catalog.json`, credentials come from the
//! selected profile (`.env`, `auth.json`, credential pool, process env), and the
//! wire protocol follows the catalog `api_mode` over verified TLS for `https://`
//! endpoints. Codex OAuth tokens are refreshed through the shared resolver.

use super::api_mode::{ApiMode, ApiModeProvider};
use super::auth::{
    oauth_client_id_from_env, AuthFileStore, Environment, HttpOAuthTransport, MapEnvironment,
    ProviderFamily, ResolvedCredential, StoredCredentialSource, CODEX_OAUTH_CLIENT_ID_ENV,
    MODEL_API_KEY_ENV,
};
use super::plugin::{CodexCredentialResolver, ProviderAuthResolver, CODEX_PROVIDER};
use super::{catalog, LocalOpenAiProvider, Provider, ProviderRoute};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use std::time::Duration;

/// Provider-name aliases accepted on the command line and in config.
const RUNTIME_ALIASES: &[(&str, &str)] = &[
    ("openai", "openai-api"),
    ("codex", "openai-codex"),
    ("chatgpt", "openai-codex"),
    ("openai_codex", "openai-codex"),
    ("claude", "anthropic"),
    ("google", "gemini"),
    ("google-gemini", "gemini"),
    ("google-ai-studio", "gemini"),
    ("grok", "xai"),
    ("glm", "zai"),
    ("z-ai", "zai"),
    ("moonshot", "kimi-coding"),
];

/// Default timeout for one hosted provider request.
pub const RUNTIME_PROVIDER_TIMEOUT: Duration = Duration::from_secs(120);

pub fn canonical_provider(provider: &str) -> String {
    let lowered = provider.trim().to_ascii_lowercase();
    RUNTIME_ALIASES
        .iter()
        .find(|(alias, _)| *alias == lowered)
        .map(|(_, canonical)| (*canonical).to_owned())
        .unwrap_or(lowered)
}

/// Clear migration guidance for local providers Hermex deliberately does not host.
pub fn removed_provider_message(provider: &str) -> Option<&'static str> {
    let canonical = canonical_provider(provider);
    match canonical.as_str() {
        "nous" | "nous-portal" | "nous_portal" | "nousresearch" | "nous-research" => Some(
            "Nous Portal is not available in local Hermex. Connect to a remote Hermes instance that owns Nous Portal auth and models. (Hermex Router is coming soon.)",
        ),
        "hermex-router" | "hermex_router" => Some(
            "Hermex Router is coming soon and is not available yet. Local Nous Portal support has been removed; use a remote Hermes instance for Nous Portal models.",
        ),
        _ => None,
    }
}

/// Resolve a provider slug (or alias) to its catalog row.
pub fn catalog_entry(provider: &str) -> Option<&'static catalog::ProviderEntry> {
    catalog::find(&canonical_provider(provider))
}

/// True when this provider id can be resolved at runtime (deterministic
/// providers included).
pub fn supports(provider: &str) -> bool {
    let canonical = canonical_provider(provider);
    if removed_provider_message(&canonical).is_some() {
        return false;
    }
    matches!(canonical.as_str(), "mock" | "custom") || catalog::find(&canonical).is_some()
}

/// Catalog api mode string for a provider (custom defaults to chat completions).
pub fn api_mode_name(provider: &str) -> String {
    if let Some(entry) = catalog_entry(provider) {
        return entry.api_mode.clone();
    }
    "chat_completions".to_owned()
}

pub fn default_base_url(provider: &str) -> Option<String> {
    let canonical = canonical_provider(provider);
    if canonical == CODEX_PROVIDER {
        if let Ok(override_url) = std::env::var("HERMES_CODEX_BASE_URL") {
            let trimmed = override_url.trim().trim_end_matches('/').to_owned();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    catalog::find(&canonical)
        .map(|entry| entry.base_url.trim().to_owned())
        .filter(|url| !url.is_empty())
}

/// The base URL the Sign in with ChatGPT plan lane calls.
///
/// The plan lane is an account-scoped OAuth client, so it uses the public
/// Responses API (`https://api.openai.com/v1`) rather than the legacy ChatGPT
/// Codex backend, and it never shares a base URL with an API-key provider.
pub fn siwc_base_url() -> String {
    std::env::var("HERMEX_SIWC_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| super::siwc::SIWC_RESOURCE.to_owned())
}

/// Validate a route that the runtime (not the deterministic fixture registry)
/// will serve. Hosted routes must be `https://`; plain `http://` stays loopback.
fn validate_base_url(base_url: Option<&str>) -> Result<(), AppError> {
    let Some(base_url) = base_url else {
        return Ok(());
    };
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() || rest.starts_with('/') {
            return Err(AppError::Provider(
                "provider base URL is missing a host".into(),
            ));
        }
        if authority.contains('@') {
            return Err(AppError::Provider(
                "provider base URL contains unsupported components (credentials in URL)".into(),
            ));
        }
        return Ok(());
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.contains('@') {
            return Err(AppError::Provider(
                "provider base URL contains unsupported components (credentials in URL)".into(),
            ));
        }
        let host = authority
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority);
        if matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return Ok(());
        }
        return Err(AppError::Provider(
            "plain http provider URLs are restricted to localhost/loopback; use https:// for a remote provider"
                .into(),
        ));
    }
    Err(AppError::Provider(
        "provider base URL must start with http:// or https://".into(),
    ))
}

pub fn validate_route(route: &ProviderRoute) -> Result<(), AppError> {
    if let Some(message) = removed_provider_message(&route.provider) {
        return Err(AppError::Provider(message.to_owned()));
    }
    if !supports(&route.provider) {
        return Err(AppError::Provider(format!(
            "unsupported provider {:?}",
            canonical_provider(&route.provider)
        )));
    }
    if route.model.trim().is_empty() {
        return Err(AppError::Provider(
            "provider route requires a non-empty model".into(),
        ));
    }
    validate_base_url(route.base_url.as_deref())
}

/// Validate a named custom endpoint (`providers.<id>` in config.yaml or legacy sidecar). Its
/// provider id is intentionally not in the hosted catalog.
pub fn validate_custom_endpoint_route(route: &ProviderRoute) -> Result<(), AppError> {
    if let Some(message) = removed_provider_message(&route.provider) {
        return Err(AppError::Provider(message.to_owned()));
    }
    if route.model.trim().is_empty() {
        return Err(AppError::Provider(
            "provider route requires a non-empty model".into(),
        ));
    }
    let Some(base_url) = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(AppError::Provider(
            "custom provider requires a base URL".into(),
        ));
    };
    validate_base_url(Some(base_url))
}

/// Profile `.env` values layered over the process environment.
pub(crate) fn profile_environment(home: &ProfileHome) -> MapEnvironment {
    let mut map = MapEnvironment::new();
    if let Ok(text) = std::fs::read_to_string(home.home.join(".env")) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = trimmed.split_once('=') {
                let key = key.trim();
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty() && !value.is_empty() {
                    map = map.with(key, value);
                }
            }
        }
    }
    for (key, value) in std::env::vars() {
        map = map.with(key, value);
    }
    map
}

fn model_config(home: &ProfileHome) -> Option<serde_yaml::Value> {
    config::load(home, false).ok()
}

fn config_model_field(config: &serde_yaml::Value, field: &str) -> Option<String> {
    config::get(config, &format!("model.{field}"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn read_stored_secret(home: &ProfileHome, provider: &str) -> Option<String> {
    let text = std::fs::read_to_string(home.home.join("auth.json")).ok()?;
    let canonical = canonical_provider(provider);
    let mut keys: Vec<String> = vec![canonical.clone()];
    if let Some(family) = ProviderFamily::from_id(provider) {
        for key in family.auth_store_keys() {
            if !keys.iter().any(|existing| existing == key) {
                keys.push((*key).to_owned());
            }
        }
    }
    if canonical == CODEX_PROVIDER {
        keys.push("codex".to_owned());
    }
    for key in keys {
        if let Ok(Some(secret)) = super::auth::parse_auth_store(&text, &key) {
            let exposed = secret.expose().trim();
            if !exposed.is_empty() {
                return Some(exposed.to_owned());
            }
        }
    }
    None
}

fn custom_secret_from_entry(entry: &serde_json::Value, env: &MapEnvironment) -> Option<String> {
    let id = entry
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if let Some(key_env) = entry
        .get("key_env")
        .or_else(|| entry.get("api_key_env"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(value) = env.get(key_env) {
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    if let Some(value) = entry
        .get("api_key")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(value.to_owned());
    }
    if !id.is_empty() {
        let fallback = crate::custom_endpoints::default_key_env(id);
        if let Some(value) = env.get(&fallback) {
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    None
}

fn custom_headers_from_entry(entry: &serde_json::Value) -> Vec<(String, String)> {
    entry
        .get("extra_headers")
        .and_then(serde_json::Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| {
                    value.as_str().map(|value| (name.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Named custom endpoint entry from the profile config / legacy sidecar.
pub fn custom_provider_entry(home: &ProfileHome, provider: &str) -> Option<serde_json::Value> {
    crate::custom_endpoints::provider_entry(home, provider)
}

/// Base URL for a route, covering named custom providers and the bare `custom` provider.
pub fn configured_provider_base_url(home: &ProfileHome, provider: &str) -> Option<String> {
    if let Some(entry) = custom_provider_entry(home, provider) {
        if let Some(url) = entry
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .filter(|url| !url.trim().is_empty())
        {
            return Some(url.trim().to_owned());
        }
    }
    let canonical = canonical_provider(provider);
    if canonical == "custom" {
        if let Some(config_value) = model_config(home) {
            if let Some(configured) = config_model_field(&config_value, "provider") {
                if canonical_provider(&configured) == "custom" {
                    if let Some(url) = config_model_field(&config_value, "base_url") {
                        if let Some(entry) =
                            crate::custom_endpoints::provider_entry_by_base_url(home, &url)
                        {
                            return entry
                                .get("base_url")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .or(Some(url));
                        }
                        return Some(url);
                    }
                }
            }
        }
    }
    default_base_url(&canonical)
}

fn resolve_api_key(home: &ProfileHome, provider: &str, env: &MapEnvironment) -> Option<String> {
    let canonical = canonical_provider(provider);
    let entry = catalog::find(&canonical);
    if let Some(custom) = custom_provider_entry(home, &canonical) {
        if let Some(key) = custom_secret_from_entry(&custom, env) {
            return Some(key);
        }
    }
    // Deployment-specific endpoint override.
    if canonical == "azure-foundry" {
        if let Some(value) = env.get("AZURE_FOUNDRY_API_KEY") {
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    // Catalog-declared env vars first (upstream precedence).
    if let Some(entry) = entry {
        for name in &entry.api_key_env_vars {
            if let Some(value) = env.get(name) {
                if !value.trim().is_empty() {
                    return Some(value.trim().to_owned());
                }
            }
        }
        if let Some(family) = ProviderFamily::from_id(&canonical) {
            for name in family.env_vars() {
                if let Some(value) = env.get(name) {
                    if !value.trim().is_empty() {
                        return Some(value.trim().to_owned());
                    }
                }
            }
        }
    }
    // Profile config `model.api_key` when this provider owns the model route.
    if let Some(config_value) = model_config(home) {
        let configured_provider =
            config_model_field(&config_value, "provider").map(|value| canonical_provider(&value));
        if configured_provider.as_deref() == Some(canonical.as_str()) {
            if let Some(key_env) = config_model_field(&config_value, "key_env") {
                if let Some(value) = env.get(&key_env) {
                    if !value.trim().is_empty() {
                        return Some(value.trim().to_owned());
                    }
                }
            }
            if let Some(value) = config_model_field(&config_value, "api_key") {
                return Some(value);
            }
        }
    }
    // Generic MODEL_API_KEY fallback (matches upstream Zai/Kimi/OpenRouter).
    if matches!(
        ProviderFamily::from_id(&canonical),
        Some(ProviderFamily::Zai | ProviderFamily::Kimi | ProviderFamily::OpenRouter)
    ) || canonical == "openrouter"
    {
        if let Some(value) = env.get(MODEL_API_KEY_ENV) {
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    // Stored auth.json / credential pool.
    read_stored_secret(home, &canonical)
}

/// Resolve credentials for one provider: API key (or OAuth bearer) plus any
/// provider-specific request headers (Codex account/originator headers).
pub type ResolvedAuth = (Option<String>, Vec<(String, String)>);

pub fn resolve_auth(
    home: &ProfileHome,
    provider: &str,
    base_url: &str,
) -> Result<ResolvedAuth, AppError> {
    let canonical = canonical_provider(provider);
    if let Some(message) = removed_provider_message(&canonical) {
        return Err(AppError::Provider(message.to_owned()));
    }
    if canonical == CODEX_PROVIDER {
        let env = profile_environment(home);
        let oauth_http = HttpOAuthTransport;
        let mut resolver = CodexCredentialResolver::new(home, &env, &oauth_http);
        if !base_url.trim().is_empty() {
            resolver = resolver.with_base_url(base_url.to_owned());
        }
        let auth = resolver
            .resolve(CODEX_PROVIDER, base_url)
            .map_err(|error| AppError::Provider(error.to_string()))?;
        let mut api_key = None;
        let mut extra = Vec::new();
        for (name, value) in auth.auth_headers {
            if name.eq_ignore_ascii_case("authorization") {
                api_key = value
                    .trim()
                    .strip_prefix("Bearer ")
                    .or_else(|| value.trim().strip_prefix("bearer "))
                    .map(|token| token.trim().to_owned())
                    .or_else(|| Some(value.trim().to_owned()));
            } else {
                extra.push((name, value));
            }
        }
        let official = base_url
            .trim()
            .trim_end_matches('/')
            .starts_with("https://chatgpt.com/backend-api/codex");
        if official {
            let user_agent = format!("HermesAgent/{}", env!("CARGO_PKG_VERSION"));
            let originator = "hermes-agent";
            extra.push(("User-Agent".to_owned(), user_agent));
            extra.push(("originator".to_owned(), originator.to_owned()));
        } else if super::siwc::is_siwc_provider(&canonical) {
            // The Sign in with ChatGPT plan lane: the public Responses API. It
            // carries no ChatGPT-backend originator headers, and it never falls
            // back to an OpenAI API key.
            extra.push((
                "User-Agent".to_owned(),
                format!("HermesAgent/{}", env!("CARGO_PKG_VERSION")),
            ));
        } else {
            extra.push((
                "User-Agent".to_owned(),
                "codex_cli_rs/0.0.0 (Hermes Agent)".to_owned(),
            ));
            extra.push(("originator".to_owned(), "codex_cli_rs".to_owned()));
        }
        return Ok((api_key, extra));
    }
    if canonical == "minimax-oauth" {
        let store = super::auth::OAuthTokenStore::new(
            home,
            "minimax-oauth",
            super::auth::TokenLayout::Flat,
        );
        if let Ok(Some(tokens)) = store.load() {
            if tokens.is_expiring(
                super::minimax::MINIMAX_OAUTH_REFRESH_SKEW_SECONDS,
                super::auth::now_epoch(),
            ) {
                minimax_refresh_stored_tokens(home, false)?;
            }
        }
    }
    if canonical == "xai-oauth" {
        let store =
            super::auth::OAuthTokenStore::new(home, "xai-oauth", super::auth::TokenLayout::Nested);
        let tokens = store
            .load()
            .map_err(|error| AppError::Config(error.to_string()))?;
        if let Some(tokens) = tokens {
            if tokens.is_expiring(3600, super::auth::now_epoch()) {
                let env = profile_environment(home);
                let client_id = super::auth::oauth_client_id_from_env(
                    &env,
                    super::auth::XAI_OAUTH_CLIENT_ID_ENV,
                )
                .ok_or_else(|| {
                    AppError::Provider(
                        "xAI OAuth token expired and no OAuth client ID is configured. Set HERMEX_XAI_OAUTH_CLIENT_ID in the profile .env or process environment, sign in again, or use XAI_API_KEY."
                            .to_owned(),
                    )
                })?;
                let http = HttpOAuthTransport;
                let config =
                    super::auth::RefreshConfig::new(super::auth::XAI_OAUTH_TOKEN_URL, client_id);
                let refreshed =
                    super::auth::refresh_tokens(&http, &config, &tokens).map_err(|error| {
                        AppError::Provider(format!("xAI token refresh failed: {}", error.message()))
                    })?;
                store
                    .save(&refreshed)
                    .map_err(|error| AppError::Config(error.to_string()))?;
            }
        }
    }
    let env = profile_environment(home);
    let custom_entry = if canonical == "custom" {
        crate::custom_endpoints::provider_entry_by_base_url(home, base_url)
    } else {
        custom_provider_entry(home, &canonical)
    };
    if let Some(entry) = custom_entry {
        let key = custom_secret_from_entry(&entry, &env)
            .or_else(|| resolve_api_key(home, &canonical, &env));
        return Ok((key, custom_headers_from_entry(&entry)));
    }
    let key = resolve_api_key(home, &canonical, &env);
    Ok((key, Vec::new()))
}

fn oauth_login_hint(provider: &str) -> String {
    let canonical = canonical_provider(provider);
    if let Some(family) = ProviderFamily::from_id(&canonical) {
        return family.login_command().replace("hermes ", "hermex ");
    }
    if let Some(entry) = catalog::find(&canonical) {
        if entry.auth_type.starts_with("oauth") {
            return format!("hermex auth add {canonical} --type oauth");
        }
        if !entry.api_key_env_vars.is_empty() {
            return format!(
                "set {} in ~/.hermex/.env or run `hermex auth add {canonical} --api-key <key>`",
                entry.api_key_env_vars.join(" / ")
            );
        }
    }
    "run `hermex setup` to configure a provider".to_owned()
}

fn missing_credentials_error(provider: &str) -> AppError {
    let canonical = canonical_provider(provider);
    if canonical == CODEX_PROVIDER {
        return AppError::Provider(
            "No Codex credentials stored. Run `hermex auth add openai-codex --type oauth` to authenticate."
                .into(),
        );
    }
    AppError::Provider(format!(
        "No credentials found for provider '{canonical}'. {}.",
        oauth_login_hint(&canonical)
    ))
}

fn provider_mode(provider: &str, config: Option<&serde_yaml::Value>) -> String {
    if let Some(config) = config {
        let configured_provider =
            config_model_field(config, "provider").map(|value| canonical_provider(&value));
        let canonical = canonical_provider(provider);
        if configured_provider.as_deref() == Some(canonical.as_str()) {
            if let Some(mode) = config_model_field(config, "api_mode") {
                return mode;
            }
        }
        // Custom providers may declare model.api_mode without a catalog row.
        if canonical == "custom" {
            if let Some(mode) = config_model_field(config, "api_mode") {
                return mode;
            }
        }
        if let Some(entry) = crate::custom_endpoints::provider_entry_from_config(config, &canonical)
        {
            if let Some(mode) = entry
                .get("api_mode")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
            {
                return mode.to_owned();
            }
        }
    }
    api_mode_name(provider)
}

fn resolve_base_url(home: &ProfileHome, route: &ProviderRoute) -> Option<String> {
    if let Some(url) = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Some(url.to_owned());
    }
    let canonical = canonical_provider(&route.provider);
    // The Sign in with ChatGPT plan lane is an account-scoped OAuth client: it
    // calls the public Responses API, not the legacy ChatGPT Codex backend.
    // The stored registration decides; without one the legacy route is kept.
    if super::siwc::is_siwc_provider(&canonical)
        && siwc_registration(home).ok().flatten().is_some()
    {
        return Some(siwc_base_url());
    }
    if let Some(config_value) = model_config(home) {
        let configured_provider =
            config_model_field(&config_value, "provider").map(|value| canonical_provider(&value));
        if configured_provider.as_deref() == Some(canonical.as_str()) {
            if let Some(url) = config_model_field(&config_value, "base_url") {
                return Some(url);
            }
        }
    }
    if let Some(entry) = custom_provider_entry(home, &canonical) {
        if let Some(url) = entry
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            return Some(url.to_owned());
        }
    }
    default_base_url(&canonical)
}

/// Whether a base URL is the legacy ChatGPT Codex backend.
///
/// The Sign in with ChatGPT plan lane uses the public Responses API
/// (`https://api.openai.com/v1`) instead, which serves `/v1/responses`.
pub fn is_legacy_codex_backend(base_url: &str) -> bool {
    base_url
        .trim()
        .trim_end_matches('/')
        .contains("/backend-api/codex")
}

/// Build the real provider implementation for a route under the selected
/// profile. Used by CLI chat, cron, delegate and the embedded gateway.
pub fn build_provider(
    home: &ProfileHome,
    route: &ProviderRoute,
) -> Result<Box<dyn Provider>, AppError> {
    let canonical = canonical_provider(&route.provider);
    if let Some(message) = removed_provider_message(&canonical) {
        return Err(AppError::Provider(message.to_owned()));
    }
    if canonical == "mock" {
        return Ok(Box::new(super::MockProvider));
    }
    let config_value = model_config(home);
    let route_base_url = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            config_value
                .as_ref()
                .filter(|config| {
                    config_model_field(config, "provider")
                        .map(|provider| canonical_provider(&provider) == canonical)
                        .unwrap_or(false)
                })
                .and_then(|config| config_model_field(config, "base_url"))
        });
    let named_custom = if canonical == "custom" {
        route_base_url
            .as_deref()
            .and_then(|url| crate::custom_endpoints::provider_entry_by_base_url(home, url))
    } else {
        custom_provider_entry(home, &canonical)
    };
    let is_custom_endpoint = canonical == "custom" || named_custom.is_some();
    if !supports(&canonical) && !is_custom_endpoint {
        return Err(AppError::Provider(format!(
            "unsupported provider {:?}",
            canonical
        )));
    }
    let mode_name = provider_mode(&canonical, config_value.as_ref()).to_owned();
    let mode_name =
        if mode_name.is_empty() || (canonical == "custom" && mode_name == "chat_completions") {
            named_custom
                .as_ref()
                .and_then(|entry| entry.get("api_mode").and_then(serde_json::Value::as_str))
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
                .map(str::to_owned)
                .unwrap_or(mode_name)
        } else {
            mode_name
        };
    let base_url = resolve_base_url(home, route);
    let api_mode = ApiMode::from_str(&mode_name).unwrap_or(ApiMode::OpenAiChat);
    if is_custom_endpoint && route.base_url.is_none() && base_url.is_none() {
        return Err(AppError::Provider(
            "custom provider requires a base URL".into(),
        ));
    }
    let base_url = base_url.ok_or_else(|| {
        AppError::Provider(format!(
            "provider '{canonical}' requires a base URL in this build"
        ))
    })?;

    let entry = catalog::find(&canonical);
    let auth_type = entry
        .map(|entry| entry.auth_type.as_str())
        .unwrap_or("api_key");
    let loopback_http = base_url.starts_with("http://127.0.0.1")
        || base_url.starts_with("http://localhost")
        || base_url.starts_with("http://[::1]");
    let needs_key = !is_custom_endpoint
        && !matches!(api_mode, ApiMode::Ollama)
        && !matches!(auth_type, "none" | "aws_sdk" | "vertex")
        && !loopback_http;
    let (api_key, extra_headers) = if canonical == CODEX_PROVIDER
        || needs_key
        || is_custom_endpoint
        || canonical == "azure-foundry"
        || matches!(auth_type, "aws_sdk" | "vertex")
    {
        resolve_auth(home, &canonical, &base_url)?
    } else {
        (None, Vec::new())
    };
    if needs_key && api_key.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err(missing_credentials_error(&canonical));
    }
    // A remote named custom endpoint without credentials used to fail at request
    // time with a context-free "<mode> requires a configured API key". Refuse here
    // instead, naming the entry and the env var that must hold its key, so the
    // provider editor and profile .env are actionable. Loopback servers and keyless
    // auth types keep working without a key.
    if is_custom_endpoint
        && api_key.as_deref().map(str::trim).unwrap_or("").is_empty()
        && !matches!(api_mode, ApiMode::Ollama)
        && !matches!(auth_type, "none" | "aws_sdk" | "vertex")
        && !loopback_http
    {
        let entry_name = named_custom
            .as_ref()
            .and_then(|entry| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&canonical)
            .to_owned();
        let env_hint = named_custom
            .as_ref()
            .and_then(|entry| {
                entry
                    .get("key_env")
                    .or_else(|| entry.get("api_key_env"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| crate::custom_endpoints::default_key_env(&canonical));
        return Err(AppError::Provider(format!(
            "custom provider \"{entry_name}\" ({canonical}) has no API key configured for {} requests; paste the key in the endpoint editor or set {env_hint} in the profile .env",
            api_mode.as_str()
        )));
    }

    // OpenAI-compatible chat completions path (OpenRouter, Nous, DeepSeek, custom, ...).
    if api_mode == ApiMode::OpenAiChat && !matches!(canonical.as_str(), "azure-foundry") {
        let mut provider = LocalOpenAiProvider::new(base_url, route.model.clone())
            .with_timeout(RUNTIME_PROVIDER_TIMEOUT);
        if let Some(key) = api_key {
            provider = provider.with_api_key(Some(key));
        }
        return Ok(Box::new(provider));
    }

    let mut provider = ApiModeProvider::new(api_mode, base_url.clone(), route.model.clone())
        .with_remote(true)
        .with_timeout(RUNTIME_PROVIDER_TIMEOUT);
    if let Some(key) = api_key {
        provider = provider.with_api_key(key);
    }
    if !extra_headers.is_empty() {
        provider = provider.with_extra_headers(extra_headers);
    }
    if canonical == CODEX_PROVIDER && is_legacy_codex_backend(&base_url) {
        // `https://chatgpt.com/backend-api/codex` serves `/responses`, not `/v1/responses`,
        // and the ChatGPT backend rejects non-streaming requests.
        //
        // The Sign in with ChatGPT plan lane calls the public Responses API
        // (`https://api.openai.com/v1/responses`) and must keep the default
        // `/v1/responses` path, or the request would carry a duplicate segment.
        provider = provider
            .with_path_override("/responses")
            .with_force_streaming(true);
    }
    if api_mode == ApiMode::BedrockConverse {
        let credentials = super::bedrock::BedrockCredentials::from_env()
            .ok_or_else(|| AppError::Provider(super::bedrock::CREDENTIALS_REFUSAL.to_owned()))?;
        provider = provider.with_bedrock_credentials(credentials);
    }
    if api_mode == ApiMode::Ollama && loopback_http {
        // Loopback Ollama uses plain HTTP through the same verified stream wrapper.
        provider = provider.with_remote(false);
    }
    Ok(Box::new(provider))
}

/// Build a provider for one embedded gateway route (gateway-owned provider config).
pub fn build_gateway_provider(
    home: Option<&ProfileHome>,
    provider: &str,
    model: &str,
    base_url: &str,
    api_key: Option<String>,
    provider_timeout: Duration,
    turn_timeout: Duration,
) -> Result<Box<dyn Provider>, AppError> {
    let canonical = canonical_provider(provider);
    if canonical == "custom" {
        return Ok(Box::new(
            LocalOpenAiProvider::new(base_url, model)
                .with_timeout(turn_timeout)
                .with_api_key(api_key),
        ));
    }
    if let Some(home) = home {
        let route = ProviderRoute {
            provider: canonical.clone(),
            model: model.to_owned(),
            base_url: Some(base_url.to_owned()),
        };
        if let Ok(built) = build_provider(home, &route) {
            return Ok(built);
        }
    }
    let mode = ApiMode::from_str(&api_mode_name(provider)).unwrap_or(ApiMode::OpenAiChat);
    if mode == ApiMode::OpenAiChat {
        return Ok(Box::new(
            LocalOpenAiProvider::new(base_url, model)
                .with_timeout(provider_timeout.max(turn_timeout))
                .with_api_key(api_key),
        ));
    }
    if mode == ApiMode::Ollama
        && (base_url.starts_with("http://127.0.0.1") || base_url.starts_with("http://localhost"))
    {
        return Ok(Box::new(
            ApiModeProvider::new(mode, base_url, model).with_timeout(turn_timeout),
        ));
    }
    let mut built = ApiModeProvider::new(mode, base_url, model)
        .with_remote(true)
        .with_timeout(turn_timeout);
    if let Some(key) = api_key {
        built = built.with_api_key(key);
    }
    if canonical == CODEX_PROVIDER && is_legacy_codex_backend(base_url) {
        built = built
            .with_path_override("/responses")
            .with_force_streaming(true);
    }
    Ok(Box::new(built))
}

/// Resolve the configured route through the runtime catalog (used by desktop
/// startup and the CLI chat path). Returns `None` when no provider is configured.
pub fn configured_route(config_value: &serde_yaml::Value) -> Option<ProviderRoute> {
    let provider = config_model_field(config_value, "provider")?;
    let canonical = canonical_provider(&provider);
    if let Some(custom) =
        crate::custom_endpoints::provider_entry_from_config(config_value, &canonical)
    {
        let model = config_model_field(config_value, "default")
            .or_else(|| config_model_field(config_value, "model"))
            .or_else(|| {
                custom
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })?;
        let base_url = config_model_field(config_value, "base_url")
            .or_else(|| {
                custom
                    .get("base_url")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|url| !url.trim().is_empty());
        return Some(ProviderRoute {
            provider: canonical,
            model,
            base_url,
        });
    }
    let entry = catalog::find(&canonical)?;
    let model = config_model_field(config_value, "default")
        .or_else(|| config_model_field(config_value, "model"))
        .or_else(|| entry.default_model.clone())?;
    let base_url = config_model_field(config_value, "base_url")
        .or_else(|| default_base_url(&canonical))
        .filter(|url| !url.trim().is_empty());
    Some(ProviderRoute {
        provider: canonical,
        model,
        base_url,
    })
}

// ── OpenAI Codex OAuth login (device code + Codex CLI adoption) ──────────────────────────────

pub const CODEX_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_OAUTH_ISSUER: &str = "https://auth.openai.com";
pub const CODEX_DEVICE_VERIFY_URL: &str = "https://auth.openai.com/codex/device";

/// Codex OAuth issuer. Production always uses `https://auth.openai.com`; the explicit
/// environment override exists for offline protocol fixtures (same pattern as
/// `HERMEX_CODEX_BASE_URL`), and is read at call time.
fn codex_oauth_issuer() -> String {
    std::env::var("HERMEX_CODEX_OAUTH_ISSUER")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| CODEX_OAUTH_ISSUER.to_owned())
}

fn codex_oauth_token_url() -> String {
    match std::env::var("HERMEX_CODEX_OAUTH_ISSUER")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
    {
        Some(issuer) => format!("{issuer}/oauth/token"),
        None => CODEX_OAUTH_TOKEN_URL.to_owned(),
    }
}

fn codex_oauth_client_id(env: &MapEnvironment, override_client_id: Option<&str>) -> Option<String> {
    override_client_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| oauth_client_id_from_env(env, CODEX_OAUTH_CLIENT_ID_ENV))
}

fn missing_codex_oauth_client_id() -> AppError {
    AppError::Config(format!(
        "OpenAI Codex OAuth requires your own provider-issued OAuth client ID. Set {CODEX_OAUTH_CLIENT_ID_ENV} in the profile .env or process environment and restart Hermex (or pass --client-id), or use OPENAI_API_KEY instead. Hermex does not bundle any public CLI OAuth client ID."
    ))
}

#[derive(Clone, Debug)]
pub struct CodexDeviceStart {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval_secs: u64,
    client_id: String,
}

fn jwt_expiry_epoch(token: &str) -> Option<i64> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let payload = payload.trim_end_matches('=');
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    claims.get("exp").and_then(serde_json::Value::as_i64)
}

pub fn codex_access_token_expiring(access_token: &str, skew_seconds: i64) -> bool {
    jwt_expiry_epoch(access_token.trim())
        .is_some_and(|exp| exp <= chrono::Utc::now().timestamp() + skew_seconds.max(0))
}

/// Step 1 of the Codex device flow (`_codex_request_device_code`). Requires a caller-supplied
/// or profile/environment `HERMEX_CODEX_OAUTH_CLIENT_ID` provider-issued client ID.
pub fn codex_request_device_code(
    home: &ProfileHome,
    override_client_id: Option<&str>,
) -> Result<CodexDeviceStart, AppError> {
    let env = profile_environment(home);
    let client_id = codex_oauth_client_id(&env, override_client_id)
        .ok_or_else(missing_codex_oauth_client_id)?;
    let http = HttpOAuthTransport;
    let issuer = codex_oauth_issuer();
    let body = serde_json::json!({"client_id": client_id.as_str()}).to_string();
    let url = format!("{issuer}/api/accounts/deviceauth/usercode");
    let mut last_status = 0_u16;
    let mut last_text = String::new();
    for attempt in 1..=4 {
        let response = http
            .post_json(&url, &body, Duration::from_secs(15))
            .map_err(|error| {
                AppError::Provider(format!("Failed to request device code: {error}"))
            })?;
        last_status = response.status;
        if response.status == 200 {
            let payload: serde_json::Value = serde_json::from_slice(&response.body)
                .map_err(|_| AppError::Provider("Device code response was not JSON.".into()))?;
            let user_code = payload
                .get("user_code")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    AppError::Provider("Device code response missing required fields.".into())
                })?
                .to_owned();
            let device_auth_id = payload
                .get("device_auth_id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    AppError::Provider("Device code response missing required fields.".into())
                })?
                .to_owned();
            let interval = payload
                .get("interval")
                .and_then(|value| {
                    value
                        .as_u64()
                        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                })
                .unwrap_or(5)
                .max(3);
            let verification_uri = if issuer == CODEX_OAUTH_ISSUER {
                CODEX_DEVICE_VERIFY_URL.to_owned()
            } else {
                format!("{issuer}/codex/device")
            };
            return Ok(CodexDeviceStart {
                device_auth_id,
                user_code,
                verification_uri,
                interval_secs: interval,
                client_id,
            });
        }
        last_text = String::from_utf8_lossy(&response.body).trim().to_owned();
        if response.status == 429 && attempt < 4 {
            let wait = 2_u64.pow(attempt.min(6)).min(60);
            std::thread::sleep(Duration::from_secs(wait));
            continue;
        }
        break;
    }
    if last_status == 429 {
        return Err(AppError::Provider(format!(
            "OpenAI is rate-limiting Codex login requests (HTTP 429). Wait a minute and run the login again. {last_text}"
        )));
    }
    Err(AppError::Provider(format!(
        "Device code request returned status {last_status}. {last_text}"
    )))
}

/// Steps 3-4 of the Codex device flow: poll for the authorization code and
/// exchange it for access/refresh tokens.
pub fn codex_poll_device_code(
    start: &CodexDeviceStart,
    timeout: Duration,
) -> Result<(String, String), AppError> {
    let http = HttpOAuthTransport;
    let issuer = codex_oauth_issuer();
    let token_url = codex_oauth_token_url();
    let poll_url = format!("{issuer}/api/accounts/deviceauth/token");
    let poll_body = serde_json::json!({
        "device_auth_id": start.device_auth_id,
        "user_code": start.user_code,
    })
    .to_string();
    let deadline = std::time::Instant::now() + timeout;
    let mut transient = 0;
    let code_payload = loop {
        if std::time::Instant::now() >= deadline {
            return Err(AppError::Provider(
                "Login timed out waiting for sign-in.".into(),
            ));
        }
        std::thread::sleep(Duration::from_secs(start.interval_secs.max(3)));
        let response = match http.post_json(&poll_url, &poll_body, Duration::from_secs(15)) {
            Ok(response) => {
                transient = 0;
                response
            }
            Err(error) => {
                transient += 1;
                if transient >= 6 {
                    return Err(AppError::Provider(format!(
                        "Device auth polling request failed after {transient} consecutive transport errors: {error}"
                    )));
                }
                continue;
            }
        };
        match response.status {
            200 => {
                let payload: serde_json::Value =
                    serde_json::from_slice(&response.body).map_err(|_| {
                        AppError::Provider("Device auth polling response was not JSON.".into())
                    })?;
                break payload;
            }
            403 | 404 => continue,
            status => {
                let body = String::from_utf8_lossy(&response.body).trim().to_owned();
                return Err(AppError::Provider(format!(
                    "Device auth polling returned status {status}. {body}"
                )));
            }
        }
    };
    let authorization_code = code_payload
        .get("authorization_code")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::Provider(
                "Device auth response missing authorization_code or code_verifier.".into(),
            )
        })?;
    let code_verifier = code_payload
        .get("code_verifier")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::Provider(
                "Device auth response missing authorization_code or code_verifier.".into(),
            )
        })?;
    // Use the standard form transport for the token exchange (application/x-www-form-urlencoded).
    use super::auth::OAuthHttp as _;
    let redirect_uri = format!("{issuer}/deviceauth/callback");
    let response = http
        .post_form(
            &token_url,
            &[
                ("grant_type", "authorization_code"),
                ("code", authorization_code),
                ("redirect_uri", &redirect_uri),
                ("client_id", start.client_id.as_str()),
                ("code_verifier", code_verifier),
            ],
            Duration::from_secs(15),
        )
        .map_err(|error| AppError::Provider(format!("Token exchange failed: {error}")))?;
    if response.status != 200 {
        let body = String::from_utf8_lossy(&response.body).trim().to_owned();
        return Err(AppError::Provider(format!(
            "Token exchange returned status {}. {body}",
            response.status
        )));
    }
    let tokens: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|_| AppError::Provider("Token exchange response was not JSON.".into()))?;
    let access = tokens
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::Provider("Token exchange did not return an access_token.".into()))?
        .to_owned();
    let refresh = tokens
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::Provider("Token exchange did not return a refresh_token.".into()))?
        .to_owned();
    Ok((access, refresh))
}

/// Read valid tokens from the Codex CLI's own `~/.codex/auth.json` (never writes it).
pub fn codex_import_cli_tokens() -> Option<(String, String)> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| std::path::PathBuf::from(home).join(".codex"))
        })?;
    let text = std::fs::read_to_string(codex_home.join("auth.json")).ok()?;
    let value: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let tokens = value.get("tokens")?;
    let access = tokens
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let refresh = tokens
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_owned();
    if codex_access_token_expiring(&access, 0) {
        return None;
    }
    Some((access, refresh))
}

/// Set `model.provider` (and a catalog default model) when the profile has none.
pub fn ensure_configured_provider(home: &ProfileHome, provider: &str) -> Result<(), AppError> {
    let config_value = config::load(home, false)?;
    let current = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if current.is_empty() {
        config::set(home, "model.provider", provider)?;
    }
    let config_value = config::load(home, false)?;
    if config::get(&config_value, "model.default").is_none() {
        if let Some(default_model) = catalog::default_model(provider) {
            config::set(home, "model.default", default_model)?;
        }
    }
    Ok(())
}

/// Mark a provider active in `auth.json` when no active provider is recorded.
pub fn mark_provider_active_if_unset(home: &ProfileHome, provider: &str) -> Result<(), AppError> {
    let mut store = crate::credential_pool::read_auth_store(home)?;
    let unset = store
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if unset {
        store.insert(
            "active_provider".into(),
            serde_json::Value::String(provider.to_owned()),
        );
        if !store.contains_key("version") {
            store.insert("version".into(), serde_json::json!(1));
        }
        crate::credential_pool::write_auth_store(home, &store)?;
    }
    Ok(())
}

/// Curated offline fallback from upstream `hermes_cli/codex_models.py`
/// (`DEFAULT_CODEX_MODELS`). Keeps the picker usable when live discovery fails.
pub const DEFAULT_CODEX_MODELS: &[&str] = &[
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
];

// ── Sign in with ChatGPT (SIWC) plan lane ─────────────────────────────────────────────────────────

/// The ChatGPT plan model catalog, fetched with the account's access token.
///
/// Only models the account may list (`visibility == "list"`) are returned, in
/// the server's order. `None` means the fetch failed and the caller should use
/// the curated fallback list.
pub fn siwc_plan_models(access_token: &str) -> Option<Vec<String>> {
    let http = HttpOAuthTransport;
    let models = super::siwc::plan_models(&http, access_token).ok()?;
    let slugs: Vec<String> = models.into_iter().map(|model| model.slug).collect();
    if slugs.is_empty() {
        None
    } else {
        Some(slugs)
    }
}

/// The plan model catalog with display names, for the model picker.
pub fn siwc_plan_models_with_names(access_token: &str) -> Option<Vec<(String, Option<String>)>> {
    let http = HttpOAuthTransport;
    let models = super::siwc::plan_models(&http, access_token).ok()?;
    if models.is_empty() {
        return None;
    }
    Some(
        models
            .into_iter()
            .map(|model| (model.slug, model.display_name))
            .collect(),
    )
}

/// The plan model slugs, falling back to the curated list only when the fetch fails.
pub fn siwc_plan_models_or_fallback(access_token: &str) -> Vec<String> {
    match siwc_plan_models(access_token) {
        Some(models) => models,
        None => DEFAULT_CODEX_MODELS
            .iter()
            .map(|model| (*model).to_owned())
            .collect(),
    }
}

/// Choose a plan model the signed-in account can actually call; keep an explicitly
/// configured model when it is still visible.
pub fn select_siwc_default_model(home: &ProfileHome, access_token: &str) {
    let Some(models) = siwc_plan_models(access_token) else {
        return;
    };
    let Some(first) = models.first() else {
        return;
    };
    let Ok(config_value) = config::load(home, false) else {
        return;
    };
    let current = config::get(&config_value, "model.default")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let provider = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(canonical_provider)
        .unwrap_or_default();
    if super::siwc::is_siwc_provider(&provider)
        && (current.is_empty() || !models.iter().any(|model| model == &current))
    {
        let _ = config::set(home, "model.default", first);
    }
}

/// The stored SIWC registration for the configured provider id.
pub fn siwc_registration(home: &ProfileHome) -> Result<Option<super::siwc::SiwcRegistration>, AppError> {
    let provider = super::siwc::provider_id();
    super::siwc::read_registration(&home.home, &provider)
        .map_err(|error| AppError::Config(error.message().to_owned()))
}

/// Persist a successful SIWC login: the tokens, the issued client id, the identity
/// and the granted scopes, all inside Hermex's own `auth.json`.
///
/// The record never contains an OpenAI API key, and no API key is ever read for
/// this lane: ChatGPT plan usage cannot be served by one.
pub fn siwc_save_login(
    home: &ProfileHome,
    provider: &str,
    tokens: &super::auth::OAuthTokens,
    registration: &super::siwc::SiwcRegistration,
) -> Result<(), AppError> {
    use super::auth::{OAuthTokenStore, TokenLayout};
    let store = OAuthTokenStore::new(home, provider, TokenLayout::Nested);
    store
        .save(tokens)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let mut auth_store = crate::credential_pool::read_auth_store(home)?;
    if !auth_store.contains_key("version") {
        auth_store.insert("version".into(), serde_json::json!(1));
    }
    {
        let providers = auth_store
            .entry("providers".to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| AppError::Config("auth store providers field is not an object".into()))?;
        let state = providers
            .entry(provider.to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Config("auth store provider state is not an object".into())
            })?;
        state.insert("auth_mode".into(), serde_json::json!("chatgpt"));
        state.insert("provider".into(), serde_json::json!(provider));
        if let Some(issued) = registration
            .issued_client_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            state.insert("issued_client_id".into(), serde_json::json!(issued));
        }
        if let Some(email) = registration.email.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            state.insert("email".into(), serde_json::json!(email));
        }
        if let Some(subject) = registration
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            state.insert("subject".into(), serde_json::json!(subject));
        }
        if let Some(id_token) = registration
            .id_token
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            state.insert("id_token".into(), serde_json::json!(id_token));
        }
        if !registration.granted_scopes.is_empty() {
            state.insert(
                "granted_scopes".into(),
                serde_json::json!(registration.granted_scopes),
            );
        }
        state.insert(
            "base_url".into(),
            serde_json::json!(super::siwc::SIWC_RESOURCE),
        );
        state.insert("plan_scope".into(), serde_json::json!(super::siwc::SIWC_PLAN_SCOPE));
    }
    let unset_active = auth_store
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if unset_active {
        auth_store.insert(
            "active_provider".into(),
            serde_json::Value::String(provider.to_owned()),
        );
    }
    crate::credential_pool::write_auth_store(home, &auth_store)?;
    let _ = crate::credential_pool::load_pool(home, provider);
    ensure_configured_provider(home, provider)?;
    Ok(())
}

/// Clear the SIWC tokens of one provider id (sign-out / unusable refresh).
pub fn siwc_clear_tokens(home: &ProfileHome, provider: &str) -> Result<(), AppError> {
    let mut auth_store = crate::credential_pool::read_auth_store(home)?;
    let Some(providers) = auth_store
        .get_mut("providers")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(());
    };
    let Some(state) = providers
        .get_mut(provider)
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(());
    };
    state.remove("tokens");
    state.remove("access_token");
    state.remove("refresh_token");
    crate::credential_pool::write_auth_store(home, &auth_store)?;
    Ok(())
}

/// Refresh the stored SIWC tokens with the account's issued client id.
///
/// An unusable refresh token (`invalid_grant` and friends) clears the stored
/// tokens and reports that the account must sign in again; no API key is ever
/// substituted.
pub fn siwc_refresh_stored_tokens(home: &ProfileHome) -> Result<(), AppError> {
    use super::auth::{OAuthTokenStore, TokenLayout};
    let provider = super::siwc::provider_id();
    let store = OAuthTokenStore::new(home, &provider, TokenLayout::Nested);
    let tokens = store
        .load()
        .map_err(|error| AppError::Config(error.message().to_owned()))?
        .ok_or_else(|| {
            AppError::Provider(
                "No ChatGPT sign-in stored. Sign in with ChatGPT to authenticate.".into(),
            )
        })?;
    let registration = siwc_registration(home)?.unwrap_or_default();
    let Some(issued_client_id) = registration
        .issued_client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        siwc_clear_tokens(home, &provider)?;
        return Err(AppError::Provider(super::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned()));
    };
    let Some(refresh_token) = tokens.refresh_token() else {
        siwc_clear_tokens(home, &provider)?;
        return Err(AppError::Provider(super::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned()));
    };
    let http = HttpOAuthTransport;
    let response = super::siwc::refresh(&http, &issued_client_id, refresh_token).map_err(
        |error| {
            if super::auth::is_unusable_refresh_code(error.code()) {
                let _ = siwc_clear_tokens(home, &provider);
                AppError::Provider(super::siwc::SIWC_SIGNED_OUT_MESSAGE.to_owned())
            } else {
                AppError::Provider(format!("ChatGPT token refresh failed: {}", error.message()))
            }
        },
    )?;
    store
        .save(&response.tokens)
        .map_err(|error| AppError::Config(error.to_string()))?;
    Ok(())
}

/// Account-visible Codex model slugs, ordered by the server's priority (the `99.0.0`
/// newest-client probe, falling back to the `0.0.0` sentinel — upstream `model_metadata.py`).
pub fn codex_available_models(access_token: &str) -> Option<Vec<String>> {
    let http = HttpOAuthTransport;
    let mut headers = vec![
        ("Authorization".to_owned(), format!("Bearer {access_token}")),
        (
            "User-Agent".to_owned(),
            "codex_cli_rs/0.0.0 (Hermes Agent)".to_owned(),
        ),
        ("originator".to_owned(), "codex_cli_rs".to_owned()),
    ];
    for (name, value) in super::plugin::codex_account_headers(access_token) {
        headers.push((name, value));
    }
    let base = default_base_url("openai-codex")
        .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".to_owned());
    let base = base.trim_end_matches('/');
    for client_version in ["99.0.0", "0.0.0"] {
        let url = format!("{base}/models?client_version={client_version}");
        let Ok(response) = http.get_with_headers(&url, &headers, Duration::from_secs(12)) else {
            continue;
        };
        if response.status != 200 {
            continue;
        }
        let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&response.body) else {
            continue;
        };
        let Some(models) = payload.get("models").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let mut rows: Vec<(i64, String)> = models
            .iter()
            .filter_map(|model| {
                let slug = model
                    .get("slug")
                    .and_then(serde_json::Value::as_str)?
                    .trim();
                if slug.is_empty() {
                    return None;
                }
                let visibility = model
                    .get("visibility")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("list");
                if visibility == "hide" {
                    return None;
                }
                let priority = model
                    .get("priority")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(i64::MAX);
                Some((priority, slug.to_owned()))
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        return Some(rows.into_iter().map(|(_, slug)| slug).collect());
    }
    None
}

/// Choose a Codex model the signed-in account can actually call; keep an explicitly
/// configured model when it is still visible.
pub fn select_codex_default_model(home: &ProfileHome, access_token: &str) {
    let Some(models) = codex_available_models(access_token) else {
        return;
    };
    let Some(first) = models.first() else {
        return;
    };
    let Ok(config_value) = config::load(home, false) else {
        return;
    };
    let current = config::get(&config_value, "model.default")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let provider = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(canonical_provider)
        .unwrap_or_default();
    if provider == CODEX_PROVIDER
        && (current.is_empty() || !models.iter().any(|model| model == &current))
    {
        let _ = config::set(home, "model.default", first);
    }
}

/// Persist a successful Codex login into the profile auth store (`providers.openai-codex`).
pub fn codex_save_login(
    home: &ProfileHome,
    access_token: &str,
    refresh_token: &str,
) -> Result<(), AppError> {
    use super::auth::{OAuthTokenStore, OAuthTokens, TokenLayout};
    let store = OAuthTokenStore::new(home, CODEX_PROVIDER, TokenLayout::Nested);
    let tokens = OAuthTokens::new(
        access_token.to_owned(),
        Some(refresh_token.to_owned()),
        jwt_expiry_epoch(access_token),
    );
    store
        .save(&tokens)
        .map_err(|error| AppError::Config(error.to_string()))?;
    // `auth_mode: chatgpt` mirrors the upstream Codex state shape.
    let mut auth_store = crate::credential_pool::read_auth_store(home)?;
    if let Some(providers) = auth_store
        .get_mut("providers")
        .and_then(serde_json::Value::as_object_mut)
    {
        if let Some(state) = providers
            .get_mut(CODEX_PROVIDER)
            .and_then(serde_json::Value::as_object_mut)
        {
            state.insert("auth_mode".into(), serde_json::json!("chatgpt"));
        }
    }
    if !auth_store.contains_key("version") {
        auth_store.insert("version".into(), serde_json::json!(1));
    }
    let unset_active = auth_store
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if unset_active {
        auth_store.insert(
            "active_provider".into(),
            serde_json::Value::String(CODEX_PROVIDER.to_owned()),
        );
    }
    crate::credential_pool::write_auth_store(home, &auth_store)?;
    // Seed the hydrated pool row now so `hermex auth list` shows it immediately.
    let _ = crate::credential_pool::load_pool(home, CODEX_PROVIDER);
    // A fresh Codex login activates the provider when no provider is configured.
    ensure_configured_provider(home, CODEX_PROVIDER)?;
    Ok(())
}

/// Force-refresh the stored Codex OAuth token pair (used by `hermex auth refresh` and
/// failed-turn recovery).
pub fn codex_refresh_stored_tokens(home: &ProfileHome) -> Result<(), AppError> {
    use super::auth::{refresh_tokens, OAuthTokenStore, RefreshConfig, TokenLayout};
    let store = OAuthTokenStore::new(home, CODEX_PROVIDER, TokenLayout::Nested);
    let tokens = store
        .load()
        .map_err(|error| AppError::Config(error.message().to_owned()))?
        .ok_or_else(|| {
            AppError::Provider(
                "No Codex credentials stored. Run `hermex auth add openai-codex --type oauth` to authenticate."
                    .into(),
            )
        })?;
    let env = profile_environment(home);
    let client_id = codex_oauth_client_id(&env, None).ok_or_else(missing_codex_oauth_client_id)?;
    let http = HttpOAuthTransport;
    let token_url = codex_oauth_token_url();
    let config = RefreshConfig::new(&token_url, client_id);
    let refreshed = refresh_tokens(&http, &config, &tokens).map_err(|error| {
        AppError::Provider(format!("Codex token refresh failed: {}", error.message()))
    })?;
    store
        .save(&refreshed)
        .map_err(|error| AppError::Config(error.to_string()))?;
    Ok(())
}

/// Store a successful MiniMax OAuth login in the profile auth store and activate it when
/// no provider is configured yet.
pub fn minimax_save_login(
    home: &ProfileHome,
    tokens: &super::auth::OAuthTokens,
    config: &super::minimax::MiniMaxOAuthConfig,
) -> Result<(), AppError> {
    let store =
        super::auth::OAuthTokenStore::new(home, "minimax-oauth", super::auth::TokenLayout::Flat);
    store
        .save(tokens)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let mut auth = crate::credential_pool::read_auth_store(home)?;
    if !auth.contains_key("version") {
        auth.insert("version".into(), serde_json::json!(1));
    }
    {
        let providers = auth
            .entry("providers".to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Config("auth store providers field is not an object".into())
            })?;
        let state = providers
            .entry("minimax-oauth".to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Config("auth store minimax-oauth state is not an object".into())
            })?;
        state.insert("provider".into(), serde_json::json!("minimax-oauth"));
        state.insert("region".into(), serde_json::json!("global"));
        state.insert(
            "portal_base_url".into(),
            serde_json::json!(config.portal_base_url),
        );
        state.insert(
            "inference_base_url".into(),
            serde_json::json!(config.inference_base_url),
        );
        state.insert("client_id".into(), serde_json::json!(config.client_id));
        state.insert("scope".into(), serde_json::json!(config.scope));
    }
    let unset_active = auth
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if unset_active {
        auth.insert(
            "active_provider".into(),
            serde_json::Value::String("minimax-oauth".to_owned()),
        );
    }
    crate::credential_pool::write_auth_store(home, &auth)?;
    let _ = crate::credential_pool::load_pool(home, "minimax-oauth");
    Ok(())
}

fn minimax_stored_config(
    home: &ProfileHome,
) -> Result<super::minimax::MiniMaxOAuthConfig, AppError> {
    let auth = crate::credential_pool::read_auth_store(home)?;
    let state = auth
        .get("providers")
        .and_then(|providers| providers.get("minimax-oauth"));
    let env = profile_environment(home);
    let client_id = state
        .and_then(|state| state.get("client_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            super::auth::oauth_client_id_from_env(
                &env,
                super::minimax::MINIMAX_OAUTH_CLIENT_ID_ENV,
            )
        })
        .ok_or_else(|| {
            AppError::Provider(format!(
                "MiniMax OAuth refresh requires your own MiniMax-issued OAuth client ID. Set {} in the profile .env or process environment, or sign in again with `hermex auth add minimax-oauth --type oauth`.",
                super::minimax::MINIMAX_OAUTH_CLIENT_ID_ENV
            ))
        })?;
    let mut config = super::minimax::MiniMaxOAuthConfig::global(client_id);
    if let Some(value) = state
        .and_then(|state| state.get("portal_base_url"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        config.portal_base_url = value.trim_end_matches('/').to_owned();
    }
    if let Some(value) = state
        .and_then(|state| state.get("inference_base_url"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        config.inference_base_url = value.trim_end_matches('/').to_owned();
    }
    if let Some(value) = state
        .and_then(|state| state.get("scope"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        config.scope = value.to_owned();
    }
    Ok(config)
}

/// Refresh stored MiniMax OAuth tokens when they are within the refresh window (or `force`).
pub fn minimax_refresh_stored_tokens(home: &ProfileHome, force: bool) -> Result<(), AppError> {
    let store =
        super::auth::OAuthTokenStore::new(home, "minimax-oauth", super::auth::TokenLayout::Flat);
    let tokens = store
        .load()
        .map_err(|error| AppError::Config(error.to_string()))?
        .ok_or_else(|| {
            AppError::Provider(
                "No MiniMax OAuth credentials stored. Run `hermex auth add minimax-oauth --type oauth` or set MINIMAX_API_KEY."
                    .to_owned(),
            )
        })?;
    if !force
        && !tokens.is_expiring(
            super::minimax::MINIMAX_OAUTH_REFRESH_SKEW_SECONDS,
            super::auth::now_epoch(),
        )
    {
        return Ok(());
    }
    let refresh_token = tokens.refresh_token().ok_or_else(|| {
        AppError::Provider(
            "MiniMax OAuth state has no refresh_token; run `hermex auth add minimax-oauth --type oauth` again."
                .to_owned(),
        )
    })?;
    let config = minimax_stored_config(home)?;
    let http = HttpOAuthTransport;
    let refreshed = super::minimax::refresh_tokens(&http, &config, refresh_token.expose())
        .map_err(|error| {
            AppError::Provider(format!("MiniMax OAuth refresh failed: {}", error.message()))
        })?;
    store
        .save(&refreshed)
        .map_err(|error| AppError::Config(error.to_string()))?;
    Ok(())
}

/// `ProviderFamily`-backed credential resolution used by `auth status`/`list`.
pub fn family_credential(
    home: &ProfileHome,
    provider: &str,
) -> Result<Option<ResolvedCredential>, AppError> {
    let canonical = canonical_provider(provider);
    let env = profile_environment(home);
    let store = AuthFileStore { home };
    let keys: Vec<&str> = catalog::find(&canonical)
        .map(|entry| entry.api_key_env_vars.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let config_value = model_config(home);
    super::auth::resolve_credential(&super::auth::CredentialRequest {
        provider: &canonical,
        explicit_api_key: None,
        config: config_value.as_ref(),
        env_names: &keys,
        env: &env,
        store: Some(&store as &dyn StoredCredentialSource),
    })
    .map_err(AppError::from)
}
