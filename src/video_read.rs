//! GPT-6.3 Astra's native `video_read` tool in client execution mode (Responses API only),
//! plus the sampled-video fallback used by Responses routes that reject raw video parts.
//!
//! Port of `agent/transports/video_read.py` and `tools/vision_tools_video_prep.py`.

use crate::media_input::{
    self, fmt_g, resolve_tool, run_command, TempDir, VIDEO_GROUP_LABEL_PREFIX,
};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

pub const VIDEO_READ_TOOL: &str = "video_read";
pub const VIDEO_READ_MODELS: &[&str] = &["gpt-6.3-astra"];
pub const CALL_TYPES: &[&str] = &["video_metadata_call", "video_read_call"];
pub const WIRE_TOOL_JSON: &str = r#"{"type":"video_read","execution":"client"}"#;
pub const RESULT_MARKER: &str = "video_read result ";
const MAX_FRAMES: f64 = 240.0;
const MAX_SIDE: i64 = 2048;
const MAX_RESULT_B64: usize = 40 * 1024 * 1024;
const AUDIO_B64_PER_SECOND: f64 = 32000.0 * 4.0 / 3.0;
const MAX_AUDIO_SECONDS: f64 = 600.0;
pub const TOO_LARGE: &str =
    "That read is too large; use a shorter range, a lower fps or a smaller frame size.";
const FFMPEG_TIMEOUT: f64 = 120.0;
pub const UNAVAILABLE: &str = "The video is no longer available to read.";

const IMAGE_PART_TYPES: &[&str] = &["image_url", "input_image"];
const DEFAULT_MAX_FRAMES: usize = 24;
const DEFAULT_MAX_AUDIO_SECONDS: f64 = 120.0;
const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
const MIN_AUDIO_BYTES: usize = 1024;
const MAX_TOTAL_FRAME_BYTES: usize = 12 * 1024 * 1024;
const FFMPEG_TIMEOUT_SECONDS: f64 = 60.0;

thread_local! {
    static FRAMES_ONLY: Cell<usize> = const { Cell::new(0) };
}

/// Guard that keeps video groups as frames for requests built while it is alive.
pub struct FramesOnlyGuard {
    _private: (),
}

impl Drop for FramesOnlyGuard {
    fn drop(&mut self) {
        FRAMES_ONLY.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// Requests converted inside the guard's lifetime declare no `video_read` tool.
pub fn frames_only() -> FramesOnlyGuard {
    FRAMES_ONLY.with(|c| c.set(c.get() + 1));
    FramesOnlyGuard { _private: () }
}

pub fn references_allowed() -> bool {
    FRAMES_ONLY.with(|c| c.get() == 0)
}

pub fn model_reads_video(model: &str) -> bool {
    let trimmed = model.trim().to_lowercase();
    let name = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    VIDEO_READ_MODELS.iter().any(|base| {
        name.strip_prefix(base)
            .map(|suffix| valid_model_suffix(suffix))
            .unwrap_or(false)
    })
}

fn valid_model_suffix(suffix: &str) -> bool {
    // ^(?:-pro)?(?:-\d{4}-\d{2}-\d{2})?$
    let rest = suffix.strip_prefix("-pro").unwrap_or(suffix);
    if rest.is_empty() {
        return true;
    }
    let Some(date) = rest.strip_prefix('-') else {
        return false;
    };
    let b = date.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

// ── SHA-1 (video ids) ───────────────────────────────────────────────────────

fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|w| format!("{w:08x}")).collect()
}

pub fn video_id_for(path: &str) -> String {
    format!("v-{}", &sha1_hex(path.as_bytes())[..10])
}

// ── Chat parts <-> wire items ───────────────────────────────────────────────

fn part_text(part: &Value) -> Option<&str> {
    let obj = part.as_object()?;
    if obj.get("type").and_then(Value::as_str)? != "text"
        && obj.get("type").and_then(Value::as_str)? != "input_text"
    {
        return None;
    }
    obj.get("text").and_then(Value::as_str)
}

fn group_path(text: &str) -> Option<String> {
    if !text.starts_with(VIDEO_GROUP_LABEL_PREFIX) || !text.contains(" | ") {
        return None;
    }
    let body = &text[VIDEO_GROUP_LABEL_PREFIX.len()..];
    let idx = body.rfind(" | ")?;
    let path = &body[..idx];
    (!path.is_empty()).then(|| path.to_string())
}

fn real_group_path(content: &[Value], index: usize) -> Option<String> {
    let text = part_text(content.get(index)?)?;
    let path = group_path(text)?;
    let next = content.get(index + 1)?;
    let next_type = next.as_object()?.get("type").and_then(Value::as_str)?;
    if IMAGE_PART_TYPES.contains(&next_type) {
        Some(path)
    } else {
        None
    }
}

/// Replace each real video group with a relabelled text part + `input_video_reference`.
pub fn replace_video_groups(content: &[Value]) -> (Vec<Value>, usize) {
    let mut out = Vec::new();
    let mut replaced = 0usize;
    let mut skipping = false;
    for (index, part) in content.iter().enumerate() {
        if part_text(part).is_some() {
            skipping = false;
            if let Some(path) = real_group_path(content, index) {
                if Path::new(&path).is_file() {
                    let vid = video_id_for(&path);
                    out.push(json!({
                        "type": "text",
                        "text": format!("[Video {vid} from {path} | read it with video_read]"),
                    }));
                    out.push(json!({
                        "type": "input_video_reference",
                        "execution": "client",
                        "video_id": vid,
                    }));
                    replaced += 1;
                    skipping = true;
                    continue;
                }
            }
        }
        if !skipping {
            out.push(part.clone());
        }
    }
    (out, replaced)
}

pub fn conversation_videos(messages: &[Value]) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = obj.get("content").and_then(Value::as_array) else {
            continue;
        };
        for index in 0..content.len() {
            if let Some(path) = real_group_path(content, index) {
                found.insert(video_id_for(&path), path);
            }
        }
    }
    found
}

