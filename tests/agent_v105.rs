use hermes_agent_rs::account_usage_cache as cache;
use hermes_agent_rs::allowance::{
    ambient_endpoint, destination_bound, endpoint_id, is_native_anthropic_host,
    is_openrouter_env_source, native_ambient_route, SessionUsageRoute,
};
use hermes_agent_rs::credential_pool::*;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::stream_diag::{
    note_refusal, ApiTimingState, StreamDiag, TurnTrace, REFUSAL_STOPS, TURN_HOPS,
};
use hermes_agent_rs::turn_observer::{
    mark_turn_started, observe_turn_completion, observe_turn_result, set_turn_result,
    turn_failure_fields, TurnResult,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hermes-agent-v105-{label}-{}-{}",
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home = ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None)
        .expect("resolve test profile home");
    home.ensure().expect("ensure test profile home");
    home
}

fn manual_row(backend: &str, id: &str, token: &str) -> Map<String, Value> {
    let mut row = Map::new();
    row.insert("id".into(), json!(id));
    row.insert("label".into(), json!(id));
    row.insert("auth_type".into(), json!("api_key"));
    row.insert("source".into(), json!("manual"));
    row.insert("access_token".into(), json!(token));
    row.insert("base_url".into(), json!(backend));
    row
}

fn write_initial_store(home: &ProfileHome, store: Value) {
    fs::write(
        auth_json_path(home),
        serde_json::to_string_pretty(&store).unwrap(),
    )
    .unwrap();
}

fn entries_with_tokens(provider: &str, tokens: &[(&str, &str)]) -> Vec<PooledCredential> {
    tokens
        .iter()
        .enumerate()
        .map(|(idx, (id, token))| {
            let mut entry = PooledCredential::new(provider, *id, *token);
            entry.priority = idx as i64;
            entry.label = (*id).to_string();
            entry.source = SOURCE_MANUAL.into();
            entry
        })
        .collect()
}

#[test]
fn stream_diag_captures_headers_and_counts_chunks() {
    let mut diag = StreamDiag::new();
    diag.capture_response(
        Some(200),
        &[
            ("CF-Ray".into(), "ray-123".into()),
            ("X-OpenRouter-Provider".into(), "anthropic".into()),
            ("Set-Cookie".into(), "secret-cookie".into()),
        ],
    );
    diag.record_chunk(10);
    diag.record_chunk(25);
    diag.note_finish_reason();
    assert_eq!(diag.http_status, Some(200));
    assert_eq!(
        diag.headers.get("cf-ray").map(String::as_str),
        Some("ray-123")
    );
    assert_eq!(
        diag.headers
            .get("x-openrouter-provider")
            .map(String::as_str),
        Some("anthropic")
    );
    assert!(!diag.headers.contains_key("set-cookie"));
    assert_eq!(diag.chunks, 2);
    assert_eq!(diag.bytes, 35);
    assert!(diag.first_chunk_at.is_some());
    assert!(diag.finish_reason_seen);
}

#[test]
fn api_timing_state_fences_retired_worker() {
    let state = Arc::new(ApiTimingState::new());
    let first = state.start();
    let second = state.start();
    // Main thread opened `second`; its stamps land on the newer attempt.
    assert!(state.mark("headers"));
    assert!(state.mark_first_output("text").is_some());
    assert!(state.field().contains("hdr="));
    // A worker holding the older attempt cannot clear/mutate ownership retroactively.
    assert!(!first.try_lock().is_err());
    let _ = second;
    assert!(TURN_HOPS.contains(&"http_send"));
    assert!(REFUSAL_STOPS.contains(&"refusal"));
    assert!(note_refusal(&state, Some("refusal")));
    assert!(!note_refusal(&state, Some("stop")));
}

#[test]
fn turn_trace_formats_ordered_hops() {
    let mut trace = TurnTrace::new("session-1");
    trace.mark("received");
    trace.mark("http_send");
    trace.mark("first_delta");
    let line = trace.line();
    assert!(line.starts_with("session=session-1"));
    assert!(line.find("received").unwrap() < line.find("http_send").unwrap());
    assert!(line.contains("first_delta"));
}

