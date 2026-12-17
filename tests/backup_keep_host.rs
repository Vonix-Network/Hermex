use hermes_agent_rs::backup_keep_host::*;
use serde_json::json;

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
