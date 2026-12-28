//! External media, speech, vision, and X Search tools: `image_generate`,
//! `video_generate`, `video_analyze`, `vision_analyze`, `text_to_speech`,
//! `x_search`, `xai_video_edit`, and `xai_video_extend`.
//!
//! Each tool registers the oracle's bounded argument surface and validates
//! the call before touching any provider seam. This build has no TLS media
//! transport, and the oracle routes every one of these tools through an
//! external provider (FAL/Nous gateway, a video-gen plugin, an auxiliary
//! multimedia LLM, a TTS backend, or xAI's Responses API). Calls therefore
//! fail closed with `provider_unavailable`: no external request is attempted,
//! no media is generated, and no success is synthesized.

use super::date::{parse_day, today_utc};
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use crate::provider::auth::{OAuthTokenStore, TokenLayout};
use base64::Engine as _;
use serde_json::{json, Value};

const ASPECT_RATIOS: &[&str] = &["landscape", "square", "portrait"];
const DEFAULT_ASPECT_RATIO: &str = "landscape";
const VIDEO_ASPECT_RATIOS: &[&str] = &["16:9", "9:16", "1:1", "4:3", "3:4", "3:2", "2:3", "21:9"];
const VIDEO_RESOLUTIONS: &[&str] = &["480p", "540p", "720p", "768p", "1080p"];
const FIND_VOICE_SOURCES: &[&str] = &["library", "account"];
const FIND_VOICE_SORTS: &[&str] = &[
    "usage_character_count_1y",
    "trending",
    "cloned_by_count",
    "created_date",
];
const X_SEARCH_REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
const MAX_X_HANDLES: usize = 10;
const KREA_IMAGE_MODELS: &[&str] = &[
    "krea-3",
    "krea-2-medium",
    "krea-2-large",
    "krea-2-medium-turbo",
];
const VIDEO_SOURCE_MESSAGE: &str =
    "Invalid video source. Provide an HTTP/HTTPS URL or a valid local file path.";
const VIDEO_EXTENSIONS: &[&str] = &[".avi", ".mkv", ".mov", ".mp4", ".mpeg", ".mpg", ".webm"];

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments, message)
}

fn provider_unavailable(tool: &str, detail: impl Into<String>) -> ToolError {
    ToolError::new(
        ToolErrorCode::ProviderUnavailable,
        format!(
            "{tool} is unavailable in this runtime: {}. No external request was made and no \
             media was generated.",
            detail.into()
        ),
    )
}

fn arg_str<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

fn non_empty(arguments: &Value, name: &str, message: &str) -> Result<String, ToolError> {
    arg_str(arguments, name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid(message.to_owned()))
}

fn profile_config(context: &ToolContext) -> Option<serde_yaml::Value> {
    let home = context.profile_home()?;
    crate::config::load(&home, false).ok()
}

fn configured(context: &ToolContext, key: &str) -> Option<String> {
    let config = profile_config(context)?;
    crate::config::get(&config, key)
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Python `is_truthy_value(value, default=False)` for YAML scalars and containers.
fn yaml_truthy(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Null => false,
        serde_yaml::Value::Bool(flag) => *flag,
        serde_yaml::Value::Number(number) => number
            .as_i64()
            .map(|value| value != 0)
            .or_else(|| number.as_u64().map(|value| value != 0))
            .or_else(|| number.as_f64().map(|value| value != 0.0))
            .unwrap_or(false),
        serde_yaml::Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        serde_yaml::Value::Sequence(items) => !items.is_empty(),
        serde_yaml::Value::Mapping(map) => !map.is_empty(),
        _ => true,
    }
}

/// Whether a credential is present in the profile `.env` (after the process
/// environment, matching the oracle's env-then-dotenv resolution). Value is
/// trimmed and empty values count as unset; the value itself never leaves
/// this helper except as a presence boolean.
fn env_configured(context: &ToolContext, name: &str) -> bool {
    if std::env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    let Some(home) = context.profile_home() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(home.env_path()) else {
        return false;
    };
    let Ok(parsed) = crate::util::dotenv::DotEnv::parse(&text) else {
        return false;
    };
    let lookup = |key: &str| std::env::var(key).ok();
    parsed
        .resolve(&lookup, false)
        .ok()
        .and_then(|values| values.get(name).cloned())
        .is_some_and(|value| !value.trim().is_empty())
}

fn xai_oauth_configured(context: &ToolContext) -> bool {
    let Some(home) = context.profile_home() else {
        return false;
    };
    for provider in ["xai-oauth", "xai"] {
        for layout in [TokenLayout::Nested, TokenLayout::Flat] {
            let Ok(Some(tokens)) = OAuthTokenStore::new(&home, provider, layout).load() else {
                continue;
            };
            let access = !tokens.access_token().expose().trim().is_empty();
            let refresh = tokens
                .refresh_token()
                .is_some_and(|token| !token.expose().trim().is_empty());
            if access || refresh {
                return true;
            }
        }
    }
    false
}

fn xai_credential_source(context: &ToolContext) -> Option<&'static str> {
    let oauth_first = configured(context, "x_search.provider")
        .is_some_and(|provider| provider.eq_ignore_ascii_case("xai-oauth"));
    if oauth_first {
        if xai_oauth_configured(context) {
            return Some("stored xAI OAuth credentials");
        }
        if env_configured(context, "XAI_API_KEY") {
            return Some("XAI_API_KEY");
        }
        return None;
    }
    if env_configured(context, "XAI_API_KEY") {
        return Some("XAI_API_KEY");
    }
    if xai_oauth_configured(context) {
        return Some("stored xAI OAuth credentials");
    }
    None
}

/// Oracle `_get_provider`: legacy `tts.use_gateway` truthy selects the managed
/// OpenAI route regardless of `tts.provider`; `nous` maps to `openai`.
fn tts_provider(context: &ToolContext) -> String {
    let Some(config) = profile_config(context) else {
        return "edge".to_owned();
    };
    if crate::config::get(&config, "tts.use_gateway").is_some_and(yaml_truthy) {
        return "openai".to_owned();
    }
    let raw = crate::config::get(&config, "tts.provider").and_then(serde_yaml::Value::as_str);
    let provider = match raw {
        Some(value) if !value.is_empty() => value.to_lowercase().trim().to_owned(),
        _ => "edge".to_owned(),
    };
    if provider == "nous" {
        "openai".to_owned()
    } else {
        provider
    }
}

fn python_str(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::Null => "None".to_owned(),
        serde_yaml::Value::Bool(true) => "True".to_owned(),
        serde_yaml::Value::Bool(false) => "False".to_owned(),
        serde_yaml::Value::Number(number) => number.to_string(),
        serde_yaml::Value::String(text) => text.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    }
}

fn python_repr(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::Null => "None".to_owned(),
        serde_yaml::Value::Bool(true) => "True".to_owned(),
        serde_yaml::Value::Bool(false) => "False".to_owned(),
        serde_yaml::Value::Number(number) => number.to_string(),
        serde_yaml::Value::String(text) => {
            format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
        }
        other => python_str(other),
    }
}

// ── image_generate ──────────────────────────────────────────────────────────

