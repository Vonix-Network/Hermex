//! Files, attachment staging, text/binary reads, trash, and native dialogs.

use crate::util::{b64_decode, b64_encode, language_for_path, mime_for_path};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const DATA_URL_DEFAULT_LIMIT: u64 = 16 * 1024 * 1024;
const DATA_URL_ATTACH_LIMIT: u64 = 64 * 1024 * 1024;
const TEXT_PREVIEW_LIMIT: usize = 512 * 1024;
pub const STAGE_FILE_LIMIT: usize = 128 * 1024 * 1024;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn staged_dir() -> Result<PathBuf, String> {
    let dir = Path::new(&crate::profile_home()).join("staged");
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create staging folder: {e}"))?;
    Ok(dir)
}

pub fn staged_files_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let profile_home = crate::profile_home();
    let profile = Path::new(&profile_home);
    dirs.push(profile.join("staged"));
    if let Ok(tmp) = std::env::temp_dir().join("hermex-staged").canonicalize() {
        dirs.push(tmp);
    }
    dirs
}

pub fn sanitize_name(name: &str, fallback: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')' | '[' | ']') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']).to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.chars().take(160).collect()
    }
}

fn staged_upload(path: &Path) -> Value {
    json!({
        "install_id": std::env::var("HERMEX_INSTALL_ID").unwrap_or_else(|_| "desktop".to_string()),
        "path": path.to_string_lossy(),
        "profile_home": crate::profile_home(),
    })
}

pub fn stage_bytes(name: &str, mime: Option<&str>, bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() > STAGE_FILE_LIMIT {
        return Err("file is too large to stage".into());
    }
    let display = sanitize_name(name, "attachment");
    let file_name = format!("{}-{}", now_ms(), display);
    let path = staged_dir()?.join(file_name);
    std::fs::write(&path, bytes).map_err(|e| format!("failed to write staged file: {e}"))?;
    let mut value = staged_upload(&path);
    value["displayName"] = json!(display);
    value["mime"] = json!(mime.unwrap_or_else(|| mime_for_path(&display)));
    value["byteSize"] = json!(bytes.len());
    Ok(value)
}

pub fn stage_existing(path: &str) -> Result<Value, String> {
    let source = Path::new(path);
    if !source.is_file() {
        return Err("file does not exist".into());
    }
    let display = sanitize_name(path, "attachment");
    let mut value = staged_upload(source);
    value["displayName"] = json!(display);
    value["mime"] = json!(mime_for_path(path));
    Ok(value)
}

pub fn stage_any(payload: &Value) -> Result<Value, String> {
    if let Some(path) = payload.get("path").and_then(|v| v.as_str()) {
        return stage_existing(path);
    }
    let name = payload
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("attachment");
    let mime = payload.get("mime").and_then(|v| v.as_str());
    let encoded = payload
        .get("dataBase64")
        .and_then(|v| v.as_str())
        .ok_or("stage request missing data")?;
    let bytes = b64_decode(encoded)?;
    stage_bytes(name, mime, &bytes)
}

pub fn save_buffer(payload: &Value) -> Result<Value, String> {
    let encoded = payload
        .get("dataBase64")
        .and_then(|v| v.as_str())
        .ok_or("save-buffer missing data")?;
    let bytes = b64_decode(encoded)?;
    if bytes.len() > STAGE_FILE_LIMIT {
        return Err("image is too large to stage".into());
    }
    let ext: String = payload
        .get("ext")
        .and_then(|v| v.as_str())
        .unwrap_or("png")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let ext = if ext.is_empty() {
        "png".to_string()
    } else {
        ext
    };
    let prefix = payload
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_name(s, "image"))
        .unwrap_or_else(|| "image".to_string());
    let file_name = if prefix.ends_with(&format!(".{ext}")) {
        format!("{}-{}", now_ms(), prefix)
    } else {
        format!("{}-{}.{}", now_ms(), prefix, ext)
    };
    let path = staged_dir()?.join(file_name);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(json!(path.to_string_lossy()))
}

