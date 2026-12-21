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
        if which("xclip")
            && run_with_stdin("xclip", &["-selection", "clipboard"], text.as_bytes())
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
        run_with_stdin("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script], text.as_bytes())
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
            .args([
                "-fsSL",
                "--max-time",
                "25",
                "--max-filesize",
                &limit,
                url,
            ])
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
    Ok(result.get("saved").and_then(|v| v.as_bool()).unwrap_or(false))
}

fn parse_version(text: &str) -> Option<(Vec<u64>, u64)> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let mut segments = trimmed.split(['-', '+']);
    let core = segments.next().unwrap_or(trimmed);
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse::<u64>().ok()).collect();
    let parts = parts.filter(|p| !p.is_empty())?;
    let patch = segments
        .filter_map(|segment| segment.strip_prefix('p'))
        .find_map(|digits| digits.parse::<u64>().ok())
        .unwrap_or(0);
    Some((parts, patch))
}

fn version_gt(latest: &str, current: &str) -> Option<bool> {
    let (a, ap) = parse_version(latest)?;
    let (b, bp) = parse_version(current)?;
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return Some(av > bv);
        }
    }
    Some(ap > bp)
}

pub fn updates_check() -> Value {
    let current = hermes_agent_rs::operations::build_version();
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let repo = std::env::var("HERMEX_RELEASES_REPO").unwrap_or_else(|_| UPDATE_REPO.to_string());
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    match fetch_bytes(&url, 1024 * 1024) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let parsed: Option<Value> = serde_json::from_str(&text).ok();
            let tag = parsed
                .as_ref()
                .and_then(|v| v.get("tag_name").and_then(|t| t.as_str()))
                .unwrap_or("")
                .to_string();
            if tag.is_empty() {
                return json!({
                    "supported": true,
                    "ok": false,
                    "reason": "no-release",
                    "message": "The release feed returned no release tag.",
                    "currentVersion": current,
                    "fetchedAt": fetched_at,
                });
            }
            let available = version_gt(&tag, current).unwrap_or(false);
            let html_url = parsed
                .as_ref()
                .and_then(|v| v.get("html_url").and_then(|t| t.as_str()))
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("https://github.com/{repo}/releases/latest"));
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
        Err(err) => json!({
            "supported": true,
            "ok": false,
            "reason": "offline",
            "message": format!("Release check unavailable: {err}"),
            "currentVersion": current,
            "fetchedAt": fetched_at,
        }),
    }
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
            format!("data:image/x-icon;base64,{}", crate::util::b64_encode(&bytes))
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
    let path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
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
