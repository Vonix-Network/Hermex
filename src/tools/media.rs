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
use serde_json::{json, Value};

const ASPECT_RATIOS: &[&str] = &["landscape", "square", "portrait"];
const DEFAULT_ASPECT_RATIO: &str = "landscape";
const VIDEO_ASPECT_RATIOS: &[&str] = &["16:9", "9:16", "1:1", "4:3", "3:4", "3:2", "2:3", "21:9"];
const VIDEO_RESOLUTIONS: &[&str] = &["480p", "540p", "720p", "768p", "1080p"];
const FIND_VOICE_SOURCES: &[&str] = &["account", "library"];
const FIND_VOICE_SORTS: &[&str] = &[
    "cloned_by_count",
    "created_date",
    "trending",
    "usage_character_count_1y",
];
const MAX_X_HANDLES: usize = 10;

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

fn configured(context: &ToolContext, key: &str) -> Option<String> {
    let home = context.profile_home()?;
    let config = crate::config::load(&home, false).ok()?;
    crate::config::get(&config, key)
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn env_present(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

/// Read a configured provider name or fall back to the oracle's default. The
/// oracle maps `nous` to its OpenAI path; callers that report a provider keep
/// that mapping so their message names the backend that would actually run.
fn configured_or_default(context: &ToolContext, key: &str, default: &str) -> String {
    configured(context, key).unwrap_or_else(|| default.to_owned())
}

// ── image_generate ──────────────────────────────────────────────────────────

fn handle_image_generate(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    non_empty(
        arguments,
        "prompt",
        "prompt is required for image generation",
    )?;
    let detail = if env_present("FAL_KEY") {
        "an image provider credential is configured (FAL_KEY), but this build has no TLS \
         media transport and no managed FAL gateway client"
            .to_owned()
    } else if let Some(provider) = configured(context, "image_gen.provider") {
        format!(
            "image_gen.provider='{provider}' is configured, but this build has no image \
             provider plugin or managed FAL gateway client"
        )
    } else {
        "image_generate requires FAL_KEY or the Nous managed tool gateway; no image provider \
         is configured for this profile and this build has no managed FAL gateway client"
            .to_owned()
    };
    Err(provider_unavailable("image_generate", detail))
}

// ── video_generate / xAI edit+extend ────────────────────────────────────────

fn handle_video_generate(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let prompt = arguments
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    // Ordering parity: the oracle coerces optional values before the prompt check,
    // then refuses edit/extend-shaped calls before resolving a provider.
    if !prompt.is_empty()
        && (arguments.get("operation").is_some() || arguments.get("video_url").is_some())
    {
        return Err(invalid(
            "video_generate only supports text-to-video, image-to-video, and \
             reference-to-video; use a provider-specific tool for video edit/extend",
        ));
    }
    if prompt.is_empty() {
        return Err(invalid("prompt is required for video generation"));
    }
    match configured(context, "video_gen.provider") {
        None => Err(provider_unavailable(
            "video_generate",
            "No video generation backend is configured. Run `hermes tools` → Video \
             Generation to enable one (xAI, FAL, OpenRouter, or DeepInfra)",
        )),
        Some(provider) => Err(provider_unavailable(
            "video_generate",
            format!(
                "video_gen.provider='{provider}' is configured, but this build has no video \
                 provider plugin transport and no TLS client"
            ),
        )),
    }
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
    if configured(context, "video_gen.provider").as_deref() != Some("xai") {
        return Err(provider_unavailable(
            &format!("xai_video_{op}"),
            "xAI video edit/extend tools require `video_gen.provider` to be configured as \
             `xai` via `hermes tools` -> Video Generation",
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
    non_empty(arguments, "image_url", "image_url is required")?;
    check_region(arguments)?;
    Err(provider_unavailable(
        "vision_analyze",
        "vision analysis needs an auxiliary multimodal LLM provider (or a native vision main \
         model) and this build has no vision provider client or TLS transport",
    ))
}

fn handle_video_analyze(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    non_empty(arguments, "video_url", "video_url is required")?;
    Err(provider_unavailable(
        "video_analyze",
        "video analysis needs an auxiliary multimodal LLM provider (e.g. Gemini) and this \
         build has no vision provider client or TLS transport",
    ))
}

// ── text_to_speech ──────────────────────────────────────────────────────────

fn check_find_voices(find: &Value) -> Result<(), ToolError> {
    let Some(object) = find.as_object() else {
        return Err(invalid(
            "find_voices must be an object, e.g. {\"query\": \"orc\"}",
        ));
    };
    if let Some(source) = object.get("source") {
        if !source
            .as_str()
            .is_some_and(|source| FIND_VOICE_SOURCES.contains(&source))
        {
            return Err(invalid(
                "find_voices.source must be one of account, library",
            ));
        }
    }
    if let Some(sort) = object.get("sort") {
        if !sort
            .as_str()
            .is_some_and(|sort| FIND_VOICE_SORTS.contains(&sort))
        {
            return Err(invalid(
                "find_voices.sort must be one of usage_character_count_1y, trending, \
                 cloned_by_count, created_date",
            ));
        }
    }
    if let Some(page_size) = object.get("page_size") {
        let Some(page_size) = page_size.as_i64() else {
            return Err(invalid(
                "find_voices.page_size must be a whole number from 1 to 100",
            ));
        };
        if !(1..=100).contains(&page_size) {
            return Err(invalid(
                "find_voices.page_size must be a whole number from 1 to 100",
            ));
        }
    }
    Ok(())
}

fn handle_text_to_speech(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    if let Some(voice_id) = arg_str(arguments, "voice_id") {
        let voice_id = voice_id.trim();
        if !voice_id.is_empty()
            && (!(8..=64).contains(&voice_id.chars().count())
                || !voice_id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        {
            return Err(invalid(
                "Invalid ElevenLabs voice_id: use a voice_id returned by find_voices.",
            ));
        }
    }
    let find_voices = arguments.get("find_voices");
    if let Some(find) = find_voices {
        check_find_voices(find)?;
    }
    if find_voices.is_none() {
        non_empty(arguments, "text", "Text is required")?;
    }
    let provider = configured_or_default(context, "tts.provider", "edge");
    let provider = if provider.eq_ignore_ascii_case("nous") {
        "openai".to_owned()
    } else {
        provider
    };
    if find_voices.is_some() {
        return Err(provider_unavailable(
            "text_to_speech",
            format!(
                "find_voices needs the ElevenLabs provider (tts.provider is '{provider}') and \
                 this build has no TTS provider transport"
            ),
        ));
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
    if env_present("XAI_API_KEY") {
        return Err(provider_unavailable(
            "x_search",
            "xAI credentials are configured (XAI_API_KEY), but this build has no TLS transport \
             for the xAI Responses API",
        ));
    }
    Err(provider_unavailable(
        "x_search",
        "No xAI credentials available. Run `hermes auth add xai-oauth` to sign in with your \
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
        "Generate video from text, a still image or reference images (configured model). Pass `image_url` to animate an image or `reference_image_urls` for reference-to-video. Video edit/extend workflows are not part of this unified surface; use a dedicated provider-specific tool when one is available. The backend and model family are user-configured via `hermes tools` → Video Generation; the agent does not pick them. Long-running generations may take 30 seconds to several minutes — the call blocks until the video is ready. Returns the result in the `video` field — either an HTTP URL or an absolute file path.",
        ToolSchema::new()
            .property_documented(
                "prompt",
                PropertySchema::plain_string(),
                "Text instruction describing the desired video, motion, subject, style, camera movement, etc.",
            )
            .property_documented(
                "duration",
                PropertySchema::integer(1, 86_400),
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
                "Accepted for replay compatibility only; edit/extend are refused by video_generate.",
            )
            .property_documented(
                "video_url",
                PropertySchema::plain_string(),
                "Accepted for replay compatibility only; edit/extend are refused by video_generate.",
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
                PropertySchema::string(0, 64),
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
                PropertySchema::integer(1, 86_400),
                "Desired extension duration in seconds. xAI clamps this to its supported range.",
            )
            .require("prompt")
            .require("video_url"),
        scopes,
        handle_xai_video_extend,
    )?;

    Ok(())
}
