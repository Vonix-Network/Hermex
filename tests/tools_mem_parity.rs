//! Differential parity tests for lane `p03-tools-mem` L6-08 (memory) and
//! L6-09 (skills) against the v1.0.4 oracle handlers. Fixtures live in temp
//! profile homes; no real profile is touched.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-mem-parity-{label}-{}-{n}",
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

fn mem(runtime: &ToolRuntime, arguments: Value) -> Value {
    let (status, out) = call(runtime, "memory", arguments);
    assert_eq!(status, DispatchStatus::Ok, "memory dispatch: {out}");
    out
}

fn skill(runtime: &ToolRuntime, arguments: Value) -> Value {
    let (status, out) = call(runtime, "skill_manage", arguments);
    assert_eq!(status, DispatchStatus::Ok, "skill_manage dispatch: {out}");
    out
}

fn batch_fail(action: &str, name: &str, error: &str) -> String {
    format!("operations[0] ({action} on '{name}') failed: {error} — batch aborted, all touched skills rolled back.")
}

fn create_skill(runtime: &ToolRuntime, name: &str, description: &str) {
    let content =
        format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\nDo the thing.\n");
    let out = skill(
        runtime,
        json!({"operations":[{"action":"create","name":name,"content":content}]}),
    );
    assert_eq!(out["success"], json!(true), "seed create: {out}");
}

// ── Memory family (L6-08) ────────────────────────────────────────────────

#[test]
fn memory_usage_percent_truncates_and_success_shape() {
    let home = temp_home("mem-usage");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let out = mem(
        &runtime,
        json!({"target":"memory","action":"add","content":"a".repeat(35)}),
    );
    assert_eq!(out["success"], json!(true), "{out}");
    assert_eq!(out["done"], json!(true), "{out}");
    assert_eq!(out["target"], json!("memory"), "{out}");
    assert_eq!(out["usage"], json!("1% — 35/2,200 chars"), "{out}");
    assert_eq!(out["entry_count"], json!(1), "{out}");
    assert_eq!(out["message"], json!("Entry added."), "{out}");
    assert_eq!(
        out["note"],
        json!("Write saved. This update is complete — do not repeat it."),
        "{out}"
    );
}

#[test]
fn memory_missing_target_and_nested_target_errors() {
    let home = temp_home("mem-target");
    let runtime = ToolRuntime::production_for_home(home);
    let missing = mem(
        &runtime,
        json!({"operations":[{"action":"add","content":"x"}]}),
    );
    assert_eq!(missing["success"], json!(false), "{missing}");
    assert_eq!(
        missing["error"],
        json!("Missing required target. Retry with target='memory' or target='user' at the top level. For a batch, remove target from every operation; use separate calls for different stores. Nothing was written or staged."),
        "{missing}"
    );
    let different = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"add","content":"x","target":"user"}]}),
    );
    assert_eq!(different["success"], json!(false), "{different}");
    assert_eq!(
        different["error"],
        json!("Operation 1 names a different target than the one at the top level. One call writes one store: retry with separate calls for different stores. Nothing was written or staged."),
        "{different}"
    );
}

#[test]
fn memory_legacy_missing_content_and_old_text_errors() {
    let home = temp_home("mem-legacy-errors");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let no_content = mem(&runtime, json!({"target":"memory","action":"add"}));
    assert_eq!(
        no_content["error"],
        json!("Content is required for 'add' action."),
        "{no_content}"
    );

    let no_old = mem(&runtime, json!({"target":"memory","action":"remove"}));
    assert_eq!(no_old["success"], json!(false), "{no_old}");
    assert_eq!(
        no_old["error"],
        json!("'remove' needs old_text -- a short unique substring of the entry to remove. None was provided. Reissue the remove with old_text set to part of one of the current_entries below."),
        "{no_old}"
    );
    assert_eq!(no_old["current_entries"], json!([]), "{no_old}");
    assert_eq!(no_old["usage"], json!("0/2,200"), "{no_old}");

    let patch_no_content = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"x"}),
    );
    assert_eq!(
        patch_no_content["error"],
        json!("content (the new text for the old_text span) is required for 'patch' action. To drop text inside an entry, patch a longer span that contains it; 'remove' deletes the whole entry."),
        "{patch_no_content}"
    );
}

#[test]
fn memory_batch_unknown_action_and_no_match_shape() {
    let home = temp_home("mem-batch-errors");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let unknown = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"frobnicate"}]}),
    );
    assert_eq!(unknown["success"], json!(false), "{unknown}");
    assert_eq!(
        unknown["error"],
        json!("Operation 1 (frobnicate): unknown action. Use add, patch, or remove. No operations were applied (batch is all-or-nothing)."),
        "{unknown}"
    );
    assert_eq!(unknown["usage"], json!("0/2,200"), "{unknown}");
    assert!(unknown.get("current_entries").is_none(), "{unknown}");

    mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"add","content":"user prefers concise rust reports"}]}),
    );
    let miss = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"remove","old_text":"concise python"}]}),
    );
    assert_eq!(miss["success"], json!(false), "{miss}");
    assert!(
        miss["error"]
            .as_str()
            .unwrap()
            .starts_with("Operation 1 (remove): No entry matched 'concise python'. Retry the remove with old_text copied verbatim from the intended entry (closest_entries below)."),
        "{miss}"
    );
    assert!(
        miss["error"]
            .as_str()
            .unwrap()
            .ends_with("No operations were applied (batch is all-or-nothing)."),
        "{miss}"
    );
    assert_eq!(
        miss["closest_entries"],
        json!(["user prefers concise rust reports"]),
        "{miss}"
    );
    assert_eq!(miss["usage"], json!("33/2,200"), "{miss}");
    assert!(miss.get("current_entries").is_none(), "{miss}");
}

