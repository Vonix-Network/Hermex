//! Write-approval gate + pending store for `memory` and `skill_manage`, plus
//! the `/memory` and `/skills` review subcommands (v1.0.8 parity lane L20-05).

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use hermes_agent_rs::write_approval::{self, MEMORY, SKILLS};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-write-approval-{label}-{}-{n}",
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

fn call(runtime: &ToolRuntime, tool: &str, args: Value) -> Value {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &args.to_string()));
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "{tool} dispatch failed: {}",
        outcome.content
    );
    serde_json::from_str(&outcome.content).unwrap_or(Value::Null)
}

fn mem(runtime: &ToolRuntime, arguments: Value) -> Value {
    call(runtime, "memory", arguments)
}

fn skill(runtime: &ToolRuntime, arguments: Value) -> Value {
    call(runtime, "skill_manage", arguments)
}

fn skill_content(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n{body}\n")
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const HEADLESS_ENV_KEYS: [&str; 4] = [
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_CRON_SESSION",
    "HERMES_SESSION_PLATFORM",
    "HERMES_PLATFORM",
];

/// Clears headless-session markers for the guard's lifetime, restoring the
/// process environment on drop so parallel tests see a clean gate.
struct ScopedEnv {
    saved: Vec<(String, Option<String>)>,
}

impl ScopedEnv {
    fn clear(keys: &[&str]) -> Self {
        let saved = keys
            .iter()
            .map(|key| ((*key).to_owned(), std::env::var(key).ok()))
            .collect();
        for key in keys {
            std::env::remove_var(key);
        }
        Self { saved }
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn gate_defaults_off_and_writes_directly() {
    let home = temp_home("default-off");
    assert!(!write_approval::write_approval_enabled(&home, MEMORY));
    assert!(!write_approval::write_approval_enabled(&home, SKILLS));
    let runtime = ToolRuntime::production_for_home(home.clone());
    let out = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"direct write"}),
    );
    assert_eq!(out["success"], json!(true), "{out}");
    assert!(out.get("staged").is_none(), "{out}");
    assert_eq!(write_approval::pending_count(&home, MEMORY), 0);
    let created = skill(
        &runtime,
        json!({"action":"create","name":"direct","content":skill_content("direct", "Direct skill.", "Body.")}),
    );
    assert_eq!(created["success"], json!(true), "{created}");
    assert!(created.get("staged").is_none(), "{created}");
    assert_eq!(write_approval::pending_count(&home, SKILLS), 0);
}

#[test]
fn memory_add_stages_lists_and_approves() {
    let home = temp_home("mem-add");
    write_approval::set_write_approval(&home, MEMORY, true).unwrap();
    assert!(write_approval::write_approval_enabled(&home, MEMORY));
    let runtime = ToolRuntime::production_for_home(home.clone());

    let staged = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"alpha fact"}),
    );
    assert_eq!(staged["success"], json!(true), "{staged}");
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 8, "{id}");
    assert!(id
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert!(
        staged["message"]
            .as_str()
            .unwrap()
            .starts_with("Staged for approval (memory.write_approval is on). Not yet saved — "),
        "{staged}"
    );
    let store = home.home.join("memories").join("MEMORY.md");
    assert!(!store.exists(), "staged write must not touch the store");
    assert_eq!(write_approval::pending_count(&home, MEMORY), 1);

    let record = write_approval::get_pending(&home, MEMORY, &id).unwrap();
    assert_eq!(record["subsystem"], json!("memory"));
    assert_eq!(record["action"], json!("add"));
    assert_eq!(record["origin"], json!("foreground"));
    assert_eq!(record["payload"]["target"], json!("memory"));
    assert_eq!(
        write_approval::pending_dir(&home, MEMORY)
            .join(format!("{id}.json"))
            .exists(),
        true
    );

    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &[]).unwrap();
    assert!(listed.starts_with("memory.write_approval = on"), "{listed}");
    assert!(listed.contains("Pending memory writes (1):"), "{listed}");
    assert!(
        listed.contains(&format!("  {id}  add to memory: alpha fact")),
        "{listed}"
    );
    assert!(
        listed.contains(&format!(
            "Apply: /memory approve <id>   Reject: /memory reject <id>"
        )),
        "{listed}"
    );

    let approved =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &id]).unwrap();
    assert_eq!(approved, "Approved 1 memory write(s).");
    assert_eq!(write_approval::pending_count(&home, MEMORY), 0);
    let saved = std::fs::read_to_string(&store).unwrap();
    assert!(saved.contains("alpha fact"), "{saved}");

    let state =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approval", "off"]).unwrap();
    assert_eq!(state, "memory.write_approval set to 'off'.");
    assert!(!write_approval::write_approval_enabled(&home, MEMORY));
    let invalid =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approval", "maybe"]).unwrap();
    assert_eq!(invalid, "Invalid value 'maybe'. Use: on or off.");
    let mode = write_approval::handle_pending_subcommand(&home, MEMORY, &["mode"]).unwrap();
    assert_eq!(
        mode,
        "memory.write_approval = off\nSet with: /memory approval <on|off>"
    );
}

