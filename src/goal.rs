//! Persistent session goals — the judge seam, the turn budget and the block-on-exhaustion boundary.
//!
//! Oracle: `hermes_cli/goals/manager.py` (`GoalState`, `judge_goal`, `_parse_judge_response`,
//! `evaluate_after_turn`, `next_continuation_prompt`). The port keeps the same contract:
//!
//! - the judge is an injected [`GoalJudge`]; a judge that cannot run reports
//!   [`JudgeVerdict::unavailable`], which is fail-closed: it never returns `done`, so an
//!   unreachable judge cannot wave a goal through. The loop keeps consuming the turn budget and
//!   then pauses at exhaustion instead of declaring completion;
//! - every judged turn counts against `max_turns` — real user prompts and continuation turns
//!   alike — and the turn that spends the last one yields a paused decision with the recorded
//!   reason `turn budget exhausted (<used>/<max>)`;
//! - `blocked` / `needs_user` pause the goal with the judge's reason instead of burning turns;
//! - a `needs_user` pause re-checks its blocker on each following reply: only a judge `done`
//!   clears it and resumes with the budget kept, and after [`MAX_BLOCKER_CHECKS`] misses the
//!   goal becomes a plain hold instead of calling the judge again. A `blocked` pause is never
//!   re-judged;
//! - repeated judge *parse* and *transport* failures auto-pause, so a broken judge cannot drain
//!   the whole budget;
//! - while this session's subagents still owe a result the goal holds (no judge call, no turn
//!   counted, no continuation) with a `subagents` decision; the turn delivering the last result
//!   sees zero and resumes;
//! - a judge `wait` verdict is a timed back-off only: it parks the goal until the deadline with
//!   no continuation, and later turns return a `waiting` decision without burning a turn;
//! - a goal set after a turn arrived does not judge that turn (`judges_turn_at`).
//!
//! Persistence and quality gates are orchestration a later surface can add around this state
//! machine; nothing here touches the network.

use crate::error::AppError;

/// Default turn budget (`session_rules/automation.py` `DEFAULT_MAX_TURNS`).
pub use crate::session_rules::DEFAULT_MAX_TURNS;
/// Consecutive judge *parse* failures before the loop auto-pauses.
pub const DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES: u32 = 3;
/// Consecutive judge transport failures before the loop auto-pauses.
pub const DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES: u32 = 5;
/// Reply-driven blocker checks before a `needs_user` pause becomes a plain hold.
pub const MAX_BLOCKER_CHECKS: u32 = 3;

/// Recorded pause reason prefix for a judge `needs_user` verdict.
pub const NEEDS_USER_PAUSE_PREFIX: &str = "waiting on you: ";
/// Recorded pause reason prefix for a judge `blocked` verdict.
pub const UNACHIEVABLE_PAUSE_PREFIX: &str = "judged unachievable: ";
/// Recorded pause reason prefix for a turn-budget pause (`BUDGET_PAUSE_PREFIX`).
pub const BUDGET_PAUSE_PREFIX: &str = "turn budget exhausted";
/// Every paused surface points at the resume command.
pub const GOAL_RESUME_HINT: &str = "/goal resume to continue";

/// Where to route a broken goal judge (`_JUDGE_CONFIG_HINT`).
const JUDGE_CONFIG_HINT: &str = "~/.hermes/config.yaml:\n  auxiliary:\n    goal_judge:\n      provider: {provider}\n      model: {model}\nThen /goal resume to continue.";

/// Continuation prompt appended as a normal user message (`CONTINUATION_PROMPT_TEMPLATE`).
pub const CONTINUATION_PROMPT_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nContinue working toward this goal. Take the next concrete step. If you believe the goal is complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop.";

/// Pointer used when the goal is essentially the message the user just sent (`GOAL_ALREADY_SEEN_KICK`).
pub const GOAL_ALREADY_SEEN_KICK: &str =
    "[Goal set] Continue with the goal you were just given; there is no need to re-read it.";
/// Minimum normalized goal length before the already-seen kick replaces a re-paste.
pub const GOAL_REPASTE_MIN_CHARS: usize = 400;
/// The goal must cover at least this share of the last message to count as a re-paste.
pub const GOAL_REPASTE_MIN_SHARE: f64 = 0.8;

/// The goal text, or [`GOAL_ALREADY_SEEN_KICK`] when `last_user_message` is essentially that text
/// (`goal_kick_prompt`). `/goal <text>` resumes by sending the goal as the next user turn; when
/// the user just pasted that text, re-sending it wastes a turn and duplicates its tokens. The
/// pointer is used only when the goal is substantially the WHOLE last message.
pub fn goal_kick_prompt(goal: &str, last_user_message: &str) -> String {
    let goal_norm = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    let last_norm = last_user_message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let goal_len = goal_norm.chars().count();
    let last_len = last_norm.chars().count();
    if goal_len >= GOAL_REPASTE_MIN_CHARS
        && last_norm.contains(&goal_norm)
        && goal_len as f64 >= GOAL_REPASTE_MIN_SHARE * last_len as f64
    {
        return GOAL_ALREADY_SEEN_KICK.to_owned();
    }
    goal.to_owned()
}

