//! Discord tool lane: `discord` (read/participate) and `discord_admin`
//! (server management).
//!
//! Ported from the pinned oracle's `tools/discord_tool.py` at commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`: the shared action manifest,
//! per-tool action sets, required-parameter checks, snowflake validation, the
//! `discord.server_actions` config allowlist, and the static schemas.
//!
//! Honest host boundary: the oracle talks to `https://discord.com/api/v10`
//! with a profile `DISCORD_BOT_TOKEN`. This Rust runtime owns no Discord REST
//! client, so every validated call fails closed with `unsupported_host`
//! before opening a socket. No token is read, no request is sent, and no
//! external write (pin, delete, thread, role) is performed. The action and
//! parameter validation still runs first, so malformed calls are rejected
//! exactly where the oracle would reject them.

use super::profile::bound_home;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use crate::home::ProfileHome;
use serde::Deserialize;
use serde_json::Value;

const CORE_ACTIONS: &[&str] = &["fetch_messages", "search_members", "create_thread"];
const ADMIN_ACTIONS: &[&str] = &[
    "list_guilds",
    "server_info",
    "list_channels",
    "channel_info",
    "list_roles",
    "member_info",
    "list_pins",
    "pin_message",
    "unpin_message",
    "delete_message",
    "add_role",
    "remove_role",
];
const AUTO_ARCHIVE_DURATIONS: &[i64] = &[60, 1440, 4320, 10080];

pub(super) fn register_discord_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes: &[Scope] = &[Scope::Local];
    registry.register(
        "discord",
        "Read and participate in a Discord server. Actions: fetch_messages, search_members, \
         create_thread. Requires a Discord bot token and REST access; this Rust runtime has no \
         Discord transport, so validated calls fail closed with unsupported_host and send no \
         request.",
        discord_schema(CORE_ACTIONS),
        scopes,
        |context, arguments| discord_handler(context, arguments, CORE_ACTIONS, "discord"),
    )?;
    registry.register(
        "discord_admin",
        "Manage a Discord server via the REST API. Actions: list_guilds, server_info, \
         list_channels, channel_info, list_roles, member_info, list_pins, pin_message, \
         unpin_message, delete_message, add_role, remove_role. Requires a Discord bot token and \
         REST access; this Rust runtime has no Discord transport, so validated calls fail closed \
         with unsupported_host and send no request.",
        discord_schema(ADMIN_ACTIONS),
        scopes,
        |context, arguments| discord_handler(context, arguments, ADMIN_ACTIONS, "discord_admin"),
    )?;
    Ok(())
}

fn discord_schema(actions: &[&str]) -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::string_enum(actions),
            "The Discord action to run.",
        )
        .property_documented(
            "guild_id",
            PropertySchema::plain_string(),
            "Discord server (guild) ID.",
        )
        .property_documented(
            "channel_id",
            PropertySchema::plain_string(),
            "Discord channel ID.",
        )
        .property_documented(
            "user_id",
            PropertySchema::plain_string(),
            "Discord user ID.",
        )
        .property_documented(
            "role_id",
            PropertySchema::plain_string(),
            "Discord role ID.",
        )
        .property_documented(
            "message_id",
            PropertySchema::plain_string(),
            "Discord message ID.",
        )
        .property_documented(
            "query",
            PropertySchema::plain_string(),
            "Member name prefix to search for (search_members).",
        )
        .property_documented(
            "name",
            PropertySchema::plain_string(),
            "New thread name (create_thread).",
        )
        .property_default(
            "limit",
            PropertySchema::integer(1, 100),
            "Max results (default 50). Applies to fetch_messages and search_members.",
            serde_json::json!(50),
        )
        .property_documented(
            "before",
            PropertySchema::plain_string(),
            "Snowflake ID for reverse pagination (fetch_messages).",
        )
        .property_documented(
            "after",
            PropertySchema::plain_string(),
            "Snowflake ID for forward pagination (fetch_messages).",
        )
        .property_default(
            "auto_archive_duration",
            PropertySchema::integer(60, 10080),
            "Thread archive duration in minutes (create_thread, default 1440).",
            serde_json::json!(1440),
        )
        .require("action")
}

