//! v1.0.7 goal-loop and reasoning-effort deltas: subagent hold, timed judge wait barrier,
//! kick prompt, judge prompt shape and the route-gated `persistent` effort.

use hermes_agent_rs::agent::{
    filter_persistent, is_gpt63_astra_model, is_official_codex_base_url, is_persistent,
    model_supports_persistent_reasoning, persistent_available, persistent_rejection,
    route_supports_persistent_reasoning, ReasoningConfig, PERSISTENT_REASONING,
    PERSISTENT_REASONING_UNAVAILABLE, REASONING_EFFORTS,
};
use hermes_agent_rs::goal::{
    goal_kick_prompt, GoalJudge, GoalState, GoalStatus, JudgeRequest, JudgeVerdict, Verdict,
    WaitDirective, GOAL_ALREADY_SEEN_KICK, JUDGE_SYSTEM_PROMPT, JUDGE_USER_PROMPT_TEMPLATE,
    MAX_BLOCKER_CHECKS,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct ScriptedJudge {
    replies: Mutex<VecDeque<JudgeVerdict>>,
    calls: AtomicUsize,
}

impl ScriptedJudge {
    fn new(replies: impl IntoIterator<Item = JudgeVerdict>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl GoalJudge for ScriptedJudge {
    fn judge(&self, _request: &JudgeRequest<'_>) -> JudgeVerdict {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.replies
            .lock()
            .expect("judge lock")
            .pop_front()
            .unwrap_or_else(|| JudgeVerdict::new(Verdict::Continue, "keep going"))
    }
}

#[test]
fn persistent_effort_is_global_but_route_gated() {
    assert_eq!(REASONING_EFFORTS.len(), 8);
    assert!(REASONING_EFFORTS.contains(&PERSISTENT_REASONING));
    assert_eq!(
        ReasoningConfig::parse(&json!(" Persistent ")),
        Some(ReasoningConfig::Effort("persistent".to_owned()))
    );

    assert!(is_gpt63_astra_model("gpt-6.3-astra"));
    assert!(is_gpt63_astra_model("openai/gpt-6.3-astra-900k"));
    assert!(is_gpt63_astra_model(" GPT-6.3-ASTRA "));
    assert!(model_supports_persistent_reasoning("gpt-6.3-astra"));
    assert!(!is_gpt63_astra_model("gpt-6.2-astra"));
    assert!(!is_gpt63_astra_model("gpt-6.3-astra-mini"));
    assert!(!is_gpt63_astra_model(""));

    assert!(is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex"
    ));
    assert!(is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex/v1/"
    ));
    assert!(is_official_codex_base_url(
        "https://chatgpt.com:443/backend-api/codex"
    ));
    assert!(!is_official_codex_base_url(
        "http://chatgpt.com/backend-api/codex"
    ));
    assert!(!is_official_codex_base_url(
        "https://chatgpt.com:8443/backend-api/codex"
    ));
    assert!(!is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex-other"
    ));
    assert!(!is_official_codex_base_url(
        "https://proxy.example.test/backend-api/codex"
    ));

    let model = "gpt-6.3-astra";
    assert!(route_supports_persistent_reasoning(
        "openai-codex",
        model,
        None,
        None
    ));
    assert!(!route_supports_persistent_reasoning(
        "openai-codex",
        model,
        None,
        Some("https://proxy.example.test/v1")
    ));
    assert!(route_supports_persistent_reasoning(
        "openai",
        model,
        Some("codex_responses"),
        None
    ));
    assert!(route_supports_persistent_reasoning(
        "openai-api",
        model,
        None,
        Some("https://us.api.openai.com/v1")
    ));
    assert!(!route_supports_persistent_reasoning(
        "openai",
        model,
        None,
        Some("https://openrouter.ai/api/v1")
    ));
    assert!(route_supports_persistent_reasoning(
        "custom",
        model,
        Some("codex_app_server"),
        Some("https://chatgpt.com/backend-api/codex")
    ));
    assert!(!route_supports_persistent_reasoning(
        "custom", model, None, None
    ));
    assert!(!route_supports_persistent_reasoning(
        "custom",
        model,
        Some("chat_completions"),
        Some("https://chatgpt.com/backend-api/codex")
    ));
    assert!(!route_supports_persistent_reasoning(
        "openrouter",
        model,
        None,
        Some("https://chatgpt.com/backend-api/codex")
    ));
    assert!(!route_supports_persistent_reasoning(
        "openai",
        "gpt-6.2-astra",
        None,
        None
    ));

    // A capable route keeps the word; every other route never sees it.
    let levels = ["minimal", "high", PERSISTENT_REASONING];
    assert_eq!(
        filter_persistent(levels, "openai-codex", model, None, None),
        levels
    );
    assert_eq!(
        filter_persistent(levels, "openrouter", model, None, None),
        vec!["minimal", "high"]
    );
    assert_eq!(
        filter_persistent(levels, "openai", "gpt-6.2-astra", None, None),
        vec!["minimal", "high"]
    );
    assert!(persistent_available(
        "openai-codex",
        model,
        None,
        Some("auto")
    ));
    assert!(!persistent_available(
        "openai-codex",
        model,
        None,
        Some("chat_completions")
    ));
    assert!(is_persistent(" PERSISTENT "));
    assert!(!is_persistent("high"));

    assert_eq!(
        persistent_rejection("persistent", "openai-codex", model, None, None),
        None
    );
    assert_eq!(
        persistent_rejection("high", "openrouter", model, None, None),
        None
    );
    let refusal = persistent_rejection("persistent", "openrouter", "gpt-6.2-astra", None, None)
        .expect("refusal on an incapable route");
    assert_eq!(
        refusal,
        PERSISTENT_REASONING_UNAVAILABLE.replace("{model}", "gpt-6.2-astra")
    );
    assert!(refusal.contains("GPT-6.3 Astra"));
    assert_eq!(
        persistent_rejection("persistent", "openrouter", "  ", None, None),
        Some(PERSISTENT_REASONING_UNAVAILABLE.replace("{model}", "unknown"))
    );
}

