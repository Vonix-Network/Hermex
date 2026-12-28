//! Single-instance handoff, `hermes://` deep-link delivery, and OS protocol registration.

use crate::events;
use hermes_agent_rs::desktop as desktop_contract;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::Manager;

const INSTANCE_PORT_BASE: u16 = 47820;
const INSTANCE_PORT_SPAN: u16 = 700;
const GREETING: &str = "HERMEX_DESKTOP 1";
const LISTEN_READ_TIMEOUT: Duration = Duration::from_millis(1500);

static APP: OnceLock<tauri::AppHandle> = OnceLock::new();
static PENDING_DEEP_LINK: Mutex<Option<Value>> = Mutex::new(None);
static DEEP_LINK_READY: AtomicBool = AtomicBool::new(false);

pub enum InstanceRole {
    Primary,
    Forwarded,
    Unlocked,
}

fn schemes() -> Vec<String> {
    vec![
        "hermes".to_owned(),
        "hermes-dev".to_owned(),
        "hermex".to_owned(),
    ]
}

fn argv() -> Vec<String> {
    std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn initial_deep_link() -> Option<String> {
    desktop_contract::extract_deep_link(&argv(), &schemes())
}

fn instance_port() -> u16 {
    if let Ok(raw) = std::env::var("HERMEX_DESKTOP_INSTANCE_PORT") {
        if let Ok(port) = raw.trim().parse::<u16>() {
            if port != 0 {
                return port;
            }
        }
    }
    let home = std::env::var("HERMEX_HOME")
        .or_else(|_| std::env::var("HERMES_HOME"))
        .unwrap_or_default();
    if home.trim().is_empty() {
        return INSTANCE_PORT_BASE;
    }
    let mut hash: u32 = 2_166_136_261;
    for byte in home.trim().to_ascii_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    INSTANCE_PORT_BASE + (hash % u32::from(INSTANCE_PORT_SPAN)) as u16
}

fn instance_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], instance_port()))
}

fn activate_window() {
    let Some(app) = APP.get() else {
        return;
    };
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn close_preview() {
    activate_window();
    if let Some(app) = APP.get() {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_fullscreen(false);
        }
    }
    events::push("close-preview-requested", Value::Null);
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_query(query: &str) -> Map<String, Value> {
    let mut params = Map::new();
    if query.is_empty() {
        return params;
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(&raw_key.replace('+', " "));
        let value = percent_decode(&raw_value.replace('+', " "));
        if !key.is_empty() {
            params.insert(key, json!(value));
        }
    }
    params
}

fn parse_payload(rest: &str) -> Option<Value> {
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (before_query, query) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    let (authority, path) = before_query
        .split_once('/')
        .unwrap_or((before_query, ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let kind = host
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if kind.is_empty() {
        return None;
    }
    let name = percent_decode(path.trim_start_matches('/'));
    let params = parse_query(query);
    Some(json!({ "kind": kind, "name": name, "params": Value::Object(params) }))
}

pub fn handle_url(raw: &str) {
    let url = raw.trim();
    if url.is_empty() {
        return;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return;
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "hermes" && scheme != "hermes-dev" && scheme != "hermex" {
        return;
    }
    if desktop_contract::handle_launch_deep_link(
        url,
        &schemes(),
        APP.get().is_some(),
        activate_window,
    ) {
        return;
    }
    let Some(payload) = parse_payload(rest) else {
        return;
    };
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if kind == "copilot-key" && name != "start" {
        return;
    }
    if kind == "close-preview" {
        close_preview();
        return;
    }
    if !DEEP_LINK_READY.load(Ordering::SeqCst) {
        if let Ok(mut pending) = PENDING_DEEP_LINK.lock() {
            *pending = Some(payload);
        }
        return;
    }
    activate_window();
    events::push("hermes:deep-link", payload);
}

pub fn set_app(app: tauri::AppHandle) {
    let _ = APP.set(app);
}

pub fn mark_deep_link_ready() -> Value {
    DEEP_LINK_READY.store(true, Ordering::SeqCst);
    let pending = PENDING_DEEP_LINK
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some(payload) = pending {
        activate_window();
        events::push("hermes:deep-link", payload);
    }
    json!({ "ok": true })
}

pub fn deliver_initial_deep_link() {
    if let Some(url) = initial_deep_link() {
        handle_url(&url);
    }
}

/// Bind the loopback single-instance handoff socket, or forward this launch's deep link to the
/// already-running primary instance.
pub fn acquire() -> InstanceRole {
    let addr = instance_addr();
    match TcpListener::bind(addr) {
        Ok(listener) => {
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut writer = match stream.try_clone() {
                        Ok(writer) => writer,
                        Err(_) => continue,
                    };
                    if writer
                        .write_all(format!("{GREETING}\n").as_bytes())
                        .and_then(|_| writer.flush())
                        .is_err()
                    {
                        continue;
                    }
                    let _ = stream.set_read_timeout(Some(LISTEN_READ_TIMEOUT));
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() {
                        let url = line.trim();
                        if !url.is_empty() {
                            handle_url(url);
                        }
                    }
                }
            });
            InstanceRole::Primary
        }
        Err(_) => {
            let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(350))
            else {
                return InstanceRole::Unlocked;
            };
            let _ = stream.set_read_timeout(Some(LISTEN_READ_TIMEOUT));
            let _ = stream.set_write_timeout(Some(LISTEN_READ_TIMEOUT));
            let Ok(mut reader) = stream.try_clone().map(BufReader::new) else {
                return InstanceRole::Unlocked;
            };
            let mut greeting = String::new();
            if reader.read_line(&mut greeting).is_err() || greeting.trim() != GREETING {
                return InstanceRole::Unlocked;
            }
            if let Some(url) = initial_deep_link() {
                let _ = stream.write_all(format!("{url}\n").as_bytes());
                let _ = stream.flush();
            }
            InstanceRole::Forwarded
        }
    }
}

