//! Desktop/webapp renderer RPC compatibility surface.
//!
//! The gateway already serves the core session/prompt surface. Renderer builds also call a
//! number of config, approval, attachment, projects, and local-subsystem methods. These handlers
//! keep the upstream JSON-RPC result shapes and use the local stores/control plane where this
//! runtime owns them; subsystems this build does not host answer with disabled/empty shapes.

use super::*;
use crate::{controls, tools};
use base64::Engine as _;
use rusqlite::{params as sql_params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;

#[derive(Default, Debug)]
pub(crate) struct CompatState {
    vault_entries: BTreeMap<String, Value>,
    vault_sources: BTreeMap<String, bool>,
    next_id: u64,
    session_yolo: BTreeSet<String>,
    branch_ids: BTreeMap<(String, String), String>,
}

type GapResult = Result<Value, JsonRpcResponse>;

pub(crate) fn is_compat_method(method: &str) -> bool {
    matches!(
        method,
        "approval.pending"
            | "approval.received"
            | "approval.request"
            | "approval.respond"
            | "bot_delivery.list"
            | "browser.manage"
            | "clarify.lock"
            | "clarify.request"
            | "clarify.respond"
            | "cli.exec"
            | "client.activity"
            | "command.dispatch"
            | "commands.catalog"
            | "complete.path"
            | "config.get"
            | "config.set"
            | "connection.respond"
            | "connectors.connect"
            | "connectors.operation.status"
            | "connectors.operation.wake"
            | "cron.manage"
            | "diagnostics.share_nous"
            | "display.in_app_tips"
            | "display.in_app_tours"
            | "display.message_reactions"
            | "file.attach"
            | "handoff.fail"
            | "handoff.request"
            | "handoff.state"
            | "image.attach"
            | "image.attach_bytes"
            | "image.detach"
            | "image.generate"
            | "inbox.list"
            | "inbox.read"
            | "llm.oneshot"
            | "media.attach"
            | "media.attach_bytes"
            | "model.options"
            | "pet.cancel"
            | "pet.gallery"
            | "pet.generate"
            | "pet.generate.status"
            | "pet.hatch"
            | "pet.info"
            | "pet.info.meta"
            | "pet.remove"
            | "pet.rename"
            | "pet.select"
            | "pet.thumb"
            | "plugins.catalog.lookup"
            | "plugins.manage"
            | "preview.restart"
            | "projects.add_folder"
            | "projects.create"
            | "projects.delete"
            | "projects.list"
            | "projects.project_sessions"
            | "projects.set_agents"
            | "projects.tree"
            | "projects.update"
            | "prompt.recheck_detached_hold"
            | "reload.env"
            | "rollback.list"
            | "session.branch_stored"
            | "session.context_breakdown"
            | "session.control.read"
            | "session.model"
            | "session.rewind"
            | "session.updated"
            | "shared_metrics.desktop_connections"
            | "shared_metrics.desktop_daily"
            | "subagent.list"
            | "subagent.roster"
            | "subagent.tail"
            | "vault.add"
            | "vault.lock"
            | "vault.preview.fill"
            | "vault.remove"
            | "vault.source.set"
            | "vault.unlock"
            | "vault.update"
            | "voice.voice_chat_mode"
            | "wake.feed"
            | "wake.resume"
            | "wake.start"
            | "wake.status"
            | "wake.stop"
    )
}

pub(crate) fn dispatch(
    state: &Arc<Mutex<GatewayState>>,
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    method: &str,
    params: Value,
) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
    let params = match params {
        Value::Null => Map::new(),
        Value::Object(params) => params,
        _ => {
            return Err(error_response(
                id,
                -32602,
                "invalid params",
                Some(json!({"reason": "invalid_params", "details": "expected an object"})),
            ));
        }
    };
    let read_only = matches!(
        method,
        "approval.pending"
            | "approval.received"
            | "approval.request"
            | "bot_delivery.list"
            | "browser.manage"
            | "clarify.lock"
            | "clarify.request"
            | "commands.catalog"
            | "complete.path"
            | "config.get"
            | "connectors.operation.status"
            | "display.in_app_tips"
            | "display.in_app_tours"
            | "display.message_reactions"
            | "handoff.state"
            | "inbox.list"
            | "inbox.read"
            | "model.options"
            | "pet.gallery"
            | "pet.generate.status"
            | "pet.info"
            | "pet.info.meta"
            | "pet.thumb"
            | "plugins.catalog.lookup"
            | "projects.list"
            | "projects.project_sessions"
            | "projects.tree"
            | "prompt.recheck_detached_hold"
            | "rollback.list"
            | "session.context_breakdown"
            | "session.control.read"
            | "session.updated"
            | "shared_metrics.desktop_connections"
            | "shared_metrics.desktop_daily"
            | "subagent.list"
            | "subagent.roster"
            | "subagent.tail"
            | "voice.voice_chat_mode"
            | "wake.status"
    );
    let capability = if read_only {
        "session:read"
    } else {
        "session:control"
    };
    check_grant_profile(config, connection, profile_param(&params), &id)?;
    authorize_grant(config, connection, &id, capability)?;
    let result = match method {
        "approval.pending" => approval_pending(state, &id, &params),
        "approval.received" => approval_received(state, &id, &params),
        "approval.request" => approval_pending(state, &id, &params),
        "approval.respond" => approval_respond(state, &id, &params),
        "bot_delivery.list" => bot_delivery_list(&params),
        "browser.manage" => browser_manage(&params),
        "clarify.lock" => clarify_lock(state, &id, &params),
        "clarify.request" => clarify_lock(state, &id, &params),
        "clarify.respond" => clarify_respond(state, &id, &params),
        "cli.exec" => cli_exec(),
        "client.activity" => Ok(json!({})),
        "command.dispatch" => command_dispatch(&params),
        "commands.catalog" => commands_catalog(),
        "complete.path" => complete_path(&params),
        "config.get" => config_get(state, connection, &id, &params),
        "config.set" => config_set(state, connection, &id, &params),
        "connection.respond" => connection_respond(&params),
        "connectors.connect" => connectors_op(&params, "connect"),
        "connectors.operation.status" => connectors_op(&params, "status"),
        "connectors.operation.wake" => Ok(json!({"status": "ok"})),
        "cron.manage" => cron_manage(config, connection, &id, &params),
        "diagnostics.share_nous" => Ok(json!({
            "ok": false,
            "error": "diagnostics sharing is not configured in this build"
        })),
        "display.in_app_tips" => display_toggle_get(state, "display.in_app_tips"),
        "display.in_app_tours" => display_toggle_get(state, "display.in_app_tours"),
        "display.message_reactions" => display_toggle_get(state, "display.message_reactions"),
        "file.attach" => file_attach(state, &params),
        "handoff.fail" => handoff_fail(&params),
        "handoff.request" => handoff_request(&params),
        "handoff.state" => handoff_state(&params),
        "image.attach" => image_attach(state, &params, false),
        "image.attach_bytes" => image_attach(state, &params, true),
        "image.detach" => image_detach(state, &params),
        "image.generate" => Ok(json!({
            "available": false,
            "success": false,
            "error": "image generation is not configured in this build"
        })),
        "inbox.list" => Ok(json!({"items": [], "unread_count": 0})),
        "inbox.read" => Ok(json!({
            "session_id": str_field(&params, "session_id"),
            "unread": false
        })),
        "llm.oneshot" => Ok(json!({"text": ""})),
        "media.attach" => media_attach(state, &params, false),
        "media.attach_bytes" => media_attach(state, &params, true),
        "model.options" => model_options(state, &params),
        "pet.cancel" => Ok(json!({"ok": true})),
        "pet.gallery" => Ok(json!({"enabled": false, "active": "", "pets": []})),
        "pet.generate" => Ok(json!({
            "ok": false,
            "token": "",
            "drafts": []
        })),
        "pet.generate.status" => Ok(json!({"available": false, "providers": []})),
        "pet.hatch" => Ok(json!({"ok": false, "error": "pets are not enabled in this build"})),
        "pet.info" => Ok(json!({"enabled": false})),
        "pet.info.meta" => Ok(json!({"enabled": false})),
        "pet.remove" => Ok(json!({"ok": false, "slug": str_field(&params, "slug")})),
        "pet.rename" => Ok(json!({"ok": false, "slug": str_field(&params, "slug")})),
        "pet.select" => Ok(json!({"ok": false, "slug": str_field(&params, "slug")})),
        "pet.thumb" => Ok(json!({"ok": false, "slug": str_field(&params, "slug")})),
        "plugins.catalog.lookup" => plugins_catalog_lookup(&params),
        "plugins.manage" => plugins_manage(state, &params),
        "preview.restart" => preview_restart(state, &params),
        "projects.add_folder" => projects_add_folder(state, &params),
        "projects.create" => projects_create(state, &params),
        "projects.delete" => projects_delete(state, &params),
        "projects.list" => projects_list(state),
        "projects.project_sessions" => projects_project_sessions(state, &params),
        "projects.set_agents" => projects_set_agents(state, &params),
        "projects.tree" => projects_tree(state, &params),
        "projects.update" => projects_update(state, &params),
        "prompt.recheck_detached_hold" => Ok(json!({"status": "unverified"})),
        "reload.env" => Ok(json!({"updated": 0})),
        "rollback.list" => Ok(json!({
            "enabled": false,
            "checkpoints": [],
            "undo_hint": Value::Null
        })),
        "session.branch_stored" => session_branch_stored(state, &id, &params),
        "session.context_breakdown" => session_context_breakdown(state, &id, &params),
        "session.control.read" => session_control_read(state, &id, &params),
        "session.model" => session_model(state, &id, &params),
        "session.rewind" => session_rewind(state, &id, &params),
        "session.updated" => session_updated(state, &id, &params),
        "shared_metrics.desktop_connections" => Ok(json!({"recorded": false})),
        "shared_metrics.desktop_daily" => Ok(json!({"recorded": false})),
        "subagent.list" => Ok(json!({
            "subagents": subagent_rows(state),
            "delegations": []
        })),
        "subagent.roster" => Ok(json!({"sessions": []})),
        "subagent.tail" => Ok(json!({
            "subagent_id": str_field(&params, "subagent_id"),
            "available": false,
            "text": "",
            "truncated": false
        })),
        "vault.add" => vault_add(state, &id, &params),
        "vault.lock" => Ok(json!({"locked": true})),
        "vault.preview.fill" => Ok(json!({
            "success": false,
            "filled_fields": 0,
            "error": "vault is not configured in this build",
            "error_type": "unavailable"
        })),
        "vault.remove" => vault_remove(state, &params),
        "vault.source.set" => vault_source_set(state, &params),
        "vault.unlock" => vault_unlock(&params),
        "vault.update" => vault_update(state, &id, &params),
        "voice.voice_chat_mode" => display_config_value(state, "voice.voice_chat_mode"),
        "wake.feed" => wake_feed(&params),
        "wake.resume" => Ok(json!({"resumed": false, "reason": "unavailable"})),
        "wake.start" => Ok(json!({"started": false, "reason": "unavailable"})),
        "wake.status" => wake_status(),
        "wake.stop" => Ok(json!({
            "stopped": false,
            "disabled_persisted": false,
            "reason": "unavailable"
        })),
        _ => {
            return Err(error_response(
                id,
                -32601,
                "Method not found",
                Some(json!({"reason": "unknown_method"})),
            ));
        }
    };
    let response_id = id.clone();
    match result {
        Ok(value) => Ok((success_response(id, value), Vec::new())),
        Err(mut response) => {
            if response.id == JsonRpcId::Null {
                response.id = response_id;
            }
            Err(response)
        }
    }
}

