//! Model catalog, capability metadata and pricing for the built-in provider universe.
//!
//! `assets/provider_catalog.json` is the static v1.0.3 table: one rate snapshot per provider,
//! generated from the oracle's `hermes_cli/provider_catalog.py`, context windows from
//! `agent/model_metadata.py#DEFAULT_CONTEXT_LENGTHS`, and per-1M pricing from
//! `agent/usage_pricing.py#_SNAPSHOTS`.
//!
//! v1.0.4 adds live OpenRouter-compatible `/v1/models` metadata (per-model context windows,
//! per-model pricing with cache buckets, reasoning control capabilities, and image/audio input
//! modalities). The parsers and cache here mirror `hermes_cli/models_pricing.py` and
//! `hermes_cli/models_reasoning_caps.py`; callers register a fetched payload through
//! [`register_live_catalog`] and the normal accounting/context/capability lookups prefer it over
//! the static row.

use super::Usage;
use crate::error::AppError;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant};

const CATALOG_JSON: &str = include_str!("../../assets/provider_catalog.json");

/// Provider-name aliases used by the oracle's normalization tables.
const PROVIDER_ALIASES: &[(&str, &str)] = &[
    ("google", "gemini"),
    ("google-gemini", "gemini"),
    ("google-ai-studio", "gemini"),
    ("azure", "azure-foundry"),
    ("azure-ai", "azure-foundry"),
    ("azure_ai", "azure-foundry"),
    ("azure-ai-foundry", "azure-foundry"),
    ("azure_ai_foundry", "azure-foundry"),
    ("azure_foundry", "azure-foundry"),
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
    /// Curated static picker ids (`hermes_cli/models_catalog_static.py#_PROVIDER_MODELS`,
    /// `OPENROUTER_MODELS` for OpenRouter). Empty when the oracle defines no static list.
    #[serde(default)]
    pub picker_models: Vec<String>,
    /// Lowercased ids the provider lists but does not own (`_RELISTED_MODELS`): offered by
    /// pickers, excluded from vendor/family ownership (`models_detect.owned_models`).
    #[serde(default)]
    pub relisted_models: Vec<String>,
    pub capabilities: Capabilities,
    pub context_window: Option<u64>,
    pub pricing: Option<Pricing>,
    /// Primary oracle file this row was taken from.
    pub source: String,
    /// Additional oracle files supplying metadata for this row.
    pub metadata_sources: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Capabilities {
    pub tools: bool,
    pub streaming: bool,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
    /// v1.0.4 audio-input capability (`architecture.input_modalities` contains `audio`).
    #[serde(default)]
    pub audio: Option<bool>,
    /// v1.1.1 video-input capability (`architecture.input_modalities` contains `video`).
    #[serde(default)]
    pub video: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Pricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: Option<f64>,
    pub cache_write_per_million: Option<f64>,
}

/// The parsed built-in provider table.
pub fn catalog() -> &'static Catalog {
    static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
        serde_json::from_str(CATALOG_JSON).expect("bundled provider catalog is valid JSON")
    });
    &CATALOG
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

/// The provider's static picker model ids, or an empty slice when the oracle defines none.
pub fn picker_models(slug: &str) -> &'static [String] {
    find(slug)
        .map(|entry| entry.picker_models.as_slice())
        .unwrap_or(&[])
}

/// Lowercased picker ids the provider relists without owning (`_RELISTED_MODELS`).
pub fn relisted_models(slug: &str) -> &'static [String] {
    find(slug)
        .map(|entry| entry.relisted_models.as_slice())
        .unwrap_or(&[])
}

/// Whether the provider's static picker offers `model` (case-insensitive).
pub fn offers_picker_model(slug: &str, model: &str) -> bool {
    let model = model.trim();
    !model.is_empty()
        && picker_models(slug)
            .iter()
            .any(|id| id.eq_ignore_ascii_case(model))
}

/// Whether the provider's static picker offers and OWNS `model`. Relisted foreign ids (MiniMax's
/// `DeepSeek-Flash`) are offered but excluded, mirroring `models_detect.owned_models`.
pub fn owns_picker_model(slug: &str, model: &str) -> bool {
    if !offers_picker_model(slug, model) {
        return false;
    }
    let model = model.trim();
    !relisted_models(slug)
        .iter()
        .any(|id| id.eq_ignore_ascii_case(model))
}