pub fn save_pasted_text(payload: &Value) -> Result<Value, String> {
    let text = payload
        .as_str()
        .or_else(|| payload.get("text").and_then(|v| v.as_str()))
        .ok_or("savePastedText missing text")?;
    let path = staged_dir()?.join(format!("{}-pasted.txt", now_ms()));
    std::fs::write(&path, text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(json!(path.to_string_lossy()))
}

fn read_error(error: &str, message: &str, path: &str) -> Value {
    json!({ "ok": false, "error": error, "message": message, "path": path })
}

pub fn read_data_url(payload: &Value, attach: bool) -> Value {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if path.is_empty() {
        return read_error("invalid", "Path is required.", path);
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            let code = if err.kind() == std::io::ErrorKind::NotFound {
                "missing"
            } else {
                "unreadable"
            };
            return read_error(code, &err.to_string(), path);
        }
    };
    if !meta.is_file() {
        return read_error("not-file", "Path is not a regular file.", path);
    }
    let limit = if attach {
        DATA_URL_ATTACH_LIMIT
    } else {
        DATA_URL_DEFAULT_LIMIT
    };
    if meta.len() > limit {
        return read_error(
            "too-large",
            &format!(
                "File is {} bytes, above the {} byte limit.",
                meta.len(),
                limit
            ),
            path,
        );
    }
    match std::fs::read(path) {
        Ok(bytes) => json!(format!(
            "data:{};base64,{}",
            mime_for_path(path),
            b64_encode(&bytes)
        )),
        Err(err) => read_error("unreadable", &err.to_string(), path),
    }
}

pub fn read_text(payload: &Value) -> Value {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    let full = payload
        .get("full")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            let code = if err.kind() == std::io::ErrorKind::NotFound {
                "missing"
            } else {
                "unreadable"
            };
            return read_error(code, &err.to_string(), path);
        }
    };
    if !meta.is_file() {
        return read_error("not-file", "Path is not a regular file.", path);
    }
    let cap = if full {
        DATA_URL_ATTACH_LIMIT as usize
    } else {
        TEXT_PREVIEW_LIMIT
    };
    let mut bytes = Vec::new();
    match std::fs::File::open(path).and_then(|f| {
        use std::io::Read;
        let mut take = f.take(cap as u64);
        take.read_to_end(&mut bytes).map(|_| ())
    }) {
        Ok(()) => {}
        Err(err) => return read_error("unreadable", &err.to_string(), path),
    }
    let truncated = (meta.len() as usize) > bytes.len();
    let binary = bytes.iter().take(8192).any(|b| *b == 0);
    let text = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    json!({
        "path": path,
        "text": text,
        "binary": binary,
        "byteSize": meta.len(),
        "truncated": truncated,
        "mimeType": mime_for_path(path),
        "language": language_for_path(path),
    })
}

pub fn read_dir(payload: &Value) -> Value {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    let entries = match std::fs::read_dir(path) {
        Ok(read) => {
            let mut entries: Vec<Value> = read
                .filter_map(|item| item.ok())
                .map(|entry| {
                    let entry_path = entry.path();
                    let is_directory = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    json!({
                        "name": entry.file_name().to_string_lossy(),
                        "path": entry_path.to_string_lossy(),
                        "isDirectory": is_directory,
                    })
                })
                .collect();
            entries.sort_by(|a, b| {
                let ad = a
                    .get("isDirectory")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let bd = b
                    .get("isDirectory")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                bd.cmp(&ad).then_with(|| {
                    a.get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase()
                        .cmp(
                            &b.get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_lowercase(),
                        )
                })
            });
            entries
        }
        Err(err) => {
            return json!({ "entries": [], "error": err.to_string() });
        }
    };
    json!({ "entries": entries })
}

