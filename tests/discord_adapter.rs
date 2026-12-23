//! L9-06: Discord adapter contract witnesses.
//!
//! No live Discord. Delivery is driven against a loopback HTTP server that
//! answers scripted status/body pairs; inbound policy runs on payloads shaped
//! like Gateway `MESSAGE_CREATE` objects. The token is a fixture value and
//! every assertion that inspects a rendered error or config also asserts the
//! token did not leak.

use hermes_agent_rs::platforms::discord::{
    chunk_message, DiscordAdapter, InteractionOutcome, DISCORD_MAX_MESSAGE_CHARS, REQUIRED_INTENTS,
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
use std::time::{Duration, Instant};

const TOKEN: &str = "test-bot-token-secret";
const BOT_ID: &str = "999";
const GUILD: &str = "100";
const CHANNEL: &str = "200";

// ---------------------------------------------------------------------------
// Scripted loopback HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ScriptedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
    delay: Option<Duration>,
}

impl ScriptedResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_string(),
            delay: None,
        }
    }

    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            delay: None,
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    fn bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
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
    received_at: Instant,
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
                            if let Some(delay) = response.delay {
                                thread::sleep(delay);
                            }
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
    let received_at = Instant::now();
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
        received_at,
    })
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn base_config(server: &ScriptedServer) -> AdapterConfig {
    AdapterConfig::new(TOKEN)
        .with_api_base(&server.base)
        .with_bot_user(BOT_ID)
        .with_allowlists(&[GUILD], &[CHANNEL])
        .with_trigger(TriggerPolicy {
            require_mention: true,
            command_prefix: Some("!hermes".into()),
            allow_direct_messages: false,
        })
        .with_known_commands(&["model", "status"])
        .with_dedupe_capacity(16)
        .with_retry(
            3,
            Duration::from_millis(5),
            Duration::from_millis(20),
            Duration::from_secs(1),
        )
}

fn adapter_for(server: &ScriptedServer) -> DiscordAdapter {
    DiscordAdapter::new(base_config(server))
}

fn message(
    id: u64,
    guild: Option<&str>,
    channel: &str,
    author_id: &str,
    author_bot: bool,
    content: &str,
    mention_bot: bool,
) -> Value {
    let mentions = if mention_bot {
        json!([{ "id": BOT_ID, "username": "hermes" }])
    } else {
        json!([])
    };
    json!({
        "id": id.to_string(),
        "guild_id": guild,
        "channel_id": channel,
        "author": {
            "id": author_id,
            "username": "alice",
            "global_name": "Alice",
            "bot": author_bot,
        },
        "content": content,
        "mentions": mentions,
    })
}

// ---------------------------------------------------------------------------
// Inbound shaping
// ---------------------------------------------------------------------------

#[test]
fn inbound_shapes_fields_and_resolves_mentions() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = json!({
        "id": "3001",
        "channel_id": CHANNEL,
        "guild_id": GUILD,
        "author": {
            "id": "42",
            "username": "alice",
            "global_name": "Alice",
            "bot": false,
        },
        "member": { "nick": "Ali" },
        "content": "hi <@999> <@&777> <#555> and <@!999> plus <@123>",
        "mentions": [
            { "id": "999", "username": "hermes" },
            { "id": "123", "username": "bob" }
        ],
        "referenced_message": { "id": "2900" },
        "attachments": [{
            "id": "a1",
            "filename": "report.png",
            "url": "https://cdn.example/report.png",
            "content_type": "image/png",
            "size": 1234
        }]
    });
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.platform, "discord");
    assert_eq!(turn.source, "discord");
    assert_eq!(turn.guild_id.as_deref(), Some(GUILD));
    assert_eq!(turn.channel_id, CHANNEL);
    assert_eq!(turn.parent_channel_id, None);
    assert_eq!(turn.author_id, "42");
    assert_eq!(turn.author_name, "Ali");
    assert_eq!(
        turn.text,
        "hi @hermes @role:777 #channel:555 and @hermes plus @bob"
    );
    assert_eq!(turn.reply_to.as_deref(), Some("2900"));
    assert_eq!(turn.raw_id, "3001");
    assert_eq!(turn.session_key, "discord:100:200");
    assert_eq!(turn.command, None);
    assert_eq!(turn.attachments.len(), 1);
    assert_eq!(turn.attachments[0].id, "a1");
    assert_eq!(turn.attachments[0].filename, "report.png");
    assert_eq!(turn.attachments[0].mime.as_deref(), Some("image/png"));
    assert_eq!(turn.attachments[0].size, 1234);
}

