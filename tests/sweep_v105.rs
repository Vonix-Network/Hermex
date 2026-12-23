//! v1.0.5 sweep witnesses: boolean/path utilities, persistence reply-surface and
//! authority payload helpers, bound terminal environments, process completion
//! notices, cron pause/draft invariants, pinned STT routes, and PM dependency
//! environment refusal.

use hermes_agent_rs::cron::delivery::{resolve_shared_route_adapters, stamp_relay_profile};
use hermes_agent_rs::cron::store::{retire_paused_drafts, retired_draft_marker_path, save_jobs};
use hermes_agent_rs::cron::{immutable_update_field, validate_pause_options};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::authority::{
    cancelled_delegation_payload, without_retry_payload,
};
use hermes_agent_rs::persistence::{
    retry_input, PruneReport, SessionStore, REPLY_SURFACES, SESSIONS_LIST_REVISION_TRIGGERS,
    SESSION_CHANGE_JOURNAL,
};
use hermes_agent_rs::speech::{resolve_stt_route, PinnedSttRoute};
use hermes_agent_rs::terminal::ssh::SshEnvironmentOptions;
use hermes_agent_rs::terminal::{bound_env_type, task_env_type, ProcessRegistry, TerminalSpec};
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use hermes_agent_rs::util::{booleans, path_containment};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hermes-sweep-v105-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

fn temp_profile(label: &str) -> ProfileHome {
    let root = temp_dir(label);
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn call(runtime: &ToolRuntime, args: Value) -> (DispatchStatus, Value) {
    let outcome = runtime.dispatch(
        DispatchRequest::new("cronjob_manage", &args.to_string()).timeout(Duration::from_secs(30)),
    );
    let body = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, body)
}

#[test]
fn boolean_parsing_preserves_defaults_for_unknown_values() {
    assert_eq!(booleans::parse_bool_token(" TRUE "), Some(true));
    assert_eq!(booleans::parse_bool_token("yes"), Some(true));
    assert_eq!(booleans::parse_bool_token("on"), Some(true));
    assert_eq!(booleans::parse_bool_token("0"), Some(false));
    assert_eq!(booleans::parse_bool_token("NO"), Some(false));
    assert_eq!(booleans::parse_bool_token("off"), Some(false));
    assert_eq!(booleans::parse_bool_token("maybe"), None);

    assert!(booleans::parse_bool(&json!(true), false));
    assert!(!booleans::parse_bool(&json!(false), true));
    assert!(booleans::parse_bool(&json!(2), false));
    assert!(!booleans::parse_bool(&json!(0), true));
    assert!(booleans::parse_bool(&json!(1.5), false));
    assert!(!booleans::parse_bool(&json!(0.0), true));
    assert!(booleans::parse_bool(&json!("Yes"), false));
    assert!(!booleans::parse_bool(&json!("no"), true));
    assert!(booleans::parse_bool(&json!("unknown"), true));
    assert!(!booleans::parse_bool(&json!("unknown"), false));
    assert!(booleans::parse_bool(&Value::Null, true));
    assert!(booleans::parse_bool(&json!([1]), true));
    assert!(!booleans::parse_bool(&json!([1]), false));
    assert!(booleans::parse_bool(&json!({"a": true}), true));
}

#[test]
fn lexical_path_containment_rejects_parent_escapes() {
    assert!(path_containment::is_within("/a/b", "/a", false));
    assert!(path_containment::is_within("/a", "/a", false));
    assert!(!path_containment::is_within("/a/../b", "/a", false));
    assert!(!path_containment::is_within("/ab", "/a", false));
    assert!(!path_containment::is_within("", "/a", false));
    assert!(!path_containment::is_within("/a", "", false));

    assert!(path_containment::is_within("foo/bar/..", ".", false));
    assert!(path_containment::is_within(".", ".", false));
    assert!(!path_containment::is_within("../foo", ".", false));
    assert!(!path_containment::is_within("foo/../..", ".", false));
}

