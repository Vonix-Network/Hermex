//! Clarify tool-layer parity and control-plane seam witnesses.
//!
//! `tests/fixtures/clarify_oracle.json` was captured by running the pinned
//! v1.0.2 oracle's `_normalize_questions` and `_result` directly; the test
//! never executes or imports the oracle. The tool layer is intentionally not
//! registered in this candidate, so these tests exercise its pure contract and
//! the existing session-bound control plane separately, never a fabricated
//! callback.

use hermes_agent_rs::clarify::{
    dispatch_unavailable, mark_recommended, normalize_arguments, normalize_questions, present,
    result, result_with_shown, schema, strip_recommended, ClarifyError, NormalizedQuestion,
    MAX_CHOICE_CHARS, MAX_QUESTIONS, OUTCOMES, RECOMMENDED_LABEL, UNAVAILABLE,
};
use hermes_agent_rs::controls::{
    ClarifyPrompt, ClarifyQuestion, ControlError, ControlPlane, ControlState, ControlView,
};
use serde_json::{json, Value};

const FIXTURE: &str = include_str!("fixtures/clarify_oracle.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("oracle fixture is valid JSON")
}

fn parsed(raw: String) -> Value {
    serde_json::from_str(&raw).expect("clarify result is JSON")
}

fn normalized_pair() -> Vec<NormalizedQuestion> {
    normalize_questions(&json!([
        {"question": "Pick", "choices": ["Rebase", "Merge"]},
        {"question": "Anything else?"}
    ]))
    .expect("pair normalizes")
}

fn control_prompt(normalized: &[NormalizedQuestion]) -> ClarifyPrompt {
    ClarifyPrompt {
        questions: normalized
            .iter()
            .map(|question| ClarifyQuestion {
                qid: question.qid.clone(),
                question: question.question.clone(),
                choices: question.choices.clone(),
                multi_select: question.multi_select,
            })
            .collect(),
    }
}

fn response_frame(view: &ControlView, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": view.id, "result": result})
}

#[test]
fn schema_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    assert_eq!(fixture["oracle"]["tag"], "v1.0.2");
    assert_eq!(
        fixture["oracle"]["commit"],
        "750c82d8c6ea29fe0d431cd71d4baef86692eb64"
    );
    assert_eq!(schema(), fixture["oracle"]["schema"]);
}

#[test]
fn normalization_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    for case in fixture["normalization_cases"]
        .as_array()
        .expect("normalization cases are an array")
    {
        let name = case["name"].as_str().expect("case name");
        let questions = &case["questions"];
        if let Some(expected) = case.get("error").and_then(Value::as_str) {
            let error = match normalize_questions(questions) {
                Ok(_) => panic!("case {name} should fail validation"),
                Err(error) => error,
            };
            assert_eq!(error.message(), expected, "case {name}");
        } else {
            let normalized = match normalize_questions(questions) {
                Ok(normalized) => normalized,
                Err(error) => panic!("case {name} should normalize: {error}"),
            };
            let actual = serde_json::to_value(normalized).expect("normalized questions serialize");
            assert_eq!(actual, case["normalized"], "case {name}");
        }
    }
}

#[test]
fn result_shaping_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    for case in fixture["result_cases"]
        .as_array()
        .expect("result cases are an array")
    {
        let name = case["name"].as_str().expect("case name");
        let normalized = normalize_questions(&case["questions"]).expect("case questions normalize");
        let shown = match case.get("shown") {
            Some(shown) => serde_json::from_value::<Vec<NormalizedQuestion>>(shown.clone())
                .expect("shown questions are normalized entries"),
            None => normalized.clone(),
        };
        let raw = match result_with_shown(&normalized, &shown, &case["reply"]) {
            Ok(raw) => raw,
            Err(error) => panic!("case {name} should shape: {error}"),
        };
        let actual = parsed(raw);
        assert_eq!(actual, case["result"], "case {name}");
    }
}

