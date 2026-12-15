//! Advanced speech lane witnesses: live credential policy and fallback (L16-04),
//! transcription preview gating and long-audio chunking, and voice-mode transcript
//! guards (L13-02).

use hermes_agent_rs::speech::{
    has_speech, is_tts_echo, is_voice_stop_phrase, is_whisper_hallucination, live_access_status,
    open_with_fallback, ordered_live_credentials, rejects_key, shown_text, stt_cut_points,
    stt_preview_available, stt_upload_limit, vendor_reason, voice_stop_hint, EngineAccess,
    LiveAuthMode, LiveCredential, LiveOpenError, VendorRefusal, AUTH_AUTO, AUTH_NOUS,
    AUTH_SUBSCRIPTION, KIND_API_KEY, KIND_NOUS, KIND_SUBSCRIPTION, MIN_ATTEMPT_S, STARTUP_BUDGET_S,
};
use std::cell::RefCell;
use std::time::Duration;

fn cred(kind: &str, bearer: &str, source: &str, key_name: &str) -> LiveCredential {
    LiveCredential::new(bearer, "https://vendor.example", kind, source, key_name)
}

fn access(nous: bool) -> EngineAccess {
    EngineAccess::new(
        "GPT-Live",
        "ChatGPT",
        "OpenAI",
        "voice.gpt_live.auth",
        "hermes auth add openai-codex",
        nous,
    )
}

// ---------------------------------------------------------------------------
// L16-04 live auth
// ---------------------------------------------------------------------------

#[test]
fn live_credentials_are_ordered_by_preference_and_skip_empty() {
    let sub = cred(KIND_SUBSCRIPTION, "sub-token", "ChatGPT subscription", "");
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let nous = cred(KIND_NOUS, "nous-token", "Nous account", "");

    let auto = ordered_live_credentials(LiveAuthMode::Auto, Some(&sub), Some(&key), Some(&nous));
    let kinds: Vec<&str> = auto.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(kinds, vec![KIND_SUBSCRIPTION, KIND_API_KEY, KIND_NOUS]);

    assert_eq!(
        ordered_live_credentials(LiveAuthMode::ApiKey, Some(&sub), Some(&key), None).len(),
        1
    );
    let empty = cred(KIND_API_KEY, "", "OpenAI API key", "OPENAI_API_KEY");
    assert!(ordered_live_credentials(LiveAuthMode::ApiKey, None, Some(&empty), None).is_empty());

    // Preference parsing ignores unknown words and is case/dash-insensitive.
    assert_eq!(LiveAuthMode::parse("API-KEY", true), LiveAuthMode::ApiKey);
    assert_eq!(LiveAuthMode::parse("nous", false), LiveAuthMode::Auto);
    assert_eq!(LiveAuthMode::parse("nous", true), LiveAuthMode::Nous);
    assert_eq!(LiveAuthMode::parse("unknown", true), LiveAuthMode::Auto);
    assert_eq!(LiveAuthMode::Auto.as_str(), AUTH_AUTO);
    assert_eq!(LiveAuthMode::Nous.as_str(), AUTH_NOUS);
    assert_eq!(LiveAuthMode::Subscription.as_str(), AUTH_SUBSCRIPTION);
}

#[test]
fn live_access_status_reports_available_credentials_and_reasons() {
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let status = live_access_status(
        &access(false),
        LiveAuthMode::ApiKey,
        None,
        Some(&key),
        "no credential configured",
        None,
    );
    assert!(status.available);
    assert_eq!(status.source.as_deref(), Some("OpenAI API key"));
    assert_eq!(status.auth, "api_key");
    assert_eq!(status.credentials.get(KIND_API_KEY), Some(&true));
    assert_eq!(status.credentials.get(KIND_SUBSCRIPTION), Some(&false));
    assert!(status.reason.is_none());

    let unavailable = live_access_status(
        &access(true),
        LiveAuthMode::ApiKey,
        None,
        None,
        "no credential configured",
        None,
    );
    assert!(!unavailable.available);
    let reason = unavailable.reason.unwrap();
    assert!(reason.contains("OpenAI API key"), "{reason}");

    let missing_nous = live_access_status(
        &access(true),
        LiveAuthMode::Nous,
        None,
        None,
        "no credential configured",
        None,
    );
    assert!(missing_nous.reason.unwrap().contains("paid access"));
}

