//! `hermex mail` (upstream v1.1.3 `hermes_cli/subcommands/mail.py`) live CLI checks
//! against a loopback fake Portal.

use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempHome {
    root: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermex-mail-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn write_auth(&self, token: &str) {
        let auth = json!({"providers": {"nous": {"access_token": token}}});
        fs::write(self.root.join("auth.json"), auth.to_string()).unwrap();
    }

    fn run(&self, args: &[&str], portal: &str) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env("HERMES_PORTAL_BASE_URL", portal)
            .env_remove("TOOL_GATEWAY_USER_TOKEN")
            .env_remove("NOUS_ACCESS_TOKEN")
            .env_remove("HERMEX_NOUS_ACCESS_TOKEN")
            .env_remove("HERMES_TURN_LINEAGE")
            .env_remove("HERMEX_TURN_LINEAGE")
            .env_remove("HERMES_KANBAN_TASK")
            .args(args)
            .output()
            .expect("hermex binary failed to start")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct FakePortal {
    base: String,
    requests: thread::JoinHandle<Vec<(String, Value)>>,
}

/// Serve `count` POST /api/v1/hermes-mail/control requests with one response.
fn fake_portal(count: usize, status: u16, body: Value) -> FakePortal {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end;
            loop {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    header_end = buffer.len();
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    header_end = index + 4;
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buffer.len() < header_end + content_length {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let request_line = head.lines().next().unwrap_or("").to_owned();
            let request_body = String::from_utf8_lossy(&buffer[header_end..]).into_owned();
            let parsed = serde_json::from_str(&request_body).unwrap_or(Value::Null);
            let authorization = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default();
            seen.push((format!("{request_line} {authorization}"), parsed));
            let payload = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        seen
    });
    FakePortal {
        base: format!("http://{address}"),
        requests,
    }
}

#[test]
fn mail_status_renders_the_portal_view_and_sends_bearer() {
    let home = TempHome::new("status");
    home.write_auth("tok-status");
    let portal = fake_portal(
        1,
        200,
        json!({"view": {"inboxes": [{
            "inboxId": "inbox-1",
            "address": "agent@mail.example",
            "outboundMode": "draft_first",
            "wakePolicy": "trusted_only",
            "drafts": [{"draftId": "d1"}],
            "held": [],
            "trustedSenders": ["owner@example.com"]
        }]}}),
    );
    let output = home.run(&["mail", "status"], &portal.base);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("Address: agent@mail.example"), "{stdout}");
    assert!(
        stdout.contains("Outbound mode: Draft-first (requires approval)"),
        "{stdout}"
    );
    assert!(stdout.contains("Pending approvals: 1"), "{stdout}");
    assert!(
        stdout.contains("Trusted senders: owner@example.com"),
        "{stdout}"
    );
    let seen = portal.requests.join().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0]
        .0
        .starts_with("POST /api/v1/hermes-mail/control HTTP/1.1"));
    assert!(seen[0].0.contains("Bearer tok-status"), "{}", seen[0].0);
    assert_eq!(seen[0].1, json!({"kind": "status"}));
}

#[test]
fn mail_calendar_fetches_status_then_subscribe_link() {
    let home = TempHome::new("calendar");
    home.write_auth("tok-cal");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = thread::spawn(move || {
        let mut seen = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end;
            loop {
                let read = stream.read(&mut chunk).unwrap();
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = position + 4;
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body: Value = serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null);
            seen.push(body);
            let payload = if index == 0 {
                json!({"view": {"inboxes": [{"inboxId": "inbox-9", "address": "a@b"}]}})
            } else {
                json!({"links": {
                    "googleCalendarUrl": "https://g.example/cal",
                    "webcalUrl": "webcal://w.example/cal",
                    "icsUrl": "https://i.example/cal"
                }})
            };
            let payload = payload.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
        seen
    });
    let portal = format!("http://{address}");
    let output = home.run(&["mail", "calendar"], &portal);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(
        stdout.contains("Google Calendar: https://g.example/cal"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ICS Feed URL:    https://i.example/cal"),
        "{stdout}"
    );
    let seen = requests.join().unwrap();
    assert_eq!(seen[0], json!({"kind": "status"}));
    assert_eq!(
        seen[1],
        json!({"kind": "subscribe_link", "inboxId": "inbox-9"})
    );
}

#[test]
fn mail_without_a_nous_token_reports_sign_in() {
    let home = TempHome::new("no-token");
    let output = home.run(&["mail", "status"], "http://127.0.0.1:9");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("Sign in to Nous first (`hermex login`) to use Hermes Mail."),
        "{stderr}"
    );
}

#[test]
fn mail_expired_session_is_reported() {
    let home = TempHome::new("expired");
    home.write_auth("tok-expired");
    let portal = fake_portal(1, 401, json!({"error": "unauthorized"}));
    let output = home.run(&["mail", "status"], &portal.base);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("Your Nous session expired. Run `hermex login` to sign in again."),
        "{stderr}"
    );
}

#[test]
fn mail_help_uses_the_hermex_front_door() {
    let home = TempHome::new("help");
    let output = home.run(&["mail", "--help"], "http://127.0.0.1:9");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("usage: hermex mail"), "{stdout}");
    assert!(
        stdout.contains("Claim and manage your Hermex Mail address"),
        "{stdout}"
    );
}
