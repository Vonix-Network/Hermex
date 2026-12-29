use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::auth::{
    ensure_fresh_tokens, qwen_cli_token_path, refresh_tokens, resolve_provider_credential,
    CredentialSource, DeviceClock, DeviceFlow, DeviceFlowConfig, HttpOAuthTransport,
    MapEnvironment, OAuthTokenStore, OAuthTokens, Pkce, ProviderCredentialRequest, ProviderFamily,
    RefreshConfig, ResolvedCredential, TokenLayout, ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static HTTP: HttpOAuthTransport = HttpOAuthTransport;

struct TempHome {
    root: PathBuf,
    home: ProfileHome,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermes-rs-auth-flow-{}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            label
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp profile home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
                .expect("restrict temp profile home");
        }
        let home =
            ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
                .expect("resolve temp profile home");
        home.ensure().expect("ensure temp profile home");
        Self { root, home }
    }

    fn auth_path(&self) -> PathBuf {
        self.root.join("auth.json")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_auth(home: &ProfileHome, value: &Value) {
    let path = home.home.join("auth.json");
    fs::write(
        &path,
        serde_json::to_vec_pretty(value).expect("encode auth fixture"),
    )
    .expect("write auth fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("restrict auth fixture");
    }
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_secs() as i64
}

fn resolve(
    home: &ProfileHome,
    provider: &str,
    env: &MapEnvironment,
    qwen_path: Option<&Path>,
) -> Result<ResolvedCredential, hermes_agent_rs::provider::auth::AuthError> {
    resolve_provider_credential(&ProviderCredentialRequest {
        provider,
        env,
        home: Some(home),
        qwen_token_path: qwen_path,
    })
}

fn assert_refusal(home: &ProfileHome, provider: &str, env: &MapEnvironment, needles: &[&str]) {
    let error =
        resolve(home, provider, env, None).expect_err("empty store must refuse the provider");
    let message = error.to_string();
    for needle in needles {
        assert!(
            message.contains(needle),
            "refusal for {provider} must name {needle:?}: {message}"
        );
    }
    assert!(
        !message.contains("fixture-secret"),
        "refusal leaked a credential value: {message}"
    );
    assert!(
        !format!("{error:?}").contains("fixture-secret"),
        "Debug refusal leaked a credential value"
    );
}

// ── Mock identity provider ────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum TokenReply {
    Pending,
    SlowDown,
    Denied,
    Expired,
    Success,
}

#[derive(Clone, Debug)]
struct IdpConfig {
    expires_in: u64,
    interval: u64,
    token_replies: Vec<TokenReply>,
    denial_echoes_token: bool,
}

impl Default for IdpConfig {
    fn default() -> Self {
        Self {
            expires_in: 600,
            interval: 5,
            token_replies: vec![TokenReply::Success],
            denial_echoes_token: false,
        }
    }
}

struct IdpState {
    config: IdpConfig,
    authorization_forms: Vec<BTreeMap<String, String>>,
    token_forms: Vec<BTreeMap<String, String>>,
    poll_count: usize,
    refresh_count: usize,
}