#[test]
fn memory_patch_pins_entry_and_live_mismatch_refuses_replay() {
    let home = temp_home("mem-patch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let seeded = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"alpha beta gamma"}),
    );
    assert_eq!(seeded["success"], json!(true), "{seeded}");
    write_approval::set_write_approval(&home, MEMORY, true).unwrap();

    let staged = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"beta","content":"BETA"}),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    let record = write_approval::get_pending(&home, MEMORY, &id).unwrap();
    assert_eq!(
        record["payload"]["matched_entry"],
        json!("alpha beta gamma")
    );
    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &["pending"]).unwrap();
    assert!(
        listed.contains("      patchs entry: alpha beta gamma"),
        "{listed}"
    );

    // Mutate the live entry out-of-band: the approved replay must fail closed.
    let other = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"beta","content":"changed"}),
    );
    assert_eq!(other["staged"], json!(true), "{other}");
    // Approve the newer patch first so the store differs from the reviewed entry.
    let other_id = other["pending_id"].as_str().unwrap().to_owned();
    let first =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &other_id]).unwrap();
    assert_eq!(
        first.starts_with("Approved 1 memory write(s)."),
        true,
        "{first}"
    );
    let store = home.home.join("memories").join("MEMORY.md");
    assert!(std::fs::read_to_string(&store)
        .unwrap()
        .contains("alpha changed gamma"));

    // The earlier staged patch was pinned to the old full entry and must not apply.
    let result =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &id]).unwrap();
    assert!(
        result.starts_with("Approved 0 memory write(s)."),
        "{result}"
    );
    assert!(result.contains("Failed:"), "{result}");
    assert!(
        result.contains("Entry changed since it was staged"),
        "{result}"
    );
    // Failed records are preserved for review/rejection.
    assert_eq!(write_approval::pending_count(&home, MEMORY), 1);
    let rejected =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["reject", &id]).unwrap();
    assert_eq!(rejected, format!("Rejected pending memory write '{id}'."));
    assert_eq!(
        write_approval::handle_pending_subcommand(&home, MEMORY, &["reject", &id]).unwrap(),
        format!("No pending memory write with id '{id}'.")
    );
}

#[test]
fn memory_patch_approve_reports_previous_entry_and_background_tag() {
    let home = temp_home("mem-patch-report");
    let runtime = ToolRuntime::production_for_home(home.clone());
    mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"alpha beta"}),
    );
    let record = write_approval::stage_write(
        &home,
        MEMORY,
        json!({
            "action":"patch",
            "target":"memory",
            "content":"BETA",
            "old_text":"beta",
            "matched_entry":"alpha beta"
        }),
        "patch in memory: entry matching: beta",
        "background_review",
    );
    let id = record["id"].as_str().unwrap().to_owned();
    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &[]).unwrap();
    assert!(
        listed.contains(&format!("  {id} [auto]  patch in memory:")),
        "{listed}"
    );
    let approved =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &id]).unwrap();
    assert_eq!(
        approved,
        format!("Approved 1 memory write(s).\nPatched entry (as it was before the edit):\n  {id}: alpha beta")
    );
    let store = home.home.join("memories").join("MEMORY.md");
    assert_eq!(std::fs::read_to_string(&store).unwrap(), "alpha BETA");
}

