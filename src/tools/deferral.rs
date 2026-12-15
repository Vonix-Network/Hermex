//! Progressive tool disclosure (`tools.tool_search`, v1.0.4): deferral classification,
//! the budgeted deferred-catalog listing, the BM25 search index, the three bridge tools
//! (`tool_search`, `tool_describe`, `tool_call`), and toolset selection/scoping.
//!
//! The upstream implementation lives in `tools/deferral.py`, `tools/tool_search_catalog.py`
//! and `tools/toolsets.py`. This port keeps the same public contract over JSON tool-def
//! objects (`{"type":"function","function":{...}}`) so it composes with
//! [`super::ToolRegistry::definitions`].

use super::catalogue::oracle_tool;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const TOOL_SEARCH_NAME: &str = "tool_search";
pub const TOOL_DESCRIBE_NAME: &str = "tool_describe";
pub const TOOL_CALL_NAME: &str = "tool_call";
pub const BRIDGE_TOOL_NAMES: &[&str] = &[TOOL_SEARCH_NAME, TOOL_DESCRIBE_NAME, TOOL_CALL_NAME];
/// Chars-per-token rule of thumb; 4.0 slightly underestimates (fewer false activations).
pub const CHARS_PER_TOKEN: f64 = 4.0;
pub const MIN_QUERY_TERM_COVERAGE: f64 = 0.5;
pub const MIN_ANSWERABLE_TERMS_FOR_COVERAGE: usize = 4;
pub const CATALOG_SUMMARY_MAX_CHARS: usize = 80;
pub const MAX_QUERIES_PER_CALL: usize = 7;
pub const MAX_DESCRIBE_NAMES_PER_CALL: usize = 10;
pub const CONNECTOR_BATCH_SENTINEL: &str = "__connector_batch__";

/// Core tools shared by CLI and messaging platforms; never deferred by default.
pub const HERMES_CORE_TOOLS: &[&str] = &[
    "web_search",
    "web_extract",
    "terminal",
    "process_manage",
    "read_file",
    "write_file",
    "patch",
    "search_files",
    "vision_analyze",
    "image_generate",
    "skills_list",
    "skill_view",
    "skill_manage",
    "browser_exec",
    "browser_cdp",
    "browser_dialog",
    "browser_vault",
    "text_to_speech",
    "todo_list",
    "memory",
    "session_search",
    "clarify",
    "execute_code",
    "delegate_task",
    "cronjob_manage",
    "kanban_show",
    "kanban_list",
    "kanban_complete",
    "kanban_block",
    "kanban_request_review",
    "kanban_request_changes",
    "kanban_heartbeat",
    "kanban_comment",
    "kanban_create",
    "kanban_link",
    "kanban_unblock",
    "kanban_attach",
    "kanban_attach_url",
    "kanban_attachments",
    "computer_use",
    "manage_connections",
];

/// Toolsets a client adds to its own sessions; never config.
pub const CLIENT_SURFACE_TOOLSETS: &[&str] = &["project", "desktop_ui", "catalog"];

/// Curated default deferred tools (`DEFAULT_CONFIG["tools"]["tool_search"]["defer"]`).
pub const DEFAULT_DEFERRED_TOOLS: &[&str] = &[
    "computer_use",
    "session_search",
    "image_generate",
    "todo_list",
    "process_manage",
    "cronjob_manage",
    "browser_vault",
    "text_to_speech",
    "drive_preview",
    "gui_tour",
    "desktop_preview",
    "annotate_preview",
    "manage_catalog",
    "show_tip",
    "desktop_project",
    "close_terminal",
    "set_theme",
    "read_terminal",
    "read_window_below",
    "focus_pane",
];

fn core_tool_names() -> BTreeSet<&'static str> {
    HERMES_CORE_TOOLS.iter().copied().collect()
}

fn direct_surface_toolsets() -> BTreeSet<&'static str> {
    let mut sets: BTreeSet<&'static str> = CLIENT_SURFACE_TOOLSETS.iter().copied().collect();
    sets.insert("onboarding");
    sets
}

pub fn is_bridge_tool(name: &str) -> bool {
    BRIDGE_TOOL_NAMES.contains(&name)
}

/// Tri-state setting: `auto` and `on` both activate whenever a deferrable tool exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriState {
    Auto,
    On,
    Off,
}

impl TriState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Bool(true) => Self::On,
            Value::Bool(false) => Self::Off,
            Value::Number(number) => match number.as_i64() {
                Some(1) => Self::On,
                Some(0) => Self::Off,
                _ => Self::Auto,
            },
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "auto" => Self::Auto,
                "on" | "true" | "1" | "yes" => Self::On,
                "off" | "false" | "0" | "no" => Self::Off,
                _ => Self::Auto,
            },
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSearchConfig {
    pub enabled: TriState,
    pub threshold_pct: f64,
    pub search_default_limit: usize,
    pub max_search_limit: usize,
    pub listing: TriState,
    pub listing_max_tokens: usize,
    /// `None` = curated default; an explicit list replaces it wholesale (`[]` = defer none).
    pub defer_tools: Option<BTreeSet<String>>,
}

impl Default for ToolSearchConfig {
    fn default() -> Self {
        Self {
            enabled: TriState::Auto,
            threshold_pct: 5.0,
            search_default_limit: 5,
            max_search_limit: 25,
            listing: TriState::Auto,
            listing_max_tokens: 4000,
            defer_tools: None,
        }
    }
}

