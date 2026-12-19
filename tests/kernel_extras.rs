//! Kernel extras: the goal loop, MoA config/planning, per-session model overrides and the
//! operator-facing failure copy.
//!
//! Provider traffic is a loopback OpenAI-compatible fixture; no live network or credential is used.

use base64::Engine;
use hermes_agent_rs::agent::{Agent, ModelPin, PinSource, ReasoningConfig, REASONING_EFFORTS};
use hermes_agent_rs::error_copy::{
    agent_init_failure_message, chat_error_response, reason_key, refusal_text,
    sanitize_persisted_error, scrub_retained_stamps, FailureReason, MAX_PERSISTED_ERROR_CHARS,
    SITE_FAILURE_CODES,
};
use hermes_agent_rs::goal::{
    GoalJudge, GoalState, GoalStatus, JudgeRequest, JudgeVerdict, UnavailableJudge, Verdict,
    WaitDirective, CONTINUATION_PROMPT_TEMPLATE, DEFAULT_MAX_TURNS, NEEDS_USER_PAUSE_PREFIX,
    UNACHIEVABLE_PAUSE_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::moa::{
    apply_user_moa_presets, coerce_fanout, coerce_privacy_filter, decode_moa_turn,
    exact_moa_preset_name, is_preset_field_path, normalize_moa_config, normalize_preset,
    resolve_moa_preset, skip_deep_merge, validate_moa_payload, DegradedReferencePolicy, Fanout,
    MoaSlot, PrivacyFilter, DEFAULT_MOA_PRESET_NAME, MOA_MARKER_PREFIX,
};
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::ProviderRoute;
use serde_json::{json, Value as JsonValue};
use serde_yaml::Value as YamlValue;
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-kernel-extras-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create kernel-extras test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict kernel-extras test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve kernel-extras test home");
    home.ensure().expect("ensure kernel-extras test home");
    (root, home)
}

fn route(provider: &str, model: &str) -> ProviderRoute {
    ProviderRoute {
        provider: provider.to_owned(),
        model: model.to_owned(),
        base_url: None,
    }
}

fn custom_route(base_url: &str, model: &str) -> ProviderRoute {
    ProviderRoute {
        provider: "custom".to_owned(),
        model: model.to_owned(),
        base_url: Some(base_url.to_owned()),
    }
}

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<JsonValue> {
        self.join.join().expect("loopback fixture server failed");
        self.requests
            .try_iter()
            .map(|raw| request_body(&raw))
            .collect()
    }
}