/// `(call_id, arguments_json)` for a `video_*_call` output item.
pub fn tool_call_from_item(item: &Value) -> (String, String) {
    let Some(obj) = item.as_object() else {
        return (String::new(), "{}".to_string());
    };
    let call_id = obj
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut args = obj.clone();
    args.remove("call_id");
    let json = serde_json::to_string(&Value::Object(args)).unwrap_or_else(|_| "{}".to_string());
    (call_id, json)
}

/// The original call item for replay, or None when arguments are not a stored video call.
pub fn call_item(arguments: &Value, wire_call_id: &str) -> Option<Value> {
    let parsed: Value = match arguments {
        Value::String(s) => serde_json::from_str(s).ok()?,
        Value::Object(_) => arguments.clone(),
        _ => return None,
    };
    let obj = parsed.as_object()?;
    let kind = obj.get("type").and_then(Value::as_str)?;
    if !CALL_TYPES.contains(&kind) {
        return None;
    }
    let mut out = obj.clone();
    out.insert("call_id".into(), Value::String(wire_call_id.to_string()));
    out.insert("execution".into(), Value::String("client".into()));
    Some(Value::Object(out))
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn text_from_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                let obj = p.as_object()?;
                let kind = obj.get("type").and_then(Value::as_str)?;
                if kind == "text" || kind == "input_text" {
                    Some(
                        p.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    )
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn read_output(text: &str, parts: &[Value]) -> Value {
    let Some(head) = text.find(RESULT_MARKER) else {
        let fallback = if text.is_empty() { UNAVAILABLE } else { text };
        return Value::String(truncate_chars(fallback, 300));
    };
    let tail = &text[head + RESULT_MARKER.len()..];
    let first_line = tail.lines().next().unwrap_or("");
    let Ok(meta) = serde_json::from_str::<Value>(first_line) else {
        return Value::String(UNAVAILABLE.to_string());
    };
    let images: Vec<&Value> = parts
        .iter()
        .filter(|p| {
            p.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .map(|t| IMAGE_PART_TYPES.contains(&t))
                .unwrap_or(false)
        })
        .collect();
    let audio = parts.iter().find(|p| {
        p.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            .map(|t| t == "input_audio" || t == "audio")
            .unwrap_or(false)
    });
    let mut out = Map::new();
    let stamps = meta
        .get("timestamps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !stamps.is_empty() && images.len() == stamps.len() {
        let mut frames = Vec::new();
        for (stamp, image) in stamps.iter().zip(images.iter()) {
            let url = image
                .get("image_url")
                .and_then(|v| v.get("url").or(Some(v)))
                .cloned()
                .unwrap_or(Value::Null);
            frames.push(json!({"timestamp_seconds": stamp, "image_url": url}));
        }
        out.insert("frames".into(), Value::Array(frames));
    }
    if let Some(audio) = audio {
        if let Some(audio_start) = meta.get("audio_start").filter(|v| !v.is_null()) {
            let data = audio
                .get("input_audio")
                .and_then(Value::as_object)
                .and_then(|p| p.get("data"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let url = if !data.is_empty() {
                Some(format!("data:audio/wav;base64,{data}"))
            } else {
                audio
                    .get("audio_url")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            };
            if let Some(url) = url {
                if url.starts_with("data:audio/") {
                    out.insert(
                        "audio".into(),
                        json!({"start_seconds": audio_start, "audio_url": url}),
                    );
                }
            }
        }
    }
    if out.is_empty() {
        Value::String(
            "The frames and audio from this earlier read are no longer available; read the range again."
                .into(),
        )
    } else {
        Value::Object(out)
    }
}

/// `*_call_output` for a served call from its stored tool content.
pub fn output_item(call_type: &str, wire_call_id: &str, content: &Value) -> Value {
    let kind = if call_type == "video_metadata_call" {
        "video_metadata_call_output"
    } else {
        "video_read_call_output"
    };
    let mut item = Map::new();
    item.insert("type".into(), Value::String(kind.into()));
    item.insert("call_id".into(), Value::String(wire_call_id.into()));
    item.insert("execution".into(), Value::String("client".into()));
    if kind == "video_read_call_output" {
        item.insert("status".into(), Value::String("completed".into()));
    }
    let text = text_from_content(content);
    if kind == "video_metadata_call_output" {
        let meta = serde_json::from_str::<Value>(&text).ok();
        let output = match meta {
            Some(v)
                if v.as_object()
                    .map(|m| m.contains_key("duration_seconds"))
                    .unwrap_or(false) =>
            {
                v
            }
            _ => {
                let base = if text.is_empty() { UNAVAILABLE } else { &text };
                Value::String(truncate_chars(base, 300))
            }
        };
        item.insert("output".into(), output);
        return Value::Object(item);
    }
    let parts = match content {
        Value::Array(a) => a.as_slice(),
        _ => &[],
    };
    item.insert("output".into(), read_output(&text, parts));
    Value::Object(item)
}

// ── Serving a call from the local file ────────────────────────────────────���

struct Metadata {
    duration_seconds: f64,
    width: i64,
    height: i64,
    source_fps: f64,
    has_audio: bool,
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn rate(value: Option<&Value>) -> f64 {
    let raw = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "0/1".to_string(),
    };
    if raw.is_empty() {
        return 0.0;
    }
    let (num, den) = raw.split_once('/').unwrap_or((&raw, "1"));
    let Ok(num) = num.parse::<f64>() else {
        return 0.0;
    };
    let den = if den.is_empty() {
        1.0
    } else {
        match den.parse::<f64>() {
            Ok(d) => d,
            Err(_) => return 0.0,
        }
    };
    if den == 0.0 {
        0.0
    } else {
        num / den
    }
}

fn probe_metadata(path: &str) -> Result<Metadata, String> {
    let ffprobe = resolve_tool("ffprobe")
        .ok_or_else(|| "The video cannot be inspected on this machine.".to_string())?;
    let argv: Vec<String> = vec![
        ffprobe,
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "format=duration:stream=codec_type,width,height,avg_frame_rate,r_frame_rate".into(),
        "-of".into(),
        "json".into(),
        path.into(),
    ];
    let proc = run_command(&argv, Duration::from_secs(30))
        .map_err(|_| "The video could not be read; try a shorter range.".to_string())?;
    let data: Value = if proc.status.success() {
        serde_json::from_slice(&proc.stdout).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let streams: Vec<&Map<String, Value>> = data
        .get("streams")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))
        .ok_or_else(|| "The file has no readable video stream.".to_string())?;
    let fps = {
        let avg = rate(video.get("avg_frame_rate"));
        if avg != 0.0 {
            avg
        } else {
            rate(video.get("r_frame_rate"))
        }
    };
    let duration_raw = data
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| match d {
            Value::String(s) => s.parse::<f64>().ok(),
            Value::Number(n) => n.as_f64(),
            _ => None,
        })
        .unwrap_or(0.0);
    Ok(Metadata {
        duration_seconds: round3(duration_raw),
        width: video.get("width").and_then(num_i64).unwrap_or(0),
        height: video.get("height").and_then(num_i64).unwrap_or(0),
        source_fps: round3(fps),
        has_audio: streams
            .iter()
            .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")),
    })
}

/// Metadata JSON object for a local video.
pub fn metadata(path: &str) -> Result<Value, String> {
    let meta = probe_metadata(path)?;
    Ok(json!({
        "duration_seconds": meta.duration_seconds,
        "width": meta.width,
        "height": meta.height,
        "source_fps": meta.source_fps,
        "has_audio": meta.has_audio,
    }))
}

fn num_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn num_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.parse::<f64>().ok().map(|f| f as i64)),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn frame_rate(spec: &Map<String, Value>) -> Result<f64, String> {
    let fps = spec
        .get("fps")
        .and_then(num_f64)
        .filter(|f| *f != 0.0)
        .unwrap_or(1.0);
    if !(fps > 0.0 && fps <= 60.0) {
        return Err("Frame rate must be between 0 and 60 fps.".to_string());
    }
    Ok(fps)
}

fn modalities(args: &Map<String, Value>) -> Vec<String> {
    match args.get("modalities") {
        Some(Value::Array(a)) if !a.is_empty() => a
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.to_string())
            .collect(),
        _ => vec!["frames".into(), "audio".into()],
    }
}

