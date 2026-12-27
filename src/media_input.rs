//! Agent media input: audio/video attachment classification, native wire parts and the
//! shared clip-duration source used by the audio eviction policy.
//!
//! Port of `agent/media_input.py` plus the local-image half of
//! `agent/image_routing.py` (`build_native_content_parts`). All ffmpeg/ffprobe work is
//! synchronous and bounded by [`FFMPEG_TIMEOUT`].

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const AUDIO_EXTENSIONS: &[&str] = &[
    ".wav", ".mp3", ".m4a", ".aac", ".ogg", ".oga", ".opus", ".flac", ".weba", ".aiff", ".aif",
    ".amr",
];
pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".m4v", ".mkv", ".avi", ".mpeg", ".mpg", ".3gp", ".wmv", ".flv", ".webm",
];
const AMBIGUOUS_EXTENSIONS: &[&str] = &[".webm", ".mp4", ".ogg", ".3gp", ".mkv"];
const VALID_MODES: &[&str] = &["auto", "native", "text"];
const AUDIO_API_MODES: &[&str] = &["", "chat_completions", "codex_responses"];

pub const MAX_AUDIO_SECONDS: f64 = 20.0 * 60.0;
const MAX_INLINE_AUDIO_BYTES: usize = 36 * 1024 * 1024;
const MAX_FRAMES: usize = 32;
const MAX_FPS: f64 = 2.0;
pub const SCALE_FILTER: &str =
    "scale='min(768,iw)':'min(768,ih)':force_original_aspect_ratio=decrease";
pub const FFMPEG_TIMEOUT: f64 = 120.0;
pub const AUDIO_CONTEXT_TOKENS_PER_SECOND: usize = 10;
pub const AUDIO_PART_TYPES: &[&str] = &["input_audio", "audio"];
pub const VIDEO_GROUP_LABEL_PREFIX: &str = "[Video frames from ";

const DEFAULT_MEDIA_CAPTION: &str = "What's in this attachment?";
const DEFAULT_IMAGE_CAPTION: &str = "What do you see in this image?";
const UNKNOWN_LENGTH: &str = "could not check the clip length";

/// A local clip that cannot be prepared. Message text is pinned to the oracle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaUnavailable(pub String);

impl std::fmt::Display for MediaUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MediaUnavailable {}

/// Result of a prepared clip: its wire parts plus the model-visible hint line.
#[derive(Debug, Clone)]
pub struct PreparedMedia {
    pub kind: &'static str,
    pub path: String,
    pub parts: Vec<Value>,
    pub hint: String,
}

/// ffprobe-reduced description of a media file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub duration: Option<f64>,
    pub has_video: bool,
    pub has_audio: bool,
}

fn has_ext(suffix: &str, set: &[&str]) -> bool {
    set.contains(&suffix)
}

fn suffix_of(path: &Path) -> String {
    path.extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn exe_exists(candidate: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(candidate) {
            Ok(m) => m.is_file() && (m.permissions().mode() & 0o111) != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        candidate.is_file()
    }
}

/// Resolve a command from PATH (or an explicit path), matching the oracle's locate_command.
pub(crate) fn resolve_tool(name: &str) -> Option<String> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return exe_exists(p).then(|| name.to_string());
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if exe_exists(&cand) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Run a command with null stdin, captured output and a wall-clock timeout.
pub(crate) fn run_command(cmd: &[String], timeout: Duration) -> io::Result<Output> {
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let start = Instant::now();
    loop {
        match child.try_wait()? {
            Some(_) => return child.wait_with_output(),
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Self-cleaning temporary directory used by the media preparation paths.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("{prefix}{}_{}_{}", std::process::id(), nanos, n));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sorted_matching(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with(prefix) && n.ends_with(suffix)
                    })
                    .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}

// ── Capability / mode resolution ───────────────────────────────────────────

pub fn coerce_mode(raw: Option<&Value>) -> String {
    let mode = raw
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    if VALID_MODES.contains(&mode.as_str()) {
        mode
    } else {
        "auto".to_string()
    }
}

pub fn coerce_capability_bool(raw: Option<&Value>) -> Option<bool> {
    match raw? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ if n.as_u64().is_some() => None,
            _ if n.as_f64().map(|f| f == 0.0 || f == 1.0).unwrap_or(false) => {
                Some(n.as_f64().unwrap() == 1.0)
            }
            _ => None,
        },
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn clean_str(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

const NOUS_ALIASES: &[&str] = &["nous", "nous-portal", "nousresearch"];
const VENDOR_PREFIXES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("gpt", "openai"),
    ("o1", "openai"),
    ("o3", "openai"),
    ("o4", "openai"),
    ("gemini", "google"),
    ("gemma", "google"),
    ("deepseek", "deepseek"),
    ("glm", "z-ai"),
    ("kimi", "moonshotai"),
    ("minimax", "minimax"),
    ("grok", "x-ai"),
    ("qwen", "qwen"),
    ("mimo", "xiaomi"),
    ("trinity", "arcee-ai"),
    ("nemotron", "nvidia"),
    ("llama", "meta-llama"),
    ("step", "stepfun"),
];
const AGGREGATOR_PROVIDERS: &[&str] = &["openrouter", "nous", "ai-gateway", "kilocode"];
const MATCHING_PREFIX_STRIP_PROVIDERS: &[&str] = &[
    "zai",
    "kimi-coding",
    "kimi-coding-cn",
    "minimax",
    "minimax-oauth",
    "minimax-cn",
    "alibaba",
    "qwen-oauth",
    "xiaomi",
    "arcee",
    "ollama-cloud",
    "nebius-token-factory",
    "custom",
    "gemini",
    "xai",
];

/// Resolve config/CLI provider aliases to their canonical Hermes id (catalog slug in Rust).
pub fn canonical_provider(provider: &str) -> String {
    let low = provider.trim().to_lowercase();
    if low.is_empty() {
        return String::new();
    }
    if NOUS_ALIASES.contains(&low.as_str()) {
        return "nous".to_string();
    }
    match low.as_str() {
        "google-ai-studio" | "google-gemini" | "google" => "gemini",
        "claude-oauth" | "commandcode-claude" => "anthropic",
        "aws-bedrock" => "bedrock",
        "xai-oauth" => "xai",
        "openai-codex" | "codex" => "openai-codex",
        _ => &low,
    }
    .to_string()
}

fn detect_vendor(name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((vendor, _)) = trimmed.split_once('/') {
        if vendor.is_empty() {
            return None;
        }
        return VENDOR_PREFIXES
            .iter()
            .find(|(_, v)| v.eq_ignore_ascii_case(vendor))
            .map(|(_, v)| *v);
    }
    let lower = trimmed.to_lowercase();
    let first = lower.split('-').next().unwrap_or("");
    if let Some((_, vendor)) = VENDOR_PREFIXES.iter().find(|(k, _)| *k == first) {
        return Some(vendor);
    }
    VENDOR_PREFIXES
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))
        .map(|(_, vendor)| *vendor)
}

