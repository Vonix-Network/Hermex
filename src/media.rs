//! Image and video generation provider lane (checklist L13-03, L13-04).
//!
//! Ported from the pinned oracle at `hermes-agent-upstream-v1.0.3`:
//! `tools/image_generation_tool.py`, `tools/image_generation_catalog.py`,
//! `tools/image_generation_managed.py`, `tools/fal_common.py`,
//! `tools/video_generation_tool.py`, `plugins/image_gen/{fal,xai,openai,openrouter}/`
//! and `plugins/video_gen/fal/`.
//!
//! What this module owns:
//!
//! * a static provider catalog ([`image_providers`], [`video_providers`]) whose
//!   rows cite the oracle file they came from, carry the auth-header shape,
//!   schema family, model ids, size mappings and managed/BYOK key mode;
//! * request building for two schema families — OpenAI-style
//!   `images/generations` JSON ([`SchemaFamily::OpenAiGenerations`]) and the
//!   fal queue submit/poll API ([`SchemaFamily::FalQueue`]);
//! * response parsing into [`GeneratedImage`] / [`GeneratedVideo`], with a
//!   bounded byte cap, an allow-list of media types, a per-request timeout and
//!   a total queue deadline;
//! * reference images (base64 + MIME) with per-model count and byte caps, sent
//!   in each provider's documented field;
//! * [`Provenance`] on every artifact (`provider`, `model`, `prompt`, `seed`,
//!   `request_id`, `created_at`);
//! * persistent video jobs: [`MediaClient::submit_video`] returns a
//!   [`VideoJob`], [`MediaClient::poll_video`] returns
//!   [`VideoPoll::Pending`] / [`VideoPoll::Completed`] / [`VideoPoll::Failed`]
//!   under bounded exponential backoff and a hard deadline;
//! * managed-key precedence: a [`ManagedCredential`] is used only for rows
//!   whose [`KeyMode::Managed`] says so and only when the caller supplies one;
//!   otherwise the provider's env key is resolved through
//!   [`crate::provider::auth`] and a missing key is a typed refusal naming the
//!   variable to set.
//!
//! Deliberate limits, all fail-closed:
//!
//! * The Nous Portal chat-completions image surface is catalogued
//!   ([`SchemaFamily::PortalChatCompletions`]) but
//!   [`MediaClient::generate_image`] refuses it with
//!   [`MediaError::UnsupportedSchema`]: this lane implements the two JSON
//!   families, not the chat envelope. Krea's job API is likewise out of the
//!   implemented families and is not listed rather than listed as working.
//! * Video is fal-queue only. The xAI video plugin uses a different polling
//!   envelope; it is not claimed here.
//! * API keys never enter `Debug`, errors, provenance or test output. A
//!   provider error body is scrubbed of the resolved key before it is reported.

use crate::provider::auth::{self, CredentialRequest, Environment, Secret};
use crate::tls::{HttpStream, TlsClient};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::{self, Debug, Display, Formatter};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default cap on one generated image (decoded bytes).
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Default cap on one generated video (downloaded bytes).
pub const MAX_VIDEO_BYTES: usize = 64 * 1024 * 1024;
/// Default cap on one request body (prompt + inlined reference images).
pub const MAX_REQUEST_BYTES: usize = 6 * 1024 * 1024;
/// Default cap on one reference image (decoded bytes).
pub const MAX_REFERENCE_BYTES: usize = 4 * 1024 * 1024;
/// Default cap on all reference images of one request (decoded bytes).
pub const MAX_TOTAL_REFERENCE_BYTES: usize = 16 * 1024 * 1024;
/// Default request/connect/read timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Default total deadline for one image queue job.
pub const DEFAULT_IMAGE_DEADLINE: Duration = Duration::from_secs(300);
/// Default total deadline for one video queue job.
pub const DEFAULT_VIDEO_DEADLINE: Duration = Duration::from_secs(600);
/// fal queue poll cadence from `tools/fal_common.py#FAL_QUEUE_POLL_SECONDS`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Backoff ceiling; the oracle polls at a fixed 2 s while this build doubles
/// from [`DEFAULT_POLL_INTERVAL`] up to this bound.
pub const DEFAULT_POLL_MAX: Duration = Duration::from_secs(8);
/// Image media types accepted by default.
pub const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp"];
/// Video media types accepted by default.
pub const VIDEO_MIMES: &[&str] = &["video/mp4", "video/webm"];

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSON_BYTES: usize = 1024 * 1024;
const MAX_ERROR_DETAIL_CHARS: usize = 300;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Typed media-lane failure. No variant carries a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaError {
    /// The caller's request cannot be turned into a provider payload.
    InvalidRequest(String),
    /// No usable credential; `detail` names the variable(s) to set.
    MissingCredential { provider: String, detail: String },
    /// The provider catalog has no such model.
    ModelNotFound { provider: String, model: String },
    /// The requested id is not in the video catalog (it may be an image model).
    NotVideoModel { model: String },
    /// Reference images were supplied to a model without an edit endpoint.
    ModelCannotEdit { provider: String, model: String },
    /// More reference images than the model declares.
    TooManyReferenceImages { limit: usize, got: usize },
    /// One reference image exceeds the per-image cap.
    OversizedReference { limit: usize, got: usize },
    /// All reference images together exceed the total cap.
    OversizedReferenceTotal { limit: usize, got: usize },
    /// The serialized request exceeds the request cap.
    OversizedRequest { limit: usize, got: usize },
    /// A response (or decoded base64 payload) exceeds the response cap.
    OversizedResponse { limit: usize },
    /// The media type is not on the client's allow-list.
    UnsupportedMime { mime: String, allowed: Vec<String> },
    /// Bytes are not a supported image/video container.
    UnsupportedMedia(String),
    /// The provider answered with a body this lane cannot parse.
    MalformedResponse(String),
    /// A non-2xx provider response; `detail` is scrubbed of the API key.
    HttpStatus { status: u16, detail: String },
    /// Redirects are not followed for credential-bearing API calls.
    UnexpectedRedirect { status: u16 },
    /// The socket/connect/read/write deadline expired.
    Timeout(String),
    /// DNS/socket/TLS transport failure.
    Transport(String),
    /// A loopback/private endpoint was refused outside fixture mode.
    UnsafeEndpoint(String),
    /// The total queue deadline expired.
    DeadlineExceeded,
    /// The provider's job reported failure.
    JobFailed(String),
    /// The catalog row uses a schema family this lane does not implement.
    UnsupportedSchema {
        provider: String,
        schema: &'static str,
    },
}

impl Display for MediaError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(formatter, "media request: {message}"),
            Self::MissingCredential { provider, detail } => {
                write!(formatter, "media provider '{provider}': {detail}")
            }
            Self::ModelNotFound { provider, model } => write!(
                formatter,
                "media provider '{provider}' has no model '{model}' in the catalog"
            ),
            Self::NotVideoModel { model } => write!(
                formatter,
                "'{model}' is not a video model. Video generation needs a model from the \
                 video catalog; image models cannot be submitted as video jobs."
            ),
            Self::ModelCannotEdit { provider, model } => write!(
                formatter,
                "model '{model}' ({provider}) has no image-to-image/edit endpoint. \
                 Remove the reference images or choose an edit-capable model."
            ),
            Self::TooManyReferenceImages { limit, got } => write!(
                formatter,
                "{got} reference images supplied but the model accepts at most {limit}"
            ),
            Self::OversizedReference { limit, got } => write!(
                formatter,
                "reference image is {got} bytes; the per-image cap is {limit} bytes"
            ),
            Self::OversizedReferenceTotal { limit, got } => write!(
                formatter,
                "reference images total {got} bytes; the per-request cap is {limit} bytes"
            ),
            Self::OversizedRequest { limit, got } => write!(
                formatter,
                "request body is {got} bytes; the cap is {limit} bytes"
            ),
            Self::OversizedResponse { limit } => write!(
                formatter,
                "provider response exceeds the cap of {limit} bytes"
            ),
            Self::UnsupportedMime { mime, allowed } => write!(
                formatter,
                "media type '{mime}' is not allowed; allowed: {}",
                allowed.join(", ")
            ),
            Self::UnsupportedMedia(message) => write!(formatter, "unsupported media: {message}"),
            Self::MalformedResponse(message) => {
                write!(formatter, "malformed provider response: {message}")
            }
            Self::HttpStatus { status, detail } => {
                write!(formatter, "provider returned HTTP {status}: {detail}")
            }
            Self::UnexpectedRedirect { status } => write!(
                formatter,
                "provider returned HTTP {status}; redirects are not followed for \
                 credential-bearing requests"
            ),
            Self::Timeout(context) => write!(formatter, "timeout: {context}"),
            Self::Transport(message) => write!(formatter, "transport: {message}"),
            Self::UnsafeEndpoint(message) => write!(formatter, "refused endpoint: {message}"),
            Self::DeadlineExceeded => write!(formatter, "the job deadline expired"),
            Self::JobFailed(reason) => write!(formatter, "provider job failed: {reason}"),
            Self::UnsupportedSchema { provider, schema } => write!(
                formatter,
                "provider '{provider}' uses the {schema} schema family; this build implements \
                 OpenAI-style images/generations and the fal queue only"
            ),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<auth::AuthError> for MediaError {
    fn from(error: auth::AuthError) -> Self {
        Self::MissingCredential {
            provider: "media".to_owned(),
            detail: error.message().to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------
// Catalog types
// ---------------------------------------------------------------------------

/// How the provider expects its credential on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`
    Bearer,
    /// `Authorization: Key <key>` (fal's native scheme)
    FalKey,
}

impl AuthScheme {
    pub fn header_name(self) -> &'static str {
        "Authorization"
    }

    pub fn header_value(self, key: &Secret) -> String {
        match self {
            Self::Bearer => format!("Bearer {}", key.expose()),
            Self::FalKey => format!("Key {}", key.expose()),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "Authorization: Bearer <key>",
            Self::FalKey => "Authorization: Key <key>",
        }
    }
}

/// Request/response schema family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaFamily {
    /// `POST {base}/images/generations` (or `/images/edits`) with a JSON body;
    /// the response carries `data[].b64_json` or `data[].url`.
    OpenAiGenerations,
    /// fal queue: `POST {base}/{app}` returns `request_id` + `status_url` +
    /// `response_url`; poll the status URL, then read the result URL.
    FalQueue,
    /// Nous Portal chat-completions image models. Catalogued, not implemented
    /// by this lane (fail-closed).
    PortalChatCompletions,
}

impl SchemaFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiGenerations => "OpenAI images/generations",
            Self::FalQueue => "fal queue",
            Self::PortalChatCompletions => "Nous Portal chat-completions",
        }
    }
}

/// Whether the row is funded by a managed key, a bring-your-own key, or both
/// (managed rows fall back to their provider env key when no managed gateway
/// is configured, mirroring `_resolve_managed_fal_gateway`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMode {
    BringYourOwn,
    Managed,
}

/// How a model maps the unified aspect to its native size field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeStyle {
    /// `image_size`: fal preset enum (`landscape_16_9`, …).
    ImageSizePreset,
    /// `aspect_ratio`: ratio enum (`16:9`, …).
    AspectRatio,
    /// `image_size`: literal `WxH` (GPT Image 1.5).
    GptLiteral,
    /// `image_size`: `{width, height}` (Seedream).
    ImageSizeDims,
}

impl SizeStyle {
    pub fn key(self) -> &'static str {
        match self {
            Self::ImageSizePreset | Self::GptLiteral | Self::ImageSizeDims => "image_size",
            Self::AspectRatio => "aspect_ratio",
        }
    }
}

/// One native size value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeValue {
    Preset(&'static str),
    Aspect(&'static str),
    Literal(&'static str),
    Dims(u32, u32),
}

impl SizeValue {
    fn json(self) -> Value {
        match self {
            Self::Preset(value) | Self::Aspect(value) | Self::Literal(value) => {
                Value::String(value.to_owned())
            }
            Self::Dims(width, height) => json!({ "width": width, "height": height }),
        }
    }
}

/// A JSON-scalar default from the oracle catalog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scalar {
    Str(&'static str),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl Scalar {
    fn json(self) -> Value {
        match self {
            Self::Str(value) => Value::String(value.to_owned()),
            Self::Int(value) => json!(value),
            Self::Float(value) => json!(value),
            Self::Bool(value) => json!(value),
        }
    }
}

/// Field that carries reference images for a model's edit request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceField {
    /// fal `image_urls`: list of image URLs / data URLs.
    ImageUrls,
    /// fal `image_url`: a single reference (Kling Image v3).
    ImageUrl,
    /// xAI `image` / `images`: `{url, type: "image_url"}` objects.
    XaiImages,
    /// OpenRouter `input_references`: `{type, image_url: {url}}` objects.
    InputReferences,
}

/// One image model row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageModel {
    /// Picker id (the id the caller names).
    pub id: &'static str,
    /// Model id sent in the request body (virtual quality tiers share one).
    pub api_model: &'static str,
    pub size_style: SizeStyle,
    pub sizes: &'static [(AspectRatio, SizeValue)],
    pub defaults: &'static [(&'static str, Scalar)],
    /// Keys the model accepts on text-to-image; everything else is stripped.
    pub supports: &'static [&'static str],
    /// Text request endpoint/app id.
    pub endpoint: &'static str,
    /// Edit endpoint/app id; `None` means image-to-image is not supported.
    pub edit_endpoint: Option<&'static str>,
    /// Keys the model accepts on edit; everything else is stripped.
    pub edit_supports: &'static [&'static str],
    pub reference_field: ReferenceField,
    pub max_reference_images: usize,
}