/// Oracle `read_selection` for the `image_gen` section: `use_gateway` → `nous`,
/// else the trimmed/lowercased `provider`, else unset.
fn image_selection(context: &ToolContext) -> Option<String> {
    let config = profile_config(context)?;
    if crate::config::get(&config, "image_gen.use_gateway").is_some_and(yaml_truthy) {
        return Some("nous".to_owned());
    }
    crate::config::get(&config, "image_gen.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
}

/// Oracle `selection_error` wording for the `image_gen` section.
fn image_selection_error(selection: &str, failure: &str) -> String {
    format!(
        "image_gen is configured to use {selection} (set via hermex tools), but {failure}. \
         Run 'hermex tools' to change it."
    )
}

fn image_is_fal_model(model: &str) -> bool {
    crate::media::image_provider("fal")
        .and_then(|provider| provider.model(model))
        .is_some()
}

/// Oracle `_build_no_backend_setup_message` for the no-gateway build: FAL_KEY
/// unset and no provider selected. This runtime has no managed gateway, so the
/// gateway line of the oracle message is never satisfiable here.
fn image_no_backend_message() -> String {
    "Image generation is unavailable in this environment.\n\n\
     Missing requirements:\n  - FAL_KEY environment variable is not set\n\n\
     To enable image generation, do one of:\n  \
     1. Get a free API key at https://fal.ai and set FAL_KEY=<your-key> (then restart the session)\n  \
     3. Configure a different image_gen provider via `hermex tools` → Image Generation \
     (run `hermex plugins list` to see installed backends)"
        .to_owned()
}

fn handle_image_generate(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    non_empty(
        arguments,
        "prompt",
        "prompt is required for image generation",
    )?;
    let selection = image_selection(context);
    let fal_key = env_configured(context, "FAL_KEY");
    let detail = match selection.as_deref() {
        Some(selected) if selected != "fal" && selected != "nous" => {
            let name =
                configured(context, "image_gen.provider").unwrap_or_else(|| selected.to_owned());
            format!(
                "image_gen.provider='{name}' is set but no plugin registered that name. \
                 Run `hermex plugins list` to see available image gen backends."
            )
        }
        Some("nous") => image_selection_error(
            "nous",
            "Local Nous Portal support has been removed. Hermex Router is coming soon; connect to a remote Hermex instance for Nous Portal models.",
        ),
        Some("fal") if !fal_key => image_selection_error("fal", "FAL_KEY is not set"),
        _ if fal_key => "an image provider credential is configured (FAL_KEY), but this build \
         has no TLS media transport and no managed FAL gateway client"
            .to_owned(),
        _ => image_no_backend_message(),
    };
    Err(provider_unavailable("image_generate", detail))
}

// ── video_generate / xAI edit+extend ────────────────────────────────────────

fn handle_video_generate(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    // Reference media is validated before prompting or provider resolution so a blank or
    // malformed entry is refused rather than silently dropped into a text job.
    for key in [
        "reference_image_urls",
        "reference_video_urls",
        "reference_audio_urls",
    ] {
        crate::video_generation::checked_media_list(key, arguments.get(key)).map_err(invalid)?;
    }
    crate::video_generation::checked_media_str("end_image_url", arguments.get("end_image_url"))
        .map_err(invalid)?;
    let camera_motion =
        crate::video_generation::checked_media_str("camera_motion", arguments.get("camera_motion"))
            .map_err(invalid)?;
    let prompt = arguments
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let configured_provider = configured(context, "video_gen.provider");
    // No backend configured: prompt validation still runs first, matching the oracle.
    if prompt.is_empty() {
        return Err(invalid("prompt is required for video generation"));
    }
    let Some(provider) = configured_provider else {
        return Err(provider_unavailable(
            "video_generate",
            "No video generation backend is configured. Run `hermex tools` → Video \
             Generation to enable one (xAI, FAL, OpenRouter, or DeepInfra).",
        ));
    };
    if provider != "fal" && provider != "nous" {
        return Err(provider_unavailable(
            "video_generate",
            format!(
                "video_gen.provider='{provider}' is set but no plugin registered that name. \
                 Run `hermex plugins list` to see installed video gen backends, or \
                 `hermex tools` → Video Generation to pick one."
            ),
        ));
    }
    let model = configured(context, "video_gen.model").unwrap_or_else(|| "pixverse-v6".to_owned());
    let managed = provider == "nous";
    let rollout = crate::video_generation::RolloutState::default();
    let caps = crate::video_generation::capabilities(&model, managed, &rollout);
    if arguments.get("operation").is_some() {
        return Err(invalid(
            "`operation` is not a video_generate parameter: pass video_url to edit a clip or \
             audio_url to drive a talking avatar, when the configured model supports it",
        ));
    }
    crate::video_generation::check_media_request(&caps, arguments).map_err(|error| {
        invalid(error.replace(
            "the configured video model",
            &format!("the configured video model ({provider}/{model})"),
        ))
    })?;
    // Judge declared reference/end-frame/camera capabilities before any media is touched.
    let reasons = caps
        .get("unsupported_reasons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, cap) in [
        ("reference_image_urls", "max_reference_images"),
        ("reference_video_urls", "max_reference_videos"),
        ("reference_audio_urls", "max_reference_audios"),
    ] {
        let count = crate::video_generation::checked_media_list(key, arguments.get(key))
            .map_err(invalid)?
            .map(|items| items.len())
            .unwrap_or(0);
        let allowed = caps.get(cap).and_then(Value::as_u64).unwrap_or(0) as usize;
        if count > allowed {
            let message = if allowed > 0 {
                format!(
                    "{key} takes at most {allowed} items with the configured video model; got {count}. Pass fewer."
                )
            } else if let Some(reason) = reasons.get(key).and_then(Value::as_str) {
                format!("{key}: {reason}.")
            } else {
                format!(
                    "The configured video model does not take {key}. Leave it out, or pick a model that does in `hermex tools` → Video Generation."
                )
            };
            return Err(invalid(message));
        }
    }
    let end_image =
        crate::video_generation::checked_media_str("end_image_url", arguments.get("end_image_url"))
            .map_err(invalid)?;
    if end_image.is_some() && caps.get("supports_end_image") != Some(&Value::Bool(true)) {
        let message = match reasons.get("end_image_url").and_then(Value::as_str) {
            Some(reason) => format!("end_image_url: {reason}."),
            None => "The configured video model does not take an end frame (end_image_url). Leave it out.".to_owned(),
        };
        return Err(invalid(message));
    }
    if let Some(motion) = camera_motion {
        let motions: Vec<String> = caps
            .get("camera_motions")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !motions.iter().any(|allowed| allowed == &motion) {
            let message = if motions.is_empty() {
                "The configured video model has no camera controls (camera_motion).".to_owned()
            } else {
                format!(
                    "camera_motion '{motion}' is not one of the configured model's: {}.",
                    motions.join(", ")
                )
            };
            return Err(invalid(message));
        }
    }
    Err(provider_unavailable(
        "video_generate",
        format!(
            "video_gen.provider='{provider}' is configured, but this build has no TLS media transport and no managed FAL gateway client"
        ),
    ))
}

fn clean_string(arguments: &Value, name: &str) -> Option<String> {
    arg_str(arguments, name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn run_xai_video_tool(
    context: &ToolContext,
    arguments: &Value,
    op: &str,
) -> Result<Value, ToolError> {
    context.check()?;
    clean_string(arguments, "prompt")
        .ok_or_else(|| invalid(format!("prompt is required for xAI video {op}")))?;
    let video_url = clean_string(arguments, "video_url").ok_or_else(|| {
        invalid(
            "video_url must be a public HTTPS MP4 URL (the `video`/`public_url` \
             from a prior Imagine result)",
        )
    })?;
    let video_url_lower = video_url.to_ascii_lowercase();
    if !(video_url_lower.starts_with("http://") || video_url_lower.starts_with("https://")) {
        return Err(invalid(
            "video_url must be a public HTTPS MP4 URL (the `video`/`public_url` \
             from a prior Imagine result)",
        ));
    }
    if op == "extend"
        && arguments
            .get("duration")
            .and_then(Value::as_i64)
            .is_some_and(|duration| duration < 1)
    {
        return Err(invalid("duration must be a positive number of seconds"));
    }
    if configured(context, "video_gen.provider").as_deref() != Some("xai") {
        return Err(provider_unavailable(
            &format!("xai_video_{op}"),
            "xAI video edit/extend tools require `video_gen.provider` to be configured as \
             `xai` via `hermex tools` -> Video Generation",
        ));
    }
    if xai_credential_source(context).is_none() {
        return Err(provider_unavailable(
            &format!("xai_video_{op}"),
            "No xAI credentials found. Sign in via `hermex auth add xai-oauth` (SuperGrok / \
             Premium+) or set XAI_API_KEY from https://console.x.ai/.",
        ));
    }
    Err(provider_unavailable(
        &format!("xai_video_{op}"),
        "the xAI video provider is configured, but this build has no TLS media transport for \
         the xAI Imagine API",
    ))
}

fn handle_xai_video_edit(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    run_xai_video_tool(context, arguments, "edit")
}

fn handle_xai_video_extend(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    run_xai_video_tool(context, arguments, "extend")
}

// ── vision_analyze / video_analyze ──────────────────────────────────────────
/// The `scheme://` prefix of a source string, when it is a valid scheme.
fn explicit_scheme(source: &str) -> Option<&str> {
    let (scheme, _) = source.split_once("://")?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
        return None;
    }
    Some(scheme)
}

/// Oracle `vision_tools_image_prep._detect_image_mime_type_from_bytes` magic
/// sniff plus the resolver's `<svg` fallback. No extension trust.
fn image_bytes_recognized(data: &[u8]) -> bool {
    let header = &data[..data.len().min(64)];
    if header.starts_with(b"\x89PNG\r\n\x1a\n")
        || header.starts_with(b"\xff\xd8\xff")
        || header.starts_with(b"GIF87a")
        || header.starts_with(b"GIF89a")
        || header.starts_with(b"BM")
    {
        return true;
    }
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return true;
    }
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        let major = &header[8..12];
        let box_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let limit = if box_size < 16 {
            16
        } else {
            box_size.min(header.len())
        };
        let mut brands: Vec<&[u8]> = vec![major];
        let mut index = 16;
        while index + 4 <= limit {
            brands.push(&header[index..index + 4]);
            index += 4;
        }
        if brands
            .iter()
            .any(|brand| matches!(*brand, b"avif" | b"avis" | b"av01"))
        {
            return true;
        }
        if brands.iter().any(|brand| {
            matches!(
                *brand,
                b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
            )
        }) {
            return true;
        }
    }
    let svg_window = &data[..data.len().min(4096)];
    svg_window
        .windows(4)
        .any(|window| window.eq_ignore_ascii_case(b"<svg"))
}

