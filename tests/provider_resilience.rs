//! L4-13/14/15: alias resolution, authorized fallback chains and bounded retries.
//!
//! Every network fixture is a loopback TCP listener; no test reaches a real
//! provider. Backoff tests use `jitter_ratio: 0.0` so timing bounds are exact.

use hermes_agent_rs::provider::auth::MapEnvironment;
use hermes_agent_rs::provider::{
    default_provider_registry, model_aliases, resolve_alias, resolve_route, ChainAuth,
    ChainSkipReason, CompletionMode, ProviderConversationRequest, ProviderErrorKind,
    ProviderMessage, ProviderRoute, RetryPolicy,
};
use serde_yaml::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const OK_BODY: &str = r#"{"choices":[{"message":{"content":"served"},"finish_reason":"stop"}]}"#;

struct ScriptedServer {
    base_url: String,
    stop: Sender<()>,
    join: JoinHandle<usize>,
}

impl ScriptedServer {
    fn new(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking scripted server");
        let address = listener.local_addr().expect("scripted server address");
        let (stop, stopped) = mpsc::channel();
        let join = thread::spawn(move || {
            let started = Instant::now();
            let mut served = 0;
            while served < responses.len() && started.elapsed() < Duration::from_secs(10) {
                if stopped.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_nonblocking(false)
                            .expect("accepted stream blocking");
                        let mut request = Vec::new();
                        let _ = stream.read_to_end(&mut request);
                        if let Some(response) = responses.get(served) {
                            let _ = stream.write_all(response.as_bytes());
                        }
                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            served
        });
        Self {
            base_url: format!("http://{address}"),
            stop,
            join,
        }
    }

    fn finish(self) -> usize {
        let _ = self.stop.send(());
        self.join.join().expect("scripted server thread")
    }
}

fn http_response(status: u16, headers: &[(&str, &str)], body: &str) -> String {
    let mut response = format!(
        "HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
        response.push_str("\r\n");
    }
    response.push_str("\r\n");
    response.push_str(body);
    response
}

fn error_body() -> &'static str {
    r#"{"error":{"message":"fixture failure"}}"#
}

fn empty_config() -> Value {
    serde_yaml::from_str("{}").expect("empty config")
}

fn custom_route(base_url: &str, model: &str) -> ProviderRoute {
    ProviderRoute {
        provider: "custom".into(),
        model: model.into(),
        base_url: Some(base_url.to_owned()),
    }
}

fn chain_auth<'a>(config: &'a Value, env: &'a MapEnvironment) -> ChainAuth<'a> {
    ChainAuth::new(config, env)
}

fn request<'a>(messages: &'a [ProviderMessage]) -> ProviderConversationRequest<'a> {
    ProviderConversationRequest {
        model: "request-model",
        messages,
        mode: CompletionMode::NonStreaming,
        system: None,
    }
}

fn deterministic_policy(max_attempts: u32, backoff: Duration, deadline: Duration) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        initial_backoff: backoff,
        max_backoff: backoff,
        jitter_ratio: 0.0,
        deadline,
        max_retry_after: Duration::from_secs(600),
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
    listener.local_addr().expect("reserved address").port()
}

#[test]
fn aliases_resolve_and_drive_route_selection() {
    let config: Value = serde_yaml::from_str(
        "model_aliases:\n  Fast:\n    provider: custom\n    model: fixture-fast\n    base_url: http://127.0.0.1:9/\n  unusable:\n    provider: custom\n",
    )
    .expect("alias config");
    let aliases = model_aliases(&config);
    assert_eq!(aliases.len(), 1, "malformed alias entries are skipped");
    assert_eq!(aliases[0].name, "Fast");
    assert_eq!(aliases[0].provider, "custom");
    assert_eq!(aliases[0].model, "fixture-fast");
    assert_eq!(aliases[0].base_url.as_deref(), Some("http://127.0.0.1:9"));

    let alias = resolve_alias(&config, "fAsT").expect("case-insensitive alias");
    assert_eq!(alias.model, "fixture-fast");
    assert!(resolve_alias(&config, "missing").is_none());

    let registry = default_provider_registry();
    let route = resolve_route(&registry, &config, None, Some("fast")).expect("alias route");
    assert_eq!(route.provider, "custom");
    assert_eq!(route.model, "fixture-fast");
    assert_eq!(route.base_url.as_deref(), Some("http://127.0.0.1:9"));

    let scalar: Value = serde_yaml::from_str(
        "model: fast\nmodel_aliases:\n  fast:\n    provider: custom\n    model: fixture-scalar\n    base_url: http://127.0.0.1:8\n",
    )
    .expect("scalar alias config");
    let route = resolve_route(&registry, &scalar, None, None).expect("scalar alias route");
    assert_eq!(route.provider, "custom");
    assert_eq!(route.model, "fixture-scalar");
}