impl ImageModel {
    pub fn size_for(&self, aspect: AspectRatio) -> Option<SizeValue> {
        self.sizes
            .iter()
            .find(|(candidate, _)| *candidate == aspect)
            .map(|(_, value)| *value)
    }
}

/// One image provider row. Every row cites the oracle file it came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageProvider {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub auth: AuthScheme,
    pub schema: SchemaFamily,
    pub key_mode: KeyMode,
    /// Provider env vars consulted for a BYOK key (or a managed fallback).
    pub env_names: &'static [&'static str],
    pub default_model: &'static str,
    pub models: &'static [ImageModel],
    pub source: &'static str,
}

impl ImageProvider {
    pub fn model(&self, id: &str) -> Option<&'static ImageModel> {
        self.models.iter().find(|model| model.id == id)
    }

    pub fn default_model(&self) -> Option<&'static ImageModel> {
        self.model(self.default_model)
    }
}

/// Unified image aspect (the oracle's `VALID_ASPECT_RATIOS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AspectRatio {
    Landscape,
    Square,
    Portrait,
}

impl AspectRatio {
    pub const ALL: [Self; 3] = [Self::Landscape, Self::Square, Self::Portrait];

    pub fn key(self) -> &'static str {
        match self {
            Self::Landscape => "landscape",
            Self::Square => "square",
            Self::Portrait => "portrait",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "landscape" | "16:9" => Some(Self::Landscape),
            "square" | "1:1" => Some(Self::Square),
            "portrait" | "9:16" => Some(Self::Portrait),
            _ => None,
        }
    }
}

/// One video model family from `plugins/video_gen/fal/__init__.py#FAL_FAMILIES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoModel {
    pub id: &'static str,
    pub display: &'static str,
    pub text_endpoint: &'static str,
    pub image_endpoint: &'static str,
    pub image_param_key: &'static str,
    pub aspect_ratios: &'static [&'static str],
    pub resolutions: &'static [&'static str],
    pub durations: Option<(u32, u32)>,
    pub duration_int: bool,
    pub duration_suffix: &'static str,
    pub audio_key: &'static str,
    /// Keys the family advertises; everything else is dropped.
    pub supports: &'static [&'static str],
}

/// One video provider row (fal queue only in this build).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoProvider {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub auth: AuthScheme,
    pub schema: SchemaFamily,
    pub key_mode: KeyMode,
    pub env_names: &'static [&'static str],
    pub default_model: &'static str,
    pub models: &'static [VideoModel],
    pub source: &'static str,
}

impl VideoProvider {
    pub fn model(&self, id: &str) -> Option<&'static VideoModel> {
        self.models.iter().find(|model| model.id == id)
    }

    pub fn default_model(&self) -> Option<&'static VideoModel> {
        self.model(self.default_model)
    }
}

// ---------------------------------------------------------------------------
// Static catalog
// ---------------------------------------------------------------------------

const ASPECT_SIZES_PRESET: &[(AspectRatio, SizeValue)] = &[
    (AspectRatio::Landscape, SizeValue::Preset("landscape_16_9")),
    (AspectRatio::Square, SizeValue::Preset("square_hd")),
    (AspectRatio::Portrait, SizeValue::Preset("portrait_16_9")),
];

const ASPECT_SIZES_RATIO: &[(AspectRatio, SizeValue)] = &[
    (AspectRatio::Landscape, SizeValue::Aspect("16:9")),
    (AspectRatio::Square, SizeValue::Aspect("1:1")),
    (AspectRatio::Portrait, SizeValue::Aspect("9:16")),
];

const ASPECT_SIZES_GPT: &[(AspectRatio, SizeValue)] = &[
    (AspectRatio::Landscape, SizeValue::Literal("1536x1024")),
    (AspectRatio::Square, SizeValue::Literal("1024x1024")),
    (AspectRatio::Portrait, SizeValue::Literal("1024x1536")),
];

const FAL_IMAGE_MODELS: &[ImageModel] = &[
    ImageModel {
        id: "fal-ai/flux-2/klein/9b",
        api_model: "fal-ai/flux-2/klein/9b",
        size_style: SizeStyle::ImageSizePreset,
        sizes: ASPECT_SIZES_PRESET,
        defaults: &[
            ("num_inference_steps", Scalar::Int(4)),
            ("output_format", Scalar::Str("png")),
            ("enable_safety_checker", Scalar::Bool(false)),
        ],
        supports: &[
            "prompt",
            "image_size",
            "num_inference_steps",
            "seed",
            "output_format",
            "enable_safety_checker",
        ],
        endpoint: "fal-ai/flux-2/klein/9b",
        edit_endpoint: Some("fal-ai/flux-2/klein/9b/edit"),
        edit_supports: &[
            "prompt",
            "image_urls",
            "num_inference_steps",
            "seed",
            "output_format",
            "enable_safety_checker",
        ],
        reference_field: ReferenceField::ImageUrls,
        max_reference_images: 9,
    },
    ImageModel {
        id: "fal-ai/flux-2-pro",
        api_model: "fal-ai/flux-2-pro",
        size_style: SizeStyle::ImageSizePreset,
        sizes: ASPECT_SIZES_PRESET,
        defaults: &[
            ("num_inference_steps", Scalar::Int(50)),
            ("guidance_scale", Scalar::Float(4.5)),
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
            ("enable_safety_checker", Scalar::Bool(false)),
            ("safety_tolerance", Scalar::Str("5")),
            ("sync_mode", Scalar::Bool(true)),
        ],
        supports: &[
            "prompt",
            "image_size",
            "num_inference_steps",
            "guidance_scale",
            "num_images",
            "output_format",
            "enable_safety_checker",
            "safety_tolerance",
            "sync_mode",
            "seed",
        ],
        endpoint: "fal-ai/flux-2-pro",
        edit_endpoint: Some("fal-ai/flux-2-pro/edit"),
        edit_supports: &[
            "prompt",
            "image_urls",
            "num_inference_steps",
            "guidance_scale",
            "num_images",
            "output_format",
            "enable_safety_checker",
            "safety_tolerance",
            "sync_mode",
            "seed",
        ],
        reference_field: ReferenceField::ImageUrls,
        max_reference_images: 9,
    },
    ImageModel {
        id: "fal-ai/nano-banana-pro",
        api_model: "fal-ai/nano-banana-pro",
        size_style: SizeStyle::AspectRatio,
        sizes: ASPECT_SIZES_RATIO,
        defaults: &[
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
            ("safety_tolerance", Scalar::Str("5")),
            ("resolution", Scalar::Str("1K")),
        ],
        supports: &[
            "prompt",
            "aspect_ratio",
            "num_images",
            "output_format",
            "safety_tolerance",
            "seed",
            "sync_mode",
            "resolution",
            "enable_web_search",
            "limit_generations",
        ],
        endpoint: "fal-ai/nano-banana-pro",
        edit_endpoint: Some("fal-ai/nano-banana-pro/edit"),
        edit_supports: &[
            "prompt",
            "image_urls",
            "aspect_ratio",
            "num_images",
            "output_format",
            "safety_tolerance",
            "seed",
            "sync_mode",
            "resolution",
            "enable_web_search",
            "limit_generations",
        ],
        reference_field: ReferenceField::ImageUrls,
        max_reference_images: 2,
    },
    ImageModel {
        id: "fal-ai/gpt-image-1.5",
        api_model: "fal-ai/gpt-image-1.5",
        size_style: SizeStyle::GptLiteral,
        sizes: ASPECT_SIZES_GPT,
        defaults: &[
            ("quality", Scalar::Str("medium")),
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
        ],
        supports: &[
            "prompt",
            "image_size",
            "quality",
            "num_images",
            "output_format",
            "background",
            "sync_mode",
        ],
        endpoint: "fal-ai/gpt-image-1.5",
        edit_endpoint: Some("fal-ai/gpt-image-1.5/edit"),
        edit_supports: &[
            "prompt",
            "image_urls",
            "image_size",
            "quality",
            "num_images",
            "output_format",
            "sync_mode",
        ],
        reference_field: ReferenceField::ImageUrls,
        max_reference_images: 16,
    },
    ImageModel {
        id: "fal-ai/qwen-image",
        api_model: "fal-ai/qwen-image",
        size_style: SizeStyle::ImageSizePreset,
        sizes: ASPECT_SIZES_PRESET,
        defaults: &[
            ("num_inference_steps", Scalar::Int(30)),
            ("guidance_scale", Scalar::Float(2.5)),
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
            ("acceleration", Scalar::Str("regular")),
        ],
        supports: &[
            "prompt",
            "image_size",
            "num_inference_steps",
            "guidance_scale",
            "num_images",
            "output_format",
            "acceleration",
            "seed",
            "sync_mode",
        ],
        endpoint: "fal-ai/qwen-image",
        edit_endpoint: Some("fal-ai/qwen-image-2/pro/edit"),
        edit_supports: &[
            "prompt",
            "image_urls",
            "num_inference_steps",
            "guidance_scale",
            "num_images",
            "output_format",
            "acceleration",
            "seed",
            "sync_mode",
        ],
        reference_field: ReferenceField::ImageUrls,
        max_reference_images: 3,
    },
    ImageModel {
        id: "fal-ai/kling-image/v3/text-to-image",
        api_model: "fal-ai/kling-image/v3/text-to-image",
        size_style: SizeStyle::AspectRatio,
        sizes: ASPECT_SIZES_RATIO,
        defaults: &[
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
            ("resolution", Scalar::Str("2K")),
        ],
        supports: &[
            "prompt",
            "aspect_ratio",
            "num_images",
            "output_format",
            "resolution",
            "negative_prompt",
            "sync_mode",
        ],
        endpoint: "fal-ai/kling-image/v3/text-to-image",
        edit_endpoint: Some("fal-ai/kling-image/v3/image-to-image"),
        edit_supports: &[
            "prompt",
            "image_url",
            "aspect_ratio",
            "num_images",
            "output_format",
            "resolution",
            "sync_mode",
        ],
        reference_field: ReferenceField::ImageUrl,
        max_reference_images: 1,
    },
];

const fn xai_image_model(id: &'static str) -> ImageModel {
    ImageModel {
        id,
        api_model: id,
        size_style: SizeStyle::AspectRatio,
        sizes: ASPECT_SIZES_RATIO,
        defaults: &[
            ("num_images", Scalar::Int(1)),
            ("output_format", Scalar::Str("png")),
            ("resolution", Scalar::Str("1k")),
        ],
        supports: &[
            "prompt",
            "aspect_ratio",
            "num_images",
            "output_format",
            "resolution",
            "quality",
            "sync_mode",
        ],
        endpoint: "images/generations",
        edit_endpoint: Some("images/edits"),
        edit_supports: &[
            "prompt",
            "image",
            "images",
            "num_images",
            "output_format",
            "resolution",
            "quality",
            "sync_mode",
        ],
        reference_field: ReferenceField::XaiImages,
        max_reference_images: 2,
    }
}

const XAI_IMAGE_MODELS: &[ImageModel] = &[
    xai_image_model("grok-imagine-image"),
    xai_image_model("grok-imagine-image-2.0"),
    xai_image_model("grok-imagine-image-quality"),
];

const OPENAI_DEFAULTS_LOW: &[(&str, Scalar)] =
    &[("quality", Scalar::Str("low")), ("n", Scalar::Int(1))];
const OPENAI_DEFAULTS_MEDIUM: &[(&str, Scalar)] =
    &[("quality", Scalar::Str("medium")), ("n", Scalar::Int(1))];
const OPENAI_DEFAULTS_HIGH: &[(&str, Scalar)] =
    &[("quality", Scalar::Str("high")), ("n", Scalar::Int(1))];

const fn openai_image_model(
    id: &'static str,
    defaults: &'static [(&'static str, Scalar)],
) -> ImageModel {
    ImageModel {
        id,
        api_model: "gpt-image-2",
        size_style: SizeStyle::GptLiteral,
        sizes: ASPECT_SIZES_GPT,
        defaults,
        supports: &["prompt", "size", "n", "quality"],
        endpoint: "images/generations",
        edit_endpoint: None,
        edit_supports: &[],
        reference_field: ReferenceField::InputReferences,
        max_reference_images: 0,
    }
}

