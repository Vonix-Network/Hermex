//! Text-to-speech half of voice: provider selection, the ElevenLabs HTTP request
//! shape, a user-configured command provider, audio container sniffing/muxing and
//! streaming-transcript shaping.
//!
//! Oracle: `speech/synthesis/providers.py` (`_generate_elevenlabs`), the ElevenLabs
//! voices page (`tools/tts_elevenlabs_voices.py`), `speech/command_provider.py`,
//! `speech/synthesis/delivery.py` (`_wrap_pcm_as_wav`), `speech/audio_container.py`
//! and `speech/synthesis/streaming.py` (`SentenceChunker`).
//!
//! The built-in transport is deliberately dependency-free: it speaks plain HTTP/1.1
//! over `std::net::TcpStream`, so an `https://` base URL fails closed with an
//! explicit message (same policy as the candidate's web tool). Tests only ever use
//! a loopback listener.
//!
//! Secrets: [`SpeechSecret`] redacts its `Debug`/`Display` output; API keys are never
//! formatted into errors, logged or written to disk.

use std::collections::BTreeMap;
use std::fmt::{self, Debug, Display, Formatter};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

/// ElevenLabs' documented endpoint, used when a config carries no base URL.
pub const DEFAULT_ELEVENLABS_BASE_URL: &str = "https://api.elevenlabs.io";
/// Oracle default voice ("Adam").
pub const DEFAULT_ELEVENLABS_VOICE_ID: &str = "pNInz6obpgDQGcFmaJgB";
/// Oracle default model.
pub const DEFAULT_ELEVENLABS_MODEL_ID: &str = "eleven_multilingual_v2";
/// MP3 is the oracle's output format outside voice-bubble platforms.
pub const DEFAULT_OUTPUT_FORMAT: &str = "mp3_44100_128";
/// The oracle's bounded TTS response read: a hostile endpoint cannot feed unbounded audio.
pub const MAX_TTS_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Command-provider default idle budget, matching `DEFAULT_COMMAND_TTS_TIMEOUT_SECONDS`.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Oracle `DEFAULT_COMMAND_TTS_OUTPUT_FORMAT`.
pub const DEFAULT_COMMAND_OUTPUT_FORMAT: &str = "mp3";
/// Default first-utterance floor from `tts.streaming.min_len`.
pub const DEFAULT_UTTERANCE_MIN_LEN: usize = 20;
/// Default per-request text cap from `DEFAULT_COMMAND_TTS_MAX_TEXT_LENGTH`.
pub const DEFAULT_UTTERANCE_MAX_LEN: usize = 5000;
/// Oracle error bodies are clipped to 300 characters before they reach an error.
const ERROR_DETAIL_MAX_CHARS: usize = 300;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const STDERR_CAPTURE_BYTES: usize = 64 * 1024;

/// Default hint attached to a disabled provider.
pub const DEFAULT_DISABLED_HINT: &str =
    "TTS is disabled; set tts.provider to elevenlabs or configure a command provider";

/// Which backend a [`TtsConfig`] selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsProviderKind {
    ElevenLabs,
    Command,
    Disabled,
}

impl TtsProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ElevenLabs => "elevenlabs",
            Self::Command => "command",
            Self::Disabled => "disabled",
        }
    }
}

/// A credential that renders as `<redacted>` in every diagnostic surface.
///
/// The only way to read the value is [`SpeechSecret::expose_secret`], which the
/// HTTP header builder and nothing else calls.
#[derive(Clone)]
pub struct SpeechSecret(String);

impl SpeechSecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicit access for the one consumer that must place the key on the wire.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl Debug for SpeechSecret {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("SpeechSecret(<redacted>)")
    }
}

impl Display for SpeechSecret {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Resolved TTS settings. `Debug` is safe to print: the API key redacts itself.
#[derive(Clone, Debug)]
pub struct TtsConfig {
    pub kind: TtsProviderKind,
    pub api_key: Option<SpeechSecret>,
    pub voice_id: String,
    pub model_id: String,
    pub output_format: String,
    pub command: Option<String>,
    pub base_url: String,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    /// ElevenLabs `voice_settings.stability`.
    pub stability: f32,
    /// ElevenLabs `voice_settings.similarity_boost`.
    pub similarity_boost: f32,
    /// Message carried by [`SpeechError::Disabled`].
    pub disabled_hint: String,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            kind: TtsProviderKind::Disabled,
            api_key: None,
            voice_id: DEFAULT_ELEVENLABS_VOICE_ID.to_owned(),
            model_id: DEFAULT_ELEVENLABS_MODEL_ID.to_owned(),
            output_format: DEFAULT_OUTPUT_FORMAT.to_owned(),
            command: None,
            base_url: DEFAULT_ELEVENLABS_BASE_URL.to_owned(),
            timeout: DEFAULT_COMMAND_TIMEOUT,
            max_output_bytes: MAX_TTS_RESPONSE_BYTES,
            stability: 0.5,
            similarity_boost: 0.75,
            disabled_hint: DEFAULT_DISABLED_HINT.to_owned(),
        }
    }
}

impl TtsConfig {
    /// ElevenLabs backend with `api_key` and the oracle defaults.
    pub fn elevenlabs(api_key: impl Into<String>) -> Self {
        Self {
            kind: TtsProviderKind::ElevenLabs,
            api_key: Some(SpeechSecret::new(api_key)),
            ..Self::default()
        }
    }

    /// User-configured shell command backend (text on stdin, audio on stdout).
    pub fn command(command: impl Into<String>) -> Self {
        Self {
            kind: TtsProviderKind::Command,
            command: Some(command.into()),
            output_format: DEFAULT_COMMAND_OUTPUT_FORMAT.to_owned(),
            ..Self::default()
        }
    }

    /// Hard-disabled backend: every synthesis returns the hint, never empty audio.
    pub fn disabled(hint: impl Into<String>) -> Self {
        Self {
            kind: TtsProviderKind::Disabled,
            disabled_hint: hint.into(),
            ..Self::default()
        }
    }

    pub fn with_voice_id(mut self, voice_id: impl Into<String>) -> Self {
        self.voice_id = voice_id.into();
        self
    }

    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = model_id.into();
        self
    }

    pub fn with_output_format(mut self, output_format: impl Into<String>) -> Self {
        self.output_format = output_format.into();
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes.max(1);
        self
    }

    pub fn with_disabled_hint(mut self, hint: impl Into<String>) -> Self {
        self.disabled_hint = hint.into();
        self
    }

    /// Build the configured provider. A missing key or command is a typed error,
    /// never a silent downgrade to another backend.
    pub fn provider(&self) -> Result<Box<dyn TtsProvider>, SpeechError> {
        match self.kind {
            TtsProviderKind::ElevenLabs => {
                let api_key = self.api_key.as_ref().filter(|key| !key.is_empty()).ok_or(
                    SpeechError::MissingApiKey {
                        env_var: "ELEVENLABS_API_KEY",
                    },
                )?;
                Ok(Box::new(ElevenLabsClient::from_config(
                    self,
                    api_key.clone(),
                )))
            }
            TtsProviderKind::Command => {
                let command = self.command.as_deref().map(str::trim).unwrap_or_default();
                if command.is_empty() {
                    return Err(SpeechError::InvalidRequest(
                        "tts.providers.<name>.command is not configured".to_owned(),
                    ));
                }
                Ok(Box::new(CommandProvider::from_config(self)))
            }
            TtsProviderKind::Disabled => {
                Ok(Box::new(DisabledProvider::new(self.disabled_hint.clone())))
            }
        }
    }
}

/// One synthesis request. Lifetimes keep the caller's text borrowed.
#[derive(Clone, Copy, Debug, Default)]
pub struct SpeechRequest<'a> {
    pub text: &'a str,
    pub voice: Option<&'a str>,
    pub speed: Option<f32>,
}

impl<'a> SpeechRequest<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            voice: None,
            speed: None,
        }
    }

    pub fn with_voice(mut self, voice: &'a str) -> Self {
        self.voice = Some(voice);
        self
    }

    pub fn with_speed(mut self, speed: f32) -> Self {
        self.speed = Some(speed);
        self
    }
}

/// Synthesized audio plus the container information its bytes actually carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechAudio {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub duration_hint_ms: Option<u64>,
}

impl SpeechAudio {
    pub fn new(bytes: Vec<u8>, mime: impl Into<String>) -> Self {
        Self {
            bytes,
            mime: mime.into(),
            duration_hint_ms: None,
        }
    }

