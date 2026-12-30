//! Remote SSH target probing for Hermex/Hermes installations.
//!
//! Uses the system OpenSSH client (BatchMode, bounded timeout) to detect whether a remote host
//! carries a Hermex home (`~/.hermex`), an upstream Hermes home (`~/.hermes`), or an explicit
//! remote home override, and reports the installed CLI version without prompting.

use crate::util::hidden_command;
use serde_json::{json, Value};
use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn valid_host(host: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && !host.starts_with('-')
        && host.len() <= 255
        && host.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '@' | '[' | ']' | '%')
        })
}

fn build_remote_script(flavor: &str, explicit_path: &str) -> String {
    let flavor = shell_quote(flavor);
    let explicit = shell_quote(explicit_path.trim());
    let gateway_probe = hermes_agent_rs::machines::gateway_probe_shell();
    format!(
        r#"flavor={flavor}; explicit={explicit}; home=""
if [ -n "$explicit" ]; then home="$explicit"; else
  case "$flavor" in
    hermex) home="$HOME/.hermex" ;;
    hermes) home="$HOME/.hermes" ;;
    *) if [ -d "$HOME/.hermex" ]; then home="$HOME/.hermex"; flavor=hermex; elif [ -d "$HOME/.hermes" ]; then home="$HOME/.hermes"; flavor=hermes; fi ;;
  esac
