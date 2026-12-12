//! Production-dispatch tests for the desktop-bridge lane. Fixtures use a
//! temp profile home bound via `ToolRuntime::production_for_home`; no real
//! profile, env mutation, or desktop host is involved.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-desktop-{label}-{}-{n}", std::process::id()));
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
fn set_theme_persists_headless_state_and_reports_not_applied() {
    let home = temp_home("theme");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let (status, out) = call(
        &runtime,
        "set_theme",
        json!({"accent":"#112233","mode":"dark"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "set_theme: {out}");
    assert_eq!(
        out["surface"],
        json!("headless_cli_state"),
        "surface: {out}"
    );
    assert_eq!(
        out["applied_to_desktop_ui"],
        json!(false),
        "honest flag: {out}"
    );

    let state_path = home.home.join("desktop-bridge/state.json");
    let state = std::fs::read_to_string(&state_path).expect("state persisted");
    assert!(state.contains("112233"), "persisted accent: {state}");
    assert!(state.contains("dark"), "persisted mode: {state}");
}

#[test]
fn set_theme_picker_without_host_fails_closed() {
    let home = temp_home("picker");
    let runtime = ToolRuntime::production_for_home(home);
    let (status, out) = call(&runtime, "set_theme", json!({"picker":"accent"}));
    let text = out.to_string();
    assert!(
        status != DispatchStatus::Ok
            || out["success"] == json!(false)
            || text.contains("unsupported_host"),
        "picker must not fake success: {out}"
    );
}

#[test]
fn show_tip_records_state_headless() {
    let home = temp_home("tip");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let (status, out) = call(
        &runtime,
        "show_tip",
        json!({"text":"look here","selector":"chat pane"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "show_tip: {out}");
    assert_eq!(
        out["surface"],
        json!("headless_cli_state"),
        "surface: {out}"
    );
    assert_eq!(
        out["shown_in_desktop_ui"],
        json!(false),
        "honest flag: {out}"
    );

    let state = std::fs::read_to_string(home.home.join("desktop-bridge/state.json"))
        .expect("tip persisted");
    assert!(state.contains("look here"), "persisted tip: {state}");
}

#[test]
fn desktop_preview_open_close_file_read_against_state() {
    let home = temp_home("preview");
    let runtime = ToolRuntime::production_for_home(home);
    let page = std::env::temp_dir().join(format!("rume-preview-page-{}.html", std::process::id()));
    std::fs::write(&page, "<html><body>hi</body></html>").unwrap();
    let url = page.to_string_lossy().into_owned();

    let (status, out) = call(
        &runtime,
        "desktop_preview",
        json!({"action":"open","url":url}),
    );
    assert_eq!(status, DispatchStatus::Ok, "open: {out}");
    assert_eq!(
        out["surface"],
        json!("headless_cli_state"),
        "open surface: {out}"
    );

    let (status, out) = call(
        &runtime,
        "desktop_preview",
        json!({"action":"read","url":url}),
    );
    assert_eq!(status, DispatchStatus::Ok, "read file tab: {out}");
    let text = out.to_string();
    assert!(
        text.contains("page") || text.contains("identity") || text.contains("file"),
        "identity-only read: {out}"
    );

    let (status, out) = call(&runtime, "desktop_preview", json!({"action":"close"}));
    assert_eq!(status, DispatchStatus::Ok, "close: {out}");
    let _ = std::fs::remove_file(&page);
}

#[test]
fn host_required_tools_fail_closed_without_host() {
    let home = temp_home("host");
    let runtime = ToolRuntime::production_for_home(home);

    let cases: Vec<(&str, Value)> = vec![
        ("focus_pane", json!({"pane":"chat"})),
        ("gui_tour", json!({"action":"targets"})),
        ("read_terminal", json!({})),
        ("read_window_below", json!({})),
        ("close_terminal", json!({"process_id":"proc_1"})),
        ("annotate_preview", json!({"action":"add","ref":"e1"})),
        ("drive_preview", json!({"action":"elements"})),
    ];
    for (tool, args) in cases {
        let (status, out) = call(&runtime, tool, args);
        let text = out.to_string();
        assert!(
            status != DispatchStatus::Ok
                || out["success"] == json!(false)
                || text.contains("unsupported_host"),
            "{tool} must fail closed without a host: status={status:?} out={out}"
        );
        assert!(
            !text.contains("\"success\":true"),
            "{tool} must not synthesize success: {out}"
        );
    }
}

#[test]
fn computer_use_validates_coordinates_then_fails_closed() {
    let home = temp_home("cu");
    let runtime = ToolRuntime::production_for_home(home);

    let (status, out) = call(
        &runtime,
        "computer_use",
        json!({"action":"click","coordinate":[1]}),
    );
    assert_ne!(status, DispatchStatus::Ok, "bad coords rejected: {out}");

    let (status, out) = call(
        &runtime,
        "computer_use",
        json!({"action":"click","coordinate":[10,20]}),
    );
    let text = out.to_string();
    assert!(
        status != DispatchStatus::Ok
            || out["success"] == json!(false)
            || text.contains("unsupported_host"),
        "valid call without host must fail closed: {out}"
    );
}
