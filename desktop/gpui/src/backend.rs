//! In-process backend host for `hermex-gpui`.
//!
//! Mirrors `desktop/tauri/src/lib.rs`: resolve the Hermex profile home, start
//! the Hermex web server (loopback, ephemeral port, bearer auth) and the
//! embedded gateway. Desktop API calls go through `DesktopApi` (no socket);
//! chat streaming goes over loopback HTTP because `/api/chat` is SSE and
//! `DesktopApi` only returns buffered JSON envelopes. The SSE client is a
//! minimal HTTP/1.1 parser over tokio TCP: loopback-only, cleartext, and the
//! server answers `/api/chat` with `Connection: close` + no chunked encoding.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use hermes_agent_rs::error::AppError;
use hermes_agent_rs::gateway::{GatewayConfig, GatewayProviderConfig, GatewayServer, TicketStore};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionStore};
use hermes_agent_rs::provider::{
    CompletionMode, CompletionRequest, CompletionResponse, DeltaSink, Provider, ProviderDelta,
    ProviderError, ProviderMessage, ProviderResponse, ProviderRoute, ProviderToolCallingRequest,
    Usage,
};
use hermes_agent_rs::web_server::{
    configured_provider_route, DesktopApi, ProviderFactory, WebServer, WebServerConfig,
    WebServerRuntime,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// One parsed SSE frame from `/api/chat`.
#[derive(Debug, Clone)]
pub struct ChatFrame {
    pub event: String,
    pub data: Value,
}

impl ChatFrame {
    pub fn closed() -> Self {
        Self {
            event: "_closed".to_owned(),
            data: Value::Null,
        }
    }

    pub fn local_error(message: impl Into<String>) -> Self {
        Self {
            event: "error".to_owned(),
            data: json!({ "message": message.into() }),
        }
    }
}

struct BackendInner {
    web_addr: SocketAddr,
    token: String,
    api: Arc<DesktopApi>,
    profile_name: String,
    profile_home: PathBuf,
    fixture: bool,
    client_rt: tokio::runtime::Runtime,
}

#[derive(Clone)]
pub struct Backend {
    inner: Arc<BackendInner>,
}

impl Backend {
    /// Boot the in-process backend. `fixture` seeds a deterministic isolated
    /// profile and swaps in a scripted streaming provider (for parity shots,
    /// tests, and demos without network).
    pub fn start(fixture: bool) -> Result<Backend, String> {
        let started = std::time::Instant::now();
        let fixture_home = if fixture {
            Some(seed_fixture_home()?)
        } else {
            None
        };
        let home = match &fixture_home {
            Some(home) => ProfileHome::resolve_from(
                None,
                Some(home.clone().into_os_string()),
                std::env::var_os("HOME"),
            )
            .map_err(|error| format!("fixture profile resolve failed: {error}"))?,
            None => resolve_profile_home()?,
        };
        home.ensure()
            .map_err(|error| format!("profile ensure failed: {error}"))?;

        // ---- Hermex web server (REST + SSE) ----
        let profile_for_web = home.clone();
        let (web_tx, web_rx) =
            mpsc::channel::<Result<(SocketAddr, String, Arc<DesktopApi>), String>>();
        std::thread::Builder::new()
            .name("hermex-web".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = web_tx.send(Err(format!("web runtime init failed: {error}")));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let mut config = WebServerConfig::new(profile_for_web);
                    if fixture {
                        let route = ProviderRoute {
                            provider: "openrouter".to_owned(),
                            model: "anthropic/claude-sonnet-4.5".to_owned(),
                            base_url: None,
                        };
                        config.provider = Some(route);
                        config.provider_factory = Some(fixture_factory());
                    }
                    let server = match WebServer::new(config).bind().await {
                        Ok(server) => server,
                        Err(error) => {
                            let _ = web_tx.send(Err(format!("web server bind failed: {error}")));
                            return;
                        }
                    };
                    let addr = server.local_addr();
                    let token = server_token_cookie(&server);
                    let api = Arc::new(server.desktop_api());
                    if web_tx.send(Ok((addr, token, api))).is_err() {
                        return;
                    }
                    let _ = server.run().await;
                });
            })
            .map_err(|error| format!("web thread spawn failed: {error}"))?;
        let (web_addr, token, api) = web_rx
            .recv_timeout(Duration::from_secs(20))
            .map_err(|error| format!("web server start timeout: {error}"))?
            .map_err(|error| format!("web server start failed: {error}"))?;

        // ---- Hermex gateway (WebSocket /api/ws) ----
        // Started on its own thread; failure is non-fatal for the REST/SSE UI.
        let gateway = start_gateway(home.clone());

        let client_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| format!("client runtime init failed: {error}"))?;

        eprintln!(
            "[hermex-gpui] backend ready in {:.1} ms (web http://{web_addr}, gateway {})",
            started.elapsed().as_secs_f64() * 1000.0,
            gateway
                .as_ref()
                .map(|(addr, _)| addr.to_string())
                .unwrap_or_else(|| "offline".to_owned())
        );

        Ok(Backend {
            inner: Arc::new(BackendInner {
                web_addr,
                token,
                api,
                profile_name: home.name.clone(),
                profile_home: home.home.clone(),
                fixture,
                client_rt,
            }),
        })
    }

    pub fn is_fixture(&self) -> bool {
        self.inner.fixture
    }

    pub fn profile_name(&self) -> &str {
        &self.inner.profile_name
    }

    pub fn profile_home(&self) -> &std::path::Path {
        &self.inner.profile_home
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.inner.client_rt
    }

    /// Buffered JSON call through the embedded `DesktopApi`.
    pub async fn request(
        &self,
        method: &str,
        target: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let api = Arc::clone(&self.inner.api);
        let response = api.request(method, target, body.as_ref()).await?;
        match response.get("hermesIpc").and_then(Value::as_str) {
            Some("ok") => Ok(response.get("value").cloned().unwrap_or(Value::Null)),
            Some("not-found") => Err(format!("not found: {method} {target}")),
            Some(_) => Err(response
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_owned()),
            None => Ok(response),
        }
    }

    pub async fn get(&self, target: &str) -> Result<Value, String> {
        self.request("GET", target, None).await
    }

    pub async fn post(&self, target: &str, body: Value) -> Result<Value, String> {
        self.request("POST", target, Some(body)).await
    }

    /// Raw upload to `POST /api/files` (loopback). Returns the server's JSON
    /// metadata (`{ name, size, content_type }`) for the stored file.
    pub async fn upload_file(&self, filename: &str, bytes: Vec<u8>) -> Result<Value, String> {
        let addr = self.inner.web_addr;
        let token = self.inner.token.clone();
        let safe: String = filename
            .chars()
            .map(|c| {
                if c.is_ascii_graphic() && c != '"' && c != '\\' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe = if safe.is_empty() {
            "upload.bin".to_owned()
        } else {
            safe
        };
        let head = format!(
            "POST /api/files HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/octet-stream\r\nx-filename: {safe}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|error| format!("upload connect failed: {error}"))?;
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|error| format!("upload request failed: {error}"))?;
        stream
            .write_all(&bytes)
            .await
            .map_err(|error| format!("upload write failed: {error}"))?;
        let mut raw = Vec::with_capacity(4096);
        tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut raw))
            .await
            .map_err(|_| "upload timed out".to_owned())?
            .map_err(|error| format!("upload read failed: {error}"))?;
        let pos =
            find_header_end(&raw).ok_or_else(|| "upload response missing headers".to_owned())?;
        let head_text = String::from_utf8_lossy(&raw[..pos]);
        let status: u16 = head_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let body_text = String::from_utf8_lossy(&raw[pos..]);
        let parsed: Value = serde_json::from_str(body_text.trim()).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let detail = parsed
                .get("error")
                .or_else(|| parsed.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("upload failed with HTTP {status}"));
            return Err(detail);
        }
        Ok(parsed)
    }

    /// Start an SSE chat turn on a background tokio task. Frames are delivered
    /// on `tx`; a final `_closed` frame is always sent. Dropping the returned
    /// handle aborts the task, which drops the socket and cancels the turn on
    /// the server.
    pub fn spawn_chat(
        &self,
        session_id: Option<String>,
        message: String,
        tx: tokio::sync::mpsc::UnboundedSender<ChatFrame>,
    ) -> tokio::task::JoinHandle<()> {
        let addr = self.inner.web_addr;
        let token = self.inner.token.clone();
        self.inner.client_rt.spawn(async move {
            match stream_chat(addr, &token, session_id, message, |frame| {
                let _ = tx.send(frame);
            })
            .await
            {
                Ok(()) => {
                    let _ = tx.send(ChatFrame::closed());
                }
                Err(error) => {
                    let _ = tx.send(ChatFrame::local_error(error));
                    let _ = tx.send(ChatFrame::closed());
                }
            }
        })
    }
}

