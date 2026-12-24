//! L9-07 (Slack): adapter contract witnesses.
//!
//! No live workspace. Delivery runs against a loopback HTTP server that
//! answers scripted status/body pairs and records the request; inbound
//! deliveries are signed with a fixture secret and verified over the raw body.

use hermes_agent_rs::platforms::slack::{
    slack_signature, verify_slack_signature, SlackAdapter, SlackSignatureError, SlackWebhookError,
    SlackWebhookOutcome, SLACK_MAX_MESSAGE_CHARS,
};
use hermes_agent_rs::platforms::{
    AdapterConfig, DeliveryError, OutboundMessage, PlatformAdapter, TriggerPolicy,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TOKEN: &str = "xoxb-test-token-secret";
const SECRET: &str = "test-signing-secret";
const BOT: &str = "U0BOT123";
const TEAM: &str = "T012345";
const CHANNEL: &str = "C0123456789";
const DM: &str = "D0123456789";

// ---------------------------------------------------------------------------
// Scripted loopback HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ScriptedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl ScriptedResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    fn bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Response",
        };
        let body = self.body.as_bytes();
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            reason,
            body.len()
        );
        for (name, value) in &self.headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }
}

#[derive(Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

struct ServerState {
    script: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

struct ScriptedServer {
    base: String,
    state: Arc<ServerState>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ScriptedServer {
    fn start(script: Vec<ScriptedResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let port = listener.local_addr().expect("server address").port();
        let state = Arc::new(ServerState {
            script: Mutex::new(VecDeque::from(script)),
            requests: Mutex::new(Vec::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows accepts inherit the listener's nonblocking mode; the
                        // scripted server needs blocking request reads on every platform.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(request) = read_http_request(&mut stream) {
                            thread_state
                                .requests
                                .lock()
                                .expect("request log")
                                .push(request);
                            let response = thread_state
                                .script
                                .lock()
                                .expect("script")
                                .pop_front()
                                .unwrap_or_else(|| {
                                    ScriptedResponse::raw(500, "no scripted response")
                                });
                            let _ = stream.write_all(&response.bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            state,
            stop,
            join: Some(join),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().expect("request log").clone()
    }

    fn request_count(&self) -> usize {
        self.state.requests.lock().expect("request log").len()
    }
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&received[..header_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }
    let mut body = received[(header_end + 4).min(received.len())..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn base_config(server: &ScriptedServer) -> AdapterConfig {
    AdapterConfig::new(TOKEN)
        .with_api_base(&server.base)
        .with_bot_user(BOT)
        .with_allowlists(&[TEAM], &[CHANNEL])
        .with_trigger(TriggerPolicy {
            require_mention: true,
            command_prefix: None,
            allow_direct_messages: false,
        })
        .with_dedupe_capacity(16)
        .with_retry(
            3,
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_secs(1),
        )
}

fn adapter_for(server: &ScriptedServer) -> SlackAdapter {
    SlackAdapter::new(base_config(server), SECRET)
}

fn event_payload(
    event_type: &str,
    channel: &str,
    user: Option<&str>,
    bot_id: Option<&str>,
    text: &str,
    ts: &str,
    thread_ts: Option<&str>,
) -> Value {
    let mut event = json!({
        "type": event_type,
        "channel": channel,
        "text": text,
        "ts": ts,
    });
    if let Some(user) = user {
        event["user"] = json!(user);
    }
    if let Some(bot_id) = bot_id {
        event["bot_id"] = json!(bot_id);
    }
    if let Some(thread_ts) = thread_ts {
        event["thread_ts"] = json!(thread_ts);
    }
    json!({
        "token": "verification-token",
        "team_id": TEAM,
        "api_app_id": "A012345",
        "type": "event_callback",
        "event_id": "Ev012345",
        "event_time": 1_700_000_000,
        "event": event,
    })
}

fn ok_ts(ts: &str) -> ScriptedResponse {
    ScriptedResponse::json(200, json!({ "ok": true, "ts": ts }))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs() as i64
}

// ---------------------------------------------------------------------------
// Signature verification
// ---------------------------------------------------------------------------

#[test]
fn signature_verification_accepts_valid_and_rejects_tampered_and_stale() {
    let now = 1_700_000_000i64;
    let timestamp = now.to_string();
    let body = br#"{"type":"event_callback"}"#;
    let signature = slack_signature(SECRET, &timestamp, body);
    assert_eq!(
        signature, "v0=a0c625131c61101f5568ce01cd6c951e36fa4b0c50f46b25feafb898b0ea4250",
        "the hand-rolled HMAC matches an independent RFC 2104 computation"
    );
    assert!(verify_slack_signature(SECRET, &timestamp, &signature, body, now).is_ok());

    let tampered = br#"{"type":"event_callback","x":1}"#;
    assert_eq!(
        verify_slack_signature(SECRET, &timestamp, &signature, tampered, now),
        Err(SlackSignatureError::Mismatch)
    );

    let wrong_secret = slack_signature("another-secret", &timestamp, body);
    assert_eq!(
        verify_slack_signature(SECRET, &timestamp, &wrong_secret, body, now),
        Err(SlackSignatureError::Mismatch)
    );

    assert_eq!(
        verify_slack_signature(SECRET, &timestamp, &signature, body, now + 301),
        Err(SlackSignatureError::StaleTimestamp { skew_seconds: 301 })
    );

    assert_eq!(
        verify_slack_signature(SECRET, &timestamp, "v0=zz", body, now),
        Err(SlackSignatureError::MalformedSignature)
    );
    assert_eq!(
        verify_slack_signature(SECRET, "not-a-timestamp", &signature, body, now),
        Err(SlackSignatureError::MalformedTimestamp)
    );
    assert_eq!(
        verify_slack_signature("", &timestamp, &signature, body, now),
        Err(SlackSignatureError::MissingSecret)
    );
}

#[test]
fn url_verification_answers_without_authentication() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let body = serde_json::to_vec(&json!({
        "token": "verification-token",
        "challenge": "challenge-value",
        "type": "url_verification"
    }))
    .expect("body json");
    let outcome = adapter
        .handle_webhook("0", "v0=deadbeef", &body)
        .expect("challenge is answered before auth");
    assert_eq!(
        outcome,
        SlackWebhookOutcome::Challenge("challenge-value".into())
    );

    let missing = serde_json::to_vec(&json!({ "type": "url_verification" })).expect("body json");
    let error = adapter
        .handle_webhook("0", "v0=deadbeef", &missing)
        .expect_err("a challenge is required");
    assert_eq!(
        error,
        SlackWebhookError::InvalidPayload("url_verification carries no usable challenge")
    );
    assert_eq!(error.status(), 400);
}

#[test]
fn a_signed_webhook_runs_the_inbound_policy() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let timestamp = unix_now().to_string();
    let payload = event_payload(
        "app_mention",
        CHANNEL,
        Some("U0USER"),
        None,
        &format!("<@{BOT}> run"),
        "1700000000.000100",
        None,
    );
    let body = serde_json::to_vec(&payload).expect("body json");
    let signature = slack_signature(SECRET, &timestamp, &body);
    let outcome = adapter
        .handle_webhook(&timestamp, &signature, &body)
        .expect("verified delivery");
    let turn = outcome.turn().expect("admitted turn");
    assert_eq!(turn.platform, "slack");
    assert_eq!(turn.text, "@bot run");
}

#[test]
fn bad_and_stale_signatures_refuse_with_401() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = event_payload(
        "app_mention",
        CHANNEL,
        Some("U0USER"),
        None,
        &format!("<@{BOT}> run"),
        "1700000000.000100",
        None,
    );
    let body = serde_json::to_vec(&payload).expect("body json");
    let now = unix_now();

    let error = adapter
        .handle_webhook(&now.to_string(), "v0=deadbeef", &body)
        .expect_err("bad signature");
    assert_eq!(error.status(), 401);
    assert!(matches!(error, SlackWebhookError::Unauthorized(_)));

    let stale = (now - 1000).to_string();
    let signature = slack_signature(SECRET, &stale, &body);
    let error = adapter
        .handle_webhook(&stale, &signature, &body)
        .expect_err("stale signature");
    assert_eq!(error.status(), 401);
}

// ---------------------------------------------------------------------------
// Inbound shaping
// ---------------------------------------------------------------------------

#[test]
fn inbound_shapes_fields_and_resolves_mentions() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let mut payload = event_payload(
        "message",
        CHANNEL,
        Some("U0USER"),
        None,
        "hi <@U0BOT123> <@U0OTHER|bob> <#C0123456789|general> <!here>",
        "1700000000.000100",
        None,
    );
    payload["event"]["files"] = json!([{
        "id": "F012345",
        "name": "diagram.png",
        "mimetype": "image/png",
        "url_private": "https://files.slack.test/diagram.png",
        "size": 4321
    }]);
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.platform, "slack");
    assert_eq!(turn.source, "slack");
    assert_eq!(turn.guild_id.as_deref(), Some(TEAM));
    assert_eq!(turn.channel_id, CHANNEL);
    assert_eq!(turn.author_id, "U0USER");
    assert_eq!(turn.author_name, "U0USER");
    assert_eq!(turn.text, "hi @bot @bob #general @here");
    assert_eq!(turn.raw_id, "1700000000.000100");
    assert_eq!(turn.reply_to, None);
    assert_eq!(turn.session_key, format!("slack:{TEAM}:{CHANNEL}"));
    assert_eq!(turn.command, None);
    assert_eq!(turn.attachments.len(), 1);
    assert_eq!(turn.attachments[0].id, "F012345");
    assert_eq!(turn.attachments[0].filename, "diagram.png");
    assert_eq!(turn.attachments[0].mime.as_deref(), Some("image/png"));
    assert_eq!(turn.attachments[0].size, 4321);
}

#[test]
fn a_thread_reply_gets_the_thread_as_reply_target_and_session_scope() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = event_payload(
        "app_mention",
        CHANNEL,
        Some("U0USER"),
        None,
        &format!("<@{BOT}> follow up"),
        "1700000000.000200",
        Some("1700000000.000100"),
    );
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.reply_to.as_deref(), Some("1700000000.000100"));
    assert_eq!(
        turn.session_key,
        format!("slack:{TEAM}:{CHANNEL}:1700000000.000100")
    );
}

#[test]
fn message_and_app_mention_for_the_same_ts_dedupe() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let message = event_payload(
        "message",
        CHANNEL,
        Some("U0USER"),
        None,
        &format!("<@{BOT}> hi"),
        "1700000000.000100",
        None,
    );
    let mention = event_payload(
        "app_mention",
        CHANNEL,
        Some("U0USER"),
        None,
        &format!("<@{BOT}> hi"),
        "1700000000.000100",
        None,
    );
    assert!(adapter.handle_inbound(&message).is_some());
    assert!(
        adapter.handle_inbound(&mention).is_none(),
        "the same message delivered as two event types is one turn"
    );
}

