//! Parity witnesses for the messaging and media tools lane (L6-12, L6-15)
//! against the pinned v1.0.4 oracle.
//!
//! Calls run through production dispatch on temp profile homes. The runtime
//! owns no Discord, TTS, image/video, vision, or xAI transport, so every
//! valid call still fails closed; these witnesses pin the schema, config,
//! credential-detection, and argument-validation surfaces around that edge.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-tools-msg-{label}-{}-{n}", std::process::id()));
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

fn runtime_for(home: ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home)
}

fn write_config(home: &ProfileHome, yaml: &str) {
    std::fs::write(home.config_path(), yaml).unwrap();
}

fn call(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: Value,
) -> (DispatchStatus, Option<ToolErrorCode>, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &arguments.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, outcome.code, parsed)
}

fn error_text(body: &Value) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn definition(runtime: &ToolRuntime, tool: &str) -> Value {
    runtime
        .registry()
        .get(tool)
        .unwrap_or_else(|| panic!("{tool} registered"))
        .definition()
}

// ── L6-12: Discord static surface ───────────────────────────────────────────

#[test]
fn discord_schema_matches_oracle_action_order_and_has_no_schema_defaults() {
    let runtime = runtime_for(temp_home("discord-schema"));

    let core = definition(&runtime, "discord");
    let core_params = &core["function"]["parameters"];
    assert_eq!(
        core_params["properties"]["action"]["enum"],
        json!(["search_members", "fetch_messages", "create_thread"])
    );
    assert_eq!(
        core_params["properties"]["limit"]["description"],
        "Max results (default 50). Applies to fetch_messages, search_members."
    );
    assert!(
        core_params["properties"]["limit"].get("default").is_none(),
        "oracle advertises no JSON-schema default for limit: {core_params}"
    );
    assert_eq!(
        core_params["properties"]["auto_archive_duration"]["description"],
        "Thread archive duration in minutes (create_thread, default 1440)."
    );
    assert!(
        core_params["properties"]["auto_archive_duration"]
            .get("default")
            .is_none(),
        "oracle advertises no JSON-schema default for auto_archive_duration: {core_params}"
    );

    let admin = definition(&runtime, "discord_admin");
    assert_eq!(
        admin["function"]["parameters"]["properties"]["action"]["enum"],
        json!([
            "list_guilds",
            "server_info",
            "list_channels",
            "channel_info",
            "list_roles",
            "member_info",
            "list_pins",
            "pin_message",
            "unpin_message",
            "delete_message",
            "add_role",
            "remove_role"
        ])
    );
}