fn lock_state<'a>(
    state: &'a Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
) -> Result<MutexGuard<'a, GatewayState>, JsonRpcResponse> {
    state.lock().map_err(|_| {
        error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal error",
            Some(json!({"reason": "state_unavailable"})),
        )
    })
}

trait ToRpcId {
    fn rpc_id(&self) -> JsonRpcId;
}

impl ToRpcId for JsonRpcId {
    fn rpc_id(&self) -> JsonRpcId {
        self.clone()
    }
}

impl ToRpcId for &JsonRpcId {
    fn rpc_id(&self) -> JsonRpcId {
        (*self).clone()
    }
}

fn dom_err(id: impl ToRpcId, code: i32, message: impl Into<String>) -> JsonRpcResponse {
    error_response(id.rpc_id(), code, &message.into(), None)
}

fn str_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn opt_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn profile_param(map: &Map<String, Value>) -> Option<&str> {
    opt_str(map, "profile").filter(|value| !value.is_empty())
}

fn bool_word(value: Option<&Value>) -> Option<bool> {
    match value {
        Some(Value::Bool(value)) => Some(*value),
        Some(Value::Number(number)) => Some(number.as_i64().unwrap_or(0) != 0),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" | "enable" | "enabled" => Some(true),
            "0" | "false" | "off" | "no" | "disable" | "disabled" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn text_value(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) | None => String::new(),
        Some(value) => value.to_string(),
    }
}

fn unix_millis_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn unix_secs_now() -> i64 {
    unix_millis_now() as i64 / 1000
}

fn require_capability(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    capability: &str,
) -> Result<(), JsonRpcResponse> {
    authorize_grant(config, connection, id, capability)
}

fn load_config_json(home: &ProfileHome) -> Value {
    config::load(home, false)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or_else(|| json!({}))
}

fn load_config_explicit_json(home: &ProfileHome) -> Value {
    config::load_explicit(home, false)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or_else(|| json!({}))
}

fn json_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in key.split('.') {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

// ---------------------------------------------------------------------------
// config.get / config.set
// ---------------------------------------------------------------------------

fn config_get(
    state: &Arc<Mutex<GatewayState>>,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let guard = lock_state(state, id)?;
    check_grant_profile(&guard.config, connection, profile_param(params), id)?;
    config_get_with(&guard.config, id, params)
}

fn config_get_with(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let key = str_field(params, "key");
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let explicit = load_config_explicit_json(&home);
    let get_str = |path: &str| -> String {
        json_get(&merged, path)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let result = match key.as_str() {
        "provider" => {
            let model = {
                let default_model = get_str("model.default");
                if !default_model.is_empty() {
                    default_model
                } else {
                    get_str("model").or_else_fallback(json_get(&merged, "model"))
                }
            };
            let provider = {
                let configured = get_str("model.provider");
                if !configured.is_empty() {
                    configured
                } else if let Some((provider, _)) = model.split_once('/') {
                    provider.to_owned()
                } else {
                    model_provider_from_env().unwrap_or_else(|| "unknown".to_owned())
                }
            };
            json!({
                "model": model,
                "provider": provider,
                "providers": providers_for_options(&merged, &provider, &model),
            })
        }
        "profile" => json!({
            "home": home.home,
            "display": home.name,
        }),
        "project" => {
            let requested = str_field(params, "cwd");
            let cwd = if !requested.trim().is_empty() {
                requested
            } else {
                json_get(&merged, "terminal.cwd")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        json_get(&explicit, "terminal.cwd")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default()
            };
            json!({"cwd": cwd, "branch": git_branch(Path::new(&cwd))})
        }
        "full" => json!({"config": merged}),
        "prompt" => json!({
            "prompt": json_get(&merged, "custom_prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
        }),
        "skin" => json!({"value": value_or_string(json_get(&merged, "display.skin"), "default")}),
        "indicator" => json!({
            "value": value_or_string(json_get(&merged, "display.tui_status_indicator"), "default")
        }),
        "personality" => json!({
            "value": personality_value(&merged)
        }),
        "reasoning" => {
            let raw_effort = json_get(&merged, "agent.reasoning_effort").cloned();
            let effort = match raw_effort {
                Some(Value::Bool(false)) => "none".to_owned(),
                Some(Value::String(value)) if !value.is_empty() => value,
                Some(Value::Object(value)) => {
                    if value.get("enabled").and_then(Value::as_bool) == Some(false) {
                        "none".to_owned()
                    } else {
                        value
                            .get("effort")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .unwrap_or("medium")
                            .to_owned()
                    }
                }
                _ => "medium".to_owned(),
            };
            let show = json_get(&merged, "display.show_reasoning")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            json!({
                "value": effort,
                "display": if show { "show" } else { "hide" }
            })
        }
        "fast" => {
            let tier = json_get(&merged, "agent.service_tier")
                .and_then(Value::as_str)
                .unwrap_or("");
            json!({"value": service_tier_word(tier)})
        }
        "daybreak" => json!({
            "value": json_get(&merged, "agent.daybreak")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        }),
        "busy" => json!({
            "value": value_or_string(json_get(&merged, "display.busy_input_mode"), "queue")
        }),
        "approval_mode" | "approvals.mode" => json!({
            "value": approval_mode_word(&explicit)
        }),
        "details_mode" => json!({
            "value": value_or_string(json_get(&merged, "display.details_mode"), "collapsed")
        }),
        "thinking_mode" => json!({
            "value": value_or_string(json_get(&merged, "display.thinking_mode"), "full")
        }),
        "density" => {
            let compact = json_get(&merged, "display.tui_compact")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json!({"value": if compact { "on" } else { "off" }})
        }
        "display.in_app_tips" | "display.in_app_tours" | "display.message_reactions" => {
            let enabled = json_get(&merged, key.as_str())
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json!({"value": enabled})
        }
        "voice.voice_chat_mode" => json!({
            "value": value_or_string(json_get(&merged, "voice.voice_chat_mode"), "auto")
        }),
        "theme" => json!({
            "value": value_or_string(json_get(&merged, "display.tui_theme"), "auto")
        }),
        "statusbar" => json!({
            "value": value_or_string(json_get(&merged, "display.tui_statusbar"), "top")
        }),
        "focus" => {
            let focus = json_get(&merged, "display.focus_view")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json!({
                "value": if focus { "on" } else { "off" },
                "tool_progress": value_or_string(json_get(&merged, "display.tool_progress"), "all")
            })
        }
        "mouse" => {
            let tracking = match json_get(&merged, "display.mouse_tracking") {
                Some(Value::String(raw)) => normalize_mouse_tracking(raw),
                Some(Value::Bool(false)) => "off",
                Some(Value::Number(number)) if number.as_i64() == Some(0) => "off",
                Some(_) => "all",
                None => "all",
            };
            json!({"value": tracking})
        }
        "mtime" => {
            let mtime = std::fs::metadata(home.home.join("config.yaml"))
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0);
            json!({"mtime": mtime, "mcp_rev": ""})
        }
        _ => {
            return Err(dom_err(id, 4002, format!("unknown config key: {key}")));
        }
    };
    Ok(result)
}

trait OrFallback {
    fn or_else_fallback(self, fallback: Option<&Value>) -> String;
}

impl OrFallback for String {
    fn or_else_fallback(self, fallback: Option<&Value>) -> String {
        if !self.is_empty() {
            return self;
        }
        fallback.and_then(Value::as_str).unwrap_or("").to_owned()
    }
}

fn value_or_string(value: Option<&Value>, default: &str) -> String {
    match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => value.to_string(),
        _ => default.to_owned(),
    }
}

fn normalize_mouse_tracking(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => "off",
        "scroll" | "wheel" => "wheel",
        "button" | "buttons" | "click" => "buttons",
        _ => "all",
    }
}

fn personality_value(merged: &Value) -> String {
    let value = json_get(merged, "agent.personality")
        .or_else(|| json_get(merged, "display.personality"))
        .or_else(|| json_get(merged, "personality"));
    match value {
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        _ => "none".to_owned(),
    }
}

fn approval_mode_word(merged: &Value) -> String {
    let mode = json_get(merged, "approvals.mode")
        .and_then(Value::as_str)
        .unwrap_or("manual");
    match mode.to_ascii_lowercase().as_str() {
        "manual" | "smart" | "off" => mode.to_ascii_lowercase(),
        _ => "manual".to_owned(),
    }
}

fn service_tier_word(tier: &str) -> &'static str {
    match tier.trim().to_ascii_lowercase().as_str() {
        "" | "normal" | "default" | "off" => "normal",
        "priority" | "fast" => "fast",
        "ultrafast" | "ultra" => "ultrafast",
        "auto" => "auto",
        "cold" => "cold",
        _ => "fast",
    }
}

fn model_provider_from_env() -> Option<String> {
    for (env_key, provider) in [
        ("ANTHROPIC_API_KEY", "anthropic"),
        ("OPENAI_API_KEY", "openai"),
        ("OPENROUTER_API_KEY", "openrouter"),
        ("DEEPSEEK_API_KEY", "deepseek"),
        ("GEMINI_API_KEY", "gemini"),
    ] {
        if std::env::var(env_key).is_ok_and(|value| !value.trim().is_empty()) {
            return Some(provider.to_owned());
        }
    }
    None
}

fn providers_for_options(merged: &Value, current: &str, model: &str) -> Vec<Value> {
    let mut providers: Vec<String> = Vec::new();
    if let Some(configured) = json_get(merged, "providers").and_then(Value::as_object) {
        for (name, entry) in configured {
            if entry.as_bool() == Some(false) {
                continue;
            }
            providers.push(name.clone());
        }
    }
    for (env_key, provider) in [
        ("ANTHROPIC_API_KEY", "anthropic"),
        ("OPENAI_API_KEY", "openai"),
        ("OPENROUTER_API_KEY", "openrouter"),
        ("DEEPSEEK_API_KEY", "deepseek"),
        ("GEMINI_API_KEY", "gemini"),
    ] {
        if std::env::var(env_key).is_ok_and(|value| !value.trim().is_empty()) {
            providers.push(provider.to_owned());
        }
    }
    if !current.is_empty() {
        providers.push(current.to_owned());
    }
    let _ = model;
    providers.sort();
    providers.dedup();
    providers
        .into_iter()
        .map(|name| {
            json!({
                "id": name,
                "name": humanize_provider(&name),
                "slug": name,
                "available": true,
            })
        })
        .collect()
}

