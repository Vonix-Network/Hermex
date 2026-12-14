//! Model aliases, authorized fallback chains and bounded retries.
//!
//! Oracle: `hermes_cli/model_switch.py` (direct aliases from `model_aliases:`),
//! `hermes_cli/fallback_config.py` (chain merge and dedupe across
//! `fallback_providers` / `fallback_model`) and `agent/retry_utils.py`
//! (jittered exponential backoff, `Retry-After`).
//!
//! Everything here is additive: the registry's single-route `resolve` path is
//! unchanged. A caller that wants failover resolves an [`AuthorizedChain`]
//! (credential-gated, order-preserving) and executes it with a [`RetryPolicy`];
//! a completed call reports the route that actually served it.

use super::auth::{self, Environment, StoredCredentialSource};
use super::{
    CompletionMode, ProviderConversationRequest, ProviderError, ProviderRegistry, ProviderResponse,
    ProviderRoute,
};
use crate::config;
use crate::error::AppError;
use rand::Rng;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// One resolved `model_aliases:` entry. `base_url` is optional so an alias can
/// point at a named provider's default endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAlias {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
}

impl ModelAlias {
    pub fn route(&self) -> ProviderRoute {
        ProviderRoute {
            provider: self.provider.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
        }
    }
}

/// Read the configured alias table, sorted by name. Entries without a
/// non-empty `provider` and `model` are unusable and skipped; a case-variant
/// duplicate keeps its first spelling, matching the oracle's alias loader.
pub fn model_aliases(config_value: &Value) -> Vec<ModelAlias> {
    let Some(table) = config::get(config_value, "model_aliases").and_then(Value::as_mapping) else {
        return Vec::new();
    };
    let mut aliases = BTreeMap::new();
    for (name, entry) in table {
        let Some(name) = name.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
            continue;
        };
        let Some(entry) = entry.as_mapping() else {
            continue;
        };
        let provider = entry
            .get(Value::String("provider".into()))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let model = entry
            .get(Value::String("model".into()))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if provider.is_empty() || model.is_empty() {
            continue;
        }
        let base_url = entry
            .get(Value::String("base_url".into()))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|base_url| !base_url.is_empty())
            .map(|base_url| base_url.trim_end_matches('/').to_owned());
        aliases
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| ModelAlias {
                name: name.to_owned(),
                provider,
                model,
                base_url,
            });
    }
    aliases.into_values().collect()
}

/// Resolve one alias name (case-insensitive) against the configured table.
pub fn resolve_alias(config_value: &Value, alias: &str) -> Option<ModelAlias> {
    let name = alias.trim();
    if name.is_empty() {
        return None;
    }
    model_aliases(config_value)
        .into_iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(name))
}

/// Credential sources consulted when deciding whether a route is authorized.
/// Tests inject a map environment and a memory store; production passes the
/// process environment (and optionally the profile's `auth.json` store).
pub struct ChainAuth<'a> {
    pub config: Option<&'a Value>,
    pub env: &'a dyn Environment,
    pub store: Option<&'a dyn StoredCredentialSource>,
}

impl<'a> ChainAuth<'a> {
    pub fn new(config_value: &'a Value, env: &'a dyn Environment) -> Self {
        Self {
            config: Some(config_value),
            env,
            store: None,
        }
    }

    pub fn with_store(mut self, store: &'a dyn StoredCredentialSource) -> Self {
        self.store = Some(store);
        self
    }
}

/// Why a declared route was left out of the authorized chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainSkipReason {
    /// No usable credential was found for a provider that requires one.
    Unauthorized { message: String },
    /// The route itself does not validate for its provider.
    InvalidRoute { message: String },
}

impl std::fmt::Display for ChainSkipReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized { message } => write!(formatter, "unauthorized: {message}"),
            Self::InvalidRoute { message } => write!(formatter, "invalid route: {message}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRoute {
    pub route: ProviderRoute,
    pub reason: ChainSkipReason,
}