fn preflight(
    start: f64,
    end: f64,
    modalities: &[String],
    spec: &Map<String, Value>,
    has_audio: bool,
) -> Result<usize, String> {
    if modalities.iter().any(|m| m == "frames") && (end - start) * frame_rate(spec)? > MAX_FRAMES {
        return Err(format!(
            "That read asks for more than {} frames; use a shorter range or a lower fps.",
            MAX_FRAMES as i64
        ));
    }
    if !(modalities.iter().any(|m| m == "audio") && has_audio) {
        return Ok(0);
    }
    if end - start > MAX_AUDIO_SECONDS {
        return Err(format!(
            "That read asks for more than {}s of audio; use a shorter range.",
            fmt_g(MAX_AUDIO_SECONDS, 6)
        ));
    }
    let reserve = ((end - start).max(0.0125) * AUDIO_B64_PER_SECOND) as usize + 1024;
    if reserve > MAX_RESULT_B64 {
        return Err(TOO_LARGE.to_string());
    }
    Ok(reserve)
}

fn video_frames(
    ffmpeg: &str,
    path: &str,
    start: f64,
    end: f64,
    spec: &Map<String, Value>,
    td: &Path,
    budget: usize,
) -> Result<(Vec<f64>, Vec<String>, String), String> {
    let fps = frame_rate(spec)?;
    let size = spec.get("size").and_then(Value::as_object);
    let w = size
        .and_then(|s| s.get("width"))
        .and_then(num_i64)
        .unwrap_or(0);
    let h = size
        .and_then(|s| s.get("height"))
        .and_then(num_i64)
        .unwrap_or(0);
    let mut filters = vec![format!("fps={}", fmt_g(fps, 6))];
    if let Some(crop) = spec.get("crop").and_then(Value::as_object) {
        if !crop.is_empty() {
            let cx = crop
                .get("x")
                .or_else(|| crop.get("left"))
                .and_then(num_i64)
                .unwrap_or(0);
            let cy = crop
                .get("y")
                .or_else(|| crop.get("top"))
                .and_then(num_i64)
                .unwrap_or(0);
            let cw = crop.get("width").and_then(num_i64).unwrap_or(0);
            let ch = crop.get("height").and_then(num_i64).unwrap_or(0);
            if cw > 0 && ch > 0 {
                filters.push(format!("crop={cw}:{ch}:{cx}:{cy}"));
            }
        }
    }
    if w > 0 && h > 0 {
        filters.push(format!("scale={}:{}", w.min(MAX_SIDE), h.min(MAX_SIDE)));
    } else {
        filters.push(format!(
            "scale='min({MAX_SIDE},iw)':'min({MAX_SIDE},ih)':force_original_aspect_ratio=decrease"
        ));
    }
    let out_pattern = td.join("f_%05d.jpg");
    let argv: Vec<String> = vec![
        ffmpeg.to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-ss".into(),
        format!("{start:.3}"),
        "-to".into(),
        format!("{end:.3}"),
        "-i".into(),
        path.into(),
        "-vf".into(),
        filters.join(","),
        "-q:v".into(),
        "4".into(),
        out_pattern.to_string_lossy().into_owned(),
    ];
    let proc = run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT))
        .map_err(|_| "The frames for that range could not be decoded.".to_string())?;
    let mut files: Vec<_> = fs::read_dir(td)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("f_") && n.ends_with(".jpg")
                    })
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    if !proc.status.success() && files.is_empty() {
        return Err("The frames for that range could not be decoded.".to_string());
    }
    let mut kept = Vec::new();
    let mut urls = Vec::new();
    let mut used = 0usize;
    for (i, frame) in files.iter().enumerate() {
        let stamp = round3(start + i as f64 / fps);
        if stamp >= end {
            continue;
        }
        let raw = fs::read(frame)
            .map_err(|_| "The video could not be read; try a shorter range.".to_string())?;
        used += (raw.len() + 2) / 3 * 4 + 64;
        if used > budget {
            return Err(TOO_LARGE.to_string());
        }
        kept.push(stamp);
        urls.push(format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(raw)
        ));
    }
    let note = format!(
        "{} frames at {} fps{}",
        kept.len(),
        fmt_g(fps, 6),
        if w > 0 && h > 0 {
            format!(" ({w}x{h})")
        } else {
            String::new()
        }
    );
    Ok((kept, urls, note))
}

