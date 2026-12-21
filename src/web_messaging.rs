//! Messaging platform configuration (`/api/messaging/*`), relay linking and `/api/relay/*`.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_set, detail, env_value, json_body, profile_for, redact_key, require_method,
    set_env_values,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};

struct PlatformDef {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    docs_url: &'static str,
    env: &'static [(&'static str, bool)],
}

const PLATFORMS: &[PlatformDef] = &[
    PlatformDef {
        id: "telegram",
        name: "Telegram",
        description: "Telegram bot via BotFather.",
        docs_url: "https://core.telegram.org/bots",
        env: &[
            ("TELEGRAM_BOT_TOKEN", true),
            ("TELEGRAM_ALLOWED_USERS", false),
        ],
    },
    PlatformDef {
        id: "discord",
        name: "Discord",
        description: "Discord bot gateway.",
        docs_url: "https://discord.com/developers/docs",
        env: &[
            ("DISCORD_BOT_TOKEN", true),
            ("DISCORD_ALLOWED_USERS", false),
        ],
    },
    PlatformDef {
        id: "slack",
        name: "Slack",
        description: "Slack app with socket mode.",
        docs_url: "https://api.slack.com/",
        env: &[
            ("SLACK_BOT_TOKEN", true),
            ("SLACK_APP_TOKEN", true),
            ("SLACK_ALLOWED_USERS", false),
        ],
    },
    PlatformDef {
        id: "whatsapp",
        name: "WhatsApp",
        description: "WhatsApp bridge (bot or self-chat mode).",
        docs_url: "https://www.whatsapp.com/",
        env: &[("WHATSAPP_MODE", false), ("WHATSAPP_ALLOWED_USERS", false)],
    },
    PlatformDef {
        id: "signal",
        name: "Signal",
        description: "Signal messenger bridge.",
        docs_url: "https://signal.org/",
        env: &[
            ("SIGNAL_PHONE_NUMBER", true),
            ("SIGNAL_ALLOWED_USERS", false),
        ],
    },
    PlatformDef {
        id: "email",
        name: "Email",
        description: "IMAP/SMTP mailbox.",
        docs_url: "https://docs.python.org/3/library/email.html",
        env: &[
            ("EMAIL_ADDRESS", true),
            ("EMAIL_PASSWORD", true),
            ("EMAIL_IMAP_HOST", true),
            ("EMAIL_SMTP_HOST", true),
            ("EMAIL_ALLOWED_USERS", false),
        ],
    },
    PlatformDef {
        id: "matrix",
        name: "Matrix",
        description: "Matrix homeserver bot.",
        docs_url: "https://matrix.org/",
        env: &[
            ("MATRIX_HOMESERVER", true),
            ("MATRIX_ACCESS_TOKEN", true),
            ("MATRIX_USER_ID", true),
        ],
    },
    PlatformDef {
        id: "mattermost",
        name: "Mattermost",
        description: "Mattermost bot account.",
        docs_url: "https://mattermost.com/",
        env: &[("MATTERMOST_URL", true), ("MATTERMOST_TOKEN", true)],
    },
    PlatformDef {
        id: "teams",
        name: "Microsoft Teams",
        description: "Teams inbound webhook.",
        docs_url: "https://learn.microsoft.com/microsoftteams/",
        env: &[("TEAMS_APP_ID", true), ("TEAMS_APP_PASSWORD", true)],
    },
    PlatformDef {
        id: "twilio",
        name: "Twilio SMS",
        description: "Twilio SMS webhook.",
        docs_url: "https://www.twilio.com/docs",
        env: &[
            ("TWILIO_ACCOUNT_SID", true),
            ("TWILIO_AUTH_TOKEN", true),
            ("TWILIO_PHONE_NUMBER", true),
        ],
    },
    PlatformDef {
        id: "line",
        name: "LINE",
        description: "LINE Messaging API bot.",
        docs_url: "https://developers.line.biz/",
        env: &[
            ("LINE_CHANNEL_ACCESS_TOKEN", true),
            ("LINE_CHANNEL_SECRET", true),
        ],
    },
    PlatformDef {
        id: "feishu",
        name: "Feishu",
        description: "Feishu/Lark bot.",
        docs_url: "https://open.feishu.cn/",
        env: &[("FEISHU_APP_ID", true), ("FEISHU_APP_SECRET", true)],
    },
    PlatformDef {
        id: "dingtalk",
        name: "DingTalk",
        description: "DingTalk robot.",
        docs_url: "https://open.dingtalk.com/",
        env: &[
            ("DINGTALK_CLIENT_ID", true),
            ("DINGTALK_CLIENT_SECRET", true),
        ],
    },
    PlatformDef {
        id: "wecom",
        name: "WeCom",
        description: "WeCom bot.",
        docs_url: "https://developer.work.weixin.qq.com/",
        env: &[
            ("WECOM_CORP_ID", true),
            ("WECOM_CORP_SECRET", true),
            ("WECOM_AGENT_ID", true),
        ],
    },
    PlatformDef {
        id: "homeassistant",
        name: "Home Assistant",
        description: "Home Assistant conversation.",
        docs_url: "https://www.home-assistant.io/",
        env: &[("HOMEASSISTANT_URL", true), ("HOMEASSISTANT_TOKEN", true)],
    },
    PlatformDef {
        id: "api_server",
        name: "API Server",
        description: "OpenAI-compatible HTTP API.",
        docs_url: "",
        env: &[("API_SERVER_KEY", false)],
    },
    PlatformDef {
        id: "webhook",
        name: "Webhook",
        description: "Inbound webhook receiver.",
        docs_url: "",
        env: &[("WEBHOOK_TOKEN", false)],
    },
];