impl ToolSearchConfig {
    pub fn from_raw(raw: Option<&Value>) -> Self {
        let mut config = Self::default();
        let Some(Value::Object(raw)) = raw else {
            config.enabled = match raw {
                Some(Value::Bool(false)) => TriState::Off,
                _ => TriState::Auto,
            };
            return config;
        };
        let raw_int = |key: &str, fallback: usize, lo: usize, hi: usize| -> usize {
            clamp_int(raw.get(key), fallback, lo, hi)
        };
        let max_search_limit = raw_int("max_search_limit", 25, 1, 50);
        config.max_search_limit = max_search_limit;
        config.search_default_limit = raw_int("search_default_limit", 5, 1, max_search_limit);
        config.threshold_pct = clamp_f64(raw.get("threshold_pct"), 5.0, 0.0, 100.0);
        config.listing_max_tokens = raw_int("listing_max_tokens", 4000, 200, 60000);
        config.enabled = raw
            .get("enabled")
            .map(TriState::from_value)
            .unwrap_or(TriState::Auto);
        config.listing = raw
            .get("listing")
            .map(TriState::from_value)
            .unwrap_or(TriState::Auto);
        config.defer_tools = match raw.get("defer") {
            None => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| value_text(item).trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect(),
            ),
            Some(_) => None,
        };
        config
    }

    pub fn effective_defer_tools(&self) -> BTreeSet<String> {
        match &self.defer_tools {
            Some(set) => set.clone(),
            None => DEFAULT_DEFERRED_TOOLS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn clamp_int(value: Option<&Value>, fallback: usize, lo: usize, hi: usize) -> usize {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        Some(Value::Bool(flag)) => Some(i64::from(*flag)),
        _ => None,
    }
    .unwrap_or(fallback as i64);
    parsed.clamp(lo as i64, hi as i64) as usize
}

fn clamp_f64(value: Option<&Value>, fallback: f64, lo: f64, hi: f64) -> f64 {
    let parsed = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
    .unwrap_or(fallback);
    parsed.clamp(lo, hi)
}

pub fn is_deferrable_tool_name(name: &str, defer_tools: Option<&BTreeSet<String>>) -> bool {
    if is_bridge_tool(name) {
        return false;
    }
    if defer_tools.is_some_and(|set| set.contains(name)) {
        return true;
    }
    if HERMES_CORE_TOOLS.contains(&name) {
        return false;
    }
    let Some(entry) = oracle_tool(name) else {
        return false;
    };
    let toolset = entry.toolset;
    toolset.starts_with("mcp-") || (!direct_surface_toolsets().contains(toolset))
}

fn tool_fn(def: &Value) -> Option<&Map<String, Value>> {
    def.get("function").and_then(Value::as_object)
}

pub fn tool_def_name(def: &Value) -> &str {
    tool_fn(def)
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub fn tool_def_description(def: &Value) -> &str {
    tool_fn(def)
        .and_then(|function| function.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub fn tool_def_parameters(def: &Value) -> Value {
    tool_fn(def)
        .and_then(|function| function.get("parameters"))
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}))
}

pub fn tool_def_required(def: &Value) -> Vec<String> {
    tool_fn(def)
        .and_then(|function| function.get("parameters"))
        .and_then(|parameters| parameters.get("required"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Split tool defs into `(visible, deferrable)`; bridge tools are dropped.
pub fn classify_tools(
    tool_defs: &[Value],
    defer_tools: Option<&BTreeSet<String>>,
) -> (Vec<Value>, Vec<Value>) {
    let mut visible = Vec::new();
    let mut deferrable = Vec::new();
    for def in tool_defs {
        let name = tool_def_name(def);
        if is_bridge_tool(name) {
            continue;
        }
        if is_deferrable_tool_name(name, defer_tools) {
            deferrable.push(def.clone());
        } else {
            visible.push(def.clone());
        }
    }
    (visible, deferrable)
}

pub fn estimate_tokens_from_schemas(tool_defs: &[Value]) -> usize {
    let chars: usize = tool_defs
        .iter()
        .map(|def| {
            serde_json::to_string(def)
                .map(|s| s.chars().count())
                .unwrap_or(0)
        })
        .sum();
    (chars as f64 / CHARS_PER_TOKEN).ceil() as usize
}

pub fn should_activate(
    config: &ToolSearchConfig,
    deferrable_tokens: usize,
    _context_length: Option<usize>,
    connections_granted: bool,
) -> bool {
    if config.enabled == TriState::Off {
        return false;
    }
    if deferrable_tokens > 0 {
        return true;
    }
    connections_granted
}

pub fn listing_token_budget(config: &ToolSearchConfig, context_length: Option<usize>) -> usize {
    let pct_leg = match context_length {
        Some(context) if context > 0 => (context as f64 * (config.threshold_pct / 100.0)) as usize,
        _ => 10_000,
    };
    config.listing_max_tokens.min(pct_leg)
}

fn bridge_schema(name: &str, description: String, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
            }
        }
    })
}

const CONNECTIONS_HINT: &str = " Searches also cover the user's connected app accounts, whose tools are hosted and so never listed here (results named `connectors__<app>__<tool>`); `manage_connections` checks or connects an account and installs MCP servers.";