fn video_audio(ffmpeg: &str, path: &str, start: f64, mut end: f64, td: &Path) -> Option<String> {
    let out = td.join("clip.wav");
    if end - start < 0.0125 {
        end = start + 0.0125;
    }
    let argv: Vec<String> = vec![
        ffmpeg.to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-ss".into(),
        format!("{start:.3}"),
        "-to".into(),
        format!("{end:.3}"),
        "-i".into(),
        path.into(),
        "-vn".into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        "16000".into(),
        "-f".into(),
        "wav".into(),
        out.to_string_lossy().into_owned(),
    ];
    let Ok(proc) = run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT)) else {
        return None;
    };
    if !proc.status.success() {
        return None;
    }
    let raw = fs::read(&out).ok()?;
    if raw.len() <= 44 {
        return None;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(raw))
}

fn resolve_video(args: &Map<String, Value>, messages: &[Value]) -> Result<String, String> {
    let video_id = args.get("video_id").and_then(Value::as_str).unwrap_or("");
    let path = conversation_videos(messages).get(video_id).cloned();
    match path {
        Some(path) if Path::new(&path).is_file() => Ok(path),
        Some(_) => Err(UNAVAILABLE.to_string()),
        None => Err("Unknown video_id.".to_string()),
    }
}

/// Answer one stored video call against the calling conversation's messages. Never errors.
pub fn serve(args: &Value, messages: &[Value]) -> Value {
    let parsed: Value = match args {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Object(Map::new())),
        Value::Object(_) => args.clone(),
        _ => Value::Object(Map::new()),
    };
    let Some(obj) = parsed.as_object() else {
        return Value::String("Unknown video_id.".to_string());
    };
    let path = match resolve_video(obj, messages) {
        Ok(p) => p,
        Err(e) => return Value::String(e),
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("video_metadata_call") => match metadata(&path) {
            Ok(meta) => Value::String(serde_json::to_string(&meta).unwrap_or_else(|_| "{}".into())),
            Err(e) => Value::String(e),
        },
        Some("video_read_call") => match serve_read(&path, obj) {
            Ok(v) => v,
            Err(e) => Value::String(e),
        },
        _ => Value::String("Unsupported video call.".to_string()),
    }
}