/// Providers whose live `/v1/models` endpoint is the authoritative picker catalog: the picker
/// merges live ids first and appends curated-only rows. Every other provider keeps curated-first
/// so a deliberately surfaced newest model leads when the live API lags.
/// Oracle: `hermes_cli/models_catalog_static.py#_LIVE_FIRST_PICKER_PROVIDERS`.
pub const LIVE_FIRST_PICKER_PROVIDERS: &[&str] = &["opencode-zen", "opencode-go", "meta-ai"];

/// `-free` slugs the OpenCode relays still list but no longer serve. Live-first pickers drop them
/// from the final rows regardless of source so a stale live listing or curated floor cannot
/// resurrect a slug that 401s. Oracle: `hermes_cli/models.py#_OPENCODE_FREE_EXCLUDED_MODELS`.
const OPENCODE_FREE_EXCLUDED_MODELS: &[&str] = &[
    "ox-alpha-free",
    "deepseek-v4-flash-free",
    "x-preview-f-free",
];

fn is_live_first_picker(slug: &str) -> bool {
    LIVE_FIRST_PICKER_PROVIDERS.contains(&slug)
}

/// Picker model ids for `slug`: registered live `/v1/models` ids merged with the curated static
/// picker list the way the oracle's picker does (`provider_model_ids` / `merge_profile_catalog`).
/// Curated rows lead by default; `LIVE_FIRST_PICKER_PROVIDERS` lead with live ids. Dedup is
/// case-insensitive and keeps the primary row's casing. The live-first rows also drop delisted
/// OpenCode free slugs from either side. Empty when neither source has ids.
pub fn picker_model_ids(slug: &str) -> Vec<String> {
    let normalized = normalize_provider(slug);
    let curated = entries()
        .iter()
        .find(|entry| entry.slug == normalized)
        .map(|entry| entry.picker_models.clone())
        .unwrap_or_default();
    let live = live_catalog()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .model_ids(&normalized);
    let rows = if live.is_empty() {
        curated
    } else if curated.is_empty() {
        live
    } else if is_live_first_picker(&normalized) {
        merge_unique(live, curated)
    } else {
        merge_unique(curated, live)
    };
    if is_live_first_picker(&normalized) {
        rows.into_iter()
            .filter(|id| {
                !OPENCODE_FREE_EXCLUDED_MODELS
                    .iter()
                    .any(|excluded| id.eq_ignore_ascii_case(*excluded))
            })
            .collect()
    } else {
        rows
    }
}

/// `primary` verbatim, then `secondary` entries whose case-insensitive id is new.
fn merge_unique(
    primary: impl IntoIterator<Item = String>,
    secondary: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for id in primary.into_iter().chain(secondary) {
        if seen.insert(id.to_ascii_lowercase()) {
            merged.push(id);
        }
    }
    merged
}

/// Normalize a provider key through the shared alias table.
fn normalize_provider(provider: &str) -> String {
    let normalized = provider.trim().to_ascii_lowercase();
    PROVIDER_ALIASES
        .iter()
        .find_map(|(alias, canonical)| (*alias == normalized).then_some(*canonical))
        .unwrap_or(normalized.as_str())
        .to_owned()
}

/// Oracle (`hermes_cli/models_catalog_static.py#_AZURE_FOUNDRY_RESPONSES_PREFIXES`):
/// GPT-5.x, codex and o1/o3/o4 deployments on Azure Foundry are Responses-API only.
const AZURE_FOUNDRY_RESPONSES_PREFIXES: &[&str] = &["codex", "gpt-5", "o1", "o3", "o4"];

/// Infer the Azure Foundry wire mode for a deployment/model name.
///
/// Returns `Some("codex_responses")` for Responses-only families and `None` for
/// ordinary chat-completions deployments. Strips a `vendor/` prefix and matches
/// case-insensitively (`hermes_cli/models.py#azure_foundry_model_api_mode`).
pub fn azure_foundry_model_api_mode(model: &str) -> Option<&'static str> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    AZURE_FOUNDRY_RESPONSES_PREFIXES
        .iter()
        .any(|prefix| raw.starts_with(prefix))
        .then_some("codex_responses")
}

