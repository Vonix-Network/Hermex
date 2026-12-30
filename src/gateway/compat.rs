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
            | "model.disconnect"
            | "model.options"
            | "model.save_key"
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
            | "plugins.list"
            | "plugins.manage"
            | "preview.restart"
            | "provider.auth.refresh"
            | "provider.auth.status"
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
            | "session.mutate"
            | "session.rewind"
            | "session.updated"
            | "shared_metrics.desktop_connections"
            | "shared_metrics.desktop_daily"
            | "subagent.list"
            | "subagent.roster"
            | "subagent.tail"
            | "vault.add"
            | "vault.list"
            | "vault.lock"
            | "vault.preview.fill"
            | "vault.remove"
            | "vault.source.set"
            | "vault.sources"
            | "vault.unlock"
            | "vault.update"
            | "voice.record"
            | "voice.toggle"
            | "voice.tts"
            | "voice.voice_chat_mode"
            | "wake.feed"
            | "wake.pause"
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
            | "plugins.list"
            | "projects.list"
            | "projects.project_sessions"
            | "projects.tree"
            | "prompt.recheck_detached_hold"
            | "provider.auth.status"
            | "rollback.list"
            | "session.context_breakdown"
            | "session.control.read"
            | "session.updated"
            | "shared_metrics.desktop_connections"
            | "shared_metrics.desktop_daily"
            | "subagent.list"
            | "subagent.roster"
            | "subagent.tail"
            | "vault.list"
            | "vault.sources"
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
        "diagnostics.share_nous" => Ok(share_diagnostics_to_vonix(config, &params)),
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
        "model.disconnect" => model_disconnect(config, &id, &params),
        "model.options" => model_options(state, &params),
        "model.save_key" => model_save_key(config, &id, &params),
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
        "plugins.list" => plugins_list(config),
        "plugins.manage" => plugins_manage(state, &params),
        "preview.restart" => preview_restart(state, &params),
        "provider.auth.refresh" => provider_auth_refresh(config, &id, &params),
        "provider.auth.status" => provider_auth_status(config),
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
        "session.mutate" => session_mutate(state, &id, &params),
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
        "vault.add" => vault_add(config, &id, &params),
        "vault.list" => vault_list(config, &id),
        "vault.lock" => Ok(json!({"locked": true})),
        "vault.preview.fill" => vault_preview_fill(config, &id, &params),
        "vault.remove" => vault_remove(config, &id, &params),
        "vault.source.set" => vault_source_set(config, &id, &params),
        "vault.sources" => vault_sources(config, &id),
        "vault.unlock" => vault_unlock(config, &id, &params),
        "vault.update" => vault_update(config, &id, &params),
        "voice.record" => voice_record(&id, &params),
        "voice.toggle" => voice_toggle(state, &id, &params),
        "voice.tts" => voice_tts(&id, &params),
        "voice.voice_chat_mode" => display_config_value(state, "voice.voice_chat_mode"),
        "wake.feed" => wake_feed(&id, &params),
        "wake.pause" => Ok(json!({"paused": false, "reason": "not_owner"})),
        "wake.resume" => Ok(json!({"resumed": false, "reason": "not_owner"})),
        "wake.start" => wake_start(config, &id, &params),
        "wake.status" => wake_status(config, &params),
        "wake.stop" => wake_stop(config, &id, &params),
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
            let tokens: Vec<&str> = raw_text.split_whitespace().collect();
            let mut model: Option<String> = None;
            let mut requested_provider: Option<String> = None;
            let mut session_only = false;
            let mut once = false;
            let mut i = 0usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--provider" => {
                        i += 1;
                        requested_provider = tokens.get(i).map(|value| (*value).to_owned());
                    }
                    "--session" => session_only = true,
                    "--once" => once = true,
                    token if !token.starts_with("--") && model.is_none() => {
                        model = Some(token.to_owned());
                    }
                    _ => {}
                }
                i += 1;
            }
            let Some(model) = model.filter(|value| !value.trim().is_empty()) else {
                return Err(dom_err(
                    id,
                    4002,
                    "model value must be '<model> --provider <provider>'",
                ));
            };
            let merged = load_config_json(&home);
            let provider = requested_provider
                .or_else(|| {
                    json_get(&merged, "model.provider")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let provider = crate::provider::runtime::canonical_provider(&provider);
            if provider.trim().is_empty() {
                return Err(dom_err(id, 4002, "model value must name a provider"));
            }
            if !session_only && !once {
                crate::cli::models::set_route(&home, false, &format!("{provider}/{model}"))
                    .map_err(|error| dom_err(id, 4002, error.to_string()))?;
            }
            if let Some(provider_config) = super::gateway_provider_config_for_home(&home) {
                guard.config.provider = Some(provider_config);
            }
            let mut sid_for_event = None;
            if live_session {
                if let Some(session) = guard.sessions.get_mut(&session_id) {
                    session.model = Some(model.clone());
                    session.provider = Some(provider.clone());
                    session.revision = session.revision.saturating_add(1);
                    sid_for_event = Some(session.id.clone());
                }
            }
            if let Some(sid) = sid_for_event {
                let info = guard
                    .sessions
                    .get(&sid)
                    .map(|session| guard.session_info_result(session))
                    .and_then(|info| serde_json::to_value(info).ok());
                if let Some(info) = info {
                    guard.emit_session_event(&sid, "session.info", info, None);
                }
            }
            json!({
                "ok": true,
                "key": "model",
                "value": model,
                "model": model,
                "provider": provider,
                "revision": guard.sessions.get(&session_id).map(|session| session.revision),
                "deferred": false,
                "warning": "",
                "confirm_required": false,
                "confirm_message": "",
                "scope": if session_only || once { "session" } else { "profile" }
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
            if raw.is_empty() {
                // An older desktop preset persisted `effort: ""` after a rollback and re-sent it on
                // the next model pick. Empty means "keep the current/default effort", not an error.
                let merged = load_config_json(&home);
                let current = json_get(&merged, "agent.reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("medium")
                    .to_owned();
                return Ok(json!({"key": "reasoning", "value": current}));
            }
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

const WAKE_UNAVAILABLE_HINT: &str = "Wake word needs speech-to-text and text-to-speech configured — run `hermes tools` (Voice section) or see the voice-mode docs.";

fn wake_config_text(section: Option<&Map<String, Value>>, key: &str, default: &str) -> String {
    section
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn wake_capture_mode(
    section: Option<&Map<String, Value>>,
    params: &Map<String, Value>,
    surface: &str,
) -> String {
    let raw_capture = wake_config_text(section, "capture", "auto").to_ascii_lowercase();
    let prefer_client =
        matches!(surface, "gui" | "desktop") || params.get("client_capture").is_some_and(py_truthy);
    if matches!(raw_capture.as_str(), "client" | "remote" | "external") {
        "client".to_owned()
    } else if raw_capture != "local" && prefer_client {
        // No local audio backend is available in this build, so prefer_client falls back to
        // client capture exactly as the oracle does when no PortAudio input device is usable.
        "client".to_owned()
    } else {
        "local".to_owned()
    }
}

fn wake_status(config: &GatewayConfig, params: &Map<String, Value>) -> GapResult {
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let section = json_get(&merged, "wake_word").and_then(Value::as_object);
    let enabled = section
        .and_then(|map| map.get("enabled"))
        .is_some_and(py_truthy);
    let selector = section
        .and_then(|map| map.get("input_device"))
        .cloned()
        .unwrap_or(Value::Null);
    let surface = params
        .get("surface")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let provider = wake_config_text(section, "provider", "auto").to_ascii_lowercase();
    let provider = if provider == "auto" {
        "openwakeword".to_owned()
    } else {
        provider
    };
    Ok(json!({
        "listening": false,
        "owned_by_caller": false,
        "owner_surface": Value::Null,
        "phrase": wake_config_text(section, "phrase", "hey hermes"),
        "provider": provider,
        "configured_surface": wake_config_text(section, "surface", "auto"),
        "input_device": {
            "selector": selector,
            "error": "wake-word audio input is unavailable in this build",
        },
        "available": false,
        "hint": WAKE_UNAVAILABLE_HINT,
        "enabled": enabled,
        "audio_silent": false,
        "engine_error": "",
        "capture": wake_capture_mode(section, params, &surface),
        "local_input_available": false,
        "unheard": [],
        "sample_rate": 16000,
        "frame_length": 1280,
    }))
}

fn wake_feed(id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let pcm = params
        .get("pcm")
        .filter(|value| py_truthy(value))
        .or_else(|| params.get("pcm_b64").filter(|value| py_truthy(value)));
    let encoded = match pcm {
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(_) => {
            return Err(dom_err(id, 4001, "wake.feed requires base64 pcm"));
        }
        None => String::new(),
    };
    if encoded.is_empty() {
        return Err(dom_err(id, 4001, "wake.feed requires base64 pcm"));
    }
    // Python's `base64.b64decode(..., validate=False)` ignores non-alphabet characters; mirror
    // that before decoding so the error paths match the oracle.
    let compact: String = encoded
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
        .collect();
    let decoded = if compact.is_empty() {
        Vec::new()
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|error| dom_err(id, 4001, format!("invalid base64 pcm: {error}")))?
    };
    if decoded.is_empty() {
        return Ok(json!({"fed": false, "reason": "empty"}));
    }
    if decoded.len() > 64_000 {
        return Err(dom_err(id, 4001, "pcm frame too large"));
    }
    if let Some(value) = params.get("sample_rate").filter(|value| !value.is_null()) {
        let rate = match value {
            Value::Number(number) => number
                .as_f64()
                .map(|value| value as i64)
                .unwrap_or_default(),
            Value::String(text) => text.trim().parse::<i64>().unwrap_or_default(),
            Value::Bool(flag) => i64::from(*flag),
            _ => 0,
        };
        if rate != 0 && rate != 16_000 {
            return Err(dom_err(id, 4001, "wake.feed only accepts 16 kHz PCM"));
        }
    }
    Ok(json!({"fed": false, "reason": "not_owner"}))
}

fn wake_start(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let _ = id;
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let section = json_get(&merged, "wake_word").and_then(Value::as_object);
    let surface = params
        .get("surface")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "auto".to_owned());
    let capture = wake_capture_mode(section, params, &surface);
    Ok(json!({
        "started": false,
        "reason": "unavailable",
        "hint": WAKE_UNAVAILABLE_HINT,
        "capture": capture,
    }))
}

fn wake_stop(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let _ = id;
    let home = profile_home_from_config(config);
    let mut disabled_persisted = false;
    if params.get("persist").is_some_and(py_truthy) {
        let merged = load_config_json(&home);
        let currently_enabled = json_get(&merged, "wake_word.enabled")
            .map(py_truthy)
            .unwrap_or(false);
        let ignored = std::env::var("HERMES_IGNORE_USER_CONFIG").as_deref() == Ok("1");
        if currently_enabled && !ignored && config::set(&home, "wake_word.enabled", "false").is_ok()
        {
            disabled_persisted = true;
        }
    }
    Ok(json!({
        "stopped": false,
        "reason": "not_owner",
        "disabled_persisted": disabled_persisted,
    }))
}

fn truthy_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn py_display(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if py_truthy(value) => py_display(Some(value)),
        _ => String::new(),
    }
}

fn voice_mode_enabled() -> bool {
    std::env::var("HERMES_VOICE").is_ok_and(|value| value.trim() == "1")
}

fn voice_tts_enabled() -> bool {
    std::env::var("HERMES_VOICE_TTS").is_ok_and(|value| value.trim() == "1")
}

fn voice_record_key(merged: &Value) -> String {
    json_get(merged, "voice")
        .and_then(Value::as_object)
        .and_then(|voice| voice.get("record_key"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("ctrl+b")
        .to_owned()
}

fn voice_status_payload(record_key: &str) -> Value {
    json!({
        "enabled": voice_mode_enabled(),
        "record_key": record_key,
        "tts": voice_tts_enabled(),
    })
}

fn voice_stop_hint(merged: &Value) -> String {
    let phrases: Vec<String> = match json_get(merged, "voice.stop_phrases") {
        None | Some(Value::Null) => vec!["stop".to_owned()],
        Some(Value::String(text)) => {
            let phrase = text.trim().to_ascii_lowercase();
            if phrase.is_empty() {
                Vec::new()
            } else {
                vec![phrase]
            }
        }
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) if !text.trim().is_empty() => {
                    Some(text.trim().to_ascii_lowercase())
                }
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Some(_) => vec!["stop".to_owned()],
    };
    phrases
        .first()
        .map(|phrase| format!("Say \"{phrase}\" to end the voice chat."))
        .unwrap_or_default()
}

fn voice_toggle(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let action = match params.get("action") {
        None => "status".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => py_display(Some(other)),
    };
    let config = {
        let guard = lock_state(state, id)?;
        guard.config.clone()
    };
    let home = profile_home_from_config(&config);
    let merged = load_config_json(&home);
    let record_key = voice_record_key(&merged);
    match action.as_str() {
        "status" => {
            let mut payload = voice_status_payload(&record_key);
            if let Some(map) = payload.as_object_mut() {
                map.insert("available".to_owned(), json!(false));
                map.insert("audio_available".to_owned(), json!(false));
                map.insert("stt_available".to_owned(), json!(false));
                map.insert(
                    "details".to_owned(),
                    json!("voice audio dependencies are not available in this build"),
                );
            }
            Ok(payload)
        }
        "on" => {
            std::env::set_var("HERMES_VOICE", "1");
            if !voice_tts_enabled() && json_get(&merged, "voice.auto_tts").is_some_and(truthy_value)
            {
                std::env::set_var("HERMES_VOICE_TTS", "1");
            }
            let mut payload = voice_status_payload(&record_key);
            if let Some(map) = payload.as_object_mut() {
                map.insert("stop_hint".to_owned(), json!(voice_stop_hint(&merged)));
            }
            Ok(payload)
        }
        "off" => {
            std::env::set_var("HERMES_VOICE", "0");
            std::env::set_var("HERMES_VOICE_TTS", "0");
            Ok(voice_status_payload(&record_key))
        }
        "tts" => {
            if !voice_mode_enabled() {
                return Err(dom_err(id, 4014, "enable voice mode first: /voice on"));
            }
            std::env::set_var(
                "HERMES_VOICE_TTS",
                if voice_tts_enabled() { "0" } else { "1" },
            );
            Ok(voice_status_payload(&record_key))
        }
        _ => Err(dom_err(id, 4013, format!("unknown voice action: {action}"))),
    }
}

fn voice_record(id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let action = match params.get("action") {
        None => "start".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => py_display(Some(other)),
    };
    match action.as_str() {
        "start" => {
            if !voice_mode_enabled() {
                return Err(dom_err(
                    id,
                    4015,
                    "voice mode is off — enable with /voice on",
                ));
            }
            Err(dom_err(
                id,
                5025,
                "voice module not available — install audio dependencies",
            ))
        }
        "stop" => Ok(json!({"status": "stopped"})),
        _ => Err(dom_err(id, 4019, format!("unknown voice action: {action}"))),
    }
}

fn voice_tts(id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    if params.get("stop").is_some_and(py_truthy) {
        return Ok(json!({"status": "stopped"}));
    }
    if !params.get("text").is_some_and(py_truthy) {
        return Err(dom_err(id, 4020, "text required"));
    }
    Err(dom_err(id, 5026, "voice module not available"))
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
// vault (oracle-compatible encrypted local store + external manager status)
// ---------------------------------------------------------------------------

const EXTERNAL_VAULT_SOURCES: [(&str, &str, &str); 2] = [
    ("onepassword", "1Password", "op"),
    ("bitwarden", "Bitwarden", "bw"),
];

fn vault_list(config: &GatewayConfig, id: &JsonRpcId) -> GapResult {
    let home = profile_home_from_config(config);
    match crate::gateway::vault::list_items(&home) {
        Ok(items) => {
            let items: Vec<Value> = items
                .into_iter()
                .map(|meta| {
                    let mut object = meta.as_object().cloned().unwrap_or_default();
                    object.insert("backend".to_owned(), json!("local"));
                    Value::Object(object)
                })
                .collect();
            Ok(json!({"items": items}))
        }
        Err(error) => Err(dom_err(id, 5095, error.to_string())),
    }
}

fn provider_auth_label(provider: &str) -> &'static str {
    match provider {
        "openai-codex" => "ChatGPT or Codex Subscription",
        "anthropic" => "Anthropic Account",
        "qwen-oauth" => "Qwen (legacy Qwen CLI login, discontinued)",
        "minimax-oauth" => "MiniMax (OAuth)",
        "xai-oauth" => "xAI Grok OAuth (SuperGrok / Premium+)",
        "claude-code" => "Claude Code",
        _ => "OAuth provider",
    }
}

fn provider_auth_command(provider: &str) -> String {
    match provider {
        "qwen-oauth" => "hermex model".to_owned(),
        _ => format!("hermex auth add {provider} --type oauth"),
    }
}

fn provider_auth_store_row(store: &Value, provider: &str) -> Option<Value> {
    if let Some(state) = store
        .get("providers")
        .and_then(|providers| providers.get(provider))
    {
        let token = ["/tokens/access_token", "/access_token", "/api_key"]
            .iter()
            .any(|pointer| {
                state
                    .pointer(pointer)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            });
        if token {
            return Some(state.clone());
        }
    }
    store
        .get("credential_pool")
        .and_then(|pool| pool.get(provider))
        .and_then(Value::as_array)
        .and_then(|rows| rows.first().cloned())
}

fn provider_auth_token_expired(row: &Value) -> bool {
    let expires = row
        .get("expires_at")
        .or_else(|| row.get("expires_at_ms"))
        .and_then(Value::as_f64)
        .or_else(|| {
            row.get("tokens")
                .and_then(|tokens| tokens.get("expires_at"))
                .and_then(Value::as_f64)
        });
    let Some(expires) = expires else {
        return false;
    };
    let seconds = if expires > 1_000_000_000_000.0 {
        expires / 1000.0
    } else {
        expires
    };
    seconds <= gate_now_seconds() as f64
}

fn gate_now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn provider_auth_payload(
    provider: &str,
    status: &str,
    reason: Option<&str>,
    detail: Option<&str>,
    profile: &str,
) -> Value {
    let mut payload = json!({
        "provider": provider,
        "provider_label": provider_auth_label(provider),
        "status": status,
        "cli_command": provider_auth_command(provider),
        "checked_at": gate_now_seconds() as f64,
    });
    if let Some(reason) = reason {
        payload["reason"] = json!(reason);
    }
    if let Some(detail) = detail {
        payload["detail"] = json!(detail.chars().take(240).collect::<String>());
    }
    if !profile.is_empty() && profile != "default" {
        payload["profile"] = json!(profile);
    }
    payload
}

fn provider_auth_health(home: &ProfileHome, provider: &str, profile: &str) -> Value {
    let store: Value = std::fs::read_to_string(home.home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    let Some(row) = provider_auth_store_row(&store, provider) else {
        return provider_auth_payload(provider, "absent", None, None, profile);
    };
    if provider_auth_token_expired(&row) {
        provider_auth_payload(
            provider,
            "stale",
            Some("expired_no_refresh"),
            Some("The stored OAuth token has expired; refresh or sign in again."),
            profile,
        )
    } else {
        provider_auth_payload(provider, "healthy", None, None, profile)
    }
}

fn watched_provider_auth() -> &'static [&'static str] {
    &[
        "openai-codex",
        "anthropic",
        "qwen-oauth",
        "minimax-oauth",
        "xai-oauth",
        "claude-code",
    ]
}

fn provider_auth_status(config: &GatewayConfig) -> GapResult {
    let home = profile_home_from_config(config);
    let providers: Vec<Value> = watched_provider_auth()
        .iter()
        .map(|provider| provider_auth_health(&home, provider, &config.profile_id))
        .collect();
    Ok(json!({"providers": providers}))
}

fn provider_auth_refresh(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let provider = str_field(params, "provider").trim().to_ascii_lowercase();
    if provider.is_empty() {
        return Err(dom_err(id, 4002, "provider is required"));
    }
    if !watched_provider_auth().contains(&provider.as_str()) {
        return Ok(json!({
            "health": provider_auth_payload(&provider, "absent", None, None, &config.profile_id)
        }));
    }
    let home = profile_home_from_config(config);
    let store: Value = std::fs::read_to_string(home.home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    if provider_auth_store_row(&store, &provider).is_none() {
        return Ok(json!({
            "health": provider_auth_payload(&provider, "absent", None, None, &config.profile_id)
        }));
    }
    match crate::provider::runtime::resolve_auth(&home, &provider, "") {
        Ok((token, _)) => {
            if token.is_some_and(|value| !value.trim().is_empty()) {
                Ok(json!({
                    "health": provider_auth_payload(&provider, "healthy", None, None, &config.profile_id)
                }))
            } else {
                Ok(json!({
                    "health": provider_auth_payload(
                        &provider,
                        "stale",
                        Some("missing_tokens"),
                        Some("No usable OAuth token found. Sign in again."),
                        &config.profile_id,
                    )
                }))
            }
        }
        Err(error) => Ok(json!({
            "health": provider_auth_payload(
                &provider,
                "stale",
                Some("refresh_rejected"),
                Some(&error.to_string()),
                &config.profile_id,
            )
        })),
    }
}

fn binary_on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(program);
        if !candidate.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            candidate
                .metadata()
                .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn external_vault_installed(merged: &Value, name: &str, program: &str) -> bool {
    if let Some(path) = json_get(merged, &format!("vault.{name}.binary_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        return PathBuf::from(path).is_file();
    }
    binary_on_path(program)
}

fn external_vault_enabled(merged: &Value) -> BTreeSet<&'static str> {
    let mut enabled = BTreeSet::new();
    for (name, _, program) in EXTERNAL_VAULT_SOURCES {
        if !external_vault_installed(merged, name, program) {
            continue;
        }
        let disabled =
            json_get(merged, &format!("vault.{name}.enabled")) == Some(&Value::Bool(false));
        if !disabled {
            enabled.insert(name);
        }
    }
    enabled
}

fn external_display_name(name: &str) -> &str {
    EXTERNAL_VAULT_SOURCES
        .iter()
        .find(|(candidate, _, _)| *candidate == name)
        .map(|(_, display, _)| *display)
        .unwrap_or(name)
}

const CONFIG_IGNORED_ERROR: &str =
    "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): start Hermex without it to change settings";

fn vault_sources(config: &GatewayConfig, id: &JsonRpcId) -> GapResult {
    let _ = id;
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let enabled = external_vault_enabled(&merged);
    let mut sources = vec![json!({
        "name": "local",
        "display_name": "Hermes vault",
        "enabled": true,
        "needs_unlock": false,
        "unlocked": true,
        "installed": true,
    })];
    for (name, display, program) in EXTERNAL_VAULT_SOURCES {
        sources.push(json!({
            "name": name,
            "display_name": display,
            "enabled": enabled.contains(name),
            "needs_unlock": true,
            "unlocked": false,
            "installed": external_vault_installed(&merged, name, program),
        }));
    }
    Ok(json!({"sources": sources}))
}

fn vault_source_set(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let name = py_str_or_empty(params.get("name"));
    if !EXTERNAL_VAULT_SOURCES
        .iter()
        .any(|(candidate, _, _)| *candidate == name)
    {
        return Err(dom_err(id, 5095, format!("unknown vault source: {name}")));
    }
    let enabled = params.get("enabled").is_some_and(py_truthy);
    if std::env::var("HERMES_IGNORE_USER_CONFIG").as_deref() == Ok("1") {
        return Err(dom_err(id, 4001, CONFIG_IGNORED_ERROR));
    }
    let home = profile_home_from_config(config);
    let key = format!("vault.{name}.enabled");
    if raw_user_config(&home)
        .and_then(|raw| raw.get("vault").cloned())
        .is_some_and(|vault| !vault.is_object())
    {
        if let Err(error) = config::set(&home, "vault", "{}") {
            return Err(dom_err(id, 5095, error.to_string()));
        }
    }
    if enabled {
        if let Err(error) = config::unset(&home, &key) {
            return Err(dom_err(id, 5095, error.to_string()));
        }
    } else if let Err(error) = config::set(&home, &key, "false") {
        return Err(dom_err(id, 5095, error.to_string()));
    }
    Ok(json!({"name": name, "enabled": enabled}))
}

fn vault_unlock(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let name = py_str_or_empty(params.get("name"));
    let password = py_str_or_empty(params.get("password"));
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let enabled = external_vault_enabled(&merged);
    if !enabled.contains(name.as_str()) {
        return Err(dom_err(
            id,
            5095,
            format!("{name} is not an enabled password manager"),
        ));
    }
    if password.is_empty() {
        return Err(dom_err(id, 5095, "master password is required"));
    }
    let message = format!(
        "{} is not available in this build",
        external_display_name(&name)
    );
    Err(dom_err(id, 5095, message.replace(&password, "[REDACTED]")))
}

fn vault_add(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let home = profile_home_from_config(config);
    let secret = match params.get("secret") {
        Some(Value::Object(secret)) if !secret.is_empty() => secret,
        _ => return Err(dom_err(id, 5095, "secret payload is required")),
    };
    match crate::gateway::vault::add_item(&home, params) {
        Ok(item_id) => Ok(json!({"id": item_id})),
        Err(error) => Err(dom_err(
            id,
            5095,
            crate::gateway::vault::scrub_secret_from_text(&error.to_string(), secret),
        )),
    }
}

fn vault_update(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let home = profile_home_from_config(config);
    let item_id = py_str_or_empty(params.get("id"));
    if item_id.is_empty() {
        return Err(dom_err(id, 5095, "id is required"));
    }
    if let Some(secret) = params.get("secret") {
        if !secret.is_null() && !secret.is_object() {
            return Err(dom_err(id, 5095, "secret must be an object"));
        }
    }
    let secret = params
        .get("secret")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match crate::gateway::vault::update_item(&home, params) {
        Ok(updated_id) => Ok(json!({"id": updated_id})),
        Err(crate::gateway::vault::VaultError::Conflict(message)) => {
            Err(dom_err(id, 5195, message))
        }
        Err(error) => Err(dom_err(
            id,
            5095,
            crate::gateway::vault::scrub_secret_from_text(&error.to_string(), &secret),
        )),
    }
}

fn vault_remove(config: &GatewayConfig, id: &JsonRpcId, params: &Map<String, Value>) -> GapResult {
    let home = profile_home_from_config(config);
    let item_id = py_str_or_empty(params.get("id"));
    if item_id.is_empty() {
        return Err(dom_err(id, 5095, "id is required"));
    }
    match crate::gateway::vault::remove_item(&home, &item_id) {
        Ok(removed) => Ok(json!({"removed": removed})),
        Err(error) => Err(dom_err(id, 5095, error.to_string())),
    }
}

fn vault_preview_fill(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let handle = py_str_or_empty(params.get("handle"));
    let target = py_str_or_empty(params.get("target"));
    if handle.is_empty() || target.is_empty() {
        return Err(dom_err(id, 5095, "handle and target are required"));
    }
    let home = profile_home_from_config(config);
    let items = match crate::gateway::vault::list_items(&home) {
        Ok(items) => items,
        Err(error) => return Err(dom_err(id, 5095, error.to_string())),
    };
    let found = items.iter().any(|meta| {
        meta.get("id").and_then(Value::as_str) == Some(handle.as_str())
            && meta.get("kind").and_then(Value::as_str) == Some("login")
    });
    if !found {
        return Err(dom_err(id, 5095, "no saved login with this handle"));
    }
    Ok(json!({
        "success": false,
        "filled_fields": 0,
        "error_type": "unavailable",
        "error": "in-app browser preview is not available in this build",
    }))
}

// ---------------------------------------------------------------------------
// model credentials (save/remove provider env keys, mirror scrub, auth store)
// ---------------------------------------------------------------------------

fn raw_user_config(home: &ProfileHome) -> Option<Value> {
    let text = fs::read_to_string(home.config_path()).ok()?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    serde_json::to_value(yaml).ok()
}

fn write_raw_user_config(home: &ProfileHome, config: &Value) {
    let yaml: serde_yaml::Value = match serde_json::from_value(config.clone()) {
        Ok(value) => value,
        Err(_) => return,
    };
    let _ = crate::config::atomic_write(&home.config_path(), &yaml);
}

fn managed_system(home: &ProfileHome) -> Option<String> {
    let mut marker = std::env::var("HERMES_MANAGED")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    if marker.is_none() {
        let marker_path = home.home.join(".managed");
        if marker_path.exists() {
            marker = Some(
                fs::read_to_string(&marker_path)
                    .map(|value| value.trim().to_ascii_lowercase())
                    .unwrap_or_default(),
            );
        }
    }
    let marker = marker?;
    if matches!(
        marker.as_str(),
        "brew" | "homebrew" | "false" | "0" | "no" | "off"
    ) {
        return None;
    }
    if marker.is_empty() || matches!(marker.as_str(), "true" | "yes" | "1") {
        return Some("nixos".to_owned());
    }
    Some(marker)
}

fn managed_env_key(var: &str) -> bool {
    let Some(dir) = crate::config::managed_config_dir() else {
        return false;
    };
    crate::profile_lifecycle::is_env_managed(&dir, var).unwrap_or(false)
}

fn env_write_refusal(home: &ProfileHome, action: &str, key: &str) -> Option<String> {
    if let Some(managed) = managed_system(home) {
        return Some(format!(
            "Cannot {action} {key}: this Hermes installation is managed by {managed}.\nUse your package manager to upgrade or reinstall Hermes."
        ));
    }
    if managed_env_key(key) {
        let source = crate::config::managed_config_dir()
            .map(|dir| dir.join(".env").display().to_string())
            .unwrap_or_else(|| "the managed scope".to_owned());
        return Some(format!(
            "Cannot {action} {key}: it is managed by your administrator ({source}) and cannot be changed."
        ));
    }
    None
}

fn dotenv_get(home: &ProfileHome, key: &str) -> Option<String> {
    crate::web_common::read_env_file(&home.env_path())
        .into_iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

fn dotenv_key_matches(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
    if body.starts_with('#') {
        return false;
    }
    body.strip_prefix(key)
        .map(|rest| {
            let rest = rest.trim_start();
            rest.starts_with('=')
        })
        .unwrap_or(false)
}

fn quote_balanced(value: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        match quote {
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            Some(active) if ch == active => quote = None,
            _ => {}
        }
    }
    quote.is_none()
}

fn dotenv_remove_key(home: &ProfileHome, key: &str) -> Result<bool, String> {
    let path = home.env_path();
    let existing = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let mut output = String::with_capacity(existing.len());
    let mut removed = false;
    let mut skipping_multiline = false;
    for line in existing.split_inclusive('\n') {
        if skipping_multiline {
            if quote_balanced(line) {
                skipping_multiline = false;
            }
            continue;
        }
        if dotenv_key_matches(line, key) {
            removed = true;
            if let Some((_, value)) = line.split_once('=') {
                if !quote_balanced(value) {
                    skipping_multiline = true;
                }
            }
            continue;
        }
        output.push_str(line);
    }
    if !removed {
        return Ok(false);
    }
    crate::web_common::atomic_write_text(&path, &output)?;
    Ok(true)
}

fn providers_for_env_var(env_var: &str) -> BTreeSet<String> {
    crate::provider::catalog::entries()
        .iter()
        .filter(|entry| entry.api_key_env_vars.iter().any(|var| var == env_var))
        .map(|entry| entry.slug.clone())
        .collect()
}

fn store_section_mut<'a>(
    store: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    if !store.get(key).is_some_and(Value::is_object) {
        store.insert(key.to_owned(), json!({}));
    }
    store
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .expect("object inserted above")
}

fn suppressed_list_mut<'a>(
    suppressed: &'a mut Map<String, Value>,
    provider: &str,
) -> &'a mut Vec<Value> {
    let migrate = match suppressed.get(provider) {
        Some(Value::Array(_)) => false,
        Some(Value::Object(_)) => true,
        _ => {
            suppressed.insert(provider.to_owned(), json!([]));
            false
        }
    };
    if migrate {
        let names: Vec<Value> = suppressed
            .get(provider)
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().map(Value::String).collect())
            .unwrap_or_default();
        suppressed.insert(provider.to_owned(), Value::Array(names));
    }
    suppressed
        .get_mut(provider)
        .and_then(Value::as_array_mut)
        .expect("array inserted above")
}

fn read_auth_store_for_update(path: &std::path::Path) -> Result<Map<String, Value>, String> {
    let preserve_corrupt = || {
        let _ = fs::copy(path, path.with_extension("json.corrupt"));
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(error.to_string()),
    };
    let raw = match String::from_utf8(bytes) {
        Ok(raw) => raw,
        Err(_) => {
            preserve_corrupt();
            return Ok(Map::new());
        }
    };
    let parsed = match serde_json::from_str::<Value>(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            // Mirror `_load_auth_store`: keep a copy of a corrupt store, then start empty.
            preserve_corrupt();
            return Ok(Map::new());
        }
    };
    let Value::Object(mut object) = parsed else {
        return Ok(Map::new());
    };
    let has_providers = object.get("providers").is_some_and(Value::is_object);
    let has_pool = object.get("credential_pool").is_some_and(Value::is_object);
    if has_providers || has_pool {
        object.entry("providers").or_insert_with(|| json!({}));
        return Ok(object);
    }
    if let Some(systems) = object.get("systems").and_then(Value::as_object) {
        let mut converted = Map::new();
        let mut providers = Map::new();
        if let Some(portal) = systems.get("nous_portal") {
            providers.insert("nous".to_owned(), portal.clone());
        }
        let has_nous = providers.contains_key("nous");
        converted.insert("providers".to_owned(), Value::Object(providers));
        converted.insert(
            "active_provider".to_owned(),
            if has_nous { json!("nous") } else { Value::Null },
        );
        return Ok(converted);
    }
    Ok(Map::new())
}