fn serve_read(path: &str, args: &Map<String, Value>) -> Result<Value, String> {
    let Some(ffmpeg) = resolve_tool("ffmpeg") else {
        return Ok(Value::String(
            "The video cannot be decoded on this machine.".to_string(),
        ));
    };
    let meta = probe_metadata(path)?;
    let start = args
        .get("start_seconds")
        .and_then(num_f64)
        .filter(|v| *v != 0.0)
        .unwrap_or(0.0)
        .max(0.0);
    let mut end = args
        .get("end_seconds")
        .and_then(num_f64)
        .filter(|v| *v != 0.0)
        .or_else(|| {
            if meta.duration_seconds != 0.0 {
                Some(meta.duration_seconds)
            } else {
                None
            }
        })
        .unwrap_or(start + 1.0);
    if meta.duration_seconds != 0.0 {
        end = end.min(meta.duration_seconds);
    }
    if end <= start {
        return Ok(Value::String(
            "The requested range is empty or past the end of the video.".to_string(),
        ));
    }
    let modalities = modalities(args);
    let empty = Map::new();
    let frames_spec = args
        .get("frames")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let audio_reserve = match preflight(start, end, &modalities, frames_spec, meta.has_audio) {
        Ok(r) => r,
        Err(e) => return Ok(Value::String(e)),
    };
    let mut parts: Vec<Value> = Vec::new();
    let mut record = Map::new();
    record.insert(
        "video_id".into(),
        args.get("video_id").cloned().unwrap_or(Value::Null),
    );
    record.insert("start".into(), json!(start));
    record.insert("end".into(), json!(end));
    let mut notes: Vec<String> = Vec::new();
    let td = TempDir::new("hermes_video_read_")
        .map_err(|_| "The video could not be read; try a shorter range.".to_string())?;
    if modalities.iter().any(|m| m == "frames") {
        match video_frames(
            &ffmpeg,
            path,
            start,
            end,
            frames_spec,
            td.path(),
            MAX_RESULT_B64 - audio_reserve,
        ) {
            Ok((stamps, urls, note)) => {
                record.insert("timestamps".into(), json!(stamps));
                for url in urls {
                    parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
                }
                notes.push(note);
            }
            Err(e) => return Ok(Value::String(e)),
        }
    }
    if modalities.iter().any(|m| m == "audio") && meta.has_audio {
        if let Some(data) = video_audio(&ffmpeg, path, start, end, td.path()) {
            record.insert("audio_start".into(), json!(start));
            parts.push(json!({
                "type": "input_audio",
                "input_audio": {"data": data, "format": "wav"},
            }));
            notes.push(format!("audio from {}s", fmt_g(start, 6)));
        }
    }
    if parts.is_empty() {
        return Ok(Value::String(
            "Nothing could be read from that range.".to_string(),
        ));
    }
    let total_len: usize = parts
        .iter()
        .map(|p| {
            serde_json::to_string(p)
                .map(|s| s.chars().count())
                .unwrap_or(0)
        })
        .sum();
    if total_len > MAX_RESULT_B64 {
        return Ok(Value::String(TOO_LARGE.to_string()));
    }
    let video_id = args
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or("None");
    let summary = format!(
        "[video_read {video_id} {}-{}s: {}]",
        fmt_g(start, 6),
        fmt_g(end, 6),
        notes.join(", ")
    );
    let record_json = serde_json::to_string(&Value::Object(record)).unwrap_or_else(|_| "{}".into());
    let head = json!({
        "type": "text",
        "text": format!("{summary}\n{RESULT_MARKER}{record_json}"),
    });
    let mut content = vec![head];
    content.extend(parts);
    Ok(json!({
        "_multimodal": true,
        "content": content,
        "text_summary": summary,
    }))
}

