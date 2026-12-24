//! Kernel witnesses: deterministic system prompt assembly, typed streaming events,
//! cancellation boundaries, memory injection and turn-loop error shaping.
//!
//! Every tool turn enters through the public `Agent` API. Provider traffic is a loopback
//! OpenAI-compatible fixture; no live network or credential is used.

use hermes_agent_rs::agent::{
    build_system_prompt, load_memory_injection, Agent, AgentToolOptions, SystemPromptInput,
    TurnEvent, HERMES_AGENT_IDENTITY, HERMES_OUTPUT_RULES, MEMORY_ENTRY_DELIMITER,
    SYSTEM_PROMPT_ORDER,
};
use hermes_agent_rs::compress::{
    apply_live_compaction_settings, estimate_tokens, merge_interim_reasoning_items,
    prune_pre_checkpoint_items, Budget, NativeCompactionAgent, NativeCompactionMode,
    RETAINED_SUMMARY_TOKEN_BUDGET, RETAINED_USER_MESSAGE_TOKEN_BUDGET,
};
use hermes_agent_rs::controls::CancelReason;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{SessionMessage, SessionStore, UsageRecord};
use hermes_agent_rs::provider::ProviderRoute;
use hermes_agent_rs::tools::CancelToken;
use hermes_agent_rs::turns::{TurnError, TurnExecutor, TurnWait};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn wait_for_request(&self) -> Vec<u8> {
        self.requests
            // Generous on purpose: the fixture server accepts on a loopback socket, and 10s was
            // not enough whenever another lane compiled alongside this suite.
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
    fixture_server_with_delay(responses, Duration::ZERO)
}

fn fixture_server_with_delay(responses: Vec<String>, delay: Duration) -> FixtureServer {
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
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let _ = stream.write_all(response.as_bytes());
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

fn http_response(status: u16, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn json_response(body: &str) -> String {
    http_response(200, "application/json", body)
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
    json_response(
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
    json_response(
        &json!({
            "choices": [{
                "message": {"content": content},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    )
}

fn streaming_body(chunks: &[&str]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": chunk}, "finish_reason": null}]})
        ));
    }
    body.push_str("data: [DONE]\n\n");
    http_response(200, "text/event-stream", &body)
}

fn streaming_sse(body: String) -> String {
    http_response(200, "text/event-stream", &body)
}

fn streaming_final_body(content: &str) -> String {
    let mut body = String::new();
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {"content": content}, "finish_reason": null}]})
    ));
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
    ));
    body.push_str("data: [DONE]\n\n");
    streaming_sse(body)
}

fn streaming_tool_call_body(calls: &[(&str, &str, &str)], content: Option<&str>) -> String {
    let deltas = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            })
        })
        .collect::<Vec<_>>();
    let mut body = String::new();
    if let Some(content) = content.filter(|content| !content.is_empty()) {
        body.push_str(&format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": content}, "finish_reason": null}]})
        ));
    }
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {"tool_calls": deltas}, "finish_reason": null}]})
    ));
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    ));
    body.push_str("data: [DONE]\n\n");
    streaming_sse(body)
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
        "hermes-rs-agent-kernel-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create kernel test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict kernel test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve kernel test home");
    home.ensure().expect("ensure kernel test home");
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

fn roles(messages: &[SessionMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.role.as_str())
        .collect()
}

