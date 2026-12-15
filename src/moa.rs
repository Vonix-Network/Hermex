//! Mixture-of-Agents configuration and fan-out planning.
//!
//! Oracle: `hermes_cli/moa_config.py` (normalisation, validation, presets, privacy filter, the
//! hidden one-shot turn marker) and the cadence rules of `agent/moa_loop.py`. This module is pure:
//! it normalises a `moa:` config mapping and builds the advisor plan a caller executes. No
//! provider call happens here.
//!
//! Read-time behaviour is deliberately tolerant — a hand-edited config degrades to the defaults
//! instead of crashing the agent — while [`validate_moa_payload`] is the strict write-boundary
//! check so a half-filled slot is rejected rather than silently replaced.

use base64::Engine;
use serde_yaml::{Mapping, Value};
use std::fmt::{Display, Formatter};

/// Hidden `/moa` one-shot marker prefix.
pub const MOA_MARKER_PREFIX: &str = "__HERMES_MOA_TURN_V1__";
/// Name every config seeds when it has no named presets.
pub const DEFAULT_MOA_PRESET_NAME: &str = "default";

/// Seeded advisor models (`DEFAULT_MOA_REFERENCE_MODELS`), in order.
pub const DEFAULT_MOA_REFERENCE_MODELS: [(&str, &str); 2] = [
    ("openai-codex", "gpt-6.1-sol"),
    ("openrouter", "deepseek/deepseek-v4-pro"),
];
/// Seeded aggregator (`DEFAULT_MOA_AGGREGATOR`).
pub const DEFAULT_MOA_AGGREGATOR: (&str, &str) = ("openrouter", "anthropic/claude-opus-4.8");
/// Seeded advisor timeout: `None` inherits `auxiliary.moa_reference.timeout`.
pub const DEFAULT_MOA_REFERENCE_TIMEOUT: Option<f64> = None;

/// Bare levels `parse_reasoning_effort` accepts (`VALID_REASONING_EFFORTS`).
pub const VALID_REASONING_EFFORTS: [&str; 7] =
    ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

const FLAT_PRESET_KEYS: [&str; 8] = [
    "reference_models",
    "aggregator",
    "reference_temperature",
    "aggregator_temperature",
    "reference_timeout",
    "degraded_reference_policy",
    "fanout",
    "enabled",
];
const AGGREGATOR_SLOT_FIELDS: [&str; 3] = ["provider", "model", "reasoning_effort"];

/// One advisor or aggregator slot after normalisation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoaSlot {
    pub provider: String,
    pub model: String,
    /// Canonical per-slot effort: a bare level, `none`, or a dict form passed through verbatim.
    pub reasoning_effort: Option<String>,
    /// Advisor opt-out; the aggregator is always enabled.
    pub enabled: bool,
}

impl MoaSlot {
    pub fn new(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            reasoning_effort: None,
            enabled: true,
        }
    }
}

/// Failed-advisor disclosure policy (`degraded_reference_policy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DegradedReferencePolicy {
    /// Name failed advisors in the aggregated answer (the default).
    #[default]
    Loud,
    /// Use their output silently.
    Silent,
}

impl DegradedReferencePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loud => "loud",
            Self::Silent => "silent",
        }
    }
}

/// Advisor fan-out cadence. Iterations are 1-based within one user turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fanout {
    /// Advisors run once per user turn (the default, cheapest cadence).
    UserTurn,
    /// Advisors run on every tool iteration.
    PerIteration,
    /// Iteration 1, then every `n`-th iteration (`every_n:<N>`, N >= 2).
    EveryN(u32),
}

impl Fanout {
    pub fn as_str(self) -> String {
        match self {
            Self::UserTurn => "user_turn".to_owned(),
            Self::PerIteration => "per_iteration".to_owned(),
            Self::EveryN(n) => format!("every_n:{n}"),
        }
    }