fn fixture_server(responses: Vec<String>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read provider request");
            sender.send(request).expect("capture provider request");
            let _ = stream.write_all(response.as_bytes());
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

fn json_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn final_body(content: &str) -> String {
    json_response(
        &json!({
            "choices": [{
                "message": {"content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    )
}

fn request_body(request: &[u8]) -> JsonValue {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
}

// ---------------------------------------------------------------------------
// Goal loop
// ---------------------------------------------------------------------------

struct ScriptedJudge {
    verdicts: Mutex<VecDeque<JudgeVerdict>>,
}

impl ScriptedJudge {
    fn new(verdicts: impl IntoIterator<Item = JudgeVerdict>) -> Self {
        Self {
            verdicts: Mutex::new(verdicts.into_iter().collect()),
        }
    }
}

impl GoalJudge for ScriptedJudge {
    fn judge(&self, _request: &JudgeRequest<'_>) -> JudgeVerdict {
        self.verdicts
            .lock()
            .expect("scripted judge lock")
            .pop_front()
            .expect("scripted judge ran out of verdicts")
    }
}

#[test]
fn goal_unavailable_judge_never_completes_and_exhaustion_pauses() {
    let mut goal = GoalState::new("ship the port", Some(2)).expect("goal");
    let judge = UnavailableJudge;

    let first = goal.after_turn(&judge, "made progress");
    assert!(first.should_continue);
    assert_eq!(first.verdict, Some(Verdict::Continue));
    assert_eq!(first.status, GoalStatus::Active);
    assert_eq!(goal.turns_used, 1);
    assert_eq!(goal.consecutive_transport_failures, 1);

    let second = goal.after_turn(&judge, "made more progress");
    assert!(!second.should_continue);
    assert_eq!(second.status, GoalStatus::Paused);
    assert_eq!(second.verdict, Some(Verdict::Continue));
    assert!(second.continuation_prompt.is_none());
    assert_eq!(goal.status, GoalStatus::Paused);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some("turn budget exhausted (2/2)")
    );
    assert_ne!(goal.last_verdict, Some(Verdict::Done));
}

#[test]
fn goal_done_ends_the_loop_and_is_not_judged_again() {
    let mut goal = GoalState::new("finish", Some(5)).expect("goal");
    let judge = ScriptedJudge::new([JudgeVerdict::new(Verdict::Done, "tests pass")]);

    let decision = goal.after_turn(&judge, "done: cargo test passed");
    assert!(!decision.should_continue);
    assert_eq!(decision.status, GoalStatus::Done);
    assert_eq!(decision.verdict, Some(Verdict::Done));
    assert_eq!(decision.message, "✓ Goal achieved: tests pass");
    assert_eq!(goal.turns_used, 1);

    // A done goal is inactive: this must not consume the (now empty) scripted judge.
    let again = goal.after_turn(&judge, "anything");
    assert_eq!(again.verdict, None);
    assert_eq!(again.status, GoalStatus::Done);
    assert_eq!(goal.turns_used, 1);
}

#[test]
fn goal_blocked_and_needs_user_pause_with_recorded_reasons() {
    let mut blocked = GoalState::new("reach the network", Some(5)).expect("goal");
    let judge = ScriptedJudge::new([JudgeVerdict::new(
        Verdict::Blocked,
        "the host has no route to that service",
    )]);
    let decision = blocked.after_turn(&judge, "I cannot reach it");
    assert!(!decision.should_continue);
    assert_eq!(decision.status, GoalStatus::Paused);
    assert_eq!(decision.verdict, Some(Verdict::Blocked));
    let expected = format!("{UNACHIEVABLE_PAUSE_PREFIX}the host has no route to that service");
    assert_eq!(blocked.paused_reason.as_deref(), Some(expected.as_str()));

    let mut needs_user = GoalState::new("publish", Some(5)).expect("goal");
    let judge = ScriptedJudge::new([JudgeVerdict::new(
        Verdict::NeedsUser,
        "sign in to the registry first",
    )]);
    let decision = needs_user.after_turn(&judge, "please sign in");
    assert!(!decision.should_continue);
    assert_eq!(decision.status, GoalStatus::Paused);
    assert_eq!(decision.verdict, Some(Verdict::NeedsUser));
    let expected = format!("{NEEDS_USER_PAUSE_PREFIX}sign in to the registry first");
    assert_eq!(needs_user.paused_reason.as_deref(), Some(expected.as_str()));
}

#[test]
fn goal_auto_pauses_after_three_unparseable_judge_replies() {
    let mut goal = GoalState::new("finish", Some(20)).expect("goal");
    let judge = ScriptedJudge::new(
        (0..3).map(|_| JudgeVerdict::parse("the judge forgot the JSON contract")),
    );

    assert!(goal.after_turn(&judge, "one").should_continue);
    assert!(goal.after_turn(&judge, "two").should_continue);
    let third = goal.after_turn(&judge, "three");
    assert!(!third.should_continue);
    assert_eq!(third.status, GoalStatus::Paused);
    assert_eq!(goal.consecutive_parse_failures, 3);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some("judge model returned unparseable output 3 turns in a row")
    );
    assert!(third
        .message
        .contains("isn't returning the required JSON verdict"));
    assert!(third.message.contains("google/gemini-3-flash-preview"));
    assert!(third.message.contains("~/.hermes/config.yaml"));
}

#[test]
fn goal_auto_pauses_after_five_judge_transport_failures() {
    let mut goal = GoalState::new("finish", Some(20)).expect("goal");
    struct DeadJudge;
    impl GoalJudge for DeadJudge {
        fn judge(&self, _request: &JudgeRequest<'_>) -> JudgeVerdict {
            JudgeVerdict::unavailable("401 invalid api key")
        }
    }
    let judge = DeadJudge;
    for turn in 1..=4 {
        let decision = goal.after_turn(&judge, "progress");
        assert!(decision.should_continue, "turn {turn} should continue");
    }
    let fifth = goal.after_turn(&judge, "progress");
    assert!(!fifth.should_continue);
    assert_eq!(fifth.status, GoalStatus::Paused);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some(
            "judge API unreachable 5 turns in a row (check auxiliary.goal_judge provider/key in config.yaml)"
        )
    );
    assert!(fifth.message.contains("deepseek-flash"));
    assert!(fifth.message.contains("~/.hermes/config.yaml"));
}

#[test]
fn goal_judge_reply_parsing_matches_the_oracle_shapes() {
    let done = JudgeVerdict::parse(r#"{"verdict": "DONE", "reason": "all checks pass"}"#);
    assert_eq!(done.verdict, Verdict::Done);
    assert_eq!(done.reason, "all checks pass");
    assert!(!done.parse_failed);

    let legacy = JudgeVerdict::parse(r#"{"done": "yes", "reason": "shipped"}"#);
    assert_eq!(legacy.verdict, Verdict::Done);

    let fenced =
        JudgeVerdict::parse("```json\n{\"verdict\":\"needs-user\",\"reason\":\"sign in\"}\n```");
    assert_eq!(fenced.verdict, Verdict::NeedsUser);
    assert_eq!(fenced.reason, "sign in");

    // A judge WAIT is a timed back-off only; pid/session targets no longer parse and fall back
    // to continue with the oracle's targetless reason.
    let session =
        JudgeVerdict::parse(r#"{"verdict":"wait","wait_on_session":"sess-1","reason":"CI"}"#);
    assert_eq!(session.verdict, Verdict::Continue);
    assert_eq!(session.wait, None);
    assert_eq!(
        session.reason,
        "CI (wait verdict had no target — continuing)"
    );

    let pid = JudgeVerdict::parse(r#"{"verdict":"wait","wait_on_pid":4242,"reason":"build"}"#);
    assert_eq!(pid.verdict, Verdict::Continue);
    assert_eq!(pid.wait, None);
    assert_eq!(
        pid.reason,
        "build (wait verdict had no target — continuing)"
    );

    let seconds = JudgeVerdict::parse(r#"{"verdict":"wait","wait_for_seconds":600}"#);
    assert_eq!(seconds.wait, Some(WaitDirective::Seconds(600)));
    assert_eq!(seconds.reason, "no reason provided");

    let targetless = JudgeVerdict::parse(r#"{"verdict":"wait","reason":"soon"}"#);
    assert_eq!(targetless.verdict, Verdict::Continue);
    assert_eq!(
        targetless.reason,
        "soon (wait verdict had no target — continuing)"
    );

    let unknown = JudgeVerdict::parse(r#"{"verdict":"sideways","reason":"?"}"#);
    assert_eq!(unknown.verdict, Verdict::Continue);

    let empty = JudgeVerdict::parse("");
    assert!(empty.parse_failed);
    assert_eq!(empty.reason, "judge returned empty response");

    let garbage = JudgeVerdict::parse("not json at all");
    assert!(garbage.parse_failed);
    assert_eq!(garbage.verdict, Verdict::Continue);

    // The non-JSON reason carries a bounded excerpt, not the whole reply.
    let noisy = JudgeVerdict::parse(&"z".repeat(500));
    assert!(noisy.parse_failed);
    assert!(noisy.reason.chars().count() < 230, "{}", noisy.reason.len());
}

#[test]
fn goal_continuation_prompt_and_resume_contract() {
    let mut goal = GoalState::new("port the goal loop", Some(4)).expect("goal");
    let judge = ScriptedJudge::new([
        JudgeVerdict::new(Verdict::Continue, "keep going"),
        JudgeVerdict::new(Verdict::Blocked, "stopped"),
    ]);

    let decision = goal.after_turn(&judge, "working");
    let prompt = decision.continuation_prompt.expect("active prompt");
    assert_eq!(
        prompt,
        CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", "port the goal loop")
    );
    assert!(prompt.contains("port the goal loop"));

    let paused = goal.after_turn(&judge, "stopped");
    assert!(paused.continuation_prompt.is_none());
    assert!(goal.resume(false));
    assert_eq!(goal.turns_used, 2);
    assert!(goal.resume(true));
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(goal.turns_used, 0);
    assert!(goal.paused_reason.is_none());

    goal.clear();
    assert_eq!(goal.status, GoalStatus::Cleared);
    assert!(!goal.resume(true));
}

#[test]
fn goal_refuses_empty_text_and_caps_the_default_budget() {
    let error = GoalState::new("   ", None).expect_err("empty goal");
    assert!(error.to_string().contains("goal text is empty"));
    let goal = GoalState::new("something", Some(0)).expect("goal");
    assert_eq!(goal.max_turns, DEFAULT_MAX_TURNS);
    assert_eq!(goal.turns_used, 0);
}

#[test]
fn goal_empty_response_does_not_call_the_judge() {
    let mut goal = GoalState::new("something", Some(5)).expect("goal");
    let judge = ScriptedJudge::new([]);
    let decision = goal.after_turn(&judge, "   ");
    assert_eq!(decision.verdict, Some(Verdict::Continue));
    assert_eq!(decision.reason, "empty response (nothing to evaluate)");
    assert_eq!(goal.consecutive_parse_failures, 0);
    assert_eq!(goal.consecutive_transport_failures, 0);
}

// ---------------------------------------------------------------------------
// MoA config and planning
// ---------------------------------------------------------------------------

fn yaml(text: &str) -> YamlValue {
    serde_yaml::from_str(text).expect("parse yaml fixture")
}

fn map_get<'a>(value: &'a YamlValue, key: &str) -> &'a YamlValue {
    value
        .as_mapping()
        .expect("mapping")
        .get(YamlValue::String(key.to_owned()))
        .expect("mapping key")
}

#[test]
fn moa_empty_config_seeds_the_oracle_default_preset() {
    let config = normalize_moa_config(&YamlValue::Null);
    assert_eq!(config.default_preset, DEFAULT_MOA_PRESET_NAME);
    assert_eq!(config.active_preset, "");
    assert_eq!(config.presets.len(), 1);
    assert_eq!(config.privacy_filter, PrivacyFilter::Off);

    let preset = config.default_preset();
    assert!(preset.enabled);
    assert_eq!(
        preset
            .reference_models
            .iter()
            .map(|slot| (slot.provider.as_str(), slot.model.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("openai-codex", "gpt-6.1-sol"),
            ("openrouter", "deepseek/deepseek-v4-pro"),
        ]
    );
    assert_eq!(preset.aggregator.provider, "openrouter");
    assert_eq!(preset.aggregator.model, "anthropic/claude-opus-4.8");
    assert_eq!(preset.fanout, Fanout::UserTurn);
    assert_eq!(
        preset.degraded_reference_policy,
        DegradedReferencePolicy::Loud
    );
    assert_eq!(preset.reference_timeout, None);
    assert_eq!(preset.reference_temperature, None);
}

#[test]
fn moa_named_presets_fall_back_in_declaration_order() {
    let raw = yaml(
        r#"
default_preset: missing
active_preset: review
presets:
  review:
    aggregator: {provider: openrouter, model: judge}
  fast:
    enabled: false
"#,
    );
    let config = normalize_moa_config(&raw);
    assert_eq!(config.default_preset, "review");
    assert_eq!(config.active_preset, "review");
    assert_eq!(
        config.presets.names().collect::<Vec<_>>(),
        vec!["review", "fast"]
    );
    assert!(!config.presets.get("fast").expect("fast").enabled);

    let stranger = normalize_moa_config(&yaml("active_preset: absent"));
    assert_eq!(stranger.active_preset, "");
}

#[test]
fn moa_slots_normalize_and_drop_invalid_entries() {
    let preset = normalize_preset(&yaml(
        r#"
enabled: false
reference_models:
  - provider: openrouter
    model: " deepseek/x "
    reasoning_effort: HIGH
  - provider: ""
    model: orphan
  - provider: moa
    model: recursive
  - {provider: p, model: m, reasoning_effort: {enabled: false}}
  - {provider: p, model: m2, reasoning_effort: {effort: fast}, enabled: false}
aggregator: {provider: agg, model: judge, enabled: false}
"#,
    ));
    assert!(!preset.enabled);
    let slots: Vec<&MoaSlot> = preset.reference_models.iter().collect();
    assert_eq!(slots.len(), 3);
    assert_eq!(slots[0].provider, "openrouter");
    assert_eq!(slots[0].model, "deepseek/x");
    assert_eq!(slots[0].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(slots[1].reasoning_effort.as_deref(), Some("none"));
    assert_eq!(slots[2].reasoning_effort.as_deref(), Some("fast"));
    assert!(!slots[2].enabled);
    assert!(preset.aggregator.enabled);
    assert_eq!(preset.aggregator.provider, "agg");

    // Every advisor invalid (or none given) falls back to the seeded pair.
    let fallback = normalize_preset(&yaml(
        "reference_models: [broken, {provider: '', model: ''}]",
    ));
    assert_eq!(fallback.reference_models.len(), 2);
    assert_eq!(fallback.reference_models[0].provider, "openai-codex");
}

#[test]
fn moa_reference_models_accept_a_hand_edited_json_string() {
    let preset = normalize_preset(&yaml(
        r#"reference_models: '[{"provider":"p","model":"m"}]'"#,
    ));
    assert_eq!(preset.reference_models.len(), 1);
    assert_eq!(preset.reference_models[0].provider, "p");

    let broken = normalize_preset(&yaml(r#"reference_models: "not json""#));
    assert_eq!(broken.reference_models.len(), 2, "seeded fallback");
}

#[test]
fn moa_fanout_coercion_matches_the_canonical_strings() {
    assert_eq!(coerce_fanout(None), Fanout::UserTurn);
    assert_eq!(
        coerce_fanout(Some(&yaml("per_iteration"))),
        Fanout::PerIteration
    );
    assert_eq!(coerce_fanout(Some(&yaml("user_turn"))), Fanout::UserTurn);
    assert_eq!(coerce_fanout(Some(&yaml("every_n:4"))), Fanout::EveryN(4));
    assert_eq!(
        coerce_fanout(Some(&yaml("every_n:1"))),
        Fanout::PerIteration
    );
    assert_eq!(
        coerce_fanout(Some(&yaml("{mode: every_n, n: 3}"))),
        Fanout::EveryN(3)
    );
    assert_eq!(
        coerce_fanout(Some(&yaml("{mode: every_n, n: 1}"))),
        Fanout::PerIteration
    );
    assert_eq!(
        coerce_fanout(Some(&yaml("{mode: user_turn}"))),
        Fanout::UserTurn
    );
    assert_eq!(coerce_fanout(Some(&yaml("nonsense"))), Fanout::UserTurn);

    assert_eq!(Fanout::UserTurn.as_str(), "user_turn");
    assert_eq!(Fanout::EveryN(3).as_str(), "every_n:3");
    assert!(Fanout::UserTurn.runs_on(1));
    assert!(!Fanout::UserTurn.runs_on(2));
    assert!(Fanout::PerIteration.runs_on(7));
    assert!(Fanout::EveryN(3).runs_on(1));
    assert!(!Fanout::EveryN(3).runs_on(2));
    assert!(!Fanout::EveryN(3).runs_on(3));
    assert!(Fanout::EveryN(3).runs_on(4));
    assert!(Fanout::EveryN(3).runs_on(7));
    assert!(!Fanout::PerIteration.runs_on(0));
}

#[test]
fn moa_degraded_policy_and_privacy_filter_default_safely() {
    assert_eq!(
        normalize_preset(&yaml("degraded_reference_policy: SILENT")).degraded_reference_policy,
        DegradedReferencePolicy::Silent
    );
    assert_eq!(
        normalize_preset(&yaml("degraded_reference_policy: audit")).degraded_reference_policy,
        DegradedReferencePolicy::Loud
    );

    assert_eq!(coerce_privacy_filter(None), PrivacyFilter::Off);
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("false"))),
        PrivacyFilter::Off
    );
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("true"))),
        PrivacyFilter::Full
    );
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("yes"))),
        PrivacyFilter::Full
    );
    assert_eq!(coerce_privacy_filter(Some(&yaml("1"))), PrivacyFilter::Full);
    assert_eq!(coerce_privacy_filter(Some(&yaml("0"))), PrivacyFilter::Off);
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("display"))),
        PrivacyFilter::Display
    );
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("full"))),
        PrivacyFilter::Full
    );
    assert_eq!(
        coerce_privacy_filter(Some(&yaml("unknown"))),
        PrivacyFilter::Off
    );
}