/// Oracle `image_source` local-backend validation: http(s) URLs pass through,
/// `data:` URLs must be base64 within the size cap, explicit non-`file://`
/// schemes are unsupported, and local paths must name an existing recognized
/// image.
fn check_image_source(context: &ToolContext, source: &str) -> Result<(), ToolError> {
    let trimmed = source.trim();
    if trimmed.starts_with("data:") {
        let (header, payload) = trimmed.split_once(',').unwrap_or((trimmed, ""));
        if !header.contains(";base64") {
            return Err(invalid("data: URL must be base64-encoded"));
        }
        if payload.len().saturating_mul(3) / 4 > 50 * 1024 * 1024 {
            return Err(invalid("data: URL exceeds size limit"));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|error| invalid(format!("invalid base64 in data: URL: {error}")))?;
        if !image_bytes_recognized(&data) {
            return Err(invalid("source is not a recognized image"));
        }
        return Ok(());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(());
    }
    let candidate = match explicit_scheme(trimmed) {
        Some(scheme) if scheme.eq_ignore_ascii_case("file") => &trimmed[scheme.len() + 3..],
        Some(_) => {
            return Err(invalid(
                "Unrecognized image source scheme. Use an http(s) URL, a local file path, a \
                 file:// URI, or a data: URL.",
            ));
        }
        None => trimmed,
    };
    let path = crate::web_fs::expand_home_path(candidate);
    if !path.is_file() {
        return Err(invalid(format!(
            "media file not found: '{}'",
            path.display()
        )));
    }
    let resolved_path = crate::web_fs::resolve_lexical(&path);
    let resolved_string = resolved_path.to_string_lossy().into_owned();
    if let Some(blocked) = tts_read_block_error(context, &resolved_string, &resolved_string) {
        return Err(invalid(blocked));
    }
    let metadata = std::fs::metadata(&resolved_path)
        .map_err(|error| invalid(format!("could not read image source: {error}")))?;
    if metadata.len() > 250 * 1024 * 1024 {
        return Err(invalid("media exceeds size limit"));
    }
    let mut header = vec![0_u8; metadata.len().min(4096) as usize];
    use std::io::Read as _;
    let mut file = std::fs::File::open(&resolved_path)
        .map_err(|error| invalid(format!("could not read image source: {error}")))?;
    let mut read = 0;
    while read < header.len() {
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(invalid(format!("could not read image source: {error}"))),
        }
    }
    header.truncate(read);
    if !image_bytes_recognized(&header) {
        return Err(invalid("source is not a recognized image"));
    }
    Ok(())
}

