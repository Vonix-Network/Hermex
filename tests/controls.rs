use hermes_agent_rs::controls::{
    ApprovalAnswer, ApprovalChoice, ApprovalKind, ApprovalPrompt, CancelReason, ClarifyPrompt,
    ClarifyQuestion, ControlError, ControlPlane, ControlState, ControlView, SecretKind,
    SecretPrompt, SecretValue, SessionHandle, MAX_CLARIFY_QUESTIONS, MAX_OPEN_PER_SESSION,
    MAX_TTL_MS,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn approval_prompt() -> ApprovalPrompt {
    ApprovalPrompt {
        tool: Some("terminal".to_owned()),
        kind: ApprovalKind::Command,
        command: "rm -rf /srv/app".to_owned(),
        description: "delete the app directory".to_owned(),
        path: None,
        access: None,
        host: None,
        label: None,
        risk: Some("destructive".to_owned()),
        allow_session: true,
        allow_always: false,
    }
}

fn clarify_prompt() -> ClarifyPrompt {
    ClarifyPrompt {
        questions: vec![
            ClarifyQuestion {
                qid: "q1".to_owned(),
                question: "Proceed?".to_owned(),
                choices: Some(vec!["yes".to_owned(), "no".to_owned()]),
                multi_select: false,
            },
            ClarifyQuestion {
                qid: "q2".to_owned(),
                question: "Which targets?".to_owned(),
                choices: None,
                multi_select: true,
            },
        ],
    }
}

fn secret_prompt() -> SecretPrompt {
    SecretPrompt {
        kind: SecretKind::Sudo,
        prompt: "Password for sudo".to_owned(),
        env_var: None,
        label: None,
    }
}

fn response(view: &ControlView, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": view.id, "result": result})
}

fn error_response(view: &ControlView) -> Value {
    json!({"jsonrpc": "2.0", "id": view.id, "error": {"code": 4404, "message": "no window"}})
}

fn open_approval(plane: &mut ControlPlane, session: &SessionHandle, now_ms: u64) -> ControlView {
    plane
        .request_approval(session, approval_prompt(), now_ms, Some(10_000))
        .unwrap()
}

#[test]
fn approval_is_owner_bound_and_settles_exactly_once() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let other = plane.bind_session("profile-b", "session-1").unwrap();
    let view = open_approval(&mut plane, &owner, 100);

    assert_eq!(view.state, ControlState::Pending);
    assert_eq!(view.method, "approval");
    let frame = view.frame().unwrap();
    assert_eq!(frame["method"], "approval");
    assert_eq!(frame["params"]["session_id"], "session-1");
    assert!(frame["params"].get("answers").is_none());
    assert!(frame["params"].get("choice").is_none());

    assert_eq!(
        plane.status(&owner, &view.id, 100).unwrap().state,
        ControlState::Pending
    );
    assert_eq!(
        plane.status(&other, &view.id, 100),
        Err(ControlError::Denied)
    );
    assert_eq!(
        plane.answer_approval(
            &other,
            &view.id,
            ApprovalAnswer::grant(ApprovalChoice::Once),
            100
        ),
        Err(ControlError::Denied)
    );
    assert_eq!(
        plane.outcome(&other, &view.id, 100),
        Err(ControlError::Denied)
    );

    assert_eq!(
        plane
            .answer_approval(
                &owner,
                &view.id,
                ApprovalAnswer::grant(ApprovalChoice::Once),
                100
            )
            .unwrap(),
        ControlState::Answered
    );
    let outcome = plane.outcome(&owner, &view.id, 100).unwrap().unwrap();
    assert_eq!(outcome.approval_choice(), Some(ApprovalChoice::Once));

    assert_eq!(
        plane.answer_approval(
            &owner,
            &view.id,
            ApprovalAnswer::grant(ApprovalChoice::Always),
            100
        ),
        Err(ControlError::AlreadySettled)
    );
    let outcome = plane.outcome(&owner, &view.id, 100).unwrap().unwrap();
    assert_eq!(outcome.approval_choice(), Some(ApprovalChoice::Once));
    assert_eq!(
        plane.frame_for(&owner, &view.id, 100),
        Err(ControlError::AlreadySettled)
    );

    let status = plane.status(&owner, &view.id, 100).unwrap();
    assert_eq!(status.state, ControlState::Answered);
    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains("\"answers\""));
    assert!(!serialized.contains("\"outcome\""));
}

