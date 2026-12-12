//! Production-dispatch tests for the `desktop_project` lane. Fixtures use a
//! temp profile home; no real profile or desktop session is involved.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-project-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn call(runtime: &ToolRuntime, tool: &str, args: Value) -> (DispatchStatus, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &args.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed)
}

#[test]
fn desktop_project_lists_empty_store_and_creates_idempotently() {
    let home = temp_home("create");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let (status, listed) = call(&runtime, "desktop_project", json!({"action": "list"}));
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert_eq!(listed["active_id"], Value::Null);
    assert_eq!(listed["projects"], json!([]));

    let folder = home.home.join("repo-one");
    let (status, created) = call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Repo One", "path": folder}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{created}");
    assert_eq!(created["success"], true);
    assert_eq!(created["slug"], "repo-one");
    assert_eq!(created["primary_path"], json!(folder.to_string_lossy()));

    // The folder already belongs to a project: reuse it, never duplicate.
    let (_, again) = call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Another Name", "path": folder}),
    );
    assert_eq!(again["id"], created["id"]);
    assert_eq!(again["slug"], "repo-one");

    let (_, listed) = call(&runtime, "desktop_project", json!({"action": "list"}));
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
    assert_eq!(listed["active_id"], Value::Null, "create must not switch");
}

#[test]
fn desktop_project_switch_sets_the_profile_pointer_and_reports_no_session_move() {
    let home = temp_home("switch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let folder = home.home.join("workspace");
    let (_, created) = call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Workspace", "path": folder}),
    );

    let (status, switched) = call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "workspace"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{switched}");
    assert_eq!(switched["success"], true);
    assert_eq!(switched["id"], created["id"]);
    assert_eq!(switched["moved"], false);
    assert_eq!(switched["not_moved_reason"], "no calling session");
    assert_eq!(switched["primary_path"], json!(folder.to_string_lossy()));

    let (_, listed) = call(&runtime, "desktop_project", json!({"action": "list"}));
    assert_eq!(listed["active_id"], created["id"]);
    assert_eq!(listed["projects"][0]["active"], true);
}

#[test]
fn desktop_project_switch_refuses_unknown_and_pathless_projects() {
    let home = temp_home("refusals");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let (status, missing) = call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "nope"}),
    );
    assert_eq!(
        status,
        DispatchStatus::Ok,
        "handler-shaped refusal: {missing}"
    );
    assert_eq!(missing["success"], false);
    assert!(missing["error"]
        .as_str()
        .unwrap()
        .contains("no project matching 'nope'"));

    let (_, created) = call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Pathless"}),
    );
    let (_, switched) = call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "pathless"}),
    );
    assert_eq!(switched["success"], true);
    assert_eq!(switched["moved"], false);
    assert_eq!(switched["not_moved_reason"], "project has no folder");
    // The active pointer still follows the oracle's CLI path.
    let (_, listed) = call(&runtime, "desktop_project", json!({"action": "list"}));
    assert_eq!(listed["active_id"], created["id"]);
}

#[test]
fn desktop_project_requires_a_bound_profile() {
    let runtime = ToolRuntime::production();
    let outcome = runtime.dispatch(DispatchRequest::new(
        "desktop_project",
        r#"{"action":"list"}"#,
    ));
    assert_ne!(outcome.status, DispatchStatus::Ok);
    assert!(
        outcome.content.contains("profile home is not bound"),
        "{}",
        outcome.content
    );
}

#[test]
fn desktop_project_rejects_an_unknown_action_shape() {
    let home = temp_home("action");
    let runtime = ToolRuntime::production_for_home(home);
    let outcome = runtime.dispatch(DispatchRequest::new(
        "desktop_project",
        r#"{"action":"delete"}"#,
    ));
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentRange));
}