/// Oracle `video_analyze` source validation: http(s) URLs pass through, and
/// local files pass only with a supported video extension and within the
/// 50 MB base64 payload cap.
fn check_video_source(context: &ToolContext, source: &str) -> Result<(), ToolError> {
    let trimmed = source.trim();
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("http://") || lowered.starts_with("https://") {
        return Ok(());
    }
    if lowered.starts_with("data:") {
        return Err(invalid(VIDEO_SOURCE_MESSAGE));
    }
    let candidate = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let path = crate::web_fs::expand_home_path(candidate);
    if !path.is_file() {
        return Err(invalid(VIDEO_SOURCE_MESSAGE));
    }
    let display_string = path.to_string_lossy().into_owned();
    if let Some(blocked) = tts_read_block_error(context, &display_string, &display_string) {
        return Err(invalid(blocked));
    }
    let suffix = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let lowered_suffix = suffix.to_ascii_lowercase();
    let mime = match lowered_suffix.as_str() {
        ".mp4" | ".avi" | ".mkv" => "video/mp4",
        ".webm" => "video/webm",
        ".mov" => "video/mov",
        ".mpeg" | ".mpg" => "video/mpeg",
        _ => {
            return Err(invalid(format!(
                "Unsupported video format: '{suffix}'. Supported: {}",
                VIDEO_EXTENSIONS.join(", ")
            )));
        }
    };
    let file_len = std::fs::metadata(&path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let encoded_len = file_len.saturating_add(2) / 3 * 4;
    let data_url_len = "data:".len() + mime.len() + ";base64,".len() + encoded_len as usize;
    if data_url_len > 50 * 1024 * 1024 {
        let megabytes = data_url_len as f64 / (1024.0 * 1024.0);
        return Err(invalid(format!(
            "Video too large for API: base64 payload is {megabytes:.1} MB (limit 50 MB). \
             Compress or trim the video and retry."
        )));
    }
    Ok(())
}

fn check_region(arguments: &Value) -> Result<(), ToolError> {
    let Some(value) = arguments.get("region") else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(
            "Invalid region: expected [x1, y1, x2, y2] as four numbers",
        ));
    };
    if items.len() != 4 {
        return Err(invalid(
            "Invalid region: expected [x1, y1, x2, y2] as four numbers",
        ));
    }
    let coordinates = items.iter().map(Value::as_f64).collect::<Option<Vec<_>>>();
    let Some([x1, y1, x2, y2]) = coordinates
        .as_deref()
        .and_then(|values| <[f64; 4]>::try_from(values).ok())
    else {
        return Err(invalid(
            "Invalid region: expected [x1, y1, x2, y2] as four numbers",
        ));
    };
    if x2 <= x1 || y2 <= y1 {
        let parts = items
            .iter()
            .map(|value| {
                value
                    .as_f64()
                    .map(|number| number.to_string())
                    .unwrap_or_else(|| "?".to_owned())
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(invalid(format!(
            "Invalid region [{parts}]: crops to zero pixels"
        )));
    }
    Ok(())
}

fn handle_vision_analyze(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let image_url = non_empty(arguments, "image_url", "image_url is required")?;
    check_image_source(context, &image_url)?;
    check_region(arguments)?;
    Err(provider_unavailable(
        "vision_analyze",
        "vision analysis needs an auxiliary multimodal LLM provider (or a native vision main \
         model) and this build has no vision provider client or TLS transport",
    ))
}

fn handle_video_analyze(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let video_url = non_empty(arguments, "video_url", "video_url is required")?;
    check_video_source(context, &video_url)?;
    Err(provider_unavailable(
        "video_analyze",
        "video analysis needs an auxiliary multimodal LLM provider (e.g. Gemini) and this \
         build has no vision provider client or TLS transport",
    ))
}

// ── text_to_speech ──────────────────────────────────────────────────────────

fn voice_arg(object: &serde_json::Map<String, Value>, name: &str) -> String {
    match object.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn check_find_voices(find: &Value) -> Result<(), ToolError> {
    let Some(object) = find.as_object() else {
        return Err(invalid(
            "find_voices must be an object, e.g. {\"query\": \"orc\"}",
        ));
    };
    let source = voice_arg(object, "source").to_lowercase();
    let source = if source.is_empty() {
        FIND_VOICE_SOURCES[0].to_owned()
    } else {
        source
    };
    if !FIND_VOICE_SOURCES.contains(&source.as_str()) {
        return Err(invalid(format!(
            "find_voices.source must be one of {}",
            FIND_VOICE_SOURCES.join(", ")
        )));
    }
    if source == "library" {
        let page = voice_arg(object, "page");
        if !page.is_empty() && !page.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid(format!(
                "Invalid library page '{page}': pass next_page from the previous result."
            )));
        }
        let sort = voice_arg(object, "sort").to_lowercase();
        if !sort.is_empty() && !FIND_VOICE_SORTS.contains(&sort.as_str()) {
            return Err(invalid(format!(
                "find_voices.sort must be one of {}",
                FIND_VOICE_SORTS.join(", ")
            )));
        }
    }
    Ok(())
}

// ── TTS output_path safety (oracle `_resolve_output_base` + file_safety) ────

const TTS_HOME_CREDENTIAL_FILES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];
const TTS_HOME_CREDENTIAL_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".config/gh",
    ".config/gcloud",
];
const TTS_HERMES_CREDENTIAL_FILES: &[&str] = &[
    ".env",
    ".op.env",
    ".anthropic_oauth.json",
    "auth/google_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "proxy_token",
];
const TTS_HERMES_PROTECTED_SUBPATHS: &[&str] = &[
    "state.db",
    "sessions",
    "browser-profile",
    "webapp",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
];
const TTS_DID_SUFFIX: &str =
    " (Defense-in-depth — not a security boundary; the terminal tool can still bypass.)";
