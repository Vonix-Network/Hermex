use hermes_agent_rs::agent::{Agent, AgentToolOptions, TurnEvent};
use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::{
    default_provider_registry, parse_streaming_sse, parse_streaming_sse_with_sink, resolve_route,
    CompletionMode, DeltaSink, LocalOpenAiProvider, MockProvider, Provider, ProviderDelta,
    ProviderMessage, ProviderRegistry, ProviderRoute, ProviderToolCall, ProviderToolCallingRequest,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const STREAMING_SSE_BODY: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"hel\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

struct FixtureServer {
    base_url: String,
    request: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<u8> {
        let request = self
            .request
            .recv()
            .expect("loopback provider request was not received");
        self.join.join().expect("loopback fixture server failed");
        request
    }
}

fn fixture_server(response: String) -> FixtureServer {
    fixture_server_with_delay(response, Duration::ZERO)
}

fn fixture_server_with_delay(response: String, delay: Duration) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, request) = mpsc::channel();
    let join = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        let mut request_body = Vec::new();
        stream
            .read_to_end(&mut request_body)
            .expect("read provider request");
        sender.send(request_body).expect("send captured request");
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        // A client that timed out has already closed the socket.
        let _ = stream.write_all(response.as_bytes());
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        request,
        join,
    }
}

fn http_response(status: u16, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn chunked_http_response(status: u16, content_type: &str, body: &str) -> String {
    let mut encoded = String::new();
    for chunk in body.as_bytes().chunks(17) {
        encoded.push_str(&format!("{:X}\r\n", chunk.len()));
        encoded.push_str(std::str::from_utf8(chunk).expect("fixture chunk is UTF-8"));
        encoded.push_str("\r\n");
    }
    encoded.push_str("0\r\n\r\n");
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{encoded}"
    )
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-provider-runtime-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create provider test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict provider test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve provider test home");
    home.ensure().expect("ensure provider test home");
    (root, home)
}

fn custom_agent(home: ProfileHome, base_url: &str) -> Agent {
    Agent::open(
        home,
        ProviderRoute {
            provider: "custom".into(),
            model: "fixture-model".into(),
            base_url: Some(base_url.to_owned()),
        },
    )
    .expect("open custom agent")
}

fn request_body(request: &[u8]) -> Value {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
}

fn build_mock_alias(_route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    Ok(Box::new(MockProvider))
}

fn build_short_timeout_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    let base_url = route
        .base_url
        .clone()
        .ok_or_else(|| AppError::Provider("short-timeout fixture requires a base URL".into()))?;
    Ok(Box::new(
        LocalOpenAiProvider::new(base_url, route.model.clone())
            .with_timeout(Duration::from_millis(50)),
    ))
}

#[test]
fn default_provider_registry_names_are_deterministic_and_explicit() {
    let registry = default_provider_registry();
    assert_eq!(
        registry.names(),
        vec![
            "anthropic".to_owned(),
            "custom".to_owned(),
            "gemini".to_owned(),
            "mock".to_owned(),
            "ollama".to_owned(),
            "openai-responses".to_owned(),
        ]
    );
}

