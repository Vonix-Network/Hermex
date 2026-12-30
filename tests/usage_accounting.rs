//! Provider usage decoding, durable accumulation, catalog pricing, and the gateway meter.
//!
//! Every provider fixture is a loopback HTTP response; no public network is used. The gateway
//! test drives the real authenticated WebSocket and the production provider-turn worker.

use futures_util::{SinkExt, StreamExt};
use hermes_agent_rs::agent::{Agent, AgentToolOptions};
use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, GATEWAY_WS_PROTOCOL,
    GATEWAY_WS_TICKET_PREFIX,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::{
    anthropic, catalog, gemini, ollama, openai_responses, CompletionMode, CompletionRequest,
    CompletionResponse, Provider, ProviderError, ProviderRequest, ProviderResponse, ProviderRoute,
    ProviderToolCallingRequest, Usage,
};
use hermes_agent_rs::AppError;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle as TokioJoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

fn http_response(content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serve one response per accepted connection, in order.
struct FixtureServer {
    base_url: String,
    _join: JoinHandle<()>,
}

impl FixtureServer {
    fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind usage fixture");
        let port = listener.local_addr().unwrap().port();
        let join = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept usage fixture");
                let mut request = Vec::new();
                stream
                    .read_to_end(&mut request)
                    .expect("read usage fixture request");
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            _join: join,
        }
    }
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-usage-{label}-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).expect("create usage test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("restrict test home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("ensure usage test home");
    (root, home)
}

#[test]
fn provider_usage_fixtures_map_each_wire_shape() {
    let anthropic = anthropic::decode_response(
        br#"{
            "type":"message",
            "content":[{"type":"text","text":"ok"}],
            "stop_reason":"end_turn",
            "usage":{
                "input_tokens":100,
                "output_tokens":20,
                "cache_read_input_tokens":40,
                "cache_creation_input_tokens":10,
                "output_tokens_details":{"thinking_tokens":7}
            }
        }"#,
    )
    .expect("anthropic usage");
    assert_eq!(
        anthropic.response.usage,
        Usage {
            prompt_tokens: Some(150),
            completion_tokens: Some(20),
            cached_tokens: Some(40),
            cache_creation_tokens: Some(10),
            reasoning_tokens: Some(7),
            cost_usd: None,
        }
    );

    let gemini = gemini::decode_response(
        br#"{
            "candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],
            "usageMetadata":{
                "promptTokenCount":100,
                "candidatesTokenCount":20,
                "cachedContentTokenCount":30,
                "thoughtsTokenCount":5,
                "totalTokenCount":125
            }
        }"#,
    )
    .expect("gemini usage");
    assert_eq!(
        gemini.response.usage,
        Usage {
            prompt_tokens: Some(100),
            completion_tokens: Some(25),
            cached_tokens: Some(30),
            cache_creation_tokens: None,
            reasoning_tokens: Some(5),
            cost_usd: None,
        }
    );

    let ollama = ollama::decode_response(
        br#"{"message":{"content":"ok"},"done":true,"done_reason":"stop","eval_count":12,"prompt_eval_count":5}"#,
    )
    .expect("ollama usage");
    assert_eq!(
        ollama.response.usage,
        Usage {
            prompt_tokens: Some(5),
            completion_tokens: Some(12),
            ..Usage::default()
        }
    );

    let responses = openai_responses::decode_response(
        br#"{
            "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{
                "input_tokens":100,
                "output_tokens":20,
                "total_tokens":120,
                "input_tokens_details":{"cached_tokens":30},
                "output_tokens_details":{"reasoning_tokens":5}
            }
        }"#,
    )
    .expect("responses usage");
    assert_eq!(
        responses.response.usage,
        Usage {
            prompt_tokens: Some(100),
            completion_tokens: Some(20),
            cached_tokens: Some(30),
            cache_creation_tokens: None,
            reasoning_tokens: Some(5),
            cost_usd: None,
        }
    );
}

