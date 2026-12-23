//! L9-07 (Telegram): adapter contract witnesses.
//!
//! No live bot. Delivery runs against a loopback HTTP server that answers
//! scripted status/body pairs and records the request; inbound policy runs on
//! Bot API `Update` payloads. The token is a fixture value and every rendering
//! of an error is also asserted not to leak it.

use hermes_agent_rs::platforms::telegram::{
    chunk_telegram_message, TelegramAdapter, TelegramEditError, TELEGRAM_MAX_MESSAGE_CHARS,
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
use std::time::Duration;

const TOKEN: &str = "test-bot-token-secret";
const BOT_USERNAME: &str = "hermes";
const CHAT: &str = "-1001234567890";
const DM_CHAT: &str = "777";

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
        .with_bot_user(BOT_USERNAME)
        .with_allowlists(&[], &["*"])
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

fn adapter_for(server: &ScriptedServer) -> TelegramAdapter {
    TelegramAdapter::new(base_config(server))
}

fn message(
    id: u64,
    chat: &str,
    chat_type: &str,
    from_id: &str,
    from_bot: bool,
    text: &str,
) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "date": 1_700_000_000,
            "chat": { "id": chat, "type": chat_type },
            "from": {
                "id": from_id,
                "is_bot": from_bot,
                "username": if from_id == "999" { BOT_USERNAME } else { "alice" },
                "first_name": "Alice",
            },
            "text": text,
        }
    })
}

fn mention_entity(text: &str) -> Value {
    json!([{ "type": "mention", "offset": 0, "length": text.split_whitespace().next().unwrap_or(text).len() }])
}

fn ok_message(id: u64) -> ScriptedResponse {
    ScriptedResponse::json(200, json!({ "ok": true, "result": { "message_id": id } }))
}

// ---------------------------------------------------------------------------
// Inbound shaping
// ---------------------------------------------------------------------------

#[test]
fn inbound_shapes_fields_mentions_replies_and_attachments() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = json!({
        "update_id": 1,
        "message": {
            "message_id": 3001,
            "date": 1_700_000_000,
            "chat": { "id": CHAT, "type": "supergroup", "title": "Engineering" },
            "from": { "id": "42", "is_bot": false, "username": "alice", "first_name": "Alice" },
            "text": "@hermes inspect this",
            "entities": mention_entity("@hermes inspect this"),
            "reply_to_message": {
                "message_id": 2900,
                "from": { "id": "999", "is_bot": true, "username": BOT_USERNAME },
                "text": "previous"
            },
            "photo": [
                { "file_id": "photo-small", "file_unique_id": "u-small", "width": 90, "height": 60, "file_size": 100 },
                { "file_id": "photo-large", "file_unique_id": "u-large", "width": 900, "height": 600, "file_size": 5000 }
            ],
            "document": {
                "file_id": "doc-1",
                "file_unique_id": "u-doc",
                "file_name": "report.pdf",
                "mime_type": "application/pdf",
                "file_size": 1234
            }
        }
    });
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.platform, "telegram");
    assert_eq!(turn.source, "telegram");
    assert_eq!(turn.guild_id, None);
    assert_eq!(turn.channel_id, CHAT);
    assert_eq!(turn.author_id, "42");
    assert_eq!(turn.author_name, "alice");
    assert_eq!(turn.text, "@hermes inspect this");
    assert_eq!(turn.reply_to.as_deref(), Some("2900"));
    assert_eq!(turn.raw_id, "3001");
    assert_eq!(turn.session_key, format!("telegram:{CHAT}"));
    assert_eq!(turn.command, None);
    assert_eq!(turn.attachments.len(), 2);
    assert_eq!(turn.attachments[0].id, "u-large");
    assert_eq!(turn.attachments[0].filename, "photo.jpg");
    assert_eq!(turn.attachments[0].mime.as_deref(), Some("image/jpeg"));
    assert_eq!(turn.attachments[0].url, "telegram://file/photo-large");
    assert_eq!(turn.attachments[0].size, 5000);
    assert_eq!(turn.attachments[1].id, "u-doc");
    assert_eq!(turn.attachments[1].filename, "report.pdf");
    assert_eq!(turn.attachments[1].mime.as_deref(), Some("application/pdf"));
    assert_eq!(turn.attachments[1].size, 1234);
}