pub fn rename_path(payload: &Value) -> Result<Value, String> {
    let path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("renamePath missing path")?;
    let new_name = payload
        .get("newName")
        .and_then(|v| v.as_str())
        .ok_or("renamePath missing newName")?
        .trim();
    if new_name.is_empty()
        || new_name == "."
        || new_name == ".."
        || new_name.contains('/')
        || new_name.contains('\\')
        || new_name.contains('\0')
    {
        return Err("invalid file name".into());
    }
    let source = Path::new(path);
    if !source.exists() {
        return Err("path does not exist".into());
    }
    let parent = source.parent().ok_or("path has no parent folder")?;
    let target = parent.join(new_name);
    if target.exists() && target != source {
        return Err("a file with that name already exists".into());
    }
    std::fs::rename(source, &target).map_err(|e| e.to_string())?;
    Ok(json!({ "path": target.to_string_lossy() }))
}

pub fn write_text_file(payload: &Value) -> Result<Value, String> {
    let path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("writeTextFile missing path")?;
    let content = payload
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or("writeTextFile missing content")?;
    if content.len() > 8 * 1024 * 1024 {
        return Err("text file is too large to write".into());
    }
    let target = Path::new(path);
    let parent = target.parent().ok_or("path has no parent folder")?;
    if !parent.is_dir() {
        return Err("parent folder does not exist".into());
    }
    std::fs::write(target, content.as_bytes()).map_err(|e| e.to_string())?;
    Ok(json!({ "path": target.to_string_lossy() }))
}

