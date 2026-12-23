//! Shared-metrics contract, route attribution, delivery bounding, SQLite aggregation
//! store, and dead-process task-ledger reconciliation (v1.0.5 delta).

use crate::error::AppError;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// ── Contract constants ──────────────────────────────────────────────────────

pub const SCHEMA_KEY: &str = "hermes.metrics.schema_version";
pub const SCHEMA_VERSION: &str = "hermes.metrics.event.v4";
pub const MODEL_CALL_SCOPE: &str = "hermes.model_call";
pub const TASK_SCOPE: &str = "hermes.task_run";
pub const TOOL_CALL_SCOPE: &str = "hermes.tool_call";
pub const CLIENT_ACTIVE_METRIC: &str = "hermes.client.active";
pub const MODEL_ROUTE_METRIC: &str = "hermes.model_route.count";
pub const MODEL_ATTEMPT_METRIC: &str = "hermes.model_attempt.count";
pub const MODEL_ATTEMPT_MARK: &str = "hermes.model_attempt";
pub const TASK_STARTED_METRIC: &str = "hermes.task_run.started";
pub const TASK_FINISHED_METRIC: &str = "hermes.task_run.finished";
pub const TASK_DURATION_METRIC: &str = "hermes.task_run.duration";
pub const TOOL_CALL_METRIC: &str = "hermes.tool_call.count";
pub const TOOL_LATENCY_METRIC: &str = "hermes.tool_call.latency";
pub const INSTALL_SNAPSHOT_METRIC: &str = "hermes.install.snapshot";
pub const MODEL_TOKENS_METRIC: &str = "hermes.model_tokens.sum";
pub const EXTENSION_INSTALL_METRIC: &str = "hermes.extension.install.count";
pub const DELIVERY_METRIC: &str = "hermes.telemetry.delivery";
pub const TASK_RECONCILIATION_MARK: &str = "hermes.task_reconciliation.count";
pub const TASK_RECONCILIATION_METRIC: &str = "hermes.task_reconciliation.count";
pub const MODEL_IDENTIFIER_MAX_LENGTH: usize = 256;
pub const PROVIDER_IDENTIFIER_MAX_LENGTH: usize = 64;
pub const PACKAGE_SCHEMA_VERSION: &str = "hermes.shared_metrics.v4";

pub const DELIVERY_EVENTS: &[&str] = &[
    "deferred", "sent", "rejected", "expired", "overflow", "retried",
];
pub const ROUTE_CLASSES: &[&str] = &["other", "portal", "unknown", "welcome"];
pub const PROVIDER_KINDS: &[&str] = &["custom", "local", "shipped", "unresolved"];
pub const TASK_RECONCILIATION_EVENTS: &[&str] = &["opened", "closed", "interrupted", "unresolved"];
pub const EXECUTION_SURFACES: &[&str] = &[
    "acp",
    "api",
    "batch",
    "cli",
    "desktop",
    "gateway",
    "python",
    "scheduled_task",
    "tui",
    "other",
    "unknown",
];
pub const TASK_ENTRYPOINTS: &[&str] = &[
    "api",
    "background",
    "background_review",
    "batch",
    "delegated",
    "gateway_message",
    "interactive",
    "one_shot",
    "other",
    "python",
    "scheduled_task",
    "unknown",
];
pub const TASK_OUTCOMES: &[&str] = &["cancelled", "failed", "success", "timed_out", "unknown"];
pub const TASK_END_REASONS: &[&str] = &[
    "approval_denied",
    "completed",
    "failed",
    "guardrail_blocked",
    "iteration_limit",
    "system_aborted",
    "timed_out",
    "unknown",
    "user_cancelled",
];
pub const TASK_TERMINATIONS: &[&str] = &[
    "none",
    "system_aborted",
    "timed_out",
    "unknown",
    "user_cancelled",
];
pub const MODEL_CALL_ROLES: &[&str] = &["auxiliary", "primary"];
pub const MODEL_OUTCOMES: &[&str] = &["cancelled", "failed", "success"];
pub const MODEL_ERROR_CLASSES: &[&str] = &[
    "none",
    "auth",
    "billing",
    "content_filter",
    "context_length",
    "empty_response",
    "format",
    "model_not_found",
    "network",
    "not_found",
    "other",
    "overloaded",
    "rate_limit",
    "server_error",
    "timeout",
    "unknown",
];
pub const EXTENSION_INSTALL_ORIGINS: &[&str] =
    &["agent", "default", "migration", "user", "unknown"];
pub const CLIENT_OS_FAMILIES: &[&str] = &["android", "linux", "macos", "unknown", "windows"];
pub const CLIENT_ARCHITECTURES: &[&str] = &["arm", "arm64", "unknown", "x86", "x86_64"];
pub const CLIENT_INSTALL_METHODS: &[&str] = &[
    "apt",
    "docker",
    "git",
    "home-manager",
    "homebrew",
    "microsoft-store",
    "nixos",
    "pip",
    "unknown",
];
pub const CLIENT_RESOURCE_KEYS: &[&str] = &[
    "architecture",
    "hermes_version",
    "install_method",
    "os_family",
];