const TTS_HERMES_READ_ONLY_CREDENTIAL_FILES: &[&str] = &[
    "auth.json",
    "auth.json.corrupt",
    "auth.lock",
    "webhook_subscriptions.json",
];
const TTS_BLOCKED_PROJECT_ENV_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
];
const TTS_BLOCKED_DEVICE_PATHS: &[&str] = &[
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/full",
    "/dev/stdin",
    "/dev/tty",
    "/dev/console",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/fd/0",
    "/dev/fd/1",
    "/dev/fd/2",
];
const TTS_BLOCKED_PROC_SUFFIXES: &[&str] = &[
    "/fd/0",
    "/fd/1",
    "/fd/2",
    "/environ",
    "/cmdline",
    "/maps",
    "/smaps",
    "/smaps_rollup",
    "/numa_maps",
    "/mem",
    "/auxv",
    "/pagemap",
];
const TTS_READ_DENIED_DIRS: &[(&str, &str, &str)] = &[
    (
        "mcp-tokens",
        "is the Hermex MCP token directory and cannot be read directly.",
        "is a Hermex MCP token file and cannot be read directly.",
    ),
    (
        "browser-profile",
        "is the Hermex real-profile browser snapshot directory (copied cookies/logins) and cannot be read directly.",
        "is inside the Hermex real-profile browser snapshot (copied cookies/logins) and cannot be read directly.",
    ),
    (
        "vault",
        "is the Hermex credential vault directory and cannot be read directly (secrets are filled server-side by browser_vault).",
        "is inside the Hermex credential vault (encrypted secrets + local key) and cannot be read directly (browser_vault resolves them server-side).",
    ),
    (
        "webapp",
        "is the Hermex Webapp sign-in directory and cannot be read directly.",
        "is a Hermex Webapp sign-in file (the browser credential or its sign-in records) and cannot be read directly.",
    ),
    (
        "pairing",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "platforms/pairing",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "whatsapp/session",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "platforms/whatsapp/session",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "matrix/store",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "platforms/matrix/store",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
    (
        "backend_migration",
        "is a Hermex credential store directory and cannot be read directly.",
        "is inside a Hermex credential store and cannot be read directly.",
    ),
];

fn is_nt_namespace_path(path: &str) -> bool {
    let backslashed = path.replace('/', "\\");
    if backslashed.starts_with("\\??\\") || backslashed.starts_with("\\\\.\\") {
        return true;
    }
    backslashed.starts_with("\\\\?\\")
        && matches!(
            backslashed[4..]
                .split_once('\\')
                .map(|(head, _)| head.to_ascii_uppercase())
                .as_deref(),
            Some("UNC") | Some("GLOBALROOT")
        )
}

fn posix_normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(last) if *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if absolute {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn tts_is_blocked_device_path(path: &str) -> bool {
    let normalized = posix_normpath(path);
    TTS_BLOCKED_DEVICE_PATHS.contains(&normalized.as_str())
        || (normalized.starts_with("/proc/")
            && TTS_BLOCKED_PROC_SUFFIXES
                .iter()
                .any(|suffix| normalized.ends_with(suffix)))
}

/// Oracle `agent.file_safety.get_read_block_error`: refusal text for local image
/// and video sources that name a credential store, secret env file, or
/// device/proc leak path. `raw_path` is the caller's expanded spelling (what
/// the oracle passes into the guard); `display_path` is what the error echoes.
fn tts_read_block_error(
    context: &ToolContext,
    raw_path: &str,
    display_path: &str,
) -> Option<String> {
    if is_nt_namespace_path(raw_path) {
        return Some(format!(
            "Read denied: '{display_path}' uses a Windows NT/device namespace prefix \
             (\\??\\, \\\\.\\, \\\\?\\UNC\\, or GLOBALROOT). These paths bypass normal path \
             normalization and can trigger outbound SMB authentication (NTLM credential \
             leak) merely by being resolved. Use a normal absolute path instead."
        ));
    }
    let expanded = crate::web_fs::expand_home_path(raw_path);
    let expanded_string = expanded.to_string_lossy().into_owned();
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("/"))
            .join(&expanded)
    };
    let resolved = crate::web_fs::resolve_lexical(&absolute);
    let resolved_string = resolved.to_string_lossy().into_owned();
    let reason = if tts_is_blocked_device_path(&expanded_string)
        || tts_is_blocked_device_path(&resolved_string)
    {
        Some(format!(
            "is a device or process file: reading it can hang or leak process state \
             (environment, command line, memory layout).{TTS_DID_SUFFIX}"
        ))
    } else {
        let (hermes_homes, _) = tts_guard_homes(context);
        let skills_hub = hermes_homes
            .iter()
            .any(|home| resolved.starts_with(home.join("skills").join(".hub")));
        if skills_hub {
            Some(
                "is an internal Hermex cache file and cannot be read directly to prevent \
                 prompt injection. Use the skills_list or skill_view tools instead."
                    .to_owned(),
            )
        } else {
            let credential = hermes_homes.iter().any(|home| {
                TTS_HERMES_CREDENTIAL_FILES
                    .iter()
                    .chain(TTS_HERMES_READ_ONLY_CREDENTIAL_FILES.iter())
                    .any(|name| resolved == home.join(name))
            });
            if credential {
                Some(format!(
                    "is a Hermex credential store and cannot be read directly. Provider tools \
                     consume these credentials through internal channels.{TTS_DID_SUFFIX}"
                ))
            } else {
                let mut denied_dir = None;
                'dirs: for home in &hermes_homes {
                    for (subdir, dir_msg, file_msg) in TTS_READ_DENIED_DIRS {
                        let blocked = home.join(subdir);
                        if resolved == blocked || resolved.starts_with(&blocked) {
                            denied_dir = Some(if resolved == blocked {
                                *dir_msg
                            } else {
                                *file_msg
                            });
                            break 'dirs;
                        }
                    }
                }
                if let Some(message) = denied_dir {
                    Some(format!("{message}{TTS_DID_SUFFIX}"))
                } else {
                    let basename = resolved
                        .file_name()
                        .map(|name| {
                            name.to_string_lossy()
                                .to_lowercase()
                                .replace('\u{017f}', "s")
                                .replace('\u{00df}', "ss")
                        })
                        .unwrap_or_default();
                    if TTS_BLOCKED_PROJECT_ENV_BASENAMES.contains(&basename.as_str()) {
                        Some(format!(
                            "is a secret-bearing environment file and cannot be read to prevent \
                             credential leakage. If you need to check the file structure, read \
                             .env.example instead.{TTS_DID_SUFFIX}"
                        ))
                    } else {
                        None
                    }
                }
            }
        }
    };
    reason.map(|reason| format!("Access denied: {display_path} {reason}"))
}

/// True when the value embeds a `MEDIA:<path>` directive (oracle
/// `_MEDIA_DIRECTIVE_RE`): `media:` + optional quotes followed by a quote, a
/// drive prefix, or an absolute/`~/` path. Bare `media:notes.mp3` is legal.
fn tts_output_has_media_directive(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let lowered: Vec<char> = chars.iter().map(|ch| ch.to_ascii_lowercase()).collect();
    let mut index = 0;
    while index + 6 <= lowered.len() {
        if lowered[index..index + 6] == ['m', 'e', 'd', 'i', 'a', ':'] {
            let mut pos = index + 6;
            while pos < chars.len() && chars[pos].is_whitespace() {
                pos += 1;
            }
            while pos < chars.len() && matches!(chars[pos], '`' | '\'' | '"' | '*' | '_') {
                pos += 1;
            }
            if let Some(&next) = chars.get(pos) {
                if matches!(next, '`' | '\'' | '"' | '/') {
                    return true;
                }
                if next.is_ascii_alphabetic()
                    && matches!(chars.get(pos + 1), Some('/') | Some('\\'))
                {
                    return true;
                }
                if next == '~' && chars.get(pos + 1) == Some(&'/') {
                    return true;
                }
            }
        }
        index += 1;
    }
    false
}

/// `(hermes_homes, guard_homes)`: the profile home (plus the Hermex root above
/// a named profile) and, for the OS-home credential guards, `$HOME`.
fn tts_guard_homes(context: &ToolContext) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    fn push_unique(list: &mut Vec<std::path::PathBuf>, path: std::path::PathBuf) {
        if !path.as_os_str().is_empty() && !list.contains(&path) {
            list.push(path);
        }
    }
    let mut hermes_homes = Vec::new();
    if let Some(home) = context.profile_home() {
        push_unique(
            &mut hermes_homes,
            crate::web_fs::resolve_lexical(&home.home),
        );
        let components: Vec<_> = home.home.components().collect();
        if let Some(pos) = components
            .iter()
            .rposition(|component| component.as_os_str() == "profiles")
        {
            if pos + 2 == components.len() {
                let mut root = std::path::PathBuf::new();
                for component in &components[..pos] {
                    root.push(component.as_os_str());
                }
                if root.as_os_str().is_empty() {
                    root.push(std::path::MAIN_SEPARATOR.to_string());
                }
                let root = crate::web_fs::resolve_lexical(&root);
                push_unique(&mut hermes_homes, root.clone());
                if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            push_unique(&mut hermes_homes, crate::web_fs::resolve_lexical(&path));
                        }
                    }
                }
            }
        }
    }
    let mut guard_homes = hermes_homes.clone();
    for name in ["HOME", "HERMES_REAL_HOME"] {
        if let Ok(home) = std::env::var(name) {
            let home = home.trim();
            if !home.is_empty() {
                let raw = std::path::PathBuf::from(home);
                let expanded = if crate::web_fs::expand_home_path(home).is_absolute() {
                    crate::web_fs::expand_home_path(home)
                } else {
                    raw
                };
                push_unique(&mut guard_homes, crate::web_fs::resolve_lexical(&expanded));
            }
        }
    }
    (hermes_homes, guard_homes)
}