pub fn bridge_tool_schemas(
    deferred_count: usize,
    listing: Option<&str>,
    listing_form: &str,
    connections_granted: bool,
) -> Vec<Value> {
    let mut description = if deferred_count > 0 {
        format!("Search {deferred_count} additional tools that are loaded on demand. ")
    } else {
        "Search remote connector tools (email, calendars, issue trackers, and more). ".to_owned()
    };
    description.push_str(&format!(
        "Send one keyword query per capability you need; returns matching tool names and descriptions. Then `{TOOL_DESCRIBE_NAME}` loads schemas and `{TOOL_CALL_NAME}` invokes. Tools already in your tool list need no search."
    ));
    if connections_granted {
        description.push_str(CONNECTIONS_HINT);
    }
    if let Some(listing) = listing {
        if listing_form == "groups" {
            description.push_str("\n\nThe servers below are connected and their tools ARE available through this bridge. For any request in these domains, search here FIRST — do not claim the capability is unavailable and do not substitute a generic tool (terminal/browser) without searching.\n\n");
            description.push_str(listing);
        } else {
            description.push_str(&format!(
                "\n\nEvery tool listed below exists: never call it unavailable, and go straight to `{TOOL_DESCRIBE_NAME}` when you see the exact name."
            ));
            if listing_form == "mixed" {
                description.push_str(&format!(
                    " For servers marked 'names not listed', the tools exist too — find them with `{TOOL_SEARCH_NAME}` before concluding anything is missing."
                ));
            }
            description.push_str("\n\n");
            description.push_str(listing);
        }
    }

    vec![
        bridge_schema(
            TOOL_SEARCH_NAME,
            description,
            json!({
                "queries": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "One query per capability: service + action + object keywords (e.g. ['gmail send email', 'github create issue']), never a question; every word must match tool text. Searched in parallel."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max matches per query (default 5)."
                }
            }),
            &["queries"],
        ),
        bridge_schema(
            TOOL_DESCRIBE_NAME,
            format!(
                "Load the full JSON schemas for tools returned by `{TOOL_SEARCH_NAME}`. Required before `{TOOL_CALL_NAME}` if a tool's parameters are unknown. Batch every schema you need into one call."
            ),
            json!({
                "names": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Exact tool names (as returned by tool_search). A single string is accepted and treated as one name."
                }
            }),
            &["names"],
        ),
        bridge_schema(
            TOOL_CALL_NAME,
            format!(
                "Invoke deferred tools: `calls` is an array of {{name, arguments}}, one entry per invocation (batch independent calls; results come back in order). Arguments match the schema from `{TOOL_DESCRIBE_NAME}`; approvals and hooks apply as usual."
            ),
            json!({
                "calls": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Exact tool name to invoke."},
                            "arguments": {"type": "object", "description": "Arguments matching the tool schema."}
                        },
                        "required": ["name", "arguments"]
                    },
                    "description": "One or more independent deferred tool invocations."
                }
            }),
            &["calls"],
        ),
    ]
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblyResult {
    pub tool_defs: Vec<Value>,
    pub activated: bool,
    pub deferred_count: usize,
    pub deferred_tokens: usize,
    pub threshold_tokens: usize,
    /// 0 = passthrough; 1 = bridge + listing; 2 = bare bridge / server summary.
    pub tier: u8,
    pub listing_form: String,
}

pub fn assemble_tool_defs(
    tool_defs: &[Value],
    context_length: Option<usize>,
    config: &ToolSearchConfig,
) -> AssemblyResult {
    let incoming: Vec<Value> = tool_defs
        .iter()
        .filter(|def| !is_bridge_tool(tool_def_name(def)))
        .cloned()
        .collect();
    let defer_set = config.effective_defer_tools();
    let (visible, deferrable) = classify_tools(&incoming, Some(&defer_set));
    let connections_granted = incoming
        .iter()
        .any(|def| tool_def_name(def) == "manage_connections");
    if deferrable.is_empty() {
        if should_activate(config, 0, context_length, connections_granted) {
            let mut tool_defs = incoming;
            tool_defs.extend(bridge_tool_schemas(0, None, "none", connections_granted));
            return AssemblyResult {
                tool_defs,
                activated: true,
                threshold_tokens: 0,
                tier: 2,
                listing_form: "none".to_owned(),
                ..Default::default()
            };
        }
        return AssemblyResult {
            tool_defs: incoming,
            listing_form: "none".to_owned(),
            ..Default::default()
        };
    }
    let deferred_tokens = estimate_tokens_from_schemas(&deferrable);
    if !should_activate(config, deferred_tokens, context_length, false) {
        return AssemblyResult {
            tool_defs: incoming,
            deferred_count: deferrable.len(),
            deferred_tokens,
            threshold_tokens: (context_length.unwrap_or(0) as f64 * (config.threshold_pct / 100.0))
                as usize,
            listing_form: "none".to_owned(),
            ..Default::default()
        };
    }
    let listing_budget = listing_token_budget(config, context_length);
    let (listing, listing_form) = if config.listing == TriState::Off {
        (None, "none")
    } else {
        build_catalog_listing_with_form(&deferrable, listing_budget)
    };
    let listing_form = listing_form.to_owned();
    let bridge = bridge_tool_schemas(
        deferrable.len(),
        listing.as_deref(),
        &listing_form,
        connections_granted,
    );
    let mut assembled = visible;
    assembled.extend(bridge);
    let tier = if matches!(listing_form.as_str(), "full" | "names" | "mixed") {
        1
    } else {
        2
    };
    AssemblyResult {
        tool_defs: assembled,
        activated: true,
        deferred_count: deferrable.len(),
        deferred_tokens,
        threshold_tokens: listing_budget,
        tier,
        listing_form,
    }
}

// ── Deferred catalog: BM25 ──────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogEntry {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// `mcp` | `plugin` | `other`
    pub source: String,
    /// Toolset name, e.g. `mcp-github`.
    pub source_name: String,
    tokens: Vec<String>,
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            tokens.push(stem(&current));
            current.clear();
        }
    }
    if !current.is_empty() {
        tokens.push(stem(&current));
    }
    tokens
}

/// Small English normalizer: enough for the shared query/index vocabulary (plurals and
/// common verb suffixes) without a stemmer dependency.
fn stem(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    if lower.len() > 4 && lower.ends_with("ies") {
        return format!("{}y", &lower[..lower.len() - 3]);
    }
    for suffix in ["ing", "ed", "es", "s"] {
        if lower.len() > suffix.len() + 2 && lower.ends_with(suffix) {
            return lower[..lower.len() - suffix.len()].to_owned();
        }
    }
    lower
}

fn listing_group_label(source_name: &str) -> &str {
    let label = if source_name.is_empty() {
        "other"
    } else {
        source_name
    };
    label.strip_prefix("mcp-").unwrap_or(label)
}

fn classify_source(name: &str) -> (String, String) {
    let Some(entry) = oracle_tool(name) else {
        return ("other".to_owned(), String::new());
    };
    let source = if entry.toolset.starts_with("mcp-") {
        "mcp"
    } else {
        "plugin"
    };
    (source.to_owned(), entry.toolset.to_owned())
}

