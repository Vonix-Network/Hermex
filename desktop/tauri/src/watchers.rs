//! Polling-based file and directory watchers for preview / plugin file change events.

use crate::events;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct Watch {
    path: PathBuf,
    is_dir: bool,
    signature: String,
}

static WATCHES: LazyLock<Mutex<HashMap<String, Watch>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn decode_file_url(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    let decoded = percent_decode(path_part);
    // Strip Windows drive slash: file:///C:/...
    let trimmed = if cfg!(windows)
        && decoded.len() >= 3
        && decoded.starts_with('/')
        && decoded.as_bytes()[2] == b':'
    {
        &decoded[1..]
    } else {
        &decoded[..]
    };
    Some(PathBuf::from(trimmed))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn file_url(path: &Path, cache_bust: u128) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded = raw
        .replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
        .replace('?', "%3F");
    if cfg!(windows) {
        format!("file:///{encoded}?t={cache_bust}")
    } else {
        format!("file://{encoded}?t={cache_bust}")
    }
}

fn file_signature(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => format!(
            "{}:{}:{:?}",
            meta.len(),
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            meta.is_dir()
        ),
        Err(_) => "missing".to_string(),
    }
}

fn dir_signature(path: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(path) else {
        return "missing".to_string();
    };
    let mut rows: Vec<(String, String)> = entries
        .flatten()
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let sig = file_signature(&entry.path());
            (name, sig)
        })
        .collect();
    rows.sort();
    rows.into_iter()
        .map(|(n, s)| format!("{n}={s}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn resolve_watch_target(payload: &Value, is_dir: bool) -> Result<PathBuf, Value> {
    if is_dir {
        let dir = payload
            .as_str()
            .or_else(|| payload.get("dir").and_then(|v| v.as_str()))
            .or_else(|| payload.get("path").and_then(|v| v.as_str()))
            .unwrap_or("");
        if dir.is_empty() {
            return Err(
                json!({ "ok": false, "error": "invalid-path", "message": "No folder to watch." }),
            );
        }
        let path = PathBuf::from(dir);
        if !path.is_dir() {
            return Err(json!({
                "ok": false,
                "error": "not-found",
                "message": "That folder does not exist.",
                "path": dir
            }));
        }
        return Ok(std::fs::canonicalize(&path).unwrap_or(path));
    }
    let raw = payload
        .as_str()
        .or_else(|| payload.get("url").and_then(|v| v.as_str()))
        .or_else(|| payload.get("path").and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw.is_empty() {
        return Err(
            json!({ "ok": false, "error": "invalid-path", "message": "No preview file to watch." }),
        );
    }
    let path = if raw.starts_with("file://") {
        decode_file_url(raw).ok_or_else(
            || json!({ "ok": false, "error": "invalid-path", "message": "Invalid file URL." }),
        )?
    } else if raw.starts_with("http://") || raw.starts_with("https://") {
        return Err(json!({
            "ok": false,
            "error": "unsupported-url",
            "message": "Only local files can be watched for changes.",
            "path": raw
        }));
    } else {
        PathBuf::from(raw)
    };
    if !path.exists() {
        return Err(json!({
            "ok": false,
            "error": "not-found",
            "message": "That file does not exist.",
            "path": path.to_string_lossy()
        }));
    }
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

fn spawn_watch(path: PathBuf, is_dir: bool) -> Result<Value, Value> {
    {
        let watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if watches.len() >= 128 {
            return Err(json!({
                "ok": false,
                "error": "too-many-watches",
                "message": "Too many preview watches are open."
            }));
        }
    }
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let id = format!("watch-{seq}");
    let signature = if is_dir {
        dir_signature(&path)
    } else {
        file_signature(&path)
    };
    {
        let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        watches.insert(
            id.clone(),
            Watch {
                path: path.clone(),
                is_dir,
                signature,
            },
        );
    }
    let thread_id = id.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(220));
        let (still_open, current_path, is_dir) = {
            let watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
            match watches.get(&thread_id) {
                Some(w) => (true, w.path.clone(), w.is_dir),
                None => (false, PathBuf::new(), false),
            }
        };
        if !still_open {
            break;
        }
        let new_sig = if is_dir {
            dir_signature(&current_path)
        } else {
            file_signature(&current_path)
        };
        let mut changed = false;
        let mut removed = false;
        {
            let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = watches.get_mut(&thread_id) {
                if w.signature != new_sig {
                    w.signature = new_sig.clone();
                    changed = true;
                }
            } else {
                removed = true;
            }
        }
        if removed {
            break;
        }
        if changed {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            events::push(
                "preview-file-changed",
                json!({
                    "id": thread_id,
                    "path": current_path.to_string_lossy(),
                    "url": if is_dir { String::new() } else { file_url(&current_path, stamp) },
                }),
            );
        }
    });
    Ok(json!({ "id": id, "path": path.to_string_lossy() }))
}

pub fn watch_preview_file(payload: &Value) -> Value {
    match resolve_watch_target(payload, false).and_then(|p| spawn_watch(p, false)) {
        Ok(v) => v,
        Err(e) => e,
    }
}

pub fn watch_directory(payload: &Value) -> Value {
    match resolve_watch_target(payload, true).and_then(|p| spawn_watch(p, true)) {
        Ok(v) => v,
        Err(e) => e,
    }
}

pub fn stop_preview_file_watch(payload: &Value) -> bool {
    let id = payload
        .as_str()
        .or_else(|| payload.get("id").and_then(|v| v.as_str()))
        .unwrap_or("");
    AllWatches::remove(id)
}

struct AllWatches;
impl AllWatches {
    fn remove(id: &str) -> bool {
        let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        watches.remove(id).is_some()
    }
}