#[test]
fn mock_chat_appends_one_assistant_and_resume_reads_the_durable_transcript() {
    let (root, home) = temp_home("mock-success");
    let agent = Agent::open(
        home.clone(),
        ProviderRoute {
            provider: "mock".into(),
            model: "mock".into(),
            base_url: None,
        },
    )
    .expect("open mock agent");

    let (session_id, response) = agent
        .chat("hello", None, Some("mock fixture"))
        .expect("mock chat");
    assert_eq!(response, "mock: hello");
    let resumed = agent.resume(&session_id).expect("resume mock transcript");
    assert_eq!(resumed.session.message_count, 2);
    assert_eq!(
        resumed
            .messages
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect::<Vec<_>>(),
        vec![("user", "hello"), ("assistant", "mock: hello")]
    );

    drop(agent);
    let restarted = Agent::open(
        home,
        ProviderRoute {
            provider: "mock".into(),
            model: "mock".into(),
            base_url: None,
        },
    )
    .expect("reopen mock agent");
    let restarted_resume = restarted
        .resume(&session_id)
        .expect("resume after agent restart");
    assert_eq!(restarted_resume.messages.len(), 2);
    assert_eq!(restarted_resume.messages[1].role, "assistant");
    assert_eq!(restarted_resume.messages[1].content, "mock: hello");
    drop(restarted);

    fs::remove_dir_all(root).expect("remove mock provider test home");
}
#[test]
fn resumed_chat_replays_durable_history_to_provider_wire() {
    let (root, home) = temp_home("resume-history");
    let store = SessionStore::open(&home).expect("open session store");
    let session_id = store
        .create_session("default", "fixture-model", Some("history fixture"))
        .expect("create history session");
    store
        .append_message(&session_id, "user", "first question")
        .expect("append first question");
    store
        .append_message(&session_id, "assistant", "first answer")
        .expect("append first answer");
    drop(store);

    let response_body =
        r#"{"choices":[{"message":{"content":"second answer"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(http_response(200, "application/json", response_body));
    let agent = custom_agent(home.clone(), &server.base_url);
    let (returned_session, response) = agent
        .chat("second question", Some(&session_id), None)
        .expect("resumed custom chat");
    assert_eq!(returned_session, session_id);
    assert_eq!(response, "second answer");

    let request = request_body(&server.finish());
    let messages = request["messages"].as_array().expect("request messages");
    assert_eq!(messages[0]["role"], "system");
    assert!(messages[0]["content"]
        .as_str()
        .expect("system content")
        .contains("Hermex"));
    assert_eq!(
        messages[1..],
        [
            json!({"role": "user", "content": "first question"}),
            json!({"role": "assistant", "content": "first answer"}),
            json!({"role": "user", "content": "second question"})
        ]
    );
    drop(agent);
    fs::remove_dir_all(root).expect("remove resumed history fixture home");
}

#[test]
fn registry_route_seam_resolves_a_registered_provider_deterministically() {
    let mut registry = ProviderRegistry::new();
    registry
        .register("fixture-alias", build_mock_alias)
        .expect("register fixture provider");
    let config: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: fixture-alias\n  default: fixture-model\n")
            .expect("fixture route config");
    let route = resolve_route(&registry, &config, None, None).expect("resolve fixture route");
    assert_eq!(route.provider, "fixture-alias");
    assert_eq!(route.model, "fixture-model");

    let (root, home) = temp_home("registry-seam");
    let agent =
        Agent::open_with_registry(home, route, registry).expect("open registered provider agent");
    let (session_id, response) = agent
        .chat("registered", None, None)
        .expect("registered provider chat");
    assert_eq!(response, "mock: registered");
    assert_eq!(
        agent
            .resume(&session_id)
            .expect("resume registered provider")
            .messages
            .len(),
        2
    );
    drop(agent);
    fs::remove_dir_all(root).expect("remove registry test home");
}

#[test]
fn unknown_provider_fails_closed_without_appending_an_assistant_message() {
    let (root, home) = temp_home("unknown-provider");
    let agent = Agent::open(
        home,
        ProviderRoute {
            provider: "not-registered".into(),
            model: "fixture-model".into(),
            base_url: None,
        },
    )
    .expect("open unknown-provider agent");

    let error = agent
        .chat("should fail closed", None, None)
        .expect_err("unknown provider must fail closed");
    assert!(error.to_string().contains("unsupported provider"));
    let session = agent
        .sessions(10)
        .expect("list failed provider session")
        .into_iter()
        .next()
        .expect("failed provider still creates a durable user turn");
    assert_eq!(session.message_count, 1);
    let resumed = agent
        .resume(&session.id)
        .expect("resume failed provider turn");
    assert_eq!(resumed.messages.len(), 1);
    assert_eq!(resumed.messages[0].role, "user");
    drop(agent);

    fs::remove_dir_all(root).expect("remove unknown provider test home");
}