#[test]
fn moa_validate_payload_reports_every_problem_the_normalizer_papers_over() {
    assert_eq!(
        validate_moa_payload(&yaml("5")),
        vec!["MoA config must be an object".to_owned()]
    );

    let problems = validate_moa_payload(&yaml(
        r#"
reference_models:
  - {provider: p}
  - {model: m}
  - {provider: moa, model: x}
aggregator: {provider: "", model: ""}
"#,
    ));
    assert_eq!(
        problems,
        vec![
            "preset 'default' reference 1: model is required (provider 'p' has no model selected)"
                .to_owned(),
            "preset 'default' reference 2: provider is required".to_owned(),
            "preset 'default' reference 3: the Mixture of Agents provider cannot be used inside a preset (recursive MoA)".to_owned(),
            "preset 'default': needs at least one complete reference model".to_owned(),
            "preset 'default' aggregator: provider and model are required".to_owned(),
        ]
    );

    assert_eq!(
        validate_moa_payload(&yaml("reference_models: []")),
        vec!["preset 'default': needs at least one complete reference model".to_owned()]
    );

    assert!(validate_moa_payload(&yaml(
        r#"
reference_models:
  - {provider: p, model: m, reasoning_effort: high}
aggregator: {provider: a, model: b}
"#,
    ))
    .is_empty());

    let named = validate_moa_payload(&yaml(
        r#"
presets:
  " review ":
    reference_models: [{provider: p, model: m}]
    aggregator: {provider: a, model: b}
"#,
    ));
    assert!(named.is_empty(), "{named:?}");
}