const OPENAI_IMAGE_MODELS: &[ImageModel] = &[
    openai_image_model("gpt-image-2-low", OPENAI_DEFAULTS_LOW),
    openai_image_model("gpt-image-2-medium", OPENAI_DEFAULTS_MEDIUM),
    openai_image_model("gpt-image-2-high", OPENAI_DEFAULTS_HIGH),
];

const fn openrouter_image_model(id: &'static str, max_reference_images: usize) -> ImageModel {
    ImageModel {
        id,
        api_model: id,
        size_style: SizeStyle::AspectRatio,
        sizes: ASPECT_SIZES_RATIO,
        defaults: &[],
        supports: &[
            "prompt",
            "aspect_ratio",
            "n",
            "seed",
            "resolution",
            "input_references",
        ],
        endpoint: "images/generations",
        edit_endpoint: Some("images/generations"),
        edit_supports: &[
            "prompt",
            "aspect_ratio",
            "n",
            "seed",
            "resolution",
            "input_references",
        ],
        reference_field: ReferenceField::InputReferences,
        max_reference_images,
    }
}

const OPENROUTER_IMAGE_MODELS: &[ImageModel] = &[
    openrouter_image_model("google/gemini-3.1-flash-image", 14),
    openrouter_image_model("openai/gpt-image-2", 16),
];

const PORTAL_IMAGE_MODELS: &[ImageModel] = &[
    ImageModel {
        id: "openai/gpt-image-2",
        api_model: "openai/gpt-image-2",
        size_style: SizeStyle::AspectRatio,
        sizes: &[],
        defaults: &[],
        supports: &[],
        endpoint: "chat/completions",
        edit_endpoint: None,
        edit_supports: &[],
        reference_field: ReferenceField::InputReferences,
        max_reference_images: 16,
    },
    ImageModel {
        id: "google/gemini-3-pro-image",
        api_model: "google/gemini-3-pro-image",
        size_style: SizeStyle::AspectRatio,
        sizes: &[],
        defaults: &[],
        supports: &[],
        endpoint: "chat/completions",
        edit_endpoint: None,
        edit_supports: &[],
        reference_field: ReferenceField::InputReferences,
        max_reference_images: 2,
    },
    ImageModel {
        id: "google/gemini-3.1-flash-image",
        api_model: "google/gemini-3.1-flash-image",
        size_style: SizeStyle::AspectRatio,
        sizes: &[],
        defaults: &[],
        supports: &[],
        endpoint: "chat/completions",
        edit_endpoint: None,
        edit_supports: &[],
        reference_field: ReferenceField::InputReferences,
        max_reference_images: 14,
    },
];

const FAL_PROVIDER: ImageProvider = ImageProvider {
    id: "fal",
    label: "FAL.ai (direct FAL_KEY)",
    base_url: "https://queue.fal.run",
    auth: AuthScheme::FalKey,
    schema: SchemaFamily::FalQueue,
    key_mode: KeyMode::BringYourOwn,
    env_names: &["FAL_KEY"],
    default_model: "fal-ai/flux-2/klein/9b",
    models: FAL_IMAGE_MODELS,
    source: "tools/image_generation_catalog.py#FAL_MODELS + tools/fal_common.py#direct_fal_client \
             + tools/image_generation_tool.py#_build_payload",
};

const XAI_PROVIDER: ImageProvider = ImageProvider {
    id: "xai",
    label: "xAI Grok Imagine",
    base_url: "https://api.x.ai/v1",
    auth: AuthScheme::Bearer,
    schema: SchemaFamily::OpenAiGenerations,
    key_mode: KeyMode::BringYourOwn,
    env_names: &["XAI_API_KEY"],
    default_model: "grok-imagine-image",
    models: XAI_IMAGE_MODELS,
    source: "plugins/image_gen/xai/__init__.py#_base_url/_MODELS/generate + \
             plugins/image_gen/_common.py#OPENAI_SIZES",
};

const OPENAI_PROVIDER: ImageProvider = ImageProvider {
    id: "openai",
    label: "OpenAI GPT Image",
    base_url: "https://api.openai.com/v1",
    auth: AuthScheme::Bearer,
    schema: SchemaFamily::OpenAiGenerations,
    key_mode: KeyMode::BringYourOwn,
    env_names: &["OPENAI_API_KEY"],
    default_model: "gpt-image-2-medium",
    models: OPENAI_IMAGE_MODELS,
    source: "plugins/image_gen/openai/__init__.py#generate + plugins/image_gen/_common.py#GPT_IMAGE_2_TIERS",
};

const OPENROUTER_PROVIDER: ImageProvider = ImageProvider {
    id: "openrouter",
    label: "OpenRouter image API",
    base_url: "https://openrouter.ai/api/v1",
    auth: AuthScheme::Bearer,
    schema: SchemaFamily::OpenAiGenerations,
    key_mode: KeyMode::BringYourOwn,
    env_names: &["OPENROUTER_API_KEY"],
    default_model: "google/gemini-3.1-flash-image",
    models: OPENROUTER_IMAGE_MODELS,
    source: "plugins/image_gen/openrouter/__init__.py#_IMAGE_API_MODELS/_build_image_api_payload",
};

static IMAGE_CATALOG: [ImageProvider; 4] = [
    FAL_PROVIDER,
    XAI_PROVIDER,
    OPENAI_PROVIDER,
    OPENROUTER_PROVIDER,
];

const FAL_VIDEO_MODELS: &[VideoModel] = &[
    VideoModel {
        id: "pixverse-v6",
        display: "Pixverse v6",
        text_endpoint: "fal-ai/pixverse/v6/text-to-video",
        image_endpoint: "fal-ai/pixverse/v6/image-to-video",
        image_param_key: "image_url",
        aspect_ratios: &[],
        resolutions: &["360p", "540p", "720p", "1080p"],
        durations: Some((1, 15)),
        duration_int: false,
        duration_suffix: "",
        audio_key: "generate_audio",
        supports: &[
            "prompt",
            "image_url",
            "resolution",
            "duration",
            "generate_audio",
            "negative_prompt",
            "seed",
        ],
    },
    VideoModel {
        id: "veo3.1",
        display: "Veo 3.1",
        text_endpoint: "fal-ai/veo3.1",
        image_endpoint: "fal-ai/veo3.1/image-to-video",
        image_param_key: "image_url",
        aspect_ratios: &["16:9", "9:16"],
        resolutions: &["720p", "1080p", "4k"],
        durations: Some((4, 8)),
        duration_int: false,
        duration_suffix: "s",
        audio_key: "generate_audio",
        supports: &[
            "prompt",
            "image_url",
            "aspect_ratio",
            "resolution",
            "duration",
            "generate_audio",
            "negative_prompt",
            "seed",
        ],
    },
    VideoModel {
        id: "seedance-2.0",
        display: "Seedance 2.0",
        text_endpoint: "bytedance/seedance-2.0/text-to-video",
        image_endpoint: "bytedance/seedance-2.0/image-to-video",
        image_param_key: "image_url",
        aspect_ratios: &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"],
        resolutions: &["480p", "720p", "1080p"],
        durations: Some((4, 15)),
        duration_int: false,
        duration_suffix: "",
        audio_key: "generate_audio",
        supports: &[
            "prompt",
            "image_url",
            "aspect_ratio",
            "resolution",
            "duration",
            "generate_audio",
        ],
    },
    VideoModel {
        id: "kling-v3",
        display: "Kling 3.0 (Standard)",
        text_endpoint: "fal-ai/kling-video/v3/standard/text-to-video",
        image_endpoint: "fal-ai/kling-video/v3/standard/image-to-video",
        image_param_key: "start_image_url",
        aspect_ratios: &["16:9", "9:16", "1:1"],
        resolutions: &[],
        durations: Some((3, 15)),
        duration_int: false,
        duration_suffix: "",
        audio_key: "generate_audio",
        supports: &[
            "prompt",
            "start_image_url",
            "aspect_ratio",
            "duration",
            "generate_audio",
            "negative_prompt",
        ],
    },
    VideoModel {
        id: "wan-3.0",
        display: "Wan 3.0",
        text_endpoint: "alibaba/wan-3.0/text-to-video",
        image_endpoint: "alibaba/wan-3.0/image-to-video",
        image_param_key: "start_image_url",
        aspect_ratios: &["16:9", "4:3", "1:1", "3:4", "9:16"],
        resolutions: &["480p", "720p", "1080p"],
        durations: Some((2, 30)),
        duration_int: true,
        duration_suffix: "",
        audio_key: "audio",
        supports: &[
            "prompt",
            "start_image_url",
            "aspect_ratio",
            "resolution",
            "duration",
            "audio",
            "seed",
        ],
    },
];

const FAL_VIDEO_PROVIDER: VideoProvider = VideoProvider {
    id: "fal-video",
    label: "FAL.ai video queue (direct FAL_KEY)",
    base_url: "https://queue.fal.run",
    auth: AuthScheme::FalKey,
    schema: SchemaFamily::FalQueue,
    key_mode: KeyMode::BringYourOwn,
    env_names: &["FAL_KEY"],
    default_model: "pixverse-v6",
    models: FAL_VIDEO_MODELS,
    source:
        "plugins/video_gen/fal/__init__.py#FAL_FAMILIES + tools/fal_common.py#wait_fal_queue_result",
};

static VIDEO_CATALOG: [VideoProvider; 1] = [FAL_VIDEO_PROVIDER];

/// Every image provider row this build can serve or explicitly refuses.
pub fn image_providers() -> &'static [ImageProvider] {
    &IMAGE_CATALOG
}

/// Look up an image provider by catalog id.
pub fn image_provider(id: &str) -> Option<&'static ImageProvider> {
    IMAGE_CATALOG.iter().find(|provider| provider.id == id)
}

/// Every video provider row (fal queue direct and managed).
pub fn video_providers() -> &'static [VideoProvider] {
    &VIDEO_CATALOG
}

/// Look up a video provider by catalog id.
pub fn video_provider(id: &str) -> Option<&'static VideoProvider> {
    VIDEO_CATALOG.iter().find(|provider| provider.id == id)
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

/// A managed ("Nous Subscription") key plus the gateway origin it belongs to.
/// Supplied by the caller only when the managed route is actually configured.
#[derive(Clone)]
pub struct ManagedCredential {
    key: Secret,
    base_url: String,
}

