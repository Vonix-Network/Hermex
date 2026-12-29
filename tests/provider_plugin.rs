use base64::Engine as _;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::plugins::{self, PluginManifest};
use hermes_agent_rs::provider::auth::{
    HttpResponse, MapEnvironment, OAuthError, OAuthHttp, OAuthTokenStore, TokenLayout,
};
use hermes_agent_rs::provider::plugin::{
    calling_plugin_dir, codex_account_headers, declared_auth_providers,
    prepare_credentialed_request, provider_origins, requires_auth_notice, tree_fingerprint,
    url_origin, CredentialedAuth, OutboundProviderRequest, ProviderAuthResolver,
    ProviderHttpTransport, ProviderImport, ProviderPluginLayer, ProviderPluginLoad,
    ProviderPluginRuntime, ProviderPluginSnapshots, ProviderProfileRegistration,
    ProviderRequestError, ProviderStagingLayer, TlsProviderTransport, CODEX_PROVIDER,
    DEFAULT_CODEX_BASE_URL,
};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hermes-provider-plugin-{}-{label}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp dir must be creatable");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn manifest(extra: &str) -> PluginManifest {
    let yaml = format!(
        r#"
name: demo-plugin
version: "0.1.0"
description: "Provider plugin fixture."
kind: standalone
transport: in_process
entrypoint: main.py
capabilities: []
provides_tools: []
provides_hooks: []
requires_env: []
{extra}
"#
    );
    plugins::parse_manifest(&yaml).expect("fixture manifest must parse")
}

fn oauth_yaml() -> &'static str {
    r#"
requires_auth: []
optional_env: [ACME_CLIENT_ID]
oauth:
  - id: acme
    authorize_url: https://idp.acme.example/authorize
    token_url: https://idp.acme.example/token
    scopes: [read]
    client_id_env: ACME_CLIENT_ID
    hosts: [api.acme.example]
"#
}

struct FixedResolver {
    auth: CredentialedAuth,
}

impl ProviderAuthResolver for FixedResolver {
    fn resolve(
        &self,
        _provider: &str,
        _url: &str,
    ) -> Result<CredentialedAuth, ProviderRequestError> {
        Ok(self.auth.clone())
    }
}

#[test]
fn origins_and_url_origins_are_strict() {
    let origins = provider_origins(CODEX_PROVIDER).expect("codex origins");
    assert!(origins.contains(&url_origin("https://chatgpt.com/backend-api/codex").unwrap()));
    assert!(origins.contains(&url_origin("https://api.openai.com/v1/models").unwrap()));
    assert!(!origins.contains(&url_origin("http://chatgpt.com/backend-api/codex").unwrap()));
    assert!(!origins.contains(&url_origin("https://chatgpt.com:8443/backend-api/codex").unwrap()));
    assert!(!origins.contains(&url_origin("https://chatgpt.com.evil.test/").unwrap()));
    assert!(url_origin("https://user:pass@chatgpt.com/").is_none());
    assert!(url_origin("https://chatgpt.com/#frag").is_none());
    assert_eq!(url_origin("HTTPS://CHATGPT.COM/"), None);
}

