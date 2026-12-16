//! Remaining v1.0.4 delta for session rules, approval and goals
//! (`session_rules/automation.py` `DEFAULT_MAX_TURNS = 250`, the goal budget-pause/continue round).

use hermes_agent_rs::goal::{
    GoalJudge, GoalState, GoalStatus, JudgeRequest, JudgeVerdict, Verdict, BUDGET_PAUSE_PREFIX,
    DEFAULT_MAX_TURNS,
};
use hermes_agent_rs::session_rules::DEFAULT_MAX_TURNS as SESSION_DEFAULT_MAX_TURNS;

struct ContinueJudge;

impl GoalJudge for ContinueJudge {
    fn judge(&self, _request: &JudgeRequest<'_>) -> JudgeVerdict {
        JudgeVerdict::new(Verdict::Continue, "still working")
    }
}

#[test]
fn automation_default_max_turns_is_250_in_goal_state() {
    assert_eq!(SESSION_DEFAULT_MAX_TURNS, 250);
    assert_eq!(DEFAULT_MAX_TURNS, SESSION_DEFAULT_MAX_TURNS);
    let goal = GoalState::new("ship it", None).expect("goal");
    assert_eq!(goal.max_turns, 250);
    let zero = GoalState::new("ship it", Some(0)).expect("goal");
    assert_eq!(zero.max_turns, 250);
}

#[test]
fn budget_pause_names_the_goal_continue_command() {
    let mut goal = GoalState::new("ship it", None).expect("goal");
    goal.turns_used = 249;
    let decision = goal.after_turn(&ContinueJudge, "mostly done");
    assert_eq!(decision.status, GoalStatus::Paused);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some("turn budget exhausted (250/250)")
    );
    assert_eq!(
        decision.message,
        "⏸ Goal paused — 250/250 turns used. Use /goal continue for 250 more turns (or /goal continue <N>), or /goal clear to stop."
    );
    assert!(goal
        .paused_reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with(BUDGET_PAUSE_PREFIX)));
    assert_eq!(goal.round, 0);
}

#[test]
fn continue_starts_a_fresh_round_and_accepts_a_new_budget() {
    let mut goal = GoalState::new("ship it", None).expect("goal");
    goal.turns_used = 249;
    let _paused = goal.after_turn(&ContinueJudge, "almost");

    // Resuming without a budget reset keeps the spent turns and the current round.
    assert!(goal.resume(false));
    assert_eq!(goal.turns_used, 250);
    assert_eq!(goal.max_turns, 250);
    assert_eq!(goal.round, 0);

    // Continue without N keeps the goal's own budget and starts a fresh round.
    assert!(goal.resume_with_max_turns(true, None));
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(goal.turns_used, 0);
    assert_eq!(goal.max_turns, 250);
    assert_eq!(goal.round, 1);

    // Continue N replaces the budget; 0 / None keep it.
    assert!(goal.resume_with_max_turns(true, Some(30)));
    assert_eq!(goal.max_turns, 30);
    assert_eq!(goal.round, 2);
    assert!(goal.resume_with_max_turns(true, Some(0)));
    assert_eq!(goal.max_turns, 30);
    assert_eq!(goal.round, 3);

    goal.clear();
    assert!(!goal.resume_with_max_turns(true, Some(5)));
    assert_eq!(goal.round, 3);
}

#[test]
fn continued_round_pauses_again_at_the_new_budget() {
    let mut goal = GoalState::new("ship", Some(1)).expect("goal");
    let first = goal.after_turn(&ContinueJudge, "step");
    assert_eq!(first.status, GoalStatus::Paused);
    assert!(goal.resume_with_max_turns(true, Some(2)));
    assert_eq!(goal.round, 1);
    assert!(goal.after_turn(&ContinueJudge, "step").should_continue);
    let second = goal.after_turn(&ContinueJudge, "step");
    assert_eq!(second.status, GoalStatus::Paused);
    assert_eq!(
        goal.paused_reason.as_deref(),
        Some("turn budget exhausted (2/2)")
    );
    assert!(second
        .message
        .contains("Use /goal continue for 2 more turns"));
}