fn transcript_shape(
    messages: &[SessionMessage],
) -> Vec<(
    String,
    String,
    Option<String>,
    Option<String>,
    Option<Value>,
)> {
    messages
        .iter()
        .map(|message| {
            (
                message.role.clone(),
                message.content.clone(),
                message.tool_name.clone(),
                message.tool_call_id.clone(),
                message.tool_calls.clone(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// System prompt
// ---------------------------------------------------------------------------

#[test]
fn system_prompt_has_stable_order_and_identical_bytes() {
    let input = SystemPromptInput::new(
        "IDENTITY-BODY",
        "MEMORY-BODY",
        "PROJECT-BODY",
        "TOOLS-BODY",
        "OUTPUT-BODY",
    );
    let budget = Budget::new(10_000, 0);
    let first = build_system_prompt(&input, &budget);
    let second = build_system_prompt(&input, &budget);

    assert_eq!(
        first, second,
        "same inputs must produce byte-identical output"
    );
    assert_eq!(
        first
            .sections
            .iter()
            .map(|section| section.kind)
            .collect::<Vec<_>>(),
        SYSTEM_PROMPT_ORDER
    );
    let position = |needle: &str| first.text.find(needle).expect("section present");
    assert!(position("IDENTITY-BODY") < position("MEMORY-BODY"));
    assert!(position("MEMORY-BODY") < position("PROJECT-BODY"));
    assert!(position("PROJECT-BODY") < position("TOOLS-BODY"));
    assert!(position("TOOLS-BODY") < position("OUTPUT-BODY"));
    assert!(!first.truncated);
    assert!(first.fits_reserve());
}

#[test]
fn system_prompt_budget_elides_every_section_without_dropping_any() {
    let section = "section text ".repeat(2_000);
    let input = SystemPromptInput::new(&section, &section, &section, &section, &section);
    let budget = Budget::new(420, 20);
    let prompt = build_system_prompt(&input, &budget);

    assert!(prompt.truncated);
    assert!(prompt.used_tokens <= 400, "{} > 400", prompt.used_tokens);
    assert_eq!(prompt.used_tokens, estimate_tokens(&prompt.text));
    assert!(prompt.fits_reserve());
    for kind in SYSTEM_PROMPT_ORDER {
        let rendered = prompt.section(kind).expect("protected section present");
        assert!(
            !rendered.text.is_empty(),
            "{} was dropped under budget",
            kind.as_str()
        );
        assert!(rendered.truncated);
    }
    assert!(prompt.text.contains("⟪HERMES-CONTEXT-COMPRESSION: "));
}

#[test]
fn system_prompt_does_not_starve_small_protected_sections_for_a_huge_one() {
    let huge = "huge ".repeat(10_000);
    let input =
        SystemPromptInput::new("IDENTITY-MARK", &huge, "PROJECT-MARK", &huge, "OUTPUT-MARK");
    let prompt = build_system_prompt(&input, &Budget::new(300, 0));

    assert!(prompt.text.contains("IDENTITY-MARK"));
    assert!(prompt.text.contains("PROJECT-MARK"));
    assert!(prompt.text.contains("OUTPUT-MARK"));
    assert!(prompt.used_tokens <= 300);
}

#[test]
fn agent_system_prompt_uses_oracle_identity_and_output_rules() {
    let (root, home) = temp_home("prompt-agent");
    let directory = home.home.join("memories");
    fs::create_dir_all(&directory).expect("create prompt memories directory");
    fs::write(directory.join("MEMORY.md"), "profile fact: runs arch linux")
        .expect("write prompt memory");
    let agent = Agent::open(
        home,
        ProviderRoute {
            provider: "mock".into(),
            model: "mock".into(),
            base_url: None,
        },
    )
    .expect("open mock agent");

    let prompt = agent.system_prompt("PROJECT-CONTEXT", &Budget::new(10_000, 0));
    assert!(prompt.text.contains(HERMES_AGENT_IDENTITY));
    assert!(prompt.text.contains(HERMES_OUTPUT_RULES));
    assert!(prompt.text.contains("PROJECT-CONTEXT"));
    assert!(prompt.text.contains("MEMORY (your personal notes)"));
    assert!(prompt.text.contains("profile fact: runs arch linux"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove prompt test home");
}

// ---------------------------------------------------------------------------
// Memory injection
// ---------------------------------------------------------------------------

#[test]
fn memory_injection_reads_both_stores_and_trims_oldest_whole_entries() {
    let (root, home) = temp_home("memory");
    let directory = home.home.join("memories");
    fs::create_dir_all(&directory).expect("create memories directory");
    let oldest = format!("oldest {}", "a".repeat(900));
    let middle = format!("middle {}", "b".repeat(900));
    let newest = format!("newest {}", "c".repeat(900));
    fs::write(
        directory.join("MEMORY.md"),
        [oldest.as_str(), middle.as_str(), newest.as_str()].join(MEMORY_ENTRY_DELIMITER),
    )
    .expect("write memory store");
    fs::write(directory.join("USER.md"), "prefers terse answers").expect("write user store");

    let injection = load_memory_injection(&home);
    assert!(injection.memory.trimmed);
    assert_eq!(injection.memory.dropped_entries, 1);
    assert_eq!(injection.memory.entries, 2);
    assert!(!injection.memory.text.contains("oldest "));
    assert!(injection
        .memory
        .text
        .contains("MEMORY (your personal notes)"));
    assert!(
        injection
            .memory
            .text
            .ends_with(&format!("{middle}{MEMORY_ENTRY_DELIMITER}{newest}")),
        "the retained entries must stay whole"
    );
    assert!(injection
        .user
        .text
        .contains("USER PROFILE (who the user is)"));
    assert!(injection.user.text.contains("prefers terse answers"));
    assert!(!injection.user.trimmed);

    fs::remove_dir_all(root).expect("remove memory test home");
}

#[test]
fn missing_memory_files_are_empty_not_errors() {
    let (root, home) = temp_home("memory-missing");
    let injection = load_memory_injection(&home);
    assert!(injection.is_empty());
    assert_eq!(injection.text(), "");
    fs::remove_dir_all(root).expect("remove empty memory test home");
}

// ---------------------------------------------------------------------------
// Streaming events
// ---------------------------------------------------------------------------

#[test]
fn tool_turn_events_are_typed_and_match_the_non_streaming_transcript() {
    let response = vec![
        streaming_tool_call_body(
            &[(
                "call_echo",
                "port_probe_echo",
                r#"{"message":"hello","uppercase":true}"#,
            )],
            None,
        ),
        streaming_final_body("done"),
        tool_call_body(
            &[(
                "call_echo",
                "port_probe_echo",
                r#"{"message":"hello","uppercase":true}"#,
            )],
            None,
        ),
        final_body("done"),
    ];
    let server = fixture_server(response);
    let (root, home) = temp_home("stream-events");
    let agent = custom_agent(&home, &server.base_url);

    let mut events = Vec::new();
    let (streamed_session, content) = agent
        .chat_with_tools_streaming(
            "please echo",
            None,
            Some("streamed"),
            &AgentToolOptions::default(),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect("streamed tool turn");
    assert_eq!(content, "done");
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["tool_start", "tool_result", "text_delta", "turn_done"]
    );
    match &events[0] {
        TurnEvent::ToolStart {
            call_id,
            name,
            arguments,
        } => {
            assert_eq!(call_id, "call_echo");
            assert_eq!(name, "port_probe_echo");
            assert!(arguments.contains("uppercase"));
        }
        other => panic!("expected tool_start, got {other:?}"),
    }
    match &events[1] {
        TurnEvent::ToolResult {
            call_id,
            name,
            content,
            is_error,
        } => {
            assert_eq!(call_id, "call_echo");
            assert_eq!(name, "port_probe_echo");
            assert!(!is_error);
            let value: Value = serde_json::from_str(content).expect("tool result JSON");
            assert_eq!(value["echo"], "HELLO");
        }
        other => panic!("expected tool_result, got {other:?}"),
    }
    match &events[3] {
        TurnEvent::TurnDone {
            session_id,
            content,
            ..
        } => {
            assert_eq!(session_id, &streamed_session);
            assert_eq!(content, "done");
        }
        other => panic!("expected turn_done, got {other:?}"),
    }

    let (plain_session, plain_content) = agent
        .chat_with_tools_options(
            "please echo",
            None,
            Some("plain"),
            &AgentToolOptions::default(),
        )
        .expect("non-streaming tool turn");
    assert_eq!(plain_content, "done");
    let requests = server.finish();
    assert_eq!(requests.len(), 4);

    let streamed = agent.resume(&streamed_session).expect("resume streamed");
    let plain = agent.resume(&plain_session).expect("resume plain");
    assert_eq!(
        roles(&streamed.messages),
        ["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(
        transcript_shape(&streamed.messages),
        transcript_shape(&plain.messages),
        "streaming and non-streaming turns must persist the same transcript"
    );

    drop(agent);
    fs::remove_dir_all(root).expect("remove stream test home");
}

#[test]
fn text_streaming_uses_the_provider_sse_path() {
    let server = fixture_server(vec![streaming_body(&["Hello ", "world"])]);
    let (root, home) = temp_home("stream-text");
    let agent = custom_agent(&home, &server.base_url);

    let mut events = Vec::new();
    let (session, content) = agent
        .chat_streaming("greet", None, Some("sse"), &mut |event| {
            events.push(event);
            Ok(())
        })
        .expect("streaming text turn");
    assert_eq!(content, "Hello world");
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["text_delta", "text_delta", "turn_done"]
    );
    match &events[0] {
        TurnEvent::TextDelta { text } => assert_eq!(text, "Hello "),
        other => panic!("expected text_delta, got {other:?}"),
    }
    match &events[1] {
        TurnEvent::TextDelta { text } => assert_eq!(text, "world"),
        other => panic!("expected text_delta, got {other:?}"),
    }
    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["stream"], true);
    let resumed = agent.resume(&session).expect("resume SSE session");
    assert_eq!(roles(&resumed.messages), ["user", "assistant"]);
    assert_eq!(resumed.messages[1].content, "Hello world");

    drop(agent);
    fs::remove_dir_all(root).expect("remove SSE test home");
}

#[test]
fn provider_error_mid_round_emits_error_and_never_fabricates_an_answer() {
    let server = fixture_server(vec![
        streaming_tool_call_body(
            &[("call_echo", "port_probe_echo", r#"{"message":"x"}"#)],
            None,
        ),
        http_response(500, "application/json", r#"{"error":"upstream failed"}"#),
    ]);
    let (root, home) = temp_home("stream-error");
    let agent = custom_agent(&home, &server.base_url);

    let mut events = Vec::new();
    let error = agent
        .chat_with_tools_streaming(
            "fail",
            None,
            Some("error"),
            &AgentToolOptions::default(),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .expect_err("provider failure must abort the turn");
    assert!(error.to_string().contains("500"), "{error}");
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["tool_start", "tool_result", "error"]
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, TurnEvent::TurnDone { .. })));
    let _ = server.finish();

    let sessions = SessionStore::open(&home)
        .expect("open error store")
        .list(10)
        .expect("list sessions");
    let session = sessions.first().expect("error session").id.clone();
    let resumed = agent.resume(&session).expect("resume error transcript");
    assert_eq!(roles(&resumed.messages), ["user", "assistant", "tool"]);

    drop(agent);
    fs::remove_dir_all(root).expect("remove error test home");
}

#[test]
fn cancellation_during_a_provider_call_commits_no_assistant_row_and_stays_resumable() {
    let server = fixture_server_with_delay(
        vec![streaming_final_body("must not persist")],
        Duration::from_millis(250),
    );
    let (root, home) = temp_home("cancel-stream");
    let agent_home = home.clone();
    let cancel = CancelToken::new();
    let turn_cancel = cancel.clone();
    let base_url = server.base_url.clone();
    let worker = thread::spawn(move || {
        let agent = custom_agent(&agent_home, &base_url);
        let options = AgentToolOptions {
            cancel: Some(turn_cancel),
            ..AgentToolOptions::default()
        };
        let mut events = Vec::new();
        let result = agent.chat_with_tools_streaming(
            "cancel me",
            None,
            Some("cancel"),
            &options,
            &mut |event| {
                events.push(event);
                Ok(())
            },
        );
        (result, events)
    });

    let _request = server.wait_for_request();
    cancel.cancel();
    let (result, events) = worker.join().expect("cancel worker");
    let error = result.expect_err("cancelled turn must not succeed");
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(events
        .iter()
        .any(|event| matches!(event, TurnEvent::Error { .. })));
    assert!(!events
        .iter()
        .any(|event| matches!(event, TurnEvent::TurnDone { .. })));
    let _ = server.finish();

    let store = SessionStore::open(&home).expect("open cancel store");
    let session = store
        .list(10)
        .expect("list cancel sessions")
        .into_iter()
        .next()
        .expect("cancel session")
        .id;
    let resumed = store.resume(&session).expect("resume cancelled transcript");
    assert_eq!(
        roles(&resumed.messages),
        ["user"],
        "a cancel during the provider call commits no assistant row"
    );

    let recovery = fixture_server(vec![final_body("recovered")]);
    let agent = custom_agent(&home, &recovery.base_url);
    let (same_session, content) = agent
        .chat_with_tools_options("resume", Some(&session), None, &AgentToolOptions::default())
        .expect("cancelled session stays resumable");
    assert_eq!(same_session, session);
    assert_eq!(content, "recovered");
    let _ = recovery.finish();

    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove cancel test home");
}

#[test]
fn cancelled_pending_turn_is_released_exactly_once() {
    let executor = TurnExecutor::new();
    let binding = executor
        .bind("default", "subject", "session", 1, 1)
        .expect("bind turn");
    let pending = executor
        .register(&binding, "srq-kernel", Duration::from_secs(5))
        .expect("register pending turn");
    let cancel = CancelToken::new();
    let wait_cancel = cancel.clone();
    let worker = thread::spawn(move || pending.wait(Some(&wait_cancel)));

    cancel.cancel();
    assert_eq!(
        worker.join().expect("pending worker"),
        TurnWait::Cancelled(CancelReason::Interrupted)
    );
    assert_eq!(executor.pending_count(), 0, "pending turn must be released");
    let second = executor.cancel_turn(&binding, "srq-kernel", CancelReason::Interrupted);
    assert!(
        matches!(
            second,
            Err(TurnError::UnknownTurn) | Err(TurnError::AlreadySettled)
        ),
        "a released turn cannot be released twice: {second:?}"
    );
}

#[test]
fn tool_round_cap_refuses_the_over_limit_round_before_any_second_round_event() {
    let calls = [("call_echo", "port_probe_echo", r#"{"message":"x"}"#)];
    let server = fixture_server(vec![
        streaming_tool_call_body(&calls, None),
        streaming_tool_call_body(&calls, None),
    ]);
    let (root, home) = temp_home("round-cap");
    let agent = custom_agent(&home, &server.base_url);
    let options = AgentToolOptions {
        max_rounds: 1,
        ..AgentToolOptions::default()
    };

    let mut events = Vec::new();
    let error = agent
        .chat_with_tools_streaming("loop", None, None, &options, &mut |event| {
            events.push(event);
            Ok(())
        })
        .expect_err("second tool round is refused");
    assert!(error.to_string().contains("maximum"), "{error}");
    assert_eq!(
        events.iter().map(TurnEvent::kind).collect::<Vec<_>>(),
        vec!["tool_start", "tool_result", "error"]
    );
    let requests = server.finish();
    assert_eq!(
        requests.len(),
        2,
        "the cap is checked after the provider reply"
    );

    let sessions = SessionStore::open(&home)
        .expect("open cap store")
        .list(10)
        .expect("list cap sessions");
    let session = sessions.first().expect("cap session").id.clone();
    let resumed = agent.resume(&session).expect("resume cap transcript");
    assert_eq!(roles(&resumed.messages), ["user", "assistant", "tool"]);

    drop(agent);
    fs::remove_dir_all(root).expect("remove cap test home");
}

#[test]
fn interim_reasoning_merge_keeps_prior_timing_items() {
    let deadline = json!({
        "type": "reasoning_deadline",
        "id": "rd_1",
        "deadline": "2026-12-07T14:20:00Z",
        "reason": "activated",
    });
    let reminder = json!({
        "type": "current_time_reminder",
        "id": "ctr_1",
        "current_time": "2026-12-07T13:20:00Z",
    });
    let clock_call = json!({
        "type": "clock_call",
        "id": "cc_1",
        "call_id": "k",
        "status": "completed",
    });
    let prior = vec![
        deadline.clone(),
        reminder.clone(),
        json!({"type": "compaction", "encrypted_content": "old"}),
        json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "a"}),
        clock_call.clone(),
    ];
    let newer = vec![
        json!({"type": "reasoning", "id": "rs_2", "encrypted_content": "b"}),
        clock_call.clone(),
    ];
    let merged = merge_interim_reasoning_items(&prior, &newer);
    let ids: Vec<&str> = merged
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(ids, ["rd_1", "ctr_1", "rs_2", "cc_1"]);
    assert!(merged.iter().any(|item| item == &deadline));
    assert!(merged.iter().any(|item| item == &reminder));
    assert_eq!(merged.iter().filter(|item| *item == &clock_call).count(), 1);
    assert!(merged
        .iter()
        .any(|item| item.get("encrypted_content") == Some(&json!("old"))));

    // A newer checkpoint still shadows prior checkpoints, but timing items survive.
    let newer_checkpoint = vec![
        json!({"type": "compaction", "encrypted_content": "new"}),
        json!({"type": "reasoning", "id": "rs_3", "encrypted_content": "c"}),
    ];
    let merged = merge_interim_reasoning_items(&prior, &newer_checkpoint);
    let ids: Vec<&str> = merged
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(ids, ["rd_1", "ctr_1", "cc_1", "rs_3"]);
    assert!(!merged
        .iter()
        .any(|item| item.get("encrypted_content") == Some(&json!("old"))));
}

#[test]
fn apply_live_compaction_settings_refreshes_policy_and_gates_without_resetting_route_verdicts() {
    let mut agent = NativeCompactionAgent {
        native_compaction_rejected: true,
        ..NativeCompactionAgent::default()
    };

    // Live reload parses the mode/threshold and both safety gates together. `enabled`
    // follows Python str(value).lower() in {"true", "1", "yes"} (no whitespace trim).
    apply_live_compaction_settings(
        &mut agent,
        &json!({
            "enabled": "YES",
            "checkpoint_required": "on",
            "codex_responses_native": "auto",
            "codex_responses_compact_threshold": "64000",
        }),
    );
    assert!(agent.compression_enabled);
    assert!(agent.compression_checkpoint_required);
    assert_eq!(
        agent.codex_responses_native_compaction,
        NativeCompactionMode::Auto
    );
    assert_eq!(agent.codex_responses_compact_threshold, Some(64_000));
    assert!(
        agent.native_compaction_rejected,
        "live reload must not clear a route's native-compaction rejection"
    );

    // Invalid thresholds fall back to the automatic threshold; booleans are never thresholds.
    apply_live_compaction_settings(
        &mut agent,
        &json!({
            "enabled": 1,
            "checkpoint_required": 0,
            "codex_responses_native": true,
            "codex_responses_compact_threshold": 1.5,
        }),
    );
    assert!(agent.compression_enabled);
    assert!(!agent.compression_checkpoint_required);
    assert_eq!(
        agent.codex_responses_native_compaction,
        NativeCompactionMode::Enabled
    );
    assert_eq!(agent.codex_responses_compact_threshold, None);

    // Missing keys restore the defaults: enabled, no checkpoint gate, auto mode.
    apply_live_compaction_settings(&mut agent, &json!({}));
    assert!(agent.compression_enabled);
    assert!(!agent.compression_checkpoint_required);
    assert_eq!(
        agent.codex_responses_native_compaction,
        NativeCompactionMode::Auto
    );
    assert_eq!(agent.codex_responses_compact_threshold, None);
    assert!(agent.native_compaction_rejected);

    // A non-truthy `enabled` (including an untrimmed string) disables compression.
    apply_live_compaction_settings(&mut agent, &json!({"enabled": " yes "}));
    assert!(!agent.compression_enabled);
}

#[test]
fn prune_pre_checkpoint_items_keeps_newest_checkpoint_run_and_retained_history() {
    let summary = json!({
        "role": "assistant",
        "content": "[CONTEXT SUMMARY]:\nStep 1 complete",
        "_compressed_summary": true,
    });
    let checkpoint_one = json!({"type": "compaction", "encrypted_content": "cp_1"});
    let checkpoint_two = json!({"type": "compaction", "encrypted_content": "cp_2"});
    let items = vec![
        json!({"role": "user", "content": "Ask 1"}),
        summary.clone(),
        json!({"role": "user", "content": "Ask 2"}),
        json!({"role": "assistant", "content": "Normal chatter to prune"}),
        checkpoint_one.clone(),
        checkpoint_two.clone(),
        json!({"role": "user", "content": "Ask 3"}),
    ];

    let pruned = prune_pre_checkpoint_items(
        &items,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        None,
        false,
    );

    assert_eq!(pruned[0], checkpoint_one);
    assert_eq!(pruned[1], checkpoint_two);
    let contents: Vec<&str> = pruned[2..]
        .iter()
        .map(|message| message["content"].as_str().expect("content"))
        .collect();
    assert_eq!(
        contents,
        [
            "Ask 1",
            "[CONTEXT SUMMARY]:\nStep 1 complete",
            "Ask 2",
            "Ask 3"
        ]
    );
    assert!(pruned.iter().any(|message| message == &summary));

    let twice = prune_pre_checkpoint_items(
        &pruned,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        None,
        false,
    );
    assert_eq!(twice, pruned);
}

#[test]
fn prune_pre_checkpoint_items_truncates_user_boundaries_by_token_budget() {
    // ASCII boundary keeps the head and prevents an older ask from replacing it.
    let items = vec![
        json!({"role": "user", "content": "older ask"}),
        json!({"role": "user", "content": "abcdefghij"}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
    ];
    let pruned =
        prune_pre_checkpoint_items(&items, 2, RETAINED_SUMMARY_TOKEN_BUDGET, true, None, false);
    assert_eq!(pruned.len(), 2);
    assert_eq!(
        pruned[0].get("type").and_then(Value::as_str),
        Some("compaction")
    );
    assert_eq!(
        pruned[1].get("content").and_then(Value::as_str),
        Some("abcdefgh")
    );

    // Non-ASCII boundaries use the same byte-aware rough estimate.
    for (content, expected) in [("привет", "прив"), ("汉字测试", "汉字")] {
        let items = vec![
            json!({"role": "user", "content": content}),
            json!({"type": "compaction", "encrypted_content": "cp"}),
        ];
        let pruned =
            prune_pre_checkpoint_items(&items, 2, RETAINED_SUMMARY_TOKEN_BUDGET, true, None, false);
        assert_eq!(
            pruned[1].get("content").and_then(Value::as_str),
            Some(expected),
            "{content}"
        );
        assert!(estimate_tokens(expected) <= 2);
    }

    // Text-only typed input_text parts truncate at the boundary while preserving metadata.
    let parts = vec![
        json!({"type": "input_text", "text": "hello", "metadata": {"k": "v"}}),
        json!({"type": "input_text", "text": "world"}),
    ];
    let items = vec![
        json!({"role": "user", "content": parts}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
    ];
    let pruned =
        prune_pre_checkpoint_items(&items, 3, RETAINED_SUMMARY_TOKEN_BUDGET, true, None, false);
    assert_eq!(
        pruned[1].get("content"),
        Some(&json!([
            {"type": "input_text", "text": "hello", "metadata": {"k": "v"}},
            {"type": "input_text", "text": "worl"}
        ]))
    );

    // Mixed-content boundary cannot truncate, so it also blocks older asks.
    let items = vec![
        json!({"role": "user", "content": "older ask"}),
        json!({"role": "user", "content": [
            {"type": "input_text", "text": "abcdefghij"},
            {"type": "input_image", "image_url": "data:image/png;base64,abc"}
        ]}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
    ];
    let pruned =
        prune_pre_checkpoint_items(&items, 2, RETAINED_SUMMARY_TOKEN_BUDGET, true, None, false);
    assert_eq!(pruned.len(), 1);
    assert_eq!(
        pruned[0].get("type").and_then(Value::as_str),
        Some("compaction")
    );

    // A recognized image-only user message is retained whole at one-token cost.
    let image = json!({"type": "input_image", "image_url": "data:image/png;base64,abc"});
    let items = vec![
        json!({"role": "user", "content": "older ask"}),
        json!({"role": "user", "content": [image]}),
        json!({"role": "user", "content": [{"type": "input_image", "image_url": "   "}]}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
    ];
    let pruned =
        prune_pre_checkpoint_items(&items, 1, RETAINED_SUMMARY_TOKEN_BUDGET, true, None, false);
    assert_eq!(pruned.len(), 2);
    assert_eq!(pruned[1], items[1]);
}

#[test]
fn prune_pre_checkpoint_items_truncates_delegated_brief_from_the_tail() {
    let items = vec![
        json!({"role": "user", "content": "abcdefghij"}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
    ];
    let sources = vec![
        json!({"role": "user", "content": "abcdefghij", "_delegated_brief": true}),
        json!({"role": "user", "content": "post"}),
    ];
    let head = prune_pre_checkpoint_items(
        &items,
        1,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        Some(&sources),
        false,
    );
    assert_eq!(head[1].get("content").and_then(Value::as_str), Some("abcd"));
    let tail = prune_pre_checkpoint_items(
        &items,
        1,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        Some(&sources),
        true,
    );
    assert_eq!(tail[1].get("content").and_then(Value::as_str), Some("ghij"));
}

#[test]
fn prune_pre_checkpoint_items_retains_only_canonical_summaries_whole() {
    const LEGACY: &str = "[CONTEXT SUMMARY]:\nbody";
    let merged = format!(
        "[PRIOR CONTEXT — for reference only; not a new message]\ntail\n\n\
         [END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]\n\n{LEGACY}\n\n\
         --- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---"
    );
    let items = vec![
        json!({
            "role": "assistant",
            "content": "[CONTEXT COMPACTION — REFERENCE ONLY] is the marker; the summary follows it."
        }),
        json!({"role": "user", "content": "## Summary\nplease summarize"}),
        json!({"role": "assistant", "content": LEGACY}),
        json!({"role": "assistant", "content": merged}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
        json!({"role": "user", "content": "post ask"}),
    ];
    let pruned = prune_pre_checkpoint_items(
        &items,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        None,
        false,
    );
    let contents: Vec<&str> = pruned
        .iter()
        .filter_map(|message| message.get("content").and_then(Value::as_str))
        .collect();
    assert_eq!(
        contents,
        [
            "## Summary\nplease summarize",
            LEGACY,
            merged.as_str(),
            "post ask"
        ]
    );
    assert!(!pruned.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains("is the marker"))
    }));
}

#[test]
fn prune_pre_checkpoint_items_drops_oversized_duplicate_or_disabled_summaries() {
    let long_summary = format!("[CONTEXT SUMMARY]:\n{}", "summary line ".repeat(500));
    let items = vec![
        json!({"role": "assistant", "content": long_summary}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
        json!({"role": "user", "content": "Ask"}),
    ];
    let pruned = prune_pre_checkpoint_items(
        &items,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        100,
        true,
        None,
        false,
    );
    let contents: Vec<&str> = pruned
        .iter()
        .filter_map(|message| message.get("content").and_then(Value::as_str))
        .collect();
    assert_eq!(contents, ["Ask"]);
    assert!(!contents
        .iter()
        .any(|content| content.starts_with("[CONTEXT SUMMARY]:")));

    const LEGACY: &str = "[CONTEXT SUMMARY]:\nsame body";
    let summary_cost = i64::try_from(estimate_tokens(LEGACY).max(1)).expect("token count");
    let items = vec![
        json!({"role": "assistant", "content": LEGACY, "_compressed_summary": true}),
        json!({"role": "user", "content": "mid ask"}),
        json!({"role": "assistant", "content": LEGACY, "_compressed_summary": true}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
        json!({"role": "user", "content": "post ask"}),
    ];
    let pruned = prune_pre_checkpoint_items(&items, 1_000, summary_cost, true, None, false);
    let matches = pruned
        .iter()
        .filter(|message| message.get("content").and_then(Value::as_str) == Some(LEGACY))
        .count();
    assert_eq!(matches, 1);
    assert!(pruned
        .iter()
        .any(|message| { message.get("content").and_then(Value::as_str) == Some("mid ask") }));

    let disabled = prune_pre_checkpoint_items(&items, 1_000, 10_000, false, None, false);
    assert!(!disabled
        .iter()
        .any(|message| { message.get("content").and_then(Value::as_str) == Some(LEGACY) }));
    assert_eq!(disabled.len(), 3);
    assert_eq!(
        disabled[1].get("content").and_then(Value::as_str),
        Some("mid ask")
    );
    assert_eq!(
        disabled[2].get("content").and_then(Value::as_str),
        Some("post ask")
    );
}

#[test]
fn prune_pre_checkpoint_items_reads_summary_from_source_when_item_was_lossy() {
    let source = json!({
        "role": "tool",
        "content": [
            {"type": "input_text", "text": "[CONTEXT SUMMARY]:"},
            {"type": "input_image", "image_url": "data:image/png;base64,abc"},
            {"type": "text", "text": "source body"}
        ]
    });
    let items = vec![
        json!({"type": "function_call_output", "call_id": "c1", "output": "dropped"}),
        json!({"type": "compaction", "encrypted_content": "cp"}),
        json!({"role": "user", "content": "next ask"}),
    ];
    let sources = vec![
        source,
        json!({"role": "assistant", "content": ""}),
        json!({"role": "user", "content": "next ask"}),
    ];
    let pruned = prune_pre_checkpoint_items(
        &items,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        Some(&sources),
        false,
    );
    assert_eq!(pruned.len(), 3);
    assert_eq!(
        pruned[0].get("type").and_then(Value::as_str),
        Some("compaction")
    );
    assert_eq!(
        pruned[1],
        json!({
            "type": "message",
            "role": "assistant",
            "content": "[CONTEXT SUMMARY]:\nsource body"
        })
    );
    assert_eq!(
        pruned[2].get("content").and_then(Value::as_str),
        Some("next ask")
    );
}

#[test]
fn prune_pre_checkpoint_items_handles_malformed_items_and_empty_budgets() {
    let items = vec![
        json!(null),
        json!(123),
        json!("raw_string"),
        json!({"role": "user", "content": "Valid user ask"}),
        json!({"type": "compaction", "encrypted_content": "blob"}),
        json!({"role": "user", "content": "post ask"}),
    ];
    let pruned = prune_pre_checkpoint_items(
        &items,
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        None,
        false,
    );
    assert_eq!(pruned.len(), 3);
    assert_eq!(
        pruned[0].get("type").and_then(Value::as_str),
        Some("compaction")
    );
    assert_eq!(
        pruned[1].get("content").and_then(Value::as_str),
        Some("Valid user ask")
    );
    assert_eq!(
        pruned[2].get("content").and_then(Value::as_str),
        Some("post ask")
    );

    let no_budget = prune_pre_checkpoint_items(&items, 0, 0, true, None, false);
    assert_eq!(no_budget.len(), 2);
    assert_eq!(
        no_budget[1].get("content").and_then(Value::as_str),
        Some("post ask")
    );

    let plain = vec![json!({"role": "user", "content": "x"})];
    assert_eq!(
        prune_pre_checkpoint_items(
            &plain,
            RETAINED_USER_MESSAGE_TOKEN_BUDGET,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            None,
            false,
        ),
        plain
    );
    assert!(prune_pre_checkpoint_items(
        &[],
        RETAINED_USER_MESSAGE_TOKEN_BUDGET,
        RETAINED_SUMMARY_TOKEN_BUDGET,
        true,
        None,
        false,
    )
    .is_empty());
}

#[test]
fn event_kinds_match_the_wire_names() {
    assert_eq!(
        TurnEvent::TextDelta { text: "x".into() }.kind(),
        "text_delta"
    );
    assert_eq!(
        TurnEvent::ReasoningDelta { text: "x".into() }.kind(),
        "reasoning_delta"
    );
    assert_eq!(
        TurnEvent::ToolStart {
            call_id: "c".into(),
            name: "n".into(),
            arguments: "{}".into(),
        }
        .kind(),
        "tool_start"
    );
    assert_eq!(
        TurnEvent::ToolResult {
            call_id: "c".into(),
            name: "n".into(),
            content: "{}".into(),
            is_error: false,
        }
        .kind(),
        "tool_result"
    );
    assert_eq!(
        TurnEvent::TurnDone {
            session_id: "s".into(),
            content: "x".into(),
            usage: UsageRecord::default(),
        }
        .kind(),
        "turn_done"
    );
    assert_eq!(
        TurnEvent::Error {
            message: "x".into()
        }
        .kind(),
        "error"
    );
}