#[test]
fn malformed_loopback_response_does_not_append_an_assistant_message_or_log_body() {
    let server = fixture_server(http_response(
        200,
        "application/json",
        "not-json-fixture-sensitive-value",
    ));
    let (root, home) = temp_home("malformed-response");
    let agent = custom_agent(home, &server.base_url);

    let error = agent
        .chat("malformed", None, None)
        .expect_err("malformed provider response must fail");
    assert!(error.to_string().contains("invalid JSON"));
    assert!(!error.to_string().contains("fixture-sensitive-value"));
    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], false);
    let session = agent
        .sessions(10)
        .expect("list malformed provider session")
        .into_iter()
        .next()
        .expect("malformed provider session");
    assert_eq!(session.message_count, 1);
    assert_eq!(agent.resume(&session.id).unwrap().messages.len(), 1);
    drop(agent);

    fs::remove_dir_all(root).expect("remove malformed response test home");
}

#[test]
fn streaming_sse_fixture_parser_rejects_malformed_events() {
    let error = parse_streaming_sse(b"data: not-json\n\n").expect_err("invalid SSE JSON");
    assert!(error.message.contains("invalid SSE JSON"));
    assert!(!error.message.contains("not-json"));
}

#[test]
fn streaming_sse_is_reachable_from_agent_chat_and_persists_one_assistant_message() {
    let server = fixture_server(http_response(200, "text/event-stream", STREAMING_SSE_BODY));
    let (root, home) = temp_home("streaming-success");
    let agent = custom_agent(home, &server.base_url);

    let (session_id, response) = agent
        .chat_with_mode("stream this", None, None, CompletionMode::Streaming)
        .expect("streaming provider chat");
    assert_eq!(response, "hello");
    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);
    let resumed = agent
        .resume(&session_id)
        .expect("resume streaming transcript");
    assert_eq!(resumed.session.message_count, 2);
    assert_eq!(resumed.messages[1].role, "assistant");
    assert_eq!(resumed.messages[1].content, "hello");
    drop(agent);

    fs::remove_dir_all(root).expect("remove streaming provider test home");
}

#[test]
fn streaming_sse_over_chunked_loopback_is_reachable_from_agent_chat() {
    let server = fixture_server(chunked_http_response(
        200,
        "text/event-stream",
        STREAMING_SSE_BODY,
    ));
    let (root, home) = temp_home("streaming-chunked");
    let agent = custom_agent(home, &server.base_url);

    let (session_id, response) = agent
        .chat_with_mode("stream this", None, None, CompletionMode::Streaming)
        .expect("chunked streaming provider chat");
    assert_eq!(response, "hello");
    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);
    let resumed = agent
        .resume(&session_id)
        .expect("resume chunked streaming transcript");
    assert_eq!(resumed.session.message_count, 2);
    assert_eq!(resumed.messages[1].role, "assistant");
    assert_eq!(resumed.messages[1].content, "hello");
    drop(agent);

    fs::remove_dir_all(root).expect("remove chunked streaming test home");
}

#[test]
fn chunked_json_loopback_response_is_reachable_from_agent_chat() {
    let body = r#"{"choices":[{"message":{"content":"chunked json"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(chunked_http_response(200, "application/json", body));
    let (root, home) = temp_home("chunked-json");
    let agent = custom_agent(home, &server.base_url);

    let (session_id, response) = agent
        .chat("chunked", None, None)
        .expect("chunked JSON provider chat");
    assert_eq!(response, "chunked json");
    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], false);
    let resumed = agent
        .resume(&session_id)
        .expect("resume chunked JSON transcript");
    assert_eq!(resumed.session.message_count, 2);
    assert_eq!(resumed.messages[1].content, "chunked json");
    drop(agent);

    fs::remove_dir_all(root).expect("remove chunked JSON test home");
}

#[test]
fn http_status_error_through_agent_appends_no_assistant_message_and_does_not_echo_body() {
    let body = r#"{"error":{"message":"fixture-sensitive-status-body"}}"#;
    let server = fixture_server(http_response(503, "application/json", body));
    let (root, home) = temp_home("http-status");
    let agent = custom_agent(home, &server.base_url);

    let error = agent
        .chat("status", None, None)
        .expect_err("HTTP status error must fail the chat");
    assert!(error.to_string().contains("503"));
    assert!(!error.to_string().contains("fixture-sensitive-status-body"));
    let _request = server.finish();
    let session = agent
        .sessions(10)
        .expect("list status-error session")
        .into_iter()
        .next()
        .expect("status-error session");
    assert_eq!(session.message_count, 1);
    assert_eq!(agent.resume(&session.id).unwrap().messages.len(), 1);
    drop(agent);

    fs::remove_dir_all(root).expect("remove HTTP status test home");
}

