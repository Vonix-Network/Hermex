//! v1.0.4 parity witnesses for L6-10 (todo/kanban) and L6-11 (delegate).
//!
//! Every assertion enters through production dispatch or the public
//! delegate registry/scheduler API; no oracle import, no process spawn, no
//! network.

use hermes_agent_rs::delegate::{
    register_live_subagent, register_session_lineage, remove_subagent_record, report_result_entry,
    DelegateError, DelegateLimits, DelegateScheduler, LiveSubagent, ParentScope, SubagentExecutor,
    TaskOutcome, TaskReport, TaskSpec, TaskStatus, TaskUsage,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    CancelToken, DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("rume-parity-{label}-{}-{n}", std::process::id()));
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

fn call_with_session(
    rt: &ToolRuntime,
    tool: &str,
    args: Value,
    session: Option<&str>,
) -> (DispatchStatus, Option<ToolErrorCode>, Value) {
    let raw = args.to_string();
    let mut request = DispatchRequest::new(tool, &raw);
    if let Some(session) = session {
        request = request.session(session);
    }
    let outcome = rt.dispatch(request);
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, outcome.code, parsed)
}

fn call(rt: &ToolRuntime, tool: &str, args: Value) -> (DispatchStatus, Value) {
    let (status, _, payload) = call_with_session(rt, tool, args, None);
    (status, payload)
}

fn unique(label: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{label}-{}-{n}", std::process::id())
}

fn create_ok(rt: &ToolRuntime, title: &str, extra: Value) -> String {
    let mut args = json!({"title": title, "assignee": "worker"});
    if let (Value::Object(base), Value::Object(extra)) = (&mut args, extra) {
        base.extend(extra);
    }
    let (status, out) = call(rt, "kanban_create", args);
    assert_eq!(status, DispatchStatus::Ok, "create {title}: {out}");
    out["task_id"].as_str().unwrap().to_owned()
}

// ── L6-10 todo ────────────────────────────────────────────────────────────

