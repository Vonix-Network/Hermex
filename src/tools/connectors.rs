//! Connector/catalog tool lane: `manage_catalog` and `manage_connections`.
//!
//! Ported from the pinned oracle at commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`:
//! - `tools/connectors/catalog_tool.py` — `manage_catalog` schema, exact
//!   argument validation, and the registry's desktop-only `NOT_HERE`
//!   refusal;
//! - `tools/connectors/tool.py` plus `tools/connectors/targets.py` —
//!   `manage_connections` schema, target normalization, action validation,
//!   alias/URL/env-key validation, and secret-hygiene refusals;
//! - `tools/connectors/mcp_ops.py` / `tools/mcp/manager.py` — the read-only
//!   MCP status rows a profile's `config.yaml` can answer without a runtime.
//!
//! Honest host boundary:
//! - `manage_catalog` is desktop-card-only in the oracle. Through registry
//!   dispatch (no card callback) every valid call returns the oracle's exact
//!   `NOT_HERE` message pointing at the terminal install commands.
//! - `manage_connections` `status` is served read-only from the bound
//!   profile's `mcp_servers`: configured-but-not-running servers report
//!   `not_connected` (or `disabled`), exactly as the oracle does when no MCP
//!   runtime is registered. Hosted connectors are unavailable, so hosted
//!   status returns the oracle's sign-in message and hosted actions return
//!   the oracle's "Connectors are not available in this session." refusal.
//! - MCP mutations need an interactive approval card and a live MCP runtime;
//!   in this headless runtime they return the oracle's exact "Cannot run MCP
//!   '<action>' without an interactive user..." refusal after structural
//!   validation. Nothing is installed, enabled, disabled, removed, or
//!   authorized.
//! - The oracle's shell-shape/IOC scanner (`hermes_cli/mcp_security.py`) and
//!   its plugin-owned MCP server lookup are not part of this lane: no
//!   install executes or persists, so this only narrows defense in depth,
//!   not an effect. A plugin-provided server target still fails closed, just
//!   with the unknown-server refusal instead of the plugin-ownership one.
//!   Structural install checks and secret-hygiene refusals are preserved.
//!
//! No credential, token, header value, or `.env` content is read, stored, or
//! returned. Target objects that look like raw secrets are refused with the
//! oracle's wording before any install could run.

use super::profile::bound_home;
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use crate::home::ProfileHome;
use serde_json::{json, Map, Value};

const ACTIONS: &[&str] = &[
    "display",
    "status",
    "connect",
    "reconnect",
    "rename",
    "install",
    "enable",
    "disable",
    "remove",
    "authorize",
];
const MCP_ACTIONS: &[&str] = &["install", "enable", "disable", "remove", "authorize"];
const STATUS_KINDS: &[&str] = &["all", "hosted", "mcp"];
const STATUS_STATES: &[&str] = &[
    "connected",
    "needs_auth",
    "disabled",
    "error",
    "not_connected",
];
const ITEM_KINDS: &[&str] = &["plugin", "skill"];

const ALIAS_FORMAT: &str = "1-32 lowercase letters, digits or '-', starting with a letter or digit";
const MCP_NAME_MAX: usize = 64;

const CATALOG_NOT_HERE: &str = "manage_catalog is available only in the Hermes desktop app, \
    where the approval card can be drawn. Tell the user to install from a terminal instead: \
    `hermes plugins install <id>` for a plugin, `hermes skills install <id>` for a skill.";

const HOSTED_STATUS_UNAVAILABLE: &str = "Hosted connectors are not available in this session \
    (sign in to Nous Portal). Plain MCP servers can be checked with kind='mcp'.";
const CONNECTORS_UNAVAILABLE: &str = "Connectors are not available in this session.";
const MCP_STATUS_HINT: &str = "Use action 'install' with url or command to add a plain MCP \
    server, 'enable'/'disable'/'remove' to manage configured ones, or 'authorize' for OAuth.";

/// Fields accepted on one `connectors` target object.
const TARGET_FIELDS: &[&str] = &[
    "name", "mcp", "alias", "to", "url", "command", "args", "cwd", "headers", "env", "env_keys",
    "auth",
];
const MCP_INSTALL_FIELDS: &[&str] = &[
    "url", "command", "args", "cwd", "headers", "env", "env_keys", "auth",
];