#[test]
fn memory_unpinned_destructive_pending_refused() {
    let home = temp_home("mem-unpinned");
    let runtime = ToolRuntime::production_for_home(home.clone());
    mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"legacy entry"}),
    );
    let record = write_approval::stage_write(
        &home,
        MEMORY,
        json!({
            "action":"remove",
            "target":"memory",
            "content":"",
            "old_text":"legacy entry"
        }),
        "remove from memory: legacy entry",
        "foreground",
    );
    let id = record["id"].as_str().unwrap().to_owned();
    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &["pending"]).unwrap();
    assert!(
        listed.contains(
            "      remove: unpinned legacy target — reject and recreate before approving"
        ),
        "{listed}"
    );
    let approved =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &id]).unwrap();
    assert!(
        approved.starts_with("Approved 0 memory write(s)."),
        "{approved}"
    );
    assert!(
        approved.contains("This destructive pending write predates entry pinning"),
        "{approved}"
    );
    let store = home.home.join("memories").join("MEMORY.md");
    assert!(std::fs::read_to_string(&store)
        .unwrap()
        .contains("legacy entry"));
    assert_eq!(write_approval::pending_count(&home, MEMORY), 1);
}

#[test]
fn skills_create_stages_diffs_and_approves() {
    let home = temp_home("skill-create");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let content = skill_content("demo", "A demo skill.", "Do the thing.");

    let staged = skill(
        &runtime,
        json!({"action":"create","name":"demo","content":content}),
    );
    assert_eq!(staged["success"], json!(true), "{staged}");
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    assert_eq!(
        staged["gist"],
        json!(format!(
            "create 'demo' — A demo skill. ({} chars)",
            content.chars().count()
        )),
        "{staged}"
    );
    assert!(staged["message"]
        .as_str()
        .unwrap()
        .contains("skills.write_approval is on"));
    assert!(!home.home.join("skills").join("demo").exists());

    let listed = write_approval::handle_pending_subcommand(&home, SKILLS, &["pending"]).unwrap();
    assert!(
        listed.contains("Pending skills writes (1):") || listed.contains("Pending skills writes"),
        "{listed}"
    );
    assert!(
        listed.contains("Review full diff: /skills diff <id>"),
        "{listed}"
    );
    let diff = write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", &id]).unwrap();
    assert_eq!(
        diff,
        format!(
            "# Pending skill write {id}: {}\n\n{content}",
            staged["gist"].as_str().unwrap()
        )
    );

    let approved =
        write_approval::handle_pending_subcommand(&home, SKILLS, &["approve", &id]).unwrap();
    assert_eq!(approved, "Approved 1 skills write(s).");
    let skill_md = home.home.join("skills").join("demo").join("SKILL.md");
    assert_eq!(std::fs::read_to_string(&skill_md).unwrap(), content);
}