/// How much of the last response the judge sees (`_JUDGE_RESPONSE_SNIPPET_CHARS`).
pub const JUDGE_RESPONSE_SNIPPET_CHARS: usize = 4_000;
/// How much of the goal text the judge sees.
pub const JUDGE_GOAL_SNIPPET_CHARS: usize = 2_000;

/// Strict judge system prompt (`JUDGE_SYSTEM_PROMPT`).
pub const JUDGE_SYSTEM_PROMPT: &str = "You are a strict judge evaluating whether an autonomous agent has achieved a user's stated goal. You receive the goal text and the agent's most recent response. Decide one of five verdicts.\n\nDONE — the goal is fully satisfied:\n- The response explicitly confirms the goal was completed, OR\n- The response clearly shows the final deliverable was produced.\nDONE requires the deliverable to actually exist. If the response only explains why the goal cannot be reached, the verdict is BLOCKED or NEEDS_USER, not DONE.\n\nBLOCKED — the goal cannot be satisfied as stated: the response explains it is genuinely unachievable (impossible, out of scope, no valid path to the deliverable), or refuses to fabricate a deliverable that cannot exist.\nNEEDS_USER — progress is blocked until the USER does or answers something only they can (sign in, provide a key or file, make a decision), after which the agent could carry on.\nReturn BLOCKED or NEEDS_USER with the reason describing what is blocking. Neither is a completion — never return them for a goal that was achieved.\nWhen the block is an error the agent hit (an HTTP status, an API, sign-in or token failure), quote the error text verbatim in the reason and attribute it only to a provider, service or credential the response itself names. Never infer one the response does not name — an unnamed 401 belongs to the model provider the agent was calling, not to some other service's token.\n\nWAIT — the goal is NOT done and the agent says it is rate-limited / backing off / must wait a fixed period before it can act again: return seconds in ``wait_for_seconds``. Never pick WAIT for running commands, builds or background jobs: the agent checks on those itself.\n\nCONTINUE — not done, and there is a concrete next step the agent can take right now. This is the default when in doubt.\n\nReply ONLY with a single JSON object on one line. Shapes:\n{\"verdict\": \"done\", \"reason\": \"<one sentence>\"}\n{\"verdict\": \"blocked\", \"reason\": \"<one sentence>\"}\n{\"verdict\": \"needs_user\", \"reason\": \"<one sentence: what the user must do>\"}\n{\"verdict\": \"continue\", \"reason\": \"<one sentence>\"}\n{\"verdict\": \"wait\", \"wait_for_seconds\": <int>, \"reason\": \"<one sentence>\"}\nThe legacy shape {\"done\": <true|false>, \"reason\": \"...\"} is still accepted (true=done, false=continue).";

/// Plain judge user prompt (`JUDGE_USER_PROMPT_TEMPLATE`).
pub const JUDGE_USER_PROMPT_TEMPLATE: &str = "Goal:\n{goal}\n\nAgent's most recent response:\n{response}\n\nCurrent time: {current_time}\n\nIs the goal satisfied — done, blocked, needs_user, continue, or wait?";

/// What the judge is asked to evaluate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JudgeRequest<'a> {
    pub goal: &'a str,
    pub last_response: &'a str,
}

impl<'a> JudgeRequest<'a> {
    pub fn new(goal: &'a str, last_response: &'a str) -> Self {
        Self {
            goal,
            last_response,
        }
    }

    /// Render the oracle's plain judge prompt; `current_time` is the caller's clock. Background
    /// processes are never part of the judge prompt — they neither hold nor wake a goal.
    pub fn prompt(&self, current_time: &str) -> String {
        JUDGE_USER_PROMPT_TEMPLATE
            .replace("{goal}", &truncate(self.goal, JUDGE_GOAL_SNIPPET_CHARS))
            .replace(
                "{response}",
                &truncate(self.last_response, JUDGE_RESPONSE_SNIPPET_CHARS),
            )
            .replace("{current_time}", current_time)
    }
}

/// The target a `wait` verdict parks on; the caller owns observing the barrier. A judge `wait`
/// is a timed back-off only — it never names a pid or session (an explicit `/goal wait` is the
/// only process barrier).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitDirective {
    Seconds(u32),
}