#[test]
fn memory_legacy_no_match_ambiguous_patch_errors() {
    let home = temp_home("mem-match-errors");
    let runtime = ToolRuntime::production_for_home(home.clone());
    mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"add","content":"alpha beta gamma"},
            {"action":"add","content":"alpha beta delta"}
        ]}),
    );
    let ambiguous = mem(
        &runtime,
        json!({"target":"memory","action":"remove","old_text":"alpha beta"}),
    );
    assert_eq!(ambiguous["success"], json!(false), "{ambiguous}");
    assert_eq!(
        ambiguous["error"],
        json!("Multiple entries matched 'alpha beta'. Be more specific."),
        "{ambiguous}"
    );
    assert_eq!(
        ambiguous["matches"],
        json!(["alpha beta gamma", "alpha beta delta"]),
        "{ambiguous}"
    );

    let miss = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"nope nope","content":"x"}),
    );
    assert_eq!(miss["success"], json!(false), "{miss}");
    assert!(
        miss["error"]
            .as_str()
            .unwrap()
            .starts_with("No entry matched 'nope nope'. Retry the patch with old_text copied verbatim from the intended entry"),
        "{miss}"
    );
    assert_eq!(
        miss["current_entries"],
        json!(["alpha beta gamma", "alpha beta delta"]),
        "{miss}"
    );
    assert!(miss.get("usage").is_none(), "{miss}");

    let repeated = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"alpha","content":"omega"}),
    );
    assert_eq!(
        repeated["error"],
        json!("Multiple entries matched 'alpha'. Be more specific."),
        "{repeated}"
    );

    mem(
        &runtime,
        json!({"target":"memory","action":"remove","old_text":"alpha beta delta"}),
    );
    let repeated_span = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"a","content":"z"}),
    );
    assert_eq!(
        repeated_span["error"],
        json!("'a' appears 5 times in the matched entry, and patch edits one span. Include more surrounding text so old_text occurs once."),
        "{repeated_span}"
    );
    let no_op = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"alpha","content":"alpha"}),
    );
    assert_eq!(
        no_op["error"],
        json!("Patch is a no-op: 'alpha' -> 'alpha' leaves the entry unchanged."),
        "{no_op}"
    );
}

#[test]
fn memory_patch_and_remove_success_extras() {
    let home = temp_home("mem-extras");
    let runtime = ToolRuntime::production_for_home(home.clone());
    mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"add","content":"alpha beta"}]}),
    );
    let patched = mem(
        &runtime,
        json!({"target":"memory","action":"patch","old_text":"beta","content":"gamma"}),
    );
    assert_eq!(patched["success"], json!(true), "{patched}");
    assert_eq!(
        patched["patched_entry_before"],
        json!("alpha beta"),
        "{patched}"
    );
    assert_eq!(
        patched["patched_entry_after"],
        json!("alpha gamma"),
        "{patched}"
    );
    let removed = mem(
        &runtime,
        json!({"target":"memory","action":"remove","old_text":"alpha gamma"}),
    );
    assert_eq!(removed["success"], json!(true), "{removed}");
    assert_eq!(removed["removed_entry"], json!("alpha gamma"), "{removed}");
    assert_eq!(removed["entry_count"], json!(0), "{removed}");
}

#[test]
fn memory_batch_success_extras_and_overflow_messages() {
    let home = temp_home("mem-batch-success");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let added = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"add","content":"first entry"},
            {"action":"add","content":"second entry"}
        ]}),
    );
    assert_eq!(added["success"], json!(true), "{added}");
    assert_eq!(
        added["message"],
        json!("Applied 2 operation(s)."),
        "{added}"
    );
    let batch = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"patch","old_text":"first","content":"primary"},
            {"action":"remove","old_text":"second entry"}
        ]}),
    );
    assert_eq!(batch["success"], json!(true), "{batch}");
    assert_eq!(
        batch["patched_entries"],
        json!({"1":"first entry"}),
        "{batch}"
    );
    assert_eq!(
        batch["patched_entries_after"],
        json!({"1":"primary entry"}),
        "{batch}"
    );
    assert_eq!(
        batch["removed_entries"],
        json!({"2":"second entry"}),
        "{batch}"
    );

    let huge = "z".repeat(2201);
    let single = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"add","content":huge}]}),
    );
    assert_eq!(single["success"], json!(false), "{single}");
    assert_eq!(single["usage"], json!("13/2,200"), "{single}");
    assert_eq!(
        single["current_entries"],
        json!(["primary entry"]),
        "{single}"
    );
    assert!(
        single["error"]
            .as_str()
            .unwrap()
            .contains("Retry as ONE 'operations' batch"),
        "{single}"
    );
    let multi = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"add","content":"x".repeat(1500)},
            {"action":"add","content":"y".repeat(1500)}
        ]}),
    );
    assert_eq!(multi["success"], json!(false), "{multi}");
    assert!(
        multi["error"]
            .as_str()
            .unwrap()
            .starts_with("Applying all 2 operations would put memory at "),
        "{multi}"
    );
    assert!(
        multi["error"]
            .as_str()
            .unwrap()
            .contains("No operations were applied (batch is all-or-nothing)."),
        "{multi}"
    );
    assert!(multi.get("current_entries").is_none(), "{multi}");
}