#[test]
fn skills_patch_stages_unified_diff_and_replays() {
    let home = temp_home("skill-patch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let content = skill_content("edit-me", "Edit me.", "line one\nline two\nline three");
    let created = skill(
        &runtime,
        json!({"action":"create","name":"edit-me","content":content}),
    );
    assert_eq!(created["success"], json!(true), "{created}");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();

    let staged = skill(
        &runtime,
        json!({
            "action":"patch",
            "name":"edit-me",
            "old_string":"line two",
            "new_string":"LINE TWO"
        }),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    assert_eq!(
        staged["gist"],
        json!("patch 'edit-me' SKILL.md (+1/-1 lines)"),
        "{staged}"
    );
    let diff = write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", &id]).unwrap();
    assert!(diff.contains("--- a/SKILL.md\n+++ b/SKILL.md\n"), "{diff}");
    assert!(diff.contains("-line two\n+LINE TWO"), "{diff}");
    let skill_md = home.home.join("skills").join("edit-me").join("SKILL.md");
    assert_eq!(std::fs::read_to_string(&skill_md).unwrap(), content);

    let approved =
        write_approval::handle_pending_subcommand(&home, SKILLS, &["approve", &id]).unwrap();
    assert_eq!(approved, "Approved 1 skills write(s).");
    assert!(std::fs::read_to_string(&skill_md)
        .unwrap()
        .contains("LINE TWO"));
}

#[test]
fn skills_pending_diff_treats_crlf_and_lf_lines_as_changed() {
    let home = temp_home("skill-crlf-diff");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let crlf =
        skill_content("crlf-skill", "CRLF skill.", "line one\nline two").replace('\n', "\r\n");
    let created = skill(
        &runtime,
        json!({"action":"create","name":"crlf-skill","content":crlf}),
    );
    assert_eq!(created["success"], json!(true), "{created}");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();

    let lf = crlf.replace("\r\n", "\n");
    let staged = skill(
        &runtime,
        json!({"action":"edit","name":"crlf-skill","content":lf}),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    let diff = write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", &id]).unwrap();
    assert!(diff.contains("-line one\r\n"), "{diff:?}");
    assert!(diff.contains("-line two\r\n"), "{diff:?}");
    assert!(diff.contains("+line one\n"), "{diff:?}");
    assert!(diff.contains("+line two\n"), "{diff:?}");
}

#[test]
fn skills_batch_stages_folds_and_approves() {
    let home = temp_home("skill-batch");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let content = skill_content("batch-skill", "Batch skill.", "body");
    let staged = skill(
        &runtime,
        json!({
            "operations":[
                {"action":"create","name":"batch-skill","content":content},
                {"action":"write_file","name":"batch-skill","file_path":"references/tip.md","file_content":"tip text\n"}
            ]
        }),
    );
    assert_eq!(staged["success"], json!(true), "{staged}");
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    assert_eq!(
        staged["gist"],
        json!("batch(2 ops: create, write_file) on batch-skill"),
        "{staged}"
    );
    let record = write_approval::get_pending(&home, SKILLS, &id).unwrap();
    assert_eq!(record["payload"]["action"], json!("batch"));
    assert_eq!(record["payload"]["operations"].as_array().unwrap().len(), 2);
    let diff = write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", &id]).unwrap();
    assert!(diff.contains("## op 1/2: create 'batch-skill'"), "{diff}");
    assert!(
        diff.contains("## op 2/2: write references/tip.md in 'batch-skill'"),
        "{diff}"
    );
    assert!(!home.home.join("skills").join("batch-skill").exists());

    let approved =
        write_approval::handle_pending_subcommand(&home, SKILLS, &["approve", &id]).unwrap();
    assert_eq!(approved, "Approved 1 skills write(s).");
    assert_eq!(
        std::fs::read_to_string(
            home.home
                .join("skills")
                .join("batch-skill")
                .join("SKILL.md")
        )
        .unwrap(),
        content
    );
    assert_eq!(
        std::fs::read_to_string(
            home.home
                .join("skills")
                .join("batch-skill")
                .join("references")
                .join("tip.md")
        )
        .unwrap(),
        "tip text\n"
    );
}

#[test]
fn skills_batch_patch_diffs_against_earlier_staged_op() {
    let home = temp_home("skill-batch-fold");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let content = skill_content("fold-skill", "Fold skill.", "one\ntwo\nthree");
    let staged = skill(
        &runtime,
        json!({
            "operations":[
                {"action":"create","name":"fold-skill","content":content},
                {"action":"patch","name":"fold-skill","old_string":"two","new_string":"TWO"}
            ]
        }),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    // No skill exists on disk yet: the second op must diff against op 1's staged content.
    let diff = write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", &id]).unwrap();
    assert!(
        diff.contains("## op 2/2: patch 'fold-skill' SKILL.md (+1/-1 lines)"),
        "{diff}"
    );
    assert!(diff.contains("-two\n+TWO"), "{diff}");
    assert!(!diff.contains("patch would fail"), "{diff}");
}

#[test]
fn skills_unknown_action_is_rejected_not_staged() {
    let home = temp_home("skill-unknown");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let out = skill(&runtime, json!({"action":"explode","name":"x"}));
    assert_eq!(out["success"], json!(false), "{out}");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("Unknown action 'explode'"),
        "{out}"
    );
    assert_eq!(write_approval::pending_count(&home, SKILLS), 0);
}

#[test]
fn memory_batch_stages_with_pins_and_reports_entries() {
    let home = temp_home("mem-batch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"keep alpha"}),
    );
    mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"drop beta"}),
    );
    write_approval::set_write_approval(&home, MEMORY, true).unwrap();
    let staged = mem(
        &runtime,
        json!({
            "target":"memory",
            "operations":[
                {"action":"add","content":"fresh gamma"},
                {"action":"remove","old_text":"drop beta"}
            ]
        }),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &["pending"]).unwrap();
    assert!(
        listed.contains("apply 2 op(s) to memory: - add: fresh gamma"),
        "{listed}"
    );
    assert!(
        listed.contains("      removes entry: drop beta"),
        "{listed}"
    );
    let approved =
        write_approval::handle_pending_subcommand(&home, MEMORY, &["approve", &id]).unwrap();
    assert!(
        approved.starts_with("Approved 1 memory write(s)."),
        "{approved}"
    );
    assert!(
        approved.contains("Removed entry (re-add anything you still need):"),
        "{approved}"
    );
    assert!(
        approved.contains(&format!("  {id}: drop beta")),
        "{approved}"
    );
    let store = home.home.join("memories").join("MEMORY.md");
    let saved = std::fs::read_to_string(&store).unwrap();
    assert!(
        saved.contains("keep alpha") && saved.contains("fresh gamma"),
        "{saved}"
    );
    assert!(!saved.contains("drop beta"), "{saved}");
}

