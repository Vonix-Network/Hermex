//! Production-dispatch tests for the kanban board lane (all fifteen
//! `kanban_*` tools) over a temp profile home's `<home>/kanban.db`.
//! Fixtures never touch a real profile.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-kanban-lane-{label}-{}-{n}",
        std::process::id()
    ));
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

fn runtime(home: ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home)
}

fn call(rt: &ToolRuntime, tool: &str, args: Value) -> (DispatchStatus, Value) {
    let outcome = rt.dispatch(DispatchRequest::new(tool, &args.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed)
}

fn create_ok(rt: &ToolRuntime, title: &str, extra: Value) -> String {
    let mut args = json!({"title": title, "assignee": "worker"});
    if let Value::Object(m) = extra {
        if let Value::Object(ref mut base) = args {
            base.extend(m);
        }
    }
    let (status, out) = call(rt, "kanban_create", args);
    assert_eq!(status, DispatchStatus::Ok, "create {title}: {out}");
    assert_eq!(out["ok"], true, "create {title}: {out}");
    out["task_id"].as_str().unwrap().to_owned()
}

fn set_status(home: &ProfileHome, tid: &str, status: &str) {
    // Direct DB poke for states the dispatcher does not drive yet.
    let conn = rusqlite::Connection::open(home.home.join("kanban.db")).unwrap();
    conn.execute(
        "UPDATE tasks SET status = ?1, current_run_id = NULL WHERE id = ?2",
        rusqlite::params![status, tid],
    )
    .unwrap();
}

#[test]
fn create_defaults_ready_and_show_round_trips() {
    let rt = runtime(temp_home("show"));
    let tid = create_ok(&rt, "first task", json!({"body": "do the thing"}));
    let (status, shown) = call(&rt, "kanban_show", json!({"task_id": tid}));
    assert_eq!(status, DispatchStatus::Ok, "{shown}");
    assert_eq!(shown["task"]["title"], "first task");
    assert_eq!(shown["task"]["status"], "ready");
    assert_eq!(shown["task"]["assignee"], "worker");
    assert!(shown["worker_context"]
        .as_str()
        .unwrap()
        .contains("do the thing"));
}

#[test]
fn show_without_task_id_returns_guidance_not_error() {
    let rt = runtime(temp_home("guidance"));
    // Env-less session (no HERMES_KANBAN_TASK in the test process).
    std::env::remove_var("HERMES_KANBAN_TASK");
    let (status, out) = call(&rt, "kanban_show", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["current_task"], Value::Null);
    assert!(out["hint"].as_str().unwrap().contains("kanban_list"));
}

#[test]
fn create_requires_assignee_and_title() {
    let rt = runtime(temp_home("required"));
    let (status, out) = call(&rt, "kanban_create", json!({"title": "x"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    let (status, out) = call(&rt, "kanban_create", json!({"assignee": "w"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn parent_gates_child_and_promotion_flows_through_list() {
    let rt = runtime(temp_home("gate"));
    let parent = create_ok(&rt, "parent", json!({}));
    let child = create_ok(&rt, "child", json!({"parents": [parent]}));

    // Child is gated todo; list promotes nothing while the parent is ready.
    let (status, listed) = call(&rt, "kanban_list", json!({"status": "todo"}));
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["tasks"][0]["id"], child);

    // Complete the parent; the next list promotes the child to ready.
    let (status, done) = call(
        &rt,
        "kanban_complete",
        json!({"task_id": parent, "summary": "parent finished"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{done}");
    assert_eq!(done["ok"], true);

    let (status, listed) = call(&rt, "kanban_list", json!({"status": "ready"}));
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert!(listed["promoted"].as_i64().unwrap_or(0) >= 1, "{listed}");
    assert!(listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == child));
}

#[test]
fn complete_refuses_phantom_cards_without_mutating() {
    let rt = runtime(temp_home("phantom"));
    let tid = create_ok(&rt, "victim", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_complete",
        json!({"task_id": tid, "summary": "s", "created_cards": ["t_deadbeef"]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap_or("")
        .contains("created_cards do not exist"));
    let (_, shown) = call(&rt, "kanban_show", json!({"task_id": tid}));
    assert_eq!(shown["task"]["status"], "ready");
}

#[test]
fn complete_requires_evidence() {
    let rt = runtime(temp_home("evidence"));
    let tid = create_ok(&rt, "no evidence", json!({}));
    let (status, out) = call(&rt, "kanban_complete", json!({"task_id": tid}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    let (_, shown) = call(&rt, "kanban_show", json!({"task_id": tid}));
    assert_eq!(shown["task"]["status"], "ready");
}

#[test]
fn complete_refuses_unsatisfied_parents() {
    let rt = runtime(temp_home("unsat"));
    let parent = create_ok(&rt, "blocker", json!({}));
    let child = create_ok(&rt, "blocked child", json!({"parents": [parent]}));
    let (status, out) = call(
        &rt,
        "kanban_complete",
        json!({"task_id": child, "summary": "tried"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap_or("")
        .contains("unsatisfied parent"));
}

#[test]
fn block_dependency_with_satisfied_parents_rekinds_to_needs_input() {
    let rt = runtime(temp_home("rekind"));
    let tid = create_ok(&rt, "solo", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_block",
        json!({"task_id": tid, "reason": "waiting on nothing", "kind": "dependency"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "blocked");
    assert_eq!(out["block_kind"], "needs_input");
}

#[test]
fn block_kindless_and_unblock_round_trip() {
    let rt = runtime(temp_home("block"));
    let tid = create_ok(&rt, "blockable", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_block",
        json!({"task_id": tid, "reason": "need input"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "blocked");

    // Kind-less re-block of an already-blocked task is refused.
    let (status, out) = call(
        &rt,
        "kanban_block",
        json!({"task_id": tid, "reason": "again"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");

    let (status, out) = call(&rt, "kanban_unblock", json!({"task_id": tid}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "ready");
}

#[test]
fn goal_mode_blocks_refuse_wrong_kind_and_unallowed_paths() {
    let rt = runtime(temp_home("goal"));
    let tid = create_ok(&rt, "goal task", json!({"goal_mode": true}));
    let (status, out) = call(
        &rt,
        "kanban_block",
        json!({"task_id": tid, "reason": "x", "kind": "capability"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"].as_str().unwrap_or("").contains("goal_mode"));
    let (status, out) = call(
        &rt,
        "kanban_schedule",
        json!({"task_id": tid, "reason": "later"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn schedule_parses_until_and_lands_scheduled() {
    let rt = runtime(temp_home("schedule"));
    let tid = create_ok(&rt, "deferred", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_schedule",
        json!({"task_id": tid, "reason": "later", "until": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "scheduled");

    let tid2 = create_ok(&rt, "bad until", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_schedule",
        json!({"task_id": tid2, "reason": "x", "until": "not-a-date"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn review_flow_request_review_then_request_changes() {
    let rt = runtime(temp_home("review"));
    let tid = create_ok(&rt, "reviewable", json!({}));

    let (status, out) = call(
        &rt,
        "kanban_request_review",
        json!({"task_id": tid, "summary": "implemented; tests pass"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "review");

    let (status, out) = call(
        &rt,
        "kanban_request_changes",
        json!({"task_id": tid, "reason": "fix the edge case"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["status"], "ready");
    // Implementer is the bound profile ("default"), recorded at review time.
    assert_eq!(out["implementer"], "default");
}

#[test]
fn request_review_refuses_unknown_reviewer_profile() {
    let rt = runtime(temp_home("reviewer"));
    let tid = create_ok(&rt, "needs reviewer", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_request_review",
        json!({"task_id": tid, "summary": "s", "reviewer": "no-such-profile-xyz"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap_or("")
        .contains("not installed"));
}

#[test]
fn comment_requires_task_and_stays_authored_by_profile() {
    let rt = runtime(temp_home("comment"));
    let tid = create_ok(&rt, "commentable", json!({}));

    let (status, out) = call(&rt, "kanban_comment", json!({"body": "hi"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(
        out["error"].as_str().unwrap_or("").contains("task_id"),
        "{out}"
    );

    let (status, out) = call(
        &rt,
        "kanban_comment",
        json!({"task_id": tid, "body": "first note"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["ok"], true);

    let (_, shown) = call(&rt, "kanban_show", json!({"task_id": tid}));
    let comments = shown["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    // The bound profile authors it; there is no caller author argument.
    assert_eq!(comments[0]["author"], "default");
    assert_eq!(comments[0]["body"], "first note");
}

#[test]
fn attach_inline_and_list_round_trip() {
    let rt = runtime(temp_home("attach"));
    let tid = create_ok(&rt, "attachable", json!({}));
    // "hello kanban" in base64.
    let (status, out) = call(
        &rt,
        "kanban_attach",
        json!({
            "task_id": tid,
            "filename": "notes.txt",
            "content_base64": "aGVsbG8ga2FuYmFu",
            "content_type": "text/plain"
        }),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["size"], 12);

    let (status, out) = call(&rt, "kanban_attachments", json!({"task_id": tid}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let atts = out["attachments"].as_array().unwrap();
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0]["filename"], "notes.txt");
    assert_eq!(atts[0]["uploaded_by"], "agent");
}

#[test]
fn attach_rejects_invalid_base64() {
    let rt = runtime(temp_home("attachbad"));
    let tid = create_ok(&rt, "bad attach", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_attach",
        json!({"task_id": tid, "filename": "x.bin", "content_base64": "!!!not-base64!!!"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn heartbeat_requires_running_task() {
    let home = temp_home("heartbeat");
    let rt = runtime(home.clone());
    let tid = create_ok(&rt, "ready task", json!({}));
    let (status, out) = call(&rt, "kanban_heartbeat", json!({"task_id": tid}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"].as_str().unwrap_or("").contains("running"));

    set_status(&home, &tid, "running");
    let (status, out) = call(
        &rt,
        "kanban_heartbeat",
        json!({"task_id": tid, "note": "still working"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["ok"], true);
}

#[test]
fn link_cycle_and_self_link_refused() {
    let rt = runtime(temp_home("cycle"));
    let a = create_ok(&rt, "a", json!({}));
    let b = create_ok(&rt, "b", json!({}));

    let (status, out) = call(&rt, "kanban_link", json!({"parent_id": a, "child_id": a}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");

    let (status, out) = call(&rt, "kanban_link", json!({"parent_id": a, "child_id": b}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");

    let (status, out) = call(&rt, "kanban_link", json!({"parent_id": b, "child_id": a}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"].as_str().unwrap_or("").contains("cycle"));
}

#[test]
fn create_idempotency_key_returns_existing_task() {
    let rt = runtime(temp_home("idem"));
    let first = create_ok(&rt, "once", json!({"idempotency_key": "key-123"}));
    let second = create_ok(&rt, "once (retry)", json!({"idempotency_key": "key-123"}));
    assert_eq!(first, second);
}

#[test]
fn create_refuses_unknown_parent() {
    let rt = runtime(temp_home("badparent"));
    let (status, out) = call(
        &rt,
        "kanban_create",
        json!({"title": "orphan", "assignee": "w", "parents": ["t_00000000"]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap_or("")
        .contains("unknown parent"));
}

#[test]
fn list_truncation_and_limit_validation() {
    let rt = runtime(temp_home("limit"));
    for i in 0..3 {
        create_ok(&rt, &format!("task {i}"), json!({}));
    }
    let (status, out) = call(&rt, "kanban_list", json!({"limit": 2}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 2);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["next_limit"], 4);

    let (status, out) = call(&rt, "kanban_list", json!({"limit": 0}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn metadata_must_be_object() {
    let rt = runtime(temp_home("meta"));
    let tid = create_ok(&rt, "meta task", json!({}));
    let (status, out) = call(
        &rt,
        "kanban_complete",
        json!({"task_id": tid, "summary": "s", "metadata": "not-an-object"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
}

#[test]
fn unbound_runtime_fails_closed() {
    let rt = ToolRuntime::production();
    let (status, out) = call(&rt, "kanban_list", json!({}));
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(
        out["error"].as_str().unwrap_or("").contains("not bound"),
        "{out}"
    );
}
