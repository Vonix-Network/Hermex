//! Remaining desktop/theme/file-browser/git/oauth surface (L12-04..07, L16-12).
//!
//! HTTP tests bind `127.0.0.1:0` and speak raw HTTP/1.1 so headers and status
//! lines are pinned directly. No process-global environment is mutated.

use hermes_agent_rs::cli::DesktopArgs;
use hermes_agent_rs::dashboard_themes;
use hermes_agent_rs::desktop;
use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::skin;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use hermes_agent_rs::web_server::{ShutdownToken, WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
const READ_TIMEOUT: Duration = Duration::from_secs(10);

fn unique_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-desktop-remaining-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp root");
    }
    root
}

fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
    let root = unique_root(label);
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

// --- desktop helpers (L12-04) -----------------------------------------------

fn desktop_args() -> DesktopArgs {
    DesktopArgs {
        source: false,
        build_only: false,
        fake_boot: false,
        ignore_existing: false,
        hermes_root: None,
        cwd: None,
        skip_build: false,
        local: false,
        force_build: false,
        setup_tcc_identity: false,
        identity: "Hermes Local Signing".to_owned(),
        install_apparmor_profile: false,
        close_preview: false,
    }
}

#[test]
fn desktop_window_state_matching_work_area_and_fullscreen_recovery() {
    use desktop::{DisplayInfo, Rectangle, WindowSizeMode, WorkArea};

    let primary = WorkArea {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1040.0,
    };
    let secondary = WorkArea {
        x: 1920.0,
        y: 0.0,
        width: 1280.0,
        height: 984.0,
    };
    let displays = vec![
        DisplayInfo {
            work_area: primary,
            bounds: Some(WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            }),
        },
        DisplayInfo {
            work_area: secondary,
            bounds: None,
        },
    ];

    // A 47px sliver is rejected; 48px is enough. Largest overlap wins.
    let sliver = Rectangle {
        x: -753.0,
        y: 100.0,
        width: 800.0,
        height: 600.0,
    };
    assert_eq!(desktop::matching_work_area(sliver, &displays, 48.0), None);
    let visible = Rectangle {
        x: -752.0,
        y: 100.0,
        width: 800.0,
        height: 600.0,
    };
    assert_eq!(
        desktop::matching_work_area(visible, &displays, 48.0),
        Some(primary)
    );
    let mostly_secondary = Rectangle {
        x: 2000.0,
        y: 0.0,
        width: 900.0,
        height: 700.0,
    };
    assert_eq!(
        desktop::matching_work_area(mostly_secondary, &displays, 48.0),
        Some(secondary)
    );
    assert_eq!(desktop::matching_work_area(sliver, &[], 48.0), None);

    // Onboarding sizing clamps against a small work area instead of overflowing.
    let tiny = WorkArea {
        x: 0.0,
        y: 0.0,
        width: 700.0,
        height: 500.0,
    };
    assert_eq!(
        desktop::window_size(WindowSizeMode::Onboarding, tiny),
        (700.0, 500.0)
    );
    let large = WorkArea {
        x: 0.0,
        y: 0.0,
        width: 3840.0,
        height: 2100.0,
    };
    assert_eq!(
        desktop::window_size(WindowSizeMode::Normal, large),
        (1760.0, 1100.0)
    );

    // Persisted fullscreen-sized normal bounds recover at 80% of the work area.
    let state = desktop::sanitize_window_state(&json!({
        "width": 1920.0, "height": 1040.0, "x": 0.0, "y": 0.0,
        "boundsCapturedFullScreen": true
    }))
    .unwrap();
    assert!(state.bounds_captured_fullscreen);
    assert!(!state.is_maximized);
    assert_eq!(
        desktop::stale_fullscreen_work_area(&state, &displays),
        Some(primary)
    );
    let options = desktop::compute_window_options(&state, &displays, "win32");
    assert_eq!(options["width"], json!(1536.0));
    assert_eq!(options["height"], json!(832.0));
    assert!(options.get("x").is_none());
    assert!(options.get("y").is_none());
    // Non-Windows keeps the saved size (recovery is win32-only in the oracle).
    let linux_options = desktop::compute_window_options(&state, &displays, "linux");
    assert_eq!(linux_options["width"], json!(1920.0));
    assert_eq!(linux_options["height"], json!(1040.0));

    // A maximized window keeps its maximized flag and never triggers recovery.
    let maximized = desktop::sanitize_window_state(&json!({
        "width": 1920.0, "height": 1040.0, "x": 0.0, "y": 0.0, "isMaximized": true
    }))
    .unwrap();
    assert_eq!(
        desktop::stale_fullscreen_work_area(&maximized, &displays),
        None
    );
    let maximized_options = desktop::compute_window_options(&maximized, &displays, "win32");
    assert!(maximized_options.get("isMaximized").is_none());
    assert_eq!(maximized_options["width"], json!(1920.0));
    assert_eq!(maximized_options["height"], json!(1040.0));
}

