use std::collections::BTreeMap;

use hermes_transport::provider_wire::{
    canonical_json, redacted_canonical_json, ApiMode, JsonValue, ProviderError, ProviderMessage,
    ProviderRequest, ProviderResponse, ProviderToolCall, ProviderToolResult, ProviderUsage,
    ToolDefinition, WireError,
};
use hermes_transport::stream_events::{
    validate_event_order, StreamEvent, StreamEventBuilder, ToolEventPhase,
};

#[test]
fn canonical_json_sorts_keys_and_preserves_provider_extensions() {
    let mut extensions = BTreeMap::new();
    extensions.insert("zeta_flag".to_string(), JsonValue::Bool(true));
    extensions.insert(
        "alpha_flag".to_string(),
        JsonValue::String("synthetic".to_string()),
    );

    let request = ProviderRequest::new(
        ApiMode::ChatCompletions,
        "synthetic-model",
        vec![ProviderMessage::user("hello")],
    )
    .with_tools(vec![ToolDefinition::new(
        "terminal",
        JsonValue::Object(BTreeMap::from([(
            "type".to_string(),
            JsonValue::String("object".to_string()),
        )])),
    )])
    .with_extension_map(extensions);

    let encoded = canonical_json(&request).expect("canonical JSON");
    assert_eq!(
        encoded,
        "{\"alpha_flag\":\"synthetic\",\"api_mode\":\"chat_completions\",\"messages\":[{\"content\":\"hello\",\"role\":\"user\"}],\"model\":\"synthetic-model\",\"tools\":[{\"name\":\"terminal\",\"parameters\":{\"type\":\"object\"}}],\"zeta_flag\":true}"
    );
}

#[test]
fn tool_result_round_trips_through_a_provider_message() {
    let mut extensions = BTreeMap::new();
    extensions.insert(
        "vendor_result".to_string(),
        JsonValue::Object(BTreeMap::from([(
            "trace".to_string(),
            JsonValue::String("synthetic-trace".to_string()),
        )])),
    );
    let result = ProviderToolResult::new("call-1", JsonValue::String("result text".to_string()))
        .with_tool_name("terminal")
        .with_error(true)
        .with_extension_map(extensions);

    let message = result.to_message();
    let decoded = ProviderToolResult::from_message(&message).expect("tool result message");
    assert_eq!(decoded, result);

    let call = ProviderToolCall::new(
        "call-1",
        "terminal",
        JsonValue::Object(BTreeMap::from([(
            "command".to_string(),
            JsonValue::String("pwd".to_string()),
        )])),
    );
    let projected = hermes_transport::provider_wire::project_tool_round(&call, &result)
        .expect("tool projection");
    assert_eq!(projected, vec![call_message(&call), message]);
}

fn call_message(call: &ProviderToolCall) -> ProviderMessage {
    ProviderMessage::assistant_with_tool_calls(vec![call.clone()])
}

#[test]
fn stream_builder_assigns_order_and_correlation_ids() {
    let mut builder = StreamEventBuilder::new("turn-42").expect("correlation id");
    let events = vec![
        builder.text("hello"),
        builder.tool("call-1", "terminal", ToolEventPhase::Started, None),
        builder.progress("running", Some(1), Some(2)),
        builder.tool(
            "call-1",
            "terminal",
            ToolEventPhase::Finished,
            Some(JsonValue::String("ok".to_string())),
        ),
        builder.stop("completed"),
    ];

    assert_eq!(
        events.iter().map(StreamEvent::sequence).collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );
    assert!(validate_event_order(&events).is_ok());
    assert!(events
        .iter()
        .all(|event| event.correlation_id() == "turn-42"));
}

