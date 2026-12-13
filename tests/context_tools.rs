//! Production-dispatch tests for the execution-context tools (`clarify`,
//! `delegate_task`) and the persisted reaction tool (`react_to_message`).

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::tools::{
    DispatchOutcome, DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-context-{label}-{}-{n}", std::process::id()));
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

fn dispatch(runtime: &ToolRuntime, tool: &str, args: Value) -> DispatchOutcome {
    runtime.dispatch(DispatchRequest::new(tool, &args.to_string()))
}

fn text(outcome: &DispatchOutcome) -> String {
    outcome.content.clone()
}

fn payload(outcome: &DispatchOutcome) -> Value {
    serde_json::from_str(&outcome.content).unwrap_or(Value::Null)
}

#[test]
fn clarify_validates_then_fails_closed_without_a_ui_callback() {
    let home = temp_home("clarify");
    let runtime = ToolRuntime::production_for_home(home);

    let valid = dispatch(
        &runtime,
        "clarify",
        json!({"questions": [{"question": "Which one?", "choices": ["A", "B"]}]}),
    );
    assert_eq!(valid.status, DispatchStatus::Rejected, "{}", text(&valid));
    assert_eq!(valid.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&valid).contains("catalogued but not implemented"),
        "{}",
        text(&valid)
    );

    let empty = dispatch(&runtime, "clarify", json!({"questions": []}));
    assert_eq!(empty.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&empty).contains("catalogued but not implemented"),
        "{}",
        text(&empty)
    );

    let too_many = dispatch(
        &runtime,
        "clarify",
        json!({"questions": (0..6).map(|i| json!({"question": format!("q{i}")})).collect::<Vec<_>>() }),
    );
    assert_eq!(too_many.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&too_many).contains("catalogued but not implemented"),
        "{}",
        text(&too_many)
    );

    let blank = dispatch(
        &runtime,
        "clarify",
        json!({"questions": [{"question": "   "}]}),
    );
    assert_eq!(blank.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&blank).contains("catalogued but not implemented"),
        "{}",
        text(&blank)
    );

    let blank_choices = dispatch(
        &runtime,
        "clarify",
        json!({"questions": [{"question": "Pick", "choices": [" ", ""]}]}),
    );
    assert_eq!(blank_choices.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&blank_choices).contains("catalogued but not implemented"),
        "{}",
        text(&blank_choices)
    );

    let missing = dispatch(&runtime, "clarify", json!({}));
    assert_eq!(missing.status, DispatchStatus::Rejected);
    assert_eq!(missing.code, Some(ToolErrorCode::NotImplemented));
    assert!(
        text(&missing).contains("catalogued but not implemented"),
        "{}",
        text(&missing)
    );
}

#[test]
fn delegate_task_is_the_agent_loop_boundary_and_never_spawns() {
    let home = temp_home("delegate");
    let runtime = ToolRuntime::production_for_home(home);

    for args in [
        json!({}),
        json!({"tasks": [{"goal": "Investigate the failing suite"}]}),
        json!({"goal": "Legacy single task"}),
    ] {
        let outcome = dispatch(&runtime, "delegate_task", args.clone());
        assert_eq!(
            outcome.status,
            DispatchStatus::Failed,
            "{args}: {}",
            text(&outcome)
        );
        assert_eq!(outcome.code, Some(ToolErrorCode::HandlerError));
        assert!(
            text(&outcome).contains("delegate_task requires a parent agent context."),
            "{args}: {}",
            text(&outcome)
        );
    }

    let unknown_action = dispatch(&runtime, "delegate_task", json!({"action": "spawn_all"}));
    assert_eq!(unknown_action.status, DispatchStatus::Rejected);
    assert_eq!(unknown_action.code, Some(ToolErrorCode::ArgumentRange));

    let unknown_argument = dispatch(&runtime, "delegate_task", json!({"nope": true}));
    assert_eq!(unknown_argument.status, DispatchStatus::Rejected);
    assert_eq!(unknown_argument.code, Some(ToolErrorCode::UnknownArgument));
}