#[test]
fn rebinding_and_closing_invalidate_older_handles() {
    let mut plane = ControlPlane::new();
    let first = plane.bind_session("profile-a", "session-1").unwrap();
    let view = open_approval(&mut plane, &first, 100);

    let second = plane.bind_session("profile-a", "session-1").unwrap();
    assert!(second.generation() > first.generation());
    assert_eq!(
        plane.status(&first, &view.id, 100),
        Err(ControlError::SessionClosed)
    );
    assert_eq!(
        plane.answer_approval(
            &first,
            &view.id,
            ApprovalAnswer::grant(ApprovalChoice::Once),
            100
        ),
        Err(ControlError::SessionClosed)
    );

    assert_eq!(
        plane.status(&second, &view.id, 100),
        Err(ControlError::Denied)
    );
    assert_eq!(
        plane.outcome(&second, &view.id, 100),
        Err(ControlError::Denied)
    );
    assert!(plane.list_open(&second, 100).unwrap().is_empty());

    assert_eq!(plane.close_session(&second).unwrap(), 0);
    assert_eq!(
        plane.close_session(&second),
        Err(ControlError::SessionClosed)
    );
    assert_eq!(
        plane.request_approval(&second, approval_prompt(), 100, None),
        Err(ControlError::SessionClosed)
    );

    let third = plane.bind_session("profile-a", "session-1").unwrap();
    assert!(third.generation() > second.generation());
    assert_eq!(
        plane.status(&second, &view.id, 100),
        Err(ControlError::SessionClosed)
    );
    assert!(plane.list_open(&third, 100).unwrap().is_empty());
}

#[test]
fn expiry_is_checked_at_read_and_answer_time() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();

    let first = plane
        .request_approval(&owner, approval_prompt(), 1_000, Some(100))
        .unwrap();
    assert_eq!(
        plane.answer_approval(
            &owner,
            &first.id,
            ApprovalAnswer::grant(ApprovalChoice::Once),
            1_100
        ),
        Err(ControlError::Expired)
    );
    assert_eq!(
        plane.status(&owner, &first.id, 1_100).unwrap().state,
        ControlState::Expired
    );
    assert!(plane
        .outcome(&owner, &first.id, 1_100)
        .unwrap()
        .unwrap()
        .is_expired());
    assert_eq!(
        plane.answer_approval(
            &owner,
            &first.id,
            ApprovalAnswer::grant(ApprovalChoice::Once),
            1_100
        ),
        Err(ControlError::Expired)
    );

    let second = plane
        .request_approval(&owner, approval_prompt(), 1_000, Some(100))
        .unwrap();
    assert_eq!(plane.expire_due(1_100), 1);
    assert_eq!(
        plane.status(&owner, &second.id, 1_100).unwrap().state,
        ControlState::Expired
    );

    assert!(plane
        .request_approval(&owner, approval_prompt(), 1_000, Some(MAX_TTL_MS))
        .is_ok());
    assert_eq!(
        plane.request_approval(&owner, approval_prompt(), 1_000, Some(0)),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.request_approval(&owner, approval_prompt(), 1_000, Some(MAX_TTL_MS + 1)),
        Err(ControlError::InvalidPayload)
    );
}

#[test]
fn approval_rejects_unoffered_choices_and_keeps_deny_reason_private() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let mut prompt = approval_prompt();
    prompt.allow_session = false;
    prompt.allow_always = false;
    let view = plane.request_approval(&owner, prompt, 100, None).unwrap();

    assert_eq!(
        plane.answer_approval(
            &owner,
            &view.id,
            ApprovalAnswer::grant(ApprovalChoice::Session),
            100
        ),
        Err(ControlError::UnsupportedChoice)
    );
    assert_eq!(
        plane.answer_approval(
            &owner,
            &view.id,
            ApprovalAnswer::grant(ApprovalChoice::Always),
            100
        ),
        Err(ControlError::UnsupportedChoice)
    );
    assert_eq!(
        plane.status(&owner, &view.id, 100).unwrap().state,
        ControlState::Pending
    );
    assert_eq!(
        plane.answer_approval(
            &owner,
            &view.id,
            ApprovalAnswer {
                choice: ApprovalChoice::Once,
                reason: Some("not a deny".to_owned()),
            },
            100
        ),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane
            .answer_approval(
                &owner,
                &view.id,
                ApprovalAnswer::grant(ApprovalChoice::Once),
                100
            )
            .unwrap(),
        ControlState::Answered
    );

    let denied = plane
        .request_approval(&owner, approval_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane
            .answer_approval(
                &owner,
                &denied.id,
                ApprovalAnswer::deny(Some("policy".to_owned())),
                100
            )
            .unwrap(),
        ControlState::Rejected
    );
    let outcome = plane.outcome(&owner, &denied.id, 100).unwrap().unwrap();
    assert_eq!(outcome.approval_choice(), Some(ApprovalChoice::Deny));
    assert_eq!(outcome.deny_reason(), Some("policy"));
    let debug = format!("{outcome:?}");
    assert!(debug.contains("ApprovalDenied"));
    assert!(!debug.contains("policy"));
}