#[test]
fn judge_wait_parses_only_timed_backoff_and_prompt_has_no_background_block() {
    let timed =
        JudgeVerdict::parse(r#"{"verdict":"wait","wait_for_seconds":600,"reason":"rate limit"}"#);
    assert_eq!(timed.verdict, Verdict::Wait);
    assert_eq!(timed.wait, Some(WaitDirective::Seconds(600)));
    assert_eq!(timed.reason, "rate limit");

    for raw in [
        r#"{"verdict":"wait","wait_on_session":"sess-1","reason":"CI"}"#,
        r#"{"verdict":"wait","wait_on_pid":4242,"reason":"build"}"#,
        r#"{"verdict":"wait","seconds":"soon","reason":"?"}"#,
        r#"{"verdict":"wait","wait_for_seconds":0,"reason":"?"}"#,
    ] {
        let verdict = JudgeVerdict::parse(raw);
        assert_eq!(verdict.verdict, Verdict::Continue, "{raw}");
        assert_eq!(verdict.wait, None, "{raw}");
        assert!(verdict
            .reason
            .ends_with("(wait verdict had no target — continuing)"));
    }

    assert!(!JUDGE_SYSTEM_PROMPT.contains("background processes"));
    assert!(!JUDGE_SYSTEM_PROMPT.contains("wait_on_session"));
    assert!(!JUDGE_SYSTEM_PROMPT.contains("wait_on_pid"));
    assert!(JUDGE_SYSTEM_PROMPT.contains("wait_for_seconds"));

    let request = JudgeRequest::new("ship it", "almost there");
    let prompt = request.prompt("2026-12-19T00:00:00Z");
    assert_eq!(
        prompt,
        JUDGE_USER_PROMPT_TEMPLATE
            .replace("{goal}", "ship it")
            .replace("{response}", "almost there")
            .replace("{current_time}", "2026-12-19T00:00:00Z")
    );
    assert!(!prompt.contains("Background"));
    assert!(!prompt.contains("{background_block}"));
}

#[test]
fn goal_kick_prompt_uses_pointer_only_for_a_full_repaste() {
    let long_goal = "port the goal loop ".repeat(30);
    assert!(long_goal.chars().count() >= 400);

    // Same text with different whitespace is still a full re-paste.
    let repaste = format!(
        "  {}",
        long_goal
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\n\t")
    );
    assert_eq!(
        goal_kick_prompt(&long_goal, &repaste),
        GOAL_ALREADY_SEEN_KICK
    );

    // Last message carrying substantial extra text is not the goal alone.
    let with_context = format!(
        "{long_goal} plus an unrelated appendix that makes the last message clearly longer than \
         the goal itself and so should keep the full goal text. {}",
        "extra background detail ".repeat(10)
    );
    assert_eq!(goal_kick_prompt(&long_goal, &with_context), long_goal);

    // Short goals are always re-sent verbatim.
    assert_eq!(goal_kick_prompt("ship it", "ship it"), "ship it");
    assert_eq!(goal_kick_prompt(&long_goal, "unrelated"), long_goal);
}

#[test]
fn goal_needs_user_rechecks_replies_and_resumes_only_when_cleared() {
    let judge = ScriptedJudge::new([
        JudgeVerdict::new(Verdict::NeedsUser, "sign in over VNC first"),
        JudgeVerdict::new(Verdict::Continue, "the user has not signed in yet"),
        JudgeVerdict::new(Verdict::Done, "the user says they signed in"),
    ]);
    let mut goal = GoalState::new("drive the chat apps over VNC", Some(5)).expect("goal");

    let paused = goal.after_turn(&judge, "I need you to sign in first.");
    assert_eq!(paused.status, GoalStatus::Paused);
    assert_eq!(paused.verdict, Some(Verdict::NeedsUser));
    assert!(goal.awaiting_user());
    assert!(goal.judges_after_turn());
    assert_eq!(goal.turns_used, 1);

    let miss = goal.after_turn(&judge, "Okay, waiting for you.");
    assert_eq!(miss.status, GoalStatus::Paused);
    assert!(!miss.should_continue);
    assert!(miss.message.is_empty());
    assert_eq!(miss.verdict, Some(Verdict::NeedsUser));
    assert_eq!(miss.reason, "the user has not signed in yet");
    assert_eq!(goal.turns_used, 1);
    assert_eq!(goal.blocker_checks, 1);
    assert_eq!(judge.calls(), 2);

    let cleared = goal.after_turn(&judge, "Thanks, I'll continue now that you're signed in.");
    assert!(cleared.should_continue);
    assert_eq!(cleared.status, GoalStatus::Active);
    assert_eq!(cleared.verdict, Some(Verdict::Cleared));
    assert_eq!(cleared.message, "▶ Blocker cleared, resuming the goal.");
    assert!(cleared
        .continuation_prompt
        .as_deref()
        .is_some_and(|prompt| prompt.contains("drive the chat apps over VNC")));
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(goal.turns_used, 1);
    assert_eq!(goal.blocker_checks, 0);
    assert!(!goal.awaiting_user());
    assert_eq!(judge.calls(), 3);
}

#[test]
fn goal_needs_user_recheck_is_bounded_and_blocked_pauses_never_rejudge() {
    let judge = ScriptedJudge::new([
        JudgeVerdict::new(Verdict::NeedsUser, "sign in first"),
        JudgeVerdict::unavailable("judge unreachable"),
        JudgeVerdict::new(Verdict::Continue, "still not"),
        JudgeVerdict::new(Verdict::Continue, "still waiting"),
    ]);
    let mut goal = GoalState::new("publish", Some(5)).expect("goal");
    goal.after_turn(&judge, "needs sign in");

    for expected in 1..MAX_BLOCKER_CHECKS {
        let miss = goal.after_turn(&judge, "reply");
        assert_eq!(miss.status, GoalStatus::Paused);
        assert!(!miss.should_continue);
        assert_eq!(miss.verdict, Some(Verdict::NeedsUser));
        assert!(miss.message.is_empty());
        assert_eq!(goal.blocker_checks, expected);
        assert!(goal.awaiting_user());
        assert!(goal.judges_after_turn());
    }

    let held_miss = goal.after_turn(&judge, "one more reply");
    assert_eq!(held_miss.status, GoalStatus::Paused);
    assert!(!held_miss.should_continue);
    assert_eq!(held_miss.verdict, Some(Verdict::NeedsUser));
    assert_eq!(goal.blocker_checks, MAX_BLOCKER_CHECKS);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some("still blocked after 3 checks: sign in first")
    );
    assert_eq!(
        held_miss.message,
        "⏸ Still waiting on you after 3 checks — the goal holds until /goal resume."
    );
    assert_eq!(goal.last_verdict, Some(Verdict::NeedsUser));
    assert!(!goal.awaiting_user());
    assert!(!goal.judges_after_turn());

    let calls = judge.calls();
    let inactive = goal.after_turn(&judge, "another reply");
    assert_eq!(inactive.verdict, None);
    assert_eq!(inactive.status, GoalStatus::Paused);
    assert_eq!(judge.calls(), calls);

    let blocked_judge = ScriptedJudge::new([JudgeVerdict::new(Verdict::Blocked, "no route")]);
    let mut blocked = GoalState::new("reach the host", Some(5)).expect("goal");
    blocked.after_turn(&blocked_judge, "the host has no route");
    assert!(!blocked.awaiting_user());
    assert!(!blocked.judges_after_turn());
    let still_paused = blocked.after_turn(&blocked_judge, "try again");
    assert_eq!(still_paused.verdict, None);
    assert_eq!(still_paused.status, GoalStatus::Paused);
    assert_eq!(blocked_judge.calls(), 1);
}

