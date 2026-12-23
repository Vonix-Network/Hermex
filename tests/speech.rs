//! Speech lane acceptance tests: real loopback HTTP for the ElevenLabs shape, real child
//! processes for the command provider, byte-exact WAV muxing, and table-driven transcript
//! shaping. No mocks, no external network.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hermes_agent_rs::speech::{
    mime_for_container, mime_for_output_format, parse_voices_body, shape_transcript,
    sniff_audio_ext, sniff_container, wrap_pcm_as_wav, CommandProvider, ElevenLabsClient,
    SpeechAudio, SpeechError, SpeechRequest, TranscriptShaper, TtsConfig, TtsProvider,
    TtsProviderKind, DEFAULT_ELEVENLABS_MODEL_ID, DEFAULT_ELEVENLABS_VOICE_ID,
};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Loopback HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn spawn_server(
    status: &'static str,
    content_type: Option<&'static str>,
    response_body: Vec<u8>,
) -> (String, JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener binds");
    let address = listener.local_addr().expect("listener has an address");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("client connects");
        let request = read_request(&mut stream);
        let mut response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        if let Some(content_type) = content_type {
            response.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        response.push_str(&format!("Content-Length: {}\r\n\r\n", response_body.len()));
        stream
            .write_all(response.as_bytes())
            .expect("response head");
        stream.write_all(&response_body).expect("response body");
        stream.flush().expect("response flushes");
        request
    });
    (format!("http://{address}"), handle)
}

fn read_request(stream: &mut TcpStream) -> CapturedRequest {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).expect("request line");
    let mut parts = request_line.trim_end().splitn(3, ' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header line");
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).expect("request body");
    CapturedRequest {
        method,
        target,
        headers,
        body,
    }
}

fn header<'a>(request: &'a CapturedRequest, name: &str) -> &'a str {
    request.headers.get(name).map(String::as_str).unwrap_or("")
}

// ---------------------------------------------------------------------------
// ElevenLabs request shape
// ---------------------------------------------------------------------------

#[test]
fn elevenlabs_synthesis_request_matches_the_documented_shape() {
    let audio_body = b"ID3\x04\x00\x00fake-mp3".to_vec();
    let (base_url, server) = spawn_server("200 OK", Some("audio/mpeg"), audio_body.clone());
    let client = ElevenLabsClient::new("test-key-123", base_url);

    let audio = client
        .synthesize(&SpeechRequest {
            text: "Hello there",
            voice: None,
            speed: Some(1.2),
        })
        .expect("synthesis succeeds");

    let request = server.join().expect("server thread");
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        format!("/v1/text-to-speech/{DEFAULT_ELEVENLABS_VOICE_ID}")
    );
    assert_eq!(header(&request, "xi-api-key"), "test-key-123");
    assert_eq!(header(&request, "accept"), "audio/mpeg");
    assert_eq!(header(&request, "content-type"), "application/json");
    let body: Value = serde_json::from_slice(&request.body).expect("request body is JSON");
    assert_eq!(
        body,
        json!({
            "text": "Hello there",
            "model_id": DEFAULT_ELEVENLABS_MODEL_ID,
            "voice_settings": {
                "stability": 0.5,
                "similarity_boost": 0.75,
                "speed": 1.2
            }
        })
    );

    assert_eq!(audio.bytes, audio_body);
    assert_eq!(audio.mime, "audio/mpeg");
    assert_eq!(audio.duration_hint_ms, None);
}