#[test]
fn memory_empty_store_guard_and_sole_remove() {
    let home = temp_home("mem-empty");
    let runtime = ToolRuntime::production_for_home(home);
    mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"add","content":"one"},
            {"action":"add","content":"two"}
        ]}),
    );
    let refused = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"remove","old_text":"one"},
            {"action":"remove","old_text":"two"}
        ]}),
    );
    assert_eq!(refused["success"], json!(false), "{refused}");
    assert_eq!(
        refused["error"],
        json!("Refusing to empty MEMORY.md: this batch would remove every entry from a previously non-empty store. Keep at least one entry — merge overlapping entries into a shorter one instead of removing the last one. To delete the final entry deliberately, remove it alone in a one-item batch. No operations were applied (batch is all-or-nothing)."),
        "{refused}"
    );
    let allowed = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"remove","old_text":"one"},
            {"action":"remove","old_text":"two"}
        ]}),
    );
    assert_eq!(allowed["success"], json!(false), "{allowed}");
    let sole = mem(
        &runtime,
        json!({"target":"memory","operations":[
            {"action":"remove","old_text":"one"},
            {"action":"remove","old_text":"two"}
        ]}),
    );
    assert_eq!(sole["success"], json!(false));
    let remove_one = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"remove","old_text":"one"}]}),
    );
    assert_eq!(remove_one["success"], json!(true), "{remove_one}");
    let remove_last = mem(
        &runtime,
        json!({"target":"memory","operations":[{"action":"remove","old_text":"two"}]}),
    );
    assert_eq!(remove_last["success"], json!(true), "{remove_last}");
    assert_eq!(remove_last["entry_count"], json!(0), "{remove_last}");
}

// ── Skills family (L6-09) ────────────────────────────────────────────────

#[test]
fn skills_list_empty_shape_body_fallback_and_category_filter() {
    let home = temp_home("skills-list");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let (_, empty) = call(&runtime, "skills_list", json!({}));
    assert_eq!(empty["success"], json!(true), "{empty}");
    assert_eq!(empty["skills"], json!([]), "{empty}");
    assert_eq!(empty["categories"], json!([]), "{empty}");
    assert_eq!(
        empty["message"],
        json!("No skills found in skills/ directory."),
        "{empty}"
    );
    assert!(empty.get("count").is_none(), "{empty}");
    assert!(home.home.join("skills").is_dir(), "skills dir created");

    let body_only = "---\nname: body-desc\n---\n# Body\nFirst body line description.\n";
    let long_desc = format!("{}...", "d".repeat(1021));
    let long_skill = format!(
        "---\nname: long-desc\ndescription: {}\n---\n# Long\nBody.\n",
        "d".repeat(1025)
    );
    std::fs::create_dir_all(home.home.join("skills/catb/body-desc")).unwrap();
    std::fs::write(home.home.join("skills/catb/body-desc/SKILL.md"), body_only).unwrap();
    std::fs::create_dir_all(home.home.join("skills/cata/long-desc")).unwrap();
    std::fs::write(home.home.join("skills/cata/long-desc/SKILL.md"), long_skill).unwrap();

    let (_, listed) = call(&runtime, "skills_list", json!({}));
    assert_eq!(listed["count"], json!(2), "{listed}");
    let skills = listed["skills"].as_array().unwrap();
    let body_row = skills.iter().find(|s| s["name"] == "body-desc").unwrap();
    assert_eq!(body_row["category"], json!("catb"), "{listed}");
    assert_eq!(
        body_row["description"],
        json!("First body line description."),
        "{listed}"
    );
    let long_row = skills.iter().find(|s| s["name"] == "long-desc").unwrap();
    assert_eq!(long_row["description"], json!(long_desc), "{listed}");

    let (_, filtered) = call(&runtime, "skills_list", json!({"category":"catb"}));
    assert_eq!(filtered["count"], json!(1), "{filtered}");
    assert_eq!(
        filtered["skills"][0]["name"],
        json!("body-desc"),
        "{filtered}"
    );
    assert_eq!(filtered["categories"], json!(["catb"]), "{filtered}");
}