fn auth_modify<F: FnOnce(&mut Map<String, Value>) -> bool>(
    home: &ProfileHome,
    mutate: F,
) -> Result<bool, String> {
    let path = crate::credential_pool::auth_json_path(home);
    let mut store = read_auth_store_for_update(&path)?;
    let changed = mutate(&mut store);
    if !changed {
        return Ok(false);
    }
    store.insert("version".to_owned(), json!(1));
    store.insert(
        "updated_at".to_owned(),
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)),
    );
    let mut body =
        serde_json::to_string_pretty(&Value::Object(store)).map_err(|error| error.to_string())?;
    body.push('\n');
    crate::provider::auth::atomic_write_private(&path, body.as_bytes())
        .map_err(|error| error.to_string())?;
    Ok(true)
}

fn unsuppress_env_source(
    home: &ProfileHome,
    providers: &BTreeSet<String>,
    source: &str,
) -> Result<(), String> {
    auth_modify(home, |store| {
        let Some(suppressed) = store
            .get_mut("suppressed_sources")
            .and_then(Value::as_object_mut)
        else {
            return false;
        };
        let mut changed = false;
        for provider in providers {
            let list = suppressed_list_mut(suppressed, provider);
            let before = list.len();
            list.retain(|item| item.as_str() != Some(source));
            if list.len() != before {
                changed = true;
            }
            if list.is_empty() {
                suppressed.remove(provider);
            }
        }
        if suppressed.is_empty() {
            store.remove("suppressed_sources");
        }
        changed
    })?;
    Ok(())
}