#[test]
fn moa_preset_resolution_reports_available_names() {
    let raw = yaml(
        r#"
presets:
  review:
    enabled: true
    reference_models: [{provider: p, model: m}]
    aggregator: {provider: a, model: b}
  fast: {}
"#,
    );
    let preset = resolve_moa_preset(&raw, Some(" review ")).expect("trimmed name");
    assert_eq!(preset.aggregator.model, "b");

    let error = resolve_moa_preset(&raw, Some("nope")).expect_err("missing preset");
    assert_eq!(
        error.to_string(),
        "MoA preset 'nope' was not found. Available presets: review, fast. Run `hermes moa list`."
    );

    let default = resolve_moa_preset(&raw, None).expect("default preset");
    assert_eq!(default.aggregator.model, "b");

    assert_eq!(
        exact_moa_preset_name(&raw, " review "),
        Some("review".to_owned())
    );
    assert_eq!(exact_moa_preset_name(&raw, "nope"), None);
    let disabled = yaml("presets: {review: {enabled: false}}");
    assert_eq!(exact_moa_preset_name(&disabled, "review"), None);
}

#[test]
fn moa_fanout_plan_honours_cadence_disabled_advisors_and_temperatures() {
    let raw = yaml(
        r#"
presets:
  default:
    reference_models:
      - {provider: a, model: m1}
      - {provider: b, model: m2, enabled: false}
    aggregator: {provider: agg, model: judge}
    reference_temperature: "0.2"
    aggregator_temperature: 0.7
    reference_timeout: 90
    degraded_reference_policy: silent
    fanout: every_n:2
"#,
    );
    let config = normalize_moa_config(&raw);
    let first = config
        .fanout_plan(None, 1)
        .expect("plan")
        .expect("on cadence");
    assert_eq!(first.preset, "default");
    assert_eq!(first.iteration, 1);
    assert_eq!(first.references.len(), 1);
    assert_eq!(first.references[0].model, "m1");
    assert_eq!(first.aggregator.model, "judge");
    assert_eq!(first.reference_temperature, Some(0.2));
    assert_eq!(first.aggregator_temperature, Some(0.7));
    assert_eq!(first.reference_timeout, Some(90.0));
    assert_eq!(
        first.degraded_reference_policy,
        DegradedReferencePolicy::Silent
    );
    assert!(config.fanout_plan(None, 2).expect("plan").is_none());
    assert!(config.fanout_plan(None, 3).expect("plan").is_some());

    let disabled = normalize_moa_config(&yaml("presets: {default: {enabled: false}}"));
    assert!(disabled.fanout_plan(None, 1).expect("plan").is_none());

    let all_disabled = normalize_moa_config(&yaml(
        "presets: {default: {reference_models: [{provider: p, model: m, enabled: false}]}}",
    ));
    assert!(all_disabled.fanout_plan(None, 1).expect("plan").is_none());

    let missing = config.fanout_plan(Some("ghost"), 1).expect_err("missing");
    assert!(missing
        .to_string()
        .contains("MoA preset 'ghost' was not found"));
}