impl ManagedCredential {
    pub fn new(key: Secret, base_url: impl Into<String>) -> Self {
        Self {
            key,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }
}

impl Debug for ManagedCredential {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedCredential")
            .field("key", &self.key)
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// A resolved provider credential. `Debug` redacts the key.
#[derive(Clone)]
pub struct ProviderCredential {
    key: Secret,
    base_url: String,
}

impl ProviderCredential {
    fn new(key: Secret, base_url: impl Into<String>) -> Self {
        Self {
            key,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    fn auth_header(&self, scheme: AuthScheme) -> (String, String) {
        (
            scheme.header_name().to_owned(),
            scheme.header_value(&self.key),
        )
    }
}

impl Debug for ProviderCredential {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderCredential")
            .field("key", &self.key)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl PartialEq for ProviderCredential {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.base_url == other.base_url
    }
}

/// Resolve the credential for an image provider.
///
/// Managed rows use `managed` only when it is supplied; with no managed
/// credential they fall back to the provider env key (fal's autodetect rule).
/// BYOK rows never consume a managed credential.
pub fn resolve_image_credential(
    provider: &ImageProvider,
    env: &dyn Environment,
    managed: Option<&ManagedCredential>,
) -> Result<ProviderCredential, MediaError> {
    resolve_credential_for(
        provider.id,
        provider.key_mode,
        provider.env_names,
        provider.base_url,
        env,
        managed,
    )
}

/// Resolve the credential for a video provider.
pub fn resolve_video_credential(
    provider: &VideoProvider,
    env: &dyn Environment,
    managed: Option<&ManagedCredential>,
) -> Result<ProviderCredential, MediaError> {
    resolve_credential_for(
        provider.id,
        provider.key_mode,
        provider.env_names,
        provider.base_url,
        env,
        managed,
    )
}

fn resolve_credential_for(
    provider_id: &str,
    key_mode: KeyMode,
    env_names: &[&str],
    base_url: &str,
    env: &dyn Environment,
    managed: Option<&ManagedCredential>,
) -> Result<ProviderCredential, MediaError> {
    if key_mode == KeyMode::Managed {
        if let Some(managed) = managed {
            return Ok(ProviderCredential::new(
                managed.key.clone(),
                managed.base_url.clone(),
            ));
        }
    }
    let resolved = auth::resolve_credential(&CredentialRequest {
        provider: provider_id,
        explicit_api_key: None,
        config: None,
        env_names,
        env,
        store: None,
    })
    .map_err(|error| MediaError::MissingCredential {
        provider: provider_id.to_owned(),
        detail: error.message().to_owned(),
    })?;
    match resolved {
        Some(resolved) => Ok(ProviderCredential::new(resolved.key, base_url)),
        None if key_mode == KeyMode::Managed => Err(MediaError::MissingCredential {
            provider: provider_id.to_owned(),
            detail: format!(
                "the managed gateway is not configured and no {} is set. Enable the managed \
                 route in `hermes tools`, or set {}.",
                env_names.join(" / "),
                env_names.join(" / ")
            ),
        }),
        None => Err(MediaError::MissingCredential {
            provider: provider_id.to_owned(),
            detail: auth::AuthError::missing_credential(provider_id, env_names)
                .message()
                .to_owned(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// A reference image supplied as base64 + MIME (or raw bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct ReferenceImage {
    mime: String,
    bytes: Vec<u8>,
}

impl ReferenceImage {
    pub fn new(mime: impl Into<String>, bytes: Vec<u8>) -> Result<Self, MediaError> {
        let mime = normalize_mime(&mime.into());
        if !IMAGE_MIMES.contains(&mime.as_str()) {
            return Err(MediaError::UnsupportedMime {
                mime,
                allowed: IMAGE_MIMES.iter().map(|mime| (*mime).to_owned()).collect(),
            });
        }
        if bytes.is_empty() {
            return Err(MediaError::InvalidRequest(
                "reference image is empty".to_owned(),
            ));
        }
        Ok(Self { mime, bytes })
    }

    pub fn from_base64(mime: &str, encoded: &str) -> Result<Self, MediaError> {
        let encoded = encoded.trim();
        // Cheap pre-decode gate (~4/3 expansion) before allocating the decode.
        if (encoded.len() * 3) / 4 > MAX_REFERENCE_BYTES {
            return Err(MediaError::OversizedReference {
                limit: MAX_REFERENCE_BYTES,
                got: (encoded.len() * 3) / 4,
            });
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| {
                MediaError::InvalidRequest("reference image is not valid base64".to_owned())
            })?;
        Self::new(mime, bytes)
    }

    pub fn mime(&self) -> &str {
        &self.mime
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.mime,
            base64::engine::general_purpose::STANDARD.encode(&self.bytes)
        )
    }
}

impl Debug for ReferenceImage {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReferenceImage")
            .field("mime", &self.mime)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// One unified image request.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageRequest {
    /// Catalog model id; `None` uses the provider default.
    pub model: Option<String>,
    pub prompt: String,
    pub aspect: AspectRatio,
    pub seed: Option<i64>,
    pub references: Vec<ReferenceImage>,
}

impl ImageRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            model: None,
            prompt: prompt.into(),
            aspect: AspectRatio::Landscape,
            seed: None,
            references: Vec::new(),
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_aspect(mut self, aspect: AspectRatio) -> Self {
        self.aspect = aspect;
        self
    }

    pub fn with_seed(mut self, seed: i64) -> Self {
        self.seed = Some(seed);
        self
    }

    pub fn with_references(mut self, references: Vec<ReferenceImage>) -> Self {
        self.references = references;
        self
    }
}

/// One unified video request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoRequest {
    pub model: Option<String>,
    pub prompt: String,
    pub image_url: Option<String>,
    pub aspect_ratio: Option<String>,
    pub resolution: Option<String>,
    pub duration: Option<u32>,
    pub seed: Option<i64>,
    pub negative_prompt: Option<String>,
    pub audio: Option<bool>,
}

impl VideoRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            model: None,
            prompt: prompt.into(),
            image_url: None,
            aspect_ratio: None,
            resolution: None,
            duration: None,
            seed: None,
            negative_prompt: None,
            audio: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_image(mut self, image_url: impl Into<String>) -> Self {
        self.image_url = Some(image_url.into());
        self
    }

    pub fn with_duration(mut self, duration: u32) -> Self {
        self.duration = Some(duration);
        self
    }

    pub fn with_aspect(mut self, aspect: impl Into<String>) -> Self {
        self.aspect_ratio = Some(aspect.into());
        self
    }

    pub fn with_resolution(mut self, resolution: impl Into<String>) -> Self {
        self.resolution = Some(resolution.into());
        self
    }
}

/// Traceability record attached to every artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub provider: String,
    pub model: String,
    pub prompt: String,
    pub seed: Option<i64>,
    pub request_id: String,
    pub created_at: String,
}

/// A parsed, cap-checked generated image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub seed: Option<i64>,
    pub revised_prompt: Option<String>,
    pub provenance: Provenance,
}

/// A parsed, cap-checked generated video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedVideo {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub provenance: Provenance,
}

/// One persistent video job returned by [`MediaClient::submit_video`].
#[derive(Clone, Debug)]
pub struct VideoJob {
    pub request_id: String,
    pub model: String,
    pub status_url: String,
    pub response_url: String,
    pub provenance: Provenance,
    deadline: Instant,
    next_poll_at: Instant,
    delay: Duration,
}

impl VideoJob {
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn next_poll_in(&self) -> Duration {
        self.next_poll_at.saturating_duration_since(Instant::now())
    }

    pub fn backoff(&self) -> Duration {
        self.delay
    }

    /// Force the next poll to be due immediately (tests and manual driving).
    pub fn make_ready(&mut self) {
        self.next_poll_at = Instant::now();
    }
}

/// Poll result for a video job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoPoll {
    Pending { retry_in: Duration },
    Completed(GeneratedVideo),
    Failed { reason: String },
}

/// Caps and timings for one client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCaps {
    pub max_image_bytes: usize,
    pub max_video_bytes: usize,
    pub max_request_bytes: usize,
    pub max_reference_bytes: usize,
    pub max_total_reference_bytes: usize,
    pub allowed_image_mimes: Vec<String>,
    pub allowed_video_mimes: Vec<String>,
    pub timeout: Duration,
    pub image_deadline: Duration,
    pub video_deadline: Duration,
    pub poll_interval: Duration,
    pub poll_max: Duration,
}

impl Default for MediaCaps {
    fn default() -> Self {
        Self {
            max_image_bytes: MAX_IMAGE_BYTES,
            max_video_bytes: MAX_VIDEO_BYTES,
            max_request_bytes: MAX_REQUEST_BYTES,
            max_reference_bytes: MAX_REFERENCE_BYTES,
            max_total_reference_bytes: MAX_TOTAL_REFERENCE_BYTES,
            allowed_image_mimes: IMAGE_MIMES.iter().map(|mime| (*mime).to_owned()).collect(),
            allowed_video_mimes: VIDEO_MIMES.iter().map(|mime| (*mime).to_owned()).collect(),
            timeout: DEFAULT_TIMEOUT,
            image_deadline: DEFAULT_IMAGE_DEADLINE,
            video_deadline: DEFAULT_VIDEO_DEADLINE,
            poll_interval: DEFAULT_POLL_INTERVAL,
            poll_max: DEFAULT_POLL_MAX,
        }
    }
}

/// The mailbox between unified requests and provider rail.
///
/// Production construction ([`Self::new`]) refuses loopback/private targets.
/// [`Self::for_fixtures`] is the explicit test seam (same shape as
/// `WebProviderConfig::for_fixtures`); it is the only way to point this client
/// at a loopback fixture server.
#[derive(Clone, Debug)]
pub struct MediaClient {
    tls: Option<TlsClient>,
    caps: MediaCaps,
    allow_loopback: bool,
    base_url_overrides: BTreeMap<String, String>,
}

impl Default for MediaClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaClient {
    pub fn new() -> Self {
        Self {
            tls: None,
            caps: MediaCaps::default(),
            allow_loopback: false,
            base_url_overrides: BTreeMap::new(),
        }
    }

    /// Deterministic loopback-fixture mode. Never use in production.
    pub fn for_fixtures() -> Self {
        Self {
            tls: None,
            caps: MediaCaps::default(),
            allow_loopback: true,
            base_url_overrides: BTreeMap::new(),
        }
    }

    pub fn with_caps(mut self, caps: MediaCaps) -> Self {
        self.caps = caps;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.caps.timeout = timeout;
        self
    }

    /// Pin TLS roots (PEM) for HTTPS fixture or private-gateway tests.
    pub fn with_tls_roots_pem(mut self, pem: impl Into<String>) -> Self {
        if let Ok(client) = TlsClient::from_pem_roots(pem.into().as_bytes()) {
            self.tls = Some(client);
        }
        self
    }

    /// Override a catalog row's base URL (gateways and fixture servers).
    pub fn with_base_url(mut self, provider: &str, base_url: impl Into<String>) -> Self {
        self.base_url_overrides.insert(
            provider.to_owned(),
            base_url.into().trim_end_matches('/').to_owned(),
        );
        self
    }

    pub fn caps(&self) -> &MediaCaps {
        &self.caps
    }

    fn base_url(&self, provider_id: &str, credential: &ProviderCredential) -> String {
        self.base_url_overrides
            .get(provider_id)
            .cloned()
            .filter(|value| !value.is_empty())
            .or_else(|| Some(credential.base_url.clone()).filter(|value| !value.is_empty()))
            .unwrap_or_default()
    }

    // -- Image ------------------------------------------------------------

    /// Build, submit and parse one image generation (or edit) request.
    pub fn generate_image(
        &self,
        provider: &ImageProvider,
        credential: &ProviderCredential,
        request: &ImageRequest,
    ) -> Result<GeneratedImage, MediaError> {
        if provider.schema == SchemaFamily::PortalChatCompletions {
            return Err(MediaError::UnsupportedSchema {
                provider: provider.id.to_owned(),
                schema: provider.schema.as_str(),
            });
        }
        let prompt = prompt_text(&request.prompt)?;
        let model_id = request.model.as_deref().unwrap_or(provider.default_model);
        let model = provider
            .model(model_id)
            .ok_or_else(|| MediaError::ModelNotFound {
                provider: provider.id.to_owned(),
                model: model_id.to_owned(),
            })?;
        let references = self.validate_references(provider.id, model, &request.references)?;
        let base_url = self.base_url(provider.id, credential);
        if base_url.is_empty() {
            return Err(MediaError::InvalidRequest(format!(
                "provider '{}' has no base URL; configure the managed gateway or pass one",
                provider.id
            )));
        }

        match provider.schema {
            SchemaFamily::FalQueue => self.generate_fal_image(
                provider,
                credential,
                model,
                &base_url,
                prompt,
                request,
                &references,
            ),
            SchemaFamily::OpenAiGenerations => self.generate_openai_image(
                provider,
                credential,
                model,
                &base_url,
                prompt,
                request,
                &references,
            ),
            SchemaFamily::PortalChatCompletions => unreachable!("refused above"),
        }
    }

    fn generate_openai_image(
        &self,
        provider: &ImageProvider,
        credential: &ProviderCredential,
        model: &'static ImageModel,
        base_url: &str,
        prompt: &str,
        request: &ImageRequest,
        references: &[String],
    ) -> Result<GeneratedImage, MediaError> {
        let (endpoint, body) =
            openai_image_body(model, prompt, request.aspect, request.seed, references)?;
        let url = join_url(base_url, endpoint);
        let reply = self.send_json(
            "POST",
            &url,
            provider.auth,
            credential,
            Some(local_request_id()),
            &body,
        )?;
        self.ensure_success(credential, &reply)?;
        let parsed = parse_openai_image(&reply.body)?;
        let header_request_id = reply
            .header("x-request-id")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let raw = self.fetch_or_decode(credential, parsed)?;
        let request_id = raw
            .request_id
            .clone()
            .or(header_request_id)
            .unwrap_or_else(local_request_id);
        finish_image(
            &self.caps,
            raw,
            Provenance {
                provider: provider.id.to_owned(),
                model: model.id.to_owned(),
                prompt: prompt.to_owned(),
                seed: request.seed,
                request_id,
                created_at: now_rfc3339(),
            },
        )
    }

    fn generate_fal_image(
        &self,
        provider: &ImageProvider,
        credential: &ProviderCredential,
        model: &'static ImageModel,
        base_url: &str,
        prompt: &str,
        request: &ImageRequest,
        references: &[String],
    ) -> Result<GeneratedImage, MediaError> {
        let (endpoint, body) =
            fal_image_body(model, prompt, request.aspect, request.seed, references)?;
        let url = join_url(base_url, endpoint);
        let reply = self.send_json(
            "POST",
            &url,
            provider.auth,
            credential,
            Some(local_request_id()),
            &body,
        )?;
        self.ensure_success(credential, &reply)?;
        let submit = parse_fal_submit(&reply.body)?;
        let request_id = submit.request_id;
        let deadline = Instant::now() + self.caps.image_deadline;
        let result_url = self.await_queue(
            provider.auth,
            credential,
            &submit.status_url,
            &submit.response_url,
            submit.completed,
            deadline,
        )?;
        let result = self.get_json(provider.auth, credential, &result_url)?;
        let parsed = parse_fal_image_result(&result)?;
        let raw = self.fetch_or_decode(credential, parsed)?;
        let seed = raw.seed.or(request.seed);
        finish_image(
            &self.caps,
            raw,
            Provenance {
                provider: provider.id.to_owned(),
                model: model.id.to_owned(),
                prompt: prompt.to_owned(),
                seed,
                request_id,
                created_at: now_rfc3339(),
            },
        )
    }