    /// Wrap raw PCM into a canonical WAV and report its exact duration.
    pub fn wav(
        pcm: &[u8],
        sample_rate: u32,
        channels: u16,
        sample_width: u16,
    ) -> Result<Self, SpeechError> {
        let bytes = wrap_pcm_as_wav(pcm, sample_rate, channels, sample_width)?;
        let block_align = u64::from(channels) * u64::from(sample_width);
        let frames = if block_align == 0 {
            0
        } else {
            pcm.len() as u64 / block_align
        };
        let duration_hint_ms = if sample_rate == 0 {
            None
        } else {
            Some(frames.saturating_mul(1000) / u64::from(sample_rate))
        };
        Ok(Self {
            bytes,
            mime: "audio/wav".to_owned(),
            duration_hint_ms,
        })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Every failure a TTS provider can return. No variant formats a credential.
#[derive(Debug)]
pub enum SpeechError {
    /// The disabled provider was called; carries the configuration hint.
    Disabled {
        hint: String,
    },
    MissingApiKey {
        env_var: &'static str,
    },
    InvalidRequest(String),
    InvalidVoiceId(String),
    Api {
        status: u16,
        detail: String,
    },
    MalformedResponse(String),
    ResponseTooLarge {
        limit: usize,
    },
    Timeout {
        seconds: f64,
    },
    CommandFailed {
        code: Option<i32>,
        detail: String,
    },
    EmptyOutput,
    Transport(String),
}

impl Display for SpeechError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled { hint } => write!(formatter, "TTS is disabled: {hint}"),
            Self::MissingApiKey { env_var } => write!(
                formatter,
                "{env_var} not set. Get one at https://elevenlabs.io/"
            ),
            Self::InvalidRequest(message) => write!(formatter, "invalid TTS request: {message}"),
            Self::InvalidVoiceId(voice) => {
                write!(formatter, "invalid ElevenLabs voice_id {voice:?}")
            }
            Self::Api { status, detail } if detail.is_empty() => {
                write!(formatter, "ElevenLabs TTS error (HTTP {status})")
            }
            Self::Api { status, detail } => {
                write!(formatter, "ElevenLabs TTS error (HTTP {status}): {detail}")
            }
            Self::MalformedResponse(what) => {
                write!(formatter, "malformed ElevenLabs response: {what}")
            }
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "TTS response exceeds {limit} bytes")
            }
            Self::Timeout { seconds } => {
                write!(formatter, "TTS command provider timed out after {seconds}s")
            }
            Self::CommandFailed {
                code: Some(code),
                detail,
            } => write!(
                formatter,
                "TTS command provider exited with code {code}: {detail}"
            ),
            Self::CommandFailed { code: None, detail } => {
                write!(formatter, "TTS command provider failed: {detail}")
            }
            Self::EmptyOutput => {
                formatter.write_str("TTS command provider produced no audio output")
            }
            Self::Transport(message) => write!(formatter, "TTS transport error: {message}"),
        }
    }
}

impl std::error::Error for SpeechError {}

/// The provider seam: one call, one complete audio payload.
pub trait TtsProvider {
    fn synthesize(&self, request: &SpeechRequest<'_>) -> Result<SpeechAudio, SpeechError>;
}

/// Always refuses with [`SpeechError::Disabled`] and the configured hint.
#[derive(Clone, Debug)]
pub struct DisabledProvider {
    hint: String,
}

impl DisabledProvider {
    pub fn new(hint: impl Into<String>) -> Self {
        Self { hint: hint.into() }
    }

    pub fn hint(&self) -> &str {
        &self.hint
    }
}

impl TtsProvider for DisabledProvider {
    fn synthesize(&self, _request: &SpeechRequest<'_>) -> Result<SpeechAudio, SpeechError> {
        Err(SpeechError::Disabled {
            hint: self.hint.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// ElevenLabs HTTP client
// ---------------------------------------------------------------------------

/// One outbound HTTP request. `Debug` never prints a credential-bearing header.
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Debug for HttpRequest {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let redacted: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let value = if is_sensitive_header(name) {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (name.as_str(), value)
            })
            .collect();
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("headers", &redacted)
            .field("body_len", &self.body.len())
            .finish()
    }
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "xi-api-key" | "authorization" | "api-key" | "x-api-key"
    )
}

/// ElevenLabs text-to-speech over the vendor's documented HTTP shape:
/// `POST /v1/text-to-speech/{voice_id}` with `xi-api-key` and a JSON body of
/// `{text, model_id, voice_settings:{stability, similarity_boost, speed}}`.
#[derive(Clone, Debug)]
pub struct ElevenLabsClient {
    api_key: SpeechSecret,
    base_url: String,
    voice_id: String,
    model_id: String,
    output_format: String,
    stability: f32,
    similarity_boost: f32,
    timeout: Duration,
    max_response_bytes: usize,
}

impl ElevenLabsClient {
    /// Client for `base_url` (a loopback `http://` URL in tests) with oracle defaults.
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            api_key: SpeechSecret::new(api_key),
            base_url: base_url.into(),
            voice_id: DEFAULT_ELEVENLABS_VOICE_ID.to_owned(),
            model_id: DEFAULT_ELEVENLABS_MODEL_ID.to_owned(),
            output_format: DEFAULT_OUTPUT_FORMAT.to_owned(),
            stability: 0.5,
            similarity_boost: 0.75,
            timeout: DEFAULT_COMMAND_TIMEOUT,
            max_response_bytes: MAX_TTS_RESPONSE_BYTES,
        }
    }

    pub fn from_config(config: &TtsConfig, api_key: SpeechSecret) -> Self {
        Self {
            api_key,
            base_url: config.base_url.clone(),
            voice_id: config.voice_id.clone(),
            model_id: config.model_id.clone(),
            output_format: config.output_format.clone(),
            stability: config.stability,
            similarity_boost: config.similarity_boost,
            timeout: config.timeout,
            max_response_bytes: config.max_output_bytes.max(1),
        }
    }

    pub fn with_voice_id(mut self, voice_id: impl Into<String>) -> Self {
        self.voice_id = voice_id.into();
        self
    }

    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = model_id.into();
        self
    }

    pub fn with_output_format(mut self, output_format: impl Into<String>) -> Self {
        self.output_format = output_format.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Build the synthesis request without touching the network.
    pub fn build_request(&self, request: &SpeechRequest<'_>) -> Result<HttpRequest, SpeechError> {
        let voice_id = request
            .voice
            .map(str::trim)
            .filter(|voice| !voice.is_empty())
            .unwrap_or(&self.voice_id);
        validate_voice_id(voice_id)?;
        let speed = request_speed(request.speed)?;
        let body = ElevenLabsBody {
            text: request.text,
            model_id: &self.model_id,
            voice_settings: ElevenLabsVoiceSettings {
                stability: self.stability,
                similarity_boost: self.similarity_boost,
                speed,
            },
        };
        let body = serde_json::to_vec(&body)
            .map_err(|error| SpeechError::InvalidRequest(error.to_string()))?;
        Ok(HttpRequest {
            method: "POST".to_owned(),
            path: format!("/v1/text-to-speech/{voice_id}"),
            headers: vec![
                (
                    "xi-api-key".to_owned(),
                    self.api_key.expose_secret().to_owned(),
                ),
                ("Content-Type".to_owned(), "application/json".to_owned()),
                (
                    "Accept".to_owned(),
                    mime_for_output_format(&self.output_format).to_owned(),
                ),
            ],
            body,
        })
    }

    /// Build the voice-listing request without touching the network.
    pub fn build_voices_request(&self) -> HttpRequest {
        HttpRequest {
            method: "GET".to_owned(),
            path: "/v1/voices".to_owned(),
            headers: vec![
                (
                    "xi-api-key".to_owned(),
                    self.api_key.expose_secret().to_owned(),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: Vec::new(),
        }
    }

    /// `GET /v1/voices`, parsed into compact rows. A malformed body is refused.
    pub fn list_voices(&self) -> Result<Vec<Voice>, SpeechError> {
        let response = self.execute(&self.build_voices_request())?;
        if response.status != 200 {
            return Err(SpeechError::Api {
                status: response.status,
                detail: elevenlabs_error_detail(&response.body),
            });
        }
        parse_voices_body(&response.body)
    }

    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, SpeechError> {
        execute_http(
            &self.base_url,
            request,
            self.timeout,
            self.max_response_bytes,
        )
    }
}

impl TtsProvider for ElevenLabsClient {
    fn synthesize(&self, request: &SpeechRequest<'_>) -> Result<SpeechAudio, SpeechError> {
        let outbound = self.build_request(request)?;
        let response = self.execute(&outbound)?;
        if response.status != 200 {
            return Err(SpeechError::Api {
                status: response.status,
                detail: elevenlabs_error_detail(&response.body),
            });
        }
        if response.body.is_empty() {
            return Err(SpeechError::EmptyOutput);
        }
        // The vendor sometimes ignores the requested format; the sniffed container wins.
        let mime = response
            .header("content-type")
            .map(|value| value.split(';').next().unwrap_or(value).trim().to_owned())
            .filter(|value| !value.is_empty() && value != "application/octet-stream")
            .or_else(|| {
                sniff_container(&response.body)
                    .map(|container| mime_for_container(container).to_owned())
            })
            .unwrap_or_else(|| mime_for_output_format(&self.output_format).to_owned());
        Ok(SpeechAudio {
            bytes: response.body,
            mime,
            duration_hint_ms: None,
        })
    }
}

#[derive(Serialize)]
struct ElevenLabsBody<'a> {
    text: &'a str,
    model_id: &'a str,
    voice_settings: ElevenLabsVoiceSettings,
}

#[derive(Serialize)]
struct ElevenLabsVoiceSettings {
    stability: f32,
    similarity_boost: f32,
    speed: f32,
}

fn request_speed(speed: Option<f32>) -> Result<f32, SpeechError> {
    let speed = speed.unwrap_or(1.0);
    if !speed.is_finite() || speed <= 0.0 {
        return Err(SpeechError::InvalidRequest(format!(
            "speed must be a positive finite number, got {speed}"
        )));
    }
    // Oracle `_apply_call_overrides`: clamp into [0.25, 4.0].
    Ok(speed.clamp(0.25, 4.0))
}

/// ElevenLabs voice ids are short alphanumeric tokens; anything else never reaches
/// the URL path (`_ELEVENLABS_VOICE_ID_RE`).
fn validate_voice_id(voice_id: &str) -> Result<(), SpeechError> {
    let valid = (8..=64).contains(&voice_id.len())
        && voice_id.bytes().all(|byte| byte.is_ascii_alphanumeric());
    if valid {
        Ok(())
    } else {
        Err(SpeechError::InvalidVoiceId(voice_id.to_owned()))
    }
}

/// One voice row from `GET /v1/voices`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Voice {
    pub voice_id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
}