// ── Sampled-video fallback for Responses routes ─────────────────────────────

/// Video prepared as sampled JPEG frames plus optional WAV audio for Responses endpoints.
#[derive(Debug, Clone)]
pub struct PreparedVideoMedia {
    pub parts: Vec<Value>,
    pub frame_count: usize,
    pub duration: Option<f64>,
    pub audio_status: String,
    pub max_audio_seconds: f64,
}

impl PreparedVideoMedia {
    pub fn format_note(&self, audio_status_override: Option<&str>) -> String {
        let status = audio_status_override
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.audio_status);
        let dur_label = match self.duration {
            Some(d) => format!(" across {:.1}s", d),
            None => " (first 24s at 1 fps)".to_string(),
        };
        let audio = match status {
            "included" => "audio included".to_string(),
            "truncated" => format!("audio included (first {}s)", self.max_audio_seconds as i64),
            "none" => "no audio track".to_string(),
            "oversized" => "audio omitted (exceeded 10 MiB limit)".to_string(),
            "failed" => "audio extraction failed".to_string(),
            "omitted_by_model" => "audio omitted (model does not support audio)".to_string(),
            other => other.to_string(),
        };
        format!(
            "Video sampled for Responses API: {} frames{dur_label}; {audio}",
            self.frame_count
        )
    }
}

