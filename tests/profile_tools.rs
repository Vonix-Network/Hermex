//! Production-dispatch tests for the profile-backed lane: `memory`,
//! `skills_list`, `skill_view`, `skill_manage`, `session_search`.
//! All fixtures live in temp profile homes; no real profile is touched.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-profile-lane-{label}-{}-{n}",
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

fn call(runtime: &ToolRuntime, tool: &str, args: Value) -> (DispatchStatus, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &args.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed)
}

fn content_of(parsed: &Value) -> Value {
    // Handler results arrive either as a JSON string payload in `content`
    // (already parsed above when the handler returned JSON text) or as the
    // direct mapping. Accept both shapes.
    parsed.clone()
}

#[test]
fn memory_add_patch_remove_round_trip_and_replace_rejected() {
    let home = temp_home("memory");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let (status, out) = call(
        &runtime,
        "memory",
        json!({"target":"memory","operations":[{"action":"add","content":"user likes concise reports"}]}),
    );
    assert_eq!(status, DispatchStatus::Ok, "add: {out}");
    let body = content_of(&out);
    let text = body["content"].as_str().unwrap_or("");
    assert!(
        text.contains("concise reports") || body.to_string().contains("saved"),
        "add echoes: {body}"
    );

    let stored = std::fs::read_to_string(home.home.join("memories/MEMORY.md")).unwrap();
    assert!(stored.contains("concise reports"), "stored: {stored}");

    let (status, out) = call(
        &runtime,
        "memory",
        json!({"target":"memory","operations":[{"action":"patch","old_text":"concise","content":"evidence-backed concise"}]}),
    );
    assert_eq!(status, DispatchStatus::Ok, "patch: {out}");
    let stored = std::fs::read_to_string(home.home.join("memories/MEMORY.md")).unwrap();
    assert!(
        stored.contains("evidence-backed concise"),
        "patched: {stored}"
    );

    let (status, out) = call(
        &runtime,
        "memory",
        json!({"target":"memory","operations":[{"action":"replace","content":"x"}]}),
    );
    // 'replace' is rejected upstream-style; it may surface as handler error
    // or an error-shaped result. Either way nothing new is written.
    let after = std::fs::read_to_string(home.home.join("memories/MEMORY.md")).unwrap();
    assert_eq!(
        after, stored,
        "replace must not write: status={status:?} out={out}"
    );

    // Remove by the full stored entry text (whole-entry match semantics).
    let entry = stored
        .lines()
        .find(|line| line.contains("evidence-backed concise"))
        .unwrap()
        .trim()
        .to_owned();
    let (status, out) = call(
        &runtime,
        "memory",
        json!({"target":"memory","operations":[{"action":"remove","old_text":entry}]}),
    );
    assert_eq!(status, DispatchStatus::Ok, "remove: {out}");
    // The store refuses to empty itself via remove (legacy single-op is the
    // documented last-entry path). Accept either a fully removed entry or
    // the upstream refusal; the entry must not be silently corrupted.
    let stored = std::fs::read_to_string(home.home.join("memories/MEMORY.md")).unwrap();
    assert!(
        !stored.contains("evidence-backed concise") || out.to_string().contains("Refusing"),
        "removed or refused: {stored} out={out}"
    );
}

#[test]
fn memory_fails_closed_without_bound_home() {
    let runtime = ToolRuntime::production();
    let (status, out) = call(
        &runtime,
        "memory",
        json!({"target":"memory","operations":[{"action":"add","content":"x"}]}),
    );
    assert_ne!(
        status,
        DispatchStatus::Ok,
        "unbound runtime must fail closed: {out}"
    );
}

#[test]
fn skills_create_list_view_manage_round_trip() {
    let home = temp_home("skills");
    let runtime = ToolRuntime::production_for_home(home.clone());

    let skill_md =
        "---\nname: demo-skill\ndescription: A demo skill for tests\n---\n# Demo\nDo the thing.\n";
    let (status, out) = call(
        &runtime,
        "skill_manage",
        json!({"operations":[{"action":"create","name":"demo-skill","content":skill_md}]}),
    );
    assert_eq!(status, DispatchStatus::Ok, "create: {out}");

    let (status, out) = call(&runtime, "skills_list", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "list: {out}");
    assert!(out.to_string().contains("demo-skill"), "listed: {out}");

    let (status, out) = call(&runtime, "skill_view", json!({"name":"demo-skill"}));
    assert_eq!(status, DispatchStatus::Ok, "view: {out}");
    assert!(out.to_string().contains("Do the thing"), "viewed: {out}");

    // Traversal must be rejected and must not create anything outside.
    // Handlers report errors in-band (success:false) rather than failing
    // dispatch, matching upstream tool semantics; either way no content
    // outside the skills tree may be returned.
    let (status, out) = call(&runtime, "skill_view", json!({"name":"../../etc/passwd"}));
    assert!(
        status != DispatchStatus::Ok || out["success"] == json!(false),
        "traversal must be rejected: {out}"
    );
    assert!(
        !out.to_string().contains("root:"),
        "traversal must not leak file contents: {out}"
    );
}

#[test]
fn session_search_finds_seeded_messages_and_misses_cleanly() {
    let home = temp_home("search");
    let store = SessionStore::open(&home).unwrap();
    let session_id = "search-session-1";
    store
        .create_session_with_id(
            session_id,
            "default",
            "seed-model",
            Some("fixture"),
            1_700_000_000,
        )
        .unwrap();
    store
        .append_message(session_id, "user", "please summarise the zebra commit")
        .unwrap();
    store
        .append_message(session_id, "assistant", "here is the zebra summary")
        .unwrap();
    drop(store);

    let runtime = ToolRuntime::production_for_home(home);

    let (status, out) = call(&runtime, "session_search", json!({"query":"zebra"}));
    assert_eq!(status, DispatchStatus::Ok, "search: {out}");
    assert_eq!(out["count"], json!(2), "two hits: {out}");
    let first = &out["results"][0];
    assert_eq!(first["session_id"], json!(session_id));
    assert!(
        first["snippet"].as_str().unwrap_or("").contains("zebra"),
        "snippet: {first}"
    );

    let (status, out) = call(
        &runtime,
        "session_search",
        json!({"query":"nonexistent-term"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "miss: {out}");
    assert_eq!(out["count"], json!(0), "empty miss: {out}");
    assert_eq!(out["store_exists"], json!(true));
}

#[test]
fn session_search_on_missing_store_is_explicit_empty() {
    let home = temp_home("search-missing");
    let runtime = ToolRuntime::production_for_home(home);
    let (status, out) = call(&runtime, "session_search", json!({"query":"anything"}));
    assert_eq!(status, DispatchStatus::Ok, "missing store: {out}");
    assert_eq!(out["count"], json!(0));
    assert_eq!(out["store_exists"], json!(false));
}

fn _unused(_: PathBuf) {}