#[test]
fn skill_view_not_found_lookup_and_readiness() {
    let home = temp_home("skills-view");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let (_, missing) = call(&runtime, "skill_view", json!({"name":"nope"}));
    assert_eq!(missing["success"], json!(false), "{missing}");
    assert_eq!(
        missing["error"],
        json!("Skill 'nope' not found."),
        "{missing}"
    );
    assert_eq!(missing["available_skills"], json!([]), "{missing}");
    assert_eq!(
        missing["hint"],
        json!("Use skills_list to see all available skills"),
        "{missing}"
    );

    let (_, traversal) = call(&runtime, "skill_view", json!({"name":"../escape"}));
    assert_eq!(traversal["success"], json!(false), "{traversal}");
    assert_eq!(
        traversal["error"],
        json!("Skill name cannot contain '..' path traversal components."),
        "{traversal}"
    );
    assert_eq!(
        traversal["hint"],
        json!("Use a skill name or relative path within the skills directory."),
        "{traversal}"
    );

    create_skill(&runtime, "viewy", "View skill");
    let skill_dir = home.home.join("skills/viewy");
    for dir in ["references/nested", "scripts", "assets/icons"] {
        std::fs::create_dir_all(skill_dir.join(dir)).unwrap();
    }
    std::fs::write(skill_dir.join("references/guide.md"), "Guide text").unwrap();
    std::fs::write(skill_dir.join("references/nested/deep.md"), "Deep").unwrap();
    std::fs::write(skill_dir.join("references/skip.txt"), "Skip").unwrap();
    std::fs::write(skill_dir.join("scripts/run.py"), "print(1)").unwrap();
    std::fs::write(skill_dir.join("scripts/run.txt"), "skip").unwrap();
    std::fs::write(skill_dir.join("assets/icons/logo.png"), [0u8, 1, 2, 3]).unwrap();

    let (_, view) = call(&runtime, "skill_view", json!({"name":"viewy"}));
    assert_eq!(view["success"], json!(true), "{view}");
    assert_eq!(view["name"], json!("viewy"), "{view}");
    assert_eq!(view["description"], json!("View skill"), "{view}");
    assert_eq!(view["tags"], json!([]), "{view}");
    assert_eq!(view["related_skills"], json!([]), "{view}");
    assert_eq!(
        view["linked_files"],
        json!({
            "references": ["references/guide.md"],
            "assets": ["assets/icons/logo.png"],
            "scripts": ["scripts/run.py"]
        }),
        "{view}"
    );
    assert_eq!(view["required_commands"], json!([]), "{view}");
    assert_eq!(view["required_environment_variables"], json!([]), "{view}");
    assert_eq!(
        view["missing_required_environment_variables"],
        json!([]),
        "{view}"
    );
    assert_eq!(view["missing_credential_files"], json!([]), "{view}");
    assert_eq!(view["missing_required_commands"], json!([]), "{view}");
    assert_eq!(view["setup_needed"], json!(false), "{view}");
    assert_eq!(view["setup_skipped"], json!(false), "{view}");
    assert_eq!(view["readiness_status"], json!("available"), "{view}");
    assert!(view.get("content_truncated").is_none(), "{view}");

    let (_, served) = call(
        &runtime,
        "skill_view",
        json!({"name":"viewy","file_path":"references/guide.md"}),
    );
    assert_eq!(served["success"], json!(true), "{served}");
    assert_eq!(served["name"], json!("viewy"), "{served}");
    assert_eq!(served["file"], json!("references/guide.md"), "{served}");
    assert_eq!(served["content"], json!("Guide text"), "{served}");
    assert_eq!(served["file_type"], json!(".md"), "{served}");

    let (_, binary) = call(
        &runtime,
        "skill_view",
        json!({"name":"viewy","file_path":"assets/icons/logo.png"}),
    );
    assert_eq!(binary["success"], json!(true), "{binary}");
    assert_eq!(binary["is_binary"], json!(true), "{binary}");
    assert_eq!(
        binary["content"],
        json!("[Binary file: logo.png, size: 4 bytes]"),
        "{binary}"
    );

    let (_, missing_file) = call(
        &runtime,
        "skill_view",
        json!({"name":"viewy","file_path":"references/missing.md"}),
    );
    assert_eq!(missing_file["success"], json!(false), "{missing_file}");
    assert_eq!(
        missing_file["error"],
        json!("File 'references/missing.md' not found in skill 'viewy'."),
        "{missing_file}"
    );
    assert_eq!(
        missing_file["hint"],
        json!("Use one of the available file paths listed above"),
        "{missing_file}"
    );
}

#[test]
fn skill_view_readiness_and_tags_metadata() {
    let home = temp_home("skills-readiness");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let content = "---\nname: ready\ndescription: Ready skill\nmetadata:\n  hermes:\n    tags: [alpha, \"beta\"]\n    related_skills: gamma, delta\nrequired_environment_variables:\n  - name: PARITY_MISSING_TOKEN\n    prompt: Enter token\n---\n# Ready\nBody.\n";
    let out = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"ready","content":content}]}),
    );
    assert_eq!(out["success"], json!(true), "{out}");
    let (_, view) = call(&runtime, "skill_view", json!({"name":"ready"}));
    assert_eq!(view["tags"], json!(["alpha", "beta"]), "{view}");
    assert_eq!(view["related_skills"], json!(["gamma", "delta"]), "{view}");
    assert_eq!(view["setup_needed"], json!(true), "{view}");
    assert_eq!(view["setup_skipped"], json!(false), "{view}");
    assert_eq!(view["readiness_status"], json!("setup_needed"), "{view}");
    assert_eq!(
        view["missing_required_environment_variables"],
        json!(["PARITY_MISSING_TOKEN"]),
        "{view}"
    );
    assert_eq!(
        view["required_environment_variables"][0]["name"],
        json!("PARITY_MISSING_TOKEN"),
        "{view}"
    );
    assert!(view["setup_note"]
        .as_str()
        .unwrap()
        .starts_with("Setup needed before using this skill: missing env $PARITY_MISSING_TOKEN."));
}