    fn await_queue(
        &self,
        auth_scheme: AuthScheme,
        credential: &ProviderCredential,
        status_url: &str,
        response_url: &str,
        already_completed: bool,
        deadline: Instant,
    ) -> Result<String, MediaError> {
        if already_completed {
            return Ok(response_url.to_owned());
        }
        let mut next_poll = Instant::now();
        let mut delay = self.caps.poll_interval;
        loop {
            self.wait_for_poll(&mut next_poll, &mut delay, deadline)?;
            let status = self.get_json(auth_scheme, credential, status_url)?;
            match queue_status(&status)? {
                QueueStatus::Pending => continue,
                QueueStatus::Completed => return Ok(response_url.to_owned()),
                QueueStatus::Failed(reason) => {
                    return Err(MediaError::JobFailed(redact(&reason, &credential.key)))
                }
            }
        }
    }

    fn wait_for_poll(
        &self,
        next_poll: &mut Instant,
        delay: &mut Duration,
        deadline: Instant,
    ) -> Result<(), MediaError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(MediaError::DeadlineExceeded);
        }
        if *next_poll > now {
            let wait = (*next_poll - now).min(deadline.saturating_duration_since(now));
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        if Instant::now() >= deadline {
            return Err(MediaError::DeadlineExceeded);
        }
        *next_poll = Instant::now() + *delay;
        let doubled = delay.checked_mul(2).unwrap_or(self.caps.poll_max);
        *delay = doubled.min(self.caps.poll_max);
        Ok(())
    }

    fn validate_references(
        &self,
        provider_id: &str,
        model: &'static ImageModel,
        references: &[ReferenceImage],
    ) -> Result<Vec<String>, MediaError> {
        if references.is_empty() {
            return Ok(Vec::new());
        }
        if model.edit_endpoint.is_none() || model.max_reference_images == 0 {
            return Err(MediaError::ModelCannotEdit {
                provider: provider_id.to_owned(),
                model: model.id.to_owned(),
            });
        }
        if references.len() > model.max_reference_images {
            return Err(MediaError::TooManyReferenceImages {
                limit: model.max_reference_images,
                got: references.len(),
            });
        }
        let mut total = 0usize;
        let mut urls = Vec::with_capacity(references.len());
        for reference in references {
            let mime = reference.mime();
            if !self
                .caps
                .allowed_image_mimes
                .iter()
                .any(|allowed| allowed == mime)
            {
                return Err(MediaError::UnsupportedMime {
                    mime: mime.to_owned(),
                    allowed: self.caps.allowed_image_mimes.clone(),
                });
            }
            if reference.bytes().len() > self.caps.max_reference_bytes {
                return Err(MediaError::OversizedReference {
                    limit: self.caps.max_reference_bytes,
                    got: reference.bytes().len(),
                });
            }
            total += reference.bytes().len();
            if total > self.caps.max_total_reference_bytes {
                return Err(MediaError::OversizedReferenceTotal {
                    limit: self.caps.max_total_reference_bytes,
                    got: total,
                });
            }
            urls.push(reference.data_url());
        }
        Ok(urls)
    }

    // -- Video ------------------------------------------------------------

    /// Submit one video job. Unknown ids are a typed [`MediaError::NotVideoModel`].
    pub fn submit_video(
        &self,
        provider: &VideoProvider,
        credential: &ProviderCredential,
        request: &VideoRequest,
    ) -> Result<VideoJob, MediaError> {
        if provider.schema != SchemaFamily::FalQueue {
            return Err(MediaError::UnsupportedSchema {
                provider: provider.id.to_owned(),
                schema: provider.schema.as_str(),
            });
        }
        let prompt = prompt_text(&request.prompt)?;
        let model_id = request.model.as_deref().unwrap_or(provider.default_model);
        let model = provider
            .model(model_id)
            .ok_or_else(|| MediaError::NotVideoModel {
                model: model_id.to_owned(),
            })?;
        let base_url = self.base_url(provider.id, credential);
        if base_url.is_empty() {
            return Err(MediaError::InvalidRequest(format!(
                "provider '{}' has no base URL; configure the managed gateway or pass one",
                provider.id
            )));
        }
        let (endpoint, body) = fal_video_body(model, prompt, request)?;
        let url = join_url(&base_url, endpoint);
        let reply = self.send_json(
            "POST",
            &url,
            provider.auth,
            credential,
            Some(local_request_id()),
            &body,
        )?;
        self.ensure_success(credential, &reply)?;
        let submit = parse_fal_submit(&reply.body)?;
        let created_at = now_rfc3339();
        let now = Instant::now();
        Ok(VideoJob {
            request_id: submit.request_id.clone(),
            model: model.id.to_owned(),
            status_url: submit.status_url,
            response_url: submit.response_url,
            provenance: Provenance {
                provider: provider.id.to_owned(),
                model: model.id.to_owned(),
                prompt: prompt.to_owned(),
                seed: request.seed,
                request_id: submit.request_id,
                created_at,
            },
            deadline: now + self.caps.video_deadline,
            next_poll_at: now,
            delay: self.caps.poll_interval,
        })
    }

    /// Poll one video job. Pending polls obey the bounded backoff; an expired
    /// deadline is [`MediaError::DeadlineExceeded`]; a provider failure is
    /// [`VideoPoll::Failed`] (not an error) so callers can report the reason.
    pub fn poll_video(
        &self,
        provider: &VideoProvider,
        credential: &ProviderCredential,
        job: &mut VideoJob,
    ) -> Result<VideoPoll, MediaError> {
        let now = Instant::now();
        if now >= job.deadline {
            return Err(MediaError::DeadlineExceeded);
        }
        if now < job.next_poll_at {
            return Ok(VideoPoll::Pending {
                retry_in: job.next_poll_in(),
            });
        }
        let status = self.get_json(provider.auth, credential, &job.status_url)?;
        let next = Instant::now() + job.delay;
        let doubled = job.delay.checked_mul(2).unwrap_or(self.caps.poll_max);
        job.delay = doubled.min(self.caps.poll_max);
        job.next_poll_at = next;
        match queue_status(&status)? {
            QueueStatus::Pending => Ok(VideoPoll::Pending {
                retry_in: job.next_poll_in(),
            }),
            QueueStatus::Failed(reason) => Ok(VideoPoll::Failed {
                reason: redact(&reason, &credential.key),
            }),
            QueueStatus::Completed => {
                let result = self.get_json(provider.auth, credential, &job.response_url)?;
                let parsed = parse_fal_video_result(&result)?;
                let bytes = self.download(credential, &parsed.url, "video/*")?;
                let mime = self.finish_video_mime(credential, &bytes, parsed.mime.as_deref())?;
                Ok(VideoPoll::Completed(GeneratedVideo {
                    bytes,
                    mime,
                    provenance: job.provenance.clone(),
                }))
            }
        }
    }

    /// Submit and block until the job completes, fails or its deadline expires.
    pub fn wait_video(
        &self,
        provider: &VideoProvider,
        credential: &ProviderCredential,
        job: &mut VideoJob,
    ) -> Result<GeneratedVideo, MediaError> {
        loop {
            match self.poll_video(provider, credential, job)? {
                VideoPoll::Pending { retry_in } => {
                    if !retry_in.is_zero() {
                        let remaining = job.deadline.saturating_duration_since(Instant::now());
                        std::thread::sleep(retry_in.min(remaining));
                    }
                }
                VideoPoll::Completed(video) => return Ok(video),
                VideoPoll::Failed { reason } => return Err(MediaError::JobFailed(reason)),
            }
        }
    }

    // Result decode helpers

    fn get_json(
        &self,
        auth_scheme: AuthScheme,
        credential: &ProviderCredential,
        url: &str,
    ) -> Result<Value, MediaError> {
        let reply = self.request(
            "GET",
            url,
            Some((auth_scheme, credential)),
            None,
            None,
            MAX_JSON_BYTES,
            "application/json",
        )?;
        self.ensure_success(credential, &reply)?;
        serde_json::from_slice(&reply.body)
            .map_err(|_| MediaError::MalformedResponse("expected a JSON object".to_owned()))
    }

    fn fetch_or_decode(
        &self,
        credential: &ProviderCredential,
        parsed: RawImage,
    ) -> Result<RawImage, MediaError> {
        let Some(url) = parsed.url.clone() else {
            return Ok(parsed);
        };
        let bytes = self.download(credential, &url, "image/*")?;
        Ok(RawImage {
            bytes: Some(bytes),
            url: None,
            ..parsed
        })
    }

    fn download(
        &self,
        credential: &ProviderCredential,
        url: &str,
        accept: &str,
    ) -> Result<Vec<u8>, MediaError> {
        // Result URLs are CDN links: never send the provider credential to
        // them (a third-party host would receive the key).
        let max = if accept.starts_with("video/") {
            self.caps.max_video_bytes
        } else {
            self.caps.max_image_bytes
        };
        let reply = self.request("GET", url, None, None, None, max, accept)?;
        self.ensure_success(credential, &reply)?;
        if reply.body.len() > max {
            return Err(MediaError::OversizedResponse { limit: max });
        }
        Ok(reply.body)
    }

    fn finish_video_mime(
        &self,
        credential: &ProviderCredential,
        bytes: &[u8],
        declared: Option<&str>,
    ) -> Result<String, MediaError> {
        let sniffed = sniff_video_mime(bytes);
        let mime = match (declared.map(normalize_mime), sniffed) {
            (Some(declared), Some(sniffed))
                if declared != sniffed && declared != "application/octet-stream" =>
            {
                return Err(MediaError::MalformedResponse(redact(
                    &format!(
                        "video content-type '{declared}' does not match the bytes ('{sniffed}')"
                    ),
                    &credential.key,
                )));
            }
            (Some(declared), _)
                if !declared.is_empty() && declared != "application/octet-stream" =>
            {
                declared
            }
            (_, Some(sniffed)) => sniffed.to_owned(),
            _ => {
                return Err(MediaError::UnsupportedMedia(
                    "bytes are not a supported video container".to_owned(),
                ))
            }
        };
        if !self
            .caps
            .allowed_video_mimes
            .iter()
            .any(|allowed| *allowed == mime)
        {
            return Err(MediaError::UnsupportedMime {
                mime,
                allowed: self.caps.allowed_video_mimes.clone(),
            });
        }
        Ok(mime)
    }

    // -- HTTP -------------------------------------------------------------

    fn send_json(
        &self,
        method: &str,
        url: &str,
        auth_scheme: AuthScheme,
        credential: &ProviderCredential,
        idempotency_key: Option<String>,
        body: &Value,
    ) -> Result<HttpReply, MediaError> {
        let bytes = serde_json::to_vec(body)
            .map_err(|error| MediaError::InvalidRequest(format!("request JSON: {error}")))?;
        if bytes.len() > self.caps.max_request_bytes {
            return Err(MediaError::OversizedRequest {
                limit: self.caps.max_request_bytes,
                got: bytes.len(),
            });
        }
        // Base64 image payloads expand by ~4/3; size the JSON cap from the
        // image cap so the configured media limit is the one that fires.
        let json_cap = self
            .caps
            .max_image_bytes
            .saturating_mul(4)
            .div_ceil(3)
            .saturating_add(64 * 1024)
            .max(MAX_JSON_BYTES);
        self.request(
            method,
            url,
            Some((auth_scheme, credential)),
            idempotency_key.as_deref(),
            Some(&bytes),
            json_cap,
            "application/json",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn request(
        &self,
        method: &str,
        url: &str,
        auth: Option<(AuthScheme, &ProviderCredential)>,
        idempotency_key: Option<&str>,
        body: Option<&[u8]>,
        max_body_bytes: usize,
        accept: &str,
    ) -> Result<HttpReply, MediaError> {
        let parsed = ParsedUrl::parse(url)?;
        let addresses = resolve_checked(&parsed, self.allow_loopback)?;
        let timeout = self.caps.timeout;
        let mut stream = None;
        let mut last_error = None;
        for address in &addresses {
            match TcpStream::connect_timeout(address, timeout) {
                Ok(connected) => {
                    stream = Some(connected);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = stream.ok_or_else(|| {
            MediaError::Transport(format!(
                "cannot connect to {}: {}",
                parsed.host,
                last_error
                    .map(|error| error.kind().to_string())
                    .unwrap_or_else(|| "no address".to_owned())
            ))
        })?;
        let secure = parsed.scheme == "https";
        let mut stream =
            HttpStream::establish(secure, tcp, &parsed.host, timeout, self.tls.as_ref())
                .map_err(|error| MediaError::Transport(error.to_string()))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| io_media("read timeout setup", &error))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|error| io_media("write timeout setup", &error))?;

        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs-media/1.0.3\r\n\
             Accept: {accept}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
            parsed.target,
            parsed.host_header()
        );
        if let Some((scheme, credential)) = auth {
            let (name, value) = credential.auth_header(scheme);
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if let Some(key) = idempotency_key {
            head.push_str(&format!("x-idempotency-key: {key}\r\n"));
        }
        if let Some(body) = body {
            head.push_str("Content-Type: application/json\r\n");
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .map_err(|error| io_media("request write", &error))?;
        if let Some(body) = body {
            stream
                .write_all(body)
                .map_err(|error| io_media("request write", &error))?;
        }
        stream
            .flush()
            .map_err(|error| io_media("request write", &error))?;

        let mut reader = BufReader::with_capacity(16 * 1024, stream);
        let (status, headers) = read_status_and_headers(&mut reader)?;
        let body = read_body(&mut reader, &headers, max_body_bytes)?;
        Ok(HttpReply {
            status,
            headers,
            body,
        })
    }

    fn ensure_success(
        &self,
        credential: &ProviderCredential,
        reply: &HttpReply,
    ) -> Result<(), MediaError> {
        if (200..300).contains(&reply.status) {
            Ok(())
        } else if (300..400).contains(&reply.status) {
            Err(MediaError::UnexpectedRedirect {
                status: reply.status,
            })
        } else {
            Err(MediaError::HttpStatus {
                status: reply.status,
                detail: redact(&error_detail(&reply.body), &credential.key),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Payload builders
// ---------------------------------------------------------------------------

fn prompt_text(prompt: &str) -> Result<&str, MediaError> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(MediaError::InvalidRequest(
            "prompt is required and must be a non-empty string".to_owned(),
        ));
    }
    Ok(trimmed)
}

fn fal_image_body(
    model: &'static ImageModel,
    prompt: &str,
    aspect: AspectRatio,
    seed: Option<i64>,
    references: &[String],
) -> Result<(&'static str, Value), MediaError> {
    let edit = !references.is_empty();
    let supports = if edit {
        model.edit_supports
    } else {
        model.supports
    };
    let endpoint = if edit {
        model
            .edit_endpoint
            .ok_or_else(|| MediaError::ModelCannotEdit {
                provider: "fal".to_owned(),
                model: model.id.to_owned(),
            })?
    } else {
        model.endpoint
    };
    let mut payload = Map::new();
    for (key, value) in model.defaults {
        payload.insert((*key).to_owned(), value.json());
    }
    payload.insert("prompt".to_owned(), json!(prompt));
    let mut required: Vec<&str> = vec!["prompt"];
    let size_key = model.size_style.key();
    if !edit || supports.contains(&size_key) {
        let size = model.size_for(aspect).ok_or_else(|| {
            MediaError::InvalidRequest(format!(
                "model '{}' has no size mapping for aspect '{}'",
                model.id,
                aspect.key()
            ))
        })?;
        payload.insert(size_key.to_owned(), size.json());
    }
    if let Some(seed) = seed {
        payload.insert("seed".to_owned(), json!(seed));
    }
    if edit {
        match model.reference_field {
            ReferenceField::ImageUrls => {
                payload.insert("image_urls".to_owned(), json!(references));
                required.push("image_urls");
            }
            ReferenceField::ImageUrl => {
                payload.insert("image_url".to_owned(), json!(references[0]));
                required.push("image_url");
            }
            other => {
                let message = format!(
                    "model '{}' declares reference field {other:?}, which the fal family does not send",
                    model.id
                );
                return Err(MediaError::InvalidRequest(message));
            }
        }
    }
    Ok((
        endpoint,
        Value::Object(filter_payload(payload, supports, &required)),
    ))
}

fn openai_image_body(
    model: &'static ImageModel,
    prompt: &str,
    aspect: AspectRatio,
    seed: Option<i64>,
    references: &[String],
) -> Result<(&'static str, Value), MediaError> {
    let edit = !references.is_empty();
    let supports = if edit {
        model.edit_supports
    } else {
        model.supports
    };
    let endpoint = if edit {
        model
            .edit_endpoint
            .ok_or_else(|| MediaError::ModelCannotEdit {
                provider: "openai-style".to_owned(),
                model: model.id.to_owned(),
            })?
    } else {
        model.endpoint
    };
    let mut payload = Map::new();
    for (key, value) in model.defaults {
        payload.insert((*key).to_owned(), value.json());
    }
    payload.insert("model".to_owned(), json!(model.api_model));
    payload.insert("prompt".to_owned(), json!(prompt));
    let mut required: Vec<&str> = vec!["model", "prompt"];
    let size_key = model.size_style.key();
    if supports.contains(&size_key) {
        let size = model.size_for(aspect).ok_or_else(|| {
            MediaError::InvalidRequest(format!(
                "model '{}' has no size mapping for aspect '{}'",
                model.id,
                aspect.key()
            ))
        })?;
        payload.insert(size_key.to_owned(), size.json());
    }
    if seed.is_some() && supports.contains(&"seed") {
        payload.insert("seed".to_owned(), json!(seed));
    }
    if edit {
        match model.reference_field {
            ReferenceField::XaiImages => {
                let fields: Vec<Value> = references
                    .iter()
                    .map(|url| json!({ "url": url, "type": "image_url" }))
                    .collect();
                if fields.len() == 1 {
                    payload.insert("image".to_owned(), fields[0].clone());
                    required.push("image");
                } else {
                    payload.insert("images".to_owned(), Value::Array(fields));
                    required.push("images");
                }
            }
            ReferenceField::InputReferences => {
                let fields: Vec<Value> = references
                    .iter()
                    .map(|url| json!({ "type": "image_url", "image_url": { "url": url } }))
                    .collect();
                payload.insert("input_references".to_owned(), Value::Array(fields));
                required.push("input_references");
            }
            other => {
                let message = format!(
                    "model '{}' declares reference field {other:?}, which the OpenAI-style family does not send",
                    model.id
                );
                return Err(MediaError::InvalidRequest(message));
            }
        }
    }
    Ok((
        endpoint,
        Value::Object(filter_payload(payload, supports, &required)),
    ))
}

fn filter_payload(
    payload: Map<String, Value>,
    supports: &[&str],
    required: &[&str],
) -> Map<String, Value> {
    payload
        .into_iter()
        .filter(|(key, _)| supports.contains(&key.as_str()) || required.contains(&key.as_str()))
        .collect()
}

fn fal_video_body(
    model: &'static VideoModel,
    prompt: &str,
    request: &VideoRequest,
) -> Result<(&'static str, Value), MediaError> {
    let edit = request.image_url.is_some();
    let endpoint = if edit {
        if model.image_endpoint.is_empty() {
            return Err(MediaError::InvalidRequest(format!(
                "model '{}' cannot animate an input image",
                model.id
            )));
        }
        model.image_endpoint
    } else {
        model.text_endpoint
    };
    let mut payload = Map::new();
    let mut required: Vec<&str> = vec!["prompt"];
    payload.insert("prompt".to_owned(), json!(prompt));
    if let Some(image) = &request.image_url {
        let key = model.image_param_key;
        payload.insert(key.to_owned(), json!(image));
        required.push(key);
    }
    if let Some(duration) = request.duration {
        let clamped = match model.durations {
            Some((min, max)) => duration.clamp(min, max),
            None => duration,
        };
        let value = if model.duration_int {
            json!(clamped)
        } else {
            json!(format!("{clamped}{}", model.duration_suffix))
        };
        payload.insert("duration".to_owned(), value);
    }
    if let Some(aspect) = &request.aspect_ratio {
        if model.aspect_ratios.contains(&aspect.as_str()) {
            payload.insert("aspect_ratio".to_owned(), json!(aspect));
        }
    }
    if let Some(resolution) = &request.resolution {
        if model.resolutions.contains(&resolution.as_str()) {
            payload.insert("resolution".to_owned(), json!(resolution));
        }
    }
    if let Some(seed) = request.seed {
        payload.insert("seed".to_owned(), json!(seed));
    }
    if let Some(negative) = &request.negative_prompt {
        payload.insert("negative_prompt".to_owned(), json!(negative));
    }
    if let Some(audio) = request.audio {
        payload.insert(model.audio_key.to_owned(), json!(audio));
    }
    Ok((
        endpoint,
        Value::Object(filter_payload(payload, model.supports, &required)),
    ))
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

struct ParsedFalSubmit {
    request_id: String,
    status_url: String,
    response_url: String,
    completed: bool,
}

fn parse_fal_submit(body: &[u8]) -> Result<ParsedFalSubmit, MediaError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| MediaError::MalformedResponse("queue submit is not JSON".to_owned()))?;
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| MediaError::MalformedResponse("queue submit has no request_id".to_owned()))?
        .to_owned();
    let status_url = value
        .get("status_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| MediaError::MalformedResponse("queue submit has no status_url".to_owned()))?
        .to_owned();
    let response_url = value
        .get("response_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            MediaError::MalformedResponse("queue submit has no response_url".to_owned())
        })?
        .to_owned();
    let completed = value
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("COMPLETED"));
    Ok(ParsedFalSubmit {
        request_id,
        status_url,
        response_url,
        completed,
    })
}

enum QueueStatus {
    Pending,
    Completed,
    Failed(String),
}

fn queue_status(value: &Value) -> Result<QueueStatus, MediaError> {
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    match status.to_ascii_uppercase().as_str() {
        "IN_QUEUE" | "IN_PROGRESS" | "PENDING" | "QUEUED" => Ok(QueueStatus::Pending),
        "COMPLETED" | "SUCCESS" | "SUCCEEDED" => Ok(QueueStatus::Completed),
        "FAILED" | "ERROR" | "CANCELLED" => Ok(QueueStatus::Failed(job_failure_reason(value))),
        "" => Err(MediaError::MalformedResponse(
            "queue status response has no status".to_owned(),
        )),
        other => Ok(QueueStatus::Failed(format!(
            "provider reported status '{other}'"
        ))),
    }
}

fn job_failure_reason(value: &Value) -> String {
    let detail = value
        .get("error")
        .or_else(|| value.get("detail"))
        .or_else(|| value.get("message"));
    match detail {
        Some(Value::String(message)) => truncate(message.trim(), MAX_ERROR_DETAIL_CHARS),
        Some(Value::Object(object)) => object
            .get("message")
            .and_then(Value::as_str)
            .map(|message| truncate(message.trim(), MAX_ERROR_DETAIL_CHARS))
            .unwrap_or_else(|| truncate(&Value::Object(object.clone()).to_string(), 200)),
        Some(other) => truncate(&other.to_string(), MAX_ERROR_DETAIL_CHARS),
        None => "the provider reported failure without a reason".to_owned(),
    }
}

struct RawImage {
    bytes: Option<Vec<u8>>,
    url: Option<String>,
    mime: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    seed: Option<i64>,
    revised_prompt: Option<String>,
    request_id: Option<String>,
}

fn parse_openai_image(body: &[u8]) -> Result<RawImage, MediaError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| MediaError::MalformedResponse("image response is not JSON".to_owned()))?;
    let first = value
        .get("data")
        .and_then(Value::as_array)
        .and_then(|data| data.first())
        .ok_or_else(|| MediaError::MalformedResponse("image response has no data[0]".to_owned()))?;
    let revised_prompt = first
        .get("revised_prompt")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mime = first
        .get("media_type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(encoded) = first.get("b64_json").and_then(Value::as_str) {
        if (encoded.len() * 3) / 4 > MAX_IMAGE_BYTES {
            return Err(MediaError::OversizedResponse {
                limit: MAX_IMAGE_BYTES,
            });
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|_| {
                MediaError::MalformedResponse("b64_json is not valid base64".to_owned())
            })?;
        return Ok(RawImage {
            bytes: Some(bytes),
            url: None,
            mime,
            width: first.get("width").and_then(Value::as_u64).map(|v| v as u32),
            height: first
                .get("height")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            seed: value.get("seed").and_then(Value::as_i64),
            revised_prompt,
            request_id: None,
        });
    }
    if let Some(url) = first.get("url").and_then(Value::as_str) {
        return Ok(RawImage {
            bytes: None,
            url: Some(url.to_owned()),
            mime,
            width: first.get("width").and_then(Value::as_u64).map(|v| v as u32),
            height: first
                .get("height")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            seed: value.get("seed").and_then(Value::as_i64),
            revised_prompt,
            request_id: None,
        });
    }
    Err(MediaError::MalformedResponse(
        "image response carries neither b64_json nor url".to_owned(),
    ))
}

fn parse_fal_image_result(body: &Value) -> Result<RawImage, MediaError> {
    let image = body
        .get("images")
        .and_then(Value::as_array)
        .and_then(|images| images.first())
        .or_else(|| body.get("image"))
        .ok_or_else(|| MediaError::MalformedResponse("fal result has no images[0]".to_owned()))?;
    let url = image
        .get("url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| MediaError::MalformedResponse("fal image has no url".to_owned()))?;
    Ok(RawImage {
        bytes: None,
        url: Some(url.to_owned()),
        mime: image
            .get("content_type")
            .or_else(|| image.get("mime_type"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        width: image.get("width").and_then(Value::as_u64).map(|v| v as u32),
        height: image
            .get("height")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        seed: body
            .get("seed")
            .and_then(Value::as_i64)
            .or_else(|| image.get("seed").and_then(Value::as_i64)),
        revised_prompt: body
            .get("revised_prompt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        request_id: body
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn finish_image(
    caps: &MediaCaps,
    raw: RawImage,
    provenance: Provenance,
) -> Result<GeneratedImage, MediaError> {
    let bytes = raw
        .bytes
        .ok_or_else(|| MediaError::MalformedResponse("image bytes were not resolved".to_owned()))?;
    if bytes.len() > caps.max_image_bytes {
        return Err(MediaError::OversizedResponse {
            limit: caps.max_image_bytes,
        });
    }
    let sniffed = sniff_image_mime(&bytes).ok_or_else(|| {
        MediaError::UnsupportedMedia("bytes are not a supported image container".to_owned())
    })?;
    if let Some(declared) = raw.mime.as_deref().map(normalize_mime) {
        if !declared.is_empty() && declared != "application/octet-stream" && declared != sniffed {
            return Err(MediaError::MalformedResponse(format!(
                "image content-type '{declared}' does not match the bytes ('{sniffed}')"
            )));
        }
    }
    if !caps.allowed_image_mimes.iter().any(|mime| mime == sniffed) {
        return Err(MediaError::UnsupportedMime {
            mime: sniffed.to_owned(),
            allowed: caps.allowed_image_mimes.clone(),
        });
    }
    let (width, height) = image_dimensions(&bytes, sniffed)
        .or(match (raw.width, raw.height) {
            (Some(width), Some(height)) => Some((width, height)),
            _ => None,
        })
        .ok_or_else(|| {
            MediaError::MalformedResponse("image dimensions could not be read".to_owned())
        })?;
    Ok(GeneratedImage {
        bytes,
        mime: sniffed.to_owned(),
        width,
        height,
        seed: raw.seed,
        revised_prompt: raw.revised_prompt,
        provenance,
    })
}

struct ParsedFalVideo {
    url: String,
    mime: Option<String>,
}

fn parse_fal_video_result(body: &Value) -> Result<ParsedFalVideo, MediaError> {
    let video = body.get("video").ok_or_else(|| {
        MediaError::MalformedResponse("fal video result has no video field".to_owned())
    })?;
    let (url, mime) = match video {
        Value::String(url) => (url.clone(), None),
        Value::Object(object) => {
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    MediaError::MalformedResponse("fal video object has no url".to_owned())
                })?
                .to_owned();
            let mime = object
                .get("content_type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (url, mime)
        }
        _ => {
            return Err(MediaError::MalformedResponse(
                "fal video field is not a URL".to_owned(),
            ))
        }
    };
    Ok(ParsedFalVideo { url, mime })
}

// ---------------------------------------------------------------------------
// Bounded HTTP/1.1 transport
// ---------------------------------------------------------------------------

struct HttpReply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

struct ParsedUrl {
    scheme: &'static str,
    host: String,
    port: u16,
    target: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<Self, MediaError> {
        let raw = raw.trim();
        let (scheme, rest) = if let Some(rest) = raw.strip_prefix("https://") {
            ("https", rest)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            ("http", rest)
        } else {
            return Err(MediaError::InvalidRequest(
                "endpoint must start with http:// or https://".to_owned(),
            ));
        };
        let rest = rest.split('#').next().unwrap_or(rest);
        let (authority, target) = match rest.find(['/', '?']) {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(MediaError::InvalidRequest(
                "endpoint authority is missing or contains userinfo".to_owned(),
            ));
        }
        let default_port = if scheme == "https" { 443 } else { 80 };
        let (host, port) = parse_authority(authority, default_port)?;
        let target = if target.starts_with('?') {
            format!("/{target}")
        } else if target.is_empty() {
            "/".to_owned()
        } else {
            target.to_owned()
        };
        Ok(Self {
            scheme,
            host,
            port,
            target,
        })
    }

    fn host_header(&self) -> String {
        let default_port = if self.scheme == "https" { 443 } else { 80 };
        if self.port == default_port {
            self.host.clone()
        } else if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16), MediaError> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped.find(']').ok_or_else(|| {
            MediaError::InvalidRequest("endpoint IPv6 authority is malformed".to_owned())
        })?;
        let host = &stripped[..close];
        let tail = &stripped[close + 1..];
        let port = match tail.strip_prefix(':') {
            Some(port) => parse_port(port)?,
            None if tail.is_empty() => default_port,
            None => {
                return Err(MediaError::InvalidRequest(
                    "endpoint authority is malformed".to_owned(),
                ))
            }
        };
        return Ok((host.to_ascii_lowercase(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            Ok((host.to_ascii_lowercase(), parse_port(port)?))
        }
        Some(_) => Err(MediaError::InvalidRequest(
            "endpoint authority is malformed".to_owned(),
        )),
        None => Ok((authority.to_ascii_lowercase(), default_port)),
    }
}

fn parse_port(port: &str) -> Result<u16, MediaError> {
    port.parse::<u16>()
        .map_err(|_| MediaError::InvalidRequest("endpoint port is malformed".to_owned()))
}

fn resolve_checked(
    parsed: &ParsedUrl,
    allow_loopback: bool,
) -> Result<Vec<SocketAddr>, MediaError> {
    let targets: Vec<SocketAddr> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|error| {
            MediaError::Transport(format!("cannot resolve {}: {}", parsed.host, error.kind()))
        })?
        .collect();
    if targets.is_empty() {
        return Err(MediaError::Transport(format!(
            "{} resolved to no addresses",
            parsed.host
        )));
    }
    if !allow_loopback {
        for target in &targets {
            if !is_public_address(target.ip()) {
                return Err(MediaError::UnsafeEndpoint(format!(
                    "{} resolves to a loopback/private address; fixture mode is required",
                    parsed.host
                )));
            }
        }
    }
    Ok(targets)
}

fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            let octets = ip.octets();
            let mapped = octets[..10].iter().all(|byte| *byte == 0)
                && octets[10] == 0xff
                && octets[11] == 0xff;
            if mapped {
                return is_public_v4(Ipv4Addr::new(
                    octets[12], octets[13], octets[14], octets[15],
                ));
            }
            let first = ip.segments()[0];
            let unique_local = (first & 0xfe00) == 0xfc00;
            let link_local = (first & 0xffc0) == 0xfe80;
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || unique_local
                || link_local)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast())
}

fn io_media(context: &str, error: &io::Error) -> MediaError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            MediaError::Timeout(context.to_owned())
        }
        other => MediaError::Transport(format!("{context}: {other}")),
    }
}

fn read_status_and_headers(
    reader: &mut impl BufRead,
) -> Result<(u16, BTreeMap<String, String>), MediaError> {
    let mut headers = BTreeMap::new();
    let mut total = 0usize;
    let mut status = None;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| io_media("response header read", &error))?;
        if read == 0 {
            return Err(MediaError::Transport(
                "response ended before headers completed".to_owned(),
            ));
        }
        total += read;
        if total > MAX_HEADER_BYTES {
            return Err(MediaError::MalformedResponse(
                "response headers exceed the size limit".to_owned(),
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if status.is_none() {
            let mut parts = trimmed.splitn(3, ' ');
            let _version = parts.next();
            let code = parts.next().ok_or_else(|| {
                MediaError::MalformedResponse("malformed HTTP status line".to_owned())
            })?;
            status = Some(code.parse::<u16>().map_err(|_| {
                MediaError::MalformedResponse("malformed HTTP status line".to_owned())
            })?);
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers
                .entry(name.trim().to_ascii_lowercase())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    Ok((
        status.ok_or_else(|| MediaError::MalformedResponse("missing HTTP status".to_owned()))?,
        headers,
    ))
}

fn read_body(
    reader: &mut impl BufRead,
    headers: &BTreeMap<String, String>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, MediaError> {
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        return read_chunked_body(reader, max_body_bytes);
    }
    if let Some(length) = headers
        .get("content-length")
        .and_then(|value| value.trim().parse::<usize>().ok())
    {
        if length > max_body_bytes {
            return Err(MediaError::OversizedResponse {
                limit: max_body_bytes,
            });
        }
    }
    let mut body = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| io_media("response body read", &error))?;
        if read == 0 {
            break;
        }
        if body.len() + read > max_body_bytes {
            return Err(MediaError::OversizedResponse {
                limit: max_body_bytes,
            });
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Ok(body)
}

fn read_chunked_body(
    reader: &mut impl BufRead,
    max_body_bytes: usize,
) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        let read = reader
            .read_line(&mut size_line)
            .map_err(|error| io_media("chunk size read", &error))?;
        if read == 0 {
            return Err(MediaError::Transport(
                "chunked response ended mid-body".to_owned(),
            ));
        }
        let size_text = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| MediaError::MalformedResponse("malformed chunked response".to_owned()))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let read = reader
                    .read_line(&mut trailer)
                    .map_err(|error| io_media("chunk trailer read", &error))?;
                if read == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        if body.len() + size > max_body_bytes {
            return Err(MediaError::OversizedResponse {
                limit: max_body_bytes,
            });
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| io_media("chunk read", &error))?;
        let mut terminator = [0u8; 2];
        reader
            .read_exact(&mut terminator)
            .map_err(|error| io_media("chunk terminator read", &error))?;
        if terminator != *b"\r\n" {
            return Err(MediaError::MalformedResponse(
                "malformed chunked response".to_owned(),
            ));
        }
    }
    Ok(body)
}

// ---------------------------------------------------------------------------
// Media sniffing, sizes, ids, redaction
// ---------------------------------------------------------------------------

fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn normalize_mime(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn sniff_video_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    None
}

fn image_dimensions(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
    match mime {
        "image/png" => {
            if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
                return None;
            }
            Some((
                u32::from_be_bytes(bytes[16..20].try_into().ok()?),
                u32::from_be_bytes(bytes[20..24].try_into().ok()?),
            ))
        }
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/gif" => {
            if bytes.len() < 10 {
                return None;
            }
            Some((
                u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32,
                u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32,
            ))
        }
        "image/webp" => webp_dimensions(bytes),
        _ => None,
    }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut index = 2usize;
    while index + 4 <= bytes.len() {
        if bytes[index] != 0xff {
            index += 1;
            continue;
        }
        let marker = bytes[index + 1];
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            index += 2;
            continue;
        }
        if marker == 0xd9 {
            return None;
        }
        let length = u16::from_be_bytes([bytes[index + 2], bytes[index + 3]]) as usize;
        if length < 2 || index + 2 + length > bytes.len() {
            return None;
        }
        if (0xc0..=0xcf).contains(&marker) && marker != 0xc4 && marker != 0xc8 && marker != 0xcc {
            let segment = &bytes[index + 2..index + 2 + length];
            if segment.len() < 7 {
                return None;
            }
            let height = u16::from_be_bytes([segment[3], segment[4]]) as u32;
            let width = u16::from_be_bytes([segment[5], segment[6]]) as u32;
            return Some((width, height));
        }
        index += 2 + length;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let width = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let height = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            Some((width, height))
        }
        b"VP8 " => {
            if bytes.len() < 30 || &bytes[23..26] != &[0x9d, 0x01, 0x2a] {
                return None;
            }
            let width = u16::from_le_bytes([bytes[26], bytes[27]]) as u32 & 0x3fff;
            let height = u16::from_le_bytes([bytes[28], bytes[29]]) as u32 & 0x3fff;
            Some((width, height))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        _ => None,
    }
}

