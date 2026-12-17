//! Turn-end observer lifecycle.
//!
//! Mirrors upstream `agent/turn_observer_lifecycle.py`: a turn that starts inside an
//! observed scope must end through `on_session_end` even when an early return or panic
//! skips the explicit finalizer. Failure fields carry only the classifier's closed
//! reason, a bool, and numbers — never provider response text.

use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

/// Every closed `FailoverReason` the error classifier can return.
pub const FAILOVER_REASONS: &[&str] = &[
    "auth",
    "auth_permanent",
    "billing",
    "rate_limit",
    "upstream_rate_limit",
    "upstream_blocked",
    "region_blocked",
    "overloaded",
    "server_error",
    "timeout",
    "ssl_cert_verification",
    "context_overflow",
    "payload_too_large",
    "image_too_large",
    "image_corrupt",
    "model_not_found",
    "provider_policy_blocked",
    "data_policy_denied",
    "content_policy_blocked",
    "guardrail_blocked",
    "model_entitlement",
    "incomplete_response",
    "format_error",
    "role_alternation",
    "invalid_encrypted_content",
    "multimodal_tool_content_unsupported",
    "reasoning_mandatory",
    "reasoning_configuration",
    "thinking_signature",
    "long_context_tier",
    "oauth_long_context_beta_forbidden",
    "llama_cpp_grammar_pattern",
];

/// Failure fields forwarded to `on_session_end`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnFailureFields {
    pub failure_class: Option<String>,
    pub failure_retryable: Option<bool>,
    pub failure_resets_at: Option<f64>,
    pub failure_attempts: Option<i64>,
}

/// The subset of a turn result the observer consults.
#[derive(Clone, Debug, Default)]
pub struct TurnResult {
    pub completed: bool,
    pub failed: bool,
    pub interrupted: bool,
    /// Native Codex reports a failed turn as `completed: false` + `error`, without `failed`.
    pub error: bool,
    pub turn_exit_reason: Option<String>,
    pub failure_reason: Option<String>,
    pub failure_retryable: Option<Value>,
    pub failure_resets_at: Option<Value>,
    pub failure_attempts: Option<Value>,
}

impl TurnResult {
    pub fn completed() -> Self {
        Self {
            completed: true,
            ..Self::default()
        }
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            completed: false,
            failed: true,
            failure_reason: Some(reason.into()),
            ..Self::default()
        }
    }
}

/// Compute the four `on_session_end` failure fields.
///
/// All `None` for a successful turn, an interruption, or a local failure. The
/// `failure_reason` must be one of [`FAILOVER_REASONS`] and the turn must have failed.
pub fn turn_failure_fields(result: Option<&TurnResult>, interrupted: bool) -> TurnFailureFields {
    let Some(result) = result else {
        return TurnFailureFields::default();
    };
    let failure_class = result.failure_reason.as_deref();
    if interrupted
        || !result.failed
        || !failure_class.is_some_and(|reason| FAILOVER_REASONS.contains(&reason))
    {
        return TurnFailureFields::default();
    }
    let retryable = match result.failure_retryable.as_ref() {
        Some(Value::Bool(value)) => Some(*value),
        _ => None,
    };
    let resets_at = match result.failure_resets_at.as_ref() {
        Some(Value::Number(number)) => number.as_f64().filter(|value| value.is_finite()),
        _ => None,
    };
    let attempts = match result.failure_attempts.as_ref() {
        Some(Value::Number(number)) => number.as_i64(),
        _ => None,
    };
    TurnFailureFields {
        failure_class: failure_class.map(str::to_string),
        failure_retryable: retryable,
        failure_resets_at: resets_at,
        failure_attempts: attempts,
    }
}

/// Payload delivered once to the lifecycle hook.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnEndEvent {
    pub agent_key: usize,
    pub identity: BTreeMap<String, Value>,
    pub completed: bool,
    pub failed: bool,
    pub interrupted: bool,
    pub turn_exit_reason: String,
    pub failure: TurnFailureFields,
}

