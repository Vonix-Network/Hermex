//! v1.1.1 native video attachment for chat-completions routes whose model accepts `video_url`.
//!
//! History keeps a portable video group (label + sampled frames + soundtrack). For a route that
//! lists video input, [`attach_native_videos`] swaps that group for one `video_url` part carrying
//! the real MP4 file, cached by route/clip so later requests repeat the same bytes (prompt-cache
//! stability). Clips too large for the request body are re-encoded once or kept as frames.
//! [`recover_video_refused`] falls back to frames and remembers routes that reject raw video.

use crate::media_input;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_LIMITS: (usize, usize) = (10 * 1024 * 1024, 18_000_000);
pub const NOUS_LIMITS: (usize, usize) = (5 * 1024 * 1024, 9_500_000);
pub const AUDIO_KBPS: u32 = 48;
pub const MIN_VIDEO_KBPS: u32 = 60;
pub const MAX_VIDEO_KBPS: u32 = 2500;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(180);

/// Per-agent native-video replay state (kept across turns of one route).
#[derive(Debug, Clone, Default)]
pub struct NativeVideoState {
    /// route key -> (clip key -> encoded MP4 bytes; None = sent as frames)
    sent: BTreeMap<String, BTreeMap<String, Option<Vec<u8>>>>,
    refused_routes: BTreeSet<String>,
    native_video_sent: bool,
}

impl NativeVideoState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn native_video_sent(&self) -> bool {
        self.native_video_sent
    }

    pub fn refused_routes(&self) -> &BTreeSet<String> {
        &self.refused_routes
    }

    pub fn inherit_from(&mut self, parent: &NativeVideoState) {
        self.sent = parent.sent.clone();
        self.refused_routes = parent.refused_routes.clone();
        self.native_video_sent = parent.native_video_sent;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VideoGroup {
    message: usize,
    part: usize,
    path: String,
    key: String,
    frames_size: usize,
}

pub fn route_key(provider: &str, model: &str, base_url: &str) -> String {
    format!("{}|{}|{}", provider.trim(), model.trim(), base_url.trim())
}

/// The active route sends `video_url` parts and its model lists video input (and has not refused one).
#[allow(clippy::too_many_arguments)]
pub fn route_takes_video(
    state: &NativeVideoState,
    provider: &str,
    model: &str,
    base_url: &str,
    api_mode: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
) -> bool {
    if !api_mode.is_empty() && api_mode != "chat_completions" {
        return false;
    }
    let key = route_key(provider, model, base_url);
    if state.refused_routes.contains(&key) {
        return false;
    }
    media_input::lookup_supports_video(provider, model, cfg, requested_provider) == Some(true)
}

fn is_text_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "text" || kind == "input_text")
}

fn video_groups(messages: &[Value]) -> Vec<VideoGroup> {
    let mut found = Vec::new();
    for (message_idx, message) in messages.iter().enumerate() {
        let Some(object) = message.as_object() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = object.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part_idx in 0..content.len() {
            let Some(path) = media_input::video_group_path(&content[part_idx]) else {
                continue;
            };
            let rest: Vec<&Value> = content[part_idx + 1..]
                .iter()
                .take_while(|part| !is_text_part(part))
                .collect();
            let frames_json = serde_json::to_string(&rest).unwrap_or_default();
            let frames_size = frames_json.len();
            let mut hasher = Sha256::new();
            hasher.update(frames_json.as_bytes());
            let digest = hasher.finalize();
            let digest_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            found.push(VideoGroup {
                message: message_idx,
                part: part_idx,
                key: format!("{path}|{digest_hex}"),
                path,
                frames_size,
            });
        }
    }
    found
}

/// Replace portable video groups with native `video_url` parts on a video-capable chat route.
///
/// Returns the messages unchanged on any other route. The state remembers what each clip was
/// sent as per route so later turns repeat the exact same bytes (or frames).
#[allow(clippy::too_many_arguments)]
pub fn attach_native_videos(
    state: &mut NativeVideoState,
    provider: &str,
    model: &str,
    base_url: &str,
    api_mode: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
    messages: &[Value],
) -> Vec<Value> {
    if !route_takes_video(
        state,
        provider,
        model,
        base_url,
        api_mode,
        cfg,
        requested_provider,
    ) {
        return messages.to_vec();
    }
    let route = route_key(provider, model, base_url);
    let groups = video_groups(messages);
    let mut sent: BTreeMap<String, Option<Vec<u8>>> = groups
        .iter()
        .filter_map(|group| {
            state
                .sent
                .get(&route)
                .and_then(|held| held.get(&group.key))
                .map(|bytes| (group.key.clone(), bytes.clone()))
        })
        .collect();
    let has_new = groups.iter().any(|group| !sent.contains_key(&group.key));
    if has_new {
        let nous = base_url.to_ascii_lowercase().contains("nousresearch.com");
        let limits = if nous { NOUS_LIMITS } else { DEFAULT_LIMITS };
        let body = serde_json::to_string(messages)
            .map(|text| text.len())
            .unwrap_or(0);
        place_new(&groups, &mut sent, body, limits);
    }
    state.sent.insert(route, sent.clone());

    let mut out = messages.to_vec();
    let messages_with_files: BTreeSet<usize> = groups
        .iter()
        .filter(|group| sent.get(&group.key).is_some_and(Option::is_some))
        .map(|group| group.message)
        .collect();
    for message_idx in messages_with_files {
        let files: BTreeMap<usize, &VideoGroup> = groups
            .iter()
            .filter(|group| {
                group.message == message_idx && sent.get(&group.key).is_some_and(Option::is_some)
            })
            .map(|group| (group.part, group))
            .collect();
        if let Some(object) = out[message_idx].as_object_mut() {
            let content = object
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let swapped = swap_content(&content, &files, &sent);
            object.insert("content".into(), Value::Array(swapped));
            state.native_video_sent = true;
        }
    }
    out
}