/// Per-model reasoning and input-modality metadata parsed from an OpenRouter-schema catalog.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCapabilities {
    /// `Some(true)` / `Some(false)` from `supported_parameters`; `None` when the entry does not
    /// state a reasoning verdict.
    pub supports_reasoning: Option<bool>,
    pub supported_efforts: Option<Vec<String>>,
    pub mandatory: bool,
    pub supports_vision: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_video: Option<bool>,
    pub supports_tools: Option<bool>,
}

/// One model's live metadata (pricing, context window and capabilities).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveModel {
    pub id: String,
    pub pricing: Option<Pricing>,
    pub context_window: Option<u64>,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Default)]
pub struct LiveCatalog {
    models: BTreeMap<String, BTreeMap<String, LiveModel>>,
    failures: BTreeMap<String, Instant>,
}

impl LiveCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one `/v1/models` payload for `provider`. A payload with no usable model rows is
    /// an error (callers remember it as a failed fetch, never caching empty).
    pub fn register_payload(&mut self, provider: &str, payload: &Value) -> Result<usize, String> {
        let parsed = parse_live_catalog(payload)?;
        if parsed.is_empty() {
            return Err("model catalog payload has no usable model entries".to_owned());
        }
        let provider_key = normalize_provider(provider);
        let entry = self.models.entry(provider_key.clone()).or_default();
        for (id, model) in parsed {
            entry.insert(id, model);
        }
        self.failures.remove(&provider_key);
        Ok(entry.len())
    }

    pub fn register_model(&mut self, provider: &str, model: LiveModel) {
        let provider_key = normalize_provider(provider);
        let id = model.id.clone();
        self.models
            .entry(provider_key.clone())
            .or_default()
            .insert(id, model);
        self.failures.remove(&provider_key);
    }

    pub fn lookup(&self, provider: &str, model: &str) -> Option<&LiveModel> {
        self.models
            .get(&normalize_provider(provider))?
            .get(model.trim())
    }

    /// Registered live model ids for `provider` (sorted; the live catalog keys rows in a map).
    pub fn model_ids(&self, provider: &str) -> Vec<String> {
        self.models
            .get(&normalize_provider(provider))
            .map(|models| models.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pricing(&self, provider: &str, model: &str) -> Option<&Pricing> {
        self.lookup(provider, model)?.pricing.as_ref()
    }

    pub fn context_length(&self, provider: &str, model: &str) -> Option<u64> {
        self.lookup(provider, model)?.context_window
    }

    pub fn capabilities(&self, provider: &str, model: &str) -> Option<&ModelCapabilities> {
        Some(&self.lookup(provider, model)?.capabilities)
    }

    /// Remember a failed fetch for `provider`; suppressed until `retry_after` elapses.
    pub fn cache_fetch_failure(&mut self, provider: &str, retry_after: Duration, now: Instant) {
        self.failures
            .insert(normalize_provider(provider), now + retry_after);
    }

    pub fn fetch_suppressed(&self, provider: &str, now: Instant) -> bool {
        self.failures
            .get(&normalize_provider(provider))
            .is_some_and(|deadline| *deadline > now)
    }
}

/// Failed-catalog cache window (upstream `_FAILED_CATALOG_TTL_SECONDS`).
pub const FAILED_CATALOG_TTL: Duration = Duration::from_secs(120);

fn live_catalog() -> &'static RwLock<LiveCatalog> {
    static LIVE: LazyLock<RwLock<LiveCatalog>> = LazyLock::new(|| RwLock::new(LiveCatalog::new()));
    &LIVE
}

/// Register one fetched `/v1/models` payload into the process live catalog.
pub fn register_live_catalog(provider: &str, payload: &Value) -> Result<usize, String> {
    live_catalog()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .register_payload(provider, payload)
}

/// Register one model's live metadata (used by provider fetch adapters and tests).
pub fn register_live_model(provider: &str, model: LiveModel) {
    live_catalog()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .register_model(provider, model);
}

/// Drop all live model metadata (test/accounting reset).
pub fn clear_live_catalog() {
    let mut live = live_catalog()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *live = LiveCatalog::new();
}

/// Record a failed live fetch for `provider`, suppressing re-fetches for the failure window.
pub fn cache_live_fetch_failure(provider: &str, retry_after: Duration) {
    live_catalog()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cache_fetch_failure(provider, retry_after, Instant::now());
}