#[test]
fn skill_manage_create_validation_and_success_shape() {
    let home = temp_home("skills-create");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let empty = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"empty","content":""}]}),
    );
    assert_eq!(
        empty["error"],
        json!("operations[0] (create on 'empty'): content is required for 'create'. Provide the full SKILL.md text (frontmatter + body)."),
        "{empty}"
    );
    let no_fm = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"nofm","content":"# no frontmatter\n"}]}),
    );
    assert_eq!(
        no_fm["error"],
        json!(batch_fail(
            "create",
            "nofm",
            "SKILL.md must start with YAML frontmatter (---). See existing skills for format."
        )),
        "{no_fm}"
    );
    let unclosed = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"unclosed","content":"---\nname: unclosed\n"}]}),
    );
    assert_eq!(
        unclosed["error"],
        json!(batch_fail(
            "create",
            "unclosed",
            "SKILL.md frontmatter is not closed. Ensure you have a closing '---' line."
        )),
        "{unclosed}"
    );
    let bad_yaml = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"badyaml","content":"---\nname: [broken\n---\nBody\n"}]}),
    );
    assert!(
        bad_yaml["error"].as_str().unwrap().starts_with(
            "operations[0] (create on 'badyaml') failed: YAML frontmatter parse error:"
        ),
        "{bad_yaml}"
    );
    let no_desc = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"nodesc","content":"---\nname: nodesc\n---\nBody.\n"}]}),
    );
    assert_eq!(
        no_desc["error"],
        json!(batch_fail(
            "create",
            "nodesc",
            "Frontmatter must include 'description' field."
        )),
        "{no_desc}"
    );
    let no_body = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"nobody","content":"---\nname: nobody\ndescription: x\n---\n"}]}),
    );
    assert_eq!(
        no_body["error"],
        json!(batch_fail(
            "create",
            "nobody",
            "SKILL.md must have content after the frontmatter (instructions, procedures, etc.)."
        )),
        "{no_body}"
    );
    let too_long_desc = "d".repeat(61);
    let long_desc_content =
        format!("---\nname: longdesc\ndescription: {too_long_desc}\n---\nBody.\n");
    let budget = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"longdesc","content":long_desc_content}]}),
    );
    assert_eq!(
        budget["error"],
        json!(batch_fail("create", "longdesc", "Description is 61 chars; a skill description must fit the 60-char skill index (one sentence, trigger first, ends with a period, without repeating the category name). The index clips anything longer. Move detail into the skill body.")),
        "{budget}"
    );
    let bad_name = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"Bad Name","content":"---\nname: Bad Name\ndescription: x\n---\nBody\n"}]}),
    );
    assert_eq!(
        bad_name["error"],
        json!(batch_fail("create", "Bad Name", "Invalid skill name 'Bad Name'. Use lowercase letters, numbers, hyphens, dots, and underscores. Must start with a letter or digit.")),
        "{bad_name}"
    );

    // Directory name differs from frontmatter name: the oracle does not enforce a match.
    let mismatch = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"dir-name","content":"---\nname: declared-name\ndescription: Mismatch is allowed\n---\nBody.\n"}]}),
    );
    assert_eq!(mismatch["success"], json!(true), "{mismatch}");
    assert_eq!(mismatch["operations_applied"], json!(1), "{mismatch}");
    let row = &mismatch["results"][0];
    assert_eq!(row["name"], json!("dir-name"), "{mismatch}");
    assert_eq!(row["action"], json!("create"), "{mismatch}");
    assert_eq!(row["file_path"], Value::Null, "{mismatch}");
    assert_eq!(row["success"], json!(true), "{mismatch}");
    assert_eq!(
        row["lint_hint"],
        json!("The write succeeded. These are advisory authoring-convention findings (not blockers) — fix them with skill_manage(action='patch') to match Hermes skill standards."),
        "{mismatch}"
    );
    assert!(
        row["lint_warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["rule"] == "name-dir-mismatch" && w["severity"] == "error"),
        "{mismatch}"
    );
    assert_eq!(
        std::fs::read_to_string(home.home.join("skills/dir-name/SKILL.md")).unwrap(),
        "---\nname: declared-name\ndescription: Mismatch is allowed\n---\nBody.\n"
    );

    // Flat (legacy) shape returns the full create payload.
    let flat = skill(
        &runtime,
        json!({"action":"create","name":"flat-dir","content":"---\nname: flat-dir\ndescription: Flat skill\n---\nBody.\n"}),
    );
    assert_eq!(flat["success"], json!(true), "{flat}");
    assert_eq!(
        flat["message"],
        json!("Skill 'flat-dir' created."),
        "{flat}"
    );
    assert_eq!(flat["path"], json!("flat-dir"), "{flat}");
    assert_eq!(
        flat["skill_md"],
        json!(home
            .home
            .join("skills")
            .join("flat-dir")
            .join("SKILL.md")
            .to_string_lossy()),
        "{flat}"
    );
    assert_eq!(
        flat["_change"],
        json!({"description":"Flat skill"}),
        "{flat}"
    );
    assert_eq!(
        flat["hint"],
        json!("To add reference files, templates, or scripts, use skill_manage(action='write_file', name='flat-dir', file_path='references/example.md', file_content='...')"),
        "{flat}"
    );

    let duplicate = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"dir-name","content":"---\nname: dir-name\ndescription: dup\n---\nBody.\n"}]}),
    );
    assert_eq!(
        duplicate["error"],
        json!(batch_fail(
            "create",
            "dir-name",
            &format!(
                "A skill named 'dir-name' already exists at {}.",
                home.home.join("skills").join("dir-name").to_string_lossy()
            )
        )),
        "{duplicate}"
    );
}