fn prune_and_suppress_env_source(
    home: &ProfileHome,
    env_var: &str,
    providers: &BTreeSet<String>,
) -> Result<bool, String> {
    let source = format!("env:{env_var}");
    let mut pool_pruned = false;
    auth_modify(home, |store| {
        let mut changed = false;
        let mut pool_providers: BTreeSet<String> = BTreeSet::new();
        if let Some(pool) = store
            .get_mut("credential_pool")
            .and_then(Value::as_object_mut)
        {
            let keys: Vec<String> = pool.keys().cloned().collect();
            for provider in keys {
                let mut remove_section = false;
                if let Some(rows) = pool.get_mut(&provider).and_then(Value::as_array_mut) {
                    let before = rows.len();
                    rows.retain(|row| {
                        row.get("source").and_then(Value::as_str) != Some(source.as_str())
                    });
                    if rows.len() != before {
                        changed = true;
                        pool_pruned = true;
                        pool_providers.insert(provider.clone());
                    }
                    remove_section = rows.is_empty();
                }
                if remove_section {
                    pool.remove(&provider);
                }
            }
        }
        let targets: BTreeSet<String> = providers
            .iter()
            .cloned()
            .chain(pool_providers.into_iter())
            .collect();
        if !targets.is_empty() {
            let suppressed = store_section_mut(store, "suppressed_sources");
            for provider in targets {
                let list = suppressed_list_mut(suppressed, &provider);
                if !list
                    .iter()
                    .any(|item| item.as_str() == Some(source.as_str()))
                {
                    list.push(json!(source));
                    changed = true;
                }
            }
        }
        changed
    })?;
    Ok(pool_pruned)
}