#[test]
fn elevenlabs_voice_override_is_validated_before_it_reaches_the_path() {
    let (base_url, server) = spawn_server("200 OK", Some("audio/ogg"), b"OggS".to_vec());
    let client = ElevenLabsClient::new("test-key-123", base_url);
    let audio = client
        .synthesize(&SpeechRequest::new("hi").with_voice("abcdefgh12"))
        .expect("synthesis succeeds");
    assert_eq!(audio.mime, "audio/ogg");
    let request = server.join().expect("server thread");
    assert_eq!(request.target, "/v1/text-to-speech/abcdefgh12");

    for bad in ["short", "../../etc/passwd", "has-dash-1234"] {
        let error = ElevenLabsClient::new("key", "http://127.0.0.1:1")
            .build_request(&SpeechRequest::new("hi").with_voice(bad))
            .expect_err("invalid voice id is refused");
        assert!(matches!(error, SpeechError::InvalidVoiceId(_)), "{bad:?}");
    }
}

#[test]
fn elevenlabs_speed_is_clamped_to_the_oracle_band() {
    let client = ElevenLabsClient::new("key", "http://127.0.0.1:1");
    let slow = client
        .build_request(&SpeechRequest::new("hi").with_speed(0.1))
        .expect("request builds");
    let slow: Value = serde_json::from_slice(&slow.body).expect("json");
    assert_eq!(slow["voice_settings"]["speed"], 0.25);

    let fast = client
        .build_request(&SpeechRequest::new("hi").with_speed(9.0))
        .expect("request builds");
    let fast: Value = serde_json::from_slice(&fast.body).expect("json");
    assert_eq!(fast["voice_settings"]["speed"], 4.0);

    let nan = client
        .build_request(&SpeechRequest::new("hi").with_speed(f32::NAN))
        .expect_err("NaN speed is refused");
    assert!(matches!(nan, SpeechError::InvalidRequest(_)));
}

#[test]
fn elevenlabs_output_format_drives_accept_and_default_mime() {
    let (base_url, server) = spawn_server("200 OK", None, b"OggSdata".to_vec());
    let client = ElevenLabsClient::new("key", base_url).with_output_format("opus_48000_64");
    let audio = client
        .synthesize(&SpeechRequest::new("hi"))
        .expect("synthesis succeeds");
    let request = server.join().expect("server thread");
    assert_eq!(header(&request, "accept"), "audio/ogg");
    assert_eq!(audio.mime, "audio/ogg");
}