fn platform_def(id: &str) -> Option<&'static PlatformDef> {
    PLATFORMS.iter().find(|platform| platform.id == id)
}

fn platform_enabled(home: &ProfileHome, id: &str) -> bool {
    config_file(home)
        .get("platforms")
        .and_then(|platforms| platforms.get(id))
        .and_then(|platform| platform.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn signature(home: &ProfileHome) -> String {
    use std::hash::{Hash, Hasher};
    let values: Vec<Value> = PLATFORMS
        .iter()
        .map(|platform| {
            let states: Vec<Value> = platform
                .env
                .iter()
                .map(|(key, required)| {
                    json!({
                        "key": key,
                        "required": required,
                        "set": !env_value(home, key).unwrap_or_default().trim().is_empty(),
                    })
                })
                .collect();
            json!({
                "id": platform.id,
                "enabled": platform_enabled(home, platform.id),
                "env": states,
            })
        })
        .collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&values)
        .unwrap_or_default()
        .hash(&mut hasher);
    format!("{:016x}{}", hasher.finish(), values.len())
}

fn platform_payload(home: &ProfileHome, def: &PlatformDef) -> Value {
    let enabled = platform_enabled(home, def.id);
    let mut env_vars = Vec::new();
    let mut configured = true;
    for (key, required) in def.env {
        let value = env_value(home, key).unwrap_or_default();
        let is_set = !value.is_empty();
        if *required && !is_set {
            configured = false;
        }
        env_vars.push(json!({
            "key": key,
            "required": required,
            "is_set": is_set,
            "redacted_value": if is_set { redact_key(&value) } else { String::new() },
            "value": Value::Null,
            "is_list": false,
        }));
    }
    if def.env.iter().all(|(_, required)| !*required) && def.id == "whatsapp" {
        configured = true;
    }
    let state = if !enabled {
        "disabled"
    } else if !configured {
        "not_configured"
    } else {
        "gateway_stopped"
    };
    let mut payload = json!({
        "id": def.id,
        "name": def.name,
        "description": def.description,
        "docs_url": def.docs_url,
        "enabled": enabled,
        "configured": configured,
        "gateway_running": false,
        "state": state,
        "error_code": Value::Null,
        "error_message": Value::Null,
        "updated_at": Value::Null,
        "home_channel": Value::Null,
        "env_vars": env_vars,
        "disabled_by_relay": false,
        "relay_fronted": false,
        "relay_exclusive": false,
        "ingress_url": Value::Null,
    });
    if def.id == "whatsapp" {
        payload["whatsapp_setup"] = json!({
            "mode": env_value(home, "WHATSAPP_MODE").unwrap_or_default(),
            "allowed_users_set": !env_value(home, "WHATSAPP_ALLOWED_USERS").unwrap_or_default().trim().is_empty(),
            "home_channel_set": false,
        });
    }
    payload
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path.starts_with("/api/relay") {
        if let Err(response) = require_method(request, &["GET", "POST"]) {
            return Some(response);
        }
        return Some(detail(
            404,
            "Relay target is not configured for this profile.",
        ));
    }
    if !path.starts_with("/api/messaging/") {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    let rest = &path["/api/messaging/".len()..];
    match rest {
        "platforms" => Some(platforms_get(request, &profile)),
        "platforms/signature" => Some(signature_get(request, &profile)),
        "relay" => Some(relay_status(request, &profile)),
        "telegram/onboarding/start" => Some(telegram_start(request)),
        _ => {
            if let Some(tail) = rest.strip_prefix("platforms/") {
                Some(platform_route(request, &profile, tail))
            } else if let Some(name) = rest
                .strip_prefix("catalog/")
                .and_then(|value| value.strip_suffix("/install"))
            {
                Some(catalog_install(request, name))
            } else if let Some(platform) = rest.strip_prefix("relay/") {
                Some(relay_action(request, platform))
            } else if let Some(id) = rest.strip_prefix("telegram/onboarding/") {
                Some(telegram_onboarding_route(request, &profile, id))
            } else {
                None
            }
        }
    }
}

fn platforms_get(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let platforms: Vec<Value> = PLATFORMS
        .iter()
        .map(|def| platform_payload(home, def))
        .collect();
    Response::json(
        200,
        &json!({
            "signature": signature(home),
            "env_path": home.env_path().to_string_lossy(),
            "gateway_start_command": format!("hermes gateway start --profile {}", home.name),
            "platforms": platforms,
            "available": [],
        }),
    )
}

fn signature_get(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(200, &json!({"signature": signature(home)}))
}

fn platform_route(request: &Request, home: &ProfileHome, tail: &str) -> Response {
    let parts: Vec<&str> = tail.split('/').collect();
    let id = parts.first().copied().unwrap_or("");
    let Some(def) = platform_def(id) else {
        return detail(404, format!("Unknown platform: {id}"));
    };
    match parts.get(1).copied() {
        None => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let allowed: Vec<&str> = def.env.iter().map(|(key, _)| *key).collect();
            let mut set: Vec<(String, String)> = Vec::new();
            if let Some(env) = body.get("env").and_then(Value::as_object) {
                for (key, value) in env {
                    if !allowed.contains(&key.as_str()) {
                        return detail(400, format!("{key} is not configurable for {}", def.name));
                    }
                    if let Some(text) = value.as_str() {
                        if !text.is_empty() {
                            set.push((key.clone(), text.to_owned()));
                        }
                    }
                }
            }
            let clear: Vec<String> = body
                .get("clear_env")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !clear.is_empty() {
                set.retain(|(key, _)| !clear.contains(key));
            }
            if !set.is_empty() || !clear.is_empty() {
                if let Err(error) = set_env_values(&home.env_path(), &set, &clear) {
                    return detail(500, error);
                }
            }
            let mut enabled = platform_enabled(home, id);
            if let Some(value) = body.get("enabled").and_then(Value::as_bool) {
                enabled = value;
                if let Err(error) =
                    config_set(home, &format!("platforms.{id}.enabled"), json!(enabled))
                {
                    return detail(500, error);
                }
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "platform": id,
                    "hot_served": false,
                    "live": {
                        "applied": false,
                        "state": "gateway_stopped",
                        "detail": "Restart the gateway to apply channel changes.",
                    },
                    "enabled": enabled,
                }),
            )
        }
        Some("test") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let payload = platform_payload(home, def);
            let enabled = payload["enabled"].as_bool().unwrap_or(false);
            let configured = payload["configured"].as_bool().unwrap_or(false);
            let state = payload["state"].as_str().unwrap_or("disabled");
            if !enabled {
                Response::json(
                    200,
                    &json!({"ok": false, "state": state, "message": format!("{} is disabled. Enable it, then restart the gateway.", def.name)}),
                )
            } else if !configured {
                Response::json(
                    200,
                    &json!({"ok": false, "state": state, "message": "Platform setup is incomplete."}),
                )
            } else {
                Response::json(
                    200,
                    &json!({"ok": false, "state": state, "message": "Gateway is not running. Restart the gateway to connect this platform."}),
                )
            }
        }
        Some(_) => detail(404, "not found"),
    }
}