#[test]
fn goal_created_mid_turn_does_not_judge_that_turn() {
    let mut goal = GoalState::new_at("ship the port", Some(4), 2_000.0).expect("goal");
    assert_eq!(goal.created_at, 2_000.0);

    // A turn that arrived before the goal was set is not judged by it; a turn at/after
    // creation (or one without an arrival stamp) is.
    assert!(goal.judges_after_turn());
    assert!(!goal.judges_turn_at(Some(1_999.9)));
    assert!(goal.judges_turn_at(Some(2_000.0)));
    assert!(goal.judges_turn_at(Some(2_001.0)));
    assert!(goal.judges_turn_at(None));

    // A paused needs_user goal re-checks replies, but still ignores a pre-creation turn.
    let judge = ScriptedJudge::new([JudgeVerdict::new(Verdict::NeedsUser, "sign in first")]);
    goal.after_turn_at(&judge, "I need you to sign in", 2_010.0, 0);
    assert!(goal.awaiting_user());
    assert!(!goal.judges_turn_at(Some(1_999.0)));
    assert!(goal.judges_turn_at(Some(2_000.0)));

    // A done goal is inactive regardless of the arrival stamp.
    let done = ScriptedJudge::new([JudgeVerdict::new(Verdict::Done, "done")]);
    goal.resume(true);
    goal.after_turn_at(&done, "finished", 2_020.0, 0);
    assert_eq!(goal.status, GoalStatus::Done);
    assert!(!goal.judges_turn_at(Some(2_030.0)));
    assert_eq!(judge.calls(), 1);
    assert_eq!(done.calls(), 1);
}