fn clear_provider_auth_home(home: &ProfileHome, slug: &str) -> Result<bool, String> {
    auth_modify(home, |store| {
        let mut cleared = false;
        for section in ["providers", "credential_pool"] {
            if let Some(entries) = store.get_mut(section).and_then(Value::as_object_mut) {
                cleared |= entries.remove(slug).is_some();
            }
        }
        if store.get("active_provider").and_then(Value::as_str) == Some(slug) {
            store.insert("active_provider".to_owned(), Value::Null);
            cleared = true;
        }
        cleared
    })
}

fn fix_config_mirror_fields(
    object: &mut Map<String, Value>,
    fields: &[&str],
    old: &str,
    new: Option<&str>,
    prefix: &str,
    touched: &mut Vec<String>,
) {
    for field in fields {
        if object.get(*field).and_then(Value::as_str) != Some(old) {
            continue;
        }
        match new {
            Some(value) => {
                object.insert((*field).to_owned(), json!(value));
            }
            None => {
                object.remove(*field);
            }
        }
        touched.push(format!("{prefix}.{field}"));
    }
}

fn scrub_config_mirrors(home: &ProfileHome, old: &str, new: Option<&str>) {
    if old.is_empty() {
        return;
    }
    let Some(mut root) = raw_user_config(home) else {
        return;
    };
    let mut touched = Vec::new();
    if let Some(model) = root.get_mut("model").and_then(Value::as_object_mut) {
        fix_config_mirror_fields(model, &["api_key", "api"], old, new, "model", &mut touched);
    }
    if let Some(auxiliary) = root.get_mut("auxiliary").and_then(Value::as_object_mut) {
        for (task, value) in auxiliary.iter_mut() {
            if let Some(object) = value.as_object_mut() {
                fix_config_mirror_fields(
                    object,
                    &["api_key", "api"],
                    old,
                    new,
                    &format!("auxiliary.{task}"),
                    &mut touched,
                );
            }
        }
    }
    if let Some(custom) = root.get_mut("custom_providers") {
        if let Some(object) = custom.as_object_mut() {
            for (name, value) in object.iter_mut() {
                if let Some(provider) = value.as_object_mut() {
                    fix_config_mirror_fields(
                        provider,
                        &["api_key", "api"],
                        old,
                        new,
                        &format!("custom_providers.{name}"),
                        &mut touched,
                    );
                }
            }
        } else if let Some(items) = custom.as_array_mut() {
            for (index, value) in items.iter_mut().enumerate() {
                if let Some(provider) = value.as_object_mut() {
                    fix_config_mirror_fields(
                        provider,
                        &["api_key", "api"],
                        old,
                        new,
                        &format!("custom_providers[{index}]"),
                        &mut touched,
                    );
                }
            }
        }
    }
    if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
        for (provider_name, value) in providers.iter_mut() {
            if let Some(provider) = value.as_object_mut() {
                fix_config_mirror_fields(
                    provider,
                    &["api_key"],
                    old,
                    new,
                    &format!("providers.{provider_name}"),
                    &mut touched,
                );
            }
        }
    }
    if !touched.is_empty() {
        write_raw_user_config(home, &root);
    }
}

