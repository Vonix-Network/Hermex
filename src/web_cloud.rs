//! Hermes Cloud machines/agents routes. Local Nous Portal support is removed; Hermex Router is
//! coming soon, so every route returns the typed signed-out payload without calling Nous.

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
    false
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
                    "portalBaseUrl": "",
                    "accounts": [],
                    "canDisconnect": false,
                    "comingSoon": true,
                    "routerName": "Hermex Router",
                    "self": {"machineId": null},
                }),
            );
        }
        if path == "/api/cloud/agents" {
            return Response::json(
                200,
                &json!({
                    "agents": [],
                    "orgs": [],
                    "comingSoon": true,
                    "routerName": "Hermex Router",
                    "note": "Hermex Router is coming soon. Local Nous Portal support has been removed; connect to a remote Hermes instance for Nous Portal and cloud machines.",
                }),
            );
        }
        return Response::json(
            401,
            &json!({"detail": {"code": "hermex_router_coming_soon", "message": "Hermex Router is coming soon. Local Nous Portal support has been removed; connect to a remote Hermes instance for Nous Portal."}}),
        );
    }
    let _ = (request, path);
    detail(
        503,
        "Hermes Cloud API access is not available in this build; use the Hermes Cloud portal or CLI.",
    )
}