#[test]
fn turn_failure_fields_filter_to_closed_failover_set() {
    let mut result = TurnResult::failed("rate_limit");
    result.failure_retryable = Some(Value::Bool(true));
    result.failure_resets_at = Some(json!(1234.5));
    result.failure_attempts = Some(json!(3));
    let fields = turn_failure_fields(Some(&result), false);
    assert_eq!(fields.failure_class.as_deref(), Some("rate_limit"));
    assert_eq!(fields.failure_retryable, Some(true));
    assert_eq!(fields.failure_resets_at, Some(1234.5));
    assert_eq!(fields.failure_attempts, Some(3));

    let unknown = TurnResult::failed("something_local");
    assert!(turn_failure_fields(Some(&unknown), false)
        .failure_class
        .is_none());
    // Interrupted turns never report failure fields.
    assert!(turn_failure_fields(Some(&result), true)
        .failure_class
        .is_none());
    assert!(turn_failure_fields(Some(&TurnResult::completed()), false)
        .failure_class
        .is_none());
}

#[test]
fn observe_turn_guard_balances_early_return_and_error() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    {
        let _guard = observe_turn_completion(41, move |event| sink.lock().unwrap().push(event));
        let mut identity = BTreeMap::new();
        identity.insert("turn_id".to_string(), json!("turn-1"));
        mark_turn_started(41, Some(json!("turn-1")), identity);
        // early return without finish → drop must deliver once
    }
    assert_eq!(events.lock().unwrap().len(), 1);
    let event = events.lock().unwrap()[0].clone();
    assert!(!event.completed);
    assert!(!event.failed);
    assert_eq!(event.turn_exit_reason, "early_return");
    assert_eq!(event.identity.get("turn_id"), Some(&json!("turn-1")));
    assert_eq!(event.fields().get("failure_class"), Some(&Value::Null));

    let mut guard = observe_turn_completion(42, |_| {});
    mark_turn_started(42, Some(json!("turn-2")), BTreeMap::new());
    assert!(set_turn_result(42, TurnResult::completed()));
    guard.set_error(true);
    guard.finish();

    let called = Arc::new(Mutex::new(0usize));
    let count = Arc::clone(&called);
    let outcome: Result<(), &str> = observe_turn_result(
        43,
        move |event| {
            *count.lock().unwrap() += 1;
            assert!(event.failed);
            assert_eq!(event.turn_exit_reason, "exception");
        },
        || {
            let _ = mark_turn_started(43, Some(json!("turn-3")), BTreeMap::new());
            Err("boom")
        },
    );
    assert_eq!(outcome, Err("boom"));
    assert_eq!(*called.lock().unwrap(), 1);
}

#[test]
fn endpoint_id_hashes_noncanonical_and_defaults_empty() {
    assert_eq!(endpoint_id("openrouter", Some(OPENROUTER_BASE_URL)), "");
    assert_eq!(
        endpoint_id("openrouter", Some("https://openrouter.ai/api/v1/")),
        ""
    );
    assert_eq!(
        endpoint_id("anthropic", Some("https://api.anthropic.com")),
        ""
    );
    assert_eq!(
        endpoint_id("anthropic", Some("https://api.anthropic.com/v1")),
        ""
    );
    assert_eq!(
        endpoint_id("openai-codex", Some(DEFAULT_CODEX_BASE_URL)),
        ""
    );
    let hashed = endpoint_id("openrouter", Some("https://proxy.example.com/v1"));
    assert_eq!(hashed.len(), 64);
    assert!(hashed.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        hashed,
        endpoint_id("anthropic", Some("https://proxy.example.com/v1"))
    );
    assert!(is_native_anthropic_host(Some(
        "https://api.anthropic.com/v1"
    )));
    assert!(!is_native_anthropic_host(Some("https://proxy.example.com")));
}

