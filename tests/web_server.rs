//! Browser-surface acceptance for L12-01/L12-02.
//!
//! Every server binds `127.0.0.1:0`; clients are raw tokio sockets so the tests pin the HTTP
//! bytes, not a helper library's idea of them. Chat uses an injected provider factory: no
//! network and no process-global environment is touched.

use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::{HomeLayout, ProfileHome};
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::{
    CompletionMode, CompletionRequest, CompletionResponse, Provider, ProviderError,
    ProviderResponse, ProviderRoute, ProviderToolCallingRequest, Usage,
};
use hermes_agent_rs::web_server::{
    ProviderFactory, ShutdownToken, WebServer, WebServerConfig, WEB_SESSION_COOKIE,
};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

const READ_TIMEOUT: Duration = Duration::from_secs(10);

struct Harness {
    addr: SocketAddr,
    token: String,
    root: PathBuf,
    shutdown: ShutdownToken,
    join: tokio::task::JoinHandle<Result<(), AppError>>,
}

impl Harness {
    async fn start(config: WebServerConfig) -> Self {
        let root = config.profile.root.clone();
        let server = WebServer::new(config);
        let token = server.token().to_owned();
        let runtime = server.bind().await.expect("web server bind");
        let addr = runtime.local_addr();
        let shutdown = runtime.shutdown_handle();
        let join =
            tokio::spawn(async move { runtime.run_until(std::future::pending::<()>()).await });
        Self {
            addr,
            token,
            root,
            shutdown,
            join,
        }
    }

    async fn stop(self) {
        self.shutdown.shutdown();
        let _ = timeout(Duration::from_secs(5), self.join).await;
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-web-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

fn base_config(home: &ProfileHome) -> WebServerConfig {
    let mut config = WebServerConfig::new(home.clone());
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    config
}

#[tokio::test]
async fn desktop_api_preserves_json_status_and_bounds() {
    let (home, root) = temp_home("desktop-api");
    let mut config = base_config(&home);
    config.max_body_bytes = 32;
    let runtime = WebServer::new(config).bind().await.unwrap();
    let api = runtime.desktop_api();
    let health = api.request("get", "/api/health", None).await.unwrap();
    assert_eq!(health["hermesIpc"], "ok");
    assert_eq!(health["value"]["status"], "ok");
    let list = api
        .request("GET", "/api/sessions?offset=2", None)
        .await
        .unwrap();
    assert_eq!(list["value"]["sessions"], json!([]));
    assert!(!home.state_path().exists());
    let missing = api.request("GET", "/api/missing", None).await.unwrap();
    assert_eq!(missing["hermesIpc"], "not-found");
    let bad = api
        .request("GET", "/api/sessions?offset=invalid", None)
        .await
        .unwrap();
    assert_eq!(bad["hermesIpc"], "error");
    assert!(api.request("GET", "/dashboard", None).await.is_err());
    assert!(api
        .request("PUT", "/api/config", Some(&json!("a".repeat(40))))
        .await
        .is_err());
    drop(runtime);
    fs::remove_dir_all(root).unwrap();
}

fn mock_route() -> ProviderRoute {
    ProviderRoute {
        provider: "mock".to_owned(),
        model: "test-model".to_owned(),
        base_url: None,
    }
}

struct FixedProvider {
    content: String,
    usage: Usage,
}

impl Provider for FixedProvider {
    fn complete(&self, _request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        Ok(CompletionResponse {
            content: self.content.clone(),
        })
    }

    fn execute_tool_calling(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        Ok(ProviderResponse {
            content: self.content.clone(),
            mode: CompletionMode::NonStreaming,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: self.usage,
        })
    }
}

fn fixed_factory(content: &str) -> ProviderFactory {
    let content = content.to_owned();
    Arc::new(move |_route| {
        let provider: Box<dyn Provider> = Box::new(FixedProvider {
            content: content.clone(),
            usage: Usage {
                prompt_tokens: Some(7),
                completion_tokens: Some(3),
                ..Usage::default()
            },
        });
        Ok(provider)
    })
}

struct Gate {
    started: Mutex<bool>,
    started_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
    finished: Mutex<bool>,
    finished_cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Mutex::new(false),
            started_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
            finished: Mutex::new(false),
            finished_cv: Condvar::new(),
        })
    }

    fn mark_started(&self) {
        *self.started.lock().unwrap() = true;
        self.started_cv.notify_all();
    }

    fn wait_started(&self) -> bool {
        let started = self.started.lock().unwrap();
        let (started, result) = self
            .started_cv
            .wait_timeout_while(started, READ_TIMEOUT, |started| !*started)
            .unwrap();
        *started && !result.timed_out()
    }

    fn release(&self) {
        *self.release.lock().unwrap() = true;
        self.release_cv.notify_all();
    }

    fn wait_release(&self) {
        let release = self.release.lock().unwrap();
        let _ = self
            .release_cv
            .wait_timeout_while(release, READ_TIMEOUT, |release| !*release)
            .unwrap();
    }

    fn mark_finished(&self) {
        *self.finished.lock().unwrap() = true;
        self.finished_cv.notify_all();
    }

    fn wait_finished(&self) -> bool {
        let finished = self.finished.lock().unwrap();
        let (finished, result) = self
            .finished_cv
            .wait_timeout_while(finished, READ_TIMEOUT, |finished| !*finished)
            .unwrap();
        *finished && !result.timed_out()
    }
}

struct GatedProvider {
    gate: Arc<Gate>,
}

impl Provider for GatedProvider {
    fn complete(&self, _request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        Ok(CompletionResponse {
            content: "unused".to_owned(),
        })
    }