/// Parse the voice-listing body; anything that is not a well-formed `voices` array is refused.
pub fn parse_voices_body(body: &[u8]) -> Result<Vec<Voice>, SpeechError> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        SpeechError::MalformedResponse("voice listing is not valid JSON".to_owned())
    })?;
    let object = parsed.as_object().ok_or_else(|| {
        SpeechError::MalformedResponse("voice listing is not a JSON object".to_owned())
    })?;
    let raw_voices = object.get("voices").ok_or_else(|| {
        SpeechError::MalformedResponse("voice listing has no voices array".to_owned())
    })?;
    let raw_voices = raw_voices.as_array().ok_or_else(|| {
        SpeechError::MalformedResponse("voice listing voices is not an array".to_owned())
    })?;
    let mut voices = Vec::with_capacity(raw_voices.len());
    for (index, raw) in raw_voices.iter().enumerate() {
        let entry = raw.as_object().ok_or_else(|| {
            SpeechError::MalformedResponse(format!("voice {index} is not a JSON object"))
        })?;
        let voice_id = entry
            .get("voice_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                SpeechError::MalformedResponse(format!("voice {index} has no voice_id"))
            })?;
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| SpeechError::MalformedResponse(format!("voice {index} has no name")))?;
        let mut labels = BTreeMap::new();
        match entry.get("labels") {
            None | Some(Value::Null) => {}
            Some(Value::Object(raw_labels)) => {
                for (key, value) in raw_labels {
                    match value {
                        Value::String(text) => {
                            labels.insert(key.clone(), text.clone());
                        }
                        Value::Number(number) => {
                            labels.insert(key.clone(), number.to_string());
                        }
                        Value::Bool(flag) => {
                            labels.insert(key.clone(), flag.to_string());
                        }
                        _ => {}
                    }
                }
            }
            Some(_) => {
                return Err(SpeechError::MalformedResponse(format!(
                    "voice {index} labels are not an object"
                )));
            }
        }
        voices.push(Voice {
            voice_id: voice_id.to_owned(),
            name: name.to_owned(),
            labels,
        });
    }
    Ok(voices)
}

/// The vendor's own sentence from an ElevenLabs error body (`elevenlabs_error.py`).
pub fn elevenlabs_error_detail(body: &[u8]) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        // A non-JSON body is all we have to report (the vendor's own text).
        return clip_chars(String::from_utf8_lossy(body).trim(), ERROR_DETAIL_MAX_CHARS);
    };
    let Some(object) = value.as_object() else {
        return String::new();
    };
    let Some(error_value) = object.get("detail").or_else(|| object.get("error")) else {
        return String::new();
    };
    let detail = match error_value {
        Value::Object(inner) => inner
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| compact_json(error_value)),
        Value::String(text) => text.clone(),
        other => compact_json(other),
    };
    clip_chars(&detail, ERROR_DETAIL_MAX_CHARS)
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn clip_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        text.chars()
            .take(limit.saturating_sub(1))
            .collect::<String>()
            + "…"
    }
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 transport (no TLS; loopback in tests)
// ---------------------------------------------------------------------------

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

struct HttpBase {
    host: String,
    port: u16,
    path_prefix: String,
}

fn parse_http_base(base_url: &str) -> Result<HttpBase, SpeechError> {
    let base = base_url.trim().trim_end_matches('/');
    if base.starts_with("https://") {
        return Err(SpeechError::Transport(
            "https is not supported by the built-in transport in this build; configure an http \
             base_url"
                .to_owned(),
        ));
    }
    let rest = base.strip_prefix("http://").ok_or_else(|| {
        SpeechError::Transport("base URL must start with http:// or https://".to_owned())
    })?;
    let (authority, path_prefix) = match rest.find('/') {
        Some(index) => (&rest[..index], rest[index..].to_owned()),
        None => (rest, String::new()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(SpeechError::Transport(
            "base URL authority is missing or contains userinfo".to_owned(),
        ));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped.find(']').ok_or_else(|| {
            SpeechError::Transport("base URL IPv6 authority is malformed".to_owned())
        })?;
        let host = &stripped[..close];
        let tail = &stripped[close + 1..];
        let port = match tail.strip_prefix(':') {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| SpeechError::Transport("base URL port is malformed".to_owned()))?,
            None if tail.is_empty() => 80,
            None => {
                return Err(SpeechError::Transport(
                    "base URL authority is malformed".to_owned(),
                ));
            }
        };
        (host.to_owned(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() => {
                let port = port
                    .parse::<u16>()
                    .map_err(|_| SpeechError::Transport("base URL port is malformed".to_owned()))?;
                (host.to_owned(), port)
            }
            Some(_) => {
                return Err(SpeechError::Transport(
                    "base URL authority is malformed".to_owned(),
                ));
            }
            None => (authority.to_owned(), 80),
        }
    };
    Ok(HttpBase {
        host,
        port,
        path_prefix,
    })
}

fn execute_http(
    base_url: &str,
    request: &HttpRequest,
    timeout: Duration,
    max_response_bytes: usize,
) -> Result<HttpResponse, SpeechError> {
    let base = parse_http_base(base_url)?;
    let address = (base.host.as_str(), base.port)
        .to_socket_addrs()
        .map_err(|error| SpeechError::Transport(format!("could not resolve host: {error}")))?
        .next()
        .ok_or_else(|| SpeechError::Transport("base URL resolved to no address".to_owned()))?;
    let mut stream = TcpStream::connect_timeout(&address, timeout).map_err(|error| {
        SpeechError::Transport(format!("connect to {} failed: {error}", base.host))
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| SpeechError::Transport(format!("could not set read timeout: {error}")))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| SpeechError::Transport(format!("could not set write timeout: {error}")))?;

    let path = format!("{}{}", base.path_prefix, request.path);
    let host_header = if base.port == 80 {
        base.host.clone()
    } else {
        format!("{}:{}", base.host, base.port)
    };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs/1.0.3\r\nConnection: close\r\n",
        request.method, path, host_header
    );
    for (name, value) in &request.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if request.method.eq_ignore_ascii_case("POST") || !request.body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", request.body.len()));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .map_err(|error| SpeechError::Transport(format!("request write failed: {error}")))?;
    if !request.body.is_empty() {
        stream
            .write_all(&request.body)
            .map_err(|error| SpeechError::Transport(format!("request write failed: {error}")))?;
    }
    stream
        .flush()
        .map_err(|error| SpeechError::Transport(format!("request write failed: {error}")))?;

    let mut reader = BufReader::new(stream);
    read_http_response(&mut reader, max_response_bytes)
}

