//! OS shell integrations: clipboard, notifications, URL opening, downloads, updates.

use crate::files;
use crate::util::b64_decode;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const UPDATE_REPO: &str = "Vonix-Network/Hermex";

fn staged_path(name: &str) -> Result<PathBuf, String> {
    let dir = std::path::Path::new(&crate::profile_home()).join("staged");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Ok(dir.join(format!("{stamp}-{name}")))
}

fn which(cmd: &str) -> bool {
    crate::util::hidden_command(cmd)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Milliseconds since the Unix epoch, for progress event timestamps.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn run_with_stdin(cmd: &str, args: &[&str], input: &[u8]) -> bool {
    let Ok(mut child) = crate::util::hidden_command(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

pub fn write_clipboard(payload: &Value) -> bool {
    let text = payload
        .as_str()
        .or_else(|| payload.get("text").and_then(|v| v.as_str()))
        .unwrap_or("");
    #[cfg(target_os = "linux")]
    {
        if which("wl-copy") && run_with_stdin("wl-copy", &[], text.as_bytes()) {
            return true;
        }
        if which("xclip") && run_with_stdin("xclip", &["-selection", "clipboard"], text.as_bytes())
        {
            return true;
        }
        if which("xsel") && run_with_stdin("xsel", &["--clipboard", "--input"], text.as_bytes()) {
            return true;
        }
        false
    }
    #[cfg(windows)]
    {
        let script = "[Console]::In.ReadToEnd() | Set-Clipboard";
        let _ = text;
        run_with_stdin(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
            text.as_bytes(),
        )
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = text;
        false
    }
}

pub fn read_clipboard() -> String {
    #[cfg(target_os = "linux")]
    {
        for (cmd, args) in [
            ("wl-paste", vec!["--no-newline"]),
            ("xclip", vec!["-selection", "clipboard", "-o"]),
            ("xsel", vec!["--clipboard", "--output"]),
        ] {
            if which(cmd) {
                if let Ok(output) = crate::util::hidden_command(cmd).args(&args).output() {
                    if output.status.success() {
                        return String::from_utf8_lossy(&output.stdout).into_owned();
                    }
                }
            }
        }
        String::new()
    }
    #[cfg(windows)]
    {
        crate::util::hidden_command("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Out.Write((Get-Clipboard -Raw))",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        String::new()
    }
}

pub fn save_clipboard_image() -> String {
    let Ok(target) = staged_path("clipboard.png") else {
        return String::new();
    };
    #[cfg(target_os = "linux")]
    {
        for (cmd, args) in [
            (
                "xclip",
                vec!["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
            ("wl-paste", vec!["--type", "image/png"]),
        ] {
            if which(cmd) {
                if let Ok(output) = crate::util::hidden_command(cmd).args(&args).output() {
                    if output.status.success()
                        && !output.stdout.is_empty()
                        && std::fs::write(&target, &output.stdout).is_ok()
                    {
                        return target.to_string_lossy().into_owned();
                    }
                }
            }
        }
        String::new()
    }
    #[cfg(windows)]
    {
        let script = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 2 }
$img.Save($env:HERMEX_CLIP_IMAGE, [System.Drawing.Imaging.ImageFormat]::Png)
"#;
        let status = crate::util::hidden_command("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .env("HERMEX_CLIP_IMAGE", &target)
            .status();
        if status.map(|s| s.success()).unwrap_or(false) && target.exists() {
            target.to_string_lossy().into_owned()
        } else {
            String::new()
        }
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = target;
        String::new()
    }
}

pub fn validate_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let allowed = lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:");
    if !allowed || trimmed.len() > 8192 {
        return Err("only http(s) and mailto URLs can be opened".into());
    }
    Ok(())
}

pub fn open_external(payload: &Value) -> Result<Value, String> {
    let url = payload
        .as_str()
        .or_else(|| payload.get("url").and_then(|v| v.as_str()))
        .unwrap_or("");
    validate_external_url(url)?;
    #[cfg(target_os = "linux")]
    {
        crate::util::hidden_command("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to open URL: {e}"))?;
    }
    #[cfg(windows)]
    {
        crate::util::hidden_command("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Process -FilePath $env:HERMEX_OPEN_URL",
            ])
            .env("HERMEX_OPEN_URL", url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to open URL: {e}"))?;
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        return Err("opening URLs is not implemented on this platform".into());
    }
    Ok(Value::Null)
}

pub fn notify(payload: &Value) -> bool {
    let title = payload
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Hermes");
    let body = payload
        .get("body")
        .or_else(|| payload.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    #[cfg(target_os = "linux")]
    {
        if !which("notify-send") {
            return false;
        }
        crate::util::hidden_command("notify-send")
            .arg(title)
            .arg(body)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let script = r#"
$ErrorActionPreference='Stop'
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime]
$null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType=WindowsRuntime]
$template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$texts = $template.GetElementsByTagName('text')
$texts.Item(0).AppendChild($template.CreateTextNode($env:HERMEX_NOTIFY_TITLE)) | Out-Null
$texts.Item(1).AppendChild($template.CreateTextNode($env:HERMEX_NOTIFY_BODY)) | Out-Null
$toast = New-Object Windows.UI.Notifications.ToastNotification $template
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Hermex').Show($toast)
"#;
        crate::util::hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("HERMEX_NOTIFY_TITLE", title)
            .env("HERMEX_NOTIFY_BODY", body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = (title, body);
        false
    }
}

pub fn notify_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        which("notify-send")
    }
    #[cfg(windows)]
    {
        true
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        false
    }
}

pub fn fetch_bytes(url: &str, max: usize) -> Result<Vec<u8>, String> {
    if url.len() > 8192 {
        return Err("URL is too long".into());
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("data:") {
        let Some((meta, body)) = url.split_once(',') else {
            return Err("invalid data URL".into());
        };
        if !meta.contains(";base64") {
            return Err("only base64 data URLs are supported".into());
        }
        let bytes = b64_decode(body)?;
        if bytes.len() > max {
            return Err("data URL is too large".into());
        }
        return Ok(bytes);
    }
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err("only http(s) URLs can be fetched".into());
    }
    #[cfg(target_os = "linux")]
    {
        let limit = max.max(1024).to_string();
        let output = crate::util::hidden_command("curl")
            .args(["-fsSL", "--max-time", "25", "--max-filesize", &limit, url])
            .output()
            .map_err(|e| format!("download failed: {e}"))?;
        if !output.status.success() {
            return Err("download failed".into());
        }
        if output.stdout.len() > max {
            return Err("download is too large".into());
        }
        Ok(output.stdout)
    }
    #[cfg(windows)]
    {
        let script = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$req = [System.Net.HttpWebRequest]::Create($env:HERMEX_FETCH_URL)
$req.UserAgent = 'Hermex-Desktop'
$req.Timeout = 20000
$resp = $req.GetResponse()
$stream = $resp.GetResponseStream()
$ms = New-Object System.IO.MemoryStream
$stream.CopyTo($ms)
[Convert]::ToBase64String($ms.ToArray())
"#;
        let output = crate::util::hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("HERMEX_FETCH_URL", url)
            .output()
            .map_err(|e| format!("download failed: {e}"))?;
        if !output.status.success() {
            return Err("download failed".into());
        }
        let encoded = String::from_utf8_lossy(&output.stdout);
        let bytes = b64_decode(encoded.trim())?;
        if bytes.len() > max {
            return Err("download is too large".into());
        }
        Ok(bytes)
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = (url, max);
        Err("downloads are not implemented on this platform".into())
    }
}

fn file_name_from_url(url: &str, fallback: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let tail = no_query.rsplit('/').next().unwrap_or("");
    let decoded = tail.replace("%20", " ");
    if decoded.is_empty() || decoded.contains(':') {
        fallback.to_string()
    } else {
        crate::files::sanitize_name(&decoded, fallback)
    }
}

pub fn save_image_from_url(payload: &Value) -> Result<bool, String> {
    let url = payload
        .as_str()
        .or_else(|| payload.get("url").and_then(|v| v.as_str()))
        .ok_or("saveImageFromUrl missing url")?;
    let bytes = fetch_bytes(url, files::STAGE_FILE_LIMIT)?;
    if bytes.is_empty() {
        return Err("image is empty".into());
    }
    let name = file_name_from_url(url, "image.png");
    let dir = std::path::Path::new(&crate::profile_home()).join("Downloads");
    let _ = std::fs::create_dir_all(&dir);
    let options = json!({
        "title": "Save image",
        "defaultPath": dir.join(&name).to_string_lossy(),
        "filters": [{ "name": "Images", "extensions": ["png", "jpg", "jpeg", "webp", "gif", "bmp"] }],
    });
    let result = files::save_download_to_dialog(&bytes, &options)?;
    Ok(result
        .get("saved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

fn parse_version(text: &str) -> Option<(Vec<u64>, u64)> {
    hermes_agent_rs::operations::parse_build_version(text)
}

fn version_gt(latest: &str, current: &str) -> Option<bool> {
    hermes_agent_rs::operations::build_version_gt(latest, current)
}

fn updater_tail(combined: &str) -> String {
    combined
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect()
}

/// Interpret the updater child's output truthfully: only the installed updater's
/// verified `Hermex upgraded:` line proves the binary was replaced. A source-tree
/// `hermes update --yes` fallback prints "Hermes is up to date" and writes a
/// receipt without touching the binary, so it must never be reported as updated.
///
/// Every message here names the in-app action (the update screen's Update
/// button) — never a terminal command. The CLI stays available as a clearly
/// labeled advanced fallback, but the shipped copy must not send the user to a
/// shell for something the app already offers.
fn classify_updater_run(success: bool, status_label: &str, combined: &str) -> Value {
    let tail = updater_tail(combined);
    if !success {
        return json!({
            "ok": false,
            "error": if tail.is_empty() { format!("updater exited with {status_label}") } else { tail.clone() },
            "message": if tail.is_empty() {
                format!("The update could not be installed (it exited with {status_label}). Try Update again in the app.")
            } else {
                format!("The update could not be installed: {tail}. Try Update again in the app.")
            },
        });
    }
    let lower = combined.to_ascii_lowercase();
    if lower.contains("hermex upgraded:") {
        return json!({
            "ok": true,
            "updateAvailable": true,
            "backendUpdated": true,
            "guiUpdated": true,
            "manualRestart": true,
            "message": format!("Hermex updated; restart Hermex to load the new client and backend together. {tail}"),
        });
    }
    if lower.contains("already up to date") {
        return json!({
            "ok": true,
            "updateAvailable": false,
            "backendUpdated": false,
            "guiUpdated": false,
            "message": if tail.is_empty() { "Hermex is already up to date.".to_owned() } else { tail },
        });
    }
    if lower.contains("hermes is up to date") || combined.contains("Update receipt:") {
        return json!({
            "ok": false,
            "manual": true,
            "updateAvailable": false,
            "backendUpdated": false,
            "guiUpdated": false,
            "command": "git pull && cargo build --release",
            "error": "source-build",
            "message": "This Hermex build is running from a source/development tree, so the in-app updater cannot replace it; nothing was changed. Rebuild/reinstall from the source tree or install an official release.",
        });
    }
    json!({
        "ok": false,
        "manual": true,
        "updateAvailable": false,
        "backendUpdated": false,
        "guiUpdated": false,
        "command": "hermex update --yes",
        "error": "updater-did-not-replace-binary",
        "message": "The update did not replace the installed Hermex app; nothing was changed. Try Update again in the app.",
    })
}

/// Run the unified `hermex update --yes --no-gateway-restart` flow from the
/// desktop update overlay. The same executable carries both client and
/// embedded backend, so replacing it updates both halves together; the user
/// restarts Hermex to load the replaced binary.
///
/// The updater child runs with `HERMEX_UPDATE_PROGRESS=1`, so it writes one JSON
/// progress line per real milestone. Those lines are forwarded to the renderer as they
/// arrive — the update screen's progress is the updater's own, never a timer.
pub fn updates_apply() -> Value {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            return json!({
                "ok": false,
                "manual": true,
                "command": "hermex update --yes",
                "error": format!("cannot resolve running executable: {error}"),
                "message": format!("The update could not start: {error}. Try Update again in the app."),
            });
        }
    };
    let mut child = match crate::util::hidden_command(&exe)
        .args(["update", "--yes", "--no-gateway-restart"])
        .env("HERMEX_UPDATE_PROGRESS", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return json!({
                "ok": false,
                "manual": true,
                "command": "hermex update --yes",
                "error": format!("could not start updater: {error}"),
                "message": format!("The update could not start: {error}. Try Update again in the app."),
            });
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let progress_reader = std::thread::spawn(move || {
        let Some(stdout) = stdout else {
            return String::new();
        };
        let mut collected = String::new();
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match std::io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = line.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                continue;
            }
            collected.push_str(text);
            collected.push('\n');
            if let Some(progress) = parse_update_progress(text) {
                crate::events::push("update-progress", progress);
            }
        }
        collected
    });
    let stderr_text = match stderr {
        Some(mut stderr) => {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
            text
        }
        None => String::new(),
    };
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            return json!({
                "ok": false,
                "manual": true,
                "command": "hermex update --yes",
                "error": format!("could not wait for updater: {error}"),
                "message": format!("The update could not finish: {error}. Try Update again in the app."),
            });
        }
    };
    let stdout = progress_reader.join().unwrap_or_default();
    let combined = format!("{stdout}\n{stderr_text}");
    let status_label = status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "signal".to_owned());
    let result = classify_updater_run(status.success(), &status_label, &combined);
    attach_skew_to_updater_result(
        result,
        &hermes_agent_rs::operations::current_version_skew_refreshed(),
    )
}