/// True when the adapter rejected a raw video part.
pub fn is_codex_video_unsupported_error(message: &str) -> bool {
    message
        .to_lowercase()
        .contains("codex responses does not support")
}

/// True when the Responses model rejected `input_audio`.
pub fn is_audio_unsupported_error(message: &str) -> bool {
    let msg = message.to_lowercase();
    msg.contains("audio input is not supported")
        || msg.contains("unsupported content type: input_audio")
        || msg.contains("invalid value: 'input_audio'")
}

/// `(duration_seconds, has_audio)` via ffprobe; `(None, None)` if unavailable.
pub fn probe_video(path: &Path) -> (Option<f64>, Option<bool>) {
    let Some(ffprobe) = resolve_tool("ffprobe") else {
        return (None, None);
    };
    let argv: Vec<String> = vec![
        ffprobe,
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "format=duration:stream=codec_type".into(),
        "-of".into(),
        "json".into(),
        path.to_string_lossy().into_owned(),
    ];
    let Ok(proc) = run_command(&argv, Duration::from_secs(15)) else {
        return (None, None);
    };
    if !proc.status.success() || proc.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return (None, None);
    }
    let Ok(data) = serde_json::from_slice::<Value>(&proc.stdout) else {
        return (None, None);
    };
    let duration = data
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| match d {
            Value::String(s) => s.parse::<f64>().ok(),
            Value::Number(n) => n.as_f64(),
            _ => None,
        })
        .filter(|d| *d > 0.0);
    let has_audio = data
        .get("streams")
        .and_then(Value::as_array)
        .map(|streams| {
            streams.iter().any(|s| {
                s.as_object()
                    .and_then(|o| o.get("codec_type"))
                    .and_then(Value::as_str)
                    == Some("audio")
            })
        })
        .unwrap_or(false);
    (duration, Some(has_audio))
}

fn read_extracted_frames(out_dir: &Path) -> Vec<Value> {
    let mut files: Vec<_> = fs::read_dir(out_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("frame_") && n.ends_with(".jpg")
                    })
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    let mut parts = Vec::new();
    let mut total_frame_bytes = 0usize;
    for fpath in files {
        let Ok(raw) = fs::read(&fpath) else {
            continue;
        };
        if !parts.is_empty() && total_frame_bytes + raw.len() > MAX_TOTAL_FRAME_BYTES {
            break;
        }
        total_frame_bytes += raw.len();
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        parts.push(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/jpeg;base64,{b64}")},
        }));
    }
    parts
}

/// Extract JPEG frames plus optional mono 16 kHz WAV audio for Responses endpoints.
pub fn prepare_video_for_responses(
    video_path: &Path,
    max_frames: usize,
    max_audio_seconds: f64,
) -> Result<PreparedVideoMedia, String> {
    prepare_video_for_responses_with(video_path, max_frames, max_audio_seconds)
}

/// Default-sample variant (`max_frames=24`, `max_audio_seconds=120`).
pub fn prepare_video_for_responses_default(
    video_path: &Path,
) -> Result<PreparedVideoMedia, String> {
    prepare_video_for_responses(video_path, DEFAULT_MAX_FRAMES, DEFAULT_MAX_AUDIO_SECONDS)
}

