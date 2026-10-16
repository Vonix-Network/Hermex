use hermes_core::provider_contract::{
    ProviderMessage, ProviderRequest, ProviderResponse, ProviderRole, ProviderToolCallProjection,
    ProviderToolDefinition,
};
use hermes_core::tool_contract::{
    canonical_json, ResultMetadata, ToolCall, ToolDefinition, ToolError, ToolResult,
    MAX_JSON_DEPTH, MAX_TEXT_CHARS,
};
use serde_json::json;

#[test]
fn tool_contract_round_trips_and_preserves_result_metadata() {
    let definition = ToolDefinition::new(
        "read_file",
        "Read a bounded UTF-8 file",
        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    )
    .unwrap();
    let call = ToolCall::new("call-42", "read_file", json!({"path": "notes.md"})).unwrap();
    let result = ToolResult::success(
        "call-42",
        "contents",
        ResultMetadata {
            bytes: Some(8),
            duration_ms: Some(12),
            ..Default::default()
        },
    )
    .unwrap();

    let document = json!({
        "definition": definition,
        "call": call,
        "result": result,
    });
    let encoded = serde_json::to_string(&document).unwrap();
    let decoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();

    assert_eq!(decoded["call"]["id"], "call-42");
    assert_eq!(decoded["result"]["tool_call_id"], "call-42");
    assert_eq!(decoded["result"]["metadata"]["bytes"], 8);
}

#[test]
fn provider_projection_round_trip_preserves_role_and_tool_call_id() {
    let call = ToolCall::new("provider-call-7", "search_files", json!({"query": "rust"})).unwrap();
    let projection = ProviderToolCallProjection::from_tool_call(&call).unwrap();
    let assistant = ProviderMessage::assistant(Some("I will search".into()), vec![projection]);
    let request = ProviderRequest::new(
        Some("request-1".into()),
        Some("model-x".into()),
        vec![assistant.clone()],
        vec![ProviderToolDefinition::from(
            ToolDefinition::new("search_files", "Search files", json!({"type": "object"})).unwrap(),
        )],
    );
    let response = ProviderResponse::from_message(
        Some("response-1".into()),
        Some("model-x".into()),
        assistant,
        Some("tool_calls".into()),
    );

    let request_json = serde_json::to_string(&request).unwrap();
    let response_json = serde_json::to_string(&response).unwrap();
    let decoded_request: ProviderRequest = serde_json::from_str(&request_json).unwrap();
    let decoded_response: ProviderResponse = serde_json::from_str(&response_json).unwrap();

    assert_eq!(decoded_request.messages[0].role, ProviderRole::Assistant);
    let decoded_call = decoded_response.tool_calls().unwrap().remove(0);
    assert_eq!(decoded_call.id, "provider-call-7");
    assert_eq!(decoded_call.name, "search_files");
    assert_eq!(decoded_call.arguments, json!({"query": "rust"}));
}

#[test]
fn malformed_and_unknown_fields_are_rejected_by_policy() {
    let unknown_tool_field = r#"{"name":"x","description":"d","parameters":{},"extra":true}"#;
    assert!(serde_json::from_str::<ToolDefinition>(unknown_tool_field).is_err());

    let oversized = json!({
        "tool_call_id": "call-1",
        "content": "x".repeat(MAX_TEXT_CHARS + 1)
    });
    assert!(serde_json::from_value::<ToolResult>(oversized).is_err());

    let malformed_projection = json!({
        "id": "call-1",
        "type": "function",
        "function": {"name": "read_file", "arguments": "{not-json"}
    });
    let projection: ProviderToolCallProjection =
        serde_json::from_value(malformed_projection).unwrap();
    let error = projection.into_tool_call().unwrap_err();
    assert!(error.to_string().contains("malformed tool arguments"));
}

#[test]
fn canonical_json_is_deterministic_and_errors_remain_structured() {
    let first = json!({"z": 1, "a": {"y": true, "b": [3, 2, 1]}});
    let second = json!({"a": {"b": [3, 2, 1], "y": true}, "z": 1});
    assert_eq!(
        canonical_json(&first).unwrap(),
        canonical_json(&second).unwrap()
    );
    assert_eq!(
        canonical_json(&first).unwrap(),
        r#"{"a":{"b":[3,2,1],"y":true},"z":1}"#
    );

    let error = ToolError::new(
        "invalid_arguments",
        "argument object was not valid JSON",
        true,
    )
    .unwrap();
    let failed = ToolResult::failure(
        "call-9",
        error,
        ResultMetadata {
            truncated: true,
            original_chars: Some(MAX_TEXT_CHARS + 10),
            ..Default::default()
        },
    )
    .unwrap();
    let response = ProviderResponse::error(
        Some("response-9".into()),
        "bad_request",
        "provider rejected the tool call",
        false,
    )
    .unwrap();

    assert!(failed.is_error);
    assert_eq!(failed.tool_call_id, "call-9");
    assert_eq!(response.error.as_ref().unwrap().code, "bad_request");

    let tool_message = ProviderMessage::tool(failed.clone()).unwrap();
    let tool_message_json = serde_json::to_string(&tool_message).unwrap();
    let decoded_tool_message: ProviderMessage = serde_json::from_str(&tool_message_json).unwrap();
    let decoded_result = decoded_tool_message.into_tool_result().unwrap().unwrap();
    assert_eq!(
        decoded_result.error.as_ref().unwrap().code,
        "invalid_arguments"
    );
    assert!(decoded_result.is_error);
}

#[test]
fn arbitrary_json_contract_values_are_bounded() {
    let mut nested = json!(null);
    for _ in 0..=MAX_JSON_DEPTH {
        nested = json!([nested]);
    }
    assert!(ToolCall::new("call-depth", "tool", nested).is_err());

    let oversized = json!({"payload": "x".repeat(1_000_001)});
    assert!(ToolCall::new("call-size", "tool", oversized).is_err());

    let oversized_metadata = ResultMetadata {
        extensions: std::collections::BTreeMap::from([(
            "payload".to_string(),
            json!({"value": "x".repeat(1_000_001)}),
        )]),
        ..Default::default()
    };
    assert!(ToolResult::success("call-metadata", "ok", oversized_metadata).is_err());

    let oversized_wire = json!({
        "id": "call-size",
        "name": "tool",
        "arguments": {"payload": "x".repeat(1_000_001)}
    });
    assert!(serde_json::from_value::<ToolCall>(oversized_wire).is_err());
}