fn humanize_provider(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn display_toggle_get(state: &Arc<Mutex<GatewayState>>, key: &str) -> GapResult {
    let config = lock_state(state, &JsonRpcId::Null)?.config.clone();
    let value = config_get_with(&config, &JsonRpcId::Null, &{
        let mut map = Map::new();
        map.insert("key".to_owned(), json!(key));
        map
    })?;
    Ok(value)
}

fn display_config_value(state: &Arc<Mutex<GatewayState>>, key: &str) -> GapResult {
    display_toggle_get(state, key)
}

fn config_set(
    state: &Arc<Mutex<GatewayState>>,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let mut guard = lock_state(state, id)?;
    require_capability(&guard.config, connection, id, "session:control")?;
    let config = guard.config.clone();
    let home = profile_home_from_config(&config);
    let key = str_field(params, "key");
    let raw_text = text_value(params, "value");
    let session_id = str_field(params, "session_id");
    let live_session = !session_id.is_empty() && guard.sessions.contains_key(&session_id);

    let result = match key.as_str() {
        "model" => {
            if raw_text.trim().is_empty() {
                return Err(dom_err(id, 4002, "model value required"));
            }
            let once = raw_text.contains("--once");
            if !live_session && !once {
                return Err(dom_err(
                    id,
                    4001,
                    "config.set model requires a live session; to change the profile default run /setup, or use the Models page (dashboard) / Settings -> Models (Desktop)",
                ));
            }
            let clean_model = raw_text
                .split_whitespace()
                .filter(|part| !part.starts_with('-'))
                .collect::<Vec<_>>()
                .join(" ");
            if live_session {
                let sid = if let Some(session) = guard.sessions.get_mut(&session_id) {
                    session.model = Some(clean_model.clone());
                    session.revision = session.revision.saturating_add(1);
                    Some(session.id.clone())
                } else {
                    None
                };
                if let Some(sid) = sid {
                    let info = guard
                        .sessions
                        .get(&sid)
                        .map(|session| guard.session_info_result(session))
                        .and_then(|info| serde_json::to_value(info).ok());
                    if let Some(info) = info {
                        guard.emit_session_event(&sid, "session.info", info, None);
                    }
                }
            } else {
                write_config_value(&home, "model.default", &Value::String(clean_model.clone()));
            }
            json!({
                "key": "model",
                "value": clean_model,
                "warning": "",
                "confirm_required": false,
                "confirm_message": "",
                "scope": "session"
            })
        }
        "fast" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            let merged = load_config_json(&home);
            let current = service_tier_word(
                json_get(&merged, "agent.service_tier")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            if raw == "status" {
                json!({"key": "fast", "value": current})
            } else {
                let normalized = match raw.as_str() {
                    "" | "toggle" => {
                        if current == "normal" {
                            "fast"
                        } else {
                            "normal"
                        }
                    }
                    "fast" | "on" => "fast",
                    "normal" | "off" => "normal",
                    "auto" => "auto",
                    "cold" => "cold",
                    "ultrafast" | "ultra" => "ultrafast",
                    _ => return Err(dom_err(id, 4002, format!("unknown fast mode: {raw_text}"))),
                };
                write_config_value(
                    &home,
                    "agent.service_tier",
                    &Value::String(normalized.to_owned()),
                );
                json!({"key": "fast", "value": normalized})
            }
        }
        "busy" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if raw.is_empty() || raw == "status" {
                let merged = load_config_json(&home);
                json!({
                    "key": "busy",
                    "value": value_or_string(json_get(&merged, "display.busy_input_mode"), "queue")
                })
            } else {
                let normalized = match raw.as_str() {
                    "queue" | "steer" | "interrupt" => raw,
                    _ => return Err(dom_err(id, 4002, format!("unknown busy mode: {raw_text}"))),
                };
                write_config_value(
                    &home,
                    "display.busy_input_mode",
                    &Value::String(normalized.clone()),
                );
                json!({"key": "busy", "value": normalized})
            }
        }
        "verbose" => {
            let cycle = ["off", "new", "all", "verbose"];
            let raw = raw_text.trim().to_ascii_lowercase();
            let merged = load_config_json(&home);
            let current = value_or_string(json_get(&merged, "display.tool_progress"), "all");
            let normalized = if raw.is_empty() || raw == "cycle" {
                let index = cycle.iter().position(|item| *item == current).unwrap_or(2);
                cycle[(index + 1) % cycle.len()].to_owned()
            } else if cycle.contains(&raw.as_str()) {
                raw
            } else {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown verbose mode: {raw_text}"),
                ));
            };
            write_config_value(
                &home,
                "display.tool_progress",
                &Value::String(normalized.clone()),
            );
            json!({"key": "verbose", "value": normalized})
        }
        "focus" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            let merged = load_config_json(&home);
            let current = json_get(&merged, "display.focus_view")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tool_progress = value_or_string(json_get(&merged, "display.tool_progress"), "all");
            match raw.as_str() {
                "" | "status" => json!({
                    "key": "focus",
                    "value": if current { "on" } else { "off" },
                    "tool_progress": tool_progress
                }),
                "on" | "true" | "1" | "off" | "false" | "0" => {
                    let target = matches!(raw.as_str(), "on" | "true" | "1");
                    write_config_value(&home, "display.focus_view", &Value::Bool(target));
                    let effective = if target { "off" } else { "all" };
                    write_config_value(
                        &home,
                        "display.tool_progress",
                        &Value::String(effective.to_owned()),
                    );
                    json!({
                        "key": "focus",
                        "value": if target { "on" } else { "off" },
                        "tool_progress": effective
                    })
                }
                _ => {
                    return Err(dom_err(
                        id,
                        4002,
                        format!("unknown focus value: {raw_text} (use on|off|status)"),
                    ))
                }
            }
        }
        "approvals.mode" | "approval_mode" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if !matches!(raw.as_str(), "manual" | "smart" | "off") {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown approval mode: {raw_text}; pick one of manual|smart|off"),
                ));
            }
            write_config_value(&home, "approvals.mode", &Value::String(raw.clone()));
            json!({"key": "approvals.mode", "value": raw})
        }
        "yolo" => {
            let scope = {
                let scope = str_field(params, "scope").trim().to_ascii_lowercase();
                if scope == "global" {
                    "global"
                } else {
                    "session"
                }
            };
            if scope == "global" {
                let merged = load_config_json(&home);
                let current = approval_mode_word(&merged) != "off";
                let enable = bool_word(params.get("value")).unwrap_or(!current);
                write_config_value(
                    &home,
                    "approvals.mode",
                    &Value::String(if enable { "off" } else { "manual" }.to_owned()),
                );
                json!({"key": "yolo", "value": if enable { "1" } else { "0" }, "scope": scope})
            } else if live_session {
                let currently = guard.compat.session_yolo.contains(&session_id);
                let enable = bool_word(params.get("value")).unwrap_or(!currently);
                if enable {
                    guard.compat.session_yolo.insert(session_id.clone());
                } else {
                    guard.compat.session_yolo.remove(&session_id);
                }
                json!({"key": "yolo", "value": if enable { "1" } else { "0" }, "scope": "session"})
            } else {
                let env_on = std::env::var("HERMES_YOLO_MODE")
                    .map(|value| matches!(value.trim(), "1" | "true" | "on"))
                    .unwrap_or(false);
                let enable = bool_word(params.get("value")).unwrap_or(!env_on);
                if enable {
                    std::env::set_var("HERMES_YOLO_MODE", "1");
                } else {
                    std::env::remove_var("HERMES_YOLO_MODE");
                }
                json!({"key": "yolo", "value": if enable { "1" } else { "0" }, "scope": "session"})
            }
        }
        "reasoning" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            let reported = match raw.as_str() {
                "show" | "on" => "show",
                "hide" | "off" => "hide",
                "full" | "all" => "full",
                "clamp" | "collapse" | "short" => "clamp",
                _ => {
                    let valid = matches!(
                        raw.as_str(),
                        "none"
                            | "false"
                            | "disabled"
                            | "minimal"
                            | "low"
                            | "medium"
                            | "high"
                            | "xhigh"
                            | "max"
                            | "ultra"
                            | "persistent"
                    );
                    if !valid {
                        return Err(dom_err(
                            id,
                            4002,
                            format!("unknown reasoning value: {raw_text}"),
                        ));
                    }
                    write_config_value(
                        &home,
                        "agent.reasoning_effort",
                        &Value::String(raw.clone()),
                    );
                    return Ok(json!({"key": "reasoning", "value": raw}));
                }
            };
            let show_reasoning = matches!(reported, "show" | "full" | "clamp");
            write_config_value(
                &home,
                "display.show_reasoning",
                &Value::Bool(show_reasoning),
            );
            if reported == "full" {
                write_config_value(&home, "display.reasoning_full", &Value::Bool(true));
            } else if reported == "clamp" {
                write_config_value(&home, "display.reasoning_full", &Value::Bool(false));
            }
            json!({"key": "reasoning", "value": reported})
        }
        "details_mode" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if !matches!(raw.as_str(), "hidden" | "collapsed" | "expanded") {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown details_mode: {raw_text}"),
                ));
            }
            write_config_value(&home, "display.details_mode", &Value::String(raw.clone()));
            json!({"key": "details_mode", "value": raw})
        }
        key if key.starts_with("details_mode.") => {
            let section = key.trim_start_matches("details_mode.");
            if !matches!(section, "thinking" | "tools" | "subagents" | "activity") {
                return Err(dom_err(id, 4002, format!("unknown section: {section}")));
            }
            let raw = raw_text.trim().to_ascii_lowercase();
            if raw.is_empty() {
                unset_config_value(&home, &format!("display.sections.{section}"));
                json!({"key": key, "value": ""})
            } else if matches!(raw.as_str(), "hidden" | "collapsed" | "expanded") {
                write_config_value(
                    &home,
                    &format!("display.sections.{section}"),
                    &Value::String(raw.clone()),
                );
                json!({"key": key, "value": raw})
            } else {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown details_mode: {raw_text}"),
                ));
            }
        }
        "thinking_mode" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if !matches!(raw.as_str(), "collapsed" | "truncated" | "full") {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown thinking_mode: {raw_text}"),
                ));
            }
            write_config_value(&home, "display.thinking_mode", &Value::String(raw.clone()));
            let details = if raw == "full" {
                "expanded"
            } else {
                "collapsed"
            };
            write_config_value(
                &home,
                "display.details_mode",
                &Value::String(details.to_owned()),
            );
            json!({"key": "thinking_mode", "value": raw})
        }
        "theme" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if !matches!(raw.as_str(), "auto" | "light" | "dark") {
                return Err(dom_err(
                    id,
                    4002,
                    format!("unknown theme value: {raw_text} (use auto|light|dark)"),
                ));
            }
            write_config_value(&home, "display.tui_theme", &Value::String(raw.clone()));
            json!({"key": "theme", "value": raw})
        }
        "indicator" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            if raw.is_empty() {
                return Err(dom_err(
                    id,
                    4002,
                    "unknown indicator: ''; pick one of default|emoji|ascii|minimal",
                ));
            }
            write_config_value(
                &home,
                "display.tui_status_indicator",
                &Value::String(raw.clone()),
            );
            json!({"key": "indicator", "value": raw})
        }
        "voice.voice_chat_mode" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            let normalized = match raw.as_str() {
                "auto" | "" => "auto",
                "chained" => "chained",
                "gpt-live" | "gptlive" | "live" | "openai" => "gpt-live",
                "grok-live" | "grok" | "groklive" | "grok-voice" | "xai" => "grok-live",
                "gemini-live" | "geminilive" | "gemini" => "gemini-live",
                "elevenlabs-live" | "elevenlabs" | "elevenlabslive" | "eleven-live" | "11labs" => {
                    "elevenlabs-live"
                }
                _ => {
                    return Err(dom_err(
                        id,
                        4002,
                        format!("unknown voice chat mode: {raw_text}"),
                    ))
                }
            };
            let mode = normalized.to_owned();
            write_config_value(&home, "voice.voice_chat_mode", &Value::String(mode.clone()));
            json!({"key": "voice.voice_chat_mode", "value": mode})
        }
        "density" | "battery" | "timestamps" | "statusbar" | "mouse" => {
            let raw = raw_text.trim().to_ascii_lowercase();
            let merged = load_config_json(&home);
            let cfg_key = match key.as_str() {
                "density" => "display.tui_compact",
                "battery" => "display.battery",
                "timestamps" => "display.timestamps",
                "statusbar" => "display.tui_statusbar",
                _ => "display.mouse_tracking",
            };
            let current = json_get(&merged, cfg_key).cloned().unwrap_or(Value::Null);
            let value = match key.as_str() {
                "statusbar" => match raw.as_str() {
                    "" | "toggle" => {
                        let current = current.as_str().unwrap_or("top");
                        if current == "off" {
                            "top".to_owned()
                        } else {
                            "off".to_owned()
                        }
                    }
                    "off" | "top" | "bottom" => raw.clone(),
                    "on" => "top".to_owned(),
                    _ => {
                        return Err(dom_err(
                            id,
                            4002,
                            format!("unknown statusbar value: {raw_text}"),
                        ))
                    }
                },
                "mouse" => match raw.as_str() {
                    "" | "toggle" => {
                        let current = current.as_str().unwrap_or("off");
                        if current == "off" {
                            "all".to_owned()
                        } else {
                            "off".to_owned()
                        }
                    }
                    "off" | "click" | "all" | "scroll" | "on" | "true" => {
                        if raw == "on" || raw == "true" {
                            "all".to_owned()
                        } else {
                            raw.clone()
                        }
                    }
                    _ => {
                        return Err(dom_err(
                            id,
                            4002,
                            format!("unknown mouse value: {raw_text}"),
                        ))
                    }
                },
                _ => match raw.as_str() {
                    "" | "toggle" => {
                        let current = current.as_bool().unwrap_or(false);
                        if current {
                            "off".to_owned()
                        } else {
                            "on".to_owned()
                        }
                    }
                    "on" | "true" | "yes" => "on".to_owned(),
                    "off" | "false" | "no" => "off".to_owned(),
                    _ => {
                        return Err(dom_err(
                            id,
                            4002,
                            format!("unknown {key} value: {raw_text}"),
                        ))
                    }
                },
            };
            match key.as_str() {
                "statusbar" => write_config_value(&home, cfg_key, &Value::String(value.clone())),
                "mouse" => write_config_value(&home, cfg_key, &Value::String(value.clone())),
                _ => write_config_value(&home, cfg_key, &Value::Bool(value == "on")),
            }
            json!({"key": key, "value": value})
        }
        "cwd" | "terminal.cwd" | "workdir" => {
            let raw = raw_text.trim();
            if raw.is_empty() {
                return Err(dom_err(id, 4002, "cwd required"));
            }
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                std::env::var("HOME")
                    .map(|home| format!("{home}/{rest}"))
                    .unwrap_or_else(|_| raw.to_owned())
            } else {
                raw.to_owned()
            };
            let path =
                std::fs::canonicalize(&expanded).unwrap_or_else(|_| PathBuf::from(&expanded));
            if !path.is_dir() {
                return Err(dom_err(
                    id,
                    4002,
                    format!("working directory does not exist: {raw}"),
                ));
            }
            let cwd = path.to_string_lossy().into_owned();
            write_config_value(&home, "terminal.cwd", &Value::String(cwd.clone()));
            json!({
                "key": "terminal.cwd",
                "value": cwd,
                "cwd": cwd,
                "branch": git_branch(&path)
            })
        }
        "prompt" => {
            if raw_text == "clear" {
                unset_config_value(&home, "custom_prompt");
                json!({"key": "prompt", "value": ""})
            } else {
                write_config_value(&home, "custom_prompt", &Value::String(raw_text.clone()));
                json!({"key": "prompt", "value": raw_text})
            }
        }
        "personality" => {
            let name = if raw_text.trim().is_empty() {
                "none".to_owned()
            } else {
                raw_text.trim().to_owned()
            };
            write_config_value(&home, "agent.personality", &Value::String(name.clone()));
            json!({"key": "personality", "value": name})
        }
        "skin" => {
            write_config_value(&home, "display.skin", &Value::String(raw_text.clone()));
            json!({"key": "skin", "value": raw_text})
        }
        "daybreak" => {
            let Some(on) = bool_word(params.get("value")) else {
                return Err(dom_err(id, 4002, "daybreak takes true or false"));
            };
            write_config_value(&home, "agent.daybreak", &Value::Bool(on));
            json!({"key": "daybreak", "value": on})
        }
        "display.message_reactions" | "display.in_app_tips" | "display.in_app_tours" => {
            let Some(on) = bool_word(params.get("value")) else {
                return Err(dom_err(id, 4002, format!("{key} takes true or false")));
            };
            write_config_value(&home, key.as_str(), &Value::Bool(on));
            json!({"key": key, "value": on})
        }
        _ => {
            return Err(dom_err(id, 4002, format!("unknown config key: {key}")));
        }
    };
    Ok(result)
}

