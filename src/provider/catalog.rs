//! Static model catalog for the v1.0.3 built-in provider universe.
//!
//! The table is `assets/provider_catalog.json`, generated from the oracle's
//! `hermes_cli/provider_catalog.py` inputs (registry rows, canonical providers,
//! curated model lists), with context windows from
//! `agent/model_metadata.py#DEFAULT_CONTEXT_LENGTHS` and per-1M pricing from
//! `agent/usage_pricing.py#_SNAPSHOTS`. Every row carries the oracle file it came
//! from; the table is data, never network discovery.

use super::Usage;
use crate::error::AppError;
use serde::Deserialize;
use std::sync::OnceLock;

const CATALOG_JSON: &str = include_str!("../../assets/provider_catalog.json");

/// Provider-name aliases used by the oracle's normalization tables.
const PROVIDER_ALIASES: &[(&str, &str)] = &[
    ("google", "gemini"),
    ("google-gemini", "gemini"),
    ("google-ai-studio", "gemini"),
];

#[derive(Debug, Deserialize)]
pub struct Catalog {
    pub version: String,
    pub generated_from: Vec<String>,
    pub providers: Vec<ProviderEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderEntry {
    pub slug: String,
    pub label: String,
    pub auth_type: String,
    pub api_mode: String,
    pub base_url: String,
    pub base_url_env_var: String,
    pub api_key_env_vars: Vec<String>,
    pub default_model: Option<String>,
    pub capabilities: Capabilities,
    pub context_window: Option<u64>,
    pub pricing: Option<Pricing>,
    /// Primary oracle file this row was taken from.
    pub source: String,
    /// Additional oracle files supplying metadata for this row.
    pub metadata_sources: Vec<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Capabilities {
    pub tools: bool,
    pub streaming: bool,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Pricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: Option<f64>,
    pub cache_write_per_million: Option<f64>,
}

/// The parsed built-in provider table.
pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(CATALOG_JSON).expect("built-in provider catalog asset is valid JSON")
    })
}

pub fn entries() -> &'static [ProviderEntry] {
    &catalog().providers
}

/// Look up one provider by slug or canonical alias.
pub fn find(slug: &str) -> Option<&'static ProviderEntry> {
    let normalized = slug.trim().to_ascii_lowercase();
    let normalized = PROVIDER_ALIASES
        .iter()
        .find_map(|(alias, canonical)| (*alias == normalized).then_some(*canonical))
        .unwrap_or(normalized.as_str());
    entries().iter().find(|entry| entry.slug == normalized)
}

/// Look up one provider or fail with the registry's "unsupported provider" shape.
pub fn require(slug: &str) -> Result<&'static ProviderEntry, AppError> {
    find(slug).ok_or_else(|| {
        AppError::Provider(format!(
            "unsupported provider {:?}",
            slug.trim().to_ascii_lowercase()
        ))
    })
}

/// The catalog's static default model for a provider, when the oracle defines one.
pub fn default_model(slug: &str) -> Option<&'static str> {
    find(slug)?.default_model.as_deref()
}

pub fn require_default_model(slug: &str) -> Result<&'static str, AppError> {
    let entry = require(slug)?;
    entry.default_model.as_deref().ok_or_else(|| {
        AppError::Provider(format!(
            "provider {:?} has no static default model",
            entry.slug
        ))
    })
}

/// Price one decoded usage with the bundled rate card.
///
/// The bundled table carries one rate snapshot per provider and names the exact model that
/// snapshot belongs to (`ProviderEntry::default_model`); it has no per-model price map. A
/// different model id therefore has no catalog price and returns `None` rather than borrowing
/// the default model's rate. The same refusal applies to a provider row without a snapshot and
/// to any cache bucket whose rate the snapshot does not define.
pub fn usage_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    let entry = find(provider)?;
    let pricing = entry.pricing?;
    if entry.default_model.as_deref() != Some(model.trim()) {
        return None;
    }
    let prompt = usage.prompt_tokens.unwrap_or(0);
    let cached = usage.cached_tokens.unwrap_or(0).min(prompt);
    let creation = usage
        .cache_creation_tokens
        .unwrap_or(0)
        .min(prompt.saturating_sub(cached));
    let uncached = usage.uncached_prompt_tokens();
    let completion = usage.completion_tokens.unwrap_or(0);
    let cached_rate = if cached == 0 {
        Some(0.0)
    } else {
        Some(pricing.cache_read_per_million?)
    };
    let creation_rate = if creation == 0 {
        Some(0.0)
    } else {
        Some(pricing.cache_write_per_million?)
    };
    let cost = (uncached as f64 * pricing.input_per_million
        + cached as f64 * cached_rate.unwrap_or(0.0)
        + creation as f64 * creation_rate.unwrap_or(0.0)
        + completion as f64 * pricing.output_per_million)
        / 1_000_000.0;
    cost.is_finite().then_some(cost)
}