#[test]
fn clarify_requires_exact_questions_and_redacts_answers() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let view = plane
        .request_clarify(&owner, clarify_prompt(), 100, Some(10_000))
        .unwrap();

    assert_eq!(view.method, "clarify");
    assert_eq!(
        plane.answer_clarify(&owner, &view.id, BTreeMap::new(), 100),
        Err(ControlError::InvalidPayload)
    );
    let mut missing = BTreeMap::new();
    missing.insert("q1".to_owned(), Some("yes".to_owned()));
    assert_eq!(
        plane.answer_clarify(&owner, &view.id, missing, 100),
        Err(ControlError::InvalidPayload)
    );
    let mut unknown = BTreeMap::new();
    unknown.insert("q1".to_owned(), Some("yes".to_owned()));
    unknown.insert("q2".to_owned(), None);
    unknown.insert("q3".to_owned(), None);
    assert_eq!(
        plane.answer_clarify(&owner, &view.id, unknown, 100),
        Err(ControlError::UnknownQuestion)
    );
    assert_eq!(
        plane.status(&owner, &view.id, 100).unwrap().state,
        ControlState::Pending
    );

    let mut answers = BTreeMap::new();
    answers.insert("q1".to_owned(), Some("chosen-answer".to_owned()));
    answers.insert("q2".to_owned(), None);
    assert_eq!(
        plane
            .answer_clarify(&owner, &view.id, answers, 100)
            .unwrap(),
        ControlState::Answered
    );
    let outcome = plane.outcome(&owner, &view.id, 100).unwrap().unwrap();
    let stored = outcome.clarify_answers().unwrap();
    assert_eq!(stored.get("q1"), Some(&Some("chosen-answer".to_owned())));
    assert_eq!(stored.get("q2").and_then(|value| value.as_deref()), None);
    let debug = format!("{outcome:?}");
    assert!(debug.contains("answer_count"));
    assert!(!debug.contains("yes"));

    let status = plane.status(&owner, &view.id, 100).unwrap();
    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains("\"answers\""));
    assert!(!serialized.contains("chosen-answer"));
    assert!(serialized.contains("\"answered\""));
}

#[test]
fn clarify_frames_allow_submission_cancel_and_timeout_but_not_partial_timeout_answers() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();

    let submitted = plane
        .request_clarify(&owner, clarify_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane
            .resolve_frame(
                &owner,
                &response(
                    &submitted,
                    json!({"answers": {"q1": "yes", "q2": null}, "outcome": "submitted"})
                ),
                100
            )
            .unwrap(),
        ControlState::Answered
    );

    let cancelled = plane
        .request_clarify(&owner, clarify_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane
            .resolve_frame(&owner, &response(&cancelled, json!({})), 100)
            .unwrap(),
        ControlState::Cancelled
    );
    assert_eq!(
        plane
            .outcome(&owner, &cancelled.id, 100)
            .unwrap()
            .unwrap()
            .cancel_reason(),
        Some(CancelReason::Declined)
    );

    let timed_out = plane
        .request_clarify(&owner, clarify_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &response(
                &timed_out,
                json!({"answers": {"q1": "yes", "q2": null}, "outcome": "timed_out"})
            ),
            100
        ),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.status(&owner, &timed_out.id, 100).unwrap().state,
        ControlState::Pending
    );
    assert_eq!(
        plane
            .resolve_frame(
                &owner,
                &response(&timed_out, json!({"outcome": "timed_out"})),
                100
            )
            .unwrap(),
        ControlState::Expired
    );

    assert_eq!(
        plane.resolve_frame(&owner, &response(&timed_out, json!({})), 100),
        Err(ControlError::Expired)
    );
}