fi
if [ -z "$home" ] || [ ! -d "$home" ]; then echo "HERMEX_PROBE=missing"; exit 3; fi
if [ "$flavor" = "auto" ]; then
  case "$home" in */.hermex|*/.hermex/*) flavor=hermex ;; */.hermes|*/.hermes/*) flavor=hermes ;; esac
fi
echo "HERMEX_FLAVOR=$flavor"; echo "HERMEX_HOME=$home"
bin=""
if [ "$flavor" = "hermes" ]; then
  for candidate in "$HOME/.local/bin/hermes" "$home/bin/hermes" "$home/hermes-agent/.hermes/bin/hermes" "$home/hermes-agent/venv/bin/hermes" hermes; do
    if [ -x "$candidate" ] || command -v "$candidate" >/dev/null 2>&1; then bin="$candidate"; break; fi
  done
else
  for candidate in "$HOME/.local/bin/hermex" "$home/bin/hermex" "$HOME/.hermex/bin/hermex" hermex; do
    if [ -x "$candidate" ] || command -v "$candidate" >/dev/null 2>&1; then bin="$candidate"; break; fi
  done
fi
if [ -n "$bin" ]; then echo "HERMEX_BIN=$bin"; "$bin" --version 2>/dev/null | head -n 1; else echo "HERMEX_BIN="; fi
{gateway_probe}"#
    )
}

fn probe_impl(
    host: &str,
    user: &str,
    port: Option<u64>,
    key_path: &str,
    flavor: &str,
    explicit_path: &str,
) -> Value {
    if !valid_host(host) {
        return json!({"ok": false, "reachable": false, "error": "invalid SSH host"});
    }
    if !matches!(flavor, "auto" | "hermes" | "hermex") {
        return json!({"ok": false, "reachable": false, "error": "invalid target flavor"});
    }
    let destination = if user.trim().is_empty() {
        host.trim().to_owned()
    } else {
        if user.contains(char::is_whitespace) || user.starts_with('-') {
            return json!({"ok": false, "reachable": false, "error": "invalid SSH user"});
        }
        format!("{}@{}", user.trim(), host.trim())
    };
    let mut command = hidden_command("ssh");
    command
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=8")
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg("LogLevel=ERROR");
    if let Some(port) = port {
        if port == 0 || port > 65535 {
            return json!({"ok": false, "reachable": false, "error": "invalid SSH port"});
        }
        command.arg("-p").arg(port.to_string());
    }
    if !key_path.trim().is_empty() {
        if key_path.starts_with('-') || key_path.contains('\0') {
            return json!({"ok": false, "reachable": false, "error": "invalid SSH key path"});
        }
        command.arg("-i").arg(key_path.trim());
    }
    command
        .arg(destination)
        .arg(build_remote_script(flavor, explicit_path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return json!({"ok": false, "reachable": false, "error": format!("could not start ssh: {error}")});
        }
    };
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(80)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return json!({"ok": false, "reachable": false, "error": "SSH probe timed out"});
            }
            Err(error) => {
                let _ = child.kill();
                return json!({"ok": false, "reachable": false, "error": format!("SSH probe failed: {error}")});
            }
        }
    }
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    let status = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    let mut detected_flavor = String::new();
    let mut home = String::new();
    let mut version = String::new();
    let mut binary = String::new();
    let mut gateway_online = false;
    let mut gateway_state = String::new();
    let mut gateway_health_ok = false;
    let mut gateway_health_url = String::new();
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("HERMEX_FLAVOR=") {
            detected_flavor = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("HERMEX_HOME=") {
            home = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("HERMEX_BIN=") {
            binary = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("GATEWAY_ONLINE=") {
            gateway_online = value.trim() == "1";
        } else if let Some(value) = line.strip_prefix("GATEWAY_STATE=") {
            gateway_state = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("GATEWAY_HEALTH_OK=") {
            gateway_health_ok = value.trim() == "1";
        } else if let Some(value) = line.strip_prefix("GATEWAY_HEALTH_URL=") {
            gateway_health_url = value.trim().to_owned();
        } else if !line.trim().is_empty()
            && !line.starts_with("HERMEX_")
            && !line.starts_with("GATEWAY_")
        {
            version = line.trim().to_owned();
        }
    }
    if status == 0 && !detected_flavor.is_empty() {
        json!({
            "ok": true,
            "reachable": true,
            "flavor": detected_flavor,
            "home": home,
            "binary": binary,
            "version": version,
            "gatewayOnline": gateway_online,
            "gatewayState": if gateway_state.is_empty() { Value::Null } else { json!(gateway_state) },
            "gatewayHealthOk": gateway_health_ok,
            "gatewayHealthUrl": if gateway_health_url.is_empty() { Value::Null } else { json!(gateway_health_url) },
            "message": if gateway_online {
                format!("{} target found at {} (gateway online)", detected_flavor, home)
            } else {
                format!("{} target found at {} (gateway offline)", detected_flavor, home)
            },
        })
    } else {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let error = if detail.is_empty() {
            format!("SSH probe failed (status {status}); no Hermex or Hermes home was found")
        } else {
            format!("SSH probe failed: {detail}")
        };
        json!({
            "ok": false,
            "reachable": false,
            "flavor": if detected_flavor.is_empty() { "auto" } else { &detected_flavor },
            "home": home,
            "version": version,
            "error": error,
            "message": error,
        })
    }
}

pub fn probe(payload: &Value) -> Value {
    let host = payload
        .get("sshHost")
        .or_else(|| payload.get("host"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let user = payload
        .get("sshUser")
        .or_else(|| payload.get("user"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let port = payload
        .get("sshPort")
        .or_else(|| payload.get("port"))
        .and_then(Value::as_u64);
    let key_path = payload
        .get("sshKeyPath")
        .or_else(|| payload.get("keyPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let flavor = payload
        .get("sshRemoteFlavor")
        .or_else(|| payload.get("remoteFlavor"))
        .or_else(|| payload.get("flavor"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let explicit_path = payload
        .get("sshRemoteHermesPath")
        .or_else(|| payload.get("remoteHermesPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    probe_impl(
        host,
        user,
        port,
        key_path,
        flavor.trim().to_ascii_lowercase().as_str(),
        explicit_path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_distinguishes_hermex_hermes_and_explicit_paths() {
        let script = build_remote_script("hermex", "");
        assert!(script.contains(".hermex"));
        assert!(script.contains("command -v"));
        let explicit = build_remote_script("auto", "/opt/hermex/home");
        assert!(explicit.contains("/opt/hermex/home"));
    }

    #[test]
    fn rejects_unsafe_hosts() {
        assert!(!valid_host("-oProxyCommand=evil"));
        assert!(!valid_host("host with space"));
        assert!(valid_host("192.168.0.78"));
        assert!(valid_host("vibegonex"));
    }
}