/// `WebServer` does not expose its runtime token through `WebServerRuntime`'s
/// public accessor in this crate version? It does (`runtime.token()`); the boot
/// closure captures it before sending the bundle.
fn server_token_cookie(server: &WebServerRuntime) -> String {
    server.token().to_owned()
}

fn resolve_profile_home() -> Result<ProfileHome, String> {
    #[cfg(windows)]
    {
        ProfileHome::resolve(None).map_err(|error| format!("profile resolve failed: {error}"))
    }
    #[cfg(not(windows))]
    {
        let user_home = std::env::var_os("HOME");
        let hermex_home = std::env::var_os("HERMEX_HOME")
            .filter(|value| !value.is_empty())
            .or_else(|| {
                user_home.as_ref().map(|home| {
                    std::path::PathBuf::from(home)
                        .join(".hermex")
                        .into_os_string()
                })
            });
        ProfileHome::resolve_from(None, hermex_home, user_home)
            .map_err(|error| format!("profile resolve failed: {error}"))
    }
}

fn start_gateway(home: ProfileHome) -> Option<(SocketAddr, Arc<TicketStore>)> {
    let gw_dir = home.home.join("desktop-gateway");
    if std::fs::create_dir_all(&gw_dir).is_err() {
        return None;
    }
    let gateway_provider = configured_provider_route(&home).and_then(|route| {
        let base_url = route.base_url?;
        if base_url.trim().is_empty() || route.model.trim().is_empty() {
            return None;
        }
        let api_key =
            hermes_agent_rs::web_server::configured_provider_api_key(&home, &route.provider);
        Some(
            GatewayProviderConfig::new(base_url, route.model)
                .with_api_key(api_key)
                .with_timeouts(Duration::from_secs(30), Duration::from_secs(300)),
        )
    });
    let bind_addr = "127.0.0.1:0".parse().ok()?;
    let config = GatewayConfig {
        bind_addr,
        instance_id: "hermex-desktop".to_owned(),
        profile_id: home.name.clone(),
        profile_home: home.home.clone(),
        control_socket_path: gw_dir.join("control.sock"),
        control_pointer_path: gw_dir.join("control.path"),
        readiness_path: gw_dir.join("readiness.json"),
        provider: gateway_provider,
    };
    let (tx, rx) = mpsc::channel::<Result<(SocketAddr, Arc<TicketStore>), String>>();
    std::thread::Builder::new()
        .name("hermex-gateway".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = tx.send(Err(format!("gateway runtime init failed: {error}")));
                    return;
                }
            };
            runtime.block_on(async move {
                let server = match GatewayServer::new(config).bind().await {
                    Ok(server) => server,
                    Err(error) => {
                        let _ = tx.send(Err(format!("gateway bind failed: {error}")));
                        return;
                    }
                };
                let addr = match server.local_addr() {
                    Ok(addr) => addr,
                    Err(error) => {
                        let _ = tx.send(Err(format!("gateway addr failed: {error}")));
                        return;
                    }
                };
                let tickets = server.ticket_store();
                if tx.send(Ok((addr, tickets))).is_err() {
                    return;
                }
                let _ = server.run().await;
            });
        })
        .ok()?;
    // Gateway readiness is nice-to-have; never let it hold up first paint.
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(ok)) => Some(ok),
        Ok(Err(error)) => {
            eprintln!("[hermex-gpui] gateway unavailable: {error}");
            None
        }
        Err(_) => {
            eprintln!("[hermex-gpui] gateway start timed out");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP/SSE client
// ---------------------------------------------------------------------------

async fn stream_chat(
    addr: SocketAddr,
    token: &str,
    session_id: Option<String>,
    message: String,
    mut emit: impl FnMut(ChatFrame),
) -> Result<(), String> {
    let body = json!({
        "session_id": session_id,
        "message": message,
    })
    .to_string();
    let request = format!(
        "POST /api/chat HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|error| format!("chat connect failed: {error}"))?;
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("chat request failed: {error}"))?;

    let mut raw = Vec::with_capacity(8192);
    let mut buf = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut status: u16 = 0;
    let mut pending = String::new();
    loop {
        let read = stream
            .read(&mut buf)
            .await
            .map_err(|error| format!("chat read failed: {error}"))?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..read]);
        if header_end.is_none() {
            if let Some(pos) = find_header_end(&raw) {
                let head = String::from_utf8_lossy(&raw[..pos]);
                let mut lines = head.lines();
                let status_line = lines.next().unwrap_or_default();
                status = status_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                let content_type = lines
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim().eq_ignore_ascii_case("content-type") {
                            Some(value.trim().to_ascii_lowercase())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();
                // Drain bytes received after the header immediately.
                let rest = raw[pos..].to_vec();
                raw.clear();
                pending.push_str(&String::from_utf8_lossy(&rest));
                header_end = Some(pos);
                if status != 200 {
                    // Non-SSE error body; keep reading, drain below.
                    if content_type.contains("application/json") {
                        // Wait for EOF before decoding the JSON error.
                    }
                }
                drain_sse(&mut pending, &mut emit);
                continue;
            }
            if raw.len() > 64 * 1024 {
                return Err("chat response header too large".to_owned());
            }
            continue;
        }
        pending.push_str(&String::from_utf8_lossy(&buf[..read]));
        drain_sse(&mut pending, &mut emit);
    }

    if status != 200 {
        let body_text = if let Some(pos) = find_header_end(&raw) {
            String::from_utf8_lossy(&raw[pos..]).trim().to_owned()
        } else {
            pending.trim().to_owned()
        };
        let detail = serde_json::from_str::<Value>(&body_text)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .or_else(|| value.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                if body_text.is_empty() {
                    format!("chat failed with HTTP {status}")
                } else {
                    body_text
                }
            });
        return Err(detail);
    }
    // Flush a trailing frame without terminating blank line.
    drain_sse(&mut pending, &mut emit);
    let tail = pending.trim();
    if !tail.is_empty() {
        emit(parse_sse_block(tail));
    }
    Ok(())
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|window| window == b"\r\n\r\n")
}

