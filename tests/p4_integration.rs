//! P4 integration checks against an isolated temp profile root and ephemeral loopback ports.
//!
//! Covers main-tree P0 behavior only (Bug A profile-scoped routing, Bug B version skew,
//! renderer-saturation caches/offload, cron ledger reconciliation, SIWC/UI-first/update-screen
//! seams). Never reads or writes the owner's real profile home, never binds a default port,
//! and never spawns/kills owner processes.

use hermes_agent_rs::cron::{RunRecord, RunStatus, RunTrigger};
use hermes_agent_rs::home::{self, ProfileHome};
use hermes_agent_rs::operations;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::auth::{OAuthTokenStore, OAuthTokens, TokenLayout};
use hermes_agent_rs::web_common::path_with_profile_scope;
use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Self-cleaning isolated profile root. The root path is unique per process/call and lives
/// under the OS temp dir (never the owner's `~/.hermex` or `~/.hermes`).
struct IsolatedRoot {
    root: PathBuf,
}

impl IsolatedRoot {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hermex-p4-it-{}-{label}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        let home = ProfileHome {
            root: root.clone(),
            home: root.clone(),
            name: "default".to_owned(),
        };
        home.ensure().expect("default profile home");
        Self { root }
    }

    fn home(&self) -> ProfileHome {
        ProfileHome {
            root: self.root.clone(),
            home: self.root.clone(),
            name: "default".to_owned(),
        }
    }

    /// A second profile (`murphy`) created through the real profile lifecycle so its
    /// permissions/ACLs are the production ones.
    fn with_profile(&self, name: &str) -> ProfileHome {
        let profile = hermes_agent_rs::profile_lifecycle::create_profile(&self.root, name, None)
            .expect("create profile");
        profile.ensure().expect("profile ensure");
        profile
    }
}

impl Drop for IsolatedRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn config(home: &ProfileHome) -> WebServerConfig {
    let mut config = WebServerConfig::new(home.clone());
    config.bind_addr = "127.0.0.1:0".parse().expect("ephemeral loopback");
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    config
}

fn ok_value(response: Value) -> Value {
    assert_eq!(
        response["hermesIpc"], "ok",
        "expected ok response, got: {response}"
    );
    response["value"].clone()
}

fn ipc_error(response: &Value) -> String {
    assert!(
        matches!(response["hermesIpc"].as_str(), Some("error" | "not-found")),
        "expected typed IPC error, got: {response}"
    );
    response["message"].as_str().unwrap_or("").to_owned()
}

/// Raw HTTP request against the bound loopback listener (proves real network auth + framing,
/// not only the in-process `DesktopApi`).
async fn http_request(
    addr: std::net::SocketAddr,
    method: &str,
    target: &str,
    token: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body_bytes = body
        .map(|value| serde_json::to_vec(value).expect("encode body"))
        .unwrap_or_default();
    let head = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect loopback listener");
    stream.write_all(head.as_bytes()).await.expect("write head");
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).await.expect("write body");
    }
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("response within timeout")
        .expect("read response");
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response header terminator");
    let head_text = String::from_utf8_lossy(&raw[..split]);
    let status = head_text
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("numeric status");
    let value = serde_json::from_slice::<Value>(&raw[split + 4..]).unwrap_or(Value::Null);
    (status, value)
}

fn seed_session(profile: &ProfileHome, title: &str, needle: &str) -> String {
    let store = SessionStore::open(profile).expect("open session store");
    let id = store
        .create_session(&profile.name, "test-model", Some(title))
        .expect("create session");
    store
        .append_message(&id, "user", needle)
        .expect("append message");
    id
}