    fn execute_tool_calling(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        self.gate.mark_started();
        self.gate.wait_release();
        self.gate.mark_finished();
        Ok(ProviderResponse {
            content: "late answer".to_owned(),
            mode: CompletionMode::NonStreaming,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
}

fn gated_factory(gate: Arc<Gate>) -> ProviderFactory {
    Arc::new(move |_route| {
        let provider: Box<dyn Provider> = Box::new(GatedProvider {
            gate: Arc::clone(&gate),
        });
        Ok(provider)
    })
}

// --- raw HTTP ---------------------------------------------------------------

async fn write_all(stream: &mut TcpStream, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        stream.writable().await.expect("socket writable");
        match stream.try_write(bytes) {
            Ok(0) => panic!("peer closed while writing"),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => panic!("socket write failed: {error}"),
        }
    }
}

async fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        timeout(READ_TIMEOUT, stream.readable())
            .await
            .expect("socket readable timed out")
            .expect("socket readable");
        match stream.try_read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => out.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionReset
                    || error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(error) => panic!("socket read failed: {error}"),
        }
    }
    out
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("response is JSON")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn parse_response(bytes: &[u8]) -> HttpResponse {
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response header terminator");
    let head = std::str::from_utf8(&bytes[..split]).expect("response head is UTF-8");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split(' ')
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    HttpResponse {
        status,
        headers,
        body: bytes[split + 4..].to_vec(),
    }
}

async fn request_raw(addr: SocketAddr, raw: &[u8]) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    write_all(&mut stream, raw).await;
    parse_response(&read_to_end(&mut stream).await)
}

#[tokio::test]
async fn last_response_advertises_connection_close() {
    let (home, _) = temp_home("keep-alive-budget");
    let harness = Harness::start(base_config(&home)).await;
    let mut socket = RawStream::connect(harness.addr).await;
    let request = format!(
        "HEAD /api/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
        harness.token
    );
    for _ in 0..99 {
        socket.send(request.as_bytes()).await;
        let response = parse_response(&socket.read_until(b"\r\n\r\n").await);
        assert_eq!(response.status, 200);
        assert_eq!(response.header("connection"), Some("keep-alive"));
    }
    socket.send(request.as_bytes()).await;
    let response = parse_response(&socket.read_until(b"\r\n\r\n").await);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("connection"), Some("close"));
    assert!(read_to_end(&mut socket.stream).await.is_empty());
    harness.stop().await;
}

fn get(path: &str, token: &str) -> Vec<u8> {
    format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn get_without_auth(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").into_bytes()
}

fn post_json(path: &str, token: &str, value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("JSON body");
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    request
}

fn post_upload(
    path: &str,
    token: &str,
    filename: &str,
    content_type: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nX-Filename: {filename}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    request
}

fn cookie_from(response: &HttpResponse) -> Option<String> {
    let value = response.header("set-cookie")?;
    let pair = value.split(';').next()?;
    let (name, value) = pair.split_once('=')?;
    (name == WEB_SESSION_COOKIE).then(|| value.to_owned())
}

// --- SSE --------------------------------------------------------------------

#[derive(Debug)]
struct SseFrame {
    id: Option<u64>,
    name: String,
    data: Value,
}

fn parse_sse_frames(bytes: &[u8]) -> Vec<SseFrame> {
    let text = String::from_utf8_lossy(bytes);
    let mut frames = Vec::new();
    for block in text.split("\n\n") {
        let mut id = None;
        let mut name = None;
        let mut data = String::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("id: ") {
                id = rest.trim().parse::<u64>().ok();
            } else if let Some(rest) = line.strip_prefix("event: ") {
                name = Some(rest.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("data: ") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest);
            }
        }
        if let Some(name) = name {
            frames.push(SseFrame {
                id,
                name,
                data: serde_json::from_str(&data).unwrap_or(Value::Null),
            });
        }
    }
    frames
}

struct RawStream {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl RawStream {
    async fn connect(addr: SocketAddr) -> Self {
        Self {
            stream: TcpStream::connect(addr).await.expect("connect"),
            buffer: Vec::new(),
        }
    }

    async fn send(&mut self, bytes: &[u8]) {
        write_all(&mut self.stream, bytes).await;
    }

    async fn fill(&mut self) {
        let mut chunk = [0_u8; 8 * 1024];
        timeout(READ_TIMEOUT, self.stream.readable())
            .await
            .expect("stream readable timed out")
            .expect("stream readable");
        match self.stream.try_read(&mut chunk) {
            Ok(0) => panic!("stream closed"),
            Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("stream read failed: {error}"),
        }
    }

    async fn read_until(&mut self, needle: &[u8]) -> Vec<u8> {
        loop {
            if let Some(position) = self
                .buffer
                .windows(needle.len())
                .position(|window| window == needle)
            {
                let end = position + needle.len();
                return self.buffer.drain(..end).collect();
            }
            self.fill().await;
        }
    }

    async fn read_frame(&mut self) -> SseFrame {
        loop {
            let raw = self.read_until(b"\n\n").await;
            let frames = parse_sse_frames(&raw);
            if let Some(frame) = frames.into_iter().next() {
                return frame;
            }
        }
    }
}

// --- tests ------------------------------------------------------------------

#[tokio::test]
async fn health_requires_auth_and_accepts_bearer_and_cookie() {
    let (home, _root) = temp_home("health");
    let harness = Harness::start(base_config(&home)).await;

    let missing = request_raw(harness.addr, &get_without_auth("/api/health")).await;
    let wrong = request_raw(harness.addr, &get("/api/health", "not-the-token")).await;
    assert_eq!(missing.status, 401);
    assert_eq!(wrong.status, 401);
    assert_eq!(missing.body, wrong.body);
    assert!(!missing.text().contains(&harness.token));

    let health = request_raw(harness.addr, &get("/api/health", &harness.token)).await;
    assert_eq!(health.status, 200);
    let body = health.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["profile"], "default");
    assert!(body["uptime_seconds"].is_u64());
    assert!(!health.text().contains(&harness.token));

    let cookie = cookie_from(&health).expect("bearer health issues a cookie");
    assert_ne!(cookie, harness.token);
    assert_eq!(cookie.len(), 64);

    let via_cookie = request_raw(
        harness.addr,
        format!(
            "GET /api/health HTTP/1.1\r\nHost: localhost\r\nCookie: {WEB_SESSION_COOKIE}={cookie}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(via_cookie.status, 200);
    assert!(cookie_from(&via_cookie).is_none());

    harness.stop().await;
}

#[tokio::test]
async fn static_assets_have_mime_head_support_and_traversal_is_refused() {
    let (home, root) = temp_home("static");
    let static_dir = root.join("public");
    fs::create_dir_all(static_dir.join("nested")).unwrap();
    fs::write(static_dir.join("index.html"), b"<h1>hermes</h1>").unwrap();
    fs::write(static_dir.join("app.js"), b"console.log('hi');").unwrap();
    fs::write(static_dir.join("nested/file.txt"), b"nested text").unwrap();
    fs::write(root.join("secret.txt"), b"do not serve").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("secret.txt"), static_dir.join("link.txt")).unwrap();
    }