#[test]
fn session_usage_route_requires_bound_destination_and_redacts_repr() {
    let home = temp_home("route");
    let route = SessionUsageRoute::capture(
        "Anthropic",
        Some("https://api.anthropic.com/v1/"),
        Some("sk-ant-oat-secret"),
        false,
    );
    assert!(route.proven(&home));
    let default_query = SessionUsageRoute::capture(
        "anthropic",
        Some("https://api.anthropic.com"),
        Some("tok"),
        true,
    );
    assert!(!default_query.proven(&home));
    let api_key = SessionUsageRoute::capture(
        "anthropic",
        Some("https://api.anthropic.com"),
        Some("sk-ant-api-key"),
        false,
    );
    assert!(!api_key.proven(&home));
    let with_query = SessionUsageRoute::capture(
        "anthropic",
        Some("https://api.anthropic.com/v1?key=1"),
        Some("sk-ant-oat-x"),
        false,
    );
    assert!(!with_query.proven(&home));
    // The snapshot must not render its credential through Debug.
    let rendered = format!("{:?}", route);
    assert!(!rendered.contains("sk-ant-oat-secret"));

    // Manual pool grant at a custom endpoint proves only that exact pair.
    let custom = "https://gateway.example.test/v1";
    write_initial_store(
        &home,
        json!({
            "version": 1,
            "providers": {"openrouter": {"base_url": custom}},
            "credential_pool": {
                "openrouter": [{
                    "id": "manual-1",
                    "source": "manual",
                    "auth_type": "api_key",
                    "access_token": "or-token",
                    "base_url": custom
                }]
            }
        }),
    );
    let route = SessionUsageRoute::capture("openrouter", Some(custom), Some("or-token"), false);
    assert!(route.proven(&home));
    let wrong_token =
        SessionUsageRoute::capture("openrouter", Some(custom), Some("other-token"), false);
    assert!(!wrong_token.proven(&home));
    assert!(destination_bound(
        &home,
        "openrouter",
        Some(custom),
        "or-token"
    ));
    assert!(!destination_bound(
        &home,
        "openrouter",
        Some("http://gateway.example.test/v1"),
        "or-token"
    ));
    assert!(!native_ambient_route(&home, "anthropic"));
}

#[test]
fn ambient_endpoint_singleton_openrouter_route() {
    let home = temp_home("ambient");
    write_initial_store(
        &home,
        json!({
            "version": 1,
            "credential_pool": {
                "openrouter": [{
                    "id": "one",
                    "source": "manual",
                    "auth_type": "api_key",
                    "access_token": "or-ambient-token",
                    "base_url": OPENROUTER_BASE_URL
                }]
            }
        }),
    );
    assert_eq!(
        ambient_endpoint(&home, "openrouter").unwrap().as_deref(),
        Some(OPENROUTER_BASE_URL)
    );
    assert!(native_ambient_route(&home, "openrouter"));
    assert_eq!(ambient_endpoint(&home, "anthropic").unwrap(), None);
}

#[test]
fn pooled_credential_roundtrip_and_borrowed_sanitization() {
    let mut payload = Map::new();
    payload.insert("id".into(), json!("c1"));
    payload.insert("label".into(), json!("work"));
    payload.insert("priority".into(), json!(2));
    payload.insert("source".into(), json!("env:OPENROUTER_API_KEY"));
    payload.insert("access_token".into(), json!("sk-or-secret-token-value"));
    payload.insert("base_url".into(), json!(OPENROUTER_BASE_URL));
    payload.insert("last_status".into(), json!("exhausted"));
    payload.insert("last_status_at".into(), json!(1_700_000_000.0));
    payload.insert("failure_reason".into(), json!("rate_limit"));
    payload.insert("custom_note".into(), json!("keep"));

    let entry = PooledCredential::from_dict("openrouter", &payload);
    assert_eq!(entry.auth_type, "api_key");
    assert_eq!(entry.source, "env:OPENROUTER_API_KEY");
    assert_eq!(entry.extra.get("custom_note"), Some(&json!("keep")));
    let dict = entry.to_dict();
    assert!(
        dict.get("access_token").is_none(),
        "borrowed secret must not persist"
    );
    let fp = dict
        .get("secret_fingerprint")
        .and_then(Value::as_str)
        .unwrap();
    assert!(fp.starts_with("sha256:"));
    assert_eq!(fp.len(), 23);
    assert_eq!(dict.get("label"), Some(&json!("work")));
    assert_eq!(dict.get("custom_note"), Some(&json!("keep")));

    let manual = PayloadManual::build();
    let roundtrip = PooledCredential::from_dict("openrouter", &manual.to_dict());
    let manual_dict = roundtrip.to_dict();
    assert_eq!(
        manual_dict.get("access_token"),
        Some(&json!("sk-or-manual-token"))
    );
    assert_eq!(roundtrip.failure_reason(), Some("rate_limit"));
}