#[test]
fn discord_validates_thread_duration_and_allowlist_comma_string() {
    let home = temp_home("discord-validation");
    write_config(
        &home,
        "discord:\n  server_actions: \" list_guilds , create_thread , bogus \"\n",
    );
    let runtime = runtime_for(home);

    let (status, code, body) = call(
        &runtime,
        "discord",
        json!({
            "action": "create_thread",
            "channel_id": "123",
            "name": "parity",
            "auto_archive_duration": 61
        }),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("auto_archive_duration must be 60, 1440, 4320, or 10080."),
        "{body}"
    );

    let (status, code, body) = call(
        &runtime,
        "discord",
        json!({
            "action": "create_thread",
            "channel_id": "123",
            "name": "parity",
            "auto_archive_duration": 60
        }),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::UnsupportedHost), "{body}");

    let (status, code, body) = call(&runtime, "discord_admin", json!({"action": "list_guilds"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::UnsupportedHost), "{body}");

    let (status, code, body) = call(
        &runtime,
        "discord_admin",
        json!({"action": "server_info", "guild_id": "123"}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(code.is_some(), "{body}");
    assert!(
        error_text(&body).contains("disabled by config (discord.server_actions)"),
        "{body}"
    );
}

// ── L6-15: TTS config / voice surface ───────────────────────────────────────

#[test]
fn text_to_speech_use_gateway_and_provider_normalization_follow_oracle() {
    let cases = [
        (
            "use-gateway-yes",
            "tts:\n  provider: edge\n  use_gateway: \"yes\"\n",
        ),
        (
            "use-gateway-true",
            "tts:\n  provider: xai\n  use_gateway: true\n",
        ),
        (
            "nous-trimmed",
            "tts:\n  provider: \" NOUS \"\n  use_gateway: \"false\"\n",
        ),
        (
            "provider-lower",
            "tts:\n  provider: \" OpenAI \"\n  use_gateway: 0\n",
        ),
    ];
    for (label, yaml) in cases {
        let home = temp_home(label);
        write_config(&home, yaml);
        let runtime = runtime_for(home);
        let (status, code, body) = call(&runtime, "text_to_speech", json!({"text": "hello"}));
        assert_eq!(status, DispatchStatus::Rejected, "{label}: {body}");
        assert_eq!(
            code,
            Some(ToolErrorCode::ProviderUnavailable),
            "{label}: {body}"
        );
        assert!(
            error_text(&body).contains("tts.provider='openai'"),
            "{label}: {body}"
        );
    }
}

#[test]
fn text_to_speech_voice_id_is_validated_only_when_elevenlabs_is_active() {
    let edge_home = temp_home("tts-voice-edge");
    write_config(&edge_home, "tts:\n  provider: edge\n");
    let edge = runtime_for(edge_home);
    let (status, code, body) = call(
        &edge,
        "text_to_speech",
        json!({"text": "hello", "voice_id": "bad id!"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("tts.provider='edge'"), "{body}");

    let eleven_home = temp_home("tts-voice-elevenlabs");
    write_config(&eleven_home, "tts:\n  provider: ElevenLabs\n");
    let eleven = runtime_for(eleven_home);
    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "hello", "voice_id": "bad id!"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Invalid ElevenLabs voice_id 'bad id!': use a voice_id returned by find_voices."
    );

    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "hello", "voice_id": "validvoice123"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("tts.provider='elevenlabs'"),
        "{body}"
    );
}

#[test]
fn text_to_speech_find_voices_checks_provider_key_then_filters_in_oracle_order() {
    let edge_home = temp_home("tts-find-edge");
    write_config(&edge_home, "tts:\n  provider: edge\n");
    let edge = runtime_for(edge_home);
    let (status, code, body) = call(
        &edge,
        "text_to_speech",
        json!({"text": "", "find_voices": {"source": "bogus"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("find_voices needs tts.provider: elevenlabs"),
        "{body}"
    );

    let eleven_home = temp_home("tts-find-eleven");
    write_config(&eleven_home, "tts:\n  provider: elevenlabs\n");
    let eleven = runtime_for(eleven_home.clone());
    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"source": "bogus"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("ELEVENLABS_API_KEY not set. Get one at https://elevenlabs.io/"),
        "{body}"
    );

    std::fs::write(eleven_home.env_path(), "ELEVENLABS_API_KEY=sk-test\n").unwrap();
    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"source": "bogus"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "find_voices.source must be one of library, account"
    );

    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"source": "LIBRARY", "sort": "TRENDING"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        !error_text(&body).contains("ELEVENLABS_API_KEY not set"),
        "{body}"
    );

    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"sort": "bogus"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "find_voices.sort must be one of usage_character_count_1y, trending, cloned_by_count, created_date"
    );

    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"page": "abc"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Invalid library page 'abc': pass next_page from the previous result."
    );

    let (status, code, body) = call(
        &eleven,
        "text_to_speech",
        json!({"text": "", "find_voices": {"page": "abc", "sort": "bogus"}}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Invalid library page 'abc': pass next_page from the previous result."
    );

    for find in [
        json!({"source": "ACCOUNT", "sort": "bogus", "page": "abc"}),
        json!({"page_size": 500}),
        json!({"page_size": "bad"}),
    ] {
        let (status, code, body) = call(
            &eleven,
            "text_to_speech",
            json!({"text": "", "find_voices": find}),
        );
        assert_eq!(status, DispatchStatus::Rejected, "{body}");
        assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
        assert!(
            !error_text(&body).contains("ELEVENLABS_API_KEY not set"),
            "{body}"
        );
    }
}

#[test]
fn media_schemas_advertise_unbounded_duration_and_plain_voice_id() {
    let runtime = runtime_for(temp_home("media-schema"));
    let speech = definition(&runtime, "text_to_speech");
    assert!(
        speech["function"]["parameters"]["properties"]["voice_id"]
            .get("maxLength")
            .is_none(),
        "{speech}"
    );
    for tool in ["video_generate", "xai_video_extend"] {
        let def = definition(&runtime, tool);
        let duration = &def["function"]["parameters"]["properties"]["duration"];
        assert_eq!(duration["type"], "integer", "{tool}: {duration}");
        assert!(duration.get("minimum").is_none(), "{tool}: {duration}");
        assert!(duration.get("maximum").is_none(), "{tool}: {duration}");
    }
}

#[test]
fn image_generate_detects_fal_key_from_profile_dotenv() {
    let home = temp_home("image-dotenv");
    std::fs::write(home.env_path(), "FAL_KEY=fal-test\n").unwrap();
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("image provider credential is configured (FAL_KEY)"),
        "{body}"
    );
}