/// Turn one updater progress line into the event payload the renderer consumes.
///
/// Only the updater's own tagged lines are accepted, and only their real stage/message/percent
/// survive — an unrecognized line is ignored rather than shown as progress.
fn parse_update_progress(line: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("hermexUpdateProgress").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let stage = value
        .get("stage")
        .and_then(Value::as_str)?
        .trim()
        .to_owned();
    if stage.is_empty() {
        return None;
    }
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let percent = value
        .get("percent")
        .and_then(Value::as_u64)
        .map(|percent| percent.min(100) as u32);
    // A failed stage carries the updater's real error text in `error`, so the update screen can
    // show the error itself rather than a generic message.
    let error = if stage == "error" && !message.is_empty() {
        Some(message.clone())
    } else {
        None
    };
    Some(json!({
        "stage": stage,
        "message": message,
        "percent": percent,
        "error": error,
        "at": now_millis(),
    }))
}

/// Add running-vs-on-disk skew fields and guidance to an updater apply result. A swap-pending
/// install is still reported as updated (the user only needs a restart); an out-of-sync install
/// keeps the updater result but gets the repair guidance in its message.
fn attach_skew_to_updater_result(
    mut result: Value,
    skew: &hermes_agent_rs::operations::VersionSkew,
) -> Value {
    let Some(object) = result.as_object_mut() else {
        return result;
    };
    let guidance = skew.guidance();
    object.insert("runningVersion".into(), json!(skew.running));
    object.insert("installedVersion".into(), json!(skew.on_disk));
    object.insert("bundleSwapPending".into(), json!(skew.swap_pending));
    object.insert("bundleOutOfSync".into(), json!(skew.out_of_sync));
    if let Some(guidance) = guidance {
        object.insert("skewMessage".into(), json!(guidance));
        if object.get("message").and_then(Value::as_str).is_some() {
            let combined = format!(
                "{} {guidance}",
                object.get("message").and_then(Value::as_str).unwrap_or("")
            );
            object.insert("message".into(), json!(combined.trim()));
        }
    }
    result
}

