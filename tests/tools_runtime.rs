//! Production-path witnesses and negative controls for the tools/runtime lane.
//!
//! Every assertion goes through the exported `hermes_agent_rs::tools` surface:
//! catalogue data, the registry, or `ToolRuntime::dispatch`. No private helper
//! is called directly.

use hermes_agent_rs::tools::{
    catalogue_class_counts, gateway_registry_for_toolsets, oracle_tool, oracle_tools,
    production_registry, CancelToken, CatalogueClass, DispatchLimits, DispatchOutcome,
    DispatchRequest, DispatchStatus, OracleRoute, PropertySchema, RegistryError, Scope,
    ToolContext, ToolError, ToolErrorCode, ToolRuntime, ToolSchema, CLARIFY_TOOLSET,
    CODE_EXECUTION_TOOLSET, DEFAULT_MAX_RESULT_BYTES, DESKTOP_HOST_CONTRACT_TOOLS,
    EXTERNAL_CONTRACT_TOOLS, EXTERNAL_HOST_CONTRACT_TOOLS, ORACLE_COMMIT, ORACLE_TAG,
    ORACLE_TOOL_COUNT, PRODUCTION_IMPLEMENTED_ORACLE_TOOLS, PRODUCTION_PROBE_TOOLS,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn error_json(outcome: &DispatchOutcome) -> Value {
    serde_json::from_str(&outcome.content).expect("error outcome is JSON")
}

fn ok_json(outcome: &DispatchOutcome) -> Value {
    serde_json::from_str(&outcome.content).expect("success outcome is JSON")
}

fn ok_handler(_context: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    Ok(json!({"ok": true}))
}

#[test]
fn gateway_registry_is_capability_scoped_and_fails_closed() {
    let registry =
        gateway_registry_for_toolsets(&[CLARIFY_TOOLSET.to_owned()]).expect("clarify registry");
    let names = registry.names().collect::<Vec<_>>();
    assert_eq!(names, vec!["clarify"]);
    assert!(registry.get("clarify").unwrap().is_interactive());
    for disallowed in [
        "web_search",
        "web_extract",
        "jina_extract",
        "terminal",
        "process_manage",
        "read_file",
        "write_file",
        "cronjob_manage",
        "memory",
        "skills_list",
        "execute_code",
    ] {
        assert!(
            !registry.contains(disallowed),
            "{disallowed} must not be registered for a clarify-only capability"
        );
    }
    let definitions = registry.definitions();
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "clarify");

    let code = gateway_registry_for_toolsets(&[CODE_EXECUTION_TOOLSET.to_owned()])
        .expect("code_execution registry");
    assert_eq!(code.names().collect::<Vec<_>>(), vec!["execute_code"]);
    assert!(!code.contains("clarify"));
    assert!(!code.contains("read_file"));
    assert!(!code.contains("terminal"));
    assert!(!code.contains("web_search"));
    let code_definitions = code.definitions();
    assert_eq!(code_definitions.len(), 1);
    assert_eq!(code_definitions[0]["function"]["name"], "execute_code");
    let both = gateway_registry_for_toolsets(&[
        CLARIFY_TOOLSET.to_owned(),
        CODE_EXECUTION_TOOLSET.to_owned(),
    ])
    .expect("combined registry");
    assert_eq!(
        both.names().collect::<Vec<_>>(),
        vec!["clarify", "execute_code"]
    );

    match gateway_registry_for_toolsets(&["web".to_owned()]) {
        Err(RegistryError::UnsupportedToolset(toolset)) => assert_eq!(toolset, "web"),
        Err(other) => panic!("unknown capability must fail closed, got {other}"),
        Ok(_) => panic!("unknown capability must fail closed, but it was registered"),
    }
    let empty = gateway_registry_for_toolsets(&[]).expect("empty capability surface");
    assert_eq!(empty.names().count(), 0);
}