fn discord_handler(
    context: &ToolContext,
    arguments: &Value,
    valid_actions: &[&str],
    tool: &str,
) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !valid_actions.contains(&action) {
        return Err(ToolError::invalid_argument(format!(
            "Unknown action: {action}"
        )));
    }
    let denied = allowed_actions(&home)
        .filter(|allowed| !allowed.iter().any(|entry| entry.as_str() == action));
    if let Some(allowlist) = denied {
        return Err(ToolError::handler(format!(
            "Action '{action}' is disabled by config (discord.server_actions). Allowed: {}",
            if allowlist.is_empty() {
                "<none>".to_owned()
            } else {
                allowlist.join(", ")
            }
        )));
    }
    let required = required_params(action);
    let missing = required
        .iter()
        .filter(|param| !present(arguments, param))
        .copied()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(ToolError::invalid_argument(format!(
            "Missing required parameters for '{action}': {}",
            missing.join(", ")
        )));
    }
    if let Some(message) = validate_action_params(arguments, action) {
        return Err(ToolError::invalid_argument(message));
    }
    Err(ToolError::new(
        ToolErrorCode::UnsupportedHost,
        format!(
            "{tool} requires the Discord REST API and a configured DISCORD_BOT_TOKEN; no Discord \
             transport is available in this Rust runtime. No token was read, no request was sent, \
             and no external write was performed."
        ),
    ))
}

fn required_params(action: &str) -> &'static [&'static str] {
    match action {
        "fetch_messages" => &["channel_id"],
        "search_members" => &["guild_id", "query"],
        "create_thread" => &["channel_id", "name"],
        "list_guilds" => &[],
        "server_info" | "list_channels" | "list_roles" => &["guild_id"],
        "channel_info" | "list_pins" => &["channel_id"],
        "member_info" => &["guild_id", "user_id"],
        "pin_message" | "unpin_message" | "delete_message" => &["channel_id", "message_id"],
        "add_role" | "remove_role" => &["guild_id", "user_id", "role_id"],
        _ => &[],
    }
}

fn present(arguments: &Value, key: &str) -> bool {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn validate_action_params(arguments: &Value, action: &str) -> Option<String> {
    let ids: &[&str] = match action {
        "fetch_messages" => &["channel_id", "before", "after"],
        "search_members" => &["guild_id"],
        "create_thread" => &["channel_id", "message_id"],
        "server_info" | "list_channels" | "list_roles" => &["guild_id"],
        "channel_info" | "list_pins" => &["channel_id"],
        "member_info" => &["guild_id", "user_id"],
        "pin_message" | "unpin_message" | "delete_message" => &["channel_id", "message_id"],
        "add_role" | "remove_role" => &["guild_id", "user_id", "role_id"],
        _ => &[],
    };
    for field in ids {
        let Some(value) = arguments.get(*field) else {
            continue;
        };
        let Some(value) = value.as_str() else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        if !valid_snowflake(value) {
            return Some(format!(
                "Invalid Discord {field}: {value:?} (expected 1-20 digit numeric string)"
            ));
        }
    }
    if action == "create_thread" {
        if let Some(duration) = arguments
            .get("auto_archive_duration")
            .and_then(Value::as_i64)
        {
            if !AUTO_ARCHIVE_DURATIONS.contains(&duration) {
                return Some("auto_archive_duration must be 60, 1440, 4320, or 10080.".to_owned());
            }
        }
    }
    None
}

fn valid_snowflake(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=20).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_digit)
}

#[derive(Debug, Deserialize, Default)]
struct DiscordConfig {
    #[serde(default)]
    server_actions: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    discord: DiscordConfig,
}

/// `discord.server_actions` allowlist (comma string or YAML list), or `None`
/// when unrestricted. An unreadable config or an unexpected type allows all,
/// matching the oracle's fail-open config read.
fn allowed_actions(home: &ProfileHome) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(home.config_path()).ok()?;
    let config: ConfigFile = serde_yaml::from_str(&text).ok()?;
    let raw = config.discord.server_actions?;
    let names: Vec<String> = match raw {
        Value::Null => return None,
        Value::String(text) => {
            if text.is_empty() {
                return None;
            }
            text.split(',').map(|name| name.trim().to_owned()).collect()
        }
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => return None,
    };
    let known: Vec<String> = names
        .into_iter()
        .filter(|name| !name.is_empty())
        .filter(|name| {
            CORE_ACTIONS.contains(&name.as_str()) || ADMIN_ACTIONS.contains(&name.as_str())
        })
        .collect();
    Some(known)
}