/// Whether a recent failed fetch for `provider` is still inside its suppression window.
pub fn live_fetch_suppressed(provider: &str) -> bool {
    live_catalog()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .fetch_suppressed(provider, Instant::now())
}

/// Per-model context window: live metadata first, else the static row for its default model.
pub fn model_context_length(provider: &str, model: &str) -> Option<u64> {
    let model = model.trim();
    if let Some(context) = live_catalog()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .context_length(provider, model)
    {
        return Some(context);
    }
    let entry = find(provider)?;
    (entry.default_model.as_deref() == Some(model))
        .then_some(entry.context_window)
        .flatten()
}

/// Per-model capabilities: live metadata merged over the provider's static capability row.
pub fn model_capabilities(provider: &str, model: &str) -> Option<ModelCapabilities> {
    let model = model.trim();
    let entry = find(provider)?;
    let live = live_catalog()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .lookup(provider, model)
        .cloned();
    let is_default = entry.default_model.as_deref() == Some(model);
    if live.is_none() && !is_default {
        return None;
    }
    let live_caps = live.map(|model| model.capabilities).unwrap_or_default();
    Some(ModelCapabilities {
        supports_reasoning: live_caps.supports_reasoning.or(if is_default {
            entry.capabilities.reasoning
        } else {
            None
        }),
        supported_efforts: live_caps.supported_efforts,
        mandatory: live_caps.mandatory,
        supports_vision: live_caps.supports_vision.or(if is_default {
            entry.capabilities.vision
        } else {
            None
        }),
        supports_audio: live_caps.supports_audio.or(if is_default {
            entry.capabilities.audio
        } else {
            None
        }),
        supports_video: live_caps.supports_video.or(if is_default {
            entry.capabilities.video
        } else {
            None
        }),
        supports_tools: live_caps.supports_tools.or(if is_default {
            Some(entry.capabilities.tools)
        } else {
            None
        }),
    })
}

/// Price one decoded usage against one rate card. Cache buckets without a defined rate refuse
/// the price instead of borrowing a rate.
pub fn compute_usage_cost(pricing: &Pricing, usage: &Usage) -> Option<f64> {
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

/// Price one decoded usage.
///
/// Live per-model pricing registered through [`register_live_catalog`] wins. Without it the
/// bundled table carries one rate snapshot per provider and names the exact model that snapshot
/// belongs to (`ProviderEntry::default_model`); a different model id has no static catalog price
/// and returns `None` rather than borrowing the default model's rate.
pub fn usage_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    let model = model.trim();
    let live_pricing = live_catalog()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pricing(provider, model)
        .copied();
    if let Some(pricing) = live_pricing {
        return compute_usage_cost(&pricing, usage);
    }
    let entry = find(provider)?;
    let pricing = entry.pricing?;
    if entry.default_model.as_deref() != Some(model) {
        return None;
    }
    compute_usage_cost(&pricing, usage)
}

/// OpenRouter per-token price string/list value → finite non-negative float.
fn price_float(raw: Option<&Value>) -> Option<f64> {
    match raw? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite() && *value >= 0.0)
}

fn per_million_from_token_rate(raw: Option<&Value>) -> Option<f64> {
    price_float(raw).map(|value| value * 1_000_000.0)
}

fn parse_pricing_item(item: &Value) -> Option<Pricing> {
    if let Some(pricing) = item.get("pricing").and_then(Value::as_object) {
        let input = per_million_from_token_rate(pricing.get("prompt"));
        let output = per_million_from_token_rate(pricing.get("completion"));
        if let (Some(input), Some(output)) = (input, output) {
            return Some(Pricing {
                input_per_million: input,
                output_per_million: output,
                cache_read_per_million: per_million_from_token_rate(
                    pricing.get("input_cache_read"),
                ),
                cache_write_per_million: per_million_from_token_rate(
                    pricing.get("input_cache_write"),
                ),
            });
        }
    }
    if let Some(cost) = item.get("cost").and_then(Value::as_object) {
        let input = price_float(cost.get("input"))?;
        let output = price_float(cost.get("output"))?;
        return Some(Pricing {
            input_per_million: input,
            output_per_million: output,
            cache_read_per_million: price_float(cost.get("cache_read")),
            cache_write_per_million: price_float(cost.get("cache_write")),
        });
    }
    None
}