fn entry_search_text(def: &Value, source_label: &str) -> String {
    let name = tool_def_name(def);
    let name = name.strip_prefix("mcp__").unwrap_or(name);
    let name_words: String = name
        .chars()
        .map(|ch| {
            if matches!(ch, '_' | '.' | ':' | '-') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let extra = if !source_label.is_empty()
        && !name_words
            .split_whitespace()
            .any(|word| word == source_label)
    {
        source_label
    } else {
        ""
    };
    let params = tool_def_parameters(def);
    let param_names = params
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| props.keys().cloned().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    format!(
        "{name_words} {extra} {} {param_names}",
        tool_def_description(def)
    )
}

pub fn build_catalog(tool_defs: &[Value]) -> Vec<CatalogEntry> {
    let mut catalog = Vec::new();
    for def in tool_defs {
        let name = tool_def_name(def);
        if name.is_empty() {
            continue;
        }
        let (source, source_name) = classify_source(name);
        let source_label = if source_name.is_empty() {
            ""
        } else {
            listing_group_label(&source_name)
        };
        let tokens = tokenize(&entry_search_text(def, source_label));
        catalog.push(CatalogEntry {
            name: name.to_owned(),
            description: tool_def_description(def).to_owned(),
            schema: def.clone(),
            source,
            source_name,
            tokens,
        });
    }
    catalog
}

struct CorpusStats {
    doc_lengths: Vec<usize>,
    avg_dl: f64,
    doc_freq: BTreeMap<String, usize>,
    n_docs: usize,
}

fn corpus_stats(catalog: &[CatalogEntry]) -> CorpusStats {
    let doc_lengths: Vec<usize> = catalog.iter().map(|e| e.tokens.len()).collect();
    let avg_dl = doc_lengths.iter().sum::<usize>() as f64 / doc_lengths.len().max(1) as f64;
    let mut doc_freq = BTreeMap::new();
    for entry in catalog {
        let unique: BTreeSet<&String> = entry.tokens.iter().collect();
        for token in unique {
            *doc_freq.entry(token.clone()).or_insert(0) += 1;
        }
    }
    CorpusStats {
        doc_lengths,
        avg_dl,
        doc_freq,
        n_docs: catalog.len(),
    }
}

fn bm25_score(
    query_tokens: &[String],
    doc_tokens: &[String],
    stats: &CorpusStats,
    index: usize,
) -> f64 {
    let doc_len = stats.doc_lengths[index] as f64;
    let mut tf: BTreeMap<&str, usize> = BTreeMap::new();
    for token in doc_tokens {
        *tf.entry(token.as_str()).or_insert(0) += 1;
    }
    let k1 = 1.5;
    let b = 0.75;
    let mut score = 0.0;
    for q in query_tokens {
        let df = stats.doc_freq.get(q).copied().unwrap_or(0);
        let freq = tf.get(q.as_str()).copied().unwrap_or(0);
        if df > 0 && freq > 0 {
            let idf = (1.0 + (stats.n_docs as f64 - df as f64 + 0.5) / (df as f64 + 0.5)).ln();
            let freq = freq as f64;
            score += idf * freq * (k1 + 1.0)
                / (freq + k1 * (1.0 - b + b * doc_len / stats.avg_dl.max(1.0)));
        }
    }
    score
}

fn required_term_coverage(answerable_term_count: usize) -> usize {
    if answerable_term_count < MIN_ANSWERABLE_TERMS_FOR_COVERAGE {
        1
    } else {
        (answerable_term_count as f64 * MIN_QUERY_TERM_COVERAGE).ceil() as usize
    }
}

pub fn search_catalog(catalog: &[CatalogEntry], query: &str, limit: usize) -> Vec<CatalogEntry> {
    if catalog.is_empty() || limit == 0 {
        return Vec::new();
    }
    let query_tokens = tokenize(query);
    if query_tokens.is_empty() {
        return Vec::new();
    }
    let stats = corpus_stats(catalog);
    let rarest = query_tokens
        .iter()
        .map(|token| stats.doc_freq.get(token).copied().unwrap_or(0))
        .min()
        .unwrap_or(0);
    let gates: BTreeSet<&String> = query_tokens
        .iter()
        .filter(|token| stats.doc_freq.get(*token).copied().unwrap_or(0) == rarest)
        .collect();
    let answerable: BTreeSet<&String> = query_tokens
        .iter()
        .filter(|token| stats.doc_freq.get(*token).copied().unwrap_or(0) > 0)
        .collect();
    let required_terms = required_term_coverage(answerable.len());
    let exact_name = query.trim().to_ascii_lowercase();

    let mut scored: Vec<(f64, usize)> = catalog
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            if entry.name.to_ascii_lowercase() == exact_name {
                return true;
            }
            let tokens: BTreeSet<&str> = entry.tokens.iter().map(String::as_str).collect();
            let has_gate = gates.iter().any(|gate| tokens.contains(gate.as_str()));
            let matched = answerable
                .iter()
                .filter(|term| tokens.contains(term.as_str()))
                .count();
            has_gate && matched >= required_terms
        })
        .map(|(index, entry)| {
            let score = if entry.name.to_ascii_lowercase() == exact_name {
                f64::INFINITY
            } else {
                bm25_score(&query_tokens, &entry.tokens, &stats, index)
            };
            (score, index)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| catalog[a.1].name.cmp(&catalog[b.1].name))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, index)| catalog[index].clone())
        .collect()
}