#[test]
fn moa_config_integration_helpers_are_authoritative() {
    assert!(skip_deep_merge("moa", "presets"));
    assert!(!skip_deep_merge("moa", "default_preset"));
    assert!(!skip_deep_merge("agent", "presets"));

    assert!(is_preset_field_path(&[
        "moa", "presets", "review", "fanout"
    ]));
    assert!(is_preset_field_path(&[
        "moa",
        "presets",
        "review",
        "aggregator",
        "model",
    ]));
    assert!(!is_preset_field_path(&[
        "moa",
        "presets",
        "review",
        "aggregator",
        "temperature",
    ]));
    assert!(!is_preset_field_path(&[
        "moa", "presets", " review ", "enabled"
    ]));
    assert!(!is_preset_field_path(&["moa", "presets", "review"]));

    let mut merged = yaml("moa: {presets: {default: {}, schema_only: {}}, other: 1}");
    let raw = yaml("moa: {presets: {custom: {enabled: false}}}");
    apply_user_moa_presets(&mut merged, &raw);
    let presets = map_get(map_get(&merged, "moa"), "presets");
    let names: Vec<&str> = presets
        .as_mapping()
        .expect("presets")
        .keys()
        .map(|key| key.as_str().expect("preset name"))
        .collect();
    assert_eq!(names, vec!["custom"]);

    // An omitted user `presets` key changes nothing.
    let mut untouched = yaml("moa: {presets: {default: {}}}");
    apply_user_moa_presets(&mut untouched, &yaml("moa: {default_preset: default}"));
    assert!(map_get(map_get(&untouched, "moa"), "presets")
        .as_mapping()
        .expect("presets")
        .contains_key(YamlValue::String("default".to_owned())));
}