fn trash_dir_linux() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })?;
    Some(data_home.join("Trash"))
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn trash_linux(path: &Path) -> Result<(), String> {
    let trash = trash_dir_linux().ok_or("cannot resolve trash folder")?;
    let files_dir = trash.join("files");
    let info_dir = trash.join("info");
    std::fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&info_dir).map_err(|e| e.to_string())?;
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("item")
        .to_string();
    let mut candidate = base.clone();
    let mut counter = 1;
    while files_dir.join(&candidate).exists()
        || info_dir.join(format!("{candidate}.trashinfo")).exists()
    {
        counter += 1;
        candidate = format!("{base}.{counter}");
    }
    let dest = files_dir.join(&candidate);
    let original = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let info = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(&original.to_string_lossy()),
        chrono_like_now()
    );
    std::fs::write(info_dir.join(format!("{candidate}.trashinfo")), info)
        .map_err(|e| e.to_string())?;
    if std::fs::rename(path, &dest).is_err() {
        // Cross-filesystem: copy then remove.
        if path.is_dir() {
            copy_dir_recursive(path, &dest)?;
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
        } else {
            std::fs::copy(path, &dest).map_err(|e| e.to_string())?;
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = dst.join(entry.file_name());
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn chrono_like_now() -> String {
    // Minimal UTC timestamp without a date crate.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let day_secs = secs % 86400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        year,
        month,
        day,
        day_secs / 3600,
        (day_secs % 3600) / 60,
        day_secs % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

#[cfg(windows)]
fn trash_windows(path: &Path) -> Result<(), String> {
    let script = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName Microsoft.VisualBasic
$p=$env:HERMEX_TRASH_PATH
if (Test-Path -LiteralPath $p -PathType Container) {
  [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($p,'OnlyErrorDialogs','SendToRecycleBin')
} else {
  [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($p,'OnlyErrorDialogs','SendToRecycleBin')
}
"#;
    let status = crate::util::hidden_command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("HERMEX_TRASH_PATH", path)
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("failed to move item to the recycle bin".into())
    }
}

pub fn trash_path(payload: &Value) -> Result<Value, String> {
    let path = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .ok_or("trashPath missing path")?;
    if path.trim().is_empty() || path == "/" {
        return Err("refusing to trash that path".into());
    }
    let target = Path::new(path);
    if !target.exists() {
        return Ok(json!(false));
    }
    #[cfg(windows)]
    trash_windows(target)?;
    #[cfg(all(unix, not(windows)))]
    trash_linux(target)?;
    Ok(json!(true))
}

fn dialog_filter(filters: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(list) = filters.as_array() {
        for filter in list {
            let name = filter
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Files");
            let exts: Vec<String> = filter
                .get("extensions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|e| e.as_str())
                        .map(|e| format!("*.{e}"))
                        .collect()
                })
                .unwrap_or_default();
            if !exts.is_empty() {
                parts.push(format!("{name} | {}", exts.join(" ")));
            }
        }
    }
    parts.join(" | ")
}

#[cfg(target_os = "linux")]
fn run_picker(cmd: &str, args: &[String]) -> Option<Vec<String>> {
    let output = crate::util::hidden_command(cmd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let values: Vec<String> = text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values)
    }
}

fn select_paths_blocking(options: &Value) -> Vec<String> {
    let title = options
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Choose files");
    let default_path = options
        .get("defaultPath")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let directories = options
        .get("directories")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let multiple = options
        .get("multiple")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let filters = options.get("filters").cloned().unwrap_or(Value::Null);

    #[cfg(target_os = "linux")]
    {
        // Prefer zenity, fall back to kdialog.
        let zenity = crate::util::hidden_command("zenity")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if zenity {
            let mut args: Vec<String> = vec!["--file-selection".into()];
            if directories {
                args.push("--directory".into());
            }
            if multiple && !directories {
                args.push("--multiple".into());
                args.push("--separator=\n".into());
            }
            if !directories && multiple && filters.is_array() {
                // zenity's --file-filter takes one pattern list per call.
                if let Some(list) = filters.as_array() {
                    for filter in list {
                        let name = filter
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Files");
                        let exts: Vec<String> = filter
                            .get("extensions")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|e| e.as_str())
                                    .map(|e| format!("*.{e}"))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !exts.is_empty() {
                            args.push(format!("--file-filter={name} | {}", exts.join(" ")));
                        }
                    }
                }
            }
            if !default_path.is_empty() {
                let base = if directories {
                    default_path.to_string()
                } else {
                    default_path.to_string()
                };
                args.push(format!("--filename={base}"));
            }
            if !title.is_empty() {
                args.push(format!("--title={title}"));
            }
            if let Some(paths) = run_picker("zenity", &args) {
                return paths;
            }
        }
        let kdialog = crate::util::hidden_command("kdialog")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if kdialog {
            let mut args: Vec<String> = vec![
                if directories {
                    "--getexistingdirectory".into()
                } else {
                    "--getopenfilename".into()
                },
                if directories {
                    default_path.to_string()
                } else if default_path.is_empty() {
                    ".".to_string()
                } else {
                    default_path.to_string()
                },
            ];
            if !directories && multiple {
                args.push("--multiple".into());
                args.push("--separate-output".into());
            }
            let filter = dialog_filter(&filters);
            if !directories && !filter.is_empty() {
                args.push("--filter".into());
                args.push(filter);
            }
            if let Some(paths) = run_picker("kdialog", &args) {
                return paths;
            }
        }
        Vec::new()
    }
    #[cfg(windows)]
    {
        let spec = json!({
            "title": title,
            "defaultPath": default_path,
            "directories": directories,
            "multiple": multiple,
            "filters": filters,
        });
        let script = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
$opt = $env:HERMEX_DIALOG_OPTIONS | ConvertFrom-Json
$result = @()
if ($opt.directories) {
  $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
  if ($opt.title) { $dlg.Description = $opt.title }
  if ($opt.defaultPath) { $dlg.SelectedPath = $opt.defaultPath }
  if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $result += $dlg.SelectedPath }
} else {
  $dlg = New-Object System.Windows.Forms.OpenFileDialog
  if ($opt.title) { $dlg.Title = $opt.title }
  if ($opt.defaultPath) { $dlg.InitialDirectory = $opt.defaultPath }
  $dlg.Multiselect = [bool]$opt.multiple
  $filters = @()
  foreach ($f in $opt.filters) {
    $patterns = @()
    foreach ($e in $f.extensions) { $patterns += "*." + $e }
    if ($patterns.Count -gt 0) { $filters += ($f.name + "|" + ($patterns -join ";")) }
  }
  if ($filters.Count -gt 0) { $dlg.Filter = ($filters -join "|") }
  if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $result = $dlg.FileNames }
}
$result | ConvertTo-Json -Compress
"#;
        if let Ok(output) = crate::util::hidden_command("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .env("HERMEX_DIALOG_OPTIONS", spec.to_string())
            .output()
        {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
                    match value {
                        Value::Array(arr) => {
                            return arr
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        }
                        Value::String(s) => return vec![s],
                        _ => return Vec::new(),
                    }
                }
            }
        }
        Vec::new()
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = (title, default_path, directories, multiple, filters);
        Vec::new()
    }
}