fn read_http_response(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> Result<HttpResponse, SpeechError> {
    let mut status: Option<u16> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| SpeechError::Transport(format!("response read failed: {error}")))?;
        if read == 0 {
            return Err(SpeechError::Transport(
                "response ended before headers completed".to_owned(),
            ));
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(SpeechError::Transport(
                "response headers exceed the size limit".to_owned(),
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if status.is_none() {
            let mut parts = trimmed.splitn(3, ' ');
            let _version = parts.next();
            let code = parts
                .next()
                .ok_or_else(|| SpeechError::Transport("malformed HTTP status line".to_owned()))?;
            status =
                Some(code.parse().map_err(|_| {
                    SpeechError::Transport("malformed HTTP status line".to_owned())
                })?);
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let status = status.ok_or_else(|| SpeechError::Transport("missing HTTP status".to_owned()))?;
    let chunked = headers
        .iter()
        .find(|(name, _)| name == "transfer-encoding")
        .is_some_and(|(_, value)| value.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        read_chunked_body(reader, max_body_bytes)?
    } else if let Some(length) = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
    {
        if length > max_body_bytes {
            return Err(SpeechError::ResponseTooLarge {
                limit: max_body_bytes,
            });
        }
        let mut body = vec![0u8; length];
        reader
            .read_exact(&mut body)
            .map_err(|error| SpeechError::Transport(format!("response read failed: {error}")))?;
        body
    } else {
        let mut body = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = reader.read(&mut buffer).map_err(|error| {
                SpeechError::Transport(format!("response read failed: {error}"))
            })?;
            if read == 0 {
                break;
            }
            if body.len() + read > max_body_bytes {
                return Err(SpeechError::ResponseTooLarge {
                    limit: max_body_bytes,
                });
            }
            body.extend_from_slice(&buffer[..read]);
        }
        body
    };
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_chunked_body(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, SpeechError> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        let read = reader
            .read_line(&mut size_line)
            .map_err(|error| SpeechError::Transport(format!("response read failed: {error}")))?;
        if read == 0 {
            return Err(SpeechError::Transport(
                "chunked response ended mid-body".to_owned(),
            ));
        }
        let size_text = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| SpeechError::Transport("malformed chunked response".to_owned()))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let read = reader.read_line(&mut trailer).map_err(|error| {
                    SpeechError::Transport(format!("response read failed: {error}"))
                })?;
                if read == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        if body.len() + size > max_body_bytes {
            return Err(SpeechError::ResponseTooLarge {
                limit: max_body_bytes,
            });
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| SpeechError::Transport(format!("response read failed: {error}")))?;
        let mut terminator = [0u8; 2];
        reader.read_exact(&mut terminator).map_err(|error| {
            SpeechError::Transport(format!("chunked response ended mid-body: {error}"))
        })?;
    }
    Ok(body)
}

// ---------------------------------------------------------------------------
// Local command provider
// ---------------------------------------------------------------------------

/// Runs a user-configured shell command: the request text on stdin, audio bytes on
/// stdout. The whole process group is bounded by a wall-clock timeout and the output
/// by a byte cap.
#[derive(Clone, Debug)]
pub struct CommandProvider {
    command: String,
    timeout: Duration,
    max_output_bytes: usize,
    output_format: String,
}

impl CommandProvider {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout: DEFAULT_COMMAND_TIMEOUT,
            max_output_bytes: MAX_TTS_RESPONSE_BYTES,
            output_format: DEFAULT_COMMAND_OUTPUT_FORMAT.to_owned(),
        }
    }

    pub fn from_config(config: &TtsConfig) -> Self {
        Self {
            command: config.command.clone().unwrap_or_default(),
            timeout: config.timeout,
            max_output_bytes: config.max_output_bytes.max(1),
            output_format: config.output_format.clone(),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes.max(1);
        self
    }

    pub fn with_output_format(mut self, output_format: impl Into<String>) -> Self {
        self.output_format = output_format.into();
        self
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    fn run(&self, text: &str) -> Result<Vec<u8>, SpeechError> {
        let command = self.command.trim();
        if command.is_empty() {
            return Err(SpeechError::InvalidRequest(
                "command provider has no configured command".to_owned(),
            ));
        }
        let mut process = shell_process(cfg!(windows), command);
        process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|error| {
            SpeechError::Transport(format!("could not start command provider: {error}"))
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let text = text.to_owned();
            thread::spawn(move || {
                // A provider that never reads stdin closes the pipe early; that is not fatal.
                let _ = stdin.write_all(text.as_bytes());
            });
        }

        let (sender, receiver) = mpsc::channel();
        let stdout_reader = child.stdout.take().map(|stdout| {
            let cap = self.max_output_bytes;
            let sender = sender.clone();
            thread::spawn(move || read_stdout_bounded(stdout, cap, sender))
        });
        let stderr_reader = child.stderr.take().map(|mut stderr| {
            thread::spawn(move || {
                let mut captured = Vec::new();
                let _ = stderr
                    .by_ref()
                    .take(STDERR_CAPTURE_BYTES as u64)
                    .read_to_end(&mut captured);
                captured
            })
        });

        let deadline = Instant::now() + self.timeout;
        let mut bytes = Vec::new();
        let mut overflow = false;
        let mut done = false;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            let wait = (deadline - Instant::now()).min(Duration::from_millis(20));
            match receiver.recv_timeout(wait) {
                Ok(StdoutEvent::Chunk(chunk)) => bytes.extend_from_slice(&chunk),
                Ok(StdoutEvent::Overflow) => {
                    overflow = true;
                    break;
                }
                Ok(StdoutEvent::Done) => {
                    done = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }

        if overflow {
            terminate(&mut child);
            join_stdout(stdout_reader);
            let stderr = join_stderr(stderr_reader);
            let _ = stderr;
            return Err(SpeechError::ResponseTooLarge {
                limit: self.max_output_bytes,
            });
        }
        if !done {
            // Timed out waiting for stdout EOF.
            terminate(&mut child);
            join_stdout(stdout_reader);
            let _ = join_stderr(stderr_reader);
            return Err(SpeechError::Timeout {
                seconds: self.timeout.as_secs_f64(),
            });
        }
        let status = match wait_until(&mut child, deadline) {
            Some(status) => status,
            None => {
                terminate(&mut child);
                join_stdout(stdout_reader);
                let _ = join_stderr(stderr_reader);
                return Err(SpeechError::Timeout {
                    seconds: self.timeout.as_secs_f64(),
                });
            }
        };
        join_stdout(stdout_reader);
        let stderr = join_stderr(stderr_reader);
        if !status.success() {
            let detail = String::from_utf8_lossy(&stderr).trim().to_owned();
            let detail = if detail.is_empty() {
                "no command output".to_owned()
            } else {
                clip_chars(&detail, ERROR_DETAIL_MAX_CHARS)
            };
            return Err(SpeechError::CommandFailed {
                code: status.code(),
                detail,
            });
        }
        if bytes.is_empty() {
            return Err(SpeechError::EmptyOutput);
        }
        Ok(bytes)
    }
}

impl TtsProvider for CommandProvider {
    fn synthesize(&self, request: &SpeechRequest<'_>) -> Result<SpeechAudio, SpeechError> {
        let bytes = self.run(request.text)?;
        let mime = sniff_container(&bytes)
            .map(mime_for_container)
            .unwrap_or_else(|| mime_for_output_format(&self.output_format))
            .to_owned();
        Ok(SpeechAudio {
            bytes,
            mime,
            duration_hint_ms: None,
        })
    }
}

enum StdoutEvent {
    Chunk(Vec<u8>),
    Overflow,
    Done,
}

fn read_stdout_bounded(mut stdout: impl Read, cap: usize, sender: mpsc::Sender<StdoutEvent>) {
    let mut buffer = [0u8; 8192];
    let mut total = 0usize;
    loop {
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                total += read;
                if total > cap {
                    let _ = sender.send(StdoutEvent::Overflow);
                    return;
                }
                if sender
                    .send(StdoutEvent::Chunk(buffer[..read].to_vec()))
                    .is_err()
                {
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = sender.send(StdoutEvent::Done);
}

fn join_stdout(handle: Option<thread::JoinHandle<()>>) {
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

fn join_stderr(handle: Option<thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

fn wait_until(child: &mut Child, deadline: Instant) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

/// Terminate the command's process group so grandchildren cannot hold the pipes open.
fn terminate(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        if let Some(pid) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
    #[cfg(windows)]
    terminate_windows_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Kill the wrapper and every descendant while the wrapper is still alive, so its
/// parent-PID tree is intact. Killing only `cmd.exe` would orphan grandchildren that
/// can keep stdout/stderr pipes open past the timeout.
#[cfg(windows)]
fn terminate_windows_tree(pid: u32) {
    let _ = crate::util::hidden_command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Build the platform shell invocation: Unix `/bin/sh -c <command>`,
/// Windows `cmd /C <command>`. The `windows` choice is a parameter so both
/// shapes stay testable on any host.
fn shell_process(windows: bool, command: &str) -> Command {
    let mut process = if windows {
        crate::util::hidden_command("cmd")
    } else if std::path::Path::new("/bin/sh").exists() {
        Command::new("/bin/sh")
    } else {
        Command::new("sh")
    };
    process.arg(if windows { "/C" } else { "-c" }).arg(command);
    process
}

#[cfg(test)]
mod shell_process_tests {
    use super::shell_process;
    use std::ffi::OsString;

    #[test]
    fn command_provider_uses_each_platform_shell_switch() {
        let unix_args: Vec<OsString> = shell_process(false, "echo hi")
            .get_args()
            .map(|arg| OsString::from(arg))
            .collect();
        assert_eq!(
            unix_args,
            vec![OsString::from("-c"), OsString::from("echo hi")]
        );

        let windows_args: Vec<OsString> = shell_process(true, "echo hi")
            .get_args()
            .map(|arg| OsString::from(arg))
            .collect();
        assert_eq!(
            windows_args,
            vec![OsString::from("/C"), OsString::from("echo hi")]
        );
    }
}

// ---------------------------------------------------------------------------
// WAV muxing and container sniffing
// ---------------------------------------------------------------------------

/// Wrap raw signed little-endian PCM in the canonical 44-byte WAV header used by the
/// oracle (`_wrap_pcm_as_wav`): RIFF/WAVE, one `fmt ` chunk, one `data` chunk.
pub fn wrap_pcm_as_wav(
    pcm: &[u8],
    sample_rate: u32,
    channels: u16,
    sample_width: u16,
) -> Result<Vec<u8>, SpeechError> {
    if sample_rate == 0 {
        return Err(SpeechError::InvalidRequest(
            "WAV sample rate must be non-zero".to_owned(),
        ));
    }
    if channels == 0 || channels > 8 {
        return Err(SpeechError::InvalidRequest(format!(
            "WAV channel count {channels} is out of range"
        )));
    }
    if !(1..=4).contains(&sample_width) {
        return Err(SpeechError::InvalidRequest(format!(
            "WAV sample width {sample_width} is out of range"
        )));
    }
    let block_align = u32::from(channels) * u32::from(sample_width);
    let byte_rate = sample_rate
        .checked_mul(block_align)
        .ok_or_else(|| SpeechError::InvalidRequest("WAV byte rate overflows u32".to_owned()))?;
    let data_len = u32::try_from(pcm.len()).map_err(|_| {
        SpeechError::InvalidRequest("PCM payload exceeds the 4 GiB WAV limit".to_owned())
    })?;
    let riff_size = 36u32
        .checked_add(data_len)
        .ok_or_else(|| SpeechError::InvalidRequest("WAV RIFF size overflows u32".to_owned()))?;

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(block_align as u16).to_le_bytes());
    out.extend_from_slice(&(sample_width * 8).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    Ok(out)
}

/// Container id from magic bytes, mirroring `speech/audio_container.py`. Only audio/AV
/// containers are claimed (a WEBP image returns `None`).
pub fn sniff_container(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        if data.len() >= 12 {
            let brand = &data[8..12];
            let is_audio =
                brand.eq_ignore_ascii_case(b"m4a ") || brand.eq_ignore_ascii_case(b"m4b ");
            return Some(if is_audio { "m4a" } else { "mp4" });
        }
        return Some("mp4");
    }
    const PREFIXES: [(&[u8], &str); 3] = [(b"OggS", "ogg"), (b"fLaC", "flac"), (b"ID3", "mp3")];
    for (prefix, container) in PREFIXES {
        if data.starts_with(prefix) {
            return Some(container);
        }
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some("wav");
    }
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        return Some(if (data[1] & 0xF6) == 0xF0 {
            "aac"
        } else {
            "mp3"
        });
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("webm");
    }
    None
}

/// Container-matching extension (`.m4a` for generic MP4), or `fallback_ext`.
pub fn sniff_audio_ext(data: &[u8], fallback_ext: &str) -> String {
    let fallback = if fallback_ext.starts_with('.') {
        fallback_ext.to_owned()
    } else {
        format!(".{fallback_ext}")
    };
    match sniff_container(data) {
        None => fallback,
        Some("mp4") => ".m4a".to_owned(),
        Some(container) => format!(".{container}"),
    }
}

pub fn mime_for_container(container: &str) -> &'static str {
    match container {
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "m4a" | "mp4" => "audio/mp4",
        "webm" => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// MIME type implied by an ElevenLabs-style output format (`mp3_44100_128`, `opus_48000_64`).
pub fn mime_for_output_format(output_format: &str) -> &'static str {
    let base = output_format
        .split('_')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match base.as_str() {
        "mp3" => "audio/mpeg",
        "opus" => "audio/ogg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        "flac" => "audio/flac",
        "m4a" | "mp4" => "audio/mp4",
        "aac" => "audio/aac",
        "webm" => "audio/webm",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Streaming transcript shaping
// ---------------------------------------------------------------------------

/// Incremental utterance cutter for streamed text deltas, matching the oracle's
/// `SentenceChunker`: a boundary after `.`/`!`/`?` followed by whitespace, or a
/// blank line; fragments shorter than `min_len` ride with the next sentence. A
/// buffer that reaches `max_len` without a boundary is flushed at the last word
/// break before the cap, so a punctuation-free reply still speaks promptly.
#[derive(Clone, Debug)]
pub struct TranscriptShaper {
    min_len: usize,
    max_len: usize,
    buffer: String,
}

impl Default for TranscriptShaper {
    fn default() -> Self {
        Self::new(DEFAULT_UTTERANCE_MIN_LEN, DEFAULT_UTTERANCE_MAX_LEN)
    }
}

impl TranscriptShaper {
    pub fn new(min_len: usize, max_len: usize) -> Self {
        Self {
            min_len: min_len.max(1),
            max_len: max_len.max(1),
            buffer: String::new(),
        }
    }

    /// `tts.streaming.min_len` (floor 1), with the default maximum.
    pub fn from_min_len(min_len: usize) -> Self {
        Self::new(min_len, DEFAULT_UTTERANCE_MAX_LEN)
    }

    pub fn min_len(&self) -> usize {
        self.min_len
    }

    pub fn max_len(&self) -> usize {
        self.max_len
    }

    pub fn pending(&self) -> &str {
        &self.buffer
    }

    /// Absorb a delta and return every complete utterance now ready to speak.
    pub fn feed(&mut self, delta: &str) -> Vec<String> {
        self.buffer.push_str(delta);
        let mut out = Vec::new();
        loop {
            let mut scan = 0usize;
            let mut emitted = false;
            while let Some((index, width)) = find_boundary(&self.buffer[scan..]) {
                let end = scan + index + width;
                let head = &self.buffer[..end];
                if head.chars().count() > self.max_len {
                    break; // Too long before this boundary; the max-length flush below wins.
                }
                if head.trim().chars().count() < self.min_len {
                    // Too short to speak alone: look past this boundary (oracle `start`).
                    scan = end;
                    continue;
                }
                out.push(head.to_owned());
                self.buffer.drain(..end);
                emitted = true;
                break;
            }
            if emitted {
                continue;
            }
            if !flush_max(&mut self.buffer, self.max_len, &mut out) {
                break;
            }
        }
        out
    }

    /// Drain the tail (end-of-text or a long idle silence).
    pub fn flush(&mut self) -> Option<String> {
        let tail = self.buffer.trim();
        let tail = if tail.is_empty() {
            None
        } else {
            Some(tail.to_owned())
        };
        self.buffer.clear();
        tail
    }
}

/// Pure helper for table tests: feed every delta, then flush.
pub fn shape_transcript(deltas: &[&str], min_len: usize, max_len: usize) -> Vec<String> {
    let mut shaper = TranscriptShaper::new(min_len, max_len);
    let mut out = Vec::new();
    for delta in deltas {
        out.extend(shaper.feed(delta));
    }
    if let Some(tail) = shaper.flush() {
        out.push(tail);
    }
    out
}

/// Byte index and width of the first boundary in `text`: a `.`/`!`/`?` followed by
/// one whitespace character (included), or a blank line (`\n\n`).
fn find_boundary(text: &str) -> Option<(usize, usize)> {
    let mut iter = text.char_indices().peekable();
    while let Some((index, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?') {
            if let Some(&(_, next)) = iter.peek() {
                if next.is_whitespace() {
                    return Some((index, ch.len_utf8() + next.len_utf8()));
                }
            }
        }
        if ch == '\n' {
            if let Some(&(_, next)) = iter.peek() {
                if next == '\n' {
                    return Some((index, 2));
                }
            }
        }
    }
    None
}

/// Flush one over-long buffer at a word break. Returns false when nothing could be
/// flushed (the caller must wait for more text).
fn flush_max(buffer: &mut String, max_len: usize, out: &mut Vec<String>) -> bool {
    let total = buffer.chars().count();
    if total <= max_len {
        return false;
    }
    let mut cut = 0usize;
    for (count, (index, _)) in buffer.char_indices().enumerate() {
        if count == max_len {
            cut = index;
            break;
        }
        cut = index;
    }
    if cut == 0 {
        // max_len is 1 (or the buffer starts with a multibyte char): cut by chars.
        cut = buffer
            .char_indices()
            .nth(max_len)
            .map(|(index, _)| index)
            .unwrap_or(buffer.len());
    }
    // Prefer the last whitespace inside the cap, but never cut at the very start.
    if let Some(split) = buffer[..cut].rfind(char::is_whitespace) {
        let first_non_whitespace = buffer.len() - buffer.trim_start().len();
        if split > first_non_whitespace {
            cut = split;
        }
    }
    let head = buffer[..cut].trim().to_owned();
    buffer.drain(..cut);
    if !head.is_empty() {
        out.push(head);
        true
    } else {
        false
    }
}

// ===========================================================================
// v1.0.4 speech delta: live auth (`speech/voice/live_auth.py`), voice-mode
// transcript guards (`speech/voice_mode_transcript.py`), and transcription
// preview/chunking (`speech/transcription/preview.py`, `chunking.py`).
// ===========================================================================

/// Live auth preferences from `speech/voice/live_auth.py`.
pub const AUTH_AUTO: &str = "auto";
pub const AUTH_SUBSCRIPTION: &str = "subscription";
pub const AUTH_API_KEY: &str = "api_key";
pub const AUTH_NOUS: &str = "nous";
pub const AUTH_MODES: &[&str] = &[AUTH_AUTO, AUTH_SUBSCRIPTION, AUTH_API_KEY];
pub const AUTH_MODES_WITH_NOUS: &[&str] = &[AUTH_AUTO, AUTH_SUBSCRIPTION, AUTH_API_KEY, AUTH_NOUS];
pub const KIND_SUBSCRIPTION: &str = "subscription";
pub const KIND_API_KEY: &str = "api_key";
pub const KIND_NOUS: &str = "nous";
pub const NOUS_NO_CREDITS: u16 = 402;
pub const NOUS_NOT_ENTITLED: u16 = 403;
pub const NOUS_TOO_MANY: u16 = 429;
pub const NOUS_LOGIN_REFUSED: u16 = 401;
/// One budget for every attempt of one session start, fallbacks included.
pub const STARTUP_BUDGET_S: Duration = Duration::from_secs(40);
/// Less time than this left is not worth another attempt.
pub const MIN_ATTEMPT_S: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveAuthMode {
    Auto,
    Subscription,
    ApiKey,
    Nous,
}

impl LiveAuthMode {
    /// Parse `voice.<engine>.auth`: unknown/unset means `auto`; `nous` only on engines
    /// with a managed route.
    pub fn parse(raw: &str, allow_nous: bool) -> Self {
        let word = raw.trim().to_ascii_lowercase().replace('-', "_");
        match word.as_str() {
            AUTH_SUBSCRIPTION => Self::Subscription,
            AUTH_API_KEY => Self::ApiKey,
            AUTH_NOUS if allow_nous => Self::Nous,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => AUTH_AUTO,
            Self::Subscription => AUTH_SUBSCRIPTION,
            Self::ApiKey => AUTH_API_KEY,
            Self::Nous => AUTH_NOUS,
        }
    }

    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Auto => &[KIND_SUBSCRIPTION, KIND_API_KEY, KIND_NOUS],
            Self::Subscription => &[KIND_SUBSCRIPTION],
            Self::ApiKey => &[KIND_API_KEY],
            Self::Nous => &[KIND_NOUS],
        }
    }
}

/// One resolved live credential. `Debug` never prints the bearer.
#[derive(Clone, PartialEq, Eq)]
pub struct LiveCredential {
    pub bearer: String,
    pub base_url: String,
    pub kind: String,
    pub source: String,
    pub key_name: String,
}

impl LiveCredential {
    pub fn new(
        bearer: impl Into<String>,
        base_url: impl Into<String>,
        kind: impl Into<String>,
        source: impl Into<String>,
        key_name: impl Into<String>,
    ) -> Self {
        Self {
            bearer: bearer.into(),
            base_url: base_url.into(),
            kind: kind.into(),
            source: source.into(),
            key_name: key_name.into(),
        }
    }
}

impl Debug for LiveCredential {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveCredential")
            .field("bearer", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("kind", &self.kind)
            .field("source", &self.source)
            .field("key_name", &self.key_name)
            .finish()
    }
}

/// How an engine's credentials are named to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineAccess {
    pub engine: &'static str,
    pub account: &'static str,
    pub vendor: &'static str,
    pub config_key: &'static str,
    pub sign_in: &'static str,
    pub nous: bool,
}

impl EngineAccess {
    pub fn new(
        engine: &'static str,
        account: &'static str,
        vendor: &'static str,
        config_key: &'static str,
        sign_in: &'static str,
        nous: bool,
    ) -> Self {
        Self {
            engine,
            account,
            vendor,
            config_key,
            sign_in,
            nous,
        }
    }
}

/// The credentials to try, in preference order, skipping empty bearers.
pub fn ordered_live_credentials<'a>(
    mode: LiveAuthMode,
    subscription: Option<&'a LiveCredential>,
    api_key: Option<&'a LiveCredential>,
    nous: Option<&'a LiveCredential>,
) -> Vec<&'a LiveCredential> {
    let pick = |kind: &str| match kind {
        KIND_SUBSCRIPTION => subscription,
        KIND_API_KEY => api_key,
        KIND_NOUS => nous,
        _ => None,
    };
    mode.kinds()
        .iter()
        .filter_map(|kind| pick(kind))
        .filter(|cred| !cred.bearer.is_empty())
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveAccessStatus {
    pub available: bool,
    pub reason: Option<String>,
    pub source: Option<String>,
    pub auth: String,
    pub credentials: BTreeMap<String, bool>,
}

pub fn live_access_status(
    access: &EngineAccess,
    preference: LiveAuthMode,
    subscription: Option<&LiveCredential>,
    api_key: Option<&LiveCredential>,
    missing_reason: &str,
    nous: Option<&LiveCredential>,
) -> LiveAccessStatus {
    let candidates = ordered_live_credentials(preference, subscription, api_key, nous);
    let has_sub = subscription.map(|c| !c.bearer.is_empty()).unwrap_or(false);
    let has_key = api_key.map(|c| !c.bearer.is_empty()).unwrap_or(false);
    let mut credentials = BTreeMap::new();
    credentials.insert(KIND_SUBSCRIPTION.to_owned(), has_sub);
    credentials.insert(KIND_API_KEY.to_owned(), has_key);
    if access.nous {
        credentials.insert(
            KIND_NOUS.to_owned(),
            nous.map(|c| !c.bearer.is_empty()).unwrap_or(false),
        );
    }
    let reason = if !candidates.is_empty() {
        None
    } else if preference == LiveAuthMode::Nous {
        Some(format!(
            "{} is set to use your Nous credits: sign in to a Nous account with paid access (hermes auth add nous), or set {} to auto",
            access.engine, access.config_key
        ))
    } else if preference == LiveAuthMode::Subscription {
        Some(format!(
            "{} is set to use your {} sign-in: sign in ({}){}",
            access.engine,
            access.account,
            access.sign_in,
            if has_key {
                format!(
                    ", or set {} to api_key to use your {} API key",
                    access.config_key, access.vendor
                )
            } else {
                String::new()
            }
        ))
    } else if preference == LiveAuthMode::ApiKey {
        Some(format!(
            "{} is set to use an {} API key: add one{}",
            access.engine,
            access.vendor,
            if has_sub {
                format!(
                    ", or set {} to auto to use your {} sign-in",
                    access.config_key, access.account
                )
            } else {
                String::new()
            }
        ))
    } else {
        Some(missing_reason.to_owned())
    };
    LiveAccessStatus {
        available: !candidates.is_empty(),
        reason,
        source: candidates.first().map(|cred| cred.source.clone()),
        auth: preference.as_str().to_owned(),
        credentials,
    }
}

/// The vendor's own sentence in an error body.
pub fn vendor_reason(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return body.trim().to_owned();
    };
    if let Value::Object(map) = &value {
        for key in ["detail", "error"] {
            if let Some(node) = map.get(key) {
                if let Some(text) = node.as_str() {
                    if !text.trim().is_empty() {
                        return text.trim().to_owned();
                    }
                } else if let Some(text) = node.get("message").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        return text.trim().to_owned();
                    }
                }
            }
        }
    }
    body.trim().to_owned()
}

fn mentions_key_or_scope(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("permission")
        || lower.contains("scope")
}

fn mentions_key(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("apikey")
}

/// A vendor's answer to a bad, revoked or under-scoped key.
pub fn rejects_key(status: u16, body: &str) -> bool {
    let reason = vendor_reason(body);
    if status == 401 {
        return true;
    }
    if status == 400 {
        return mentions_key(&reason);
    }
    if status == 403 && mentions_key_or_scope(&reason) {
        // Billing, region and WAF refusals share the status and are not fixed by a new key.
        let lower = reason.to_ascii_lowercase();
        return !(lower.contains("billing")
            || lower.contains("region")
            || lower.contains("quota")
            || lower.contains("spending"));
    }
    false
}

/// The vendor answered (or failed to answer) a session request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorRefusal {
    /// HTTP status; `0` means the vendor was unreachable.
    pub status: u16,
    pub detail: String,
}

impl VendorRefusal {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }

    pub fn unreachable(detail: impl Into<String>) -> Self {
        Self::new(0, detail)
    }

    fn is_unreachable(&self) -> bool {
        self.status == 0
    }
}