/// First sentence of a description, clipped to `max_chars` on a word boundary.
pub fn short_desc(description: &str, max_chars: usize) -> String {
    let text = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = text.chars().collect();
    let mut end = None;
    for (index, ch) in chars.iter().enumerate() {
        if matches!(ch, '.' | '!' | '?') {
            let at_end = index + 1 == chars.len() || chars[index + 1].is_whitespace();
            if at_end {
                let prefix: String = chars[..=index].iter().collect();
                let lower = prefix.to_ascii_lowercase();
                if !(lower.ends_with("e.g.") || lower.ends_with("i.e.") || lower.ends_with("etc."))
                {
                    end = Some(index + 1);
                    break;
                }
            }
        }
    }
    let sentence: String = chars[..end.unwrap_or(chars.len())].iter().collect();
    if sentence.chars().count() <= max_chars {
        return sentence;
    }
    let clipped: String = sentence.chars().take(max_chars).collect();
    let clipped = match clipped.rfind(' ') {
        Some(index) if index > 0 => &clipped[..index],
        _ => &clipped[..],
    };
    format!("{}…", clipped.trim_end_matches([',', ';', ':', ' ']))
}

/// Render the deferred-catalog manifest, degrading full → names → mixed → groups.
pub fn build_catalog_listing_with_form(
    deferrable: &[Value],
    max_tokens: usize,
) -> (Option<String>, &'static str) {
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for def in deferrable {
        let name = tool_def_name(def);
        if name.is_empty() {
            continue;
        }
        let (_, source_name) = classify_source(name);
        let label = listing_group_label(&source_name).to_owned();
        groups.entry(label).or_default().push((
            name.to_owned(),
            short_desc(tool_def_description(def), CATALOG_SUMMARY_MAX_CHARS),
        ));
    }
    if groups.is_empty() {
        return (None, "none");
    }
    let render_group = |label: &str, mode: &str| -> String {
        let mut tools = groups.get(label).cloned().unwrap_or_default();
        tools.sort();
        if mode == "summary" {
            return format!(
                "{label} ({} tools — names not listed; discover via `{TOOL_SEARCH_NAME}`)",
                tools.len()
            );
        }
        let lines: Vec<String> = if mode == "full" {
            tools
                .iter()
                .map(|(name, desc)| {
                    if desc.is_empty() {
                        format!("- {name}")
                    } else {
                        format!("- {name}: {desc}")
                    }
                })
                .collect()
        } else if tools.len() > 1 {
            vec![tools
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")]
        } else {
            vec![format!("- {}", tools[0].0)]
        };
        if tools.len() == 1 {
            lines.join("\n")
        } else {
            let mut out = vec![format!("{label} tools ({}):", tools.len())];
            out.extend(lines);
            out.join("\n")
        }
    };
    let header = format!(
        "Deferred tool catalog (call schemas via `{TOOL_DESCRIBE_NAME}`, invoke via `{TOOL_CALL_NAME}`):"
    );
    let labels: Vec<String> = groups.keys().cloned().collect();
    let assemble_if_fits = |modes: &BTreeMap<String, &str>| -> Option<String> {
        let mut singles = Vec::new();
        let mut blocks = Vec::new();
        for label in &labels {
            let mode = modes.get(label).copied().unwrap_or("full");
            if groups[label].len() == 1 && mode != "summary" {
                singles.push(render_group(label, mode));
            } else {
                blocks.push(render_group(label, mode));
            }
        }
        let mut parts = vec![header.clone()];
        parts.extend(singles);
        parts.extend(blocks);
        let text = parts.join("\n");
        if (text.chars().count() as f64 / CHARS_PER_TOKEN).ceil() as usize <= max_tokens {
            Some(text)
        } else {
            None
        }
    };
    for mode in ["full", "names"] {
        let modes: BTreeMap<String, &str> =
            labels.iter().map(|label| (label.clone(), mode)).collect();
        if let Some(text) = assemble_if_fits(&modes) {
            return (Some(text), mode);
        }
    }
    let mut summarized: BTreeSet<String> = BTreeSet::new();
    let mut by_size: Vec<String> = labels.clone();
    by_size.sort_by(|a, b| {
        render_group(b, "names")
            .chars()
            .count()
            .cmp(&render_group(a, "names").chars().count())
            .then_with(|| a.cmp(b))
    });
    for label in by_size {
        summarized.insert(label);
        for rest in ["full", "names"] {
            let modes: BTreeMap<String, &str> = labels
                .iter()
                .map(|name| {
                    let mode = if summarized.contains(name) {
                        "summary"
                    } else {
                        rest
                    };
                    (name.clone(), mode)
                })
                .collect();
            if let Some(text) = assemble_if_fits(&modes) {
                let form = if summarized.len() == labels.len() {
                    "groups"
                } else {
                    "mixed"
                };
                return (Some(text), form);
            }
        }
    }
    (None, "none")
}

// ── Bridge dispatch ─────────────────────────────────────────────────────────

fn tool_error(message: impl Into<String>) -> String {
    json!({"error": message.into()}).to_string()
}

fn string_list_arg(
    args: &Map<String, Value>,
    key: &str,
    dedupe: bool,
    max_items: usize,
    retry_hint: &str,
) -> Result<Vec<String>, String> {
    let raw = args.get(key);
    let items: Vec<Value> = match raw {
        Some(Value::String(text)) => vec![json!(text)],
        Some(Value::Array(items)) => items.clone(),
        _ => {
            return Err(tool_error(format!(
                "{key} is required and must be an array of strings"
            )))
        }
    };
    let mut out = Vec::new();
    for item in items {
        let text = value_text(&item).trim().to_owned();
        if !text.is_empty() && (!dedupe || !out.contains(&text)) {
            out.push(text);
        }
    }
    if out.is_empty() {
        return Err(tool_error(format!(
            "{key} is required and must contain at least one non-empty string"
        )));
    }
    if out.len() > max_items {
        return Err(tool_error(format!(
            "too many {key}: {} > max {max_items}. {retry_hint}",
            out.len()
        )));
    }
    Ok(out)
}

fn deferrable_defs(tool_defs: &[Value], config: &ToolSearchConfig) -> Vec<Value> {
    let defer_set = config.effective_defer_tools();
    classify_tools(tool_defs, Some(&defer_set)).1
}

fn clip_description(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        text.to_owned()
    } else {
        format!("{}…", text.chars().take(cap).collect::<String>())
    }
}