#[test]
fn prepared_request_requires_declaration_and_allowed_origin() {
    let temp = TempDir::new("prepare");
    let plugin_dir = temp.path.join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    let declared = manifest("requires_auth: [openai-codex]");
    let resolver = FixedResolver {
        auth: CredentialedAuth {
            auth_headers: BTreeMap::from([("Authorization".to_owned(), "Bearer t".to_owned())]),
            credential_base: DEFAULT_CODEX_BASE_URL.to_owned(),
        },
    };
    let mut headers = BTreeMap::from([
        (
            "authorization".to_owned(),
            "Bearer caller-supplied".to_owned(),
        ),
        ("X-Test".to_owned(), "1".to_owned()),
    ]);
    let request = prepare_credentialed_request(
        &declared,
        &plugin_dir,
        CODEX_PROVIDER,
        "get",
        "https://chatgpt.com/backend-api/codex/models",
        &headers,
        Some(b"body".to_vec()),
        &resolver,
    )
    .unwrap();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.headers.get("Authorization").map(String::as_str),
        Some("Bearer t")
    );
    assert!(!request.headers.keys().any(|key| key == "authorization"));
    assert_eq!(request.headers.get("X-Test").map(String::as_str), Some("1"));
    assert_eq!(request.body.as_deref(), Some(&b"body"[..]));

    headers.clear();
    let undeclared = manifest("requires_auth: []");
    let error = prepare_credentialed_request(
        &undeclared,
        &plugin_dir,
        CODEX_PROVIDER,
        "GET",
        "https://chatgpt.com/backend-api/codex/models",
        &headers,
        None,
        &resolver,
    )
    .unwrap_err();
    assert!(matches!(error, ProviderRequestError::PermissionDenied(_)));
    assert!(error.to_string().contains("requires_auth: [openai-codex]"));

    let error = prepare_credentialed_request(
        &declared,
        &plugin_dir,
        CODEX_PROVIDER,
        "GET",
        "https://api.openai.com/v1/models",
        &headers,
        None,
        &FixedResolver {
            auth: CredentialedAuth {
                auth_headers: BTreeMap::new(),
                credential_base: "https://gateway.example/v1".to_owned(),
            },
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("custom endpoint"));

    let error = prepare_credentialed_request(
        &declared,
        &plugin_dir,
        "not-a-provider",
        "GET",
        "https://chatgpt.com/",
        &headers,
        None,
        &resolver,
    )
    .unwrap_err();
    assert!(matches!(error, ProviderRequestError::InvalidProvider(_)));
}

#[test]
fn plugin_oauth_entry_supplies_origins_without_requires_auth() {
    let temp = TempDir::new("oauth-origin");
    let plugin_dir = temp.path.join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    let manifest = manifest(oauth_yaml());
    assert!(manifest.oauth_problems.is_empty());
    let resolver = FixedResolver {
        auth: CredentialedAuth {
            auth_headers: BTreeMap::from([("Authorization".to_owned(), "Bearer grant".to_owned())]),
            credential_base: "https://api.acme.example/v2".to_owned(),
        },
    };
    let request = prepare_credentialed_request(
        &manifest,
        &plugin_dir,
        "acme",
        "POST",
        "https://api.acme.example/v2/chat",
        &BTreeMap::new(),
        None,
        &resolver,
    )
    .unwrap();
    assert_eq!(
        request.headers.get("Authorization").unwrap(),
        "Bearer grant"
    );

    let error = prepare_credentialed_request(
        &manifest,
        &plugin_dir,
        "acme",
        "GET",
        "https://other.acme.example/",
        &BTreeMap::new(),
        None,
        &resolver,
    )
    .unwrap_err();
    assert!(error.to_string().contains("other.acme.example"));

    let error = prepare_credentialed_request(
        &manifest,
        &plugin_dir,
        "acme",
        "GET",
        "https://user@api.acme.example/",
        &BTreeMap::new(),
        None,
        &resolver,
    )
    .unwrap_err();
    assert!(error.to_string().contains("user info"));
}

#[test]
fn caller_attribution_uses_nearest_manifest_then_first_component() {
    let temp = TempDir::new("attrib");
    let root = temp.path.join("plugins");
    let nested = root.join("category/demo/src/deeper");
    fs::create_dir_all(&nested).unwrap();
    let caller = nested.join("client.py");
    fs::write(&caller, "").unwrap();
    let roots = vec![root.clone()];
    assert_eq!(
        calling_plugin_dir(&caller, &roots),
        Some(root.join("category"))
    );
    fs::write(root.join("category/demo/plugin.yaml"), "name: demo\n").unwrap();
    assert_eq!(
        calling_plugin_dir(&caller, &roots),
        Some(root.join("category/demo"))
    );
    assert_eq!(
        calling_plugin_dir(&temp.path.join("outside.py"), &roots),
        None
    );
}