#[test]
fn secret_answers_are_redacted_and_skip_is_cancelled() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let view = plane
        .request_secret(&owner, secret_prompt(), 100, Some(10_000))
        .unwrap();

    let frame = view.frame().unwrap();
    assert_eq!(frame["method"], "sudo");
    assert_eq!(frame["params"]["session_id"], "session-1");
    assert!(frame["params"].get("value").is_none());

    assert_eq!(
        plane
            .answer_secret(&owner, &view.id, SecretValue::new("hunter2"), 100)
            .unwrap(),
        ControlState::Answered
    );
    let outcome = plane.outcome(&owner, &view.id, 100).unwrap().unwrap();
    assert_eq!(outcome.secret().unwrap().expose_secret(), "hunter2");
    let debug = format!("{outcome:?}");
    assert!(debug.contains("SecretAnswered(<redacted>)"));
    assert!(!debug.contains("hunter2"));
    assert_eq!(format!("{}", SecretValue::new("hunter2")), "<redacted>");
    assert_eq!(
        format!("{:?}", SecretValue::new("hunter2")),
        "SecretValue(<redacted>)"
    );

    let status = plane.status(&owner, &view.id, 100).unwrap();
    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains("hunter2"));
    assert!(!serialized.contains("\"value\""));
    assert_eq!(
        plane.answer_secret(&owner, &view.id, SecretValue::new("again"), 100),
        Err(ControlError::AlreadySettled)
    );

    let skipped = plane
        .request_secret(&owner, secret_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane
            .answer_secret(&owner, &skipped.id, SecretValue::new(""), 100)
            .unwrap(),
        ControlState::Cancelled
    );
    assert_eq!(
        plane
            .outcome(&owner, &skipped.id, 100)
            .unwrap()
            .unwrap()
            .cancel_reason(),
        Some(CancelReason::Skipped)
    );

    let oversized = plane
        .request_secret(&owner, secret_prompt(), 100, None)
        .unwrap();
    assert_eq!(
        plane.answer_secret(
            &owner,
            &oversized.id,
            SecretValue::new("x".repeat(9 * 1024)),
            100
        ),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.status(&owner, &oversized.id, 100).unwrap().state,
        ControlState::Pending
    );
    assert_eq!(
        plane.answer_clarify(&owner, &oversized.id, BTreeMap::new(), 100),
        Err(ControlError::InvalidPayload)
    );
}

#[test]
fn response_frames_reject_unknown_foreign_malformed_and_replayed_answers() {
    let mut plane = ControlPlane::new();
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let other = plane.bind_session("profile-b", "session-2").unwrap();
    let view = open_approval(&mut plane, &owner, 100);

    assert_eq!(
        plane.resolve_frame(&other, &response(&view, json!({"choice": "once"})), 100),
        Err(ControlError::Denied)
    );
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &json!({"id": "srq-unknown", "result": {"choice": "once"}}),
            100
        ),
        Err(ControlError::UnknownRequest)
    );
    assert_eq!(
        plane.resolve_frame(&owner, &json!({"id": "not-srq", "result": {}}), 100),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.resolve_frame(&owner, &json!({"id": view.id, "method": "approval"}), 100),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &json!({"id": view.id, "result": {}, "error": {}}),
            100
        ),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &json!({"id": view.id, "result": {"choice": 3}}),
            100
        ),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &response(&view, json!({"choice": "once", "all": true})),
            100
        ),
        Err(ControlError::UnsupportedChoice)
    );
    assert_eq!(
        plane.status(&owner, &view.id, 100).unwrap().state,
        ControlState::Pending
    );

    assert_eq!(
        plane
            .resolve_frame(
                &owner,
                &response(&view, json!({"choice": "deny", "reason": "no"})),
                100
            )
            .unwrap(),
        ControlState::Rejected
    );
    assert_eq!(
        plane.resolve_frame(&owner, &response(&view, json!({"choice": "once"})), 100),
        Err(ControlError::AlreadySettled)
    );
    assert_eq!(
        plane.resolve_frame(&owner, &error_response(&view), 100),
        Err(ControlError::AlreadySettled)
    );

    let error_view = open_approval(&mut plane, &owner, 100);
    assert_eq!(
        plane
            .resolve_frame(&owner, &error_response(&error_view), 100)
            .unwrap(),
        ControlState::Cancelled
    );
    assert_eq!(
        plane
            .outcome(&owner, &error_view.id, 100)
            .unwrap()
            .unwrap()
            .cancel_reason(),
        Some(CancelReason::ViewerError)
    );
}