struct MockIdp {
    address: SocketAddr,
    state: Arc<Mutex<IdpState>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockIdp {
    fn start(config: IdpConfig) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock IdP");
        listener
            .set_nonblocking(true)
            .expect("nonblocking mock IdP");
        let address = listener.local_addr().expect("mock IdP address");
        let state = Arc::new(Mutex::new(IdpState {
            config,
            authorization_forms: Vec::new(),
            token_forms: Vec::new(),
            poll_count: 0,
            refresh_count: 0,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread = thread::spawn(move || {
            while !thread_shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Windows accepted sockets inherit the listener's non-blocking mode;
                        // restore blocking I/O for the one-request-per-connection handler.
                        let _ = stream.set_nonblocking(false);
                        handle_idp_connection(stream, &thread_state);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            state,
            shutdown,
            thread: Some(thread),
        }
    }

    fn device_url(&self) -> String {
        format!("http://{}/device/code", self.address)
    }

    fn token_url(&self) -> String {
        format!("http://{}/token", self.address)
    }

    fn state(&self) -> MutexGuard<'_, IdpState> {
        self.state.lock().expect("mock IdP state")
    }
}

impl Drop for MockIdp {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct HttpReply {
    status: u16,
    body: Vec<u8>,
}

fn handle_idp_connection(mut stream: TcpStream, state: &Arc<Mutex<IdpState>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("mock IdP read timeout");
    let (path, form) = read_http_request(&mut stream);
    let reply = match path.as_str() {
        "/device/code" => {
            let mut state = state.lock().expect("mock IdP state");
            state.authorization_forms.push(form);
            let config = state.config.clone();
            HttpReply {
                status: 200,
                body: json!({
                    "device_code": "device-code-fixture-123",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": "https://idp.example/device",
                    "verification_uri_complete":
                        "https://idp.example/device?user_code=ABCD-EFGH",
                    "expires_in": config.expires_in,
                    "interval": config.interval,
                })
                .to_string()
                .into_bytes(),
            }
        }
        "/token" => handle_token_request(state, form),
        _ => HttpReply {
            status: 404,
            body: b"{\"error\":\"not_found\"}".to_vec(),
        },
    };
    write_http_reply(&mut stream, reply);
}

fn handle_token_request(state: &Arc<Mutex<IdpState>>, form: BTreeMap<String, String>) -> HttpReply {
    let mut state = state.lock().expect("mock IdP state");
    state.token_forms.push(form.clone());
    if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
        state.refresh_count += 1;
        return json_reply(
            200,
            json!({
                "access_token": "refreshed-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "inference:invoke",
            }),
        );
    }
    state.poll_count += 1;
    let index = state.poll_count - 1;
    let reply = state
        .config
        .token_replies
        .get(index)
        .cloned()
        .or_else(|| state.config.token_replies.last().cloned())
        .unwrap_or(TokenReply::Pending);
    let denial_echoes_token = state.config.denial_echoes_token;
    match reply {
        TokenReply::Pending => json_reply(400, json!({"error": "authorization_pending"})),
        TokenReply::SlowDown => json_reply(400, json!({"error": "slow_down"})),
        TokenReply::Denied => {
            let mut body = json!({
                "error": "access_denied",
                "error_description": "the user denied the request",
            });
            if denial_echoes_token {
                body["access_token"] = json!("leaked-secret-value");
            }
            json_reply(400, body)
        }
        TokenReply::Expired => json_reply(400, json!({"error": "expired_token"})),
        TokenReply::Success => json_reply(
            200,
            json!({
                "access_token": "access-token-fixture-123",
                "refresh_token": "refresh-token-fixture-456",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "inference:invoke",
            }),
        ),
    }
}

fn json_reply(status: u16, body: Value) -> HttpReply {
    HttpReply {
        status,
        body: body.to_string().into_bytes(),
    }
}

fn read_http_request(stream: &mut TcpStream) -> (String, BTreeMap<String, String>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone mock socket"));
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .expect("read mock request line");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read mock header");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .expect("read mock request body");
    let body = String::from_utf8_lossy(&body);
    let mut form = BTreeMap::new();
    for pair in body.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        form.insert(percent_decode(name), percent_decode(value));
    }
    (path, form)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    decoded.push(byte);
                    index += 3;
                } else {
                    decoded.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn write_http_reply(stream: &mut TcpStream, reply: HttpReply) {
    let head = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reply.status,
        reply.body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(&reply.body))
        .and_then(|()| stream.flush())
        .expect("write mock HTTP reply");
}

struct RecordingClock {
    now: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
}

impl RecordingClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Duration::ZERO),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().expect("clock sleeps").clone()
    }
}