impl Display for VendorRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.status, self.detail)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveFallback {
    pub reason: &'static str,
    pub status: Option<u16>,
    pub detail: String,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveOpenError {
    KeyRejected { key: String, message: String },
    Failed(String),
}

impl LiveOpenError {
    pub fn message(&self) -> &str {
        match self {
            Self::KeyRejected { message, .. } | Self::Failed(message) => message,
        }
    }
}

impl Display for LiveOpenError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for LiveOpenError {}

pub fn nous_refusal_message(access: &EngineAccess, exc: &VendorRefusal) -> String {
    let said = vendor_reason(&exc.detail);
    let (what, way_out) = match exc.status {
        NOUS_NO_CREDITS => (
            "you are out of Nous credits",
            format!(
                "Top up your Nous account, or add an {} API key",
                access.vendor
            ),
        ),
        NOUS_NOT_ENTITLED => (
            "live voice on Nous credits needs a paid Nous subscription or purchased credits",
            format!(
                "Upgrade your Nous plan, or add an {} API key",
                access.vendor
            ),
        ),
        NOUS_TOO_MANY => (
            "your Nous account has too many live calls open",
            "Hang up another live call and try again".to_owned(),
        ),
        NOUS_LOGIN_REFUSED => (
            "Nous refused your login",
            "Sign in again (hermes auth add nous)".to_owned(),
        ),
        _ => (
            "the Nous tool gateway refused the call",
            "Try again in a moment".to_owned(),
        ),
    };
    format!(
        "{}: {} ({}: {}). {}.",
        access.engine, what, exc.status, said, way_out
    )
}

pub fn refusal_message(
    access: &EngineAccess,
    preference: LiveAuthMode,
    cred: &LiveCredential,
    exc: &VendorRefusal,
    has_key: bool,
) -> String {
    if cred.kind == KIND_NOUS {
        return nous_refusal_message(access, exc);
    }
    if cred.kind != KIND_SUBSCRIPTION {
        return format!(
            "{} session creation failed ({}): {}",
            access.engine,
            exc.status,
            vendor_reason(&exc.detail)
        );
    }
    let what = if exc.status == NOUS_TOO_MANY {
        format!("your {} plan's voice allowance is used up", access.account)
    } else {
        format!(
            "{} refused your {} sign-in for voice",
            access.vendor, access.account
        )
    };
    let way_out = if has_key && preference == LiveAuthMode::Subscription {
        format!(
            "Set {} to use your {} API key in Settings → Voice ({}: api_key)",
            access.engine, access.vendor, access.config_key
        )
    } else {
        format!(
            "Add an {} API key to keep talking (billed per minute by {})",
            access.vendor, access.vendor
        )
    };
    format!(
        "{}: {} ({}: {}). {}.",
        access.engine, what, exc.status, exc.detail, way_out
    )
}

fn key_rejected_message(
    access: &EngineAccess,
    vendor: &str,
    status: u16,
    reason: &str,
    key: &str,
) -> String {
    let said = reason
        .trim()
        .split_once(". ")
        .map(|(first, _)| first.to_owned())
        .unwrap_or_else(|| reason.trim().to_owned());
    let said = said.trim_end_matches('.').to_owned();
    let where_ = if key.starts_with("voice.") {
        format!("{key} in config.yaml")
    } else {
        format!("your {vendor} API key ({key}) in Settings → Providers → API keys")
    };
    format!(
        "{}: {} rejected the API key ({}: {}). Replace {}.",
        access.engine, vendor, status, said, where_
    )
}

fn refused_error(
    access: &EngineAccess,
    preference: LiveAuthMode,
    cred: &LiveCredential,
    exc: &VendorRefusal,
    api_key_exists: bool,
) -> LiveOpenError {
    if exc.is_unreachable() {
        let where_ = match cred.kind.as_str() {
            KIND_NOUS => "the Nous tool gateway",
            KIND_SUBSCRIPTION => access.account,
            _ => access.vendor,
        };
        return LiveOpenError::Failed(format!(
            "{}: could not reach {} ({}). Check your connection and try again.",
            access.engine, where_, exc.detail
        ));
    }
    if cred.kind == KIND_API_KEY && rejects_key(exc.status, &exc.detail) {
        let reason = vendor_reason(&exc.detail);
        return LiveOpenError::KeyRejected {
            key: cred.key_name.clone(),
            message: key_rejected_message(
                access,
                access.vendor,
                exc.status,
                &reason,
                &cred.key_name,
            ),
        };
    }
    LiveOpenError::Failed(refusal_message(
        access,
        preference,
        cred,
        exc,
        api_key_exists,
    ))
}

/// Run `attempt` with each credential in turn under one startup budget. Under `auto`
/// any failure moves on while at least `MIN_ATTEMPT_S` remains; explicit picks and the
/// last credential's failure raise. Returns the result and a fallback notice when moved.
#[allow(clippy::too_many_arguments)]
pub fn open_with_fallback<T, F>(
    access: &EngineAccess,
    preference: LiveAuthMode,
    candidates: &[&LiveCredential],
    api_key_exists: bool,
    attempt_cap: Duration,
    startup_budget: Duration,
    mut attempt: F,
) -> Result<(T, Option<LiveFallback>), LiveOpenError>
where
    F: FnMut(&LiveCredential, Duration) -> Result<T, VendorRefusal>,
{
    let Some((last, earlier)) = candidates.split_last() else {
        return Err(LiveOpenError::Failed(format!(
            "{}: no live credential is configured",
            access.engine
        )));
    };
    let deadline = Instant::now() + startup_budget;
    let timeout = |cap: Duration| cap.min(deadline.saturating_duration_since(Instant::now()));
    let mut fallback: Option<LiveFallback> = None;
    for (cred, following) in earlier
        .iter()
        .map(|cred| *cred)
        .zip(candidates.iter().skip(1).copied())
    {
        match attempt(cred, timeout(attempt_cap)) {
            Ok(result) => return Ok((result, fallback)),
            Err(exc) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if preference != LiveAuthMode::Auto || remaining < MIN_ATTEMPT_S {
                    return Err(refused_error(
                        access,
                        preference,
                        cred,
                        &exc,
                        api_key_exists,
                    ));
                }
                let quota = if cred.kind == KIND_NOUS {
                    exc.status == NOUS_NO_CREDITS
                } else {
                    exc.status == 429
                };
                let detail = if cred.kind == KIND_SUBSCRIPTION {
                    exc.detail.clone()
                } else {
                    vendor_reason(&exc.detail)
                };
                fallback = Some(LiveFallback {
                    reason: if quota { "quota" } else { "refused" },
                    status: if exc.status == 0 {
                        None
                    } else {
                        Some(exc.status)
                    },
                    detail,
                    from: cred.kind.clone(),
                    to: following.kind.clone(),
                });
            }
        }
    }
    match attempt(last, timeout(attempt_cap)) {
        Ok(result) => Ok((result, fallback)),
        Err(exc) => Err(refused_error(
            access,
            preference,
            last,
            &exc,
            api_key_exists,
        )),
    }
}