#[test]
fn recommended_label_is_presentation_only() {
    let choices = vec!["Rebase".to_owned(), "Merge".to_owned()];
    assert_eq!(
        mark_recommended(&choices),
        vec!["Rebase (Recommended)".to_owned(), "Merge".to_owned()]
    );
    assert_eq!(
        mark_recommended(&["Ship it".to_owned()]),
        vec!["Ship it".to_owned()]
    );
    assert_eq!(
        mark_recommended(&["Rebase (recommended)".to_owned(), "Merge".to_owned()]),
        vec!["Rebase (recommended)".to_owned(), "Merge".to_owned()]
    );
    assert_eq!(
        strip_recommended("  Rebase (RECOMMENDED)  "),
        "Rebase".to_owned()
    );
    assert_eq!(strip_recommended("Rebase"), "Rebase".to_owned());
    assert_eq!(strip_recommended(RECOMMENDED_LABEL), String::new());
}

#[test]
fn question_and_choice_bounds_count_characters_not_bytes() {
    assert_eq!(MAX_QUESTIONS, 5);
    assert_eq!(MAX_CHOICE_CHARS, 8000);

    let six = json!((0..6)
        .map(|index| json!({"question": format!("Q{index}?")}))
        .collect::<Vec<_>>());
    assert!(normalize_questions(&six)
        .unwrap_err()
        .message()
        .contains("at most 5"));

    let at_limit = "é".repeat(MAX_CHOICE_CHARS);
    let over_limit = "é".repeat(MAX_CHOICE_CHARS + 1);
    let accepted = normalize_questions(&json!([{"question": "Pick", "choices": [at_limit]}]))
        .expect("8000 characters fit");
    assert_eq!(
        accepted[0]
            .choices_offered
            .as_ref()
            .expect("choices are offered")[0]
            .chars()
            .count(),
        MAX_CHOICE_CHARS
    );
    let error =
        normalize_questions(&json!([{"question": "Pick", "choices": [over_limit]}])).unwrap_err();
    assert!(error.message().contains("8001 characters"));
}

#[test]
fn presentation_redacts_and_keeps_alike_choices_distinct() {
    let normalized = normalize_questions(&json!([{
        "question": "Pick a token",
        "choices": ["sk-live-aaaa1111", "sk-live-bbbb2222"]
    }]))
    .expect("question normalizes");
    let shown = present(&normalized, |_| "***".to_owned());
    assert_eq!(shown[0].question, "***");
    assert_eq!(
        shown[0].choices_offered,
        Some(vec!["***".to_owned(), "*** (2)".to_owned()])
    );
    assert_eq!(
        shown[0].choices,
        Some(vec!["*** (Recommended)".to_owned(), "*** (2)".to_owned()])
    );

    let reply = json!({
        "answers": {"q0": "*** (2)"},
        "outcome": "submitted"
    });
    let shaped =
        parsed(result_with_shown(&normalized, &shown, &reply).expect("redacted reply shapes"));
    assert_eq!(shaped["responses"][0]["question"], "Pick a token");
    assert_eq!(
        shaped["responses"][0]["choices_offered"],
        json!(["sk-live-aaaa1111", "sk-live-bbbb2222"])
    );
    assert_eq!(shaped["responses"][0]["user_response"], "sk-live-bbbb2222");
}

