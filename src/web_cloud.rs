//! Hermes Cloud machines/agents routes. Without a Nous login every route returns the
//! typed signed-out payload the desktop expects instead of an empty or undefined body.

use crate::home::ProfileHome;
use crate::web_common::{detail, json_body, require_method};
use crate::web_server::{Request, Response};
use serde_json::json;

pub fn handle(request: &Request, _home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path != "/api/cloud/machines"
        && !path.starts_with("/api/cloud/machines/")
        && path != "/api/cloud/agents"
        && !path.starts_with("/api/cloud/agents/")
    {
        return None;
    }
    Some(route(request, path))
}

fn signed_in() -> bool {
    std::env::var("NOUS_API_KEY").is_ok_and(|key| !key.trim().is_empty())
}

fn route(request: &Request, path: &str) -> Response {
    if let Err(response) = require_method(request, &["GET", "POST", "HEAD"]) {
        return response;
    }
    if !signed_in() {
        if path == "/api/cloud/machines" {
            return Response::json(
                200,
                &json!({
                    "portalBaseUrl": "https://portal.nousresearch.com",
                    "accounts": [],
                    "canDisconnect": true,
                    "self": {"machineId": null},
                }),
            );
        }
        if path == "/api/cloud/agents" {
            return Response::json(200, &json!({"agents": [], "orgs": []}));
        }
        return Response::json(
            401,
            &json!({"detail": {"code": "nous_sign_in_required", "message": "Sign in with Nous to use Hermes Cloud."}}),
        );
    }
    match path {
        "/api/cloud/machines" => Response::json(
            200,
            &json!({
                "portalBaseUrl": "https://portal.nousresearch.com",
                "accounts": [],
                "canDisconnect": true,
                "self": {"machineId": null},
            }),
        ),
        "/api/cloud/machines/refresh" => {
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let account_id = body
                .get("accountId")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            Response::json(
                200,
                &json!({
                    "account": account_id,
                    "machines": [],
                    "state": "idle",
                    "error": null,
                    "errorCode": null,
                    "listedAt": null,
                }),
            )
        }
        "/api/cloud/agents" => Response::json(200, &json!({"agents": [], "orgs": []})),
        _ if path.starts_with("/api/cloud/agents/") => {
            let tail = &path["/api/cloud/agents/".len()..];
            let parts: Vec<&str> = tail.split('/').collect();
            let id = parts.first().copied().unwrap_or("");
            if id.is_empty() {
                return detail(400, "agent id is required");
            }
            match parts.get(1).copied() {
                Some("start") => Response::json(
                    200,
                    &json!({"ok": true, "agent_id": id, "state": "starting"}),
                ),
                Some("connect") => {
                    detail(502, "The cloud agent did not answer the connect request.")
                }
                Some("token") => Response::json(200, &json!({"token": null, "expires_at": null})),
                _ => detail(404, "not found"),
            }
        }
        _ => detail(404, "not found"),
    }
}