fn executable_path() -> String {
    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "hermex-desktop".to_owned())
}

#[cfg(windows)]
fn register_protocol_windows(protocol: &str) {
    let exe = executable_path();
    let root = format!("HKCU\\Software\\Classes\\{protocol}");
    let run = |args: &[&str]| {
        let _ = crate::util::hidden_command("reg")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    run(&[
        "add",
        &root,
        "/ve",
        "/d",
        &format!("URL:{protocol} protocol"),
        "/f",
    ]);
    run(&[
        "add",
        &root,
        "/v",
        "URL Protocol",
        "/d",
        "",
        "/f",
    ]);
    let command = format!("\"{exe}\" \"%1\"");
    run(&[
        "add",
        &format!("{root}\\shell\\open\\command"),
        "/ve",
        "/d",
        &command,
        "/f",
    ]);
}

#[cfg(target_os = "linux")]
fn register_protocol_linux(protocol: &str) {
    let exe = executable_path();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let Some(home) = home else {
        return;
    };
    let app_dir = home.join(".local").join("share").join("applications");
    if std::fs::create_dir_all(&app_dir).is_err() {
        return;
    }
    let file_name = format!("hermex-desktop-url-{protocol}.desktop");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Hermex\nExec=\"{exe}\" %u\nTerminal=false\nNoDisplay=true\nMimeType=x-scheme-handler/{protocol};\n"
    );
    let path = app_dir.join(&file_name);
    if std::fs::write(&path, entry).is_err() {
        return;
    }
    let _ = crate::util::hidden_command("xdg-mime")
        .args(["default", &file_name, &format!("x-scheme-handler/{protocol}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn register_protocol() {
    let args = argv();
    let registrations =
        desktop_contract::deep_link_registration_args(&schemes(), false, &args, |path| {
            path.to_owned()
        });
    for (protocol, _) in registrations {
        #[cfg(windows)]
        register_protocol_windows(&protocol);
        #[cfg(target_os = "linux")]
        register_protocol_linux(&protocol);
        #[cfg(all(not(windows), not(target_os = "linux")))]
        let _ = protocol;
    }
}