/// One judge verdict plus the failure flags the loop's auto-pause needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JudgeVerdict {
    pub verdict: Verdict,
    pub reason: String,
    /// The reply was empty or not a JSON object (`_parse_judge_response`'s `parse_failed`).
    pub parse_failed: bool,
    /// The judge client could not be reached or the API call failed.
    pub transport_failed: bool,
    /// Set only for [`Verdict::Wait`].
    pub wait: Option<WaitDirective>,
}

impl JudgeVerdict {
    pub fn new(verdict: Verdict, reason: impl Into<String>) -> Self {
        Self {
            verdict,
            reason: reason.into(),
            parse_failed: false,
            transport_failed: false,
            wait: None,
        }
    }

    /// Attach the `wait` target (only meaningful on a [`Verdict::Wait`] verdict).
    pub fn with_wait(mut self, wait: WaitDirective) -> Self {
        self.wait = Some(wait);
        self
    }

    /// Fail-closed result for a judge that cannot run: `continue`, flagged as a transport failure.
    ///
    /// It is deliberately not `done`: absence of a verdict is never evidence of completion, so
    /// the loop keeps its budget and ends at the exhaustion pause.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Continue,
            reason: reason.into(),
            parse_failed: false,
            transport_failed: true,
            wait: None,
        }
    }

    /// Parse one judge reply exactly like `_parse_judge_response`, including the legacy
    /// `{"done": <bool>}` shape. Unusable output fails closed to `continue` with `parse_failed`.
    pub fn parse(raw: &str) -> Self {
        if raw.is_empty() {
            return Self {
                verdict: Verdict::Continue,
                reason: "judge returned empty response".to_owned(),
                parse_failed: true,
                transport_failed: false,
                wait: None,
            };
        }
        let Some(data) = extract_json_object(raw) else {
            return Self {
                verdict: Verdict::Continue,
                reason: format!("judge reply was not JSON: {:?}", truncate(raw, 200)),
                parse_failed: true,
                transport_failed: false,
                wait: None,
            };
        };
        let reason = data
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("no reason provided")
            .to_owned();
        let verdict = match data.get("verdict").and_then(serde_json::Value::as_str) {
            Some(raw) => Verdict::parse(raw).unwrap_or(Verdict::Continue),
            None => {
                let done = match data.get("done") {
                    Some(serde_json::Value::String(text)) => matches!(
                        text.trim().to_ascii_lowercase().as_str(),
                        "true" | "yes" | "1" | "done"
                    ),
                    Some(value) => value.as_bool().unwrap_or(false),
                    None => false,
                };
                if done {
                    Verdict::Done
                } else {
                    Verdict::Continue
                }
            }
        };
        if verdict != Verdict::Wait {
            return Self::new(verdict, reason);
        }
        if let Some(seconds) =
            json_positive_int(&data, &["wait_for_seconds", "seconds", "wait_seconds"])
        {
            return Self {
                verdict: Verdict::Wait,
                reason,
                parse_failed: false,
                transport_failed: false,
                wait: Some(WaitDirective::Seconds(seconds)),
            };
        }
        Self::new(
            Verdict::Continue,
            format!("{reason} (wait verdict had no target — continuing)"),
        )
    }
}

/// The judge seam. Implementations call the auxiliary model; a runtime without one returns
/// [`JudgeVerdict::unavailable`] and the loop still terminates on its turn budget.
pub trait GoalJudge: Send + Sync {
    fn judge(&self, request: &JudgeRequest<'_>) -> JudgeVerdict;

    /// Fail-closed answer when no judge can run. Kept overridable so a judge can name its cause.
    fn unavailable(&self, reason: &str) -> JudgeVerdict {
        JudgeVerdict::unavailable(reason)
    }
}

/// Judge with no provider integration: every call reports itself unavailable.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableJudge;

impl GoalJudge for UnavailableJudge {
    fn judge(&self, _request: &JudgeRequest<'_>) -> JudgeVerdict {
        self.unavailable("goal judge auxiliary client unavailable")
    }
}

/// Judge verdicts (`GoalState.last_verdict`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Done,
    Blocked,
    NeedsUser,
    Continue,
    Wait,
    Skipped,
    /// Loop state only: the goal is parked on an unexpired wait barrier (no judge ran).
    Waiting,
    /// Loop state only: the goal is holding because subagents still owe a result (no judge ran).
    Subagents,
    /// Loop state only: a `needs_user` blocker cleared and the goal resumed (budget kept).
    Cleared,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::NeedsUser => "needs_user",
            Self::Continue => "continue",
            Self::Wait => "wait",
            Self::Skipped => "skipped",
            Self::Waiting => "waiting",
            Self::Subagents => "subagents",
            Self::Cleared => "cleared",
        }
    }

    /// Lenient parse used by the judge wire: dashes and spaces become underscores, unknown
    /// words are not a verdict.
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw
            .trim()
            .to_ascii_lowercase()
            .replace('-', "_")
            .replace(' ', "_");
        match normalized.as_str() {
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "needs_user" => Some(Self::NeedsUser),
            "continue" => Some(Self::Continue),
            "wait" => Some(Self::Wait),
            "skipped" => Some(Self::Skipped),
            _ => None,
        }
    }
}