#[test]
fn pending_lists_and_withdrawal_are_session_scoped() {
    let mut plane = ControlPlane::new();
    let first = plane.bind_session("profile-a", "session-1").unwrap();
    let second = plane.bind_session("profile-b", "session-1").unwrap();
    let one = open_approval(&mut plane, &first, 100);
    let two = open_approval(&mut plane, &first, 101);
    let foreign = open_approval(&mut plane, &second, 102);

    let open = plane.list_open(&first, 102).unwrap();
    assert_eq!(
        open.iter().map(|view| view.id.as_str()).collect::<Vec<_>>(),
        vec![one.id.as_str(), two.id.as_str()]
    );
    assert_eq!(plane.list_open(&second, 102).unwrap().len(), 1);
    assert_eq!(
        plane.status(&first, &foreign.id, 102),
        Err(ControlError::Denied)
    );

    assert_eq!(
        plane
            .withdraw_method(&first, "approval", CancelReason::Interrupted, 102)
            .unwrap(),
        2
    );
    assert!(plane.list_open(&first, 102).unwrap().is_empty());
    assert_eq!(plane.list_open(&second, 102).unwrap().len(), 1);
    assert_eq!(
        plane
            .outcome(&first, &one.id, 102)
            .unwrap()
            .unwrap()
            .cancel_reason(),
        Some(CancelReason::Interrupted)
    );

    assert_eq!(plane.close_session(&first).unwrap(), 0);
    assert_eq!(
        plane.status(&first, &one.id, 102),
        Err(ControlError::SessionClosed)
    );
    assert_eq!(
        plane.status(&second, &foreign.id, 102).unwrap().state,
        ControlState::Pending
    );
}

#[test]
fn request_validation_and_per_session_bounds_fail_closed() {
    let mut plane = ControlPlane::new();
    assert_eq!(
        plane.bind_session("", "session-1"),
        Err(ControlError::InvalidPayload)
    );
    assert_eq!(
        plane.bind_session("profile-a", "bad\nsession"),
        Err(ControlError::InvalidPayload)
    );
    let owner = plane.bind_session("profile-a", "session-1").unwrap();
    let other = plane.bind_session("profile-a", "session-2").unwrap();

    let mut no_path = approval_prompt();
    no_path.kind = ApprovalKind::Access;
    no_path.path = None;
    assert_eq!(
        plane.request_approval(&owner, no_path, 100, None),
        Err(ControlError::InvalidPayload)
    );
    let mut no_host = approval_prompt();
    no_host.kind = ApprovalKind::Network;
    no_host.host = Some("   ".to_owned());
    assert_eq!(
        plane.request_approval(&owner, no_host, 100, None),
        Err(ControlError::InvalidPayload)
    );
    let mut oversized = approval_prompt();
    oversized.command = "x".repeat(16 * 1024 + 1);
    assert_eq!(
        plane.request_approval(&owner, oversized, 100, None),
        Err(ControlError::InvalidPayload)
    );

    for _ in 0..MAX_OPEN_PER_SESSION {
        open_approval(&mut plane, &owner, 100);
    }
    assert_eq!(
        plane.request_approval(&owner, approval_prompt(), 100, None),
        Err(ControlError::TooManyOpen)
    );
    assert!(plane
        .request_approval(&other, approval_prompt(), 100, None)
        .is_ok());

    let mut too_many = clarify_prompt();
    while too_many.questions.len() <= MAX_CLARIFY_QUESTIONS {
        let next = too_many.questions.len() + 1;
        too_many.questions.push(ClarifyQuestion {
            qid: format!("q{next}"),
            question: "More?".to_owned(),
            choices: None,
            multi_select: false,
        });
    }
    assert_eq!(
        plane.request_clarify(&other, too_many, 100, None),
        Err(ControlError::InvalidPayload)
    );
    let mut five = clarify_prompt();
    while five.questions.len() < MAX_CLARIFY_QUESTIONS {
        let next = five.questions.len() + 1;
        five.questions.push(ClarifyQuestion {
            qid: format!("q{next}"),
            question: "More?".to_owned(),
            choices: None,
            multi_select: false,
        });
    }
    assert_eq!(
        plane.request_clarify(&owner, five, 100, None),
        Err(ControlError::TooManyOpen)
    );
    assert_eq!(
        plane.request_clarify(
            &other,
            ClarifyPrompt {
                questions: Vec::new()
            },
            100,
            None
        ),
        Err(ControlError::InvalidPayload)
    );
    let mut duplicate = clarify_prompt();
    duplicate.questions[1].qid = duplicate.questions[0].qid.clone();
    assert_eq!(
        plane.request_clarify(&other, duplicate, 100, None),
        Err(ControlError::InvalidPayload)
    );
}