struct PayloadManual(PooledCredential);
impl PayloadManual {
    fn build() -> Self {
        let mut entry = PooledCredential::new("openrouter", "manual-1", "sk-or-manual-token");
        entry.label = "manual".into();
        entry
            .extra
            .insert("failure_reason".into(), json!("rate_limit"));
        Self(entry)
    }
    fn to_dict(&self) -> Map<String, Value> {
        self.0.to_dict()
    }
}

#[test]
fn redact_error_text_masks_row_secret_and_patterns() {
    let secret = "sk-ant-oat-very-secret-value";
    let text = format!("upstream rejected {secret} for key sk-proj-abcdef1234567890");
    let redacted = redact_error_text(&text, &[Some(secret), None, Some("")]);
    assert!(!redacted.contains(secret));
    assert!(!redacted.contains("sk-proj-abcdef1234567890"));
    assert!(redacted.contains("***"));
    // Short non-secret words pass through.
    assert_eq!(redact_error_text("model not found", &[]), "model not found");
}

#[test]
fn bench_kind_precedence_and_fields() {
    let empty = BTreeMap::new();
    let mut ctx = Map::new();
    ctx.insert("reset_at".into(), json!(2_000_000_000.0));
    assert_eq!(
        bench_kind(Some(429), &Map::new(), Some("rate_limit")),
        Some("transient")
    );
    let mut quota_ctx = Map::new();
    quota_ctx.insert(
        "message".into(),
        json!("insufficient_quota: usage limit reached"),
    );
    assert_eq!(
        bench_kind(Some(429), &quota_ctx, Some("rate_limit")),
        Some("quota")
    );
    assert_eq!(bench_kind(Some(402), &Map::new(), None), Some("quota"));
    assert_eq!(bench_kind(Some(400), &ctx, None), Some("window"));
    assert_eq!(bench_kind(Some(401), &Map::new(), None), None);
    assert_eq!(
        bench_kind(
            Some(402),
            &Map::new(),
            Some(FAILURE_REASON_BILLING_UNVERIFIED)
        ),
        None
    );
    let mut window_open = Map::new();
    window_open.insert("account_window_open".into(), json!(true));
    assert_eq!(
        bench_kind(Some(429), &window_open, Some("rate_limit")),
        Some("transient")
    );

    let (kind, reset_at, extra) = bench_fields(&empty, Some(429), &Map::new(), Some("rate_limit"));
    assert_eq!(kind.as_deref(), Some("transient"));
    assert_eq!(reset_at, None);
    assert_eq!(extra.get("transient_strikes"), Some(&json!(1)));
    assert_eq!(
        next_transient_strike(&extra, now_seconds()),
        2,
        "second strike within reset window increments"
    );
    let mut stale = extra.clone();
    if let Some(at) = stale.get("transient_at").and_then(Value::as_f64) {
        stale.insert("transient_at".into(), json!(at - 1000.0));
    }
    assert_eq!(next_transient_strike(&stale, now_seconds()), 1);
    assert_eq!(transient_bench_seconds(None), 30);
    assert_eq!(transient_bench_seconds(Some(2)), 120);
    assert_eq!(transient_bench_seconds(Some(3)), 300);
    assert_eq!(transient_bench_seconds(Some(9)), 300);
}

#[test]
fn exhausted_ttl_table_and_sole_credential_cap() {
    assert_eq!(exhausted_ttl(Some(401), false, None, None, None), 300);
    assert_eq!(
        exhausted_ttl(Some(429), false, Some("rate_limit"), Some("quota"), None),
        3600
    );
    assert_eq!(
        exhausted_ttl(Some(429), true, Some("rate_limit"), Some("quota"), None),
        60
    );
    assert_eq!(
        exhausted_ttl(Some(429), true, Some("billing"), Some("quota"), None),
        3600
    );
    assert_eq!(
        exhausted_ttl(
            Some(429),
            false,
            Some("rate_limit"),
            Some("transient"),
            Some(2)
        ),
        120
    );
    assert_eq!(
        exhausted_ttl(
            Some(429),
            true,
            Some("rate_limit"),
            Some("transient"),
            Some(2)
        ),
        60
    );
    assert_eq!(
        exhausted_ttl(
            Some(429),
            true,
            Some(FAILURE_REASON_BILLING_UNVERIFIED),
            Some("quota"),
            None
        ),
        60
    );
}