#[test]
fn vendor_reason_extracts_documented_error_shapes() {
    assert_eq!(vendor_reason(r#"{"detail":"bad key"}"#), "bad key");
    assert_eq!(
        vendor_reason(r#"{"error":{"message":"quota spent"}}"#),
        "quota spent"
    );
    assert_eq!(vendor_reason(r#"{"error":"plain"}"#), "plain");
    assert_eq!(vendor_reason("  plain body  "), "plain body");
}

#[test]
fn rejects_key_only_treats_auth_failures_as_bad_keys() {
    assert!(rejects_key(401, r#"{"error":{"message":"invalid"}}"#));
    assert!(rejects_key(
        400,
        r#"{"error":{"message":"invalid api_key"}}"#
    ));
    assert!(rejects_key(
        403,
        r#"{"error":{"message":"API key lacks permission"}}"#
    ));
    assert!(!rejects_key(
        403,
        r#"{"error":{"message":"region not supported"}}"#
    ));
    assert!(!rejects_key(
        403,
        r#"{"error":{"message":"billing limit reached"}}"#
    ));
    assert!(!rejects_key(429, r#"{"detail":"quota"}"#));
}

#[test]
fn debug_output_never_leaks_live_bearer() {
    let c = cred(
        KIND_API_KEY,
        "sk-super-secret",
        "OpenAI API key",
        "OPENAI_API_KEY",
    );
    let printed = format!("{c:?}");
    assert!(!printed.contains("sk-super-secret"), "{printed}");
    assert!(printed.contains("OpenAI API key"), "{printed}");
}

#[test]
fn auto_falls_back_after_refusal_and_reports_the_move() {
    let sub = cred(KIND_SUBSCRIPTION, "sub-token", "ChatGPT subscription", "");
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let candidates = [&sub, &key];
    let seen = RefCell::new(Vec::new());

    let (result, fallback) = open_with_fallback(
        &access(false),
        LiveAuthMode::Auto,
        &candidates,
        true,
        Duration::from_secs(20),
        STARTUP_BUDGET_S,
        |credential, timeout| {
            seen.borrow_mut().push((credential.kind.clone(), timeout));
            if credential.kind == KIND_SUBSCRIPTION {
                Err(VendorRefusal::new(
                    429,
                    r#"{"error":{"message":"allowance used"}}"#,
                ))
            } else {
                Ok("session-opened")
            }
        },
    )
    .expect("key succeeds");

    assert_eq!(result, "session-opened");
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, KIND_SUBSCRIPTION);
    assert_eq!(seen[1].0, KIND_API_KEY);
    assert!(seen[0].1 <= Duration::from_secs(20));
    let fallback = fallback.expect("fallback notice");
    assert_eq!(fallback.reason, "quota");
    assert_eq!(fallback.status, Some(429));
    assert_eq!(fallback.from, KIND_SUBSCRIPTION);
    assert_eq!(fallback.to, KIND_API_KEY);
}

#[test]
fn explicit_pick_never_moves_to_another_credential() {
    let sub = cred(KIND_SUBSCRIPTION, "sub-token", "ChatGPT subscription", "");
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let candidates = [&sub, &key];
    let calls = RefCell::new(0);

    let error = open_with_fallback(
        &access(false),
        LiveAuthMode::Subscription,
        &candidates,
        true,
        Duration::from_secs(20),
        STARTUP_BUDGET_S,
        |_, _| -> Result<(), _> {
            *calls.borrow_mut() += 1;
            Err(VendorRefusal::new(429, "quota"))
        },
    )
    .expect_err("explicit pick fails");

    assert_eq!(*calls.borrow(), 1);
    match error {
        LiveOpenError::Failed(message) => {
            assert!(message.contains("allowance is used up"), "{message}");
            assert!(message.contains("api_key"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn rejected_key_is_reported_with_the_replacement_location() {
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let candidates = [&key];
    let error = open_with_fallback(
        &access(false),
        LiveAuthMode::Auto,
        &candidates,
        true,
        Duration::from_secs(20),
        STARTUP_BUDGET_S,
        |_, _| -> Result<(), _> {
            Err(VendorRefusal::new(
                401,
                r#"{"error":{"message":"Incorrect API key provided. Find it at https://x"}}"#,
            ))
        },
    )
    .expect_err("rejected key");

    match error {
        LiveOpenError::KeyRejected {
            key: reported,
            message,
        } => {
            assert_eq!(reported, "OPENAI_API_KEY");
            assert!(message.contains("rejected the API key"), "{message}");
            assert!(message.contains("OPENAI_API_KEY"), "{message}");
            assert!(!message.contains("sk-key"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn fallback_stops_when_less_than_min_attempt_budget_remains() {
    let sub = cred(KIND_SUBSCRIPTION, "sub-token", "ChatGPT subscription", "");
    let key = cred(KIND_API_KEY, "sk-key", "OpenAI API key", "OPENAI_API_KEY");
    let candidates = [&sub, &key];
    let calls = RefCell::new(0);

    // A budget shorter than MIN_ATTEMPT_S means the first refusal raises instead of moving on.
    let error = open_with_fallback(
        &access(false),
        LiveAuthMode::Auto,
        &candidates,
        true,
        Duration::from_secs(20),
        Duration::from_millis(100),
        |_, _| -> Result<(), _> {
            *calls.borrow_mut() += 1;
            Err(VendorRefusal::new(500, "boom"))
        },
    )
    .expect_err("budget exhausted");
    assert_eq!(*calls.borrow(), 1);
    assert!(matches!(error, LiveOpenError::Failed(_)));
    assert!(MIN_ATTEMPT_S > Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// L13-02 voice-mode transcript guards and transcription plumbing
// ---------------------------------------------------------------------------

#[test]
fn whisper_hallucinations_are_filtered_but_real_speech_passes() {
    assert!(is_whisper_hallucination(""));
    assert!(is_whisper_hallucination("  Thank you. "));
    assert!(is_whisper_hallucination("Thank you. Thank you. Thank you."));
    assert!(is_whisper_hallucination("Subscribe to my channel!"));
    assert!(is_whisper_hallucination("продолжение следует"));
    assert!(!is_whisper_hallucination("thank you for the update"));
    assert!(!is_whisper_hallucination("what is the weather"));
}

#[test]
fn voice_stop_phrase_is_exact_and_hint_uses_first_phrase() {
    assert!(is_voice_stop_phrase("Stop.", &["stop"]));
    assert!(is_voice_stop_phrase("  \"stop!\" ", &["stop"]));
    assert!(!is_voice_stop_phrase("stop doing that", &["stop"]));
    assert!(!is_voice_stop_phrase("stop", &[]));
    assert_eq!(
        voice_stop_hint(&["stop", "halt"]),
        "Say \"stop\" to end the voice chat."
    );
    assert_eq!(voice_stop_hint(&[]), "");
}

#[test]
fn tts_echo_guard_catches_whole_and_fragment_captures() {
    let spoken = "The lighthouse stands at the edge of the harbor and shines every night.";
    assert!(is_tts_echo(
        "the lighthouse stands at the edge of the harbor",
        spoken,
        0.6
    ));
    assert!(is_tts_echo(
        "the lighthouse stands at the edge of the harbor and shines every night",
        spoken,
        0.6
    ));
    assert!(!is_tts_echo("wait a moment", spoken, 0.6));
    assert!(!is_tts_echo("", spoken, 0.6));
    // Short interjections skip the fragment fallback.
    assert!(!is_tts_echo("yes", spoken, 0.6));
}

#[test]
fn has_speech_detects_loud_windows_and_ignores_room_tone() {
    let quiet = vec![0x05u8, 0x00].repeat(16000);
    assert!(!has_speech(&quiet));
    assert!(!has_speech(&[]));

    // One second of +-3000 s16le.
    let loud = vec![0xb8u8, 0x0b, 0x48, 0xf4].repeat(4000);
    assert!(has_speech(&loud));

    // Partial window shorter than 100 ms never counts.
    assert!(!has_speech(&loud[..100]));
}

#[test]
fn shown_text_drops_trailing_punctuation_only_noise() {
    assert_eq!(
        shown_text("Hey there, the weather // // //"),
        "Hey there, the weather"
    );
    assert_eq!(shown_text("  Hello world ...  "), "Hello world");
    assert_eq!(shown_text("Hello world"), "Hello world");
    assert_eq!(shown_text("!!!!"), "!!!!");
}

#[test]
fn preview_availability_follows_provider_cost_rules() {
    // Local provider preview is on unless voice.streaming_stt is off.
    assert!(stt_preview_available(
        true, "local", false, None, "voice", false
    ));
    assert!(!stt_preview_available(
        true,
        "local",
        false,
        Some("off"),
        "voice",
        false
    ));
    assert!(stt_preview_available(
        true,
        "local_command",
        false,
        Some("on"),
        "voice",
        false
    ));

    // Cloud provider only when opted in; dictation honours stt.streaming.
    assert!(!stt_preview_available(
        true, "openai", false, None, "voice", false
    ));
    assert!(stt_preview_available(
        true,
        "openai",
        false,
        Some("on"),
        "voice",
        false
    ));
    assert!(stt_preview_available(
        true,
        "openai",
        false,
        None,
        "dictation",
        true
    ));
    // voice.streaming_stt governs conversation only; dictation still honours stt.streaming.
    assert!(stt_preview_available(
        true,
        "openai",
        false,
        Some("off"),
        "dictation",
        true
    ));

    // Never when disabled, streaming wire exists, or provider is none.
    assert!(!stt_preview_available(
        false,
        "local",
        false,
        None,
        "dictation",
        true
    ));
    assert!(!stt_preview_available(
        true,
        "local",
        true,
        None,
        "dictation",
        true
    ));
    assert!(!stt_preview_available(
        true,
        "none",
        false,
        None,
        "dictation",
        true
    ));
}

#[test]
fn stt_upload_limits_match_vendor_caps() {
    let mb = 1024 * 1024;
    assert_eq!(
        stt_upload_limit("openai", Some("whisper-1")),
        (25 * mb, Some(600.0))
    );
    assert_eq!(
        stt_upload_limit("openai", Some("gpt-4o-transcribe")),
        (25 * mb, Some(450.0))
    );
    assert_eq!(stt_upload_limit("groq", None), (25 * mb, None));
    assert_eq!(stt_upload_limit("mistral", None), (500 * mb, Some(3600.0)));
    assert_eq!(stt_upload_limit("elevenlabs", None).0, 5 * 1024 * mb - 1);
    assert_eq!(stt_upload_limit("gemini", None).0, 70 * mb);
    let (bytes, seconds) = stt_upload_limit("unknown", None);
    assert!(bytes > 0);
    assert_eq!(seconds, None);
}

#[test]
fn cut_points_prefer_pauses_close_to_the_ideal_cut() {
    // 100s audio, 30s target -> ideal cuts at 30, 60, 90; pauses near them chosen.
    let cuts = stt_cut_points(100.0, 30.0, &[2.0, 28.5, 59.0, 61.0, 88.0, 99.0]);
    assert_eq!(cuts, vec![28.5, 58.5, 88.0]);

    // Without pauses, cuts sit exactly at the ideal points.
    assert_eq!(stt_cut_points(100.0, 30.0, &[]), vec![30.0, 60.0, 90.0]);

    // Short audio below target needs no cuts.
    assert!(stt_cut_points(12.0, 30.0, &[5.0]).is_empty());
}