#[test]
fn openai_chat_usage_decodes_and_malformed_usage_is_fail_soft() {
    let body = json!({
        "choices": [{
            "message": {"content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 30},
            "completion_tokens_details": {"reasoning_tokens": 5}
        }
    })
    .to_string();
    let server = FixtureServer::start(vec![http_response("application/json", &body)]);
    let provider = ApiModeProvider::new(ApiMode::OpenAiChat, &server.base_url, "fixture-model");
    let response = provider
        .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
        .expect("chat usage response");
    assert_eq!(
        response.usage,
        Usage {
            prompt_tokens: Some(100),
            completion_tokens: Some(20),
            cached_tokens: Some(30),
            cache_creation_tokens: None,
            reasoning_tokens: Some(5),
            cost_usd: None,
        }
    );

    let malformed = json!({
        "choices": [{
            "message": {"content": "still ok"},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": "not a number",
            "completion_tokens": -1,
            "prompt_tokens_details": "not an object"
        }
    })
    .to_string();
    let server = FixtureServer::start(vec![http_response("application/json", &malformed)]);
    let provider = ApiModeProvider::new(ApiMode::OpenAiChat, &server.base_url, "fixture-model");
    let response = provider
        .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
        .expect("malformed usage must not fail the turn");
    assert_eq!(response.content, "still ok");
    assert_eq!(response.usage, Usage::default());
}

#[test]
fn streaming_chat_usage_in_a_final_empty_choices_chunk_is_kept() {
    let stream = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n"
    );
    let server = FixtureServer::start(vec![http_response("text/event-stream", stream)]);
    let provider = ApiModeProvider::new(ApiMode::OpenAiChat, &server.base_url, "fixture-model");
    let response = provider
        .execute(&ProviderRequest::streaming("fixture-model", "hello"))
        .expect("streaming usage response");
    assert_eq!(response.content, "ok");
    assert_eq!(
        response.usage,
        Usage {
            prompt_tokens: Some(9),
            completion_tokens: Some(3),
            ..Usage::default()
        }
    );
}

struct ScriptedUsageProvider {
    responses: Mutex<VecDeque<Usage>>,
}

impl ScriptedUsageProvider {
    fn new(responses: Vec<Usage>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl Provider for ScriptedUsageProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        Ok(CompletionResponse {
            content: format!("text: {}", request.user_message),
        })
    }

    fn execute_tool_calling(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        let usage = self
            .responses
            .lock()
            .expect("usage script lock")
            .pop_front()
            .expect("scripted usage response");
        Ok(ProviderResponse {
            content: "ok".to_owned(),
            mode: CompletionMode::NonStreaming,
            finish_reason: Some("stop".to_owned()),
            tool_calls: Vec::new(),
            usage,
        })
    }
}

#[test]
fn two_turns_accumulate_tokens_and_catalog_cost_durably() {
    let (root, home) = temp_home("accumulate");
    let route = ProviderRoute {
        provider: "anthropic".to_owned(),
        model: "claude-fable-5-2".to_owned(),
        base_url: None,
    };
    let agent = Agent::open(home.clone(), route).expect("open usage agent");
    let store = SessionStore::open(&home).expect("open usage store");
    let session = store
        .create_session("default", "claude-fable-5-2", None)
        .expect("create usage session");
    let provider = ScriptedUsageProvider::new(vec![
        Usage {
            prompt_tokens: Some(1_000_000),
            completion_tokens: Some(500_000),
            cached_tokens: Some(200_000),
            cache_creation_tokens: Some(100_000),
            reasoning_tokens: None,
            cost_usd: None,
        },
        Usage {
            prompt_tokens: Some(10_000),
            completion_tokens: Some(2_000),
            cached_tokens: Some(0),
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        },
    ]);
    let options = AgentToolOptions::default();

    agent
        .chat_existing_with_tools_options_and_provider(&session, "first", &provider, &options)
        .expect("first metered turn");
    agent
        .chat_existing_with_tools_options_and_provider(&session, "second", &provider, &options)
        .expect("second metered turn");

    let usage = store.usage(&session).expect("durable usage");
    assert_eq!(usage.input_tokens, 710_000);
    assert_eq!(usage.output_tokens, 502_000);
    assert_eq!(usage.prompt_tokens, 1_010_000);
    assert_eq!(usage.cached_tokens, 200_000);
    assert_eq!(usage.cache_creation_tokens, 100_000);
    assert_eq!(usage.total_tokens, 1_512_000);
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.priced_calls, 2);
    assert_eq!(usage.unpriced_calls, 0);
    let cost = usage.cost_usd.expect("catalog cost");
    assert!((cost - 26.8).abs() < 1e-9, "unexpected cost {cost}");
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove accumulation home");
}

#[test]
fn unknown_model_has_no_catalog_cost_and_marks_the_call_unpriced() {
    let (root, home) = temp_home("unknown-model");
    let route = ProviderRoute {
        provider: "anthropic".to_owned(),
        model: "claude-unknown-9".to_owned(),
        base_url: None,
    };
    let agent = Agent::open(home.clone(), route).expect("open unknown-model agent");
    let store = SessionStore::open(&home).expect("open unknown-model store");
    let session = store
        .create_session("default", "claude-unknown-9", None)
        .expect("create unknown-model session");
    let provider = ScriptedUsageProvider::new(vec![Usage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(500_000),
        ..Usage::default()
    }]);

    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "unknown",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("unknown-model turn");

    let usage = store.usage(&session).expect("unknown-model usage");
    assert_eq!(usage.calls, 1);
    assert_eq!(usage.priced_calls, 0);
    assert_eq!(usage.unpriced_calls, 1);
    assert_eq!(usage.cost_usd, None);
    assert_eq!(
        catalog::usage_cost_usd(
            "anthropic",
            "claude-unknown-9",
            &Usage {
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
                ..Usage::default()
            }
        ),
        None
    );
    drop(store);
    drop(agent);
    fs::remove_dir_all(root).expect("remove unknown-model home");
}