#[test]
fn control_plane_binds_the_normalized_batch_to_its_owner() {
    let normalized = normalized_pair();
    let prompt = control_prompt(&normalized);
    let mut plane = ControlPlane::new();
    let owner = plane
        .bind_session("profile-a", "session-1")
        .expect("owner binds");
    let other = plane
        .bind_session("profile-b", "session-1")
        .expect("other binds");
    let view = plane
        .request_clarify(&owner, prompt, 100, Some(10_000))
        .expect("clarify opens");

    assert_eq!(view.method, "clarify");
    let frame = view.frame().expect("frame encodes");
    assert_eq!(frame["params"]["questions"][0]["qid"], "q0");
    assert_eq!(
        frame["params"]["questions"][0]["choices"][0],
        "Rebase (Recommended)"
    );
    assert!(frame["params"].get("answers").is_none());

    let reply = json!({
        "answers": {"q0": "Rebase (Recommended)", "q1": null},
        "outcome": "submitted"
    });
    assert_eq!(
        plane.resolve_frame(&other, &response_frame(&view, reply.clone()), 100),
        Err(ControlError::Denied)
    );
    assert_eq!(
        plane.resolve_frame(&owner, &response_frame(&view, reply.clone()), 100),
        Ok(ControlState::Answered)
    );
    assert_eq!(
        plane.resolve_frame(&owner, &response_frame(&view, reply.clone()), 100),
        Err(ControlError::AlreadySettled)
    );

    let shaped = parsed(result(&normalized, &reply).expect("submitted reply shapes"));
    assert_eq!(
        shaped["responses"][0]["user_response"], "Rebase",
        "the presentation label never reaches the model"
    );
    assert_eq!(shaped["responses"][0]["status"], "answered");
    assert_eq!(shaped["responses"][1]["status"], "skipped");
    assert_eq!(shaped["responses"][1]["user_response"], Value::Null);

    let outcome = plane
        .outcome(&owner, &view.id, 100)
        .expect("outcome is readable")
        .expect("control is settled");
    let debug = format!("{outcome:?}");
    assert!(!debug.contains("Rebase"));
    assert!(!debug.contains("answered"));
    let status = serde_json::to_string(&plane.status(&owner, &view.id, 100).unwrap())
        .expect("view serializes");
    assert!(!status.contains("\"answers\""));
    assert!(!status.contains("\"user_response\""));
    assert!(!status.contains("\"outcome\""));
}

#[test]
fn timeout_and_cancel_never_fabricate_an_answer() {
    let normalized = normalized_pair();
    let mut plane = ControlPlane::new();
    let owner = plane
        .bind_session("profile-a", "session-1")
        .expect("owner binds");

    let timed_out = plane
        .request_clarify(&owner, control_prompt(&normalized), 100, Some(10))
        .expect("clarify opens");
    assert_eq!(
        plane.resolve_frame(
            &owner,
            &response_frame(&timed_out, json!({"outcome": "timed_out"})),
            100
        ),
        Ok(ControlState::Expired)
    );
    assert_eq!(
        plane.status(&owner, &timed_out.id, 110).unwrap().state,
        ControlState::Expired
    );
    let timeout_reply = json!({
        "answers": {"q0": "Rebase"},
        "outcome": "timed_out",
        "notice": "no reply"
    });
    let shaped = parsed(result(&normalized, &timeout_reply).expect("timeout reply shapes"));
    assert_eq!(shaped["outcome"], "timed_out");
    assert_eq!(shaped["notice"], "no reply");
    assert_eq!(shaped["responses"][0]["status"], "answered");
    assert_eq!(shaped["responses"][1]["status"], "unanswered");
    assert_eq!(shaped["responses"][1]["user_response"], Value::Null);

    let cancelled = plane
        .request_clarify(&owner, control_prompt(&normalized), 100, None)
        .expect("clarify opens");
    assert_eq!(
        plane.resolve_frame(&owner, &response_frame(&cancelled, json!({})), 100),
        Ok(ControlState::Cancelled)
    );
    let cancel_reply = json!({
        "answers": {"q0": "Rebase"},
        "outcome": "cancelled"
    });
    let shaped = parsed(result(&normalized, &cancel_reply).expect("cancel reply shapes"));
    assert_eq!(shaped["outcome"], "cancelled");
    assert_eq!(shaped["responses"][0]["status"], "answered");
    assert_eq!(shaped["responses"][1]["status"], "unanswered");
}