fn tts_is_protected_path(
    resolved: &std::path::Path,
    hermes_homes: &[std::path::PathBuf],
    guard_homes: &[std::path::PathBuf],
) -> bool {
    for exact in ["/etc/sudoers", "/etc/passwd", "/etc/shadow"] {
        if resolved == std::path::Path::new(exact) {
            return true;
        }
    }
    for prefix in ["/etc/sudoers.d", "/etc/systemd"] {
        if resolved.starts_with(prefix) {
            return true;
        }
    }
    for home in guard_homes {
        for name in TTS_HOME_CREDENTIAL_FILES {
            if resolved == &home.join(name) {
                return true;
            }
        }
        for name in [".ssh/authorized_keys", ".ssh/id_rsa", ".ssh/id_ed25519"] {
            if resolved == &home.join(name) {
                return true;
            }
        }
        for dir in TTS_HOME_CREDENTIAL_DIRS {
            let base = home.join(dir);
            if resolved.starts_with(&base) {
                // `~/.ssh/config` carries no key bytes: the oracle approval-gates
                // it instead of hard-denying it.
                if resolved == &home.join(".ssh/config") {
                    continue;
                }
                return true;
            }
        }
    }
    for home in hermes_homes {
        for name in TTS_HERMES_CREDENTIAL_FILES {
            if resolved == &home.join(name) {
                return true;
            }
        }
        for subpath in TTS_HERMES_PROTECTED_SUBPATHS {
            if resolved.starts_with(home.join(subpath)) {
                return true;
            }
        }
    }
    false
}

fn tts_needs_approval(resolved: &std::path::Path, guard_homes: &[std::path::PathBuf]) -> bool {
    const SHELL_RC_NAMES: &[&str] = &[
        ".bashrc",
        ".zshrc",
        ".profile",
        ".bash_profile",
        ".zprofile",
    ];
    for home in guard_homes {
        if resolved == home.join(".ssh/config") {
            return true;
        }
        for name in SHELL_RC_NAMES {
            if resolved == home.join(name) {
                return true;
            }
        }
    }
    false
}

fn tts_safe_roots() -> Vec<std::path::PathBuf> {
    let Some(raw) = std::env::var_os("HERMES_WRITE_SAFE_ROOT") else {
        return Vec::new();
    };
    let raw = raw.to_string_lossy();
    let mut roots: Vec<std::path::PathBuf> = raw
        .split(':')
        .filter(|value| !value.is_empty())
        .map(|value| {
            let expanded = crate::web_fs::expand_home_path(value);
            let absolute = if expanded.is_absolute() {
                expanded
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from("/"))
                    .join(expanded)
            };
            crate::web_fs::resolve_lexical(&absolute)
        })
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Oracle `_classify_write_denied` minimal port for TTS output paths, in
/// oracle order: control chars → MEDIA directive → `..` traversal → NT
/// namespace → device filesystems → protected credentials → safe roots →
/// approval-gated shell startup files.
fn check_tts_output_path(context: &ToolContext, output_path: &str) -> Result<(), ToolError> {
    if output_path.chars().any(|ch| {
        matches!(
            ch,
            '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    }) {
        return Err(invalid(
            "output_path contains control characters or line separators; use a plain \
             filesystem path",
        ));
    }
    if tts_output_has_media_directive(output_path) {
        return Err(invalid(
            "output_path must not contain a media directive (MEDIA:<path>)",
        ));
    }
    if crate::util::path_safety::has_traversal_component(output_path) {
        return Err(invalid(format!(
            "output_path contains '..' traversal component: {output_path}. Use an absolute \
             path or one relative to the current directory without '..'."
        )));
    }
    let expanded = crate::web_fs::expand_home_path(output_path);
    let display = expanded.display();
    if is_nt_namespace_path(&expanded.to_string_lossy()) {
        return Err(invalid(format!(
            "TTS write denied: '{display}' uses a Windows NT/device namespace prefix \
             (\\??\\, \\\\.\\, \\\\?\\UNC\\, or GLOBALROOT). These paths bypass normal path \
             normalization and can trigger outbound SMB authentication (NTLM credential \
             leak) merely by being resolved. Use a normal absolute path instead."
        )));
    }
    let absolute = if expanded.is_absolute() {
        expanded.clone()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("/"))
            .join(&expanded)
    };
    let resolved = crate::web_fs::resolve_lexical(&absolute);
    let is_device = (resolved.starts_with("/dev") && !resolved.starts_with("/dev/shm"))
        || resolved.starts_with("/proc")
        || resolved.starts_with("/sys");
    if is_device {
        return Err(invalid(format!(
            "TTS write denied: '{display}' is a device or kernel pseudo-filesystem path."
        )));
    }
    let (hermes_homes, guard_homes) = tts_guard_homes(context);
    if tts_is_protected_path(&resolved, &hermes_homes, &guard_homes) {
        return Err(invalid(format!(
            "TTS write denied: '{display}' is a protected system/credential file."
        )));
    }
    let roots = tts_safe_roots();
    if !roots.is_empty() && !roots.iter().any(|root| resolved.starts_with(root)) {
        let joined = roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(":");
        return Err(invalid(format!(
            "TTS write denied: '{display}' is outside HERMES_WRITE_SAFE_ROOT ({joined}). \
             Unset the variable or add this path's directory prefix."
        )));
    }
    if tts_needs_approval(&resolved, &guard_homes) {
        return Err(invalid(format!(
            "TTS write denied: '{display}' requires explicit approval. Choose a normal \
             audio output location."
        )));
    }
    Ok(())
}

fn handle_text_to_speech(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    if let Some(find) = arguments.get("find_voices") {
        if !find.is_object() {
            return Err(invalid(
                "find_voices must be an object, e.g. {\"query\": \"orc\"}",
            ));
        }
        let provider = tts_provider(context);
        if provider != "elevenlabs" {
            return Err(provider_unavailable(
                "text_to_speech",
                "find_voices needs tts.provider: elevenlabs",
            ));
        }
        if !env_configured(context, "ELEVENLABS_API_KEY") {
            return Err(provider_unavailable(
                "text_to_speech",
                "ELEVENLABS_API_KEY not set. Get one at https://elevenlabs.io/",
            ));
        }
        check_find_voices(find)?;
        return Err(provider_unavailable(
            "text_to_speech",
            "ElevenLabs voice search is configured, but this build has no ElevenLabs API \
             transport for find_voices",
        ));
    }
    non_empty(arguments, "text", "Text is required")?;
    let provider = tts_provider(context);
    if let Some(voice_id) = arg_str(arguments, "voice_id") {
        let voice_id = voice_id.trim();
        if !voice_id.is_empty() && provider == "elevenlabs" {
            let valid = (8..=64).contains(&voice_id.chars().count())
                && voice_id.bytes().all(|byte| byte.is_ascii_alphanumeric());
            if !valid {
                return Err(invalid(format!(
                    "Invalid ElevenLabs voice_id '{voice_id}': use a voice_id returned by \
                     find_voices."
                )));
            }
        }
    }
    if let Some(output_path) = arg_str(arguments, "output_path") {
        if !output_path.is_empty() {
            check_tts_output_path(context, output_path)?;
        }
    }
    Err(provider_unavailable(
        "text_to_speech",
        format!(
            "tts.provider='{provider}' is configured, but this build has no TTS provider \
             transport or TLS client"
        ),
    ))
}

// ── x_search ────────────────────────────────────────────────────────────────

fn normalize_handles(arguments: &Value, field: &str) -> Result<Vec<String>, ToolError> {
    let Some(value) = arguments.get(field) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(format!(
            "{field} supports at most {MAX_X_HANDLES} handles"
        )));
    };
    let cleaned = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .map(|handle| handle.trim_start_matches('@'))
        .filter(|handle| !handle.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if cleaned.len() > MAX_X_HANDLES {
        return Err(invalid(format!(
            "{field} supports at most {MAX_X_HANDLES} handles"
        )));
    }
    Ok(cleaned)
}