fn prepare_video_for_responses_with(
    video_path: &Path,
    max_frames: usize,
    max_audio_seconds: f64,
) -> Result<PreparedVideoMedia, String> {
    let ffmpeg = resolve_tool("ffmpeg").ok_or_else(|| {
        "FFmpeg is required to analyze video on Codex Responses routes. \
         Install ffmpeg or configure a video-capable vision provider."
            .to_string()
    })?;
    let (duration, has_audio) = probe_video(video_path);
    let td = TempDir::new("hermes_video_prep_").map_err(|e| e.to_string())?;
    let out_dir = td.path();
    let (_, runs) = media_input::frame_sampling_runs(
        &ffmpeg, video_path, out_dir, duration, max_frames, 1.0, 1,
    );
    let mut parts: Vec<Value> = Vec::new();
    for argv in runs {
        match run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT_SECONDS)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return Err("FFmpeg timed out while extracting video frames.".to_string());
            }
            Err(_) => {}
        }
        parts = read_extracted_frames(out_dir);
        if !parts.is_empty() {
            break;
        }
    }
    if parts.is_empty() {
        return Err("Could not extract any decodable video frames with FFmpeg.".to_string());
    }
    let mut audio_status = "none".to_string();
    if has_audio != Some(false) {
        let wav_path = out_dir.join("audio.wav");
        let argv: Vec<String> = vec![
            ffmpeg.clone(),
            "-v".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            video_path.to_string_lossy().into_owned(),
            "-vn".into(),
            "-t".into(),
            format!("{max_audio_seconds:.1}"),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "16000".into(),
            "-f".into(),
            "wav".into(),
            wav_path.to_string_lossy().into_owned(),
        ];
        let rc_ok = match run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT_SECONDS)) {
            Ok(proc) => proc.status.success(),
            Err(_) => false,
        };
        let wav_bytes = if rc_ok {
            fs::read(&wav_path).ok()
        } else {
            None
        };
        if let Some(wav_bytes) = wav_bytes {
            if wav_bytes.len() > MAX_AUDIO_BYTES {
                audio_status = "oversized".into();
            } else if wav_bytes.len() >= MIN_AUDIO_BYTES {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&wav_bytes);
                parts.push(json!({
                    "type": "input_audio",
                    "audio_url": format!("data:audio/wav;base64,{b64}"),
                }));
                audio_status = if duration.map(|d| d > max_audio_seconds).unwrap_or(false) {
                    "truncated".into()
                } else {
                    "included".into()
                };
            } else if has_audio == Some(true) {
                audio_status = "failed".into();
            }
        } else if has_audio == Some(true) {
            audio_status = "failed".into();
        }
    }
    let frame_count = parts
        .iter()
        .filter(|p| {
            p.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("image_url")
        })
        .count();
    Ok(PreparedVideoMedia {
        parts,
        frame_count,
        duration,
        audio_status,
        max_audio_seconds,
    })
}

/// Build a single user message containing the sampling note, prompt, frames and optional audio.
pub fn build_sampled_video_messages(
    prompt: &str,
    media_parts: &[Value],
    note: &str,
    include_audio: bool,
) -> Vec<Value> {
    let selected: Vec<Value> = media_parts
        .iter()
        .filter(|p| {
            include_audio
                || p.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    != Some("input_audio")
        })
        .cloned()
        .collect();
    let mut content = vec![json!({"type": "text", "text": format!("[{note}]\n\n{prompt}")})];
    content.extend(selected);
    vec![json!({"role": "user", "content": content})]
}

/// Fallback path when a Responses route rejects raw video: sample, call, retry frames-only on
/// audio-unsupported rejection.
pub fn analyze_video_via_sampled_media<B, C, E>(
    video_path: &Path,
    prompt: &str,
    model: Option<&str>,
    mut call_vision_llm: C,
    mut build_call_kwargs: B,
) -> Result<(String, String), E>
where
    B: FnMut(&[Value], Option<&str>, f64, f64) -> Value,
    C: FnMut(&Value, &str) -> Result<String, E>,
    E: From<String> + std::fmt::Display,
{
    let prepared = prepare_video_for_responses_default(video_path).map_err(E::from)?;
    let note = prepared.format_note(None);
    let has_audio_part = prepared.parts.iter().any(|p| {
        p.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("input_audio")
    });
    let messages = build_sampled_video_messages(prompt, &prepared.parts, &note, true);
    let call_kwargs = build_call_kwargs(&messages, model, 180.0, 180.0);
    match call_vision_llm(&call_kwargs, "Empty video response, retrying once") {
        Ok(analysis) => Ok((analysis, note)),
        Err(exc) => {
            if !(has_audio_part && is_audio_unsupported_error(&exc.to_string())) {
                return Err(exc);
            }
            let frames_only_note = prepared.format_note(Some("omitted_by_model"));
            let retry_messages =
                build_sampled_video_messages(prompt, &prepared.parts, &frames_only_note, false);
            let retry_kwargs = build_call_kwargs(&retry_messages, model, 180.0, 180.0);
            let analysis = call_vision_llm(&retry_kwargs, "Empty video response, retrying once")?;
            Ok((analysis, frames_only_note))
        }
    }
}
