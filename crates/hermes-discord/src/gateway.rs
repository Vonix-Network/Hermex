//! Discord gateway client.
//!
//! Speaks opcode HELLO, IDENTIFY, HEARTBEAT, HEARTBEAT_ACK, RECONNECT,
//! INVALID_SESSION, and RESUME. Dispatch events yielded to the bot are
//! `READY`, `RESUMED`, and `MESSAGE_CREATE`. The bot token is read from the
//! environment only while an IDENTIFY or RESUME frame is built.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::events::parse_message_create;
use crate::token::read_token;
use crate::{DiscordError, MessageCreate};

const OP_DISPATCH: u64 = 0;
const OP_HEARTBEAT: u64 = 1;
const OP_IDENTIFY: u64 = 2;
const OP_RESUME: u64 = 6;
const OP_RECONNECT: u64 = 7;
const OP_INVALID_SESSION: u64 = 9;
const OP_HELLO: u64 = 10;
const OP_HEARTBEAT_ACK: u64 = 11;

/// `GUILD_MESSAGES`.
const INTENT_GUILD_MESSAGES: u64 = 1 << 9;
/// `MESSAGE_CONTENT`.
const INTENT_MESSAGE_CONTENT: u64 = 1 << 15;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Session data required to RESUME (opcode 6). The token is not stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    pub session_id: String,
    pub seq: Option<u64>,
}

/// Events the dispatch loop yields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayEvent {
    Ready {
        session_id: String,
        resume_gateway_url: Option<String>,
        user_id: u64,
    },
    Resumed,
    MessageCreate(MessageCreate),
    /// Opcode 7, or the socket closed. The caller should RESUME when it has a session.
    Reconnect,
    /// Opcode 9. `resumable` is Discord's boolean payload.
    InvalidSession {
        resumable: bool,
    },
}

struct Payload {
    op: u64,
    d: Value,
    s: Option<u64>,
    t: Option<String>,
}

enum Outbound {
    Text(String),
    Pong(Vec<u8>),
    StartHeartbeat(Duration),
    BeatNow,
    Ack,
}

enum ReaderDone {
    Stop,
    Reconnect,
}

enum Step {
    Continue,
    Reconnect,
    Stop,
}

struct SharedSeq {
    value: std::sync::Mutex<Option<u64>>,
}

impl SharedSeq {
    fn new(seq: Option<u64>) -> Self {
        Self {
            value: std::sync::Mutex::new(seq),
        }
    }