#[test]
fn react_to_message_persists_agent_reactions_in_the_profile() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // One test owns these two process env variables; no other test binary
    // reads them, so no cross-test env mutation is possible.
    std::env::remove_var("HERMES_SESSION_KEY");
    std::env::remove_var("HERMES_SESSION_ID");

    let home = temp_home("react");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let no_session = dispatch(&runtime, "react_to_message", json!({"emoji": "❤️"}));
    assert_eq!(no_session.status, DispatchStatus::Failed);
    assert!(
        text(&no_session).contains("No active session"),
        "{}",
        text(&no_session)
    );

    let store = SessionStore::open(&home).unwrap();
    let session = store.create_session("default", "fixture", None).unwrap();
    store
        .append_message(&session, "assistant", "hello")
        .unwrap();
    std::env::set_var("HERMES_SESSION_ID", &session);

    let no_user = dispatch(&runtime, "react_to_message", json!({"emoji": "❤️"}));
    assert_eq!(no_user.status, DispatchStatus::Failed);
    assert!(
        text(&no_user).contains("No user message to react to yet."),
        "{}",
        text(&no_user)
    );

    store
        .append_message(&session, "user", "first report")
        .unwrap();
    store
        .append_message(&session, "user", "second report")
        .unwrap();
    let rows = store.read_messages(&session).unwrap();
    let user_rows = rows
        .iter()
        .filter(|row| row.role == "user")
        .map(|row| row.id)
        .collect::<Vec<_>>();
    assert_eq!(user_rows.len(), 2);

    let latest = dispatch(&runtime, "react_to_message", json!({"emoji": " ❤️ "}));
    assert_eq!(latest.status, DispatchStatus::Ok, "{}", text(&latest));
    let latest_payload = payload(&latest);
    assert_eq!(latest_payload["success"], true);
    assert_eq!(latest_payload["row_id"], user_rows[1]);
    assert_eq!(latest_payload["reactions"][0]["emoji"], "❤️");
    assert_eq!(latest_payload["reactions"][0]["author"], "agent");

    // The same emoji again is the oracle's retract gesture.
    let retracted = dispatch(&runtime, "react_to_message", json!({"emoji": "❤️"}));
    assert_eq!(retracted.status, DispatchStatus::Ok);
    assert_eq!(payload(&retracted)["reactions"], json!([]));

    // A different emoji replaces the agent's one reaction.
    let replaced = dispatch(&runtime, "react_to_message", json!({"emoji": "👍"}));
    assert_eq!(replaced.status, DispatchStatus::Ok, "{}", text(&replaced));
    assert_eq!(
        payload(&replaced)["reactions"][0]["emoji"],
        "👍",
        "{}",
        text(&replaced)
    );

    let earlier = dispatch(
        &runtime,
        "react_to_message",
        json!({"emoji": "😂", "messages_back": 1}),
    );
    assert_eq!(payload(&earlier)["row_id"], user_rows[0]);

    let foreign = dispatch(
        &runtime,
        "react_to_message",
        json!({"emoji": "😂", "message_row_id": 999999}),
    );
    assert_eq!(foreign.status, DispatchStatus::Failed);
    assert!(
        text(&foreign).contains("is not part of this conversation"),
        "{}",
        text(&foreign)
    );

    // The explicit row path works and an empty emoji retracts it.
    let explicit = dispatch(
        &runtime,
        "react_to_message",
        json!({"emoji": "🔥", "message_row_id": user_rows[0]}),
    );
    assert_eq!(explicit.status, DispatchStatus::Ok);
    assert_eq!(payload(&explicit)["reactions"][0]["emoji"], "🔥");
    let cleared = dispatch(
        &runtime,
        "react_to_message",
        json!({"emoji": "", "message_row_id": user_rows[0]}),
    );
    assert_eq!(payload(&cleared)["reactions"], json!([]));

    std::env::remove_var("HERMES_SESSION_ID");
}

#[test]
fn react_to_message_fails_closed_without_a_session() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::remove_var("HERMES_SESSION_KEY");
    std::env::remove_var("HERMES_SESSION_ID");
    let runtime = ToolRuntime::production();
    let outcome = dispatch(&runtime, "react_to_message", json!({"emoji": "❤️"}));
    assert_ne!(outcome.status, DispatchStatus::Ok);
    // The session check runs first, exactly like the oracle.
    assert!(
        outcome.content.contains("No active session"),
        "{}",
        outcome.content
    );
}