fn error_detail(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
        for pointer in ["/error/message", "/error", "/message", "/detail"] {
            if let Some(Value::String(message)) = value.pointer(pointer) {
                if !message.trim().is_empty() {
                    return truncate(message.trim(), MAX_ERROR_DETAIL_CHARS);
                }
            }
        }
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty error body".to_owned()
    } else {
        truncate(trimmed, MAX_ERROR_DETAIL_CHARS)
    }
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Replace the resolved key anywhere it appears in a provider message.
fn redact(text: &str, key: &Secret) -> String {
    let secret = key.expose();
    if secret.is_empty() {
        text.to_owned()
    } else {
        text.replace(secret, "[redacted]")
    }
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn local_request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("local-{nanos:x}-{:08x}", rand::random::<u32>())
}

// ===========================================================================
// v1.0.4 media delta: video artifact storage (L13-04) and vision preparation,
// region crops/history budget (L13-05). Oracle: `agent/provider_media.py`,
// `agent/video_gen_provider.py`, `tools/vision_tools_image_prep.py`,
// `tools/vision_tools_history_budget.py`, `tools/vision_tools.py`.
// ===========================================================================

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One persisted generated video on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredArtifact {
    pub path: PathBuf,
    pub mime: String,
    pub bytes: usize,
    pub provenance: Provenance,
}

