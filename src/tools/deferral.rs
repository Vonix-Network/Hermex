//! Progressive tool disclosure (`tools.tool_search`, v1.0.4): deferral classification,
//! the budgeted deferred-catalog listing, the service-aware coverage ranker, the three bridge tools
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

// ── Deferred catalog: service-aware coverage ranking ───────────────────────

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
    pub search_hint: String,
    pub display_name: String,
    pub semantic: bool,
}

fn split_camel(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (index, ch) in chars.iter().copied().enumerate() {
        if index > 0 {
            let prev = chars[index - 1];
            let next = chars.get(index + 1).copied();
            let lower_to_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && ch.is_ascii_uppercase();
            let acronym_break = prev.is_ascii_uppercase()
                && ch.is_ascii_uppercase()
                && next.is_some_and(|next| next.is_ascii_lowercase());
            if lower_to_upper || acronym_break {
                out.push(' ');
            }
        }
        out.push(ch);
    }
    out
}

fn words(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    for ch in split_camel(text).chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            result.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

fn tokenize(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    words(text).iter().map(|word| stem(word)).collect()
}

/// Small English normalizer: enough for the shared query/index vocabulary.
fn stem(token: &str) -> String {
    let mut lower = token.to_ascii_lowercase();
    if lower.len() > 4 && lower.ends_with("ies") {
        lower = format!("{}y", &lower[..lower.len() - 3]);
    } else if lower.len() > 3 && lower.ends_with("sses") {
        lower.truncate(lower.len() - 2);
    } else if lower.len() > 3 && lower.ends_with('s') && !lower.ends_with("ss") {
        lower.pop();
    }
    if lower.len() > 4 && lower.ends_with("ing") {
        lower.truncate(lower.len() - 3);
    } else if lower.len() > 3 && lower.ends_with("ed") {
        lower.truncate(lower.len() - 2);
    }
    if lower.len() > 3 {
        let bytes = lower.as_bytes();
        if bytes.len() >= 2
            && bytes[bytes.len() - 1] == bytes[bytes.len() - 2]
            && !matches!(bytes[bytes.len() - 1], b'l' | b's' | b'z')
        {
            lower.pop();
        }
    }
    if lower.len() > 3 && lower.ends_with('e') && !lower.ends_with("ee") {
        lower.pop();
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
        let mut text = entry_search_text(def, source_label);
        // The entry's display name participates in the search text.
        text = format!("{text} ");
        let tokens = tokenize(&text);
        catalog.push(CatalogEntry {
            name: name.to_owned(),
            description: tool_def_description(def).to_owned(),
            schema: def.clone(),
            source,
            source_name,
            tokens,
            search_hint: String::new(),
            display_name: String::new(),
            semantic: false,
        });
    }
    catalog
}

const TEXT_WEIGHT: f64 = 1.0;
const HINT_WEIGHT: f64 = 2.0;
const NAME_WEIGHT: f64 = 3.0;
const PARTIAL_COVERAGE: f64 = 0.34;
const STRONG_COVERAGE: f64 = 0.60;
const SHORT_QUERY_TERMS: usize = 3;

fn stop_words() -> BTreeSet<&'static str> {
    "a an the my our your this that these those to of for in on at with from by and or me i it is are \
     be please can how what which into about some via using use need want do does mcp tool tools"
        .split_whitespace()
        .collect()
}

fn action_groups() -> Vec<&'static str> {
    vec![
        "list show enumerate browse",
        "get fetch read retrieve view open info details",
        "find search query lookup",
        "create add new make insert generate compose",
        "update edit modify change patch rename",
        "delete remove trash",
        "send post deliver",
        "run execute exec invoke",
        "download pull export save",
        "upload push import attach",
        "publish host deploy share",
    ]
}

/// Stem -> the action group's stems (`_ACTIONS` in the oracle).
fn action_map() -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for group in action_groups() {
        let stems: Vec<String> = tokenize(group);
        for word in group.split_whitespace() {
            map.insert(stem(word), stems.clone());
        }
    }
    map
}