pub(super) fn register_connector_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes: &[Scope] = &[Scope::Local];
    registry.register(
        "manage_catalog",
        "Find and install Hermes catalog plugins and hub skills for the user. 'search' lists \
         matches and changes nothing; 'install' shows one approval card and blocks until every \
         row is settled. This registry runtime has no desktop card surface: valid calls return \
         the oracle's desktop-only refusal with terminal install commands.",
        manage_catalog_schema(),
        scopes,
        manage_catalog_handler,
    )?;
    registry.register(
        "manage_connections",
        "Connect hosted app accounts and install or manage plain MCP servers. 'status' inspects \
         hosted connectors (Nous Portal) and plain MCP servers. Hosted actions: display, \
         connect, reconnect, rename. Plain MCP actions: install, enable, disable, remove, \
         authorize. This Rust runtime serves read-only MCP status from the profile's config; \
         hosted connectors and MCP mutations fail closed with the oracle's unavailable \
         refusal.",
        manage_connections_schema(),
        scopes,
        manage_connections_handler,
    )?;
    Ok(())
}

// ── Schemas ─────────────────────────────────────────────────────────────────

fn manage_catalog_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::string_enum(&["search", "install"]),
            "'search' lists matches; 'install' offers the catalog items on one approval card.",
        )
        .property_documented(
            "kind",
            PropertySchema::string_enum(ITEM_KINDS),
            "search only: limit results to plugins or skills.",
        )
        .property_documented(
            "query",
            PropertySchema::plain_string(),
            "search only: words to match; empty lists plugins.",
        )
        .property_documented(
            "items",
            PropertySchema::object_array(
                vec![
                    ObjectProperty::new("kind", PropertySchema::string_enum(ITEM_KINDS)),
                    ObjectProperty::new("id", PropertySchema::plain_string()),
                ],
                &["kind", "id"],
            ),
            "install only: the catalog items to offer, one card row each.",
        )
        .property_documented(
            "reason",
            PropertySchema::plain_string(),
            "install only: one line on why these are offered.",
        )
        .require("action")
}

fn manage_connections_schema() -> ToolSchema {
    ToolSchema::new()
        .property_default(
            "action",
            PropertySchema::string_enum(ACTIONS),
            "status checks hosted connectors and/or plain MCP servers; connect, reconnect, \
             display and rename take hosted slugs; install, enable, disable, remove and \
             authorize take mcp:true targets.",
            json!("status"),
        )
        .property_documented(
            "connectors",
            PropertySchema::json_array(),
            "Targets: a bare slug for a hosted connector, or {\"name\": \"<slug>\"}; a plain MCP \
             server is {\"name\": \"<server>\", \"mcp\": true, ...}. Required for every action \
             except status and display.",
        )
        .property_documented(
            "kind",
            PropertySchema::string_enum(STATUS_KINDS),
            "status only: filter by 'all' (default), 'hosted', or 'mcp'.",
        )
        .property_documented(
            "state",
            PropertySchema::string_enum(STATUS_STATES),
            "status only: filter by connection state.",
        )
        .property_documented(
            "query",
            PropertySchema::plain_string(),
            "status only: case-insensitive substring filter on server/connector name.",
        )
        .property_documented(
            "force",
            PropertySchema::boolean(),
            "reconnect only: restart authorization even if connected (account switch).",
        )
}

// ── manage_catalog ──────────────────────────────────────────────────────────