#[test]
fn moa_one_shot_marker_decodes_prompt_and_preset() {
    let payload = json!({
        "prompt": "summarise the diff",
        "config": {"enabled": false, "fanout": "every_n:2"}
    });
    let encoded = base64::engine::general_purpose::URL_SAFE.encode(payload.to_string());
    let (prompt, preset) = decode_moa_turn(&format!("{MOA_MARKER_PREFIX}{encoded}"));
    assert_eq!(prompt, "summarise the diff");
    let preset = preset.expect("decoded preset");
    assert!(!preset.enabled);
    assert_eq!(preset.fanout, Fanout::EveryN(2));

    let (text, preset) = decode_moa_turn("plain message");
    assert_eq!(text, "plain message");
    assert!(preset.is_none());

    let (text, preset) = decode_moa_turn(&format!("{MOA_MARKER_PREFIX}%%%not-base64"));
    assert_eq!(text, format!("{MOA_MARKER_PREFIX}%%%not-base64"));
    assert!(preset.is_none());
}

// ---------------------------------------------------------------------------
// Per-session model overrides
// ---------------------------------------------------------------------------

#[test]
fn session_pin_once_and_restore_round_trip() {
    let (_root, home) = temp_home("pins");
    let agent =
        Agent::open(home, custom_route("http://127.0.0.1:1", "fixture-model")).expect("open agent");
    let session = "session-pins";

    let pinned = ModelPin::new(route("openrouter", "alpha"))
        .with_alias("fast")
        .with_reasoning(ReasoningConfig::Effort("high".to_owned()))
        .with_service_tier("priority");
    agent
        .pin_session(session, pinned.clone())
        .expect("pin session");

    let effective = agent.effective_turn(session);
    assert_eq!(effective.source, PinSource::Session);
    assert_eq!(effective.route.provider, "openrouter");
    assert_eq!(effective.route.model, "alpha");
    assert_eq!(effective.alias.as_deref(), Some("fast"));
    assert_eq!(
        effective.reasoning,
        Some(ReasoningConfig::Effort("high".to_owned()))
    );
    assert_eq!(effective.service_tier.as_deref(), Some("priority"));

    agent
        .pin_once(session, ModelPin::new(route("custom", "beta")))
        .expect("pin once");
    assert_eq!(agent.effective_turn(session).source, PinSource::Once);
    let turn = agent.begin_turn(session);
    assert_eq!(turn.source, PinSource::Once);
    assert_eq!(turn.route.model, "beta");
    // Consumed: the session pin is back without being touched.
    assert_eq!(agent.effective_turn(session).source, PinSource::Session);
    assert_eq!(agent.effective_turn(session).route.model, "alpha");

    // A second --once before the turn restores to the route before the first one.
    agent
        .pin_once(session, ModelPin::new(route("custom", "gamma")))
        .expect("first once");
    agent
        .pin_once(session, ModelPin::new(route("custom", "delta")))
        .expect("second once");
    assert_eq!(agent.begin_turn(session).route.model, "delta");
    assert_eq!(agent.effective_turn(session).route.model, "alpha");

    let restored = agent.restore_session(session).expect("restore pin");
    assert_eq!(restored.route.model, "alpha");
    assert_eq!(agent.effective_turn(session).source, PinSource::Launch);
    assert_eq!(agent.effective_turn(session).route.model, "fixture-model");
    assert!(agent.restore_session(session).is_none());
}

#[test]
fn session_pins_validate_and_normalize_their_inputs() {
    let (_root, home) = temp_home("pin-validation");
    let agent = Agent::open(home, route("custom", "fixture-model")).expect("open agent");

    assert!(agent
        .pin_session("   ", ModelPin::new(route("p", "m")))
        .is_err());
    assert!(agent
        .pin_session("s", ModelPin::new(route(" ", "m")))
        .is_err());
    assert!(agent
        .pin_session("s", ModelPin::new(route("p", "")))
        .is_err());
    assert!(agent.pin_once("s", ModelPin::new(route("", "m"))).is_err());

    let pin = ModelPin::new(ProviderRoute {
        provider: "  openrouter  ".to_owned(),
        model: "  alpha  ".to_owned(),
        base_url: Some(" https://example.test/ ".to_owned()),
    })
    .with_alias("  ");
    agent.pin_session("s", pin).expect("normalized pin");
    let effective = agent.effective_turn("s");
    assert_eq!(effective.route.provider, "openrouter");
    assert_eq!(effective.route.model, "alpha");
    assert_eq!(
        effective.route.base_url.as_deref(),
        Some("https://example.test")
    );
    assert_eq!(effective.alias, None);
}