fn strip_matching_provider_prefix(model: &str, target_provider: &str) -> String {
    let cut = [model.find('/'), model.find(':')]
        .into_iter()
        .flatten()
        .min();
    let Some(cut) = cut else {
        return model.to_string();
    };
    let prefix = &model[..cut];
    let remainder = &model[cut + 1..];
    if prefix.trim().is_empty() || remainder.trim().is_empty() {
        return model.to_string();
    }
    let target = canonical_provider(target_provider);
    if target == "custom" {
        return if prefix.trim().eq_ignore_ascii_case("custom") {
            remainder.trim().to_string()
        } else {
            model.to_string()
        };
    }
    let normalized_prefix = canonical_provider(prefix);
    if !normalized_prefix.is_empty() && normalized_prefix == target {
        remainder.trim().to_string()
    } else {
        model.to_string()
    }
}

fn normalize_model_for_provider(model_name: &str, target_provider: &str) -> String {
    let name = model_name.trim();
    if name.is_empty() {
        return String::new();
    }
    let target = canonical_provider(target_provider);
    let mut out = name.to_string();
    if target == "custom" {
        if let Some(rest) = out
            .strip_prefix("custom/")
            .or_else(|| out.strip_prefix("custom:"))
        {
            out = rest.trim().to_string();
        }
    }
    if MATCHING_PREFIX_STRIP_PROVIDERS.contains(&target.as_str()) || target == "custom" {
        out = strip_matching_provider_prefix(&out, &target);
    }
    if AGGREGATOR_PROVIDERS.contains(&target.as_str()) && !out.contains('/') {
        if let Some(vendor) = detect_vendor(&out) {
            out = format!("{vendor}/{out}");
        }
    }
    if target == "xiaomi" {
        out = out.to_lowercase();
    }
    out.to_lowercase()
}

/// Strip any `model.supports_audio` / `model.audio` capability override when the route is not the
/// configured main model (mirrors `_main_scoped_cfg`). Returns a new config value.
pub fn main_scoped_cfg(
    cfg: Option<&Value>,
    provider: &str,
    model: &str,
    requested_provider: &str,
) -> Option<Value> {
    let cfg = cfg?;
    let Some(obj) = cfg.as_object() else {
        return Some(cfg.clone());
    };
    let Some(model_cfg) = obj.get("model").and_then(Value::as_object) else {
        return Some(cfg.clone());
    };
    if !model_cfg.contains_key("supports_audio")
        && !model_cfg.contains_key("audio")
        && !model_cfg.contains_key("supports_video")
        && !model_cfg.contains_key("video")
    {
        return Some(cfg.clone());
    }
    let main_model = clean_str(model_cfg.get("default"));
    let main_provider = canonical_provider(&clean_str(model_cfg.get("provider")));
    let effective_provider = if main_provider.is_empty() {
        provider
    } else {
        main_provider.as_str()
    };
    let norm = |name: &str| {
        let normalized = normalize_model_for_provider(name, effective_provider);
        if normalized.is_empty() {
            name.trim().to_lowercase()
        } else {
            normalized.trim().to_lowercase()
        }
    };
    let same_model = main_model.is_empty() || norm(&main_model) == norm(model);
    let same_provider = main_provider.is_empty()
        || [provider, requested_provider]
            .into_iter()
            .filter(|p| !p.is_empty())
            .any(|p| canonical_provider(p) == main_provider);
    if same_model && same_provider {
        return Some(cfg.clone());
    }
    let mut stripped = model_cfg.clone();
    stripped.remove("supports_audio");
    stripped.remove("audio");
    stripped.remove("supports_video");
    stripped.remove("video");
    let mut new_obj = obj.clone();
    new_obj.insert("model".to_string(), Value::Object(stripped));
    Some(Value::Object(new_obj))
}

fn model_capability_from_models(
    models_cfg: Option<&Value>,
    model: &str,
    keys: (&str, &str),
) -> Option<bool> {
    let per_model = models_cfg?.as_object()?.get(model)?.as_object()?;
    let raw = per_model.get(keys.0).or_else(|| per_model.get(keys.1));
    coerce_capability_bool(raw)
}