fn provider_row_for_save_key(
    home: &ProfileHome,
    merged: &Value,
    slug: &str,
    entry: &crate::provider::catalog::ProviderEntry,
) -> Value {
    let current = json_get(merged, "model.provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let models: Vec<Value> = entry
        .default_model
        .iter()
        .map(|model| json!(model))
        .collect();

    let total_models = models.len();
    let _ = home;
    json!({
        "id": slug,
        "slug": slug,
        "name": entry.label,
        "is_current": current == slug,
        "is_user_defined": false,
        "authenticated": true,
        "auth_type": entry.auth_type,
        "key_env": entry.api_key_env_vars.first(),
        "models": models,
        "total_models": total_models,
        "source": "built-in",
    })
}

fn model_save_key(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let slug = str_field(params, "slug").trim().to_owned();
    let api_key = str_field(params, "api_key").trim().to_owned();
    if slug.is_empty() || api_key.is_empty() {
        return Err(dom_err(id, 4001, "slug and api_key are required"));
    }
    let home = profile_home_from_config(config);
    if managed_system(&home).is_some() {
        return Err(dom_err(
            id,
            4006,
            "managed install — credentials are read-only",
        ));
    }
    let entry = crate::provider::catalog::find(&slug)
        .ok_or_else(|| dom_err(id, 4002, format!("unknown provider: {slug}")))?;
    if entry.auth_type != "api_key" {
        return Err(dom_err(
            id,
            4003,
            format!(
                "{} uses {} auth — run `hermes model` to configure",
                entry.label, entry.auth_type
            ),
        ));
    }
    let env_var = entry
        .api_key_env_vars
        .first()
        .cloned()
        .ok_or_else(|| dom_err(id, 4004, format!("no env var defined for {}", entry.label)))?;
    if let Some(refusal) = env_write_refusal(&home, "set", &env_var) {
        return Err(dom_err(id, 5034, refusal));
    }
    if let Err(error) = crate::memory_providers::validate_env_var_name_for_write(&env_var) {
        return Err(dom_err(id, 5034, error.to_string()));
    }
    let previous = dotenv_get(&home, &env_var);
    crate::memory_providers::save_env_value(&home.home, &env_var, &api_key)
        .map_err(|error| dom_err(id, 5034, error.to_string()))?;
    std::env::set_var(&env_var, &api_key);
    if let Some(old) = previous.filter(|old| *old != api_key) {
        scrub_config_mirrors(&home, &old, Some(&api_key));
    }
    let source = format!("env:{env_var}");
    let providers = providers_for_env_var(&env_var);
    unsuppress_env_source(&home, &providers, &source).map_err(|error| dom_err(id, 5034, error))?;
    for provider in &providers {
        let _ = crate::credential_pool::load_pool(&home, provider);
    }
    let merged = load_config_json(&home);
    let row = provider_row_for_save_key(&home, &merged, &slug, entry);
    Ok(json!({"provider": row}))
}

fn remove_provider_env_credential(home: &ProfileHome, env_var: &str) -> Result<bool, String> {
    let old_value = dotenv_get(home, env_var);
    let mut found = false;
    if dotenv_remove_key(home, env_var)? {
        found = true;
    }
    if std::env::var_os(env_var).is_some() {
        std::env::remove_var(env_var);
    }
    let providers = providers_for_env_var(env_var);
    if prune_and_suppress_env_source(home, env_var, &providers)? {
        found = true;
    }
    if let Some(old) = old_value.filter(|value| !value.is_empty()) {
        let raw_before = raw_user_config(home);
        scrub_config_mirrors(home, &old, None);
        let raw_after = raw_user_config(home);
        if raw_before != raw_after {
            found = true;
        }
    }
    Ok(found)
}

fn model_disconnect(
    config: &GatewayConfig,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let slug = str_field(params, "slug").trim().to_owned();
    if slug.is_empty() {
        return Err(dom_err(id, 4001, "slug is required"));
    }
    let home = profile_home_from_config(config);
    let entry = crate::provider::catalog::find(&slug);
    let env_vars: Vec<String> = entry
        .map(|entry| entry.api_key_env_vars.clone())
        .unwrap_or_default();
    let mut cleared_env = false;
    for env_var in &env_vars {
        let refusal = env_write_refusal(&home, "remove", env_var);
        if let Some(refusal) = refusal {
            let has_process = std::env::var(env_var).is_ok_and(|value| !value.is_empty());
            let has_dotenv = dotenv_get(&home, env_var).is_some();
            if managed_env_key(env_var) || has_process || has_dotenv {
                return Err(dom_err(id, 5035, refusal));
            }
            continue;
        }
        let removed = remove_provider_env_credential(&home, env_var)
            .map_err(|error| dom_err(id, 5035, error))?;
        cleared_env |= removed;
    }
    let cleared_auth =
        clear_provider_auth_home(&home, &slug).map_err(|error| dom_err(id, 5035, error))?;
    if !cleared_env && !cleared_auth {
        return Err(dom_err(
            id,
            4005,
            format!("no credentials found for {slug}"),
        ));
    }
    let name = entry
        .map(|entry| entry.label.clone())
        .unwrap_or_else(|| slug.clone());
    Ok(json!({
        "slug": slug,
        "name": name,
        "disconnected": true,
    }))
}

// ---------------------------------------------------------------------------
// plugins
// ---------------------------------------------------------------------------

fn plugin_config_lists(merged: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let collect = |key: &str| -> BTreeSet<String> {
        json_get(merged, key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    (collect("plugins.enabled"), collect("plugins.disabled"))
}

fn plugins_list(config: &GatewayConfig) -> GapResult {
    let home = profile_home_from_config(config);
    let merged = load_config_json(&home);
    let (enabled_keys, disabled_keys) = plugin_config_lists(&merged);
    let mut roots = Vec::new();
    let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugins");
    if bundled.is_dir() {
        roots.push(crate::plugins::PluginDiscoveryRoot::new(
            crate::plugins::PluginScope::Bundled,
            bundled,
        ));
    }
    let user = home.home.join("plugins");
    if user.is_dir() {
        roots.push(crate::plugins::PluginDiscoveryRoot::new(
            crate::plugins::PluginScope::User,
            user.clone(),
        ));
    }
    let providers_root = user.join("model-providers");
    let report = crate::plugins::discover_plugins(&roots);
    let mut rows: Vec<Value> = Vec::new();
    for plugin in report.plugins {
        if plugin.scope == crate::plugins::PluginScope::Bundled
            && [
                "memory/",
                "context_engine/",
                "computer_use/",
                "model-providers/",
                "config_backends/",
            ]
            .iter()
            .any(|prefix| plugin.key.starts_with(prefix))
        {
            continue;
        }
        let name = plugin.manifest.name.clone();
        let key = plugin.key.clone();
        let disabled = disabled_keys.contains(&key) || disabled_keys.contains(&name);
        let explicit_enabled = enabled_keys.contains(&key) || enabled_keys.contains(&name);
        let default_on = match plugin.manifest.kind {
            crate::plugins::PluginKind::ModelProvider => match plugin.scope {
                crate::plugins::PluginScope::Bundled => true,
                crate::plugins::PluginScope::User => {
                    plugin.source_root.parent().is_some_and(|parent| {
                        parent == user.as_path() || parent == providers_root.as_path()
                    })
                }
                crate::plugins::PluginScope::Project => false,
            },
            crate::plugins::PluginKind::Backend | crate::plugins::PluginKind::Platform => {
                plugin.scope == crate::plugins::PluginScope::Bundled
            }
            crate::plugins::PluginKind::Standalone | crate::plugins::PluginKind::Exclusive => false,
        };
        let enabled = !disabled && (explicit_enabled || default_on);
        rows.push(json!({
            "name": name,
            "key": key,
            "version": plugin.manifest.version,
            "enabled": enabled,
            "tools": 0,
            "hooks": 0,
            "commands": 0,
            "error": "",
        }));
    }
    Ok(json!({
        "plugins": rows,
        "toolsets": [],
        "portable_mcp_servers": [],
    }))
}

// ---------------------------------------------------------------------------
// model options
// ---------------------------------------------------------------------------

fn model_options(state: &Arc<Mutex<GatewayState>>, params: &Map<String, Value>) -> GapResult {
    let guard = lock_state(state, &JsonRpcId::Null)?;
    let home = profile_home_from_config(&guard.config);
    let refresh = params
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut payload = crate::web_server::model_options_payload(&home, refresh);
    let session_model = opt_str(params, "session_id")
        .and_then(|session_id| guard.sessions.get(session_id))
        .and_then(|session| session.model.clone())
        .filter(|value| !value.is_empty());
    if let Some(session_model) = session_model {
        if let Some(object) = payload.as_object_mut() {
            object.insert("model".into(), json!(session_model));
        }
    }
    Ok(payload)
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

fn session_mutation_unsupported(id: &JsonRpcId, operation: &str) -> JsonRpcResponse {
    let message = format!("session mutation {operation:?} is not supported in this build");
    error_response(
        id.clone(),
        -32601,
        &message,
        Some(json!({"reason": "unsupported_operation", "operation": operation})),
    )
}

fn emit_session_info_event(guard: &mut GatewayState, session_id: &str) {
    let info = guard
        .sessions
        .get(session_id)
        .map(|session| guard.session_info_result(session))
        .and_then(|info| serde_json::to_value(info).ok());
    if let Some(info) = info {
        guard.emit_session_event(session_id, "session.info", info, None);
    }
}

/// Canonical `session.mutate` authority operations the desktop's wire adapter emits for model
/// picks, reasoning changes, renames, archiving and workspace moves. Previously every canonical
/// mutation returned `unsupported_host`, so switching to a newly added custom provider failed on
/// the composer even though the endpoint was saved.
fn session_mutate(
    state: &Arc<Mutex<GatewayState>>,
    id: &JsonRpcId,
    params: &Map<String, Value>,
) -> GapResult {
    let operation = str_field(params, "operation").trim().to_ascii_lowercase();
    if operation.is_empty() {
        return Err(error_response(
            id.clone(),
            -32602,
            "invalid params",
            Some(json!({"reason": "invalid_params", "details": "operation is required"})),
        ));
    }
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let payload = params
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut guard = lock_state(state, id)?;
    let home = profile_home_from_config(&guard.config);
    let mut receipt = Map::new();
    if let Some(session_id) = &session_id {
        receipt.insert("session_id".into(), json!(session_id));
    }
    receipt.insert("operation".into(), json!(operation));
    match operation.as_str() {
        "model" => {
            let model = payload
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| dom_err(id.clone(), 4002, "model value required"))?;
            let mut provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    session_id
                        .as_deref()
                        .and_then(|sid| guard.sessions.get(sid))
                        .and_then(|session| session.provider.clone())
                })
                .or_else(|| guard.provider_slug_for_profile())
                .unwrap_or_default();
            if let Some(rest) = provider.strip_prefix("custom:") {
                provider = rest.to_owned();
            }
            let provider = crate::provider::runtime::canonical_provider(&provider);
            if provider.is_empty() {
                return Err(dom_err(
                    id.clone(),
                    4002,
                    "model value must name a provider",
                ));
            }
            crate::cli::models::set_route(&home, false, &format!("{provider}/{model}"))
                .map_err(|error| dom_err(id.clone(), 4002, error.to_string()))?;
            if let Some(provider_config) =
                super::gateway_provider_config_for_route(&home, &provider, &model)
            {
                guard.config.provider = Some(provider_config);
            } else if let Some(provider_config) = super::gateway_provider_config_for_home(&home) {
                guard.config.provider = Some(provider_config);
            }
            let mut revision = 0u64;
            let mut execution_generation = 0u64;
            if let Some(session_id) = &session_id {
                if let Some(session) = guard.sessions.get_mut(session_id) {
                    session.model = Some(model.clone());
                    session.provider = Some(provider.clone());
                    session.revision = session.revision.saturating_add(1);
                    session.last_active_at = unix_timestamp();
                    revision = session.revision;
                    execution_generation = session.execution_generation;
                }
            }
            receipt.insert("model".into(), json!(model));
            receipt.insert("provider".into(), json!(provider));
            receipt.insert("status".into(), json!("applied"));
            receipt.insert("revision".into(), json!(revision));
            receipt.insert("execution_generation".into(), json!(execution_generation));
            if let Some(session_id) = &session_id {
                if guard.sessions.contains_key(session_id) {
                    emit_session_info_event(&mut guard, session_id);
                }
            }
            Ok(Value::Object(receipt))
        }
        "reasoning" => {
            let requested = payload
                .get("effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if requested.is_empty() {
                let merged = load_config_json(&home);
                let current = json_get(&merged, "agent.reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("medium")
                    .to_owned();
                let (revision, execution_generation) = session_id
                    .as_deref()
                    .and_then(|sid| guard.sessions.get(sid))
                    .map(|session| (session.revision, session.execution_generation))
                    .unwrap_or((0, 0));
                receipt.insert("effort".into(), json!(current));
                receipt.insert("status".into(), json!("applied"));
                receipt.insert("revision".into(), json!(revision));
                receipt.insert("execution_generation".into(), json!(execution_generation));
                return Ok(Value::Object(receipt));
            }
            let effort = requested;
            let valid = matches!(
                effort.as_str(),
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
                    id.clone(),
                    4002,
                    format!("unknown reasoning effort: {effort}"),
                ));
            }
            write_config_value(
                &home,
                "agent.reasoning_effort",
                &Value::String(effort.clone()),
            );
            let normalized_effort = match effort.as_str() {
                "false" | "disabled" => "none".to_owned(),
                other => other.to_owned(),
            };
            let wire_effort = if normalized_effort == "ultra" {
                "max".to_owned()
            } else {
                normalized_effort.clone()
            };
            let mut revision = 0u64;
            let mut execution_generation = 0u64;
            if let Some(session_id) = &session_id {
                if let Some(session) = guard.sessions.get_mut(session_id) {
                    session.reasoning_effort = normalized_effort.clone();
                    session.reasoning_effort_wire = wire_effort;
                    session.revision = session.revision.saturating_add(1);
                    revision = session.revision;
                    execution_generation = session.execution_generation;
                }
            }
            receipt.insert("effort".into(), json!(effort));
            receipt.insert("status".into(), json!("applied"));
            receipt.insert("revision".into(), json!(revision));
            receipt.insert("execution_generation".into(), json!(execution_generation));
            if let Some(session_id) = &session_id {
                if guard.sessions.contains_key(session_id) {
                    emit_session_info_event(&mut guard, session_id);
                }
            }
            Ok(Value::Object(receipt))
        }
        "rename" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let session_id = session_id
                .as_deref()
                .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
            let (revision, execution_generation) = {
                let session = guard
                    .sessions
                    .get_mut(session_id)
                    .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
                session.title = title.clone();
                session.revision = session.revision.saturating_add(1);
                (session.revision, session.execution_generation)
            };
            emit_session_info_event(&mut guard, session_id);
            receipt.insert("title".into(), json!(title));
            receipt.insert("status".into(), json!("applied"));
            receipt.insert("revision".into(), json!(revision));
            receipt.insert("execution_generation".into(), json!(execution_generation));
            Ok(Value::Object(receipt))
        }
        "archive" => {
            let archived = payload
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let session_id = session_id
                .as_deref()
                .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
            let (revision, execution_generation) = {
                let session = guard
                    .sessions
                    .get_mut(session_id)
                    .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
                session.archived = archived;
                session.revision = session.revision.saturating_add(1);
                (session.revision, session.execution_generation)
            };
            emit_session_info_event(&mut guard, session_id);
            receipt.insert("archived".into(), json!(archived));
            receipt.insert("status".into(), json!("applied"));
            receipt.insert("revision".into(), json!(revision));
            receipt.insert("execution_generation".into(), json!(execution_generation));
            Ok(Value::Object(receipt))
        }
        "workspace" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let session_id = session_id
                .as_deref()
                .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
            let (revision, execution_generation) = {
                let session = guard
                    .sessions
                    .get_mut(session_id)
                    .ok_or_else(|| dom_err(id.clone(), 4001, "not_found"))?;
                session.cwd = cwd.clone();
                session.revision = session.revision.saturating_add(1);
                (session.revision, session.execution_generation)
            };
            emit_session_info_event(&mut guard, session_id);
            receipt.insert("cwd".into(), json!(cwd));
            receipt.insert("status".into(), json!("applied"));
            receipt.insert("revision".into(), json!(revision));
            receipt.insert("execution_generation".into(), json!(execution_generation));
            Ok(Value::Object(receipt))
        }
        _ => Err(session_mutation_unsupported(id, &operation)),
    }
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