#[cfg(unix)]
#[test]
fn resolved_path_containment_rejects_symlink_escape_and_missing_paths() {
    let root = temp_dir("containment");
    let outside = temp_dir("containment-outside");
    fs::write(outside.join("secret"), "x").unwrap();
    let inside = root.join("inside");
    fs::create_dir(&inside).unwrap();
    let link = root.join("escape");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    assert!(path_containment::is_within(&inside, &root, true));
    assert!(path_containment::is_within(&root, &root, true));
    assert!(path_containment::is_within(&link, &root, false));
    assert!(!path_containment::is_within(&link, &root, true));
    assert!(!path_containment::is_within(
        link.join("secret"),
        &root,
        true
    ));
    assert!(!path_containment::is_within(
        root.join("does-not-exist"),
        &root,
        true
    ));
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn retry_input_strips_unstable_surface_stamps_only() {
    assert_eq!(
        REPLY_SURFACES,
        ["cli", "desktop", "tui"],
        "reply surfaces must match the v1.0.5 vocabulary"
    );
    let payload = json!({
        "text": "hello",
        "surface_v1": {"client": "abc", "surface": "desktop", "hud": {"x": 1}}
    });
    assert_eq!(
        retry_input(&payload),
        json!({
            "text": "hello",
            "surface_v1": {"hud": {"x": 1}}
        })
    );
    let only_stamps = json!({"surface_v1": {"client": "abc", "surface": "cli"}});
    assert_eq!(retry_input(&only_stamps), json!({}));
    let non_reply = json!({"surface_v1": {"client": "abc", "surface": "voice"}});
    assert_eq!(
        retry_input(&non_reply),
        json!({"surface_v1": {"surface": "voice"}})
    );
    let empty_surface = json!({"surface_v1": {}, "x": 1});
    assert_eq!(retry_input(&empty_surface), empty_surface);
    assert_eq!(retry_input(&json!("plain")), json!("plain"));
}

#[test]
fn persistence_constants_use_v105_names() {
    assert_eq!(SESSION_CHANGE_JOURNAL, "sessions_change_journal");
    let triggers: std::collections::BTreeSet<&str> =
        SESSIONS_LIST_REVISION_TRIGGERS.into_iter().collect();
    let expected: std::collections::BTreeSet<&str> = [
        "sessions_list_revision_insert",
        "sessions_list_revision_update",
        "sessions_list_revision_delete",
    ]
    .into_iter()
    .collect();
    assert_eq!(triggers, expected);
}

#[test]
fn prune_report_tracks_incomplete_cleanup() {
    let home = temp_profile("prune");
    let store = SessionStore::open(&home).unwrap();
    let report: PruneReport = store.prune_at(Default::default(), 100).unwrap();
    assert!(!report.incomplete, "clean prune must not be incomplete");
    assert!(!report.vacuumed);
    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["incomplete"], json!(false));
}

#[test]
fn authority_payload_helpers_drop_retry_noise_and_mark_cancelled() {
    let result = json!({
        "event": "agent.completed",
        "results": [
            {"child_id": "a", "status": "failed", "retryable": true, "error": "boom", "auto_resume": true},
            {"child_id": "b", "status": "failed", "retryable": false, "error": "keep"}
        ],
        "auto_resume": true,
        "auto_gave_up": false,
        "waiting_to_resume": ["a"],
        "resumable_subagent_ids": ["a", "a"]
    });
    let cleaned = without_retry_payload(&result);
    assert!(cleaned.get("auto_resume").is_none());
    assert!(cleaned.get("auto_gave_up").is_none());
    assert!(cleaned.get("waiting_to_resume").is_none());
    assert!(cleaned.get("resumable_subagent_ids").is_none());
    assert_eq!(
        cleaned["results"],
        json!([
            {"child_id": "a", "status": "failed", "retryable": true, "error": "boom"},
            {"child_id": "b", "status": "failed", "retryable": false, "error": "keep"}
        ])
    );

    let event = json!({"event": "delegation.result", "results": [{"child_id": "waiting"}], "auto_resume": true});
    let delegation = json!({"event": "delegation.completed", "results": [
        {"child_id": "a", "status": "completed", "result": "done"}
    ], "waiting_to_resume": ["a"]});
    let (next_event, next_result) =
        cancelled_delegation_payload(&event, &delegation, Some("cancelled by user"));
    assert_eq!(next_event["results"], delegation["results"]);
    assert_eq!(next_event["error"], "cancelled by user");
    assert_eq!(next_result["error"], "cancelled by user");
    assert!(next_event.get("auto_resume").is_none());
    assert!(next_result.get("waiting_to_resume").is_none());
    assert_eq!(next_result["results"][0]["result"], "done");
}