// --- voice-mode transcript guards (`speech/voice_mode_transcript.py`) ---

const WHISPER_HALLUCINATIONS: &[&str] = &[
    "thank you",
    "thanks for watching",
    "subscribe to my channel",
    "like and subscribe",
    "please subscribe",
    "thank you for watching",
    "bye",
    "you",
    "the end",
    "продолжение следует",
    "sous-titres",
    "sous-titres réalisés par la communauté d'amara.org",
    "sottotitoli creati dalla comunità amara.org",
    "untertitel von stephanie geiges",
    "amara.org",
    "www.mooji.org",
    "ご視聴ありがとうございました",
];

const DEFAULT_VOICE_STOP_PHRASES: &[&str] = &["stop"];
const TTS_ECHO_SIMILARITY_THRESHOLD: f64 = 0.6;
const MIN_FRAGMENT_LENGTH_FOR_ECHO: usize = 10;

/// Check if a transcript is a known Whisper hallucination on silence.
pub fn is_whisper_hallucination(transcript: &str) -> bool {
    let cleaned = transcript.trim().to_lowercase();
    if cleaned.is_empty() {
        return true;
    }
    let bare = cleaned.trim_end_matches(['.', '!']);
    if WHISPER_HALLUCINATIONS.contains(&bare) {
        return true;
    }
    if cleaned
        .chars()
        .all(|c| c.is_ascii_punctuation() || c.is_whitespace() || matches!(c, '.' | ',' | '!'))
    {
        // Mirrors the repeated-hallucination regex for punctuation-only outputs.
        return !cleaned.chars().any(|c| c.is_alphanumeric());
    }
    let words: Vec<&str> = cleaned
        .split(|c: char| !c.is_alphabetic())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return true;
    }
    let allowed = ["thank", "you", "thanks", "bye", "ok", "okay", "the", "end"];
    let mut index = 0;
    while index < words.len() {
        if words[index] == "the" && words.get(index + 1) == Some(&"end") {
            index += 2;
        } else if words[index] != "the" && allowed.contains(&words[index]) {
            index += 1;
        } else {
            return false;
        }
    }
    true
}