/// The primary route plus every fallback that validated and has credentials,
/// in declaration order. `skipped` records every declared route (primary
/// included) that did not make it, so a caller can report why a backup is not
/// available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedChain {
    pub primary: ProviderRoute,
    pub primary_authorized: bool,
    pub entries: Vec<ProviderRoute>,
    pub skipped: Vec<SkippedRoute>,
}

/// Bounds for a whole chain, not per attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
    /// Attempts per route, including the first.
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// Uniform jitter added on top of the exponential delay, as a fraction of
    /// that delay (0.2 = up to +20%).
    pub jitter_ratio: f64,
    /// Total budget for retries and route selection across the chain.
    pub deadline: Duration,
    /// Cap applied to a provider's `Retry-After` value.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
            jitter_ratio: 0.2,
            deadline: Duration::from_secs(60),
            max_retry_after: Duration::from_secs(600),
        }
    }
}

impl RetryPolicy {
    /// Validate the policy before a chain starts. Zero attempts, a zero
    /// deadline or an out-of-range jitter ratio are caller errors.
    pub fn validate(&self) -> Result<(), AppError> {
        if self.max_attempts == 0 {
            return Err(AppError::InvalidInput(
                "retry policy must allow at least one attempt".into(),
            ));
        }
        if self.deadline.is_zero() {
            return Err(AppError::InvalidInput(
                "retry policy deadline must be positive".into(),
            ));
        }
        if self.max_retry_after.is_zero() {
            return Err(AppError::InvalidInput(
                "retry policy max_retry_after must be positive".into(),
            ));
        }
        if !self.jitter_ratio.is_finite() || !(0.0..=1.0).contains(&self.jitter_ratio) {
            return Err(AppError::InvalidInput(
                "retry policy jitter ratio must be between 0 and 1".into(),
            ));
        }
        Ok(())
    }

    /// Exponential delay before `attempt + 1`, capped at `max_backoff` and
    /// augmented with uniform jitter.
    fn delay(&self, attempt: u32) -> Duration {
        let exponent = attempt.saturating_sub(1).min(32) as i32;
        let base = (self.initial_backoff.as_secs_f64() * 2f64.powi(exponent))
            .min(self.max_backoff.as_secs_f64());
        if base <= 0.0 {
            return Duration::ZERO;
        }
        let jitter = if self.jitter_ratio > 0.0 {
            rand::thread_rng().gen_range(0.0..=base * self.jitter_ratio)
        } else {
            0.0
        };
        Duration::from_secs_f64(base + jitter)
    }
}

/// One route attempt. `attempt == 0` means the route could not even be built
/// (for example, its credentials vanished between chain resolution and use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptOutcome {
    pub route: ProviderRoute,
    pub attempt: u32,
    pub error: Option<ProviderError>,
}

/// A completed chain call and the route that served it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainResponse {
    pub response: ProviderResponse,
    pub served_by: ProviderRoute,
    pub attempts: Vec<AttemptOutcome>,
    pub skipped: Vec<SkippedRoute>,
}