fn check_x_search_date(value: &str, field: &str) -> Result<Option<(i32, u32, u32)>, ToolError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_day(trimmed)
        .map(Some)
        .ok_or_else(|| invalid(format!("{field} must be YYYY-MM-DD (got '{trimmed}')")))
}

fn handle_x_search(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    non_empty(arguments, "query", "query is required for x_search")?;
    let allowed = normalize_handles(arguments, "allowed_x_handles")?;
    let excluded = normalize_handles(arguments, "excluded_x_handles")?;
    if !allowed.is_empty() && !excluded.is_empty() {
        return Err(invalid(
            "allowed_x_handles and excluded_x_handles cannot be used together",
        ));
    }
    let from_date = arg_str(arguments, "from_date").unwrap_or_default();
    let to_date = arg_str(arguments, "to_date").unwrap_or_default();
    let parsed_from = check_x_search_date(from_date, "from_date")?;
    let parsed_to = check_x_search_date(to_date, "to_date")?;
    if let (Some(from), Some(to)) = (parsed_from, parsed_to) {
        if from > to {
            return Err(invalid(format!(
                "from_date ({}) must be on or before to_date ({})",
                format_day(from),
                format_day(to)
            )));
        }
    }
    if let Some(from) = parsed_from {
        let today = today_utc();
        if from > today {
            return Err(invalid(format!(
                "from_date ({}) is in the future; X Search only indexes past posts (today UTC is {})",
                format_day(from),
                format_day(today)
            )));
        }
    }
    if let Some(config) = profile_config(context) {
        if let Some(raw) = crate::config::get(&config, "x_search.reasoning_effort") {
            if !matches!(raw, serde_yaml::Value::Null) {
                let effort = python_str(raw).trim().to_ascii_lowercase();
                if !effort.is_empty() && !X_SEARCH_REASONING_EFFORTS.contains(&effort.as_str()) {
                    return Err(invalid(format!(
                        "x_search.reasoning_effort must be one of: {} (got {})",
                        X_SEARCH_REASONING_EFFORTS.join(", "),
                        python_repr(raw)
                    )));
                }
            }
        }
    }
    if let Some(source) = xai_credential_source(context) {
        return Err(provider_unavailable(
            "x_search",
            format!(
                "xAI credentials are configured ({source}), but this build has no TLS transport \
                 for the xAI Responses API"
            ),
        ));
    }
    Err(provider_unavailable(
        "x_search",
        "No xAI credentials available. Run `hermex auth add xai-oauth` to sign in with your \
         SuperGrok subscription, or set XAI_API_KEY",
    ))
}

fn format_day((year, month, day): (i32, u32, u32)) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

// ── registration ────────────────────────────────────────────────────────────