#[test]
fn fallback_chain_keeps_order_dedupes_and_skips_unauthorized() {
    let config: Value = serde_yaml::from_str(
        "fallback_providers:\n  - provider: anthropic\n    model: claude-sonnet\n    base_url: http://127.0.0.1:9\n  - provider: gemini\n    model: gemini-fixture\n    base_url: http://127.0.0.1:9\n  - provider: custom\n    model: backup\n    base_url: http://127.0.0.1:8\nfallback_model:\n  provider: custom\n  model: backup\n  base_url: http://127.0.0.1:8/\nmodel:\n  fallback:\n    - provider: ollama\n      model: qwen3-fixture\n",
    )
    .expect("fallback config");
    let env = MapEnvironment::new().with("GEMINI_API_KEY", "gemini-fixture-secret");
    let primary = custom_route("http://127.0.0.1:7", "primary");
    let chain = default_provider_registry()
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("authorized chain");

    assert!(chain.primary_authorized);
    let routes = chain
        .entries
        .iter()
        .map(|route| (route.provider.as_str(), route.model.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        routes,
        vec![
            ("custom", "primary"),
            ("gemini", "gemini-fixture"),
            ("custom", "backup"),
            ("ollama", "qwen3-fixture"),
        ],
        "declaration order is preserved and the duplicate legacy entry is dropped"
    );
    assert_eq!(chain.skipped.len(), 1);
    assert_eq!(chain.skipped[0].route.provider, "anthropic");
    match &chain.skipped[0].reason {
        ChainSkipReason::Unauthorized { message } => {
            assert!(message.contains("No usable credentials"));
            assert!(message.contains("ANTHROPIC_API_KEY"));
            assert!(!message.contains("fixture-secret"));
        }
        reason => panic!("expected an unauthorized skip, got {reason:?}"),
    }
}

#[test]
fn chain_with_no_authorized_route_returns_missing_credential_refusal() {
    let config: Value = serde_yaml::from_str(
        "fallback_providers:\n  - provider: gemini\n    model: gemini-fixture\n    base_url: http://127.0.0.1:9\n",
    )
    .expect("fallback config");
    let env = MapEnvironment::new();
    let primary = ProviderRoute {
        provider: "anthropic".into(),
        model: "claude-fixture".into(),
        base_url: Some("http://127.0.0.1:9".into()),
    };
    let error = default_provider_registry()
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect_err("no authorized route");
    let message = error.to_string();
    assert!(message.contains("No usable credentials found for provider 'anthropic'"));
    assert!(message.contains("ANTHROPIC_API_KEY"));
    assert!(message.contains("MODEL_API_KEY"));
}

#[test]
fn retries_five_hundred_then_succeeds_with_bounded_backoff() {
    let server = ScriptedServer::new(vec![
        http_response(500, &[], error_body()),
        http_response(500, &[], error_body()),
        http_response(200, &[], OK_BODY),
    ]);
    let config = empty_config();
    let env = MapEnvironment::new();
    let primary = custom_route(&server.base_url, "retry-model");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(4, Duration::from_millis(40), Duration::from_secs(5));

    let started = Instant::now();
    let outcome = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect("third attempt succeeds");
    let elapsed = started.elapsed();

    assert_eq!(outcome.response.content, "served");
    assert_eq!(outcome.served_by, primary);
    assert_eq!(outcome.attempts.len(), 3);
    assert!(outcome.attempts[..2].iter().all(|attempt| attempt
        .error
        .as_ref()
        .map(|error| error.status)
        == Some(Some(500))));
    assert!(
        elapsed >= Duration::from_millis(80),
        "two backoffs: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "no unbounded wait: {elapsed:?}"
    );
    assert_eq!(server.finish(), 3);
}

#[test]
fn rate_limit_retry_after_is_honoured() {
    let server = ScriptedServer::new(vec![
        http_response(429, &[("Retry-After", "1")], error_body()),
        http_response(200, &[], OK_BODY),
    ]);
    let config = empty_config();
    let env = MapEnvironment::new();
    let primary = custom_route(&server.base_url, "rate-model");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(2, Duration::from_millis(5), Duration::from_secs(5));

    let started = Instant::now();
    let outcome = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect("retry after the declared cooldown");
    let elapsed = started.elapsed();

    assert_eq!(outcome.attempts.len(), 2);
    let first = outcome.attempts[0].error.as_ref().expect("first error");
    assert_eq!(first.status, Some(429));
    assert_eq!(first.retry_after, Some(Duration::from_secs(1)));
    assert!(
        elapsed >= Duration::from_millis(950),
        "Retry-After must be honoured: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "no extra wait: {elapsed:?}"
    );
    assert_eq!(server.finish(), 2);
}

#[test]
fn retry_after_beyond_the_deadline_stops_immediately() {
    let server = ScriptedServer::new(vec![
        http_response(429, &[("Retry-After", "5")], error_body()),
        http_response(200, &[], OK_BODY),
    ]);
    let config = empty_config();
    let env = MapEnvironment::new();
    let primary = custom_route(&server.base_url, "rate-model");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(3, Duration::from_millis(5), Duration::from_millis(300));

    let started = Instant::now();
    let error = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect_err("declared cooldown exceeds the deadline");
    let elapsed = started.elapsed();

    assert!(error.to_string().contains("429"));
    assert!(
        elapsed < Duration::from_secs(1),
        "must not sleep: {elapsed:?}"
    );
    assert_eq!(server.finish(), 1);
}

#[test]
fn auth_status_is_not_retried_but_fails_over() {
    let primary_server = ScriptedServer::new(vec![http_response(401, &[], error_body())]);
    let fallback_server = ScriptedServer::new(vec![http_response(200, &[], OK_BODY)]);
    let config: Value = serde_yaml::from_str(&format!(
        "fallback_providers:\n  - provider: custom\n    model: auth-fallback\n    base_url: {}\n",
        fallback_server.base_url
    ))
    .expect("fallback config");
    let env = MapEnvironment::new();
    let primary = custom_route(&primary_server.base_url, "auth-primary");
    let fallback = custom_route(&fallback_server.base_url, "auth-fallback");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("two-route chain");
    assert_eq!(chain.entries, vec![primary.clone(), fallback.clone()]);
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(3, Duration::from_millis(5), Duration::from_secs(2));

    let outcome = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect("fallback serves the request");

    assert_eq!(outcome.served_by, fallback);
    assert_eq!(outcome.attempts.len(), 2);
    assert_eq!(outcome.attempts[0].attempt, 1, "401 is not retried");
    assert_eq!(
        outcome.attempts[0].error.as_ref().map(|error| error.status),
        Some(Some(401))
    );
    assert_eq!(primary_server.finish(), 1);
    assert_eq!(fallback_server.finish(), 1);
}

#[test]
fn validation_status_is_not_retried_and_does_not_fail_over() {
    let primary_server = ScriptedServer::new(vec![http_response(400, &[], error_body())]);
    let fallback_server = ScriptedServer::new(vec![http_response(200, &[], OK_BODY)]);
    let config: Value = serde_yaml::from_str(&format!(
        "fallback_providers:\n  - provider: custom\n    model: unused-fallback\n    base_url: {}\n",
        fallback_server.base_url
    ))
    .expect("fallback config");
    let env = MapEnvironment::new();
    let registry = default_provider_registry();
    let primary = custom_route(&primary_server.base_url, "invalid-primary");
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("two-route chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(3, Duration::from_millis(5), Duration::from_secs(2));

    let error = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect_err("400 is a caller error");
    assert!(error.to_string().contains("400"));
    assert_eq!(primary_server.finish(), 1, "400 is not retried");
    assert_eq!(fallback_server.finish(), 0, "400 does not fail over");
}

#[test]
fn connection_failure_fails_over_to_the_next_route() {
    let port = free_loopback_port();
    let fallback_server = ScriptedServer::new(vec![http_response(200, &[], OK_BODY)]);
    let config: Value = serde_yaml::from_str(&format!(
        "fallback_providers:\n  - provider: custom\n    model: live-fallback\n    base_url: {}\n",
        fallback_server.base_url
    ))
    .expect("fallback config");
    let env = MapEnvironment::new();
    let registry = default_provider_registry();
    let primary = custom_route(&format!("http://127.0.0.1:{port}"), "dead-primary");
    let fallback = custom_route(&fallback_server.base_url, "live-fallback");
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("two-route chain");
    let messages = [ProviderMessage::user("hello")];
    // Windows loopback reports ECONNREFUSED after roughly two seconds, so
    // the chain deadline must exceed that refusal latency.
    let policy = deterministic_policy(1, Duration::from_millis(5), Duration::from_secs(5));

    let outcome = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect("live fallback serves the request");
    assert_eq!(outcome.served_by, fallback);
    assert_eq!(outcome.attempts.len(), 2);
    assert_eq!(
        outcome.attempts[0].error.as_ref().map(|error| error.kind),
        Some(ProviderErrorKind::Connection)
    );
    assert_eq!(fallback_server.finish(), 1);
}

#[test]
fn deadline_bounds_the_whole_chain() {
    let responses = (0..10)
        .map(|_| http_response(500, &[], error_body()))
        .collect::<Vec<_>>();
    let server = ScriptedServer::new(responses);
    let config = empty_config();
    let env = MapEnvironment::new();
    let primary = custom_route(&server.base_url, "deadline-model");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(10, Duration::from_millis(100), Duration::from_millis(250));

    let started = Instant::now();
    let error = registry
        .execute_chain(&chain, &request(&messages), &policy)
        .expect_err("always-unavailable provider");
    let elapsed = started.elapsed();

    assert!(error.to_string().contains("500"));
    assert!(
        elapsed < Duration::from_secs(1),
        "the total deadline, not per-attempt backoff, bounds the chain: {elapsed:?}"
    );
    let served = server.finish();
    assert!(
        (2..=4).contains(&served),
        "expected a few attempts inside the deadline, got {served}"
    );
}

#[test]
fn streaming_chain_is_refused_without_replaying_deltas() {
    let config = empty_config();
    let env = MapEnvironment::new();
    let primary = custom_route("http://127.0.0.1:9", "stream-model");
    let registry = default_provider_registry();
    let chain = registry
        .resolve_chain(&config, &primary, &chain_auth(&config, &env))
        .expect("chain");
    let messages = [ProviderMessage::user("hello")];
    let policy = deterministic_policy(2, Duration::from_millis(5), Duration::from_secs(2));
    let streaming = ProviderConversationRequest {
        model: "request-model",
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };

    let error = registry
        .execute_chain(&chain, &streaming, &policy)
        .expect_err("streaming is not replayable");
    assert!(error.to_string().contains("streaming"));
}

#[test]
fn model_set_accepts_an_alias_and_aliases_lists_it() {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-provider-resilience-cli-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let profiles = root.join("profiles");
        let profile = profiles.join("alpha");
        for directory in [&root, &profiles, &profile] {
            std::fs::create_dir_all(directory).expect("create CLI home");
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .expect("restrict CLI home");
        }
    }
    let profile = root.join("profiles/alpha");
    std::fs::create_dir_all(&profile).expect("create CLI profile");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700))
            .expect("restrict CLI profile");
    }
    std::fs::write(
        profile.join("config.yaml"),
        "model_aliases:\n  fast:\n    provider: mock\n    model: port-fast\n",
    )
    .expect("write alias config");

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_hermes-agent-rs"))
            .env("HERMEX_HOME", &root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    };
    let listed = run(&["model", "aliases"]);
    assert!(
        listed.status.success(),
        "model aliases failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("fast"));
    assert!(text.contains("mock"));
    assert!(text.contains("port-fast"));

    let set = run(&["model", "set", "fast"]);
    assert!(
        set.status.success(),
        "model set alias failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(String::from_utf8_lossy(&set.stdout).contains("Default model set: mock/port-fast"));
    let shown = String::from_utf8_lossy(&run(&["model", "show"]).stdout).into_owned();
    assert!(shown.contains("Current model:    port-fast"));
    assert!(shown.contains("Active provider:  mock"));

    let refused = run(&["model", "set", "no-such-alias"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("configured alias"),
        "unexpected refusal: {}",
        String::from_utf8_lossy(&refused.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}