fn catalog_install(request: &Request, name: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    if platform_def(name).is_some() {
        return Response::json(
            200,
            &json!({"ok": true, "platforms": [name], "warnings": []}),
        );
    }
    Response::json(
        200,
        &json!({
            "ok": false,
            "error": format!("Unknown messaging platform catalog entry: {name}"),
            "install_command": format!("hermes plugins install {}", name),
            "platforms": [],
            "warnings": [],
        }),
    )
}

fn relay_status(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let cfg = config_file(home);
    let section = cfg
        .get("relay")
        .or_else(|| cfg.get("messaging").and_then(|m| m.get("relay")))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let enabled = section
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let links: Vec<Value> = section
        .get("links")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| match row {
                    Value::String(platform) => platform_def(platform).map(|def| {
                        json!({
                            "platform": def.id,
                            "enabled": platform_enabled(home, def.id),
                            "configured": platform_payload(home, def).get("configured").cloned().unwrap_or(json!(false)),
                        })
                    }),
                    Value::Object(_) => Some(row.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let platforms: Vec<Value> = PLATFORMS
        .iter()
        .filter(|def| matches!(def.id, "telegram" | "discord" | "slack"))
        .map(|def| {
            let payload = platform_payload(home, def);
            json!({
                "id": def.id,
                "name": def.name,
                "enabled": payload["enabled"],
                "configured": payload["configured"],
                "linked": links.iter().any(|link| link.get("platform").and_then(Value::as_str) == Some(def.id)),
            })
        })
        .collect();
    Response::json(
        200,
        &json!({
            "enabled": enabled,
            "account": section.get("account").cloned().unwrap_or(Value::Null),
            "links": links,
            "platforms": platforms,
        }),
    )
}

fn relay_action(request: &Request, tail: &str) -> Response {
    let parts: Vec<&str> = tail.split('/').collect();
    if parts.first() == Some(&"link") {
        if let Err(response) = require_method(request, &["GET"]) {
            return response;
        }
        return Response::json(
            503,
            &json!({"detail": {"code": "gateway_not_answering", "message": "The gateway did not answer. Make sure it is running and up to date: it holds the Team Gateway connection."}}),
        );
    }
    let platform = parts.first().copied().unwrap_or("");
    if !matches!(platform, "telegram" | "discord" | "slack") {
        return detail(404, format!("Unknown relay platform: {platform}"));
    }
    match (parts.get(1).copied(), request.method.as_str()) {
        (Some("link"), "POST") => Response::json(
            503,
            &json!({"detail": {"code": "gateway_not_answering", "message": "The gateway did not answer. Make sure it is running and up to date: it holds the Team Gateway connection."}}),
        ),
        (Some("accounts"), "DELETE") if parts.len() >= 3 => Response::json(
            503,
            &json!({"detail": {"code": "gateway_not_answering", "message": "The gateway did not answer. Make sure it is running and up to date: it holds the Team Gateway connection."}}),
        ),
        _ => detail(405, "Method Not Allowed"),
    }
}

fn telegram_start(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    detail(
        503,
        "Telegram onboarding requires the Hermes setup service (TELEGRAM_ONBOARDING_URL is not configured).",
    )
}

fn telegram_onboarding_route(request: &Request, _home: &ProfileHome, tail: &str) -> Response {
    let parts: Vec<&str> = tail.split('/').collect();
    let pairing_id = parts.first().copied().unwrap_or("");
    if pairing_id.is_empty() {
        return detail(404, "Telegram setup session not found.");
    }
    if parts.get(1) == Some(&"apply") {
        if let Err(response) = require_method(request, &["POST"]) {
            return response;
        }
        return detail(404, "Telegram setup session not found.");
    }
    match request.method.as_str() {
        "GET" | "HEAD" => detail(404, "Telegram setup session not found."),
        "DELETE" => Response::json(200, &json!({"ok": true})),
        _ => detail(405, "Method Not Allowed"),
    }
}