/// True when the cleaned transcript exactly equals a configured stop phrase.
pub fn is_voice_stop_phrase(transcript: &str, stop_phrases: &[&str]) -> bool {
    let cleaned = transcript
        .trim()
        .to_lowercase()
        .trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | '!' | '?' | ';' | ':' | ' ' | '\t' | '\n' | '"' | '\''
            )
        })
        .to_owned();
    if cleaned.is_empty() {
        return false;
    }
    stop_phrases
        .iter()
        .any(|phrase| phrase.trim().to_lowercase() == cleaned)
}

/// One-line voice-chat stop hint using the first configured phrase.
pub fn voice_stop_hint(stop_phrases: &[&str]) -> String {
    match stop_phrases.first() {
        Some(phrase) => format!("Say \"{phrase}\" to end the voice chat."),
        None => String::new(),
    }
}

fn echo_normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn sequence_ratio(a: &[char], b: &[char]) -> f64 {
    fn longest_match(
        a: &[char],
        b: &[char],
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> Option<(usize, usize, usize)> {
        let (mut best_i, mut best_j, mut best_size) = (alo, blo, 0usize);
        for i in alo..ahi {
            for j in blo..bhi {
                let mut size = 0usize;
                while i + size < ahi && j + size < bhi && a[i + size] == b[j + size] {
                    size += 1;
                }
                if size > best_size {
                    best_i = i;
                    best_j = j;
                    best_size = size;
                }
            }
        }
        (best_size > 0).then_some((best_i, best_j, best_size))
    }
    fn recurse(
        a: &[char],
        b: &[char],
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
        total: &mut usize,
    ) {
        if alo >= ahi || blo >= bhi {
            return;
        }
        let Some((i, j, size)) = longest_match(a, b, alo, ahi, blo, bhi) else {
            return;
        };
        *total += size;
        if alo < i && blo < j {
            recurse(a, b, alo, i, blo, j, total);
        }
        if i + size < ahi && j + size < bhi {
            recurse(a, b, i + size, ahi, j + size, bhi, total);
        }
    }
    let mut total = 0usize;
    recurse(a, b, 0, a.len(), 0, b.len(), &mut total);
    let denom = a.len() + b.len();
    if denom == 0 {
        0.0
    } else {
        (2 * total) as f64 / denom as f64
    }
}

/// True when a playback-phase transcript looks like a self-capture of Hermes' own TTS.
/// Long replies are matched by sliding a transcript-sized window across the spoken text.
pub fn is_tts_echo(transcript: &str, spoken_text: &str, threshold: f64) -> bool {
    let a_norm = echo_normalize(transcript);
    let b_norm = echo_normalize(spoken_text);
    if a_norm.is_empty() || b_norm.is_empty() {
        return false;
    }
    let a: Vec<char> = a_norm.chars().collect();
    let b: Vec<char> = b_norm.chars().collect();
    let similar = |x: &[char], y: &[char]| sequence_ratio(x, y) >= threshold;
    if similar(&a, &b) {
        return true;
    }
    if a.len() < MIN_FRAGMENT_LENGTH_FOR_ECHO || a.len() >= b.len() {
        return false;
    }
    (0..=b.len() - a.len()).any(|start| similar(&a, &b[start..start + a.len()]))
}

// --- transcription preview and chunking (`speech/transcription/{preview,chunking}.py`) ---

pub const STT_INPUT_RATE: u32 = 16_000;
pub const PREVIEW_INTERVAL_S: f64 = 0.7;
pub const PREVIEW_MIN_AUDIO_S: f64 = 0.6;
pub const PREVIEW_MAX_AUDIO_S: f64 = 30.0;
pub const PREVIEW_ONLY: &str = "live preview only: transcribe the recorded clip";
pub const SPEECH_RMS: f64 = 500.0;
const STT_MB: usize = 1024 * 1024;
const STT_DEFAULT_MAX_FILE_SIZE: usize = 20 * STT_MB;
const STT_SEGMENT_HEADROOM: f64 = 0.9;
const STT_MAX_SILENCE_LOOKBACK_SECONDS: f64 = 60.0;

fn stt_bytes_per_second() -> usize {
    STT_INPUT_RATE as usize * 2
}

/// Whether any 100 ms window of s16le PCM is louder than a quiet room.
pub fn has_speech(pcm: &[u8]) -> bool {
    let window_bytes = stt_bytes_per_second() / 10;
    if window_bytes == 0 || pcm.len() < window_bytes {
        return false;
    }
    let threshold = (SPEECH_RMS * SPEECH_RMS) as u64;
    let mut start = 0usize;
    while start + window_bytes <= pcm.len() {
        let window = &pcm[start..start + window_bytes];
        let samples = window_bytes / 2;
        let mut sum: u64 = 0;
        for chunk in window.chunks_exact(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i64;
            sum += (sample * sample) as u64;
        }
        if sum as f64 / samples as f64 >= threshold as f64 {
            return true;
        }
        start += window_bytes;
    }
    false
}

fn is_echo_noise_char(c: char) -> bool {
    !c.is_alphanumeric() && c != '_' && !c.is_whitespace()
}

/// A partial as shown: a cut-off clip's trailing punctuation-only tokens dropped.
pub fn shown_text(transcript: &str) -> String {
    let mut text = transcript.trim().to_owned();
    loop {
        let trimmed_len = text.trim_end().len();
        let trimmed = &text[..trimmed_len];
        let Some(ws) = trimmed.rfind(char::is_whitespace) else {
            break;
        };
        let tail = &trimmed[ws..];
        let token = tail.trim();
        if token.is_empty() || !token.chars().all(is_echo_noise_char) {
            break;
        }
        text = trimmed[..ws].trim_end().to_owned();
    }
    text
}

/// Would a re-transcribe live preview open for this STT configuration?
#[allow(clippy::too_many_arguments)]
pub fn stt_preview_available(
    stt_enabled: bool,
    provider: &str,
    streaming_available: bool,
    voice_streaming_stt: Option<&str>,
    purpose: &str,
    stt_streaming: bool,
) -> bool {
    if !stt_enabled || streaming_available || provider == "none" {
        return false;
    }
    let mode = voice_streaming_stt
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if provider == "local" || provider == "local_command" {
        return mode != "off";
    }
    mode == "on" || (purpose == "dictation" && stt_streaming)
}

/// `(max_bytes, max_seconds or None)` for one cloud STT request.
pub fn stt_upload_limit(provider: &str, model: Option<&str>) -> (usize, Option<f64>) {
    let max_bytes = match provider {
        "openai" => 25 * STT_MB,
        "groq" => 25 * STT_MB,
        "mistral" => 500 * STT_MB,
        "xai" => 500 * STT_MB,
        "elevenlabs" => 5 * 1024 * STT_MB - 1,
        "gemini" => 70 * STT_MB,
        _ => STT_DEFAULT_MAX_FILE_SIZE,
    };
    let max_seconds = match provider {
        "mistral" => Some(3600.0),
        "openai" => match model.unwrap_or("") {
            "gpt-4o-transcribe" | "gpt-4o-mini-transcribe" => Some(450.0),
            "whisper-1" => Some(600.0),
            _ => None,
        },
        _ => None,
    };
    (max_bytes, max_seconds)
}

/// Cut times giving segments no longer than `target`, each at the latest pause before the ideal cut.
pub fn stt_cut_points(duration: f64, target: f64, silences: &[f64]) -> Vec<f64> {
    if target <= 0.0 || !duration.is_finite() || !target.is_finite() {
        return Vec::new();
    }
    let mut cuts = Vec::new();
    let mut position = 0.0;
    let lookback = STT_MAX_SILENCE_LOOKBACK_SECONDS.min(target / 4.0);
    while duration - position > target {
        let ideal = position + target;
        let nearby = silences
            .iter()
            .copied()
            .filter(|s| *s >= ideal - lookback && *s <= ideal && *s > position)
            .fold(None::<f64>, |best, s| Some(best.map_or(s, |b| b.max(s))));
        position = nearby.unwrap_or(ideal);
        cuts.push(position);
    }
    cuts
}

/// Fraction of a request cap usable per split segment.
pub fn stt_segment_target(
    max_bytes: usize,
    compact_bytes: usize,
    duration: f64,
    max_seconds: Option<f64>,
) -> f64 {
    if compact_bytes == 0 {
        return 0.0;
    }
    let mut target = max_bytes as f64 * STT_SEGMENT_HEADROOM * duration / compact_bytes as f64;
    if let Some(seconds) = max_seconds {
        target = target.min(seconds * STT_SEGMENT_HEADROOM);
    }
    target
}

/// A speech-to-text provider pair already checked by the caller (v1.0.5
/// `speech.transcription.transcriber`: `_transcribe_prepared_audio(..., route=...)`).
#[derive(Debug, Clone, PartialEq)]
pub struct PinnedSttRoute {
    pub provider: String,
    pub stt_config: serde_json::Value,
}

/// Use the caller's pinned route when present; load profile configuration only on a miss.
pub fn resolve_stt_route<F>(pinned: Option<&PinnedSttRoute>, load: F) -> PinnedSttRoute
where
    F: FnOnce() -> PinnedSttRoute,
{
    match pinned {
        Some(route) => route.clone(),
        None => load(),
    }
}