fn drain_sse(pending: &mut String, emit: &mut impl FnMut(ChatFrame)) {
    loop {
        let normalized = pending.replace("\r\n", "\n");
        *pending = normalized;
        let Some(boundary) = pending.find("\n\n") else {
            break;
        };
        let block: String = pending.drain(..boundary + 2).collect();
        let block = block.trim_end_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        emit(parse_sse_block(block));
    }
}

fn parse_sse_block(block: &str) -> ChatFrame {
    let mut event = "message".to_owned();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    let raw = data_lines.join("\n");
    let data = serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "text": raw }));
    ChatFrame { event, data }
}

// ---------------------------------------------------------------------------
// Fixture mode: deterministic profile + scripted streaming provider
// ---------------------------------------------------------------------------

fn seed_fixture_home() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("hermex-gpui-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|error| format!("fixture dir failed: {error}"))?;
    let _ = std::fs::remove_dir_all(&dir);
    let home = ProfileHome::resolve_from(
        None,
        Some(dir.clone().into_os_string()),
        std::env::var_os("HOME"),
    )
    .map_err(|error| format!("fixture home failed: {error}"))?;
    home.ensure()
        .map_err(|error| format!("fixture home ensure failed: {error}"))?;

    // Deterministic model catalog surface: fake keys live only in this
    // temporary profile's .env, never in the user's profile or process env.
    std::fs::write(
        home.home.join(".env"),
        "OPENROUTER_API_KEY=sk-or-fixture-ui\nANTHROPIC_API_KEY=sk-ant-fixture-ui\nOPENAI_API_KEY=sk-fixture-ui\n",
    )
    .map_err(|error| format!("fixture env failed: {error}"))?;

    // Theme + model defaults for the seeded profile.
    std::fs::write(
        home.home.join("config.yaml"),
        "model:\n  provider: openrouter\n  default: anthropic/claude-sonnet-4.5\n",
    )
    .map_err(|error| format!("fixture config failed: {error}"))?;

    let store =
        SessionStore::open(&home).map_err(|error| format!("fixture store failed: {error}"))?;
    let now = std::env::var("HERMEX_GPUI_FIXED_NOW")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(1_700_000_000)
        });
    seed_sessions(&store, now).map_err(|error| format!("fixture seed failed: {error}"))?;
    Ok(dir)
}