fn supports_capability_override(
    cfg: Option<&Value>,
    provider: &str,
    model: &str,
    requested_provider: &str,
    keys: (&str, &str),
) -> Option<bool> {
    let cfg = cfg?.as_object()?;
    let model_cfg = cfg.get("model").and_then(Value::as_object);
    if let Some(model_cfg) = model_cfg {
        if let Some(v) = coerce_capability_bool(model_cfg.get(keys.0)) {
            return Some(v);
        }
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut push_candidate = |c: String| {
        if c.is_empty() || candidates.contains(&c) {
            return;
        }
        candidates.push(c.clone());
        if let Some(bare) = c.strip_prefix("custom:") {
            if !bare.is_empty() && !candidates.iter().any(|x| x == bare) {
                candidates.push(bare.to_string());
            }
        }
    };
    push_candidate(requested_provider.trim().to_string());
    push_candidate(provider.trim().to_string());
    push_candidate(clean_str(model_cfg.and_then(|m| m.get("provider"))));

    let providers_cfg = cfg.get("providers").and_then(Value::as_object);
    let mut model_maps: Vec<Option<&Value>> = Vec::new();
    for cand in &candidates {
        let models = providers_cfg
            .and_then(|p| p.get(cand))
            .and_then(|p| p.as_object())
            .and_then(|p| p.get("models"));
        model_maps.push(models);
    }
    if let Some(entries) = cfg.get("custom_providers").and_then(Value::as_array) {
        for cand in &candidates {
            let wanted = cand.trim().to_lowercase();
            for entry in entries {
                let Some(entry_obj) = entry.as_object() else {
                    continue;
                };
                if clean_str(entry_obj.get("name")).to_lowercase() == wanted {
                    model_maps.push(entry_obj.get("models"));
                }
            }
        }
    }
    for models in model_maps {
        if let Some(v) = model_capability_from_models(models, model, keys) {
            return Some(v);
        }
    }
    None
}

fn strip_codex_context_variant_suffix(model: &str) -> String {
    let raw = model.trim();
    if raw.to_lowercase().ends_with("-900k") {
        raw[..raw.len() - 5].to_string()
    } else {
        raw.to_string()
    }
}

/// True/False when audio-input capability is known for the route, None when unknown.
pub fn lookup_supports_audio(
    provider: &str,
    model: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
) -> Option<bool> {
    let scoped = main_scoped_cfg(cfg, provider, model, requested_provider);
    if let Some(v) = supports_capability_override(
        scoped.as_ref(),
        provider,
        model,
        requested_provider,
        ("supports_audio", "audio"),
    ) {
        return Some(v);
    }
    let canonical = canonical_provider(provider);
    let model = model.trim();
    if canonical.is_empty() || model.is_empty() {
        return None;
    }
    if canonical == "nous" {
        // Offline build: the Nous Portal catalog is not available; no local model list.
        return None;
    }
    if canonical == "openai-codex" {
        let _ = strip_codex_context_variant_suffix(model);
    }
    // models.dev is unavailable offline.
    None
}

/// Image/video capability lookup used by the `video` route decision.
pub fn lookup_supports_vision(
    provider: &str,
    model: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
) -> Option<bool> {
    if let Some(v) = supports_capability_override(
        cfg,
        provider,
        model,
        requested_provider,
        ("supports_vision", "vision"),
    ) {
        return Some(v);
    }
    let canonical = canonical_provider(provider);
    if canonical != provider.trim() {
        if let Some(v) = supports_capability_override(
            cfg,
            &canonical,
            model,
            requested_provider,
            ("supports_vision", "vision"),
        ) {
            return Some(v);
        }
    }
    if canonical.is_empty() || model.trim().is_empty() {
        return None;
    }
    crate::provider::catalog::find(&canonical).and_then(|entry| entry.capabilities.vision)
}

/// True/False when video-input capability is known for the route, None when unknown.
pub fn lookup_supports_video(
    provider: &str,
    model: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
) -> Option<bool> {
    let scoped = main_scoped_cfg(cfg, provider, model, requested_provider);
    if let Some(v) = supports_capability_override(
        scoped.as_ref(),
        provider,
        model,
        requested_provider,
        ("supports_video", "video"),
    ) {
        return Some(v);
    }
    let canonical = canonical_provider(provider);
    let model = model.trim();
    if canonical.is_empty() || model.is_empty() {
        return None;
    }
    if canonical != provider.trim() {
        if let Some(v) = supports_capability_override(
            cfg,
            &canonical,
            model,
            requested_provider,
            ("supports_video", "video"),
        ) {
            return Some(v);
        }
    }
    crate::provider::catalog::find(&canonical).and_then(|entry| entry.capabilities.video)
}

/// `"native"` or `"text"` for an `audio` or `video` attachment this turn.
pub fn decide_media_input_mode(
    kind: &str,
    provider: &str,
    model: &str,
    cfg: Option<&Value>,
    requested_provider: &str,
    api_mode: &str,
) -> &'static str {
    let agent_cfg = cfg.and_then(|c| c.get("agent")).and_then(Value::as_object);
    let mode_key = format!("{kind}_input_mode");
    let configured = coerce_mode(agent_cfg.and_then(|a| a.get(mode_key.as_str())));
    if api_mode == "codex_app_server" || (kind == "audio" && !AUDIO_API_MODES.contains(&api_mode)) {
        return "text";
    }
    if configured != "auto" {
        return if configured == "native" {
            "native"
        } else {
            "text"
        };
    }
    match kind {
        "video" => {
            if lookup_supports_video(provider, model, cfg, requested_provider) == Some(true) {
                "native"
            } else {
                "text"
            }
        }
        "audio" => {
            if lookup_supports_audio(provider, model, cfg, requested_provider) == Some(true) {
                "native"
            } else {
                "text"
            }
        }
        _ => "text",
    }
}

// ── Classification & probing ────────────────────────────────────────────────

pub fn probe(path: &Path) -> Probe {
    let suffix = suffix_of(path);
    let guess = Probe {
        duration: None,
        has_video: has_ext(&suffix, VIDEO_EXTENSIONS) && suffix != ".webm",
        has_audio: has_ext(&suffix, AUDIO_EXTENSIONS),
    };
    let Some(ffprobe) = resolve_tool("ffprobe") else {
        return guess;
    };
    let argv: Vec<String> = vec![
        ffprobe,
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "format=duration:stream=codec_type:stream_disposition=attached_pic".into(),
        "-of".into(),
        "json".into(),
        path.to_string_lossy().into_owned(),
    ];
    let Ok(proc) = run_command(&argv, Duration::from_secs(20)) else {
        return guess;
    };
    if !proc.status.success() {
        return guess;
    }
    let data: Value = serde_json::from_slice(&proc.stdout).unwrap_or(Value::Null);
    let streams: Vec<&Map<String, Value>> = data
        .get("streams")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    if streams.is_empty() {
        return guess;
    }
    let video = streams.iter().any(|s| {
        s.get("codec_type").and_then(Value::as_str) == Some("video")
            && !s
                .get("disposition")
                .and_then(Value::as_object)
                .and_then(|d| d.get("attached_pic"))
                .map(|v| match v {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                    _ => false,
                })
                .unwrap_or(false)
    });
    let duration = data
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| match d {
            Value::String(s) => s.parse::<f64>().ok(),
            Value::Number(n) => n.as_f64(),
            _ => None,
        })
        .filter(|d| *d != 0.0);
    Probe {
        duration,
        has_video: video,
        has_audio: streams
            .iter()
            .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")),
    }
}