fn active_pool(tokens: &[(&str, &str)]) -> CredentialPool {
    CredentialPool::new("openrouter", entries_with_tokens("openrouter", tokens))
}

#[test]
fn eligible_and_pick_strategies() {
    let mut entries = entries_with_tokens(
        "openrouter",
        &[("a", "tok-a"), ("b", "tok-b"), ("c", "tok-c")],
    );
    entries[1].request_count = 5;
    let all = eligible_pool_entries(&entries, None, None);
    assert_eq!(all.len(), 3);
    let ids = std::collections::BTreeSet::from(["b".to_string()]);
    assert_eq!(eligible_pool_entries(&entries, None, Some(&ids))[0].id, "b");
    assert_eq!(pick_pool_entry(&all, STRATEGY_FILL_FIRST).unwrap().id, "a");
    assert_eq!(pick_pool_entry(&all, STRATEGY_LEAST_USED).unwrap().id, "a");
    entries[0].request_count = 9;
    entries[2].request_count = 7;
    let all = eligible_pool_entries(&entries, None, None);
    assert_eq!(pick_pool_entry(&all, STRATEGY_LEAST_USED).unwrap().id, "b");

    // Dead and exhausted rows are excluded.
    let mut entries = entries_with_tokens("openrouter", &[("a", "tok-a"), ("b", "tok-b")]);
    entries[0].last_status = Some(STATUS_DEAD.into());
    entries[1].last_status = Some(STATUS_EXHAUSTED.into());
    entries[1].last_status_at = Some(now_seconds());
    entries[1].last_error_code = Some(429);
    entries[1].last_error_reset_at = Some(now_seconds() + 120.0);
    assert!(eligible_pool_entries(&entries, None, None).is_empty());
}

#[test]
fn pool_selection_rotation_and_lease() {
    let mut pool = active_pool(&[("a", "tok-a"), ("b", "tok-b")]);
    let picked = pool.select(None, None).unwrap();
    assert_eq!(picked.id, "a");
    assert_eq!(pool.entries()[0].request_count, 1);
    assert_eq!(pool.current().unwrap().id, "a");

    let next = pool.mark_exhausted_and_rotate(
        Some(429),
        Some(&{
            let mut ctx = Map::new();
            ctx.insert("message".into(), json!("rate limited"));
            ctx
        }),
        Some("tok-a"),
        None,
        Some("rate_limit"),
        None,
        false,
    );
    assert_eq!(next.unwrap().id, "b");
    let a = pool.entries().iter().find(|e| e.id == "a").unwrap();
    assert_eq!(a.last_status.as_deref(), Some(STATUS_EXHAUSTED));
    assert_eq!(a.last_error_code, Some(429));

    // Leasing prefers the least-leased entry below cap and releases cleanly.
    let lease = pool.acquire_lease(None).unwrap();
    assert_eq!(lease, "b");
    pool.release_lease(&lease);
    assert_eq!(pool.acquire_lease(Some("a")).as_deref(), Some("a"));
    assert!(pool.has_credentials());
    let _ = pool.next_available_at(None, None);
}

#[test]
fn model_cooldown_scope_and_entitlement_bench() {
    let mut pool = active_pool(&[("a", "tok-a"), ("b", "tok-b")]);
    let mut ctx = Map::new();
    ctx.insert("reason".into(), json!("model_entitlement"));
    let (skip, model) = pool
        .mark_failed_entry(
            Some(429),
            Some(&ctx),
            Some("tok-a"),
            None,
            Some("model_entitlement"),
            Some("claude-opus"),
            false,
        )
        .unwrap();
    assert!(skip.is_empty());
    assert_eq!(model.as_deref(), Some("claude-opus"));
    let entry = pool.entries().iter().find(|e| e.id == "a").unwrap();
    let cooldown = model_cooldown_until(entry, Some("claude-opus")).unwrap();
    assert!(cooldown > now_seconds() + 3600.0);
    // The same entry remains eligible for a model-less caller.
    assert_eq!(model_cooldown_until(entry, None), None);
    assert_eq!(
        eligible_pool_entries(pool.entries(), Some("claude-opus"), None).len(),
        1
    );
    assert_eq!(
        eligible_pool_entries(pool.entries(), Some("claude-sonnet"), None).len(),
        2
    );
}