#[test]
fn desktop_launch_env_and_deep_link_registration_match_contract() {
    use desktop::{deep_link_registration_args, desktop_launch_env, extract_deep_link};

    let mut args = desktop_args();
    args.fake_boot = true;
    args.ignore_existing = true;
    args.hermes_root = Some("/tmp/hermes-root".to_owned());
    let config = json!({
        "desktop": {
            "disable_gpu": true,
            "ozone_platform_hint": "Wayland",
            "renderer_accessibility": false
        }
    });
    // Explicit environment wins over config values; launch flags still write.
    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("HERMES_DESKTOP_DISABLE_GPU".to_owned(), "0".to_owned()),
        ("ELECTRON_OZONE_PLATFORM_HINT".to_owned(), "x11".to_owned()),
    ];
    let env = desktop_launch_env(&args, &config, &base);
    let get = |key: &str| {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(get("PATH"), Some("/usr/bin"));
    assert_eq!(get("HERMES_DESKTOP_BOOT_FAKE"), Some("1"));
    assert_eq!(get("HERMES_DESKTOP_IGNORE_EXISTING"), Some("1"));
    assert_eq!(get("HERMES_DESKTOP_DISABLE_GPU"), Some("0"));
    assert_eq!(get("ELECTRON_OZONE_PLATFORM_HINT"), Some("x11"));
    assert_eq!(get("HERMES_DESKTOP_RENDERER_ACCESSIBILITY"), Some("0"));
    assert!(get("HERMES_DESKTOP_CWD").is_some());
    let root = get("HERMES_DESKTOP_HERMES_ROOT").expect("root env");
    assert!(root.ends_with("hermes-root"), "root env: {root}");

    // Config applies when the caller did not already provide the variable.
    let env = desktop_launch_env(&desktop_args(), &config, &[]);
    let get = |key: &str| {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(get("HERMES_DESKTOP_DISABLE_GPU"), Some("1"));
    assert_eq!(get("ELECTRON_OZONE_PLATFORM_HINT"), Some("wayland"));
    assert_eq!(get("HERMES_DESKTOP_RENDERER_ACCESSIBILITY"), Some("0"));

    // Accessibility stays default-on, so no env var is emitted for it.
    let env = desktop_launch_env(&desktop_args(), &json!({}), &[]);
    assert!(env
        .iter()
        .all(|(name, _)| name != "HERMES_DESKTOP_RENDERER_ACCESSIBILITY"));

    let schemes = vec!["hermes".to_owned(), "hermes-dev".to_owned()];
    let argv = vec!["/usr/bin/hermes".to_owned(), "hermes://launch".to_owned()];
    assert_eq!(
        extract_deep_link(&argv, &schemes).as_deref(),
        Some("hermes://launch")
    );
    let registrations =
        deep_link_registration_args(&schemes, true, &argv, |path| format!("<resolved:{path}>"));
    assert_eq!(registrations.len(), 2);
    assert_eq!(registrations[0].0, "hermes");
    assert_eq!(registrations[0].1, vec!["<resolved:hermes://launch>"]);
    let without_default =
        deep_link_registration_args(&schemes, false, &argv, |path| path.to_owned());
    assert_eq!(without_default[0].1, Vec::<String>::new());
}

#[test]
fn desktop_preview_bridge_absent_host_fails_closed() {
    let (home, root) = temp_home("preview-absent");
    let state_dir = home.home.join("desktop-bridge");
    fs::create_dir_all(&state_dir).unwrap();
    let runtime = ToolRuntime::production_for_home(home);
    let outcome = runtime.dispatch(DispatchRequest::new(
        "drive_preview",
        &json!({"action": "elements"}).to_string(),
    ));
    assert!(
        outcome.content.contains("unsupported_host"),
        "missing host must fail closed: {}",
        outcome.content
    );
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn desktop_preview_bridge_relays_host_socket_call() {
    // Unix socket paths cap at SUN_LEN (~108 bytes), so keep this root under /tmp.
    let root = PathBuf::from(format!(
        "/tmp/hr-{}-b-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    let state_dir = home.home.join("desktop-bridge");
    fs::create_dir_all(&state_dir).unwrap();
    let socket = state_dir.join("host.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind fake host");
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let captured_thread = captured.clone();
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                    captured_thread.lock().unwrap().push(value);
                }
                let mut stream = stream;
                let _ = stream.write_all(b"{\"elements\":[{\"ref\":\"btn-sign-in\"}]}\n");
            }
        }
    });

    let runtime = ToolRuntime::production_for_home(home.clone());
    let outcome = runtime.dispatch(DispatchRequest::new(
        "drive_preview",
        &json!({"action": "elements"}).to_string(),
    ));
    server.join().expect("fake host thread");
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "drive_preview over host socket: {}",
        outcome.content
    );
    let out: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    assert_eq!(out["elements"][0]["ref"], json!("btn-sign-in"));
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["tool"], json!("drive_preview"));
    assert_eq!(requests[0]["arguments"]["action"], json!("elements"));

    // Removing the host socket fails closed with unsupported_host, never faking success.
    drop(requests);
    let _ = fs::remove_file(&socket);
    let outcome = runtime.dispatch(DispatchRequest::new(
        "drive_preview",
        &json!({"action": "elements"}).to_string(),
    ));
    assert!(
        outcome.content.contains("unsupported_host"),
        "missing host must fail closed: {}",
        outcome.content
    );
    let _ = fs::remove_dir_all(&root);
}