/// `"audio"`, `"video"` or None for a local file; ambiguous containers are settled by streams.
pub fn media_kind(path: &Path) -> Option<&'static str> {
    let suffix = suffix_of(path);
    if !has_ext(&suffix, AUDIO_EXTENSIONS) && !has_ext(&suffix, VIDEO_EXTENSIONS) {
        return None;
    }
    if AMBIGUOUS_EXTENSIONS.contains(&suffix.as_str()) && path.is_file() {
        let p = probe(path);
        if p.has_video {
            return Some("video");
        }
        if p.has_audio {
            return Some("audio");
        }
    }
    if has_ext(&suffix, AUDIO_EXTENSIONS) {
        Some("audio")
    } else {
        Some("video")
    }
}

/// `(other, audio, video)` paths, order kept.
pub fn split_media_paths<I, S>(paths: I) -> (Vec<String>, Vec<String>, Vec<String>)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut other = Vec::new();
    let mut audio = Vec::new();
    let mut video = Vec::new();
    for raw in paths {
        let raw = raw.as_ref().to_string();
        match media_kind(Path::new(&raw)) {
            Some("audio") => audio.push(raw),
            Some("video") => video.push(raw),
            _ => other.push(raw),
        }
    }
    (other, audio, video)
}

// ── Preparation ─────────────────────────────────────────────────────────────

pub fn fmt_duration(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds else {
        return "length unknown".to_string();
    };
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let s = seconds.round() as i64;
    format!("{}m{:02}s", s / 60, s % 60)
}

pub fn media_duration_label(path: &Path) -> String {
    fmt_duration(probe(path).duration)
}

fn require_ffmpeg() -> Result<String, MediaUnavailable> {
    resolve_tool("ffmpeg").ok_or_else(|| {
        MediaUnavailable("ffmpeg is not installed, so the clip could not be prepared".into())
    })
}

fn encode_audio(
    ffmpeg: &str,
    src: &Path,
    out_dir: &Path,
) -> Result<(Vec<u8>, &'static str), MediaUnavailable> {
    let head: Vec<String> = vec![
        ffmpeg.to_string(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        src.to_string_lossy().into_owned(),
        "-vn".into(),
        "-ac".into(),
        "1".into(),
    ];
    let variants: [(&'static str, Vec<String>); 2] = [
        (
            "mp3",
            vec![
                "-ar".into(),
                "24000".into(),
                "-b:a".into(),
                "64k".into(),
                "-f".into(),
                "mp3".into(),
            ],
        ),
        (
            "wav",
            vec!["-ar".into(), "16000".into(), "-f".into(), "wav".into()],
        ),
    ];
    for (fmt, tail) in variants {
        let out = out_dir.join(format!("audio.{fmt}"));
        let mut argv = head.clone();
        argv.push("-t".into());
        argv.push(format!("{MAX_AUDIO_SECONDS}"));
        argv.extend(tail);
        argv.push(out.to_string_lossy().into_owned());
        let proc = match run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT)) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(MediaUnavailable("audio conversion timed out".into()))
            }
            Err(_) => return Err(MediaUnavailable("ffmpeg could not decode the audio".into())),
        };
        if proc.status.success() {
            if let Ok(raw) = fs::read(&out) {
                if raw.len() > 1024 {
                    return Ok((raw, fmt));
                }
            }
        }
    }
    Err(MediaUnavailable("ffmpeg could not decode the audio".into()))
}

pub fn audio_part(raw: &[u8], fmt: &str, seconds: Option<f64>) -> Result<Value, MediaUnavailable> {
    if raw.len() > MAX_INLINE_AUDIO_BYTES {
        return Err(MediaUnavailable(
            "the audio is over the 50 MiB inline limit".into(),
        ));
    }
    let data = base64::engine::general_purpose::STANDARD.encode(raw);
    let part = json!({"type": "input_audio", "input_audio": {"data": data, "format": fmt}});
    remember_duration(&part, seconds);
    Ok(part)
}

/// A WAV file's length from its own header; None when unparseable.
pub fn wav_seconds(path: &Path) -> Option<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut fh = fs::File::open(path).ok()?;
    let mut head = [0u8; 12];
    fh.read_exact(&mut head).ok()?;
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let mut rate: u32 = 0;
    let mut chunk = [0u8; 8];
    while fh.read_exact(&mut chunk).is_ok() {
        let cid = &chunk[0..4];
        let mut size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as u64;
        if cid == b"fmt " {
            let mut fmt = vec![0u8; size.min(64 * 1024) as usize];
            fh.read_exact(&mut fmt).ok()?;
            if fmt.len() >= 12 {
                rate = u32::from_le_bytes([fmt[8], fmt[9], fmt[10], fmt[11]]);
            }
            size -= fmt.len() as u64;
        } else if cid == b"data" {
            let file_size = fh.metadata().ok()?.len();
            let pos = fh.stream_position().ok()?;
            let data = size.min(file_size.saturating_sub(pos));
            if rate == 0 {
                return None;
            }
            return Some(data as f64 / rate as f64);
        }
        let step = size + (size & 1);
        if fh.seek(SeekFrom::Current(step as i64)).is_err() {
            return None;
        }
    }
    None
}

fn check_readable(path: &Path) -> Result<(), MediaUnavailable> {
    if !path.is_file() {
        return Err(MediaUnavailable("the file is missing".into()));
    }
    Ok(())
}