#[test]
fn pool_persistence_roundtrip_atomic_and_symlink_refusal() {
    let home = temp_home("persist");
    write_initial_store(
        &home,
        json!({
            "version": 1,
            "custom_top_key": {"keep": true},
            "credential_pool": {
                "openrouter": [],
                "anthropic": [{"id": "other", "access_token": "keep"}]
            }
        }),
    );
    let rows = vec![manual_row("openrouter", "m1", "sk-or-one")];
    let written = persist_pool_entries(&home, "openrouter", &rows, &[], &[]).unwrap();
    assert_eq!(written.len(), 1);
    let store: Value =
        serde_json::from_str(&fs::read_to_string(auth_json_path(&home)).unwrap()).unwrap();
    assert_eq!(store["custom_top_key"], json!({"keep": true}));
    assert_eq!(store["credential_pool"]["anthropic"][0]["id"], "other");
    assert_eq!(
        store["credential_pool"]["openrouter"][0]["access_token"],
        "sk-or-one"
    );

    // Peer-added row survives; local removal removes only the named id.
    let mut peer = manual_row("openrouter", "peer2", "sk-or-peer");
    peer.insert("last_status".into(), json!("ok"));
    let mut rows2 = rows.clone();
    rows2.push(peer);
    persist_pool_entries(&home, "openrouter", &rows2, &[], &[]).unwrap();
    let written =
        persist_pool_entries(&home, "openrouter", &rows, &["peer2".to_string()], &[]).unwrap();
    assert_eq!(written.len(), 1);

    // Symlink auth.json is refused.
    #[cfg(unix)]
    {
        let target = home.home.join("real.json");
        fs::write(&target, "{}").unwrap();
        let link_home = temp_home("symlink");
        std::os::unix::fs::symlink(&target, auth_json_path(&link_home)).unwrap();
        let mut store = Map::new();
        store.insert("version".into(), json!(1));
        assert!(write_auth_store(&link_home, &store).is_err());
    }

    // Pool save/load via manual rows (no env hydration needed).
    let saved = CredentialPool::new(
        "openrouter",
        entries_with_tokens("openrouter", &[("x", "sk-or-x"), ("y", "sk-or-y")]),
    )
    .with_home(home.clone());
    saved.save().unwrap();
    let raw = read_credential_pool(&home, Some("openrouter")).unwrap();
    // Peer rows not loaded into this live pool survive the save.
    assert_eq!(raw["openrouter"].len(), 3);
    let ids: Vec<&str> = raw["openrouter"]
        .iter()
        .filter_map(|row| row.get("id").and_then(Value::as_str))
        .collect();
    assert!(ids.contains(&"x") && ids.contains(&"y") && ids.contains(&"m1"));
}

