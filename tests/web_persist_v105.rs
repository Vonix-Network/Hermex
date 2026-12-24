//! v1.0.5 web-persist lane acceptance: report export routes, bundle safety and
//! persistence sessions-list revision journal.

use hermes_agent_rs::bundle_migration::{
    assess_downgrade_risk, bootstrap_stamp_matches, compare_versions, inspect_git_state,
    read_install_stamp, read_state_db_schema_version, SourceGitState,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::web_server::{ShutdownToken, WebServer, WebServerConfig};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;

static COUNTER: AtomicUsize = AtomicUsize::new(0);
const READ_TIMEOUT: Duration = Duration::from_secs(10);

const APPROVED: &str = "# Review\n\nHandling time fell 32%.[1] See the [plan](https://example.org/plan).\n\n| Metric | Value |\n| --- | --- |\n| Handling time | -32% [1] |\n\n## Sources\n\n[1] https://example.com/pilot — Pilot results\n";

fn temp_root(label: &str) -> (ProfileHome, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-web-persist-v105-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("profile home");
    home.ensure().expect("ensure home");
    (home, root)
}

struct Harness {
    addr: SocketAddr,
    token: String,
    root: PathBuf,
    shutdown: ShutdownToken,
    join: tokio::task::JoinHandle<Result<(), hermes_agent_rs::error::AppError>>,
}

impl Harness {
    async fn start(home: &ProfileHome) -> Self {
        let mut config = WebServerConfig::new(home.clone());
        config.read_timeout = Duration::from_secs(5);
        config.turn_timeout = Duration::from_secs(20);
        let root = config.profile.root.clone();
        let server = WebServer::new(config);
        let token = server.token().to_owned();
        let runtime = server.bind().await.expect("bind");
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

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON response")
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send(addr: SocketAddr, raw: Vec<u8>) -> HttpResponse {
    let stream = TcpStream::connect(addr).await.expect("connect");
    let mut written = 0;
    while written < raw.len() {
        timeout(READ_TIMEOUT, stream.writable())
            .await
            .expect("write timeout")
            .expect("writable");
        match stream.try_write(&raw[written..]) {
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => panic!("write failed: {error}"),
        }
    }
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        timeout(READ_TIMEOUT, stream.readable())
            .await
            .expect("read timeout")
            .expect("readable");
        match stream.try_read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionReset
                    || error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(error) => panic!("read failed: {error}"),
        }
    }
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    let head = std::str::from_utf8(&bytes[..split]).expect("head utf8");
    let status = head
        .split("\r\n")
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("status");
    HttpResponse {
        status,
        body: bytes[split + 4..].to_vec(),
    }
}

fn get(path: &str, token: &str) -> Vec<u8> {
    format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn post_json(path: &str, token: &str, value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).expect("json");
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    request
}

fn report_file(root: &Path) -> PathBuf {
    let directory = root.join("reports");
    fs::create_dir_all(&directory).expect("reports dir");
    let path = directory.join("review.md");
    fs::write(&path, APPROVED.replace("32%", "30%")).expect("report");
    path
}

#[tokio::test]
async fn report_preflight_export_manifest_and_retry_are_distinct() {
    let (home, root) = temp_root("report-ok");
    let harness = Harness::start(&home).await;
    let report = report_file(&root);
    let preflight = send(
        harness.addr,
        get(
            &format!("/api/fs/export-report/preflight?path={}", report.display()),
            &harness.token,
        ),
    )
    .await;
    assert_eq!(preflight.status, 200, "{}", preflight.text());
    let formats = preflight.json()["formats"].clone();
    assert_eq!(formats["md"], json!({"available": true}));
    assert_eq!(
        formats["docx"],
        json!({"available": false, "reason": "documents_env_missing"})
    );
    assert_eq!(formats["pdf"], formats["docx"]);
    let response = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": APPROVED}),
        ),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.text());
    let body = response.json();
    let out = report.parent().unwrap().join("review-export");
    assert_eq!(
        PathBuf::from(body["out_dir"].as_str().expect("out_dir string")),
        fs::canonicalize(&out).expect("canonical export folder")
    );
    assert_eq!(
        fs::read_to_string(out.join("review.md")).expect("exported md"),
        APPROVED
    );
    assert_eq!(body["formats"]["docx"]["reason"], "documents_env_missing");
    assert!(!out.join("review.docx").exists());
    assert!(body["outputs"]["md"]["verified"].as_bool().unwrap());
    let record: Value =
        serde_json::from_slice(&fs::read(out.join("review.export.json")).expect("manifest"))
            .expect("manifest json");
    assert_eq!(record["outputs"]["md"]["path"], "review.md");
    let source_parent =
        fs::canonicalize(report.parent().unwrap()).expect("canonical source parent");
    assert!(!serde_json::to_string(&record)
        .unwrap()
        .contains(&source_parent.to_string_lossy().to_string()));
    let leftover = fs::read_dir(report.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".hermes-export-")
        });
    assert!(!leftover);

    // Retry never overwrites the previous delivery.
    let retry = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": "# Updated", "formats": ["md"]}),
        ),
    )
    .await;
    assert_eq!(retry.status, 200, "{}", retry.text());
    let retry_body = retry.json();
    assert_ne!(retry_body["out_dir"], body["out_dir"]);
    let copy = PathBuf::from(retry_body["outputs"]["md"]["path"].as_str().unwrap());
    assert_eq!(
        copy.parent().unwrap(),
        Path::new(retry_body["out_dir"].as_str().unwrap())
    );
    assert_eq!(fs::read_to_string(copy).unwrap(), "# Updated");
    harness.stop().await;
}