/// One `input_audio` part for an audio file; WAV/MP3 under the size cap pass through untouched.
pub fn prepare_audio(path: &Path) -> Result<PreparedMedia, MediaUnavailable> {
    let path_str = path.to_string_lossy().into_owned();
    check_readable(path)?;
    let mut duration = probe(path).duration;
    if duration.is_none() && suffix_of(path) == ".wav" {
        duration = wav_seconds(path);
    }
    let duration = duration.ok_or_else(|| MediaUnavailable(UNKNOWN_LENGTH.into()))?;
    if duration > MAX_AUDIO_SECONDS {
        return Err(MediaUnavailable(format!(
            "the clip is {}, over the model's 20-minute limit",
            fmt_duration(Some(duration))
        )));
    }
    let fmt = match suffix_of(path).as_str() {
        ".wav" => Some("wav"),
        ".mp3" => Some("mp3"),
        _ => None,
    };
    let part = match fmt {
        Some(fmt)
            if fs::metadata(path)
                .map(|m| m.len() as usize <= MAX_INLINE_AUDIO_BYTES)
                .unwrap_or(false) =>
        {
            let raw = fs::read(path)
                .map_err(|_| MediaUnavailable("the file could not be read".into()))?;
            audio_part(&raw, fmt, Some(duration))?
        }
        _ => {
            let ffmpeg = require_ffmpeg()?;
            let td = TempDir::new("hermes_audio_")
                .map_err(|_| MediaUnavailable("the file could not be read".into()))?;
            let (raw, fmt) = encode_audio(&ffmpeg, path, td.path())?;
            audio_part(&raw, fmt, Some(duration))?
        }
    };
    let hint = format!(
        "[Audio attached at: {path_str} | {}]",
        fmt_duration(Some(duration))
    );
    Ok(PreparedMedia {
        kind: "audio",
        path: path_str,
        parts: vec![part],
        hint,
    })
}

/// `(fps, argvs)` to sample a video's frames as `out_dir/frame_NNNN.jpg` (≤ 768 px, JPEG q4).
pub fn frame_sampling_runs(
    ffmpeg: &str,
    src: &Path,
    out_dir: &Path,
    duration: Option<f64>,
    max_frames: usize,
    max_fps: f64,
    fallback_frames: usize,
) -> (f64, Vec<Vec<String>>) {
    let fps = match duration {
        Some(d) if d > 0.0 => (max_fps.min(max_frames as f64 / d)).max(1e-6),
        _ => max_fps,
    };
    let src = src.to_string_lossy().into_owned();
    let out = out_dir
        .join("frame_%04d.jpg")
        .to_string_lossy()
        .into_owned();
    let head = |vf: &str| -> Vec<String> {
        vec![
            ffmpeg.to_string(),
            "-v".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            src.clone(),
            "-vf".into(),
            vf.into(),
        ]
    };
    let tail = |argv: &mut Vec<String>| {
        argv.extend(["-q:v".into(), "4".into(), out.clone()]);
    };
    let mut first = head(&format!("fps={},{SCALE_FILTER}", fmt_g(fps, 6)));
    first.extend(["-frames:v".into(), max_frames.to_string()]);
    tail(&mut first);
    let mut second = head(SCALE_FILTER);
    second.extend(["-frames:v".into(), fallback_frames.to_string()]);
    tail(&mut second);
    (fps, vec![first, second])
}

/// Python `format(x, ".{precision}g")` approximation.
pub(crate) fn fmt_g(value: f64, precision: usize) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let precision = precision.max(1);
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exp_str) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa
        .trim_start_matches('-')
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    let sign = if negative { "-" } else { "" };
    if exp >= -4 && exp < precision as i32 {
        let (int_part, frac_part) = if exp >= 0 {
            let cut = (exp as usize + 1).min(digits.len());
            let int_part = digits[..cut].to_string();
            let frac_part = if cut < digits.len() {
                digits[cut..].to_string()
            } else {
                String::new()
            };
            (int_part, frac_part)
        } else {
            let zeros = "0".repeat((-exp - 1) as usize);
            ("0".to_string(), format!("{zeros}{digits}"))
        };
        let frac_trimmed = frac_part.trim_end_matches('0');
        if frac_trimmed.is_empty() {
            format!("{sign}{int_part}")
        } else {
            format!("{sign}{int_part}.{frac_trimmed}")
        }
    } else {
        let mantissa_trimmed = mantissa.trim_end_matches('0').trim_end_matches('.');
        let exp_sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa_trimmed}e{exp_sign}{:02}", exp.abs())
    }
}

fn extract_frames(
    ffmpeg: &str,
    src: &Path,
    out_dir: &Path,
    duration: Option<f64>,
) -> Result<(Vec<Value>, f64), MediaUnavailable> {
    let (fps, runs) = frame_sampling_runs(
        ffmpeg, src, out_dir, duration, MAX_FRAMES, MAX_FPS, MAX_FRAMES,
    );
    for argv in runs {
        match run_command(&argv, Duration::from_secs_f64(FFMPEG_TIMEOUT)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(MediaUnavailable("frame extraction timed out".into()))
            }
            Err(_) => {}
        }
        let frames = sorted_matching(out_dir, "frame_", ".jpg");
        if !frames.is_empty() {
            let mut parts = Vec::new();
            for f in frames {
                let raw = fs::read(&f)
                    .map_err(|_| MediaUnavailable("the file could not be read".into()))?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
                parts.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}));
            }
            return Ok((parts, fps));
        }
    }
    Err(MediaUnavailable(
        "ffmpeg could not decode any video frames".into(),
    ))
}