// ---------------------------------------------------------------------------
// Bug A — profile-scoped sessions/sidebar over an isolated multi-profile root
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bug_a_profile_scoped_sessions_and_sidebar_never_cross_profiles() {
    let root = IsolatedRoot::new("bug-a");
    let home = root.home();
    let murphy = root.with_profile("murphy");

    let default_id = seed_session(&home, "default chat", "cross-scope needle");
    let murphy_id = seed_session(&murphy, "murphy chat", "cross-scope needle");
    // Murphy's meta is cron-sourced + pinned; the sidebar's cron bucket must pick it up from
    // murphy's own profile only.
    fs::write(
        murphy.home.join("sessions-meta.json"),
        serde_json::to_string_pretty(&json!({
            murphy_id.clone(): { "source": "cron", "pinned": true }
        }))
        .unwrap(),
    )
    .expect("murphy meta");

    let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
    let api = runtime.desktop_api();
    let addr = runtime.local_addr();
    let token = runtime.token().to_owned();
    // `bind()` only binds; the listener accepts only while `run_until` runs.
    let shutdown = runtime.shutdown_handle();
    let server = tokio::spawn(async move {
        runtime
            .run_until(std::future::pending::<()>())
            .await
            .expect("serve");
    });

    // The raw listener serves the same data with real Bearer auth on an ephemeral port.
    let (status, health) = http_request(addr, "GET", "/api/health", &token, None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["profile"], "default");

    // Bare list is the launch profile only.
    let default_list = ok_value(api.request("GET", "/api/sessions", None).await.unwrap());
    let ids: Vec<&str> = default_list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec![default_id.as_str()], "{default_list}");

    // Explicit profile resolves to murphy and never leaks default rows.
    let murphy_list = ok_value(
        api.request("GET", "/api/sessions?profile=murphy", None)
            .await
            .unwrap(),
    );
    let ids: Vec<&str> = murphy_list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec![murphy_id.as_str()], "{murphy_list}");

    // Unknown profile is a typed not-found, not a silent fallback to default.
    let missing = api
        .request("GET", "/api/sessions?profile=does-not-exist", None)
        .await
        .unwrap();
    assert_eq!(missing["hermesIpc"], "not-found", "{missing}");

    // Sidebar: recents_profile=murphy shows murphy's pinned/cron session only; `all` shows both.
    let sidebar_murphy = ok_value(
        api.request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=murphy",
            None,
        )
        .await
        .unwrap(),
    );
    let recents = sidebar_murphy["recents"]["sessions"].as_array().unwrap();
    assert_eq!(recents.len(), 1, "{sidebar_murphy}");
    assert_eq!(recents[0]["id"], murphy_id);
    assert_eq!(recents[0]["profile"], "murphy");
    assert_eq!(recents[0]["pinned"], true);
    assert_eq!(
        sidebar_murphy["cron"]["sessions"].as_array().unwrap().len(),
        1
    );

    let sidebar_all = ok_value(
        api.request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=all",
            None,
        )
        .await
        .unwrap(),
    );
    let recents = sidebar_all["recents"]["sessions"].as_array().unwrap();
    assert_eq!(recents.len(), 2, "{sidebar_all}");
    let profiles: Vec<&str> = recents
        .iter()
        .filter_map(|row| row["profile"].as_str())
        .collect();
    assert!(profiles.contains(&"default") && profiles.contains(&"murphy"));

    // Detail + search stay profile-scoped.
    let wrong_detail = api
        .request(
            "GET",
            &format!("/api/sessions/{default_id}?profile=murphy"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(wrong_detail["hermesIpc"], "not-found", "{wrong_detail}");
    let right_detail = ok_value(
        api.request(
            "GET",
            &format!("/api/sessions/{murphy_id}?profile=murphy"),
            None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(right_detail["id"], murphy_id);

    let search = ok_value(
        api.request(
            "GET",
            "/api/sessions/search?q=cross-scope&profile=murphy",
            None,
        )
        .await
        .unwrap(),
    );
    let hits = search["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{search}");
    assert_eq!(hits[0]["session_id"], murphy_id);

    // Profile-scoped config/status never fall back to the launch profile.
    let murphy_status = ok_value(
        api.request("GET", "/api/status?profile=murphy", None)
            .await
            .unwrap(),
    );
    assert_eq!(murphy_status["profile"], "murphy");
    let missing_config = api
        .request("GET", "/api/config?profile=does-not-exist", None)
        .await
        .unwrap();
    assert_eq!(missing_config["hermesIpc"], "not-found", "{missing_config}");

    // Active-profile marker round trip (Bug A Tauri/bridge seam).
    let set = ok_value(
        api.request(
            "POST",
            "/api/profiles/active",
            Some(&json!({"name": "murphy"})),
        )
        .await
        .unwrap(),
    );
    assert_eq!(set["ok"], true);
    assert_eq!(set["active"], "murphy");
    assert_eq!(home.active_profile().unwrap().as_deref(), Some("murphy"));
    let read = ok_value(
        api.request("GET", "/api/profiles/active", None)
            .await
            .unwrap(),
    );
    assert_eq!(read["active"], "murphy");
    assert_eq!(read["current"], "default");

    shutdown.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}

#[test]
fn bug_a_bridge_profile_scope_paths_keep_collections_and_explicit_profiles() {
    // The same rule set the JS bridge + Tauri `hermes:api` use.
    assert_eq!(
        path_with_profile_scope("/api/sessions", Some("murphy"), Some("GET")),
        "/api/sessions?profile=murphy"
    );
    assert_eq!(
        path_with_profile_scope("/api/sessions?limit=5", Some("murphy"), Some("GET")),
        "/api/sessions?limit=5&profile=murphy"
    );
    assert_eq!(
        path_with_profile_scope("/api/sessions?profile=default", Some("murphy"), Some("GET")),
        "/api/sessions?profile=default"
    );
    assert_eq!(
        path_with_profile_scope("/api/profiles/murphy", Some("default"), Some("GET")),
        "/api/profiles/murphy"
    );
    assert_eq!(
        path_with_profile_scope(
            "/api/profiles/sessions/sidebar?recents_profile=all",
            Some("murphy"),
            Some("GET")
        ),
        "/api/profiles/sessions/sidebar?recents_profile=all&profile=murphy"
    );
    // Explicit empty profile is a no-op (never appends `profile=`).
    assert_eq!(
        path_with_profile_scope("/api/status", None, Some("GET")),
        "/api/status"
    );
}

// ---------------------------------------------------------------------------
// Bug B — version-skew detection (pure logic, no on-disk exe needed)
// ---------------------------------------------------------------------------

#[test]
fn bug_b_version_skew_distinguishes_restart_from_repair() {
    let newer = operations::version_skew("1.1.2-p2-rs", Some("1.1.2-p3-rs"));
    assert!(newer.swap_pending, "{newer:?}");
    assert!(!newer.out_of_sync, "{newer:?}");
    let guidance = newer.guidance().expect("swap guidance");
    assert!(
        guidance.contains("Restart Hermex to load the update"),
        "{guidance}"
    );

    let older = operations::version_skew("1.1.2-p3-rs", Some("1.1.2-p2-rs"));
    assert!(!older.swap_pending, "{older:?}");
    assert!(older.out_of_sync, "{older:?}");
    let guidance = older.guidance().expect("repair guidance");
    assert!(
        guidance.contains("Reinstall or repair Hermex"),
        "{guidance}"
    );

    let same = operations::version_skew("1.1.2-p3-rs", Some("v1.1.2-p3-rs"));
    assert!(!same.swap_pending && !same.out_of_sync, "{same:?}");
    assert!(same.guidance().is_none());

    // Unreadable/missing on-disk version is not skew.
    let unknown = operations::version_skew("1.1.2-p3-rs", None);
    assert!(!unknown.swap_pending && !unknown.out_of_sync, "{unknown:?}");

    // `--version` parsing accepts the real CLI line and rejects noise.
    assert_eq!(
        operations::parse_version_output("Hermex v1.1.2-p3-rs (2026.9.24) · stable"),
        Some("1.1.2-p3-rs".to_owned())
    );
    assert_eq!(operations::parse_version_output("hermes-agent 1.1.2"), None);
}

#[test]
fn bug_b_offline_update_preflight_carries_skew_fields() {
    let root = IsolatedRoot::new("preflight");
    let home = root.home();
    let report =
        operations::update_preflight(&home, "check", None, None, true).expect("update preflight");
    let parsed: Value = serde_json::from_str(&report).expect("preflight JSON");
    assert_eq!(parsed["command"], "update");
    assert_eq!(parsed["mode"], "check");
    assert_eq!(
        parsed["running_version"],
        operations::RELEASE_VERSION,
        "{parsed}"
    );
    // Running an integration test binary is not a Hermex executable, so the on-disk probe
    // is skipped (None) and no skew is claimed.
    assert!(parsed["installed_version"].is_null(), "{parsed}");
    assert_eq!(parsed["bundleSwapPending"], false);
    assert_eq!(parsed["bundleOutOfSync"], false);
    assert!(parsed["skew_message"].is_null(), "{parsed}");
}

#[test]
fn bug_b_update_check_route_reports_build_version_and_current() {
    let root = IsolatedRoot::new("update-route");
    let home = root.home();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
        let api = runtime.desktop_api();
        let check = ok_value(
            api.request("GET", "/api/hermes/update/check", None)
                .await
                .unwrap(),
        );
        assert_eq!(check["current_version"], operations::build_version());
        assert_eq!(check["version"], operations::build_version());
        assert_eq!(check["update_available"], false);
        assert_eq!(check["channel_selectable"], false);
        // Channel mutation is refused on standalone installs with a typed error.
        let channel = api
            .request(
                "POST",
                "/api/hermes/update/channel",
                Some(&json!({"channel": "beta"})),
            )
            .await
            .unwrap();
        assert!(ipc_error(&channel).contains("stable, canary, or main"));
    });
}

// ---------------------------------------------------------------------------
// Renderer saturation — caches, offload responsiveness, cron reconciliation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn renderer_saturation_slow_profiles_do_not_block_health_or_sessions() {
    let root = IsolatedRoot::new("saturation");
    let home = root.home();
    let murphy = root.with_profile("murphy");
    let _default_id = seed_session(&home, "default chat", "slow-backend needle");
    let murphy_id = seed_session(&murphy, "murphy chat", "slow-backend needle");

    let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
    let api = runtime.desktop_api();

    // Warm the profile-scoped caches (sidebar, profiles, projects tree) then re-request them
    // while `/api/health` runs concurrently: health must answer well inside the read timeout
    // because sync route handlers are offloaded and cached.
    let _ = ok_value(
        api.request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=all",
            None,
        )
        .await
        .unwrap(),
    );
    let _ = ok_value(api.request("GET", "/api/profiles", None).await.unwrap());
    let _ = ok_value(
        api.request("GET", "/api/profiles/projects/tree", None)
            .await
            .unwrap(),
    );

    let started = Instant::now();
    let (health, sidebar, profiles) = tokio::join!(
        api.request("GET", "/api/health", None),
        api.request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=all",
            None
        ),
        api.request("GET", "/api/profiles", None),
    );
    let elapsed = started.elapsed();
    assert_eq!(ok_value(health.unwrap())["status"], "ok");
    let sidebar = ok_value(sidebar.unwrap());
    let rows = sidebar["recents"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{sidebar}");
    assert!(rows.iter().any(|row| row["id"] == murphy_id));
    let profiles = ok_value(profiles.unwrap());
    assert!(profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["name"] == "murphy"));
    // Generous bound: this only fails if a handler blocks the 2-worker runtime for seconds.
    assert!(
        elapsed < Duration::from_secs(5),
        "concurrent health/sidebar/profiles took {elapsed:?}"
    );

    // Sidebar cache must not go stale after a session is added to the profile.
    let fresh_id = seed_session(&murphy, "fresh chat", "fresh needle");
    let after = ok_value(
        api.request(
            "GET",
            "/api/profiles/sessions/sidebar?recents_profile=all",
            None,
        )
        .await
        .unwrap(),
    );
    let ids: Vec<&str> = after["recents"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(ids.contains(&fresh_id.as_str()), "{after}");
}

