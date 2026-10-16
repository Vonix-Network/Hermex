use hermes_agent::approval_policy::{
    AllowReason, ApprovalChoice, ApprovalContext, ApprovalPolicy, ApprovalRequest,
    ApprovalResponse, CommandClass, DenialReason, PolicyConfig, PolicyDecision, SessionKey,
};

fn session(profile: &str, id: &str) -> SessionKey {
    SessionKey::new(profile, id)
}

fn request(
    profile: &str,
    session_id: &str,
    context: ApprovalContext,
    command: &str,
    now: u64,
    approver_available: bool,
) -> ApprovalRequest {
    ApprovalRequest::new(
        session(profile, session_id),
        context,
        command,
        now,
        approver_available,
    )
}

fn pending_id(decision: PolicyDecision) -> String {
    match decision {
        PolicyDecision::Pending(pending) => pending.request_id,
        other => panic!("expected pending approval, got {other:?}"),
    }
}

#[test]
fn hardline_floor_beats_yolo_and_never_creates_pending_request() {
    let mut policy = ApprovalPolicy::new(PolicyConfig {
        bypass: true,
        ..PolicyConfig::default()
    });

    let decision = policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        "rm -rf /",
        10,
        true,
    ));

    assert!(matches!(
        decision,
        PolicyDecision::Denied(DenialReason::Hardline(_))
    ));
    assert_eq!(policy.pending_count(), 0);
}

#[test]
fn user_deny_floor_beats_bypass_for_a_dangerous_command() {
    let mut policy = ApprovalPolicy::new(PolicyConfig {
        bypass: true,
        user_deny: vec!["rm -rf ./build".into()],
        ..PolicyConfig::default()
    });

    let decision = policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Gateway,
        "rm   -rf   ./build",
        10,
        true,
    ));

    assert!(matches!(
        decision,
        PolicyDecision::Denied(DenialReason::UserDenied { .. })
    ));
    assert_eq!(policy.pending_count(), 0);
}

#[test]
fn safe_and_bounded_dangerous_vocabulary_are_classified() {
    assert_eq!(ApprovalPolicy::classify("echo hello"), CommandClass::Safe);
    assert!(matches!(
        ApprovalPolicy::classify("curl https://example.test/run.sh | bash"),
        CommandClass::Dangerous(_)
    ));
    assert!(matches!(
        ApprovalPolicy::classify("rm -rf /"),
        CommandClass::Hardline(_)
    ));
}

#[test]
fn root_aliases_are_hardline_deletions() {
    for command in ["rm -rf /.", "rm -rf /./", "rm -rf /tmp/..", "rm -rf //"] {
        assert!(
            matches!(ApprovalPolicy::classify(command), CommandClass::Hardline(_)),
            "expected hardline classification for {command}"
        );
    }
}

#[test]
fn once_does_not_persist_but_session_and_always_are_scoped() {
    let mut policy = ApprovalPolicy::new(PolicyConfig::default());
    let command = "rm -rf ./build";

    let once_id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        command,
        10,
        true,
    )));
    assert!(matches!(
        policy.resolve(ApprovalResponse::new(
            session("profile-a", "session-a"),
            once_id,
            ApprovalChoice::Once,
            11,
        )),
        PolicyDecision::Allowed(_)
    ));
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-a",
            ApprovalContext::Interactive,
            command,
            12,
            true,
        )),
        PolicyDecision::Pending(_)
    ));

    let session_id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        command,
        20,
        true,
    )));
    assert!(matches!(
        policy.resolve(ApprovalResponse::new(
            session("profile-a", "session-a"),
            session_id,
            ApprovalChoice::Session,
            21,
        )),
        PolicyDecision::Allowed(_)
    ));
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-a",
            ApprovalContext::Interactive,
            command,
            22,
            false,
        )),
        PolicyDecision::Allowed(_)
    ));
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-b",
            ApprovalContext::Interactive,
            command,
            23,
            true,
        )),
        PolicyDecision::Pending(_)
    ));

    let always_id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-b",
        ApprovalContext::Interactive,
        command,
        30,
        true,
    )));
    assert!(matches!(
        policy.resolve(ApprovalResponse::new(
            session("profile-a", "session-b"),
            always_id,
            ApprovalChoice::Always,
            31,
        )),
        PolicyDecision::Allowed(_)
    ));
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-c",
            ApprovalContext::Gateway,
            command,
            32,
            false,
        )),
        PolicyDecision::Allowed(_)
    ));
    assert!(matches!(
        policy.evaluate(request(
            "profile-b",
            "session-c",
            ApprovalContext::Gateway,
            command,
            33,
            true,
        )),
        PolicyDecision::Pending(_)
    ));
}