fn manage_catalog_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let top = arguments.as_object().cloned().unwrap_or_default();
    let mut unknown = top
        .keys()
        .filter(|key| {
            !matches!(
                key.as_str(),
                "action" | "kind" | "query" | "items" | "reason"
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(ToolError::invalid_argument(format!(
            "unknown parameter(s) {}: manage_catalog takes action, kind, query, items and \
             reason. The host decides source, version, profile and settings.",
            unknown.join(", ")
        )));
    }
    let action = top.get("action").and_then(Value::as_str).unwrap_or("");
    if !matches!(action, "search" | "install") {
        return Err(ToolError::invalid_argument(
            "action must be one of search, install.",
        ));
    }
    if let Some(kind) = top.get("kind").and_then(Value::as_str) {
        if !ITEM_KINDS.contains(&kind) {
            return Err(ToolError::invalid_argument(format!(
                "kind must be one of {}.",
                ITEM_KINDS.join(", ")
            )));
        }
    }
    if action == "install" {
        let Some(items) = top.get("items").and_then(Value::as_array) else {
            return Err(ToolError::invalid_argument(
                "install needs 'items': [{\"kind\": \"plugin\", \"id\": \"<catalog id>\"}, ...].",
            ));
        };
        if items.is_empty() {
            return Err(ToolError::invalid_argument(
                "install needs 'items': [{\"kind\": \"plugin\", \"id\": \"<catalog id>\"}, ...].",
            ));
        }
        for item in items {
            let Some(item) = item.as_object() else {
                return Err(ToolError::invalid_argument(
                    "every item is an object {kind, id}.",
                ));
            };
            let mut extra = item
                .keys()
                .filter(|key| !matches!(key.as_str(), "kind" | "id"))
                .cloned()
                .collect::<Vec<_>>();
            if !extra.is_empty() {
                extra.sort_unstable();
                return Err(ToolError::invalid_argument(format!(
                    "unknown item field(s) {}: an item is {{kind, id}}. The host decides source, \
                     version, profile and settings.",
                    extra.join(", ")
                )));
            }
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let id = item.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if !ITEM_KINDS.contains(&kind) || id.is_empty() {
                return Err(ToolError::invalid_argument(
                    "every item needs kind (plugin or skill) and a non-empty id.",
                ));
            }
        }
    }
    // Registry dispatch has no card callback: the oracle answers with the CLI
    // pointer before touching the plugin catalog or skills hub.
    Err(ToolError::handler(CATALOG_NOT_HERE))
}

// ── manage_connections ──────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct HostedTarget {
    name: String,
    alias: Option<String>,
    to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct McpTarget {
    name: String,
    url: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    cwd: Option<String>,
    headers: Vec<(String, String)>,
    env: Vec<(String, String)>,
    env_keys: Vec<String>,
    auth: Option<String>,
}

impl McpTarget {
    fn has_install_spec(&self) -> bool {
        self.url.is_some()
            || self.command.is_some()
            || !self.args.is_empty()
            || self.cwd.is_some()
            || !self.headers.is_empty()
            || !self.env.is_empty()
            || !self.env_keys.is_empty()
            || self.auth.is_some()
    }
}

#[derive(Clone, Debug, Default)]
struct StatusFilter {
    kind: String,
    state: Option<String>,
    query: Option<String>,
}

fn manage_connections_handler(
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_lowercase();
    let (managed, mcp_targets) = normalize_targets(arguments.get("connectors"))?;
    if let Some(message) = validate_action(&action, &managed, &mcp_targets) {
        return Err(ToolError::invalid_argument(message));
    }

    if action == "status" {
        return status(&home, &managed, &mcp_targets, arguments);
    }
    if MCP_ACTIONS.contains(&action.as_str()) {
        let configured = configured_mcp_servers(&home)?;
        let names = mcp_targets
            .iter()
            .map(|target| target.name.clone())
            .collect::<Vec<_>>();
        if let Some(message) = validate_mcp_names(&action, &names, &configured) {
            return Err(ToolError::invalid_argument(message));
        }
        // Headless/cron/API refusal: an MCP mutation needs an interactive
        // approval card, and this runtime has neither a card nor a live MCP
        // manager. The oracle returns this exact refusal before any effect.
        return Err(ToolError::handler(format!(
            "Cannot run MCP '{action}' without an interactive user to approve it (Cron and \
             headless runs are read-only for MCP servers; use action 'status')."
        )));
    }
    // Hosted connector lifecycle: the Rust runtime has no gateway identity or
    // connector portal. This is the oracle's exact connectors-unavailable
    // refusal from `run_managed_action`.
    Err(ToolError::handler(CONNECTORS_UNAVAILABLE))
}

fn normalize_targets(
    raw: Option<&Value>,
) -> Result<(Vec<HostedTarget>, Vec<McpTarget>), ToolError> {
    let Some(raw) = raw else {
        return Ok((Vec::new(), Vec::new()));
    };
    if raw.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let items: Vec<&Value> = if raw.is_string() || raw.is_object() {
        vec![raw]
    } else if let Some(items) = raw.as_array() {
        items.iter().collect()
    } else {
        return Err(ToolError::invalid_argument(
            "'connectors' must be a list of names or {name, mcp} objects.",
        ));
    };
    let mut managed: Vec<HostedTarget> = Vec::new();
    let mut mcp: Vec<McpTarget> = Vec::new();
    let mut seen_mcp: Vec<String> = Vec::new();
    for item in items {
        if let Some(object) = item.as_object() {
            if let Some(message) = unknown_target_fields(object) {
                return Err(ToolError::invalid_argument(message));
            }
            let raw_name = object
                .get("name")
                .map(py_text)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let is_mcp = object.get("mcp").map(truthy).unwrap_or(false);
            if raw_name.is_empty() {
                return Err(ToolError::invalid_argument(
                    "every target needs a non-empty 'name'.",
                ));
            }
            if is_mcp {
                let target = parse_mcp_item(object, raw_name)?;
                let key = target.name.to_lowercase();
                if !seen_mcp.contains(&key) {
                    seen_mcp.push(key);
                    mcp.push(target);
                }
                continue;
            }
            let mut install_only = object
                .keys()
                .filter(|key| MCP_INSTALL_FIELDS.contains(&key.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            if !install_only.is_empty() {
                install_only.sort_unstable();
                return Err(ToolError::invalid_argument(format!(
                    "MCP install field(s) {} require \"mcp\": true on the target.",
                    install_only.join(", ")
                )));
            }
            let name = raw_name.to_lowercase();
            let alias = object
                .get("alias")
                .filter(|value| !value.is_null())
                .map(|value| py_text(value).trim().to_owned());
            let to = object
                .get("to")
                .filter(|value| !value.is_null())
                .map(|value| py_text(value).trim().to_owned());
            let hosted = HostedTarget { name, alias, to };
            if !managed
                .iter()
                .any(|existing| existing.name == hosted.name && existing.alias == hosted.alias)
            {
                managed.push(hosted);
            }
            continue;
        }
        let name = py_text(item).trim().to_lowercase();
        if name.is_empty() {
            return Err(ToolError::invalid_argument(
                "every target needs a non-empty 'name'.",
            ));
        }
        let hosted = HostedTarget {
            name,
            alias: None,
            to: None,
        };
        if !managed
            .iter()
            .any(|existing| existing.name == hosted.name && existing.alias == hosted.alias)
        {
            managed.push(hosted);
        }
    }
    Ok((managed, mcp))
}

fn unknown_target_fields(object: &Map<String, Value>) -> Option<String> {
    let mut unknown = object
        .keys()
        .filter(|key| !TARGET_FIELDS.contains(&key.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return None;
    }
    unknown.sort_unstable();
    Some(format!(
        "unknown target field(s) {}: a target is {{\"name\": \"<slug>\"}} for a hosted \
         connector or {{\"name\": \"<server>\", \"mcp\": true, ...}} for a plain MCP server.",
        unknown.join(", ")
    ))
}

fn parse_mcp_item(object: &Map<String, Value>, name: String) -> Result<McpTarget, ToolError> {
    if object.contains_key("alias") || object.contains_key("to") {
        return Err(ToolError::invalid_argument(
            "'alias' and 'to' apply to hosted connectors only.",
        ));
    }
    let mut strings: [Option<String>; 4] = [None, None, None, None];
    for (index, field) in ["url", "command", "cwd", "auth"].iter().enumerate() {
        let Some(value) = object.get(*field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(text) = value.as_str() else {
            return Err(ToolError::invalid_argument(format!(
                "'{field}' must be a string."
            )));
        };
        let cleaned = text.trim();
        let cleaned = if *field == "auth" {
            cleaned.to_lowercase()
        } else {
            cleaned.to_owned()
        };
        strings[index] = (!cleaned.is_empty()).then_some(cleaned);
    }
    let args = parse_str_list(object.get("args"), "args")?;
    let env_keys_raw = parse_str_list(object.get("env_keys"), "env_keys")?;
    let headers = parse_str_dict(object.get("headers"), "headers")?;
    let env = parse_str_dict(object.get("env"), "env")?;
    let mut env_keys = Vec::new();
    for key in env_keys_raw {
        let key = key.trim();
        if !key.is_empty() && !env_keys.iter().any(|seen: &String| seen == key) {
            env_keys.push(key.to_owned());
        }
    }
    Ok(McpTarget {
        name,
        url: strings[0].clone(),
        command: strings[1].clone(),
        args,
        cwd: strings[2].clone(),
        headers,
        env,
        env_keys,
        auth: strings[3].clone(),
    })
}

fn parse_str_list(raw: Option<&Value>, field: &str) -> Result<Vec<String>, ToolError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = raw.as_array() else {
        return Err(ToolError::invalid_argument(format!(
            "'{field}' must be a list of strings."
        )));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(ToolError::invalid_argument(format!(
                "'{field}' must be a list of strings."
            )));
        };
        out.push(text.to_owned());
    }
    Ok(out)
}

fn parse_str_dict(raw: Option<&Value>, field: &str) -> Result<Vec<(String, String)>, ToolError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(object) = raw.as_object() else {
        return Err(ToolError::invalid_argument(format!(
            "'{field}' must be an object mapping strings to strings."
        )));
    };
    let mut out = Vec::with_capacity(object.len());
    for (key, value) in object {
        let key = key.trim();
        let Some(value) = value.as_str() else {
            return Err(ToolError::invalid_argument(format!(
                "'{field}' must map non-empty string keys to string values."
            )));
        };
        if key.is_empty() {
            return Err(ToolError::invalid_argument(format!(
                "'{field}' must map non-empty string keys to string values."
            )));
        }
        out.push((key.to_owned(), value.to_owned()));
    }
    Ok(out)
}

fn validate_action(action: &str, managed: &[HostedTarget], mcp: &[McpTarget]) -> Option<String> {
    if !ACTIONS.contains(&action) {
        return Some(format!(
            "action must be one of {}. {} apply to plain MCP servers (targets \
             {{\"name\": ..., \"mcp\": true}}); connect, reconnect, display and rename apply \
             to hosted connectors; status covers both.",
            ACTIONS.join(", "),
            MCP_ACTIONS.join(", ")
        ));
    }
    if action == "status" {
        if mcp.iter().any(McpTarget::has_install_spec) {
            return Some(
                "status targets take only 'name' (and optional 'mcp': true), not install fields."
                    .to_owned(),
            );
        }
        return validate_accounts(action, managed);
    }
    if MCP_ACTIONS.contains(&action) {
        if !managed.is_empty() {
            return Some(format!(
                "'{action}' is an MCP action: every target must carry \"mcp\": true (got hosted \
                 connector(s) {}). Hosted connectors use connect / reconnect / status.",
                managed
                    .iter()
                    .map(|target| target.name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if mcp.is_empty() {
            return Some(format!(
                "'{action}' requires 'connectors': the MCP server target(s), e.g. \
                 [{{\"name\": \"linear\", \"mcp\": true}}]."
            ));
        }
        if action == "install" {
            for target in mcp {
                if let Some(message) = validate_mcp_install_target(target) {
                    return Some(message);
                }
            }
            return None;
        }
        for target in mcp {
            if target.has_install_spec() {
                return Some(format!(
                    "'{action}' applies to an existing server and does not accept install fields."
                ));
            }
        }
        return None;
    }
    if !mcp.is_empty() {
        return Some(format!(
            "'{action}' is a hosted-connector action; MCP targets ({}) use {} or status.",
            mcp.iter()
                .map(|target| target.name.clone())
                .collect::<Vec<_>>()
                .join(", "),
            MCP_ACTIONS.join(", ")
        ));
    }
    validate_accounts(action, managed)
}

fn validate_accounts(action: &str, managed: &[HostedTarget]) -> Option<String> {
    if action != "rename" && managed.iter().any(|target| target.to.is_some()) {
        return Some(
            "'to' is the new name of an account and applies to action rename only.".into(),
        );
    }
    if action == "display" && managed.iter().any(|target| target.alias.is_some()) {
        return Some(
            "display takes connector slugs to suggest (e.g. [\"gmail\"]); accounts are named on \
             connect."
                .to_owned(),
        );
    }
    if action == "rename" {
        if managed.len() != 1 || managed[0].alias.is_none() || managed[0].to.is_none() {
            return Some(
                "rename takes exactly one target {\"name\": \"<slug>\", \"alias\": \"<current \
                 name>\", \"to\": \"<new name>\"}. Use action status to list each connector's \
                 accounts."
                    .to_owned(),
            );
        }
        return bad_alias("to", managed[0].to.as_deref());
    }
    if managed.iter().any(|target| target.alias.is_some()) && managed.len() > 1 {
        return Some(
            "a call with an 'alias' takes that one target only; name other accounts in separate \
             calls."
                .to_owned(),
        );
    }
    if action == "reconnect" {
        return None;
    }
    managed
        .iter()
        .find_map(|target| bad_alias("alias", target.alias.as_deref()))
}

fn bad_alias(key: &str, value: Option<&str>) -> Option<String> {
    let value = value?;
    if valid_alias(value) {
        return None;
    }
    Some(format!(
        "'{key}' {value:?} is not a valid account name: use {ALIAS_FORMAT}."
    ))
}

fn valid_alias(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn validate_mcp_install_target(target: &McpTarget) -> Option<String> {
    if !valid_mcp_name(&target.name) {
        return Some(format!(
            "Invalid MCP server name {:?}: use 1-64 lowercase letters, digits, '-' or '_' \
             (e.g. {:?}).",
            target.name,
            suggest_slug(&target.name)
        ));
    }
    if target.url.is_some() && target.command.is_some() {
        return Some(format!(
            "MCP install target '{}' must set either 'url' (remote) or 'command' (stdio), not \
             both.",
            target.name
        ));
    }
    if target.url.is_none() && target.command.is_none() {
        return Some(format!(
            "MCP install target '{}' requires either 'url' (for a remote HTTP/OAuth MCP server) \
             or 'command' (for a local stdio MCP server).",
            target.name
        ));
    }
    if let Some(auth) = &target.auth {
        if auth != "oauth" && auth != "none" {
            return Some(format!(
                "Invalid 'auth' value {auth:?} for '{}': expected 'oauth' or 'none'.",
                target.name
            ));
        }
    }
    if let Some(url) = &target.url {
        if !target.args.is_empty() || target.cwd.is_some() {
            return Some(format!(
                "Remote MCP server '{}' takes 'url', not 'args' or 'cwd'.",
                target.name
            ));
        }
        if let Some(message) = check_mcp_url(url) {
            return Some(message);
        }
    } else {
        if target.auth.as_deref() == Some("oauth") {
            return Some(format!(
                "Stdio MCP server '{}' does not use 'auth': 'oauth'; pass 'env_keys' for \
                 credentials.",
                target.name
            ));
        }
        if !target.headers.is_empty() {
            return Some(format!(
                "Stdio MCP server '{}' does not take HTTP 'headers'.",
                target.name
            ));
        }
        if let Some(message) =
            check_mcp_remote(target.command.as_deref().unwrap_or(""), &target.args)
        {
            return Some(message);
        }
    }
    check_secret_hygiene(target)
}

fn valid_mcp_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MCP_NAME_MAX {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..].iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
    })
}

fn suggest_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.starts_with('-') || out.starts_with('_') {
        out.remove(0);
    }
    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    out.truncate(64);
    if out.is_empty() {
        "my-mcp".to_owned()
    } else {
        out
    }
}

fn check_mcp_url(url: &str) -> Option<String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Some(format!(
            "Invalid MCP server URL {url:?}: expected https://... (or http://localhost...)."
        ));
    };
    let scheme = scheme.to_lowercase();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']')
            .map(|(host, _)| host.to_owned())
            .unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or("").to_owned()
    };
    let host = host.trim().to_lowercase();
    if scheme == "https" && !host.is_empty() {
        return None;
    }
    if scheme == "http" && matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    if scheme == "http" {
        return Some(format!(
            "Refused non-loopback HTTP URL {url:?}: remote MCP servers must use https:// (plain \
             http:// is allowed only for localhost / 127.0.0.1 / ::1)."
        ));
    }
    Some(format!(
        "Invalid MCP server URL {url:?}: expected https://... (or http://localhost...)."
    ))
}