impl DeviceClock for RecordingClock {
    fn now(&self) -> Duration {
        *self.now.lock().expect("clock now")
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps
            .lock()
            .expect("clock sleep record")
            .push(duration);
        *self.now.lock().expect("clock now") += duration;
    }
}

// ── PKCE ──────────────────────────────────────────────────────────────────────

#[test]
fn pkce_matches_the_rfc7636_s256_vector_and_generates_a_valid_verifier() {
    let vector = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
        .expect("valid RFC 7636 verifier");
    assert_eq!(
        vector.challenge(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );

    let generated = Pkce::generate();
    assert!((43..=128).contains(&generated.verifier().len()));
    assert_eq!(generated.challenge(), Pkce::s256(generated.verifier()));
    assert!(!format!("{generated:?}").contains(generated.verifier()));
    assert!(Pkce::from_verifier("too-short").is_err());
}

// ── Device flow ───────────────────────────────────────────────────────────────

#[test]
fn device_flow_approval_polls_with_pkce_and_persists_a_private_store() {
    let idp = MockIdp::start(IdpConfig {
        token_replies: vec![TokenReply::Pending, TokenReply::Success],
        ..IdpConfig::default()
    });
    let clock = Arc::new(RecordingClock::new());
    let pkce = Pkce::generate();
    let expected_challenge = pkce.challenge();
    let expected_verifier = pkce.verifier().to_owned();
    let flow = DeviceFlow::new(
        DeviceFlowConfig::new(idp.device_url(), idp.token_url(), "hermes-cli")
            .with_scope("inference:invoke")
            .with_request_timeout(Duration::from_secs(5)),
        &HTTP,
    )
    .with_pkce(pkce)
    .with_clock(clock.clone());

    let authorization = flow.authorize().expect("device authorization");
    assert_eq!(authorization.user_code, "ABCD-EFGH");
    assert_eq!(authorization.interval, 5);
    assert_eq!(authorization.poll_interval(), Duration::from_secs(1));
    assert!(!format!("{authorization:?}").contains("device-code-fixture-123"));

    {
        let state = idp.state();
        assert_eq!(state.authorization_forms.len(), 1);
        let form = &state.authorization_forms[0];
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("hermes-cli")
        );
        assert_eq!(
            form.get("scope").map(String::as_str),
            Some("inference:invoke")
        );
        assert_eq!(
            form.get("code_challenge").map(String::as_str),
            Some(expected_challenge.as_str())
        );
        assert_eq!(
            form.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
    }

    let tokens = flow.poll(&authorization).expect("approved device token");
    assert_eq!(tokens.access_token().expose(), "access-token-fixture-123");
    assert_eq!(
        tokens.refresh_token().map(|token| token.expose()),
        Some("refresh-token-fixture-456")
    );
    assert!(tokens
        .expires_at_epoch()
        .is_some_and(|expiry| expiry > now_epoch()));
    assert_eq!(clock.sleeps(), vec![Duration::from_secs(1)]);
    let debug = format!("{tokens:?}");
    assert!(!debug.contains("access-token-fixture-123"));
    assert!(!debug.contains("refresh-token-fixture-456"));
    {
        let state = idp.state();
        assert_eq!(state.poll_count, 2);
        for form in &state.token_forms {
            assert_eq!(
                form.get("code_verifier").map(String::as_str),
                Some(expected_verifier.as_str())
            );
            assert_eq!(
                form.get("device_code").map(String::as_str),
                Some("device-code-fixture-123")
            );
            assert_eq!(
                form.get("grant_type").map(String::as_str),
                Some("urn:ietf:params:oauth:grant-type:device_code")
            );
        }
    }

    let home = TempHome::new("device-store");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "active_provider": "anthropic",
            "credential_pool": {"anthropic": [{"api_key": "other-secret-fixture"}]},
        }),
    );
    let store = OAuthTokenStore::new(&home.home, "nous", TokenLayout::Flat);
    let path = store.save(&tokens).expect("save device tokens");
    assert_eq!(path, home.auth_path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path)
            .expect("auth.json metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "auth.json must be 0600");
        let parent_mode = fs::metadata(&home.root)
            .expect("profile home metadata")
            .permissions()
            .mode();
        assert_eq!(parent_mode & 0o777, 0o700, "profile home must be 0700");
    }
    let raw: Value = serde_json::from_slice(&fs::read(&path).expect("read auth.json"))
        .expect("decode auth.json");
    assert_eq!(
        raw["providers"]["nous"]["access_token"],
        json!("access-token-fixture-123")
    );
    assert_eq!(raw["active_provider"], json!("anthropic"));
    assert_eq!(
        raw["credential_pool"]["anthropic"][0]["api_key"],
        json!("other-secret-fixture")
    );
    assert!(raw["providers"]["nous"]["expires_at"].is_string());

    let loaded = store
        .load()
        .expect("load saved tokens")
        .expect("stored tokens");
    assert_eq!(
        loaded.access_token().expose(),
        tokens.access_token().expose()
    );
    assert_eq!(
        loaded.refresh_token().map(|token| token.expose()),
        tokens.refresh_token().map(|token| token.expose())
    );
    assert_eq!(loaded.expires_at_epoch(), tokens.expires_at_epoch());
}

