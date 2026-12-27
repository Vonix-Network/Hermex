//! Parity witnesses for the remaining media tools (L6-15): image_generate,
//! video_generate, vision_analyze, video_analyze and text_to_speech.
//!
//! Calls run through production dispatch on isolated temp profile homes. The
//! runtime owns no media provider transport, so valid requests fail closed at
//! the provider edge; these witnesses pin argument validation, source
//! resolution, credential-read guards and TTS output-path safety.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-tools-media-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn runtime_for(home: ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home)
}

fn write_config(home: &ProfileHome, yaml: &str) {
    std::fs::write(home.config_path(), yaml).unwrap();
}

fn call(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: Value,
) -> (DispatchStatus, Option<ToolErrorCode>, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &arguments.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, outcome.code, parsed)
}

fn error_text(body: &Value) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
// base64 of the 8-byte PNG signature.
const PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgo=";

// ── image_generate ──────────────────────────────────────────────────────────

#[test]
fn image_generate_reports_configured_provider_failures_and_setup_message() {
    let home = temp_home("image-provider");
    write_config(&home, "image_gen:\n  provider: bogus\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains(
            "image_gen.provider='bogus' is set but no plugin registered that name. Run `hermes plugins list` to see available image gen backends."
        ),
        "{body}"
    );

    let home = temp_home("image-fal-missing-key");
    write_config(&home, "image_gen:\n  provider: fal\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains(
            "image_gen is configured to use fal (set via hermes tools), but FAL_KEY is not set. Run 'hermes tools' to change it."
        ),
        "{body}"
    );

    let home = temp_home("image-nous");
    write_config(&home, "image_gen:\n  provider: nous\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("Local Nous Portal support has been removed"),
        "{body}"
    );

    let home = temp_home("image-portal-model");
    write_config(
        &home,
        "image_gen:\n  provider: nous\n  model: acme/portal-image\n",
    );
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("Local Nous Portal support has been removed"),
        "{body}"
    );

    let home = temp_home("image-no-backend");
    let runtime = runtime_for(home);
    let (status, code, body) = call(
        &runtime,
        "image_generate",
        json!({"prompt": "a lighthouse"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    let text = error_text(&body);
    assert!(
        text.contains("Image generation is unavailable in this environment."),
        "{body}"
    );
    assert!(
        text.contains("- FAL_KEY environment variable is not set"),
        "{body}"
    );
    assert!(
        text.contains("1. Get a free API key at https://fal.ai"),
        "{body}"
    );
    assert!(
        !text.contains("2. Sign in to a Nous account"),
        "managed gateway is unavailable in this build: {body}"
    );
    assert!(
        text.contains(
            "3. Configure a different image_gen provider via `hermes tools` → Image Generation"
        ),
        "{body}"
    );

    let (status, code, body) = call(&runtime, "image_generate", json!({"prompt": ""}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("prompt is required for image generation"),
        "{body}"
    );
}

// ── video_generate ──────────────────────────────────────────────────────────

#[test]
fn video_generate_reports_provider_configuration_and_refuses_edit_shaped_args() {
    let home = temp_home("video-provider");
    write_config(&home, "video_gen:\n  provider: bogus\n");
    let runtime = runtime_for(home);
    let (status, code, body) = call(&runtime, "video_generate", json!({"prompt": "waves"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains(
            "video_gen.provider='bogus' is set but no plugin registered that name. Run `hermes plugins list` to see installed video gen backends, or `hermes tools` → Video Generation to pick one."
        ),
        "{body}"
    );

    let home = temp_home("video-no-provider");
    let runtime = runtime_for(home);
    let (status, code, body) = call(&runtime, "video_generate", json!({"prompt": "waves"}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains(
            "No video generation backend is configured. Run `hermes tools` → Video Generation to enable one (xAI, FAL, OpenRouter, or DeepInfra)."
        ),
        "{body}"
    );

    let (status, code, body) = call(
        &runtime,
        "video_generate",
        json!({"prompt": "waves", "video_url": "https://example.com/a.mp4"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("No video generation backend is configured"),
        "{body}"
    );

    let (status, code, body) = call(
        &runtime,
        "video_generate",
        json!({"prompt": "waves", "end_image_url": "   "}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("end_image_url must be a non-empty string"),
        "{body}"
    );

    let (status, code, body) = call(&runtime, "video_generate", json!({"prompt": ""}));
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("prompt is required for video generation"),
        "{body}"
    );
}

#[test]
fn video_generate_refuses_operation_and_undeclared_capabilities_for_a_known_provider() {
    let home = temp_home("video-fal");
    write_config(&home, "video_gen:\n  provider: fal\n  model: pixverse-v6\n");
    let runtime = runtime_for(home);
    let (_, code, body) = call(
        &runtime,
        "video_generate",
        json!({"prompt": "waves", "operation": "edit"}),
    );
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("`operation` is not a video_generate parameter"),
        "{body}"
    );
    let (_, code, body) = call(
        &runtime,
        "video_generate",
        json!({"prompt": "waves", "camera_motion": "orbit"}),
    );
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("has no camera controls"),
        "{body}"
    );
    let (_, code, body) = call(&runtime, "video_generate", json!({"prompt": "waves"}));
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("no TLS media transport"),
        "{body}"
    );
}

// ── vision_analyze ──────────────────────────────────────────────────────────

#[test]
fn vision_analyze_validates_data_urls_and_local_images() {
    let home = temp_home("vision-source");
    let root = home.home.clone();
    let runtime = runtime_for(home);

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": PNG_DATA_URL, "question": "what is this?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("vision_analyze"), "{body}");

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "data:text/plain;base64,iVBORw0KGgo=", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "data:image/png;base64,aGVsbG8=", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(error_text(&body), "source is not a recognized image");

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "data:image/png;base64,***", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("invalid base64 in data: URL:"),
        "{body}"
    );

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "data:image/png", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(error_text(&body), "data: URL must be base64-encoded");

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "ftp://example.com/a.png", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("Unrecognized image source scheme."),
        "{body}"
    );

    let missing = root.join("missing.png");
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": missing.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        format!("media file not found: '{}'", missing.display())
    );

    let text_file = root.join("notes.txt");
    std::fs::write(&text_file, b"plain text, not an image").unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": text_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(error_text(&body), "source is not a recognized image");

    let png_file = root.join("picture.dat");
    std::fs::write(&png_file, PNG_MAGIC).unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": png_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("vision_analyze"), "{body}");

    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": "", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("image_url is required"),
        "{body}"
    );
}