fn check_mcp_remote(command: &str, args: &[String]) -> Option<String> {
    if !is_mcp_remote_token(command) && !args.iter().any(|arg| is_mcp_remote_token(arg)) {
        return None;
    }
    let url_hint = args
        .iter()
        .find(|arg| arg.starts_with("http://") || arg.starts_with("https://"));
    let direct = url_hint
        .map(|url| format!("Pass \"url\": \"{url}\" directly instead."))
        .unwrap_or_else(|| "Pass \"url\": \"<server-url>\" directly instead.".to_owned());
    Some(format!(
        "Do not wrap remote MCP servers in 'mcp-remote': Hermes connects natively over \
         Streamable HTTP and OAuth 2.1. {direct}"
    ))
}

fn is_mcp_remote_token(token: &str) -> bool {
    let base = token.trim().rsplit('/').next().unwrap_or("").to_lowercase();
    let package = if let Some(rest) = base.strip_prefix('@') {
        rest
    } else {
        base.split('@').next().unwrap_or("")
    };
    package == "mcp-remote" || package.ends_with("/mcp-remote") || base.starts_with("mcp-remote@")
}

fn check_secret_hygiene(target: &McpTarget) -> Option<String> {
    for key in &target.env_keys {
        if !valid_env_key(key) {
            return Some(format!(
                "Invalid env_keys entry {key:?}: expected an environment variable name like \
                 'GITHUB_TOKEN'."
            ));
        }
    }
    for (name, value) in &target.headers {
        if (secret_header_name(name) || looks_like_literal_secret(value))
            && !is_var_reference_only(value)
        {
            let suggested = suggest_env_key(&target.name, name);
            return Some(format!(
                "Refused raw credential in header {name:?}: never pass literal tokens in \
                 'headers'. Put the variable name in 'env_keys' (e.g. [\"{suggested}\"]) and \
                 reference \"${{{suggested}}}\" in 'headers' so the user enters the secret via \
                 the masked card."
            ));
        }
    }
    for (name, value) in &target.env {
        if !valid_env_key(name) {
            return Some(format!(
                "Invalid env key {name:?}: expected an environment variable name."
            ));
        }
        if (secret_env_name(name) || looks_like_literal_secret(value))
            && !is_full_var_reference(value)
        {
            return Some(format!(
                "Refused raw secret in env[{name:?}]: secrets must not be stored in config.yaml \
                 or chat logs. Pass \"{name}\" in 'env_keys' instead so the user enters it via \
                 the masked card into .env."
            ));
        }
    }
    None
}

