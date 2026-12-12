//! Contract tests for the `setup_beat` refusal lane.
//!
//! The pinned oracle implements onboarding inline in the agent loop; a bare
//! registry dispatch has no session record or desktop card callback. These
//! witnesses pin the exact schema surface and prove the handler fails closed
//! instead of fabricating a card or an answer.

use hermes_agent_rs::tools::{
    oracle_tool, CatalogueClass, DispatchRequest, DispatchStatus, OracleRoute, ToolErrorCode,
    ToolRuntime,
};
use serde_json::{json, Value};

const DESCRIPTION: &str = "Run the first-run onboarding in this chat. Shows the card for a beat and waits for the user, then returns their answer and what to do next. beat=next shows the next beat. Pass value to record an answer they gave in words, skip to record that they skipped a beat. The build card needs options: your picks from the list its reminder gives. beat=done ends onboarding after the first build is shown and its close card is answered. Nothing here ends it early: a user who wants to stop presses Skip setup.";

fn definition(runtime: &ToolRuntime) -> Value {
    runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "setup_beat")
        .expect("setup_beat definition is served")
}

fn call(runtime: &ToolRuntime, arguments: Value) -> (DispatchStatus, Option<ToolErrorCode>, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new("setup_beat", &arguments.to_string()));
    let body = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, outcome.code, body)
}

#[test]
fn setup_beat_schema_matches_the_pinned_oracle() {
    let runtime = ToolRuntime::production();
    let function = definition(&runtime)["function"].clone();
    assert_eq!(function["name"], "setup_beat");
    assert_eq!(function["description"], DESCRIPTION);
    assert_eq!(function["parameters"]["required"], json!(["beat"]));
    assert_eq!(function["parameters"]["additionalProperties"], false);
    let properties = &function["parameters"]["properties"];
    assert_eq!(
        properties["beat"]["enum"],
        json!([
            "next",
            "name",
            "theme",
            "layout",
            "connectors",
            "plugins",
            "tour",
            "build",
            "done"
        ])
    );
    assert_eq!(properties["options"]["type"], "array");
    assert_eq!(
        properties["options"]["items"]["required"],
        json!(["id", "label"])
    );
    assert_eq!(
        properties["options"]["items"]["properties"]["label"]["maxLength"],
        32
    );
}

#[test]
fn catalogue_marks_setup_beat_as_host_unavailable() {
    let entry = oracle_tool("setup_beat").expect("setup_beat is catalogued");
    assert_eq!(entry.toolset, "onboarding");
    assert_eq!(entry.required, &["beat"]);
    assert_eq!(entry.class, CatalogueClass::ContractCompleteHostUnavailable);
    assert_eq!(entry.oracle_route, OracleRoute::Registry);
}

#[test]
fn setup_beat_fails_closed_without_onboarding_context() {
    let runtime = ToolRuntime::production();
    let (status, code, body) = call(&runtime, json!({"beat": "next"}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::UnsupportedHost));
    assert_eq!(body["code"], "unsupported_host");
    assert!(body["error"]
        .as_str()
        .expect("error")
        .contains("onboarding agent loop"));
    assert!(!body.to_string().contains("reminder"));
}

#[test]
fn setup_beat_rejects_unknown_beats_and_arguments_before_any_effect() {
    let runtime = ToolRuntime::production();
    let (status, code, _) = call(&runtime, json!({"beat": "unknown"}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::ArgumentRange));

    let (status, code, _) = call(&runtime, json!({"beat": "next", "unexpected": true}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::UnknownArgument));

    let (status, code, _) = call(&runtime, json!({}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::MissingArgument));
}