/// Uniformly sampled JPEG frames plus, when requested and present, the soundtrack as one audio part.
pub fn prepare_video(path: &Path, include_audio: bool) -> Result<PreparedMedia, MediaUnavailable> {
    let path_str = path.to_string_lossy().into_owned();
    check_readable(path)?;
    let ffmpeg = require_ffmpeg()?;
    let p = probe(path);
    let td = TempDir::new("hermes_video_")
        .map_err(|_| MediaUnavailable("the file could not be read".into()))?;
    let (frames, fps) = extract_frames(&ffmpeg, path, td.path(), p.duration)?;
    let mut parts = Vec::new();
    let mut sound = "no soundtrack".to_string();
    if p.has_audio && !include_audio {
        sound = "soundtrack not sent (this model does not take audio)".into();
    } else if p.has_audio && p.duration.is_none() {
        sound = format!("soundtrack not sent ({UNKNOWN_LENGTH})");
    } else if p.has_audio && p.duration.unwrap_or(0.0) > MAX_AUDIO_SECONDS {
        sound = "soundtrack not sent (over the model's 20-minute audio limit)".into();
    } else if p.has_audio {
        match encode_audio(&ffmpeg, path, td.path())
            .and_then(|(raw, fmt)| audio_part(&raw, fmt, p.duration))
        {
            Ok(part) => {
                parts.push(part);
                sound = "soundtrack attached as audio".into();
            }
            Err(e) => sound = format!("soundtrack not sent ({e})"),
        }
    }
    let step = 1.0 / fps;
    let last = (frames.len().saturating_sub(1) as f64) * step;
    let plural = if frames.len() == 1 { "" } else { "s" };
    let sampling = format!(
        "{} frame{} in order, one every {}s from t=0s to t={last:.1}s",
        frames.len(),
        plural,
        fmt_g(step, 2)
    );
    let mut all_parts = vec![json!({
        "type": "text",
        "text": format!("{VIDEO_GROUP_LABEL_PREFIX}{path_str} | {sampling}; {sound}]"),
    })];
    all_parts.extend(frames);
    all_parts.extend(parts);
    let hint = format!(
        "[Video attached at: {path_str} | {}]",
        fmt_duration(p.duration)
    );
    Ok(PreparedMedia {
        kind: "video",
        path: path_str,
        parts: all_parts,
        hint,
    })
}

// ── Native turn assembly ────────────────────────────────────────────────────

fn sniff_mime(raw: &[u8]) -> Option<&'static str> {
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if raw.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if raw.len() >= 12 && raw.starts_with(b"RIFF") && &raw[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if raw.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if raw.starts_with(b"II*\0") || raw.starts_with(b"MM\0*") {
        return Some("image/tiff");
    }
    if raw.starts_with(&[0, 0, 1, 0]) {
        return Some("image/x-icon");
    }
    if raw.len() >= 12 && &raw[4..8] == b"ftyp" {
        let brand = &raw[8..12];
        match brand {
            b"avif" | b"avis" => return Some("image/avif"),
            b"heic" | b"heix" | b"hevc" | b"hevx" => return Some("image/heic"),
            _ => {}
        }
    }
    let head: String = String::from_utf8_lossy(&raw[..raw.len().min(512)])
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_lowercase();
    if (head.starts_with("<?xml") || head.starts_with("<svg")) && head.contains("<svg") {
        return Some("image/svg+xml");
    }
    None
}

fn guess_image_mime(path: &Path, raw: &[u8]) -> String {
    if let Some(mime) = sniff_mime(raw) {
        return mime.to_string();
    }
    match suffix_of(path).as_str() {
        ".jpg" | ".jpeg" => "image/jpeg".into(),
        ".png" => "image/png".into(),
        ".gif" => "image/gif".into(),
        ".webp" => "image/webp".into(),
        ".bmp" => "image/bmp".into(),
        _ => "image/jpeg".into(),
    }
}