#[test]
fn skills_reject_and_diff_usage_strings() {
    let home = temp_home("skill-reject");
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let staged = skill(
        &runtime,
        json!({"action":"create","name":"reject-me","content":skill_content("reject-me", "Reject me.", "body")}),
    );
    let id = staged["pending_id"].as_str().unwrap().to_owned();
    let rejected =
        write_approval::handle_pending_subcommand(&home, SKILLS, &["reject", &id]).unwrap();
    assert_eq!(rejected, format!("Rejected pending skills write '{id}'."));
    assert_eq!(write_approval::pending_count(&home, SKILLS), 0);
    assert_eq!(
        write_approval::handle_pending_subcommand(&home, SKILLS, &["approve"]).unwrap(),
        "Usage: /skills approve|reject <id>  (or 'all')"
    );
    assert_eq!(
        write_approval::handle_pending_subcommand(&home, SKILLS, &["diff"]).unwrap(),
        "Usage: /skills diff <id>"
    );
    assert_eq!(
        write_approval::handle_pending_subcommand(&home, SKILLS, &["diff", "deadbeef"]).unwrap(),
        "No pending skill write with id 'deadbeef'."
    );
    assert_eq!(
        write_approval::handle_pending_subcommand(&home, SKILLS, &["approve", "deadbeef"]).unwrap(),
        "No pending skills writes."
    );
}