fn release_entry(payload: &Value) -> Option<(String, String)> {
    let tag = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())?
        .to_owned();
    let url = payload
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some((tag, url))
}

/// Pick the highest non-draft, non-prerelease release tag on the version
/// ordering (`v1.1.2-rs` < `v1.1.2-p1-rs` < `v1.1.2-p2-rs`), independent of the
/// order GitHub returns releases in.
fn select_latest_release(releases: &[Value]) -> Option<(String, String)> {
    let mut best: Option<(String, String)> = None;
    for release in releases {
        if release.get("draft").and_then(Value::as_bool) == Some(true)
            || release.get("prerelease").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some((tag, url)) = release_entry(release) else {
            continue;
        };
        match &best {
            None => best = Some((tag, url)),
            Some((current_tag, _)) => {
                if version_gt(&tag, current_tag).unwrap_or(false) {
                    best = Some((tag, url));
                }
            }
        }
    }
    best
}

fn release_from_body(text: &str) -> Option<(String, String)> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    if let Some(releases) = parsed.as_array() {
        return select_latest_release(releases);
    }
    release_entry(&parsed)
}

fn updates_check_with(
    repo: &str,
    current: &str,
    fetched_at: u64,
    fetch: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>,
) -> Value {
    let releases_url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let latest_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let mut first_error = None;
    let mut selected = None;
    for url in [&releases_url, &latest_url] {
        match fetch(url) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                if let Some(found) = release_from_body(&text) {
                    selected = Some(found);
                    break;
                }
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    let Some((tag, url)) = selected else {
        if let Some(error) = first_error {
            return json!({
                "supported": true,
                "ok": false,
                "reason": "offline",
                "message": format!("Release check unavailable: {error}"),
                "currentVersion": current,
                "fetchedAt": fetched_at,
            });
        }
        return json!({
            "supported": true,
            "ok": false,
            "reason": "no-release",
            "message": "The release feed returned no release tag.",
            "currentVersion": current,
            "fetchedAt": fetched_at,
        });
    };
    let available = version_gt(&tag, current).unwrap_or(false);
    let html_url = if url.is_empty() {
        format!("https://github.com/{repo}/releases/latest")
    } else {
        url
    };
    json!({
        "supported": true,
        "ok": true,
        "updateAvailable": available,
        "currentVersion": current,
        "latestTag": if available { tag.clone() } else { String::new() },
        "releaseUrl": html_url,
        "mechanism": "external",
        "fetchedAt": fetched_at,
    })
}

pub fn updates_check() -> Value {
    let current = hermes_agent_rs::operations::build_version();
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let repo = std::env::var("HERMEX_RELEASES_REPO").unwrap_or_else(|_| UPDATE_REPO.to_string());
    let mut fetch = |url: &str| fetch_bytes(url, 8 * 1024 * 1024);
    updates_check_with(&repo, current, fetched_at, &mut fetch)
}

fn spawn_detached(cmd: &str, args: &[&str], envs: &[(&str, &str)]) -> Result<(), String> {
    let mut command = crate::util::hidden_command(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch {cmd}: {e}"))
}

pub fn reveal_path(payload: &Value) -> Value {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if path.is_empty() {
        return json!({ "ok": false, "error": "Missing path." });
    }
    let target = std::path::Path::new(path);
    if !target.exists() {
        return json!({ "ok": false, "error": "That path does not exist." });
    }
    #[cfg(target_os = "linux")]
    {
        let open_target = if target.is_dir() {
            target.to_path_buf()
        } else {
            target.parent().unwrap_or(target).to_path_buf()
        };
        if let Err(err) = spawn_detached("xdg-open", &[&open_target.to_string_lossy()], &[]) {
            return json!({ "ok": false, "error": err });
        }
        json!({ "ok": true })
    }
    #[cfg(windows)]
    {
        let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let arg = format!("/select,{}", resolved.to_string_lossy());
        if let Err(err) = spawn_detached("explorer.exe", &[&arg], &[]) {
            return json!({ "ok": false, "error": err });
        }
        json!({ "ok": true })
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        json!({ "ok": false, "error": "Revealing paths is not implemented on this platform." })
    }
}

pub fn open_dir(payload: &Value) -> Value {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if path.is_empty() {
        return json!({ "ok": false, "error": "Missing path." });
    }
    if let Err(err) = std::fs::create_dir_all(path) {
        return json!({ "ok": false, "error": err.to_string() });
    }
    #[cfg(target_os = "linux")]
    {
        if let Err(err) = spawn_detached("xdg-open", &[path], &[]) {
            return json!({ "ok": false, "error": err });
        }
        json!({ "ok": true })
    }
    #[cfg(windows)]
    {
        if let Err(err) = spawn_detached("explorer.exe", &[path], &[]) {
            return json!({ "ok": false, "error": err });
        }
        json!({ "ok": true })
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = path;
        json!({ "ok": false, "error": "Opening folders is not implemented on this platform." })
    }
}

pub fn git_root(payload: &Value) -> Value {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw.is_empty() {
        return Value::Null;
    }
    let start = std::path::Path::new(raw);
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent().map(|p| p.to_path_buf()).unwrap_or_default()
    };
    while !current.as_os_str().is_empty() {
        if current.join(".git").exists() {
            return json!(current.to_string_lossy());
        }
        if !current.pop() {
            break;
        }
    }
    Value::Null
}

fn html_decode(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .trim()
        .to_string()
}

pub fn fetch_link_title(payload: &Value) -> String {
    let url = payload
        .as_str()
        .or_else(|| payload.get("url").and_then(|v| v.as_str()))
        .unwrap_or("");
    if url.is_empty() || url.len() > 8192 {
        return String::new();
    }
    let Ok(bytes) = fetch_bytes(url, 512 * 1024) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lower = text.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return String::new();
    };
    let Some(gt) = lower[start..].find('>') else {
        return String::new();
    };
    let body_start = start + gt + 1;
    let Some(end_rel) = lower[body_start..].find("</title>") else {
        return String::new();
    };
    let title = html_decode(&text[body_start..body_start + end_rel]);
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(300).collect()
}