#[test]
fn goal_holds_for_subagents_without_judging_and_resumes_when_they_finish() {
    let judge = ScriptedJudge::new([JudgeVerdict::new(Verdict::Continue, "keep going")]);
    let mut goal = GoalState::new("finish the port", Some(4)).expect("goal");

    let hold = goal.after_turn_with_delegations(&judge, "waiting on children", 2);
    assert_eq!(hold.status, GoalStatus::Active);
    assert!(!hold.should_continue);
    assert_eq!(hold.verdict, Some(Verdict::Subagents));
    assert_eq!(hold.reason, "2 subagent batch(es) still running");
    assert_eq!(
        hold.message,
        "⏳ Goal holding — 2 subagent batch(es) still running; it resumes when their results arrive."
    );
    assert!(hold.continuation_prompt.is_none());
    assert_eq!(goal.turns_used, 0);
    assert_eq!(judge.calls(), 0);
    assert!(goal.is_active());

    let resumed = goal.after_turn_with_delegations(&judge, "children delivered", 0);
    assert_eq!(resumed.verdict, Some(Verdict::Continue));
    assert!(resumed.should_continue);
    assert!(resumed
        .continuation_prompt
        .as_deref()
        .is_some_and(|prompt| prompt.contains("finish the port")));
    assert_eq!(goal.turns_used, 1);
    assert_eq!(judge.calls(), 1);
}

