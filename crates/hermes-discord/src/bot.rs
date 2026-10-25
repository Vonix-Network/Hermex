//! Discord transport loop: gateway dispatch in, REST replies out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::events::MessageCreate;
use crate::gateway::{gateway_connect_url, GatewayConnection, GatewayEvent, Resume};
use crate::rest::RestClient;
use crate::{chunk_reply, DiscordConfig, DiscordError};
use hermes_agent::TurnRunner;
use hermes_transport::provider_wire::ProviderMessage;

/// Fires [`ShutdownSignal`].
pub struct ShutdownTrigger {
    tx: watch::Sender<bool>,
}

impl ShutdownTrigger {
    /// Ask [`Bot::run`] to finish and drop the gateway tasks.
    pub fn trigger(&self) {
        let _ = self.tx.send(true);
    }
}

/// Cancellation handle consumed by [`Bot::run`].
pub struct ShutdownSignal {
    rx: watch::Receiver<bool>,
}

impl ShutdownSignal {
    /// Pair a signal with the trigger that fires it.
    pub fn new() -> (Self, ShutdownTrigger) {
        let (tx, rx) = watch::channel(false);
        (Self { rx }, ShutdownTrigger { tx })
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        loop {
            if self.rx.changed().await.is_err() || *self.rx.borrow() {
                return;
            }
        }
    }
}

/// Gateway session that turns channel messages into agent turns.
#[derive(Debug)]
pub struct Bot {
    config: DiscordConfig,
    runner: Arc<TurnRunner>,
}

impl Bot {
    pub fn new(config: DiscordConfig, runner: Arc<TurnRunner>) -> Result<Self, DiscordError> {
        if config.token_env.trim().is_empty() {
            return Err(DiscordError::Configuration(
                "token_env must name an environment variable".into(),
            ));
        }
        Ok(Self { config, runner })
    }

    /// Connect to Discord and dispatch until `shutdown` fires.
    pub async fn run(self, shutdown: ShutdownSignal) -> Result<(), DiscordError> {
        self.run_with_api_base("https://discord.com", shutdown)
            .await
    }