pub fn resolve_favicon(payload: &Value) -> String {
    let url = payload
        .as_str()
        .or_else(|| payload.get("url").and_then(|v| v.as_str()))
        .unwrap_or("");
    let Some(scheme_end) = url.find("://") else {
        return String::new();
    };
    let rest = &url[scheme_end + 3..];
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let origin = format!("{}://{}", &url[..scheme_end], &rest[..host_end]);
    let favicon_url = format!("{origin}/favicon.ico");
    match fetch_bytes(&favicon_url, 512 * 1024) {
        Ok(bytes) if !bytes.is_empty() => {
            format!(
                "data:image/x-icon;base64,{}",
                crate::util::b64_encode(&bytes)
            )
        }
        _ => String::new(),
    }
}

pub fn normalize_preview_target(payload: &Value) -> Value {
    let target = payload
        .get("target")
        .or_else(|| payload.get("url"))
        .and_then(|v| v.as_str())
        .or_else(|| payload.as_str())
        .unwrap_or("")
        .trim();
    if target.is_empty() {
        return Value::Null;
    }
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let label = target
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .unwrap_or(target);
        return json!({
            "kind": "url",
            "label": label,
            "source": target,
            "url": target,
            "renderMode": "preview",
        });
    }
    let base_dir = payload
        .get("baseDir")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let path = if lower.starts_with("file://") {
        std::path::PathBuf::from(crate::files::preview_path_from_url(target))
    } else {
        let raw = std::path::Path::new(target);
        if raw.is_absolute() {
            raw.to_path_buf()
        } else if let Some(base) = base_dir {
            std::path::Path::new(base).join(raw)
        } else {
            raw.to_path_buf()
        }
    };
    let path_str = path.to_string_lossy().into_owned();
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&path_str)
        .to_string();
    let meta = std::fs::metadata(&path).ok();
    let mime = crate::util::mime_for_path(&path_str);
    let language = crate::util::language_for_path(&path_str);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let preview_kind = match &meta {
        None => "missing",
        Some(m) if m.is_dir() => "directory",
        Some(_) => match ext.as_str() {
            "html" | "htm" => "html",
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "avif" => "image",
            "pdf" => "pdf",
            _ if mime.starts_with("text/") || language != "Plain text" => "text",
            _ => "binary",
        },
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut value = json!({
        "kind": "file",
        "label": label,
        "source": target,
        "path": path_str,
        "url": crate::watchers::file_url(&path, stamp),
        "mimeType": mime,
        "language": language,
        "previewKind": preview_kind,
        "renderMode": "preview",
        "binary": matches!(preview_kind, "binary" | "image" | "pdf"),
    });
    if let Some(meta) = meta {
        value["byteSize"] = json!(meta.len());
        value["large"] = json!(meta.len() > 8 * 1024 * 1024);
    }
    value
}