fn write_config_value(home: &ProfileHome, key: &str, value: &Value) {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    let _ = config::set(home, key, &raw);
}

fn unset_config_value(home: &ProfileHome, key: &str) {
    let _ = config::unset(home, key);
}

fn git_branch(cwd: &Path) -> String {
    if !cwd.is_dir() {
        return String::new();
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// approvals + clarifications (ControlPlane)
// ---------------------------------------------------------------------------

fn open_views_for(guard: &mut GatewayState, session_id: &str) -> Vec<controls::ControlView> {
    let Some(handle) = guard.control_bindings.get(session_id).cloned() else {
        return Vec::new();
    };
    guard
        .controls
        .list_open(&handle, unix_millis_now())
        .unwrap_or_default()
}

fn approval_pending(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    if session_id.is_empty() {
        return Ok(json!({"approvals": []}));
    }
    let mut guard = lock_state(state, id)?;
    let views = open_views_for(&mut guard, &session_id);
    let approvals: Vec<Value> = views
        .into_iter()
        .filter_map(|view| match &view.prompt {
            controls::Prompt::Approval(prompt) => Some(approval_view(&view, prompt)),
            _ => None,
        })
        .collect();
    Ok(json!({"approvals": approvals}))
}

fn approval_view(view: &controls::ControlView, prompt: &controls::ApprovalPrompt) -> Value {
    let mut choices = vec![json!("once"), json!("deny")];
    if prompt.allow_session {
        choices.push(json!("session"));
    }
    if prompt.allow_always {
        choices.push(json!("always"));
    }
    json!({
        "request_id": view.id,
        "command": prompt.command,
        "description": prompt.description,
        "path": prompt.path,
        "host": prompt.host,
        "label": prompt.label,
        "risk": prompt.risk,
        "tool_name": prompt.tool,
        "allow_permanent": prompt.allow_always,
        "allow_session": prompt.allow_session,
        "smart_denied": false,
        "choices": choices,
    })
}

fn approval_received(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let request_id = str_field(params, "request_id");
    if request_id.trim().is_empty() {
        return Err(dom_err(id, 4006, "request_id required"));
    }
    let session_id = str_field(params, "session_id");
    let mut guard = lock_state(state, id)?;
    let present = if session_id.is_empty() {
        false
    } else {
        open_views_for(&mut guard, &session_id)
            .iter()
            .any(|view| view.id == request_id)
    };
    Ok(json!({"acknowledged": present}))
}

fn approval_respond(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    if session_id.is_empty() {
        return Ok(json!({"resolved": 0}));
    }
    let request_id = str_field(params, "request_id");
    let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|reason| !reason.trim().is_empty());
    let choice_raw = {
        let raw = str_field(params, "choice").to_ascii_lowercase();
        if raw.is_empty() {
            "once".to_owned()
        } else {
            raw
        }
    };
    let choice = match choice_raw.as_str() {
        "once" | "allow" | "approve" | "yes" | "allow_once" => controls::ApprovalChoice::Once,
        "session" | "allow_session" => controls::ApprovalChoice::Session,
        "always" | "permanent" | "allow_always" => controls::ApprovalChoice::Always,
        "deny" | "reject" | "no" | "block" => controls::ApprovalChoice::Deny,
        _ => {
            return Err(dom_err(
                id,
                4002,
                format!("unknown approval choice: {choice_raw}"),
            ))
        }
    };
    let mut guard = lock_state(state, id)?;
    let Some(handle) = guard.control_bindings.get(&session_id).cloned() else {
        return Ok(json!({"resolved": 0}));
    };
    let views = guard
        .controls
        .list_open(&handle, unix_millis_now())
        .unwrap_or_default();
    let targets: Vec<String> = if !request_id.is_empty() {
        vec![request_id.clone()]
    } else if all {
        views
            .iter()
            .filter(|view| matches!(view.prompt, controls::Prompt::Approval(_)))
            .map(|view| view.id.clone())
            .collect()
    } else {
        views
            .iter()
            .find(|view| matches!(view.prompt, controls::Prompt::Approval(_)))
            .map(|view| vec![view.id.clone()])
            .unwrap_or_default()
    };
    let now = unix_millis_now();
    let mut resolved = 0u64;
    for target in targets {
        let answer = controls::ApprovalAnswer {
            choice: choice.clone(),
            reason: reason.clone(),
        };
        if guard
            .controls
            .answer_approval(&handle, &target, answer, now)
            .is_ok()
        {
            resolved += 1;
            guard.settle_interactive_turn(&session_id, &target, now);
        }
    }
    Ok(json!({"resolved": resolved}))
}

fn clarify_lock(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let request_id = str_field(params, "request_id");
    let question_id = str_field(params, "question_id");
    if request_id.trim().is_empty() || question_id.trim().is_empty() {
        return Err(dom_err(id, 4002, "request_id and question_id required"));
    }
    let session_id = str_field(params, "session_id");
    let mut guard = lock_state(state, id)?;
    let mut remaining: Option<Vec<String>> = None;
    let mut found = false;
    if !session_id.is_empty() {
        let views = open_views_for(&mut guard, &session_id);
        for view in views {
            if view.id != request_id {
                continue;
            }
            if let controls::Prompt::Clarify(prompt) = &view.prompt {
                found = true;
                remaining = Some(
                    prompt
                        .questions
                        .iter()
                        .map(|question| question.qid.clone())
                        .filter(|qid| qid != &question_id)
                        .collect(),
                );
            }
        }
    }
    if found {
        let mut result = json!({"status": "ok"});
        if let Some(remaining) = remaining {
            result["remaining"] = json!(remaining);
        }
        Ok(result)
    } else {
        Ok(json!({"status": "expired"}))
    }
}

fn clarify_respond(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let prompt_id = str_field(params, "prompt_id");
    let answer = text_value(params, "answer");
    if session_id.is_empty() || prompt_id.is_empty() {
        return Ok(json!({"status": "already_resolved", "prompt_id": prompt_id}));
    }
    let mut guard = lock_state(state, id)?;
    let Some(handle) = guard.control_bindings.get(&session_id).cloned() else {
        return Ok(json!({"status": "already_resolved", "prompt_id": prompt_id}));
    };
    let views = guard
        .controls
        .list_open(&handle, unix_millis_now())
        .unwrap_or_default();
    let Some(view) = views.into_iter().find(|view| view.id == prompt_id) else {
        return Ok(json!({"status": "already_resolved", "prompt_id": prompt_id}));
    };
    let controls::Prompt::Clarify(prompt) = &view.prompt else {
        return Ok(json!({"status": "already_resolved", "prompt_id": prompt_id}));
    };
    let mut answers: BTreeMap<String, Option<String>> = BTreeMap::new();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&answer) {
        for question in &prompt.questions {
            if let Some(value) = map.get(&question.qid) {
                answers.insert(
                    question.qid.clone(),
                    match value {
                        Value::Null => None,
                        Value::String(text) => Some(text.clone()),
                        other => Some(other.to_string()),
                    },
                );
            } else {
                answers.insert(question.qid.clone(), None);
            }
        }
    } else {
        for (index, question) in prompt.questions.iter().enumerate() {
            let value = if index == 0 {
                Some(answer.clone())
            } else {
                None
            };
            answers.insert(question.qid.clone(), value);
        }
    }
    let now = unix_millis_now();
    let status = match guard
        .controls
        .answer_clarify(&handle, &prompt_id, answers, now)
    {
        Ok(_) => {
            guard.settle_interactive_turn(&session_id, &prompt_id, now);
            "resolved"
        }
        Err(_) => "already_resolved",
    };
    Ok(json!({"status": status, "prompt_id": prompt_id}))
}