fn parse_context_window(item: &Value) -> Option<u64> {
    let candidates = [
        item.get("context_length"),
        item.get("context_window"),
        item.get("max_context"),
        item.get("limit").and_then(|limit| limit.get("context")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(value) = candidate.as_u64() {
            if value > 0 {
                return Some(value);
            }
        }
        if let Some(value) = candidate.as_f64() {
            if value.is_finite() && value > 0.0 {
                return Some(value as u64);
            }
        }
    }
    None
}

fn parse_model_capabilities(item: &Value) -> ModelCapabilities {
    let mut caps = ModelCapabilities::default();
    if let Some(params) = item.get("supported_parameters").and_then(Value::as_array) {
        let names: Vec<&str> = params.iter().filter_map(Value::as_str).collect();
        caps.supports_reasoning = Some(names.contains(&"reasoning"));
        caps.supports_tools = Some(names.contains(&"tools"));
    }
    if let Some(reasoning) = item.get("reasoning").and_then(Value::as_object) {
        if let Some(efforts) = reasoning.get("supported_efforts").and_then(Value::as_array) {
            let mut deduped = Vec::new();
            for effort in efforts {
                if let Some(text) = effort.as_str() {
                    let normalized = text.trim().to_ascii_lowercase();
                    if !normalized.is_empty() && !deduped.contains(&normalized) {
                        deduped.push(normalized);
                    }
                }
            }
            caps.supported_efforts = Some(deduped);
        }
        caps.mandatory = reasoning.get("mandatory").and_then(Value::as_bool) == Some(true);
    }
    if let Some(modalities) = item
        .get("architecture")
        .and_then(|arch| arch.get("input_modalities"))
        .and_then(Value::as_array)
    {
        let names: Vec<&str> = modalities.iter().filter_map(Value::as_str).collect();
        caps.supports_vision = Some(names.contains(&"image"));
        caps.supports_audio = Some(names.contains(&"audio"));
        caps.supports_video = Some(names.contains(&"video"));
    }
    // models.dev style: modalities {input: ["text","image","audio"]}
    if let Some(modalities) = item
        .get("modalities")
        .and_then(|modalities| modalities.get("input"))
        .and_then(Value::as_array)
    {
        let names: Vec<&str> = modalities.iter().filter_map(Value::as_str).collect();
        caps.supports_vision = Some(names.contains(&"image"));
        caps.supports_audio = Some(names.contains(&"audio"));
        caps.supports_video = Some(names.contains(&"video"));
    }
    caps
}

fn parse_live_model(id: &str, item: &Value) -> LiveModel {
    LiveModel {
        id: id.to_owned(),
        pricing: parse_pricing_item(item),
        context_window: parse_context_window(item),
        capabilities: parse_model_capabilities(item),
    }
}

fn push_item(models: &mut BTreeMap<String, LiveModel>, id: String, item: &Value) {
    let id = id.trim().to_owned();
    if id.is_empty() || !item.is_object() {
        return;
    }
    models.insert(id.clone(), parse_live_model(&id, item));
}

/// Parse one OpenRouter-schema `/v1/models` payload (also accepts models.dev `models` maps).
/// Returns models keyed by id; an empty map means no usable rows.
pub fn parse_live_catalog(payload: &Value) -> Result<BTreeMap<String, LiveModel>, String> {
    if !payload.is_object() {
        return Err("model catalog payload must be a JSON object".to_owned());
    }
    let mut models = BTreeMap::new();
    if let Some(items) = payload.get("data").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("model"))
                .and_then(Value::as_str)
            {
                push_item(&mut models, id.to_owned(), item);
            }
        }
        return Ok(models);
    }
    if let Some(items) = payload.get("models").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
            {
                push_item(&mut models, id.to_owned(), item);
            }
        }
        return Ok(models);
    }
    if let Some(map) = payload.get("models").and_then(Value::as_object) {
        for (id, item) in map {
            push_item(&mut models, id.clone(), item);
        }
        return Ok(models);
    }
    // models.dev: {provider: {models: {id: item}}}
    for provider_value in payload.as_object().into_iter().flat_map(|map| map.values()) {
        if let Some(map) = provider_value.get("models").and_then(Value::as_object) {
            for (id, item) in map {
                push_item(&mut models, id.clone(), item);
            }
        }
    }
    Ok(models)
}

