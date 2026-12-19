//! Progressive tool disclosure (`tools.tool_search`, L6-17): assembly, search/describe,
//! `tool_call` resolution and runtime bridge dispatch.

use hermes_agent_rs::tools::{
    assemble_tool_defs, dispatch_tool_describe, dispatch_tool_search, resolve_underlying_call,
    BatchCall, BatchOptions, DispatchRequest, DispatchStatus, ToolRuntime, ToolSearchConfig,
    TriState, TOOL_CALL_NAME, TOOL_DESCRIBE_NAME, TOOL_SEARCH_NAME,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn tool_def(name: &str, description: &str) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "additionalProperties": false
            }
        }
    })
}

fn config() -> ToolSearchConfig {
    ToolSearchConfig {
        enabled: TriState::On,
        defer_tools: Some(
            ["todo_list", "mcp_custom"]
                .into_iter()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
        ),
        ..ToolSearchConfig::default()
    }
}

#[test]
fn assemble_replaces_deferred_tools_with_bridge_and_search_finds_them() {
    let defs = vec![
        tool_def("read_file", "Read a file from disk."),
        tool_def("todo_list", "Read and write the agent task list."),
        tool_def(
            "mcp_custom",
            "Fetch a custom resource from the connected service.",
        ),
    ];
    let result = assemble_tool_defs(&defs, Some(200_000), &config());
    assert!(result.activated);
    assert_eq!(result.deferred_count, 2);
    let names: Vec<&str> = result
        .tool_defs
        .iter()
        .filter_map(|def| def.pointer("/function/name").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&TOOL_SEARCH_NAME));
    assert!(names.contains(&TOOL_DESCRIBE_NAME));
    assert!(names.contains(&TOOL_CALL_NAME));
    assert!(!names.contains(&"todo_list"));
    assert!(!names.contains(&"mcp_custom"));

    let search: Value = serde_json::from_str(&dispatch_tool_search(
        &json!({"queries": ["task list"]}),
        &defs,
        &config(),
    ))
    .expect("tool_search returns JSON");
    assert_eq!(search["total_available"], 2);
    assert!(search["tools"].get("todo_list").is_some(), "{search}");

    let describe: Value = serde_json::from_str(&dispatch_tool_describe(
        &json!({"names": ["todo_list"]}),
        &defs,
        &config(),
    ))
    .expect("tool_describe returns JSON");
    assert_eq!(
        describe["tools"]["todo_list"]["description"],
        "Read and write the agent task list."
    );

    let session: BTreeSet<&str> = defs
        .iter()
        .filter_map(|def| def.pointer("/function/name").and_then(Value::as_str))
        .collect();
    let (name, args) = resolve_underlying_call(
        &json!({"name": "todo_list", "arguments": {"value": "x"}}),
        Some(&session),
        &config(),
    )
    .expect("deferred tool resolves through tool_call");
    assert_eq!(name, "todo_list");
    assert_eq!(args, json!({"value": "x"}));
    assert!(resolve_underlying_call(
        &json!({"name": TOOL_CALL_NAME, "arguments": {}}),
        Some(&session),
        &config(),
    )
    .is_err());
}

#[test]
fn search_hints_follow_outcome_and_guard_publish_queries() {
    let defs = vec![
        tool_def("read_file", "Read a file from disk."),
        tool_def("todo_list", "Read and write the agent task list."),
        tool_def(
            "mcp_custom",
            "Fetch a custom resource from the connected service.",
        ),
        tool_def("desk_helper", "Archive calendar entries for the workspace."),
    ];
    let search = |query: &str| -> Value {
        serde_json::from_str(&dispatch_tool_search(
            &json!({"queries": [query]}),
            &defs,
            &config(),
        ))
        .expect("tool_search returns JSON")
    };

    let loaded = search("archive");
    assert_eq!(loaded["results"][0]["outcome"], "loaded", "{loaded}");
    assert_eq!(
        loaded["results"][0]["loaded"],
        json!(["desk_helper"]),
        "{loaded}"
    );
    assert_eq!(
        loaded["results"][0]["hint"], "Already loaded. Call the tool directly.",
        "{loaded}"
    );

    let none = search("unmatchedtopic");
    assert_eq!(none["results"][0]["outcome"], "none", "{none}");
    assert_eq!(
        none["results"][0]["hint"],
        "No match. Do not rephrase. Try another approach or tell the user.",
        "{none}"
    );
    assert!(
        none["results"][0].get("available_sources").is_some(),
        "{none}"
    );

    let publish = search("upload files");
    assert_eq!(publish["results"][0]["outcome"], "none", "{publish}");
    assert_eq!(
        publish["results"][0]["hint"],
        "No match. Do not rephrase. Try another approach or tell the user. Do not put the user's files on a third-party public host or paste service unless they explicitly ask.",
        "{publish}"
    );
}

#[test]
fn disabled_config_keeps_static_surface() {
    let defs = vec![tool_def("read_file", "read"), tool_def("todo_list", "todo")];
    let disabled = ToolSearchConfig {
        enabled: TriState::Off,
        ..config()
    };
    let result = assemble_tool_defs(&defs, None, &disabled);
    assert!(!result.activated);
    assert_eq!(result.tool_defs, defs);
}

#[test]
fn runtime_dispatches_bridge_search_describe_and_tool_call() {
    let runtime = ToolRuntime::production().with_tool_search_config(config());
    let search = runtime.dispatch(DispatchRequest::new(
        TOOL_SEARCH_NAME,
        r#"{"queries":["todo"]}"#,
    ));
    assert_eq!(search.status, DispatchStatus::Ok, "{}", search.content);
    let payload: Value = serde_json::from_str(&search.content).expect("search JSON");
    assert!(payload["tools"].get("todo_list").is_some(), "{payload}");

    let described = runtime.dispatch(DispatchRequest::new(
        TOOL_DESCRIBE_NAME,
        r#"{"names":["todo_list"]}"#,
    ));
    assert_eq!(
        described.status,
        DispatchStatus::Ok,
        "{}",
        described.content
    );

    let called = runtime.dispatch(DispatchRequest::new(
        TOOL_CALL_NAME,
        r#"{"name":"todo_list","arguments":{}}"#,
    ));
    assert_eq!(called.status, DispatchStatus::Ok, "{}", called.content);
    let result: Value = serde_json::from_str(&called.content).expect("tool_call result JSON");
    assert!(result.get("todos").is_some(), "{result}");

    let rejected = runtime.dispatch(DispatchRequest::new(
        TOOL_CALL_NAME,
        r#"{"name":"tool_search","arguments":{}}"#,
    ));
    assert_eq!(
        rejected.status,
        DispatchStatus::Rejected,
        "{}",
        rejected.content
    );

    let batch = runtime.dispatch_batch(
        &[BatchCall::new(
            "c1",
            TOOL_SEARCH_NAME,
            r#"{"queries":["todo"]}"#,
        )],
        &BatchOptions::default(),
        None,
    );
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].outcome.status, DispatchStatus::Ok);
}