    /// Whether advisors run on `iteration` (1-based). `every_n:1` was normalised upstream to
    /// [`Fanout::PerIteration`], so `EveryN` always carries N >= 2.
    pub fn runs_on(self, iteration: u32) -> bool {
        if iteration == 0 {
            return false;
        }
        match self {
            Self::UserTurn => iteration == 1,
            Self::PerIteration => true,
            Self::EveryN(n) => n >= 2 && (iteration == 1 || (iteration - 1) % n == 0),
        }
    }
}

/// Redaction mode for MoA surfaces (`coerce_privacy_filter`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrivacyFilter {
    /// Off (default): the aggregator sees raw advisor text.
    #[default]
    Off,
    /// Redact user-visible surfaces only.
    Display,
    /// Also redact the advisor text injected into the aggregator prompt.
    Full,
}

impl PrivacyFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "",
            Self::Display => "display",
            Self::Full => "full",
        }
    }
}

/// One normalised preset (`_normalize_preset`).
#[derive(Clone, Debug, PartialEq)]
pub struct MoaPreset {
    pub enabled: bool,
    pub reference_models: Vec<MoaSlot>,
    pub aggregator: MoaSlot,
    pub reference_temperature: Option<f64>,
    pub aggregator_temperature: Option<f64>,
    /// `None` inherits the auxiliary reference timeout.
    pub reference_timeout: Option<f64>,
    pub degraded_reference_policy: DegradedReferencePolicy,
    pub fanout: Fanout,
}

impl Default for MoaPreset {
    fn default() -> Self {
        normalize_preset(&Value::Null)
    }
}

/// Ordered preset map. Insertion order is the config's declaration order, matching the oracle's
/// dict order for `default_preset` fallback and the "available presets" list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PresetMap(Vec<(String, MoaPreset)>);

impl PresetMap {
    pub fn get(&self, name: &str) -> Option<&MoaPreset> {
        self.0
            .iter()
            .find(|(preset, _)| preset == name)
            .map(|(_, preset)| preset)
    }

    pub fn insert(&mut self, name: String, preset: MoaPreset) {
        match self.0.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, slot)) => *slot = preset,
            None => self.0.push((name, preset)),
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(name, _)| name.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &MoaPreset)> {
        self.0.iter().map(|(name, preset)| (name.as_str(), preset))
    }

    pub fn first_name(&self) -> Option<&str> {
        self.0.first().map(|(name, _)| name.as_str())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Normalised `moa:` config with named presets (`normalize_moa_config`).
#[derive(Clone, Debug, PartialEq)]
pub struct MoaConfig {
    pub default_preset: String,
    /// Empty when no preset is pinned as active.
    pub active_preset: String,
    pub presets: PresetMap,
    pub privacy_filter: PrivacyFilter,
}

impl MoaConfig {
    /// The default preset; the normaliser guarantees at least one.
    pub fn default_preset(&self) -> &MoaPreset {
        self.presets
            .get(&self.default_preset)
            .expect("normalised MoA config always names an existing default preset")
    }

    /// The active preset when one is pinned and exists.
    pub fn active(&self) -> Option<&MoaPreset> {
        self.presets.get(&self.active_preset)
    }

    /// Resolve one preset by name, defaulting to [`Self::default_preset`].
    pub fn resolve(&self, name: Option<&str>) -> Result<&MoaPreset, MoaError> {
        let wanted = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.default_preset);
        self.presets
            .get(wanted)
            .ok_or_else(|| MoaError::PresetNotFound {
                name: wanted.to_owned(),
                available: self.presets.names().map(str::to_owned).collect(),
            })
    }

    /// The fan-out plan for `iteration` of one user turn, or `None` when the preset is disabled,
    /// the cadence skips this iteration, or every advisor is disabled. The caller executes the
    /// returned advisor slots and feeds their texts to [`MoaFanoutPlan::aggregator`].
    pub fn fanout_plan(
        &self,
        name: Option<&str>,
        iteration: u32,
    ) -> Result<Option<MoaFanoutPlan>, MoaError> {
        let preset_name = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.default_preset)
            .to_owned();
        let preset = self.resolve(Some(&preset_name))?;
        if !preset.enabled || !preset.fanout.runs_on(iteration) {
            return Ok(None);
        }
        let references: Vec<MoaSlot> = preset
            .reference_models
            .iter()
            .filter(|slot| slot.enabled)
            .cloned()
            .collect();
        if references.is_empty() {
            return Ok(None);
        }
        Ok(Some(MoaFanoutPlan {
            preset: preset_name,
            iteration,
            references,
            aggregator: preset.aggregator.clone(),
            reference_temperature: preset.reference_temperature,
            aggregator_temperature: preset.aggregator_temperature,
            reference_timeout: preset.reference_timeout,
            degraded_reference_policy: preset.degraded_reference_policy,
        }))
    }
}