#[test]
fn fingerprint_moves_with_python_and_manifest_and_snapshot_is_private() {
    let temp = TempDir::new("snap");
    let plugin_dir = temp.path.join("demo");
    fs::create_dir_all(plugin_dir.join("pkg")).unwrap();
    fs::write(plugin_dir.join("plugin.yaml"), "name: demo\n").unwrap();
    fs::write(plugin_dir.join("pkg/mod.py"), "X = 1\n").unwrap();
    fs::create_dir_all(plugin_dir.join("tests")).unwrap();
    fs::write(plugin_dir.join("tests/test_mod.py"), "def test_x(): pass\n").unwrap();

    let first = tree_fingerprint(&plugin_dir).unwrap();
    assert_eq!(first.len(), 12);
    // Same byte length as "X = 1\n": Windows can report the same mtime for both writes.
    fs::write(plugin_dir.join("pkg/mod.py"), "X = 2\n").unwrap();
    let second = tree_fingerprint(&plugin_dir).unwrap();
    assert_ne!(first, second);
    fs::write(
        plugin_dir.join("tests/test_mod.py"),
        "def test_y(): pass changed\n",
    )
    .unwrap();
    assert_eq!(tree_fingerprint(&plugin_dir).unwrap(), second);

    let snapshots = ProviderPluginSnapshots::open(&temp.path.join("runtime")).unwrap();
    let root = snapshots.root().to_path_buf();
    let copy = snapshots
        .snapshot(&plugin_dir, "demo_abc123")
        .expect("snapshot");
    assert_eq!(copy, root.join("demo_abc123").join("demo"));
    assert_eq!(
        fs::read_to_string(copy.join("pkg/mod.py")).unwrap(),
        "X = 2\n"
    );
    // The snapshot copies the tree (oracle `_SNAPSHOT_IGNORE` only drops cache/VCS dirs); only the
    // fingerprint ignores `tests/`.
    assert!(copy.join("tests/test_mod.py").is_file());
    assert!(snapshots.snapshot(&plugin_dir, "../escape").is_err());
    let cached = snapshots.snapshot(&plugin_dir, "demo_abc123").unwrap();
    assert_eq!(cached, copy);
    drop(snapshots);
    assert!(!root.exists());
}

fn profile_registration(name: &str) -> ProviderProfileRegistration {
    ProviderProfileRegistration {
        name: name.to_owned(),
        provider: "openai".to_owned(),
        api_mode: None,
        base_url: Some("https://example.test/v1".to_owned()),
        models: vec!["model-a".to_owned()],
        env_vars: Vec::new(),
        ambient_credentials: false,
        hosted: false,
        login_dir_env_var: None,
        serves_cli_logins: Vec::new(),
        missing_command_hint: None,
        login_env: BTreeMap::new(),
        fields: BTreeMap::new(),
    }
}

#[test]
fn layer_reload_keeps_other_owners_and_replaces_whole() {
    let mut layer = ProviderPluginLayer::new();
    let mut first = ProviderStagingLayer::default();
    first
        .registry
        .insert("alpha".to_owned(), profile_registration("alpha"));
    first
        .registry
        .insert("beta".to_owned(), profile_registration("beta"));
    first.aliases.insert("a".to_owned(), "alpha".to_owned());
    first.hosted.insert("demo_one".to_owned());
    layer.publish("demo", "demo_one", "fp1", &first, false);
    assert_eq!(layer.owner("alpha"), Some("demo"));
    assert_eq!(layer.resolve_alias("a"), Some("alpha"));

    let mut other = ProviderStagingLayer::default();
    other
        .registry
        .insert("gauntlet".to_owned(), profile_registration("gauntlet"));
    other.aliases.insert("g".to_owned(), "gauntlet".to_owned());
    layer.publish("other", "other_one", "ofp1", &other, false);

    // A reload of demo cannot take a name another plugin owns.
    let mut stolen = ProviderStagingLayer::default();
    stolen
        .registry
        .insert("gauntlet".to_owned(), profile_registration("gauntlet"));
    stolen
        .registry
        .insert("alpha".to_owned(), profile_registration("alpha"));
    stolen.aliases.insert("a".to_owned(), "alpha".to_owned());
    stolen.aliases.insert("g".to_owned(), "gauntlet".to_owned());
    stolen.hosted.insert("demo_two".to_owned());
    layer.publish("demo", "demo_two", "fp2", &stolen, true);
    assert_eq!(layer.owner("gauntlet"), Some("other"));
    assert_eq!(layer.owner("alpha"), Some("demo"));
    assert_eq!(layer.owner("beta"), None);
    assert!(layer.get("beta").is_none());
    assert_eq!(layer.resolve_alias("a"), Some("alpha"));
    assert_eq!(layer.resolve_alias("g"), Some("gauntlet"));
    assert!(layer.hosted().contains("demo_two"));
    assert!(!layer.hosted().contains("demo_one"));
    assert_eq!(layer.generation(), 3);
}

