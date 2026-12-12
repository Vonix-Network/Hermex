//! Differential witnesses for the bounded `process_manage` lane.
//!
//! `tests/fixtures/process_manage_oracle.json` records the pinned v1.0.2
//! oracle schema and the empty-registry result shape. The test never executes
//! or imports the oracle: every assertion enters through the exported
//! `ToolRuntime::dispatch` production path. Session-scoped actions are
//! intentionally unsupported here; their oracle behavior is recorded in the
//! fixture metadata but the candidate policy is the explicit
//! `not_implemented` refusal.

use hermes_agent_rs::tools::{
    oracle_tool, production_registry, CancelToken, CatalogueClass, DispatchLimits, DispatchOutcome,
    DispatchRequest, DispatchStatus, OracleRoute, Scope, ToolErrorCode, ToolRuntime, ORACLE_COMMIT,
    ORACLE_TAG,
};
use serde_json::{json, Value};
use std::time::Duration;

const FIXTURE: &str = include_str!("fixtures/process_manage_oracle.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("process_manage fixture is valid JSON")
}

fn process_definition(runtime: &ToolRuntime) -> Value {
    runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "process_manage")
        .expect("process_manage definition is served")
}

fn dispatch(runtime: &ToolRuntime, arguments: &Value) -> DispatchOutcome {
    let raw = serde_json::to_string(arguments).expect("test arguments serialize");
    runtime.dispatch(DispatchRequest::new("process_manage", &raw))
}

fn dispatch_json(runtime: &ToolRuntime, arguments: &Value) -> (DispatchOutcome, Value) {
    let outcome = dispatch(runtime, arguments);
    let parsed = serde_json::from_str(&outcome.content).expect("tool result is JSON");
    (outcome, parsed)
}

#[test]
fn process_schema_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    assert_eq!(fixture["oracle"]["tag"], ORACLE_TAG);
    assert_eq!(fixture["oracle"]["commit"], ORACLE_COMMIT);
    let oracle = &fixture["oracle"]["schema"];

    let runtime = ToolRuntime::production();
    let definition = process_definition(&runtime);
    let function = &definition["function"];
    assert_eq!(function["name"], oracle["name"]);
    assert_eq!(function["description"], oracle["description"]);
    assert_eq!(
        function["parameters"]["properties"],
        oracle["parameters"]["properties"]
    );
    assert_eq!(
        function["parameters"]["required"],
        oracle["parameters"]["required"]
    );
    // The runtime's fail-closed wrapper is stricter than the oracle's
    // warn-and-run argument check; the declared properties are identical.
    assert_eq!(function["parameters"]["additionalProperties"], false);
    assert_eq!(definition["type"], "function");
}

#[test]
fn list_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    for case in fixture["cases"]
        .as_array()
        .expect("fixture cases are an array")
    {
        let name = case["name"].as_str().expect("case name");
        let runtime = ToolRuntime::production();
        let (outcome, actual) = dispatch_json(&runtime, &case["arguments"]);
        assert_eq!(
            outcome.status,
            DispatchStatus::Ok,
            "case {name}: unexpected error {}",
            outcome.content
        );
        assert_eq!(outcome.code, None, "case {name}");
        assert!(!outcome.truncated, "case {name}");
        assert!(!outcome.redacted, "case {name}");
        assert_eq!(&actual, &case["result"], "case {name}");
    }
}

#[test]
fn every_unsupported_action_is_refused_with_not_implemented() {
    let fixture = fixture();
    let unsupported = &fixture["oracle"]["unsupported_actions"];
    let actions = unsupported["actions"]
        .as_array()
        .expect("unsupported actions are an array");
    assert_eq!(actions.len(), 8);
    let runtime = ToolRuntime::production();
    for action in actions {
        let action = action.as_str().expect("action name");
        let (outcome, parsed) = dispatch_json(
            &runtime,
            &json!({
                "action": action,
                "session_id": "proc_4dae56ca81f6",
                "data": "fixture input",
            }),
        );
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "action {action}: {}",
            outcome.content
        );
        assert_eq!(outcome.code, Some(ToolErrorCode::NotImplemented));
        assert_eq!(parsed["code"], "not_implemented");
        let error = parsed["error"].as_str().expect("error text");
        assert!(error.contains(action), "{error}");
        assert!(error.contains("supported: list"), "{error}");
        assert!(parsed.get("processes").is_none(), "action {action}");
    }
}