pub const DURATION_BUCKETS: &[&str] = &[
    "1s_to_5s",
    "2m_to_10m",
    "30s_to_2m",
    "5s_to_30s",
    "gte_10m",
    "lt_1s",
];
pub const COUNT_BUCKETS: &[&str] = &["0", "1", "2", "3_to_5", "6_to_10", "gte_11"];
pub const SIZE_BUCKETS: &[&str] = &[
    "0",
    "1",
    "2",
    "3_to_5",
    "6_to_10",
    "11_to_25",
    "26_to_100",
    "101_to_250",
    "gte_251",
];
pub const TOOL_LATENCY_BUCKETS: &[&str] = &[
    "100ms_to_250ms",
    "10s_to_30s",
    "1s_to_2s",
    "250ms_to_500ms",
    "2s_to_5s",
    "500ms_to_1s",
    "5s_to_10s",
    "gte_30s",
    "lt_100ms",
    "unknown",
];

fn in_set(set: &[&str], value: &Value) -> bool {
    value.as_str().is_some_and(|value| set.contains(&value))
}

pub fn long_size_bucket(count: u64) -> &'static str {
    match count {
        0 => "0",
        1 => "1",
        2 => "2",
        3..=5 => "3_to_5",
        6..=10 => "6_to_10",
        11..=25 => "11_to_25",
        26..=100 => "26_to_100",
        101..=250 => "101_to_250",
        _ => "gte_251",
    }
}

pub fn duration_bucket(duration_ms: i64) -> &'static str {
    if duration_ms < 1_000 {
        "lt_1s"
    } else if duration_ms < 5_000 {
        "1s_to_5s"
    } else if duration_ms < 30_000 {
        "5s_to_30s"
    } else if duration_ms < 120_000 {
        "30s_to_2m"
    } else if duration_ms < 600_000 {
        "2m_to_10m"
    } else {
        "gte_10m"
    }
}

pub fn count_bucket(count: u64) -> &'static str {
    match count {
        0 => "0",
        1 => "1",
        2 => "2",
        3..=5 => "3_to_5",
        6..=10 => "6_to_10",
        _ => "gte_11",
    }
}

pub fn tool_latency_bucket(value: Option<i64>, fallback_duration_ms: Option<i64>) -> &'static str {
    let Some(ms) = value.or(fallback_duration_ms) else {
        return "unknown";
    };
    if ms < 0 {
        return "unknown";
    }
    if ms < 100 {
        "lt_100ms"
    } else if ms < 250 {
        "100ms_to_250ms"
    } else if ms < 500 {
        "250ms_to_500ms"
    } else if ms < 1_000 {
        "500ms_to_1s"
    } else if ms < 2_000 {
        "1s_to_2s"
    } else if ms < 5_000 {
        "2s_to_5s"
    } else if ms < 10_000 {
        "5s_to_10s"
    } else if ms < 30_000 {
        "10s_to_30s"
    } else {
        "gte_30s"
    }
}

pub fn client_resource_is_valid(resource: &Value) -> bool {
    let Some(map) = resource.as_object() else {
        return false;
    };
    map.len() == CLIENT_RESOURCE_KEYS.len()
        && CLIENT_RESOURCE_KEYS
            .iter()
            .all(|key| map.contains_key(*key))
        && in_set(CLIENT_OS_FAMILIES, &resource["os_family"])
        && in_set(CLIENT_ARCHITECTURES, &resource["architecture"])
        && in_set(CLIENT_INSTALL_METHODS, &resource["install_method"])
        && resource["hermes_version"]
            .as_str()
            .is_some_and(|value| !value.is_empty() && value.len() <= 64)
}

/// Structured counter validation: rejects unknown keys and out-of-contract enum values.
pub fn counter_dimensions_are_valid(metric: &str, dimensions: &Value) -> bool {
    let Some(map) = dimensions.as_object() else {
        return false;
    };
    if !map.values().all(|value| value.is_string()) {
        return false;
    }
    let has = |key: &str| map.contains_key(key);
    let get = |key: &str| map.get(key).unwrap_or(&Value::Null);
    match metric {
        CLIENT_ACTIVE_METRIC => map.is_empty(),
        DELIVERY_METRIC => map.len() == 1 && has("event") && in_set(DELIVERY_EVENTS, get("event")),
        TASK_RECONCILIATION_METRIC | TASK_RECONCILIATION_MARK => {
            map.len() == 3
                && in_set(TASK_RECONCILIATION_EVENTS, get("event"))
                && in_set(EXECUTION_SURFACES, get("execution_surface"))
                && in_set(TASK_ENTRYPOINTS, get("entrypoint"))
        }
        MODEL_ROUTE_METRIC => {
            map.iter().all(|(key, _)| {
                matches!(
                    key.as_str(),
                    "model"
                        | "provider"
                        | "route_class"
                        | "provider_kind"
                        | "outcome"
                        | "error_class"
                        | "call_role"
                        | "entrypoint"
                )
            }) && ["route_class", "provider_kind"]
                .iter()
                .filter(|key| has(key))
                .all(|key| {
                    in_set(
                        if *key == "route_class" {
                            ROUTE_CLASSES
                        } else {
                            PROVIDER_KINDS
                        },
                        get(key),
                    )
                })
        }
        MODEL_ATTEMPT_METRIC => {
            map.len() == 7
                && in_set(MODEL_CALL_ROLES, get("call_role"))
                && in_set(MODEL_ERROR_CLASSES, get("error_class"))
                && in_set(MODEL_OUTCOMES, get("outcome"))
                && in_set(PROVIDER_KINDS, get("provider_kind"))
                && in_set(ROUTE_CLASSES, get("route_class"))
                && has("model")
                && has("provider")
        }
        EXTENSION_INSTALL_METRIC => {
            let keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
            let required: BTreeSet<&str> = ["kind", "source", "outcome"].into_iter().collect();
            keys.is_subset(
                &["kind", "source", "name", "outcome", "origin"]
                    .into_iter()
                    .collect(),
            ) && required.is_subset(&keys)
                && (!has("origin") || in_set(EXTENSION_INSTALL_ORIGINS, get("origin")))
        }
        TASK_STARTED_METRIC => {
            map.len() == 2
                && in_set(EXECUTION_SURFACES, get("execution_surface"))
                && in_set(TASK_ENTRYPOINTS, get("entrypoint"))
        }
        TASK_FINISHED_METRIC => {
            map.len() == 4
                && in_set(EXECUTION_SURFACES, get("execution_surface"))
                && in_set(TASK_ENTRYPOINTS, get("entrypoint"))
                && in_set(TASK_OUTCOMES, get("outcome"))
                && in_set(TASK_TERMINATIONS, get("termination"))
        }
        TASK_DURATION_METRIC => {
            map.len() == 3
                && in_set(EXECUTION_SURFACES, get("execution_surface"))
                && in_set(TASK_ENTRYPOINTS, get("entrypoint"))
                && in_set(DURATION_BUCKETS, get("duration_bucket"))
        }
        TOOL_CALL_METRIC | TOOL_LATENCY_METRIC => {
            has("tool")
                && has("outcome")
                && map.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "tool" | "toolset" | "outcome" | "latency_bucket" | "error_class"
                    )
                })
        }
        MODEL_TOKENS_METRIC => {
            map.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "direction" | "provider" | "model" | "route_class" | "provider_kind"
                )
            }) && has("direction")
                && map
                    .get("direction")
                    .is_some_and(|value| matches!(value.as_str(), Some("input" | "output")))
        }
        _ => true,
    }
}