#[test]
fn runtime_load_unchanged_failure_and_success() {
    let temp = TempDir::new("runtime");
    let plugin_dir = temp.path.join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("plugin.yaml"), "name: demo\n").unwrap();
    fs::write(plugin_dir.join("main.py"), "X = 1\n").unwrap();
    let mut runtime = ProviderPluginRuntime::open(&temp.path.join("snapshots")).unwrap();

    let loaded = runtime.load("demo", &plugin_dir, |module_name, snapshot_parent| {
        assert!(module_name.starts_with("demo_"));
        assert!(snapshot_parent.is_dir());
        let mut staging = ProviderStagingLayer::default();
        staging
            .registry
            .insert("alpha".to_owned(), profile_registration("alpha"));
        Ok(ProviderImport {
            module_loaded: true,
            staging,
        })
    });
    assert!(matches!(
        loaded,
        ProviderPluginLoad::Published { changed: false, .. }
    ));
    assert_eq!(runtime.layer().get("alpha").unwrap().name, "alpha");

    let unchanged = runtime.load("demo", &plugin_dir, |_, _| {
        panic!("unchanged tree must not import")
    });
    assert_eq!(unchanged, ProviderPluginLoad::Unchanged);

    // Same length as "X = 1\n": fingerprint must move on content even when Windows mtime does not.
    fs::write(plugin_dir.join("main.py"), "X = 2\n").unwrap();
    let failed = runtime.load("demo", &plugin_dir, |_, _| {
        Err("syntax error in plugin".to_owned())
    });
    assert!(matches!(failed, ProviderPluginLoad::Failed { ref error } if error.contains("syntax")));
    assert_eq!(runtime.layer().get("alpha").unwrap().name, "alpha");
    assert!(runtime.layer().errors.contains_key("demo"));

    let replaced = runtime.load("demo", &plugin_dir, |_, _| {
        let mut staging = ProviderStagingLayer::default();
        staging
            .registry
            .insert("beta".to_owned(), profile_registration("beta"));
        Ok(ProviderImport {
            module_loaded: true,
            staging,
        })
    });
    assert!(matches!(
        replaced,
        ProviderPluginLoad::Published { changed: true, .. }
    ));
    assert!(runtime.layer().get("alpha").is_none());
    assert_eq!(runtime.layer().get("beta").unwrap().name, "beta");
    assert!(!runtime.layer().errors.contains_key("demo"));
}

#[test]
fn auth_notice_joins_core_sign_in_and_oauth_lines() {
    let parsed = manifest(concat!(
        "requires_auth: [openai-codex]\n",
        "optional_env: [ACME_CLIENT_ID]\n",
        "oauth:\n",
        "  - id: acme\n",
        "    authorize_url: https://idp.acme.example/authorize\n",
        "    token_url: https://idp.acme.example/token\n",
        "    scopes: [read]\n",
        "    client_id_env: ACME_CLIENT_ID\n",
        "    hosts: [api.acme.example]\n"
    ));
    assert_eq!(declared_auth_providers(&parsed), vec!["openai-codex"]);
    let notice = requires_auth_notice(&parsed);
    assert!(notice.starts_with("Uses your sign-in for: openai-codex"));
    assert!(notice.contains("; Signs in to acme at idp.acme.example for api.acme.example"));
    assert!(requires_auth_notice(&manifest("")).is_empty());
}

struct FakeOAuthHttp {
    status: u16,
    body: Vec<u8>,
    calls: RefCell<u32>,
}

impl FakeOAuthHttp {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&body).unwrap(),
            calls: RefCell::new(0),
        }
    }
}

impl OAuthHttp for FakeOAuthHttp {
    fn post_form(
        &self,
        _url: &str,
        _form: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        *self.calls.borrow_mut() += 1;
        Ok(HttpResponse {
            status: self.status,
            headers: BTreeMap::new(),
            body: self.body.clone(),
        })
    }
}

fn profile_home(temp: &TempDir) -> ProfileHome {
    ProfileHome::resolve_from(
        Some("default"),
        Some(temp.path.clone().into_os_string()),
        None,
    )
    .expect("profile home")
}

fn jwt(account: &str) -> String {
    let payload = json!({
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account,
            "chatgpt_data_residency": "us"
        }
    });
    format!(
        "e30.{}.sig",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
    )
}