#[test]
fn read_timeout_through_agent_appends_no_assistant_message() {
    let body = r#"{"choices":[{"message":{"content":"late"}}]}"#;
    let server = fixture_server_with_delay(
        http_response(200, "application/json", body),
        Duration::from_millis(300),
    );
    let mut registry = ProviderRegistry::new();
    registry
        .register("short-timeout", build_short_timeout_provider)
        .expect("register short-timeout provider");
    let (root, home) = temp_home("read-timeout");
    let agent = Agent::open_with_registry(
        home,
        ProviderRoute {
            provider: "short-timeout".into(),
            model: "fixture-model".into(),
            base_url: Some(server.base_url.clone()),
        },
        registry,
    )
    .expect("open short-timeout agent");

    let error = agent
        .chat("timeout", None, None)
        .expect_err("read timeout must fail the chat");
    assert!(error.to_string().contains("response read"));
    let _request = server.finish();
    let session = agent
        .sessions(10)
        .expect("list timeout session")
        .into_iter()
        .next()
        .expect("timeout session");
    assert_eq!(session.message_count, 1);
    assert_eq!(agent.resume(&session.id).unwrap().messages.len(), 1);
    drop(agent);

    fs::remove_dir_all(root).expect("remove read timeout test home");
}

#[test]
fn local_tool_calling_request_without_system_keeps_the_existing_message_list() {
    let response_body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(http_response(200, "application/json", response_body));
    let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model");
    let messages = vec![ProviderMessage::user("hello")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "fixture-model",
            messages: &messages,
            tools: &[],
            system: None,
        })
        .expect("local tool-calling response");
    assert_eq!(response.content, "ok");

    let body = request_body(&server.finish());
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "hello"}])
    );
    assert_eq!(body["stream"], false);
    assert!(
        body.get("tools").is_none(),
        "empty tools must be omitted for Deploy-compatible endpoints"
    );
}

#[derive(Default)]
struct CollectedDeltas(Vec<ProviderDelta>);

impl DeltaSink for CollectedDeltas {
    fn on_delta(&mut self, delta: ProviderDelta) {
        self.0.push(delta);
    }
}

#[test]
fn openai_chat_stream_feeds_text_reasoning_and_tool_call_deltas() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Paris\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let mut sink = CollectedDeltas::default();
    let response =
        parse_streaming_sse_with_sink(body.as_bytes(), Some(&mut sink)).expect("stream deltas");

    assert_eq!(response.content, "hel");
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("hel".into()),
            ProviderDelta::Reasoning("think".into()),
            ProviderDelta::ToolCallStart {
                id: "call_1".into(),
                name: "get_weather".into(),
            },
            ProviderDelta::ToolCallArgs(r#"{"city":"#.into()),
            ProviderDelta::ToolCallArgs(r#""Paris"}"#.into()),
            ProviderDelta::ToolCallEnd {
                id: "call_1".into(),
            },
        ]
    );
}

#[test]
fn tool_calling_stream_turn_emits_one_text_delta_per_provider_chunk() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"c\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let server = fixture_server(http_response(200, "text/event-stream", body));
    let (root, home) = temp_home("tool-stream-deltas");
    let agent = custom_agent(home, &server.base_url);

    let mut events = Vec::new();
    let (_session, content) = agent
        .chat_with_tools_streaming(
            "stream three",
            None,
            None,
            &AgentToolOptions::default(),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect("streaming tool turn");
    assert_eq!(content, "abc");
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["text_delta", "text_delta", "text_delta", "turn_done"]
    );
    let texts = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(texts, ["a", "b", "c"]);
    let request = request_body(&server.finish());
    assert_eq!(request["stream"], true);
    drop(agent);

    fs::remove_dir_all(root).expect("remove tool stream delta test home");
}