/// Persist a generated video under `dir` as `<prefix>_<YYYYMMDD_HHMMSS>_<uuid8>.<ext>`.
/// The prefix is sanitized so a provider/model-supplied value cannot escape `dir`.
pub fn store_video_artifact(
    dir: &Path,
    video: &GeneratedVideo,
    prefix: &str,
) -> Result<StoredArtifact, MediaError> {
    if video.bytes.is_empty() {
        return Err(MediaError::InvalidRequest(
            "refusing to store an empty video artifact".to_owned(),
        ));
    }
    let extension = match video.mime.as_str() {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        other => {
            return Err(MediaError::UnsupportedMime {
                mime: other.to_owned(),
                allowed: VIDEO_MIMES.iter().map(|m| (*m).to_owned()).collect(),
            })
        }
    };
    let safe_prefix: String = prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_prefix = safe_prefix.trim_matches('_').to_owned();
    let prefix = if safe_prefix.is_empty() {
        "video".to_owned()
    } else {
        safe_prefix
    };
    std::fs::create_dir_all(dir)
        .map_err(|error| MediaError::InvalidRequest(format!("artifact dir: {error}")))?;
    let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let short = format!("{:08x}", rand::random::<u32>());
    let path = dir.join(format!("{prefix}_{timestamp}_{short}.{extension}"));
    std::fs::write(&path, &video.bytes)
        .map_err(|error| MediaError::InvalidRequest(format!("artifact write: {error}")))?;
    Ok(StoredArtifact {
        path,
        mime: video.mime.clone(),
        bytes: video.bytes.len(),
        provenance: video.provenance.clone(),
    })
}