#[test]
fn skill_manage_patch_shapes_and_errors() {
    let home = temp_home("skills-patch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    create_skill(&runtime, "patchy", "Patch skill for tests");
    let patched = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","old_string":"Do the thing.","new_string":"Do the better thing."}]}),
    );
    assert_eq!(patched["success"], json!(true), "{patched}");
    assert_eq!(patched["operations_applied"], json!(1), "{patched}");
    assert_eq!(
        patched["results"],
        json!([{"name":"patchy","action":"patch","file_path":null,"success":true}]),
        "{patched}"
    );
    assert!(patched.get("message").is_none(), "{patched}");
    assert!(
        std::fs::read_to_string(home.home.join("skills/patchy/SKILL.md"))
            .unwrap()
            .contains("Do the better thing.")
    );

    let identical = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","old_string":"Body","new_string":"Body"}]}),
    );
    assert_eq!(
        identical["error"],
        json!(batch_fail("patch", "patchy", "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string.")),
        "{identical}"
    );

    let no_match = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","old_string":"missing text","new_string":"x"}]}),
    );
    assert_eq!(no_match["success"], json!(false), "{no_match}");
    assert_eq!(
        no_match["error"],
        json!(batch_fail(
            "patch",
            "patchy",
            "Could not find a match for old_string in the file"
        )),
        "{no_match}"
    );
    assert!(no_match["file_preview"]
        .as_str()
        .unwrap()
        .contains("Do the better thing."));

    std::fs::create_dir_all(home.home.join("skills/patchy/references")).unwrap();
    std::fs::write(
        home.home.join("skills/patchy/references/a.txt"),
        "dup line\ndup line\n",
    )
    .unwrap();
    let ambiguous = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","file_path":"references/a.txt","old_string":"dup line","new_string":"x"}]}),
    );
    assert_eq!(ambiguous["success"], json!(false), "{ambiguous}");
    assert_eq!(
        ambiguous["error"],
        json!(batch_fail("patch", "patchy", "Found 2 matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n  L1: dup line\n  L2: dup line")),
        "{ambiguous}"
    );

    let either = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","content":"---\nname: patchy\ndescription: Patch skill for tests\n---\nFull.\n","old_string":"x","new_string":"y"}]}),
    );
    assert_eq!(
        either["error"],
        json!("operations[0] (patch on 'patchy'): Pass EITHER content (full SKILL.md rewrite) OR old_string/new_string (targeted replacement), not both."),
        "{either}"
    );

    let rewrite = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","content":"---\nname: patchy\ndescription: Rewritten skill\n---\n# New\nBody.\n"}]}),
    );
    assert_eq!(rewrite["success"], json!(true), "{rewrite}");
    assert_eq!(
        rewrite["results"],
        json!([{"name":"patchy","action":"patch","file_path":null,"success":true}]),
        "{rewrite}"
    );
    assert!(
        std::fs::read_to_string(home.home.join("skills/patchy/SKILL.md"))
            .unwrap()
            .contains("Rewritten skill")
    );

    let break_fm = skill(
        &runtime,
        json!({"operations":[{"action":"patch","name":"patchy","old_string":"description: Rewritten skill","new_string":"notdescription: x"}]}),
    );
    assert_eq!(
        break_fm["error"],
        json!(batch_fail(
            "patch",
            "patchy",
            "Patch would break SKILL.md structure: Frontmatter must include 'description' field."
        )),
        "{break_fm}"
    );
}

#[test]
fn skill_manage_write_file_remove_file_shapes() {
    let home = temp_home("skills-files");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let missing_path = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"ghost","file_content":"x"}]}),
    );
    assert_eq!(
        missing_path["error"],
        json!("operations[0] (write_file on 'ghost'): file_path is required for 'write_file'. Example: 'references/api-guide.md'"),
        "{missing_path}"
    );
    create_skill(&runtime, "filey", "File skill for tests");
    let traversal = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"filey","file_path":"references/../x.md","file_content":"x"}]}),
    );
    assert_eq!(
        traversal["error"],
        json!(batch_fail(
            "write_file",
            "filey",
            "Path traversal ('..') is not allowed."
        )),
        "{traversal}"
    );
    let not_allowed = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"filey","file_path":"other/a.md","file_content":"x"}]}),
    );
    assert_eq!(
        not_allowed["error"],
        json!(batch_fail(
            "write_file",
            "filey",
            "File must be under one of: assets, references, scripts, templates. Got: 'other/a.md'"
        )),
        "{not_allowed}"
    );
    let no_content = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"filey","file_path":"references/a.md"}]}),
    );
    assert_eq!(
        no_content["error"],
        json!("operations[0] (write_file on 'filey'): file_content is required for 'write_file'."),
        "{no_content}"
    );
    let written = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"filey","file_path":"references/a.md","file_content":"hello"}]}),
    );
    assert_eq!(written["success"], json!(true), "{written}");
    assert_eq!(
        written["results"],
        json!([{"name":"filey","action":"write_file","file_path":"references/a.md","success":true}]),
        "{written}"
    );
    assert!(written.get("message").is_none(), "{written}");
    assert_eq!(
        std::fs::read_to_string(home.home.join("skills/filey/references/a.md")).unwrap(),
        "hello"
    );

    let missing_remove = skill(
        &runtime,
        json!({"operations":[{"action":"remove_file","name":"filey","file_path":"references/missing.md"}]}),
    );
    assert_eq!(missing_remove["success"], json!(false), "{missing_remove}");
    assert_eq!(
        missing_remove["error"],
        json!(batch_fail(
            "remove_file",
            "filey",
            "File 'references/missing.md' not found in skill 'filey'."
        )),
        "{missing_remove}"
    );
    assert_eq!(
        missing_remove["available_files"],
        json!(["references/a.md"]),
        "{missing_remove}"
    );
    let removed = skill(
        &runtime,
        json!({"operations":[{"action":"remove_file","name":"filey","file_path":"references/a.md"}]}),
    );
    assert_eq!(removed["success"], json!(true), "{removed}");
    assert_eq!(
        removed["results"],
        json!([{"name":"filey","action":"remove_file","file_path":"references/a.md","success":true}]),
        "{removed}"
    );
    assert!(removed.get("message").is_none(), "{removed}");
    assert!(!home.home.join("skills/filey/references/a.md").exists());

    let ghost = skill(
        &runtime,
        json!({"operations":[{"action":"write_file","name":"ghost","file_path":"references/a.md","file_content":"x"}]}),
    );
    assert_eq!(
        ghost["error"],
        json!(batch_fail("write_file", "ghost", "Skill 'ghost' not found in active profile 'default'. Use skills_list() to see available skills. Create it first with action='create'.")),
        "{ghost}"
    );
}