#[test]
fn provenance_scopes_memory_and_skill_staging_origin() {
    let home = temp_home("origin-scope");
    let other = temp_home("origin-other");
    write_approval::set_write_approval(&home, MEMORY, true).unwrap();
    write_approval::set_write_approval(&home, SKILLS, true).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());

    assert_eq!(write_approval::current_origin(&home), "foreground");
    let outer = write_approval::set_write_origin(&home, write_approval::BACKGROUND_REVIEW);
    assert_eq!(
        write_approval::current_origin(&home),
        write_approval::BACKGROUND_REVIEW
    );
    assert!(write_approval::is_background_review(&home));
    assert_eq!(write_approval::current_origin(&other), "foreground");

    let inner = write_approval::set_write_origin(&home, "foreground");
    assert_eq!(write_approval::current_origin(&home), "foreground");
    drop(inner);
    assert_eq!(
        write_approval::current_origin(&home),
        write_approval::BACKGROUND_REVIEW
    );

    let memory_single = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"background fact"}),
    );
    let memory_batch = mem(
        &runtime,
        json!({
            "target":"memory",
            "operations":[{"action":"add","content":"background batch fact"}]
        }),
    );
    let skill_single = skill(
        &runtime,
        json!({"action":"create","name":"bg-single","content":skill_content("bg-single", "Background single.", "body")}),
    );
    let skill_batch = skill(
        &runtime,
        json!({
            "operations":[{
                "action":"create",
                "name":"bg-batch",
                "content":skill_content("bg-batch", "Background batch.", "body")
            }]
        }),
    );

    for (subsystem, staged) in [
        (MEMORY, &memory_single),
        (MEMORY, &memory_batch),
        (SKILLS, &skill_single),
        (SKILLS, &skill_batch),
    ] {
        assert_eq!(staged["staged"], json!(true), "{staged}");
        let id = staged["pending_id"].as_str().unwrap();
        let record = write_approval::get_pending(&home, subsystem, id).unwrap();
        assert_eq!(
            record["origin"],
            json!(write_approval::BACKGROUND_REVIEW),
            "{record}"
        );
        let listed =
            write_approval::handle_pending_subcommand(&home, subsystem, &["pending"]).unwrap();
        assert!(
            listed.contains(&format!("  {id} [auto]  ")),
            "pending list must tag background records: {listed}"
        );
    }
    assert!(!home.home.join("memories").join("MEMORY.md").exists());
    assert!(!home.home.join("skills").join("bg-single").exists());
    assert!(!home.home.join("skills").join("bg-batch").exists());

    drop(outer);
    assert_eq!(write_approval::current_origin(&home), "foreground");
    assert!(!write_approval::is_background_review(&home));
    let foreground = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"foreground fact"}),
    );
    let id = foreground["pending_id"].as_str().unwrap();
    let record = write_approval::get_pending(&home, MEMORY, id).unwrap();
    assert_eq!(record["origin"], json!("foreground"), "{record}");
    let listed = write_approval::handle_pending_subcommand(&home, MEMORY, &["pending"]).unwrap();
    assert!(
        listed.contains(&format!("  {id}  add to memory: foreground fact")),
        "{listed}"
    );
}

#[test]
fn inline_choice_gate_allows_blocks_and_never_bypasses_staging() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _clean_env = ScopedEnv::clear(&HEADLESS_ENV_KEYS);
    let off = temp_home("inline-off");
    let off_decision = write_approval::evaluate_gate_with_choice(&off, MEMORY, Some(false));
    assert!(off_decision.allow);
    assert!(!off_decision.blocked);
    assert!(!off_decision.stage);

    let memory = temp_home("inline-memory");
    write_approval::set_write_approval(&memory, MEMORY, true).unwrap();

    let allowed = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(true));
    assert!(allowed.allow);
    assert!(!allowed.blocked);
    assert!(!allowed.stage);
    assert!(allowed.message.is_empty());

    let denied = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(false));
    assert!(!denied.allow);
    assert!(denied.blocked);
    assert!(!denied.stage);
    assert_eq!(
        denied.message,
        "Memory write denied by user. The change was not saved."
    );

    let absent = write_approval::evaluate_gate_with_choice(&memory, MEMORY, None);
    assert!(!absent.allow);
    assert!(!absent.blocked);
    assert!(absent.stage);
    assert!(
        absent
            .message
            .starts_with("Staged for approval (memory.write_approval is on). Not yet saved — "),
        "{}",
        absent.message
    );

    let skills = temp_home("inline-skills");
    write_approval::set_write_approval(&skills, SKILLS, true).unwrap();
    let skill_allowed = write_approval::evaluate_gate_with_choice(&skills, SKILLS, Some(true));
    assert!(!skill_allowed.allow);
    assert!(!skill_allowed.blocked);
    assert!(skill_allowed.stage);
    assert!(
        skill_allowed
            .message
            .starts_with("Staged for approval (skills.write_approval is on). Not yet saved — "),
        "{}",
        skill_allowed.message
    );

    let background = temp_home("inline-background");
    write_approval::set_write_approval(&background, MEMORY, true).unwrap();
    let guard = write_approval::set_write_origin(&background, write_approval::BACKGROUND_REVIEW);
    let background_allowed =
        write_approval::evaluate_gate_with_choice(&background, MEMORY, Some(true));
    assert!(!background_allowed.allow);
    assert!(!background_allowed.blocked);
    assert!(background_allowed.stage);
    drop(guard);
}