#[test]
fn caption_with_a_document_shapes_a_turn() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = TelegramAdapter::new(base_config(&server).with_trigger(TriggerPolicy {
        require_mention: false,
        command_prefix: None,
        allow_direct_messages: false,
    }));
    let payload = json!({
        "update_id": 2,
        "message": {
            "message_id": 3002,
            "date": 1_700_000_000,
            "chat": { "id": CHAT, "type": "group" },
            "from": { "id": "42", "is_bot": false, "first_name": "Alice" },
            "caption": "see attached",
            "document": {
                "file_id": "doc-2",
                "file_unique_id": "u-doc-2",
                "file_name": "spec.txt",
                "mime_type": "text/plain"
            }
        }
    });
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.text, "see attached");
    assert_eq!(turn.attachments[0].filename, "spec.txt");
}

#[test]
fn edited_message_dedupes_by_id_and_edit_date() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = TelegramAdapter::new(base_config(&server).with_trigger(TriggerPolicy {
        require_mention: false,
        command_prefix: None,
        allow_direct_messages: false,
    }));
    let edit = |edit_date: u64, text: &str| {
        json!({
            "update_id": 10,
            "edited_message": {
                "message_id": 4001,
                "date": 1_700_000_000,
                "edit_date": edit_date,
                "chat": { "id": CHAT, "type": "group" },
                "from": { "id": "42", "is_bot": false, "first_name": "Alice" },
                "text": text,
            }
        })
    };
    assert_eq!(
        adapter
            .handle_inbound(&edit(100, "first edit"))
            .expect("first edit")
            .text,
        "first edit"
    );
    assert!(
        adapter.handle_inbound(&edit(100, "first edit")).is_none(),
        "the same update redelivered is deduped"
    );
    assert_eq!(
        adapter
            .handle_inbound(&edit(101, "second edit"))
            .expect("a later edit is a new update")
            .text,
        "second edit"
    );
}

#[test]
fn callback_query_becomes_command_text() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = TelegramAdapter::new(base_config(&server).with_trigger(TriggerPolicy {
        require_mention: true,
        command_prefix: None,
        allow_direct_messages: true,
    }));
    let payload = json!({
        "update_id": 20,
        "callback_query": {
            "id": "cb-1",
            "from": { "id": "42", "is_bot": false, "first_name": "Alice" },
            "message": {
                "message_id": 5001,
                "date": 1_700_000_000,
                "chat": { "id": DM_CHAT, "type": "private" },
                "text": "choose"
            },
            "data": "/model status"
        }
    });
    let turn = adapter.handle_inbound(&payload).expect("callback turn");
    assert_eq!(turn.text, "/model status");
    assert_eq!(turn.reply_to.as_deref(), Some("5001"));
    assert_eq!(turn.raw_id, "5001");
    assert_eq!(turn.session_key, format!("telegram:{DM_CHAT}"));
    assert!(
        adapter.handle_inbound(&payload).is_none(),
        "callback ids dedupe"
    );
}

#[test]
fn text_mention_entity_admits_a_numeric_bot_id() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = TelegramAdapter::new(base_config(&server).with_bot_user("999"));
    let payload = json!({
        "update_id": 30,
        "message": {
            "message_id": 6001,
            "date": 1_700_000_000,
            "chat": { "id": CHAT, "type": "group" },
            "from": { "id": "42", "is_bot": false, "first_name": "Alice" },
            "text": "hey there",
            "entities": [{
                "type": "text_mention",
                "offset": 0,
                "length": 3,
                "user": { "id": 999, "is_bot": true, "first_name": "Hermes" }
            }]
        }
    });
    assert!(
        adapter.handle_inbound(&payload).is_some(),
        "text_mention of the bot's numeric id admits the message"
    );
}

// ---------------------------------------------------------------------------
// Trigger / allowlist policy table
// ---------------------------------------------------------------------------