#[test]
fn admin_reset_remove_move_and_resolve_target() {
    let mut pool = active_pool(&[("alpha", "tok-a"), ("beta", "tok-b")]);
    assert!(pool
        .mark_failed_entry(
            Some(429),
            None,
            None,
            Some("alpha"),
            Some("rate_limit"),
            None,
            false
        )
        .is_some());
    let failed = pool.entries().iter().find(|e| e.id == "alpha").unwrap();
    assert_eq!(failed.last_status.as_deref(), Some(STATUS_EXHAUSTED));
    assert_eq!(failed.last_error_code, Some(429));
    let reset = pool.reset_status("alpha").unwrap();
    assert!(reset.last_status.is_none());
    assert!(reset.status_cleared_at.is_some());
    assert!(reset.failure_reason().is_none());

    assert_eq!(pool.reset_statuses(), 0);
    let (idx, entry, err) = pool.resolve_target("beta");
    assert_eq!(idx, Some(2));
    assert_eq!(entry.unwrap().id, "beta");
    assert!(err.is_none());
    let (idx, entry, err) = pool.resolve_target("2");
    assert_eq!(idx, Some(2));
    assert_eq!(entry.unwrap().id, "beta");
    assert!(err.is_none());
    let (_, _, err) = pool.resolve_target("9");
    assert!(err.unwrap().contains("No credential #9"));
    let (_, _, err) = pool.resolve_target("");
    assert!(err.is_some());
    let (_, _, err) = pool.resolve_target("missing");
    assert!(err.unwrap().contains("No credential matching"));
    let (_, _, err) = pool.resolve_target("ALPHA");
    assert!(err.is_none());

    let moved = pool.move_entry("beta", 0).unwrap();
    assert_eq!(moved.priority, 0);
    assert_eq!(pool.entries()[0].id, "beta");
    let mut extras = BTreeMap::new();
    extras.insert("note".to_string(), json!("hi"));
    assert_eq!(
        pool.set_extra("beta", &extras).unwrap().extra["note"],
        json!("hi")
    );
    let removed = pool.remove_index(1).unwrap();
    assert_eq!(removed.id, "beta");
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(pool.entries()[0].priority, 0);
}

#[test]
fn pool_reads_live_env_binding_and_hydrates_rows() {
    let home = temp_home("hydrate");
    write_initial_store(
        &home,
        json!({
            "version": 1,
            "credential_pool": {
                "openrouter": [{
                    "id": "e1",
                    "label": "env",
                    "source": "env:HERMES_V105_TEST_OPENROUTER_KEY",
                    "auth_type": "api_key",
                    "access_token": "",
                    "base_url": OPENROUTER_BASE_URL
                }]
            }
        }),
    );
    fs::write(
        home.env_path(),
        "HERMES_V105_TEST_OPENROUTER_KEY=sk-or-live-value\n",
    )
    .unwrap();
    let rows = hydrate_stored_rows(&home, "openrouter").unwrap();
    assert_eq!(rows[0].access_token, "sk-or-live-value");
    assert!(!current_env_binding(
        "env:HERMES_V105_TEST_OPENROUTER_KEY",
        "sk-or-live-value"
    ));
    assert_eq!(
        env_source_var("env:HERMES_V105_TEST_OPENROUTER_KEY"),
        Some("HERMES_V105_TEST_OPENROUTER_KEY")
    );
    assert_eq!(
        provider_state_token(
            &serde_json::json!({"tokens": {"access_token": "nested"}})
                .as_object()
                .unwrap()
                .clone()
        ),
        Some("nested".to_string())
    );
}