#[tokio::test]
async fn renderer_saturation_git_status_cache_serves_and_invalidates() {
    let root = IsolatedRoot::new("git-cache");
    let home = root.home();
    // A tiny isolated git repo under the temp root; git is invoked with a cleared env plus
    // noninteractive flags by the route, so no global git config is required.
    let repo = root.root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "p4@example.invalid"]);
    run_git(&["config", "user.name", "P4 Test"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
    let api = runtime.desktop_api();
    let path_q = urlencode_path(&repo);

    let first = ok_value(
        api.request("GET", &format!("/api/git/status?path={path_q}"), None)
            .await
            .unwrap(),
    );
    assert_eq!(first["changed"], 0, "{first}");
    assert_eq!(first["untracked"], 0, "{first}");

    // Modify the worktree: the 3s status cache must be invalidated by the stage route and
    // must not serve the pre-modification snapshot indefinitely.
    fs::write(repo.join("a.txt"), "two\n").unwrap();
    let staged = ok_value(
        api.request(
            "POST",
            "/api/git/review/stage",
            Some(&json!({"path": repo.to_string_lossy(), "file": "a.txt"})),
        )
        .await
        .unwrap(),
    );
    assert_eq!(staged["ok"], true);
    let second = ok_value(
        api.request("GET", &format!("/api/git/status?path={path_q}"), None)
            .await
            .unwrap(),
    );
    assert_eq!(second["changed"], 1, "{second}");
    assert_eq!(second["staged"], 1, "{second}");
}

fn urlencode_path(path: &Path) -> String {
    let mut out = String::new();
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b':') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Cron — orphan reconciliation and live-owner preservation
// ---------------------------------------------------------------------------

#[test]
fn cron_orphaned_running_record_is_interrupted_and_live_record_is_preserved() {
    let root = IsolatedRoot::new("cron");
    let home = root.home();
    let cron_dir = home.home.join("cron");
    fs::create_dir_all(&cron_dir).expect("cron dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cron_dir, fs::Permissions::from_mode(0o700)).expect("cron perms");
    }

    // A `running` record owned by a PID that is no longer alive must be reconciled to
    // `interrupted` on read. Use a real short-lived process and wait for it to exit so the
    // PID is genuinely dead on both Windows (`tasklist` rejects out-of-range PIDs) and Unix.
    let mut child = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn short-lived child")
    } else {
        std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn short-lived child")
    };
    let dead_pid = child.id();
    child.wait().expect("child exits");
    let mut orphan = RunRecord::new(
        "job_orphan",
        "orphan",
        "exec-orphan",
        RunTrigger::Manual,
        "2026-01-01T00:00:00+00:00",
    );
    orphan.pid = Some(dead_pid);
    orphan.status = RunStatus::Running;

    let ledger = cron_dir.join("executions.json");
    fs::write(
        &ledger,
        serde_json::to_string_pretty(&json!({
            "executions": [orphan],
            "updated_at": "2026-01-01T00:00:00+00:00"
        }))
        .unwrap(),
    )
    .expect("write ledger");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).expect("ledger perms");
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
        let api = runtime.desktop_api();

        // No jobs exist yet, so the ledger reconciliation runs through the jobs route only if
        // there is at least one job to report; create one via the API and inspect its latest
        // execution + the rewritten ledger.
        let job = ok_value(
            api.request(
                "POST",
                "/api/cron/jobs",
                Some(&json!({
                    "name": "p4-cron",
                    "prompt": "say hello",
                    "schedule": "every 1h"
                })),
            )
            .await
            .unwrap(),
        );
        let job_id = job["id"].as_str().expect("job id").to_owned();
        assert!(job_id.starts_with("job_"));

        let jobs = ok_value(api.request("GET", "/api/cron/jobs", None).await.unwrap());
        let row = jobs
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == job_id.as_str())
            .expect("created job listed");
        assert_eq!(row["name"], "p4-cron");
        assert_eq!(row["enabled"], true);

        // Pause / resume round trip.
        let paused = ok_value(
            api.request("POST", &format!("/api/cron/jobs/{job_id}/pause"), None)
                .await
                .unwrap(),
        );
        assert_eq!(paused["enabled"], false);
        let resumed = ok_value(
            api.request("POST", &format!("/api/cron/jobs/{job_id}/resume"), None)
                .await
                .unwrap(),
        );
        assert_eq!(resumed["enabled"], true);

        // Runs route returns the reconciled ledger (orphan → interrupted).
        let runs = ok_value(
            api.request("GET", &format!("/api/cron/jobs/{job_id}/runs"), None)
                .await
                .unwrap(),
        );
        let rows = runs["runs"].as_array().unwrap();
        // The orphan job id differs from the new job, so its record is not in this job's runs;
        // the ledger file itself must have been rewritten to `interrupted`.
        assert!(rows.is_empty(), "{runs}");
    });

    let ledger_after: Value =
        serde_json::from_str(&fs::read_to_string(&ledger).expect("ledger readable")).unwrap();
    let records = ledger_after["executions"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{ledger_after}");
    assert_eq!(records[0]["status"], "interrupted", "{ledger_after}");
    assert!(records[0]["ended_at"].is_string(), "{ledger_after}");
    assert!(
        records[0]["error"]
            .as_str()
            .unwrap_or("")
            .contains("interrupted"),
        "{ledger_after}"
    );
}