#[test]
fn skill_manage_delete_shapes() {
    let home = temp_home("skills-delete");
    let runtime = ToolRuntime::production_for_home(home.clone());
    create_skill(&runtime, "keeper", "Keeper skill");
    create_skill(&runtime, "goner", "Goner skill");
    let bad_absorbed = skill(
        &runtime,
        json!({"operations":[{"action":"delete","name":"goner","absorbed_into":"missing"}]}),
    );
    assert_eq!(
        bad_absorbed["error"],
        json!("absorbed_into='missing' does not exist. Create or patch the umbrella skill first, then retry the delete."),
        "{bad_absorbed}"
    );
    let self_absorbed = skill(
        &runtime,
        json!({"operations":[{"action":"delete","name":"goner","absorbed_into":"goner"}]}),
    );
    assert_eq!(
        self_absorbed["error"],
        json!("absorbed_into='goner' cannot equal the skill being deleted."),
        "{self_absorbed}"
    );
    let mixed = skill(
        &runtime,
        json!({"operations":[
            {"action":"delete","name":"goner"},
            {"action":"patch","name":"keeper","old_string":"Do the thing.","new_string":"x"}
        ]}),
    );
    assert_eq!(
        mixed["error"],
        json!(
            "delete must be the SOLE op in its call — it doesn't compose with other ops' rollback."
        ),
        "{mixed}"
    );
    let deleted = skill(
        &runtime,
        json!({"operations":[{"action":"delete","name":"goner","absorbed_into":"keeper"}]}),
    );
    assert_eq!(deleted["success"], json!(true), "{deleted}");
    assert_eq!(
        deleted["message"],
        json!("Skill 'goner' deleted. Content absorbed into 'keeper'."),
        "{deleted}"
    );
    assert!(deleted.get("path").is_none(), "{deleted}");
    assert!(!home.home.join("skills/goner").exists());
}