#[test]
fn malformed_provider_usage_never_errors_the_decoder() {
    let anthropic = anthropic::decode_response(
        br#"{"type":"message","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":"garbage"}"#,
    )
    .expect("anthropic malformed usage");
    assert_eq!(anthropic.response.usage, Usage::default());

    let gemini = gemini::decode_response(
        br#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":[1,2,3]}"#,
    )
    .expect("gemini malformed usage");
    assert_eq!(gemini.response.usage, Usage::default());

    let ollama = ollama::decode_response(
        br#"{"message":{"content":"ok"},"done":true,"done_reason":"stop","eval_count":"many","prompt_eval_count":null}"#,
    )
    .expect("ollama malformed usage");
    assert_eq!(ollama.response.usage, Usage::default());

    let responses = openai_responses::decode_response(
        br#"{"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":"garbage"}"#,
    )
    .expect("responses malformed usage");
    assert_eq!(responses.response.usage, Usage::default());
}

// ── gateway meter ───────────────────────────────────────────────────────────────────────────

struct Harness {
    address: SocketAddr,
    tickets: Arc<Mutex<VecDeque<String>>>,
    root: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<TokioJoinHandle<()>>,
}

impl Harness {
    async fn start(provider: GatewayProviderConfig) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-usage-gateway-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let server = GatewayServer::new(GatewayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            instance_id: "usage-fixture".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
            provider: Some(provider),
        });
        let runtime = server.bind().await.expect("bind usage gateway");
        let tickets = (0..4)
            .map(|_| runtime.issue_ticket().unwrap())
            .collect::<VecDeque<_>>();
        let address = runtime.local_addr().unwrap();
        let (stop_tx, stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            runtime
                .run_until_loopback(async move {
                    let _ = stop_rx.await;
                })
                .await
                .expect("usage gateway runtime");
        });
        Self {
            address,
            tickets: Arc::new(Mutex::new(tickets)),
            root,
            stop: Some(stop_tx),
            task: Some(task),
        }
    }

    fn ticket(&self) -> String {
        self.tickets
            .lock()
            .unwrap()
            .pop_front()
            .expect("fixture ticket")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct TestSocket {
    inner: Socket,
    pending: VecDeque<Value>,
}

impl std::ops::Deref for TestSocket {
    type Target = Socket;

    fn deref(&self) -> &Socket {
        &self.inner
    }
}

impl std::ops::DerefMut for TestSocket {
    fn deref_mut(&mut self) -> &mut Socket {
        &mut self.inner
    }
}

async fn connect(address: SocketAddr, ticket: &str) -> TestSocket {
    let mut request = format!("ws://{address}/api/ws")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!(
            "{GATEWAY_WS_PROTOCOL}, {GATEWAY_WS_TICKET_PREFIX}{ticket}"
        ))
        .unwrap(),
    );
    let (socket, response) = connect_async(request).await.expect("gateway handshake");
    assert_eq!(response.status(), 101);
    TestSocket {
        inner: socket,
        pending: VecDeque::new(),
    }
}