#[test]
fn codex_resolver_reads_fresh_token_refreshes_and_scopes_headers() {
    use hermes_agent_rs::provider::plugin::CodexCredentialResolver;
    use hermes_agent_rs::provider::plugin::ProviderAuthResolver;

    let temp = TempDir::new("codex");
    let home = profile_home(&temp);
    let env = MapEnvironment::new().with("HERMEX_CODEX_OAUTH_CLIENT_ID", "codex-test-client");
    let http = FakeOAuthHttp::new(
        200,
        json!({"access_token": "fresh-token", "refresh_token": "rotated", "expires_in": 3600}),
    );
    let resolver = CodexCredentialResolver::new(&home, &env, &http);

    let missing = resolver
        .resolve(CODEX_PROVIDER, "https://chatgpt.com/x")
        .unwrap_err();
    assert!(matches!(missing, ProviderRequestError::NotSignedIn(_)));
    assert!(missing.to_string().contains("Not signed in to Codex"));

    let store = OAuthTokenStore::new(&home, CODEX_PROVIDER, TokenLayout::Nested);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let token = jwt("acct-123");
    store
        .save(&hermes_agent_rs::provider::auth::OAuthTokens::new(
            token.clone(),
            Some("refresh-old".to_owned()),
            Some(now + 3600),
        ))
        .unwrap();
    let auth = resolver
        .resolve(CODEX_PROVIDER, "https://chatgpt.com/x")
        .unwrap();
    assert_eq!(
        auth.auth_headers.get("Authorization").map(String::as_str),
        Some(format!("Bearer {token}").as_str())
    );
    assert_eq!(
        auth.auth_headers
            .get("ChatGPT-Account-ID")
            .map(String::as_str),
        Some("acct-123")
    );
    assert_eq!(auth.credential_base, DEFAULT_CODEX_BASE_URL);
    assert_eq!(*http.calls.borrow(), 0);

    let bearer_only = resolver
        .resolve(CODEX_PROVIDER, "https://api.openai.com/v1/models")
        .unwrap();
    assert!(bearer_only.auth_headers.get("ChatGPT-Account-ID").is_none());
    assert!(bearer_only.auth_headers.contains_key("Authorization"));

    store
        .save(&hermes_agent_rs::provider::auth::OAuthTokens::new(
            "expired-token",
            Some("refresh-old".to_owned()),
            Some(now - 60),
        ))
        .unwrap();
    let refreshed = resolver
        .resolve(CODEX_PROVIDER, "https://chatgpt.com/x")
        .unwrap();
    assert_eq!(
        refreshed
            .auth_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer fresh-token")
    );
    assert_eq!(*http.calls.borrow(), 1);
    let saved = store.load().unwrap().unwrap();
    assert_eq!(saved.access_token().expose(), "fresh-token");
    assert_eq!(saved.refresh_token().unwrap().expose(), "rotated");

    let custom_env =
        MapEnvironment::new().with("HERMES_CODEX_BASE_URL", "https://gateway.example/v1");
    let custom = CodexCredentialResolver::new(&home, &custom_env, &http)
        .resolve(CODEX_PROVIDER, "https://chatgpt.com/x")
        .unwrap();
    assert_eq!(custom.credential_base, "https://gateway.example/v1");
    let prepared_error = prepare_credentialed_request(
        &manifest("requires_auth: [openai-codex]"),
        &temp.path,
        CODEX_PROVIDER,
        "GET",
        "https://chatgpt.com/x",
        &BTreeMap::new(),
        None,
        &CodexCredentialResolver::new(&home, &custom_env, &http),
    )
    .unwrap_err();
    assert!(prepared_error.to_string().contains("custom endpoint"));
}

#[test]
fn codex_resolver_requires_configured_client_id_to_refresh() {
    use hermes_agent_rs::provider::plugin::CodexCredentialResolver;
    use hermes_agent_rs::provider::plugin::ProviderAuthResolver;

    let temp = TempDir::new("codex-no-client");
    let home = profile_home(&temp);
    let env = MapEnvironment::new();
    let http = FakeOAuthHttp::new(
        200,
        json!({"access_token": "unused", "refresh_token": "unused", "expires_in": 3600}),
    );
    let store = OAuthTokenStore::new(&home, CODEX_PROVIDER, TokenLayout::Nested);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    store
        .save(&hermes_agent_rs::provider::auth::OAuthTokens::new(
            "expired-token",
            Some("refresh-old".to_owned()),
            Some(now - 60),
        ))
        .unwrap();
    let error = CodexCredentialResolver::new(&home, &env, &http)
        .resolve(CODEX_PROVIDER, "https://chatgpt.com/x")
        .unwrap_err();
    assert!(
        error.to_string().contains("HERMEX_CODEX_OAUTH_CLIENT_ID"),
        "unexpected error: {error}"
    );
    assert_eq!(*http.calls.borrow(), 0);
}

