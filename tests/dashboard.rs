//! Dashboard acceptance: typed panels, bounded rows, escaped server-rendered HTML, and the
//! authenticated routes. Every server binds `127.0.0.1:0`; clients are raw tokio sockets.

use hermes_agent_rs::dashboard::{
    all_panels, escape_html, panel, render_html, PanelData, PanelOptions, TimeDisplay,
    DEFAULT_PANEL_LIMIT, MAX_PANEL_LIMIT,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionStore, UsageRecord};
use hermes_agent_rs::web_server::{ShutdownToken, WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN: &str = "dashboard-test-token";

fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-dashboard-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    private_directory(&root);
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

#[cfg(unix)]
fn private_directory(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("private directory");
}

#[cfg(not(unix))]
fn private_directory(_path: &Path) {}

#[cfg(unix)]
fn private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private file");
}

#[cfg(not(unix))]
fn private_file(_path: &Path) {}

fn seed(home: &ProfileHome) {
    let store = SessionStore::open(home).expect("session store");
    store
        .create_session_with_id(
            "s-alpha",
            "default",
            "model-a",
            Some("Alpha <script>alert('x')</script>"),
            1_700_000_100,
        )
        .expect("alpha");
    store
        .create_session_with_id("s-beta", "default", "model-b", None, 1_700_000_200)
        .expect("beta");
    store
        .create_session_with_id(
            "s-gamma",
            "default",
            "model-c",
            Some("Gamma"),
            1_700_000_300,
        )
        .expect("gamma");
    store
        .append_messages_with_usage(
            "s-alpha",
            &[MessageInput::new("assistant", "hi", 1_700_000_110)],
            Some(&UsageRecord {
                prompt_tokens: 100,
                completion_tokens: 20,
                cached_tokens: 10,
                cost_usd: Some(0.5),
                ..UsageRecord::default()
            }),
        )
        .expect("alpha usage");
    store
        .record_usage(
            "s-beta",
            &UsageRecord {
                prompt_tokens: 1000,
                completion_tokens: 200,
                cost_usd: Some(0.25),
                ..UsageRecord::default()
            },
        )
        .expect("beta usage");
    store
        .end_session_at("s-beta", "completed", 1_700_000_400)
        .expect("end beta");

    let cron = home.home.join("cron");
    fs::create_dir_all(&cron).expect("cron dir");
    private_directory(&cron);
    let jobs = json!({
        "jobs": [
            {
                "id": "job-a",
                "name": "Late",
                "schedule": {"kind": "interval", "minutes": 60, "display": "every 60m"},
                "state": "scheduled",
                "enabled": true,
                "timezone": "UTC",
                "next_run_at": "2026-12-14T10:00:00+00:00",
                "last_run_at": "2026-12-14T08:00:00+00:00",
                "last_status": "ok"
            },
            {
                "id": "job-b",
                "name": "Early",
                "schedule": {"kind": "once", "run_at": "2026-12-14T09:00:00+00:00", "display": "once at 09:00"},
                "state": "paused",
                "enabled": false,
                "timezone": "UTC",
                "next_run_at": "2026-12-14T09:00:00+00:00"
            }
        ],
        "updated_at": "2026-12-14T08:00:00+00:00"
    });
    let jobs_path = cron.join("jobs.json");
    fs::write(&jobs_path, jobs.to_string()).expect("jobs");
    private_file(&jobs_path);
    let executions = json!({
        "executions": [{
            "job_id": "job-a",
            "job_name": "Late",
            "execution_id": "exec-1",
            "trigger": "schedule",
            "status": "ok",
            "started_at": "2026-12-14T08:00:00+00:00"
        }],
        "updated_at": "2026-12-14T08:01:00+00:00"
    });
    let executions_path = cron.join("executions.json");
    fs::write(&executions_path, executions.to_string()).expect("executions");
    private_file(&executions_path);

    let kanban = rusqlite::Connection::open(home.home.join("kanban.db")).expect("kanban db");
    kanban
        .execute_batch(
            "CREATE TABLE tasks (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL,
                 assignee TEXT, priority INTEGER DEFAULT 0, created_at INTEGER NOT NULL,
                 completed_at INTEGER, project_id TEXT
             );",
        )
        .expect("kanban schema");
    for (id, title, status, priority, completed) in [
        ("c-running", "Running card", "running", 5_i64, None),
        ("c-ready", "Ready card", "ready", 2, None),
        ("c-done", "Done card", "done", 0, Some(1_700_001_000_i64)),
        ("c-archived", "Archived card", "archived", 9, None),
    ] {
        kanban
            .execute(
                "INSERT INTO tasks (id, title, status, priority, created_at, completed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![id, title, status, priority, 1_700_000_000_i64, completed],
            )
            .expect("kanban card");
    }
    drop(kanban);

    let memories = home.home.join("memories");
    fs::create_dir_all(&memories).expect("memories dir");
    private_directory(&memories);
    fs::write(memories.join("MEMORY.md"), "alpha\n§\nbeta").expect("memory store");
    fs::write(memories.join("USER.md"), "gamma").expect("user store");

    fs::create_dir_all(home.root.join("profiles/other")).expect("other profile");
    private_directory(&home.root.join("profiles"));
    private_directory(&home.root.join("profiles/other"));

    fs::write(
        home.home.join("gateway.ready.json"),
        json!({"state": "ready", "instance_id": "gw-test"}).to_string(),
    )
    .expect("gateway readiness");
}