fn seed_sessions(store: &SessionStore, now: i64) -> Result<(), AppError> {
    // Session 1: rich markdown + tool cards (the primary parity screen).
    let s1 = store.create_session_at(
        "default",
        "anthropic/claude-sonnet-4.5",
        Some("Hermex desktop UI port"),
        now - 2 * 3600,
    )?;
    store.append_messages_with_usage(
        &s1,
        &[
            MessageInput::new(
                "user",
                "How do I list sessions and stream a chat reply from the Hermex web server?",
                now - 2 * 3600 + 4,
            ),
            MessageInput::new(
                "assistant",
                "The desktop talks to the in-process web server over loopback.\n\n### 1. List sessions\n\n`GET /api/sessions?order=recent&limit=50` returns the sidebar rows.\n\n```rust\nlet list = api.request(\"GET\", \"/api/sessions?limit=50\", None).await?;\nlet rows = list[\"value\"][\"sessions\"].as_array().unwrap();\n```\n\n### 2. Stream a reply\n\n`POST /api/chat` accepts `{ \"session_id\", \"message\" }` and answers with `text/event-stream` frames:\n\n- `delta` — assistant text chunks\n- `reasoning` — thinking tokens\n- `tool_start` / `tool_result` — tool cards\n- `done` — final content and usage\n\n> The web server binds an ephemeral loopback port and mints a 256-bit token on boot.",
                now - 2 * 3600 + 20,
            ),
            MessageInput::new("user", "Check the docs folder and tell me what is there.", now - 2 * 3600 + 90),
            MessageInput::assistant_tool_calls(
                "",
                json!([{
                    "id": "call_fixture_1",
                    "type": "function",
                    "function": {
                        "name": "list_directory",
                        "arguments": "{\"path\":\"docs\"}"
                    }
                }]),
                now - 2 * 3600 + 94,
            ),
            MessageInput::tool_result(
                "call_fixture_1",
                "list_directory",
                "DESKTOP-IPC-INVENTORY.md\nHARNESS.md\nFULL-PORT-GAPS.md",
                now - 2 * 3600 + 96,
            ),
            MessageInput::new(
                "assistant",
                "The `docs/` folder contains three files:\n\n- `DESKTOP-IPC-INVENTORY.md` — desktop bridge channels and HTTP routes\n- `HARNESS.md` — conformance and parity harness notes\n- `FULL-PORT-GAPS.md` — remaining parity gaps\n\nAll three are indexed by the repository search endpoint.",
                now - 2 * 3600 + 120,
            ),
        ],
        None,
    )?;

    // Session 2.
    let s2 = store.create_session_at(
        "default",
        "anthropic/claude-sonnet-4.5",
        Some("Release checklist"),
        now - 5 * 3600,
    )?;
    store.append_messages(
        &s2,
        &[
            MessageInput::new("user", "Draft a release checklist for v1.1.0.", now - 5 * 3600 + 5),
            MessageInput::new(
                "assistant",
                "1. Run the conformance gate\n2. Verify the desktop smoke test on Linux, macOS and Windows\n3. Publish the release notes and tag `v1.1.0`",
                now - 5 * 3600 + 40,
            ),
        ],
    )?;

    // Session 3.
    let s3 = store.create_session_at(
        "default",
        "anthropic/claude-sonnet-4.5",
        Some("Theme tokens"),
        now - 26 * 3600,
    )?;
    store.append_message_at(
        &s3,
        "user",
        "Where are the theme tokens defined?",
        now - 26 * 3600 + 10,
    )?;
    store.append_message_at(
        &s3,
        "assistant",
        "Theme presets live in `apps/shared/src/theme-presets.ts`, and the desktop tokens are in `apps/desktop/src/app/redesign/tokens/`.",
        now - 26 * 3600 + 25,
    )?;

    // Session 4.
    let s4 = store.create_session_at(
        "default",
        "anthropic/claude-sonnet-4.5",
        Some("Gateway WebSocket ticket"),
        now - 4 * 24 * 3600,
    )?;
    store.append_message_at(
        &s4,
        "user",
        "How does the desktop authenticate /api/ws?",
        now - 4 * 24 * 3600 + 10,
    )?;
    store.append_message_at(
        &s4,
        "assistant",
        "It mints a single-use `TicketPurpose::Interactive` ticket from the embedded gateway and appends it to the dial URL.",
        now - 4 * 24 * 3600 + 40,
    )?;

    Ok(())
}