#[tokio::test]
async fn dangling_citations_are_refused_without_creating_a_folder() {
    let (home, root) = temp_root("dangling");
    let harness = Harness::start(&home).await;
    let report = report_file(&root);
    for dangling in [
        APPROVED.replace("fell 32%.[1]", "fell 32%.[2]"),
        "Finding [^1].\n\n[^1]: https://example.org/study — Pilot\n\nLimits:\n\n> Excludes rollout costs [37].".to_owned(),
    ] {
        let response = send(
            harness.addr,
            post_json(
                "/api/fs/export-report",
                &harness.token,
                &json!({"path": report, "content": dangling}),
            ),
        )
        .await;
        assert_eq!(response.status, 422, "{}", response.text());
        assert!(
            response.text().contains("citations without a Sources entry"),
            "{}",
            response.text()
        );
        assert!(fs::read_dir(report.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .all(|entry| !entry.file_name().to_string_lossy().starts_with("review-export")));
    }
    harness.stop().await;
}

#[tokio::test]
async fn manifest_symlink_is_refused_before_any_output_is_written() {
    let (home, root) = temp_root("manifest-symlink");
    let harness = Harness::start(&home).await;
    let report = report_file(&root);
    let secret = report.parent().unwrap().join(".env");
    fs::write(&secret, "OPENAI_API_KEY=sk-test\n").unwrap();
    let out = report.parent().unwrap().join("review-export");
    fs::create_dir(&out).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, out.join("review.export.json")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&secret, out.join("review.export.json")).unwrap();
    let response = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": APPROVED}),
        ),
    )
    .await;
    assert_eq!(response.status, 403, "{}", response.text());
    assert_eq!(
        fs::read_to_string(&secret).unwrap(),
        "OPENAI_API_KEY=sk-test\n"
    );
    assert!(!out.join("review.md").exists());
    harness.stop().await;
}

#[tokio::test]
async fn unknown_format_and_unavailable_formats_are_refused_before_writing() {
    let (home, root) = temp_root("formats");
    let harness = Harness::start(&home).await;
    let report = report_file(&root);
    let unknown = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": APPROVED, "formats": ["odt"]}),
        ),
    )
    .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert!(!report.parent().unwrap().join("review-export").exists());
    let unavailable = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": APPROVED, "formats": ["pdf"]}),
        ),
    )
    .await;
    assert_eq!(unavailable.status, 422, "{}", unavailable.text());
    assert!(
        unavailable.text().contains("documents"),
        "{}",
        unavailable.text()
    );
    assert!(!report.parent().unwrap().join("review-export").exists());
    harness.stop().await;
}