#[test]
fn device_flow_slow_down_grows_the_interval_and_deadline_expires() {
    let slow_idp = MockIdp::start(IdpConfig {
        token_replies: vec![
            TokenReply::Pending,
            TokenReply::SlowDown,
            TokenReply::Success,
        ],
        ..IdpConfig::default()
    });
    let slow_clock = Arc::new(RecordingClock::new());
    let slow_flow = DeviceFlow::new(
        DeviceFlowConfig::new(slow_idp.device_url(), slow_idp.token_url(), "hermes-cli"),
        &HTTP,
    )
    .with_clock(slow_clock.clone());
    let authorization = slow_flow.authorize().expect("slow device authorization");
    let tokens = slow_flow
        .poll(&authorization)
        .expect("slow-down then approve");
    assert_eq!(tokens.access_token().expose(), "access-token-fixture-123");
    assert_eq!(
        slow_clock.sleeps(),
        vec![Duration::from_secs(1), Duration::from_secs(2)]
    );

    let expiry_idp = MockIdp::start(IdpConfig {
        expires_in: 3,
        token_replies: vec![TokenReply::Pending],
        ..IdpConfig::default()
    });
    let expiry_clock = Arc::new(RecordingClock::new());
    let expiry_flow = DeviceFlow::new(
        DeviceFlowConfig::new(
            expiry_idp.device_url(),
            expiry_idp.token_url(),
            "hermes-cli",
        ),
        &HTTP,
    )
    .with_clock(expiry_clock.clone());
    let authorization = expiry_flow
        .authorize()
        .expect("expiry device authorization");
    let error = expiry_flow
        .poll(&authorization)
        .expect_err("unapproved device code must expire");
    assert_eq!(error.code(), Some("expired_token"));
    assert_eq!(expiry_clock.sleeps(), vec![Duration::from_secs(1); 3]);
    assert_eq!(expiry_idp.state().poll_count, 3);

    let revoked_idp = MockIdp::start(IdpConfig {
        token_replies: vec![TokenReply::Expired],
        ..IdpConfig::default()
    });
    let revoked_flow = DeviceFlow::new(
        DeviceFlowConfig::new(
            revoked_idp.device_url(),
            revoked_idp.token_url(),
            "hermes-cli",
        ),
        &HTTP,
    );
    let authorization = revoked_flow
        .authorize()
        .expect("revoked device authorization");
    let error = revoked_flow
        .poll(&authorization)
        .expect_err("an expired device code must be refused immediately");
    assert_eq!(error.code(), Some("expired_token"));
    assert_eq!(revoked_idp.state().poll_count, 1);
}