impl TurnEndEvent {
    /// Hook keyword arguments in the same shape the Python hook receives.
    pub fn fields(&self) -> BTreeMap<String, Value> {
        let mut fields = self.identity.clone();
        fields.insert("completed".into(), Value::Bool(self.completed));
        fields.insert("failed".into(), Value::Bool(self.failed));
        fields.insert("interrupted".into(), Value::Bool(self.interrupted));
        fields.insert(
            "turn_exit_reason".into(),
            Value::String(self.turn_exit_reason.clone()),
        );
        fields.insert(
            "failure_class".into(),
            self.failure
                .failure_class
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        fields.insert(
            "failure_retryable".into(),
            self.failure
                .failure_retryable
                .map(Value::Bool)
                .unwrap_or(Value::Null),
        );
        fields.insert(
            "failure_resets_at".into(),
            self.failure
                .failure_resets_at
                .map(|value| {
                    serde_json::Number::from_f64(value)
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                })
                .unwrap_or(Value::Null),
        );
        fields.insert(
            "failure_attempts".into(),
            self.failure
                .failure_attempts
                .map(|value| Value::Number(value.into()))
                .unwrap_or(Value::Null),
        );
        fields
    }
}

#[derive(Clone, Debug)]
struct PendingTurn {
    turn_id: Option<Value>,
    identity: BTreeMap<String, Value>,
}

#[derive(Clone, Debug)]
struct Observation {
    agent_key: usize,
    pending: Option<PendingTurn>,
    result: Option<TurnResult>,
}

thread_local! {
    /// Nested observed scopes; the innermost matching the agent receives marks.
    static OBSERVATIONS: RefCell<Vec<Observation>> = const { RefCell::new(Vec::new()) };
}

/// Mark the pending turn identity on the innermost observation for `agent_key`.
pub fn mark_turn_started(
    agent_key: usize,
    turn_id: Option<Value>,
    identity: BTreeMap<String, Value>,
) -> bool {
    OBSERVATIONS.with(|stack| {
        let mut stack = stack.borrow_mut();
        let Some(observation) = stack
            .iter_mut()
            .rev()
            .find(|obs| obs.agent_key == agent_key)
        else {
            return false;
        };
        observation.pending = Some(PendingTurn { turn_id, identity });
        true
    })
}

/// Clear the pending identity when its turn finished normally.
pub fn mark_turn_finished(agent_key: usize, turn_id: &Value) -> bool {
    OBSERVATIONS.with(|stack| {
        let mut stack = stack.borrow_mut();
        let Some(observation) = stack
            .iter_mut()
            .rev()
            .find(|obs| obs.agent_key == agent_key)
        else {
            return false;
        };
        let matches = observation
            .pending
            .as_ref()
            .is_some_and(|pending| pending.turn_id.as_ref() == Some(turn_id));
        if matches {
            observation.pending = None;
        }
        matches
    })
}

/// Record the turn result observed so far.
pub fn set_turn_result(agent_key: usize, result: TurnResult) -> bool {
    OBSERVATIONS.with(|stack| {
        let mut stack = stack.borrow_mut();
        let Some(observation) = stack
            .iter_mut()
            .rev()
            .find(|obs| obs.agent_key == agent_key)
        else {
            return false;
        };
        observation.result = Some(result);
        true
    })
}

/// Scope guard for one observed turn. Dropping it fires the hook exactly once when a
/// turn identity was marked and not finished explicitly.
pub struct ObserveTurnGuard {
    agent_key: usize,
    hook: Option<Box<dyn FnOnce(TurnEndEvent)>>,
    error: bool,
    result: Option<TurnResult>,
    active: bool,
}

impl ObserveTurnGuard {
    /// Record that the scope ended with an error/panic.
    pub fn set_error(&mut self, errored: bool) {
        self.error = errored;
    }

    /// Supply the turn result observed before the scope ends.
    pub fn set_result(&mut self, result: TurnResult) {
        self.result = Some(result);
    }

    /// Deliver the notification now instead of waiting for drop.
    pub fn finish(mut self) {
        self.notify();
    }

    fn take_observation(&mut self) -> Option<(Observation, bool)> {
        OBSERVATIONS.with(|stack| {
            let mut stack = stack.borrow_mut();
            let position = stack
                .iter()
                .rposition(|obs| obs.agent_key == self.agent_key)?;
            let mut observation = stack.remove(position);
            if let Some(result) = self.result.take() {
                observation.result = Some(result);
            }
            Some((observation, self.error))
        })
    }

    fn notify(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let Some((observation, error)) = self.take_observation() else {
            return;
        };
        let Some(pending) = observation.pending else {
            return;
        };
        let result = observation.result.unwrap_or_default();
        let interrupted = result.interrupted;
        let completed = result.completed && !error && !interrupted;
        let failed = !interrupted && (error || result.failed || (!completed && result.error));
        let exit_reason = result
            .turn_exit_reason
            .clone()
            .or_else(|| result.failure_reason.clone())
            .unwrap_or_else(|| {
                if interrupted {
                    "interrupted".to_string()
                } else if error {
                    "exception".to_string()
                } else {
                    "early_return".to_string()
                }
            });
        let event = TurnEndEvent {
            agent_key: self.agent_key,
            identity: pending.identity,
            completed,
            failed,
            interrupted,
            turn_exit_reason: exit_reason,
            failure: turn_failure_fields(Some(&result), interrupted),
        };
        if let Some(hook) = self.hook.take() {
            let _ = catch_unwind(AssertUnwindSafe(move || hook(event)));
        }
    }
}

impl Drop for ObserveTurnGuard {
    fn drop(&mut self) {
        self.notify();
    }
}

/// Begin observing turns for `agent_key`. Callers may then use [`mark_turn_started`]
/// and [`mark_turn_finished`]; any pending turn is balanced on drop.
pub fn observe_turn_completion(
    agent_key: usize,
    hook: impl FnOnce(TurnEndEvent) + 'static,
) -> ObserveTurnGuard {
    OBSERVATIONS.with(|stack| {
        stack.borrow_mut().push(Observation {
            agent_key,
            pending: None,
            result: None,
        });
    });
    ObserveTurnGuard {
        agent_key,
        hook: Some(Box::new(hook)),
        error: false,
        result: None,
        active: true,
    }
}

/// Run `call` inside an observed scope. An `Err` return marks the turn failed; a panic
/// marks it interrupted-by-exception and is resumed after the guard delivers the hook.
pub fn observe_turn_result<T, E>(
    agent_key: usize,
    hook: impl FnOnce(TurnEndEvent) + 'static,
    call: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let mut guard = observe_turn_completion(agent_key, hook);
    let outcome = catch_unwind(AssertUnwindSafe(call));
    match outcome {
        Ok(Ok(value)) => {
            drop(guard);
            Ok(value)
        }
        Ok(Err(error)) => {
            guard.set_error(true);
            drop(guard);
            Err(error)
        }
        Err(payload) => {
            guard.set_error(true);
            drop(guard);
            resume_unwind(payload)
        }
    }
}