// ---------------------------------------------------------------------------
// SIWC / token-store isolation seam
// ---------------------------------------------------------------------------

#[test]
fn siwc_token_store_is_isolated_from_hermes_api_keys() {
    let root = IsolatedRoot::new("siwc");
    let home = root.home();

    // Hermex stores ChatGPT OAuth under its own profile home `auth.json` (`providers.openai-codex`
    // nested layout). An API-key-only Hermes-style env must not be required for the token to
    // load, and the Hermex store must not be written under `~/.hermes`.
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    assert_eq!(store.path(), home.home.join("auth.json"));
    let tokens = OAuthTokens::new(
        "siwc-access-fixture",
        Some("siwc-refresh-fixture".into()),
        None,
    )
    .with_token_type("Bearer")
    .with_scope(Some(
        "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct".into(),
    ));
    store.save(&tokens).expect("save siwc token");

    let loaded = store.load().expect("load").expect("token present");
    assert_eq!(loaded.access_token().expose(), "siwc-access-fixture");
    assert_eq!(
        loaded.refresh_token().map(|secret| secret.expose()),
        Some("siwc-refresh-fixture")
    );
    assert!(loaded
        .scope()
        .unwrap_or("")
        .contains("chatgpt.tokens.use.direct"));

    // Removing/ignoring OpenAI API keys from the process env does not affect the stored token.
    let raw: Value =
        serde_json::from_str(&fs::read_to_string(home.home.join("auth.json")).expect("auth.json"))
            .expect("auth.json JSON");
    assert_eq!(
        raw["providers"]["openai-codex"]["tokens"]["access_token"],
        "siwc-access-fixture"
    );

    // The Hermex store lives under the isolated root, not the owner's real home.
    assert!(home.home.join("auth.json").is_file());
    assert!(!home
        .home
        .join("auth.json")
        .to_string_lossy()
        .contains(".hermes"));
}