    async fn run_with_api_base(
        self,
        api_base: &str,
        mut shutdown: ShutdownSignal,
    ) -> Result<(), DiscordError> {
        if api_base.trim().is_empty() {
            return Err(DiscordError::Configuration("api base url is empty".into()));
        }
        let rest = RestClient::with_base(api_base, self.config.token_env.clone())?;
        let me = rest.current_user().await?;
        let gateway_url = rest.gateway_url().await?;
        let identify_ws_url = gateway_connect_url(&gateway_url);
        ensure_websocket(&identify_ws_url)?;
        let mut resume_ws_url = identify_ws_url.clone();
        let mut session: Option<Session> = None;
        let mut transcripts: HashMap<u64, Vec<ProviderMessage>> = HashMap::new();
        let mut failures = 0u32;

        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let resume = session.as_ref().map(|session| Resume {
                session_id: session.id.clone(),
                seq: session.seq,
            });
            let url = if resume.is_some() {
                resume_ws_url.as_str()
            } else {
                identify_ws_url.as_str()
            };
            let mut conn =
                match GatewayConnection::connect(url, &self.config.token_env, resume).await {
                    Ok(conn) => {
                        failures = 0;
                        conn
                    }
                    Err(error) => {
                        if fatal(&error) {
                            return Err(error);
                        }
                        tracing::warn!(error = %error, "discord gateway connect failed");
                        failures = failures.saturating_add(1);
                        if backoff(&mut shutdown, failures).await.is_err() {
                            return Ok(());
                        }
                        continue;
                    }
                };

            let control = self
                .drive(&mut Dispatch {
                    conn: &mut conn,
                    rest: &rest,
                    shutdown: &mut shutdown,
                    transcripts: &mut transcripts,
                    session: &mut session,
                    resume_ws_url: &mut resume_ws_url,
                    bot_id: me.id,
                })
                .await;

            if let Some(session) = session.as_mut() {
                if let Some(seq) = conn.last_seq() {
                    session.seq = Some(seq);
                }
            }
            conn.close().await;

            match control {
                Ok(LoopControl::Stop) => return Ok(()),
                Ok(LoopControl::Reconnect { resumable }) => {
                    if !resumable {
                        session = None;
                    }
                }
                Err(error) => {
                    if fatal(&error) {
                        return Err(error);
                    }
                    tracing::warn!(error = %error, "discord gateway interrupted");
                    failures = failures.saturating_add(1);
                    if backoff(&mut shutdown, failures).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn drive(&self, ctx: &mut Dispatch<'_>) -> Result<LoopControl, DiscordError> {
        loop {
            let event = tokio::select! {
                biased;
                _ = ctx.shutdown.cancelled() => return Ok(LoopControl::Stop),
                event = ctx.conn.next_event() => event,
            };
            match event? {
                GatewayEvent::Ready {
                    session_id,
                    resume_gateway_url,
                    user_id,
                } => {
                    if user_id != ctx.bot_id {
                        tracing::warn!(
                            gateway_user_id = user_id,
                            bot_user_id = ctx.bot_id,
                            "gateway ready user does not match REST identity"
                        );
                    }
                    if let Some(url) = resume_gateway_url.as_deref() {
                        let next = gateway_connect_url(url);
                        if ensure_websocket(&next).is_ok() {
                            *ctx.resume_ws_url = next;
                        }
                    }
                    *ctx.session = Some(Session {
                        id: session_id,
                        seq: ctx.conn.last_seq(),
                    });
                }
                GatewayEvent::Resumed => {}
                GatewayEvent::MessageCreate(message) => {
                    if let Some(control) = self
                        .on_message(message, ctx.rest, ctx.shutdown, ctx.transcripts, ctx.bot_id)
                        .await?
                    {
                        return Ok(control);
                    }
                }
                GatewayEvent::Reconnect => {
                    return Ok(LoopControl::Reconnect { resumable: true });
                }
                GatewayEvent::InvalidSession { resumable } => {
                    return Ok(LoopControl::Reconnect { resumable });
                }
            }
        }
    }

    async fn on_message(
        &self,
        message: MessageCreate,
        rest: &RestClient,
        shutdown: &mut ShutdownSignal,
        transcripts: &mut HashMap<u64, Vec<ProviderMessage>>,
        bot_id: u64,
    ) -> Result<Option<LoopControl>, DiscordError> {
        let channel_id = message.channel_id;
        let Some(prompt) = inbound_prompt(&self.config, bot_id, &message) else {
            return Ok(None);
        };
        let transcript = transcripts.entry(channel_id).or_default();
        let outcome = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(Some(LoopControl::Stop)),
            result = self.runner.run_turn(transcript, prompt) => result,
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(error = %error, channel_id, "discord turn failed");
                return Ok(None);
            }
        };
        for chunk in chunk_reply(&outcome.final_text, self.config.max_reply_chars) {
            if chunk.is_empty() {
                continue;
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(Some(LoopControl::Stop)),
                result = rest.create_message(channel_id, &chunk) => {
                    if let Err(error) = result {
                        if fatal(&error) {
                            return Err(error);
                        }
                        tracing::warn!(error = %error, channel_id, "discord reply failed");
                    }
                }
            }
        }
        Ok(None)
    }
}

struct Session {
    id: String,
    seq: Option<u64>,
}

struct Dispatch<'a> {
    conn: &'a mut GatewayConnection,
    rest: &'a RestClient,
    shutdown: &'a mut ShutdownSignal,
    transcripts: &'a mut HashMap<u64, Vec<ProviderMessage>>,
    session: &'a mut Option<Session>,
    resume_ws_url: &'a mut String,
    bot_id: u64,
}

enum LoopControl {
    Stop,
    Reconnect { resumable: bool },
}

fn ensure_websocket(url: &str) -> Result<(), DiscordError> {
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Ok(())
    } else {
        Err(DiscordError::Gateway(
            "gateway url must use ws or wss".into(),
        ))
    }
}

fn fatal(error: &DiscordError) -> bool {
    matches!(
        error,
        DiscordError::MissingToken(_)
            | DiscordError::EmptyToken(_)
            | DiscordError::Configuration(_)
    )
}