#[test]
fn elevenlabs_api_error_maps_to_the_vendor_sentence() {
    let (base_url, server) = spawn_server(
        "401 Unauthorized",
        Some("application/json"),
        br#"{"detail":{"message":"Invalid API key","status":"invalid_api_key"}}"#.to_vec(),
    );
    let client = ElevenLabsClient::new("sk-live-TOPSECRET", base_url);
    let error = client
        .synthesize(&SpeechRequest::new("hi"))
        .expect_err("401 is an error");
    server.join().expect("server thread");
    assert!(
        matches!(error, SpeechError::Api { status: 401, .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("HTTP 401"), "{message}");
    assert!(message.contains("Invalid API key"), "{message}");
    assert!(!message.contains("TOPSECRET"), "{message}");

    let (base_url, server) = spawn_server(
        "500 Internal Server Error",
        Some("text/plain"),
        b"upstream exploded".to_vec(),
    );
    let error = ElevenLabsClient::new("key", base_url)
        .synthesize(&SpeechRequest::new("hi"))
        .expect_err("500 is an error");
    server.join().expect("server thread");
    assert!(error.to_string().contains("upstream exploded"), "{error}");
}

// ---------------------------------------------------------------------------
// Voice listing
// ---------------------------------------------------------------------------

#[test]
fn voice_listing_request_and_parse() {
    let body = br#"{
        "voices": [
            {"voice_id": "pNInz6obpgDQGcFmaJgB", "name": "Adam",
             "labels": {"accent": "american", "gender": "male", "age": "middle_aged"}},
            {"voice_id": "21m00Tcm4TlvDq8ikWAM", "name": "Rachel", "labels": null},
            {"voice_id": "AZnzlk1XvdvUeBnXmlld", "name": "Domi"}
        ]
    }"#
    .to_vec();
    let (base_url, server) = spawn_server("200 OK", Some("application/json"), body);
    let client = ElevenLabsClient::new("key", base_url);
    let voices = client.list_voices().expect("voices parse");

    let request = server.join().expect("server thread");
    assert_eq!(request.method, "GET");
    assert_eq!(request.target, "/v1/voices");
    assert_eq!(header(&request, "xi-api-key"), "key");
    assert_eq!(header(&request, "accept"), "application/json");

    assert_eq!(voices.len(), 3);
    assert_eq!(voices[0].voice_id, "pNInz6obpgDQGcFmaJgB");
    assert_eq!(voices[0].name, "Adam");
    assert_eq!(
        voices[0].labels.get("accent").map(String::as_str),
        Some("american")
    );
    assert_eq!(
        voices[0].labels.get("age").map(String::as_str),
        Some("middle_aged")
    );
    assert!(voices[1].labels.is_empty());
    assert!(voices[2].labels.is_empty());
}

#[test]
fn malformed_voice_listings_are_refused() {
    let cases: &[&[u8]] = &[
        b"not json",
        b"[]",
        b"{}",
        br#"{"voices":"nope"}"#,
        br#"{"voices":[42]}"#,
        br#"{"voices":[{"name":"No id"}]}"#,
        br#"{"voices":[{"voice_id":"abcdefgh"}]}"#,
        br#"{"voices":[{"voice_id":"abcdefgh","name":"Labelled","labels":"bad"}]}"#,
    ];
    for body in cases {
        let error = parse_voices_body(body).expect_err("malformed body is refused");
        assert!(
            matches!(error, SpeechError::MalformedResponse(_)),
            "{body:?} -> {error:?}"
        );
    }
    let empty = parse_voices_body(br#"{"voices":[]}"#).expect("empty listing is valid");
    assert!(empty.is_empty());
}

#[test]
fn elevenlabs_error_detail_reads_flat_and_nested_shapes() {
    use hermes_agent_rs::speech::elevenlabs_error_detail;
    let cases = [
        (br#"{"detail":{"message":"nested"}}"#.as_slice(), "nested"),
        (br#"{"detail":"flat"}"#.as_slice(), "flat"),
        (
            br#"{"error":{"message":"error key"}}"#.as_slice(),
            "error key",
        ),
        (b"plain body".as_slice(), "plain body"),
        (b"{}".as_slice(), ""),
    ];
    for (body, expected) in cases {
        assert_eq!(elevenlabs_error_detail(body), expected, "{body:?}");
    }
}

// ---------------------------------------------------------------------------
// Command provider (real spawns)
// ---------------------------------------------------------------------------

// The command provider interprets its configured string through the platform
// shell, so each fixture has a native Unix-shell and cmd.exe equivalent.

#[cfg(not(windows))]
fn echo_stdin_command() -> String {
    "cat".to_string()
}

#[cfg(windows)]
fn powershell_command(script: &str) -> String {
    use base64::Engine as _;
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// Request/response script that copies stdin to stdout unchanged.
#[cfg(windows)]
fn echo_stdin_command() -> String {
    powershell_command("$input | ForEach-Object { [Console]::Out.Write($_) }")
}

#[cfg(not(windows))]
fn emit_ogg_command() -> String {
    "cat >/dev/null; printf 'OggS\\000\\002\\000\\000'".to_string()
}

#[cfg(windows)]
fn emit_ogg_command() -> String {
    powershell_command(
        "$b=[byte[]](79,103,103,83,0,2,0,0);$o=[Console]::OpenStandardOutput();$o.Write($b,0,$b.Length);$o.Flush()",
    )
}

#[cfg(not(windows))]
fn emit_64_zero_bytes_command() -> String {
    "cat >/dev/null; head -c 64 /dev/zero".to_string()
}

#[cfg(windows)]
fn emit_64_zero_bytes_command() -> String {
    powershell_command(
        "$b=[System.Array]::CreateInstance([byte],64);$o=[Console]::OpenStandardOutput();$o.Write($b,0,64);$o.Flush()",
    )
}

#[cfg(not(windows))]
fn stall_command() -> String {
    "cat >/dev/null; sleep 5".to_string()
}

/// A busy wait inside cmd itself (no child holding stdout after a kill).
#[cfg(windows)]
fn stall_command() -> String {
    "for /L %i in (1,1,200000000) do @rem".to_string()
}

#[cfg(not(windows))]
fn fail_with_exit_7_command() -> String {
    "cat >/dev/null; printf 'boom' >&2; exit 7".to_string()
}

#[cfg(windows)]
fn fail_with_exit_7_command() -> String {
    "echo boom 1>&2 & exit 7".to_string()
}

#[cfg(not(windows))]
fn empty_output_command() -> String {
    "cat >/dev/null".to_string()
}

#[cfg(windows)]
fn empty_output_command() -> String {
    "exit 0".to_string()
}

#[test]
fn command_provider_pipes_text_on_stdin_and_captures_stdout() {
    let provider = CommandProvider::new(echo_stdin_command()).with_timeout(Duration::from_secs(5));
    let audio = provider
        .synthesize(&SpeechRequest::new("hello from stdin"))
        .expect("the command echoes stdin");
    assert_eq!(audio.bytes, b"hello from stdin");
    assert_eq!(audio.mime, "audio/mpeg");
}

#[test]
fn command_provider_sniffs_the_container_it_actually_got() {
    let provider = CommandProvider::new(emit_ogg_command()).with_timeout(Duration::from_secs(5));
    let audio = provider
        .synthesize(&SpeechRequest::new("ignored"))
        .expect("the command produces audio");
    assert_eq!(audio.bytes, b"OggS\x00\x02\x00\x00");
    assert_eq!(audio.mime, "audio/ogg");
}

#[test]
fn command_provider_enforces_the_byte_cap() {
    let provider = CommandProvider::new(emit_64_zero_bytes_command())
        .with_max_output_bytes(16)
        .with_timeout(Duration::from_secs(5));
    let error = provider
        .synthesize(&SpeechRequest::new("ignored"))
        .expect_err("oversized output is refused");
    assert!(
        matches!(error, SpeechError::ResponseTooLarge { limit: 16 }),
        "{error:?}"
    );
}

#[test]
fn command_provider_enforces_the_timeout() {
    let provider = CommandProvider::new(stall_command()).with_timeout(Duration::from_millis(150));
    let started = Instant::now();
    let error = provider
        .synthesize(&SpeechRequest::new("ignored"))
        .expect_err("a stalled command times out");
    assert!(matches!(error, SpeechError::Timeout { .. }), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout must not wait for the child: {:?}",
        started.elapsed()
    );
}

#[cfg(windows)]
fn windows_pid_is_running(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let output = std::process::Command::new("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .output()
        .expect("tasklist runs");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(windows)]
fn wait_for_windows_pid_exit(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !windows_pid_is_running(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The provider spawns `cmd /C powershell ...`, so `ping` is a grandchild of the
/// provider's direct child. Killing only `cmd.exe` leaves both powershell (holding
/// stdout) and `ping` alive; the timeout must terminate the whole tree promptly.
#[cfg(windows)]
#[test]
fn command_provider_timeout_terminates_windows_descendants() {
    let pid_file = std::env::temp_dir().join(format!(
        "hermes-speech-grandchild-{}.pid",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pid_file);
    let escaped = pid_file.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$p = Start-Process -FilePath ping -ArgumentList '-n','120','127.0.0.1' -PassThru -WindowStyle Hidden; Set-Content -Path '{escaped}' -Value $p.Id -Encoding ascii; Start-Sleep -Seconds 120"
    );
    let provider =
        CommandProvider::new(powershell_command(&script)).with_timeout(Duration::from_secs(8));
    let started = Instant::now();
    let error = provider
        .synthesize(&SpeechRequest::new("ignored"))
        .expect_err("a command with a long-lived descendant times out");
    let elapsed = started.elapsed();
    assert!(matches!(error, SpeechError::Timeout { .. }), "{error:?}");
    assert!(
        elapsed < Duration::from_secs(30),
        "timeout must not wait for surviving descendants: {elapsed:?}"
    );
    let pid_text = std::fs::read_to_string(&pid_file)
        .expect("the spawned descendant reported its pid before the timeout");
    let pid: u32 = pid_text.trim().parse().expect("pid file holds a number");
    let _ = std::fs::remove_file(&pid_file);
    assert!(
        wait_for_windows_pid_exit(pid),
        "grandchild process {pid} survived the command provider timeout"
    );
}

#[test]
fn command_provider_reports_bad_exits_and_empty_output() {
    let provider =
        CommandProvider::new(fail_with_exit_7_command()).with_timeout(Duration::from_secs(5));
    let error = provider
        .synthesize(&SpeechRequest::new("ignored"))
        .expect_err("non-zero exit is an error");
    match &error {
        SpeechError::CommandFailed {
            code: Some(7),
            detail,
        } => assert_eq!(detail, "boom"),
        other => panic!("expected CommandFailed(7), got {other:?}"),
    }
    assert!(error.to_string().contains("code 7"), "{error}");

    let empty = CommandProvider::new(empty_output_command()).with_timeout(Duration::from_secs(5));
    let error = empty
        .synthesize(&SpeechRequest::new("ignored"))
        .expect_err("no stdout is an error");
    assert!(matches!(error, SpeechError::EmptyOutput), "{error:?}");
}

// ---------------------------------------------------------------------------
// WAV muxing
// ---------------------------------------------------------------------------

#[test]
fn wav_header_is_byte_exact_against_the_golden_44_byte_header() {
    let pcm = [0x01u8, 0x02, 0x03, 0x04];
    let wav = wrap_pcm_as_wav(&pcm, 16_000, 1, 2).expect("header builds");
    #[rustfmt::skip]
    let expected: &[u8] = b"RIFF\x28\x00\x00\x00WAVE\
                            fmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\
                            \x00\x7d\x00\x00\x02\x00\x10\x00\
                            data\x04\x00\x00\x00\x01\x02\x03\x04";
    assert_eq!(wav, expected);
    assert_eq!(wav.len(), 44 + pcm.len());
}

#[test]
fn wav_header_fields_follow_rate_channels_and_width() {
    let pcm = vec![0u8; 8];
    let wav = wrap_pcm_as_wav(&pcm, 24_000, 2, 2).expect("header builds");
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 8);
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(&wav[12..16], b"fmt ");
    assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
    assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000);
    assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 96_000);
    assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 4);
    assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
    assert_eq!(&wav[44..], &pcm[..]);
}

#[test]
fn speech_audio_wav_reports_the_exact_duration() {
    let pcm = vec![0u8; 32_000]; // 16 000 frames at 16 kHz mono 16-bit
    let audio = SpeechAudio::wav(&pcm, 16_000, 1, 2).expect("WAV builds");
    assert_eq!(audio.mime, "audio/wav");
    assert_eq!(audio.duration_hint_ms, Some(1000));
    assert_eq!(audio.bytes.len(), 44 + 32_000);

    let invalid = wrap_pcm_as_wav(&pcm, 0, 1, 2).expect_err("zero rate is refused");
    assert!(matches!(invalid, SpeechError::InvalidRequest(_)));
}

// ---------------------------------------------------------------------------
// Container sniffing and MIME mapping
// ---------------------------------------------------------------------------

#[test]
fn container_sniffing_matches_the_oracle_table() {
    let cases: &[(&[u8], Option<&str>)] = &[
        (b"OggS\x00\x02", Some("ogg")),
        (b"fLaC\x00\x00", Some("flac")),
        (b"ID3\x04\x00", Some("mp3")),
        (b"RIFF\x00\x00\x00\x00WAVEfmt ", Some("wav")),
        (b"RIFF\x00\x00\x00\x00WEBPVP8 ", None),
        (b"\x00\x00\x00\x18ftypm4a \x00\x00", Some("m4a")),
        (b"\x00\x00\x00\x18ftypisom\x00\x00", Some("mp4")),
        (b"\xff\xfb\x90\x00", Some("mp3")),
        (b"\xff\xf1\x50\x00", Some("aac")),
        (b"\x1a\x45\xdf\xa3", Some("webm")),
        (b"plain text", None),
        (b"", None),
    ];
    for (bytes, expected) in cases {
        assert_eq!(sniff_container(bytes), *expected, "{bytes:?}");
    }
    assert_eq!(sniff_audio_ext(b"\x00\x00\x00\x18ftypisom", ".ogg"), ".m4a");
    assert_eq!(sniff_audio_ext(b"???", "ogg"), ".ogg");
    assert_eq!(sniff_audio_ext(b"OggS", ".mp3"), ".ogg");
}

#[test]
fn output_format_mime_mapping() {
    assert_eq!(mime_for_output_format("mp3_44100_128"), "audio/mpeg");
    assert_eq!(mime_for_output_format("opus_48000_64"), "audio/ogg");
    assert_eq!(mime_for_output_format("pcm_16000"), "audio/pcm");
    assert_eq!(mime_for_output_format("wav"), "audio/wav");
    assert_eq!(
        mime_for_output_format("mystery"),
        "application/octet-stream"
    );
    assert_eq!(mime_for_container("m4a"), "audio/mp4");
    assert_eq!(mime_for_container("flac"), "audio/flac");
}

// ---------------------------------------------------------------------------
// Provider selection / disabled provider / secrets
// ---------------------------------------------------------------------------

#[test]
fn disabled_provider_returns_a_typed_hint_and_never_audio() {
    let config = TtsConfig::disabled("enable speech in config.yaml first");
    assert_eq!(config.kind, TtsProviderKind::Disabled);
    let provider = config.provider().expect("disabled provider builds");
    let error = provider
        .synthesize(&SpeechRequest::new("hello"))
        .expect_err("disabled never produces audio");
    match &error {
        SpeechError::Disabled { hint } => assert_eq!(hint, "enable speech in config.yaml first"),
        other => panic!("expected Disabled, got {other:?}"),
    }
    assert!(error
        .to_string()
        .contains("enable speech in config.yaml first"));

    let default = TtsConfig::default();
    assert_eq!(default.kind, TtsProviderKind::Disabled);
    assert!(default.provider().is_ok());
}

#[test]
fn provider_selection_refuses_missing_configuration() {
    let missing_key = TtsConfig::elevenlabs("");
    let error = missing_key.provider().err().expect("empty key is refused");
    assert!(matches!(
        error,
        SpeechError::MissingApiKey {
            env_var: "ELEVENLABS_API_KEY"
        }
    ));
    assert!(error.to_string().contains("ELEVENLABS_API_KEY"));

    let mut no_command = TtsConfig::command("");
    no_command.command = None;
    let error = no_command.provider().err().expect("no command is refused");
    assert!(matches!(error, SpeechError::InvalidRequest(_)));

    let config = TtsConfig::command(echo_stdin_command());
    let provider = config.provider().expect("command provider builds");
    let audio = provider
        .synthesize(&SpeechRequest::new("configured command"))
        .expect("command provider runs");
    assert_eq!(audio.bytes, b"configured command");
}

#[test]
fn api_keys_are_redacted_from_debug_and_requests() {
    let secret = "sk-live-TOPSECRET";
    let config = TtsConfig::elevenlabs(secret);
    let debug = format!("{config:?}");
    assert!(!debug.contains(secret), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");

    let client = ElevenLabsClient::new(secret, "http://127.0.0.1:1");
    let request = client
        .build_request(&SpeechRequest::new("hi"))
        .expect("request builds");
    let debug = format!("{request:?}");
    assert!(!debug.contains(secret), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(!String::from_utf8_lossy(&request.body).contains(secret));
}

#[test]
fn https_base_url_fails_closed_without_tls() {
    let client = ElevenLabsClient::new("key", "https://api.elevenlabs.io");
    let error = client
        .synthesize(&SpeechRequest::new("hi"))
        .expect_err("https has no transport in this build");
    match &error {
        SpeechError::Transport(message) => assert!(message.contains("https")),
        other => panic!("expected Transport, got {other:?}"),
    }
    assert!(!error.to_string().contains("key"));
}

// ---------------------------------------------------------------------------
// Streaming transcript shaping (table tests)
// ---------------------------------------------------------------------------

#[test]
fn transcript_shaping_table() {
    #[rustfmt::skip]
    let cases: &[(&[&str], usize, usize, &[&str])] = &[
        // A boundary is cut the moment it arrives; the short tail waits for flush.
        (&["This is the first full", " sentence of it all. And"], 20, 5000,
         &["This is the first full sentence of it all. ", "And"]),
        // Blank line is a boundary, matching `SENTENCE_BOUNDARY_RE`.
        (&["A paragraph without punctuation\n\nnext one"], 1, 5000,
         &["A paragraph without punctuation\n\n", "next one"]),
        // Fragments under min_len ride with the following sentence.
        (&["Hi. ", "This is a longer sentence. "], 20, 5000,
         &["Hi. This is a longer sentence. "]),
        // Punctuation followed by whitespace, not by another mark.
        (&["Wait! Yes?", " Fine"], 1, 5000,
         &["Wait! ", "Yes? ", "Fine"]),
        // A punctuation-free stream flushes at the max-length word break.
        (&["one two three four"], 1, 10, &["one two", "three", "four"]),
        // Max-length flush wins over a single over-long sentence.
        (&["abcdefghijklmno."], 1, 6, &["abcdef", "ghijkl", "mno."]),
        // Empty and whitespace-only deltas produce no utterance.
        (&["", "   "], 1, 5000, &[]),
    ];
    for (deltas, min_len, max_len, expected) in cases {
        let got = shape_transcript(deltas, *min_len, *max_len);
        let expected: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            got, expected,
            "deltas={deltas:?} min={min_len} max={max_len}"
        );
    }
}

#[test]
fn transcript_shaper_is_incremental_and_drains_once() {
    let mut shaper = TranscriptShaper::new(20, 5000);
    assert_eq!(shaper.min_len(), 20);
    assert_eq!(shaper.max_len(), 5000);
    assert!(shaper.feed("This is the first full").is_empty());
    assert_eq!(
        shaper.feed(" sentence of it all. And"),
        vec!["This is the first full sentence of it all. "]
    );
    assert_eq!(shaper.pending(), "And");
    assert_eq!(shaper.flush(), Some("And".to_owned()));
    assert_eq!(shaper.flush(), None);
    assert_eq!(shaper.pending(), "");
}

#[test]
fn transcript_shaper_handles_multibyte_text_without_splitting_codepoints() {
    // 日本語 has no ASCII punctuation here: the max-length flush must cut on char boundaries.
    let text = "あいうえおかきくけこ";
    let out = shape_transcript(&[text], 1, 4);
    assert_eq!(out.concat(), text);
    assert!(
        out.iter().all(|piece| piece.chars().count() <= 4),
        "{out:?}"
    );
    for piece in &out {
        assert!(text.contains(piece.as_str()));
    }
}

#[test]
fn transcript_shaper_does_not_emit_a_boundary_before_min_len() {
    let mut shaper = TranscriptShaper::new(20, 5000);
    assert!(shaper.feed("Short. ").is_empty());
    assert_eq!(shaper.pending(), "Short. ");
    // The next sentence crosses the floor, so the short opener rides with it.
    assert_eq!(
        shaper.feed("This one is comfortably long enough. "),
        vec!["Short. This one is comfortably long enough. "]
    );
}