fn place_new(
    groups: &[VideoGroup],
    sent: &mut BTreeMap<String, Option<Vec<u8>>>,
    body: usize,
    limits: (usize, usize),
) {
    let mut seen = BTreeSet::new();
    let mut new_groups: Vec<&VideoGroup> = Vec::new();
    for group in groups.iter().rev() {
        if sent.contains_key(&group.key) {
            continue;
        }
        if seen.insert(group.key.clone()) {
            new_groups.push(group);
        }
    }
    let room = |sent: &BTreeMap<String, Option<Vec<u8>>>| -> usize {
        let files: Vec<(usize, usize)> = groups
            .iter()
            .filter_map(|group| {
                sent.get(&group.key)
                    .and_then(|bytes| bytes.as_ref())
                    .map(|bytes| (bytes.len(), group.frames_size))
            })
            .collect();
        let frame_total: usize = groups
            .iter()
            .filter(|group| !sent.contains_key(&group.key))
            .map(|group| group.frames_size)
            .sum();
        let swapped = body
            .saturating_add(files.iter().map(|(size, _)| size * 4 / 3).sum::<usize>())
            .saturating_sub(files.iter().map(|(_, frames)| frames).sum::<usize>())
            .saturating_sub(frame_total);
        let left_by_clips = limits
            .0
            .saturating_sub(files.iter().map(|(size, _)| size).sum::<usize>());
        let left_by_body = limits.1.saturating_sub(swapped) * 3 / 4;
        left_by_clips.min(left_by_body)
    };
    let earlier: usize = sent
        .values()
        .map(|bytes| bytes.as_ref().map(Vec::len).unwrap_or(0))
        .sum();
    if earlier * 4 > limits.0
        && new_groups
            .iter()
            .map(|group| size_wanted(&group.path))
            .sum::<usize>()
            > room(sent)
    {
        for value in sent.values_mut() {
            *value = None;
        }
    }
    let total_new = new_groups.len();
    for (n, group) in new_groups.into_iter().enumerate() {
        let share = room(sent) / (total_new - n);
        let bytes = mp4_within(Path::new(&group.path), share);
        sent.insert(group.key.clone(), bytes);
    }
}

fn size_wanted(path: &str) -> usize {
    let probe = media_input::probe(Path::new(path));
    let encoded = probe
        .duration
        .map(|duration| (duration * f64::from(MAX_VIDEO_KBPS + AUDIO_KBPS) * 125.0) as usize)
        .unwrap_or(usize::MAX);
    if path.to_ascii_lowercase().ends_with(".mp4") {
        if let Ok(meta) = fs::metadata(path) {
            return encoded.min(meta.len() as usize);
        }
    }
    encoded
}

fn swap_content(
    content: &[Value],
    files: &BTreeMap<usize, &VideoGroup>,
    sent: &BTreeMap<String, Option<Vec<u8>>>,
) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut skipping = false;
    for (j, part) in content.iter().enumerate() {
        if let Some(group) = files.get(&j) {
            let data = sent
                .get(&group.key)
                .and_then(|bytes| bytes.as_deref())
                .unwrap_or_default();
            let b64 = base64::engine::general_purpose::STANDARD.encode(data);
            parts.push(json!({
                "type": "text",
                "text": format!("[Video file with its soundtrack: {}]", group.path),
            }));
            parts.push(json!({
                "type": "video_url",
                "video_url": {"url": format!("data:video/mp4;base64,{b64}")},
            }));
            skipping = true;
        } else if is_text_part(part) {
            skipping = false;
            parts.push(part.clone());
        } else if !skipping {
            parts.push(part.clone());
        }
    }
    parts
}

/// The clip as an MP4 of at most `cap` bytes, or None when it cannot fit/read/decode.
pub fn mp4_within(path: &Path, cap: usize) -> Option<Vec<u8>> {
    if cap == 0 {
        return None;
    }
    let probe = media_input::probe(path);
    if !probe.has_video {
        return None;
    }
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
    {
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() as usize <= cap {
                return fs::read(path).ok();
            }
        }
    }
    shrink(path, cap, probe.duration, probe.has_audio)
}