impl ProviderRegistry {
    /// Resolve the primary plus the configured fallbacks that validate and are
    /// authorized. Fallbacks are read from `fallback_providers` (oracle primary
    /// key), legacy `fallback_model`, then the route-local `model.fallback`
    /// list; duplicates collapse by provider/model/base_url.
    ///
    /// A chain with no authorized entry returns the oracle's missing-credential
    /// refusal for the primary provider.
    pub fn resolve_chain(
        &self,
        config_value: &Value,
        primary: &ProviderRoute,
        auth: &ChainAuth<'_>,
    ) -> Result<AuthorizedChain, AppError> {
        self.validate_route(primary)?;
        let mut candidates = vec![(primary.clone(), true)];
        let mut seen = BTreeMap::new();
        let _ = seen.insert(route_identity(primary), ());
        for route in fallback_routes(config_value) {
            if seen.insert(route_identity(&route), ()).is_none() {
                candidates.push((route, false));
            }
        }
        let mut entries = Vec::new();
        let mut skipped = Vec::new();
        for (route, is_primary) in candidates {
            if !is_primary {
                if let Err(error) = self.validate_route(&route) {
                    skipped.push(SkippedRoute {
                        route,
                        reason: ChainSkipReason::InvalidRoute {
                            message: error.to_string(),
                        },
                    });
                    continue;
                }
            }
            match authorize_route(&route, auth) {
                Ok(()) => entries.push(route),
                Err(reason) => skipped.push(SkippedRoute { route, reason }),
            }
        }
        if entries.is_empty() {
            let env_names = credential_env_names(&primary.provider).unwrap_or(&[]);
            return Err(AppError::Provider(
                auth::AuthError::missing_credential(&primary.provider, env_names).to_string(),
            ));
        }
        let primary_authorized = entries
            .first()
            .map(|route| route_identity(route) == route_identity(primary))
            .unwrap_or(false);
        Ok(AuthorizedChain {
            primary: primary.clone(),
            primary_authorized,
            entries,
            skipped,
        })
    }

    /// Execute a non-streaming conversation through the authorized chain.
    ///
    /// Retryable failures (connect/timeout/`408`/`429`/`5xx`) are retried on
    /// the same route within the policy's total deadline, honouring
    /// `Retry-After`. Auth/not-found/malformed failures move to the next
    /// authorized route without retrying. Validation errors return at once.
    /// Streaming is refused because a partial delta channel cannot be replayed.
    /// When every route fails, the primary route's error is surfaced.
    pub fn execute_chain(
        &self,
        chain: &AuthorizedChain,
        request: &ProviderConversationRequest<'_>,
        policy: &RetryPolicy,
    ) -> Result<ChainResponse, AppError> {
        policy.validate()?;
        if request.mode == CompletionMode::Streaming {
            return Err(AppError::Provider(
                "retry chains do not replay streaming requests".into(),
            ));
        }
        if chain.entries.is_empty() {
            return Err(AppError::Provider(
                "fallback chain has no authorized route".into(),
            ));
        }
        let started = Instant::now();
        let mut attempts = Vec::new();
        let mut primary_error: Option<ProviderError> = None;
        for route in &chain.entries {
            let is_primary = route_identity(route) == route_identity(&chain.primary);
            let provider = match self.resolve(route) {
                Ok(provider) => provider,
                Err(error) => {
                    let provider_error = ProviderError::from(error);
                    attempts.push(AttemptOutcome {
                        route: route.clone(),
                        attempt: 0,
                        error: Some(provider_error.clone()),
                    });
                    if is_primary {
                        return Err(AppError::from(provider_error));
                    }
                    continue;
                }
            };
            let mut attempt = 1;
            loop {
                if started.elapsed() >= policy.deadline {
                    break;
                }
                let route_request = ProviderConversationRequest {
                    model: &route.model,
                    messages: request.messages,
                    mode: request.mode,
                    system: request.system,
                };
                match provider.execute_conversation(&route_request) {
                    Ok(response) => {
                        attempts.push(AttemptOutcome {
                            route: route.clone(),
                            attempt,
                            error: None,
                        });
                        return Ok(ChainResponse {
                            response,
                            served_by: route.clone(),
                            attempts,
                            skipped: chain.skipped.clone(),
                        });
                    }
                    Err(error) => {
                        let retryable = error.is_retryable();
                        let failover = error.is_failover();
                        if is_primary && primary_error.is_none() {
                            primary_error = Some(error.clone());
                        }
                        attempts.push(AttemptOutcome {
                            route: route.clone(),
                            attempt,
                            error: Some(error.clone()),
                        });
                        if retryable && attempt < policy.max_attempts {
                            let delay = retry_delay(&error, policy, attempt);
                            let remaining = policy.deadline.saturating_sub(started.elapsed());
                            if delay < remaining {
                                std::thread::sleep(delay);
                                attempt += 1;
                                continue;
                            }
                        }
                        if !failover && is_primary {
                            return Err(AppError::from(error));
                        }
                        // A terminal fallback failure is skipped like any other
                        // failed backup; the primary's error stays the report.
                        break;
                    }
                }
            }
        }
        let error = primary_error
            .or_else(|| attempts.iter().find_map(|attempt| attempt.error.clone()))
            .unwrap_or_else(|| {
                ProviderError::new(
                    super::ProviderErrorKind::Connection,
                    "no authorized provider route could serve the request",
                )
            });
        Err(AppError::from(error))
    }
}