#[test]
fn oracle_catalogue_inventory_is_pinned_and_classified() {
    assert_eq!(ORACLE_TAG, "v1.0.2");
    assert_eq!(ORACLE_COMMIT.len(), 40);
    assert_eq!(ORACLE_TOOL_COUNT, 85);
    assert_eq!(oracle_tools().len(), ORACLE_TOOL_COUNT);

    let names = oracle_tools()
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(
        names.windows(2).all(|pair| pair[0] < pair[1]),
        "catalogue must stay sorted for binary lookup"
    );
    assert_eq!(
        names.iter().copied().collect::<BTreeSet<_>>().len(),
        ORACLE_TOOL_COUNT
    );

    let toolsets = oracle_tools()
        .iter()
        .map(|tool| tool.toolset)
        .collect::<BTreeSet<_>>();
    assert_eq!(toolsets.len(), 31);
    assert!(toolsets.contains("mobile_device"));
    assert!(toolsets.contains("kanban"));
    assert!(toolsets.contains("file"));

    let agent_loop = oracle_tools()
        .iter()
        .filter(|tool| tool.oracle_route == OracleRoute::AgentLoop)
        .map(|tool| tool.name)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        agent_loop,
        ["delegate_task", "memory", "session_search", "todo_list"]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );

    assert_eq!(catalogue_class_counts().get("catalog_only"), Some(&1));
    assert_eq!(catalogue_class_counts().get("dispatchable"), Some(&1));
    assert_eq!(
        catalogue_class_counts().get("user_path_integrated"),
        Some(&41)
    );
    assert_eq!(
        catalogue_class_counts().get("contract_complete_host_unavailable"),
        Some(&18)
    );
    assert_eq!(
        catalogue_class_counts().get("contract_complete_external_unavailable"),
        Some(&24)
    );
    assert_eq!(
        oracle_tool("execute_code").expect("execute_code").class,
        CatalogueClass::Dispatchable
    );
    let mut implemented = PRODUCTION_IMPLEMENTED_ORACLE_TOOLS.to_vec();
    implemented.push("execute_code");
    implemented.extend_from_slice(DESKTOP_HOST_CONTRACT_TOOLS);
    implemented.extend_from_slice(EXTERNAL_HOST_CONTRACT_TOOLS);
    implemented.extend_from_slice(EXTERNAL_CONTRACT_TOOLS);
    implemented.sort_unstable();
    let mut classified = oracle_tools()
        .iter()
        .filter(|tool| tool.class != CatalogueClass::CatalogOnly)
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    classified.sort_unstable();
    assert_eq!(classified, implemented);
    // Every non-catalog-only oracle tool is registered: the user-path set,
    // desktop host-contract set, and external-host integration set.
    let registered_oracle: Vec<&str> = oracle_tools()
        .iter()
        .filter(|tool| tool.class != CatalogueClass::CatalogOnly)
        .map(|tool| tool.name)
        .collect();
    let mut expected_oracle = PRODUCTION_IMPLEMENTED_ORACLE_TOOLS.to_vec();
    expected_oracle.push("execute_code");
    expected_oracle.extend(DESKTOP_HOST_CONTRACT_TOOLS.iter().copied());
    expected_oracle.extend(EXTERNAL_HOST_CONTRACT_TOOLS.iter().copied());
    expected_oracle.extend(EXTERNAL_CONTRACT_TOOLS.iter().copied());
    expected_oracle.sort_unstable();
    let mut registered_sorted = registered_oracle.clone();
    registered_sorted.sort_unstable();
    assert_eq!(registered_sorted, expected_oracle);

    let read_file = oracle_tool("read_file").expect("read_file is catalogued");
    assert_eq!(read_file.toolset, "file");
    assert_eq!(read_file.required, &["path"]);
    assert_eq!(read_file.oracle_route, OracleRoute::Registry);

    let todo = oracle_tool("todo_list").expect("todo_list is catalogued");
    assert_eq!(todo.oracle_route, OracleRoute::AgentLoop);
    assert!(oracle_tool("not_a_registered_tool").is_none());
}