async fn backoff(shutdown: &mut ShutdownSignal, attempt: u32) -> Result<(), ()> {
    let multiplier = u64::from(attempt.clamp(1, 10));
    let delay = Duration::from_millis(200 * multiplier);
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(()),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

/// Prompt to hand to the agent, or `None` when the message must be ignored.
fn inbound_prompt(config: &DiscordConfig, bot_id: u64, message: &MessageCreate) -> Option<String> {
    if message.author.bot || message.author.id == bot_id {
        return None;
    }
    if let Some(guild_id) = config.guild_id {
        if message.guild_id != Some(guild_id) {
            return None;
        }
    }
    if !config.channel_allowed(message.channel_id) {
        return None;
    }
    let prompt = strip_leading_mention(&message.content, bot_id);
    if prompt.trim().is_empty() {
        return None;
    }
    Some(prompt)
}

/// Remove a leading `<@bot_id>` or `<@!bot_id>` mention. Other text is kept.
fn strip_leading_mention(content: &str, bot_id: u64) -> String {
    let trimmed = content.trim_start();
    let plain = format!("<@{bot_id}>");
    let nick = format!("<@!{bot_id}>");
    if let Some(rest) = trimmed.strip_prefix(&plain) {
        return rest.trim_start().to_string();
    }
    if let Some(rest) = trimmed.strip_prefix(&nick) {
        return rest.trim_start().to_string();
    }
    content.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::MessageAuthor;
    use crate::test_util::{
        http_header, read_http_request, recv_ws_text, send_ws_text, set_token, write_http_response,
    };
    use futures_util::{Sink, Stream};
    use hermes_agent::AgentConfig;
    use hermes_provider::{ChatProvider, ProviderCallError};
    use hermes_tools::{ToolContext, ToolRegistry};
    use hermes_transport::provider_wire::{
        ApiMode, JsonValue, MessageRole, ProviderMessage, ProviderRequest, ProviderResponse,
    };
    use serde_json::{json, Value};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::{Error as WsError, Message};

    fn sample(
        content: &str,
        channel_id: u64,
        guild_id: Option<u64>,
        bot: bool,
        author_id: u64,
    ) -> MessageCreate {
        MessageCreate {
            id: 1,
            channel_id,
            guild_id,
            author: MessageAuthor {
                id: author_id,
                username: "ada".into(),
                bot,
            },
            content: content.into(),
            timestamp: "t".into(),
        }
    }

    fn config() -> DiscordConfig {
        DiscordConfig {
            token_env: "HERMES_DISCORD_BOT_TEST".into(),
            guild_id: Some(7),
            allowed_channel_ids: vec![555],
            max_reply_chars: 1900,
        }
    }

    #[test]
    fn filters_bots_channels_guilds_and_strips_the_mention() {
        let config = config();
        let prompt = inbound_prompt(&config, 99, &sample("<@99> ping", 555, Some(7), false, 5));
        assert_eq!(prompt.as_deref(), Some("ping"));
        let nick = inbound_prompt(&config, 99, &sample("<@!99> nick", 555, Some(7), false, 5));
        assert_eq!(nick.as_deref(), Some("nick"));
        assert!(inbound_prompt(&config, 99, &sample("hi", 555, Some(7), true, 5)).is_none());
        assert!(inbound_prompt(&config, 99, &sample("hi", 555, Some(7), false, 99)).is_none());
        assert!(inbound_prompt(&config, 99, &sample("hi", 999, Some(7), false, 5)).is_none());
        assert!(inbound_prompt(&config, 99, &sample("hi", 555, Some(8), false, 5)).is_none());
        assert!(inbound_prompt(&config, 99, &sample("<@99>", 555, Some(7), false, 5)).is_none());
        assert_eq!(
            inbound_prompt(&config, 99, &sample("plain", 555, Some(7), false, 5)).as_deref(),
            Some("plain")
        );
    }

    #[test]
    fn new_rejects_an_empty_token_variable_name() {
        let error = Bot::new(
            DiscordConfig {
                token_env: "  ".into(),
                ..config()
            },
            Arc::new(runner(Arc::new(ScriptedProvider::reply("x")))),
        )
        .unwrap_err();
        assert!(matches!(error, DiscordError::Configuration(_)));
    }

    struct ScriptedProvider {
        reply: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedProvider {
        fn reply(text: &str) -> Self {
            Self {
                reply: text.to_string(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    fn user_texts(request: &ProviderRequest) -> Vec<String> {
        request
            .messages
            .iter()
            .filter_map(|message| {
                if message.role != MessageRole::User {
                    return None;
                }
                match &message.content {
                    JsonValue::String(text) => Some(text.clone()),
                    _ => None,
                }
            })
            .collect()
    }

    impl ChatProvider for ScriptedProvider {
        fn route_name(&self) -> String {
            "scripted".to_string()
        }

        fn complete<'life0, 'async_trait>(
            &'life0 self,
            request: ProviderRequest,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProviderResponse, ProviderCallError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let texts = user_texts(&request);
            self.seen
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .extend(texts);
            let reply = self.reply.clone();
            Box::pin(async move {
                Ok(ProviderResponse::success(
                    ApiMode::ChatCompletions,
                    "scripted",
                    vec![ProviderMessage::assistant(reply)],
                ))
            })
        }
    }

    fn runner(provider: Arc<ScriptedProvider>) -> TurnRunner {
        TurnRunner::new(
            provider,
            Arc::new(ToolRegistry::new()),
            ToolContext::default(),
            AgentConfig {
                system_prompt: "You are Hermes.".into(),
                max_iterations: 2,
                max_tool_calls: 1,
                max_turn_duration: Duration::from_secs(5),
                model: "scripted".into(),
                api_mode: ApiMode::ChatCompletions,
            },
        )
    }

    fn message_frame(
        id: &str,
        channel: &str,
        guild: Option<&str>,
        author_id: &str,
        bot: bool,
        content: &str,
        seq: u64,
    ) -> String {
        let mut data = json!({
            "id": id,
            "channel_id": channel,
            "author": {"id": author_id, "username": "ada", "bot": bot},
            "content": content,
            "timestamp": "2026-01-01T00:00:00+00:00"
        });
        if let Some(guild) = guild {
            data["guild_id"] = json!(guild);
        }
        json!({"op": 0, "t": "MESSAGE_CREATE", "s": seq, "d": data}).to_string()
    }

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
        match tokio::time::timeout(Duration::from_secs(3), recv_ws_text(socket)).await {
            Ok(Some(text)) => serde_json::from_str(&text).map_err(|error| error.to_string()),
            Ok(None) => Err("socket closed".into()),
            Err(_) => Err("timed out waiting for a gateway frame".into()),
        }
    }

    #[tokio::test]
    async fn answers_a_channel_message_resumes_and_stops() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_BOT_LOOP_TOKEN", "loop-token");

        let (posted_tx, mut posted_rx) = mpsc::channel::<(String, String)>(4);
        let beats = Arc::new(AtomicUsize::new(0));
        let beats_task = Arc::clone(&beats);
        let (hb_tx, mut hb_rx) = mpsc::channel::<()>(1);
        let (closed_tx, mut closed_rx) = mpsc::channel::<()>(1);

        let http = tokio::spawn(async move {
            loop {
                let (mut socket, _) = match http_listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => break,
                };
                let Some(request) = read_http_request(&mut socket).await else {
                    continue;
                };
                let target = request.target();
                if target.contains("/users/@me") || target.contains("/users/%40me") {
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        r#"{"id":"99","username":"hermes","bot":true}"#,
                    )
                    .await;
                } else if target.contains("/gateway/bot") {
                    let body = json!({"url": format!("ws://{ws_addr}"), "shards": 1}).to_string();
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        &body,
                    )
                    .await;
                } else if target.contains("/messages") {
                    let auth = http_header(&request.head, "authorization")
                        .unwrap_or("")
                        .to_string();
                    let _ = posted_tx.send((auth, request.body)).await;
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        r#"{"id":"1"}"#,
                    )
                    .await;
                } else {
                    write_http_response(&mut socket, 404, &[], "nope").await;
                }
            }
        });

        let ws = tokio::spawn(async move {
            let mut first = accept_ws(&ws_listener).await;
            assert!(
                send_ws_text(
                    &mut first,
                    &json!({"op": 10, "d": {"heartbeat_interval": 5_000}}).to_string(),
                )
                .await
            );
            let identify = next_frame(&mut first).await.expect("identify");
            assert_eq!(identify["op"], 2);
            assert_eq!(identify["d"]["intents"], (1 << 9) | (1 << 15));
            assert_eq!(identify["d"]["token"], "loop-token");
            assert!(
                send_ws_text(
                    &mut first,
                    &json!({
                        "op": 0,
                        "t": "READY",
                        "s": 4,
                        "d": {
                            "session_id": "sess-9",
                            "resume_gateway_url": format!("ws://{ws_addr}"),
                            "user": {"id": "99", "username": "hermes", "bot": true}
                        }
                    })
                    .to_string(),
                )
                .await
            );
            assert!(send_ws_text(&mut first, &json!({"op": 7}).to_string()).await);

            let mut second = accept_ws(&ws_listener).await;
            assert!(
                send_ws_text(
                    &mut second,
                    &json!({"op": 10, "d": {"heartbeat_interval": 200}}).to_string(),
                )
                .await
            );
            let resume = next_frame(&mut second).await.expect("resume");
            assert_eq!(resume["op"], 6);
            assert_eq!(resume["d"]["session_id"], "sess-9");
            assert_eq!(resume["d"]["seq"], 4);
            assert_eq!(resume["d"]["token"], "loop-token");
            assert!(
                send_ws_text(
                    &mut second,
                    &json!({"op": 0, "t": "RESUMED", "s": 5, "d": {}}).to_string(),
                )
                .await
            );
            assert!(
                send_ws_text(
                    &mut second,
                    &message_frame("1", "555", Some("7"), "99", true, "ignore me", 6),
                )
                .await
            );
            assert!(
                send_ws_text(
                    &mut second,
                    &message_frame("2", "999", Some("7"), "5", false, "wrong channel", 7),
                )
                .await
            );
            assert!(
                send_ws_text(
                    &mut second,
                    &message_frame("3", "555", Some("8"), "5", false, "wrong guild", 8),
                )
                .await
            );
            assert!(
                send_ws_text(
                    &mut second,
                    &message_frame("4", "555", Some("7"), "5", false, "<@99>", 9),
                )
                .await
            );
            assert!(
                send_ws_text(
                    &mut second,
                    &message_frame("5", "555", Some("7"), "5", false, "<@99> ping", 10),
                )
                .await
            );

            let mut saw_beat = false;
            while let Ok(Some(text)) =
                tokio::time::timeout(Duration::from_secs(2), recv_ws_text(&mut second)).await
            {
                let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if payload["op"] == 1 {
                    beats_task.fetch_add(1, Ordering::SeqCst);
                    if !saw_beat {
                        saw_beat = true;
                        let _ = hb_tx.send(()).await;
                    }
                    let _ = send_ws_text(&mut second, &json!({"op": 11}).to_string()).await;
                }
            }
            let _ = closed_tx.send(()).await;
            (identify, resume)
        });

        let provider = Arc::new(ScriptedProvider::reply("pong"));
        let seen = Arc::clone(&provider.seen);
        let bot = Bot::new(config_for_loop(), Arc::new(runner(Arc::clone(&provider)))).unwrap();
        let (shutdown, trigger) = ShutdownSignal::new();
        let api = format!("http://{http_addr}");
        let running = tokio::spawn(async move { bot.run_with_api_base(&api, shutdown).await });

        let (auth, body) = tokio::time::timeout(Duration::from_secs(5), posted_rx.recv())
            .await
            .expect("reply timeout")
            .expect("reply closed");
        assert_eq!(auth, "Bot loop-token");
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["content"], "pong");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            posted_rx.try_recv().is_err(),
            "ignored messages must not produce a reply"
        );
        let prompts = seen.lock().unwrap().clone();
        assert_eq!(prompts, vec!["ping".to_string()]);

        tokio::time::timeout(Duration::from_secs(2), hb_rx.recv())
            .await
            .expect("heartbeat timeout");
        assert!(beats.load(Ordering::SeqCst) >= 1);

        trigger.trigger();
        let result = tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .expect("shutdown timeout")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let beats_after_stop = beats.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            beats.load(Ordering::SeqCst),
            beats_after_stop,
            "heartbeat task kept running after shutdown"
        );
        tokio::time::timeout(Duration::from_secs(2), closed_rx.recv())
            .await
            .expect("socket stayed open");

        let (identify, resume) = ws.await.unwrap();
        assert_eq!(identify["op"], 2);
        assert_eq!(resume["op"], 6);
        http.abort();
    }

    fn config_for_loop() -> DiscordConfig {
        DiscordConfig {
            token_env: "HERMES_DISCORD_BOT_LOOP_TOKEN".into(),
            guild_id: Some(7),
            allowed_channel_ids: vec![555],
            max_reply_chars: 1900,
        }
    }

    #[test]
    fn shutdown_trigger_is_observable() {
        let (mut signal, trigger) = ShutdownSignal::new();
        assert!(!signal.is_cancelled());
        trigger.trigger();
        assert!(signal.is_cancelled());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Instant::now();
            signal.cancelled().await;
            assert!(started.elapsed() < Duration::from_millis(200));
        });
    }
}