#[test]
fn malformed_arguments_are_rejected_before_handler_work() {
    let runtime = ToolRuntime::production();
    let cases = [
        (json!({}), ToolErrorCode::MissingArgument),
        (
            json!({"action": "not-an-action"}),
            ToolErrorCode::ArgumentRange,
        ),
        (json!({"action": 7}), ToolErrorCode::ArgumentType),
        (
            json!({"action": "list", "unexpected": true}),
            ToolErrorCode::UnknownArgument,
        ),
        (
            json!({"action": "wait", "timeout": 0}),
            ToolErrorCode::ArgumentRange,
        ),
        (
            json!({"action": "list", "acknowledge": "yes"}),
            ToolErrorCode::ArgumentType,
        ),
        (
            json!({"action": "list", "offset": "start"}),
            ToolErrorCode::ArgumentType,
        ),
    ];
    for (arguments, code) in cases {
        let outcome = dispatch(&runtime, &arguments);
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "arguments {arguments}: {}",
            outcome.content
        );
        assert_eq!(outcome.code, Some(code), "arguments {arguments}");
    }

    let outcome = runtime.dispatch(DispatchRequest::new("process_manage", "{"));
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::InvalidArguments));
}

#[test]
fn malformed_process_identifiers_are_refused() {
    let runtime = ToolRuntime::production();
    let long_identifier = "a".repeat(257);
    for session_id in [
        "",
        "../etc/passwd",
        "proc/4dae",
        "proc 4dae",
        "proc_4dae\n",
        long_identifier.as_str(),
    ] {
        let outcome = dispatch(
            &runtime,
            &json!({"action": "kill", "session_id": session_id}),
        );
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "session_id {session_id:?}: {}",
            outcome.content
        );
        assert_eq!(
            outcome.code,
            Some(ToolErrorCode::InvalidArguments),
            "session_id {session_id:?}"
        );
        assert!(
            outcome.content.contains("session_id must be"),
            "{}",
            outcome.content
        );
    }
}

#[test]
fn oversized_arguments_are_rejected_by_the_runtime_cap() {
    let limits = DispatchLimits::new(
        64,
        1024,
        Duration::from_millis(100),
        Duration::from_millis(200),
    )
    .expect("bounded test limits");
    let runtime = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("bounded runtime");
    let outcome = dispatch(
        &runtime,
        &json!({"action": "list", "session_id": "a".repeat(200)}),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));
}

#[test]
fn hosted_scope_is_refused_before_the_handler() {
    let runtime = ToolRuntime::production();
    let outcome = runtime.dispatch(
        DispatchRequest::new("process_manage", r#"{"action":"list"}"#).scope(Scope::Hosted),
    );
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::UnauthorizedScope));
    assert!(outcome.content.contains("not available in hosted scope"));
}

#[test]
fn pre_cancelled_dispatch_is_refused() {
    let runtime = ToolRuntime::production();
    let cancel = CancelToken::new();
    cancel.cancel();
    let outcome = runtime
        .dispatch(DispatchRequest::new("process_manage", r#"{"action":"list"}"#).cancel(cancel));
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
    assert_eq!(outcome.code, Some(ToolErrorCode::Cancelled));
}

#[test]
fn catalogue_and_registry_record_the_integrated_policy() {
    let entry = oracle_tool("process_manage").expect("process_manage is catalogued");
    assert_eq!(entry.toolset, "terminal");
    assert_eq!(entry.required, &["action"]);
    assert_eq!(entry.class, CatalogueClass::UserPathIntegrated);
    assert_eq!(entry.oracle_route, OracleRoute::Registry);

    let runtime = ToolRuntime::production();
    assert!(runtime.registry().contains("process_manage"));
    assert!(production_registry().contains("process_manage"));
}