#[test]
fn production_registration_exports_deterministic_probe_definitions() {
    let runtime = ToolRuntime::production();
    let mut expected = PRODUCTION_PROBE_TOOLS
        .iter()
        .chain(PRODUCTION_IMPLEMENTED_ORACLE_TOOLS)
        .chain(DESKTOP_HOST_CONTRACT_TOOLS)
        .chain(EXTERNAL_HOST_CONTRACT_TOOLS)
        .chain(EXTERNAL_CONTRACT_TOOLS)
        .copied()
        .collect::<Vec<_>>();
    expected.sort_unstable();
    let names = runtime.registry().names().collect::<Vec<_>>();
    assert_eq!(names, expected);
    assert_eq!(runtime.registry().len(), expected.len());
    assert_eq!(production_registry().names().collect::<Vec<_>>(), expected);
    assert!(runtime.registry().get("read_file").is_some());

    let definitions = runtime.definitions();
    assert_eq!(definitions.len(), expected.len());
    for definition in &definitions {
        let function = &definition["function"];
        let name = function["name"].as_str().expect("definition name");
        assert!(expected.contains(&name));
        assert_eq!(definition["type"], "function");
        assert_eq!(function["parameters"]["type"], "object");
        assert_eq!(function["parameters"]["additionalProperties"], false);
        for required in function["parameters"]["required"]
            .as_array()
            .expect("required array")
        {
            let required = required.as_str().expect("required name");
            assert!(
                function["parameters"]["properties"].get(required).is_some(),
                "{name} advertises undeclared required argument {required}"
            );
        }
    }
    assert_eq!(ToolRuntime::production().definitions(), definitions);
}

#[test]
fn echo_dispatches_through_the_production_runtime() {
    let outcome = ToolRuntime::production().dispatch(DispatchRequest::new(
        "port_probe_echo",
        r#"{"message":"hello","uppercase":true}"#,
    ));
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert_eq!(outcome.code, None);
    assert_eq!(outcome.tool, "port_probe_echo");
    assert_eq!(ok_json(&outcome), json!({"echo": "HELLO"}));
    assert!(!outcome.truncated);
    assert!(!outcome.redacted);
}

#[test]
fn unknown_and_catalogued_but_unimplemented_tools_fail_closed() {
    let runtime = ToolRuntime::production();

    let catalogued = runtime.dispatch(DispatchRequest::new("clarify", "{}"));
    assert_eq!(catalogued.status, DispatchStatus::Rejected);
    assert_eq!(catalogued.code, Some(ToolErrorCode::NotImplemented));
    assert!(error_json(&catalogued)["error"]
        .as_str()
        .expect("error text")
        .contains("catalogued"));

    let missing = runtime.dispatch(DispatchRequest::new("terminal", "{}"));
    assert_eq!(missing.status, DispatchStatus::Rejected);
    assert_eq!(missing.code, Some(ToolErrorCode::MissingArgument));

    let unknown = runtime.dispatch(DispatchRequest::new("not_a_tool", "{}"));
    assert_eq!(unknown.status, DispatchStatus::Rejected);
    assert_eq!(unknown.code, Some(ToolErrorCode::UnknownTool));
    assert!(error_json(&unknown)["error"]
        .as_str()
        .expect("error text")
        .contains("unknown tool"));
}