// ---------------------------------------------------------------------------
// Trigger / allowlist policy table
// ---------------------------------------------------------------------------

struct PolicyCase {
    label: &'static str,
    event_type: &'static str,
    channel: &'static str,
    user: Option<&'static str>,
    bot_id: Option<&'static str>,
    text: &'static str,
    thread_ts: Option<&'static str>,
    channels: &'static [&'static str],
    trigger: TriggerPolicy,
    expected: bool,
    expected_text: Option<&'static str>,
    expected_command: Option<&'static str>,
}

fn default_trigger() -> TriggerPolicy {
    TriggerPolicy {
        require_mention: true,
        command_prefix: None,
        allow_direct_messages: false,
    }
}

#[test]
fn trigger_and_allowlist_policy_table() {
    let cases = vec![
        PolicyCase {
            label: "app mention in an allowlisted channel",
            event_type: "app_mention",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "<@U0BOT123> hello",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@bot hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "inline mention in a plain message event",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "<@U0BOT123> hello",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@bot hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "unmentioned channel message",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "ambient chatter",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "empty channel allowlist denies",
            event_type: "app_mention",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "<@U0BOT123> hello",
            thread_ts: None,
            channels: &[],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "channel outside the allowlist denies",
            event_type: "app_mention",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "<@U0BOT123> hello",
            thread_ts: None,
            channels: &["C9999999999"],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "wildcard is explicit, not the empty-list default",
            event_type: "app_mention",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "<@U0BOT123> hello",
            thread_ts: None,
            channels: &["*"],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@bot hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "dm admitted with opt-in and wildcard",
            event_type: "message",
            channel: DM,
            user: Some("U0USER"),
            bot_id: None,
            text: "help",
            thread_ts: None,
            channels: &["*"],
            trigger: TriggerPolicy {
                require_mention: true,
                command_prefix: None,
                allow_direct_messages: true,
            },
            expected: true,
            expected_text: Some("help"),
            expected_command: None,
        },
        PolicyCase {
            label: "dm denied without opt-in",
            event_type: "message",
            channel: DM,
            user: Some("U0USER"),
            bot_id: None,
            text: "help",
            thread_ts: None,
            channels: &["*"],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "prefix command needs no mention and is stripped",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "!hermes run now",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: TriggerPolicy {
                require_mention: true,
                command_prefix: Some("!hermes".into()),
                allow_direct_messages: false,
            },
            expected: true,
            expected_text: Some("run now"),
            expected_command: Some("run"),
        },
        PolicyCase {
            label: "prefix glued to a word is not a command",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "!hermesrun now",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: TriggerPolicy {
                require_mention: true,
                command_prefix: Some("!hermes".into()),
                allow_direct_messages: false,
            },
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "unmentioned admitted when require_mention is off",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "ambient chatter",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: TriggerPolicy {
                require_mention: false,
                command_prefix: None,
                allow_direct_messages: false,
            },
            expected: true,
            expected_text: Some("ambient chatter"),
            expected_command: None,
        },
        PolicyCase {
            label: "another bot is ignored",
            event_type: "message",
            channel: CHANNEL,
            user: None,
            bot_id: Some("B0OTHER"),
            text: "<@U0BOT123> relay",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "the bot's own user message is ignored",
            event_type: "message",
            channel: CHANNEL,
            user: Some(BOT),
            bot_id: None,
            text: "<@U0BOT123> echo",
            thread_ts: None,
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "thread reply without a mention is ambient until the bot owns the root",
            event_type: "message",
            channel: CHANNEL,
            user: Some("U0USER"),
            bot_id: None,
            text: "follow up",
            thread_ts: Some("1700000000.000100"),
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let server = ScriptedServer::start(Vec::new());
        let mut config = AdapterConfig::new(TOKEN)
            .with_api_base(&server.base)
            .with_bot_user(BOT)
            .with_allowlists(&[TEAM], case.channels)
            .with_trigger(case.trigger);
        config.dedupe_capacity = 16;
        let mut adapter = SlackAdapter::new(config, SECRET);
        let ts = format!("17000001{:02}.000100", index);
        let payload = event_payload(
            case.event_type,
            case.channel,
            case.user,
            case.bot_id,
            case.text,
            &ts,
            case.thread_ts,
        );
        match (case.expected, adapter.handle_inbound(&payload)) {
            (true, Some(turn)) => {
                if let Some(text) = case.expected_text {
                    assert_eq!(turn.text, text, "{}", case.label);
                }
                assert_eq!(
                    turn.command.as_deref(),
                    case.expected_command,
                    "{}",
                    case.label
                );
            }
            (true, None) => panic!("{}: expected admission", case.label),
            (false, Some(turn)) => {
                panic!("{}: expected refusal, got {:?}", case.label, turn.text)
            }
            (false, None) => {}
        }
    }
}

#[test]
fn a_thread_reply_is_admitted_after_the_bot_posts_the_root() {
    let server = ScriptedServer::start(vec![ok_ts("1700000000.000100")]);
    let mut adapter = adapter_for(&server);
    adapter
        .deliver(&OutboundMessage::new(CHANNEL, "thread root"))
        .expect("root delivered");

    let reply = event_payload(
        "message",
        CHANNEL,
        Some("U0USER"),
        None,
        "follow up",
        "1700000000.000200",
        Some("1700000000.000100"),
    );
    let turn = adapter
        .handle_inbound(&reply)
        .expect("a reply on the bot's thread needs no mention");
    assert_eq!(turn.text, "follow up");

    let unrelated = event_payload(
        "message",
        CHANNEL,
        Some("U0USER"),
        None,
        "unrelated thread",
        "1700000000.000300",
        Some("1699999999.000100"),
    );
    assert!(
        adapter.handle_inbound(&unrelated).is_none(),
        "a thread the bot never rooted stays ambient"
    );
}

#[test]
fn a_thread_the_bot_has_replied_into_is_admitted() {
    let server = ScriptedServer::start(vec![ok_ts("1700000000.000211")]);
    let mut adapter = adapter_for(&server);
    adapter
        .deliver(&OutboundMessage::new(CHANNEL, "replying").with_reply_to("1700000000.000100"))
        .expect("thread reply delivered");
    let followup = event_payload(
        "message",
        CHANNEL,
        Some("U0USER"),
        None,
        "carry on",
        "1700000000.000212",
        Some("1700000000.000100"),
    );
    assert!(
        adapter.handle_inbound(&followup).is_some(),
        "a thread the bot has replied into continues without another mention"
    );
}

#[test]
fn inbound_dedupe_is_a_bounded_lru() {
    let server = ScriptedServer::start(Vec::new());
    let mut config = base_config(&server)
        .with_allowlists(&[TEAM], &["*"])
        .with_trigger(TriggerPolicy {
            require_mention: false,
            command_prefix: None,
            allow_direct_messages: true,
        });
    config.dedupe_capacity = 2;
    let mut adapter = SlackAdapter::new(config, SECRET);
    let one = event_payload(
        "message",
        DM,
        Some("U0USER"),
        None,
        "one",
        "1700000000.000001",
        None,
    );
    let two = event_payload(
        "message",
        DM,
        Some("U0USER"),
        None,
        "two",
        "1700000000.000002",
        None,
    );
    let three = event_payload(
        "message",
        DM,
        Some("U0USER"),
        None,
        "three",
        "1700000000.000003",
        None,
    );
    assert!(adapter.handle_inbound(&one).is_some());
    assert!(adapter.handle_inbound(&two).is_some());
    assert!(adapter.handle_inbound(&three).is_some());
    assert!(
        adapter.handle_inbound(&one).is_some(),
        "ts 1 was evicted and is processable again"
    );
    assert!(adapter.handle_inbound(&one).is_none());
    assert!(adapter.handle_inbound(&three).is_none());
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

#[test]
fn deliver_chunks_posts_every_chunk_into_the_thread() {
    let server = ScriptedServer::start(vec![
        ok_ts("1700000000.000101"),
        ok_ts("1700000000.000102"),
        ok_ts("1700000000.000103"),
    ]);
    let mut adapter = adapter_for(&server);
    let reply = "word ".repeat(1500);
    let outbound = OutboundMessage::new(CHANNEL, reply.trim()).with_reply_to("1700000000.000100");
    let ack = adapter.deliver(&outbound).expect("delivery succeeds");
    assert!(ack.chunks >= 2);
    assert_eq!(ack.message_ids.len(), ack.chunks);

    let requests = server.requests();
    assert_eq!(requests.len(), ack.chunks);
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/chat.postMessage");
        assert_eq!(
            request.header("authorization"),
            Some("Bearer xoxb-test-token-secret")
        );
        assert_eq!(
            request.header("content-type"),
            Some("application/json; charset=utf-8")
        );
        let body = request.json();
        assert_eq!(body["channel"].as_str(), Some(CHANNEL));
        assert_eq!(
            body["thread_ts"].as_str(),
            Some("1700000000.000100"),
            "every chunk lands in the same thread"
        );
        assert!(body["text"].as_str().expect("text").chars().count() <= SLACK_MAX_MESSAGE_CHARS);
        assert!(
            body.get("blocks").is_none(),
            "plain replies carry no blocks"
        );
    }
}

#[test]
fn blocks_are_emitted_only_when_tool_embeds_are_configured() {
    let server = ScriptedServer::start(vec![ok_ts("1700000000.000111")]);
    let mut adapter = SlackAdapter::new(base_config(&server).with_tool_embeds(true), SECRET);
    adapter
        .deliver(
            &OutboundMessage::new(CHANNEL, "result").with_tool_output("build", "ok\n2 warnings"),
        )
        .expect("delivery");
    let body = server.requests()[0].json();
    let blocks = body["blocks"].as_array().expect("blocks array");
    assert_eq!(blocks[0]["type"], "header");
    assert_eq!(blocks[0]["text"]["text"], "build");
    assert_eq!(blocks[1]["type"], "section");
    assert_eq!(blocks[1]["text"]["text"], "ok\n2 warnings");
    let fallback = body["text"].as_str().expect("text fallback");
    assert!(fallback.contains("build"));
    assert!(fallback.contains("2 warnings"));

    let server = ScriptedServer::start(vec![ok_ts("1700000000.000112")]);
    let mut adapter = SlackAdapter::new(base_config(&server), SECRET);
    adapter
        .deliver(
            &OutboundMessage::new(CHANNEL, "result").with_tool_output("build", "ok\n2 warnings"),
        )
        .expect("delivery");
    let body = server.requests()[0].json();
    assert!(
        body.get("blocks").is_none(),
        "tool output is plain text unless embeds are configured"
    );
    assert!(body["text"]
        .as_str()
        .expect("text")
        .contains("```\nok\n2 warnings\n```"));
}

#[test]
fn a_tool_body_too_large_for_a_section_skips_blocks() {
    let server = ScriptedServer::start(vec![ok_ts("1700000000.000113")]);
    let mut adapter = SlackAdapter::new(base_config(&server).with_tool_embeds(true), SECRET);
    let body_text = "x".repeat(3000);
    adapter
        .deliver(&OutboundMessage::new(CHANNEL, "result").with_tool_output("build", body_text))
        .expect("delivery");
    let body = server.requests()[0].json();
    assert!(
        body.get("blocks").is_none(),
        "an oversized section falls back to text"
    );
}

#[test]
fn deliver_dedupe_returns_the_earlier_ack_without_a_second_send() {
    let server = ScriptedServer::start(vec![ok_ts("1700000000.000121")]);
    let mut adapter = adapter_for(&server);
    let outbound = OutboundMessage::new(CHANNEL, "one").with_delivery_id("turn-1");
    let first = adapter.deliver(&outbound).expect("first delivery");
    let second = adapter.deliver(&outbound).expect("repeat delivery");
    assert_eq!(first, second);
    assert_eq!(server.request_count(), 1);
}

// ---------------------------------------------------------------------------
// Retry policy
// ---------------------------------------------------------------------------

#[test]
fn rate_limit_retry_after_header_is_honoured_then_the_send_succeeds() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(429, json!({ "ok": false, "error": "ratelimited" }))
            .with_header("Retry-After", "0"),
        ok_ts("1700000000.000131"),
    ]);
    let mut adapter = adapter_for(&server);
    let ack = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "retry me"))
        .expect("the retry lands");
    assert_eq!(ack.message_ids, vec!["1700000000.000131"]);
    assert_eq!(server.request_count(), 2);
}

