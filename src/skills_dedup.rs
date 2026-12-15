//! `skill_view` repeat-view dedup registry, ported from the v1.0.4 oracle's
//! `tools/skills_tool_dedup.py`. Per-task cache of `(resolved name, file path)` -> digest of the
//! result served; a byte-identical repeat returns a short JSON "unchanged" stub.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

pub const SKILL_VIEW_DEDUP_CAP: usize = 200;
pub const SKILL_VIEW_DEDUP_MESSAGE: &str = "Skill content unchanged since it was loaded earlier in this conversation — refer to the earlier skill_view result; it is still current and complete. (Re-issued after context compression, this returns the full content again.)";

fn digest(text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in hash {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone)]
struct Entry {
    digest: String,
    tool_call_id: String,
    length: usize,
}

#[derive(Debug, Default)]
pub struct SkillViewDedup {
    tasks: HashMap<String, HashMap<(String, String), Entry>>,
}

impl SkillViewDedup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the "unchanged" stub when this task was already served exactly `result` for this
    /// skill file; otherwise records the digest and returns `None`.
    pub fn dedup_skill_view(
        &mut self,
        task_id: &str,
        name: &str,
        file_path: &str,
        payload: &serde_json::Value,
        result: &str,
        tool_call_id: &str,
    ) -> Option<String> {
        if task_id.is_empty()
            || payload
                .get("setup_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || payload.get("readiness_status").and_then(|v| v.as_str()) == Some("setup_needed")
        {
            return None;
        }
        let resolved = payload
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_string();
        let key = (resolved.clone(), file_path.to_string());
        let digest = digest(result);
        let cache = self.tasks.entry(task_id.to_string()).or_default();
        if let Some(entry) = cache.get(&key) {
            if entry.digest == digest {
                let stub = serde_json::json!({
                    "success": true,
                    "status": "unchanged",
                    "name": resolved,
                    "file": if file_path.is_empty() { "SKILL.md" } else { file_path },
                    "dedup": true,
                    "content_returned": false,
                    "message": SKILL_VIEW_DEDUP_MESSAGE,
                });
                return Some(stub.to_string());
            }
        }
        cache.remove(&key);
        cache.insert(
            key,
            Entry {
                digest,
                tool_call_id: tool_call_id.to_string(),
                length: result.chars().count(),
            },
        );
        while cache.len() > SKILL_VIEW_DEDUP_CAP {
            // FIFO eviction: remove the key inserted earliest in the current order.
            let oldest = cache.keys().next().cloned();
            match oldest {
                Some(key) => {
                    cache.remove(&key);
                }
                None => break,
            }
        }
        None
    }

    /// Forget a view recorded by `tool_call_id` unless `delivered` starts with that whole result.
    pub fn release_replaced_skill_view(
        &mut self,
        task_id: &str,
        tool_call_id: &str,
        delivered: Option<&str>,
    ) {
        if tool_call_id.is_empty() {
            return;
        }
        let Some(cache) = self.tasks.get_mut(task_id) else {
            return;
        };
        let key = cache
            .iter()
            .find(|(_, entry)| entry.tool_call_id == tool_call_id)
            .map(|(key, _)| key.clone());
        let Some(key) = key else {
            return;
        };
        let entry = cache.get(&key).cloned().unwrap();
        let prefix: String = match delivered {
            Some(text) => text.chars().take(entry.length).collect(),
            None => String::new(),
        };
        let delivered_ok = delivered.is_some()
            && delivered
                .map(|text| text.chars().count() >= entry.length)
                .unwrap_or(false)
            && digest(&prefix) == entry.digest;
        if !delivered_ok {
            cache.remove(&key);
        }
    }

    /// `release_replaced_skill_view` for each batch row whose content the turn budget replaced.
    pub fn release_replaced_skill_views(
        &mut self,
        task_id: &str,
        batch: &[serde_json::Value],
        contents_before: &[Option<&str>],
    ) {
        for (message, before) in batch.iter().zip(contents_before.iter()) {
            let tool_call_id = message
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let delivered = message.get("content").and_then(|v| v.as_str());
            if delivered != *before {
                self.release_replaced_skill_view(task_id, tool_call_id, delivered);
            }
        }
    }

    /// Clear the cache (all tasks when `task_id` is `None`).
    pub fn reset(&mut self, task_id: Option<&str>) {
        match task_id {
            Some(id) => {
                self.tasks.remove(id);
            }
            None => self.tasks.clear(),
        }
    }

    pub fn tracked_task_count(&self) -> usize {
        self.tasks.len()
    }
}
