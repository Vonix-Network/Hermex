//! Hermetic plugin-host fixture: newline-delimited JSON-RPC 2.0 on stdin/stdout.
//!
//! Compiled binary twin of `tests/fixtures/plugin-echo.sh`/`plugin-echo.cmd`, so the plugin
//! host tests do not depend on a shell or PowerShell being present (or on interpreter startup
//! beating the handshake timeout on Windows).
//!
//! Controls (all optional, supplied through the host environment allowlist):
//!   FIXTURE_PLUGIN_NAME    reported name (default plugin-echo)
//!   FIXTURE_PLUGIN_VERSION reported version (default 0.1.0)
//!   FIXTURE_PROTOCOL       reported protocol (default 1)
//!   FIXTURE_CRASH_ON       method that exits 7 with a stderr line
//!   FIXTURE_LOG            file that receives one method name per request
//!   FIXTURE_PID_FILE       file that receives the child PID
//!   FIXTURE_ENV_FILE       file that receives the child environment
//!   FIXTURE_CWD_FILE       file that receives the child working directory
//!
//! No network access. Every write goes to a path supplied by the caller.

use serde_json::{json, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::process;

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn setting(name: &str, default: &str) -> String {
    nonempty_env(name).unwrap_or_else(|| default.to_owned())
}

fn append_line(path: &str, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
        let _ = file.write_all(b"\n");
    }
}

fn send(out: &mut impl Write, reply: &Value) {
    let _ = writeln!(out, "{reply}");
    let _ = out.flush();
}

fn main() {
    if env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!(
            "Hermex v{} (2026.9.24) · stable · upstream Hermes Agent 4f19896848cf",
            setting("FIXTURE_HERMEX_VERSION", "0.0.0")
        );
        return;
    }
    let name = setting("FIXTURE_PLUGIN_NAME", "plugin-echo");
    let version = setting("FIXTURE_PLUGIN_VERSION", "0.1.0");
    let protocol_raw = setting("FIXTURE_PROTOCOL", "1");
    let protocol = match protocol_raw.parse::<i64>() {
        Ok(number) => Value::from(number),
        Err(_) => Value::String(protocol_raw),
    };
    let crash_on = nonempty_env("FIXTURE_CRASH_ON");
    let log_path = nonempty_env("FIXTURE_LOG");

    if let Some(path) = nonempty_env("FIXTURE_ENV_FILE") {
        let mut contents = String::new();
        for (key, value) in env::vars_os() {
            contents.push_str(&key.to_string_lossy());
            contents.push('=');
            contents.push_str(&value.to_string_lossy());
            contents.push('\n');
        }
        let _ = fs::write(path, contents);
    }
    if let Some(path) = nonempty_env("FIXTURE_PID_FILE") {
        let _ = fs::write(path, format!("{}\n", process::id()));
    }
    if let Some(path) = nonempty_env("FIXTURE_CWD_FILE") {
        if let Ok(cwd) = env::current_dir() {
            let _ = fs::write(path, format!("{}\n", cwd.display()));
        }
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = io::stdout();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(|ch| ch == '\r' || ch == '\n');
        if trimmed.is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(method) = request.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);

        if let Some(path) = &log_path {
            append_line(path, method);
        }
        if crash_on.as_deref() == Some(method) {
            let mut stderr = io::stderr();
            let _ = writeln!(stderr, "fixture: intentional crash on {method}");
            let _ = stderr.flush();
            process::exit(7);
        }

        match method {
            "initialize" => {
                let capabilities = request
                    .get("params")
                    .and_then(|params| params.get("capabilities"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                send(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocol": protocol,
                            "name": name,
                            "version": version,
                            "capabilities": capabilities,
                        },
                    }),
                );
            }
            "tools/list" => {
                send(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "echo",
                                "description": "Echo the provided text.",
                                "input_schema": {
                                    "type": "object",
                                    "properties": {"text": {"type": "string"}},
                                    "required": ["text"],
                                },
                            }],
                        },
                    }),
                );
            }
            "tools/call" => {
                let text = request
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|arguments| arguments.get("text"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        request
                            .get("params")
                            .and_then(|params| params.get("text"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                send(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": text}],
                            "is_error": false,
                        },
                    }),
                );
            }
            "shutdown" => {
                send(
                    &mut stdout,
                    &json!({"jsonrpc": "2.0", "id": id, "result": null}),
                );
                process::exit(0);
            }
            "hang" => {
                // Block on stdin instead of sleeping: dropping the host closes the pipe,
                // which wakes this read, and no grandchild survives the kill.
                let mut ignored = String::new();
                let _ = reader.read_line(&mut ignored);
                process::exit(0);
            }
            _ => {
                send(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": format!("unknown method: {method}"),
                        },
                    }),
                );
            }
        }
    }
}