#[test]
fn tool_calling_request_carries_the_assembled_system_prompt() {
    let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(http_response(200, "application/json", body));
    let (root, home) = temp_home("tool-system-prompt");
    fs::create_dir_all(home.home.join("memories")).expect("create memories directory");
    fs::write(
        home.home.join("memories").join("MEMORY.md"),
        "profile fact: prefers terse answers",
    )
    .expect("write memory store");
    let agent = custom_agent(home, &server.base_url);

    let response = agent
        .chat_with_tools_options("hello", None, None, &AgentToolOptions::default())
        .expect("tool turn with system prompt");
    assert_eq!(response.1, "ok");

    let request = request_body(&server.finish());
    let messages = request["messages"]
        .as_array()
        .expect("request messages array");
    assert_eq!(messages[0]["role"], "system");
    let system = messages[0]["content"].as_str().expect("system content");
    assert!(system.contains("Hermes Agent"));
    assert!(system.contains("MEMORY (your personal notes)"));
    assert!(system.contains("profile fact: prefers terse answers"));
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hello");
    drop(agent);

    fs::remove_dir_all(root).expect("remove tool system prompt test home");
}

#[test]
fn text_chat_request_carries_soul_memory_and_skills_system_prompt() {
    let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(http_response(200, "application/json", body));
    let (root, home) = temp_home("text-system-prompt");
    fs::write(home.soul_file(), "SOUL-MARKER: You are Hermex.\n").expect("write SOUL.md");
    fs::create_dir_all(home.home.join("memories")).expect("create memories directory");
    fs::write(
        home.home.join("memories").join("MEMORY.md"),
        "memory fact: prefers short answers",
    )
    .expect("write memory store");
    fs::create_dir_all(home.skills_dir().join("demo-skill")).expect("create skill directory");
    fs::write(
        home.skills_dir().join("demo-skill").join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill.\n---\nDemo body.\n",
    )
    .expect("write skill");
    let agent = custom_agent(home, &server.base_url);

    let response = agent
        .chat_with_mode("hello", None, None, CompletionMode::NonStreaming)
        .expect("text chat with profile system prompt");
    assert_eq!(response.1, "ok");

    let request = request_body(&server.finish());
    let messages = request["messages"].as_array().expect("messages array");
    assert_eq!(messages[0]["role"], "system");
    let system = messages[0]["content"].as_str().expect("system content");
    assert!(system.contains("SOUL-MARKER: You are Hermex."));
    assert!(system.contains("memory fact: prefers short answers"));
    assert!(system.contains("demo-skill"));
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hello");
    drop(agent);
    fs::remove_dir_all(root).expect("remove text system prompt test home");
}

#[test]
fn named_custom_provider_in_profile_routes_tool_turn_with_stored_url_model_and_key() {
    let body = r#"{"choices":[{"message":{"content":"named ok"},"finish_reason":"stop"}]}"#;
    let server = fixture_server(http_response(200, "application/json", body));
    let (root, home) = temp_home("named-custom-provider");
    fs::write(
        home.config_path(),
        format!(
            "model:\n  provider: labmock\n  default: lab-model\n  base_url: {url}\n  api_mode: chat_completions\n  key_env: CUSTOM_ENDPOINT_LABMOCK_API_KEY\nproviders:\n  labmock:\n    name: Lab Mock\n    base_url: {url}\n    model: lab-model\n    models:\n      lab-model: {{}}\n    api_mode: chat_completions\n    key_env: CUSTOM_ENDPOINT_LABMOCK_API_KEY\n",
            url = server.base_url
        ),
    )
    .expect("write named custom provider config");
    fs::write(
        home.home.join(".env"),
        "CUSTOM_ENDPOINT_LABMOCK_API_KEY=sk-lab-named\n",
    )
    .expect("write named custom provider env");

    let config = hermes_agent_rs::config::load(&home, false).expect("profile config loads");
    let route = hermes_agent_rs::provider::route_with_base_url(&config, None, None, None)
        .expect("named custom provider route resolves");
    assert_eq!(route.provider, "labmock");
    assert_eq!(route.model, "lab-model");
    assert_eq!(route.base_url.as_deref(), Some(server.base_url.as_str()));

    let agent = Agent::open(home, route).expect("open named custom provider agent");
    let (_session, content) = agent
        .chat_with_tools_options("hello named", None, None, &AgentToolOptions::default())
        .expect("named custom provider tool turn");
    assert_eq!(content, "named ok");
    let raw = server.finish();
    let request = request_body(&raw);
    assert_eq!(request["model"], "lab-model");
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    let head = std::str::from_utf8(&raw[..header_end]).expect("UTF-8 request head");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-lab-named"),
        "{head}"
    );
    drop(agent);
    fs::remove_dir_all(root).expect("remove named custom provider test home");
}