pub fn is_counter_metric(metric: &str) -> bool {
    [
        CLIENT_ACTIVE_METRIC,
        MODEL_ROUTE_METRIC,
        MODEL_ATTEMPT_METRIC,
        TASK_STARTED_METRIC,
        TASK_FINISHED_METRIC,
        TASK_DURATION_METRIC,
        TOOL_CALL_METRIC,
        TOOL_LATENCY_METRIC,
        INSTALL_SNAPSHOT_METRIC,
        MODEL_TOKENS_METRIC,
        EXTENSION_INSTALL_METRIC,
        DELIVERY_METRIC,
        TASK_RECONCILIATION_METRIC,
    ]
    .contains(&metric)
}

pub fn is_sum_metric(metric: &str) -> bool {
    matches!(metric, MODEL_TOKENS_METRIC | DELIVERY_METRIC)
}

pub fn metric_identifier_is_valid(value: &str, max_length: usize) -> bool {
    if value.is_empty() || value.len() > max_length {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    value.chars().all(|c| {
        c.is_ascii_lowercase()
            || c.is_ascii_digit()
            || matches!(c, '.' | '_' | ':' | '/' | '@' | '+' | '-')
    })
}

pub fn model_metric_name(raw: Option<&str>, provider: &str, max_length: usize) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "unknown".into();
    };
    // Provider-owned fine-tunes and account-scoped paths never leave as model names.
    if raw.contains('/')
        && raw
            .split('/')
            .next()
            .is_some_and(|prefix| matches!(prefix, "accounts" | "ft" | "orgs"))
    {
        return "custom".into();
    }
    if raw.starts_with("ft:")
        || raw.contains(":ft-")
        || raw.contains(':') && raw.split(':').count() >= 4
    {
        return "custom".into();
    }
    let name = raw.strip_prefix(&format!("{provider}/")).unwrap_or(raw);
    if metric_identifier_is_valid(name, max_length) {
        name.to_owned()
    } else {
        "other".into()
    }
}

pub fn provider_metric_name(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "unknown".into();
    };
    let lower = raw.to_lowercase();
    let canonical = match lower.as_str() {
        "nous" | "nous-portal" | "nousresearch" | "nous_research" => "nous",
        "openai-api" | "openai_api" => "openai",
        "auto" | "unknown" | "none" => "unknown",
        _ => lower.as_str(),
    };
    if canonical.starts_with("custom:") || canonical == "custom" {
        return "custom".into();
    }
    if metric_identifier_is_valid(canonical, PROVIDER_IDENTIFIER_MAX_LENGTH) {
        canonical.to_owned()
    } else {
        "other".into()
    }
}

// ── Route attribution ───────────────────────────────────────────────────────

pub fn route_host(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = if let Some(after) = authority.strip_prefix('[') {
        after
            .split_once(']')
            .map(|(host, _)| host)
            .unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.trim_end_matches('.').to_lowercase()
}

pub fn route_class(base_url: &str) -> &'static str {
    let host = route_host(base_url);
    if host.is_empty() {
        return "unknown";
    }
    if host == "welcome-api.nousresearch.com" {
        return "welcome";
    }
    if host == "inference-api.nousresearch.com" {
        return "portal";
    }
    "other"
}

pub fn provider_kind(
    raw_provider: Option<&str>,
    base_url: &str,
    exported_provider: &str,
) -> &'static str {
    let raw = raw_provider.unwrap_or("").trim().to_lowercase();
    if raw.is_empty() || matches!(raw.as_str(), "auto" | "unknown" | "none") {
        return "unresolved";
    }
    if matches!(
        route_host(base_url).as_str(),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    ) {
        return "local";
    }
    if exported_provider != "custom" {
        return "shipped";
    }
    if raw == "custom" || raw.starts_with("custom:") {
        "custom"
    } else {
        "local"
    }
}