#[test]
fn goal_wait_barrier_parks_until_deadline_and_lifts_for_fewer_delegations() {
    let judge = ScriptedJudge::new([
        JudgeVerdict::new(Verdict::Wait, "rate limited").with_wait(WaitDirective::Seconds(600)),
        JudgeVerdict::new(Verdict::Continue, "back to work"),
    ]);
    let mut goal = GoalState::new("finish the port", Some(5)).expect("goal");

    let parked = goal.after_turn_at(&judge, "429 rate limited", 1_000.0, 0);
    assert_eq!(parked.verdict, Some(Verdict::Wait));
    assert!(!parked.should_continue);
    assert!(parked.continuation_prompt.is_none());
    assert_eq!(
        parked.message,
        "⏳ Goal parked (judge) — waiting on 600s: rate limited"
    );
    assert_eq!(goal.turns_used, 1);
    assert_eq!(goal.waiting_until, 1_600.0);
    assert_eq!(goal.waiting_on_delegations, 0);
    assert_eq!(goal.waiting_reason.as_deref(), Some("rate limited"));

    // Before the deadline: no judge call, no counted turn, no continuation.
    let waiting = goal.after_turn_at(&judge, "still rate limited", 1_300.0, 0);
    assert_eq!(waiting.verdict, Some(Verdict::Waiting));
    assert!(!waiting.should_continue);
    assert!(waiting.continuation_prompt.is_none());
    assert_eq!(waiting.reason, "rate limited");
    assert_eq!(
        waiting.message,
        "⏳ Goal parked — waiting on 300s remaining: rate limited"
    );
    assert_eq!(goal.turns_used, 1);
    assert_eq!(judge.calls(), 1);
    assert_eq!(goal.waiting_until, 1_600.0);

    // At/after the deadline the barrier clears and the judge runs again.
    let resumed = goal.after_turn_at(&judge, "recovered", 1_600.0, 0);
    assert_eq!(resumed.verdict, Some(Verdict::Continue));
    assert!(resumed.should_continue);
    assert_eq!(goal.waiting_until, 0.0);
    assert_eq!(goal.waiting_reason, None);
    assert_eq!(goal.turns_used, 2);
    assert_eq!(judge.calls(), 2);

    // A barrier set for N delegation batches lifts as soon as fewer remain.
    let mut barrier = GoalState::new("delegated goal", Some(5)).expect("goal");
    barrier.waiting_until = 5_000.0;
    barrier.waiting_on_delegations = 2;
    barrier.waiting_reason = Some("children running".to_owned());
    assert!(barrier.is_waiting_at(100.0, 2));
    assert_eq!(barrier.waiting_until, 5_000.0);
    assert!(!barrier.is_waiting_at(100.0, 1));
    assert_eq!(barrier.waiting_until, 0.0);
    assert_eq!(barrier.waiting_on_delegations, 0);
    assert_eq!(barrier.waiting_reason, None);

    // Explicit barrier API validates the goal state and the duration.
    let mut fresh = GoalState::new("explicit wait", Some(5)).expect("goal");
    assert!(fresh.wait_for_seconds(0, "zero", 0).is_err());
    assert!(!fresh.is_waiting());
    fresh
        .wait_for_seconds(60, "backing off", 1)
        .expect("barrier");
    assert!(fresh.waiting_until > 0.0);
    assert!(fresh.is_waiting_at(0.0, 1));
    assert!(fresh.stop_waiting());
    assert!(!fresh.stop_waiting());
    let mut paused = GoalState::new("paused goal", Some(5)).expect("goal");
    paused.clear();
    assert!(paused.wait_for_seconds(60, "nope", 0).is_err());
}