pub fn sanitize_workspace_cwd(payload: &Value) -> Value {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("cwd").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim();
    let cwd = raw.replace('\0', "");
    json!({ "cwd": cwd, "sanitized": cwd != raw })
}

/// Save a local workspace file (or a gateway download) through a save dialog.
pub fn save_gateway_file(payload: &Value) -> Result<Value, String> {
    let path = payload.get("path").and_then(|v| v.as_str()).unwrap_or("");
    if path.is_empty() {
        return Err("Missing gateway file path".into());
    }
    let source = std::path::Path::new(path);
    if !source.is_file() {
        return Err("Gateway file not found".into());
    }
    let bytes = std::fs::read(source).map_err(|e| e.to_string())?;
    let suggested = payload
        .get("suggestedName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let fallback = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download")
        .to_string();
    let name = if !suggested.is_empty() {
        crate::files::sanitize_name(&suggested, &fallback)
    } else {
        fallback
    };
    let downloads = std::path::Path::new(&crate::profile_home()).join("Downloads");
    let _ = std::fs::create_dir_all(&downloads);
    let options = json!({
        "title": "Save file",
        "defaultPath": downloads.join(&name).to_string_lossy(),
    });
    files::save_download_to_dialog(&bytes, &options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_progress_lines_carry_only_real_stage_and_percent() {
        let progress = parse_update_progress(
            r#"{"hermexUpdateProgress":true,"stage":"fetch","message":"archive downloaded, SHA-256 matched","percent":60}"#,
        )
        .expect("an updater progress line must parse");
        assert_eq!(progress.get("stage").and_then(Value::as_str), Some("fetch"));
        assert_eq!(
            progress.get("message").and_then(Value::as_str),
            Some("archive downloaded, SHA-256 matched")
        );
        assert_eq!(progress.get("percent").and_then(Value::as_u64), Some(60));
        assert!(progress.get("at").and_then(Value::as_u64).is_some());

        // A step with no measurable progress reports no percent rather than a made-up one.
        let installing = parse_update_progress(
            r#"{"hermexUpdateProgress":true,"stage":"update","message":"Checking staged binary --version before swap...","percent":null}"#,
        )
        .expect("a progress line without a percent must still parse");
        assert_eq!(
            installing.get("stage").and_then(Value::as_str),
            Some("update")
        );
        assert!(
            installing.get("percent").is_none() || installing.get("percent").unwrap().is_null()
        );

        // A failure carries the real error text.
        let failed = parse_update_progress(
            r#"{"hermexUpdateProgress":true,"stage":"error","message":"staged binary failed `--version`; nothing was swapped","percent":null}"#,
        )
        .expect("a failure progress line must parse");
        assert_eq!(failed.get("stage").and_then(Value::as_str), Some("error"));
        assert_eq!(
            failed.get("message").and_then(Value::as_str),
            Some("staged binary failed `--version`; nothing was swapped")
        );
        // A failure carries the real error text in `error` too, so the screen can show it.
        assert_eq!(
            failed.get("error").and_then(Value::as_str),
            Some("staged binary failed `--version`; nothing was swapped")
        );

        // A successful stage has no error text.
        let fetched = parse_update_progress(
            r#"{"hermexUpdateProgress":true,"stage":"fetch","message":"archive downloaded, SHA-256 matched","percent":60}"#,
        )
        .expect("a progress line must parse");
        assert!(fetched.get("error").unwrap().is_null());
    }

    #[test]
    fn unrelated_updater_output_is_never_treated_as_progress() {
        // Plain updater chatter, JSON without the tag, and garbage must all be ignored:
        // only the updater's own tagged lines may drive the update screen's progress.
        assert!(parse_update_progress("→ Check latest release").is_none());
        assert!(parse_update_progress(r#"{"stage":"fetch","percent":50}"#).is_none());
        assert!(parse_update_progress("not json at all").is_none());
        assert!(
            parse_update_progress(r#"{"hermexUpdateProgress":true,"stage":"","message":"x"}"#)
                .is_none()
        );
        assert!(parse_update_progress(r#"{"hermexUpdateProgress":true,"message":"x"}"#).is_none());
    }

    #[test]
    fn updater_progress_percent_is_capped_at_one_hundred() {
        let progress = parse_update_progress(
            r#"{"hermexUpdateProgress":true,"stage":"done","message":"Hermex upgraded: 1.1.2-p3-rs → 1.1.2-p4-rs","percent":140}"#,
        )
        .expect("an oversized percent must still parse");
        assert_eq!(progress.get("percent").and_then(Value::as_u64), Some(100));
    }

    #[test]
    fn version_gt_orders_patch_tags_numerically() {
        assert_eq!(parse_version("v1.1.2-rs"), Some((vec![1, 1, 2], 0)));
        assert_eq!(parse_version("1.1.2-p1-rs"), Some((vec![1, 1, 2], 1)));
        assert_eq!(parse_version("v1.1.2-p2-rs"), Some((vec![1, 1, 2], 2)));
        assert_eq!(version_gt("v1.1.2-p1-rs", "1.1.2-rs"), Some(true));
        assert_eq!(version_gt("v1.1.2-p2-rs", "1.1.2-p1-rs"), Some(true));
        assert_eq!(version_gt("v1.1.2-p10-rs", "1.1.2-p2-rs"), Some(true));
        assert_eq!(version_gt("v1.1.2-p1-rs", "1.1.2-p2-rs"), Some(false));
        assert_eq!(version_gt("v1.1.2-p2-rs", "1.1.2-p2-rs"), Some(false));
        assert_eq!(version_gt("v1.1.2-rs", "1.1.2"), Some(false));
        assert_eq!(version_gt("not-a-version", "1.1.2"), None);
    }

    #[test]
    fn latest_release_selection_prefers_highest_patch_tag() {
        let releases = vec![
            json!({"tag_name": "v1.1.2-p1-rs", "html_url": "p1"}),
            json!({"tag_name": "v1.1.2-p10-rs", "draft": true, "html_url": "draft"}),
            json!({"tag_name": "v1.1.2-p11-rs", "prerelease": true, "html_url": "pre"}),
            json!({"tag_name": "v1.1.2-p2-rs", "html_url": "p2"}),
            json!({"tag_name": "v1.1.2-rs", "html_url": "base"}),
        ];
        assert_eq!(
            select_latest_release(&releases),
            Some(("v1.1.2-p2-rs".to_owned(), "p2".to_owned()))
        );
    }

    #[test]
    fn update_check_reports_patch_update_and_never_offers_downgrade() {
        let payload = serde_json::to_vec(&json!([
            {"tag_name": "v1.1.2-p1-rs", "html_url": "p1"},
            {"tag_name": "v1.1.2-p2-rs", "html_url": "p2"}
        ]))
        .unwrap();
        let mut fetch = |_url: &str| Ok(payload.clone());
        let from_p1 = updates_check_with("Vonix-Network/Hermex", "1.1.2-p1-rs", 1, &mut fetch);
        assert_eq!(from_p1["ok"], true);
        assert_eq!(from_p1["updateAvailable"], true);
        assert_eq!(from_p1["currentVersion"], "1.1.2-p1-rs");
        assert_eq!(from_p1["latestTag"], "v1.1.2-p2-rs");
        assert_eq!(from_p1["releaseUrl"], "p2");

        let from_base = updates_check_with("Vonix-Network/Hermex", "1.1.2-rs", 1, &mut fetch);
        assert_eq!(from_base["updateAvailable"], true);
        assert_eq!(from_base["latestTag"], "v1.1.2-p2-rs");

        let from_p2 = updates_check_with("Vonix-Network/Hermex", "1.1.2-p2-rs", 1, &mut fetch);
        assert_eq!(from_p2["ok"], true);
        assert_eq!(from_p2["updateAvailable"], false);

        // An older release feed never offers a downgrade to a newer local patch.
        let stale = serde_json::to_vec(&json!({
            "tag_name": "v1.1.2-p1-rs",
            "html_url": "p1"
        }))
        .unwrap();
        let mut fetch_stale = |_url: &str| Ok(stale.clone());
        let current =
            updates_check_with("Vonix-Network/Hermex", "1.1.2-p2-rs", 1, &mut fetch_stale);
        assert_eq!(current["updateAvailable"], false);
    }

    #[test]
    fn update_check_falls_back_to_latest_release_endpoint() {
        let mut fetch = |url: &str| {
            if url.ends_with("/releases?per_page=30") {
                return Err("not found".to_owned());
            }
            Ok(serde_json::to_vec(&json!({
                "tag_name": "v1.1.2-p2-rs",
                "html_url": "latest"
            }))
            .unwrap())
        };
        let value = updates_check_with("Vonix-Network/Hermex", "1.1.2-p1-rs", 1, &mut fetch);
        assert_eq!(value["updateAvailable"], true);
        assert_eq!(value["latestTag"], "v1.1.2-p2-rs");
        assert_eq!(value["releaseUrl"], "latest");
    }

    #[test]
    fn updater_result_carries_skew_guidance() {
        let swapped = hermes_agent_rs::operations::version_skew("1.1.2-p2-rs", Some("1.1.2-p3-rs"));
        let result = attach_skew_to_updater_result(
            json!({"ok": true, "updateAvailable": false, "message": "Hermex is already up to date."}),
            &swapped,
        );
        assert_eq!(result["bundleSwapPending"], true);
        assert_eq!(result["bundleOutOfSync"], false);
        assert_eq!(result["installedVersion"], "1.1.2-p3-rs");
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("Restart Hermex to load the update"));

        let stale = hermes_agent_rs::operations::version_skew("1.1.2-p3-rs", Some("1.1.2-p2-rs"));
        let result = attach_skew_to_updater_result(
            json!({"ok": false, "manual": true, "message": "source build"}),
            &stale,
        );
        assert_eq!(result["bundleSwapPending"], false);
        assert_eq!(result["bundleOutOfSync"], true);
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("Reinstall or repair Hermex"));
    }

    #[test]
    fn updater_output_classification_is_honest() {
        let upgraded = classify_updater_run(
            true,
            "0",
            "✓ Hermex upgraded: v1.1.2-p1-rs → v1.1.2-p2-rs\nRun `hermex --version` (now v1.1.2-p2-rs)",
        );
        assert_eq!(upgraded["ok"], true);
        assert_eq!(upgraded["updateAvailable"], true);
        assert_eq!(upgraded["backendUpdated"], true);
        assert_eq!(upgraded["guiUpdated"], true);
        assert_eq!(upgraded["manualRestart"], true);

        let current = classify_updater_run(
            true,
            "0",
            "→ Checking for updates...\n✓ Hermex is already up to date (v1.1.2-p2-rs, release v1.1.2-p2-rs). No changes made.",
        );
        assert_eq!(current["ok"], true);
        assert_eq!(current["updateAvailable"], false);
        assert_eq!(current["backendUpdated"], false);

        let source = classify_updater_run(
            true,
            "0",
            "→ Checking for updates...\n✓ Hermes is up to date (1.1.2, channel: stable)\nUpdate receipt: /tmp/x.json",
        );
        assert_eq!(source["ok"], false);
        assert_eq!(source["manual"], true);
        assert_eq!(source["updateAvailable"], false);
        assert_eq!(source["backendUpdated"], false);
        assert_eq!(source["guiUpdated"], false);

        let unknown = classify_updater_run(true, "0", "something happened");
        assert_eq!(unknown["ok"], false);
        assert_eq!(unknown["manual"], true);
        assert!(unknown["message"]
            .as_str()
            .unwrap()
            .contains("The update did not replace the installed Hermex app; nothing was changed. Try Update again in the app."));

        let failed = classify_updater_run(false, "1", "✗ SHA-256 mismatch");
        assert_eq!(failed["ok"], false);
        assert!(failed.get("manual").is_none());
        assert!(failed["message"]
            .as_str()
            .unwrap()
            .contains("SHA-256 mismatch"));
    }
}