pub fn model_call_fields(kwargs: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let provider = provider_metric_name(kwargs.get("provider").and_then(Value::as_str));
    let kind = provider_kind(
        kwargs.get("provider").and_then(Value::as_str),
        kwargs.get("base_url").and_then(Value::as_str).unwrap_or(""),
        &provider,
    );
    if matches!(kind, "local" | "custom") {
        out.insert("model".into(), "custom".into());
        out.insert("provider".into(), provider);
        return out;
    }
    let response_model = kwargs.get("response_model").and_then(Value::as_str);
    let mut model = model_metric_name(response_model, &provider, MODEL_IDENTIFIER_MAX_LENGTH);
    if model == "unknown" {
        model = model_metric_name(
            kwargs.get("model").and_then(Value::as_str),
            &provider,
            MODEL_IDENTIFIER_MAX_LENGTH,
        );
    }
    out.insert("model".into(), model);
    out.insert("provider".into(), provider);
    out
}

pub fn call_route(event: &Value) -> BTreeMap<String, String> {
    let mut fields = model_call_fields(event);
    let base_url = event.get("base_url").and_then(Value::as_str).unwrap_or("");
    fields.insert(
        "provider_kind".into(),
        provider_kind(
            event.get("provider").and_then(Value::as_str),
            base_url,
            &fields["provider"],
        )
        .into(),
    );
    fields.insert("route_class".into(), route_class(base_url).into());
    fields
}

pub fn attempt_fields(
    route: &BTreeMap<String, String>,
    call_role: &str,
    outcome: &str,
    error_class: &str,
) -> BTreeMap<String, String> {
    let mut error_class = error_class;
    if outcome == "failed" && error_class == "none" {
        error_class = "unknown";
    }
    let kind = route.get("provider_kind").map(String::as_str).unwrap_or("");
    let rc = route.get("route_class").map(String::as_str).unwrap_or("");
    BTreeMap::from([
        (
            "call_role".into(),
            if MODEL_CALL_ROLES.contains(&call_role) {
                call_role
            } else {
                "primary"
            }
            .into(),
        ),
        (
            "error_class".into(),
            if MODEL_ERROR_CLASSES.contains(&error_class) {
                error_class
            } else {
                "unknown"
            }
            .into(),
        ),
        (
            "model".into(),
            route
                .get("model")
                .cloned()
                .unwrap_or_else(|| "unknown".into()),
        ),
        (
            "outcome".into(),
            if MODEL_OUTCOMES.contains(&outcome) {
                outcome
            } else {
                "failed"
            }
            .into(),
        ),
        (
            "provider".into(),
            route
                .get("provider")
                .cloned()
                .unwrap_or_else(|| "unknown".into()),
        ),
        (
            "provider_kind".into(),
            if PROVIDER_KINDS.contains(&kind) {
                kind
            } else {
                "unresolved"
            }
            .into(),
        ),
        (
            "route_class".into(),
            if ROUTE_CLASSES.contains(&rc) {
                rc
            } else {
                "unknown"
            }
            .into(),
        ),
    ])
}

pub fn model_error_class(reason: Option<&str>) -> &'static str {
    let Some(reason) = reason.map(|value| value.trim().to_lowercase()) else {
        return "unknown";
    };
    if reason.is_empty() || reason == "none" {
        return "unknown";
    }
    MODEL_ERROR_CLASSES
        .iter()
        .find(|candidate| **candidate == reason)
        .copied()
        .unwrap_or("unknown")
}

// ── Install origin (outermost wins) ─────────────────────────────────────────