#[test]
fn keyless_remote_custom_provider_refuses_with_actionable_env_hint() {
    let (root, home) = temp_home("keyless-custom-provider");
    fs::write(
        home.config_path(),
        "model:\n  provider: chatgpt-responses\n  default: gpt-5.6-luna\n  base_url: https://api.openai.com/v1\n  api_mode: codex_responses\nproviders:\n  chatgpt-responses:\n    name: ChatGPT\n    base_url: https://api.openai.com/v1\n    model: gpt-5.6-luna\n    api_mode: codex_responses\n",
    )
    .expect("write keyless custom provider config");

    let config = hermes_agent_rs::config::load(&home, false).expect("profile config loads");
    let route = hermes_agent_rs::provider::route_with_base_url(&config, None, None, None)
        .expect("named custom provider route resolves");
    assert_eq!(route.provider, "chatgpt-responses");

    let agent = Agent::open(home, route).expect("open keyless custom provider agent");
    let error = agent
        .chat_with_tools_options("hello", None, None, &AgentToolOptions::default())
        .expect_err("keyless remote custom provider must refuse with guidance");
    let message = error.to_string();
    assert!(
        message.contains("custom provider \"ChatGPT\" (chatgpt-responses)"),
        "message names the entry: {message}"
    );
    assert!(
        message.contains("codex_responses"),
        "message names the API mode: {message}"
    );
    assert!(
        message.contains("CUSTOM_ENDPOINT_CHATGPT_RESPONSES_API_KEY"),
        "message names the env var to set: {message}"
    );
    drop(agent);
    fs::remove_dir_all(root).expect("remove keyless custom provider test home");
}

fn write_http_chunk(stream: &mut TcpStream, body: &str) {
    write!(stream, "{:X}\r\n", body.len()).expect("write chunk size");
    stream.write_all(body.as_bytes()).expect("write chunk body");
    stream.write_all(b"\r\n").expect("write chunk boundary");
    stream.flush().expect("flush chunk");
}

#[test]
fn streaming_deltas_are_delivered_before_the_provider_response_completes() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind incremental fixture");
    let port = listener
        .local_addr()
        .expect("incremental fixture address")
        .port();
    let (request_sender, request_receiver) = mpsc::channel();
    let (delta_sender, delta_receiver) = mpsc::channel();
    let join = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        let mut request = Vec::new();
        stream
            .read_to_end(&mut request)
            .expect("read provider request");
        request_sender.send(request).expect("capture request");
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .expect("write stream headers");
        stream.flush().expect("flush stream headers");
        write_http_chunk(
            &mut stream,
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n",
        );
        let delivered = delta_receiver.recv_timeout(Duration::from_secs(5)).is_ok();
        write_http_chunk(
            &mut stream,
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"c\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        stream.write_all(b"0\r\n\r\n").expect("finish chunked body");
        stream.flush().expect("flush stream tail");
        delivered
    });

    let (root, home) = temp_home("stream-incremental");
    let agent = custom_agent(home, &format!("http://127.0.0.1:{port}"));
    let mut events = Vec::new();
    let mut emit = |event: TurnEvent| {
        if matches!(event, TurnEvent::TextDelta { .. }) {
            let _ = delta_sender.send(());
        }
        events.push(event);
        Ok(())
    };
    let (_session, content) = agent
        .chat_with_tools_streaming(
            "stream now",
            None,
            None,
            &AgentToolOptions::default(),
            &mut emit,
        )
        .expect("incremental streaming turn");
    assert_eq!(content, "abc");
    assert!(
        join.join().expect("incremental fixture thread"),
        "the first delta must be delivered before the response completes"
    );
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["text_delta", "text_delta", "text_delta", "turn_done"]
    );
    let request = request_receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("captured streaming request");
    assert_eq!(request_body(&request)["stream"], true);
    drop(agent);

    fs::remove_dir_all(root).expect("remove incremental streaming test home");
}