fn options(limit: usize) -> PanelOptions {
    PanelOptions {
        limit,
        now: 1_766_000_000,
        uptime_seconds: 3_661,
        time: TimeDisplay::Utc,
    }
}

fn find_row<'a>(panel: &'a PanelData, column: usize, value: &str) -> &'a [String] {
    panel
        .rows
        .iter()
        .find(|row| row[column] == value)
        .unwrap_or_else(|| panic!("row with column {column} == {value:?}"))
}

#[test]
fn panels_are_typed_rows_over_production_stores() {
    let (home, _root) = temp_home("panels");
    seed(&home);
    let options = options(DEFAULT_PANEL_LIMIT);

    let status = panel("status", &home, &options).unwrap().unwrap();
    assert_eq!(status.id, "status");
    assert_eq!(status.columns, ["field", "value"]);
    assert_eq!(status.total, 6);
    assert!(!status.truncated);
    assert_eq!(
        find_row(&status, 0, "version")[1],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(find_row(&status, 0, "profile")[1], "default");
    assert_eq!(find_row(&status, 0, "uptime")[1], "1h 1m 1s");
    assert_eq!(find_row(&status, 0, "timezone")[1], "UTC");
    assert_eq!(find_row(&status, 0, "gateway")[1], "ready");
    assert_eq!(find_row(&status, 0, "gateway instance")[1], "gw-test");

    let sessions = panel("sessions", &home, &options).unwrap().unwrap();
    assert_eq!(sessions.total, 3);
    assert!(!sessions.truncated);
    assert_eq!(sessions.rows[0][0], "s-gamma");
    assert_eq!(sessions.rows[0][6], "open");
    assert_eq!(sessions.rows[1][0], "s-beta");
    assert_eq!(sessions.rows[1][1], "(untitled)");
    assert_eq!(sessions.rows[1][6], "completed");
    assert_eq!(sessions.rows[2][0], "s-alpha");
    assert_eq!(sessions.rows[2][1], "Alpha <script>alert('x')</script>");
    assert_eq!(sessions.summary, "3 sessions · 1 messages");

    let usage = panel("usage", &home, &options).unwrap().unwrap();
    assert_eq!(usage.total, 2);
    assert_eq!(usage.rows[0][0], "s-beta");
    assert_eq!(usage.rows[0][6], "$0.25");
    assert_eq!(usage.rows[1][0], "s-alpha");
    assert_eq!(usage.rows[1][3], "90");
    assert_eq!(usage.rows[1][5], "120");
    assert_eq!(usage.rows[1][6], "$0.50");
    assert_eq!(usage.summary, "2 metered sessions · 1,320 tokens · $0.75");

    let cron = panel("cron", &home, &options).unwrap().unwrap();
    assert_eq!(cron.total, 2);
    assert_eq!(cron.rows[0][0], "job-b");
    assert_eq!(cron.rows[0][3], "paused");
    assert_eq!(cron.rows[0][4], "2026-12-14 09:00:00 UTC");
    assert_eq!(cron.rows[1][0], "job-a");
    assert_eq!(cron.rows[1][2], "every 60m");
    assert_eq!(cron.rows[1][4], "2026-12-14 10:00:00 UTC");
    assert_eq!(cron.rows[1][5], "2026-12-14 08:00:00 UTC");
    assert_eq!(cron.rows[1][6], "ok");
    assert_eq!(cron.summary, "2 jobs · 1 scheduled · 1 runs · times in UTC");

    let kanban = panel("kanban", &home, &options).unwrap().unwrap();
    assert_eq!(kanban.total, 3);
    assert_eq!(kanban.rows[0][1], "c-running");
    assert_eq!(kanban.rows[1][1], "c-ready");
    assert_eq!(kanban.rows[2][1], "c-done");
    assert_eq!(kanban.rows[2][7], "2023-11-14 22:30:00 UTC");
    assert_eq!(
        kanban.summary,
        "board default · 3 cards · done 1 · ready 1 · running 1"
    );

    let memory = panel("memory", &home, &options).unwrap().unwrap();
    assert_eq!(memory.total, 2);
    let memory_row = find_row(&memory, 0, "memory");
    assert_eq!(memory_row[1], "2");
    assert_eq!(memory_row[2], "12");
    assert_eq!(memory_row[3], "2,200");
    assert_eq!(memory_row[4], "1%");
    let user_row = find_row(&memory, 0, "user");
    assert_eq!(user_row[1], "1");
    assert_eq!(user_row[2], "5");
    assert_eq!(user_row[3], "1,375");
    assert_eq!(memory.summary, "3 entries · 17/3,575 chars (0%)");

    let profiles = panel("profiles", &home, &options).unwrap().unwrap();
    assert_eq!(profiles.total, 2);
    assert_eq!(profiles.rows[0][0], "default");
    assert_eq!(profiles.rows[0][1], "active");
    assert_eq!(profiles.rows[1][0], "other");
    assert_eq!(profiles.rows[1][1], "");
    assert_eq!(profiles.summary, "2 profiles · active default");
}

#[test]
fn every_panel_records_total_and_truncation() {
    let (home, _root) = temp_home("limits");
    seed(&home);
    let options = options(1);

    let sessions = panel("sessions", &home, &options).unwrap().unwrap();
    assert_eq!(sessions.rows.len(), 1);
    assert_eq!(sessions.total, 3);
    assert!(sessions.truncated);
    assert_eq!(sessions.limit, 1);
    assert_eq!(sessions.rows[0][0], "s-gamma");

    let usage = panel("usage", &home, &options).unwrap().unwrap();
    assert_eq!(usage.rows.len(), 1);
    assert_eq!(usage.total, 2);
    assert!(usage.truncated);

    let cron = panel("cron", &home, &options).unwrap().unwrap();
    assert_eq!(cron.rows.len(), 1);
    assert_eq!(cron.total, 2);
    assert!(cron.truncated);
    assert_eq!(cron.rows[0][0], "job-b");

    let kanban = panel("kanban", &home, &options).unwrap().unwrap();
    assert_eq!(kanban.rows.len(), 1);
    assert_eq!(kanban.total, 3);
    assert!(kanban.truncated);

    let memory = panel("memory", &home, &options).unwrap().unwrap();
    assert_eq!(memory.rows.len(), 1);
    assert_eq!(memory.total, 2);
    assert!(memory.truncated);

    let profiles = panel("profiles", &home, &options).unwrap().unwrap();
    assert_eq!(profiles.rows.len(), 1);
    assert_eq!(profiles.total, 2);
    assert!(profiles.truncated);
}

#[test]
fn empty_homes_render_empty_states_not_errors() {
    let (home, _root) = temp_home("empty");
    let options = options(DEFAULT_PANEL_LIMIT);
    let panels = all_panels(&home, &options).unwrap();
    let html = render_html("default", &panels, "2026-12-14 09:30:00 UTC");
    assert!(html.contains("No sessions recorded yet."));
    assert!(html.contains("No metered calls yet."));
    assert!(html.contains("No cron jobs configured."));
    assert!(html.contains("No kanban cards on board default."));
    assert_eq!(html.matches("<section class=\"panel\"").count(), 7);
}

#[test]
fn html_escapes_every_dynamic_value() {
    let panel = PanelData::new(
        "demo",
        "Demo <panel>",
        "summary & more".to_owned(),
        &["a<b", "c"],
        vec![vec![
            "<script>alert('x') & \"y\"</script>".to_owned(),
            "plain".to_owned(),
        ]],
        1,
        50,
        "none <here>",
    );
    let html = render_html("p&q", &[panel], "now 'quoted'");
    assert!(html.contains("<title>Hermes dashboard — p&amp;q</title>"));
    assert!(html.contains("Demo &lt;panel&gt;"));
    assert!(html.contains("summary &amp; more"));
    assert!(html.contains("<th scope=\"col\">a&lt;b</th>"));
    assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;) &amp; &quot;y&quot;&lt;/script&gt;"));
    assert!(!html.contains("<script>alert"));
    assert_eq!(escape_html("<&>\"'"), "&lt;&amp;&gt;&quot;&#39;");
}