    fn load(&self) -> Option<u64> {
        *self
            .value
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn observe(&self, seq: Option<u64>) {
        if let Some(seq) = seq {
            *self
                .value
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(seq);
        }
    }
}

/// Live gateway socket. Dropping or [`GatewayConnection::close`] aborts the
/// reader, writer, and heartbeat so they cannot outlive the connection.
pub struct GatewayConnection {
    events: mpsc::Receiver<Result<GatewayEvent, DiscordError>>,
    stop: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    seq: Arc<SharedSeq>,
}

impl GatewayConnection {
    /// Connect to `url` (`ws://` or `wss://`, including the `v` and `encoding` query).
    ///
    /// When `resume` is set, the client sends RESUME (op 6) after HELLO instead of IDENTIFY.
    pub async fn connect(
        url: &str,
        token_env: &str,
        resume: Option<Resume>,
    ) -> Result<Self, DiscordError> {
        if !(url.starts_with("ws://") || url.starts_with("wss://")) {
            return Err(DiscordError::Gateway(
                "gateway url must use ws or wss".into(),
            ));
        }
        // Fail before the socket exists when the variable is missing. The value is dropped.
        read_token(token_env).map(|_| ())?;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (event_tx, event_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(32);
        let (zombie_tx, zombie_rx) = watch::channel(false);
        let seq = Arc::new(SharedSeq::new(
            resume.as_ref().and_then(|session| session.seq),
        ));

        let socket = connect_async(url)
            .await
            .map_err(|error| DiscordError::Gateway(error.to_string()))?;
        let (stream, _response) = socket;
        let (sink, stream) = stream.split();

        let writer = tokio::spawn(writer_loop(
            sink,
            out_rx,
            stop_rx.clone(),
            Arc::clone(&seq),
            zombie_tx,
        ));
        let reader = tokio::spawn(reader_loop(ReaderIo {
            stream,
            outbound: out_tx,
            events: event_tx,
            stop: stop_rx,
            seq: Arc::clone(&seq),
            resume,
            token_env: token_env.to_string(),
            zombie: zombie_rx,
        }));

        Ok(Self {
            events: event_rx,
            stop: stop_tx,
            tasks: vec![reader, writer],
            seq,
        })
    }

    /// Last dispatch sequence (`s`), used as the RESUME `seq`.
    pub fn last_seq(&self) -> Option<u64> {
        self.seq.load()
    }

    /// Next gateway event. `Err` means the socket task ended.
    pub async fn next_event(&mut self) -> Result<GatewayEvent, DiscordError> {
        match self.events.recv().await {
            Some(event) => event,
            None => Err(DiscordError::Gateway("gateway connection closed".into())),
        }
    }

    /// Stop the socket tasks and wait until they have finished.
    pub async fn close(mut self) {
        let _ = self.stop.send(true);
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }
}

impl Drop for GatewayConnection {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Append Discord's gateway query to a base URL from `Get Gateway Bot` or READY.
pub(crate) fn gateway_connect_url(gateway_url: &str) -> String {
    let trimmed = gateway_url.trim().trim_end_matches('/');
    if let Some((base, query)) = trimmed.split_once('?') {
        let has_version = query.split('&').any(|part| part.starts_with("v="));
        if has_version {
            trimmed.to_string()
        } else {
            format!("{base}/?{query}&v=10&encoding=json")
        }
    } else {
        format!("{trimmed}/?v=10&encoding=json")
    }
}

async fn writer_loop<S>(
    mut sink: S,
    mut outbound: mpsc::Receiver<Outbound>,
    mut stop: watch::Receiver<bool>,
    seq: Arc<SharedSeq>,
    zombie_tx: watch::Sender<bool>,
) where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let mut interval: Option<Duration> = None;
    let mut next_beat: Option<Instant> = None;
    let mut waiting_for_ack = false;

