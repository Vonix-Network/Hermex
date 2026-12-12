//! Session-bound interactive turn executor witnesses.
//!
//! These tests enter through the public executor API. They check identity binding, one-shot
//! settlement, timeout/cancel without fabrication, close/rebind invalidation, and bounded
//! pending counts. The gateway/tool-loop path is covered by `tests/tool_turn.rs`.

use hermes_agent_rs::controls::{CancelReason, ControlOutcome};
use hermes_agent_rs::turns::{
    TurnError, TurnExecutor, TurnWait, MAX_PENDING_PER_SESSION, MAX_PENDING_TURNS,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn answered(question: &str, answer: &str) -> ControlOutcome {
    let mut answers = BTreeMap::new();
    answers.insert(question.to_owned(), Some(answer.to_owned()));
    ControlOutcome::ClarifyAnswered { answers }
}

#[test]
fn binding_is_profile_subject_session_generation_and_execution_bound() {
    let executor = TurnExecutor::new();
    let binding = executor
        .bind("profile-a", "subject", "session-1", 7, 3)
        .unwrap();
    assert_eq!(binding.profile(), "profile-a");
    assert_eq!(binding.subject(), "subject");
    assert_eq!(binding.session(), "session-1");
    assert_eq!(binding.generation(), 7);
    assert_eq!(binding.execution_generation(), 3);

    // Idempotent only for the exact tuple.
    assert_eq!(
        executor
            .bind("profile-a", "subject", "session-1", 7, 3)
            .unwrap(),
        binding
    );
    assert_eq!(
        executor.bind("profile-a", "other", "session-1", 7, 3),
        Err(TurnError::Denied)
    );

    let turn = executor
        .register(&binding, "srq-bound", Duration::from_secs(5))
        .unwrap();
    assert_eq!(turn.request_id(), "srq-bound");
    assert_eq!(executor.pending_count(), 1);

    // A different profile/session cannot settle it.
    let foreign = executor
        .bind("profile-b", "subject", "session-1", 7, 3)
        .unwrap();
    assert!(executor
        .settle(&foreign, "srq-bound", answered("q0", "yes"))
        .is_err());
    // A different subject in the same profile is refused at bind time.
    assert_eq!(
        executor.bind("profile-a", "intruder", "session-1", 7, 3),
        Err(TurnError::Denied)
    );

    let outcome = answered("q0", "yes");
    assert_eq!(
        executor.settle(&binding, "srq-bound", outcome.clone()),
        Ok(())
    );
    assert_eq!(turn.wait(None), TurnWait::Settled(outcome.clone()));
    // Replay fails closed; the first settlement is the only one observed.
    assert!(executor.settle(&binding, "srq-bound", outcome).is_err());
    assert_eq!(executor.pending_count(), 0);
}

#[test]
fn stale_generation_and_close_cancel_waits_without_fabricating_answers() {
    let executor = Arc::new(TurnExecutor::new());
    let stale = executor
        .bind("profile", "subject", "session", 1, 0)
        .unwrap();
    let pending = executor
        .register(&stale, "srq-stale", Duration::from_secs(5))
        .unwrap();
    let waiter = thread::spawn(move || pending.wait(None));

    // Rebinding the same socket mints a new control generation and cancels the old turn.
    let rebound = executor
        .bind("profile", "subject", "session", 2, 0)
        .unwrap();
    assert_eq!(
        waiter.join().unwrap(),
        TurnWait::Cancelled(CancelReason::SessionClosed)
    );
    assert_eq!(executor.pending_count(), 0);
    assert_eq!(
        executor.settle(&stale, "srq-stale", answered("q0", "late")),
        Err(TurnError::SessionClosed)
    );

    // A current-generation wait is cancelled by close, not settled.
    let pending = executor
        .register(&rebound, "srq-close", Duration::from_secs(5))
        .unwrap();
    let waiter = thread::spawn(move || pending.wait(None));
    thread::sleep(Duration::from_millis(20));
    assert_eq!(executor.close_session("profile", "session", 2), Ok(1));
    assert_eq!(
        waiter.join().unwrap(),
        TurnWait::Cancelled(CancelReason::SessionClosed)
    );
    assert_eq!(
        executor.settle(&rebound, "srq-close", answered("q0", "late")),
        Err(TurnError::SessionClosed)
    );
    // Closing an older generation does not close the live one.
    let rebound = executor
        .bind("profile", "subject", "session", 3, 0)
        .unwrap();
    assert_eq!(
        executor.close_session("profile", "session", 2),
        Err(TurnError::SessionClosed)
    );
    assert!(executor.validate(&rebound).is_ok());
}

#[test]
fn deadline_and_cancel_never_return_an_answer() {
    let executor = TurnExecutor::new();
    let binding = executor
        .bind("profile", "subject", "session", 1, 0)
        .unwrap();
    let pending = executor
        .register(&binding, "srq-timeout", Duration::from_millis(30))
        .unwrap();
    assert_eq!(pending.wait(None), TurnWait::TimedOut);
    assert_eq!(executor.pending_count(), 0);
    // A settlement that loses the deadline race is refused, not applied.
    assert_eq!(
        executor.settle(&binding, "srq-timeout", answered("q0", "late")),
        Err(TurnError::UnknownTurn)
    );

    let pending = executor
        .register(&binding, "srq-cancel-token", Duration::from_secs(5))
        .unwrap();
    let token = hermes_agent_rs::tools::CancelToken::new();
    let waiter_token = token.clone();
    let waiter = thread::spawn(move || pending.wait(Some(&waiter_token)));
    thread::sleep(Duration::from_millis(20));
    token.cancel();
    assert_eq!(
        waiter.join().unwrap(),
        TurnWait::Cancelled(CancelReason::Interrupted)
    );
    assert_eq!(executor.pending_count(), 0);
}

#[test]
fn pending_counts_are_bounded_per_session_and_the_global_bound_is_enforced() {
    let executor = TurnExecutor::new();
    let binding = executor
        .bind("profile", "subject", "session", 1, 0)
        .unwrap();
    for index in 0..MAX_PENDING_PER_SESSION {
        executor
            .register(&binding, &format!("srq-{index}"), Duration::from_secs(5))
            .unwrap();
    }
    assert!(matches!(
        executor.register(&binding, "srq-over", Duration::from_secs(5)),
        Err(TurnError::TooManyOpen)
    ));
    assert_eq!(executor.session_pending_count("profile", "session"), 4);
    assert_eq!(
        executor.interrupt_session(&binding, CancelReason::Interrupted),
        Ok(4)
    );
    assert_eq!(executor.pending_count(), 0);
    executor
        .register(&binding, "srq-again", Duration::from_secs(5))
        .unwrap();

    // The global bound is enforced across sessions.
    let global = TurnExecutor::new();
    for session in 0..(MAX_PENDING_TURNS / MAX_PENDING_PER_SESSION) {
        let binding = global
            .bind("profile", "subject", &format!("session-{session}"), 1, 0)
            .unwrap();
        for index in 0..MAX_PENDING_PER_SESSION {
            global
                .register(
                    &binding,
                    &format!("srq-{session}-{index}"),
                    Duration::from_secs(5),
                )
                .unwrap();
        }
    }
    assert_eq!(global.pending_count(), MAX_PENDING_TURNS);
    let extra = global
        .bind("profile", "subject", "session-extra", 1, 0)
        .unwrap();
    assert!(matches!(
        global.register(&extra, "srq-global-over", Duration::from_secs(5)),
        Err(TurnError::TooManyOpen)
    ));
}