#[test]
fn server_error_backs_off_and_retries() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::raw(503, "upstream unavailable"),
        ok_ts("1700000000.000141"),
    ]);
    let mut adapter = adapter_for(&server);
    let ack = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "retry me"))
        .expect("the retry lands");
    assert_eq!(ack.message_ids, vec!["1700000000.000141"]);
    assert_eq!(server.request_count(), 2);
}

#[test]
fn permanent_refusals_are_not_retried() {
    for status in [400u16, 401, 403] {
        let server = ScriptedServer::start(vec![ScriptedResponse::json(
            status,
            json!({ "ok": false, "error": "refused" }),
        )]);
        let mut adapter = adapter_for(&server);
        let error = adapter
            .deliver(&OutboundMessage::new(CHANNEL, "nope"))
            .expect_err("permanent refusal");
        match error {
            DeliveryError::Permanent { status: seen, .. } => assert_eq!(seen, status),
            other => panic!("expected Permanent, got {other:?}"),
        }
        assert_eq!(server.request_count(), 1, "HTTP {status} is not retried");
    }
}

#[test]
fn slack_ok_false_on_http_200_is_a_permanent_refusal() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        200,
        json!({ "ok": false, "error": "channel_not_found" }),
    )]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "nope"))
        .expect_err("Slack's JSON error is permanent");
    match error {
        DeliveryError::Permanent { status, body } => {
            assert_eq!(status, 200);
            assert_eq!(body, "channel_not_found");
        }
        other => panic!("expected Permanent, got {other:?}"),
    }
    assert_eq!(server.request_count(), 1);
}

#[test]
fn rate_limit_exhaustion_is_typed() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(429, json!({ "ok": false, "error": "ratelimited" }))
            .with_header("Retry-After", "0"),
        ScriptedResponse::json(429, json!({ "ok": false, "error": "ratelimited" }))
            .with_header("Retry-After", "0"),
        ScriptedResponse::json(429, json!({ "ok": false, "error": "ratelimited" }))
            .with_header("Retry-After", "0"),
    ]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "stuck"))
        .expect_err("rate limited");
    match error {
        DeliveryError::RateLimited { attempts, .. } => assert_eq!(attempts, 3),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(server.request_count(), 3);
}

#[test]
fn an_error_body_never_leaks_the_bot_token_or_signing_secret() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        401,
        json!({
            "ok": false,
            "error": format!("invalid_auth {TOKEN} {SECRET}")
        }),
    )]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "nope"))
        .expect_err("permanent refusal");
    let rendered = error.to_string();
    assert!(!rendered.contains(TOKEN), "token leaked: {rendered}");
    assert!(!rendered.contains(SECRET), "secret leaked: {rendered}");
    assert_eq!(
        rendered,
        "permanent HTTP 401: invalid_auth [REDACTED] [REDACTED]"
    );
}
