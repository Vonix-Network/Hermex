//! Hermes Cloud machines/agents routes. Without a Nous login every route returns the
//! typed signed-out payload the desktop expects instead of an empty or undefined body.

use crate::home::ProfileHome;
use crate::web_common::{detail, require_method};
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
    let _ = (request, path);
    detail(
        503,
        "Hermes Cloud API access is not available in this build; use the Hermes Cloud portal or CLI.",
    )
}