/// `Retry-After` wins over the computed delay; otherwise exponential backoff
/// with jitter. A zero-declared cooldown carries no usable wait.
fn retry_delay(error: &ProviderError, policy: &RetryPolicy, attempt: u32) -> Duration {
    if let Some(declared) = error.retry_after.filter(|delay| !delay.is_zero()) {
        return declared.min(policy.max_retry_after);
    }
    policy.delay(attempt)
}

/// Provider-specific env vars consulted by the route's own builder. `None`
/// means the provider is usable without a credential in this build (mock,
/// Ollama, and the loopback `custom` transport).
fn credential_env_names(provider: &str) -> Option<&'static [&'static str]> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Some(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ]),
        "gemini" | "google" => Some(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
        "openai-responses" | "codex" => Some(&["OPENAI_API_KEY"]),
        _ => None,
    }
}

fn authorize_route(route: &ProviderRoute, auth: &ChainAuth<'_>) -> Result<(), ChainSkipReason> {
    let Some(env_names) = credential_env_names(&route.provider) else {
        return Ok(());
    };
    let credential = auth::resolve_credential(&auth::CredentialRequest {
        provider: &route.provider,
        explicit_api_key: None,
        config: auth.config,
        env_names,
        env: auth.env,
        store: auth.store,
    });
    match credential {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(ChainSkipReason::Unauthorized {
            message: auth::AuthError::missing_credential(&route.provider, env_names).to_string(),
        }),
        Err(error) => Err(ChainSkipReason::Unauthorized {
            message: error.to_string(),
        }),
    }
}

/// Fallback routes in effective order: `fallback_providers`, legacy
/// `fallback_model`, then the route-local `model.fallback`.
fn fallback_routes(config_value: &Value) -> Vec<ProviderRoute> {
    let mut routes = Vec::new();
    let mut seen = BTreeMap::new();
    for key in ["fallback_providers", "fallback_model", "model.fallback"] {
        let Some(raw) = config::get(config_value, key) else {
            continue;
        };
        for entry in entry_list(raw) {
            let Some(route) = parse_entry(entry) else {
                continue;
            };
            if seen.insert(route_identity(&route), ()).is_none() {
                routes.push(route);
            }
        }
    }
    routes
}

fn entry_list(raw: &Value) -> Vec<&Value> {
    match raw {
        Value::Sequence(entries) => entries.iter().collect(),
        Value::Mapping(_) => vec![raw],
        _ => Vec::new(),
    }
}

fn parse_entry(entry: &Value) -> Option<ProviderRoute> {
    let entry = entry.as_mapping()?;
    let provider = entry
        .get(Value::String("provider".into()))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let model = entry
        .get(Value::String("model".into()))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let base_url = entry
        .get(Value::String("base_url".into()))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|base_url| !base_url.is_empty())
        .map(|base_url| base_url.trim_end_matches('/').to_owned());
    Some(ProviderRoute {
        provider,
        model,
        base_url,
    })
}

fn route_identity(route: &ProviderRoute) -> (String, String, String) {
    (
        route.provider.trim().to_ascii_lowercase(),
        route.model.trim().to_ascii_lowercase(),
        route
            .base_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_ascii_lowercase(),
    )
}