/// Upload a redacted diagnostics bundle to Vonix (never Nous). Uses a configurable
/// `HERMEX_DIAGNOSTICS_BASE_URL` (default `https://vonix.network`) and the standard
/// `POST /api/diagnostics/upload-url` -> `PUT <uploadUrl>` flow exposed by the Vonix
/// diagnostics service.
fn share_diagnostics_to_vonix(config: &GatewayConfig, params: &Map<String, Value>) -> Value {
    let base = std::env::var("HERMEX_DIAGNOSTICS_BASE_URL")
        .or_else(|_| std::env::var("HERMES_DIAGNOSTICS_BASE_URL"))
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://vonix.network".to_owned());
    let base = base.trim_end_matches('/').to_owned();
    let mut log_lines = Vec::new();
    for name in [
        "desktop-bridge.log",
        "desktop.log",
        "gateway.log",
        "errors.log",
    ] {
        let path = config.profile_home.join(name);
        if let Ok(text) = std::fs::read_to_string(&path) {
            let tail: Vec<&str> = text.lines().rev().take(200).collect();
            log_lines.extend(tail.into_iter().rev().map(|line| line.to_owned()));
        }
    }
    let redact_line = |line: &str| -> String {
        let upper = line.to_ascii_uppercase();
        if ["API_KEY", "TOKEN=", "SECRET", "PASSWORD", "AUTHORIZATION:"]
            .iter()
            .any(|needle| upper.contains(needle))
        {
            "[redacted]".to_owned()
        } else {
            line.to_owned()
        }
    };
    let bundle = serde_json::json!({
        "schema": "hermex-diagnostics/1",
        "created_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "version": crate::operations::build_version(),
        "backend_version": crate::operations::build_version(),
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "error_context": params.get("error_context").and_then(Value::as_str).unwrap_or(""),
        "extra_files": params.get("extra_files").cloned().unwrap_or(Value::Null),
        "recent_logs": log_lines.iter().map(|line| redact_line(line)).collect::<Vec<_>>(),
    });
    let bundle_bytes = serde_json::to_vec(&bundle).unwrap_or_else(|_| b"{}".to_vec());
    let upload_request = serde_json::to_vec(&serde_json::json!({
        "contentType": "application/json",
        "sizeBytes": bundle_bytes.len(),
    }))
    .unwrap_or_else(|_| b"{}".to_vec());
    let timeout = std::time::Duration::from_secs(30);
    let upload_url_endpoint = format!("{base}/api/diagnostics/upload-url");
    let response = match crate::web_http::request(
        "POST",
        &upload_url_endpoint,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &upload_request,
        timeout,
        1024 * 1024,
    ) {
        Ok(response) => response,
        Err(error) => {
            return serde_json::json!({
                "ok": false,
                "error": format!("Vonix diagnostics upload-url failed: {error}"),
            });
        }
    };
    if !response.is_success() {
        return serde_json::json!({
            "ok": false,
            "error": format!("Vonix diagnostics upload-url returned HTTP {}", response.status),
        });
    }
    let info = match response.json() {
        Ok(Value::Object(info)) => info,
        _ => {
            return serde_json::json!({
                "ok": false,
                "error": "Vonix diagnostics upload-url returned invalid JSON",
            });
        }
    };
    let upload_url = info.get("uploadUrl").and_then(Value::as_str).unwrap_or("");
    if upload_url.is_empty() {
        return serde_json::json!({
            "ok": false,
            "error": "Vonix diagnostics upload-url response missing uploadUrl",
        });
    }
    let put = match crate::web_http::request(
        "PUT",
        upload_url,
        &[("Content-Type", "application/json")],
        &bundle_bytes,
        std::time::Duration::from_secs(60),
        256 * 1024,
    ) {
        Ok(response) if response.is_success() => response,
        Ok(response) => {
            return serde_json::json!({
                "ok": false,
                "error": format!("Vonix diagnostics bundle upload returned HTTP {}", response.status),
            });
        }
        Err(error) => {
            return serde_json::json!({
                "ok": false,
                "error": format!("Vonix diagnostics bundle upload failed: {error}"),
            });
        }
    };
    let _ = put;
    serde_json::json!({
        "ok": true,
        "upload_id": info.get("id").and_then(Value::as_str).unwrap_or(""),
        "view_url": info.get("viewUrl").and_then(Value::as_str).unwrap_or(""),
        "expires_at": info.get("expiresAt").and_then(Value::as_str),
        "destination": "vonix",
    })
}