fn file_to_data_url(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let mime = guess_image_mime(path, &raw);
    if !["image/png", "image/jpeg", "image/gif", "image/webp"].contains(&mime.as_str()) {
        return None; // Pillow is not available in this build; exotic formats are skipped.
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
    Some(format!("data:{mime};base64,{b64}"))
}

/// OpenAI-style content list for a user turn's images, plus skipped local paths.
pub fn build_native_content_parts(
    user_text: &str,
    image_paths: &[String],
    image_urls: Option<&[String]>,
) -> (Vec<Value>, Vec<String>) {
    let mut skipped = Vec::new();
    let mut attached: Vec<(String, String)> = Vec::new();
    for raw_path in image_paths {
        let p = Path::new(raw_path);
        let data_url = if p.exists() && p.is_file() {
            file_to_data_url(p)
        } else {
            None
        };
        match data_url {
            Some(url) => attached.push((url, format!("[Image attached at: {raw_path}]"))),
            None => skipped.push(raw_path.clone()),
        }
    }
    if let Some(urls) = image_urls {
        for u in urls {
            let u = u.trim();
            if !u.is_empty() {
                attached.push((u.to_string(), format!("[Image attached: {u}]")));
            }
        }
    }
    let text = user_text.trim();
    if attached.is_empty() {
        return (
            if text.is_empty() {
                vec![]
            } else {
                vec![json!({"type": "text", "text": text})]
            },
            skipped,
        );
    }
    let caption = if text.is_empty() {
        DEFAULT_IMAGE_CAPTION
    } else {
        text
    };
    let hints: Vec<String> = attached.iter().map(|(_, h)| h.clone()).collect();
    let combined = format!("{caption}\n\n{}", hints.join("\n"));
    let mut parts = vec![json!({"type": "text", "text": combined})];
    for (url, _) in &attached {
        parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
    }
    (parts, skipped)
}

/// `content` for a user turn with images, audio and video; skipped lists unreadable attachments.
pub fn build_native_media_parts(
    user_text: &str,
    image_paths: &[String],
    audio_paths: &[String],
    video_paths: &[String],
    video_audio: bool,
    image_urls: Option<&[String]>,
) -> (Vec<Value>, Vec<(String, String)>) {
    let mut prepared: Vec<PreparedMedia> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for a in audio_paths {
        match prepare_audio(Path::new(a)) {
            Ok(m) => prepared.push(m),
            Err(e) => skipped.push((a.clone(), e.to_string())),
        }
    }
    for v in video_paths {
        match prepare_video(Path::new(v), video_audio) {
            Ok(m) => prepared.push(m),
            Err(e) => skipped.push((v.clone(), e.to_string())),
        }
    }
    let (parts, bad_images) = build_native_content_parts(user_text, image_paths, image_urls);
    for p in bad_images {
        skipped.push((p, "the image could not be read".into()));
    }
    if prepared.is_empty() {
        return (parts, skipped);
    }
    let hints = prepared
        .iter()
        .map(|m| m.hint.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let (head, rest) = if !parts.is_empty() {
        let first_text = parts[0].get("text").and_then(Value::as_str).unwrap_or("");
        let rest = parts[1..].to_vec();
        let sep = if rest.is_empty() { "\n\n" } else { "\n" };
        (
            json!({"type": "text", "text": format!("{first_text}{sep}{hints}")}),
            rest,
        )
    } else {
        (
            json!({"type": "text", "text": format!("{DEFAULT_MEDIA_CAPTION}\n\n{hints}")}),
            Vec::new(),
        )
    };
    let mut out = vec![head];
    out.extend(rest);
    for m in &prepared {
        out.extend(m.parts.iter().cloned());
    }
    (out, skipped)
}

// ── Hint parsing & clip durations ───────────────────────────────────────────

fn part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(s) => Some(s.as_str()),
        Value::Object(o) => {
            let kind = o.get("type").and_then(Value::as_str);
            if kind == Some("text") || kind == Some("input_text") {
                Some(o.get("text").and_then(Value::as_str).unwrap_or(""))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_audio_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .map(|t| AUDIO_PART_TYPES.contains(&t))
        .unwrap_or(false)
}

/// The video path a group label part names, None for any other part.
pub fn video_group_path(part: &Value) -> Option<String> {
    let text = part_text(part)?;
    if !text.starts_with(VIDEO_GROUP_LABEL_PREFIX) {
        return None;
    }
    let rest = &text[VIDEO_GROUP_LABEL_PREFIX.len()..];
    let path = rest.split_once(" | ").map(|(p, _)| p).unwrap_or(rest);
    let path = path.trim_end_matches(']');
    Some(path.to_string())
}

struct HintMatch {
    path: String,
    details: String,
    start: usize,
    end: usize,
}

fn find_hints(text: &str, audio_only: bool) -> Vec<HintMatch> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = text[from..].find('[') {
        let start = from + rel;
        let rest = &text[start..];
        let prefix_len = if rest.starts_with("[Audio attached at: ") {
            20
        } else if !audio_only && rest.starts_with("[Video attached at: ") {
            20
        } else {
            from = start + 1;
            continue;
        };
        let body = &rest[prefix_len..];
        let Some(sep) = body.find(" | ") else {
            from = start + 1;
            continue;
        };
        let path = &body[..sep];
        if path.is_empty() || path.contains('\n') {
            from = start + 1;
            continue;
        }
        let after_sep = &body[sep + 3..];
        let Some(close) = after_sep.find(']') else {
            from = start + 1;
            continue;
        };
        let details = &after_sep[..close];
        if details.contains('\n') {
            from = start + 1;
            continue;
        }
        let end = start + prefix_len + sep + 3 + close + 1;
        out.push(HintMatch {
            path: path.to_string(),
            details: details.to_string(),
            start,
            end,
        });
        from = end;
    }
    out
}

fn decimal_seconds(raw: &str) -> Option<f64> {
    if raw.is_empty() {
        return None;
    }
    match raw.split_once('.') {
        Some((left, right)) => {
            if left.is_empty()
                || right.is_empty()
                || !left.bytes().all(|b| b.is_ascii_digit())
                || !right.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
        }
        None if !raw.bytes().all(|b| b.is_ascii_digit()) => return None,
        None => {}
    }
    raw.parse::<f64>().ok()
}

fn hint_seconds(label: &str) -> Option<f64> {
    let label = label.trim();
    if let Some((mins, secs)) = label.split_once('m') {
        if mins.is_empty() || !mins.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let minutes: u64 = mins.parse().ok()?;
        let secs = secs.strip_suffix('s')?;
        return Some(minutes as f64 * 60.0 + decimal_seconds(secs)?);
    }
    let secs = label.strip_suffix('s')?;
    decimal_seconds(secs)
}

/// Source path of each audio part, in order; video soundtracks take the group label's path.
pub fn audio_part_paths(parts: &[Value]) -> Vec<Option<String>> {
    let mut hints: VecDeque<String> = VecDeque::new();
    for p in parts {
        if let Some(t) = part_text(p) {
            for m in find_hints(t, true) {
                hints.push_back(m.path);
            }
        }
    }
    let mut paths = Vec::new();
    let mut group: Option<String> = None;
    for part in parts {
        if part_text(part).is_some() {
            group = video_group_path(part);
        } else if is_audio_part(part) {
            let path = match &group {
                Some(g) if !g.is_empty() => Some(g.clone()),
                _ => hints.pop_front(),
            };
            paths.push(path);
        }
    }
    paths
}

/// `(part index, seconds, known)` for each audio part of one message, oldest first.
pub fn audio_parts_seconds(parts: &[Value]) -> Vec<(usize, f64, bool)> {
    let mut hinted: HashMap<String, Option<f64>> = HashMap::new();
    for p in parts {
        if let Some(t) = part_text(p) {
            for m in find_hints(t, false) {
                hinted.insert(m.path, hint_seconds(&m.details));
            }
        }
    }
    let paths = audio_part_paths(parts);
    let mut path_iter = paths.into_iter();
    let mut out = Vec::new();
    for (j, part) in parts.iter().enumerate() {
        if !is_audio_part(part) {
            continue;
        }
        let path = path_iter.next().flatten();
        let mut seconds = known_audio_part_seconds(part);
        if seconds.is_none() {
            if let Some(p) = &path {
                seconds = hinted.get(p).copied().flatten();
            }
        }
        match seconds {
            Some(s) => out.push((j, s, true)),
            None => out.push((j, audio_part_seconds_estimate(part), false)),
        }
    }
    out
}

/// `(base64 data, format)` of an audio part in either wire shape.
pub fn audio_payload(part: &Value) -> (String, String) {
    let Some(obj) = part.as_object() else {
        return (String::new(), String::new());
    };
    if let Some(payload) = obj.get("input_audio").and_then(Value::as_object) {
        return (
            payload
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            payload
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
    }
    if let Some(url) = obj.get("audio_url").and_then(Value::as_str) {
        let (_, data) = url
            .split_once(',')
            .map(|(a, b)| (a, b))
            .unwrap_or(("", url));
        let fmt = if url.starts_with("data:audio/wav") {
            "wav"
        } else {
            "mp3"
        };
        return (data.to_string(), fmt.to_string());
    }
    (String::new(), String::new())
}

fn sha256_hex(data: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// sha256 of the whole base64 payload (`file_id` for uploaded clips; "" for a non-audio part).
pub fn audio_payload_digest(part: &Value) -> String {
    let (mut data, _) = audio_payload(part);
    if data.is_empty() {
        data = part
            .as_object()
            .and_then(|o| o.get("file_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    if data.is_empty() {
        String::new()
    } else {
        sha256_hex(&data)
    }
}

const CACHE_SIZE: usize = 256;

static KNOWN_DURATIONS: LazyLock<Mutex<VecDeque<(String, f64)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

/// Record a clip's probed duration, keyed by payload digest, bounded to 256 entries.
pub fn remember_duration(part: &Value, seconds: Option<f64>) {
    let Some(seconds) = seconds.filter(|s| *s > 0.0) else {
        return;
    };
    let digest = audio_payload_digest(part);
    if digest.is_empty() {
        return;
    }
    let mut cache = KNOWN_DURATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = cache.iter().position(|(k, _)| *k == digest) {
        cache.remove(pos);
    }
    cache.push_back((digest, seconds));
    while cache.len() > CACHE_SIZE {
        cache.pop_front();
    }
}

/// The probed duration of a clip this process prepared, None when not recorded.
pub fn known_audio_part_seconds(part: &Value) -> Option<f64> {
    let digest = audio_payload_digest(part);
    if digest.is_empty() {
        return None;
    }
    let cache = KNOWN_DURATIONS.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .iter()
        .rev()
        .find(|(k, _)| *k == digest)
        .map(|(_, s)| *s)
}

const MP3_BITRATES_MPEG1: [u32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const MP3_BITRATES_MPEG1_L2: [u32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
];
const MP3_BITRATES_MPEG1_L1: [u32; 15] = [
    0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
];
const MP3_BITRATES_MPEG2_L2: [u32; 15] =
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
const MP3_BITRATES_MPEG2_L1: [u32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
];

fn estimated_bytes_per_second(data: &str, fmt: &str) -> u32 {
    let fallback = if fmt == "wav" { 32_000 } else { 8_000 };
    let cut = data.len().min(16384);
    let cut = cut / 4 * 4;
    let Ok(head) = base64::engine::general_purpose::STANDARD.decode(&data[..cut]) else {
        return fallback;
    };
    if fmt == "wav" {
        if head.len() >= 32 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
            let rate = u32::from_le_bytes([head[28], head[29], head[30], head[31]]);
            return if rate > 0 { rate } else { fallback };
        }
        return fallback;
    }
    let mut pos = 0usize;
    if head.len() >= 10 && &head[0..3] == b"ID3" {
        let mut size = 0usize;
        for b in &head[6..10] {
            size = (size << 7) | (*b as usize & 0x7F);
        }
        pos = 10 + size;
    }
    if pos < head.len() {
        for i in pos..head.len().saturating_sub(3) {
            let b1 = head[i + 1];
            let b2 = head[i + 2];
            if head[i] != 0xFF || (b1 & 0xE0) != 0xE0 {
                continue;
            }
            let version = (b1 >> 3) & 3;
            let layer = (b1 >> 1) & 3;
            let index = (b2 >> 4) as usize;
            if version == 1 || layer == 0 || index == 0 || index == 15 {
                continue;
            }
            let table: &[u32; 15] = match (version == 3, layer) {
                (true, 1) => &MP3_BITRATES_MPEG1,
                (true, 2) => &MP3_BITRATES_MPEG1_L2,
                (true, 3) => &MP3_BITRATES_MPEG1_L1,
                (false, 1) => &MP3_BITRATES_MPEG2_L2,
                (false, 2) => &MP3_BITRATES_MPEG2_L2,
                _ => &MP3_BITRATES_MPEG2_L1,
            };
            return table[index] * 125;
        }
    }
    fallback
}

/// Clip length from its payload alone: recorded probe duration, else a header-aware size estimate.
pub fn audio_part_seconds_estimate(part: &Value) -> f64 {
    if let Some(known) = known_audio_part_seconds(part) {
        return known;
    }
    let (data, fmt) = audio_payload(part);
    if data.is_empty() {
        return 0.0;
    }
    let raw_len = data.len() * 3 / 4;
    let bps = estimated_bytes_per_second(&data, &fmt) as f64;
    (raw_len as f64 / bps).max(1.0)
}

/// Context cost of every audio part one message sends (chat content, multimodal envelope, output).
pub fn audio_context_tokens(msg: &Value) -> usize {
    let Some(obj) = msg.as_object() else {
        return 0;
    };
    let mut content = obj.get("content");
    if let Some(c) = content.and_then(Value::as_object) {
        if c.get("_multimodal").and_then(Value::as_bool) == Some(true) {
            content = c.get("content");
        }
    }
    let mut total = 0usize;
    for parts in [content, obj.get("output")] {
        if let Some(arr) = parts.and_then(Value::as_array) {
            for (_, seconds, _) in audio_parts_seconds(arr) {
                total += (seconds as i64).max(0) as usize * AUDIO_CONTEXT_TOKENS_PER_SECOND;
            }
        }
    }
    total
}

/// Context cost of one audio part from its probed duration or header bitrate.
pub fn audio_part_context_tokens(part: &Value) -> usize {
    let seconds = audio_part_seconds_estimate(part);
    if seconds <= 0.0 {
        0
    } else {
        (seconds as i64).max(0) as usize * AUDIO_CONTEXT_TOKENS_PER_SECOND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_g_matches_python_shapes() {
        assert_eq!(fmt_g(2.0, 6), "2");
        assert_eq!(fmt_g(2.5, 6), "2.5");
        assert_eq!(fmt_g(0.5, 2), "0.5");
        assert_eq!(fmt_g(120.0, 6), "120");
    }
}
