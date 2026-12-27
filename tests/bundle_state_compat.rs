use hermes_agent_rs::bundle_migration::*;
use std::fs;
use std::path::PathBuf;

fn temp_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hermex_state_compat_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn make_store(home: &PathBuf, markers: &[(&str, &str)], schema: i64) {
    let db = home.join("state.db");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES (7);
             CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
    connection
        .execute("UPDATE schema_version SET version = ?1", [schema])
        .unwrap();
    for (key, value) in markers {
        connection
            .execute(
                "INSERT INTO state_meta(key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .unwrap();
    }
}

#[test]
fn compatible_store_and_known_feature_marker_pass() {
    let home = temp_home("known");
    make_store(
        &home,
        &[("state_compat.feature.v1.async_delegation", "1")],
        7,
    );
    let report = check_state_compat_for_running_build(&home);
    assert!(report.compatible, "{report:?}");
    assert_eq!(report.status, CompatStatus::Compatible);
    assert_eq!(report.stop_class, None);
    assert!(state_compat_refusal(&report, "v1.1.1").is_none());
    assert!(state_compat_migration_refusal(&home, None, "v1.1.1", &[]).is_none());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unknown_feature_blocks_with_exit_code_four() {
    let home = temp_home("unknown");
    make_store(&home, &[("state_compat.feature.v1.holo_x", "1")], 7);
    let report = check_state_compat_for_running_build(&home);
    assert!(!report.compatible, "{report:?}");
    assert_eq!(report.status, CompatStatus::Unverified);
    assert_eq!(
        report.stop_class.as_deref(),
        Some(STATE_COMPAT_UNVERIFIED_STOP)
    );
    let profile = &report.profiles[0];
    assert_eq!(profile.blocking_features, vec!["holo_x"]);
    assert_eq!(profile.declared_features, vec!["holo_x"]);
    let refusal = state_compat_refusal(&report, "v1.1.1").expect("refusal");
    assert_eq!(refusal.exit_code, STATE_COMPAT_BLOCKED_EXIT);
    assert!(refusal
        .error
        .contains("Refusing to move this install to v1.1.1"));
    assert!(refusal.error.contains("blocking features: holo_x"));
    let refused = state_compat_migration_refusal(&home, Some("/src"), "v1.1.1", &[]).unwrap();
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["deleted_checkout"], false);
    assert_eq!(refused["exit_code"], STATE_COMPAT_BLOCKED_EXIT);
    assert_eq!(refused["stop_class"], STATE_COMPAT_UNVERIFIED_STOP);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn newer_writer_stamp_with_unknown_feature_is_incompatible_downgrade() {
    let home = temp_home("downgrade");
    let writer = serde_json::json!({
        "version": "state-8+abc",
        "schema_version": 8,
        "features": ["async_delegation", "holo_y"],
    })
    .to_string();
    make_store(
        &home,
        &[
            ("state_compat.writer.v1", &writer),
            ("state_compat.feature.v1.holo_y", "1"),
        ],
        8,
    );
    let report = check_state_compat_for_running_build(&home);
    assert!(!report.compatible, "{report:?}");
    assert_eq!(report.status, CompatStatus::IncompatibleDowngrade);
    assert_eq!(report.stop_class.as_deref(), Some(REFUSAL_REASON));
    let refusal = state_compat_refusal(&report, "v1.1.1").unwrap();
    assert_eq!(refusal.stop_class, REFUSAL_REASON);
    assert_eq!(refusal.exit_code, 4);
    assert!(refusal.error.contains("incompatible_downgrade"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unreadable_writer_stamp_is_unverified_and_refused() {
    let home = temp_home("unreadable");
    make_store(&home, &[("state_compat.writer.v1", "{not json")], 7);
    let report = check_state_compat_for_running_build(&home);
    assert!(!report.compatible, "{report:?}");
    assert_eq!(report.status, CompatStatus::Unverified);
    assert_eq!(
        report.stop_class.as_deref(),
        Some(STATE_COMPAT_UNVERIFIED_STOP)
    );
    assert!(report.reason.contains("could not be read"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn parse_writer_record_and_release_version_are_stable() {
    let release = StateRelease::running_build();
    assert_eq!(release.schema_version, 7);
    assert!(release.version.starts_with("state-7+"));
    assert_eq!(release.features.len(), STATE_FEATURES.len());

    let parsed = parse_writer_record(
        Some(
            br#"{"version":"state-7+deadbeef","schema_version":7,"features":["worker_execution"]}"#,
        ),
        Some(7),
    )
    .unwrap();
    assert_eq!(parsed.version, "state-7+deadbeef");
    assert_eq!(parsed.features, vec!["worker_execution"]);

    // No stamp -> unrecorded, schema retained, no features.
    let unrecorded = parse_writer_record(None, Some(5)).unwrap();
    assert_eq!(unrecorded.version, "unrecorded");
    assert_eq!(unrecorded.schema_version, 5);
    assert!(unrecorded.features.is_empty());

    // Wrong field types are unreadable.
    assert!(parse_writer_record(
        Some(br#"{"version":1,"schema_version":"7","features":[]}"#),
        Some(7)
    )
    .is_none());

    let declared = declared_features_from_keys([
        "state_compat.feature.v1.viewer_close",
        "state_compat.writer.v1",
        "other",
    ]);
    assert_eq!(
        declared.into_iter().collect::<Vec<_>>(),
        vec!["viewer_close".to_owned()]
    );
}

#[test]
fn update_check_state_compat_cli_exits_four_when_blocked() {
    let exe = env!("CARGO_BIN_EXE_hermes-agent-rs");
    let blocked_home = temp_home("cli_blocked");
    make_store(
        &blocked_home,
        &[("state_compat.feature.v1.holo_cli", "1")],
        7,
    );
    let output = std::process::Command::new(exe)
        .env("HERMEX_HOME", &blocked_home)
        .args(["update", "--check-state-compat"])
        .output()
        .expect("run hermex");
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("JSON report");
    assert_eq!(json["compatible"], false);
    assert_eq!(json["stop_class"], STATE_COMPAT_UNVERIFIED_STOP);
    assert_eq!(json["profiles"][0]["blocking_features"][0], "holo_cli");

    let ok_home = temp_home("cli_ok");
    make_store(&ok_home, &[], 7);
    let output = std::process::Command::new(exe)
        .env("HERMEX_HOME", &ok_home)
        .args(["update", "--check-state-compat"])
        .output()
        .expect("run hermex");
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("JSON report on stdout");
    assert_eq!(json["compatible"], true);
    assert_eq!(json["stop_class"], serde_json::Value::Null);
    let _ = fs::remove_dir_all(&blocked_home);
    let _ = fs::remove_dir_all(&ok_home);
}