// ---------------------------------------------------------------------------
// attachments
// ---------------------------------------------------------------------------

const MAX_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;

fn data_url_bytes(data_url: &str) -> Option<Vec<u8>> {
    let (_, payload) = data_url.split_once(',')?;
    decode_attachment_bytes(payload)
}

fn decode_attachment_bytes(raw: &str) -> Option<Vec<u8>> {
    let raw = raw.trim();
    let payload = raw
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(',').map(|(_, payload)| payload))
        .unwrap_or(raw);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload.trim()))
        .ok()?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return None;
    }
    Some(bytes)
}

fn bytes_attachment_payload(params: &Map<String, Value>) -> Option<Vec<u8>> {
    let raw = opt_str(params, "content_base64")
        .or_else(|| opt_str(params, "data"))
        .or_else(|| opt_str(params, "data_url"))?;
    decode_attachment_bytes(raw)
}

fn bytes_attachment_name(
    params: &Map<String, Value>,
    fallback_prefix: &str,
    fallback_ext: &str,
) -> String {
    if let Some(filename) = opt_str(params, "filename")
        .or_else(|| opt_str(params, "name"))
        .filter(|value| !value.trim().is_empty())
    {
        return Path::new(filename)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(filename)
            .to_owned();
    }
    let ext = opt_str(params, "ext")
        .map(|value| value.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback_ext.to_owned());
    format!("{fallback_prefix}.{ext}")
}

fn safe_attachment_name(name: &str, fallback: &str) -> String {
    let trimmed = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(fallback);
    let cleaned: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

fn write_attachment(
    home: &ProfileHome,
    session_id: &str,
    kind_dir: &str,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, JsonRpcResponse> {
    let directory = home
        .home
        .join("attachments")
        .join(sanitize_path_segment(session_id))
        .join(kind_dir);
    std::fs::create_dir_all(&directory).map_err(|error| {
        dom_err(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            format!("cannot create attachment directory: {error}"),
        )
    })?;
    let path = directory.join(safe_attachment_name(name, "upload.bin"));
    std::fs::write(&path, bytes).map_err(|error| {
        dom_err(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            format!("cannot write attachment: {error}"),
        )
    })?;
    Ok(path)
}

fn sanitize_path_segment(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn file_attach(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let session_id = str_field(params, "session_id");
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    if !session_id.is_empty() && !guard.sessions.contains_key(&session_id) {
        return Ok(json!({
            "attached": false,
            "name": str_field(params, "name"),
            "path": str_field(params, "path"),
            "ref_path": "",
            "ref_text": "",
            "uploaded": false,
        }));
    }
    let mut uploaded = false;
    let source_path = opt_str(params, "path").map(str::to_owned);
    let data_url = opt_str(params, "data_url").map(str::to_owned);
    let name = opt_str(params, "name")
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            source_path.as_deref().map(|path| {
                Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("file")
                    .to_owned()
            })
        })
        .unwrap_or_else(|| "file".to_owned());
    let resolved_path = if let Some(path) = source_path.filter(|path| !path.trim().is_empty()) {
        let path = if path.starts_with("~/") {
            std::env::var("HOME")
                .map(|home| format!("{home}/{}", &path[2..]))
                .unwrap_or(path)
        } else {
            path
        };
        let path_buf = PathBuf::from(path);
        if !path_buf.exists() {
            return Ok(json!({
                "attached": false,
                "name": name,
                "path": path_buf.to_string_lossy(),
                "ref_path": "",
                "ref_text": "",
                "uploaded": false,
            }));
        }
        path_buf
    } else if let Some(data_url) = data_url {
        let Some(bytes) = data_url_bytes(&data_url) else {
            return Ok(json!({
                "attached": false,
                "name": name,
                "path": "",
                "ref_path": "",
                "ref_text": "",
                "uploaded": false,
            }));
        };
        uploaded = true;
        write_attachment(&home, &session_id, "files", &name, &bytes)?
    } else {
        return Ok(json!({
            "attached": false,
            "name": name,
            "path": "",
            "ref_path": "",
            "ref_text": "",
            "uploaded": false,
        }));
    };
    let text = resolved_path.to_string_lossy().into_owned();
    Ok(json!({
        "attached": true,
        "name": name,
        "path": text,
        "ref_path": text,
        "ref_text": format!("@{text}"),
        "uploaded": uploaded,
    }))
}

fn attach_image_path(guard: &mut GatewayState, session_id: &str, path: PathBuf) -> Value {
    let text = path.to_string_lossy().into_owned();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image.png")
        .to_owned();
    if let Some(session) = guard.sessions.get_mut(session_id) {
        if !session
            .attached_images
            .iter()
            .any(|existing| existing == &text)
        {
            session.attached_images.push(text.clone());
        }
    }
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    json!({
        "attached": true,
        "kind": "image",
        "path": text,
        "mime": mime_for_path(&path),
        "name": name,
        "bytes": bytes,
        "count": guard
            .sessions
            .get(session_id)
            .map(|session| session.attached_images.len())
            .unwrap_or(0),
    })
}

fn image_attach(
    state: &Arc<Mutex<GatewayState>>,
    params: &Map<String, Value>,
    from_bytes: bool,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let mut guard = lock_state(state, &JsonRpcId::Null)?;
    if session_id.is_empty() || !guard.sessions.contains_key(&session_id) {
        return Ok(json!({"attached": false}));
    }
    let home = profile_home_from_config(&guard.config);
    let name = if from_bytes
        || params.get("data_url").is_some()
        || params.get("content_base64").is_some()
        || params.get("data").is_some()
    {
        bytes_attachment_name(params, "image", "png")
    } else {
        opt_str(params, "name")
            .map(str::to_owned)
            .unwrap_or_else(|| "image.png".to_owned())
    };
    let path = if from_bytes
        || params.get("data_url").is_some()
        || params.get("content_base64").is_some()
        || params.get("data").is_some()
    {
        let Some(bytes) = bytes_attachment_payload(params) else {
            return Ok(json!({"attached": false}));
        };
        write_attachment(&home, &session_id, "images", &name, &bytes)?
    } else {
        let raw = str_field(params, "path");
        if raw.trim().is_empty() {
            return Ok(json!({"attached": false}));
        }
        let path = PathBuf::from(raw);
        if !path.exists() {
            return Ok(json!({"attached": false}));
        }
        path
    };
    Ok(attach_image_path(&mut guard, &session_id, path))
}

fn image_detach(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let session_id = str_field(params, "session_id");
    let mut filter = params
        .get("paths")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(path) = opt_str(params, "path").filter(|value| !value.is_empty()) {
        filter.push(path.to_owned());
    }
    let filter = (!filter.is_empty()).then_some(filter);
    let mut guard = lock_state(state, &JsonRpcId::Null)?;
    let mut count = 0usize;
    if let Some(session) = guard.sessions.get_mut(&session_id) {
        let before = session.attached_images.len();
        if let Some(filter) = filter {
            session
                .attached_images
                .retain(|path| !filter.iter().any(|target| target == path));
        } else {
            session.attached_images.clear();
        }
        count += before.saturating_sub(session.attached_images.len());
    }
    Ok(json!({"detached": count > 0, "count": count}))
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn media_kind(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" | "wav" | "ogg" | "oga" | "m4a" | "flac" | "aac" => "audio",
        "mp4" | "webm" | "mov" | "mkv" | "avi" => "video",
        _ => "file",
    }
}

fn media_attach(
    state: &Arc<Mutex<GatewayState>>,
    params: &Map<String, Value>,
    from_bytes: bool,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let mut guard = lock_state(state, &JsonRpcId::Null)?;
    if session_id.is_empty() || !guard.sessions.contains_key(&session_id) {
        return Ok(json!({"attached": false}));
    }
    let home = profile_home_from_config(&guard.config);
    let is_bytes = from_bytes
        || params.get("data_url").is_some()
        || params.get("content_base64").is_some()
        || params.get("data").is_some();
    let name = if is_bytes {
        bytes_attachment_name(params, "media", "bin")
    } else {
        opt_str(params, "name")
            .map(str::to_owned)
            .unwrap_or_else(|| "media.bin".to_owned())
    };
    let path = if is_bytes {
        let Some(bytes) = bytes_attachment_payload(params) else {
            return Ok(json!({"attached": false}));
        };
        write_attachment(&home, &session_id, "media", &name, &bytes)?
    } else {
        let raw = str_field(params, "path");
        if raw.trim().is_empty() {
            return Ok(json!({"attached": false}));
        }
        let path = PathBuf::from(raw);
        if !path.exists() {
            return Ok(json!({"attached": false}));
        }
        path
    };
    let text = path.to_string_lossy().into_owned();
    let kind = media_kind(&path);
    let mime = mime_for_path(&path).to_owned();
    let display_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(&name)
        .to_owned();
    if let Some(session) = guard.sessions.get_mut(&session_id) {
        if !session
            .attached_media
            .iter()
            .any(|existing| existing == &text)
        {
            session.attached_media.push(text.clone());
        }
    }
    let count = guard
        .sessions
        .get(&session_id)
        .map(|session| session.attached_media.len())
        .unwrap_or(0);
    Ok(json!({
        "attached": true,
        "kind": kind,
        "path": text,
        "mime": mime,
        "name": display_name,
        "count": count,
    }))
}

// ---------------------------------------------------------------------------
// simple local/shape-only methods
// ---------------------------------------------------------------------------

fn cli_exec() -> GapResult {
    Ok(json!({
        "blocked": true,
        "code": -1,
        "output": "",
        "hint": "cli.exec is disabled in the Rust gateway; run the command in a local terminal",
    }))
}

fn bot_delivery_list(params: &Map<String, Value>) -> GapResult {
    Ok(json!({
        "sender": str_field(params, "sender"),
        "deliveries": []
    }))
}

fn browser_manage(params: &Map<String, Value>) -> GapResult {
    let action = str_field(params, "action").to_ascii_lowercase();
    if matches!(action.as_str(), "connect" | "start" | "launch") {
        Ok(json!({
            "connected": false,
            "messages": ["browser control is not available in this build"]
        }))
    } else {
        Ok(json!({
            "connected": false,
            "url": str_field(params, "url")
        }))
    }
}

fn command_dispatch(params: &Map<String, Value>) -> GapResult {
    let name = str_field(params, "name");
    let _ = params;
    Ok(json!({
        "type": "exec",
        "output": if name.is_empty() {
            String::new()
        } else {
            format!("Unknown command: /{name}")
        },
        "status": "unknown",
    }))
}

fn commands_catalog() -> GapResult {
    Ok(json!({
        "canon": {},
        "categories": [],
        "commands": {},
        "pairs": [],
        "skill_count": 0,
        "skills": {},
        "sub": {},
    }))
}

fn complete_path(params: &Map<String, Value>) -> GapResult {
    let raw = str_field(params, "word");
    let cwd = opt_str(params, "cwd")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|_| PathBuf::from(&raw))
    } else if Path::new(&raw).is_absolute() {
        PathBuf::from(&raw)
    } else {
        cwd.join(&raw)
    };
    let (directory, prefix) = if raw.ends_with('/') {
        (expanded, String::new())
    } else {
        let parent = expanded
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.clone());
        let prefix = expanded
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        (parent, prefix)
    };
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&directory) {
        let mut names: Vec<(String, bool)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) {
                    return None;
                }
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                Some((name, is_dir))
            })
            .collect();
        names.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, is_dir) in names.into_iter().take(100) {
            let mut text = if raw.contains('/') {
                let base = raw.rsplit_once('/').map(|(base, _)| base).unwrap_or("");
                if base.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{base}/{name}")
                }
            } else {
                name.clone()
            };
            if is_dir {
                text.push('/');
            }
            items.push(json!({
                "text": text,
                "display": if is_dir { format!("{name}/") } else { name.clone() },
                "kind": if is_dir { "directory" } else { "file" },
                "meta": if is_dir { "dir" } else { "" },
            }));
        }
    }
    Ok(json!({"items": items}))
}

