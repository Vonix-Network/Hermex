//! Bounded renderer event queue and live event forwarding to the webview.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, OnceLock};

const MAX_QUEUED_EVENTS: usize = 8192;

static QUEUE: LazyLock<Mutex<VecDeque<Value>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
static EMITTER: OnceLock<tauri::AppHandle> = OnceLock::new();

pub fn set_emitter(app: tauri::AppHandle) {
    let _ = EMITTER.set(app);
}

pub fn push(channel: &str, payload: Value) {
    let entry = json!({ "channel": channel, "payload": payload });
    {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_QUEUED_EVENTS {
            q.pop_front();
        }
        q.push_back(entry.clone());
    }
    if let Some(app) = EMITTER.get() {
        use tauri::Emitter;
        let _ = app.emit("hermex-event", entry);
    }
}

pub fn drain() -> Vec<Value> {
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.drain(..).collect()
}