#[test]
fn reasoning_config_parses_levels_disables_and_bespoke_tiers() {
    assert_eq!(REASONING_EFFORTS.len(), 8);
    assert_eq!(
        ReasoningConfig::parse(&json!("PERSISTENT")),
        Some(ReasoningConfig::Effort("persistent".to_owned()))
    );
    assert_eq!(
        ReasoningConfig::parse(&json!("HIGH")),
        Some(ReasoningConfig::Effort("high".to_owned()))
    );
    assert_eq!(
        ReasoningConfig::parse(&json!("none")),
        Some(ReasoningConfig::Disabled)
    );
    assert_eq!(
        ReasoningConfig::parse(&json!("disabled")),
        Some(ReasoningConfig::Disabled)
    );
    assert_eq!(
        ReasoningConfig::parse(&json!(false)),
        Some(ReasoningConfig::Disabled)
    );
    assert_eq!(ReasoningConfig::parse(&json!(true)), None);
    assert_eq!(ReasoningConfig::parse(&json!(null)), None);
    assert_eq!(ReasoningConfig::parse(&json!("hgih")), None);
    assert_eq!(
        ReasoningConfig::parse(&json!({"enabled": false, "effort": "high"})),
        Some(ReasoningConfig::Disabled)
    );
    assert_eq!(
        ReasoningConfig::parse(&json!({"enabled": true, "effort": "fast"})),
        Some(ReasoningConfig::Effort("fast".to_owned()))
    );
    assert_eq!(ReasoningConfig::parse(&json!({})), None);
    assert_eq!(ReasoningConfig::Disabled.effort(), None);
    assert!(!ReasoningConfig::Disabled.is_enabled());
    assert!(ReasoningConfig::Effort("low".to_owned()).is_enabled());
}

#[test]
fn pinned_route_and_model_reach_both_chat_paths() {
    let server = fixture_server(vec![final_body("text path"), final_body("tool path")]);
    let (_root, home) = temp_home("pinned-turn");
    let session = {
        let store = SessionStore::open(&home).expect("session store");
        store
            .create_session(&home.name, "fixture-model", Some("pinned turn"))
            .expect("create session")
    };
    // The launch route is deliberately unreachable: only a turn that reads the pin succeeds.
    let agent =
        Agent::open(home, custom_route("http://127.0.0.1:1", "launch-model")).expect("open agent");
    agent
        .pin_session(
            &session,
            ModelPin::new(custom_route(&server.base_url, "pinned-model")),
        )
        .expect("pin session");

    let (_, content) = agent
        .chat("hello over text", Some(&session), None)
        .expect("text turn");
    assert_eq!(content, "text path");
    let (_, content) = agent
        .chat_with_tools("hello with tools", Some(&session), None)
        .expect("tool turn");
    assert_eq!(content, "tool path");

    let bodies = server.finish();
    assert_eq!(bodies.len(), 2);
    for body in bodies {
        assert_eq!(body["model"], "pinned-model");
    }
}

// ---------------------------------------------------------------------------
// Error copy and persisted-error sanitising
// ---------------------------------------------------------------------------

#[test]
fn chat_error_copy_uses_the_catalog_templates() {
    assert_eq!(FailureReason::Auth.key(), "auth");
    assert_eq!(FailureReason::AuthPermanent.key(), "auth");
    assert_eq!(FailureReason::Billing.key(), "billing");
    assert_eq!(FailureReason::ModelNotFound.key(), "model_not_found");
    assert_eq!(FailureReason::RateLimit.key(), "rate_limit");
    assert_eq!(FailureReason::UpstreamRateLimit.key(), "rate_limit");
    assert_eq!(FailureReason::UpstreamBlocked.key(), "upstream_blocked");
    assert_eq!(FailureReason::Overloaded.key(), "overloaded");
    assert_eq!(FailureReason::ServerError.key(), "server_error");
    assert_eq!(FailureReason::Timeout.key(), "timeout");
    assert_eq!(FailureReason::Unknown.key(), "unknown");
    assert_eq!(reason_key("auth_permanent"), "auth");
    assert_eq!(reason_key("not-a-reason"), "unknown");

    assert_eq!(
        chat_error_response("HTTP 401: invalid key", "", "", Some("auth")),
        "Your the provider key was rejected. Run `hermes model` to re-enter it.\nDetails: HTTP 401: invalid key"
    );
    assert_eq!(
        chat_error_response("404", "openrouter", "ghost", Some("model_not_found")),
        "'ghost' isn't available on openrouter. Run /model to pick a valid model.\nDetails: 404"
    );
    assert_eq!(
        chat_error_response("boom", "openai", "gpt-x", None),
        "The model request failed. Run /model to switch or `hermes doctor` to check the setup.\nDetails: boom"
    );
    assert_eq!(
        chat_error_response("HTTP 503", "openai", "gpt-x", Some("overloaded")),
        "openai is overloaded right now. Send /retry in a moment, or /model to switch.\nDetails: HTTP 503"
    );
}