pub fn select_paths(payload: &Value) -> Value {
    json!(select_paths_blocking(payload))
}

fn select_save_blocking(options: &Value) -> Option<String> {
    let title = options
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Save file");
    let default_path = options
        .get("defaultPath")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let filters = options.get("filters").cloned().unwrap_or(Value::Null);

    #[cfg(target_os = "linux")]
    {
        let zenity = crate::util::hidden_command("zenity")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if zenity {
            let mut args: Vec<String> = vec!["--file-selection".into(), "--save".into()];
            if !title.is_empty() {
                args.push(format!("--title={title}"));
            }
            if !default_path.is_empty() {
                args.push(format!("--filename={default_path}"));
            }
            return run_picker("zenity", &args).and_then(|mut paths| paths.drain(..).next());
        }
        let kdialog = crate::util::hidden_command("kdialog")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if kdialog {
            let mut args: Vec<String> = vec![
                "--getsavefilename".into(),
                if default_path.is_empty() {
                    ".".to_string()
                } else {
                    default_path.to_string()
                },
            ];
            let filter = dialog_filter(&filters);
            if !filter.is_empty() {
                args.push("--filter".into());
                args.push(filter);
            }
            return run_picker("kdialog", &args).and_then(|mut paths| paths.drain(..).next());
        }
        None
    }
    #[cfg(windows)]
    {
        let spec = json!({ "title": title, "defaultPath": default_path, "filters": filters });
        let script = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
$opt = $env:HERMEX_DIALOG_OPTIONS | ConvertFrom-Json
$dlg = New-Object System.Windows.Forms.SaveFileDialog
if ($opt.title) { $dlg.Title = $opt.title }
if ($opt.defaultPath) { $dlg.FileName = $opt.defaultPath }
$filters = @()
foreach ($f in $opt.filters) {
  $patterns = @()
  foreach ($e in $f.extensions) { $patterns += "*." + $e }
  if ($patterns.Count -gt 0) { $filters += ($f.name + "|" + ($patterns -join ";")) }
}
if ($filters.Count -gt 0) { $dlg.Filter = ($filters -join "|") }
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $dlg.FileName } else { "" }
"#;
        if let Ok(output) = crate::util::hidden_command("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .env("HERMEX_DIALOG_OPTIONS", spec.to_string())
            .output()
        {
            if output.status.success() {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
        None
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = (title, default_path, filters);
        None
    }
}

pub fn select_save_path(payload: &Value) -> Value {
    match select_save_blocking(payload) {
        Some(path) => json!(path),
        None => Value::Null,
    }
}

pub fn save_text_file_as(payload: &Value) -> Result<Value, String> {
    let content = payload
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or("saveTextFileAs missing content")?;
    let options = json!({
        "title": payload.get("title").cloned().unwrap_or(json!("Save file")),
        "defaultPath": payload.get("defaultPath").cloned().unwrap_or(Value::Null),
        "filters": payload.get("filters").cloned().unwrap_or(Value::Null),
    });
    let Some(path) = select_save_blocking(&options) else {
        return Ok(json!({ "saved": false, "canceled": true }));
    };
    std::fs::write(&path, content.as_bytes()).map_err(|e| e.to_string())?;
    Ok(json!({ "saved": true, "path": path }))
}

pub fn select_folder_blocking(title: &str, default_path: Option<&str>) -> Option<String> {
    let options = json!({
        "title": title,
        "defaultPath": default_path,
        "directories": true,
        "multiple": false,
    });
    select_paths_blocking(&options).into_iter().next()
}

pub fn save_download_to_dialog(bytes: &[u8], options: &Value) -> Result<Value, String> {
    let Some(path) = select_save_blocking(options) else {
        return Ok(json!({ "saved": false, "canceled": true }));
    };
    let mut file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    Ok(json!({ "saved": true, "path": path }))
}

/// URL -> local path for `file://` previews.
pub fn preview_path_from_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(rest);
        #[cfg(windows)]
        {
            let trimmed = decoded.trim_start_matches('/');
            // C:/path -> C:\path
            if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
                return trimmed.replace('/', "\\");
            }
        }
        return decoded;
    }
    url.to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_staged_path(path: &Path) -> bool {
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return false;
    };
    staged_files_dirs()
        .into_iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|dir| canonical.starts_with(&dir))
}