pub(super) fn register_media_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes: &[Scope] = &[Scope::Local, Scope::Hosted];

    registry.register(
        "image_generate",
        "Generate or edit images with the configured model. Pass image_url to edit / transform an existing image, or reference_image_urls for additional reference images. Returns the result in the `image` field — a URL or an absolute file path.",
        ToolSchema::new()
            .property_documented(
                "prompt",
                PropertySchema::plain_string(),
                "The text prompt describing the desired image (text-to-image) or the edit to apply (image-to-image). Be detailed and descriptive.",
            )
            .property_default(
                "aspect_ratio",
                PropertySchema::string_enum(ASPECT_RATIOS),
                "The aspect ratio of the generated image. 'landscape' is 16:9 wide, 'portrait' is 16:9 tall, 'square' is 1:1.",
                json!(DEFAULT_ASPECT_RATIO),
            )
            .property_documented(
                "image_url",
                PropertySchema::plain_string(),
                "Source image to edit/transform (image-to-image). A public URL or an absolute local file path from the conversation. Omit for text-to-image.",
            )
            .property_documented(
                "reference_image_urls",
                PropertySchema::string_array(9, 4096),
                "Additional reference images (style, character, or composition) guiding an edit. URLs or absolute local paths.",
            )
            .property_documented(
                "upscale",
                PropertySchema::boolean(),
                "Post-generation high-resolution pass (~2x, extra cost/latency), off by default. Use only when resolution matters more than fidelity.",
            )
            .require("prompt"),
        scopes,
        handle_image_generate,
    )?;

    registry.register(
        "video_generate",
        "Generate video from text, a still image or reference images (configured model). Pass `image_url` to animate an image or `reference_image_urls` for reference-to-video. Source-video edits and audio-driven avatars are available only when listed below for the configured model. The backend and model family are user-configured via `hermex tools` → Video Generation; the agent does not pick them. Long-running generations may take 30 seconds to several minutes — the call blocks until the video is ready. Returns the result in the `video` field — either an HTTP URL or an absolute file path; reference it in your response using the current platform's file-delivery convention.",
        ToolSchema::new()
            .property_documented(
                "prompt",
                PropertySchema::plain_string(),
                "Text instruction describing the desired video, motion, subject, style, camera movement, etc.",
            )
            .property_documented(
                "duration",
                PropertySchema::integer_unbounded(),
                "Desired video duration in seconds. Providers clamp to their supported range. Omit for the provider default.",
            )
            .property_default(
                "aspect_ratio",
                PropertySchema::string_enum(VIDEO_ASPECT_RATIOS),
                "Output aspect ratio.",
                json!("16:9"),
            )
            .property_default(
                "resolution",
                PropertySchema::string_enum(VIDEO_RESOLUTIONS),
                "Output resolution.",
                json!("720p"),
            )
            .property_documented(
                "image_url",
                PropertySchema::plain_string(),
                "Still image to animate (image-to-video): a public HTTPS URL or a local file path. Omit for text-to-video.",
            )
            .property_documented(
                "reference_image_urls",
                PropertySchema::string_array(16, 4096),
                "Reference images, as public HTTPS URLs or local file paths (style or character refs).",
            )
            .property_documented(
                "negative_prompt",
                PropertySchema::plain_string(),
                "Content to avoid in the output.",
            )
            .property_documented(
                "audio",
                PropertySchema::boolean(),
                "Enable native audio generation (affects pricing tier).",
            )
            .property_documented(
                "seed",
                PropertySchema::integer(0, 4_294_967_295),
                "Seed for reproducible outputs.",
            )
            .property_documented(
                "upscale",
                PropertySchema::boolean(),
                "High-resolution pass via the backend's video upscaler (~2x, extra cost/latency).",
            )
            .property_documented(
                "operation",
                PropertySchema::plain_string(),
                "Not a video_generate parameter; pass video_url or audio_url when the configured model supports it.",
            )
            .property_documented(
                "video_url",
                PropertySchema::plain_string(),
                "Source clip to edit: an HTTPS URL, a local file path, or the `video` of an earlier video_generate result (then also pass its `request_id` as source_request_id).",
            )
            .property_documented(
                "source_request_id",
                PropertySchema::plain_string(),
                "`request_id` of the earlier video_generate result whose `video` you pass as video_url (proves the clip is yours on the managed route). Omit for other clips.",
            )
            .property_documented(
                "audio_url",
                PropertySchema::plain_string(),
                "Speech that drives the avatar's lips: an HTTPS URL or a local audio file path.",
            )
            .property_documented(
                "reference_video_urls",
                PropertySchema::string_array(8, 4096),
                "Reference videos, as public HTTPS URLs or local file paths.",
            )
            .property_documented(
                "reference_audio_urls",
                PropertySchema::string_array(8, 4096),
                "Reference audio clips, as public HTTPS URLs or local file paths.",
            )
            .property_documented(
                "end_image_url",
                PropertySchema::plain_string(),
                "End frame for image-to-video: a public HTTPS URL or local file path.",
            )
            .property_documented(
                "camera_motion",
                PropertySchema::plain_string(),
                "Camera movement preset honoured by models that declare camera controls.",
            )
            .require("prompt"),
        scopes,
        handle_video_generate,
    )?;

    registry.register(
        "vision_analyze",
        "Load an image into the conversation so you can see it. Call it any time the user references an image — then answer from what you see.",
        ToolSchema::new()
            .property_documented(
                "image_url",
                PropertySchema::plain_string(),
                "Image URL (http/https), local file path, or data: URL to load.",
            )
            .property_documented(
                "question",
                PropertySchema::plain_string(),
                "Your question or request about the image.",
            )
            .property_documented(
                "region",
                PropertySchema::integer_array(4),
                "Optional [x1, y1, x2, y2] crop in ORIGINAL-image pixel coordinates, applied before any downscaling — the crop keeps full resolution.",
            )
            .require("image_url")
            .require("question"),
        scopes,
        handle_vision_analyze,
    )?;

    registry.register(
        "video_analyze",
        "Analyze a video from a URL or local file path using a multimodal AI model. Sends the video to a video-capable model (e.g. Gemini) for understanding. Use this for video files — for images, use vision_analyze instead. Supports mp4, webm, mov, avi, mkv, mpeg formats. Note: large videos (>20 MB) may be slow; max ~50 MB.",
        ToolSchema::new()
            .property_documented(
                "video_url",
                PropertySchema::plain_string(),
                "Video URL (http/https) or local file path to analyze.",
            )
            .property_documented(
                "question",
                PropertySchema::plain_string(),
                "Your specific question about the video. The AI will describe what happens in the video and answer your question.",
            )
            .require("video_url")
            .require("question"),
        scopes,
        handle_video_analyze,
    )?;

    registry.register(
        "text_to_speech",
        "Convert text to speech audio. Returns a MEDIA: path that the platform delivers as native audio. Compatible providers render as a voice bubble on Telegram; otherwise audio is sent as a regular attachment. In CLI mode, saves to ~/voice-memos/. Voice and provider are user-configured (built-in providers like edge/openai or custom command providers under tts.providers.<name>), not model-selected.",
        ToolSchema::new()
            .property_documented(
                "text",
                PropertySchema::plain_string(),
                "The text to convert to speech. Provider-specific per-request character caps apply automatically; longer input is split into ordered chunks without silent truncation.",
            )
            .property_documented(
                "output_path",
                PropertySchema::plain_string(),
                "Optional custom file path to save the audio. Defaults to the profile HERMES_HOME/audio_cache/<timestamp>.mp3",
            )
            .property_documented(
                "speed",
                PropertySchema::number(0.25, 4.0),
                "Playback speed multiplier. 1.0 = normal, 0.5 = very slow (language learning), 2.0 = fast. Overrides the speed configured in config.yaml.",
            )
            .property_documented(
                "instructions",
                PropertySchema::plain_string(),
                "Optional voice-design guidance: tone, emotion, pacing, accent, whispering, impressions. Forwarded to the OpenAI backend; silently ignored by backends that don't support it.",
            )
            .property_documented(
                "voice_id",
                PropertySchema::plain_string(),
                "ElevenLabs voice for this audio (a voice_id from find_voices). Omit to use the user's configured voice.",
            )
            .property_documented(
                "find_voices",
                PropertySchema::object(),
                "Search voices instead of speaking (text is then not needed). Returns a page of voices with voice_id, labels, description and preview_url; pass next_page back as page.",
            )
            .require("text"),
        scopes,
        handle_text_to_speech,
    )?;

    registry.register(
        "x_search",
        "Search X (Twitter) posts, profiles and threads via xAI's built-in X Search. Read-only discovery only: use this for current discussion, reactions, or claims on public X rather than general web pages. Do not use it to post, reply, like, DM, upload media, delete, or inspect the user's authenticated X account — those require a separate authenticated X API surface outside this tool. Available when xAI credentials are configured (SuperGrok OAuth or XAI_API_KEY).",
        ToolSchema::new()
            .property_documented("query", PropertySchema::plain_string(), "What to look up on X.")
            .property_documented(
                "allowed_x_handles",
                PropertySchema::string_array(MAX_X_HANDLES, 256),
                "Optional list of X handles to include exclusively (max 10).",
            )
            .property_documented(
                "excluded_x_handles",
                PropertySchema::string_array(MAX_X_HANDLES, 256),
                "Optional list of X handles to exclude (max 10).",
            )
            .property_documented(
                "from_date",
                PropertySchema::string(0, 32),
                "Optional start date in YYYY-MM-DD format.",
            )
            .property_documented(
                "to_date",
                PropertySchema::string(0, 32),
                "Optional end date in YYYY-MM-DD format.",
            )
            .property_default(
                "enable_image_understanding",
                PropertySchema::boolean(),
                "Whether xAI should analyze images attached to matching X posts.",
                json!(false),
            )
            .property_default(
                "enable_video_understanding",
                PropertySchema::boolean(),
                "Whether xAI should analyze videos attached to matching X posts.",
                json!(false),
            )
            .require("query"),
        scopes,
        handle_x_search,
    )?;

    registry.register(
        "xai_video_edit",
        "Edit an existing video with xAI Imagine. This is separate from `video_generate` because video editing is provider-specific. `video_url` must be the public HTTPS MP4 URL from a prior Imagine result (`video` or `public_url` on files-cdn).",
        ToolSchema::new()
            .property_documented(
                "prompt",
                PropertySchema::plain_string(),
                "Instruction for how xAI should modify the source video.",
            )
            .property_documented(
                "video_url",
                PropertySchema::plain_string(),
                "Public HTTPS MP4 URL of the source video — the `video` or `public_url` from a prior xAI Imagine result.",
            )
            .require("prompt")
            .require("video_url"),
        scopes,
        handle_xai_video_edit,
    )?;

    registry.register(
        "xai_video_extend",
        "Extend an existing video with xAI Imagine. This is separate from `video_generate` because video extension is provider-specific. `video_url` must be the public HTTPS MP4 URL from a prior Imagine result (`video` or `public_url` on files-cdn).",
        ToolSchema::new()
            .property_documented(
                "prompt",
                PropertySchema::plain_string(),
                "Instruction for how xAI should continue the source video.",
            )
            .property_documented(
                "video_url",
                PropertySchema::plain_string(),
                "Public HTTPS MP4 URL of the source video — the `video` or `public_url` from a prior xAI Imagine result.",
            )
            .property_documented(
                "duration",
                PropertySchema::integer_unbounded(),
                "Desired extension duration in seconds. xAI clamps this to its supported range.",
            )
            .require("prompt")
            .require("video_url"),
        scopes,
        handle_xai_video_extend,
    )?;

    Ok(())
}