struct FixtureProvider;

impl Provider for FixtureProvider {
    fn complete(&self, _request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        Ok(CompletionResponse {
            content: FIXTURE_REPLY.to_owned(),
        })
    }

    fn execute_tool_calling_with_sink(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        Ok(self.stream_fixture(sink))
    }

    fn execute_conversation_with_sink(
        &self,
        _request: &hermes_agent_rs::provider::ProviderConversationRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        Ok(self.stream_fixture(sink))
    }
}

impl FixtureProvider {
    fn stream_fixture(&self, sink: &mut dyn DeltaSink) -> ProviderResponse {
        sink.on_delta(ProviderDelta::Reasoning(
            "Fixture provider: composing a deterministic streamed reply.".to_owned(),
        ));
        let chunks = [
            "This reply is streaming from the ",
            "**Hermex fixture provider** over loopback SSE.\n\n",
            "```json\n",
            "{ \"session_id\": \"fixture\", \"message\": \"hello\" }\n",
            "```\n\n",
            "Each chunk arrives as a `delta` event before the final `done` frame.",
        ];
        let delay_ms = std::env::var("HERMEX_GPUI_FIXTURE_STREAM_DELAY_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        for chunk in chunks {
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            sink.on_delta(ProviderDelta::Text(chunk.to_owned()));
        }
        ProviderResponse {
            content: FIXTURE_REPLY.to_owned(),
            mode: CompletionMode::Streaming,
            finish_reason: Some("stop".to_owned()),
            tool_calls: Vec::new(),
            usage: Usage {
                prompt_tokens: Some(128),
                completion_tokens: Some(42),
                cached_tokens: Some(0),
                cache_creation_tokens: None,
                reasoning_tokens: Some(9),
                cost_usd: Some(0.0012),
            },
        }
    }
}