fn shrink(path: &Path, cap: usize, duration: Option<f64>, has_audio: bool) -> Option<Vec<u8>> {
    let duration = duration.filter(|duration| *duration > 0.0)?;
    let ffmpeg = media_input::resolve_tool("ffmpeg")?;
    let estimated = (cap as f64 * 8.0 * 0.9 / duration / 1000.0) as i64
        - if has_audio { i64::from(AUDIO_KBPS) } else { 0 };
    let kbps = estimated.min(i64::from(MAX_VIDEO_KBPS)).max(0) as u32;
    let dir = std::env::temp_dir().join(format!(
        "hermex_video_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).ok()?;
    let out = dir.join("clip.mp4");
    let mut result = None;
    for rate in [kbps, kbps * 7 / 10] {
        if rate < MIN_VIDEO_KBPS {
            break;
        }
        let (side, fps) = if rate >= 1000 {
            (1280, "30")
        } else if rate >= 250 {
            (768, "15")
        } else {
            (512, "5")
        };
        let scale = format!(
            "scale='min({side},iw)':'min({side},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
        );
        let _ = fs::remove_file(&out);
        let argv: Vec<String> = vec![
            ffmpeg.clone(),
            "-v".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            path.to_string_lossy().into_owned(),
            "-map".into(),
            "0:V:0".into(),
            "-map".into(),
            "0:a:0?".into(),
            "-vf".into(),
            scale,
            "-fpsmax".into(),
            fps.into(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-b:v".into(),
            format!("{rate}k"),
            "-maxrate".into(),
            format!("{}k", rate * 3 / 2),
            "-bufsize".into(),
            format!("{}k", rate * 2),
            "-c:a".into(),
            "aac".into(),
            "-ac".into(),
            "1".into(),
            "-b:a".into(),
            format!("{AUDIO_KBPS}k"),
            "-movflags".into(),
            "+faststart".into(),
            out.to_string_lossy().into_owned(),
        ];
        let Ok(output) = media_input::run_command(&argv, ENCODE_TIMEOUT) else {
            break;
        };
        if !output.status.success() || !out.is_file() {
            break;
        }
        if let Ok(data) = fs::read(&out) {
            if data.len() <= cap {
                result = Some(data);
                break;
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
    result
}

fn about_media(error_text: &str) -> bool {
    let low = error_text.to_ascii_lowercase();
    if low.contains("video")
        || low.contains("modalit")
        || low.contains("multimodal")
        || low.contains("media")
    {
        return true;
    }
    low.contains("content")
        && (low.contains("part") || low.contains("type") || low.contains("block"))
}

/// The route refused a request because of the video file it carried: retry with frames.
///
/// 413 retires only the clips sent so far; 404/415 (or a 400/422 about media parts) remembers the
/// route refused raw video for this session. Other errors return false (no retry).
pub fn recover_video_refused(
    state: &mut NativeVideoState,
    provider: &str,
    model: &str,
    base_url: &str,
    status: Option<u16>,
    error_text: &str,
) -> bool {
    if !state.native_video_sent {
        return false;
    }
    let route = route_key(provider, model, base_url);
    match status {
        Some(413) => {
            if let Some(sent) = state.sent.get_mut(&route) {
                for value in sent.values_mut() {
                    *value = None;
                }
            }
        }
        Some(404 | 415) => {
            state.refused_routes.insert(route);
        }
        Some(400 | 422) if about_media(error_text) => {
            state.refused_routes.insert(route);
        }
        _ => return false,
    }
    state.native_video_sent = false;
    true
}

/// A portable video group label plus frame/audio parts, ready for the media helpers.
pub fn video_group_parts(path: &str, frames: Vec<Value>, audio: Option<Value>) -> Vec<Value> {
    let mut parts = vec![json!({
        "type": "text",
        "text": format!("[Video frames from {path} | {} frame(s); no soundtrack]", frames.len()),
    })];
    parts.extend(frames);
    if let Some(audio) = audio {
        parts.push(audio);
    }
    parts
}

/// Convenience for callers checking the first `video_url` payload in a request.
pub fn video_url_bytes(messages: &[Value]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for message in messages {
        let Some(content) = message
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in content {
            let Some(url) = part
                .as_object()
                .and_then(|o| o.get("video_url"))
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if let Some((_, data)) = url.split_once("base64,") {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                    out.push(bytes);
                }
            }
        }
    }
    out
}

pub fn part_video_url(part: &Value) -> Option<String> {
    part.as_object()
        .and_then(|o| o.get("video_url"))
        .and_then(|v| v.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub fn native_video_sent_text(path: &str) -> String {
    format!("[Video file with its soundtrack: {path}]")
}

pub fn message_with_content(message: &Value, content: Vec<Value>) -> Value {
    let mut obj: Map<String, Value> = message.as_object().cloned().unwrap_or_default();
    obj.insert("content".into(), Value::Array(content));
    Value::Object(obj)
}

#[allow(dead_code)]
fn default_video_part() -> Value {
    json!({"type": "video_url", "video_url": {"url": ""}})
}