pub fn staged_upload_for_path(payload: &Value) -> Value {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw.is_empty() {
        return Value::Null;
    }
    let path = Path::new(raw);
    if !path.is_file() || !is_staged_path(path) {
        return Value::Null;
    }
    staged_upload(path)
}

pub fn staged_display_name(payload: &Value) -> String {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw.is_empty() {
        return String::new();
    }
    let path = Path::new(raw);
    if !is_staged_path(path) {
        return String::new();
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    // Strip the `<millis>-` uniqueness prefix added by stage_bytes/unique_name.
    match name.split_once('-') {
        Some((prefix, rest)) if !rest.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) => {
            rest.to_string()
        }
        _ => name,
    }
}

pub fn staged_media_mime(payload: &Value) -> String {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    let path = Path::new(raw);
    if raw.is_empty() || !is_staged_path(path) {
        return String::new();
    }
    let mime = mime_for_path(raw);
    if mime.starts_with("audio/") || mime.starts_with("video/") {
        mime.to_string()
    } else {
        String::new()
    }
}

pub fn save_image_buffer(payload: &Value) -> Result<Value, String> {
    let encoded = payload
        .get("dataBase64")
        .and_then(|v| v.as_str())
        .ok_or("saveImageBuffer missing data")?;
    let bytes = b64_decode(encoded)?;
    if bytes.len() > STAGE_FILE_LIMIT {
        return Err("image is too large".into());
    }
    let ext: String = payload
        .get("ext")
        .and_then(|v| v.as_str())
        .unwrap_or("png")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let ext = if ext.is_empty() {
        "png".to_string()
    } else {
        ext
    };
    let base = payload
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_name(s, "image"))
        .unwrap_or_else(|| "image".to_string());
    let file_name = if base
        .to_ascii_lowercase()
        .ends_with(&format!(".{}", ext.to_ascii_lowercase()))
    {
        base.clone()
    } else {
        format!("{base}.{ext}")
    };
    let downloads = Path::new(&crate::profile_home()).join("Downloads");
    let _ = std::fs::create_dir_all(&downloads);
    let options = json!({
        "title": "Save image",
        "defaultPath": downloads.join(&file_name).to_string_lossy(),
        "filters": [{ "name": "Images", "extensions": [ext] }],
    });
    save_download_to_dialog(&bytes, &options)
}