/// Goal lifecycle (`GoalState.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Paused,
    Done,
    Cleared,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Cleared => "cleared",
        }
    }
}

/// Serializable goal state (`GoalState`); persistence belongs to the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct GoalState {
    pub goal: String,
    pub status: GoalStatus,
    /// Epoch seconds when the goal was set; a turn that arrived earlier is not judged by it.
    pub created_at: f64,
    pub turns_used: u32,
    pub max_turns: u32,
    pub last_verdict: Option<Verdict>,
    pub last_reason: Option<String>,
    /// Why the goal auto-paused (exhaustion, a broken judge, a blocked verdict).
    pub paused_reason: Option<String>,
    pub consecutive_parse_failures: u32,
    pub consecutive_transport_failures: u32,
    /// Bumped by each fresh round (`/goal continue`): callers key compare-and-set saves on it so
    /// a judge that read the previous round cannot overwrite the continued goal.
    pub round: u32,
    /// Epoch seconds when the wait barrier lifts; `0.0` = no barrier (`waiting_until`).
    pub waiting_until: f64,
    /// Live delegation batches the barrier was set for: the barrier also lifts as soon as fewer
    /// remain (`waiting_on_delegations`).
    pub waiting_on_delegations: u32,
    /// Why the goal is waiting (`waiting_reason`).
    pub waiting_reason: Option<String>,
    /// Reply-driven blocker checks spent since the goal paused on `needs_user`.
    pub blocker_checks: u32,
}

impl GoalState {
    /// Create an active goal. Empty goal text is refused; `max_turns` of `None` or `0` uses the
    /// oracle default rather than an unbounded loop.
    pub fn new(goal: &str, max_turns: Option<u32>) -> Result<Self, AppError> {
        Self::new_at(goal, max_turns, now_epoch_secs())
    }

