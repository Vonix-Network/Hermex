//! Audio/video eviction policy for outbound provider requests and stale context cleanup.
//!
//! Port of `agent/audio_eviction_policy.py`.

use crate::media_input::{
    self, audio_part_paths, audio_parts_seconds, audio_payload_digest, decide_media_input_mode,
    video_group_path, AUDIO_PART_TYPES,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

pub const AUDIO_DECODED_BYTES_PER_SECOND: usize = 48_000;
pub const OUTBOUND_AUDIO_LIMIT_BYTES: usize = 64 * 1024 * 1024;
pub const OUTBOUND_AUDIO_BUDGET_SECONDS: f64 = 1200.0;
pub const AUDIO_RETIRE_LOW_WATERMARK: f64 = 0.5;
pub const RETIRED: &str = "an earlier clip was removed to stay under the request's audio limit";
pub const UNSUPPORTED: &str = "this model does not take audio input";
pub const COMPACTED: &str = "removed at context compaction";

const TEXT_TYPES: &[&str] = &["text", "input_text"];
const IMAGE_TYPES: &[&str] = &["image_url", "input_image", "image"];

/// Replacement text part for an evicted audio clip.
pub fn audio_marker(reason: &str, path: Option<&str>) -> Value {
    let where_path = match path {
        Some(p) if !p.is_empty() => format!("; file at {p}"),
        _ => String::new(),
    };
    json!({"type": "text", "text": format!("[audio omitted: {reason}{where_path}]")})
}

/// Replacement text part for a collapsed video group.
pub fn video_marker(reason: &str, path: &str) -> Value {
    json!({"type": "text", "text": format!("[video omitted: {reason}; file at {path}]")})
}

pub fn is_audio_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .map(|t| AUDIO_PART_TYPES.contains(&t))
        .unwrap_or(false)
}