fn subagent_rows(state: &Arc<Mutex<GatewayState>>) -> Vec<Value> {
    let Ok(guard) = state.lock() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for session in guard.sessions.values() {
        if session.source.eq_ignore_ascii_case("subagent") {
            rows.push(json!({
                "subagent_id": session.id,
                "parent_id": Value::Null,
                "depth": 0,
                "goal": session.title,
                "delegation_id": Value::Null,
                "model": session.model,
                "started_at": session.started_at,
                "status": if session.active_turn.is_some() { "running" } else { "completed" },
                "tool_count": 0,
                "last_tool": Value::Null,
                "accepting_steer": false,
                "child_session_id": session.id,
                "session_id": session.id,
            }));
        }
    }
    rows
}

fn handoff_request(params: &Map<String, Value>) -> GapResult {
    Ok(json!({
        "queued": false,
        "session_key": str_field(params, "session_id"),
        "platform": str_field(params, "platform"),
        "home_name": "",
    }))
}

fn handoff_state(params: &Map<String, Value>) -> GapResult {
    Ok(json!({
        "state": "idle",
        "platform": str_field(params, "platform"),
        "error": Value::Null,
    }))
}

fn handoff_fail(params: &Map<String, Value>) -> GapResult {
    Ok(json!({
        "failed": false,
        "state": {
            "state": "idle",
            "platform": str_field(params, "platform"),
            "error": Value::Null,
        },
    }))
}

fn connection_respond(params: &Map<String, Value>) -> GapResult {
    let _ = params;
    Ok(json!({"status": "ok", "settled": false}))
}

fn connectors_op(params: &Map<String, Value>, mode: &str) -> GapResult {
    let op_id = {
        let op_id = str_field(params, "op_id");
        if op_id.is_empty() {
            format!("op-{}-{}", mode, unix_millis_now())
        } else {
            op_id
        }
    };
    Ok(json!({
        "op_id": op_id,
        "seq": 0,
        "deadline_at": unix_secs_now(),
        "settled": false,
        "targets": [],
    }))
}

fn wake_status() -> GapResult {
    Ok(json!({
        "listening": false,
        "owned_by_caller": false,
        "phrase": "",
        "provider": "",
        "configured_surface": "",
        "input_device": Value::Null,
        "available": false,
        "hint": "voice wake is not available in this build",
        "enabled": false,
        "audio_silent": true,
        "capture": "off",
        "local_input_available": false,
        "sample_rate": 16000,
        "frame_length": 512,
    }))
}

fn wake_feed(params: &Map<String, Value>) -> GapResult {
    let encoded = {
        let primary = str_field(params, "pcm_b64");
        if primary.trim().is_empty() {
            str_field(params, "pcm")
        } else {
            primary
        }
    };
    if encoded.trim().is_empty() || encoded.trim() == "==" {
        return Ok(json!({"fed": false, "reason": "empty"}));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(encoded.trim()));
    match decoded {
        Ok(bytes) if bytes.len() > 64_000 => Err(dom_err(
            JsonRpcId::Null,
            4001,
            "wake audio frame exceeds 64000 bytes",
        )),
        Ok(_) => Ok(json!({"fed": false, "reason": "unavailable"})),
        Err(_) => Err(dom_err(JsonRpcId::Null, 4002, "invalid base64 audio")),
    }
}

fn plugins_catalog_lookup(params: &Map<String, Value>) -> GapResult {
    let name = str_field(params, "name");
    let valid = !name.trim().is_empty() && {
        let mut chars = name.chars();
        matches!(chars.next(), Some(ch) if ch.is_ascii_alphanumeric())
            && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    };
    if !valid {
        return Ok(json!({"status": "invalid_name"}));
    }
    Ok(json!({"status": "unknown"}))
}

fn plugins_manage(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let home = {
        let guard = lock_state(state, &JsonRpcId::Null)?;
        profile_home_from_config(&guard.config)
    };
    let merged = load_config_json(&home);
    let enabled = json_get(&merged, "plugins")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let plugins: Vec<Value> = match enabled {
        Value::Object(map) => map
            .into_iter()
            .map(|(name, value)| json!({"name": name, "enabled": value.as_bool().unwrap_or(true)}))
            .collect(),
        _ => Vec::new(),
    };
    let _ = params;
    Ok(json!({
        "ok": true,
        "plugins": plugins,
        "user_count": 0,
        "bundled_count": 0,
    }))
}

fn preview_restart(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let task_id = {
        let task_id = str_field(params, "task_id");
        if task_id.is_empty() {
            let mut guard = lock_state(state, &JsonRpcId::Null)?;
            guard.compat.next_id = guard.compat.next_id.wrapping_add(1);
            format!("preview-{}", guard.compat.next_id)
        } else {
            task_id
        }
    };
    Ok(json!({"task_id": task_id}))
}

// ---------------------------------------------------------------------------
// vault (in-memory compat store; never writes secrets to disk)
// ---------------------------------------------------------------------------

fn next_compat_id(guard: &mut GatewayState, prefix: &str) -> String {
    guard.compat.next_id = guard.compat.next_id.wrapping_add(1);
    format!("{prefix}-{}", guard.compat.next_id)
}

fn vault_add(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let Some(secret) = params.get("secret") else {
        return Err(dom_err(id, 4002, "secret required"));
    };
    if !secret.is_object() || secret.as_object().is_some_and(Map::is_empty) {
        return Err(dom_err(id, 4002, "secret must be a non-empty object"));
    }
    let mut guard = lock_state(state, id)?;
    let entry_id = next_compat_id(&mut guard, "vault");
    let mut entry = secret.clone();
    if let Some(name) = opt_str(params, "name") {
        entry["name"] = json!(name);
    }
    guard.compat.vault_entries.insert(entry_id.clone(), entry);
    Ok(json!({"id": entry_id}))
}

fn vault_update(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let entry_id = str_field(params, "id");
    if entry_id.is_empty() {
        return Err(dom_err(id, 4002, "id required"));
    }
    let Some(secret) = params.get("secret").filter(|value| value.is_object()) else {
        return Err(dom_err(id, 4002, "secret must be an object"));
    };
    let mut guard = lock_state(state, id)?;
    guard
        .compat
        .vault_entries
        .insert(entry_id.clone(), secret.clone());
    Ok(json!({"id": entry_id}))
}

fn vault_remove(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let entry_id = str_field(params, "id");
    let mut guard = lock_state(state, &JsonRpcId::Null)?;
    let removed = if entry_id.is_empty() {
        false
    } else {
        guard.compat.vault_entries.remove(&entry_id).is_some()
    };
    Ok(json!({"removed": removed}))
}

fn vault_source_set(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let name = str_field(params, "name");
    let enabled = bool_word(params.get("enabled")).unwrap_or(false);
    let mut guard = lock_state(state, &JsonRpcId::Null)?;
    guard.compat.vault_sources.insert(name.clone(), enabled);
    Ok(json!({"name": name, "enabled": enabled}))
}

fn vault_unlock(params: &Map<String, Value>) -> GapResult {
    let name = opt_str(params, "name").unwrap_or("default").to_owned();
    Ok(json!({"name": name, "unlocked": true}))
}

// ---------------------------------------------------------------------------
// model options
// ---------------------------------------------------------------------------