const FIXTURE_REPLY: &str = "This reply is streaming from the **Hermex fixture provider** over loopback SSE.\n\n```json\n{ \"session_id\": \"fixture\", \"message\": \"hello\" }\n```\n\nEach chunk arrives as a `delta` event before the final `done` frame.";

fn fixture_factory() -> ProviderFactory {
    let _ = ProviderMessage::user("");
    Arc::new(|_route| {
        let provider: Box<dyn Provider> = Box::new(FixtureProvider);
        Ok(provider)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_extracts_event_and_json_data() {
        let frame = parse_sse_block("id: 3\nevent: delta\ndata: {\"text\":\"hi\"}");
        assert_eq!(frame.event, "delta");
        assert_eq!(frame.data["text"], "hi");
    }

    #[test]
    fn drain_sse_handles_split_frames() {
        let mut pending = String::new();
        let mut frames = Vec::new();
        drain_sse(&mut pending, &mut |frame| frames.push(frame));
        assert!(frames.is_empty());
        pending.push_str("event: delta\ndata: {\"text\":\"a\"}\n\nevent: done\ndata: {}");
        drain_sse(&mut pending, &mut |frame| frames.push(frame));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "delta");
        pending.push_str("\n\n");
        drain_sse(&mut pending, &mut |frame| frames.push(frame));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].event, "done");
    }
}