#[test]
fn timestamps_render_in_the_requested_zone() {
    assert_eq!(TimeDisplay::Utc.label(), "UTC");
    assert_eq!(
        TimeDisplay::Utc.format_unix(1_700_000_000),
        "2023-11-14 22:13:20 UTC"
    );
    let named = TimeDisplay::Named(chrono_tz::Tz::America__New_York);
    assert_eq!(named.label(), "America/New_York");
    assert_eq!(named.format_unix(1_700_000_000), "2023-11-14 17:13:20 EST");
    assert_eq!(
        named.format_rfc3339("2023-11-14T22:13:20Z"),
        "2023-11-14 17:13:20 EST"
    );
    assert_eq!(named.format_rfc3339("not a timestamp"), "not a timestamp");
}

fn golden_panels() -> Vec<PanelData> {
    vec![
        PanelData::new(
            "sessions",
            "Sessions",
            "3 sessions · 2 messages".to_owned(),
            &["session", "title"],
            vec![
                vec!["s-1".to_owned(), "First session".to_owned()],
                vec!["s-2".to_owned(), "(untitled)".to_owned()],
            ],
            3,
            2,
            "No sessions recorded yet.",
        ),
        PanelData::new(
            "cron",
            "Cron",
            "No cron jobs configured.".to_owned(),
            &["job", "state"],
            Vec::new(),
            0,
            50,
            "No cron jobs configured.",
        ),
        PanelData::new(
            "memory",
            "Memory",
            "2 entries · 40/3,575 chars (1%)".to_owned(),
            &["store", "entries", "characters", "budget", "usage"],
            vec![
                vec![
                    "memory".to_owned(),
                    "1".to_owned(),
                    "40".to_owned(),
                    "2,200".to_owned(),
                    "2%".to_owned(),
                ],
                vec![
                    "user".to_owned(),
                    "1".to_owned(),
                    "0".to_owned(),
                    "1,375".to_owned(),
                    "0%".to_owned(),
                ],
            ],
            2,
            50,
            "No memory entries yet.",
        ),
    ]
}