#[test]
fn unknown_mention_keeps_a_readable_user_token() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = json!({
        "id": "3002",
        "channel_id": CHANNEL,
        "guild_id": GUILD,
        "author": { "id": "42", "username": "alice" },
        "content": "<@999> ping <@888>",
        "mentions": [{ "id": "999", "username": "hermes" }],
    });
    let turn = adapter.handle_inbound(&payload).expect("admitted turn");
    assert_eq!(turn.text, "@hermes ping @user:888");
}

// ---------------------------------------------------------------------------
// Mention / allowlist policy table
// ---------------------------------------------------------------------------

struct PolicyCase {
    label: &'static str,
    guild: Option<&'static str>,
    channel: &'static str,
    parent: Option<&'static str>,
    author_id: &'static str,
    author_bot: bool,
    content: &'static str,
    mention_bot: bool,
    guilds: &'static [&'static str],
    channels: &'static [&'static str],
    trigger: TriggerPolicy,
    expected: bool,
    expected_text: Option<&'static str>,
    expected_command: Option<&'static str>,
}

fn default_trigger() -> TriggerPolicy {
    TriggerPolicy {
        require_mention: true,
        command_prefix: Some("!hermes".into()),
        allow_direct_messages: false,
    }
}

#[test]
fn mention_and_allowlist_policy_table() {
    let cases = vec![
        PolicyCase {
            label: "mentioned in an allowlisted guild and channel",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@hermes hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "unmentioned channel message",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "ambient chatter",
            mention_bot: false,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "mention of another user only",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@123> look",
            mention_bot: false,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "guild not allowlisted",
            guild: Some("101"),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "channel not allowlisted",
            guild: Some(GUILD),
            channel: "201",
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "empty guild allowlist denies",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &[],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "empty channel allowlist denies",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "wildcards are explicit, not the empty-list default",
            guild: Some("101"),
            channel: "201",
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "<@999> hello",
            mention_bot: true,
            guilds: &["*"],
            channels: &["*"],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@hermes hello"),
            expected_command: None,
        },
        PolicyCase {
            label: "prefix command needs no mention and is stripped",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "!hermes run now",
            mention_bot: false,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("run now"),
            expected_command: Some("run"),
        },
        PolicyCase {
            label: "prefix glued to a word is not a command",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "!hermesrun now",
            mention_bot: false,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "unmentioned channel admitted only when require_mention is off",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "ambient chatter",
            mention_bot: false,
            guilds: &[GUILD],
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
            label: "dm admitted with both opt-in and wildcard channel",
            guild: None,
            channel: "900",
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "help",
            mention_bot: false,
            guilds: &[],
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
            label: "dm denied without the explicit opt-in",
            guild: None,
            channel: "900",
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "help",
            mention_bot: false,
            guilds: &[],
            channels: &["*"],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "dm denied by an empty channel allowlist",
            guild: None,
            channel: "900",
            parent: None,
            author_id: "42",
            author_bot: false,
            content: "help",
            mention_bot: false,
            guilds: &[],
            channels: &[],
            trigger: TriggerPolicy {
                require_mention: true,
                command_prefix: None,
                allow_direct_messages: true,
            },
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "the bot's own message is ignored",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: BOT_ID,
            author_bot: false,
            content: "<@999> echo",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "another bot is ignored",
            guild: Some(GUILD),
            channel: CHANNEL,
            parent: None,
            author_id: "77",
            author_bot: true,
            content: "<@999> relay",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: false,
            expected_text: None,
            expected_command: None,
        },
        PolicyCase {
            label: "thread message admitted through its parent channel",
            guild: Some(GUILD),
            channel: "901",
            parent: Some(CHANNEL),
            author_id: "42",
            author_bot: false,
            content: "<@999> in thread",
            mention_bot: true,
            guilds: &[GUILD],
            channels: &[CHANNEL],
            trigger: default_trigger(),
            expected: true,
            expected_text: Some("@hermes in thread"),
            expected_command: None,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let mut config = AdapterConfig::new(TOKEN)
            .with_api_base("http://127.0.0.1:9")
            .with_bot_user(BOT_ID)
            .with_allowlists(case.guilds, case.channels)
            .with_trigger(case.trigger);
        config.dedupe_capacity = 16;
        let mut adapter = DiscordAdapter::new(config);
        let mut payload = message(
            5000 + index as u64,
            case.guild,
            case.channel,
            case.author_id,
            case.author_bot,
            case.content,
            case.mention_bot,
        );
        if let Some(parent) = case.parent {
            payload["channel"] = json!({ "parent_id": parent });
        }
        let turn = adapter.handle_inbound(&payload);
        match (case.expected, turn) {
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
    let config = AdapterConfig::new(TOKEN)
        .with_api_base(&server.base)
        .with_bot_user(BOT_ID)
        .with_allowlists(&[], &["*"])
        .with_trigger(TriggerPolicy {
            require_mention: false,
            command_prefix: None,
            allow_direct_messages: true,
        })
        .with_dedupe_capacity(2);
    let mut adapter = DiscordAdapter::new(config);
    let one = message(1, None, "900", "42", false, "one", false);
    let two = message(2, None, "900", "42", false, "two", false);
    let three = message(3, None, "900", "42", false, "three", false);
    assert!(adapter.handle_inbound(&one).is_some());
    assert!(adapter.handle_inbound(&two).is_some());
    assert!(adapter.handle_inbound(&three).is_some());
    assert!(
        adapter.handle_inbound(&one).is_some(),
        "id 1 was evicted by id 3 and is processable again"
    );
    assert!(
        adapter.handle_inbound(&one).is_none(),
        "the repeat of an admitted id is suppressed"
    );
    assert!(
        adapter.handle_inbound(&three).is_none(),
        "id 3 is still inside the two-entry window"
    );
}

// ---------------------------------------------------------------------------
// Chunking
// ---------------------------------------------------------------------------

#[test]
fn chunk_short_text_is_unchanged() {
    assert_eq!(chunk_message("hello", 2000), vec!["hello".to_string()]);
}

#[test]
fn chunk_splits_on_word_boundaries_within_the_limit() {
    let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
    let chunks = chunk_message(text, 20);
    assert!(chunks.len() > 1);
    for chunk in &chunks {
        assert!(chunk.chars().count() <= 20, "chunk exceeds 20: {chunk:?}");
    }
    let original = text
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let rebuilt = chunks
        .join(" ")
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(original, rebuilt, "no word may be broken or lost");
}

#[test]
fn chunk_hard_splits_a_word_that_cannot_fit() {
    let chunks = chunk_message("abcdefghijklmnopqrstuvwxyz", 10);
    assert_eq!(
        chunks,
        vec!["abcdefghij", "klmnopqrst", "uvwxyz"],
        "a long word is hard-split into full windows"
    );
}

#[test]
fn chunk_closes_and_reopens_code_fences() {
    let text = "```rust\nfn main() {\n    println!(\"hello\");\n}\nfn second() { let x = 1; }\n```";
    let chunks = chunk_message(text, 50);
    assert!(chunks.len() > 1);
    for chunk in &chunks {
        assert!(chunk.chars().count() <= 50, "chunk exceeds 50: {chunk:?}");
        assert_eq!(
            chunk.matches("```").count() % 2,
            0,
            "every chunk is fence-balanced: {chunk:?}"
        );
    }
    assert!(
        chunks.iter().any(|chunk| chunk.ends_with("\n```")),
        "the chunk cut inside the fence is closed: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|chunk| chunk.starts_with("```rust\n")),
        "the next chunk reopens the fence with its language: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|chunk| chunk.contains("println")),
        "code content survives chunking: {chunks:?}"
    );
}

#[test]
fn chunk_counts_characters_not_bytes() {
    let text = "é".repeat(25);
    let chunks = chunk_message(&text, 10);
    assert_eq!(chunks.len(), 3);
    for chunk in &chunks {
        assert!(chunk.chars().count() <= 10);
        assert!(
            chunk.len() > chunk.chars().count(),
            "UTF-8 bytes exceed chars"
        );
    }
}

// ---------------------------------------------------------------------------
// Delivery: success, chunking, replies, embeds
// ---------------------------------------------------------------------------

#[test]
fn deliver_chunks_posts_all_chunks_and_only_the_first_replies() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(200, json!({ "id": "m1" })),
        ScriptedResponse::json(200, json!({ "id": "m2" })),
        ScriptedResponse::json(200, json!({ "id": "m3" })),
    ]);
    let mut adapter = adapter_for(&server);
    let reply = "word ".repeat(900);
    let outbound = OutboundMessage::new(CHANNEL, reply.trim())
        .with_reply_to("2900")
        .with_delivery_id("turn-1");
    let ack = adapter.deliver(&outbound).expect("delivery succeeds");
    assert_eq!(ack.message_ids, vec!["m1", "m2", "m3"]);
    assert_eq!(ack.chunks, 3);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/channels/200/messages");
        assert_eq!(
            request.header("authorization"),
            Some("Bot test-bot-token-secret")
        );
        let body = request.json();
        let content = body["content"].as_str().expect("content string");
        assert!(
            content.chars().count() <= DISCORD_MAX_MESSAGE_CHARS,
            "chunk {index} exceeds Discord's cap"
        );
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        if index == 0 {
            assert_eq!(
                body["message_reference"]["message_id"]
                    .as_str()
                    .expect("reply reference"),
                "2900"
            );
        } else {
            assert!(body.get("message_reference").is_none());
        }
    }
    let reconstructed = requests
        .iter()
        .map(|request| request.json()["content"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        reconstructed.split_whitespace().collect::<Vec<_>>(),
        reply.split_whitespace().collect::<Vec<_>>()
    );
}

#[test]
fn tool_output_embeds_only_when_configured() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(200, json!({ "id": "m1" }))]);
    let mut adapter = DiscordAdapter::new(base_config(&server).with_tool_embeds(true));
    let outbound = OutboundMessage::new(CHANNEL, "").with_tool_output("search_web", "{\"hits\":3}");
    let ack = adapter.deliver(&outbound).expect("delivery succeeds");
    assert_eq!(ack.chunks, 1);
    let request = server.requests().pop().expect("one request");
    let body = request.json();
    assert_eq!(body["content"], "");
    assert_eq!(body["embeds"][0]["title"], "search_web");
    assert_eq!(body["embeds"][0]["description"], "{\"hits\":3}");

    let server = ScriptedServer::start(vec![ScriptedResponse::json(200, json!({ "id": "m2" }))]);
    let mut adapter = adapter_for(&server);
    let outbound = OutboundMessage::new(CHANNEL, "").with_tool_output("search_web", "{\"hits\":3}");
    adapter.deliver(&outbound).expect("delivery succeeds");
    let request = server.requests().pop().expect("one request");
    let body = request.json();
    assert!(body.get("embeds").is_none(), "embeds stay off by default");
    let content = body["content"].as_str().expect("text fallback");
    assert!(content.contains("search_web"));
    assert!(content.contains("{\"hits\":3}"));
    assert!(content.contains("~~~~"));
}

#[test]
fn empty_outbound_is_rejected_without_a_send() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "   "))
        .expect_err("nothing to deliver");
    assert!(matches!(error, DeliveryError::InvalidMessage(_)));
    assert_eq!(server.request_count(), 0);
}

// ---------------------------------------------------------------------------
// Delivery: retries and permanent failures
// ---------------------------------------------------------------------------

#[test]
fn retries_429_and_honours_retry_after() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(
            429,
            json!({ "retry_after": 0.05, "message": "rate limited" }),
        ),
        ScriptedResponse::json(200, json!({ "id": "m1" })),
    ]);
    let mut adapter = adapter_for(&server);
    let started = Instant::now();
    let ack = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect("delivery succeeds after the wait");
    let elapsed = started.elapsed();
    assert_eq!(ack.message_ids, vec!["m1"]);
    assert_eq!(server.request_count(), 2);
    assert!(
        elapsed >= Duration::from_millis(35),
        "honoured retry_after (elapsed {elapsed:?})"
    );
}

#[test]
fn retry_after_header_is_honoured_when_the_body_has_none() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::raw(429, "{}").with_header("Retry-After", "0.04"),
        ScriptedResponse::json(200, json!({ "id": "m1" })),
    ]);
    let mut adapter = adapter_for(&server);
    let started = Instant::now();
    adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect("delivery succeeds");
    assert_eq!(server.request_count(), 2);
    assert!(
        started.elapsed() >= Duration::from_millis(25),
        "honoured the Retry-After header"
    );
}

#[test]
fn gives_up_after_bounded_429_attempts() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(429, json!({ "retry_after": 0 })),
        ScriptedResponse::json(429, json!({ "retry_after": 0 })),
        ScriptedResponse::json(429, json!({ "retry_after": 0 })),
    ]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect_err("bounded attempts exhausted");
    assert!(
        matches!(error, DeliveryError::RateLimited { attempts: 3, .. }),
        "unexpected error: {error}"
    );
    assert_eq!(server.request_count(), 3);
}

#[test]
fn retries_5xx_with_backoff_then_succeeds() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(500, json!({ "message": "boom" })),
        ScriptedResponse::raw(503, "service unavailable"),
        ScriptedResponse::json(200, json!({ "id": "m1" })),
    ]);
    let mut adapter = adapter_for(&server);
    let ack = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect("delivery succeeds after two transient failures");
    assert_eq!(ack.message_ids, vec!["m1"]);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1].received_at >= requests[0].received_at,
        "backoff never moves time backwards"
    );
}

#[test]
fn exhausting_5xx_reports_status_and_attempts() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(500, json!({ "message": "boom" })),
        ScriptedResponse::json(500, json!({ "message": "boom again" })),
    ]);
    let mut adapter = DiscordAdapter::new(base_config(&server).with_retry(
        2,
        Duration::from_millis(5),
        Duration::from_millis(10),
        Duration::from_secs(1),
    ));
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect_err("5xx exhaustion");
    assert!(
        matches!(
            error,
            DeliveryError::ServerError {
                status: 500,
                attempts: 2,
                ..
            }
        ),
        "unexpected error: {error}"
    );
    assert_eq!(server.request_count(), 2);
}

#[test]
fn permanent_4xx_fails_immediately() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(
        400,
        json!({ "message": "invalid form body" }),
    )]);
    let mut adapter = adapter_for(&server);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect_err("permanent failure");
    match error {
        DeliveryError::Permanent { status, body } => {
            assert_eq!(status, 400);
            assert!(body.contains("invalid form body"), "body summary: {body}");
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(server.request_count(), 1);
}

#[test]
fn auth_failures_are_never_retried() {
    for status in [401u16, 403u16] {
        let server = ScriptedServer::start(vec![ScriptedResponse::raw(status, "{}")]);
        let mut adapter = adapter_for(&server);
        let error = adapter
            .deliver(&OutboundMessage::new(CHANNEL, "hello"))
            .expect_err("auth failure");
        assert!(
            matches!(error, DeliveryError::Permanent { status: actual, .. } if actual == status),
            "status {status}: unexpected error {error}"
        );
        assert_eq!(
            server.request_count(),
            1,
            "status {status} must not be retried"
        );
    }
}

#[test]
fn token_never_leaks_from_config_or_an_error_body() {
    let server = ScriptedServer::start(vec![ScriptedResponse::raw(
        400,
        format!("bad token {TOKEN}"),
    )]);
    let config = base_config(&server);
    let debug = format!("{config:?}");
    assert!(!debug.contains(TOKEN), "config Debug must redact the token");
    assert!(debug.contains("REDACTED"));
    let mut adapter = DiscordAdapter::new(config);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect_err("permanent failure");
    let rendered = error.to_string();
    assert!(
        !rendered.contains(TOKEN),
        "error leaked the token: {rendered}"
    );
    assert!(rendered.contains("[REDACTED]"));
}

#[test]
fn https_api_base_never_sends_the_token_over_plaintext() {
    // A listener that accepts TCP and drops the connection: it can never
    // complete a TLS handshake, so `deliver` must fail before the token is
    // written in clear text.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind plaintext trap");
    let port = listener.local_addr().expect("trap address").port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let trap = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buffer = [0u8; 4096];
            if let Ok(read) = stream.read(&mut buffer) {
                sink.lock()
                    .expect("trap log")
                    .extend_from_slice(&buffer[..read]);
            }
        }
    });
    let config = AdapterConfig::new(TOKEN)
        .with_bot_user(BOT_ID)
        .with_allowlists(&[GUILD], &[CHANNEL])
        .with_api_base(format!("https://127.0.0.1:{port}"))
        .with_retry(
            1,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_secs(1),
        );
    let mut adapter = DiscordAdapter::new(config);
    let error = adapter
        .deliver(&OutboundMessage::new(CHANNEL, "hello"))
        .expect_err("the plaintext trap cannot complete a TLS handshake");
    assert!(matches!(error, DeliveryError::Transport(_)), "{error:?}");
    assert!(!error.to_string().contains(TOKEN));
    trap.join().expect("trap thread");
    let captured = received.lock().expect("trap log").clone();
    let plaintext = String::from_utf8_lossy(&captured);
    assert!(
        !plaintext.contains(TOKEN),
        "the bot token crossed a plaintext link"
    );
    assert!(
        !plaintext.contains("POST /channels"),
        "an HTTP request was sent before the TLS handshake completed"
    );
}

// ---------------------------------------------------------------------------
// Delivery dedupe and resume
// ---------------------------------------------------------------------------

#[test]
fn a_completed_delivery_is_not_repeated() {
    let server = ScriptedServer::start(vec![ScriptedResponse::json(200, json!({ "id": "m1" }))]);
    let mut adapter = adapter_for(&server);
    let outbound = OutboundMessage::new(CHANNEL, "hello").with_delivery_id("delivery-1");
    let first = adapter.deliver(&outbound).expect("first delivery");
    let second = adapter.deliver(&outbound).expect("deduped delivery");
    assert_eq!(first, second);
    assert_eq!(server.request_count(), 1);
}

#[test]
fn chunked_delivery_resumes_after_the_last_chunk_that_landed() {
    let server = ScriptedServer::start(vec![
        ScriptedResponse::json(200, json!({ "id": "m1" })),
        ScriptedResponse::json(500, json!({ "message": "boom" })),
        ScriptedResponse::json(500, json!({ "message": "boom" })),
        ScriptedResponse::json(200, json!({ "id": "m2" })),
        ScriptedResponse::json(200, json!({ "id": "m3" })),
    ]);
    let mut adapter = DiscordAdapter::new(base_config(&server).with_retry(
        2,
        Duration::from_millis(5),
        Duration::from_millis(10),
        Duration::from_secs(1),
    ));
    let reply = (0..900)
        .map(|index| format!("w{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    let outbound = OutboundMessage::new(CHANNEL, reply).with_delivery_id("turn-2");
    adapter
        .deliver(&outbound)
        .expect_err("the second chunk fails after two attempts");
    assert_eq!(server.request_count(), 3);

    let ack = adapter
        .deliver(&outbound)
        .expect("the retry resumes at the failed chunk");
    assert_eq!(ack.message_ids, vec!["m1", "m2", "m3"]);
    assert_eq!(ack.chunks, 3);
    assert_eq!(server.request_count(), 5);

    let requests = server.requests();
    let contents = requests
        .iter()
        .map(|request| request.json()["content"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        contents
            .iter()
            .filter(|content| *content == &contents[0])
            .count(),
        1,
        "the first chunk is never resent"
    );
}

// ---------------------------------------------------------------------------
// Slash interactions
// ---------------------------------------------------------------------------

fn interaction(id: &str, name: &str, options: Value) -> Value {
    json!({
        "id": id,
        "type": 2,
        "guild_id": GUILD,
        "channel_id": CHANNEL,
        "member": {
            "nick": "Ali",
            "user": {
                "id": "42",
                "username": "alice",
                "global_name": "Alice"
            }
        },
        "data": {
            "name": name,
            "options": options
        }
    })
}

#[test]
fn slash_command_maps_to_a_turn_with_its_command_text() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = interaction(
        "7001",
        "model",
        json!([
            { "name": "name", "type": 3, "value": "opus" },
            {
                "name": "group",
                "type": 1,
                "options": [{ "name": "level", "type": 4, "value": 2 }]
            }
        ]),
    );
    let outcome = adapter.handle_interaction(&payload);
    let turn = match outcome {
        InteractionOutcome::Turn(turn) => turn,
        other => panic!("expected a turn, got {other:?}"),
    };
    assert_eq!(turn.text, "/model opus group 2");
    assert_eq!(turn.command.as_deref(), Some("model"));
    assert_eq!(turn.raw_id, "7001");
    assert_eq!(turn.author_id, "42");
    assert_eq!(turn.author_name, "Ali");
    assert_eq!(turn.channel_id, CHANNEL);
}

#[test]
fn unknown_slash_command_returns_a_refusal_payload() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let outcome = adapter.handle_interaction(&interaction("7002", "explode", json!([])));
    let refusal = match outcome {
        InteractionOutcome::Refusal(refusal) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(refusal.text.contains("Unknown command: /explode"));
    assert!(refusal.text.contains("/model"));
    let body = refusal.response_body();
    assert_eq!(body["type"], json!(4));
    assert_eq!(body["data"]["flags"], json!(64));
    assert!(body["data"]["content"]
        .as_str()
        .unwrap()
        .contains("Unknown command"));
}

#[test]
fn interaction_from_a_disallowed_channel_is_silent() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let mut payload = interaction("7003", "model", json!([]));
    payload["channel_id"] = json!("9999");
    assert_eq!(
        adapter.handle_interaction(&payload),
        InteractionOutcome::Ignore
    );
}

#[test]
fn duplicate_interaction_is_ignored_once() {
    let server = ScriptedServer::start(Vec::new());
    let mut adapter = adapter_for(&server);
    let payload = interaction("7004", "status", json!([]));
    assert!(matches!(
        adapter.handle_interaction(&payload),
        InteractionOutcome::Turn(_)
    ));
    assert_eq!(
        adapter.handle_interaction(&payload),
        InteractionOutcome::Ignore
    );
}

#[test]
fn required_intents_cover_guild_dm_and_content() {
    assert_eq!(REQUIRED_INTENTS & (1 << 0), 1 << 0, "GUILDS");
    assert_eq!(REQUIRED_INTENTS & (1 << 9), 1 << 9, "GUILD_MESSAGES");
    assert_eq!(REQUIRED_INTENTS & (1 << 12), 1 << 12, "DIRECT_MESSAGES");
    assert_eq!(REQUIRED_INTENTS & (1 << 15), 1 << 15, "MESSAGE_CONTENT");
    assert_eq!(AdapterConfig::new(TOKEN).intents, REQUIRED_INTENTS);
}
