//! Configurator catalog + toggle persistence for `/api/tools/toolsets`.
//!
//! Oracle sources: `hermes_cli/tools_config.py` (`_get_effective_configurable_toolsets`,
//! `_save_platform_tools`, `_toolset_configuration_platform`, `_CONFIG_ONLY_TOOLSETS`),
//! `hermes_cli/web_routers/tools.py` (`get_toolsets`, `toggle_toolset`), and
//! `tools/toolsets.py` (`CONFIGURABLE_TOOLSETS`, `_get_platform_tools`).
//! Hermex rows expose the equivalent configurable toolsets plus configured plain
//! MCP servers (enabled by default) and the installed secure-input plugin toolset.

use crate::home::ProfileHome;
use serde_json::{json, Value};
use std::collections::BTreeMap;

struct ToolsetMeta {
    name: &'static str,
    label: &'static str,
    description: &'static str,
    tools: &'static [&'static str],
}

const CATALOG: &[ToolsetMeta] = &[
    ToolsetMeta {
        name: "web",
        label: "🔍 Web Search & Scraping",
        description: "web_search, web_extract, web_fetch, web_crawl",
        tools: &["web_search", "web_extract", "web_fetch", "web_crawl"],
    },
    ToolsetMeta {
        name: "browser",
        label: "🌐 Browser Automation",
        description:
            "Drive a real browser: navigate, click, type, scroll, CDP dialogs and vault logins",
        tools: &[
            "browser_exec",
            "browser_cdp",
            "browser_dialog",
            "browser_vault",
        ],
    },
    ToolsetMeta {
        name: "terminal",
        label: "💻 Terminal & Processes",
        description: "terminal, process_manage",
        tools: &["terminal", "process_manage"],
    },
    ToolsetMeta {
        name: "file",
        label: "📁 File Operations",
        description: "read_file, write_file, patch, search_files",
        tools: &["read_file", "write_file", "patch", "search_files"],
    },
    ToolsetMeta {
        name: "code_execution",
        label: "⚡ Code Execution",
        description: "execute_code",
        tools: &["execute_code"],
    },
    ToolsetMeta {
        name: "vision",
        label: "👁️ Vision / Image Analysis",
        description: "vision_analyze",
        tools: &["vision_analyze"],
    },
    ToolsetMeta {
        name: "video",
        label: "🎬 Video Analysis",
        description: "video_analyze (requires a video-capable model)",
        tools: &["video_analyze"],
    },
    ToolsetMeta {
        name: "image_gen",
        label: "🎨 Image Generation",
        description: "image_generate",
        tools: &["image_generate"],
    },
    ToolsetMeta {
        name: "video_gen",
        label: "🎬 Video Generation",
        description: "video_generate (text/image/reference)",
        tools: &["video_generate"],
    },
    ToolsetMeta {
        name: "x_search",
        label: "🐦 X (Twitter) Search",
        description: "x_search (requires xAI OAuth or XAI_API_KEY)",
        tools: &["x_search"],
    },
    ToolsetMeta {
        name: "tts",
        label: "🔊 Text-to-Speech",
        description: "text_to_speech",
        tools: &["text_to_speech"],
    },
    ToolsetMeta {
        name: "stt",
        label: "🎙️ Speech-to-Text",
        description: "voice transcription (gateway voice messages + voice mode)",
        tools: &[],
    },
    ToolsetMeta {
        name: "skills",
        label: "📚 Skills",
        description: "skills_list, skill_view, skill_manage",
        tools: &["skills_list", "skill_view", "skill_manage"],
    },
    ToolsetMeta {
        name: "todo",
        label: "📋 Task Planning",
        description: "todo_list",
        tools: &["todo_list"],
    },
    ToolsetMeta {
        name: "kanban",
        label: "📌 Kanban",
        description: "opt-in task board tools for this platform",
        tools: &[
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
        ],
    },
    ToolsetMeta {
        name: "memory",
        label: "💾 Memory",
        description: "persistent memory across sessions",
        tools: &["memory"],
    },
    ToolsetMeta {
        name: "context_engine",
        label: "🧩 Context Engine",
        description: "runtime tools from the active context engine",
        tools: &[],
    },
    ToolsetMeta {
        name: "session_search",
        label: "🔎 Session Search",
        description: "session_search — search past conversations",
        tools: &["session_search"],
    },
    ToolsetMeta {
        name: "connections",
        label: "🔌 Connections",
        description: "manage_connections — remote connector tools and account authorization",
        tools: &["manage_connections"],
    },
    ToolsetMeta {
        name: "clarify",
        label: "❓ Clarifying Questions",
        description: "clarify",
        tools: &["clarify"],
    },
    ToolsetMeta {
        name: "delegation",
        label: "👥 Task Delegation",
        description: "delegate_task",
        tools: &["delegate_task"],
    },
    ToolsetMeta {
        name: "cronjob",
        label: "⏰ Cron Jobs",
        description:
            "cronjob_manage — create/list/update/pause/resume/run, with optional attached skills",
        tools: &["cronjob_manage"],
    },
    ToolsetMeta {
        name: "computer_use",
        label: "🖱️ Computer Use (macOS/Windows/Linux)",
        description: "background desktop control via cua-driver",
        tools: &["computer_use"],
    },
];