#[test]
fn terminal_bound_environment_and_ssh_options_follow_v105() {
    let config = json!({"env_type": "local"});
    assert_eq!(task_env_type(&config, &json!({})), Some("local".to_owned()));
    assert_eq!(
        task_env_type(&config, &json!({"env_type": "device"})),
        Some("device".to_owned())
    );
    assert_eq!(
        task_env_type(&config, &json!({"env_type": "ssh"})),
        Some("local".to_owned()),
        "ssh override without ssh_host is not bound"
    );
    assert_eq!(
        task_env_type(
            &config,
            &json!({"env_type": "ssh", "ssh_host": "example.com"})
        ),
        Some("ssh".to_owned())
    );
    assert_eq!(
        bound_env_type(&json!({"env_type": "device"})),
        Some("device")
    );
    assert_eq!(bound_env_type(&json!({})), None);

    let options = SshEnvironmentOptions::from_json(&json!({
        "host": "example.com",
        "user": "",
        "allow_empty_user": true,
        "sync_files": true,
        "passthrough_env": false
    }));
    assert!(options.sync_files);
    assert!(!options.passthrough_env);
    assert!(
        options.validate().is_ok(),
        "empty user allowed when enabled"
    );

    let refused = SshEnvironmentOptions::from_json(&json!({
        "host": "example.com",
        "user": "",
        "allow_empty_user": false
    }));
    assert!(refused.validate().is_err(), "empty user refused by default");
}

#[test]
fn completion_notice_armed_after_finish_is_delivered_once() {
    let registry = ProcessRegistry::new();
    let command = if cfg!(windows) {
        "echo done"
    } else {
        "printf done"
    };
    let id = registry
        .register("owner-a", TerminalSpec::new(command))
        .unwrap();
    let waited = registry
        .wait("owner-a", &id, Some(Duration::from_secs(5)))
        .unwrap();
    assert!(!waited.timed_out);

    registry.arm_completion_notice("owner-a", &id).unwrap();
    registry.arm_completion_notice("owner-a", &id).unwrap();
    assert!(registry.take_completion_notices("owner-b").is_empty());
    let notices = registry.take_completion_notices("owner-a");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].id, id);
    assert!(!notices[0].running);
    let expected = if cfg!(windows) { "done\r\n" } else { "done" };
    assert_eq!(notices[0].stdout, expected);
    assert!(registry.take_completion_notices("owner-a").is_empty());
    assert!(registry.arm_completion_notice("owner-b", &id).is_err());
}

#[test]
fn completion_notice_armed_while_running_fires_on_finish() {
    let registry = ProcessRegistry::new();
    let command = if cfg!(windows) {
        "ping -n 2 127.0.0.1 >nul & echo finished"
    } else {
        "sleep 0.15; printf finished"
    };
    let id = registry
        .register("owner-a", TerminalSpec::new(command))
        .unwrap();
    registry.arm_completion_notice("owner-a", &id).unwrap();
    assert!(registry.take_completion_notices("owner-a").is_empty());
    let waited = registry
        .wait("owner-a", &id, Some(Duration::from_secs(5)))
        .unwrap();
    assert!(!waited.timed_out);
    let notices = registry.take_completion_notices("owner-a");
    assert_eq!(notices.len(), 1);
    let expected = if cfg!(windows) {
        "finished\r\n"
    } else {
        "finished"
    };
    assert_eq!(notices[0].stdout, expected);
}