#[test]
fn todo_nested_parents_cycle_repair_and_merge_rollback() {
    let rt = runtime(temp_home("todo-parents"));

    let (status, out) = call(
        &rt,
        "todo_list",
        json!({
            "todos": [
                {"id": "a", "content": "root", "status": "pending", "parent": "b"},
                {"id": "b", "content": "child", "status": "in_progress", "parent": "a"},
                {"id": "c", "content": "done", "status": "completed", "parent": "b"}
            ]
        }),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let items = out["todos"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    // The first cycle edge (`a` -> `b`) is removed; `b` stays under `a`.
    assert!(items[0].get("parent").is_none(), "{out}");
    assert_eq!(items[1]["parent"], "a");
    assert_eq!(items[2]["parent"], "b");
    let revision = out["revision"].as_u64().unwrap();
    assert_eq!(revision, 1);

    // A rejected merge leaves both list and revision untouched.
    let (status, code, err) = call_with_session(
        &rt,
        "todo_list",
        json!({
            "merge": true,
            "todos": [
                {"id": "a", "content": "mutated", "status": "completed"},
                {"id": "new", "content": "   ", "status": "pending"}
            ]
        }),
        None,
    );
    assert_eq!(status, DispatchStatus::Failed, "{err}");
    assert_eq!(code, Some(ToolErrorCode::HandlerError));
    assert!(err["error"]
        .as_str()
        .unwrap()
        .contains("has empty or missing content"));

    let (status, after) = call(&rt, "todo_list", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{after}");
    assert_eq!(after["revision"], revision);
    assert_eq!(after["todos"][0]["content"], "root");
    assert_eq!(after["todos"].as_array().unwrap().len(), 3);
}

#[test]
fn todo_invalid_top_level_types_are_rejected_before_mutation() {
    let rt = runtime(temp_home("todo-invalid"));
    for (value, expected) in [
        (json!("not-a-list"), "str"),
        (json!({"id": "1"}), "dict"),
        (json!(false), "bool"),
        (json!(7), "int"),
    ] {
        let (status, code, out) =
            call_with_session(&rt, "todo_list", json!({"todos": value}), None);
        assert_eq!(status, DispatchStatus::Rejected, "{out}");
        assert_eq!(code, Some(ToolErrorCode::ArgumentType), "{out}");
        let _ = expected;
    }
    let (_, state) = call(&rt, "todo_list", json!({}));
    assert_eq!(state["revision"], 0);
    assert_eq!(state["todos"], json!([]));
}

#[test]
fn todo_merge_by_id_updates_keeps_order_and_adds_new() {
    let rt = runtime(temp_home("todo-merge"));
    let (status, out) = call(
        &rt,
        "todo_list",
        json!({
            "todos": [
                {"id": "one", "content": "first", "status": "pending"},
                {"id": "two", "content": "second", "status": "pending"}
            ]
        }),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let (status, out) = call(
        &rt,
        "todo_list",
        json!({
            "merge": true,
            "todos": [
                {"id": "one", "content": "first updated", "status": "in_progress"},
                {"id": "three", "content": "third", "status": "pending", "parent": "one"}
            ]
        }),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let todos = out["todos"].as_array().unwrap();
    assert_eq!(todos.len(), 3);
    assert_eq!(todos[0]["id"], "one");
    assert_eq!(todos[0]["content"], "first updated");
    assert_eq!(todos[0]["status"], "in_progress");
    assert_eq!(todos[1]["id"], "two");
    assert_eq!(todos[2]["id"], "three");
    assert_eq!(todos[2]["parent"], "one");
    assert_eq!(out["revision"], 2);
}

// ── L6-10 kanban schemas and list semantics ────────────────────────────────

fn definition(rt: &ToolRuntime, name: &str) -> Value {
    rt.definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == name)
        .unwrap_or_else(|| panic!("{name} definition is served"))
}

#[test]
fn kanban_list_schema_matches_v104_defaults_and_status_enum() {
    let rt = runtime(temp_home("kanban-schema"));
    let def = definition(&rt, "kanban_list");
    let props = &def["function"]["parameters"]["properties"];
    let statuses: Vec<&str> = props["status"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        vec![
            "triage",
            "todo",
            "scheduled",
            "ready",
            "running",
            "blocked",
            "review",
            "done",
            "archived"
        ]
    );
    assert_eq!(props["include_archived"]["default"], false);
    assert_eq!(props["limit"]["default"], 50);
    assert_eq!(props["limit"]["maximum"], 200);

    let create = definition(&rt, "kanban_create");
    let cprops = &create["function"]["parameters"]["properties"];
    assert_eq!(cprops["goal_mode"]["default"], false);
    assert_eq!(cprops["completion_contract"]["default"], "local-only");
    assert_eq!(cprops["initial_status"]["default"], "running");
    assert_eq!(
        cprops["initial_status"]["enum"],
        json!(["running", "blocked"])
    );
    assert_eq!(
        cprops["workspace_kind"]["enum"],
        json!(["scratch", "worktree", "dir"])
    );
    // v1.0.3-only flags are no longer advertised.
    for removed in ["branch_name", "max_retries", "reasoning_effort"] {
        assert!(cprops.get(removed).is_none(), "{removed} still advertised");
    }
    // Handled compat args remain accepted to match the oracle registry.
    assert!(cprops.get("project_id").is_some());
    assert!(cprops.get("session_id").is_some());

    let attach = definition(&rt, "kanban_attach_url");
    assert!(attach["function"]["parameters"]["properties"]
        .get("title")
        .is_some());
}

#[test]
fn kanban_list_status_archived_and_default_exclusion() {
    let home = temp_home("kanban-archive");
    let rt = runtime(home.clone());
    let a = create_ok(&rt, "active", json!({}));
    let b = create_ok(&rt, "archived", json!({}));
    let conn = rusqlite::Connection::open(home.home.join("kanban.db")).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        rusqlite::params![b],
    )
    .unwrap();

    // status='archived' returns archived rows even with include_archived=false.
    let (status, out) = call(&rt, "kanban_list", json!({"status": "archived"}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 1, "{out}");
    assert_eq!(out["tasks"][0]["id"], b);

    // Default list omits archived cards.
    let (status, out) = call(&rt, "kanban_list", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 1, "{out}");
    assert_eq!(out["tasks"][0]["id"], a);

    // include_archived=true returns both.
    let (status, out) = call(&rt, "kanban_list", json!({"include_archived": true}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 2, "{out}");
}

#[test]
fn kanban_create_and_list_canonicalize_assignee() {
    let rt = runtime(temp_home("kanban-assignee"));
    let (status, out) = call(
        &rt,
        "kanban_create",
        json!({"title": "canonical", "assignee": "  Dev-Team  "}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");

    let (status, out) = call(&rt, "kanban_list", json!({"assignee": "DEV-TEAM"}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 1, "{out}");
    assert_eq!(out["tasks"][0]["assignee"], "dev-team");

    let (status, out) = call(&rt, "kanban_list", json!({"assignee": "other"}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 0, "{out}");
}

#[test]
fn kanban_list_limit_defaults_truncation_and_range() {
    let home = temp_home("kanban-limit");
    let rt = runtime(home.clone());
    let low = create_ok(&rt, "low", json!({"priority": 1}));
    let high = create_ok(&rt, "high", json!({"priority": 10}));
    let mid = create_ok(&rt, "mid", json!({"priority": 5}));

    // Wait-free: default limit is 50; explicit limit=2 truncates.
    let (status, out) = call(&rt, "kanban_list", json!({"limit": 2}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 2, "{out}");
    assert_eq!(out["truncated"], true, "{out}");
    assert_eq!(out["tasks"][0]["id"], high);
    assert_eq!(out["tasks"][1]["id"], mid);
    assert!(out["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["id"] != low));

    let (status, code, out) = call_with_session(&rt, "kanban_list", json!({"limit": 201}), None);
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(
        matches!(code, Some(ToolErrorCode::ArgumentRange)),
        "unexpected code {code:?}: {out}"
    );
}

#[test]
fn kanban_create_rejects_removed_arguments_before_mutation() {
    let rt = runtime(temp_home("kanban-create"));
    for removed in ["branch_name", "max_retries", "reasoning_effort"] {
        let (status, code, out) = call_with_session(
            &rt,
            "kanban_create",
            json!({"title": "x", "assignee": "w", removed: "value"}),
            None,
        );
        assert_eq!(status, DispatchStatus::Rejected, "{removed}: {out}");
        assert_eq!(
            code,
            Some(ToolErrorCode::UnknownArgument),
            "{removed}: {out}"
        );
    }
    let (status, out) = call(&rt, "kanban_list", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["count"], 0, "{out}");
}

#[test]
fn kanban_attach_url_accepts_compat_title_alias() {
    let rt = runtime(temp_home("kanban-attach"));
    // Unknown compatibility arg must not be the rejection reason; a missing
    // task fails inside the handler after the schema accepted `title`.
    let (_status, code, out) = call_with_session(
        &rt,
        "kanban_attach_url",
        json!({"task_id": "t_missing", "url": "https://example.invalid/x.png", "title": "shot.png"}),
        None,
    );
    assert_ne!(code, Some(ToolErrorCode::UnknownArgument), "{out}");
    assert!(
        out["error"].as_str().unwrap_or("").contains("t_missing"),
        "{out}"
    );
}

// ── L6-11 delegate validation ─────────────────────────────────────────────

#[test]
fn delegate_batch_validation_errors_match_v104_texts() {
    let rt = runtime(temp_home("delegate-validation"));
    let session = unique("parent-validation");

    let cases: Vec<(Value, &str)> = vec![
        (
            json!({}),
            "No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...]",
        ),
        (
            json!({"tasks": [42]}),
            "Task 0 must be an object, got int.",
        ),
        (
            json!({"tasks": [{}]}),
            "Task 0 is missing a 'goal'.",
        ),
        (
            json!({"tasks": [{"goal": "TODO"}]}),
            "Task 0 has a placeholder goal ('TODO').",
        ),
        (
            json!({"tasks": [{"goal": "Implement feature"}, {"goal": "task 2"}]}),
            "Task 1 has a placeholder goal ('task 2').",
        ),
        (
            json!({"tasks": [{"goal": "Implement <feature_name> now"}]}),
            "Task 0 goal contains an unexpanded template marker ('<feature_name>').",
        ),
        (
            json!({"tasks": [{"goal": "Fix tests"}, {"goal": "Check linting"}]}),
            "Task 0 goal is too short ('Fix tests').",
        ),
        (
            json!({"tasks": [{"goal": "Inspect output_schema"}, {"output_schema": {}}]}),
            "Task 1 is missing a 'goal'.",
        ),
        (
            json!({"tasks": [{"goal": "Inspect schema", "output_schema": "[]"}]}),
            "Task 0 output_schema invalid: output_schema must be a JSON Schema object.",
        ),
        (
            json!({"tasks": [{"goal": "Inspect schema", "output_schema": "not json"}]}),
            "Task 0 output_schema invalid: output_schema must be a JSON Schema object, got a non-JSON string.",
        ),
        (
            json!({"tasks": [{"goal": "Inspect schema", "output_schema": 7}]}),
            "Task 0 output_schema invalid: output_schema must be a JSON Schema object, got int.",
        ),
        (
            json!({"tasks": [{"goal": "Look at images", "images": ["  "]}]}),
            "Task 0 'images' entries must be non-empty strings",
        ),
        (
            json!({"tasks": [{"goal": "Look at images", "images": 7}]}),
            "Task 0 'images' must be an array",
        ),
    ];
    for (args, expected) in cases {
        let (status, code, out) =
            call_with_session(&rt, "delegate_task", args.clone(), Some(&session));
        assert_eq!(status, DispatchStatus::Failed, "{args}: {out}");
        assert_eq!(code, Some(ToolErrorCode::HandlerError), "{args}: {out}");
        let message = out["error"].as_str().unwrap_or("");
        assert!(
            message.contains(expected),
            "args {args}: expected {expected:?} in {message:?}"
        );
    }

    // Legacy single goal remains accepted (batch-only gates do not apply).
    let (status, _, out) = call_with_session(
        &rt,
        "delegate_task",
        json!({"goal": "TODO"}),
        Some(&session),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{out}");
    if let Some(id) = results[0]["subagent_id"].as_str() {
        remove_subagent_record(id);
    }
}

#[test]
fn delegate_too_many_tasks_and_image_cap() {
    let rt = runtime(temp_home("delegate-caps"));
    let session = unique("parent-caps");

    let tasks: Vec<Value> = (0..11)
        .map(|i| json!({"goal": format!("Investigate subsystem number {i}")}))
        .collect();
    let (status, _, out) = call_with_session(
        &rt,
        "delegate_task",
        json!({"tasks": tasks}),
        Some(&session),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Too many tasks: 11 provided, but max_concurrent_children is 10."));

    let images: Vec<Value> = (0..9)
        .map(|i| json!(format!("/tmp/image-{i}.png")))
        .collect();
    let (status, _, out) = call_with_session(
        &rt,
        "delegate_task",
        json!({"tasks": [{"goal": "Inspect the screenshots", "images": images}]}),
        Some(&session),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Task 0 has 9 images; the per-task limit is 8."));
}

// ── L6-11 delegate control plane / ownership / results ─────────────────────

struct RecordingExecutor {
    runs: Mutex<Vec<Vec<(String, String)>>>,
}

impl RecordingExecutor {
    fn new() -> Self {
        Self {
            runs: Mutex::new(Vec::new()),
        }
    }

    fn history(&self, run: usize) -> Vec<(String, String)> {
        self.runs.lock().unwrap()[run].clone()
    }
}

impl SubagentExecutor for RecordingExecutor {
    fn run(&self, spec: &TaskSpec, _cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        let history: Vec<(String, String)> = spec
            .history()
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        self.runs.lock().unwrap().push(history);
        let summary = if spec.resumed_session_id().is_some() {
            "continued summary".to_owned()
        } else {
            "first summary".to_owned()
        };
        Ok(TaskOutcome {
            summary,
            artifacts: vec!["artifacts/report.txt".to_owned()],
            usage: TaskUsage {
                prompt_tokens: 3,
                completion_tokens: 2,
                ..TaskUsage::default()
            },
        })
    }
}

#[test]
fn delegate_spawn_list_continue_keeps_transcript_and_artifacts() {
    let rt = runtime(temp_home("delegate-continue"));
    let session = unique("parent-continue");
    let sid = unique("child-continue");
    let child_home = temp_home("delegate-continue-child");
    let executor = Arc::new(RecordingExecutor::new());
    let parent = ParentScope::new(&session, child_home.home.join("parent-root")).unwrap();
    let scheduler =
        DelegateScheduler::with_limits(parent, executor.clone(), DelegateLimits::default())
            .unwrap()
            .with_control_registry();

    let reports = scheduler
        .run(vec![
            TaskSpec::new(&sid, "Investigate the failing suite").with_context("repo context")
        ])
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].id, sid);
    assert_eq!(reports[0].status, TaskStatus::Completed);
    assert_eq!(reports[0].artifacts, vec!["artifacts/report.txt"]);

    let (status, _, listed) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "list"}),
        Some(&session),
    );
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert_eq!(listed["count"], 0, "{listed}");
    assert_eq!(
        listed["note"],
        "No live subagents right now. Children that already finished have delivered (or will deliver) their results as normal completion messages — there is nothing to steer or stop."
    );

    let (status, _, continued) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "continue", "subagent_id": sid, "message": "Follow up on findings"}),
        Some(&session),
    );
    assert_eq!(status, DispatchStatus::Ok, "{continued}");
    let results = continued["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{continued}");
    assert_eq!(results[0]["subagent_id"], sid);
    assert_eq!(results[0]["status"], "completed");
    assert_eq!(results[0]["summary"], "continued summary");
    assert_eq!(results[0]["artifacts"], json!(["artifacts/report.txt"]));
    assert!(results[0]["duration_seconds"].as_f64().unwrap() >= 0.0);
    assert!(continued["total_duration_seconds"].as_f64().unwrap() >= 0.0);

    // First run: empty history; continued run: initial user turn, finished
    // assistant summary, then the new user instruction.
    assert!(executor.history(0).is_empty());
    let second = executor.history(1);
    let roles: Vec<&str> = second.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "user"], "{second:?}");
    assert_eq!(
        second[0].1,
        "CONTEXT:\nrepo context\n\nTASK:\nInvestigate the failing suite"
    );
    assert_eq!(second[1].1, "first summary");
    assert_eq!(second[2].1, "Follow up on findings");

    remove_subagent_record(&sid);
}

#[test]
fn delegate_control_actions_enforce_ownership_and_notes() {
    let rt = runtime(temp_home("delegate-control"));
    let parent = unique("parent-control");
    let foreign = unique("parent-foreign");
    let sid = unique("child-live");
    let closed_sid = unique("child-closed");

    let mut record = LiveSubagent::new(&sid, &parent, "Inspect long process");
    record.model = Some("model-x".into());
    record.live_transcript = Some("/tmp/live.jsonl".into());
    let token = record.cancel.clone();
    register_live_subagent(record);

    let mut closed = LiveSubagent::new(&closed_sid, &parent, "Finishing child");
    closed.accepting_steer = false;
    register_live_subagent(closed);

    let (status, _, listed) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "list"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert_eq!(listed["count"], 2, "{listed}");
    let first = &listed["subagents"][0];
    assert_eq!(first["subagent_id"], sid, "{listed}");
    assert_eq!(first["goal"], "Inspect long process");
    assert_eq!(first["model"], "model-x");
    assert_eq!(first["status"], "running");
    assert_eq!(first["accepting_steer"], true);
    assert_eq!(first["live_transcript"], "/tmp/live.jsonl");
    assert!(first["running_seconds"].as_f64().unwrap() >= 0.0);

    // Another parent session cannot see or control these children.
    let (status, _, foreign_list) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "list"}),
        Some(&foreign),
    );
    assert_eq!(status, DispatchStatus::Ok, "{foreign_list}");
    assert_eq!(foreign_list["count"], 0);
    let (status, _, denied) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "stop", "subagent_id": sid}),
        Some(&foreign),
    );
    assert_eq!(status, DispatchStatus::Failed, "{denied}");
    assert_eq!(
        denied["error"],
        format!(
            "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
        )
    );
    assert!(!token.is_cancelled());

    // Steer validation order: id ownership/missing first, then non-empty message.
    let (status, _, missing_sid) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "steer", "message": "go"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{missing_sid}");
    assert_eq!(
        missing_sid["error"],
        "action='steer' requires subagent_id (from the spawn dispatch response or action='list')."
    );
    let (status, _, empty_msg) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "steer", "subagent_id": sid, "message": "   "}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{empty_msg}");
    assert_eq!(
        empty_msg["error"],
        "action='steer' requires a non-empty 'message' describing the course correction."
    );
    let (status, _, queued) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "steer", "subagent_id": sid, "message": "Check the logs first"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Ok, "{queued}");
    assert_eq!(queued["status"], "queued");
    assert_eq!(
        queued["note"],
        "Steering text queued. The subagent sees it as a user message after its current tool calls, which are never cut. If the child finishes before a delivery boundary remains, the text is reported back as missed_steer in its completion entry."
    );

    let (status, _, closed) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "steer", "subagent_id": closed_sid, "message": "late"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{closed}");
    assert_eq!(
        closed["error"],
        format!(
            "Subagent '{closed_sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up."
        )
    );

    let (status, _, stopping) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "stop", "subagent_id": sid}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Ok, "{stopping}");
    assert_eq!(stopping["status"], "interrupt_requested");
    assert_eq!(
        stopping["note"],
        "The subagent stops at its next iteration boundary (in-flight tool calls are asked to cancel). Its partial result still re-enters the conversation as a completion message — do not wait or poll."
    );
    assert!(token.is_cancelled());

    // Continue errors: required args -> running -> not found.
    let (status, _, required) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "continue", "subagent_id": sid}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{required}");
    assert_eq!(
        required["error"],
        "action='continue' requires subagent_id (a finished child of yours) and a non-empty 'message' (its next instruction)."
    );
    let (status, _, running) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "continue", "subagent_id": sid, "message": "next"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{running}");
    assert_eq!(
        running["error"],
        format!("Subagent '{sid}' is still running: use action='steer' to send it this message.")
    );
    let missing = unique("child-absent");
    let (status, _, not_found) = call_with_session(
        &rt,
        "delegate_task",
        json!({"action": "continue", "subagent_id": missing, "message": "next"}),
        Some(&parent),
    );
    assert_eq!(status, DispatchStatus::Failed, "{not_found}");
    assert_eq!(
        not_found["error"],
        format!(
            "No finished subagent '{missing}' in this conversation's spawn tree can be continued (unknown id, not yours, or no longer retained). Spawn a new task instead."
        )
    );

    remove_subagent_record(&sid);
    remove_subagent_record(&closed_sid);
}