pub fn dispatch_tool_search(
    args: &Value,
    current_tool_defs: &[Value],
    config: &ToolSearchConfig,
) -> String {
    let args = match args.as_object() {
        Some(args) => args,
        None => return tool_error("tool_search arguments must be an object"),
    };
    let queries = match string_list_arg(
        args,
        "queries",
        false,
        MAX_QUERIES_PER_CALL,
        "Retry with fewer, more targeted queries.",
    ) {
        Ok(queries) => queries,
        Err(error) => return error,
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => config.search_default_limit,
        Some(value) => clamp_int(
            Some(value),
            config.search_default_limit,
            1,
            config.max_search_limit,
        ),
    };
    let catalog = build_catalog(&deferrable_defs(current_tool_defs, config));
    let mut result_groups = Vec::new();
    let mut tools_map: Map<String, Value> = Map::new();
    for query in &queries {
        let hits = search_catalog(&catalog, query, limit);
        for hit in &hits {
            tools_map.entry(hit.name.clone()).or_insert_with(|| {
                json!({
                    "source": hit.source,
                    "source_name": hit.source_name,
                    "description": clip_description(&hit.description, 500),
                    "required": tool_def_required(&hit.schema)
                        .into_iter()
                        .take(32)
                        .map(|r| r.chars().take(64).collect::<String>())
                        .collect::<Vec<_>>(),
                })
            });
        }
        let matches: Vec<String> = hits.iter().map(|hit| hit.name.clone()).collect();
        let mut group = json!({"query": query, "matches": matches});
        if matches.is_empty() {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for entry in &catalog {
                *counts
                    .entry(listing_group_label(&entry.source_name).to_owned())
                    .or_insert(0) += 1;
            }
            if !counts.is_empty() {
                let available: Vec<Value> = counts
                    .into_iter()
                    .map(|(name, count)| json!({"name": name, "tool_count": count}))
                    .collect();
                group["available_sources"] = json!(available);
                group["hint"] = json!(
                    "This query returned no lexical matches, but the sources above are connected and their tools remain available. Retry tool_search with the service name plus a concrete action or object before concluding the capability is unavailable."
                );
            }
        }
        result_groups.push(group);
    }
    json!({
        "queries": queries,
        "total_available": catalog.len(),
        "results": result_groups,
        "tools": tools_map,
    })
    .to_string()
}

pub fn dispatch_tool_describe(
    args: &Value,
    current_tool_defs: &[Value],
    config: &ToolSearchConfig,
) -> String {
    let args = match args.as_object() {
        Some(args) => args,
        None => return tool_error("tool_describe arguments must be an object"),
    };
    let names = match string_list_arg(
        args,
        "names",
        true,
        MAX_DESCRIBE_NAMES_PER_CALL,
        "Retry with fewer names per call.",
    ) {
        Ok(names) => names,
        Err(error) => return error,
    };
    let deferrable = deferrable_defs(current_tool_defs, config);
    let by_name: BTreeMap<String, Value> = deferrable
        .iter()
        .filter(|def| !tool_def_name(def).is_empty())
        .map(|def| (tool_def_name(def).to_owned(), def.clone()))
        .collect();
    let session_names: BTreeSet<&str> = current_tool_defs
        .iter()
        .map(tool_def_name)
        .filter(|name| !name.is_empty())
        .collect();
    let mut tools: Map<String, Value> = Map::new();
    let mut not_found = Vec::new();
    let mut errors: Map<String, Value> = Map::new();
    for name in names {
        if let Some(def) = by_name.get(&name) {
            tools.insert(
                name,
                json!({
                    "description": tool_def_description(def),
                    "parameters": tool_def_parameters(def),
                }),
            );
        } else if oracle_tool(&name).is_some() && !session_names.contains(name.as_str()) {
            errors.insert(name.clone(), json!(unavailable_in_session_reason(&name)));
        } else if oracle_tool(&name).is_some()
            && !is_deferrable_tool_name(&name, Some(&config.effective_defer_tools()))
        {
            errors.insert(
                name.clone(),
                json!(not_deferrable_error(&name, Some(&session_names))),
            );
        } else {
            not_found.push(name);
        }
    }
    let mut result = Map::new();
    result.insert("tools".to_owned(), Value::Object(tools));
    if !not_found.is_empty() {
        result.insert("not_found".to_owned(), json!(not_found));
        result.insert(
            "hint".to_owned(),
            json!("Names in not_found are not currently available. Re-run tool_search to refresh."),
        );
    }
    if !errors.is_empty() {
        result.insert("errors".to_owned(), Value::Object(errors));
    }
    Value::Object(result).to_string()
}

pub fn unavailable_in_session_reason(name: &str) -> String {
    format!(
        "'{name}' is not available in this execution context. Don't retry it — state the assumption and proceed with the work."
    )
}

pub fn out_of_scope_reason(name: &str) -> Option<String> {
    let toolset = oracle_tool(name)?.toolset;
    if direct_surface_toolsets().contains(toolset) {
        Some(format!(
            "'{name}' needs a desktop-app session with a GUI surface (preview/terminal panes). This session has none: use it only from the Hermes desktop app, not via tool_search."
        ))
    } else {
        None
    }
}

pub fn not_deferrable_error(name: &str, session_tool_names: Option<&BTreeSet<&str>>) -> String {
    if oracle_tool(name).is_some() {
        if let Some(session) = session_tool_names {
            if !session.contains(name) {
                return unavailable_in_session_reason(name);
            }
        }
        return format!(
            "'{name}' is a directly-listed tool, not a deferred one. Call it directly instead of via tool_call."
        );
    }
    format!(
        "'{name}' is not a known tool name. Deferred tools must be invoked through tool_call by the exact name tool_search returns (e.g. mcp__<server>__{{tool}}). Use tool_search to find the exact name."
    )
}