#[test]
fn malformed_and_foreign_answers_fail_closed() {
    let normalized = normalized_pair();
    let mut plane = ControlPlane::new();
    let owner = plane
        .bind_session("profile-a", "session-1")
        .expect("owner binds");
    let other = plane
        .bind_session("profile-b", "session-1")
        .expect("other binds");
    let view = plane
        .request_clarify(&owner, control_prompt(&normalized), 100, None)
        .expect("clarify opens");

    for (frame, expected) in [
        (
            json!({
                "id": view.id.clone(),
                "result": {"answers": {"q0": "A", "q1": null, "q9": "x"}, "outcome": "submitted"}
            }),
            ControlError::UnknownQuestion,
        ),
        (
            json!({
                "id": view.id.clone(),
                "result": {"answers": {"q0": 3, "q1": null}, "outcome": "submitted"}
            }),
            ControlError::InvalidPayload,
        ),
        (
            json!({
                "id": view.id.clone(),
                "result": {"answers": {"q0": "A", "q1": null}, "outcome": "bogus"}
            }),
            ControlError::InvalidPayload,
        ),
        (
            json!({"id": view.id.clone(), "result": {"answers": {"q0": "A"}}}),
            ControlError::InvalidPayload,
        ),
    ] {
        assert_eq!(
            plane.resolve_frame(&owner, &frame, 100),
            Err(expected),
            "frame must fail closed"
        );
        assert_eq!(
            plane.status(&owner, &view.id, 100).unwrap().state,
            ControlState::Pending,
            "a rejected frame must not settle the control"
        );
    }
    assert_eq!(
        plane.resolve_frame(
            &other,
            &response_frame(
                &view,
                json!({"answers": {"q0": "A", "q1": null}, "outcome": "submitted"})
            ),
            100
        ),
        Err(ControlError::Denied)
    );

    for reply in [
        json!({}),
        json!({"answers": {}, "outcome": "bogus"}),
        json!({"answers": {"q9": "x"}, "outcome": "submitted"}),
        json!({"answers": {"q0": 3, "q1": null}, "outcome": "submitted"}),
        json!({"answers": [], "outcome": "submitted"}),
        json!({"answers": {}, "outcome": "submitted", "notice": 3}),
    ] {
        assert!(
            result(&normalized, &reply).is_err(),
            "malformed reply must fail closed: {reply}"
        );
    }
    let shown = present(&normalized, |_| "***".to_owned());
    assert!(result_with_shown(&normalized, &shown[..1], &timeout_reply()).is_err());
}

fn timeout_reply() -> Value {
    json!({"answers": {}, "outcome": "timed_out"})
}

#[test]
fn a_valid_call_without_a_callback_returns_only_the_unavailable_error() {
    let arguments = json!({
        "questions": [{"question": "Proceed?", "choices": ["yes", "no"]}]
    });
    assert_eq!(
        dispatch_unavailable(&arguments),
        ClarifyError::unavailable()
    );
    assert_eq!(dispatch_unavailable(&arguments).message(), UNAVAILABLE);
    assert!(!dispatch_unavailable(&arguments)
        .message()
        .contains("responses"));
    assert!(normalize_arguments(&arguments).is_ok());
    assert!(OUTCOMES.contains(&"undelivered"));
}

#[test]
fn malformed_arguments_fail_before_the_no_callback_error() {
    for arguments in [
        json!({}),
        json!({"questions": []}),
        json!({"questions": [{"question": "   "}]}),
        json!({"questions": [{"question": "Pick", "choices": ["", "   "]}]}),
    ] {
        let error = dispatch_unavailable(&arguments);
        assert_ne!(
            error.message(),
            UNAVAILABLE,
            "arguments must validate first"
        );
        assert!(!error.message().contains("responses"));
    }
    assert!(normalize_arguments(&json!({"questions": {"question": "Q?"}})).is_err());
}