/// `image/<subtype>` of an inline data URL that providers reject (SVG/BMP/...);
/// `None` for accepted rasters and non-data URLs.
pub fn vision_unsupported_inline_media_type(url: &str) -> Option<String> {
    let header = url.split(',').next().unwrap_or("").to_ascii_lowercase();
    let rest = header.strip_prefix("data:image/")?;
    let subtype = rest.split(';').next().unwrap_or("").trim();
    let subtype = if subtype.is_empty() {
        "unknown"
    } else {
        subtype
    };
    let media_type = if subtype == "jpg" {
        "image/jpeg".to_owned()
    } else {
        format!("image/{subtype}")
    };
    match media_type.as_str() {
        "image/jpeg" | "image/png" | "image/gif" | "image/webp" => None,
        _ => Some(media_type),
    }
}

/// MIME type from a file extension (defaults to image/jpeg, like the oracle).
pub fn vision_mime_from_extension(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().filter(|_| lower.contains('.'));
    match ext.unwrap_or("") {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => "image/jpeg",
    }
    .to_owned()
}

/// Magic-byte MIME sniff; no extension trust, `None` for unknown headers (including SVG).
pub fn vision_detect_mime_from_bytes(data: &[u8]) -> Option<&'static str> {
    let header = &data[..data.len().min(64)];
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if header.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if header.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        let major = &header[8..12];
        let box_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        // A declared size below 16 is malformed: fail closed by scanning only the major brand.
        let limit = if box_size < 16 {
            16
        } else {
            box_size.min(header.len())
        };
        let mut brands: Vec<&[u8]> = vec![major];
        let mut index = 16usize;
        while index + 4 <= limit {
            brands.push(&header[index..index + 4]);
            index += 4;
        }
        if brands
            .iter()
            .any(|brand| matches!(*brand, b"avif" | b"avis" | b"av01"))
        {
            return Some("image/avif");
        }
        if brands.iter().any(|brand| {
            matches!(
                *brand,
                b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
            )
        }) {
            return Some("image/heic");
        }
    }
    None
}

/// Clamped crop bounds in original-image pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CropBounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Clamp `[x1, y1, x2, y2]` to the image bounds; reject malformed, inverted or zero-area crops
/// with an error naming the real dimensions.
pub fn vision_crop_bounds(region: &[i64], width: u32, height: u32) -> Result<CropBounds, String> {
    if region.len() != 4 {
        return Err(
            "Invalid region: expected [x1, y1, x2, y2] as four numbers (pixel coordinates in the original image)."
                .to_owned(),
        );
    }
    let (x1, y1, x2, y2) = (region[0], region[1], region[2], region[3]);
    let clamp = |value: i64, bound: u32| value.clamp(0, i64::from(bound)) as u32;
    let cx1 = clamp(x1, width);
    let cy1 = clamp(y1, height);
    let cx2 = clamp(x2, width);
    let cy2 = clamp(y2, height);
    if cx2 <= cx1 || cy2 <= cy1 {
        return Err(format!(
            "Invalid region [{x1}, {y1}, {x2}, {y2}]: crops to zero area after clamping to the image bounds. The image is {width}x{height} px — pick x1<x2 and y1<y2 inside [0, 0, {width}, {height}]."
        ));
    }
    Ok(CropBounds {
        x: cx1,
        y: cy1,
        width: cx2 - cx1,
        height: cy2 - cy1,
    })
}

/// Coordinate-mapping disclosure for downscale and/or region crop. `scale` is
/// `(orig_w, orig_h, new_w, new_h)`; `crop` is `(x, y, width, height)`.
pub fn vision_scale_note(
    scale: Option<(u32, u32, u32, u32)>,
    crop: Option<(u32, u32, u32, u32)>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some((ow, oh, nw, nh)) = scale {
        if nw > 0 && nh > 0 {
            let fx = ow as f64 / nw as f64;
            let fy = oh as f64 / nh as f64;
            let fx_s = format!("{fx:.2}");
            let fy_s = format!("{fy:.2}");
            let axes = if fx_s == fy_s {
                format!("any coordinates you report by {fx_s}")
            } else {
                format!("any x coordinates you report by {fx_s} and any y coordinates by {fy_s}")
            };
            parts.push(format!(
                "Image downscaled from {ow}x{oh} to {nw}x{nh} for vision; multiply {axes} to map back to the original image."
            ));
        }
    }
    if let Some((x, y, _, _)) = crop {
        parts.push(format!(
            "Analysis was performed on a cropped region of the original image starting at offset ({x}, {y}); coordinates are relative to that crop origin — add the offset to map back to the full image."
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Default native-embed byte budget.
pub const DEFAULT_EMBED_TARGET_BYTES: usize = 256 * 1024;
pub const MIN_EMBED_TARGET_BYTES: usize = 64 * 1024;
pub const MAX_EMBED_TARGET_BYTES: usize = 4 * 1024 * 1024;
/// Default per-image embed cap for delegated subagents.
pub const SUBAGENT_REPEAT_CAP: usize = 3;
const REPEAT_COUNTS_MAX_KEYS: usize = 4096;
/// Long-edge cap for history-reuse embeds (1568px).
pub const VISION_EMBED_MAX_DIMENSION: u32 = 1568;

/// `vision.embed_target_bytes` clamped to 64 KiB..4 MiB; 256 KiB on a bad value.
pub fn resolve_embed_target_bytes(raw: Option<&Value>) -> usize {
    let Some(raw) = raw else {
        return DEFAULT_EMBED_TARGET_BYTES;
    };
    if raw.is_boolean() {
        return DEFAULT_EMBED_TARGET_BYTES;
    }
    let parsed: Option<i64> = match raw {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(value) = parsed else {
        return DEFAULT_EMBED_TARGET_BYTES;
    };
    if value < MIN_EMBED_TARGET_BYTES as i64 {
        MIN_EMBED_TARGET_BYTES
    } else if value > MAX_EMBED_TARGET_BYTES as i64 {
        MAX_EMBED_TARGET_BYTES
    } else {
        value as usize
    }
}

/// `vision.max_calls_per_image`; unset/unparseable is 3 inside a delegated subagent and 0
/// (unlimited) for the main agent. An explicit value applies everywhere.
pub fn resolve_repeat_cap(raw: Option<&Value>, delegated_subagent: bool) -> usize {
    if let Some(raw) = raw {
        if !raw.is_null() && !raw.is_boolean() {
            let parsed = match raw {
                Value::Number(number) => number.as_i64(),
                Value::String(text) if !text.trim().is_empty() => text.trim().parse::<i64>().ok(),
                _ => None,
            };
            if let Some(value) = parsed {
                return value.max(0) as usize;
            }
        }
    }
    if delegated_subagent {
        SUBAGENT_REPEAT_CAP
    } else {
        0
    }
}

/// Stable identity for an image source: URLs drop fragments, data URLs hash, local
/// paths resolve. Region crops are not part of the key.
pub fn vision_image_key(image_url: &str) -> String {
    if image_url.starts_with("data:") {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(image_url.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        return format!("data:{}", &hex[..32]);
    }
    let stripped = image_url
        .split('#')
        .next()
        .unwrap_or("")
        .strip_prefix("file://")
        .unwrap_or_else(|| image_url.split('#').next().unwrap_or(""));
    if stripped.contains("://") {
        return format!("url:{stripped}");
    }
    let expanded = if let Some(rest) = stripped.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => stripped.to_owned(),
        }
    } else if stripped == "~" {
        std::env::var("HOME").unwrap_or_else(|_| stripped.to_owned())
    } else {
        stripped.to_owned()
    };
    let path = PathBuf::from(&expanded);
    let resolved = if path.exists() {
        std::fs::canonicalize(&path).unwrap_or(path)
    } else {
        path
    };
    format!("file:{}", resolved.to_string_lossy())
}

/// Per-session native-embed counters. `repeat_refusal` checks and counts in one lock section so
/// a parallel tool batch on one image cannot overshoot the cap.
#[derive(Debug, Default)]
pub struct VisionHistoryBudget {
    counts: Mutex<BTreeMap<(String, String), usize>>,
}

impl VisionHistoryBudget {
    pub fn new() -> Self {
        Self::default()
    }

    fn record_locked(counts: &mut BTreeMap<(String, String), usize>, key: (String, String)) {
        let entry = counts.entry(key.clone()).or_insert(0);
        *entry += 1;
        while counts.len() > REPEAT_COUNTS_MAX_KEYS {
            if let Some(first) = counts.keys().next().cloned() {
                if first == key && counts.len() == 1 {
                    break;
                }
                counts.remove(&first);
            } else {
                break;
            }
        }
    }

    /// Reserve one embed of `image_url` for `session`; returns tool-error JSON when the cap is
    /// spent, else `None`. `cap == 0` means unlimited and reserves nothing.
    pub fn repeat_refusal(&self, session: &str, image_url: &str, cap: usize) -> Option<String> {
        if cap == 0 {
            return None;
        }
        let key = (session.to_owned(), vision_image_key(image_url));
        let mut counts = self.counts.lock().expect("vision budget lock");
        let count = counts.get(&key).copied().unwrap_or(0);
        if count < cap {
            Self::record_locked(&mut counts, key);
            return None;
        }
        Some(
            serde_json::json!({
                "success": false,
                "error": format!(
                    "vision_analyze refused: this image has already been loaded into context {count} time(s) in this session (region crops of the same file count too), and every native load re-sends the full image on each later API call. Answer from what you can already see, or ask the user. (vision.max_calls_per_image = {cap}; 0 = unlimited)"
                ),
            })
            .to_string(),
        )
    }

    /// Count one successful native embed (uncapped sessions).
    pub fn record_embed(&self, session: &str, image_url: &str) {
        let key = (session.to_owned(), vision_image_key(image_url));
        let mut counts = self.counts.lock().expect("vision budget lock");
        Self::record_locked(&mut counts, key);
    }

    /// Give back a slot reserved by `repeat_refusal` when the embed did not happen.
    pub fn release_embed(&self, session: &str, image_url: &str) {
        let key = (session.to_owned(), vision_image_key(image_url));
        let mut counts = self.counts.lock().expect("vision budget lock");
        if let Some(count) = counts.get(&key).copied() {
            if count > 1 {
                counts.insert(key, count - 1);
            } else {
                counts.remove(&key);
            }
        }
    }

    pub fn count(&self, session: &str, image_url: &str) -> usize {
        let key = (session.to_owned(), vision_image_key(image_url));
        let counts = self.counts.lock().expect("vision budget lock");
        counts.get(&key).copied().unwrap_or(0)
    }
}
