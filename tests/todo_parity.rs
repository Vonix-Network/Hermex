//! Differential witnesses for the first oracle-named parity tool.
//!
//! `tests/fixtures/todo_list_oracle.json` was captured by running the pinned
//! v1.0.2 oracle's `tools/todo_tool.py` handlers in a fresh `TodoStore`; the
//! test never executes or imports the oracle. Every assertion enters through
//! the exported `ToolRuntime::dispatch` production path.

use hermes_agent_rs::tools::{
    production_registry, CancelToken, DispatchRequest, DispatchStatus, PropertySchema, Scope,
    ToolContext, ToolError, ToolErrorCode, ToolRuntime, ToolSchema, ORACLE_COMMIT, ORACLE_TAG,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const FIXTURE: &str = include_str!("fixtures/todo_list_oracle.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("oracle fixture is valid JSON")
}

fn todo_definition(runtime: &ToolRuntime) -> Value {
    runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "todo_list")
        .expect("todo_list definition is served")
}

fn dispatch_json(
    runtime: &ToolRuntime,
    arguments: &Value,
) -> (hermes_agent_rs::tools::DispatchOutcome, Value) {
    let raw = serde_json::to_string(arguments).expect("test arguments serialize");
    let outcome = runtime.dispatch(DispatchRequest::new("todo_list", &raw));
    let parsed = serde_json::from_str(&outcome.content).expect("tool result is JSON");
    (outcome, parsed)
}

#[test]
fn todo_schema_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    assert_eq!(fixture["oracle"]["tag"], ORACLE_TAG);
    assert_eq!(fixture["oracle"]["commit"], ORACLE_COMMIT);
    let oracle = &fixture["oracle"]["schema"];

    let runtime = ToolRuntime::production();
    let definition = todo_definition(&runtime);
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
    // This runtime's fail-closed wrapper is stricter than the oracle's
    // warn-and-run argument check; the declared schema itself is identical.
    assert_eq!(function["parameters"]["additionalProperties"], false);
    assert_eq!(definition["type"], "function");
}

#[test]
fn todo_handler_matches_the_pinned_oracle_fixture() {
    let fixture = fixture();
    for case in fixture["cases"]
        .as_array()
        .expect("fixture cases are an array")
    {
        let name = case["name"].as_str().expect("case name");
        let runtime = ToolRuntime::production();
        for step in case["steps"].as_array().expect("case steps are an array") {
            let (outcome, actual) = dispatch_json(&runtime, &step["arguments"]);
            let expected = &step["result"];
            if let Some(expected_error) = expected.get("error") {
                assert_eq!(
                    outcome.status,
                    DispatchStatus::Failed,
                    "case {name}: expected a handler error"
                );
                assert_eq!(
                    outcome.code,
                    Some(ToolErrorCode::HandlerError),
                    "case {name}"
                );
                assert_eq!(
                    actual["error"].as_str(),
                    expected_error.as_str(),
                    "case {name}"
                );
            } else {
                assert_eq!(
                    outcome.status,
                    DispatchStatus::Ok,
                    "case {name}: unexpected error {}",
                    outcome.content
                );
                assert_eq!(&actual, expected, "case {name}");
            }
        }
    }
}

#[test]
fn invalid_input_is_rejected_before_the_store_mutates() {
    let runtime = ToolRuntime::production();
    for arguments in [
        json!({"todos": {"id": "1", "content": "x", "status": "pending"}}),
        json!({"todos": "not-a-list"}),
        json!({"todos": null}),
        json!({"merge": "yes"}),
        json!({"unexpected": true}),
    ] {
        let raw = serde_json::to_string(&arguments).unwrap();
        let outcome = runtime.dispatch(DispatchRequest::new("todo_list", &raw));
        assert_eq!(
            outcome.status,
            DispatchStatus::Rejected,
            "arguments {arguments}"
        );
        assert!(
            matches!(
                outcome.code,
                Some(ToolErrorCode::ArgumentType) | Some(ToolErrorCode::UnknownArgument)
            ),
            "arguments {arguments}: unexpected code {:?}",
            outcome.code
        );
    }
    let malformed = runtime.dispatch(DispatchRequest::new("todo_list", "not-json"));
    assert_eq!(malformed.status, DispatchStatus::Rejected);
    assert_eq!(malformed.code, Some(ToolErrorCode::InvalidArguments));

    let (outcome, content) = dispatch_json(&runtime, &json!({}));
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert_eq!(content["revision"], 0);
    assert_eq!(content["todos"], json!([]));
}

#[test]
fn schema_gating_never_invokes_the_handler() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let mut registry = production_registry();
    registry
        .register(
            "instrumented_todo",
            "test-only handler counter",
            ToolSchema::new().property("todos", PropertySchema::object_array(Vec::new(), &[])),
            &[Scope::Local],
            move |_context: &ToolContext, _arguments: &Value| -> Result<Value, ToolError> {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"ok": true}))
            },
        )
        .expect("instrumented tool registers");
    let runtime = ToolRuntime::from_registry(registry).expect("instrumented runtime");

    let invalid = runtime.dispatch(DispatchRequest::new(
        "instrumented_todo",
        r#"{"todos":"not-an-array"}"#,
    ));
    assert_eq!(invalid.status, DispatchStatus::Rejected);
    assert_eq!(invalid.code, Some(ToolErrorCode::ArgumentType));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let valid = runtime.dispatch(DispatchRequest::new("instrumented_todo", r#"{"todos":[]}"#));
    assert_eq!(valid.status, DispatchStatus::Ok);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_and_redaction_keep_the_runtime_boundary() {
    let runtime = ToolRuntime::production();
    let token = CancelToken::new();
    token.cancel();
    let cancelled = runtime.dispatch(
        DispatchRequest::new(
            "todo_list",
            r#"{"todos":[{"id":"1","content":"x","status":"pending"}]}"#,
        )
        .cancel(token),
    );
    assert_eq!(cancelled.status, DispatchStatus::Cancelled);
    assert_eq!(cancelled.code, Some(ToolErrorCode::Cancelled));
    let (outcome, content) = dispatch_json(&runtime, &json!({}));
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert_eq!(content["revision"], 0, "cancelled write must not mutate");

    let (outcome, content) = dispatch_json(
        &runtime,
        &json!({"todos": [
            {"id": "secret", "content": "token sk-abcdefghijklmnopqrstuvwxyz", "status": "pending"}
        ]}),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert!(outcome.redacted);
    let rendered = serde_json::to_string(&content).unwrap();
    assert!(rendered.contains("[REDACTED]"));
    assert!(!rendered.contains("sk-abcdefghijklmnopqrstuvwxyz"));
}