#[test]
fn large_numeric_literals_round_trip_without_precision_loss() {
    let literal = "90071992547409931234567890.123456789e+10";
    let request = ProviderRequest::new(
        ApiMode::Responses,
        "synthetic-model",
        vec![ProviderMessage::user("hello")],
    )
    .with_extension("large_number", JsonValue::Number(literal.to_string()));

    let encoded = canonical_json(&request).expect("canonical JSON");
    assert!(encoded.contains(literal));
    let decoded: ProviderRequest = serde_json::from_str(&encoded).expect("wire round-trip");
    assert_eq!(
        decoded.extensions.get("large_number"),
        Some(&JsonValue::Number(literal.to_string()))
    );
}

#[test]
fn raw_value_reserved_key_remains_an_object_key() {
    let encoded = r#"{"$serde_json::private::RawValue":"123"}"#;
    let decoded: JsonValue = serde_json::from_str(encoded).expect("reserved-key object");
    assert_eq!(
        decoded,
        JsonValue::Object(BTreeMap::from([(
            "$serde_json::private::RawValue".to_string(),
            JsonValue::String("123".to_string()),
        )]))
    );
}

#[test]
fn malformed_payloads_fail_closed() {
    let invalid_request = ProviderRequest::new(ApiMode::ChatCompletions, "", vec![]);
    assert!(matches!(
        invalid_request.validate(),
        Err(WireError::Invalid(_))
    ));

    let call = ProviderToolCall::new("call-1", "terminal", JsonValue::Null);
    let result = ProviderToolResult::new("other-call", JsonValue::Null);
    let messages = vec![
        ProviderMessage::assistant_with_tool_calls(vec![call]),
        result.to_message(),
    ];
    assert!(matches!(
        ProviderRequest::new(ApiMode::Responses, "synthetic-model", messages).validate(),
        Err(WireError::Invalid(_))
    ));

    let mut builder = StreamEventBuilder::new("turn-42").expect("correlation id");
    let first = builder.text("one");
    let mut second = builder.text("two");
    second.set_sequence_for_test(9);
    assert!(validate_event_order(&[first, second]).is_err());

    let malformed_number = ProviderRequest::new(ApiMode::Responses, "synthetic-model", vec![])
        .with_extension("bad_number", JsonValue::Number("not-json".to_string()));
    assert!(matches!(
        canonical_json(&malformed_number),
        Err(WireError::Serialization(_))
    ));
}

#[test]
fn response_envelope_keeps_usage_error_and_projection_fields() {
    let mut response = ProviderResponse::success(
        ApiMode::Responses,
        "synthetic-model",
        vec![ProviderMessage::assistant("done")],
    );
    response.usage = Some(ProviderUsage::new(3, 5));
    response.extensions.insert(
        "provider_trace".to_string(),
        JsonValue::String("trace-1".to_string()),
    );
    let encoded = canonical_json(&response).expect("response JSON");
    assert!(encoded.contains("\"input_tokens\":3"));
    assert!(encoded.contains("\"output_tokens\":5"));
    assert!(encoded.contains("\"provider_trace\":\"trace-1\""));
    assert_eq!(response.project_messages().expect("projection").len(), 1);

    let failure =
        ProviderResponse::failure(ApiMode::Messages, ProviderError::new("synthetic failure"));
    let failure_json = canonical_json(&failure).expect("error JSON");
    assert!(failure_json.contains("\"message\":\"synthetic failure\""));
    assert!(failure.validate().is_ok());
}

#[test]
fn redaction_uses_placeholder_without_dropping_other_extensions() {
    let request = ProviderRequest::new(
        ApiMode::Custom("vendor_mode".to_string()),
        "synthetic-model",
        vec![ProviderMessage::user("hello")],
    )
    .with_extension("api_key", JsonValue::String("synthetic-secret".to_string()))
    .with_extension(
        "vendor_option",
        JsonValue::String("preserve-me".to_string()),
    );

    let redacted = redacted_canonical_json(&request).expect("redacted canonical JSON");
    assert!(redacted.contains("[REDACTED]"));
    assert!(redacted.contains("preserve-me"));
    assert!(!redacted.contains("synthetic-secret"));
}