// ── L6-15: xAI video edit/extend and x_search ───────────────────────────────

#[test]
fn xai_video_tools_detect_profile_credentials_and_keep_extend_zero_rejected() {
    let home = temp_home("xai-video-no-creds");
    write_config(&home, "video_gen:\n  provider: xai\n");
    let runtime = runtime_for(home);
    for tool in ["xai_video_edit", "xai_video_extend"] {
        let (status, code, body) = call(
            &runtime,
            tool,
            json!({"prompt": "gold", "video_url": "https://cdn.example.com/a.mp4"}),
        );
        assert_eq!(status, DispatchStatus::Rejected, "{tool}: {body}");
        assert_eq!(
            code,
            Some(ToolErrorCode::ProviderUnavailable),
            "{tool}: {body}"
        );
        assert!(
            error_text(&body).contains("No xAI credentials found"),
            "{tool}: {body}"
        );
    }

    let (status, code, body) = call(
        &runtime,
        "xai_video_extend",
        json!({
            "prompt": "more",
            "video_url": "https://cdn.example.com/a.mp4",
            "duration": 0
        }),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert!(
        matches!(
            code,
            Some(ToolErrorCode::InvalidArguments | ToolErrorCode::ArgumentRange)
        ),
        "{body}"
    );

    let home = temp_home("xai-video-env");
    write_config(&home, "video_gen:\n  provider: xai\n");
    std::fs::write(home.env_path(), "XAI_API_KEY=xai-test\n").unwrap();
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "xai_video_extend",
        json!({"prompt": "more", "video_url": "https://cdn.example.com/a.mp4"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        !error_text(&body).contains("No xAI credentials found"),
        "{body}"
    );
    assert!(
        error_text(&body).contains("no TLS media transport"),
        "{body}"
    );
}

#[test]
fn x_search_rejects_invalid_configured_reasoning_effort() {
    let home = temp_home("xsearch-effort-bad");
    write_config(&home, "x_search:\n  reasoning_effort: extreme\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(&runtime, "x_search", json!({"query": "rust lang"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "x_search.reasoning_effort must be one of: low, medium, high, xhigh (got 'extreme')"
    );

    let home = temp_home("xsearch-effort-ok");
    write_config(&home, "x_search:\n  reasoning_effort: \" XHIGH \"\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(&runtime, "x_search", json!({"query": "rust lang"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("No xAI credentials"), "{body}");
}

#[test]
fn x_search_detects_profile_env_and_stored_oauth_credentials() {
    let env_home = temp_home("xsearch-dotenv");
    std::fs::write(env_home.env_path(), "XAI_API_KEY=xai-test\n").unwrap();
    let env_runtime = runtime_for(env_home);
    let (status, code, body) = call(&env_runtime, "x_search", json!({"query": "rust lang"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("xAI credentials are configured"),
        "{body}"
    );

    let oauth_home = temp_home("xsearch-oauth");
    std::fs::write(
        oauth_home.home.join("auth.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "providers": {
                "xai-oauth": {
                    "tokens": {
                        "access_token": "oauth-access",
                        "refresh_token": "oauth-refresh",
                        "token_type": "Bearer"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let oauth_runtime = runtime_for(oauth_home);
    let (status, code, body) = call(&oauth_runtime, "x_search", json!({"query": "rust lang"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("xAI credentials are configured"),
        "{body}"
    );

    let empty_home = temp_home("xsearch-empty-dotenv");
    std::fs::write(empty_home.env_path(), "XAI_API_KEY=\n").unwrap();
    let empty_runtime = runtime_for(empty_home);
    let (status, code, body) = call(&empty_runtime, "x_search", json!({"query": "rust lang"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("No xAI credentials"), "{body}");
}
