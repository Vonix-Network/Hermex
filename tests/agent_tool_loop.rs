//! Production-path witnesses for the bounded agent/provider tool loop.
//!
//! Every positive and negative case enters through `Agent::chat_with_tools*`
//! with a real loopback OpenAI-compatible fixture (or the deterministic mock).
//! No private loop helper is invoked directly.

use hermes_agent_rs::agent::{Agent, AgentToolOptions};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::ProviderRoute;
use hermes_agent_rs::tools::{production_registry, DispatchLimits, Scope, ToolRuntime};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn wait_for_request(&self) -> Vec<u8> {
        self.requests
            // Generous on purpose: a loopback accept loses to a machine busy compiling other
            // lanes, and 2s made this fixture fail for reasons unrelated to the behavior tested.
            .recv_timeout(Duration::from_secs(30))
            .expect("loopback provider request was not received")
    }

    fn finish(self) -> Vec<Value> {
        self.join.join().expect("loopback fixture server failed");
        self.requests
            .try_iter()
            .map(|raw| request_body(&raw))
            .collect()
    }
}

fn fixture_server(responses: Vec<String>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read provider request");
            sender.send(request).expect("capture provider request");
            let _ = stream.write_all(response.as_bytes());
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

fn http_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn tool_call_body(calls: &[(&str, &str, &str)], content: Option<&str>) -> String {
    let calls = calls
        .iter()
        .map(|(id, name, arguments)| {
            json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            })
        })
        .collect::<Vec<_>>();
    http_response(
        &json!({
            "choices": [{
                "message": {"content": content, "tool_calls": calls},
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    )
}

fn final_body(content: &str) -> String {
    http_response(
        &json!({
            "choices": [{
                "message": {"content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    )
}

fn request_body(request: &[u8]) -> Value {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-agent-tool-loop-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create tool-loop test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict tool-loop test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve tool-loop test home");
    home.ensure().expect("ensure tool-loop test home");
    (root, home)
}

fn custom_route(base_url: &str) -> ProviderRoute {
    ProviderRoute {
        provider: "custom".into(),
        model: "fixture-model".into(),
        base_url: Some(base_url.to_owned()),
    }
}

fn custom_agent(home: &ProfileHome, base_url: &str) -> Agent {
    Agent::open(home.clone(), custom_route(base_url)).expect("open custom agent")
}

fn custom_agent_with_tools(home: &ProfileHome, base_url: &str, tools: ToolRuntime) -> Agent {
    Agent::open_with_registry_and_tools(
        home.clone(),
        custom_route(base_url),
        hermes_agent_rs::provider::default_provider_registry(),
        tools,
    )
    .expect("open custom agent with tool runtime")
}

fn roles(resumed: &hermes_agent_rs::persistence::SessionResume) -> Vec<&str> {
    resumed
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect()
}

fn result_content(message: &hermes_agent_rs::persistence::SessionMessage) -> Value {
    serde_json::from_str(&message.content).expect("tool result content is bounded JSON")
}

#[test]
fn echo_round_executes_and_persists_exactly_once() {
    let server = fixture_server(vec![
        tool_call_body(
            &[(
                "call_echo",
                "port_probe_echo",
                r#"{"message":"hello","uppercase":true}"#,
            )],
            None,
        ),
        final_body("done"),
    ]);
    let (root, home) = temp_home("echo");
    let agent = custom_agent(&home, &server.base_url);

    let (session, response) = agent
        .chat_with_tools("please echo", None, Some("tool fixture"))
        .expect("tool-call chat");
    assert_eq!(response, "done");

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["stream"], false);
    assert!(requests[0]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .any(|definition| definition["function"]["name"] == "port_probe_echo"));
    assert_eq!(requests[1]["messages"][2]["role"], "assistant");
    assert_eq!(
        requests[1]["messages"][2]["tool_calls"][0]["id"],
        "call_echo"
    );
    assert_eq!(requests[1]["messages"][3]["role"], "tool");
    assert_eq!(requests[1]["messages"][3]["tool_call_id"], "call_echo");
    let tool_content: Value = serde_json::from_str(
        requests[1]["messages"][3]["content"]
            .as_str()
            .expect("tool content string"),
    )
    .expect("tool content JSON");
    assert_eq!(tool_content["echo"], "HELLO");

    let resumed = agent.resume(&session).expect("resume tool transcript");
    assert_eq!(resumed.session.message_count, 4);
    assert_eq!(roles(&resumed), ["user", "assistant", "tool", "assistant"]);
    assert_eq!(
        resumed.messages[1]
            .tool_calls
            .as_ref()
            .expect("stored calls"),
        &json!([{
            "id": "call_echo",
            "type": "function",
            "function": {
                "name": "port_probe_echo",
                "arguments": r#"{"message":"hello","uppercase":true}"#
            }
        }])
    );
    assert_eq!(
        resumed.messages[2].tool_name.as_deref(),
        Some("port_probe_echo")
    );
    assert_eq!(
        resumed.messages[2].tool_call_id.as_deref(),
        Some("call_echo")
    );
    assert_eq!(resumed.messages[3].content, "done");

    drop(agent);
    let reopened = SessionStore::open(&home).expect("reopen store");
    assert_eq!(
        reopened
            .resume(&session)
            .expect("resume after reopen")
            .messages
            .len(),
        4,
        "the tool round and final answer are durable exactly once"
    );
    drop(reopened);
    fs::remove_dir_all(root).expect("remove echo test home");
}

#[test]
fn unknown_and_catalog_only_tools_fail_closed_without_execution() {
    let server = fixture_server(vec![
        tool_call_body(
            &[
                ("call_read_terminal", "read_terminal", "{}"),
                ("call_unknown", "not_a_tool", "{}"),
            ],
            None,
        ),
        final_body("refused"),
    ]);
    let (root, home) = temp_home("unknown");
    let agent = custom_agent(&home, &server.base_url);

    let (session, response) = agent
        .chat_with_tools("read x", None, None)
        .expect("unknown tools are answered, not executed");
    assert_eq!(response, "refused");
    let requests = server.finish();
    assert_eq!(requests.len(), 2);

    let resumed = agent.resume(&session).expect("resume refusal transcript");
    assert_eq!(
        roles(&resumed),
        ["user", "assistant", "tool", "tool", "assistant"]
    );
    assert_eq!(
        result_content(&resumed.messages[2])["code"],
        "unsupported_host"
    );
    assert_eq!(result_content(&resumed.messages[3])["code"], "unknown_tool");
    drop(agent);
    fs::remove_dir_all(root).expect("remove unknown test home");
}

#[test]
fn malformed_and_runtime_capped_arguments_never_reach_a_handler() {
    let limits = DispatchLimits::new(
        64,
        1024,
        Duration::from_millis(100),
        Duration::from_millis(200),
    )
    .expect("bounded test limits");
    let runtime = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("bounded runtime");
    let long = "a".repeat(200);
    let server = fixture_server(vec![
        tool_call_body(
            &[
                ("call_bad", "port_probe_echo", "{"),
                (
                    "call_long",
                    "port_probe_echo",
                    &format!(r#"{{"message":"{long}"}}"#),
                ),
            ],
            None,
        ),
        final_body("bounded"),
    ]);
    let (root, home) = temp_home("malformed");
    let agent = custom_agent_with_tools(&home, &server.base_url, runtime);

    let (session, response) = agent
        .chat_with_tools("bad arguments", None, None)
        .expect("tool argument errors are recorded");
    assert_eq!(response, "bounded");
    let _ = server.finish();

    let resumed = agent.resume(&session).expect("resume argument errors");
    assert_eq!(
        result_content(&resumed.messages[2])["code"],
        "invalid_arguments"
    );
    assert_eq!(
        result_content(&resumed.messages[3])["code"],
        "argument_limit"
    );
    drop(agent);
    fs::remove_dir_all(root).expect("remove malformed test home");
}

#[test]
fn unauthorized_scope_is_refused_before_the_handler() {
    let server = fixture_server(vec![
        tool_call_body(
            &[("call_secret", "port_probe_secret", r#"{"token":"fixture"}"#)],
            None,
        ),
        final_body("denied"),
    ]);
    let (root, home) = temp_home("scope");
    let agent = custom_agent(&home, &server.base_url);
    let options = AgentToolOptions {
        scope: Scope::Hosted,
        ..AgentToolOptions::default()
    };

    let (session, response) = agent
        .chat_with_tools_options("secret", None, None, &options)
        .expect("scope refusal is recorded");
    assert_eq!(response, "denied");
    let _ = server.finish();

    let resumed = agent.resume(&session).expect("resume scope refusal");
    assert_eq!(
        result_content(&resumed.messages[2])["code"],
        "unauthorized_scope"
    );
    assert!(!resumed.messages[2].content.contains("sk-probe"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove scope test home");
}

#[test]
fn timeout_is_bounded_and_recorded() {
    let server = fixture_server(vec![
        tool_call_body(
            &[("call_slow", "port_probe_slow", r#"{"millis":5000}"#)],
            None,
        ),
        final_body("timed out"),
    ]);
    let (root, home) = temp_home("timeout");
    let agent = custom_agent(&home, &server.base_url);
    let options = AgentToolOptions {
        timeout: Some(Duration::from_millis(25)),
        ..AgentToolOptions::default()
    };

    let started = Instant::now();
    let (session, response) = agent
        .chat_with_tools_options("slow", None, None, &options)
        .expect("timeout is a tool result, not a turn crash");
    // The invariant is "the 25 ms tool deadline fired instead of waiting out the probe's 5 s
    // sleep". A 1 s bound asserted machine speed as much as behaviour and flaked whenever other
    // lanes were compiling; 3 s still proves the deadline won, with margin for a loaded host.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(response, "timed out");
    let _ = server.finish();

    let resumed = agent.resume(&session).expect("resume timeout transcript");
    assert_eq!(result_content(&resumed.messages[2])["code"], "timeout");
    drop(agent);
    fs::remove_dir_all(root).expect("remove timeout test home");
}

#[test]
fn cancellation_stops_before_a_followup_provider_request() {
    let server = fixture_server(vec![tool_call_body(
        &[
            ("call_slow", "port_probe_slow", r#"{"millis":5000}"#),
            ("call_echo", "port_probe_echo", r#"{"message":"never"}"#),
        ],
        None,
    )]);
    let (root, home) = temp_home("cancel");
    let agent = custom_agent(&home, &server.base_url);
    let token = hermes_agent_rs::tools::CancelToken::new();
    let options = AgentToolOptions {
        cancel: Some(token.clone()),
        ..AgentToolOptions::default()
    };
    let worker =
        thread::spawn(move || agent.chat_with_tools_options("cancel", None, None, &options));

    let _first_request = server.wait_for_request();
    thread::sleep(Duration::from_millis(25));
    token.cancel();
    let error = worker
        .join()
        .expect("tool-loop worker")
        .expect_err("cancellation aborts the turn");
    assert!(error.to_string().contains("cancelled"), "{error}");
    let remaining = server.finish();
    assert!(
        remaining.is_empty(),
        "a cancelled turn must not call the provider again"
    );

    let store = SessionStore::open(&home).expect("open cancelled store");
    let session = store
        .list(10)
        .expect("list cancelled sessions")
        .into_iter()
        .next()
        .expect("cancelled session")
        .id;
    let resumed = store.resume(&session).expect("resume cancelled transcript");
    assert_eq!(roles(&resumed), ["user", "assistant", "tool", "tool"]);
    assert_eq!(result_content(&resumed.messages[2])["code"], "cancelled");
    assert_eq!(result_content(&resumed.messages[3])["code"], "cancelled");
    drop(store);
    fs::remove_dir_all(root).expect("remove cancel test home");
}

#[test]
fn max_round_refusal_persists_no_over_limit_round() {
    let calls = [("call_echo", "port_probe_echo", r#"{"message":"x"}"#)];
    let server = fixture_server(vec![
        tool_call_body(&calls, None),
        tool_call_body(&calls, None),
    ]);
    let (root, home) = temp_home("max-rounds");
    let agent = custom_agent(&home, &server.base_url);
    let options = AgentToolOptions {
        max_rounds: 1,
        ..AgentToolOptions::default()
    };

    let error = agent
        .chat_with_tools_options("loop", None, None, &options)
        .expect_err("second tool round is refused");
    assert!(error.to_string().contains("maximum"), "{error}");
    let requests = server.finish();
    assert_eq!(requests.len(), 2);

    let store = SessionStore::open(&home).expect("open max-round store");
    let session = store
        .list(10)
        .expect("list max-round sessions")
        .into_iter()
        .next()
        .expect("max-round session")
        .id;
    let resumed = store.resume(&session).expect("resume max-round transcript");
    assert_eq!(roles(&resumed), ["user", "assistant", "tool"]);
    assert!(
        resumed.messages.last().expect("last row").role == "tool",
        "no assistant success row is fabricated after the refusal"
    );
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove max-round test home");
}

#[test]
fn max_call_refusal_persists_no_assistant_call_row() {
    let server = fixture_server(vec![tool_call_body(
        &[
            ("call_a", "port_probe_echo", r#"{"message":"a"}"#),
            ("call_b", "port_probe_echo", r#"{"message":"b"}"#),
        ],
        None,
    )]);
    let (root, home) = temp_home("max-calls");
    let agent = custom_agent(&home, &server.base_url);
    let options = AgentToolOptions {
        max_calls: 1,
        max_calls_per_round: 1,
        ..AgentToolOptions::default()
    };

    let error = agent
        .chat_with_tools_options("too many", None, None, &options)
        .expect_err("over-limit batch is refused");
    assert!(error.to_string().contains("per-round limit"), "{error}");
    let requests = server.finish();
    assert_eq!(requests.len(), 1);

    let store = SessionStore::open(&home).expect("open max-call store");
    let session = store
        .list(10)
        .expect("list max-call sessions")
        .into_iter()
        .next()
        .expect("max-call session")
        .id;
    let resumed = store.resume(&session).expect("resume max-call transcript");
    assert_eq!(roles(&resumed), ["user"]);
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove max-call test home");
}

#[test]
fn handler_errors_and_panics_are_contained_through_the_agent_loop() {
    let server = fixture_server(vec![
        tool_call_body(
            &[
                ("call_fail", "port_probe_fail", "{}"),
                ("call_panic", "port_probe_panic", "{}"),
            ],
            None,
        ),
        final_body("contained"),
    ]);
    let (root, home) = temp_home("handlers");
    let agent = custom_agent(&home, &server.base_url);

    let (session, response) = agent
        .chat_with_tools("fail and panic", None, None)
        .expect("handler failures are tool results");
    assert_eq!(response, "contained");
    let _ = server.finish();

    let resumed = agent.resume(&session).expect("resume handler failures");
    assert_eq!(
        result_content(&resumed.messages[2])["code"],
        "handler_error"
    );
    assert!(!resumed.messages[2].content.contains("sk-fail"));
    assert!(resumed.messages[2].content.contains("[REDACTED]"));
    assert_eq!(result_content(&resumed.messages[3])["code"], "internal");
    assert!(!resumed.messages[3]
        .content
        .contains("port_probe_panic executed"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove handler test home");
}

#[test]
fn result_cap_is_enforced_through_the_agent_loop() {
    let limits = DispatchLimits::new(
        16 * 1024,
        64,
        Duration::from_millis(100),
        Duration::from_millis(200),
    )
    .expect("bounded result limits");
    let runtime = ToolRuntime::from_registry_with_limits(production_registry(), limits)
        .expect("bounded runtime");
    let server = fixture_server(vec![
        tool_call_body(&[("call_big", "port_probe_big", r#"{"size":1000}"#)], None),
        final_body("capped"),
    ]);
    let (root, home) = temp_home("result-cap");
    let agent = custom_agent_with_tools(&home, &server.base_url, runtime);

    let (session, response) = agent
        .chat_with_tools("big", None, None)
        .expect("bounded result is a tool result");
    assert_eq!(response, "capped");
    let _ = server.finish();

    let resumed = agent.resume(&session).expect("resume result cap");
    assert!(resumed.messages[2].content.len() <= 64);
    assert!(resumed.messages[2]
        .content
        .contains("TRUNCATED tool result"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove result-cap test home");
}

#[test]
fn text_chat_path_refuses_provider_tool_calls_without_an_assistant_row() {
    let server = fixture_server(vec![tool_call_body(
        &[("call_echo", "port_probe_echo", r#"{"message":"x"}"#)],
        None,
    )]);
    let (root, home) = temp_home("text-refusal");
    let agent = custom_agent(&home, &server.base_url);

    let error = agent
        .chat("text only", None, None)
        .expect_err("text path must refuse tool calls");
    assert!(error.to_string().contains("text chat path"), "{error}");
    let requests = server.finish();
    assert_eq!(requests.len(), 1);

    let store = SessionStore::open(&home).expect("open text-refusal store");
    let session = store
        .list(10)
        .expect("list text-refusal sessions")
        .into_iter()
        .next()
        .expect("text-refusal session")
        .id;
    let resumed = store.resume(&session).expect("resume text refusal");
    assert_eq!(roles(&resumed), ["user"]);
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove text-refusal test home");
}

#[test]
fn mock_chat_with_tools_remains_text_only() {
    let (root, home) = temp_home("mock-tools");
    let agent = Agent::open(
        home,
        ProviderRoute {
            provider: "mock".into(),
            model: "mock".into(),
            base_url: None,
        },
    )
    .expect("open mock agent");

    let (session, response) = agent
        .chat_with_tools("hello", None, None)
        .expect("mock tool path");
    assert_eq!(response, "mock: hello");
    let resumed = agent.resume(&session).expect("resume mock tool path");
    assert_eq!(roles(&resumed), ["user", "assistant"]);
    drop(agent);
    fs::remove_dir_all(root).expect("remove mock-tools test home");
}

#[test]
fn tool_call_finish_reason_without_calls_is_not_a_false_success() {
    let body = http_response(
        &json!({
            "choices": [{
                "message": {"content": "not a real final answer"},
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    );
    let server = fixture_server(vec![body]);
    let (root, home) = temp_home("empty-tool-finish");
    let agent = custom_agent(&home, &server.base_url);

    let error = agent
        .chat_with_tools("no calls", None, None)
        .expect_err("empty tool-call finish must fail closed");
    assert!(error.to_string().contains("without tool calls"), "{error}");
    let _ = server.finish();

    let store = SessionStore::open(&home).expect("open empty-tool-finish store");
    let session = store
        .list(10)
        .expect("list empty-tool-finish sessions")
        .into_iter()
        .next()
        .expect("empty-tool-finish session")
        .id;
    let resumed = store.resume(&session).expect("resume empty tool finish");
    assert_eq!(roles(&resumed), ["user"]);
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove empty-tool-finish test home");
}

#[test]
fn malformed_provider_tool_calls_are_refused_before_persistence() {
    let body = http_response(
        &json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "type": "function",
                        "function": {"name": "port_probe_echo", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    );
    let server = fixture_server(vec![body]);
    let (root, home) = temp_home("malformed-provider");
    let agent = custom_agent(&home, &server.base_url);

    let error = agent
        .chat_with_tools("bad wire", None, None)
        .expect_err("missing tool-call id must fail closed");
    assert!(error.to_string().contains("string id"), "{error}");
    let _ = server.finish();

    let store = SessionStore::open(&home).expect("open malformed-provider store");
    let session = store
        .list(10)
        .expect("list malformed-provider sessions")
        .into_iter()
        .next()
        .expect("malformed-provider session")
        .id;
    let resumed = store.resume(&session).expect("resume malformed provider");
    assert_eq!(roles(&resumed), ["user"]);
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove malformed-provider test home");
}

#[test]
fn todo_list_executes_and_keeps_state_across_turns() {
    let server = fixture_server(vec![
        tool_call_body(
            &[(
                "call_todo_write",
                "todo_list",
                r#"{"todos":[{"id":"1","content":"write","status":"completed"},{"id":"2","content":"verify","status":"pending"},{"id":"3","content":"ship","status":"in_progress"}]}"#,
            )],
            None,
        ),
        final_body("written"),
        tool_call_body(&[("call_todo_read", "todo_list", "{}")], None),
        final_body("read back"),
    ]);
    let (root, home) = temp_home("todo-state");
    let agent = custom_agent(&home, &server.base_url);

    let (first_session, first) = agent
        .chat_with_tools("make a plan", None, Some("todo fixture"))
        .expect("todo write turn");
    assert_eq!(first, "written");
    let (second_session, second) = agent
        .chat_with_tools("read the plan", None, None)
        .expect("todo read turn");
    assert_eq!(second, "read back");

    let requests = server.finish();
    assert_eq!(requests.len(), 4);
    let names: Vec<&str> = requests[0]["tools"]
        .as_array()
        .expect("tool definitions")
        .iter()
        .filter_map(|definition| definition["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"tool_search"), "{names:?}");
    assert!(names.contains(&"tool_describe"), "{names:?}");
    assert!(names.contains(&"tool_call"), "{names:?}");
    assert!(
        !names.contains(&"todo_list"),
        "todo_list is deferred: {names:?}"
    );
    let runtime_defs = ToolRuntime::production().definitions();
    let described: Value = serde_json::from_str(&hermes_agent_rs::tools::dispatch_tool_describe(
        &json!({"names": ["todo_list"]}),
        &runtime_defs,
        &hermes_agent_rs::tools::ToolSearchConfig::from_raw(None),
    ))
    .expect("tool_describe JSON");
    let parameters = &described["tools"]["todo_list"]["parameters"];
    assert_eq!(parameters["properties"]["todos"]["type"], "array");
    assert_eq!(parameters["properties"]["merge"]["default"], false);
    assert_eq!(parameters["additionalProperties"], false);

    let written = request_tool_content(&requests, 1);
    assert_eq!(written["revision"], 1);
    assert_eq!(
        written["todos"]
            .as_array()
            .expect("todo rows")
            .iter()
            .map(|todo| todo["id"].as_str().expect("todo id"))
            .collect::<Vec<_>>(),
        ["1", "3", "2"]
    );
    let read_back = request_tool_content(&requests, 3);
    assert_eq!(read_back, written);

    let store = SessionStore::open(&home).expect("open todo store");
    for session in [first_session, second_session] {
        let resumed = store.resume(&session).expect("resume todo turn");
        assert_eq!(roles(&resumed), ["user", "assistant", "tool", "assistant"]);
    }
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove todo test home");
}

#[test]
fn invalid_todo_call_is_recorded_without_mutating_the_store() {
    let server = fixture_server(vec![
        tool_call_body(&[("call_todo_bad", "todo_list", r#"{"todos":42}"#)], None),
        final_body("rejected"),
        tool_call_body(&[("call_todo_empty", "todo_list", "{}")], None),
        final_body("still empty"),
    ]);
    let (root, home) = temp_home("todo-invalid");
    let agent = custom_agent(&home, &server.base_url);

    agent
        .chat_with_tools("bad write", None, None)
        .expect("invalid todo call is recorded, not fatal");
    agent
        .chat_with_tools("read it", None, None)
        .expect("read after invalid call");

    let requests = server.finish();
    let rejected = request_tool_content(&requests, 1);
    assert_eq!(rejected["code"], "argument_type");
    assert!(rejected["error"]
        .as_str()
        .expect("error text")
        .contains("must be an array"));
    let empty = request_tool_content(&requests, 3);
    assert_eq!(empty["revision"], 0);
    assert_eq!(empty["todos"], json!([]));
    drop(agent);
    fs::remove_dir_all(root).expect("remove invalid-todo test home");
}

fn request_tool_content(requests: &[Value], index: usize) -> Value {
    let content = requests[index]["messages"]
        .as_array()
        .expect("request messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool result")["content"]
        .as_str()
        .expect("tool content");
    serde_json::from_str(content).expect("tool content is JSON")
}

#[test]
fn terminal_background_spawn_executes_through_the_production_tool_loop() {
    let server = fixture_server(vec![
        tool_call_body(
            &[(
                "call_terminal",
                "terminal",
                r#"{"command":"printf 'agent-bg\\n'","background":true}"#,
            )],
            None,
        ),
        final_body("spawned"),
    ]);
    let (root, home) = temp_home("terminal-background");
    let agent = custom_agent(&home, &server.base_url);

    let (_, response) = agent
        .chat_with_tools("spawn a background process", None, None)
        .expect("terminal background call through the agent loop");
    assert_eq!(response, "spawned");
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let spawned = request_tool_content(&requests, 1);
    assert_eq!(spawned["output"], "Background process started");
    assert_eq!(spawned["exit_code"], 0);
    let session_id = spawned["session_id"].as_str().expect("session_id");
    assert!(session_id.starts_with("proc_"), "{session_id}");
    assert!(spawned["pid"].as_u64().expect("pid") > 0);
    drop(agent);
    fs::remove_dir_all(root).expect("remove terminal-background test home");
}

#[test]
fn filesystem_tools_execute_through_chat_with_tools() {
    let server = fixture_server(vec![
        tool_call_body(
            &[("call_read", "read_file", r#"{"path":"notes.txt"}"#)],
            None,
        ),
        final_body("read it"),
    ]);
    let (root, home) = temp_home("filesystem");
    let workspace = root.join("ws");
    fs::create_dir_all(&workspace).expect("create agent workspace");
    fs::write(workspace.join("notes.txt"), "hello from workspace\n").expect("seed workspace note");
    let tools = ToolRuntime::production_with_workspace(&workspace);
    let agent = custom_agent_with_tools(&home, &server.base_url, tools);

    let (session, response) = agent
        .chat_with_tools("read the note", None, None)
        .expect("filesystem call through the agent loop");
    assert_eq!(response, "read it");
    let requests = server.finish();
    assert_eq!(requests.len(), 2);

    let resumed = agent
        .resume(&session)
        .expect("resume filesystem transcript");
    let tool_message = resumed
        .messages
        .iter()
        .find(|message| message.role == "tool")
        .expect("tool result message");
    let content = result_content(tool_message);
    assert_eq!(content["content"], "1|hello from workspace");
    assert_eq!(content["total_lines"], 1);
    drop(agent);
    fs::remove_dir_all(root).expect("remove filesystem test home");
}

#[test]
fn process_manage_list_executes_through_the_production_tool_loop() {
    let server = fixture_server(vec![
        tool_call_body(
            &[(
                "call_process_list",
                "process_manage",
                r#"{"action":"list"}"#,
            )],
            None,
        ),
        final_body("listed"),
    ]);
    let (root, home) = temp_home("process-manage");
    let agent = custom_agent(&home, &server.base_url);

    let (session, response) = agent
        .chat_with_tools("list background processes", None, None)
        .expect("process_manage call through the agent loop");
    assert_eq!(response, "listed");
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let listed = request_tool_content(&requests, 1);
    assert_eq!(listed, json!({"processes": []}));

    let resumed = agent
        .resume(&session)
        .expect("resume process_manage transcript");
    assert_eq!(roles(&resumed), ["user", "assistant", "tool", "assistant"]);
    let tool_message = resumed
        .messages
        .iter()
        .find(|message| message.role == "tool")
        .expect("tool result message");
    assert_eq!(result_content(tool_message), json!({"processes": []}));
    drop(agent);
    fs::remove_dir_all(root).expect("remove process_manage test home");
}