// --- themes and skins (L12-06) ----------------------------------------------

#[test]
fn skins_list_order_user_dedupe_and_load_merge() {
    let home = unique_root("skins");
    let skins = home.join("skins");
    fs::create_dir_all(&skins).unwrap();
    fs::write(
        skins.join("zz.yaml"),
        "name: zz\ndescription: last\ncolors:\n  primary: '#010203'\n",
    )
    .unwrap();
    fs::write(skins.join("aa.yaml"), "name: aa\ndescription: first\n").unwrap();
    fs::write(skins.join("dup1.yaml"), "name: dup\ndescription: one\n").unwrap();
    fs::write(skins.join("dup2.yaml"), "name: dup\ndescription: two\n").unwrap();
    // User skins never shadow built-ins.
    fs::write(skins.join("ares.yaml"), "name: ares\ndescription: fake\n").unwrap();
    fs::write(skins.join("broken.yaml"), "- not\n- a mapping\n").unwrap();

    let listed = skin::list_skins(&home);
    let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "default",
            "ares",
            "mono",
            "slate",
            "daylight",
            "warm-lightmode",
            "poseidon",
            "sisyphus",
            "charizard",
            "aa",
            "dup",
            "zz"
        ],
        "builtin order then sorted user files with first-wins dedupe"
    );
    assert_eq!(
        listed
            .iter()
            .find(|entry| entry.name == "dup")
            .unwrap()
            .description,
        "one"
    );
    assert_eq!(
        listed
            .iter()
            .find(|entry| entry.name == "ares")
            .unwrap()
            .source,
        "builtin"
    );

    // Loading a user skin merges over the default builtin and reads customCSS stripped.
    fs::write(
        skins.join("custom.yaml"),
        "name: custom\ndescription: '  custom look  '\ncolors:\n  primary: '#123456'\ncustomCSS: '  body { color: red; }  '\n",
    )
    .unwrap();
    let loaded = skin::load_skin(&home, "custom");
    assert_eq!(loaded.name, "custom");
    assert_eq!(loaded.description, "  custom look  ");
    assert_eq!(loaded.colors.get("primary"), Some(&json!("#123456")));
    let default = skin::load_skin(&home, "default");
    assert!(loaded.colors.get("ui_accent") == default.colors.get("ui_accent"));
    assert!(loaded.colors.len() > default.colors.len());
    assert_eq!(loaded.custom_css, "body { color: red; }");
    // Unknown skin name falls back to the default config.
    let missing = skin::load_skin(&home, "does-not-exist");
    assert_eq!(missing.name, "default");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn dashboard_themes_discovery_and_font_roundtrip() {
    let (home, root) = temp_home("themes");
    let launch_home = root.join("launch-home");
    let themes_dir = launch_home.join("dashboard-themes");
    fs::create_dir_all(&themes_dir).unwrap();

    fs::write(
        themes_dir.join("ocean.yaml"),
        "name: ocean\nlabel: Ocean\npalette:\n  background:\n    hex: '#001122'\n",
    )
    .unwrap();
    // Duplicate name later in sort order is skipped; builtin shadow is skipped.
    fs::write(
        themes_dir.join("zz-ocean.yaml"),
        "name: ocean\nlabel: Copy\n",
    )
    .unwrap();
    fs::write(
        themes_dir.join("builtin-shadow.yaml"),
        "name: default\nlabel: Shadow\n",
    )
    .unwrap();
    fs::write(themes_dir.join("bad.yaml"), "palette: [oops\n").unwrap();

    let response = dashboard_themes::themes_response(&home, &launch_home);
    assert_eq!(response["active"], json!("default"));
    assert_eq!(response["themes"].as_array().unwrap().len(), 9);
    let ocean = response["themes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|theme| theme["name"] == json!("ocean"))
        .expect("user theme listed");
    assert_eq!(ocean["label"], json!("Ocean"));
    assert_eq!(
        ocean["definition"]["palette"]["background"]["hex"],
        json!("#001122")
    );

    let updated = dashboard_themes::set_theme(&home, "ocean").unwrap();
    assert_eq!(updated, json!({"ok": true, "theme": "ocean"}));
    assert_eq!(
        dashboard_themes::themes_response(&home, &launch_home)["active"],
        json!("ocean")
    );

    assert_eq!(
        dashboard_themes::font_response(&home),
        json!({"font": "theme"})
    );
    let set = dashboard_themes::set_font(&home, "inter").unwrap();
    assert_eq!(set, json!({"ok": true, "font": "inter"}));
    assert_eq!(
        dashboard_themes::font_response(&home),
        json!({"font": "inter"})
    );
    // Unknown font writes the default id, matching the oracle fallback.
    let unknown = dashboard_themes::set_font(&home, "comic-sans").unwrap();
    assert_eq!(unknown, json!({"ok": true, "font": "theme"}));
    assert_eq!(
        dashboard_themes::font_response(&home),
        json!({"font": "theme"})
    );
    let _ = fs::remove_dir_all(&root);
}

// --- HTTP surface (L12-07 + L16-12) -----------------------------------------

struct Harness {
    addr: SocketAddr,
    token: String,
    root: PathBuf,
    shutdown: ShutdownToken,
    join: tokio::task::JoinHandle<Result<(), AppError>>,
}

impl Harness {
    async fn start(home: ProfileHome) -> Self {
        let root = home.root.clone();
        let mut config = WebServerConfig::new(home);
        config.read_timeout = Duration::from_secs(5);
        config.turn_timeout = Duration::from_secs(20);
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
        .expect("header terminator");
    let head = std::str::from_utf8(&bytes[..split]).expect("UTF-8 head");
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

async fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        timeout(READ_TIMEOUT, stream.readable())
            .await
            .expect("readable timed out")
            .expect("readable");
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
            Err(error) => panic!("read failed: {error}"),
        }
    }
    out
}