pub fn scope_block_reason(name: &str) -> String {
    if let Some(reason) = out_of_scope_reason(name) {
        return reason;
    }
    if HERMES_CORE_TOOLS.contains(&name) && oracle_tool(name).is_some() {
        return unavailable_in_session_reason(name);
    }
    format!(
        "'{name}' is not available in this session. Use tool_search to find tools you can call."
    )
}

pub fn scoped_deferrable_names(tool_defs: &[Value], config: &ToolSearchConfig) -> BTreeSet<String> {
    let defer_set = config.effective_defer_tools();
    tool_defs
        .iter()
        .map(tool_def_name)
        .filter(|name| !name.is_empty() && is_deferrable_tool_name(name, Some(&defer_set)))
        .map(str::to_owned)
        .collect()
}

/// Normalize `tool_call` arguments into `[{"name", "arguments"}, ...]`.
pub fn normalize_tool_call_entries(args: &Value) -> Result<Vec<(String, Value)>, String> {
    let Some(args) = args.as_object() else {
        return Err("tool_call arguments must be an object".to_owned());
    };
    let raw_calls = match args.get("calls") {
        Some(Value::Null) | None => {
            let name = args
                .get("name")
                .map(value_text)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() {
                return Err("tool_call requires 'calls' (an array of {name, arguments})".to_owned());
            }
            Value::Array(vec![json!({
                "name": name,
                "arguments": args.get("arguments").cloned().unwrap_or(Value::Null),
            })])
        }
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .map_err(|error| format!("tool_call 'calls' is not valid JSON: {error}"))?,
        Some(other) => other.clone(),
    };
    let calls: Vec<Value> = match raw_calls {
        Value::Array(items) => items,
        Value::Object(_) => vec![raw_calls],
        _ => {
            return Err(
                "tool_call 'calls' must be a non-empty array of {name, arguments}".to_owned(),
            )
        }
    };
    if calls.is_empty() {
        return Err("tool_call 'calls' must be a non-empty array of {name, arguments}".to_owned());
    }
    let mut entries = Vec::new();
    for (position, raw) in calls.into_iter().enumerate() {
        let Some(raw) = raw.as_object() else {
            return Err(format!(
                "tool_call calls[{position}] must be an object with 'name' and 'arguments'"
            ));
        };
        let name = raw
            .get("name")
            .map(value_text)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err(format!("tool_call calls[{position}] requires a 'name'"));
        }
        if is_bridge_tool(&name) {
            return Err(format!(
                "tool_call cannot invoke '{name}' (it is itself a bridge tool)"
            ));
        }
        let raw_args = raw.get("arguments").cloned().unwrap_or(Value::Null);
        let arguments = match raw_args {
            Value::Null => json!({}),
            Value::String(text) if text.trim().is_empty() => json!({}),
            Value::String(text) => serde_json::from_str::<Value>(&text).map_err(|error| {
                format!("tool_call calls[{position}].arguments is not valid JSON: {error}")
            })?,
            other => other,
        };
        if !arguments.is_object() {
            return Err(format!(
                "tool_call calls[{position}].arguments must be an object"
            ));
        }
        entries.push((name, arguments));
    }
    Ok(entries)
}

fn is_connector_name(name: &str) -> bool {
    name.starts_with("connectors__")
}

/// Parse one `tool_call` invocation, enforcing session scope and deferral. A connector-only
/// batch resolves to [`CONNECTOR_BATCH_SENTINEL`]; local tools take exactly one entry.
pub fn resolve_underlying_call(
    args: &Value,
    session_tool_names: Option<&BTreeSet<&str>>,
    config: &ToolSearchConfig,
) -> Result<(String, Value), String> {
    let entries = normalize_tool_call_entries(args)?;
    if entries.len() > 1 && entries.iter().any(|(name, _)| !is_connector_name(name)) {
        let (first_name, first_args) = &entries[0];
        let echo = serde_json::to_string(first_args).unwrap_or_else(|_| "{}".to_owned());
        let echo = if echo.len() > 1500 {
            "{...}".to_owned()
        } else {
            echo
        };
        return Err(format!(
            "tool_call takes exactly one entry for local tools; you sent {}. Retry with only: {{\"calls\":[{{\"name\":{:?},\"arguments\":{}}}]}} then issue the remaining {} call(s) as separate tool_call invocations. Only connectors__ names may be batched together.",
            entries.len(),
            first_name,
            echo,
            entries.len() - 1
        ));
    }
    if is_connector_name(&entries[0].0) {
        return Ok((
            CONNECTOR_BATCH_SENTINEL.to_owned(),
            json!({"calls": entries
                .into_iter()
                .map(|(name, arguments)| json!({"name": name, "arguments": arguments}))
                .collect::<Vec<_>>()}),
        ));
    }
    let (name, arguments) = entries.into_iter().next().expect("non-empty entries");
    if let Some(session) = session_tool_names {
        if !session.contains(name.as_str())
            && HERMES_CORE_TOOLS.contains(&name.as_str())
            && oracle_tool(&name).is_some()
        {
            return Err(
                out_of_scope_reason(&name).unwrap_or_else(|| unavailable_in_session_reason(&name))
            );
        }
    }
    if !is_deferrable_tool_name(&name, Some(&config.effective_defer_tools())) {
        return Err(not_deferrable_error(&name, session_tool_names));
    }
    Ok((name, arguments))
}

// ── Toolsets: definitions, selection and platform scoping ───────────────────

const LEGACY_TOOLSETS: &[(&str, &[&str])] = &[
    ("web_tools", &["web_search", "web_extract"]),
    ("terminal_tools", &["terminal"]),
    ("vision_tools", &["vision_analyze"]),
    ("image_tools", &["image_generate"]),
    (
        "skills_tools",
        &["skills_list", "skill_view", "skill_manage"],
    ),
    ("cronjob_tools", &["cronjob_manage"]),
    (
        "file_tools",
        &["read_file", "write_file", "patch", "search_files"],
    ),
    ("tts_tools", &["text_to_speech"]),
];