struct PolicyCase {
    label: &'static str,
    chat: &'static str,
    chat_type: &'static str,
    from_id: &'static str,
    from_bot: bool,
    text: &'static str,
    mention: bool,
    reply_to_bot: bool,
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
            label: "mentioned in an allowlisted group",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "@hermes hello",
            mention: true,
            reply_to_bot: false,
            channels: &[CHAT],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@hermes hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "unmentioned group message",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "ambient chatter",
            mention: false,
            reply_to_bot: false,
            channels: &[CHAT],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "reply to the bot needs no mention",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "and then?",
            mention: false,
            reply_to_bot: true,
            channels: &[CHAT],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("and then?"),
            expected_command: None,
        },
        PolicyCase {
            label: "the bot's own message is ignored",
            chat: CHAT,
            chat_type: "group",
            from_id: "999",
            from_bot: true,
            text: "@hermes echo",
            mention: true,
            reply_to_bot: false,
            channels: &[CHAT],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "another bot is ignored",
            chat: CHAT,
            chat_type: "group",
            from_id: "77",
            from_bot: true,
            text: "@hermes relay",
            mention: true,
            reply_to_bot: false,
            channels: &[CHAT],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "empty chat allowlist denies",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "@hermes hello",
            mention: true,
            reply_to_bot: false,
            channels: &[],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "chat outside the allowlist denies",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "@hermes hello",
            mention: true,
            reply_to_bot: false,
            channels: &["-100999"],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "wildcard is explicit, not the empty-list default",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "@hermes hello",
            mention: true,
            reply_to_bot: false,
            channels: &["*"],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@hermes hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "dm admitted with opt-in and wildcard",
            chat: DM_CHAT,
            chat_type: "private",
            from_id: "42",
            from_bot: false,
            text: "help",
            mention: false,
            reply_to_bot: false,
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
            chat: DM_CHAT,
            chat_type: "private",
            from_id: "42",
            from_bot: false,
            text: "help",
            mention: false,
            reply_to_bot: false,
            channels: &["*"],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "prefix command needs no mention and is stripped",
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "!hermes run now",
            mention: false,
            reply_to_bot: false,
            channels: &[CHAT],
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
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "!hermesrun now",
            mention: false,
            reply_to_bot: false,
            channels: &[CHAT],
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
            chat: CHAT,
            chat_type: "group",
            from_id: "42",
            from_bot: false,
            text: "ambient chatter",
            mention: false,
            reply_to_bot: false,
            channels: &[CHAT],
            trigger: TriggerPolicy {
                require_mention: false,
                command_prefix: None,
                allow_direct_messages: false,
            },
            expected: true,
            expected_text: Some("ambient chatter"),
            expected_command: None,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let server = ScriptedServer::start(Vec::new());
        let mut config = AdapterConfig::new(TOKEN)
            .with_api_base(&server.base)
            .with_bot_user(BOT_USERNAME)
            .with_allowlists(&[], case.channels)
            .with_trigger(case.trigger);
        config.dedupe_capacity = 16;
        let mut adapter = TelegramAdapter::new(config);
        let mut payload = message(
            7000 + index as u64,
            case.chat,
            case.chat_type,
            case.from_id,
            case.from_bot,
            case.text,
        );
        if case.mention {
            payload["message"]["entities"] = mention_entity(case.text);
        }
        if case.reply_to_bot {
            payload["message"]["reply_to_message"] = json!({
                "message_id": 6500,
                "from": { "id": "999", "is_bot": true, "username": BOT_USERNAME }
            });
        }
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
fn inbound_dedupe_is_a_bounded_lru() {
    let server = ScriptedServer::start(Vec::new());
    let mut config = base_config(&server)
        .with_allowlists(&[], &["*"])
        .with_trigger(TriggerPolicy {
            require_mention: false,
            command_prefix: None,
            allow_direct_messages: true,
        })
        .with_dedupe_capacity(2);
    config.dedupe_capacity = 2;
    let mut adapter = TelegramAdapter::new(config);
    let one = message(1, DM_CHAT, "private", "42", false, "one");
    let two = message(2, DM_CHAT, "private", "42", false, "two");
    let three = message(3, DM_CHAT, "private", "42", false, "three");
    assert!(adapter.handle_inbound(&one).is_some());
    assert!(adapter.handle_inbound(&two).is_some());
    assert!(adapter.handle_inbound(&three).is_some());
    assert!(
        adapter.handle_inbound(&one).is_some(),
        "id 1 was evicted and is processable again"
    );
    assert!(adapter.handle_inbound(&one).is_none());
    assert!(adapter.handle_inbound(&three).is_none());
}

// ---------------------------------------------------------------------------
// Chunking
// ---------------------------------------------------------------------------

#[test]
fn chunking_keeps_every_fence_balanced_and_within_the_utf16_cap() {
    let body = "let value = 42;\n".repeat(600);
    let text = format!("```rust\n{body}```");
    let chunks = chunk_telegram_message(&text);
    assert!(chunks.len() > 1, "the fixture is longer than one message");
    for chunk in &chunks {
        assert!(
            chunk.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS,
            "chunk exceeds the Bot API cap"
        );
        assert_eq!(
            chunk.matches("```").count() % 2,
            0,
            "every chunk is fence-balanced: {chunk:?}"
        );
    }
    assert!(chunks[0].starts_with("```rust\n"));
    assert!(
        chunks[1].starts_with("```rust\n"),
        "the next chunk reopens the fence: {:?}",
        chunks[1]
    );
}

// ---------------------------------------------------------------------------
// Delivery: success, chunking, replies, parse mode
// ---------------------------------------------------------------------------

#[test]
fn deliver_chunks_posts_every_chunk_and_only_the_first_replies() {
    let server = ScriptedServer::start(vec![ok_message(1), ok_message(2), ok_message(3)]);
    let mut adapter = adapter_for(&server);
    let reply = "word ".repeat(1500);
    let outbound = OutboundMessage::new(CHAT, reply.trim()).with_reply_to("2900");
    let ack = adapter.deliver(&outbound).expect("delivery succeeds");
    assert_eq!(ack.chunks, ack.message_ids.len());
    assert!(ack.chunks >= 2, "the fixture needs several chunks");
    let requests = server.requests();
    assert_eq!(requests.len(), ack.chunks);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            format!("/bot{TOKEN}/sendMessage"),
            "the Bot API path carries the token"
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(request.header("authorization"), None);
        let body = request.json();
        assert_eq!(body["chat_id"].as_i64(), Some(CHAT.parse().unwrap()));
        let text = body["text"].as_str().expect("text string");
        assert!(text.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS);
        assert!(
            body.get("parse_mode").is_none(),
            "plain text has no parse mode"
        );
        if index == 0 {
            assert_eq!(body["reply_to_message_id"].as_i64(), Some(2900));
        } else {
            assert!(body.get("reply_to_message_id").is_none());
        }
    }
}