async fn send_raw(addr: SocketAddr, raw: &[u8]) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw).await.expect("write");
    parse_response(&read_to_end(&mut stream).await)
}

fn request(
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Vec<u8> {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
    }
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut bytes = request.into_bytes();
    if let Some(body) = body {
        bytes.extend_from_slice(body);
    }
    bytes
}

async fn get(harness: &Harness, path: &str) -> HttpResponse {
    send_raw(
        harness.addr,
        &request("GET", path, Some(&harness.token), &[], None),
    )
    .await
}

async fn send_json(harness: &Harness, method: &str, path: &str, value: &Value) -> HttpResponse {
    let body = serde_json::to_vec(value).unwrap();
    send_raw(
        harness.addr,
        &request(method, path, Some(&harness.token), &[], Some(&body)),
    )
    .await
}

fn file_query(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::new();
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' => {
                encoded.push(*byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

#[tokio::test]
async fn web_fs_download_data_url_and_git_surface() {
    let (home, root) = temp_home("fs");
    let workspace = root.join("workspace");
    fs::create_dir_all(workspace.join("src")).unwrap();
    let hello = workspace.join("hello.txt");
    fs::write(&hello, "hello world\n").unwrap();
    let binary = workspace.join("binary.bin");
    fs::write(&binary, [0_u8, 1, 2, 255]).unwrap();
    let unicode = workspace.join("relatório.txt");
    fs::write(&unicode, "ok").unwrap();
    let secret = workspace.join(".env");
    fs::write(&secret, "SECRET=1\n").unwrap();

    // A sparse >16 MiB file exercises the read-data-url size gate without
    // allocating or reading 16 MiB in the test process.
    let big = workspace.join("big.bin");
    let big_file = fs::File::create(&big).unwrap();
    big_file.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(big_file);

    // A minimal git repo for git-root and default-cwd.
    let git_dir = workspace.join("repo");
    fs::create_dir_all(git_dir.join("src")).unwrap();
    let init = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&git_dir)
            .args(args)
            .status()
            .expect("git available");
        assert!(status.success(), "git {args:?} failed");
    };
    init(&["init", "-q"]);
    init(&["config", "user.email", "test@example.com"]);
    init(&["config", "user.name", "Test"]);
    fs::write(git_dir.join("src").join("lib.rs"), "pub fn x() {}\n").unwrap();
    init(&["add", "."]);
    init(&["commit", "-q", "-m", "initial"]);

    let harness = Harness::start(home.clone()).await;

    // GET /api/fs/download: attachment + mime + validators.
    let download = get(
        &harness,
        &format!("/api/fs/download?path={}", file_query(&hello)),
    )
    .await;
    assert_eq!(download.status, 200, "download: {}", download.text());
    assert_eq!(download.body, b"hello world\n");
    assert_eq!(download.header("content-type"), Some("text/plain"));
    assert_eq!(
        download.header("content-disposition"),
        Some("attachment; filename=\"hello.txt\"")
    );
    assert_eq!(download.header("content-length"), Some("12"));
    assert_eq!(download.header("accept-ranges"), Some("bytes"));
    let etag = download.header("etag").expect("etag header").to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "etag: {etag}");
    assert!(
        download
            .header("last-modified")
            .is_some_and(|value| value.ends_with("GMT")),
        "last-modified: {:?}",
        download.header("last-modified")
    );

    // HEAD gets the same validators with no body.
    let head = send_raw(
        harness.addr,
        &request(
            "HEAD",
            &format!("/api/fs/download?path={}", file_query(&hello)),
            Some(&harness.token),
            &[],
            None,
        ),
    )
    .await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-length"), Some("12"));
    assert_eq!(head.header("content-type"), Some("text/plain"));

    // Non-ASCII filenames use Starlette's RFC 5987 form only.
    let unicode_download = get(
        &harness,
        &format!("/api/fs/download?path={}", file_query(&unicode)),
    )
    .await;
    assert_eq!(unicode_download.status, 200);
    assert_eq!(
        unicode_download.header("content-disposition"),
        Some("attachment; filename*=utf-8''relat%C3%B3rio.txt")
    );

    // Sensitive and missing paths keep FastAPI detail errors.
    let denied = get(
        &harness,
        &format!("/api/fs/download?path={}", file_query(&secret)),
    )
    .await;
    assert_eq!(denied.status, 403);
    assert!(denied.json()["detail"].as_str().is_some());
    let missing = get(
        &harness,
        &format!(
            "/api/fs/download?path={}",
            file_query(&workspace.join("nope"))
        ),
    )
    .await;
    assert_eq!(missing.status, 404);

    // GET /api/fs/read-data-url: dataUrl + validator headers, ETag == stat stamp.
    let data_url = get(
        &harness,
        &format!("/api/fs/read-data-url?path={}", file_query(&hello)),
    )
    .await;
    assert_eq!(data_url.status, 200, "data url: {}", data_url.text());
    assert_eq!(
        data_url.json()["dataUrl"],
        json!("data:text/plain;base64,aGVsbG8gd29ybGQK")
    );
    assert_eq!(data_url.header("cache-control"), Some("private, no-cache"));
    let data_etag = data_url.header("etag").expect("data url etag");
    assert_ne!(data_etag, etag);

    let stat = get(
        &harness,
        &format!("/api/fs/stat?path={}", file_query(&hello)),
    )
    .await;
    assert_eq!(stat.status, 200);
    let stat_json = stat.json();
    let stamp = stat_json["stamp"]
        .as_str()
        .or_else(|| stat_json["etag"].as_str())
        .expect("stat carries stamp/etag");
    assert_eq!(format!("\"{stamp}\""), data_etag);

    // Binary content gets application/octet-stream.
    let binary_url = get(
        &harness,
        &format!("/api/fs/read-data-url?path={}", file_query(&binary)),
    )
    .await;
    assert_eq!(binary_url.status, 200);
    assert_eq!(
        binary_url.json()["dataUrl"],
        json!("data:application/octet-stream;base64,AAEC/w==")
    );

    // If-None-Match matching the quoted ETag returns 304 with the validators.
    let cached = send_raw(
        harness.addr,
        &request(
            "GET",
            &format!("/api/fs/read-data-url?path={}", file_query(&hello)),
            Some(&harness.token),
            &[("If-None-Match", data_etag)],
            None,
        ),
    )
    .await;
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());
    assert_eq!(cached.header("etag"), Some(data_etag));
    assert_eq!(cached.header("cache-control"), Some("private, no-cache"));
    // Weak validators and lists also match.
    let cached_weak = send_raw(
        harness.addr,
        &request(
            "GET",
            &format!("/api/fs/read-data-url?path={}", file_query(&hello)),
            Some(&harness.token),
            &[("If-None-Match", &format!("W/{data_etag}"))],
            None,
        ),
    )
    .await;
    assert_eq!(cached_weak.status, 304);

    // >16 MiB directory copy is refused before encoding.
    let too_big = get(
        &harness,
        &format!("/api/fs/read-data-url?path={}", file_query(&big)),
    )
    .await;
    assert_eq!(too_big.status, 413);
    assert_eq!(too_big.json()["detail"], json!("File too large"));

    // File browser list + rename + git root/default cwd.
    let listed = get(
        &harness,
        &format!("/api/fs/list?path={}", file_query(&workspace)),
    )
    .await;
    assert_eq!(listed.status, 200);
    let listed_json = listed.json();
    let entries = listed_json["entries"].as_array().expect("entries array");
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(names.contains(&"hello.txt"), "list: {listed_json}");
    assert!(names.contains(&"src"), "list: {listed_json}");

    let renamed = send_json(
        &harness,
        "POST",
        "/api/fs/rename",
        &json!({"path": hello, "name": "hello-renamed.txt"}),
    )
    .await;
    assert_eq!(renamed.status, 200, "rename: {}", renamed.text());
    assert!(workspace.join("hello-renamed.txt").is_file());
    assert!(!hello.exists());

    let git_root = get(
        &harness,
        &format!("/api/fs/git-root?path={}", file_query(&git_dir.join("src"))),
    )
    .await;
    assert_eq!(git_root.status, 200);
    let expected_git_root = fs::canonicalize(&git_dir).expect("canonicalize fixture git dir");
    assert_eq!(
        git_root.json()["root"],
        json!(expected_git_root.to_string_lossy())
    );

    let default_cwd = get(&harness, "/api/fs/default-cwd").await;
    assert_eq!(default_cwd.status, 200);
    let default_json = default_cwd.json();
    assert!(default_json["cwd"].is_string());
    assert!(default_json["branch"].is_string());

    harness.stop().await;
}