#[tokio::test]
async fn image_linked_to_secret_and_invalid_chart_are_refused() {
    let (home, root) = temp_root("images");
    let harness = Harness::start(&home).await;
    let report = report_file(&root);
    let secret = report.parent().unwrap().join(".env");
    fs::write(&secret, "SYNTHETIC_TOKEN=not-a-real-value\n").unwrap();
    let chart = report.parent().unwrap().join("chart.png");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, &chart).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&secret, &chart).unwrap();
    let content = APPROVED.replace("## Sources", "![chart](chart.png)\n\n## Sources");
    let response = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": content}),
        ),
    )
    .await;
    assert!(
        response.status == 403 || response.status == 422,
        "{}",
        response.text()
    );
    assert!(!report.parent().unwrap().join("review-export").exists());
    fs::remove_file(&chart).unwrap();
    fs::write(&chart, b"not a real PNG").unwrap();
    let invalid = send(
        harness.addr,
        post_json(
            "/api/fs/export-report",
            &harness.token,
            &json!({"path": report, "content": "![chart](chart.png)"}),
        ),
    )
    .await;
    assert_eq!(invalid.status, 422, "{}", invalid.text());
    assert!(invalid.text().contains("PNG"), "{}", invalid.text());
    assert!(!report.parent().unwrap().join("review-export").exists());
    harness.stop().await;
}

#[test]
fn persistence_revision_journal_migration_and_cursor() {
    let (home, root) = temp_root("persistence");
    {
        let store = SessionStore::open(&home).expect("open v7");
        assert_eq!(store.session_projection_revision().unwrap(), Some((0, 0)));
        assert_eq!(store.journaled_session_ids(0, 0).unwrap(), Some(vec![]));
        store
            .create_session_with_id("s1", "default", "model", Some("one"), 100)
            .unwrap();
        store
            .create_session_with_id("s2", "default", "model", Some("two"), 110)
            .unwrap();
        let (revision, journal_rows) = store.session_projection_revision().unwrap().unwrap();
        assert!(
            revision >= 2 && journal_rows >= 2,
            "{revision} {journal_rows}"
        );
        let changes = store.journaled_session_ids(0, revision).unwrap().unwrap();
        assert!(changes.contains(&"s1".to_owned()) && changes.contains(&"s2".to_owned()));
        assert_eq!(store.journaled_session_ids(0, revision + 1).unwrap(), None);
        store.delete_session("s2").unwrap();
        let (after_delete, _) = store.session_projection_revision().unwrap().unwrap();
        assert!(after_delete > revision);
        let deleted = store
            .journaled_session_ids(revision, after_delete)
            .unwrap()
            .unwrap();
        assert!(deleted.contains(&"s2".to_owned()));
    }
    // Roll the profile back to a v6 store (archived, no journal) and reopen: migration adds v7 state.
    let db_path = home.home.join("state.db");
    {
        let connection = Connection::open(&db_path).unwrap();
        for trigger in [
            "sessions_list_revision_insert",
            "sessions_list_revision_update",
            "sessions_list_revision_delete",
        ] {
            connection
                .execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger};"))
                .unwrap();
        }
        connection
            .execute_batch(
                "DROP TABLE IF EXISTS sessions_change_journal; DROP TABLE IF EXISTS state_meta;",
            )
            .unwrap();
        connection
            .execute("UPDATE schema_version SET version = 6", [])
            .unwrap();
        connection
            .execute_batch("PRAGMA user_version = 6;")
            .unwrap();
    }
    let reopened = SessionStore::open(&home).expect("migrate v6 -> v7");
    assert_eq!(
        reopened.session_projection_revision().unwrap(),
        Some((0, 0))
    );
    let connection = Connection::open(&db_path).unwrap();
    let version: i64 = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 7);
    let trigger_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(trigger_count, 3);
    let _ = root;
}