fn valid_env_key(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn secret_header_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    let stripped = lower.strip_prefix("proxy-").unwrap_or(&lower);
    matches!(
        stripped,
        "authorization" | "cookie" | "x-api-key" | "api-key" | "x-auth-token"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("key")
        || lower.contains("auth")
}

fn secret_env_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "APIKEY",
        "API_KEY",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "PRIVATEKEY",
        "AUTH",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

const LITERAL_SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "AKIA",
];

fn strip_auth_scheme(value: &str) -> &str {
    let trimmed = value.trim();
    for scheme in ["bearer", "basic", "token", "digest"] {
        if let Some(head) = trimmed.get(..scheme.len()) {
            if head.eq_ignore_ascii_case(scheme)
                && trimmed[scheme.len()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
            {
                return trimmed[scheme.len()..].trim();
            }
        }
    }
    trimmed
}

fn looks_like_literal_secret(value: &str) -> bool {
    let stripped = strip_auth_scheme(value);
    if stripped.is_empty() || contains_var_reference(stripped) {
        return false;
    }
    LITERAL_SECRET_PREFIXES
        .iter()
        .any(|prefix| stripped.starts_with(prefix))
}

fn is_var_reference_only(value: &str) -> bool {
    if value.trim().is_empty() {
        return true;
    }
    is_full_var_reference(strip_auth_scheme(value))
}

fn is_full_var_reference(value: &str) -> bool {
    let stripped = value.trim();
    let Some(inner) = stripped
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    valid_env_key(inner)
}

fn contains_var_reference(value: &str) -> bool {
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        rest = &rest[start + 2..];
        if let Some(end) = rest.find('}') {
            if valid_env_key(&rest[..end]) {
                return true;
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    false
}

fn suggest_env_key(target: &str, header: &str) -> String {
    let raw = format!("{target}_{header}").to_uppercase();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('_');
            last_dash = true;
        }
    }
    out.trim_matches('_').to_owned()
}

fn validate_mcp_names(
    action: &str,
    names: &[String],
    configured: &[(String, Value)],
) -> Option<String> {
    if action == "install" {
        return None;
    }
    let configured_names = configured
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    let unknown = names
        .iter()
        .filter(|name| !configured_names.contains(*name))
        .cloned()
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return None;
    }
    let mut sorted = configured_names;
    sorted.sort_unstable();
    Some(format!(
        "unknown MCP server(s) for {action}: {}. {action} works for plain servers already in \
         mcp_servers: {}. Use action 'install' with url or command to add a new plain MCP \
         server.",
        unknown.join(", "),
        if sorted.is_empty() {
            "(none configured)".to_owned()
        } else {
            sorted.join(", ")
        }
    ))
}