#[test]
fn cron_pause_validation_and_immutable_fields_match_v105() {
    assert_eq!(
        validate_pause_options(Some(&json!(true)), Some(&json!("  waiting  "))).unwrap(),
        (true, Some("waiting".to_owned()))
    );
    assert_eq!(
        validate_pause_options(Some(&json!(true)), None).unwrap(),
        (
            true,
            Some("Created paused; awaiting operator approval.".to_owned())
        )
    );
    assert_eq!(
        validate_pause_options(Some(&json!(false)), None).unwrap(),
        (false, None)
    );
    assert_eq!(validate_pause_options(None, None).unwrap(), (false, None));
    assert!(validate_pause_options(Some(&json!("yes")), None).is_err());
    assert!(validate_pause_options(Some(&json!(false)), Some(&json!("why"))).is_err());

    assert_eq!(
        immutable_update_field(&json!({"prompt": "ok", "id": "other"})),
        Some("id")
    );
    assert_eq!(
        immutable_update_field(&json!({"paused_draft": {"id": "x"}})),
        Some("paused_draft")
    );
    assert_eq!(immutable_update_field(&json!({"prompt": "ok"})), None);
}

#[test]
fn paused_draft_retirement_writes_hashed_empty_marker() {
    let home = temp_profile("draft-marker");
    let dir = home.home.join("cron");
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let removed = "job-1".to_owned();
    let jobs = vec![
        json!({"id": "job-1", "paused_draft": {"id": "draft-secret"}}),
        json!({"id": "job-2", "paused_draft": {"id": "draft-kept"}}),
    ];
    retire_paused_drafts(&dir, &jobs, &[removed.clone()]).unwrap();
    let marker = retired_draft_marker_path(&dir, "draft-secret");
    let name = marker.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with(".retired-draft-"));
    assert_eq!(name.len(), ".retired-draft-".len() + 64);
    assert!(marker.exists());
    assert_eq!(fs::read(&marker).unwrap(), b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&marker).unwrap().mode() & 0o777, 0o600);
    }
    assert!(!retired_draft_marker_path(&dir, "draft-kept").exists());
}

#[test]
fn relay_shared_route_profile_stamping_and_fallback() {
    let mut route = Map::new();
    let mut media = Map::new();
    stamp_relay_profile(&mut route, &mut media, true, true, "alice");
    assert_eq!(route["profile"], json!("alice"));
    assert_eq!(media["profile"], json!("alice"));

    let mut route = Map::new();
    let mut media = Map::new();
    stamp_relay_profile(&mut route, &mut media, false, true, "alice");
    assert!(route.get("profile").is_none());
    assert!(media.get("profile").is_none());

    let relay = vec![
        ("telegram".to_owned(), "relay".to_owned()),
        ("slack".to_owned(), "relay".to_owned()),
    ];
    assert_eq!(
        resolve_shared_route_adapters("telegram", Some("native"), &relay),
        vec![("telegram".to_owned(), "native".to_owned())]
    );
    assert_eq!(
        resolve_shared_route_adapters("telegram", None, &relay),
        relay
    );
}

#[test]
fn pinned_stt_route_skips_config_reload() {
    let pinned = PinnedSttRoute {
        provider: "groq".to_owned(),
        stt_config: json!({"enabled": true, "provider": "groq"}),
    };
    let mut loads = 0;
    let resolved = resolve_stt_route(Some(&pinned), || {
        loads += 1;
        PinnedSttRoute {
            provider: "openai".to_owned(),
            stt_config: json!({"enabled": true, "provider": "openai"}),
        }
    });
    assert_eq!(resolved, pinned);
    assert_eq!(loads, 0, "a pinned route must not reload profile config");

    let unpinned = resolve_stt_route(None, || {
        loads += 1;
        PinnedSttRoute {
            provider: "openai".to_owned(),
            stt_config: json!({"enabled": true}),
        }
    });
    assert_eq!(loads, 1);
    assert_eq!(unpinned.provider, "openai");
}