#[test]
fn fenced_text_selects_markdown_v2_and_stays_fence_balanced() {
    let server = ScriptedServer::start(vec![
        ok_message(10),
        ok_message(11),
        ok_message(12),
        ok_message(13),
    ]);
    let mut adapter = adapter_for(&server);
    let body = "let value = 42;\n".repeat(600);
    let text = format!("```rust\n{body}```");
    let ack = adapter
        .deliver(&OutboundMessage::new(CHAT, text))
        .expect("delivery");
    assert!(ack.chunks >= 2);
    let requests = server.requests();
    for request in &requests {
        let body = request.json();
        assert_eq!(body["parse_mode"].as_str(), Some("MarkdownV2"));
        let text = body["text"].as_str().expect("text string");
        assert_eq!(
            text.matches("```").count() % 2,
            0,
            "the delivered chunk is valid on its own"
        );
        assert!(text.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_CHARS);
    }
}

#[test]
fn deliver_dedupe_returns_the_earlier_ack_without_a_second_send() {
    let server = ScriptedServer::start(vec![ok_message(21)]);
    let mut adapter = adapter_for(&server);
    let outbound = OutboundMessage::new(CHAT, "one").with_delivery_id("turn-1");
    let first = adapter.deliver(&outbound).expect("first delivery");
    let second = adapter.deliver(&outbound).expect("repeat delivery");
    assert_eq!(first, second);
    assert_eq!(server.request_count(), 1);
}

#[test]
fn tool_output_rides_with_the_reply_text() {
    let server = ScriptedServer::start(vec![ok_message(30)]);
    let mut adapter = adapter_for(&server);
    let outbound =
        OutboundMessage::new(CHAT, "result:").with_tool_output("build", "ok\n2 warnings");
    adapter.deliver(&outbound).expect("delivery");
    let body = server.requests()[0].json();
    let text = body["text"].as_str().expect("text string");
    assert!(text.contains("build"));
    assert!(text.contains("ok\n2 warnings"));
}

// ---------------------------------------------------------------------------
// Retry policy
// ---------------------------------------------------------------------------