    loop {
        let delay = next_beat.map(|when| when.saturating_duration_since(Instant::now()));
        let heartbeat_wait = async {
            match delay {
                Some(delay) => tokio::time::sleep(delay).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            _ = fired(&mut stop) => {
                let _ = sink.send(Message::Close(None)).await;
                break;
            }
            incoming = outbound.recv() => {
                match incoming {
                    Some(Outbound::StartHeartbeat(every)) => {
                        interval = Some(every);
                        next_beat = Some(Instant::now() + every);
                        waiting_for_ack = false;
                    }
                    Some(Outbound::BeatNow) => {
                        if send_heartbeat(&mut sink, &seq).await.is_err() {
                            break;
                        }
                        waiting_for_ack = true;
                    }
                    Some(Outbound::Ack) => {
                        waiting_for_ack = false;
                    }
                    Some(Outbound::Text(text)) => {
                        if sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    Some(Outbound::Pong(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = heartbeat_wait => {
                if waiting_for_ack {
                    tracing::warn!("discord gateway heartbeat ack missed");
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
                if send_heartbeat(&mut sink, &seq).await.is_err() {
                    break;
                }
                waiting_for_ack = true;
                if let Some(every) = interval {
                    next_beat = Some(Instant::now() + every);
                }
            }
        }
    }

    let _ = zombie_tx.send(true);
}

async fn send_heartbeat<S>(sink: &mut S, seq: &SharedSeq) -> Result<(), ()>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    sink.send(Message::Text(heartbeat_frame(seq.load())))
        .await
        .map_err(|_| ())
}

struct ReaderIo<S> {
    stream: S,
    outbound: mpsc::Sender<Outbound>,
    events: mpsc::Sender<Result<GatewayEvent, DiscordError>>,
    stop: watch::Receiver<bool>,
    seq: Arc<SharedSeq>,
    resume: Option<Resume>,
    token_env: String,
    zombie: watch::Receiver<bool>,
}

async fn reader_loop<S>(mut io: ReaderIo<S>)
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let outcome = run_reader(&mut io).await;
    if *io.stop.borrow() {
        return;
    }
    match outcome {
        Ok(ReaderDone::Stop) => {}
        Ok(ReaderDone::Reconnect) => {
            let _ = io.events.send(Ok(GatewayEvent::Reconnect)).await;
        }
        Err(error) => {
            let _ = io.events.send(Err(error)).await;
        }
    }
}

async fn run_reader<S>(io: &mut ReaderIo<S>) -> Result<ReaderDone, DiscordError>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let ReaderIo {
        stream,
        outbound,
        events,
        stop,
        seq,
        resume,
        token_env,
        zombie,
    } = io;
    let hello = match wait_for_hello(stream, outbound, stop, zombie).await {
        Ok(payload) => payload,
        Err(WaitStop::Stopped) => return Ok(ReaderDone::Stop),
        Err(WaitStop::Failed(error)) => return Err(error),
    };
    let interval = heartbeat_interval(&hello.d)?;
    if outbound
        .send(Outbound::StartHeartbeat(interval))
        .await
        .is_err()
    {
        return Err(DiscordError::Gateway("gateway writer stopped".into()));
    }
    let frame = identify_or_resume(token_env, resume.as_ref())?;
    if outbound.send(Outbound::Text(frame)).await.is_err() {
        return Err(DiscordError::Gateway("gateway writer stopped".into()));
    }

    loop {
        tokio::select! {
            biased;
            _ = fired(stop) => return Ok(ReaderDone::Stop),
            _ = fired(zombie) => return Ok(ReaderDone::Reconnect),
            incoming = stream.next() => {
                match incoming {
                    None => return Ok(ReaderDone::Reconnect),
                    Some(Err(error)) => return Err(DiscordError::Gateway(error.to_string())),
                    Some(Ok(message)) => {
                        match handle_message(message, outbound, events, seq).await? {
                            Step::Continue => {}
                            Step::Reconnect => return Ok(ReaderDone::Reconnect),
                            Step::Stop => return Ok(ReaderDone::Stop),
                        }
                    }
                }
            }
        }
    }
}

enum WaitStop {
    Stopped,
    Failed(DiscordError),
}

async fn wait_for_hello<S>(
    stream: &mut S,
    outbound: &mpsc::Sender<Outbound>,
    stop: &mut watch::Receiver<bool>,
    zombie: &mut watch::Receiver<bool>,
) -> Result<Payload, WaitStop>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let deadline = Instant::now() + HELLO_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(WaitStop::Failed(DiscordError::Gateway(
                "timed out waiting for HELLO".into(),
            )));
        }
        let incoming = tokio::select! {
            biased;
            _ = fired(stop) => return Err(WaitStop::Stopped),
            _ = fired(zombie) => return Err(WaitStop::Failed(DiscordError::Gateway(
                "gateway writer stopped before HELLO".into(),
            ))),
            _ = tokio::time::sleep(remaining) => {
                return Err(WaitStop::Failed(DiscordError::Gateway(
                    "timed out waiting for HELLO".into(),
                )));
            }
            incoming = stream.next() => incoming,
        };
        match incoming {
            None => {
                return Err(WaitStop::Failed(DiscordError::Gateway(
                    "gateway closed before HELLO".into(),
                )))
            }
            Some(Err(error)) => {
                return Err(WaitStop::Failed(DiscordError::Gateway(error.to_string())))
            }
            Some(Ok(Message::Ping(payload))) => {
                if outbound.send(Outbound::Pong(payload)).await.is_err() {
                    return Err(WaitStop::Failed(DiscordError::Gateway(
                        "gateway writer stopped before HELLO".into(),
                    )));
                }
            }
            Some(Ok(Message::Close(_))) => {
                return Err(WaitStop::Failed(DiscordError::Gateway(
                    "gateway closed before HELLO".into(),
                )))
            }
            Some(Ok(Message::Text(text))) => {
                let payload = parse_payload(&text).map_err(WaitStop::Failed)?;
                if payload.op == OP_HELLO {
                    return Ok(payload);
                }
                return Err(WaitStop::Failed(DiscordError::Gateway(format!(
                    "expected HELLO, got op {}",
                    payload.op
                ))));
            }
            Some(Ok(_)) => {}
        }
    }
}

async fn handle_message(
    message: Message,
    outbound: &mpsc::Sender<Outbound>,
    events: &mpsc::Sender<Result<GatewayEvent, DiscordError>>,
    seq: &SharedSeq,
) -> Result<Step, DiscordError> {
    match message {
        Message::Text(text) => handle_payload(&text, outbound, events, seq).await,
        Message::Ping(payload) => {
            if outbound.send(Outbound::Pong(payload)).await.is_err() {
                return Ok(Step::Stop);
            }
            Ok(Step::Continue)
        }
        Message::Close(_) => Ok(Step::Reconnect),
        Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => Ok(Step::Continue),
    }
}

async fn handle_payload(
    text: &str,
    outbound: &mpsc::Sender<Outbound>,
    events: &mpsc::Sender<Result<GatewayEvent, DiscordError>>,
    seq: &SharedSeq,
) -> Result<Step, DiscordError> {
    let payload = parse_payload(text)?;
    tracing::debug!(op = payload.op, "discord gateway frame");
    seq.observe(payload.s);
    match payload.op {
        OP_DISPATCH => dispatch(payload, events).await,
        OP_HEARTBEAT => {
            if outbound.send(Outbound::BeatNow).await.is_err() {
                return Ok(Step::Stop);
            }
            Ok(Step::Continue)
        }
        OP_RECONNECT => {
            tracing::info!("discord gateway requested reconnect");
            Ok(Step::Reconnect)
        }
        OP_INVALID_SESSION => {
            let resumable = payload.d.as_bool().unwrap_or(false);
            tracing::info!(resumable, "discord gateway invalid session");
            if events
                .send(Ok(GatewayEvent::InvalidSession { resumable }))
                .await
                .is_err()
            {
                return Ok(Step::Stop);
            }
            Ok(Step::Stop)
        }
        OP_HEARTBEAT_ACK => {
            if outbound.send(Outbound::Ack).await.is_err() {
                return Ok(Step::Stop);
            }
            Ok(Step::Continue)
        }
        OP_HELLO => Ok(Step::Continue),
        _ => Ok(Step::Continue),
    }
}

async fn dispatch(
    payload: Payload,
    events: &mpsc::Sender<Result<GatewayEvent, DiscordError>>,
) -> Result<Step, DiscordError> {
    let event = match payload.t.as_deref() {
        Some("READY") => {
            let event = parse_ready(&payload.d)?;
            if let GatewayEvent::Ready { session_id, .. } = &event {
                tracing::info!(session_id = %session_id, "discord gateway session ready");
            }
            Some(event)
        }
        Some("RESUMED") => {
            tracing::info!("discord gateway session resumed");
            Some(GatewayEvent::Resumed)
        }
        Some("MESSAGE_CREATE") => Some(GatewayEvent::MessageCreate(parse_message_create(
            &payload.d,
        )?)),
        _ => None,
    };
    if let Some(event) = event {
        if events.send(Ok(event)).await.is_err() {
            return Ok(Step::Stop);
        }
    }
    Ok(Step::Continue)
}

fn parse_ready(data: &Value) -> Result<GatewayEvent, DiscordError> {
    let session_id = data
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DiscordError::Gateway("READY missing session_id".into()))?
        .to_string();
    let resume_gateway_url = data
        .get("resume_gateway_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let user_id = crate::events::snowflake(
        data.get("user").and_then(|user| user.get("id")),
        "ready user id",
    )?;
    Ok(GatewayEvent::Ready {
        session_id,
        resume_gateway_url,
        user_id,
    })
}

fn heartbeat_interval(data: &Value) -> Result<Duration, DiscordError> {
    let millis = data
        .get("heartbeat_interval")
        .and_then(Value::as_u64)
        .ok_or_else(|| DiscordError::Gateway("HELLO missing heartbeat_interval".into()))?;
    if millis == 0 {
        return Err(DiscordError::Gateway(
            "HELLO heartbeat_interval was zero".into(),
        ));
    }
    Ok(Duration::from_millis(millis))
}

fn identify_or_resume(token_env: &str, resume: Option<&Resume>) -> Result<String, DiscordError> {
    let token = read_token(token_env)?;
    let frame = match resume {
        Some(session) => resume_frame(token.trim(), &session.session_id, session.seq),
        None => identify_frame(token.trim()),
    };
    drop(token);
    Ok(frame)
}

fn identify_frame(token: &str) -> String {
    serde_json::json!({
        "op": OP_IDENTIFY,
        "d": {
            "token": token,
            "intents": INTENT_GUILD_MESSAGES | INTENT_MESSAGE_CONTENT,
            "properties": {
                "os": std::env::consts::OS,
                "browser": "hermes",
                "device": "hermes"
            }
        }
    })
    .to_string()
}

fn resume_frame(token: &str, session_id: &str, seq: Option<u64>) -> String {
    serde_json::json!({
        "op": OP_RESUME,
        "d": {
            "token": token,
            "session_id": session_id,
            "seq": seq,
        }
    })
    .to_string()
}

fn heartbeat_frame(seq: Option<u64>) -> String {
    serde_json::json!({
        "op": OP_HEARTBEAT,
        "d": seq,
    })
    .to_string()
}

fn parse_payload(text: &str) -> Result<Payload, DiscordError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| DiscordError::Gateway(format!("invalid gateway payload: {error}")))?;
    let op = value
        .get("op")
        .and_then(Value::as_u64)
        .ok_or_else(|| DiscordError::Gateway("gateway payload missing op".into()))?;
    let d = value.get("d").cloned().unwrap_or(Value::Null);
    let s = match value.get("s") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(raw)) => raw.parse().ok(),
        _ => None,
    };
    let t = value.get("t").and_then(Value::as_str).map(str::to_string);
    Ok(Payload { op, d, s, t })
}