fn text_of(part: &Value) -> Option<&str> {
    match part {
        Value::String(s) => Some(s.as_str()),
        Value::Object(o) => {
            let kind = o.get("type").and_then(Value::as_str)?;
            if TEXT_TYPES.contains(&kind) {
                Some(o.get("text").and_then(Value::as_str).unwrap_or(""))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_image_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .map(|t| IMAGE_TYPES.contains(&t))
        .unwrap_or(false)
}

/// The content list of a chat message (unwraps the `_multimodal` envelope).
fn parts_of(msg: &Value) -> Option<&Vec<Value>> {
    let content = msg.as_object()?.get("content")?;
    if let Some(list) = content.as_array() {
        return Some(list);
    }
    let obj = content.as_object()?;
    if obj.get("_multimodal").map(truthy).unwrap_or(false) {
        return obj.get("content").and_then(Value::as_array);
    }
    None
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Copy of `msg` with its content parts replaced; drops stale `api_content`.
fn with_parts(msg: &Value, parts: Vec<Value>) -> Value {
    let mut obj = msg.as_object().cloned().unwrap_or_else(Map::new);
    match obj.get("content").cloned() {
        Some(Value::Object(mut content)) => {
            content.insert("content".into(), Value::Array(parts));
            obj.insert("content".into(), Value::Object(content));
        }
        _ => {
            obj.insert("content".into(), Value::Array(parts));
        }
    }
    obj.remove("api_content");
    Value::Object(obj)
}

/// Run `decide` over every audio part; only messages with a changed part are rewritten.
fn rewrite_audio<F>(messages: &[Value], mut decide: F) -> (Vec<Value>, usize)
where
    F: FnMut(usize, usize, &Value, Option<&str>) -> Option<Value>,
{
    let mut out = Vec::with_capacity(messages.len());
    let mut total_changes = 0usize;
    for (i, msg) in messages.iter().enumerate() {
        let Some(parts) = parts_of(msg) else {
            out.push(msg.clone());
            continue;
        };
        let paths = audio_part_paths(parts);
        let mut new_parts = Vec::with_capacity(parts.len());
        let mut audio_idx = 0usize;
        let mut msg_changed = false;
        for (j, part) in parts.iter().enumerate() {
            if !is_audio_part(part) {
                new_parts.push(part.clone());
                continue;
            }
            let path = paths.get(audio_idx).and_then(|p| p.as_deref());
            audio_idx += 1;
            match decide(i, j, part, path) {
                Some(replacement) => {
                    new_parts.push(replacement);
                    total_changes += 1;
                    msg_changed = true;
                }
                None => new_parts.push(part.clone()),
            }
        }
        if msg_changed {
            out.push(with_parts(msg, new_parts));
        } else {
            out.push(msg.clone());
        }
    }
    (out, total_changes)
}

/// One audio clip's identity within the outbound message list.
#[derive(Debug, Clone)]
struct Clip {
    msg_idx: usize,
    part_idx: usize,
    key: String,
    seconds: f64,
    known: bool,
}

fn clips(messages: &[Value]) -> Vec<Clip> {
    let mut found: Vec<Clip> = Vec::new();
    for (i, msg) in messages.iter().enumerate() {
        let Some(parts) = parts_of(msg) else {
            continue;
        };
        for (j, seconds, known) in audio_parts_seconds(parts) {
            let digest = audio_payload_digest(&parts[j]);
            found.push(Clip {
                msg_idx: i,
                part_idx: j,
                key: digest,
                seconds,
                known,
            });
        }
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut keyed = Vec::with_capacity(found.len());
    for mut clip in found.into_iter().rev() {
        let count = seen.entry(clip.key.clone()).or_insert(0);
        *count += 1;
        clip.key = format!("{}#{}", clip.key, *count);
        keyed.push(clip);
    }
    keyed.reverse();
    keyed
}

/// Decoded PCM size of a clip of `seconds` at 48 kHz mono 16-bit.
pub fn decoded_audio_bytes(seconds: f64) -> usize {
    (seconds * AUDIO_DECODED_BYTES_PER_SECOND as f64) as usize
}

/// Budget seconds from a configured value; non-positive/invalid falls back to 1200.
pub fn outbound_audio_budget_seconds(configured: f64) -> f64 {
    if configured > 0.0 && configured.is_finite() {
        configured
    } else {
        OUTBOUND_AUDIO_BUDGET_SECONDS
    }
}

/// Session-scoped audio eviction state owned by the agent.
#[derive(Debug, Clone)]
pub struct AudioEvictionState {
    pub session_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub requested_provider: String,
    pub api_mode: String,
    pub budget_seconds: f64,
    retired_session: Option<String>,
    retired: HashSet<String>,
}

impl Default for AudioEvictionState {
    fn default() -> Self {
        Self {
            session_id: None,
            provider: String::new(),
            model: String::new(),
            requested_provider: String::new(),
            api_mode: String::new(),
            budget_seconds: OUTBOUND_AUDIO_BUDGET_SECONDS,
            retired_session: None,
            retired: HashSet::new(),
        }
    }
}

impl AudioEvictionState {
    pub fn new(session_id: Option<String>) -> Self {
        Self {
            session_id,
            ..Self::default()
        }
    }

    /// Keys of already-retired clips; resets when the agent's session changes.
    pub fn retired_keys(&mut self) -> &mut HashSet<String> {
        if self.session_id != self.retired_session {
            self.retired_session = self.session_id.clone();
            self.retired.clear();
        }
        &mut self.retired
    }

    pub fn outbound_budget_seconds(&self) -> f64 {
        outbound_audio_budget_seconds(self.budget_seconds)
    }

    pub fn effective_budget_seconds(&self) -> f64 {
        self.outbound_budget_seconds()
    }

    pub fn set_budget_seconds(&mut self, seconds: f64) {
        self.budget_seconds = outbound_audio_budget_seconds(seconds);
    }

    pub fn budget_seconds(&self) -> f64 {
        self.outbound_budget_seconds()
    }
}

/// Per-request retry bookkeeping for oversized-audio recovery.
#[derive(Debug, Clone, Default)]
pub struct RetryState {
    pub audio_too_large_retry_attempted: bool,
}

/// Retire oldest clips until the live clips fit under the low watermark.
pub fn retire_outbound_audio(
    api_messages: &[Value],
    retired: Option<&mut HashSet<String>>,
    budget_seconds: f64,
) -> (Vec<Value>, usize) {
    let budget = budget_seconds;
    let mut local = HashSet::new();
    let retired = match retired {
        Some(r) => r,
        None => &mut local,
    };
    let all = clips(api_messages);
    let live: Vec<&Clip> = all.iter().filter(|c| !retired.contains(&c.key)).collect();
    let live_total: f64 = live.iter().map(|c| c.seconds).sum();
    if live_total > budget {
        let keep_budget = budget * AUDIO_RETIRE_LOW_WATERMARK;
        let mut kept = 0.0f64;
        let mut keep: HashSet<String> = HashSet::new();
        for (n, clip) in live.iter().rev().enumerate() {
            if kept + clip.seconds > keep_budget
                && (n > 0 || (clip.known && clip.seconds > budget))
            {
                break;
            }
            kept += clip.seconds;
            keep.insert(clip.key.clone());
        }
        for clip in &live {
            if !keep.contains(&clip.key) {
                retired.insert(clip.key.clone());
            }
        }
    }
    let gone: HashSet<(usize, usize)> = all
        .iter()
        .filter(|c| retired.contains(&c.key))
        .map(|c| (c.msg_idx, c.part_idx))
        .collect();
    if gone.is_empty() {
        return (api_messages.to_vec(), 0);
    }
    rewrite_audio(api_messages, |i, j, _part, path| {
        gone.contains(&(i, j)).then(|| audio_marker(RETIRED, path))
    })
}

/// Replace every audio part with a marker (model does not take audio).
pub fn strip_audio_parts(api_messages: &[Value], reason: &str) -> (Vec<Value>, usize) {
    rewrite_audio(api_messages, |_, _, _part, path| {
        Some(audio_marker(reason, path))
    })
}

/// Collapse each video frame group into one marker; following audio/image parts are absorbed.
/// `only` restricts the rewrite to the given message indices.
pub fn collapse_video_groups(
    api_messages: &[Value],
    reason: &str,
    only: Option<&[usize]>,
) -> (Vec<Value>, usize) {
    let mut out = Vec::with_capacity(api_messages.len());
    let mut changed = 0usize;
    for (i, msg) in api_messages.iter().enumerate() {
        if let Some(allowed) = only {
            if !allowed.contains(&i) {
                out.push(msg.clone());
                continue;
            }
        }
        let Some(parts) = parts_of(msg) else {
            out.push(msg.clone());
            continue;
        };
        let mut new_parts = Vec::with_capacity(parts.len());
        let mut group = false;
        let mut msg_changed = false;
        for part in parts {
            if let Some(path) = video_group_path(part) {
                new_parts.push(video_marker(reason, &path));
                group = true;
                changed += 1;
                msg_changed = true;
            } else if text_of(part).is_some() {
                group = false;
                new_parts.push(part.clone());
            } else if !(group && (is_audio_part(part) || is_image_part(part))) {
                new_parts.push(part.clone());
            } else {
                msg_changed = true;
            }
        }
        if msg_changed {
            out.push(with_parts(msg, new_parts));
        } else {
            out.push(msg.clone());
        }
    }
    (out, changed)
}

/// True when any message carries an audio part or a video frame group.
pub fn has_audio_or_video(messages: &[Value]) -> bool {
    messages.iter().any(|msg| {
        parts_of(msg)
            .map(|parts| {
                parts
                    .iter()
                    .any(|p| is_audio_part(p) || video_group_path(p).is_some())
            })
            .unwrap_or(false)
    })
}

fn has_media(msg: &Value) -> bool {
    parts_of(msg)
        .map(|parts| {
            parts.iter().any(|p| {
                is_audio_part(p) || video_group_path(p).is_some() || is_image_part(p)
            })
        })
        .unwrap_or(false)
}

/// Route-aware audio/video downgrade + budget enforcement, fail-open. Never errors.
pub fn prepare_audio_for_route(
    state: &mut AudioEvictionState,
    cfg: Option<&Value>,
    messages: Vec<Value>,
) -> Vec<Value> {
    if !has_audio_or_video(&messages) {
        return messages;
    }
    let video_mode = decide_media_input_mode(
        "video",
        &state.provider,
        &state.model,
        cfg,
        &state.requested_provider,
        "",
    );
    let mut current = messages;
    if video_mode != "native" {
        current = collapse_video_groups(&current, "this model does not take video input", None).0;
    }
    let takes_audio = decide_media_input_mode(
        "audio",
        &state.provider,
        &state.model,
        cfg,
        &state.requested_provider,
        &state.api_mode,
    ) == "native";
    if !takes_audio {
        return strip_audio_parts(&current, UNSUPPORTED).0;
    }
    let budget = state.outbound_budget_seconds();
    let retired = state.retired_keys();
    retire_outbound_audio(&current, Some(retired), budget).0
}

fn content_error_text(error: &Value) -> String {
    match error {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            if let Some(Value::String(s)) = o.get("error") {
                s.clone()
            } else if let Some(inner) = o.get("error").and_then(|e| e.get("message")).and_then(Value::as_str) {
                inner.to_string()
            } else {
                serde_json::to_string(error).unwrap_or_default()
            }
        }
        _ => error.to_string(),
    }
}

fn json_has_audio_too_large_code(value: &Value) -> bool {
    match value {
        Value::Object(o) => {
            if o.get("code").and_then(Value::as_str) == Some("audio_too_large") {
                return true;
            }
            o.values().any(json_has_audio_too_large_code)
        }
        Value::Array(a) => a.iter().any(json_has_audio_too_large_code),
        _ => false,
    }
}

/// True when a provider error body/code says the request's audio is too large.
pub fn is_audio_too_large_error(error: &Value) -> bool {
    if json_has_audio_too_large_code(error) {
        return true;
    }
    let text = content_error_text(error);
    if text.trim_start().starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if json_has_audio_too_large_code(&parsed) {
                return true;
            }
        }
    }
    is_audio_too_large_error_text(&text)
}

pub fn is_audio_too_large_error_text(text: &str) -> bool {
    let low = text.to_lowercase();
    low.contains("audio_too_large") || low.contains("audio input is too large")
}

/// One-shot oversized-audio recovery: halve the budget and retire clips, then signal retry.
pub fn recover_audio_too_large(
    state: &mut AudioEvictionState,
    error: &Value,
    api_messages: &mut Vec<Value>,
    retry_state: Option<&mut RetryState>,
) -> bool {
    let mut retry_flag = retry_state;
    if let Some(rs) = retry_flag.as_ref() {
        if rs.audio_too_large_retry_attempted {
            return false;
        }
    }
    if !is_audio_too_large_error(error) {
        return false;
    }
    if let Some(rs) = retry_flag.as_mut() {
        rs.audio_too_large_retry_attempted = true;
    }
    let clips_seconds: Vec<f64> = clips(api_messages).iter().map(|c| c.seconds).collect();
    if clips_seconds.is_empty() {
        return false;
    }
    let total: f64 = clips_seconds.iter().sum();
    let budget = state.outbound_budget_seconds().min(total) * 0.5;
    state.budget_seconds = budget.max(1.0);
    let old = api_messages.clone();
    let (new_messages, count) = retire_outbound_audio(&old, Some(state.retired_keys()), budget);
    *api_messages = new_messages;
    count > 0
}

/// Replace audio and video groups in stale messages (before the newest media-bearing user turn).
/// Messages in `spared` keep their media. Input is not mutated.
pub fn strip_stale_audio_and_video(messages: &[Value], spared: Range<usize>) -> Vec<Value> {
    let mut anchor: Option<usize> = None;
    for (i, msg) in messages.iter().enumerate() {
        let is_user = msg
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            == Some("user");
        if is_user && has_media(msg) {
            anchor = Some(i);
        }
    }
    let Some(anchor) = anchor else {
        return messages.to_vec();
    };
    let stale: Vec<usize> = (0..anchor).filter(|i| !spared.contains(i)).collect();
    if stale.is_empty() {
        return messages.to_vec();
    }
    let stale_set: HashSet<usize> = stale.iter().copied().collect();
    let (collapsed, _) = collapse_video_groups(messages, COMPACTED, Some(&stale));
    let (out, _) = rewrite_audio(&collapsed, |i, _j, _part, path| {
        stale_set
            .contains(&i)
            .then(|| audio_marker(COMPACTED, path))
    });
    out
}

/// The media-input decision for an audio clip, exposed for callers that log routing.
pub fn media_input_mode_for_audio(
    provider: &str,
    model: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
    api_mode: &str,
) -> &'static str {
    decide_media_input_mode(
        "audio",
        provider,
        model,
        cfg,
        requested_provider,
        api_mode,
    )
}

/// Public re-export guard for callers importing `media_input` helpers via this module.
pub fn audio_part_seconds(part: &Value) -> f64 {
    media_input::audio_part_seconds_estimate(part)
}