#[test]
fn chat_error_copy_keeps_site_copy_verbatim_and_bounds_details() {
    let site = "This conversation has grown too long for the model to read.";
    assert!(SITE_FAILURE_CODES.contains(&"context_overflow"));
    assert_eq!(
        chat_error_response(site, "", "", Some("context_overflow")),
        site
    );

    let long = "x".repeat(400);
    let response = chat_error_response(&long, "", "", Some("timeout"));
    let details = response.rsplit_once("Details: ").expect("details line").1;
    assert_eq!(details.chars().count(), 300);
    assert!(details.ends_with('…'));
    assert_eq!(
        details.chars().take(299).collect::<String>(),
        "x".repeat(299)
    );
}

#[test]
fn refusal_text_names_the_gateway_field_and_launch_credentials_case() {
    assert_eq!(refusal_text("invalid_params", None, None), "invalid_params");
    assert_eq!(
        refusal_text("invalid_params", Some("toolsets"), Some("unknown toolset")),
        "invalid_params (toolsets: unknown toolset)"
    );
    assert_eq!(
        refusal_text("invalid_params", Some("toolsets"), None),
        "invalid_params (toolsets)"
    );
    assert_eq!(
        refusal_text("invalid_params", None, Some("nope")),
        "invalid_params (unnamed field: nope)"
    );

    let launch = refusal_text(
        "launch_credentials_unavailable",
        Some("api_key"),
        Some("missing"),
    );
    assert!(launch.contains("can't use the API key it was started with"));
    assert!(launch.contains("(api_key: missing)"));
    assert!(launch.ends_with("Details: launch_credentials_unavailable (api_key: missing)"));

    let launch_without_detail =
        refusal_text("launch_credentials_unavailable", Some("api_key"), Some(""));
    assert!(launch_without_detail.contains("(api_key: unavailable)"));
}

#[test]
fn agent_init_failure_copy_matches_the_template() {
    assert_eq!(
        agent_init_failure_message("no api key", None),
        "Hermes couldn't start the model connection: no api key. Your message was not sent. Run `hermes doctor` to check the setup, or /model to pick a different provider."
    );
    let long = "y".repeat(300);
    let message = agent_init_failure_message(&long, Some(120));
    assert!(message.contains(&format!("{}…", "y".repeat(119))));
}

#[test]
fn persisted_error_sanitizer_scrubs_and_bounds() {
    assert_eq!(sanitize_persisted_error(None), None);
    assert_eq!(sanitize_persisted_error(Some("")), Some(String::new()));

    let token =
        sanitize_persisted_error(Some("request failed with sk-abcdefghijkl")).expect("text");
    assert!(!token.contains("sk-abcdefghijkl"), "{token}");
    assert!(token.contains("[REDACTED]"));

    let url = sanitize_persisted_error(Some(
        "GET https://user:pass@example.com/x?api_key=abc123&ok=1 failed",
    ))
    .expect("text");
    assert!(!url.contains("user:pass"), "{url}");
    assert!(!url.contains("abc123"), "{url}");
    assert!(url.contains("https://***:***@example.com/x"), "{url}");
    assert!(url.contains("ok=1"), "{url}");

    let bearer =
        sanitize_persisted_error(Some("Authorization: Bearer abcdef123456")).expect("text");
    assert!(!bearer.contains("abcdef123456"), "{bearer}");

    let assigned =
        sanitize_persisted_error(Some(r#"{"api_key": "opaque-secret-value"}"#)).expect("text");
    assert!(!assigned.contains("opaque-secret-value"), "{assigned}");

    let key = sanitize_persisted_error(Some(
        "line\n-----BEGIN RSA PRIVATE KEY-----\nMIIEsecret\n-----END RSA PRIVATE KEY-----\ntail",
    ))
    .expect("text");
    assert!(!key.contains("MIIEsecret"), "{key}");
    assert!(key.contains("[REDACTED]"));
    assert!(key.contains("tail"));

    let bounded = sanitize_persisted_error(Some(&"a".repeat(3_000))).expect("text");
    assert_eq!(bounded.chars().count(), MAX_PERSISTED_ERROR_CHARS);
    let emoji = sanitize_persisted_error(Some(&"🔥".repeat(2_500))).expect("text");
    assert_eq!(emoji.chars().count(), MAX_PERSISTED_ERROR_CHARS);
}

#[test]
fn cron_retained_stamps_are_scrubbed_in_place() {
    let mut job = json!({
        "id": "job-1",
        "last_failure": {"detail": "token sk-abcdefghijkl rejected"},
        "last_fire_error": {"detail": "plain timeout"},
    });
    scrub_retained_stamps(&mut job);
    assert_eq!(
        job["last_failure"]["detail"],
        JsonValue::String("token [REDACTED] rejected".to_owned())
    );
    assert_eq!(
        job["last_fire_error"]["detail"],
        JsonValue::String("plain timeout".to_owned())
    );

    let mut untouched = json!({"id": "job-2"});
    scrub_retained_stamps(&mut untouched);
    assert_eq!(untouched, json!({"id": "job-2"}));
}