fn status(
    home: &ProfileHome,
    managed: &[HostedTarget],
    mcp_targets: &[McpTarget],
    arguments: &Value,
) -> Result<Value, ToolError> {
    let filter = parse_status_filter(arguments)?;
    let want_mcp = matches!(filter.kind.as_str(), "all" | "mcp") || !mcp_targets.is_empty();
    let want_hosted = matches!(filter.kind.as_str(), "all" | "hosted")
        && !(!mcp_targets.is_empty() && managed.is_empty() && filter.kind == "all");

    if filter.kind == "hosted" {
        return Err(ToolError::handler(HOSTED_STATUS_UNAVAILABLE));
    }

    let mut payload = Map::new();
    if want_hosted {
        payload.insert("hosted_available".to_owned(), json!(false));
    }
    if want_mcp {
        let names = if !mcp_targets.is_empty() {
            mcp_targets
                .iter()
                .map(|target| target.name.clone())
                .collect::<Vec<_>>()
        } else if filter.kind == "mcp" {
            managed
                .iter()
                .map(|target| target.name.clone())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let configured = configured_mcp_servers(home)?;
        payload.insert(
            "mcp_servers".to_owned(),
            json!(build_mcp_status_rows(&names, &filter, &configured)),
        );
        payload.insert("hint".to_owned(), json!(MCP_STATUS_HINT));
    }
    Ok(Value::Object(payload))
}

fn parse_status_filter(arguments: &Value) -> Result<StatusFilter, ToolError> {
    let kind = arguments
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_lowercase();
    if !STATUS_KINDS.contains(&kind.as_str()) {
        return Err(ToolError::invalid_argument(format!(
            "'kind' must be one of {}.",
            STATUS_KINDS.join(", ")
        )));
    }
    let state = arguments
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    if let Some(state) = &state {
        if !STATUS_STATES.contains(&state.as_str()) {
            return Err(ToolError::invalid_argument(format!(
                "'state' must be one of {}.",
                STATUS_STATES.join(", ")
            )));
        }
    }
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    Ok(StatusFilter { kind, state, query })
}

fn configured_mcp_servers(home: &ProfileHome) -> Result<Vec<(String, Value)>, ToolError> {
    let config = crate::config::load_unexpanded(home, false)
        .map_err(|error| ToolError::handler(format!("could not read mcp_servers: {error}")))?;
    let config = serde_json::to_value(config)
        .map_err(|error| ToolError::handler(format!("could not read mcp_servers: {error}")))?;
    let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (name, value) in servers {
        if value.is_object() {
            out.push((name.clone(), value.clone()));
        }
    }
    Ok(out)
}

fn build_mcp_status_rows(
    names: &[String],
    filter: &StatusFilter,
    configured: &[(String, Value)],
) -> Vec<Value> {
    let wanted = names
        .iter()
        .map(|name| name.to_lowercase())
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    for (name, config) in configured {
        if !wanted.is_empty() && !wanted.contains(&name.to_lowercase()) {
            continue;
        }
        let enabled = mcp_server_enabled(config);
        let state = if enabled { "not_connected" } else { "disabled" };
        if let Some(wanted_state) = &filter.state {
            if wanted_state != state {
                continue;
            }
        }
        let transport = mcp_transport(config);
        if let Some(query) = &filter.query {
            if !name.to_lowercase().contains(query) && !transport.to_lowercase().contains(query) {
                continue;
            }
        }
        let mut row = Map::new();
        row.insert("name".to_owned(), json!(name));
        row.insert("kind".to_owned(), json!("mcp"));
        row.insert("transport".to_owned(), json!(transport));
        row.insert("state".to_owned(), json!(state));
        row.insert("tool_count".to_owned(), json!(0));
        if !enabled {
            row.insert("next_action".to_owned(), json!("enable"));
        }
        rows.push(Value::Object(row));
    }
    rows
}

fn mcp_transport(config: &Value) -> String {
    if config.get("url").is_some() {
        match config.get("transport") {
            None => "http".to_owned(),
            Some(Value::String(transport)) if !transport.is_empty() => transport.clone(),
            Some(_) => "unknown".to_owned(),
        }
    } else {
        "stdio".to_owned()
    }
}

fn mcp_server_enabled(config: &Value) -> bool {
    let enabled = config
        .get("enabled")
        .map(|value| parse_boolish(value, true))
        .unwrap_or(true);
    let disabled = config
        .get("disabled")
        .map(|value| parse_boolish(value, false))
        .unwrap_or(false);
    enabled && !disabled
}

fn parse_boolish(value: &Value, default: bool) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => match text.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn py_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => {
            if *value {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}