    let mut config = base_config(&home);
    config.static_dir = Some(static_dir.clone());
    let harness = Harness::start(config).await;

    let index = request_raw(harness.addr, &get_without_auth("/")).await;
    assert_eq!(index.status, 200);
    assert_eq!(
        index.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(index.body, b"<h1>hermes</h1>");
    let cookie = cookie_from(&index).expect("static bootstrap issues the cookie");
    assert_eq!(cookie.len(), 64);

    let javascript = request_raw(harness.addr, &get_without_auth("/app.js")).await;
    assert_eq!(javascript.status, 200);
    assert_eq!(
        javascript.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(javascript.body, b"console.log('hi');");

    let head = request_raw(
        harness.addr,
        b"HEAD /app.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(head.status, 200);
    let javascript_length = javascript.body.len().to_string();
    assert_eq!(
        head.header("content-length"),
        Some(javascript_length.as_str())
    );
    assert!(head.body.is_empty());
    assert_eq!(
        head.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let nested = request_raw(harness.addr, &get_without_auth("/nested/file.txt")).await;
    assert_eq!(nested.status, 200);
    assert_eq!(nested.body, b"nested text");

    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/nested/../../secret.txt",
        "/link.txt",
        "/does-not-exist",
    ] {
        let response = request_raw(harness.addr, &get_without_auth(path)).await;
        assert_eq!(response.status, 404, "path {path} must not be served");
        assert!(!response.text().contains("do not serve"));
    }

    let method = request_raw(
        harness.addr,
        format!(
            "PUT /index.html HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(method.status, 405);
    assert_eq!(method.header("allow"), Some("GET, HEAD"));

    harness.stop().await;
}

#[tokio::test]
async fn sessions_list_detail_and_search_are_paged_and_authed() {
    let (home, _root) = temp_home("sessions");
    let session_id = {
        let store = SessionStore::open(&home).unwrap();
        let id = store
            .create_session("default", "test-model", Some("seeded session"))
            .unwrap();
        for (index, text) in [
            "first message",
            "second needle entry",
            "third message",
            "fourth message",
            "fifth message",
        ]
        .iter()
        .enumerate()
        {
            store
                .append_message(&id, if index % 2 == 0 { "user" } else { "assistant" }, text)
                .unwrap();
        }
        let other = store
            .create_session("default", "test-model", Some("other session"))
            .unwrap();
        store.append_message(&other, "user", "unrelated").unwrap();
        id
    };
    let harness = Harness::start(base_config(&home)).await;

    let unauthenticated = request_raw(harness.addr, &get_without_auth("/api/sessions")).await;
    assert_eq!(unauthenticated.status, 401);

    let list = request_raw(harness.addr, &get("/api/sessions", &harness.token)).await;
    assert_eq!(list.status, 200);
    let sessions = list.json();
    let sessions = sessions["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 2);
    assert!(sessions
        .iter()
        .any(|session| session["id"].as_str() == Some(session_id.as_str())));

    let detail = request_raw(
        harness.addr,
        &get(
            &format!("/api/sessions/{session_id}?limit=2&offset=1"),
            &harness.token,
        ),
    )
    .await;
    assert_eq!(detail.status, 200);
    let detail = detail.json();
    assert_eq!(detail["session"]["id"].as_str(), Some(session_id.as_str()));
    assert_eq!(detail["messages"].as_array().unwrap().len(), 2);
    assert_eq!(detail["offset"].as_u64(), Some(1));
    assert_eq!(detail["limit"].as_u64(), Some(2));
    assert_eq!(detail["total"].as_u64(), Some(5));
    assert_eq!(detail["has_more"].as_bool(), Some(true));

    let empty = request_raw(
        harness.addr,
        &get(
            &format!("/api/sessions/{session_id}?offset=50"),
            &harness.token,
        ),
    )
    .await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json()["messages"].as_array().unwrap().len(), 0);

    let missing = request_raw(
        harness.addr,
        &get("/api/sessions/missing-session", &harness.token),
    )
    .await;
    assert_eq!(missing.status, 404);

    let search = request_raw(harness.addr, &get("/api/search?q=needle", &harness.token)).await;
    assert_eq!(search.status, 200);
    let search = search.json();
    let hits = search["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"].as_str(), Some(session_id.as_str()));
    assert!(hits[0]["snippet"].as_str().unwrap().contains("needle"));

    let missing_query = request_raw(harness.addr, &get("/api/search", &harness.token)).await;
    assert_eq!(missing_query.status, 400);

    let bad_method = request_raw(
        harness.addr,
        format!(
            "POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(bad_method.status, 405);
    assert_eq!(bad_method.header("allow"), Some("GET, HEAD"));

    harness.stop().await;
}

#[tokio::test]
async fn chat_streams_delta_and_done_and_persists_the_turn() {
    let (home, _root) = temp_home("chat");
    let mut config = base_config(&home);
    config.provider = Some(mock_route());
    config.provider_factory = Some(fixed_factory("hello from the fixture"));
    let harness = Harness::start(config).await;

    let response = request_raw(
        harness.addr,
        &post_json(
            "/api/chat",
            &harness.token,
            &json!({ "message": "hi there" }),
        ),
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-type"),
        Some("text/event-stream; charset=utf-8")
    );
    assert!(!response.text().contains(&harness.token));
    let frames = parse_sse_frames(&response.body);
    assert_eq!(
        frames.first().map(|frame| frame.name.as_str()),
        Some("delta")
    );
    assert_eq!(frames[0].data["text"], "hello from the fixture");
    let done = frames
        .iter()
        .find(|frame| frame.name == "done")
        .expect("done frame");
    let session_id = done.data["session_id"].as_str().expect("session id");
    assert_eq!(done.data["content"], "hello from the fixture");
    assert_eq!(done.data["usage"]["prompt_tokens"].as_u64(), Some(7));
    assert_eq!(done.data["usage"]["completion_tokens"].as_u64(), Some(3));
    assert!(done.id.is_some());

    let detail = request_raw(
        harness.addr,
        &get(
            &format!("/api/sessions/{session_id}?limit=10"),
            &harness.token,
        ),
    )
    .await;
    assert_eq!(detail.status, 200);
    let detail = detail.json();
    let messages = detail["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "hi there");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "hello from the fixture");

    let invalid = request_raw(
        harness.addr,
        &post_json("/api/chat", &harness.token, &json!({ "message": "" })),
    )
    .await;
    assert_eq!(invalid.status, 400);

    let unknown = request_raw(
        harness.addr,
        &post_json(
            "/api/chat",
            &harness.token,
            &json!({ "session_id": "missing-session", "message": "hello" }),
        ),
    )
    .await;
    assert_eq!(unknown.status, 404);

    harness.stop().await;
}

#[tokio::test]
async fn chat_without_a_provider_is_unavailable_not_a_fake_answer() {
    let (home, _root) = temp_home("noprovider");
    let mut config = base_config(&home);
    config.provider = None;
    config.provider_factory = None;
    // Make the profile's config explicit: the default tree has no provider.
    fs::write(
        home.config_path(),
        "model:\n  provider: \"\"\n  default: \"\"\n",
    )
    .unwrap();
    let harness = Harness::start(config).await;

    let response = request_raw(
        harness.addr,
        &post_json("/api/chat", &harness.token, &json!({ "message": "hello" })),
    )
    .await;
    assert_eq!(response.status, 503);

    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_chat_cancels_before_the_assistant_row_commits() {
    let (home, _root) = temp_home("cancel");
    let session_id = {
        let store = SessionStore::open(&home).unwrap();
        store
            .create_session("default", "test-model", Some("cancel session"))
            .unwrap()
    };
    let gate = Gate::new();
    let mut config = base_config(&home);
    config.provider = Some(mock_route());
    config.provider_factory = Some(gated_factory(Arc::clone(&gate)));
    let harness = Harness::start(config).await;

    let mut stream = TcpStream::connect(harness.addr).await.expect("connect");
    let body = serde_json::to_vec(&json!({ "session_id": session_id, "message": "please answer" }))
        .unwrap();
    let mut request = format!(
        "POST /api/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        harness.token,
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    write_all(&mut stream, &request).await;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        timeout(READ_TIMEOUT, stream.readable())
            .await
            .expect("header readable")
            .expect("header readable");
        match stream.try_read(&mut chunk) {
            Ok(0) => panic!("server closed before SSE headers"),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => panic!("read failed: {error}"),
        }
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    assert!(gate.wait_started(), "provider turn started");
    drop(stream);
    // Give the SSE task's read half time to observe the close before the provider returns.
    tokio::time::sleep(Duration::from_millis(500)).await;
    gate.release();
    assert!(gate.wait_finished(), "provider returned");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let store = SessionStore::open(&home).unwrap();
    let messages = store.read_messages(&session_id).unwrap();
    assert!(
        messages.iter().any(|message| message.role == "user"),
        "the admitted prompt is durable"
    );
    assert!(
        messages.iter().all(|message| message.role != "assistant"),
        "a disconnected turn must not commit a partial assistant row"
    );

    let health = request_raw(harness.addr, &get("/api/health", &harness.token)).await;
    assert_eq!(health.status, 200, "server still serves after cancellation");

    harness.stop().await;
}

#[tokio::test]
async fn events_stream_forwards_chat_frames_and_replays_by_last_event_id() {
    let (home, _root) = temp_home("events");
    let session_id = {
        let store = SessionStore::open(&home).unwrap();
        store
            .create_session("default", "test-model", Some("events session"))
            .unwrap()
    };
    let mut config = base_config(&home);
    config.provider = Some(mock_route());
    config.provider_factory = Some(fixed_factory("event fixture answer"));
    let harness = Harness::start(config).await;

    let mut events = RawStream::connect(harness.addr).await;
    events
        .send(
            format!(
                "GET /api/events?session={session_id} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
                harness.token
            )
            .as_bytes(),
        )
        .await;
    let head = events.read_until(b"\r\n\r\n").await;
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
    let ready = events.read_frame().await;
    assert_eq!(ready.name, "ready");
    assert_eq!(ready.data["session_id"].as_str(), Some(session_id.as_str()));

    let chat = request_raw(
        harness.addr,
        &post_json(
            "/api/chat",
            &harness.token,
            &json!({ "session_id": session_id, "message": "stream me" }),
        ),
    )
    .await;
    assert_eq!(chat.status, 200);
    let chat_frames = parse_sse_frames(&chat.body);
    assert!(chat_frames.iter().any(|frame| frame.name == "done"));

    let mut live_names = Vec::new();
    loop {
        let frame = events.read_frame().await;
        live_names.push(frame.name.clone());
        if frame.name == "done" {
            assert_eq!(frame.data["content"], "event fixture answer");
            break;
        }
        assert_ne!(frame.name, "error");
    }
    assert!(live_names.iter().any(|name| name == "delta"));

    let mut replay = RawStream::connect(harness.addr).await;
    replay
        .send(
            format!(
                "GET /api/events?session={session_id} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nLast-Event-ID: 0\r\n\r\n",
                harness.token
            )
            .as_bytes(),
        )
        .await;
    let head = replay.read_until(b"\r\n\r\n").await;
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
    assert_eq!(replay.read_frame().await.name, "ready");
    let mut replay_names = Vec::new();
    loop {
        let frame = replay.read_frame().await;
        replay_names.push(frame.name.clone());
        if frame.name == "done" {
            break;
        }
    }
    assert!(replay_names.iter().any(|name| name == "delta"));
    assert!(replay_names.iter().any(|name| name == "done"));

    harness.stop().await;
}

#[tokio::test]
async fn uploads_are_generated_refused_when_executable_and_never_overwrite() {
    let (home, _root) = temp_home("upload");
    let mut config = base_config(&home);
    config.max_upload_bytes = 64;
    let harness = Harness::start(config).await;

    let first = request_raw(
        harness.addr,
        &post_upload(
            "/api/files",
            &harness.token,
            "notes.txt",
            "text/plain",
            b"hello upload",
        ),
    )
    .await;
    assert_eq!(first.status, 201);
    let first = first.json();
    let first_name = first["name"].as_str().unwrap();
    assert!(first_name.ends_with(".txt"));
    assert_ne!(first_name, "notes.txt");
    assert_eq!(first["size"].as_u64(), Some(12));
    assert_eq!(first["content_type"], "text/plain");
    assert_eq!(
        fs::read(home.home.join("uploads").join(first_name)).unwrap(),
        b"hello upload"
    );

    let second = request_raw(
        harness.addr,
        &post_upload(
            "/api/files",
            &harness.token,
            "notes.txt",
            "text/plain",
            b"hello upload",
        ),
    )
    .await;
    assert_eq!(second.status, 201);
    let second_name = second.json()["name"].as_str().unwrap().to_owned();
    assert_ne!(first_name, second_name);
    assert_eq!(
        fs::read(home.home.join("uploads").join(&second_name)).unwrap(),
        b"hello upload"
    );

    let executable = request_raw(
        harness.addr,
        &post_upload(
            "/api/files",
            &harness.token,
            "evil.EXE",
            "application/octet-stream",
            b"MZ",
        ),
    )
    .await;
    assert_eq!(executable.status, 415);

    let too_large = request_raw(
        harness.addr,
        &post_upload(
            "/api/files",
            &harness.token,
            "big.txt",
            "text/plain",
            &[b'x'; 65],
        ),
    )
    .await;
    assert_eq!(too_large.status, 413);

    let multipart_body = b"--X\r\nContent-Disposition: form-data; name=\"file\"; filename=\"report.md\"\r\nContent-Type: text/markdown\r\n\r\n# hello\r\n--X--\r\n";
    let mut multipart = format!(
        "POST /api/files HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: multipart/form-data; boundary=X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        harness.token,
        multipart_body.len()
    )
    .into_bytes();
    multipart.extend_from_slice(multipart_body);
    let part = request_raw(harness.addr, &multipart).await;
    assert_eq!(part.status, 201);
    let part = part.json();
    let part_name = part["name"].as_str().unwrap();
    assert!(part_name.ends_with(".md"));
    assert_eq!(
        fs::read(home.home.join("uploads").join(part_name)).unwrap(),
        b"# hello"
    );
    assert_eq!(part["content_type"], "text/markdown");

    let no_name = request_raw(
        harness.addr,
        format!(
            "POST /api/files HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(no_name.status, 400);

    harness.stop().await;
}

#[tokio::test]
async fn malformed_limits_methods_and_connection_cap() {
    let (home, _root) = temp_home("limits");
    let mut config = base_config(&home);
    config.max_header_bytes = 256;
    config.max_body_bytes = 8;
    let harness = Harness::start(config).await;

    let malformed = request_raw(harness.addr, b"BOGUS\r\n\r\n").await;
    assert_eq!(malformed.status, 400);

    let bad_length = request_raw(
        harness.addr,
        format!(
            "POST /api/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: nope\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(bad_length.status, 400);

    let oversized_head = request_raw(
        harness.addr,
        format!(
            "GET /api/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Pad: {}\r\nConnection: close\r\n\r\n",
            harness.token,
            "a".repeat(512)
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(oversized_head.status, 431);

    let oversized_body = request_raw(
        harness.addr,
        &post_json(
            "/api/chat",
            &harness.token,
            &json!({ "message": "this body is longer than eight bytes" }),
        ),
    )
    .await;
    assert_eq!(oversized_body.status, 413);

    let unsupported = request_raw(
        harness.addr,
        format!(
            "DELETE /api/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(unsupported.status, 405);

    harness.stop().await;
}

#[tokio::test]
async fn a_full_connection_table_refuses_extra_peers_with_503() {
    let (home, _root) = temp_home("cap");
    let mut config = base_config(&home);
    config.max_connections = 1;
    let harness = Harness::start(config).await;

    let mut held = TcpStream::connect(harness.addr)
        .await
        .expect("held connect");
    // Start a request but never finish its headers: the only permit stays occupied.
    write_all(
        &mut held,
        b"GET /api/health HTTP/1.1\r\nHost: localhost\r\n",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let refused = request_raw(harness.addr, &get("/api/health", &harness.token)).await;
    assert_eq!(refused.status, 503);

    drop(held);
    harness.stop().await;
}

#[tokio::test]
async fn shutdown_token_stops_the_listener() {
    let (home, _root) = temp_home("shutdown");
    let harness = Harness::start(base_config(&home)).await;
    let health = request_raw(harness.addr, &get("/api/health", &harness.token)).await;
    assert_eq!(health.status, 200);
    let addr = harness.addr;
    let shutdown = harness.shutdown.clone();
    let join = harness.join;
    let root = harness.root;
    shutdown.shutdown();
    let result = timeout(Duration::from_secs(5), join)
        .await
        .expect("shutdown completes")
        .expect("server task joins");
    assert!(result.is_ok());
    assert!(TcpStream::connect(addr).await.is_err());
    let _ = fs::remove_dir_all(root);
}

fn json_request(method: &str, path: &str, token: &str, value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("JSON body");
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    request
}

#[tokio::test]
async fn l12_skin_theme_fs_git_and_preferences_routes() {
    let (home, root) = temp_home("l12-surface");
    let harness = Harness::start(base_config(&home)).await;
    let token = harness.token.clone();

    // Dashboard themes and fonts.
    let themes = request_raw(harness.addr, &get("/api/dashboard/themes", &token)).await;
    assert_eq!(themes.status, 200);
    let themes_body = themes.json();
    assert_eq!(themes_body["themes"].as_array().map(Vec::len), Some(8));
    assert_eq!(themes_body["active"].as_str(), Some("default"));
    let put_theme = request_raw(
        harness.addr,
        &json_request(
            "PUT",
            "/api/dashboard/theme",
            &token,
            &json!({"name": "ember"}),
        ),
    )
    .await;
    assert_eq!(put_theme.status, 200);
    let fonts = request_raw(harness.addr, &get("/api/dashboard/font", &token)).await;
    assert_eq!(fonts.status, 200);
    assert_eq!(fonts.json()["font"].as_str(), Some("theme"));

    // UI preferences: seed + key validation + deploy key.
    let prefs = request_raw(harness.addr, &get("/api/ui-preferences", &token)).await;
    assert_eq!(prefs.status, 200);
    let refused_patch = request_raw(
        harness.addr,
        &json_request(
            "PATCH",
            "/api/ui-preferences",
            &token,
            &json!({"values": {"bad.key": "x"}, "seed": true}),
        ),
    )
    .await;
    assert_eq!(refused_patch.status, 400);
    let patch = request_raw(
        harness.addr,
        &json_request(
            "PATCH",
            "/api/ui-preferences",
            &token,
            &json!({"values": {"hermes.desktop.theme": "dark"}, "seed": true}),
        ),
    )
    .await;
    assert_eq!(patch.status, 200);
    assert_eq!(
        patch.json()["values"]["hermes.desktop.theme"].as_str(),
        Some("dark")
    );

    // FS listing/read/write under the profile root.
    let note = root.join("note.txt");
    let list = request_raw(
        harness.addr,
        &get(
            &format!("/api/fs/list?path={}", root.to_string_lossy()),
            &token,
        ),
    )
    .await;
    assert_eq!(list.status, 200);
    let write = request_raw(
        harness.addr,
        &json_request(
            "POST",
            "/api/fs/write-text",
            &token,
            &json!({"path": note.to_string_lossy(), "content": "hermes\n"}),
        ),
    )
    .await;
    assert_eq!(write.status, 200);
    let read = request_raw(
        harness.addr,
        &get(
            &format!("/api/fs/read-text?path={}", note.to_string_lossy()),
            &token,
        ),
    )
    .await;
    assert_eq!(read.status, 200);
    assert_eq!(read.json()["text"].as_str(), Some("hermes\n"));

    // A tiny git repository exercises status, rev-parse, review list and a diff.
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("tracked.txt"), "one\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-q", "-m", "initial"]);
    fs::write(repo.join("tracked.txt"), "one\ntwo\n").unwrap();
    let repo_q = repo.to_string_lossy();
    let status = request_raw(
        harness.addr,
        &get(&format!("/api/git/status?path={repo_q}"), &token),
    )
    .await;
    assert_eq!(status.status, 200);
    assert_eq!(status.json()["branch"].as_str(), Some("main"));
    assert_eq!(status.json()["changed"].as_i64(), Some(1));
    let rev = request_raw(
        harness.addr,
        &get(
            &format!("/api/git/review/rev-parse?path={repo_q}&ref=HEAD"),
            &token,
        ),
    )
    .await;
    assert_eq!(rev.status, 200);
    assert!(rev.json()["sha"]
        .as_str()
        .map(|s| s.len() == 40)
        .unwrap_or(false));
    let review = request_raw(
        harness.addr,
        &get(&format!("/api/git/review/list?path={repo_q}"), &token),
    )
    .await;
    assert_eq!(review.status, 200);
    assert_eq!(
        review.json()["files"][0]["path"].as_str(),
        Some("tracked.txt")
    );
    let diff = request_raw(
        harness.addr,
        &get(
            &format!("/api/git/review/diff?path={repo_q}&file=tracked.txt"),
            &token,
        ),
    )
    .await;
    assert_eq!(diff.status, 200);
    assert!(diff.json()["diff"].as_str().unwrap_or("").contains("+two"));
    // Sensitive path is refused by the diff guard.
    fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
    let refused = request_raw(
        harness.addr,
        &get(
            &format!("/api/git/file-diff?path={repo_q}&file=.env"),
            &token,
        ),
    )
    .await;
    assert_eq!(refused.status, 403);
    assert_eq!(
        refused.json()["detail"].as_str(),
        Some("Access to sensitive files is not allowed")
    );

    harness.stop().await;
}

#[tokio::test]
async fn search_sessions_treats_missing_or_empty_state_db_as_empty_results() {
    let (home, _root) = temp_home("search-empty-db");
    let state_path = home.state_path();
    let _ = fs::remove_file(&state_path);
    let harness = Harness::start(base_config(&home)).await;

    let missing = request_raw(harness.addr, &get("/api/search?q=needle", &harness.token)).await;
    assert_eq!(missing.status, 200);
    let missing = missing.json();
    assert_eq!(missing["query"], "needle");
    assert_eq!(missing["hits"], json!([]));

    fs::write(&state_path, b"").expect("zero-byte state db");
    let empty = request_raw(harness.addr, &get("/api/search?q=needle", &harness.token)).await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json()["hits"], json!([]));

    harness.stop().await;
}

// --- v1.0.7 L20-04: media serving, proxy refusals, chat uploads -----------------------------

fn query_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[tokio::test]
async fn media_endpoint_serves_allowlisted_images_inside_media_roots_only() {
    use base64::Engine as _;

    let (home, root) = temp_home("media-get");
    let images = home.home.join("images");
    fs::create_dir_all(&images).unwrap();
    let png = b"\x89PNG\r\n\x1a\npayload-bytes";
    let image_path = images.join("shot.png");
    fs::write(&image_path, png).unwrap();
    fs::write(images.join("notes.txt"), b"text").unwrap();
    let outside_path = root.join("secret.png");
    fs::write(&outside_path, png).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_path, images.join("escape.png")).unwrap();
    }
    let harness = Harness::start(base_config(&home)).await;

    let query = |path: &std::path::Path| {
        format!("/api/media?path={}", query_encode(&path.to_string_lossy()))
    };

    let unauthenticated = request_raw(harness.addr, &get_without_auth(&query(&image_path))).await;
    assert_eq!(unauthenticated.status, 401);

    let served = request_raw(harness.addr, &get(&query(&image_path), &harness.token)).await;
    assert_eq!(served.status, 200, "body: {}", served.text());
    assert_eq!(
        served.json()["data_url"].as_str().unwrap(),
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        )
    );

    let unsupported = request_raw(
        harness.addr,
        &get(&query(&images.join("notes.txt")), &harness.token),
    )
    .await;
    assert_eq!(unsupported.status, 415);
    assert_eq!(
        unsupported.json()["detail"].as_str(),
        Some("Unsupported media type")
    );

    let outside = request_raw(harness.addr, &get(&query(&outside_path), &harness.token)).await;
    assert_eq!(outside.status, 403);
    assert_eq!(
        outside.json()["detail"].as_str(),
        Some("Path outside media roots")
    );

    #[cfg(unix)]
    {
        let escaped = request_raw(
            harness.addr,
            &get(&query(&images.join("escape.png")), &harness.token),
        )
        .await;
        assert_eq!(escaped.status, 403);
        assert_eq!(
            escaped.json()["detail"].as_str(),
            Some("Path outside media roots")
        );
    }

    let missing = request_raw(
        harness.addr,
        &get(&query(&images.join("gone.png")), &harness.token),
    )
    .await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["detail"].as_str(), Some("File not found"));

    harness.stop().await;
}

#[tokio::test]
async fn chat_image_upload_stages_pasted_png_and_rejects_bad_payloads() {
    use base64::Engine as _;

    let (home, root) = temp_home("image-upload");
    let harness = Harness::start(base_config(&home)).await;
    let png = b"\x89PNG\r\n\x1a\npasted-image-bytes";
    let valid = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    );

    let uploaded = request_raw(
        harness.addr,
        &post_json(
            "/api/chat/image-upload",
            &harness.token,
            &json!({"data_url": valid, "filename": "dir/Pasted Image (1).png"}),
        ),
    )
    .await;
    assert_eq!(uploaded.status, 200, "body: {}", uploaded.text());
    let body = uploaded.json();
    assert_eq!(body["ok"], true);
    assert_eq!(body["bytes"], png.len());
    assert_eq!(body["mime_type"], "image/png");
    let name = body["name"].as_str().unwrap();
    assert!(name.starts_with("dashboard_"), "name: {name}");
    assert!(name.ends_with("_Pasted_Image_1.png"), "name: {name}");
    let stored_path = PathBuf::from(body["path"].as_str().unwrap());
    let image_cache = HomeLayout::for_home(&home.home).image_cache_dir();
    assert_eq!(stored_path.parent().unwrap(), image_cache);
    assert!(stored_path.starts_with(&root));
    assert_eq!(fs::read(&stored_path).unwrap(), png);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&stored_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&image_cache).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    for (payload, status, detail) in [
        (
            json!({"data_url": "not-a-data-url"}),
            400u16,
            "Upload payload must be a data URL",
        ),
        (
            json!({"data_url": "data:image/png,raw"}),
            400,
            "Upload payload must be base64 encoded",
        ),
        (
            json!({"data_url": "data:image/png;base64,***"}),
            400,
            "Upload payload is not valid base64",
        ),
        (
            json!({"data_url": format!("data:text/plain;base64,{}", base64::engine::general_purpose::STANDARD.encode(b"hello"))}),
            400,
            "Upload payload must be an image",
        ),
        (
            json!({"data_url": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(b"not an image"))}),
            400,
            "Unsupported image type",
        ),
    ] {
        let refused = request_raw(
            harness.addr,
            &post_json("/api/chat/image-upload", &harness.token, &payload),
        )
        .await;
        assert_eq!(refused.status, status, "payload: {payload}");
        assert_eq!(refused.json()["detail"].as_str(), Some(detail));
    }

    let missing_profile = request_raw(
        harness.addr,
        &post_json(
            "/api/chat/image-upload?profile=no-such-profile",
            &harness.token,
            &json!({"data_url": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png))}),
        ),
    )
    .await;
    assert_eq!(missing_profile.status, 404);
    assert_eq!(
        missing_profile.json()["detail"].as_str(),
        Some("Profile home is unavailable")
    );

    // The body-limit branch rejects an over-cap upload before reading it.
    let oversized = request_raw(
        harness.addr,
        format!(
            "POST /api/chat/image-upload HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            harness.token,
            limit_probe_value()
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(oversized.status, 413);
    assert!(oversized.text().contains("request body too large"));

    harness.stop().await;
}

fn limit_probe_value() -> usize {
    // Server cap for `/api/chat/image-upload`: base64 of a 25 MiB image + two 64 KiB overheads
    // (the route's own allowance plus `MAX_MULTIPART_OVERHEAD`), plus one byte.
    4 * ((25usize * 1024 * 1024 + 2) / 3) + 2 * 64 * 1024 + 1
}

#[tokio::test]
async fn chat_media_upload_stages_clips_by_extension_and_rejects_other_types() {
    use base64::Engine as _;

    let (home, _root) = temp_home("media-upload");
    let harness = Harness::start(base_config(&home)).await;
    let bytes = b"RIFF....WAVEfmt fake-audio";
    let data_url = format!(
        "data:audio/wav;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    );

    let audio = request_raw(
        harness.addr,
        &post_json(
            "/api/chat/media-upload",
            &harness.token,
            &json!({"data_url": data_url, "filename": "Clip 1.WAV"}),
        ),
    )
    .await;
    assert_eq!(audio.status, 200, "body: {}", audio.text());
    let body = audio.json();
    assert_eq!(body["ok"], true);
    assert_eq!(body["mime_type"], "audio/wav");
    assert_eq!(body["bytes"], bytes.len());
    let name = body["name"].as_str().unwrap();
    assert!(name.starts_with("dashboard_"));
    assert!(name.ends_with("_Clip_1.wav"), "name: {name}");
    assert_eq!(fs::read(body["path"].as_str().unwrap()).unwrap(), bytes);

    let video = request_raw(
        harness.addr,
        &post_json(
            "/api/chat/media-upload",
            &harness.token,
            &json!({"data_url": "data:video/mp4;base64,AAAA", "filename": "demo.mp4"}),
        ),
    )
    .await;
    assert_eq!(video.status, 200);
    assert_eq!(video.json()["mime_type"], "video/mp4");

    let text = request_raw(
        harness.addr,
        &post_json(
            "/api/chat/media-upload",
            &harness.token,
            &json!({"data_url": "data:text/plain;base64,AAAA", "filename": "notes.txt"}),
        ),
    )
    .await;
    assert_eq!(text.status, 400);
    assert_eq!(
        text.json()["detail"].as_str(),
        Some("Unsupported audio or video type")
    );

    harness.stop().await;
}

#[tokio::test]
async fn media_proxy_refuses_bad_schemes_and_non_allowlisted_hosts_before_any_fetch() {
    let (home, _root) = temp_home("media-proxy");
    let harness = Harness::start(base_config(&home)).await;
    let proxy = |raw_url: Option<&str>| match raw_url {
        Some(value) => format!("/api/media/proxy?url={}", query_encode(value)),
        None => "/api/media/proxy".to_owned(),
    };

    for raw in [
        proxy(None),
        proxy(Some("ftp://fal.media/a.png")),
        proxy(Some("not a url")),
    ] {
        let response = request_raw(harness.addr, &get(&raw, &harness.token)).await;
        assert_eq!(response.status, 400, "url: {raw}");
        assert_eq!(
            response.json()["detail"].as_str(),
            Some("A remote image URL is required")
        );
    }

    for raw_url in [
        "http://127.0.0.1:9/image.png",
        "https://evilfal.media/image.png",
        "https://fal.media.evil.example/image.png",
    ] {
        let response = request_raw(harness.addr, &get(&proxy(Some(raw_url)), &harness.token)).await;
        assert_eq!(response.status, 403, "url: {raw_url}");
        assert_eq!(
            response.json()["detail"].as_str(),
            Some("Image host not allowed")
        );
    }

    let bad_suffix = request_raw(
        harness.addr,
        &get(&proxy(Some("https://fal.media/file.txt")), &harness.token),
    )
    .await;
    assert_eq!(bad_suffix.status, 415);
    assert_eq!(
        bad_suffix.json()["detail"].as_str(),
        Some("Unsupported media type")
    );

    let unauthenticated = request_raw(
        harness.addr,
        &get_without_auth(&proxy(Some("https://fal.media/a.png"))),
    )
    .await;
    assert_eq!(unauthenticated.status, 401);

    harness.stop().await;
}

#[tokio::test]
async fn root_redirects_to_dashboard_and_trailing_slash_is_authenticated_dashboard() {
    let (home, _root) = temp_home("root-dashboard");
    let harness = Harness::start(base_config(&home)).await;

    // (a) `/` without a static dir is a 302 to `/dashboard`; the redirect itself is not
    // auth-gated and does not mint the session cookie (the protected target does).
    let root = request_raw(harness.addr, &get_without_auth("/")).await;
    assert_eq!(root.status, 302);
    assert_eq!(root.header("location"), Some("/dashboard"));
    assert!(root.body.is_empty());
    assert!(
        cookie_from(&root).is_none(),
        "redirect must not issue a cookie"
    );

    let root_head = request_raw(
        harness.addr,
        b"HEAD / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(root_head.status, 302);
    assert_eq!(root_head.header("location"), Some("/dashboard"));
    assert!(root_head.body.is_empty());

    let root_post = request_raw(
        harness.addr,
        b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(root_post.status, 405);
    assert_eq!(root_post.header("allow"), Some("GET, HEAD"));

    // (b) `?token=` bootstrap: `/` preserves the exact query string and following the redirect
    // renders the dashboard and sets the session cookie.
    let boot = request_raw(
        harness.addr,
        format!(
            "GET /?token={}&x=a%20b HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(boot.status, 302);
    let location = boot
        .header("location")
        .expect("root redirect location")
        .to_owned();
    assert_eq!(
        location,
        format!("/dashboard?token={}&x=a%20b", harness.token)
    );
    let followed = request_raw(harness.addr, &get_without_auth(&location)).await;
    assert_eq!(followed.status, 200);
    assert_eq!(
        followed.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    let html = followed.text();
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(html.contains("<title>Hermes dashboard — default</title>"));
    let cookie = cookie_from(&followed).expect("token bootstrap issues the session cookie");
    assert_ne!(cookie, harness.token);
    assert_eq!(cookie.len(), 64);

    // The bootstrapped cookie accesses the dashboard and its trailing-slash alias without
    // re-issuing a cookie.
    for path in ["/dashboard", "/dashboard/"] {
        let via_cookie = request_raw(
            harness.addr,
            format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nCookie: {WEB_SESSION_COOKIE}={cookie}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(via_cookie.status, 200, "path {path}");
        assert!(via_cookie
            .text()
            .contains("<title>Hermes dashboard — default</title>"));
        assert!(cookie_from(&via_cookie).is_none(), "path {path}");
    }

    // (c) `/dashboard/` behaves exactly like `/dashboard`: protected without credentials, and
    // accepts both bearer and `?token=` bootstrap.
    for path in ["/dashboard", "/dashboard/"] {
        let missing = request_raw(harness.addr, &get_without_auth(path)).await;
        assert_eq!(missing.status, 401, "path {path}");
        assert!(missing.header("www-authenticate").is_some(), "path {path}");
        assert!(!missing.text().contains(&harness.token), "path {path}");

        let bearer = request_raw(harness.addr, &get(path, &harness.token)).await;
        assert_eq!(bearer.status, 200, "path {path}");
        assert!(bearer.text().starts_with("<!doctype html>"), "path {path}");
        assert!(cookie_from(&bearer).is_some(), "path {path} issues cookie");
    }
    let trailing_boot = request_raw(
        harness.addr,
        format!(
            "GET /dashboard/?token={} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            harness.token
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(trailing_boot.status, 200);
    assert!(cookie_from(&trailing_boot).is_some());
    let wrong = request_raw(
        harness.addr,
        b"GET /dashboard/?token=wrong-token HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(wrong.status, 401);

    // (d) `/api/dashboard` stays 404; unrelated non-API paths stay 404 and never leak.
    let api_dashboard = request_raw(harness.addr, &get("/api/dashboard", &harness.token)).await;
    assert_eq!(api_dashboard.status, 404);
    let unknown = request_raw(harness.addr, &get_without_auth("/does-not-exist")).await;
    assert_eq!(unknown.status, 404);

    harness.stop().await;
}