#[test]
fn rate_limit_retry_after_is_honoured_then_the_send_succeeds() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(
            429,
            json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry after 0",
                "parameters": { "retry_after": 0 }
            }),
        ),
        ok_message(40),
    ]);
    let mut adapter = adapter_for(&server);
    let ack = adapter
        .deliver(&OutboundMessage::new(CHAT, "retry me"))
        .expect("the retry lands");
    assert_eq!(ack.message_ids, vec!["40"]);
    assert_eq!(server.request_count(), 2);
}

#[test]
fn server_error_backs_off_and_retries() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::raw(503, "upstream unavailable"),
        ok_message(41),
    ]);
    let mut adapter = adapter_for(&server);
    let ack = adapter
        .deliver(&OutboundMessage::new(CHAT, "retry me"))
        .expect("the retry lands");
    assert_eq!(ack.message_ids, vec!["41"]);
    assert_eq!(server.request_count(), 2);
}

#[test]
fn permanent_refusals_are_not_retried() {
    for status in [400u16, 401, 403] {
        let server = ScriptedServer::start(vec![ScriptedResponse::json(
            status,
            json!({ "ok": false, "error_code": status, "description": "refused" }),
        )]);
        let mut adapter = adapter_for(&server);
        let error = adapter
            .deliver(&OutboundMessage::new(CHAT, "nope"))
            .expect_err("permanent refusal");
        match error {
            DeliveryError::Permanent { status: seen, .. } => assert_eq!(seen, status),
            other => panic!("expected Permanent, got {other:?}"),
        }
        assert_eq!(server.request_count(), 1, "HTTP {status} is not retried");
    }
}

#[test]
fn rate_limit_exhaustion_is_typed() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(
            429,
            json!({ "ok": false, "error_code": 429, "parameters": { "retry_after": 0 } }),
        ),
        ScriptedResponse::json(
            429,
            json!({ "ok": false, "error_code": 429, "parameters": { "retry_after": 0 } }),
        ),
        ScriptedResponse::json(
            429,
            json!({ "ok": false, "error_code": 429, "parameters": { "retry_after": 0 } }),
        ),
    ]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHAT, "stuck"))
        .expect_err("rate limited");
    match error {
        DeliveryError::RateLimited { attempts, .. } => assert_eq!(attempts, 3),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(server.request_count(), 3);
}

// ---------------------------------------------------------------------------
// Edits and redaction
// ---------------------------------------------------------------------------

#[test]
fn edit_success_posts_edit_message_text() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        200,
        json!({ "ok": true, "result": true }),
    )]);
    let mut adapter = adapter_for(&server);
    adapter
        .edit_message(CHAT, "5001", "updated")
        .expect("edit succeeds");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, format!("/bot{TOKEN}/editMessageText"));
    let body = requests[0].json();
    assert_eq!(body["chat_id"].as_i64(), Some(CHAT.parse().unwrap()));
    assert_eq!(body["message_id"].as_str(), Some("5001"));
    assert_eq!(body["text"].as_str(), Some("updated"));
}

#[test]
fn editing_a_too_old_message_is_a_typed_refusal() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        400,
        json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: message is too old to be edited"
        }),
    )]);
    let mut adapter = adapter_for(&server);
    match adapter.edit_message(CHAT, "5001", "updated") {
        Err(TelegramEditError::TooOld { body }) => {
            assert!(body.contains("too old"), "{body}");
        }
        other => panic!("expected TooOld, got {other:?}"),
    }
    assert_eq!(server.request_count(), 1);
}

#[test]
fn an_oversized_edit_is_refused_locally() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let text = "x".repeat(TELEGRAM_MAX_MESSAGE_CHARS + 1);
    match adapter.edit_message(CHAT, "5001", &text) {
        Err(TelegramEditError::TooLong { units }) => {
            assert_eq!(units, TELEGRAM_MAX_MESSAGE_CHARS + 1);
        }
        other => panic!("expected TooLong, got {other:?}"),
    }
    assert_eq!(server.request_count(), 0);
}

#[test]
fn an_error_body_never_leaks_the_bot_token() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        401,
        json!({
            "ok": false,
            "error_code": 401,
            "description": format!("Unauthorized: bad token {TOKEN}")
        }),
    )]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHAT, "nope"))
        .expect_err("permanent refusal");
    let rendered = error.to_string();
    assert!(!rendered.contains(TOKEN), "token leaked: {rendered}");
    assert!(
        rendered.contains("[REDACTED]"),
        "token is redacted: {rendered}"
    );
}