#[test]
fn inline_choice_stages_when_no_user_can_answer() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _clean_env = ScopedEnv::clear(&HEADLESS_ENV_KEYS);
    let memory = temp_home("inline-headless");
    write_approval::set_write_approval(&memory, MEMORY, true).unwrap();

    let interactive = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(true));
    assert!(interactive.allow, "{interactive:?}");
    assert!(
        !interactive.blocked && !interactive.stage,
        "{interactive:?}"
    );

    // `hermes chat -q` (and the kanban workers it spawns) still carry an
    // approval callback, but nobody can answer it: a choice must not commit.
    std::env::set_var("HERMES_SINGLE_QUERY_SESSION", "1");
    for choice in [Some(true), Some(false), None] {
        let decision = write_approval::evaluate_gate_with_choice(&memory, MEMORY, choice);
        assert!(!decision.allow, "{decision:?}");
        assert!(!decision.blocked, "{decision:?}");
        assert!(decision.stage, "{decision:?}");
        assert!(
            decision
                .message
                .starts_with("Staged for approval (memory.write_approval is on). Not yet saved — "),
            "{}",
            decision.message
        );
    }
    std::env::set_var("HERMES_SINGLE_QUERY_SESSION", "0");
    let not_single_query = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(true));
    assert!(not_single_query.allow, "{not_single_query:?}");
    std::env::remove_var("HERMES_SINGLE_QUERY_SESSION");

    // Cron has nobody at a prompt, and the staged hint names the pending dir.
    std::env::set_var("HERMES_CRON_SESSION", "1");
    let pending = write_approval::pending_dir(&memory, MEMORY)
        .display()
        .to_string();
    for choice in [Some(true), Some(false)] {
        let decision = write_approval::evaluate_gate_with_choice(&memory, MEMORY, choice);
        assert!(!decision.allow && !decision.blocked, "{decision:?}");
        assert!(decision.stage, "{decision:?}");
        assert!(
            decision.message.contains("pending records live in"),
            "{}",
            decision.message
        );
        assert!(decision.message.contains(&pending), "{}", decision.message);
    }
    std::env::remove_var("HERMES_CRON_SESSION");

    // Unattended programmatic platforms have no human able to answer, via the
    // session platform or the process-level fallback.
    for (key, platform) in [
        ("HERMES_SESSION_PLATFORM", "api_server"),
        ("HERMES_SESSION_PLATFORM", "webhook"),
        ("HERMES_PLATFORM", "msgraph_webhook"),
    ] {
        std::env::remove_var("HERMES_SESSION_PLATFORM");
        std::env::remove_var("HERMES_PLATFORM");
        std::env::set_var(key, platform);
        let decision = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(true));
        assert!(
            !decision.allow && !decision.blocked,
            "{platform}: {decision:?}"
        );
        assert!(decision.stage, "{platform}: {decision:?}");
        assert!(
            decision.message.contains("pending records live in"),
            "{platform}: {}",
            decision.message
        );
    }
    std::env::remove_var("HERMES_SESSION_PLATFORM");
    std::env::remove_var("HERMES_PLATFORM");
    let restored = write_approval::evaluate_gate_with_choice(&memory, MEMORY, Some(true));
    assert!(restored.allow, "{restored:?}");
}