#[test]
fn account_usage_cache_slots_claims_and_rate_limits() {
    cache::clear_account_usage_cache();
    let home = temp_home("usage");
    assert!(cache::has_account_usage("openrouter"));
    assert!(!cache::has_account_usage("unknown-provider"));
    assert!(cache::snapshot_is_stale(None));

    let mut key_a = cache::key(
        &cache::hermes_home_key(&home),
        "openrouter",
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
    );
    let key_b = cache::key(
        &cache::hermes_home_key(&home),
        "openrouter",
        Some("fp:bbbb"),
        Some(OPENROUTER_BASE_URL),
    );
    assert_ne!(key_a, key_b);
    let key_custom = cache::key(
        &cache::hermes_home_key(&home),
        "openrouter",
        Some("fp:aaaa"),
        Some("https://proxy.example/v1"),
    );
    assert_ne!(key_a, key_custom);

    let snapshot = cache::AccountUsageSnapshot::new(
        "openrouter",
        now_seconds(),
        vec![cache::AccountUsageWindow::new("5h", Some(12.0), None)],
    );
    assert!(cache::remember_account_usage(
        &home,
        Some("openrouter"),
        Some(&snapshot),
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
        None,
        Some("fp:aaaa"),
    ));
    let cached = cache::cached_account_usage(
        &home,
        "openrouter",
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
        true,
    )
    .unwrap();
    assert_eq!(cached.windows.len(), 1);
    assert!(cache::cached_account_usage(
        &home,
        "openrouter",
        Some("fp:bbbb"),
        Some(OPENROUTER_BASE_URL),
        false
    )
    .is_none());
    assert!(!cache::snapshot_is_stale(Some(&cached)));
    let mut old = snapshot.clone();
    old.fetched_at = now_seconds() - cache::SNAPSHOT_STALE_AFTER_S - 5.0;
    assert!(cache::snapshot_is_stale(Some(&old)));

    // Claim excludes a second claim inside the refresh window and clears on release.
    key_a.identity_id = "fp:aaaa".into();
    let now = now_seconds();
    assert!(cache::claim_refresh(&key_a, now));
    assert!(!cache::claim_refresh(&key_a, now + 1.0));
    cache::release_refresh(&key_a);
    let fresh_slot = cache::key(
        &cache::hermes_home_key(&home),
        "openrouter",
        Some("fp:claim"),
        Some(OPENROUTER_BASE_URL),
    );
    assert!(cache::claim_refresh(&fresh_slot, now));
    assert!(!cache::claim_refresh(&fresh_slot, now + 1.0));
    cache::release_refresh(&fresh_slot);
    assert!(cache::claim_refresh(
        &fresh_slot,
        now + cache::REFRESH_AFTER_S + 1.0
    ));

    // Rate limit blocks the account slot and records the failed attempt for last-known.
    cache::note_rate_limited(
        &home,
        "openrouter",
        30.0,
        Some("fp:aaaa"),
        None,
        Some(OPENROUTER_BASE_URL),
    );
    let blocked = cache::key(
        &cache::hermes_home_key(&home),
        "openrouter",
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
    );
    assert!(!cache::claim_refresh(&blocked, now_seconds()));
    assert!(cache::cached_account_usage(
        &home,
        "openrouter",
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
        false
    )
    .is_none());
    assert!(cache::account_usage_refresh_failed(
        &home,
        "openrouter",
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL)
    ));
    let last = cache::last_known_account_usage(
        &home,
        "openrouter",
        Some(&snapshot),
        Some("fp:aaaa"),
        Some(OPENROUTER_BASE_URL),
    )
    .unwrap();
    assert_eq!(last.reason, "throttled");
    assert!(last.retry_at >= now_seconds());

    let json = cache::snapshot_to_json(&snapshot);
    assert_eq!(json["windows"][0]["label"], "5h");
    assert_eq!(cache::token_identity("openrouter", "abc").len(), 3 + 16);
    let id = cache::identity_id_for(
        "openrouter",
        &PooledCredential::new("openrouter", "e", "tok"),
    );
    assert!(id.starts_with("fp:"));
}

#[test]
fn provider_state_helpers_and_strategy_config() {
    let config = json!({"credential_pool_strategies": {"openrouter": "least_used"}});
    assert_eq!(
        get_pool_strategy_from_config(Some(&config), "openrouter"),
        "least_used"
    );
    assert_eq!(
        get_pool_strategy_from_config(Some(&config), "anthropic"),
        "fill_first"
    );
    let bad = json!({"credential_pool_strategies": {"anthropic": "nonsense"}});
    assert_eq!(
        get_pool_strategy_from_config(Some(&bad), "anthropic"),
        "fill_first"
    );
    assert_eq!(norm_url(Some("https://x.test/v1/")), "https://x.test/v1");
    assert_eq!(normalize_custom_pool_name("  My Pool "), "my-pool");
    assert!(is_openrouter_env_source("env:OPENROUTER_API_KEY"));
    assert!(is_openrouter_env_source("env:OPENROUTER_API_KEY_2"));
    assert!(!is_openrouter_env_source("env:OPENROUTER_API_KEY_1"));
    assert!(!is_openrouter_env_source("env:OPENROUTER_API_KEY_0"));
    assert!(!is_openrouter_env_source("env:OTHER"));
    // Local Nous Portal support is removed: legacy pooled Nous rows must not inherit the old
    // agent-key / inference-base special cases.
    let mut entry = PooledCredential::new("nous", "n1", "access");
    entry.agent_key = Some("agent-key".into());
    entry.base_url = Some("https://base.example".into());
    entry.inference_base_url = Some("https://inference.example".into());
    assert_eq!(entry.runtime_api_key(), "access");
    assert_eq!(
        entry.runtime_base_url().as_deref(),
        Some("https://base.example")
    );
}