    /// [`Self::new`] with an explicit creation clock (epoch seconds) for deterministic callers.
    pub fn new_at(goal: &str, max_turns: Option<u32>, created_at: f64) -> Result<Self, AppError> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err(AppError::InvalidInput("goal text is empty".to_owned()));
        }
        Ok(Self {
            goal: goal.to_owned(),
            status: GoalStatus::Active,
            created_at,
            turns_used: 0,
            max_turns: max_turns
                .filter(|max| *max > 0)
                .unwrap_or(DEFAULT_MAX_TURNS),
            last_verdict: None,
            last_reason: None,
            paused_reason: None,
            consecutive_parse_failures: 0,
            consecutive_transport_failures: 0,
            round: 0,
            waiting_until: 0.0,
            waiting_on_delegations: 0,
            waiting_reason: None,
            blocker_checks: 0,
        })
    }

    pub fn is_active(&self) -> bool {
        self.status == GoalStatus::Active
    }

    /// Paused by a `needs_user` verdict whose blocker checks are not used up.
    pub fn awaiting_user(&self) -> bool {
        self.status == GoalStatus::Paused
            && self
                .paused_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with(NEEDS_USER_PAUSE_PREFIX))
    }

    /// Whether a post-turn hook should judge: an active goal, or a paused `needs_user` goal whose
    /// blocker may have been cleared by the user's reply (`judges_after_turn`).
    pub fn judges_after_turn(&self) -> bool {
        self.is_active() || self.awaiting_user()
    }

    /// Whether a turn that arrived at `turn_received_at` (epoch seconds) is eligible for this goal.
    /// A goal set after the turn arrived — a local mid-run `/goal` — is not judged by that turn;
    /// its client submits the kickoff once the turn settles. `None` carries no arrival stamp.
    pub fn accepts_turn_at(&self, turn_received_at: Option<f64>) -> bool {
        match turn_received_at {
            Some(received) => !(received < self.created_at),
            None => true,
        }
    }

    /// The gateway post-turn guard: the goal is eligible to judge and predates the turn's arrival
    /// (`_post_turn_goal_continuation`'s `judges_after_turn` + `turn_received_at` check).
    pub fn judges_turn_at(&self, turn_received_at: Option<f64>) -> bool {
        self.judges_after_turn() && self.accepts_turn_at(turn_received_at)
    }

    /// Run one post-turn judge pass and return the caller's decision.
    ///
    /// Every pass on an active goal consumes one turn, including one that ends in `done`,
    /// `blocked` or `needs_user`: the oracle counts a judged turn before branching. A paused
    /// `needs_user` goal re-checks its blocker without spending a turn; a `blocked`, done or
    /// cleared goal is inactive and is not judged again. While a wait barrier holds or the
    /// session's subagents still owe a result no judge runs and no turn is counted.
    pub fn after_turn(&mut self, judge: &dyn GoalJudge, last_response: &str) -> GoalDecision {
        self.after_turn_at(judge, last_response, now_epoch_secs(), 0)
    }

    /// Post-turn pass with the caller's live delegation count (`evaluate_after_turn(...,
    /// active_delegations=...)`); deadlines use the system clock.
    pub fn after_turn_with_delegations(
        &mut self,
        judge: &dyn GoalJudge,
        last_response: &str,
        active_delegations: u32,
    ) -> GoalDecision {
        self.after_turn_at(judge, last_response, now_epoch_secs(), active_delegations)
    }

    /// Post-turn pass for `session_id`: `active_delegations` is max'd with the live results still
    /// owed by that session's subagents (`count_active_delegations`).
    pub fn after_turn_for_session(
        &mut self,
        judge: &dyn GoalJudge,
        last_response: &str,
        session_id: &str,
        active_delegations: u32,
    ) -> GoalDecision {
        let owed = crate::delegate::owed_result_count(session_id);
        let live = active_delegations.max(u32::try_from(owed).unwrap_or(u32::MAX));
        self.after_turn_at(judge, last_response, now_epoch_secs(), live)
    }

    /// Core post-turn pass with an explicit clock (epoch seconds) and live delegation count.
    ///
    /// Oracle `evaluate_after_turn` order: a paused `needs_user` goal re-checks its blocker;
    /// inactive goal → inactive decision; unexpired wait barrier → waiting decision; live
    /// delegations → `subagents` hold; then the turn is counted and the judge runs. No path here
    /// can return `done` without a judge verdict.
    pub fn after_turn_at(
        &mut self,
        judge: &dyn GoalJudge,
        last_response: &str,
        now: f64,
        active_delegations: u32,
    ) -> GoalDecision {
        if self.awaiting_user() {
            return self.check_blocker(judge, last_response);
        }
        if self.status != GoalStatus::Active {
            return GoalDecision::inactive(self.status, "no active goal");
        }
        if self.is_waiting_at(now, active_delegations) {
            return self.waiting_decision(now);
        }
        if active_delegations > 0 {
            return self.subagents_decision(active_delegations);
        }
        self.turns_used = self.turns_used.saturating_add(1);

        let judged = if last_response.trim().is_empty() {
            JudgeVerdict::new(Verdict::Continue, "empty response (nothing to evaluate)")
        } else {
            judge.judge(&JudgeRequest::new(&self.goal, last_response))
        };
        self.last_verdict = Some(judged.verdict);
        self.last_reason = Some(judged.reason.clone());
        self.consecutive_parse_failures = if judged.parse_failed {
            self.consecutive_parse_failures.saturating_add(1)
        } else {
            0
        };
        self.consecutive_transport_failures = if judged.transport_failed {
            self.consecutive_transport_failures.saturating_add(1)
        } else {
            0
        };

        match judged.verdict {
            Verdict::Done => {
                self.status = GoalStatus::Done;
                GoalDecision {
                    status: self.status,
                    should_continue: false,
                    continuation_prompt: None,
                    verdict: Some(Verdict::Done),
                    reason: judged.reason.clone(),
                    message: format!("✓ Goal achieved: {}", judged.reason),
                    wait: None,
                }
            }
            Verdict::NeedsUser => {
                self.blocker_checks = 0;
                self.pause(format!("{NEEDS_USER_PAUSE_PREFIX}{}", judged.reason));
                GoalDecision {
                    status: self.status,
                    should_continue: false,
                    continuation_prompt: None,
                    verdict: Some(Verdict::NeedsUser),
                    reason: judged.reason.clone(),
                    message: format!(
                        "⏸ Goal waiting on you — paused: {} Reply once it's done and I'll check and resume, or /goal resume.",
                        judged.reason
                    ),
                    wait: None,
                }
            }
            Verdict::Blocked => {
                self.pause(format!("{UNACHIEVABLE_PAUSE_PREFIX}{}", judged.reason));
                GoalDecision {
                    status: self.status,
                    should_continue: false,
                    continuation_prompt: None,
                    verdict: Some(Verdict::Blocked),
                    reason: judged.reason.clone(),
                    message: format!(
                        "🚫 Goal judged unachievable — paused: {} It stays paused until you /goal resume (e.g. once you've unblocked it), or /goal <new objective> to replace it.",
                        judged.reason
                    ),
                    wait: None,
                }
            }
            Verdict::Wait => {
                // A judge WAIT is a timed back-off: set the barrier and park. The counted turn
                // stands (the judge ran) but no continuation fires; the loop resumes once the
                // deadline passes.
                let timed = match judged.wait.as_ref() {
                    Some(WaitDirective::Seconds(seconds)) if *seconds > 0 => Some(*seconds),
                    _ => None,
                };
                if let Some(seconds) = timed {
                    self.waiting_until = now + f64::from(seconds);
                    self.waiting_on_delegations = 0;
                    self.waiting_reason = Some(judged.reason.clone());
                    return GoalDecision {
                        status: self.status,
                        should_continue: false,
                        continuation_prompt: None,
                        verdict: Some(Verdict::Wait),
                        reason: judged.reason.clone(),
                        message: format!(
                            "⏳ Goal parked (judge) — waiting on {seconds}s: {}",
                            judged.reason
                        ),
                        wait: Some(WaitDirective::Seconds(seconds)),
                    };
                }
                GoalDecision {
                    status: self.status,
                    should_continue: false,
                    continuation_prompt: None,
                    verdict: Some(Verdict::Wait),
                    reason: judged.reason.clone(),
                    message: format!(
                        "⏳ Goal parked (judge) — waiting on {}: {}",
                        wait_label(judged.wait.as_ref()),
                        judged.reason
                    ),
                    wait: judged.wait,
                }
            }
            Verdict::Continue
            | Verdict::Skipped
            | Verdict::Waiting
            | Verdict::Subagents
            | Verdict::Cleared => {
                if self.consecutive_transport_failures >= DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES
                {
                    let turns = self.consecutive_transport_failures;
                    self.pause(format!(
                        "judge API unreachable {turns} turns in a row (check auxiliary.goal_judge provider/key in config.yaml)"
                    ));
                    return GoalDecision {
                        status: self.status,
                        should_continue: false,
                        continuation_prompt: None,
                        verdict: Some(judged.verdict),
                        reason: judged.reason.clone(),
                        message: format!(
                            "⏸ Goal paused — judge API returned errors ({turns} turns). Check the goal_judge provider/key in {}",
                            JUDGE_CONFIG_HINT
                                .replace("{provider}", "deepseek")
                                .replace("{model}", "deepseek-flash")
                        ),
                        wait: None,
                    };
                }
                if self.consecutive_parse_failures >= DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES {
                    let turns = self.consecutive_parse_failures;
                    self.pause(format!(
                        "judge model returned unparseable output {turns} turns in a row"
                    ));
                    return GoalDecision {
                        status: self.status,
                        should_continue: false,
                        continuation_prompt: None,
                        verdict: Some(judged.verdict),
                        reason: judged.reason.clone(),
                        message: format!(
                            "⏸ Goal paused — the judge model ({turns} turns) isn't returning the required JSON verdict. Route the judge to a stricter model in {}",
                            JUDGE_CONFIG_HINT
                                .replace("{provider}", "openrouter")
                                .replace("{model}", "google/gemini-3-flash-preview")
                        ),
                        wait: None,
                    };
                }
                if self.turns_used >= self.max_turns {
                    let reason = format!(
                        "{BUDGET_PAUSE_PREFIX} ({}/{})",
                        self.turns_used, self.max_turns
                    );
                    self.pause(reason);
                    return GoalDecision {
                        status: self.status,
                        should_continue: false,
                        continuation_prompt: None,
                        verdict: Some(judged.verdict),
                        reason: judged.reason.clone(),
                        message: format!(
                            "⏸ Goal paused — {}/{} turns used. Use /goal continue for {} more turns (or /goal continue <N>), or /goal clear to stop.",
                            self.turns_used, self.max_turns, self.max_turns
                        ),
                        wait: None,
                    };
                }
                GoalDecision {
                    status: self.status,
                    should_continue: true,
                    continuation_prompt: self.next_continuation_prompt(),
                    verdict: Some(judged.verdict),
                    reason: judged.reason.clone(),
                    message: format!(
                        "↻ Continuing toward goal ({}/{}): {}",
                        self.turns_used, self.max_turns, judged.reason
                    ),
                    wait: None,
                }
            }
        }
    }

    /// Continuation prompt for the next turn; `None` unless the goal is active.
    pub fn next_continuation_prompt(&self) -> Option<String> {
        (self.status == GoalStatus::Active)
            .then(|| CONTINUATION_PROMPT_TEMPLATE.replace("{goal}", &self.goal))
    }

    /// Resume a paused goal. `reset_budget` also clears `turns_used` (the oracle's `/goal resume`).
    pub fn resume(&mut self, reset_budget: bool) -> bool {
        self.resume_with_max_turns(reset_budget, None)
    }

    /// `/goal resume [N]` / `/goal continue [N]`: reactivate the goal, optionally replacing the
    /// turn budget (`None` or `0` keeps the goal's own budget), and start a fresh round when
    /// `reset_budget` is set. A fresh round clears `turns_used` and bumps [`GoalState::round`].
    pub fn resume_with_max_turns(&mut self, reset_budget: bool, max_turns: Option<u32>) -> bool {
        if self.status == GoalStatus::Cleared {
            return false;
        }
        if let Some(max) = max_turns.filter(|max| *max > 0) {
            self.max_turns = max;
        }
        self.status = GoalStatus::Active;
        self.paused_reason = None;
        self.blocker_checks = 0;
        self.consecutive_parse_failures = 0;
        self.consecutive_transport_failures = 0;
        if reset_budget {
            self.turns_used = 0;
            self.round = self.round.saturating_add(1);
        }
        true
    }

    /// Stop and preserve the goal for audit (`status=cleared`).
    pub fn clear(&mut self) {
        self.status = GoalStatus::Cleared;
        self.paused_reason = None;
    }

    /// Mark the goal achieved without a judge (an explicit user/agent completion).
    pub fn mark_done(&mut self, reason: &str) {
        self.status = GoalStatus::Done;
        self.last_verdict = Some(Verdict::Done);
        self.last_reason = Some(reason.to_owned());
    }

    fn pause(&mut self, reason: String) {
        self.status = GoalStatus::Paused;
        self.paused_reason = Some(reason);
    }

    /// One reply-driven blocker check on a `needs_user` pause (oracle `check_blocker`). Only a
    /// judge `done` clears the blocker and resumes with the budget kept; any other verdict —
    /// including a parse or transport failure — is a miss. After [`MAX_BLOCKER_CHECKS`] misses the
    /// pause reason loses the `needs_user` prefix, so the goal holds until an explicit resume.
    fn check_blocker(&mut self, judge: &dyn GoalJudge, last_response: &str) -> GoalDecision {
        let blocker = self
            .paused_reason
            .as_deref()
            .and_then(|reason| reason.strip_prefix(NEEDS_USER_PAUSE_PREFIX))
            .unwrap_or("")
            .to_owned();
        let judged = if last_response.trim().is_empty() {
            JudgeVerdict::new(Verdict::Continue, "empty response (nothing to evaluate)")
        } else {
            let check_goal = format!(
                "The user has done or answered what this goal was waiting on: {blocker}\n(Goal: {})",
                self.goal
            );
            judge.judge(&JudgeRequest::new(&check_goal, last_response))
        };
        self.last_reason = Some(judged.reason.clone());

        if judged.verdict == Verdict::Done {
            self.resume(false);
            let cleared_reason = judged.reason.clone();
            if self.turns_used >= self.max_turns {
                self.pause(format!(
                    "{BUDGET_PAUSE_PREFIX} ({}/{})",
                    self.turns_used, self.max_turns
                ));
                return GoalDecision {
                    status: self.status,
                    should_continue: false,
                    continuation_prompt: None,
                    verdict: Some(Verdict::Cleared),
                    reason: cleared_reason,
                    message: format!(
                        "⏸ Goal paused — {}/{} turns used (blocker cleared). Use /goal continue for {} more turns (or /goal continue <N>), or /goal clear to stop.",
                        self.turns_used, self.max_turns, self.max_turns
                    ),
                    wait: None,
                };
            }
            return GoalDecision {
                status: self.status,
                should_continue: true,
                continuation_prompt: self.next_continuation_prompt(),
                verdict: Some(Verdict::Cleared),
                reason: cleared_reason,
                message: "▶ Blocker cleared, resuming the goal.".to_owned(),
                wait: None,
            };
        }

        self.blocker_checks = self.blocker_checks.saturating_add(1);
        if self.blocker_checks >= MAX_BLOCKER_CHECKS {
            let checks = self.blocker_checks;
            self.pause(format!("still blocked after {checks} checks: {blocker}"));
            return GoalDecision {
                status: self.status,
                should_continue: false,
                continuation_prompt: None,
                verdict: Some(Verdict::NeedsUser),
                reason: judged.reason.clone(),
                message: format!(
                    "⏸ Still waiting on you after {checks} checks — the goal holds until /goal resume."
                ),
                wait: None,
            };
        }
        GoalDecision {
            status: self.status,
            should_continue: false,
            continuation_prompt: None,
            verdict: Some(Verdict::NeedsUser),
            reason: judged.reason,
            message: String::new(),
            wait: None,
        }
    }

    /// Park until `seconds` from now (`wait_for_seconds`), optionally also lifting as soon as
    /// fewer than `on_delegations` batches remain live. Requires an active goal.
    pub fn wait_for_seconds(
        &mut self,
        seconds: u32,
        reason: &str,
        on_delegations: u32,
    ) -> Result<(), AppError> {
        if self.status != GoalStatus::Active {
            return Err(AppError::InvalidInput("no active goal".to_owned()));
        }
        if seconds == 0 {
            return Err(AppError::InvalidInput(
                "seconds must be a positive integer".to_owned(),
            ));
        }
        self.waiting_until = now_epoch_secs() + f64::from(seconds);
        self.waiting_on_delegations = on_delegations;
        self.waiting_reason = Some(reason.to_owned());
        Ok(())
    }

    /// Clear any active wait barrier. Returns `true` when one was cleared (`stop_waiting`).
    pub fn stop_waiting(&mut self) -> bool {
        if !(self.waiting_until > 0.0) {
            return false;
        }
        self.waiting_until = 0.0;
        self.waiting_on_delegations = 0;
        self.waiting_reason = None;
        true
    }

    /// True iff a barrier is set and not yet satisfied; a satisfied barrier is cleared here
    /// (`is_waiting`). A barrier set for `waiting_on_delegations` also lifts the moment fewer
    /// of those batches are live.
    pub fn is_waiting_at(&mut self, now: f64, live_delegations: u32) -> bool {
        if !(self.waiting_until > 0.0) {
            return false;
        }
        let mut still = now < self.waiting_until;
        if still
            && self.waiting_on_delegations > 0
            && live_delegations < self.waiting_on_delegations
        {
            still = false;
        }
        if still {
            return true;
        }
        self.stop_waiting();
        false
    }

    /// [`Self::is_waiting_at`] against the system clock with no delegation input.
    pub fn is_waiting(&mut self) -> bool {
        self.is_waiting_at(now_epoch_secs(), 0)
    }

    /// Decision for a goal parked on an unexpired wait barrier (`_waiting_decision`).
    fn waiting_decision(&self, now: f64) -> GoalDecision {
        let remaining = (self.waiting_until - now).max(0.0) as i64;
        let tgt = format!("{remaining}s remaining");
        let reason = self.waiting_reason.clone().unwrap_or_else(|| tgt.clone());
        GoalDecision {
            status: self.status,
            should_continue: false,
            continuation_prompt: None,
            verdict: Some(Verdict::Waiting),
            reason: reason.clone(),
            message: format!("⏳ Goal parked — waiting on {tgt}: {reason}"),
            wait: None,
        }
    }

    /// Decision while subagents still owe a result (`_subagents_decision`): no judge call, no
    /// turn counted, no continuation; the turn delivering the last result sees zero and resumes.
    fn subagents_decision(&self, live: u32) -> GoalDecision {
        let reason = format!("{live} subagent batch(es) still running");
        GoalDecision {
            status: self.status,
            should_continue: false,
            continuation_prompt: None,
            verdict: Some(Verdict::Subagents),
            message: format!("⏳ Goal holding — {reason}; it resumes when their results arrive."),
            reason,
            wait: None,
        }
    }
}