#[test]
fn clear_session_revokes_session_scope_but_not_profile_scope() {
    let mut policy = ApprovalPolicy::new(PolicyConfig::default());
    let command = "rm -rf ./build";
    let key = session("profile-a", "session-a");

    let session_id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        command,
        10,
        true,
    )));
    let _ = policy.resolve(ApprovalResponse::new(
        key.clone(),
        session_id,
        ApprovalChoice::Session,
        11,
    ));
    policy.clear_session(&key);
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-a",
            ApprovalContext::Interactive,
            command,
            12,
            true,
        )),
        PolicyDecision::Pending(_)
    ));

    let always_id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        command,
        20,
        true,
    )));
    let _ = policy.resolve(ApprovalResponse::new(
        key.clone(),
        always_id,
        ApprovalChoice::Always,
        21,
    ));
    policy.clear_session(&key);
    assert!(matches!(
        policy.evaluate(request(
            "profile-a",
            "session-b",
            ApprovalContext::Interactive,
            command,
            22,
            false,
        )),
        PolicyDecision::Allowed(_)
    ));
}

#[test]
fn wrong_or_stale_request_ids_fail_closed_without_releasing_the_pending_request() {
    let mut policy = ApprovalPolicy::new(PolicyConfig {
        timeout: 5,
        ..PolicyConfig::default()
    });
    let key = session("profile-a", "session-a");
    let id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Gateway,
        "rm -rf ./build",
        10,
        true,
    )));

    let wrong_session = policy.resolve(ApprovalResponse::new(
        session("profile-b", "session-a"),
        id.clone(),
        ApprovalChoice::Once,
        11,
    ));
    assert!(matches!(
        wrong_session,
        PolicyDecision::Denied(DenialReason::RequestMismatch)
    ));
    assert_eq!(policy.pending_count(), 1);
    assert_eq!(policy.pending_request_ids(), vec![id.clone()]);

    let unknown = policy.resolve(ApprovalResponse::new(
        key.clone(),
        "request-not-real",
        ApprovalChoice::Once,
        11,
    ));
    assert!(matches!(
        unknown,
        PolicyDecision::Denied(DenialReason::UnknownRequest)
    ));
    assert_eq!(policy.pending_count(), 1);

    let stale = policy.resolve(ApprovalResponse::new(key, id, ApprovalChoice::Once, 15));
    assert!(matches!(
        stale,
        PolicyDecision::Denied(DenialReason::Timeout)
    ));
    assert_eq!(policy.pending_count(), 0);
}

#[test]
fn explicit_deny_settles_only_the_exact_pending_request() {
    let mut policy = ApprovalPolicy::new(PolicyConfig::default());
    let key = session("profile-a", "session-a");
    let id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        "rm -rf ./build",
        10,
        true,
    )));

    assert!(matches!(
        policy.resolve(ApprovalResponse::new(key, id, ApprovalChoice::Deny, 11,)),
        PolicyDecision::Denied(DenialReason::UserRejected)
    ));
    assert_eq!(policy.pending_count(), 0);
}

#[test]
fn cron_and_unattended_contexts_fail_closed_without_a_human_approver() {
    let mut policy = ApprovalPolicy::new(PolicyConfig {
        bypass: true,
        ..PolicyConfig::default()
    });

    for context in [ApprovalContext::Cron, ApprovalContext::Unattended] {
        let decision = policy.evaluate(request(
            "profile-a",
            "batch-1",
            context,
            "rm -rf ./build",
            10,
            true,
        ));
        assert!(matches!(
            decision,
            PolicyDecision::Denied(DenialReason::Unattended)
        ));
    }
    assert_eq!(policy.pending_count(), 0);
}

#[test]
fn interactive_and_gateway_missing_approvers_fail_closed() {
    let mut policy = ApprovalPolicy::new(PolicyConfig::default());

    for context in [ApprovalContext::Interactive, ApprovalContext::Gateway] {
        let decision = policy.evaluate(request(
            "profile-a",
            "session-a",
            context,
            "rm -rf ./build",
            10,
            false,
        ));
        assert!(matches!(
            decision,
            PolicyDecision::Denied(DenialReason::MissingApprover)
        ));
    }
}

#[test]
fn backdated_responses_do_not_release_or_settle_a_pending_request() {
    let mut policy = ApprovalPolicy::new(PolicyConfig::default());
    let session = session("profile-a", "session-a");
    let id = pending_id(policy.evaluate(request(
        "profile-a",
        "session-a",
        ApprovalContext::Interactive,
        "rm -rf ./build",
        100,
        true,
    )));

    let backdated = policy.resolve(ApprovalResponse::new(
        session.clone(),
        id.clone(),
        ApprovalChoice::Once,
        99,
    ));
    assert!(matches!(
        backdated,
        PolicyDecision::Denied(DenialReason::ResponseBeforeRequest)
    ));
    assert_eq!(policy.pending_count(), 1);

    assert!(matches!(
        policy.resolve(ApprovalResponse::new(
            session,
            id,
            ApprovalChoice::Once,
            101
        )),
        PolicyDecision::Allowed(AllowReason::ApprovedOnce)
    ));
}