#[test]
fn delegate_lineage_rotation_keeps_ownership() {
    let rt = runtime(temp_home("delegate-lineage"));
    let old = unique("session-old");
    let new = unique("session-new");
    let sid = unique("child-lineage");
    register_session_lineage(&old, &new);
    register_live_subagent(LiveSubagent::new(&sid, &old, "Owned before rotation"));

    let (status, _, listed) =
        call_with_session(&rt, "delegate_task", json!({"action": "list"}), Some(&new));
    assert_eq!(status, DispatchStatus::Ok, "{listed}");
    assert!(listed["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["subagent_id"] == sid));

    remove_subagent_record(&sid);
}

#[test]
fn delegate_report_result_entry_shape_is_stable() {
    let report = TaskReport {
        id: "sa-entry".into(),
        status: TaskStatus::Completed,
        summary: "finished".into(),
        artifacts: vec!["out/report.md".into()],
        error: None,
        usage: TaskUsage::default(),
        key: None,
        not_started: false,
        cancel_requested_by: None,
    };
    let entry = report_result_entry(3, &report, 1.25);
    assert_eq!(entry["task_index"], 3);
    assert_eq!(entry["subagent_id"], "sa-entry");
    assert_eq!(entry["status"], "completed");
    assert_eq!(entry["summary"], "finished");
    assert_eq!(entry["artifacts"], json!(["out/report.md"]));
    assert!(entry["error"].is_null());
    assert_eq!(entry["duration_seconds"], 1.25);
}