thread_local! {
    static INSTALL_ORIGIN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Sets the origin for the closure; only the outermost scope wins.
pub fn with_install_origin<T>(origin: &str, run: impl FnOnce() -> T) -> T {
    let pushed = INSTALL_ORIGIN.with(|stack| {
        let mut stack = stack.borrow_mut();
        if stack.is_empty() {
            stack.push(origin.to_owned());
            true
        } else {
            false
        }
    });
    let result = run();
    if pushed {
        INSTALL_ORIGIN.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
    result
}

pub fn current_install_origin() -> Option<String> {
    INSTALL_ORIGIN.with(|stack| stack.borrow().first().cloned())
}

// ── Delivery bound ──────────────────────────────────────────────────────────

pub fn delivery_dimensions(event: &str) -> Result<Value, AppError> {
    if !DELIVERY_EVENTS.contains(&event) {
        return Err(AppError::InvalidInput(format!(
            "Unsupported delivery event: {event}"
        )));
    }
    Ok(json!({"event": event}))
}

/// One deferred additive counter increment the overflow bound may fold by key.
#[derive(Debug, Clone)]
pub struct CounterWrite {
    pub coalesce_key: Option<String>,
    pub amount: i64,
    pub operations: u64,
}

impl CounterWrite {
    pub fn new(coalesce_key: Option<String>, amount: i64) -> Self {
        Self {
            coalesce_key,
            amount,
            operations: 1,
        }
    }
}

/// A deferred queue item: either a foldable counter or an ordered stateful write.
#[derive(Debug, Clone)]
pub enum DeferredWrite {
    Counter(CounterWrite),
    Stateful(String),
}

impl DeferredWrite {
    fn operations(&self) -> u64 {
        match self {
            Self::Counter(write) => write.operations,
            Self::Stateful(_) => 1,
        }
    }
}

/// Fit a deferred queue under `limit`: fold additive counters by key first, then
/// drop the oldest entries if still over bound; returns `(kept, lost_operations)`.
pub fn bound_deferred_writes(
    pending: Vec<DeferredWrite>,
    limit: usize,
) -> (Vec<DeferredWrite>, u64) {
    if pending.len() <= limit {
        return (pending, 0);
    }
    let mut folded: Vec<DeferredWrite> = Vec::new();
    let mut first: BTreeMap<String, usize> = BTreeMap::new();
    for item in pending {
        match &item {
            DeferredWrite::Counter(counter) => {
                let Some(key) = counter.coalesce_key.clone() else {
                    folded.push(item);
                    continue;
                };
                if let Some(index) = first.get(&key).copied() {
                    if let DeferredWrite::Counter(existing) = &mut folded[index] {
                        existing.amount += counter.amount;
                        existing.operations += counter.operations;
                    }
                } else {
                    first.insert(key, folded.len());
                    folded.push(item);
                }
            }
            DeferredWrite::Stateful(_) => folded.push(item),
        }
    }
    if folded.len() <= limit {
        return (folded, 0);
    }
    let drop_count = folded.len() - limit;
    let lost: u64 = folded[..drop_count]
        .iter()
        .map(DeferredWrite::operations)
        .sum();
    (folded[drop_count..].to_vec(), lost)
}

// ── SQLite store ────────────────────────────────────────────────────────────

const CREATE_TELEMETRY_STATE_SQL: &str =
    "CREATE TABLE IF NOT EXISTS telemetry_state (key TEXT PRIMARY KEY, value TEXT NOT NULL)";
const CREATE_COUNTER_AGGREGATES_SQL: &str = "CREATE TABLE IF NOT EXISTS counter_aggregates (
    period_start TEXT NOT NULL,
    metric_name TEXT NOT NULL,
    hermes_version TEXT NOT NULL,
    os_family TEXT NOT NULL,
    architecture TEXT NOT NULL,
    install_method TEXT NOT NULL,
    dimensions_json TEXT NOT NULL,
    value INTEGER NOT NULL,
    packaged_value INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (period_start, metric_name, hermes_version, os_family, architecture, install_method, dimensions_json)
)";
const CREATE_PACKAGE_OUTBOX_SQL: &str = "CREATE TABLE IF NOT EXISTS package_outbox (
    package_id TEXT PRIMARY KEY,
    period_start TEXT NOT NULL,
    period_end TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    exported_at TEXT
)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterRow {
    pub period_start: String,
    pub metric_name: String,
    pub resource: BTreeMap<String, String>,
    pub dimensions: BTreeMap<String, String>,
    pub value: i64,
}

pub struct SharedMetricsStore {
    pub database_path: PathBuf,
    pub outbox_dir: PathBuf,
}

fn period_day() -> String {
    chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

fn json_map_to_btree(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_owned())))
        .collect()
}