/// One user turn's advisor fan-out. The caller runs `references` (in parallel or not, its choice),
/// applies the temperatures/timeout, and sends the collected texts plus the acting transcript to
/// `aggregator`.
#[derive(Clone, Debug, PartialEq)]
pub struct MoaFanoutPlan {
    pub preset: String,
    pub iteration: u32,
    pub references: Vec<MoaSlot>,
    pub aggregator: MoaSlot,
    pub reference_temperature: Option<f64>,
    pub aggregator_temperature: Option<f64>,
    pub reference_timeout: Option<f64>,
    pub degraded_reference_policy: DegradedReferencePolicy,
}

/// Preset lookup failure (`MoAPresetNotFoundError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoaError {
    PresetNotFound {
        name: String,
        available: Vec<String>,
    },
}

impl Display for MoaError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PresetNotFound { name, available } => {
                let available = if available.is_empty() {
                    "(none)".to_owned()
                } else {
                    available.join(", ")
                };
                write!(
                    formatter,
                    "MoA preset '{name}' was not found. Available presets: {available}. Run `hermes moa list`."
                )
            }
        }
    }
}

impl std::error::Error for MoaError {}

/// Normalise one preset (`_normalize_preset`): invalid advisor slots are dropped (falling back to
/// the seeded advisors when none survive), an invalid aggregator falls back to the seeded one, and
/// unknown enum values land on the loud/safe default.
pub fn normalize_preset(raw: &Value) -> MoaPreset {
    let empty = Mapping::new();
    let mapping = raw.as_mapping().unwrap_or(&empty);
    let references: Vec<MoaSlot> =
        reference_slots(mapping.get(Value::String("reference_models".into())))
            .iter()
            .filter_map(|slot| clean_slot(slot, true))
            .collect();
    let reference_models = if references.is_empty() {
        seeded_references()
    } else {
        references
    };
    let aggregator = mapping
        .get(Value::String("aggregator".into()))
        .and_then(|slot| clean_slot(slot, false))
        .unwrap_or_else(seeded_aggregator);
    let policy = mapping
        .get(Value::String("degraded_reference_policy".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let degraded_reference_policy = match policy.as_str() {
        "silent" => DegradedReferencePolicy::Silent,
        _ => DegradedReferencePolicy::Loud,
    };
    MoaPreset {
        enabled: coerce_bool(mapping.get(Value::String("enabled".into())), true),
        reference_models,
        aggregator,
        reference_temperature: coerce_float(
            mapping.get(Value::String("reference_temperature".into())),
        ),
        aggregator_temperature: coerce_float(
            mapping.get(Value::String("aggregator_temperature".into())),
        ),
        reference_timeout: coerce_reference_timeout(
            mapping.get(Value::String("reference_timeout".into())),
        ),
        degraded_reference_policy,
        fanout: coerce_fanout(mapping.get(Value::String("fanout".into()))),
    }
}

/// Normalise a whole `moa:` mapping (`normalize_moa_config`).
///
/// A named `presets` map wins; a legacy flat mapping (the `moa:` object itself) becomes the
/// `default` preset. `default_preset` falls back to the first declared preset and `active_preset`
/// to `""` when it names nothing.
pub fn normalize_moa_config(raw: &Value) -> MoaConfig {
    let empty = Mapping::new();
    let mapping = raw.as_mapping().unwrap_or(&empty);
    let mut presets = PresetMap::default();
    if let Some(Value::Mapping(raw_presets)) = mapping.get(Value::String("presets".into())) {
        for (name, preset) in raw_presets {
            let name = text(name).trim().to_owned();
            if !name.is_empty() {
                presets.insert(name, normalize_preset(preset));
            }
        }
    }
    if presets.is_empty() {
        presets.insert(DEFAULT_MOA_PRESET_NAME.to_owned(), normalize_preset(raw));
    }
    let requested_default = mapping
        .get(Value::String("default_preset".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let default_preset =
        if requested_default.is_empty() || presets.get(&requested_default).is_none() {
            presets
                .first_name()
                .unwrap_or(DEFAULT_MOA_PRESET_NAME)
                .to_owned()
        } else {
            requested_default
        };
    let requested_active = mapping
        .get(Value::String("active_preset".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let active_preset = if presets.get(&requested_active).is_some() {
        requested_active
    } else {
        String::new()
    };
    let privacy_filter = coerce_privacy_filter(mapping.get(Value::String("privacy_filter".into())));
    MoaConfig {
        default_preset,
        active_preset,
        presets,
        privacy_filter,
    }
}

/// Strict write-boundary validation (`validate_moa_payload`). Empty means safe to save; each entry
/// is the operator-facing problem, and it mirrors the tolerant normaliser so the two never disagree
/// about what is acceptable.
pub fn validate_moa_payload(raw: &Value) -> Vec<String> {
    let Some(mapping) = raw.as_mapping() else {
        return vec!["MoA config must be an object".to_owned()];
    };
    let mut problems = Vec::new();
    let named = mapping
        .get(Value::String("presets".into()))
        .and_then(Value::as_mapping)
        .filter(|presets| !presets.is_empty());
    match named {
        Some(presets) => validate_presets(presets, &mut problems),
        None => {
            let mut legacy = Mapping::new();
            legacy.insert(
                Value::String(DEFAULT_MOA_PRESET_NAME.into()),
                Value::Mapping(mapping.clone()),
            );
            validate_presets(&legacy, &mut problems);
        }
    }
    problems
}

fn validate_presets(presets: &Mapping, problems: &mut Vec<String>) {
    for (name, preset) in presets {
        let label = {
            let name = text(name).trim().to_owned();
            if name.is_empty() {
                "(unnamed)".to_owned()
            } else {
                name
            }
        };
        let Some(preset) = preset.as_mapping() else {
            problems.push(format!("preset '{label}': must be an object"));
            continue;
        };
        let references = match preset.get(Value::String("reference_models".into())) {
            Some(Value::Sequence(references)) => references.clone(),
            Some(Value::Mapping(_)) => vec![preset
                .get(Value::String("reference_models".into()))
                .cloned()
                .unwrap_or(Value::Null)],
            _ => Vec::new(),
        };
        let mut issues = Vec::new();
        for (index, slot) in references.iter().enumerate() {
            if let Some(issue) = slot_problem(slot) {
                problems.push(format!("preset '{label}' reference {}: {issue}", index + 1));
                issues.push(issue);
            } else {
                issues.push(String::new());
            }
        }
        if issues.iter().all(|issue| !issue.is_empty()) {
            problems.push(format!(
                "preset '{label}': needs at least one complete reference model"
            ));
        }
        if let Some(issue) = preset
            .get(Value::String("aggregator".into()))
            .and_then(slot_problem)
        {
            problems.push(format!("preset '{label}' aggregator: {issue}"));
        }
    }
}

/// Human-readable problem for a slot `clean_slot` would drop; `None` when valid.
pub fn slot_problem(slot: &Value) -> Option<String> {
    let Some(mapping) = slot.as_mapping() else {
        return Some("must be an object with 'provider' and 'model'".to_owned());
    };
    let provider = mapping
        .get(Value::String("provider".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let model = mapping
        .get(Value::String("model".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if provider.is_empty() && model.is_empty() {
        return Some("provider and model are required".to_owned());
    }
    if provider.is_empty() {
        return Some("provider is required".to_owned());
    }
    if model.is_empty() {
        return Some(format!(
            "model is required (provider '{provider}' has no model selected)"
        ));
    }
    if provider.eq_ignore_ascii_case("moa") {
        return Some(
            "the Mixture of Agents provider cannot be used inside a preset (recursive MoA)"
                .to_owned(),
        );
    }
    None
}

fn clean_slot(slot: &Value, include_enabled: bool) -> Option<MoaSlot> {
    if slot_problem(slot).is_some() {
        return None;
    }
    let mapping = slot.as_mapping()?;
    let provider = mapping
        .get(Value::String("provider".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let model = mapping
        .get(Value::String("model".into()))
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    Some(MoaSlot {
        provider,
        model,
        reasoning_effort: clean_reasoning_effort(
            mapping.get(Value::String("reasoning_effort".into())),
        ),
        enabled: if include_enabled {
            coerce_bool(mapping.get(Value::String("enabled".into())), true)
        } else {
            true
        },
    })
}

/// Canonical per-slot effort (`_clean_reasoning_effort`): a bare level, `none` for an explicit
/// disable, or a dict's effort passed through verbatim; `None` when unset or invalid.
fn clean_reasoning_effort(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::Null | Value::Bool(true) => None,
        Value::Bool(false) => Some("none".to_owned()),
        Value::String(text) => {
            let level = text.trim().to_ascii_lowercase();
            if level.is_empty() {
                None
            } else if matches!(level.as_str(), "none" | "false" | "disabled") {
                Some("none".to_owned())
            } else if VALID_REASONING_EFFORTS.contains(&level.as_str()) {
                Some(level)
            } else {
                None
            }
        }
        Value::Mapping(mapping) => {
            if mapping.get(Value::String("enabled".into())) == Some(&Value::Bool(false)) {
                return Some("none".to_owned());
            }
            let level = mapping
                .get(Value::String("effort".into()))
                .map(text)
                .unwrap_or_default()
                .trim()
                .to_owned();
            (!level.is_empty()).then_some(level)
        }
        _ => None,
    }
}

/// `_coerce_fanout`: `per_iteration` | `user_turn` | `every_n:<N>` (N >= 2), including the
/// mapping form `{mode: every_n, n: N}`; `every_n:1` collapses to per-iteration and anything
/// unparseable is `user_turn`.
pub fn coerce_fanout(value: Option<&Value>) -> Fanout {
    fn every_n(n: i64) -> Fanout {
        if n >= 2 {
            Fanout::EveryN(n as u32)
        } else if n == 1 {
            Fanout::PerIteration
        } else {
            Fanout::UserTurn
        }
    }
    let Some(value) = value else {
        return Fanout::UserTurn;
    };
    let mode = match value {
        Value::Mapping(mapping) => {
            let mode = mapping
                .get(Value::String("mode".into()))
                .map(text)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if mode == "every_n" {
                return every_n(
                    mapping
                        .get(Value::String("n".into()))
                        .and_then(coerce_int)
                        .unwrap_or(0),
                );
            }
            mode
        }
        other => text(other).trim().to_ascii_lowercase(),
    };
    match mode.as_str() {
        "per_iteration" => Fanout::PerIteration,
        "user_turn" => Fanout::UserTurn,
        _ if mode.starts_with("every_n") => {
            let (_, rest) = mode.split_once(':').unwrap_or(("", ""));
            every_n(rest.trim().parse::<i64>().unwrap_or(0))
        }
        _ => Fanout::UserTurn,
    }
}

/// `coerce_privacy_filter`: `''` (off) unless the value is `display`/`full` or a truthy spelling
/// maps to full.
pub fn coerce_privacy_filter(value: Option<&Value>) -> PrivacyFilter {
    let Some(value) = value else {
        return PrivacyFilter::Off;
    };
    let mode = match value {
        Value::Bool(true) => return PrivacyFilter::Full,
        Value::Bool(false) | Value::Null => return PrivacyFilter::Off,
        other => text(other),
    };
    match mode.trim().to_ascii_lowercase().as_str() {
        "display" => PrivacyFilter::Display,
        "full" | "true" | "on" | "yes" | "1" => PrivacyFilter::Full,
        _ => PrivacyFilter::Off,
    }
}

/// `_coerce_bool`: `None` uses `default`; recognised strings/bools are honoured; other values use
/// their truthiness.
fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::Mapping(mapping)) => !mapping.is_empty(),
        Some(Value::Sequence(sequence)) => !sequence.is_empty(),
        Some(Value::Tagged(tagged)) => coerce_bool(Some(&tagged.value), default),
    }
}

/// `_coerce_number(..., float)`: `None`/blank/invalid/non-finite use `None`.
fn coerce_float(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) if !text.is_empty() => text.trim().parse::<f64>().ok()?,
        Value::Bool(flag) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// `_coerce_reference_timeout`: finite positive advisor timeout; a bool never qualifies.
fn coerce_reference_timeout(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Bool(_) => DEFAULT_MOA_REFERENCE_TIMEOUT,
        other => coerce_float(Some(other)).filter(|seconds| *seconds > 0.0),
    }
}

/// `_coerce_number(..., int)`: ints, float-looking strings and finite floats truncate toward zero.
fn coerce_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().filter(|v| v.is_finite()).map(|v| v as i64)),
        Value::String(text) if !text.is_empty() => text.trim().parse::<i64>().ok().or_else(|| {
            text.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v as i64)
        }),
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        _ => None,
    }
}

/// `_reference_slots`: a JSON/YAML string is decoded, a single mapping is wrapped, anything else
/// is empty.
fn reference_slots(raw: Option<&Value>) -> Vec<Value> {
    let mut raw = raw.cloned().unwrap_or(Value::Null);
    if let Value::String(text) = &raw {
        raw = serde_yaml::from_str::<Value>(text).unwrap_or(Value::Null);
    }
    match raw {
        Value::Sequence(sequence) => sequence,
        Value::Mapping(_) => vec![raw],
        _ => Vec::new(),
    }
}

fn seeded_references() -> Vec<MoaSlot> {
    DEFAULT_MOA_REFERENCE_MODELS
        .iter()
        .map(|(provider, model)| MoaSlot::new(provider, model))
        .collect()
}

fn seeded_aggregator() -> MoaSlot {
    MoaSlot::new(DEFAULT_MOA_AGGREGATOR.0, DEFAULT_MOA_AGGREGATOR.1)
}

/// Scalar text as the oracle's `str(...)` sees it.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        Value::Tagged(tagged) => text(&tagged.value),
        _ => String::new(),
    }
}

/// Resolve one preset by name (`resolve_moa_preset`), defaulting to `default_preset`.
pub fn resolve_moa_preset(raw: &Value, name: Option<&str>) -> Result<MoaPreset, MoaError> {
    normalize_moa_config(raw).resolve(name).cloned()
}

/// Plan the fan-out for one iteration (`fanout_plan` over a raw config mapping).
pub fn plan_fanout(
    raw: &Value,
    preset: Option<&str>,
    iteration: u32,
) -> Result<Option<MoaFanoutPlan>, MoaError> {
    normalize_moa_config(raw).fanout_plan(preset, iteration)
}

/// Return the preset name iff `text` exactly matches an *enabled* preset (`exact_moa_preset_name`).
pub fn exact_moa_preset_name(raw: &Value, text: &str) -> Option<String> {
    let wanted = text.trim();
    if wanted.is_empty() {
        return None;
    }
    let config = normalize_moa_config(raw);
    let preset = config.presets.get(wanted)?;
    preset.enabled.then(|| wanted.to_owned())
}

/// `skip_deep_merge`: `moa.presets` is a named map, so a present-but-partial user map is
/// authoritative and must not be unioned with the schema defaults.
pub fn skip_deep_merge(prefix: &str, key: &str) -> bool {
    prefix == "moa" && key == "presets"
}

/// `apply_user_moa_presets`: an explicit user preset map replaces the merged map wholesale so
/// presets the user deleted are not resurrected.
pub fn apply_user_moa_presets(merged: &mut Value, raw: &Value) {
    let Some(raw_moa) = raw
        .as_mapping()
        .and_then(|raw| raw.get(Value::String("moa".into())))
    else {
        return;
    };
    let Some(raw_moa) = raw_moa.as_mapping() else {
        return;
    };
    let Some(raw_presets) = raw_moa.get(Value::String("presets".into())) else {
        return;
    };
    if !raw_presets.is_mapping() {
        return;
    }
    let Some(merged_moa) = merged
        .as_mapping_mut()
        .and_then(|merged| merged.get_mut(Value::String("moa".into())))
    else {
        return;
    };
    let Some(merged_moa) = merged_moa.as_mapping_mut() else {
        return;
    };
    merged_moa.insert(Value::String("presets".into()), raw_presets.clone());
}

/// `is_preset_field_path`: true for `moa.presets.<name>.<field>` (4 parts) or
/// `moa.presets.<name>.aggregator.<slot field>` (5 parts). The path is split on dots.
pub fn is_preset_field_path(parts: &[&str]) -> bool {
    if !matches!(parts.len(), 4 | 5) || parts[..2] != ["moa", "presets"] {
        return false;
    }
    if !FLAT_PRESET_KEYS.contains(&parts[3]) {
        return false;
    }
    let name = parts[2];
    if name.is_empty() || name != name.trim() {
        return false;
    }
    parts.len() == 4 || (parts[3] == "aggregator" && AGGREGATOR_SLOT_FIELDS.contains(&parts[4]))
}

/// Decode a hidden `/moa` one-shot marker (`decode_moa_turn`): the prompt and the normalised
/// preset the turn must run under. A message without a valid marker is returned unchanged.
pub fn decode_moa_turn(message: &str) -> (String, Option<MoaPreset>) {
    let Some(encoded) = message.strip_prefix(MOA_MARKER_PREFIX) else {
        return (message.to_owned(), None);
    };
    let Some(bytes) = decode_base64(encoded.trim()) else {
        return (message.to_owned(), None);
    };
    let Ok(payload) = String::from_utf8(bytes) else {
        return (message.to_owned(), None);
    };
    let Some(payload) = serde_yaml::from_str::<Value>(&payload)
        .ok()
        .and_then(|value| value.as_mapping().cloned())
    else {
        return (message.to_owned(), None);
    };
    let prompt = payload
        .get(Value::String("prompt".into()))
        .map(text)
        .unwrap_or_default();
    let preset = normalize_preset(
        payload
            .get(Value::String("config".into()))
            .unwrap_or(&Value::Null),
    );
    (prompt, Some(preset))
}

/// `moa_usage`: the one-shot command help.
pub fn moa_usage() -> &'static str {
    "Usage: /moa <prompt>  (runs one prompt through the default MoA preset, then restores your model; pick a preset from the model picker to switch for the session)"
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let engine = base64::engine::general_purpose::URL_SAFE;
    if let Ok(bytes) = engine.decode(text) {
        return Some(bytes);
    }
    let standard = base64::engine::general_purpose::STANDARD;
    let mut padded = text.replace('-', "+").replace('_', "/");
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    standard.decode(padded).ok()
}