#[test]
fn pm_dependency_environment_refusal_gates_repair() {
    let home = temp_profile("pm-gate");
    let binary = env!("CARGO_BIN_EXE_hermes-agent-rs");
    let state = temp_dir("install-state");
    let refused = std::process::Command::new(binary)
        .env("HERMEX_HOME", &home.root)
        .env("HERMES_INSTALL_STATE_DIR", &state)
        .args(["pm", "repair"])
        .output()
        .expect("hermes binary failed to start");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        text.contains("HERMES_INSTALL_STATE_DIR is set")
            && text.contains("run the command from Hermes started outside that launcher"),
        "status={:?} output={text}",
        refused.status
    );

    // A relative named state folder is ignored and does not trigger the refusal.
    let relative = std::process::Command::new(binary)
        .env("HERMEX_HOME", &home.root)
        .env("HERMES_INSTALL_STATE_DIR", "relative/state")
        .args(["pm", "repair"])
        .output()
        .expect("hermes binary failed to start");
    let relative_text = format!(
        "{}{}",
        String::from_utf8_lossy(&relative.stdout),
        String::from_utf8_lossy(&relative.stderr)
    );
    assert!(
        !relative_text.contains("HERMES_INSTALL_STATE_DIR is set"),
        "output={relative_text}"
    );
}

#[test]
fn cron_tool_rejects_non_boolean_pause_and_immutable_updates() {
    let home = temp_profile("cron-tool");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let (status, body) = call(
        &runtime,
        json!({
            "action": "create",
            "schedule": "30m",
            "prompt": "check things",
            "paused": "true"
        }),
    );
    assert!(
        status == DispatchStatus::Rejected || body["success"] == json!(false),
        "status={status:?} body={body}"
    );

    let (status, body) = call(
        &runtime,
        json!({"action": "create", "schedule": "30m", "prompt": "check things"}),
    );
    assert_eq!(status, DispatchStatus::Ok);
    assert_eq!(body["success"], json!(true), "body: {body}");
    let job_id = body["job_id"].as_str().unwrap().to_owned();

    let (status, body) = call(
        &runtime,
        json!({"action": "update", "job_id": job_id, "id": "evil"}),
    );
    assert!(
        status == DispatchStatus::Rejected || body["success"] == json!(false),
        "status={status:?} body={body}"
    );
    let (status, body) = call(
        &runtime,
        json!({"action": "update", "job_id": job_id, "paused_draft": {"id": "x"}}),
    );
    assert!(
        status == DispatchStatus::Rejected || body["success"] == json!(false),
        "status={status:?} body={body}"
    );
}

#[test]
fn cron_remove_writes_paused_draft_retirement_marker() {
    let home = temp_profile("cron-remove-draft");
    let dir = home.home.join("cron");
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let jobs = vec![Map::from_iter([
        ("id".to_owned(), json!("job-draft")),
        ("name".to_owned(), json!("Draft job")),
        ("prompt".to_owned(), json!("hello")),
        (
            "schedule".to_owned(),
            json!({"kind": "interval", "interval_seconds": 1800}),
        ),
        ("schedule_display".to_owned(), json!("every 30m")),
        ("state".to_owned(), json!("paused")),
        (
            "paused_draft".to_owned(),
            json!({"id": "receipt-1", "digest": "abc"}),
        ),
    ])];
    save_jobs(&home, &jobs).unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());
    let (_, body) = call(&runtime, json!({"action": "remove", "job_id": "job-draft"}));
    assert_eq!(body["success"], json!(true), "body: {body}");
    let marker = retired_draft_marker_path(&dir, "receipt-1");
    assert!(marker.exists(), "remove must retire the paused draft key");
}