#[test]
fn skill_manage_batch_validation_and_results() {
    let home = temp_home("skills-batch");
    let runtime = ToolRuntime::production_for_home(home.clone());
    create_skill(&runtime, "batchy", "Batch skill for tests");
    let empty = skill(&runtime, json!({"operations":[]}));
    assert_eq!(
        empty["error"],
        json!("operations must be a non-empty array."),
        "{empty}"
    );
    let unknown = skill(
        &runtime,
        json!({"operations":[{"action":"frobnicate","name":"batchy"}]}),
    );
    assert_eq!(
        unknown["error"],
        json!("operations[0]: unknown action 'frobnicate'. Batchable: create, patch, remove_file, write_file; delete must be sole."),
        "{unknown}"
    );
    let missing_name = skill(
        &runtime,
        json!({"operations":[{"action":"patch","old_string":"a","new_string":"b"}]}),
    );
    assert_eq!(
        missing_name["error"],
        json!("operations[0] needs a 'name' (the skill it targets)."),
        "{missing_name}"
    );
    let misplaced = skill(
        &runtime,
        json!({"operations":[{"action":"create","name":"newbie","file_content":"full text"}]}),
    );
    assert_eq!(
        misplaced["error"],
        json!("operations[0] (create on 'newbie'): content is required for 'create'. Provide the full SKILL.md text (frontmatter + body). Note: this op carries 'file_content' (that key is for write_file) — move that text to 'content'."),
        "{misplaced}"
    );
    let order = skill(
        &runtime,
        json!({"operations":[
            {"action":"patch","name":"batchy","old_string":"Do the thing.","new_string":"Changed."},
            {"action":"create","name":"batchy","content":"---\nname: batchy\ndescription: Batch skill for tests\n---\nNew.\n"}
        ]}),
    );
    assert_eq!(
        order["error"],
        json!("operations[1]: create for 'batchy' must precede that skill's other ops."),
        "{order}"
    );
    let clobber = skill(
        &runtime,
        json!({"operations":[
            {"action":"write_file","name":"batchy","file_path":"references/x.md","file_content":"one"},
            {"action":"write_file","name":"batchy","file_path":"references/x.md","file_content":"two"}
        ]}),
    );
    assert_eq!(
        clobber["error"],
        json!("operations[1]: write_file on 'references/x.md' of skill 'batchy' — an earlier op in this batch already touched that file, and this op would silently discard its work. One destructive op (write_file/remove_file/full rewrite) per file per batch; put it first, or fold the change in. Patch chains are fine."),
        "{clobber}"
    );

    let batch = skill(
        &runtime,
        json!({"operations":[
            {"action":"patch","name":"batchy","old_string":"Do the thing.","new_string":"First change."},
            {"action":"patch","name":"batchy","old_string":"First change.","new_string":"Second change."},
            {"action":"write_file","name":"batchy","file_path":"references/guide.md","file_content":"Guide"}
        ]}),
    );
    assert_eq!(batch["success"], json!(true), "{batch}");
    assert_eq!(batch["operations_applied"], json!(3), "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "{batch}");
    assert_eq!(results[0]["name"], json!("batchy"), "{batch}");
    assert_eq!(results[0]["action"], json!("patch"), "{batch}");
    assert_eq!(results[0]["file_path"], serde_json::Value::Null, "{batch}");
    assert_eq!(results[0]["success"], json!(true), "{batch}");
    assert_eq!(results[1]["file_path"], serde_json::Value::Null, "{batch}");
    assert_eq!(
        results[2]["file_path"],
        json!("references/guide.md"),
        "{batch}"
    );

    let failing = skill(
        &runtime,
        json!({"operations":[
            {"action":"patch","name":"batchy","old_string":"Second change.","new_string":"Before failure."},
            {"action":"patch","name":"batchy","old_string":"missing anchor","new_string":"x"}
        ]}),
    );
    assert_eq!(failing["success"], json!(false), "{failing}");
    assert_eq!(failing["failed_index"], json!(1), "{failing}");
    assert_eq!(failing["completed_before_failure"], json!(1), "{failing}");
    assert_eq!(
        failing["error"],
        json!("operations[1] (patch on 'batchy') failed: Could not find a match for old_string in the file — batch aborted, all touched skills rolled back."),
        "{failing}"
    );
    let on_disk = std::fs::read_to_string(home.home.join("skills/batchy/SKILL.md")).unwrap();
    assert!(
        on_disk.contains("Second change.") && !on_disk.contains("Before failure."),
        "rollback restored: {on_disk}"
    );
}

#[test]
fn skill_manage_mutation_ledger_records_deltas_and_respects_config() {
    let home = temp_home("skills-ledger");
    let runtime = ToolRuntime::production_for_home(home.clone());
    create_skill(&runtime, "keeper", "Keeper skill");
    create_skill(&runtime, "ledger-demo", "Ledger demo");

    let ledger = home.home.join("skills/.curator_ledger.jsonl");
    let rows = |path: &std::path::Path| -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    };
    let blob = |sha: &str| -> Vec<u8> {
        std::fs::read(home.home.join(".curator_backups/blobs").join(sha)).unwrap()
    };
    let skill_md = home.home.join("skills/ledger-demo/SKILL.md");

    let created = rows(&ledger);
    assert_eq!(created.len(), 2, "{created:?}");
    let create = &created[1];
    assert_eq!(create["action"], json!("create"), "{create}");
    assert_eq!(create["skill"], json!("ledger-demo"), "{create}");
    assert_eq!(create["actor"], json!("agent"), "{create}");
    assert_eq!(create["before"], json!([]), "{create}");
    assert_eq!(create["id"].as_str().unwrap().len(), 12, "{create}");
    assert!(create["ts"].as_str().unwrap().contains('T'), "{create}");
    let after = create["after"].as_array().unwrap();
    assert_eq!(after.len(), 1, "{create}");
    assert_eq!(
        std::path::Path::new(after[0]["path"].as_str().unwrap()),
        skill_md.as_path(),
        "{create}"
    );
    let create_sha = after[0]["sha256"].as_str().unwrap();
    assert_eq!(create_sha.len(), 64, "{create}");
    assert_eq!(
        String::from_utf8(blob(create_sha)).unwrap(),
        std::fs::read_to_string(&skill_md).unwrap()
    );

    let patched = skill(
        &runtime,
        json!({"action":"patch","name":"ledger-demo","old_string":"Do the thing.","new_string":"Do the better thing."}),
    );
    assert_eq!(patched["success"], json!(true), "{patched}");
    let rows_after_patch = rows(&ledger);
    assert_eq!(rows_after_patch.len(), 3, "{rows_after_patch:?}");
    let patch = &rows_after_patch[2];
    assert_eq!(patch["action"], json!("patch"), "{patch}");
    assert_eq!(patch["skill"], json!("ledger-demo"), "{patch}");
    let patch_before = patch["before"].as_array().unwrap();
    let patch_after = patch["after"].as_array().unwrap();
    assert_eq!(patch_before.len(), 1, "{patch}");
    assert_eq!(patch_after.len(), 1, "{patch}");
    assert_eq!(patch_before[0]["path"], patch_after[0]["path"], "{patch}");
    assert_ne!(
        patch_before[0]["sha256"], patch_after[0]["sha256"],
        "{patch}"
    );
    let old_sha = patch_before[0]["sha256"].as_str().unwrap();
    let new_sha = patch_after[0]["sha256"].as_str().unwrap();
    assert!(String::from_utf8(blob(old_sha))
        .unwrap()
        .contains("Do the thing."));
    assert!(String::from_utf8(blob(new_sha))
        .unwrap()
        .contains("Do the better thing."));

    let failed = skill(
        &runtime,
        json!({"action":"delete","name":"ledger-demo","absorbed_into":"missing"}),
    );
    assert_eq!(failed["success"], json!(false), "{failed}");
    assert_eq!(rows(&ledger).len(), 3);

    let deleted = skill(
        &runtime,
        json!({"action":"delete","name":"ledger-demo","absorbed_into":"keeper"}),
    );
    assert_eq!(deleted["success"], json!(true), "{deleted}");
    let rows_after_delete = rows(&ledger);
    assert_eq!(rows_after_delete.len(), 4, "{rows_after_delete:?}");
    let delete = &rows_after_delete[3];
    assert_eq!(delete["action"], json!("delete"), "{delete}");
    assert_eq!(delete["skill"], json!("ledger-demo"), "{delete}");
    assert_eq!(delete["after"], json!([]), "{delete}");
    assert_eq!(
        std::path::Path::new(delete["before"][0]["path"].as_str().unwrap()),
        skill_md.as_path(),
        "{delete}"
    );
    assert_eq!(
        delete["evidence"],
        json!({"absorbed_into":"keeper","archived":false}),
        "{delete}"
    );

    let disabled_home = temp_home("skills-ledger-off");
    let disabled_runtime = ToolRuntime::production_for_home(disabled_home.clone());
    hermes_agent_rs::config::set(&disabled_home, "skills.ledger", "false").unwrap();
    create_skill(&disabled_runtime, "quiet", "Quiet skill");
    assert!(
        !disabled_home
            .home
            .join("skills/.curator_ledger.jsonl")
            .exists(),
        "ledger disabled by skills.ledger=false"
    );
}