#[tokio::test]
async fn ui_preferences_and_oauth_accounts_http_contract() {
    let (home, root) = temp_home("prefs");
    let harness = Harness::start(home).await;

    // Preferences: initial missing store, PATCH seed/merge validation, corrupt key refused.
    let initial = get(&harness, "/api/ui-preferences").await;
    assert_eq!(initial.status, 200);
    let initial_json = initial.json();
    assert_eq!(initial_json["exists"], json!(false));
    assert_eq!(initial_json["values"], json!({}));

    let patched = send_json(
        &harness,
        "PATCH",
        "/api/ui-preferences",
        &json!({"values": {"hermes.desktop.theme": "ocean"}}),
    )
    .await;
    assert_eq!(patched.status, 200, "patch: {}", patched.text());
    let patched_json = patched.json();
    assert_eq!(patched_json["exists"], json!(true));
    assert_eq!(patched_json["revision"], json!(1));
    assert_eq!(
        patched_json["values"]["hermes.desktop.theme"],
        json!("ocean")
    );

    let merged = send_json(
        &harness,
        "PATCH",
        "/api/ui-preferences",
        &json!({
            "values": {"hermes.desktop.theme": "ignored", "hermes.desktop.sidebar": "wide"},
            "seed": true
        }),
    )
    .await;
    assert_eq!(merged.status, 200);
    let merged_json = merged.json();
    assert_eq!(
        merged_json["values"]["hermes.desktop.theme"],
        json!("ocean")
    );
    assert_eq!(
        merged_json["values"]["hermes.desktop.sidebar"],
        json!("wide")
    );

    let refused = send_json(
        &harness,
        "PATCH",
        "/api/ui-preferences",
        &json!({"values": {"other.key": "bad"}}),
    )
    .await;
    assert_eq!(refused.status, 400);
    assert!(refused.json()["detail"].as_str().is_some());

    // OAuth external-CLI accounts: the current provider layer exposes no
    // external_process/login_args profile, so both routes return the oracle's
    // "no sign-in Hermes can run" 400 detail instead of faking accounts.
    let accounts = get(&harness, "/api/providers/oauth/claude-code/accounts").await;
    assert_eq!(accounts.status, 400, "accounts: {}", accounts.text());
    assert_eq!(
        accounts.json()["detail"],
        json!("claude-code has no sign-in Hermes can run")
    );
    let delete = send_raw(
        harness.addr,
        &request(
            "DELETE",
            "/api/providers/oauth/claude-code/accounts/row-1",
            Some(&harness.token),
            &[],
            None,
        ),
    )
    .await;
    assert_eq!(delete.status, 400);
    assert_eq!(
        delete.json()["detail"],
        json!("claude-code has no sign-in Hermes can run")
    );

    // Token-protected method: wrong verb is 405 with Allow, unauthenticated is 401.
    let wrong_method = send_raw(
        harness.addr,
        &request(
            "POST",
            "/api/providers/oauth/claude-code/accounts",
            Some(&harness.token),
            &[],
            Some(b"{}"),
        ),
    )
    .await;
    assert_eq!(wrong_method.status, 405);
    assert_eq!(wrong_method.header("allow"), Some("GET"));
    let no_auth = send_raw(
        harness.addr,
        &request(
            "GET",
            "/api/providers/oauth/claude-code/accounts",
            None,
            &[],
            None,
        ),
    )
    .await;
    assert_eq!(no_auth.status, 401);

    harness.stop().await;
    let _ = fs::remove_dir_all(&root);
}
