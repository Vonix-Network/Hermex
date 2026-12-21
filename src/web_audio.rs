//! Audio relay routes: transcription, client voice config, live sessions, ElevenLabs,
//! TTS speak and warm-up leases. Speech synthesis uses the configured provider in
//! `src/speech.rs`; WebSocket upgrades answer typed 426 JSON errors.

use crate::home::ProfileHome;
use crate::speech::{
    ElevenLabsClient, SpeechError, SpeechRequest, TtsConfig, DEFAULT_ELEVENLABS_BASE_URL,
};
use crate::web_common::{config_file, detail, env_value, json_body, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::time::Duration;

fn tts_section(home: &ProfileHome) -> Value {
    config_file(home)
        .get("tts")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn tts_config(home: &ProfileHome) -> TtsConfig {
    let tts = tts_section(home);
    let provider = tts
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    let timeout_secs = tts
        .get("timeout_seconds")
        .or_else(|| tts.get("timeout"))
        .and_then(Value::as_f64)
        .filter(|value| *value > 0.0 && *value <= 300.0)
        .unwrap_or(45.0);
    match provider.as_str() {
        "" => TtsConfig::disabled("No text-to-speech provider is configured for this profile."),
        "disabled" => TtsConfig::disabled(
            tts.get("disabled_hint")
                .and_then(Value::as_str)
                .unwrap_or("Text-to-speech is disabled for this profile."),
        ),
        "elevenlabs" => {
            let key = env_value(home, "ELEVENLABS_API_KEY").unwrap_or_default();
            let mut config =
                TtsConfig::elevenlabs(key).with_timeout(Duration::from_secs_f64(timeout_secs));
            if let Some(voice_id) = tts
                .get("voice_id")
                .or_else(|| tts.get("elevenlabs").and_then(|v| v.get("voice_id")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                config = config.with_voice_id(voice_id);
            }
            if let Some(model_id) = tts
                .get("model_id")
                .or_else(|| tts.get("elevenlabs").and_then(|v| v.get("model_id")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                config = config.with_model_id(model_id);
            }
            if let Some(output_format) = tts
                .get("output_format")
                .or_else(|| tts.get("elevenlabs").and_then(|v| v.get("output_format")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                config = config.with_output_format(output_format);
            }
            if let Some(base_url) = tts
                .get("base_url")
                .or_else(|| tts.get("elevenlabs").and_then(|v| v.get("base_url")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                config = config.with_base_url(base_url);
            }
            config
        }
        other => {
            let entry = tts
                .get("providers")
                .and_then(|providers| providers.get(other));
            let command = entry
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            match command {
                Some(command) => {
                    let mut config = TtsConfig::command(command)
                        .with_timeout(Duration::from_secs_f64(timeout_secs));
                    if let Some(output_format) = entry
                        .and_then(|value| value.get("output_format"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        config = config.with_output_format(output_format);
                    }
                    config
                }
                None => TtsConfig::disabled(format!(
                    "TTS provider '{other}' has no command configured."
                )),
            }
        }
    }
}

fn speak_failure(error: SpeechError) -> Response {
    match error {
        SpeechError::Disabled { hint } => detail(400, hint),
        SpeechError::MissingApiKey { env_var } => detail(
            400,
            format!("{env_var} is not configured for this profile."),
        ),
        SpeechError::InvalidRequest(message) => detail(400, message),
        SpeechError::InvalidVoiceId(voice_id) => {
            detail(400, format!("Invalid voice_id '{voice_id}'"))
        }
        other => detail(502, other.to_string()),
    }
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/audio/") {
        return None;
    }
    Some(route(request, home, &path["/api/audio".len()..]))
}

fn route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    match rest {
        "/transcribe" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let data_url = body
                .get("data_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !data_url.starts_with("data:") || !data_url.contains(',') {
                return detail(400, "Invalid audio payload");
            }
            let (header, encoded) = data_url.split_at(data_url.find(',').unwrap_or(0));
            let encoded = &encoded[1..];
            if !header.contains(";base64") {
                return detail(400, "Audio payload must be base64 encoded");
            }
            let mime = body
                .get("mime_type")
                .and_then(Value::as_str)
                .or_else(|| {
                    header
                        .strip_prefix("data:")
                        .and_then(|h| h.split(';').next())
                })
                .unwrap_or("audio/webm")
                .split(';')
                .next()
                .unwrap_or("audio/webm")
                .trim()
                .to_ascii_lowercase();
            if !(mime.starts_with("audio/") || mime == "video/webm") {
                return detail(400, "Payload must be an audio recording");
            }
            use base64::Engine;
            let bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
                Ok(bytes) => bytes,
                Err(_) => return detail(400, "Audio payload is not valid base64"),
            };
            if bytes.is_empty() {
                return detail(400, "Audio recording is empty");
            }
            if bytes.len() > 25 * 1024 * 1024 {
                return detail(413, "Audio recording is too large");
            }
            detail(
                400,
                "No speech-to-text provider is configured for this profile.",
            )
        }
        "/voice-config" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let cfg = config_file(home);
            let stt = cfg
                .get("stt")
                .and_then(|v| v.get("mode"))
                .and_then(Value::as_str)
                .unwrap_or("relay");
            let tts = cfg
                .get("tts")
                .and_then(|v| v.get("mode"))
                .and_then(Value::as_str)
                .unwrap_or("relay");
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "stt": {"mode": if stt == "client_direct" { "client_direct" } else { "relay" }},
                    "tts": {"mode": if tts == "client_direct" { "client_direct" } else { "relay" }},
                }),
            )
        }
        "/voice-live/status" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let cfg = config_file(home);
            let selected = cfg
                .get("voice")
                .and_then(|v| v.get("live"))
                .and_then(|v| v.get("engine"))
                .and_then(Value::as_str)
                .unwrap_or("off");
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "selected": selected,
                    "mode": selected,
                    "engines": [],
                    "greeting": "",
                }),
            )
        }
        "/voice-live/session" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let engine = body
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if engine.is_empty() {
                return detail(400, "engine is required");
            }
            detail(503, "No live voice engine is configured for this profile.")
        }
        "/voice-live/release" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let engine = body
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if engine.is_empty() {
                return detail(400, "engine is required");
            }
            Response::json(
                200,
                &json!({"ok": true, "engine": engine, "released": false}),
            )
        }
        "/voice-live/gemini/models" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "available": false,
                    "models": [],
                    "default": "models/gemini-2.5-flash-native-audio-preview-09-2025",
                }),
            )
        }
        "/elevenlabs/voices" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let Some(key) = env_value(home, "ELEVENLABS_API_KEY")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            else {
                return Response::json(200, &json!({"available": false, "voices": []}));
            };
            let tts = tts_section(home);
            let base_url = tts
                .get("base_url")
                .or_else(|| tts.get("elevenlabs").and_then(|v| v.get("base_url")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(DEFAULT_ELEVENLABS_BASE_URL);
            let client = ElevenLabsClient::new(key, base_url).with_timeout(Duration::from_secs(10));
            match client.list_voices() {
                Ok(voices) => {
                    let rows: Vec<Value> = voices
                        .into_iter()
                        .map(|voice| {
                            json!({
                                "voice_id": voice.voice_id,
                                "name": voice.name,
                                "labels": voice.labels,
                            })
                        })
                        .collect();
                    Response::json(200, &json!({"available": true, "voices": rows}))
                }
                Err(error) => detail(502, format!("ElevenLabs voices request failed: {error}")),
            }
        }
        "/speak" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let text = body
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return detail(400, "Text is required");
            }
            let config = tts_config(home);
            let provider = match config.provider() {
                Ok(provider) => provider,
                Err(error) => return speak_failure(error),
            };
            let voice = body
                .get("voice_id")
                .or_else(|| body.get("voice"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let speed = body.get("speed").and_then(Value::as_f64);
            let mut speech = SpeechRequest::new(text);
            if let Some(voice) = voice {
                speech = speech.with_voice(voice);
            }
            if let Some(speed) = speed {
                speech = speech.with_speed(speed as f32);
            }
            match provider.synthesize(&speech) {
                Ok(audio) => {
                    use base64::Engine;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&audio.bytes);
                    let data_url = format!("data:{};base64,{encoded}", audio.mime);
                    Response::json(
                        200,
                        &json!({
                            "ok": true,
                            "data_url": data_url,
                            "audio": encoded,
                            "mime": audio.mime,
                            "mime_type": audio.mime,
                            "duration_hint_ms": audio.duration_hint_ms,
                        }),
                    )
                }
                Err(error) => speak_failure(error),
            }
        }
        "/tts-lease" | "/stt-lease" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let lease = body
                .get("lease")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if lease.is_empty() {
                return detail(400, "lease is required");
            }
            let active = body.get("active").and_then(Value::as_bool).unwrap_or(false);
            Response::json(200, &json!({"ok": true, "lease": lease, "active": active}))
        }
        "/speak-stream" | "/transcribe-stream" => Response::json(
            426,
            &json!({"detail": "This endpoint is a WebSocket; connect with an Upgrade request.", "code": "upgrade_required"}),
        ),
        _ => detail(404, "not found"),
    }
}
