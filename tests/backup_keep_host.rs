use hermes_agent_rs::backup_keep_host::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn temp_home(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "hermes-backup-keep-host-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn env_merge_keeps_archive_lines_and_overlays_host_owned_keys() {
    let archive = "OPENAI_API_KEY=sk-archive\nHERMES_MODEL=old\nHERMES_HOME=/tmp/a\n";
    let host = "HERMES_MODEL=new\nAPI_SERVER_KEY=host-secret\nFOO=bar\nNOUS_TOKEN=x";
    let merged = merge_env(archive, host);
    assert!(merged.contains("OPENAI_API_KEY=sk-archive"), "{merged}");
    assert!(merged.contains("HERMES_MODEL=new"), "{merged}");
    assert_eq!(merged.matches("HERMES_MODEL=").count(), 1, "{merged}");
    assert!(!merged.contains("HERMES_HOME=/tmp/a"), "{merged}");
    assert!(!merged.contains("FOO=bar"), "{merged}");
    assert!(merged.contains("NOUS_TOKEN=x"), "{merged}");
    assert!(merged.contains("API_SERVER_KEY=host-secret"), "{merged}");
    assert!(host_env_key("NOUS_API_KEY"));
    assert!(host_env_key("HERMES_PROFILE"));
    assert!(host_env_key("API_SERVER_KEY"));
    assert!(!host_env_key("OPENAI_API_KEY"));
}