#[test]
fn codex_account_headers_ignore_malformed_jwt() {
    assert!(codex_account_headers("not-a-jwt").is_empty());
    assert_eq!(
        codex_account_headers(&jwt("acct"))
            .get("ChatGPT-Account-ID")
            .map(String::as_str),
        Some("acct")
    );
}

struct RawServer {
    address: std::net::SocketAddr,
    handle: Option<thread::JoinHandle<Vec<u8>>>,
}

impl RawServer {
    fn start(response: &'static [u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            let mut expected = None;
            loop {
                let read = std::io::Read::read(&mut stream, &mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if expected.is_none() {
                    if let Some(head_end) =
                        request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let head = String::from_utf8_lossy(&request[..head_end]);
                        let length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected = Some(head_end + 4 + length);
                    }
                }
                if expected.is_some_and(|expected| request.len() >= expected) {
                    break;
                }
            }
            std::io::Write::write_all(&mut stream, response).unwrap();
            request
        });
        Self {
            address,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.handle.take().unwrap().join().unwrap()
    }
}

#[test]
fn tls_transport_sends_once_and_returns_chunked_and_redirect_responses() {
    let chunked: &'static [u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Upstream: yes\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    let server = RawServer::start(chunked);
    let transport = TlsProviderTransport {
        timeout: Duration::from_secs(5),
    };
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer secret".to_owned());
    headers.insert("Host".to_owned(), "ignored.example".to_owned());
    headers.insert("Connection".to_owned(), "keep-alive".to_owned());
    let response = transport
        .send(OutboundProviderRequest {
            method: "POST".to_owned(),
            url: format!("http://{}/v1/chat?q=1", server.address),
            headers,
            body: Some(b"{\"ok\":true}".to_vec()),
        })
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "hello world");
    assert_eq!(response.headers.get("x-upstream").unwrap(), "yes");
    let request = String::from_utf8(server.finish()).unwrap();
    assert!(request.starts_with("POST /v1/chat?q=1 HTTP/1.1\r\n"));
    assert!(request.contains("Host: 127.0.0.1:"));
    assert!(request.contains("Authorization: Bearer secret\r\n"));
    assert!(!request.contains("ignored.example"));
    assert!(!request.contains("keep-alive"));
    assert!(request.contains("Content-Length: 11\r\n"));
    assert!(request.ends_with("\r\n\r\n{\"ok\":true}"));

    let redirect: &'static [u8] =
        b"HTTP/1.1 302 Found\r\nLocation: https://elsewhere.test/\r\nContent-Length: 0\r\n\r\n";
    let server = RawServer::start(redirect);
    let response = transport
        .send(OutboundProviderRequest {
            method: "GET".to_owned(),
            url: format!("http://{}/", server.address),
            headers: BTreeMap::new(),
            body: None,
        })
        .unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(
        response.headers.get("location").unwrap(),
        "https://elsewhere.test/"
    );
    let _ = server.finish();
}

#[test]
fn tls_transport_refuses_short_body_and_bad_headers() {
    let short: &'static [u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc";
    let server = RawServer::start(short);
    let transport = TlsProviderTransport {
        timeout: Duration::from_secs(5),
    };
    let error = transport
        .send(OutboundProviderRequest {
            method: "GET".to_owned(),
            url: format!("http://{}/", server.address),
            headers: BTreeMap::new(),
            body: None,
        })
        .unwrap_err();
    assert!(matches!(error, ProviderRequestError::Transport(_)));
    let _ = server.finish();

    let mut headers = BTreeMap::new();
    headers.insert("X-Bad".to_owned(), "line\r\ninjected".to_owned());
    let transport = TlsProviderTransport {
        timeout: Duration::from_secs(1),
    };
    let error = transport
        .send(OutboundProviderRequest {
            method: "GET".to_owned(),
            url: "http://127.0.0.1:1/".to_owned(),
            headers,
            body: None,
        })
        .unwrap_err();
    assert!(matches!(error, ProviderRequestError::InvalidRequest(_)));
}