#[test]
fn device_flow_denial_is_typed_and_does_not_echo_a_response_token() {
    let idp = MockIdp::start(IdpConfig {
        token_replies: vec![TokenReply::Denied],
        denial_echoes_token: true,
        ..IdpConfig::default()
    });
    let flow = DeviceFlow::new(
        DeviceFlowConfig::new(idp.device_url(), idp.token_url(), "hermes-cli"),
        &HTTP,
    );
    let error = flow.run().expect_err("denied device flow must fail");
    assert_eq!(error.code(), Some("access_denied"));
    let display = error.to_string();
    let debug = format!("{error:?}");
    assert!(!display.contains("leaked-secret-value"));
    assert!(!debug.contains("leaked-secret-value"));
    assert!(!display.contains("device-code-fixture-123"));
}

// ── Refresh ───────────────────────────────────────────────────────────────────

#[test]
fn refresh_before_expiry_rotates_the_stored_access_token() {
    let idp = MockIdp::start(IdpConfig::default());
    let home = TempHome::new("refresh-store");
    let store = OAuthTokenStore::new(&home.home, "xai-oauth", TokenLayout::Nested);
    let expired = OAuthTokens::new(
        "old-access-token",
        Some("old-refresh-token".into()),
        Some(now_epoch() - 30),
    );
    store.save(&expired).expect("seed expired token");

    let config = RefreshConfig::new(idp.token_url(), "hermes-cli")
        .with_request_timeout(Duration::from_secs(5));
    let refreshed = ensure_fresh_tokens(&store, &HTTP, &config, ACCESS_TOKEN_REFRESH_SKEW_SECONDS)
        .expect("refresh stored token")
        .expect("stored token exists");
    assert_eq!(refreshed.access_token().expose(), "refreshed-access-token");
    assert_eq!(
        refreshed.refresh_token().map(|token| token.expose()),
        Some("old-refresh-token"),
        "an omitted rotated refresh token keeps the previous one"
    );
    assert!(refreshed
        .expires_at_epoch()
        .is_some_and(|expiry| expiry > now_epoch()));

    let stored = store
        .load()
        .expect("reload refreshed token")
        .expect("token exists");
    assert_eq!(stored.access_token().expose(), "refreshed-access-token");
    assert_eq!(
        stored.refresh_token().map(|token| token.expose()),
        Some("old-refresh-token")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(home.auth_path())
            .expect("auth.json metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    {
        let state = idp.state();
        assert_eq!(state.refresh_count, 1);
        let form = state.token_forms.last().expect("refresh form");
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("old-refresh-token")
        );
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("hermes-cli")
        );
    }

    let still_fresh =
        ensure_fresh_tokens(&store, &HTTP, &config, ACCESS_TOKEN_REFRESH_SKEW_SECONDS)
            .expect("fresh token resolves")
            .expect("stored token exists");
    assert_eq!(
        still_fresh.access_token().expose(),
        "refreshed-access-token"
    );
    assert_eq!(
        idp.state().refresh_count,
        1,
        "fresh tokens skip the network"
    );
}

// ── Provider-specific stored tokens and refusals ──────────────────────────────

#[test]
fn codex_stored_token_and_refusal_name_the_sign_in() {
    let home = TempHome::new("codex");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": "codex-access-fixture",
                        "refresh_token": "codex-refresh-fixture",
                    },
                },
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "openai-codex", &env, None).expect("codex stored token");
    assert_eq!(resolved.key.expose(), "codex-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear codex store");
    assert_refusal(
        &home.home,
        "openai-codex",
        &env,
        &["Codex", "hermes auth add openai-codex --type oauth"],
    );
}