#[test]
fn messaging_off_disables_only_running_bots_and_preserves_the_rest() {
    let cfg = serde_yaml::from_str::<serde_yaml::Value>(
        "platforms:\n  telegram:\n    enabled: true\n    token: abc\n  slack:\n    enabled: false\n  api_server:\n    enabled: true\n",
    )
    .unwrap();
    let env_text = "DISCORD_BOT_TOKEN=real\nDISCORD_BOT_TOKEN=real\n";
    let legacy = legacy_flags(br#"{"platforms":{"whatsapp":{"enabled":true}}}"#.as_ref());
    let (out, off) = messaging_off(&cfg, env_text, None, Some(&legacy));
    assert!(off.contains(&"Telegram".to_owned()), "{off:?}");
    assert!(off.contains(&"Discord".to_owned()), "{off:?}");
    assert!(off.contains(&"WhatsApp".to_owned()), "{off:?}");
    assert!(!off.iter().any(|l| l.contains("Slack")), "{off:?}");
    assert!(!off.iter().any(|l| l.contains("API Server")), "{off:?}");
    let telegram = out.get("platforms").unwrap().get("telegram").unwrap();
    assert_eq!(
        telegram.get("enabled").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(telegram.get("token").and_then(|v| v.as_str()), Some("abc"));
    let discord = out.get("platforms").unwrap().get("discord").unwrap();
    assert_eq!(
        discord.get("enabled").and_then(|v| v.as_bool()),
        Some(false)
    );
    let slack = out.get("platforms").unwrap().get("slack").unwrap();
    assert_eq!(slack.get("enabled").and_then(|v| v.as_bool()), Some(false));
    let api = out.get("platforms").unwrap().get("api_server").unwrap();
    assert_eq!(api.get("enabled").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(off.len(), 3, "{off:?}");
}

#[test]
fn merge_config_overlays_host_owned_sections_and_preserves_the_rest() {
    let archive = json!({
        "model": "archive-model",
        "providers": {"openai": {"api_key": "archive"}},
        "display": {"theme": "dark"},
    });
    let host = json!({
        "model": "host-model",
        "providers": {"nous": {"api_key": "host"}},
        "display": {"theme": "light"},
    });
    let merged = merge_config(&archive, &host);
    assert_eq!(merged["model"], json!("host-model"));
    assert_eq!(merged["providers"], json!({"nous": {"api_key": "host"}}));
    assert_eq!(merged["display"], json!({"theme": "dark"}));

    // A host config lacking a host-owned key removes the archive's value.
    let merged = merge_config(&archive, &json!({"display": {"theme": "light"}}));
    assert!(merged.get("model").is_none(), "{merged}");
    assert!(merged.get("providers").is_none(), "{merged}");
    assert_eq!(merged["display"], json!({"theme": "dark"}));
}

#[test]
fn merge_auth_keeps_destination_nous_sign_in_and_archive_credential_pool() {
    let archive = json!({
        "active_provider": "nous",
        "providers": {
            "nous": {"api_key": "archive-nous"},
            "openai": {"api_key": "archive-openai"},
        },
        "credential_pool": {
            "nous": [{"access_token": "archive"}],
            "openai": [{"access_token": "openai"}],
        },
    });
    let host = json!({
        "active_provider": "openai",
        "providers": {
            "nous": {"api_key": "host-nous"},
            "anthropic": {"api_key": "host-anthropic"},
        },
        "credential_pool": {
            "nous": [{"access_token": "host"}],
        },
    });
    let merged = merge_auth(&archive, &host);
    assert_eq!(merged["active_provider"], json!("openai"));
    assert_eq!(merged["providers"]["nous"], json!({"api_key": "host-nous"}));
    assert_eq!(
        merged["providers"]["openai"],
        json!({"api_key": "archive-openai"})
    );
    assert!(merged["providers"].get("anthropic").is_none(), "{merged}");
    assert_eq!(
        merged["credential_pool"]["nous"],
        json!([{"access_token": "host"}])
    );
    assert_eq!(
        merged["credential_pool"]["openai"],
        json!([{"access_token": "openai"}])
    );

    // The host's Nous sign-in creates a missing/non-mapping section, and a
    // destination with no active_provider clears an archive's Nous selection.
    let archive = json!({
        "active_provider": "nous",
        "providers": "not-a-map",
        "credential_pool": {"nous": [{"access_token": "archive"}]},
    });
    let host = json!({
        "providers": {"nous": {"api_key": "host-nous"}},
    });
    let merged = merge_auth(&archive, &host);
    assert_eq!(
        merged["providers"],
        json!({"nous": {"api_key": "host-nous"}})
    );
    assert!(merged["credential_pool"].get("nous").is_none(), "{merged}");
    assert_eq!(merged["active_provider"], json!(null));

    // A section neither side has for Nous is never invented.
    let merged = merge_auth(&json!({"providers": {"openai": {}}}), &json!({}));
    assert_eq!(merged, json!({"providers": {"openai": {}}}));
}

#[test]
fn host_owned_json_lists_only_host_keys() {
    let owned = host_owned_json();
    let keys = owned["host_config_keys"].as_array().unwrap();
    assert!(keys.iter().any(|value| value == "model"));
    assert!(!keys.iter().any(|value| value == "api_key"));
    let summary = kept_keys_summary(&serde_yaml::from_str("model: x\nother: y\n").unwrap());
    assert_eq!(summary, vec!["model".to_owned()]);
    let j = messaging_off_json(
        &json!({"platforms":{"telegram":{"enabled":true}}}),
        "",
        None,
        None,
    );
    assert_eq!(j.0["platforms"]["telegram"]["enabled"], json!(false));
    assert_eq!(j.1, vec!["Telegram".to_owned()]);
}

#[test]
fn import_record_parse_preserves_copy_kind_and_result_and_rejects_bad_shapes() {
    let raw = json!({
        "action_id": "copy",
        "pid": 12,
        "kind": "profiles",
        "result": {"created": [{"name": "laptop"}]},
    });
    let entry = import_record::ImportEntry::parse(&raw).expect("copy record parses");
    assert_eq!(entry.kind.as_deref(), Some("profiles"));
    assert_eq!(entry.result, Some(json!({"created": [{"name": "laptop"}]})));
    let roundtrip = entry.to_json();
    assert_eq!(roundtrip["kind"], json!("profiles"));
    assert_eq!(
        roundtrip["result"],
        json!({"created": [{"name": "laptop"}]})
    );
    assert_eq!(
        import_record::ImportEntry::parse(&roundtrip).unwrap(),
        entry
    );

    for raw in [
        json!({"pid": 12, "kind": 5}),
        json!({"pid": 12, "result": []}),
        json!({"pid": 12, "result": "not-an-object"}),
    ] {
        assert!(
            import_record::ImportEntry::parse(&raw).is_none(),
            "{raw} must be rejected"
        );
    }
}

#[test]
fn import_record_copy_undo_record_outlives_later_imports() {
    let home = temp_home("copy-undo");
    import_record::register_in_process(&home, "copy", "profiles").expect("register copy");
    import_record::register_in_process(&home, "undone-copy", "profiles")
        .expect("register undone copy");
    assert!(import_record::update_entry(&home, "copy", |entry| {
        entry.exit_code = Some(0);
        entry.result = Some(json!({"created": [{"name": "laptop"}]}));
    })
    .expect("update copy"));
    assert!(import_record::update_entry(&home, "undone-copy", |entry| {
        entry.exit_code = Some(0);
        entry.result = Some(json!({
            "created": [{"name": "old"}],
            "undone": ["old"],
        }));
    })
    .expect("update undone copy"));
    assert!(
        !import_record::update_entry(&home, "missing", |_| {}).expect("missing action is a no-op")
    );

    for index in 0..25 {
        let action_id = format!("later-{index}");
        import_record::register_in_process(&home, &action_id, "profiles-undo")
            .expect("register later");
        import_record::update_entry(&home, &action_id, |entry| {
            entry.exit_code = Some(0);
        })
        .expect("finish later");
    }

    let copy = import_record::find(&home, "copy").expect("outstanding copy survives pruning");
    assert_eq!(copy.kind.as_deref(), Some("profiles"));
    assert_eq!(copy.result, Some(json!({"created": [{"name": "laptop"}]})));
    assert!(
        import_record::find(&home, "undone-copy").is_none(),
        "a fully undone copy ages out like any import"
    );
    assert!(
        import_record::find(&home, "later-0").is_none(),
        "ordinary history still keeps only the newest window"
    );
    assert_eq!(import_record::read_record(&home).len(), 21);
    let _ = std::fs::remove_dir_all(&home);
}