#[test]
fn vision_analyze_refuses_credential_stores_and_secret_env_files() {
    let home = temp_home("vision-credential");
    let root = home.home.clone();
    let runtime = runtime_for(home);

    // A PNG payload inside a Hermes credential file must be refused by the read
    // guard before magic-byte sniffing.
    let hermes_env = root.join(".env");
    std::fs::write(&hermes_env, PNG_MAGIC).unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": hermes_env.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    let text = error_text(&body);
    assert!(text.starts_with("Access denied: "), "{body}");
    assert!(text.contains("is a Hermes credential store"), "{body}");
    assert!(text.contains("Defense-in-depth"), "{body}");

    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project_env = project.join(".env");
    std::fs::write(&project_env, PNG_MAGIC).unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": project_env.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    let text = error_text(&body);
    assert!(
        text.contains("is a secret-bearing environment file"),
        "{body}"
    );
    assert!(text.contains(".env.example instead"), "{body}");

    let unicode_env = project.join(".env.\u{017f}taging");
    std::fs::write(&unicode_env, PNG_MAGIC).unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": unicode_env.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("is a secret-bearing environment file"),
        "{body}"
    );

    let token_dir = root.join("mcp-tokens");
    std::fs::create_dir_all(&token_dir).unwrap();
    let token_file = token_dir.join("server.json");
    std::fs::write(&token_file, PNG_MAGIC).unwrap();
    let (status, code, body) = call(
        &runtime,
        "vision_analyze",
        json!({"image_url": token_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("is a Hermes MCP token file"),
        "{body}"
    );
}

// ── video_analyze ───────────────────────────────────────────────────────────

#[test]
fn video_analyze_validates_local_sources_extensions_and_size() {
    let home = temp_home("video-source");
    let root = home.home.clone();
    let runtime = runtime_for(home);

    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": "https://example.com/a.mp4", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("video_analyze"), "{body}");

    let missing = root.join("missing.mp4");
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": missing.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Invalid video source. Provide an HTTP/HTTPS URL or a valid local file path."
    );

    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": "data:video/mp4;base64,AAAA", "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Invalid video source. Provide an HTTP/HTTPS URL or a valid local file path."
    );

    let text_file = root.join("notes.txt");
    std::fs::write(&text_file, b"not a video").unwrap();
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": text_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert_eq!(
        error_text(&body),
        "Unsupported video format: '.txt'. Supported: .avi, .mkv, .mov, .mp4, .mpeg, .mpg, .webm"
    );

    let video_file = root.join("clip.mp4");
    std::fs::write(&video_file, b"fake video bytes").unwrap();
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": video_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("video_analyze"), "{body}");

    let file_uri = format!("file://{}", video_file.display());
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": file_uri, "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(error_text(&body).contains("video_analyze"), "{body}");

    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project_env = project.join(".env");
    std::fs::write(&project_env, b"SECRET=1").unwrap();
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": project_env.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("is a secret-bearing environment file"),
        "{body}"
    );

    let big_file = root.join("big.mp4");
    let handle = std::fs::File::create(&big_file).unwrap();
    handle.set_len(40 * 1024 * 1024).unwrap();
    drop(handle);
    let (status, code, body) = call(
        &runtime,
        "video_analyze",
        json!({"video_url": big_file.to_string_lossy(), "question": "what?"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    let text = error_text(&body);
    assert!(
        text.starts_with("Video too large for API: base64 payload is "),
        "{body}"
    );
    assert!(
        text.ends_with(" MB (limit 50 MB). Compress or trim the video and retry."),
        "{body}"
    );
}

// ── text_to_speech output_path safety ───────────────────────────────────────

#[test]
fn text_to_speech_rejects_unsafe_output_paths() {
    let home = temp_home("tts-path");
    let root = home.home.clone();
    let runtime = runtime_for(home);

    let cases: &[(&str, String, &str)] = &[
        (
            "control-newline",
            "a\nb.mp3".to_owned(),
            "output_path contains control characters or line separators",
        ),
        (
            "media-directive",
            "MEDIA:/tmp/x.mp3".to_owned(),
            "output_path must not contain a media directive (MEDIA:<path>)",
        ),
        (
            "traversal",
            "../escape.mp3".to_owned(),
            "output_path contains '..' traversal component: ../escape.mp3.",
        ),
        (
            "nt-object",
            "\\??\\C:\\x.mp3".to_owned(),
            "uses a Windows NT/device namespace prefix",
        ),
        (
            "nt-unc-case",
            "\\\\?\\unc\\host\\share\\x.mp3".to_owned(),
            "uses a Windows NT/device namespace prefix",
        ),
        (
            "nt-globalroot",
            "\\\\?\\GLOBALROOT\\Device\\x.mp3".to_owned(),
            "uses a Windows NT/device namespace prefix",
        ),
    ];
    // POSIX device names are only meaningful on Unix hosts; Windows `/dev/null`
    // is an ordinary path resolved under the working directory.
    #[cfg(unix)]
    let cases = {
        let mut all = cases.to_vec();
        all.push((
            "device",
            "/dev/null".to_owned(),
            "is a device or kernel pseudo-filesystem path.",
        ));
        all
    };
    #[cfg(not(unix))]
    let cases = cases.to_vec();
    for (name, output_path, expected) in cases {
        let (status, code, body) = call(
            &runtime,
            "text_to_speech",
            json!({"text": "hello", "output_path": output_path}),
        );
        assert_eq!(status, DispatchStatus::Rejected, "{name}: {body}");
        assert_eq!(
            code,
            Some(ToolErrorCode::InvalidArguments),
            "{name}: {body}"
        );
        assert!(error_text(&body).contains(expected), "{name}: {body}");
    }

    let protected_paths = [
        root.join(".env"),
        root.join("mcp-tokens").join("server.json"),
        root.join("state.db"),
    ];
    for path in &protected_paths {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"secret").unwrap();
        let (status, code, body) = call(
            &runtime,
            "text_to_speech",
            json!({"text": "hello", "output_path": path.to_string_lossy()}),
        );
        assert_eq!(status, DispatchStatus::Rejected, "{path:?}: {body}");
        assert_eq!(
            code,
            Some(ToolErrorCode::InvalidArguments),
            "{path:?}: {body}"
        );
        assert!(
            error_text(&body).contains("is a protected system/credential file."),
            "{path:?}: {body}"
        );
    }

    let bashrc = root.join(".bashrc");
    std::fs::write(&bashrc, b"# rc\n").unwrap();
    let (status, code, body) = call(
        &runtime,
        "text_to_speech",
        json!({"text": "hello", "output_path": bashrc.to_string_lossy()}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("requires explicit approval"),
        "{body}"
    );

    let ssh_config = root.join(".ssh").join("config");
    std::fs::create_dir_all(ssh_config.parent().unwrap()).unwrap();
    std::fs::write(&ssh_config, b"Host x\n").unwrap();
    let (status, code, body) = call(
        &runtime,
        "text_to_speech",
        json!({"text": "hello", "output_path": ssh_config.to_string_lossy()}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments), "{body}");
    assert!(
        error_text(&body).contains("requires explicit approval"),
        "{body}"
    );

    // `media:` not followed by a directive path shape is legal and reaches the
    // provider edge.
    let (status, code, body) = call(
        &runtime,
        "text_to_speech",
        json!({"text": "hello", "output_path": "media:notes.mp3"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{body}");
    assert_eq!(code, Some(ToolErrorCode::ProviderUnavailable), "{body}");
    assert!(
        error_text(&body).contains("tts.provider='edge' is configured"),
        "{body}"
    );
}