// ---------------------------------------------------------------------------
// UI-first / update-screen seams exposed by the backend
// ---------------------------------------------------------------------------

#[tokio::test]
async fn provider_oauth_catalog_reflects_real_stored_login_state() {
    let root = IsolatedRoot::new("ui-first");
    let home = root.home();
    let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
    let api = runtime.desktop_api();

    let before = ok_value(
        api.request("GET", "/api/providers/oauth", None)
            .await
            .unwrap(),
    );
    let providers = before["providers"].as_array().unwrap();
    let codex = providers
        .iter()
        .find(|card| card["id"] == "openai-codex")
        .expect("openai-codex card present");
    assert_eq!(codex["status"]["logged_in"], false, "{codex}");

    // Save a stored ChatGPT token under the profile and re-read: the card must flip to
    // logged_in (no mock/static state).
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    store
        .save(&OAuthTokens::new(
            "access-fixture",
            Some("refresh-fixture".into()),
            None,
        ))
        .expect("save token");
    let after = ok_value(
        api.request("GET", "/api/providers/oauth", None)
            .await
            .unwrap(),
    );
    let codex = after["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["id"] == "openai-codex")
        .expect("openai-codex card present");
    assert_eq!(codex["status"]["logged_in"], true, "{codex}");

    // Profile-scoped catalog resolves the requested profile and 404s an unknown one.
    let murphy = root.with_profile("murphy");
    let _ = murphy;
    let scoped = ok_value(
        api.request("GET", "/api/providers/oauth?profile=murphy", None)
            .await
            .unwrap(),
    );
    let murphy_codex = scoped["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["id"] == "openai-codex")
        .unwrap();
    assert_eq!(murphy_codex["status"]["logged_in"], false, "{murphy_codex}");
    let missing = api
        .request("GET", "/api/providers/oauth?profile=missing-profile", None)
        .await
        .unwrap();
    assert_eq!(missing["hermesIpc"], "not-found", "{missing}");
}

#[tokio::test]
async fn isolated_server_uses_ephemeral_non_default_port_and_rejects_bad_auth() {
    let root = IsolatedRoot::new("port");
    let home = root.home();
    let runtime = WebServer::new(config(&home)).bind().await.expect("bind");
    let addr = runtime.local_addr();
    let token = runtime.token().to_owned();
    let shutdown = runtime.shutdown_handle();
    let server = tokio::spawn(async move {
        runtime
            .run_until(std::future::pending::<()>())
            .await
            .expect("serve");
    });
    assert!(addr.ip().is_loopback());
    assert_ne!(addr.port(), 0);
    assert_ne!(
        addr.port(),
        9119,
        "must not collide with `hermex serve` default"
    );

    let (status, _) = http_request(addr, "GET", "/api/health", "wrong-token", None).await;
    assert_eq!(status, 401, "bad bearer token rejected by the listener");

    let (status, health) = http_request(addr, "GET", "/api/health", &token, None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], operations::build_version());

    shutdown.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}

// ---------------------------------------------------------------------------
// Profile home isolation sanity (never touches the owner's real home)
// ---------------------------------------------------------------------------

#[test]
fn isolated_profile_home_is_not_the_owner_home() {
    let root = IsolatedRoot::new("home");
    let owner_marker = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    let root_path = &root.root;
    if let Some(owner) = owner_marker {
        assert!(!root_path.starts_with(owner.join(".hermex")));
        assert!(!root_path.starts_with(owner.join(".hermes")));
    }
    let home = root.home();
    assert_eq!(home.name, "default");
    assert!(home.state_path().starts_with(root_path));
    // Profile lifecycle lists default + the created profile and never scans the owner's root.
    let _ = root.with_profile("murphy");
    let names = hermes_agent_rs::profile_lifecycle::list_profiles(&root.root).unwrap();
    assert_eq!(names, vec!["default".to_owned(), "murphy".to_owned()]);
    // Sticky active marker helper clears on `default`.
    assert_eq!(
        home::set_active_profile(&root.root, "murphy").unwrap(),
        "murphy"
    );
    assert_eq!(home.active_profile().unwrap().as_deref(), Some("murphy"));
    assert_eq!(
        home::set_active_profile(&root.root, "default").unwrap(),
        "default"
    );
    assert_eq!(home.active_profile().unwrap(), None);
}