fn model_options(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let merged = load_config_json(&home);
    let session_model = opt_str(params, "session_id")
        .and_then(|session_id| guard.sessions.get(session_id))
        .and_then(|session| session.model.clone())
        .filter(|value| !value.is_empty());
    let current_model = session_model.unwrap_or_else(|| {
        json_get(&merged, "model.default")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    let current_provider = json_get(&merged, "model.provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let providers = providers_for_options(&merged, &current_provider, &current_model);
    let model = opt_str(params, "model")
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .unwrap_or(current_model);
    let provider = opt_str(params, "provider")
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            model
                .split_once('/')
                .map(|(provider, _)| provider.to_owned())
        })
        .unwrap_or(current_provider);
    Ok(json!({
        "providers": providers,
        "model": model,
        "provider": provider,
    }))
}

// ---------------------------------------------------------------------------
// projects (same profile-local projects.db schema as desktop_project tool)
// ---------------------------------------------------------------------------

const PROJECTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
    description TEXT, icon TEXT, color TEXT, board_slug TEXT,
    primary_path TEXT, created_at INTEGER NOT NULL, archived INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS project_folders (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path TEXT NOT NULL, label TEXT, is_primary INTEGER NOT NULL DEFAULT 0,
    added_at INTEGER NOT NULL, PRIMARY KEY (project_id, path)
);
CREATE TABLE IF NOT EXISTS project_meta (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS discovered_repos (
    root TEXT PRIMARY KEY, label TEXT, last_seen INTEGER NOT NULL
);
";

fn open_projects_db(home: &ProfileHome) -> Result<Connection, JsonRpcResponse> {
    let _ = home.ensure();
    let connection = Connection::open(home.home.join("projects.db")).map_err(|error| {
        dom_err(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            format!("cannot open projects store: {error}"),
        )
    })?;
    connection.execute_batch(PROJECTS_SCHEMA).map_err(|error| {
        dom_err(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            format!("projects schema: {error}"),
        )
    })?;
    Ok(connection)
}

fn projects_rows(connection: &Connection) -> Result<Vec<Map<String, Value>>, JsonRpcResponse> {
    let mut statement = connection
        .prepare(
            "SELECT id, slug, name, description, icon, color, board_slug, primary_path,
                    created_at, archived FROM projects WHERE archived = 0 ORDER BY created_at, id",
        )
        .map_err(|error| dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string()))?;
    let rows = statement
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let slug: String = row.get(1)?;
            let name: String = row.get(2)?;
            let description: Option<String> = row.get(3)?;
            let icon: Option<String> = row.get(4)?;
            let color: Option<String> = row.get(5)?;
            let board_slug: Option<String> = row.get(6)?;
            let primary_path: Option<String> = row.get(7)?;
            let created_at: i64 = row.get(8)?;
            let archived: bool = row.get::<_, i64>(9)? != 0;
            let mut map = Map::new();
            map.insert("id".to_owned(), json!(id));
            map.insert("slug".to_owned(), json!(slug));
            map.insert("name".to_owned(), json!(name));
            map.insert("created_at".to_owned(), json!(created_at));
            map.insert("archived".to_owned(), json!(archived));
            if let Some(value) = description {
                map.insert("description".to_owned(), json!(value));
            }
            if let Some(value) = icon {
                map.insert("icon".to_owned(), json!(value));
            }
            if let Some(value) = color {
                map.insert("color".to_owned(), json!(value));
            }
            if let Some(value) = board_slug {
                map.insert("board_slug".to_owned(), json!(value));
            }
            if let Some(value) = primary_path {
                map.insert("primary_path".to_owned(), json!(value));
            }
            Ok(map)
        })
        .map_err(|error| dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string()))?;
    let mut result = Vec::new();
    for row in rows {
        let mut map =
            row.map_err(|error| dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string()))?;
        let project_id = map
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut folders = Vec::new();
        if let Ok(mut folder_stmt) = connection.prepare(
            "SELECT path, label, is_primary, added_at FROM project_folders
             WHERE project_id = ?1 ORDER BY is_primary DESC, added_at, path",
        ) {
            if let Ok(folder_rows) = folder_stmt.query_map(sql_params![&project_id], |row| {
                Ok(json!({
                    "path": row.get::<_, String>(0)?,
                    "label": row.get::<_, Option<String>>(1)?,
                    "is_primary": row.get::<_, i64>(2)? != 0,
                    "added_at": row.get::<_, i64>(3)?,
                }))
            }) {
                for folder in folder_rows.flatten() {
                    folders.push(folder);
                }
            }
        }
        if map.get("primary_path").is_none() {
            if let Some(path) = folders
                .iter()
                .find(|folder| folder.get("is_primary").and_then(Value::as_bool) == Some(true))
                .or_else(|| folders.first())
                .and_then(|folder| folder.get("path").cloned())
            {
                map.insert("primary_path".to_owned(), path);
            }
        }
        map.insert("folders".to_owned(), Value::Array(folders));
        result.push(map);
    }
    Ok(result)
}

fn project_by_id_or_slug(
    connection: &Connection,
    key: &str,
) -> Result<Option<Map<String, Value>>, JsonRpcResponse> {
    let mut rows = projects_rows(connection)?;
    let found = rows.iter().position(|project| {
        project.get("id").and_then(Value::as_str) == Some(key)
            || project.get("slug").and_then(Value::as_str) == Some(key)
    });
    Ok(found.map(|index| rows.swap_remove(index)))
}

fn project_active_id(connection: &Connection) -> Option<String> {
    connection
        .query_row(
            "SELECT value FROM project_meta WHERE key = 'active_id'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
}

fn slugify_project(name: &str) -> String {
    let base: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let trimmed = base.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed
    }
}

fn create_project_row(
    connection: &Connection,
    name: &str,
    path: Option<&str>,
) -> Result<Map<String, Value>, JsonRpcResponse> {
    let name = name.trim();
    if name.is_empty() {
        return Err(dom_err(JsonRpcId::Null, 4001, "project name required"));
    }
    let base_slug = slugify_project(name);
    let mut slug = base_slug.clone();
    let mut suffix = 2;
    loop {
        let exists = connection
            .query_row(
                "SELECT 1 FROM projects WHERE slug = ?1",
                sql_params![&slug],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some();
        if !exists {
            break;
        }
        slug = format!("{base_slug}-{suffix}");
        suffix += 1;
    }
    let id = format!("proj-{}", uuid_like());
    let now = unix_secs_now();
    let path = path
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty());
    connection
        .execute(
            "INSERT INTO projects (id, slug, name, primary_path, created_at, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            sql_params![&id, &slug, name, &path, now],
        )
        .map_err(|error| dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string()))?;
    if let Some(path) = &path {
        let _ = connection.execute(
            "INSERT OR REPLACE INTO project_folders (project_id, path, label, is_primary, added_at)
             VALUES (?1, ?2, NULL, 1, ?3)",
            sql_params![&id, path, now],
        );
    }
    let _ = connection.execute(
        "INSERT INTO project_meta (key, value) VALUES ('active_id', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        sql_params![&id],
    );
    project_by_id_or_slug(connection, &id)?.ok_or_else(|| {
        dom_err(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            "project row missing after create",
        )
    })
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{now:x}-{pid:x}-{count:x}")
}

fn projects_list(state: &Arc<Mutex<GatewayState>>) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let projects = projects_rows(&connection)?;
    Ok(json!({"projects": projects}))
}

fn projects_create(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let name = str_field(params, "name");
    let path = opt_str(params, "path");
    let project = create_project_row(&connection, &name, path)?;
    Ok(json!({"project": project}))
}

fn projects_update(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let key = str_field(params, "id");
    if key.is_empty() {
        return Err(dom_err(JsonRpcId::Null, 4001, "id required"));
    }
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let Some(existing) = project_by_id_or_slug(&connection, &key)? else {
        return Err(dom_err(
            JsonRpcId::Null,
            4001,
            format!("project not found: {key}"),
        ));
    };
    let id = existing
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    for field in ["name", "description", "icon", "color", "board_slug"] {
        if let Some(value) = params.get(field) {
            let new_value = match value {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                other => Some(other.to_string()),
            };
            connection
                .execute(
                    &format!("UPDATE projects SET {field} = ?1 WHERE id = ?2"),
                    sql_params![new_value, &id],
                )
                .map_err(|error| {
                    dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string())
                })?;
        }
    }
    let project = project_by_id_or_slug(&connection, &id)?;
    Ok(json!({"project": project}))
}

fn projects_delete(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let key = ["id", "project_id", "slug"]
        .into_iter()
        .map(|field| str_field(params, field))
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    if key.is_empty() {
        return Err(dom_err(JsonRpcId::Null, 4001, "id required"));
    }
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let Some(existing) = project_by_id_or_slug(&connection, &key)? else {
        return Ok(json!({"projects": projects_rows(&connection)?}));
    };
    let id = existing.get("id").and_then(Value::as_str).unwrap_or("");
    let _ = connection.execute(
        "DELETE FROM project_folders WHERE project_id = ?1",
        sql_params![id],
    );
    let _ = connection.execute("DELETE FROM projects WHERE id = ?1", sql_params![id]);
    let _ = connection.execute(
        "UPDATE project_meta SET value = NULL WHERE key = 'active_id' AND value = ?1",
        sql_params![id],
    );
    Ok(json!({"projects": projects_rows(&connection)?}))
}

fn projects_add_folder(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let key = str_field(params, "id");
    let path = str_field(params, "path");
    if key.trim().is_empty() || path.trim().is_empty() {
        return Err(dom_err(JsonRpcId::Null, 4001, "id and path required"));
    }
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let Some(existing) = project_by_id_or_slug(&connection, &key)? else {
        return Err(dom_err(
            JsonRpcId::Null,
            4001,
            format!("project not found: {key}"),
        ));
    };
    let id = existing
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let label = opt_str(params, "label").map(str::to_owned);
    let is_primary = params
        .get("is_primary")
        .and_then(Value::as_bool)
        .unwrap_or(false) as i64;
    connection
        .execute(
            "INSERT INTO project_folders (project_id, path, label, is_primary, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(project_id, path) DO UPDATE SET
               label = excluded.label, is_primary = excluded.is_primary",
            sql_params![&id, &path, &label, is_primary, unix_secs_now()],
        )
        .map_err(|error| dom_err(JsonRpcId::Null, INTERNAL_ERROR_CODE, error.to_string()))?;
    if is_primary != 0 {
        let _ = connection.execute(
            "UPDATE project_folders SET is_primary = CASE WHEN path = ?2 THEN 1 ELSE 0 END
             WHERE project_id = ?1",
            sql_params![&id, &path],
        );
        let _ = connection.execute(
            "UPDATE projects SET primary_path = ?1 WHERE id = ?2",
            sql_params![&path, &id],
        );
    }
    Ok(json!({"project": project_by_id_or_slug(&connection, &id)?}))
}

fn projects_set_agents(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let key = str_field(params, "id");
    let agents: Vec<String> = params
        .get("agents")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let Some(mut project) = project_by_id_or_slug(&connection, &key)? else {
        return Err(dom_err(
            JsonRpcId::Null,
            4001,
            format!("project not found: {key}"),
        ));
    };
    project.insert("agents".to_owned(), json!(agents));
    Ok(json!({"project": Value::Object(project)}))
}

fn projects_tree(state: &Arc<Mutex<GatewayState>>, _params: &Map<String, Value>) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let active_id = project_active_id(&connection);
    let projects = projects_rows(&connection)?;
    let scoped: Vec<String> = projects
        .iter()
        .filter_map(|project| project.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut result = json!({
        "projects": projects,
        "scoped_session_ids": scoped,
    });
    if let Some(active_id) = active_id {
        result["active_id"] = json!(active_id);
    }
    Ok(result)
}

fn projects_project_sessions(
    state: &Arc<Mutex<GatewayState>>,
    params: &Map<String, Value>,
) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let connection = open_projects_db(&home)?;
    let key = str_field(params, "id");
    let key = if key.is_empty() {
        project_active_id(&connection).unwrap_or_default()
    } else {
        key
    };
    let project = project_by_id_or_slug(&connection, &key)?;
    let sessions: Vec<Value> = guard
        .sessions
        .values()
        .filter(|session| {
            project.as_ref().is_some_and(|project| {
                let primary = project.get("primary_path").and_then(Value::as_str);
                session
                    .cwd
                    .as_deref()
                    .zip(primary)
                    .is_some_and(|(cwd, primary)| Path::new(cwd).starts_with(primary))
            })
        })
        .map(|session| json!({"id": session.id, "session_id": session.id, "title": session.title}))
        .collect();
    let mut result = json!({"project": project});
    result["sessions"] = json!(sessions);
    Ok(result)
}