fn btree_to_json(map: &BTreeMap<String, String>) -> Value {
    let mut object = Map::new();
    for (key, value) in map {
        object.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(object)
}

impl SharedMetricsStore {
    pub fn open(root: &Path) -> Result<Self, AppError> {
        let database_path = if root
            .extension()
            .is_some_and(|ext| ext == "sqlite3" || ext == "db")
        {
            root.to_path_buf()
        } else {
            root.join("metrics.sqlite3")
        };
        let outbox_dir = if root
            .extension()
            .is_some_and(|ext| ext == "sqlite3" || ext == "db")
        {
            root.parent().unwrap_or(root).join("outbox")
        } else {
            root.join("outbox")
        };
        if let Some(parent) = database_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let store = Self {
            database_path,
            outbox_dir,
        };
        store.init_schema()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&store.database_path, fs::Permissions::from_mode(0o600));
        }
        Ok(store)
    }

    fn connection(&self) -> Result<Connection, AppError> {
        let connection = Connection::open(&self.database_path)?;
        connection.busy_timeout(std::time::Duration::from_millis(250))?;
        Ok(connection)
    }

    fn init_schema(&self) -> Result<(), AppError> {
        let connection = self.connection()?;
        connection.execute_batch(&format!(
            "{CREATE_TELEMETRY_STATE_SQL}; {CREATE_COUNTER_AGGREGATES_SQL}; {CREATE_PACKAGE_OUTBOX_SQL};"
        ))?;
        Ok(())
    }

    pub fn validate_counter(
        &self,
        metric: &str,
        dimensions: &Value,
        resource: &Value,
    ) -> Result<(), AppError> {
        if !is_counter_metric(metric) {
            return Err(AppError::InvalidInput(format!(
                "Unknown counter metric: {metric}"
            )));
        }
        if !counter_dimensions_are_valid(metric, dimensions) {
            return Err(AppError::InvalidInput(format!(
                "Invalid dimensions for {metric}: {dimensions}"
            )));
        }
        if !client_resource_is_valid(resource) {
            return Err(AppError::InvalidInput(format!(
                "Invalid client resource: {resource}"
            )));
        }
        Ok(())
    }

    pub fn telemetry_state(&self, key: &str) -> Result<Option<String>, AppError> {
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT value FROM telemetry_state WHERE key = ?",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    }

    pub fn set_telemetry_state(&self, key: &str, value: &str) -> Result<(), AppError> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO telemetry_state(key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn record_counter(
        &self,
        metric: &str,
        dimensions: &Value,
        resource: &Value,
        amount: i64,
    ) -> Result<(), AppError> {
        self.record_counter_on_day(metric, dimensions, resource, &period_day(), amount)
    }

    pub fn record_counter_on_day(
        &self,
        metric: &str,
        dimensions: &Value,
        resource: &Value,
        day: &str,
        amount: i64,
    ) -> Result<(), AppError> {
        if amount < 0 {
            return Err(AppError::InvalidInput(
                "Counter amount must be non-negative".into(),
            ));
        }
        if amount > 1 && !is_sum_metric(metric) {
            return Err(AppError::InvalidInput(format!(
                "Counter {metric} only accepts amount 1"
            )));
        }
        self.validate_counter(metric, dimensions, resource)?;
        let normalized_resource = if metric == DELIVERY_METRIC {
            // Delivery health rows carry a placeholder resource so they group together.
            json!({
                "hermes_version": "unknown",
                "os_family": "unknown",
                "architecture": "unknown",
                "install_method": "unknown",
            })
        } else {
            self.validate_counter(metric, dimensions, resource)?;
            let mut map = Map::new();
            for key in CLIENT_RESOURCE_KEYS {
                map.insert((*key).into(), resource[*key].clone());
            }
            Value::Object(map)
        };
        let dimensions_json = serde_json::to_string(dimensions)
            .map_err(|error| AppError::Config(error.to_string()))?;
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO counter_aggregates(
                period_start, metric_name, hermes_version, os_family, architecture,
                install_method, dimensions_json, value, packaged_value
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0)
             ON CONFLICT(period_start, metric_name, hermes_version, os_family, architecture,
                         install_method, dimensions_json)
             DO UPDATE SET value = value + excluded.value",
            params![
                day,
                metric,
                normalized_resource["hermes_version"]
                    .as_str()
                    .unwrap_or("unknown"),
                normalized_resource["os_family"]
                    .as_str()
                    .unwrap_or("unknown"),
                normalized_resource["architecture"]
                    .as_str()
                    .unwrap_or("unknown"),
                normalized_resource["install_method"]
                    .as_str()
                    .unwrap_or("unknown"),
                dimensions_json,
                amount,
            ],
        )?;
        Ok(())
    }

    /// Record a counter exactly once per day, gated on telemetry_state.
    pub fn record_counter_once_per_day(
        &self,
        metric: &str,
        dimensions: &Value,
        resource: &Value,
    ) -> Result<bool, AppError> {
        self.validate_counter(metric, dimensions, resource)?;
        let day = period_day();
        let key = format!(
            "daily_once:{metric}:{day}:{}",
            serde_json::to_string(dimensions).unwrap_or_default()
        );
        let connection = self.connection()?;
        let inserted = connection.execute(
            "INSERT INTO telemetry_state(key, value) VALUES (?, ?) ON CONFLICT(key) DO NOTHING",
            params![key, day],
        )?;
        if inserted == 0 {
            return Ok(false);
        }
        self.record_counter(metric, dimensions, resource, 1)?;
        Ok(true)
    }

    pub fn counter_snapshot(&self) -> Result<Vec<CounterRow>, AppError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT period_start, metric_name, hermes_version, os_family, architecture,
                    install_method, dimensions_json, value
             FROM counter_aggregates
             ORDER BY period_start, metric_name, dimensions_json",
        )?;
        let mut rows = statement.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let dimensions_json: String = row.get(6)?;
            let dimensions = serde_json::from_str::<Value>(&dimensions_json)
                .map(|value| json_map_to_btree(&value))
                .unwrap_or_default();
            let resource = BTreeMap::from([
                ("hermes_version".into(), row.get::<_, String>(2)?),
                ("os_family".into(), row.get::<_, String>(3)?),
                ("architecture".into(), row.get::<_, String>(4)?),
                ("install_method".into(), row.get::<_, String>(5)?),
            ]);
            out.push(CounterRow {
                period_start: row.get(0)?,
                metric_name: row.get(1)?,
                resource,
                dimensions,
                value: row.get(7)?,
            });
        }
        Ok(out)
    }

    /// Apply one dead task ledger's counts and once-only claim in a single
    /// transaction. Returns false (rolling back) when the claim already exists.
    pub fn apply_task_ledger(
        &self,
        resource: &Value,
        identity: &str,
        counts: &[(BTreeMap<String, String>, i64)],
    ) -> Result<bool, AppError> {
        for (dimensions, _) in counts {
            self.validate_counter(
                TASK_RECONCILIATION_METRIC,
                &btree_to_json(dimensions),
                resource,
            )?;
        }
        let now = chrono::Utc::now();
        let day = now.date_naive().format("%Y-%m-%d").to_string();
        let cutoff = (now.date_naive() - chrono::Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        tx.execute(
            "DELETE FROM telemetry_state WHERE key > ? AND key < ? AND value < ?",
            params![
                TASK_APPLIED_STATE_PREFIX,
                format!("{TASK_APPLIED_STATE_PREFIX}\u{ffff}"),
                cutoff
            ],
        )?;
        let claim = format!("{TASK_APPLIED_STATE_PREFIX}{identity}");
        let inserted = tx.execute(
            "INSERT INTO telemetry_state(key, value) VALUES (?, ?) ON CONFLICT(key) DO NOTHING",
            params![claim, day],
        )?;
        if inserted == 0 {
            tx.commit()?;
            return Ok(false);
        }
        for (dimensions, amount) in counts {
            if *amount <= 0 {
                continue;
            }
            let mut resource_map = Map::new();
            for key in CLIENT_RESOURCE_KEYS {
                resource_map.insert((*key).into(), resource[*key].clone());
            }
            let resource_value = Value::Object(resource_map);
            let dimensions_value = btree_to_json(dimensions);
            let dimensions_json = serde_json::to_string(&dimensions_value)
                .map_err(|error| AppError::Config(error.to_string()))?;
            tx.execute(
                "INSERT INTO counter_aggregates(
                    period_start, metric_name, hermes_version, os_family, architecture,
                    install_method, dimensions_json, value, packaged_value
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0)
                 ON CONFLICT(period_start, metric_name, hermes_version, os_family, architecture,
                             install_method, dimensions_json)
                 DO UPDATE SET value = value + excluded.value",
                params![
                    day,
                    TASK_RECONCILIATION_METRIC,
                    resource_value["hermes_version"]
                        .as_str()
                        .unwrap_or("unknown"),
                    resource_value["os_family"].as_str().unwrap_or("unknown"),
                    resource_value["architecture"].as_str().unwrap_or("unknown"),
                    resource_value["install_method"]
                        .as_str()
                        .unwrap_or("unknown"),
                    dimensions_json,
                    amount,
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn install_id(&self) -> Result<String, AppError> {
        if let Some(existing) = self.telemetry_state("install_id")? {
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let seed = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            self.database_path.display()
        );
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(seed.as_bytes());
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            hex.push_str(&format!("{byte:02x}"));
        }
        let id = format!("sm-{hex}");
        self.set_telemetry_state("install_id", &id)?;
        Ok(id)
    }
}

// ── Task ledger reconciliation ──────────────────────────────────────────────

pub const LEDGER_DIRNAME: &str = "task_ledger";
pub const MAX_LEDGERS_PER_START: usize = 32;
pub const MAX_FILES_INSPECTED_PER_START: usize = 512;
pub const MAX_OPEN_PER_KEY: i64 = 1 << 31;
pub const APPLIED_STATE_PREFIX: &str = "task_ledger_applied:";
pub const TASK_APPLIED_STATE_PREFIX: &str = APPLIED_STATE_PREFIX;

pub fn ledger_dir(home: &Path) -> PathBuf {
    home.join("telemetry")
        .join("shared_metrics")
        .join(LEDGER_DIRNAME)
}

pub fn purge_task_ledgers(home: &Path) {
    let _ = fs::remove_dir_all(ledger_dir(home));
}

/// `(dimensions, count)` per surface/entrypoint a dead ledger left open.
pub fn interrupted_counts(record: &Value) -> Vec<(BTreeMap<String, String>, i64)> {
    let mut totals: BTreeMap<(String, String), i64> = BTreeMap::new();
    if let Some(opened) = record.get("open").and_then(Value::as_object) {
        for (key, count) in opened {
            let Some(count) = count.as_i64() else {
                continue;
            };
            if count <= 0 {
                continue;
            }
            let (surface, entrypoint) = key.split_once('|').unwrap_or((key.as_str(), ""));
            let surface = if EXECUTION_SURFACES.contains(&surface) {
                surface
            } else {
                "unknown"
            };
            let entrypoint = if TASK_ENTRYPOINTS.contains(&entrypoint) {
                entrypoint
            } else {
                "unknown"
            };
            let entry = totals
                .entry((surface.to_owned(), entrypoint.to_owned()))
                .or_insert(0);
            *entry = (*entry).saturating_add(count).min(MAX_OPEN_PER_KEY);
        }
    }
    totals
        .into_iter()
        .map(|((surface, entrypoint), count)| {
            (
                BTreeMap::from([
                    ("entrypoint".into(), entrypoint),
                    ("event".into(), "interrupted".into()),
                    ("execution_surface".into(), surface),
                ]),
                count,
            )
        })
        .collect()
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Stable once-only key for one ledger: pid file name plus owner start time and counts.
pub fn ledger_identity(name: &str, record: &Value) -> String {
    let base = name.split(".json").next().unwrap_or(name);
    let payload = if record.is_object() {
        json!({
            "name": base,
            "start_time": record.get("start_time").cloned().unwrap_or(Value::Null),
            "open": record.get("open").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({"name": base})
    };
    let digest = sha256(canonical_json(&payload).as_bytes());
    digest[..32].to_owned()
}

fn sha256(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 22 is starttime; fields after the parenthesized comm start at index 2.
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    fields.get(19).and_then(|value| value.parse().ok())
}

#[cfg(windows)]
fn process_start_time(pid: u32) -> Option<u64> {
    if pid == std::process::id() {
        // Ledger writes and scans reuse this process's creation time; avoid a
        // PowerShell launch per open/close.
        static OWN: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        return *OWN.get_or_init(|| windows_process_start_time(pid));
    }
    windows_process_start_time(pid)
}

#[cfg(windows)]
fn windows_process_start_time(pid: u32) -> Option<u64> {
    // 100ns ticks since the Unix epoch-independent Windows epoch; stable across
    // timezone/DST changes and comparable with a previously recorded value.
    let script = format!(
        "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; if ($p) {{ $p.StartTime.ToUniversalTime().Ticks }}"
    );
    let output = crate::util::hidden_command("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(windows)]
fn windows_pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let output = crate::util::hidden_command("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        // Probe failure is not proof of death.
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let wanted = pid.to_string();
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        line.split(',')
            .nth(1)
            .is_some_and(|field| field.trim_matches('"') == wanted)
    })
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // Signal 0 probes existence without delivering a signal.
        let result = std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        result.is_ok_and(|status| status.success())
    }
    #[cfg(windows)]
    {
        windows_pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// Positive proof the ledger's owner is gone: pid gone, or start time mismatch.
fn owner_is_dead(record: &Value) -> bool {
    let Some(pid) = record
        .get("pid")
        .and_then(Value::as_i64)
        .filter(|pid| *pid > 0)
        .map(|pid| pid as u32)
    else {
        return false;
    };
    if !pid_alive(pid) {
        return true;
    }
    match record.get("start_time").and_then(Value::as_u64) {
        Some(recorded) => process_start_time(pid).is_some_and(|current| current != recorded),
        None => false,
    }
}

fn default_resource() -> Value {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        "x86" => "x86",
        "arm" => "arm",
        _ => "unknown",
    };
    json!({
        "hermes_version": "unknown",
        "os_family": os,
        "architecture": arch,
        "install_method": "unknown",
    })
}

/// Report dead task ledgers under `home`. Returns the number of ledgers settled.
pub fn report_dead_task_ledgers(home: &Path) -> Result<usize, AppError> {
    report_dead_task_ledgers_with_resource(home, &default_resource())
}

pub fn report_dead_task_ledgers_with_resource(
    home: &Path,
    resource: &Value,
) -> Result<usize, AppError> {
    let directory = ledger_dir(home);
    if !directory.exists() {
        return Ok(0);
    }
    let own_name = format!("{}.json", std::process::id());
    let mut entries: Vec<PathBuf> = fs::read_dir(&directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            !name.starts_with('.') && name.contains(".json") && name != own_name
        })
        .collect();
    entries.sort();
    // Rotates the inspected window across processes using .scan-offset.
    let offset_path = directory.join(".scan-offset");
    let offset: usize = fs::read_to_string(&offset_path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
        % entries.len().max(1);
    let ordered: Vec<PathBuf> = entries
        .iter()
        .cycle()
        .skip(offset)
        .take(entries.len())
        .cloned()
        .collect();
    let mut inspected = 0usize;
    let mut settled = 0usize;
    let mut next_offset = offset;
    let store: Option<SharedMetricsStore> = if ordered.is_empty() {
        None
    } else {
        Some(SharedMetricsStore::open(
            &home.join("telemetry").join("shared_metrics"),
        )?)
    };
    for path in ordered {
        if inspected >= MAX_FILES_INSPECTED_PER_START || settled >= MAX_LEDGERS_PER_START {
            break;
        }
        inspected += 1;
        next_offset = offset + inspected;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let Some(record) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        if record.get("state").and_then(Value::as_str) != Some("running") {
            continue;
        }
        if !owner_is_dead(&record) {
            continue;
        }
        let counts = interrupted_counts(&record);
        let identity = ledger_identity(name, &record);
        let Some(store) = store.as_ref() else {
            continue;
        };
        // A busy/failing store raises before deleting: keep the ledger for the next pass.
        store.apply_task_ledger(resource, &identity, &counts)?;
        let _ = fs::remove_file(&path);
        settled += 1;
    }
    let _ = fs::write(&offset_path, next_offset.to_string());
    Ok(settled)
}

/// Scan each home once per process.
pub fn report_dead_task_ledgers_once(home: &Path) -> Result<usize, AppError> {
    thread_local! {
        static SCANNED: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
    }
    let canonical = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let should_scan = SCANNED.with(|scanned| scanned.borrow_mut().insert(canonical));
    if should_scan {
        report_dead_task_ledgers(home)
    } else {
        Ok(0)
    }
}

/// Per-process open-task ledger (`.json` under the profile's ledger dir).
pub struct TaskLedger {
    home: PathBuf,
    open: BTreeMap<u64, String>,
    next_id: u64,
}

impl TaskLedger {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            open: BTreeMap::new(),
            next_id: 1,
        }
    }

    pub fn path(&self) -> PathBuf {
        ledger_dir(&self.home).join(format!("{}.json", std::process::id()))
    }

    fn key(fields: &BTreeMap<String, String>) -> String {
        format!(
            "{}|{}",
            fields
                .get("execution_surface")
                .map(String::as_str)
                .unwrap_or("unknown"),
            fields
                .get("entrypoint")
                .map(String::as_str)
                .unwrap_or("unknown")
        )
    }

    /// Open a task; returns its ledger handle to close later.
    pub fn opened(&mut self, fields: &BTreeMap<String, String>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.open.insert(id, Self::key(fields));
        let _ = self.write();
        id
    }

    pub fn closed(&mut self, handle: u64) {
        if self.open.remove(&handle).is_none() {
            return;
        }
        if self.open.is_empty() {
            let _ = fs::remove_file(self.path());
        } else {
            let _ = self.write();
        }
    }

    pub fn discard(&mut self) {
        self.open.clear();
        let _ = fs::remove_file(self.path());
    }

    fn write(&self) -> std::io::Result<()> {
        let path = self.path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut open = Map::new();
        for key in self.open.values() {
            let count = open.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
            open.insert(key.clone(), json!(count));
        }
        let pid = std::process::id();
        let record = json!({
            "pid": pid,
            "start_time": process_start_time(pid),
            "state": "running",
            "open": open,
        });
        let tmp = path.with_file_name(format!(
            ".{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        fs::write(&tmp, serde_json::to_vec(&record).unwrap_or_default())?;
        fs::rename(&tmp, &path)
    }
}