#[test]
fn dashboard_html_matches_golden() {
    let html = render_html(
        "golden-profile",
        &golden_panels(),
        "2026-12-14 09:30:00 UTC",
    );
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/dashboard.html");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&golden, &html).expect("update golden");
    }
    assert_eq!(
        html.replace("\r\n", "\n"),
        include_str!("golden/dashboard.html").replace("\r\n", "\n")
    );
}

// --- server harness ---------------------------------------------------------

struct Harness {
    addr: SocketAddr,
    token: String,
    root: PathBuf,
    shutdown: ShutdownToken,
    join: tokio::task::JoinHandle<Result<(), hermes_agent_rs::error::AppError>>,
}

impl Harness {
    async fn start(home: ProfileHome) -> Self {
        let root = home.root.clone();
        let mut config = WebServerConfig::new(home);
        config.token = Some(TOKEN.to_owned());
        config.read_timeout = Duration::from_secs(5);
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

async fn request(addr: SocketAddr, path: &str, token: Option<&str>, head: bool) -> HttpResponse {
    let mut raw = format!(
        "{} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n",
        if head { "HEAD" } else { "GET" }
    );
    if let Some(token) = token {
        raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    raw.push_str("\r\n");
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    write_all(&mut stream, raw.as_bytes()).await;
    parse_response(&read_to_end(&mut stream).await)
}

#[tokio::test]
async fn dashboard_routes_are_authenticated_and_serve_panels() {
    let (home, _root) = temp_home("routes");
    seed(&home);
    let harness = Harness::start(home).await;
    let token = harness.token.clone();

    let status = request(harness.addr, "/api/dashboard/status", Some(&token), false).await;
    assert_eq!(status.status, 200);
    assert_eq!(
        status.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(status.header("cache-control"), Some("no-store"));
    let value = status.json();
    assert_eq!(value["id"], "status");
    assert_eq!(value["columns"][0], "field");
    assert_eq!(value["total"], 6);
    assert_eq!(value["truncated"], false);
    assert!(value["rows"].as_array().is_some_and(|rows| rows.len() == 6));

    let sessions = request(
        harness.addr,
        "/api/dashboard/sessions?limit=1",
        Some(&token),
        false,
    )
    .await;
    assert_eq!(sessions.status, 200);
    let value = sessions.json();
    assert_eq!(value["limit"], 1);
    assert_eq!(value["total"], 3);
    assert_eq!(value["truncated"], true);
    assert_eq!(value["rows"].as_array().unwrap().len(), 1);

    for bad in [
        "/api/dashboard/sessions?limit=0",
        "/api/dashboard/sessions?limit=501",
    ] {
        let response = request(harness.addr, bad, Some(&token), false).await;
        assert_eq!(response.status, 400, "{bad}");
    }
    let bad = request(
        harness.addr,
        "/api/dashboard/sessions?limit=nope",
        Some(&token),
        false,
    )
    .await;
    assert_eq!(bad.status, 400);

    let unknown = request(harness.addr, "/api/dashboard/nope", Some(&token), false).await;
    assert_eq!(unknown.status, 404);

    let page = request(harness.addr, "/dashboard", Some(&token), false).await;
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(page.header("cache-control"), Some("no-store"));
    assert!(page
        .header("content-security-policy")
        .expect("CSP")
        .contains("default-src 'none'"));
    let html = page.text();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("<title>Hermes dashboard — default</title>"));
    assert!(html.contains("<style>"));
    assert!(!html.contains("<script"));
    assert!(html.contains("Alpha &lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
    assert_eq!(html.matches("<section class=\"panel\"").count(), 7);

    let limited = request(harness.addr, "/dashboard?limit=1", Some(&token), false).await;
    assert_eq!(limited.status, 200);
    assert!(limited.text().contains("Showing 1 of 3 rows (limit 1)."));

    let head = request(harness.addr, "/dashboard", Some(&token), true).await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(
        head.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let missing = request(harness.addr, "/dashboard", None, false).await;
    assert_eq!(missing.status, 401);
    assert!(missing.header("www-authenticate").is_some());
    assert!(missing.text().contains("unauthorized"));

    let missing_panel = request(harness.addr, "/api/dashboard/status", None, false).await;
    assert_eq!(missing_panel.status, 401);

    let wrong = request(harness.addr, "/dashboard", Some("wrong"), false).await;
    assert_eq!(wrong.status, 401);

    let post = request_raw(
        harness.addr,
        "POST /dashboard HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer dashboard-test-token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(post.status, 405);
    assert_eq!(post.header("allow"), Some("GET, HEAD"));

    harness.stop().await;
}

async fn request_raw(addr: SocketAddr, raw: &str) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    write_all(&mut stream, raw.as_bytes()).await;
    parse_response(&read_to_end(&mut stream).await)
}

#[test]
fn panel_limit_bounds_are_reported() {
    assert_eq!(DEFAULT_PANEL_LIMIT, 50);
    assert_eq!(MAX_PANEL_LIMIT, 500);
    let clamped = PanelOptions::new().with_limit(10_000);
    assert_eq!(clamped.limit, MAX_PANEL_LIMIT);
    let clamped = PanelOptions::new().with_limit(0);
    assert_eq!(clamped.limit, 1);
}