// ---------------------------------------------------------------------------
// cron.manage
// ---------------------------------------------------------------------------

fn cron_manage(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    require_capability(config, connection, id, "session:control")?;
    let action = {
        let action = str_field(params, "action").to_ascii_lowercase();
        if action.is_empty() {
            "list".to_owned()
        } else {
            action
        }
    };
    let tool_action = match action.as_str() {
        "list" => "list",
        "add" | "create" => "create",
        "remove" | "delete" => "delete",
        "pause" => "pause",
        "resume" => "resume",
        _ => return Err(dom_err(id, 4002, format!("unknown cron action: {action}"))),
    };
    let mut arguments = params.clone();
    arguments.remove("action");
    arguments.insert("action".to_owned(), json!(tool_action));
    if let Some(name) = opt_str(params, "name") {
        arguments.insert("job_id".to_owned(), json!(name));
    }
    let runtime = profile_tool_runtime(config);
    let outcome = runtime.dispatch(tools::DispatchRequest::new(
        "cronjob_manage",
        &Value::Object(arguments).to_string(),
    ));
    let parsed: Value = serde_json::from_str(&outcome.content)
        .unwrap_or_else(|_| json!({"success": false, "error": outcome.content.clone()}));
    let mut result = Map::new();
    if action == "list" || action == "create" || action == "add" {
        let jobs = parsed
            .get("jobs")
            .cloned()
            .or_else(|| parsed.get("job").map(|job| json!([job])))
            .unwrap_or_else(|| json!([parsed.clone()]));
        result.insert(
            "success".to_owned(),
            parsed.get("success").cloned().unwrap_or(json!(true)),
        );
        result.insert("jobs".to_owned(), jobs);
        result.insert(
            "count".to_owned(),
            parsed.get("count").cloned().unwrap_or(json!(0)),
        );
        result.insert("scoped".to_owned(), json!(false));
        result.insert("gateway_running".to_owned(), json!(false));
        if let Some(error) = parsed.get("error").cloned() {
            result.insert("error".to_owned(), error);
        }
    } else {
        result.insert(
            "success".to_owned(),
            parsed
                .get("success")
                .cloned()
                .unwrap_or(json!(outcome.status == tools::DispatchStatus::Ok)),
        );
        if let Some(error) = parsed.get("error").cloned() {
            result.insert("error".to_owned(), error);
        }
    }
    Ok(Value::Object(result))
}

// ---------------------------------------------------------------------------
// extra session methods
// ---------------------------------------------------------------------------

fn session_model(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let raw_model = params
        .get("model")
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    let mut guard = lock_state(state, id)?;
    let Some(session) = guard.sessions.get(&session_id) else {
        return Err(dom_err(id.clone(), 4001, "not_found"));
    };
    if raw_model.trim().is_empty() {
        return Ok(json!({
            "session_id": session_id,
            "model": session.model,
        }));
    }
    let model = raw_model.trim().to_owned();
    if let Some(session) = guard.sessions.get_mut(&session_id) {
        session.model = Some(model.clone());
        session.revision = session.revision.saturating_add(1);
    }
    let info = guard
        .sessions
        .get(&session_id)
        .map(|session| guard.session_info_result(session))
        .and_then(|info| serde_json::to_value(info).ok());
    if let Some(info) = info {
        guard.emit_session_event(&session_id, "session.info", info, None);
    }
    let revision = guard
        .sessions
        .get(&session_id)
        .map(|session| session.revision)
        .unwrap_or(0);
    Ok(json!({
        "session_id": session_id,
        "model": model,
        "revision": revision,
        "operation": "model",
        "status": "applied",
    }))
}

fn session_updated(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let guard = lock_state(state, id)?;
    let session = guard
        .sessions
        .get(&session_id)
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    Ok(json!({
        "session_id": session_id,
        "revision": session.revision,
        "updated_at": session.last_active_at,
        "title": (!session.title.is_empty()).then(|| session.title.clone()),
        "model": session.model,
        "archived": session.archived,
    }))
}

fn session_rewind(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let mut guard = lock_state(state, id)?;
    let Some(session) = guard.sessions.get_mut(&session_id) else {
        return Err(dom_err(id.clone(), 4001, "not_found"));
    };
    let target_count = params
        .get("message_count")
        .or_else(|| params.get("to_message"))
        .or_else(|| params.get("index"))
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let before = session.messages.len();
    let after = match target_count {
        Some(count) => count.min(before),
        None => before,
    };
    session.messages.truncate(after);
    session.revision = session.revision.saturating_add(1);
    let revision = session.revision;
    let removed = before.saturating_sub(after);
    Ok(json!({
        "session_id": session_id,
        "revision": revision,
        "operation": "rewind",
        "status": "applied",
        "removed": removed,
        "message_count": after,
    }))
}

struct BranchSource {
    source: String,
    cwd: Option<String>,
    title: String,
    hidden: bool,
    owner_subject: String,
    model: Option<String>,
    messages: Vec<TranscriptMessage>,
    attached_images: Vec<String>,
    attached_media: Vec<String>,
    toolsets: Vec<String>,
    client: Option<CanonicalClientIdentity>,
}

fn session_branch_stored(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let parent_id = opt_str(params, "parent_session_id")
        .or_else(|| opt_str(params, "session_id"))
        .unwrap_or("")
        .to_owned();
    let idempotency_key = opt_str(params, "idempotency_key")
        .or_else(|| opt_str(params, "request_id"))
        .unwrap_or("")
        .to_owned();
    let mut guard = lock_state(state, id)?;
    let parent = guard
        .sessions
        .get(&parent_id)
        .map(|session| BranchSource {
            source: session.source.clone(),
            cwd: session.cwd.clone(),
            title: session.title.clone(),
            hidden: session.hidden,
            owner_subject: session.owner_subject.clone(),
            model: session.model.clone(),
            messages: session.messages.clone(),
            attached_images: session.attached_images.clone(),
            attached_media: session.attached_media.clone(),
            toolsets: session.toolsets.clone(),
            client: session.client.clone(),
        })
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    let lookup = (parent_id.clone(), idempotency_key.clone());
    let session_id = if !idempotency_key.is_empty() {
        if let Some(existing) = guard.compat.branch_ids.get(&lookup).cloned() {
            if guard.sessions.contains_key(&existing) {
                existing
            } else {
                return branch_snapshot(&guard, id, &parent_id);
            }
        } else {
            create_branch_session(&mut guard, params, &parent)
        }
    } else {
        create_branch_session(&mut guard, params, &parent)
    };
    if !idempotency_key.is_empty() && !guard.compat.branch_ids.contains_key(&lookup) {
        guard.compat.branch_ids.insert(lookup, session_id.clone());
    }
    let branch = guard
        .sessions
        .get(&session_id)
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    let info = guard.session_info_result(branch);
    let info = serde_json::to_value(info).unwrap_or(Value::Null);
    let message_count = branch.messages.len();
    let stored_session_id = branch.durable_session_id.clone();
    Ok(json!({
        "session_id": session_id,
        "stored_session_id": stored_session_id,
        "message_count": message_count,
        "messages_omitted": false,
        "info": info,
    }))
}

fn branch_snapshot(guard: &GatewayState, id: &JsonRpcId, parent_id: &str) -> GapResult {
    let session = guard
        .sessions
        .get(parent_id)
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    let info = serde_json::to_value(guard.session_info_result(session)).unwrap_or(Value::Null);
    Ok(json!({
        "session_id": session.id,
        "stored_session_id": session.durable_session_id,
        "message_count": session.messages.len(),
        "messages_omitted": false,
        "info": info,
    }))
}

fn create_branch_session(
    guard: &mut GatewayState,
    params: &Map<String, Value>,
    parent: &BranchSource,
) -> String {
    let create = SessionCreateParams {
        source: opt_str(params, "source")
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| (!parent.source.is_empty()).then(|| parent.source.clone()))
            .unwrap_or_else(|| "desktop".to_owned()),
        cwd: opt_str(params, "cwd")
            .map(str::to_owned)
            .or_else(|| parent.cwd.clone()),
        cols: params.get("cols").and_then(Value::as_i64),
        title: Some(parent.title.clone()),
        model: parent.model.clone(),
        hidden: parent.hidden,
        toolsets: Some(parent.toolsets.clone()),
        client: parent.client.clone(),
        ..Default::default()
    };
    let session_id = guard.create_session(
        &create,
        &parent.owner_subject,
        &parent.toolsets,
        parent.client.clone(),
    );
    if let Some(child) = guard.sessions.get_mut(&session_id) {
        child.messages = parent.messages.clone();
        child.attached_images = parent.attached_images.clone();
        child.attached_media = parent.attached_media.clone();
        child.model = parent.model.clone();
        child.title = parent.title.clone();
    }
    session_id
}

fn session_control_read(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let guard = lock_state(state, id)?;
    let session = guard
        .sessions
        .get(&session_id)
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    Ok(json!({
        "control": {
            "goal": null,
            "loop": null,
            "heartbeat": null,
            "revision": session.revision.to_string(),
            "updated_at": session.last_active_at,
        }
    }))
}

fn session_context_breakdown(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let session_id = str_field(params, "session_id");
    let guard = lock_state(state, id)?;
    let session = guard
        .sessions
        .get(&session_id)
        .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
    let mut system = 0usize;
    let mut user = 0usize;
    let mut assistant = 0usize;
    let mut tool = 0usize;
    for message in &session.messages {
        let bytes = serde_json::to_string(message)
            .map(|text| text.len())
            .unwrap_or(0);
        let role = message_role(message);
        match role {
            "system" => system += bytes,
            "user" => user += bytes,
            "assistant" => assistant += bytes,
            _ => tool += bytes,
        }
    }
    let total = system + user + assistant + tool;
    let tokens = |bytes: usize| -> usize { bytes.div_ceil(4) };
    let estimated_total = tokens(total);
    let model = session.model.clone().unwrap_or_default();
    Ok(json!({
        "session_id": session_id,
        "categories": [
            {
                "id": "system",
                "label": "System prompt",
                "color": "#6b7280",
                "tokens": tokens(system),
                "key": "system",
                "bytes": system
            },
            {
                "id": "user",
                "label": "User messages",
                "color": "#2563eb",
                "tokens": tokens(user),
                "key": "user",
                "bytes": user
            },
            {
                "id": "assistant",
                "label": "Assistant messages",
                "color": "#10b981",
                "tokens": tokens(assistant),
                "key": "assistant",
                "bytes": assistant
            },
            {
                "id": "tool",
                "label": "Tool results",
                "color": "#f59e0b",
                "tokens": tokens(tool),
                "key": "tool",
                "bytes": tool
            },
        ],
        "context_max": 0,
        "context_percent": 0,
        "context_used": estimated_total,
        "estimated_total": estimated_total,
        "context_estimated": true,
        "context_source": "estimated",
        "model": model,
        "total_tokens": estimated_total,
        "estimates": true,
        "total_bytes": total,
        "message_count": session.messages.len(),
    }))
}

fn message_role(message: &TranscriptMessage) -> &str {
    message.role.as_str()
}