#[test]
fn malformed_arguments_are_rejected_before_the_handler_runs() {
    let runtime = ToolRuntime::production();
    for (label, arguments) in [
        ("empty", ""),
        ("not-json", "not-json"),
        ("scalar", r#""scalar""#),
        ("array", "[]"),
        ("null", "null"),
        ("truncated", r#"{"message":"#),
    ] {
        let outcome = runtime.dispatch(DispatchRequest::new("port_probe_panic", arguments));
        assert_eq!(outcome.status, DispatchStatus::Rejected, "{label}");
        assert_eq!(
            outcome.code,
            Some(ToolErrorCode::InvalidArguments),
            "{label}"
        );
        assert_eq!(error_json(&outcome)["code"], "invalid_arguments", "{label}");
    }
}

#[test]
fn schema_missing_extra_type_and_range_failures_are_distinct() {
    let runtime = ToolRuntime::production();
    let cases = [
        (
            "missing",
            r#"{}"#,
            ToolErrorCode::MissingArgument,
            "missing required argument",
        ),
        (
            "extra",
            r#"{"message":"x","extra":true}"#,
            ToolErrorCode::UnknownArgument,
            "unknown argument",
        ),
        (
            "string type",
            r#"{"message":7}"#,
            ToolErrorCode::ArgumentType,
            "must be a string",
        ),
        (
            "boolean type",
            r#"{"message":"x","uppercase":"yes"}"#,
            ToolErrorCode::ArgumentType,
            "must be a boolean",
        ),
        (
            "integer type",
            r#"{"millis":1.5}"#,
            ToolErrorCode::ArgumentType,
            "must be an integer",
        ),
        (
            "integer range",
            r#"{"size":0}"#,
            ToolErrorCode::ArgumentRange,
            "integer range",
        ),
    ];
    for (label, arguments, code, message) in cases {
        let tool = match label {
            "integer type" | "integer range" if arguments.starts_with(r#"{"millis"#) => {
                "port_probe_slow"
            }
            "integer range" => "port_probe_big",
            _ => "port_probe_echo",
        };
        let outcome = runtime.dispatch(DispatchRequest::new(tool, arguments));
        assert_eq!(outcome.status, DispatchStatus::Rejected, "{label}");
        assert_eq!(outcome.code, Some(code), "{label}");
        assert!(
            error_json(&outcome)["error"]
                .as_str()
                .expect("error text")
                .contains(message),
            "{label}: {}",
            outcome.content
        );
    }
}

#[test]
fn validation_failures_do_not_invoke_the_handler() {
    let mut registry = production_registry();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    registry
        .register(
            "test_counter",
            "Counts valid invocations.",
            ToolSchema::new()
                .property("value", PropertySchema::integer(0, 10))
                .property("mode", PropertySchema::string_enum(&["add", "remove"]))
                .property("tags", PropertySchema::string_array(2, 8))
                .require("value"),
            &[Scope::Local],
            move |_context, arguments| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"value": arguments.get("value").cloned()}))
            },
        )
        .expect("counter tool registers");
    let runtime = ToolRuntime::from_registry(registry).expect("runtime builds");

    for arguments in [
        r#"{"value":99}"#,
        r#"{"value":"7"}"#,
        r#"{"mode":"multiply","value":1}"#,
        r#"{"tags":["a","b","c"],"value":1}"#,
        r#"{"value":1,"extra":true}"#,
        r#"{"mode":"add"}"#,
        "not-json",
    ] {
        let outcome = runtime.dispatch(DispatchRequest::new("test_counter", arguments));
        assert_eq!(outcome.status, DispatchStatus::Rejected, "{arguments}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "handler ran for {arguments}: {}",
            outcome.content
        );
    }

    let accepted = runtime.dispatch(DispatchRequest::new(
        "test_counter",
        r#"{"value":3,"mode":"add","tags":["x"]}"#,
    ));
    assert_eq!(accepted.status, DispatchStatus::Ok);
    assert_eq!(ok_json(&accepted), json!({"value": 3}));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn unauthorized_scope_is_rejected_before_the_handler() {
    let mut registry = production_registry();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    registry
        .register(
            "test_scoped",
            "Local-only counter.",
            ToolSchema::new()
                .property("value", PropertySchema::integer(0, 1))
                .require("value"),
            &[Scope::Local],
            move |_context, _arguments| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"ran": true}))
            },
        )
        .expect("scoped tool registers");
    let runtime = ToolRuntime::from_registry(registry).expect("runtime builds");

    let denied = runtime
        .dispatch(DispatchRequest::new("test_scoped", r#"{"value":1}"#).scope(Scope::Hosted));
    assert_eq!(denied.status, DispatchStatus::Rejected);
    assert_eq!(denied.code, Some(ToolErrorCode::UnauthorizedScope));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let allowed =
        runtime.dispatch(DispatchRequest::new("test_scoped", r#"{"value":1}"#).scope(Scope::Local));
    assert_eq!(allowed.status, DispatchStatus::Ok);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn argument_limit_rejects_oversized_input_before_parsing() {
    let limits = DispatchLimits::new(
        64,
        1024,
        Duration::from_millis(100),
        Duration::from_millis(200),
    )
    .expect("test limits are valid");
    let runtime =
        ToolRuntime::from_registry_with_limits(production_registry(), limits).expect("runtime");
    let long = "a".repeat(200);
    let arguments = format!(r#"{{"message":"{long}"}}"#);
    let outcome = runtime.dispatch(DispatchRequest::new("port_probe_echo", &arguments));
    assert_eq!(outcome.status, DispatchStatus::Rejected);
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));

    let malformed = "x".repeat(200);
    let outcome = runtime.dispatch(DispatchRequest::new("port_probe_echo", &malformed));
    assert_eq!(outcome.code, Some(ToolErrorCode::ArgumentLimit));
}

#[test]
fn results_are_redacted_then_capped_and_secrets_cannot_survive() {
    let runtime = ToolRuntime::production();
    let big = runtime.dispatch(DispatchRequest::new("port_probe_big", r#"{"size":70000}"#));
    assert_eq!(big.status, DispatchStatus::Ok);
    assert!(big.truncated);
    assert!(big.content.len() <= DEFAULT_MAX_RESULT_BYTES);
    assert!(big.content.contains("TRUNCATED tool result"));

    let canary = "CANARY-EXACT-1234567890";
    let limits = DispatchLimits::new(8192, 256, Duration::from_secs(1), Duration::from_secs(1))
        .expect("test limits are valid");
    let bounded = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("runtime")
        .with_secret_value(canary);
    let mut message = canary.to_owned();
    message.push_str(&"z".repeat(2000));
    let arguments = serde_json::to_string(&json!({"message": message})).expect("arguments json");
    let capped = bounded.dispatch(DispatchRequest::new("port_probe_echo", &arguments));
    assert_eq!(capped.status, DispatchStatus::Ok);
    assert!(capped.truncated);
    assert!(capped.redacted);
    assert!(!capped.content.contains(canary));
    assert!(capped.content.contains("[REDACTED]"));
    assert!(capped.content.len() <= 256);

    let failed = runtime.dispatch(DispatchRequest::new("port_probe_fail", "{}"));
    assert_eq!(failed.status, DispatchStatus::Failed);
    assert_eq!(failed.code, Some(ToolErrorCode::HandlerError));
    assert!(failed.redacted);
    assert!(!failed.content.contains("sk-fail"));
    assert!(failed.content.contains("[REDACTED]"));

    let shaped = runtime.dispatch(DispatchRequest::new(
        "port_probe_secret",
        r#"{"token":"ordinary-token-value"}"#,
    ));
    assert_eq!(shaped.status, DispatchStatus::Ok);
    assert!(shaped.redacted);
    assert!(!shaped.content.contains("sk-probe"));
    assert!(shaped.content.contains("ordinary-token-value"));
}

#[test]
fn handler_errors_and_panics_are_contained() {
    let runtime = ToolRuntime::production();
    let failed = runtime.dispatch(DispatchRequest::new("port_probe_fail", "{}"));
    assert_eq!(failed.status, DispatchStatus::Failed);
    assert_eq!(failed.code, Some(ToolErrorCode::HandlerError));
    assert_eq!(error_json(&failed)["code"], "handler_error");

    let panicked = runtime.dispatch(DispatchRequest::new("port_probe_panic", "{}"));
    assert_eq!(panicked.status, DispatchStatus::Failed);
    assert_eq!(panicked.code, Some(ToolErrorCode::Internal));
    assert!(error_json(&panicked)["error"]
        .as_str()
        .expect("error text")
        .contains("tool handler panicked"));
    assert!(!panicked.content.contains("port_probe_panic executed"));
}

#[test]
fn deadline_bounds_execution() {
    let runtime = ToolRuntime::production();
    let start = Instant::now();
    let outcome = runtime.dispatch(
        DispatchRequest::new("port_probe_slow", r#"{"millis":5000}"#)
            .timeout(Duration::from_millis(25)),
    );
    assert_eq!(outcome.status, DispatchStatus::Timeout);
    assert_eq!(outcome.code, Some(ToolErrorCode::Timeout));
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn cancellation_token_stops_in_flight_dispatch() {
    let runtime = ToolRuntime::production();
    let token = CancelToken::new();
    let request =
        DispatchRequest::new("port_probe_slow", r#"{"millis":5000}"#).cancel(token.clone());
    let worker = thread::spawn(move || runtime.dispatch(request));
    thread::sleep(Duration::from_millis(25));
    token.cancel();
    let outcome = worker.join().expect("dispatch thread");
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
    assert_eq!(outcome.code, Some(ToolErrorCode::Cancelled));

    let already_cancelled = CancelToken::new();
    already_cancelled.cancel();
    let outcome = ToolRuntime::production().dispatch(
        DispatchRequest::new("port_probe_echo", r#"{"message":"x"}"#).cancel(already_cancelled),
    );
    assert_eq!(outcome.status, DispatchStatus::Cancelled);
}

#[test]
fn registry_and_limits_reject_invalid_configuration() {
    let mut registry = production_registry();
    assert!(matches!(
        registry.register(
            "port_probe_echo",
            "duplicate",
            ToolSchema::new(),
            &[Scope::Local],
            ok_handler
        ),
        Err(RegistryError::DuplicateTool(_))
    ));
    assert!(matches!(
        registry.register(
            "bad name",
            "invalid",
            ToolSchema::new(),
            &[Scope::Local],
            ok_handler
        ),
        Err(RegistryError::InvalidToolName)
    ));
    assert!(matches!(
        registry.register("no_scopes", "invalid", ToolSchema::new(), &[], ok_handler),
        Err(RegistryError::EmptyScopeSet(_))
    ));
    assert!(matches!(
        registry.register(
            "bad_schema",
            "invalid",
            ToolSchema::new().require("missing"),
            &[Scope::Local],
            ok_handler
        ),
        Err(RegistryError::InvalidSchema { .. })
    ));
    assert!(registry.get("bad name").is_none());

    let one_second = Duration::from_secs(1);
    assert!(DispatchLimits::new(0, 1024, one_second, one_second).is_err());
    assert!(DispatchLimits::new(64, 8, one_second, one_second).is_err());
    assert!(DispatchLimits::new(64, 1024, Duration::ZERO, one_second).is_err());
    assert!(DispatchLimits::new(64, 1024, Duration::from_secs(2), one_second).is_err());
    assert!(DispatchLimits::new(64, 1024, one_second, Duration::from_secs(3601)).is_err());
    assert!(DispatchLimits::new(64, 1024, one_second, one_second).is_ok());
}

#[test]
fn dispatch_request_debug_omits_arguments() {
    let canary = "CANARY-EXACT-1234567890";
    let arguments = format!(r#"{{"message":"{canary}"}}"#);
    let request = DispatchRequest::new("port_probe_echo", &arguments);
    let debug = format!("{request:?}");
    assert!(!debug.contains(canary));
    assert!(debug.contains("argument_bytes"));
}