async fn fired(flag: &mut watch::Receiver<bool>) {
    if *flag.borrow() {
        return;
    }
    loop {
        if flag.changed().await.is_err() || *flag.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{recv_ws_text, send_ws_text, set_token};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    const INTERVAL_MS: u64 = 200;

    async fn accept_ws(
        listener: &TcpListener,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        accept_async(socket).await.unwrap()
    }

    async fn next_frame<S>(socket: &mut S) -> Result<Value, String>
    where
        S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
    {
        match tokio::time::timeout(Duration::from_secs(2), recv_ws_text(socket)).await {
            Ok(Some(text)) => serde_json::from_str(&text).map_err(|error| error.to_string()),
            Ok(None) => Err("socket closed".into()),
            Err(_) => Err("timed out waiting for a gateway frame".into()),
        }
    }

    #[test]
    fn connect_url_adds_version_and_encoding() {
        assert_eq!(
            gateway_connect_url("wss://gateway.discord.gg"),
            "wss://gateway.discord.gg/?v=10&encoding=json"
        );
        assert_eq!(
            gateway_connect_url("ws://127.0.0.1:9/?v=10&encoding=json"),
            "ws://127.0.0.1:9/?v=10&encoding=json"
        );
    }

    #[tokio::test]
    async fn identifies_heartbeats_and_yields_message_create() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_GW_HANDSHAKE_TOKEN", "handshake-token");

        let server = tokio::spawn(async move {
            let mut socket = accept_ws(&listener).await;
            let hello_at = Instant::now();
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_HELLO, "d": {"heartbeat_interval": INTERVAL_MS}}).to_string(),
                )
                .await
            );

            let identify = next_frame(&mut socket).await.expect("identify");
            let ready = json!({
                "op": OP_DISPATCH,
                "t": "READY",
                "s": 4,
                "d": {
                    "session_id": "sess-1",
                    "resume_gateway_url": format!("ws://{addr}"),
                    "user": {"id": "99", "username": "hermes", "bot": true}
                }
            });
            assert!(send_ws_text(&mut socket, &ready.to_string()).await);

            let first = next_frame(&mut socket).await.expect("heartbeat");
            let first_at = Instant::now();
            assert!(send_ws_text(&mut socket, &json!({"op": OP_HEARTBEAT_ACK}).to_string()).await);

            let second = next_frame(&mut socket).await.expect("second heartbeat");
            let second_at = Instant::now();
            assert!(send_ws_text(&mut socket, &json!({"op": OP_HEARTBEAT_ACK}).to_string()).await);
            let immediate_started = Instant::now();
            assert!(send_ws_text(&mut socket, &json!({"op": OP_HEARTBEAT}).to_string()).await);
            let third = next_frame(&mut socket).await.expect("immediate heartbeat");
            let immediate_at = Instant::now();
            assert!(send_ws_text(&mut socket, &json!({"op": OP_HEARTBEAT_ACK}).to_string()).await);

            let message = json!({
                "op": OP_DISPATCH,
                "t": "MESSAGE_CREATE",
                "s": 5,
                "d": {
                    "id": "50",
                    "channel_id": "555",
                    "guild_id": "7",
                    "author": {"id": "5", "username": "ada", "bot": false},
                    "content": "<@99> hi",
                    "timestamp": "2026-01-01T00:00:00+00:00"
                }
            });
            assert!(send_ws_text(&mut socket, &message.to_string()).await);

            (
                identify,
                first,
                second,
                third,
                hello_at,
                first_at,
                second_at,
                immediate_started,
                immediate_at,
            )
        });

        let url = format!("ws://{addr}/?v=10&encoding=json");
        let mut conn = GatewayConnection::connect(&url, "HERMES_DISCORD_GW_HANDSHAKE_TOKEN", None)
            .await
            .unwrap();

        let ready = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .expect("ready timeout")
            .unwrap();
        match ready {
            GatewayEvent::Ready {
                session_id,
                user_id,
                ..
            } => {
                assert_eq!(session_id, "sess-1");
                assert_eq!(user_id, 99);
            }
            other => panic!("expected READY, got {other:?}"),
        }
        assert_eq!(conn.last_seq(), Some(4));

        let message = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .expect("message timeout")
            .unwrap();
        match message {
            GatewayEvent::MessageCreate(message) => {
                assert_eq!(message.content, "<@99> hi");
                assert_eq!(message.channel_id, 555);
                assert!(!message.author.bot);
            }
            other => panic!("expected MESSAGE_CREATE, got {other:?}"),
        }
        assert_eq!(conn.last_seq(), Some(5));

        let (
            identify,
            first,
            second,
            third,
            hello_at,
            first_at,
            second_at,
            immediate_started,
            immediate_at,
        ) = server.await.unwrap();

        assert_eq!(identify["op"], OP_IDENTIFY);
        assert_eq!(
            identify["d"]["intents"],
            INTENT_GUILD_MESSAGES | INTENT_MESSAGE_CONTENT
        );
        assert_eq!(identify["d"]["token"], "handshake-token");
        assert_eq!(identify["d"]["properties"]["browser"], "hermes");
        assert!(identify["d"]["properties"]["device"].is_string());
        assert!(identify["d"]["properties"]["os"].is_string());

        assert_eq!(first["op"], OP_HEARTBEAT);
        assert_eq!(first["d"], 4);
        assert_eq!(second["op"], OP_HEARTBEAT);
        assert_eq!(third["op"], OP_HEARTBEAT);

        let first_delay = first_at.saturating_duration_since(hello_at);
        let gap = second_at.saturating_duration_since(first_at);
        let immediate = immediate_at.saturating_duration_since(immediate_started);
        assert!(
            first_delay >= Duration::from_millis(INTERVAL_MS - 40),
            "first heartbeat was early: {first_delay:?}"
        );
        assert!(
            first_delay <= Duration::from_millis(INTERVAL_MS + 500),
            "first heartbeat was late: {first_delay:?}"
        );
        assert!(
            gap >= Duration::from_millis(INTERVAL_MS - 40)
                && gap <= Duration::from_millis(INTERVAL_MS + 500),
            "heartbeat gap was {gap:?}"
        );
        assert!(
            immediate <= Duration::from_millis(150),
            "server heartbeat request was not answered promptly: {immediate:?}"
        );

        conn.close().await;
    }

    #[tokio::test]
    async fn resumes_with_session_and_seq_after_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_GW_RESUME_TOKEN", "resume-token");

        let server = tokio::spawn(async move {
            let mut socket = accept_ws(&listener).await;
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_HELLO, "d": {"heartbeat_interval": 5_000}}).to_string(),
                )
                .await
            );
            let identify = next_frame(&mut socket).await.expect("identify");
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({
                        "op": OP_DISPATCH,
                        "t": "READY",
                        "s": 4,
                        "d": {
                            "session_id": "sess-9",
                            "resume_gateway_url": format!("ws://{addr}"),
                            "user": {"id": "99", "username": "hermes", "bot": true}
                        }
                    })
                    .to_string(),
                )
                .await
            );
            assert!(send_ws_text(&mut socket, &json!({"op": OP_RECONNECT}).to_string()).await);

            let mut resumed = accept_ws(&listener).await;
            assert!(
                send_ws_text(
                    &mut resumed,
                    &json!({"op": OP_HELLO, "d": {"heartbeat_interval": 5_000}}).to_string(),
                )
                .await
            );
            let resume = next_frame(&mut resumed).await.expect("resume");
            assert!(
                send_ws_text(
                    &mut resumed,
                    &json!({"op": OP_DISPATCH, "t": "RESUMED", "s": 5, "d": {}}).to_string(),
                )
                .await
            );
            (identify, resume)
        });

        let url = format!("ws://{addr}/?v=10&encoding=json");
        let mut conn = GatewayConnection::connect(&url, "HERMES_DISCORD_GW_RESUME_TOKEN", None)
            .await
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .unwrap()
            .unwrap();
        let GatewayEvent::Ready { session_id, .. } = ready else {
            panic!("expected READY, got {ready:?}");
        };
        let reconnect = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reconnect, GatewayEvent::Reconnect);
        let seq = conn.last_seq();
        assert_eq!(seq, Some(4));
        conn.close().await;

        let mut conn = GatewayConnection::connect(
            &url,
            "HERMES_DISCORD_GW_RESUME_TOKEN",
            Some(Resume { session_id, seq }),
        )
        .await
        .unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed, GatewayEvent::Resumed);
        assert_eq!(conn.last_seq(), Some(5));

        let (identify, resume) = server.await.unwrap();
        assert_eq!(identify["op"], OP_IDENTIFY);
        assert_eq!(resume["op"], OP_RESUME);
        assert_eq!(resume["d"]["token"], "resume-token");
        assert_eq!(resume["d"]["session_id"], "sess-9");
        assert_eq!(resume["d"]["seq"], 4);
        conn.close().await;
    }

    #[tokio::test]
    async fn invalid_session_reports_whether_resume_is_allowed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_GW_INVALID_TOKEN", "invalid-token");

        let server = tokio::spawn(async move {
            let mut socket = accept_ws(&listener).await;
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_HELLO, "d": {"heartbeat_interval": 5_000}}).to_string(),
                )
                .await
            );
            let identify = next_frame(&mut socket).await.expect("identify");
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_INVALID_SESSION, "d": false}).to_string()
                )
                .await
            );

            let mut socket = accept_ws(&listener).await;
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_HELLO, "d": {"heartbeat_interval": 5_000}}).to_string(),
                )
                .await
            );
            let again = next_frame(&mut socket).await.expect("second identify");
            assert!(
                send_ws_text(
                    &mut socket,
                    &json!({"op": OP_INVALID_SESSION, "d": true}).to_string()
                )
                .await
            );
            (identify, again)
        });

        let url = format!("ws://{addr}/?v=10&encoding=json");
        let mut conn = GatewayConnection::connect(&url, "HERMES_DISCORD_GW_INVALID_TOKEN", None)
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, GatewayEvent::InvalidSession { resumable: false });
        conn.close().await;

        let mut conn = GatewayConnection::connect(&url, "HERMES_DISCORD_GW_INVALID_TOKEN", None)
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), conn.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, GatewayEvent::InvalidSession { resumable: true });
        let (first, second) = server.await.unwrap();
        assert_eq!(first["op"], OP_IDENTIFY);
        assert_eq!(second["op"], OP_IDENTIFY);
        assert_eq!(second["d"]["token"], "invalid-token");
        conn.close().await;
    }
}