/// One post-turn decision (`_decision`). `verdict` is `None` when no judge ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalDecision {
    pub status: GoalStatus,
    pub should_continue: bool,
    pub continuation_prompt: Option<String>,
    pub verdict: Option<Verdict>,
    pub reason: String,
    pub message: String,
    pub wait: Option<WaitDirective>,
}

impl GoalDecision {
    fn inactive(status: GoalStatus, reason: &str) -> Self {
        Self {
            status,
            should_continue: false,
            continuation_prompt: None,
            verdict: None,
            reason: reason.to_owned(),
            message: String::new(),
            wait: None,
        }
    }
}

fn wait_label(wait: Option<&WaitDirective>) -> String {
    match wait {
        Some(WaitDirective::Seconds(seconds)) => format!("{seconds}s"),
        None => "an unspecified barrier".to_owned(),
    }
}

fn now_epoch_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    text.chars().take(limit).collect()
}

/// Oracle `_extract_json_object`: strip code fences, parse the blob, else the first `{...}`.
fn extract_json_object(raw: &str) -> Option<serde_json::Value> {
    let mut text = raw.trim();
    if text.starts_with("```") {
        text = text.trim_matches('`');
        if let Some(newline) = text.find('\n') {
            text = &text[newline + 1..];
        }
    }
    let value = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .or_else(|| {
            let start = text.find('{')?;
            let end = text[start..].find('}')? + start;
            serde_json::from_str::<serde_json::Value>(&text[start..=end]).ok()
        })?;
    value.is_object().then_some(value)
}

/// Oracle `_first_int`: first positive integer named by the keys.
fn json_positive_int(data: &serde_json::Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        let value = data.get(*key)?;
        let number = match value {
            serde_json::Value::Number(number) => number.as_f64(),
            serde_json::Value::String(text) => text.trim().parse::<f64>().ok(),
            serde_json::Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            _ => None,
        }?;
        (number.is_finite() && number > 0.0).then_some(number as u32)
    })
}