#[test]
fn legacy_nous_stored_token_is_refused_with_remote_guidance() {
    let home = TempHome::new("nous");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "nous-access-fixture",
                    "refresh_token": "nous-refresh-fixture",
                },
            },
        }),
    );
    let env = MapEnvironment::new();
    assert_refusal(
        &home.home,
        "nous",
        &env,
        &["remote Hermes instance", "Hermex Router"],
    );
}

#[test]
fn xai_stored_token_and_refusal_name_the_key_or_login() {
    let home = TempHome::new("xai");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {
                "xai-oauth": {
                    "tokens": {
                        "access_token": "xai-access-fixture",
                        "refresh_token": "xai-refresh-fixture",
                    },
                },
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "xai-oauth", &env, None).expect("xai stored token");
    assert_eq!(resolved.key.expose(), "xai-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear xai store");
    assert_refusal(
        &home.home,
        "xai-oauth",
        &env,
        &[
            "xAI OAuth",
            "XAI_API_KEY",
            "hermes auth add xai-oauth --type oauth",
        ],
    );
}

#[test]
fn qwen_cli_token_and_refusal_name_the_replacement_key() {
    let home = TempHome::new("qwen");
    let qwen_path = qwen_cli_token_path(&home.root);
    fs::create_dir_all(qwen_path.parent().expect("qwen parent")).expect("create qwen dir");
    fs::write(
        &qwen_path,
        serde_json::to_vec(&json!({
            "access_token": "qwen-access-fixture",
            "refresh_token": "qwen-refresh-fixture",
            "expiry_date": (now_epoch() + 3600) * 1000,
        }))
        .expect("encode qwen fixture"),
    )
    .expect("write qwen token");
    let env = MapEnvironment::new();
    let resolved =
        resolve(&home.home, "qwen-oauth", &env, Some(&qwen_path)).expect("qwen CLI stored token");
    assert_eq!(resolved.key.expose(), "qwen-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(&qwen_path).expect("clear qwen token");
    assert_refusal(
        &home.home,
        "qwen-oauth",
        &env,
        &[
            "Qwen OAuth",
            "DASHSCOPE_API_KEY",
            "2026-04-15",
            "hermes model",
        ],
    );
}

#[test]
fn minimax_stored_token_and_refusal_name_the_key_or_login() {
    let home = TempHome::new("minimax");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {
                "minimax-oauth": {
                    "access_token": "minimax-access-fixture",
                    "refresh_token": "minimax-refresh-fixture",
                },
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "minimax-oauth", &env, None).expect("minimax stored token");
    assert_eq!(resolved.key.expose(), "minimax-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear minimax store");
    assert_refusal(
        &home.home,
        "minimax-oauth",
        &env,
        &[
            "MiniMax OAuth",
            "MINIMAX_API_KEY",
            "hermes auth add minimax-oauth",
        ],
    );
}

#[test]
fn zai_pool_token_and_refusal_name_the_declared_env_vars() {
    let home = TempHome::new("zai");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {},
            "credential_pool": {"zai": [{"access_token": "zai-access-fixture"}]},
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "zai", &env, None).expect("zai pool token");
    assert_eq!(resolved.key.expose(), "zai-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear zai store");
    assert_refusal(
        &home.home,
        "zai",
        &env,
        &["zai", "GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
    );
}

#[test]
fn kimi_pool_token_and_refusal_names_the_declared_env_vars() {
    let home = TempHome::new("kimi");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {},
            "credential_pool": {
                "kimi-coding": [{"access_token": "kimi-access-fixture"}],
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "kimi-coding", &env, None).expect("kimi pool token");
    assert_eq!(resolved.key.expose(), "kimi-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear kimi store");
    assert_refusal(
        &home.home,
        "kimi-coding",
        &env,
        &["KIMI_API_KEY", "KIMI_CODING_API_KEY"],
    );
}

#[test]
fn copilot_pool_token_and_refusal_name_the_github_env_vars() {
    let home = TempHome::new("copilot");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {},
            "credential_pool": {
                "copilot": [{"access_token": "copilot-access-fixture", "source": "manual:device_code"}],
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "copilot", &env, None).expect("copilot pool token");
    assert_eq!(resolved.key.expose(), "copilot-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear copilot store");
    assert_refusal(
        &home.home,
        "copilot",
        &env,
        &[
            "COPILOT_GITHUB_TOKEN",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "hermes auth add copilot",
        ],
    );
}

#[test]
fn openrouter_pool_token_and_refusal_name_the_declared_env_var() {
    let home = TempHome::new("openrouter");
    write_auth(
        &home.home,
        &json!({
            "version": 1,
            "providers": {},
            "credential_pool": {
                "openrouter": [{"api_key": "openrouter-access-fixture"}],
            },
        }),
    );
    let env = MapEnvironment::new();
    let resolved = resolve(&home.home, "openrouter", &env, None).expect("openrouter pool token");
    assert_eq!(resolved.key.expose(), "openrouter-access-fixture");
    assert_eq!(resolved.source, CredentialSource::AuthFile);

    fs::remove_file(home.auth_path()).expect("clear openrouter store");
    assert_refusal(
        &home.home,
        "openrouter",
        &env,
        &["openrouter", "OPENROUTER_API_KEY"],
    );
}

#[test]
fn provider_family_table_names_all_eight_local_families() {
    let ids: Vec<&str> = ProviderFamily::all()
        .iter()
        .map(|family| family.id())
        .collect();
    assert_eq!(
        ids,
        vec![
            "openai-codex",
            "xai-oauth",
            "qwen-oauth",
            "minimax-oauth",
            "zai",
            "kimi-coding",
            "copilot",
            "openrouter",
        ]
    );
    assert_eq!(
        ProviderFamily::from_id("github-copilot"),
        Some(ProviderFamily::Copilot)
    );
    assert_eq!(
        ProviderFamily::from_id("kimi-coding-cn"),
        Some(ProviderFamily::Kimi)
    );
}

#[test]
fn refresh_without_a_refresh_token_is_refused_without_the_access_token() {
    let tokens = OAuthTokens::new("access-secret-fixture", None, None);
    let error = refresh_tokens(
        &HTTP,
        &RefreshConfig::new("http://127.0.0.1:1/token", "client"),
        &tokens,
    )
    .expect_err("missing refresh token");
    assert_eq!(error.code(), Some("missing_refresh_token"));
    assert!(!error.to_string().contains("access-secret-fixture"));
}

#[test]
fn refresh_requires_a_configured_oauth_client_id() {
    let tokens = OAuthTokens::new(
        "access-secret-fixture",
        Some("refresh-secret-fixture".into()),
        None,
    );
    let error = refresh_tokens(
        &HTTP,
        &RefreshConfig::new("http://127.0.0.1:1/token", ""),
        &tokens,
    )
    .expect_err("missing client id");
    assert_eq!(error.code(), Some("oauth_client_not_configured"));
    assert!(error.message().contains("client ID"));
    assert!(!error.to_string().contains("secret-fixture"));
}

#[test]
fn xai_oauth_requires_a_configured_client_id() {
    let empty = MapEnvironment::new();
    let error =
        DeviceFlowConfig::xai_with_client_id(None, &empty).expect_err("missing xAI client id");
    assert_eq!(error.code(), Some("oauth_client_not_configured"));
    assert!(error.message().contains("HERMEX_XAI_OAUTH_CLIENT_ID"));

    let env = MapEnvironment::new().with("HERMEX_XAI_OAUTH_CLIENT_ID", "own-xai-client");
    let config = DeviceFlowConfig::xai_with_client_id(None, &env).expect("env client id");
    assert_eq!(config.client_id, "own-xai-client");
    let override_config =
        DeviceFlowConfig::xai_with_client_id(Some("cli-xai-client"), &env).expect("override");
    assert_eq!(override_config.client_id, "cli-xai-client");
}