async fn next_json(socket: &mut TestSocket) -> Value {
    if let Some(frame) = socket.pending.pop_front() {
        return frame;
    }
    loop {
        match timeout(Duration::from_secs(30), socket.inner.next())
            .await
            .expect("gateway receive timed out")
            .expect("gateway socket ended unexpectedly")
            .expect("gateway socket failed")
        {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("gateway sent invalid JSON")
            }
            Message::Ping(payload) => socket.inner.send(Message::Pong(payload)).await.unwrap(),
            Message::Pong(_) | Message::Frame(_) => {}
            other => panic!("unexpected gateway frame: {other:?}"),
        }
    }
}

async fn call_ok(socket: &mut TestSocket, id: i64, method: &str, params: Value) -> Value {
    socket
        .send(Message::Text(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        ))
        .await
        .unwrap();
    loop {
        let frame = next_json(socket).await;
        if frame.get("method").is_some() {
            socket.pending.push_back(frame);
            continue;
        }
        assert_eq!(frame["id"], id, "unexpected response frame: {frame}");
        assert!(
            frame.get("error").is_none(),
            "{method} returned an error: {frame}"
        );
        return frame["result"].clone();
    }
}

struct ScriptedGatewayProvider {
    base_url: String,
    _join: JoinHandle<()>,
}

impl ScriptedGatewayProvider {
    fn start(body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway provider");
        let address = listener.local_addr().unwrap();
        let join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept gateway provider");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read gateway provider request");
            let _ = stream.write_all(body.as_bytes());
        });
        Self {
            base_url: format!("http://{address}"),
            _join: join,
        }
    }

    fn config(&self) -> GatewayProviderConfig {
        GatewayProviderConfig::new(self.base_url.clone(), "fixture-model")
    }
}

#[tokio::test]
async fn gateway_session_usage_matches_the_durable_ledger() {
    let body = http_response(
        "application/json",
        &json!({
            "choices": [{
                "message": {"content": "done"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 11,
                "completion_tokens": 4,
                "prompt_tokens_details": {"cached_tokens": 3},
                "completion_tokens_details": {"reasoning_tokens": 1}
            }
        })
        .to_string(),
    );
    let provider = ScriptedGatewayProvider::start(body);
    let harness = Harness::start(provider.config()).await;
    let mut socket = connect(harness.address, &harness.ticket()).await;
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    let created = call_ok(
        &mut socket,
        1,
        "session.create",
        json!({"source": "tui", "title": "usage fixture", "toolsets": ["code_execution"]}),
    )
    .await;
    let session_id = created["session_id"].clone();

    call_ok(
        &mut socket,
        2,
        "prompt.submit",
        json!({"session_id": session_id, "text": "meter me", "submission_id": "usage-1"}),
    )
    .await;
    loop {
        let frame = next_json(&mut socket).await;
        if frame["method"] == "event" && frame["params"]["type"] == "message.complete" {
            break;
        }
    }

    let usage = call_ok(
        &mut socket,
        3,
        "session.usage",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(usage["calls"], 1);
    assert_eq!(usage["input"], 8);
    assert_eq!(usage["output"], 4);
    assert_eq!(usage["prompt"], 11);
    assert_eq!(usage["completion"], 4);
    assert_eq!(usage["total"], 15);
    assert_eq!(usage["cache_read"], 3);
    assert_eq!(usage["reasoning"], 1);
    assert_eq!(usage["cost_usd"], Value::Null);
    assert_eq!(usage["pricing_unavailable"], true);

    let home = ProfileHome {
        root: harness.root.clone(),
        home: harness.root.clone(),
        name: "default".to_owned(),
    };
    let store = SessionStore::open(&home).expect("open gateway ledger");
    let durable_session_id = store
        .list(10)
        .expect("list durable sessions")
        .into_iter()
        .next()
        .expect("durable gateway session")
        .id;
    let ledger = store
        .usage(&durable_session_id)
        .expect("gateway ledger usage");
    assert_eq!(ledger.prompt_tokens, usage["prompt"].as_u64().unwrap());
    assert_eq!(ledger.output_tokens, usage["output"].as_u64().unwrap());
    assert_eq!(ledger.cached_tokens, usage["cache_read"].as_u64().unwrap());
    assert_eq!(
        ledger.reasoning_tokens,
        usage["reasoning"].as_u64().unwrap()
    );
    assert_eq!(ledger.calls, usage["calls"].as_u64().unwrap());
    assert_eq!(ledger.cost_usd, None);
}