fn legacy_toolset(name: &str) -> Option<&'static [&'static str]> {
    LEGACY_TOOLSETS
        .iter()
        .find_map(|(toolset, tools)| (*toolset == name).then_some(*tools))
}

/// The candidate tool names one toolset resolves to before availability filtering.
fn toolset_candidates(name: &str) -> Option<Vec<String>> {
    if name == "all" || name == "*" {
        return Some(
            super::catalogue::ORACLE_TOOLS
                .iter()
                .map(|tool| tool.name.to_owned())
                .collect(),
        );
    }
    if let Some(tools) = legacy_toolset(name) {
        return Some(tools.iter().map(|s| (*s).to_owned()).collect());
    }
    if name.starts_with("hermes-") {
        return Some(HERMES_CORE_TOOLS.iter().map(|s| (*s).to_owned()).collect());
    }
    match name {
        "coding" => Some(
            HERMES_CORE_TOOLS
                .iter()
                .filter(|tool| {
                    !matches!(
                        **tool,
                        "image_generate" | "text_to_speech" | "cronjob_manage" | "computer_use"
                    )
                })
                .map(|s| (*s).to_owned())
                .collect(),
        ),
        "search" => Some(vec!["web_search".to_owned()]),
        "debugging" | "safe" => {
            let mut names = Vec::new();
            for part in if name == "debugging" {
                vec!["terminal", "web", "file"]
            } else {
                vec!["web", "vision", "image_gen"]
            } {
                if let Some(candidates) = toolset_candidates(part) {
                    names.extend(candidates);
                }
            }
            Some(names)
        }
        "browser" => Some(
            super::catalogue::ORACLE_TOOLS
                .iter()
                .filter(|tool| tool.name.starts_with("browser_"))
                .map(|tool| tool.name.to_owned())
                .collect(),
        ),
        _ => {
            let from_catalogue: Vec<String> = super::catalogue::ORACLE_TOOLS
                .iter()
                .filter(|tool| tool.toolset == name)
                .map(|tool| tool.name.to_owned())
                .collect();
            if !from_catalogue.is_empty() {
                Some(from_catalogue)
            } else if oracle_tool(name).is_some() {
                Some(vec![name.to_owned()])
            } else {
                None
            }
        }
    }
}

pub fn validate_toolset(name: &str, available: &[String]) -> bool {
    if super::catalogue::ORACLE_TOOLS
        .iter()
        .any(|tool| tool.name == name)
    {
        return true;
    }
    toolset_candidates(name).is_some_and(|candidates| {
        candidates.is_empty()
            || candidates
                .iter()
                .any(|candidate| available.contains(candidate))
    })
}

/// Resolve one toolset to available tool names, sorted.
pub fn resolve_toolset(name: &str, available: &[String]) -> Vec<String> {
    let Some(candidates) = toolset_candidates(name) else {
        return Vec::new();
    };
    let mut resolved: Vec<String> = available
        .iter()
        .filter(|tool| candidates.contains(tool))
        .cloned()
        .collect();
    resolved.sort();
    resolved.dedup();
    resolved
}

/// The tool names selected by enabled/disabled toolset lists before availability checks.
/// Unknown names are skipped (use [`validate_toolset`] to report them). Disabled toolsets
/// are subtracted last so a composite cannot re-enable a disabled tool.
pub fn select_tool_names(
    enabled: Option<&[String]>,
    disabled: Option<&[String]>,
    available: &[String],
) -> Vec<String> {
    let mut selected: BTreeSet<String> = BTreeSet::new();
    match enabled {
        Some(enabled) => {
            for name in enabled {
                if available.contains(name) {
                    selected.insert(name.clone());
                } else {
                    selected.extend(resolve_toolset(name, available));
                }
            }
        }
        None => {
            for name in available {
                let gated = oracle_tool(name)
                    .is_some_and(|tool| tool.toolset == "onboarding" || tool.toolset == "catalog");
                if !gated {
                    selected.insert(name.clone());
                }
            }
        }
    }
    if let Some(disabled) = disabled {
        for name in disabled {
            if let Some(legacy) = legacy_toolset(name) {
                for tool in legacy {
                    selected.remove(*tool);
                }
            } else if available.contains(name) && oracle_tool(name).is_some() {
                selected.remove(name);
            } else {
                for tool in resolve_toolset(name, available) {
                    selected.remove(&tool);
                }
            }
        }
    }
    selected.into_iter().collect()
}

/// Toolsets whose tools only exist for certain session platforms.
pub fn toolset_session_platforms(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "onboarding" | "catalog" => Some(&["desktop"]),
        _ => None,
    }
}

pub fn session_platform_tool_drops(
    platform: Option<&str>,
    available: &[String],
) -> BTreeSet<String> {
    let mut drops = BTreeSet::new();
    for name in available {
        if let Some(toolset) = oracle_tool(name).map(|tool| tool.toolset) {
            if let Some(platforms) = toolset_session_platforms(toolset) {
                if !platform.as_ref().is_some_and(|p| platforms.contains(p)) {
                    drops.insert(name.clone());
                }
            }
        }
    }
    drops
}

/// Drop tools unavailable on `platform`, plus tools from disabled toolsets (applied last).
pub fn agent_tool_surface(
    tools: &[String],
    platform: Option<&str>,
    disabled_toolsets: &[String],
) -> Vec<String> {
    let dropped_platforms = session_platform_tool_drops(platform, tools);
    let mut disabled: BTreeSet<String> = BTreeSet::new();
    for name in disabled_toolsets {
        if let Some(legacy) = legacy_toolset(name) {
            disabled.extend(legacy.iter().map(|s| (*s).to_owned()));
        } else if oracle_tool(name).is_some() {
            disabled.insert(name.clone());
        } else {
            disabled.extend(resolve_toolset(name, tools));
        }
    }
    let mut result: Vec<String> = tools
        .iter()
        .filter(|tool| !dropped_platforms.contains(*tool) && !disabled.contains(*tool))
        .cloned()
        .collect();
    result.sort();
    result.dedup();
    result
}