/// Per-token price string → `$`/Mtok display string (2 decimals, widening precision for
/// sub-cent rates and trimming trailing zeros). Mirrors `_format_price_per_mtok`.
pub fn format_price_per_mtok(per_token_str: &str) -> String {
    let Ok(value) = per_token_str.trim().parse::<f64>() else {
        return "?".to_owned();
    };
    if !value.is_finite() {
        return "?".to_owned();
    }
    if value == 0.0 {
        return "free".to_owned();
    }
    let per_m = value * 1_000_000.0;
    if per_m < 0.01 {
        let mut precision = 3usize;
        while precision < 12 && round_at(per_m, precision) == 0.0 {
            precision += 1;
        }
        let digits = (precision + 1).min(12);
        let text = format!("{:.*}", digits, per_m);
        let text = text.trim_end_matches('0').trim_end_matches('.');
        return format!("${text}");
    }
    format!("${per_m:.2}")
}

fn round_at(value: f64, decimals: usize) -> f64 {
    let factor = 10_f64.powi(decimals as i32);
    (value * factor).round() / factor
}

fn sale_pct(current: Option<&Value>, original: Option<&Value>) -> Option<u8> {
    let current = price_float(current).filter(|value| *value > 0.0)?;
    let original = price_float(original).filter(|value| *value > 0.0)?;
    if current >= original {
        return None;
    }
    Some(((1.0 - current / original) * 100.0).round() as u8)
}

/// Sale chrome for Nous Portal pricing: `(discount_percent, was_prompt_raw, was_completion_raw)`
/// when `original` is an object and the current prompt (fallback completion) rate is lower.
/// Free models get 100% off.
pub fn compute_sale_discount(
    prompt: &str,
    completion: &str,
    original: Option<&Value>,
) -> Option<(u8, String, String)> {
    let was_prompt = original
        .and_then(|value| value.get("prompt"))
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_default();
    let was_completion = original
        .and_then(|value| value.get("completion"))
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_default();
    let prompt_current = parse_price_text(prompt);
    let completion_current = parse_price_text(completion);
    if prompt_current == Some(0.0) && matches!(completion_current, Some(0.0) | None) {
        return Some((100, was_prompt, was_completion));
    }
    let original = original?;
    if !original.is_object() || (was_prompt.is_empty() && was_completion.is_empty()) {
        return None;
    }
    let Some(prompt_value) = parse_price_text(prompt) else {
        return None;
    };
    let prompt_json = Value::from(prompt_value);
    if let Some(percent) = sale_pct(Some(&prompt_json), original.get("prompt")) {
        if percent >= 1 {
            return Some((percent, was_prompt, was_completion));
        }
    }
    let completion_value = parse_price_text(completion)?;
    let completion_json = Value::from(completion_value);
    if let Some(percent) = sale_pct(Some(&completion_json), original.get("completion")) {
        if percent >= 1 {
            return Some((percent, was_prompt, was_completion));
        }
    }
    None
}

fn parse_price_text(text: &str) -> Option<f64> {
    if text.trim().is_empty() {
        return None;
    }
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Picker-shape pricing record: per-token `prompt` / `completion` strings plus optional cache
/// fields (`_pricing_entry` + `_per_token` upstream).
pub fn pricing_picker_entry(pricing: &Pricing) -> Value {
    let per_token = |per_mtok: f64| format!("{:?}", per_mtok / 1_000_000.0);
    let mut entry = serde_json::Map::new();
    entry.insert(
        "prompt".to_owned(),
        Value::String(per_token(pricing.input_per_million)),
    );
    entry.insert(
        "completion".to_owned(),
        Value::String(per_token(pricing.output_per_million)),
    );
    if let Some(cache_read) = pricing.cache_read_per_million {
        entry.insert(
            "input_cache_read".to_owned(),
            Value::String(per_token(cache_read)),
        );
    }
    if let Some(cache_write) = pricing.cache_write_per_million {
        entry.insert(
            "input_cache_write".to_owned(),
            Value::String(per_token(cache_write)),
        );
    }
    Value::Object(entry)
}