#[test]
fn bundle_downgrade_risk_bootstrap_and_schema_probes() {
    assert_eq!(compare_versions(Some("1.0.5"), Some("1.0.4")), Some(1));
    assert_eq!(
        compare_versions(Some("1.0.5-rc.1"), Some("1.0.5")),
        Some(-1)
    );
    let (home, root) = temp_root("bundle-risk");
    let hermes_home = home.home.clone();
    let state_db = home.state_path();

    // A corrupt / unreadable database is reported as unavailable, not ignored.
    let bad_risk = assess_downgrade_risk(
        None,
        &hermes_home,
        None,
        Some("1.0.5"),
        None,
        None,
        Some(7),
        None,
    );
    assert!(bad_risk.compatible());
    drop(fs::write(&state_db, b"not sqlite"));
    let unavailable = assess_downgrade_risk(
        None,
        &hermes_home,
        None,
        Some("1.0.5"),
        None,
        None,
        Some(7),
        None,
    );
    assert!(unavailable
        .reasons
        .contains(&"state_db_schema_unavailable".to_owned()));
    assert!(!unavailable.compatible());
    fs::remove_file(&state_db).unwrap();

    // Newer source database schema blocks switching with the exact warning.
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version(version INTEGER); INSERT INTO schema_version VALUES (8);",
        )
        .unwrap();
    drop(connection);
    assert_eq!(read_state_db_schema_version(&state_db).unwrap(), Some(8));
    let risk = assess_downgrade_risk(
        None,
        &hermes_home,
        None,
        Some("1.0.5"),
        None,
        None,
        Some(7),
        None,
    );
    assert!(risk.schema_newer);
    assert!(risk.reasons.contains(&"state_db_schema_newer".to_owned()));
    let warning = risk.warning.as_ref().expect("schema warning");
    assert!(warning.contains("database schema v8"), "{warning}");
    assert!(warning.contains("schema v7"), "{warning}");
    assert!(!risk.compatible());

    // Source version newer than the bundle.
    let source = SourceGitState {
        is_git_repo: false,
        is_worktree: false,
        is_clean: false,
        has_unpushed_commits: false,
        origin_url: None,
        is_official_origin: false,
        branch: None,
        commit: None,
        commit_date: None,
        version: Some("1.0.6".to_owned()),
        is_default_managed_path: false,
        safe_to_delete: false,
        keep_reasons: vec![],
        safe_to_switch: false,
    };
    let no_db_risk = assess_downgrade_risk(
        None,
        &root.join("no-profiles"),
        Some(&source),
        Some("1.0.5"),
        None,
        None,
        Some(7),
        None,
    );
    assert!(no_db_risk.newer_than_bundle);
    assert!(no_db_risk
        .reasons
        .contains(&"source_version_newer".to_owned()));
    assert!(!no_db_risk.compatible());

    // Non-git source is refused for switch; installer bootstrap stamp is strict.
    let source_root = root.join("checkout");
    fs::create_dir_all(&source_root).unwrap();
    let state = inspect_git_state(&source_root, &home.home, None);
    assert!(!state.is_git_repo);
    assert!(!state.safe_to_switch && !state.safe_to_delete);
    let resources = root.join("resources");
    fs::create_dir_all(&resources).unwrap();
    fs::write(
        resources.join("install-stamp.json"),
        json!({
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "dirty": false,
            "source": "local",
            "distribution": "desktop-app",
            "payload": "bootstrap",
            "updateMechanism": "self"
        })
        .to_string(),
    )
    .unwrap();
    assert!(read_install_stamp(&resources).is_some());
    let commit = "0123456789abcdef0123456789abcdef01234567";
    assert!(bootstrap_stamp_matches(&root, &resources, commit));
    assert!(!bootstrap_stamp_matches(&resources, &resources, commit)); // root copy must be `git`
}