const CONFIG_ONLY_TOOLSETS: &[&str] = &["stt"];
const SECURE_INPUT_ID: &str = "secure-input";

fn parse_boolish(value: &Value, default: bool) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn platform_selection(config: &Value) -> Option<Vec<String>> {
    config
        .get("platform_toolsets")
        .and_then(|value| value.get("cli"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|rows| !rows.is_empty())
}

fn secure_input_installed(home: &ProfileHome) -> bool {
    home.home
        .join("plugins")
        .join(SECURE_INPUT_ID)
        .join("plugin.yaml")
        .is_file()
}

fn secure_input_enabled(home: &ProfileHome, config: &Value) -> bool {
    if !secure_input_installed(home) {
        return false;
    }
    let plugins = config.get("plugins");
    if let Some(disabled) = plugins
        .and_then(|value| value.get("disabled"))
        .and_then(Value::as_array)
    {
        if disabled
            .iter()
            .filter_map(Value::as_str)
            .any(|name| name == SECURE_INPUT_ID)
        {
            return false;
        }
    }
    let entry_enabled = plugins
        .and_then(|value| value.get("entries"))
        .and_then(|entries| entries.get(SECURE_INPUT_ID))
        .and_then(|entry| entry.get("enabled"))
        .map(|value| parse_boolish(value, true));
    if let Some(enabled) = entry_enabled {
        if !enabled {
            return false;
        }
    }
    if let Some(enabled) = plugins
        .and_then(|value| value.get("enabled"))
        .and_then(Value::as_array)
    {
        let names = enabled.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        if !names.is_empty() && !names.contains(&SECURE_INPUT_ID) {
            return false;
        }
    }
    true
}

fn configured(name: &str) -> bool {
    match name {
        "x_search" => std::env::var("XAI_API_KEY").is_ok_and(|value| !value.trim().is_empty()),
        _ => true,
    }
}

fn row(meta: &ToolsetMeta, enabled: bool) -> Value {
    json!({
        "name": meta.name,
        "label": meta.label,
        "description": meta.description,
        "platform": "cli",
        "platform_label": "CLI",
        "enabled": enabled,
        "available": enabled,
        "configured": configured(meta.name),
        "tools": meta.tools,
    })
}

fn mcp_enabled(config: &Value, name: &str) -> bool {
    config
        .get("mcp_servers")
        .and_then(|servers| servers.get(name))
        .map(|server| {
            server
                .get("enabled")
                .map(|value| parse_boolish(value, true))
                .unwrap_or(true)
                && !server
                    .get("disabled")
                    .map(|value| parse_boolish(value, false))
                    .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Build the configurator rows for one profile.
pub fn toolset_rows(home: &ProfileHome) -> Vec<Value> {
    let config = crate::web_common::config_file(home);
    let selection = platform_selection(&config);
    let mut rows = Vec::new();
    for meta in CATALOG {
        let enabled = if CONFIG_ONLY_TOOLSETS.contains(&meta.name) {
            config
                .get(meta.name)
                .and_then(|section| section.get("enabled"))
                .map(|value| parse_boolish(value, true))
                .unwrap_or(true)
        } else {
            selection
                .as_ref()
                .map(|names| names.iter().any(|name| name == meta.name))
                .unwrap_or(true)
        };
        rows.push(row(meta, enabled));
    }
    if secure_input_installed(home) {
        let enabled = secure_input_enabled(home, &config);
        rows.push(json!({
            "name": "secure_input",
            "label": "🔐 Secure Input",
            "description": "request_secret, list_secrets — masked Desktop form / private Discord modal; values stay in the profile secret store and are substituted into terminal and execute_code arguments before execution. Hermex plugin: plugins/secure-input/ (oracle: Hermex secure-input plugin __init__.py, store.py, discord_form.py; native owner src/secure_input.rs).",
            "platform": "cli",
            "platform_label": "CLI",
            "enabled": enabled,
            "available": enabled,
            "configured": true,
            "tools": ["request_secret", "list_secrets"],
        }));
    }
    if let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) {
        let mut ordered = BTreeMap::new();
        for (name, server) in servers {
            ordered.insert(name.clone(), server.clone());
        }
        for (name, server) in ordered {
            if !server.is_object() {
                continue;
            }
            if server.get("command").and_then(Value::as_str).is_none()
                && server.get("url").and_then(Value::as_str).is_none()
            {
                continue;
            }
            let mut row = crate::mcp_runtime::toolset_row_for_server(home, &name, &server);
            let enabled = mcp_enabled(&config, &name);
            row["enabled"] = json!(enabled);
            row["available"] = json!(enabled);
            rows.push(row);
        }
    }
    rows
}

fn find_catalog(name: &str) -> Option<&'static ToolsetMeta> {
    CATALOG.iter().find(|meta| meta.name == name)
}

/// Names of configurable platform toolsets (registered tool owners used to
/// decide whether a production tool belongs to a user-selectable group).
pub fn builtin_names() -> Vec<&'static str> {
    CATALOG
        .iter()
        .filter(|meta| !CONFIG_ONLY_TOOLSETS.contains(&meta.name))
        .map(|meta| meta.name)
        .collect()
}

fn write_value(home: &ProfileHome, mut config: Value) -> Result<(), String> {
    if !config.is_object() {
        config = json!({});
    }
    crate::web_common::write_config_file(home, &config)
}

/// Toggle one configurable toolset / MCP server / installed plugin toolset.
pub fn toggle_toolset(home: &ProfileHome, name: &str, enabled: bool) -> Result<Value, String> {
    let mut config = crate::web_common::config_file(home);
    if !config.is_object() {
        config = json!({});
    }
    if let Some(meta) = find_catalog(name) {
        if CONFIG_ONLY_TOOLSETS.contains(&meta.name) {
            let object = config.as_object_mut().expect("object");
            let section = object.entry(name.to_owned()).or_insert_with(|| json!({}));
            if !section.is_object() {
                *section = json!({});
            }
            section
                .as_object_mut()
                .expect("object")
                .insert("enabled".to_owned(), json!(enabled));
            write_value(home, config)?;
            return Ok(json!({
                "ok": true, "name": name, "platform": "cli", "enabled": enabled,
                "post_setup_started": Value::Null,
            }));
        }
        let mut selected = platform_selection(&config).unwrap_or_else(|| {
            CATALOG
                .iter()
                .filter(|meta| !CONFIG_ONLY_TOOLSETS.contains(&meta.name))
                .map(|meta| meta.name.to_owned())
                .collect::<Vec<_>>()
        });
        if enabled {
            if !selected.iter().any(|value| value == name) {
                selected.push(name.to_owned());
            }
        } else {
            selected.retain(|value| value != name);
        }
        let object = config.as_object_mut().expect("object");
        let platform = object
            .entry("platform_toolsets".to_owned())
            .or_insert_with(|| json!({}));
        if !platform.is_object() {
            *platform = json!({});
        }
        platform
            .as_object_mut()
            .expect("object")
            .insert("cli".to_owned(), json!(selected));
        write_value(home, config)?;
        return Ok(json!({
            "ok": true, "name": name, "platform": "cli", "enabled": enabled,
            "post_setup_started": Value::Null,
        }));
    }
    if name == "secure_input" || name == "secure-input" {
        if !secure_input_installed(home) {
            return Err(format!("Unknown toolset: {name}"));
        }
        let object = config.as_object_mut().expect("object");
        let plugins = object
            .entry("plugins".to_owned())
            .or_insert_with(|| json!({}));
        if !plugins.is_object() {
            *plugins = json!({});
        }
        let plugins_object = plugins.as_object_mut().expect("object");
        if !enabled {
            let disabled = plugins_object
                .entry("disabled".to_owned())
                .or_insert_with(|| json!([]));
            if !disabled.is_array() {
                *disabled = json!([]);
            }
            let list = disabled.as_array_mut().expect("array");
            if !list
                .iter()
                .any(|value| value.as_str() == Some(SECURE_INPUT_ID))
            {
                list.push(json!(SECURE_INPUT_ID));
            }
        } else if let Some(list) = plugins_object
            .get_mut("disabled")
            .and_then(Value::as_array_mut)
        {
            list.retain(|value| value.as_str() != Some(SECURE_INPUT_ID));
        }
        let entries = plugins_object
            .entry("entries".to_owned())
            .or_insert_with(|| json!({}));
        if !entries.is_object() {
            *entries = json!({});
        }
        let entry = entries
            .as_object_mut()
            .expect("object")
            .entry(SECURE_INPUT_ID.to_owned())
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        entry
            .as_object_mut()
            .expect("object")
            .insert("enabled".to_owned(), json!(enabled));
        write_value(home, config)?;
        return Ok(json!({
            "ok": true, "name": "secure_input", "platform": "cli", "enabled": enabled,
            "post_setup_started": Value::Null,
        }));
    }
    let servers_section = config.get("mcp_servers");
    let server_name = if servers_section
        .and_then(|servers| servers.get(name))
        .is_some_and(Value::is_object)
    {
        name
    } else {
        name.strip_prefix("mcp-").unwrap_or(name)
    };
    let exists = servers_section
        .and_then(|servers| servers.get(server_name))
        .is_some_and(Value::is_object);
    if exists {
        let object = config.as_object_mut().expect("object");
        let servers = object
            .entry("mcp_servers".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(server) = servers
            .as_object_mut()
            .and_then(|servers| servers.get_mut(server_name))
            .and_then(Value::as_object_mut)
        {
            server.insert("enabled".to_owned(), json!(enabled));
        }
        write_value(home, config)?;
        crate::mcp_runtime::invalidate_cache(Some(home));
        return Ok(json!({
            "ok": true, "name": format!("mcp-{server_name}"), "platform": "cli",
            "enabled": enabled, "post_setup_started": Value::Null,
        }));
    }
    Err(format!("Unknown toolset: {name}"))
}

/// Toggle persisted MCP enabled state for `/api/mcp/servers/{name}/enabled`.
pub fn set_mcp_server_enabled(
    home: &ProfileHome,
    server_name: &str,
    enabled: bool,
) -> Result<bool, String> {
    let mut config = crate::web_common::config_file(home);
    if !config.is_object() {
        config = json!({});
    }
    let exists = config
        .get("mcp_servers")
        .and_then(|servers| servers.get(server_name))
        .is_some_and(Value::is_object);
    if !exists {
        return Ok(false);
    }
    if let Some(server) = config
        .get_mut("mcp_servers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.get_mut(server_name))
        .and_then(Value::as_object_mut)
    {
        server.insert("enabled".to_owned(), json!(enabled));
        if !enabled {
            server.remove("disabled");
        }
    }
    write_value(home, config)?;
    crate::mcp_runtime::invalidate_cache(Some(home));
    Ok(true)
}