fn is_stop(word: &str, stop: &BTreeSet<&str>) -> bool {
    stop.contains(word)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Service {
    pub name: String,
    pub display_name: String,
    pub connected: Option<bool>,
}

impl Service {
    pub fn aliases(
        &self,
        stop: &BTreeSet<&str>,
        actions: &BTreeMap<String, Vec<String>>,
    ) -> Vec<Vec<String>> {
        let mut aliases: Vec<Vec<String>> = Vec::new();
        for label in [self.name.as_str(), self.display_name.as_str()] {
            let parts: Vec<String> = words(label)
                .into_iter()
                .filter(|word| {
                    !matches!(word.as_str(), "mcp" | "bot" | "official" | "server" | "api")
                })
                .collect();
            let joined: String = parts.concat();
            if joined.is_empty() || stop.contains(joined.as_str()) {
                continue;
            }
            if actions.contains_key(&stem(&joined)) {
                continue;
            }
            if !parts.is_empty() && !aliases.contains(&parts) {
                aliases.push(parts.clone());
            }
            let one = vec![joined.clone()];
            if !aliases.contains(&one) {
                aliases.push(one);
            }
            if joined.ends_with("bot") && joined.len() > 4 {
                let trimmed = vec![joined[..joined.len() - 3].to_owned()];
                if !aliases.contains(&trimmed) {
                    aliases.push(trimmed);
                }
            }
        }
        aliases
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Match {
    pub entry: CatalogEntry,
    pub tier: String,
    pub missing: Vec<String>,
    pub coverage: f64,
    pub relevance: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Resolution {
    pub outcome: String,
    pub hits: Vec<Match>,
    pub loaded: Vec<String>,
    pub apps: Vec<String>,
    pub unmatched: Vec<String>,
}

fn anchors(
    words_set: &mut BTreeSet<String>,
    services: &[Service],
    stop: &BTreeSet<&str>,
    actions: &BTreeMap<String, Vec<String>>,
) -> BTreeSet<String> {
    let mut aliases: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
    for service in services {
        for parts in service.aliases(stop, actions) {
            aliases
                .entry(parts)
                .or_default()
                .insert(service.name.clone());
        }
    }
    let candidates: BTreeSet<String> = words_set
        .iter()
        .filter(|w| !is_stop(w, stop) && w.len() >= 3 && !actions.contains_key(&stem(w)))
        .cloned()
        .collect();
    let base: Vec<Vec<String>> = aliases.keys().cloned().collect();
    for parts in base {
        if parts.len() == 1 {
            for first in &candidates {
                if let Some(second) = parts[0].strip_prefix(first.as_str()) {
                    if !second.is_empty() && candidates.contains(second) {
                        let labels = aliases[&parts].clone();
                        aliases
                            .entry(vec![first.clone(), second.to_owned()])
                            .or_default()
                            .extend(labels);
                    }
                }
            }
        }
    }
    let mut keys: Vec<Vec<String>> = aliases.keys().cloned().collect();
    keys.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let mut names = BTreeSet::new();
    for parts in keys {
        if parts.iter().all(|part| words_set.contains(part)) {
            names.extend(aliases[&parts].iter().cloned());
            for part in parts {
                words_set.remove(&part);
            }
        }
    }
    names
}

#[derive(Clone, Debug)]
struct Term {
    word: String,
    stem: String,
    alternatives: Vec<String>,
    weight: f64,
    known: bool,
}

fn terms(
    words_set: &BTreeSet<String>,
    frequencies: &BTreeMap<String, usize>,
    size: usize,
    stop: &BTreeSet<&str>,
    actions: &BTreeMap<String, Vec<String>>,
) -> Vec<Term> {
    let mut result: Vec<Term> = Vec::new();
    let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut sorted: Vec<String> = words_set
        .iter()
        .filter(|word| !is_stop(word, stop))
        .cloned()
        .collect();
    sorted.sort();
    for word in sorted {
        let stemmed = stem(&word);
        let options: Vec<String> = actions
            .get(&stemmed)
            .cloned()
            .unwrap_or_else(|| vec![stemmed.clone()]);
        if !seen.insert(options.clone()) {
            continue;
        }
        let count = options
            .iter()
            .map(|option| frequencies.get(option).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        let weight = if count > 0 && size > 1 {
            let ratio = ((size as f64 + 1.0) / (count as f64 + 0.5)).ln()
                / ((size as f64 + 1.0) / 1.5).ln();
            ratio.max(0.25)
        } else {
            1.0
        };
        result.push(Term {
            word,
            stem: stemmed,
            alternatives: options,
            weight,
            known: count > 0,
        });
    }
    result
}

fn entry_fields(entry: &CatalogEntry) -> BTreeMap<String, f64> {
    let mut fields: BTreeMap<String, f64> = BTreeMap::new();
    for token in &entry.tokens {
        fields.insert(token.clone(), TEXT_WEIGHT);
    }
    for token in tokenize(&entry.search_hint) {
        fields.insert(token, HINT_WEIGHT);
    }
    let tail = entry.name.rsplit("__").next().unwrap_or(&entry.name);
    for token in tokenize(tail) {
        fields.insert(token, NAME_WEIGHT);
    }
    fields
}

fn entry_actions(
    fields: &BTreeMap<String, f64>,
    actions: &BTreeMap<String, Vec<String>>,
) -> BTreeSet<String> {
    fields
        .iter()
        .filter(|(token, weight)| **weight > TEXT_WEIGHT && actions.contains_key(*token))
        .map(|(token, _)| token.clone())
        .collect()
}

fn score_entry(
    entry: &CatalogEntry,
    terms: &[Term],
    anchored: bool,
    personal: bool,
    actions: &BTreeMap<String, Vec<String>>,
) -> Option<Match> {
    let fields = entry_fields(entry);
    let entry_actions = entry_actions(&fields, actions);
    let mut score = 0.0;
    let mut relevance = 0.0;
    let mut missing = Vec::new();
    let mut content = false;
    let mut hint_matches = 0usize;
    for term in terms {
        let weight = term
            .alternatives
            .iter()
            .filter_map(|alternative| fields.get(alternative))
            .copied()
            .fold(0.0, f64::max);
        let in_actions = actions.contains_key(&term.stem);
        let action_mismatch = in_actions
            && weight == TEXT_WEIGHT
            && !entry_actions.is_empty()
            && !term
                .alternatives
                .iter()
                .any(|alternative| entry_actions.contains(alternative));
        if weight == 0.0 || action_mismatch {
            missing.push(term.word.clone());
            continue;
        }
        if !in_actions {
            content = true;
        }
        if fields.get(&term.stem) == Some(&HINT_WEIGHT) {
            hint_matches += 1;
        }
        score += term.weight;
        relevance += term.weight
            * weight
            * if fields.contains_key(&term.stem) {
                1.0
            } else {
                0.7
            };
    }
    let total: f64 = terms.iter().map(|term| term.weight).sum();
    let coverage = if terms.is_empty() { 1.0 } else { score / total };
    let any_content_term = terms.iter().any(|term| !actions.contains_key(&term.stem));
    if !anchored && (coverage < PARTIAL_COVERAGE || (!content && any_content_term)) {
        return None;
    }
    let mut strong = coverage >= STRONG_COVERAGE && terms.iter().all(|term| term.known);
    if hint_matches >= 2 && missing.len() == 1 && content {
        strong = true;
    }
    if missing.iter().any(|word| actions.contains_key(&stem(word))) {
        strong = false;
    }
    if !anchored && entry.source == "mcp" {
        if personal
            && !["my", "mine", "own", "your"]
                .iter()
                .any(|word| fields.contains_key(&stem(word)))
        {
            missing.push("my".to_owned());
        }
        if !missing.is_empty() {
            strong = false;
        }
    }
    Some(Match {
        entry: entry.clone(),
        tier: if strong { "strong" } else { "partial" }.to_owned(),
        missing,
        coverage,
        relevance,
    })
}

fn corpus_stats(catalog: &[CatalogEntry]) -> BTreeMap<String, usize> {
    let mut stats = BTreeMap::new();
    for entry in catalog {
        for token in entry_fields(entry).keys() {
            *stats.entry(token.clone()).or_insert(0) += 1;
        }
    }
    stats
}

fn rank(
    pool: &[CatalogEntry],
    words_set: &BTreeSet<String>,
    anchored: bool,
    stats: Option<&BTreeMap<String, usize>>,
    stop: &BTreeSet<&str>,
    actions: &BTreeMap<String, Vec<String>>,
) -> Vec<Match> {
    let owned;
    let stats = match stats {
        Some(stats) => stats,
        None => {
            owned = corpus_stats(pool);
            &owned
        }
    };
    let term_list = terms(words_set, stats, pool.len(), stop, actions);
    if term_list.is_empty() && !anchored {
        return Vec::new();
    }
    let personal = words_set.contains("my")
        && actions
            .get("list")
            .is_some_and(|list| term_list.iter().any(|term| list.contains(&term.stem)));
    let mut hits: Vec<Match> = pool
        .iter()
        .filter_map(|entry| score_entry(entry, &term_list, anchored, personal, actions))
        .collect();
    hits.sort_by(|a, b| {
        (a.tier != "strong")
            .cmp(&(b.tier != "strong"))
            .then_with(|| {
                b.coverage
                    .partial_cmp(&a.coverage)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.relevance
                    .partial_cmp(&a.relevance)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.entry.name.len().cmp(&b.entry.name.len()))
            .then_with(|| a.entry.name.cmp(&b.entry.name))
    });
    hits
}

/// True when the tool's name or hint carries one of `stems`, or its opening
/// sentence carries one that is not a verb.
fn states_purpose(
    entry: &CatalogEntry,
    stems: &BTreeSet<String>,
    actions: &BTreeMap<String, Vec<String>>,
) -> bool {
    let fields = entry_fields(entry);
    let own: BTreeSet<&str> = fields
        .iter()
        .filter(|(_, weight)| **weight > TEXT_WEIGHT)
        .map(|(token, _)| token.as_str())
        .collect();
    let opening: BTreeSet<String> = tokenize(&first_sentence(&entry.description))
        .into_iter()
        .collect();
    let non_verb_stems: BTreeSet<&str> = stems
        .iter()
        .filter(|stem| !actions.contains_key(stem.as_str()))
        .map(String::as_str)
        .collect();
    stems.iter().any(|stem| own.contains(stem.as_str()))
        || opening
            .iter()
            .any(|token| non_verb_stems.contains(token.as_str()))
}

/// A query that asks to move or expose user files: a no-match answer must not
/// invite uploading them to a public host.
fn asks_to_publish(query: &str) -> bool {
    const PUBLISH_WORDS: &[&str] = &["publish", "host", "share", "upload", "deploy"];
    let publish: BTreeSet<String> = PUBLISH_WORDS.iter().map(|word| stem(word)).collect();
    tokenize(query)
        .into_iter()
        .any(|token| publish.contains(&token))
}

fn exact<'a>(entries: &'a [CatalogEntry], query: &str) -> Option<&'a CatalogEntry> {
    let wanted = query.trim().to_lowercase();
    let mut tails = Vec::new();
    for entry in entries {
        if entry.name.to_lowercase() == wanted {
            return Some(entry);
        }
        if entry
            .name
            .rsplit("__")
            .next()
            .unwrap_or(&entry.name)
            .to_lowercase()
            == wanted
        {
            tails.push(entry);
        }
    }
    if tails.len() == 1 {
        tails.pop()
    } else {
        None
    }
}

fn service_of(entry: &CatalogEntry) -> String {
    if entry.source == "mcp" || entry.source == "connectors" {
        entry
            .source_name
            .strip_prefix("mcp-")
            .unwrap_or(&entry.source_name)
            .to_owned()
    } else {
        String::new()
    }
}

pub fn resolve_search(
    catalog: &[CatalogEntry],
    query: &str,
    limit: usize,
    loaded: &[CatalogEntry],
    services: &[Service],
    degraded: bool,
    stats: Option<&BTreeMap<String, usize>>,
) -> Resolution {
    let stop = stop_words();
    let actions = action_map();
    let exact_match = exact(catalog, query).cloned();
    if exact_match.is_none() {
        let joined = query.split_whitespace().collect::<Vec<_>>().join("_");
        if let Some(direct) = exact(loaded, &joined) {
            return Resolution {
                outcome: "loaded".to_owned(),
                hits: Vec::new(),
                loaded: vec![direct.name.clone()],
                apps: Vec::new(),
                unmatched: Vec::new(),
            };
        }
    }
    let mut words_set: BTreeSet<String> = words(query).into_iter().collect();
    let mut all_services: Vec<Service> = services.to_vec();
    for entry in catalog {
        let service = service_of(entry);
        if !service.is_empty() && !all_services.iter().any(|known| known.name == service) {
            all_services.push(Service {
                name: service,
                display_name: String::new(),
                connected: None,
            });
        }
    }
    let anchored_names = anchors(&mut words_set, &all_services, &stop, &actions);
    let anchored = !anchored_names.is_empty();
    let pool: Vec<CatalogEntry> = catalog
        .iter()
        .filter(|entry| !anchored || anchored_names.contains(&service_of(entry)))
        .cloned()
        .collect();
    let mut exact_match = exact_match;
    if anchored && exact_match.is_none() {
        let tail: Vec<String> = words(query)
            .into_iter()
            .filter(|word| words_set.contains(word))
            .collect();
        exact_match = exact(&pool, &tail.join("_")).cloned();
    }
    if exact_match.is_none() && anchored && pool.is_empty() && !degraded {
        let offline: BTreeSet<String> = all_services
            .iter()
            .filter(|service| service.connected == Some(false))
            .filter(|service| {
                !all_services
                    .iter()
                    .any(|other| other.name == service.name && other.connected != Some(false))
            })
            .map(|service| service.name.clone())
            .collect();
        if anchored_names.is_subset(&offline) {
            return Resolution {
                outcome: "not_connected".to_owned(),
                hits: Vec::new(),
                loaded: Vec::new(),
                apps: anchored_names.into_iter().collect(),
                unmatched: Vec::new(),
            };
        }
    }
    let vendor: Vec<Match> = pool
        .iter()
        .filter(|entry| entry.semantic)
        .map(|entry| Match {
            entry: entry.clone(),
            tier: "strong".to_owned(),
            missing: Vec::new(),
            coverage: 1.0,
            relevance: 0.0,
        })
        .collect();
    let local: Vec<CatalogEntry> = pool
        .iter()
        .filter(|entry| !entry.semantic)
        .cloned()
        .collect();
    let ranked = rank(
        &local,
        &words_set,
        anchored,
        if anchored { None } else { stats },
        &stop,
        &actions,
    );
    let strong: Vec<Match> = ranked
        .iter()
        .filter(|hit| hit.tier == "strong")
        .cloned()
        .collect();
    let partial: Vec<Match> = ranked
        .iter()
        .filter(|hit| hit.tier == "partial")
        .take(3)
        .cloned()
        .collect();
    if exact_match.is_none() && strong.is_empty() && vendor.is_empty() && !anchored {
        let stems: BTreeSet<String> = words_set
            .iter()
            .filter(|word| !is_stop(word, &stop))
            .map(|word| stem(word))
            .collect();
        let query_tokens: BTreeSet<String> = tokenize(query).into_iter().collect();
        let direct_hits: Vec<String> = rank(loaded, &words_set, false, None, &stop, &actions)
            .into_iter()
            .filter(|hit| {
                (hit.tier == "strong" && states_purpose(&hit.entry, &stems, &actions))
                    || tokenize(&hit.entry.name)
                        .into_iter()
                        .collect::<BTreeSet<_>>()
                        .is_subset(&query_tokens)
            })
            .map(|hit| hit.entry.name)
            .take(2)
            .collect();
        if !direct_hits.is_empty() {
            return Resolution {
                outcome: "loaded".to_owned(),
                hits: Vec::new(),
                loaded: direct_hits,
                apps: Vec::new(),
                unmatched: Vec::new(),
            };
        }
    }
    let mut merged: Vec<Match> = Vec::new();
    let longest = strong.len().max(vendor.len());
    for index in 0..longest {
        if let Some(hit) = strong.get(index) {
            merged.push(hit.clone());
        }
        if let Some(hit) = vendor.get(index) {
            merged.push(hit.clone());
        }
    }
    let mut hits: Vec<Match> = Vec::new();
    if let Some(entry) = &exact_match {
        hits.push(Match {
            entry: entry.clone(),
            tier: "strong".to_owned(),
            missing: Vec::new(),
            coverage: 1.0,
            relevance: 0.0,
        });
    }
    for hit in merged.iter().chain(partial.iter()) {
        if !hits
            .iter()
            .any(|existing| existing.entry.name == hit.entry.name)
        {
            hits.push(hit.clone());
        }
    }
    hits.truncate(limit);
    let outcome = if exact_match.is_some() || !merged.is_empty() {
        "found"
    } else if !partial.is_empty() || degraded {
        "partial"
    } else {
        "none"
    };
    Resolution {
        outcome: outcome.to_owned(),
        unmatched: if outcome == "partial" {
            partial
                .first()
                .map(|hit| hit.missing.clone())
                .unwrap_or_default()
        } else if outcome == "none" {
            words_set
                .iter()
                .filter(|word| !is_stop(word, &stop))
                .cloned()
                .collect()
        } else {
            Vec::new()
        },
        hits,
        loaded: Vec::new(),
        apps: Vec::new(),
    }
}

pub fn search_catalog(catalog: &[CatalogEntry], query: &str, limit: usize) -> Vec<CatalogEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let result = resolve_search(catalog, query, limit, &[], &[], false, None);
    if result.outcome == "found" {
        return result
            .hits
            .into_iter()
            .filter(|hit| hit.tier == "strong")
            .map(|hit| hit.entry)
            .collect();
    }
    let tokens: BTreeSet<String> = tokenize(query).into_iter().collect();
    let stats = corpus_stats(catalog);
    if !tokens.iter().all(|token| stats.contains_key(token)) || tokens.len() > SHORT_QUERY_TERMS {
        return Vec::new();
    }
    let Some(first) = result.hits.first() else {
        return Vec::new();
    };
    let coverage = first.coverage;
    result
        .hits
        .into_iter()
        .filter(|hit| (hit.coverage - coverage).abs() < 1e-12)
        .map(|hit| hit.entry)
        .collect()
}

/// First sentence of a description: `e.g.`/`i.e.`/`etc.` do not end a
/// sentence; whitespace normalization keeps the scan linear on hostile input.
fn first_sentence(description: &str) -> String {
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
    chars[..end.unwrap_or(chars.len())].iter().collect()
}

/// First sentence of a description, clipped to `max_chars` on a word boundary.
pub fn short_desc(description: &str, max_chars: usize) -> String {
    let sentence = first_sentence(description);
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
    let defer_set = config.effective_defer_tools();
    let (visible_defs, deferred_defs) = classify_tools(current_tool_defs, Some(&defer_set));
    let catalog = build_catalog(&deferred_defs);
    let loaded = build_catalog(&visible_defs);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &catalog {
        *counts
            .entry(listing_group_label(&entry.source_name).to_owned())
            .or_insert(0) += 1;
    }
    let available: Vec<Value> = counts
        .into_iter()
        .map(|(name, count)| json!({"name": name, "tool_count": count}))
        .collect();
    let mut result_groups = Vec::new();
    let mut tools_map: Map<String, Value> = Map::new();
    for query in &queries {
        let result = resolve_search(&catalog, query, limit, &loaded, &[], false, None);
        for hit in &result.hits {
            let entry = &hit.entry;
            tools_map.entry(entry.name.clone()).or_insert_with(|| {
                json!({
                    "source": entry.source,
                    "source_name": entry.source_name,
                    "description": clip_description(&entry.description, 500),
                    "required": tool_def_required(&entry.schema)
                        .into_iter()
                        .take(32)
                        .map(|r| r.chars().take(64).collect::<String>())
                        .collect::<Vec<_>>(),
                })
            });
        }
        let matches: Vec<String> = result
            .hits
            .iter()
            .map(|hit| hit.entry.name.clone())
            .collect();
        let mut group = json!({"query": query, "outcome": result.outcome, "matches": matches});
        if !result.loaded.is_empty() {
            group["loaded"] = json!(result.loaded);
            group["hint"] = json!("Already loaded. Call the tool directly.");
        } else if !result.apps.is_empty() {
            group["apps"] = json!(result.apps);
            group["hint"] = json!("Use manage_connections to connect the app.");
        } else if result.outcome == "none" {
            group["hint"] =
                json!("No match. Do not rephrase. Try another approach or tell the user.");
            if !available.is_empty() {
                group["available_sources"] = json!(available);
            }
        } else if result.outcome == "partial" {
            group["hint"] = json!("Closest tools only. Check their descriptions before use.");
        }
        if (result.outcome == "none" || result.outcome == "partial") && asks_to_publish(query) {
            let mut hint = group["hint"].as_str().unwrap_or("").to_owned();
            hint.push_str(
                " Do not put the user's files on a third-party public host or paste service unless they explicitly ask.",
            );
            group["hint"] = json!(hint);
        }
        if !result.unmatched.is_empty() {
            group["unmatched"] = json!(result.unmatched);
        }
        if result.hits.iter().any(|hit| hit.tier == "partial") {
            let mut matches_map = Map::new();
            for hit in &result.hits {
                matches_map.insert(
                    hit.entry.name.clone(),
                    json!({"tier": hit.tier, "missing": hit.missing}),
                );
            }
            group["match"] = Value::Object(matches_map);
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
