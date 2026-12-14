//! Offline witnesses for the media generation lane.
//!
//! Every provider endpoint is a loopback HTTP fixture bound to `127.0.0.1:0` (plus one
//! rustls fixture with `rcgen`-generated roots for the HTTPS path). No real service is
//! contacted. The fixtures record the exact request line, headers and body so the tests
//! assert the payload the provider would receive.

use base64::Engine as _;
use hermes_agent_rs::media::{
    image_provider, image_providers, resolve_image_credential, resolve_video_credential,
    video_provider, video_providers, AspectRatio, AuthScheme, GeneratedImage, ImageRequest,
    KeyMode, ManagedCredential, MediaCaps, MediaClient, MediaError, Provenance, ReferenceImage,
    SchemaFamily, SizeValue, VideoPoll, VideoRequest,
};
use hermes_agent_rs::provider::auth::{MapEnvironment, Secret};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 1x1 PNG (width and height both 1).
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn png_bytes() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(PNG_1X1)
        .expect("valid PNG fixture")
}

// ---------------------------------------------------------------------------
// Loopback fixture server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Reply {
    status: u16,
    content_type: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    delay: Option<Duration>,
}

impl Reply {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json".to_owned(),
            headers: Vec::new(),
            body: serde_json::to_vec(&body).expect("JSON fixture"),
            delay: None,
        }
    }

    fn json_status(status: u16, body: Value) -> Self {
        Self {
            status,
            ..Self::json(body)
        }
    }

    fn bytes(content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: content_type.to_owned(),
            headers: Vec::new(),
            body,
            delay: None,
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("recorded request body is JSON")
    }
}

struct Fixture {
    base: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    handle: Option<JoinHandle<()>>,
}

impl Fixture {
    fn http<F>(build: F) -> Self
    where
        F: FnOnce(u16) -> Vec<Reply>,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind HTTP fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let replies = build(port);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            for reply in replies {
                let Ok((mut tcp, _)) = listener.accept() else {
                    return;
                };
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
                let recorded = read_request(&mut tcp);
                captured.lock().expect("request log").push(recorded);
                if let Some(delay) = reply.delay {
                    thread::sleep(delay);
                }
                let _ = write_reply(&mut tcp, &reply);
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            requests,
            handle: Some(handle),
        }
    }

    fn base(&self) -> &str {
        &self.base
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("request log").clone()
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().expect("fixture thread");
        }
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_request(stream: &mut impl Read) -> Recorded {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    while find_header_end(&buffer).is_none() {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let header_end = find_header_end(&buffer).unwrap_or(buffer.len());
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = if buffer.len() > header_end + 4 {
        buffer[header_end + 4..].to_vec()
    } else {
        Vec::new()
    };
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }
    Recorded {
        method,
        path,
        headers,
        body,
    }
}

fn write_reply(stream: &mut impl Write, reply: &Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reason,
        reply.content_type,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&reply.body)?;
    stream.flush()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn fixture_caps() -> MediaCaps {
    let mut caps = MediaCaps::default();
    caps.poll_interval = Duration::ZERO;
    caps.poll_max = Duration::ZERO;
    caps.timeout = Duration::from_secs(5);
    caps.image_deadline = Duration::from_secs(5);
    caps.video_deadline = Duration::from_secs(5);
    caps
}

fn env(name: &str, value: &str) -> MapEnvironment {
    MapEnvironment::new().with(name, value)
}

fn fal_credential(provider_id: &str) -> hermes_agent_rs::media::ProviderCredential {
    let provider = image_provider(provider_id).expect("provider row");
    resolve_image_credential(provider, &env("FAL_KEY", "fal-test-key"), None)
        .expect("resolved FAL credential")
}

fn xai_credential() -> hermes_agent_rs::media::ProviderCredential {
    let provider = image_provider("xai").expect("xai row");
    resolve_image_credential(provider, &env("XAI_API_KEY", "xai-test-key"), None)
        .expect("resolved xAI credential")
}

fn reference() -> ReferenceImage {
    ReferenceImage::from_base64("image/png", PNG_1X1).expect("reference image")
}

fn mp4_bytes() -> Vec<u8> {
    let mut bytes = vec![0u8, 0, 0, 0x18];
    bytes.extend_from_slice(b"ftypmp42");
    bytes.extend_from_slice(&[0u8; 16]);
    bytes
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

#[test]
fn catalog_covers_oracle_providers_with_citations_and_sizes() {
    let ids: Vec<&str> = image_providers().iter().map(|row| row.id).collect();
    for expected in [
        "fal",
        "xai",
        "openai",
        "openrouter",
        "nous-fal",
        "nous-portal",
    ] {
        assert!(
            ids.contains(&expected),
            "missing provider {expected}: {ids:?}"
        );
    }
    assert_eq!(
        image_provider("fal").expect("fal row").schema,
        SchemaFamily::FalQueue
    );
    assert_eq!(
        image_provider("fal").expect("fal row").auth,
        AuthScheme::FalKey
    );
    assert_eq!(
        image_provider("nous-fal")
            .expect("managed fal row")
            .key_mode,
        KeyMode::Managed
    );
    assert_eq!(
        image_provider("xai").expect("xai row").key_mode,
        KeyMode::BringYourOwn
    );

    for provider in image_providers() {
        assert!(
            !provider.source.trim().is_empty(),
            "{} has no oracle citation",
            provider.id
        );
        assert!(!provider.label.is_empty());
        assert_eq!(provider.auth.header_name(), "Authorization");
        assert!(
            provider.default_model().is_some(),
            "{} default model is not in its table",
            provider.id
        );
        if provider.schema == SchemaFamily::PortalChatCompletions {
            continue;
        }
        assert!(!provider.models.is_empty(), "{} has no models", provider.id);
        for model in provider.models {
            for aspect in AspectRatio::ALL {
                assert!(
                    model.size_for(aspect).is_some(),
                    "{} / {} has no mapping for {}",
                    provider.id,
                    model.id,
                    aspect.key()
                );
            }
        }
    }

    let fal = image_provider("fal").expect("fal row");
    let klein = fal
        .model("fal-ai/flux-2/klein/9b")
        .expect("default FAL model");
    assert_eq!(
        klein.size_for(AspectRatio::Landscape),
        Some(SizeValue::Preset("landscape_16_9"))
    );
    assert_eq!(
        klein.size_for(AspectRatio::Portrait),
        Some(SizeValue::Preset("portrait_16_9"))
    );
    assert_eq!(klein.max_reference_images, 9);

    let xai = image_provider("xai").expect("xai row");
    let grok = xai.model("grok-imagine-image").expect("xAI model");
    assert_eq!(
        grok.size_for(AspectRatio::Landscape),
        Some(SizeValue::Aspect("16:9"))
    );
    assert_eq!(
        grok.size_for(AspectRatio::Portrait),
        Some(SizeValue::Aspect("9:16"))
    );
    assert_eq!(grok.max_reference_images, 2);

    let openai = image_provider("openai").expect("openai row");
    assert_eq!(
        openai
            .model("gpt-image-2-medium")
            .expect("medium tier")
            .size_for(AspectRatio::Landscape),
        Some(SizeValue::Literal("1536x1024"))
    );

    let video_ids: Vec<&str> = video_providers().iter().map(|row| row.id).collect();
    assert_eq!(video_ids, vec!["fal-video", "nous-fal-video"]);
    let fal_video = video_provider("fal-video").expect("fal video row");
    assert_eq!(fal_video.schema, SchemaFamily::FalQueue);
    assert!(fal_video.model("pixverse-v6").is_some());
    assert!(fal_video.model("veo3.1").is_some());
    assert_eq!(
        fal_video.model("veo3.1").expect("veo row").durations,
        Some((4, 8))
    );
    assert!(fal_video.model("fal-ai/flux-2/klein/9b").is_none());
    assert_eq!(
        video_provider("nous-fal-video")
            .expect("managed video row")
            .key_mode,
        KeyMode::Managed
    );
}

// ---------------------------------------------------------------------------
// fal queue image flow
// ---------------------------------------------------------------------------

#[test]
fn fal_queue_request_is_whitelisted_and_result_is_parsed_with_provenance() {
    let mut fixture = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![
            Reply::json(json!({
                "request_id": "job-1",
                "status_url": format!("{base}/status/job-1"),
                "response_url": format!("{base}/result/job-1"),
                "cancel_url": format!("{base}/cancel/job-1"),
            })),
            Reply::json(json!({ "status": "IN_PROGRESS" })),
            Reply::json(json!({ "status": "COMPLETED" })),
            Reply::json(json!({
                "images": [{ "url": format!("{base}/asset.png"), "width": 1, "height": 1 }],
                "seed": 7,
            })),
            Reply::bytes("image/png", png_bytes()),
        ]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("fal", fixture.base());
    let provider = image_provider("fal").expect("fal row");
    let credential = fal_credential("fal");
    let request = ImageRequest::new("a red cube").with_seed(42);

    let image = client
        .generate_image(provider, &credential, &request)
        .expect("generated image");
    fixture.join();

    let requests = fixture.requests();
    assert_eq!(requests.len(), 5, "submit, two polls, result, asset");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/fal-ai/flux-2/klein/9b");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Key fal-test-key")
    );
    assert!(requests[0].header("x-idempotency-key").is_some());

    let body = requests[0].json();
    assert_eq!(body["prompt"], "a red cube");
    assert_eq!(body["image_size"], "landscape_16_9");
    assert_eq!(body["num_inference_steps"], 4);
    assert_eq!(body["output_format"], "png");
    assert_eq!(body["enable_safety_checker"], false);
    assert_eq!(body["seed"], 42);
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("payload object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "enable_safety_checker",
            "image_size",
            "num_inference_steps",
            "output_format",
            "prompt",
            "seed",
        ],
        "unsupported keys must be stripped"
    );

    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, "/status/job-1");
    assert_eq!(requests[2].path, "/status/job-1");
    assert_eq!(requests[3].path, "/result/job-1");
    assert_eq!(requests[4].path, "/asset.png");
    assert!(
        requests[4].header("authorization").is_none(),
        "the provider key must never be sent to a result CDN URL"
    );

    assert_eq!(image.bytes, png_bytes());
    assert_eq!(image.mime, "image/png");
    assert_eq!((image.width, image.height), (1, 1));
    assert_eq!(image.seed, Some(7));
    assert!(image.revised_prompt.is_none());
    assert_eq!(image.provenance.provider, "fal");
    assert_eq!(image.provenance.model, "fal-ai/flux-2/klein/9b");
    assert_eq!(image.provenance.prompt, "a red cube");
    assert_eq!(image.provenance.seed, Some(7));
    assert_eq!(image.provenance.request_id, "job-1");
    chrono::DateTime::parse_from_rfc3339(&image.provenance.created_at)
        .expect("provenance timestamp is RFC 3339");

    let encoded = serde_json::to_string(&image.provenance).expect("serialize provenance");
    let decoded: Provenance = serde_json::from_str(&encoded).expect("deserialize provenance");
    assert_eq!(decoded, image.provenance);
}

// ---------------------------------------------------------------------------
// OpenAI-style flow
// ---------------------------------------------------------------------------

#[test]
fn openai_style_b64_response_is_parsed_with_request_id() {
    let mut fixture = Fixture::http(|_port| {
        vec![Reply::json(json!({
            "created": 1_700_000_000,
            "data": [{
                "b64_json": PNG_1X1,
                "revised_prompt": "a polished red cube",
            }],
        }))
        .with_header("x-request-id", "req-xai-1")]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("xai", format!("{}/v1", fixture.base()));
    let provider = image_provider("xai").expect("xai row");
    let credential = xai_credential();
    let request = ImageRequest::new("a red cube")
        .with_model("grok-imagine-image")
        .with_aspect(AspectRatio::Landscape);

    let image = client
        .generate_image(provider, &credential, &request)
        .expect("generated image");
    fixture.join();
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/images/generations");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer xai-test-key")
    );
    let body = requests[0].json();
    assert_eq!(body["model"], "grok-imagine-image");
    assert_eq!(body["prompt"], "a red cube");
    assert_eq!(body["aspect_ratio"], "16:9");
    assert_eq!(body["resolution"], "1k");
    assert_eq!(body["num_images"], 1);
    assert_eq!(body["output_format"], "png");

    assert_eq!(image.bytes, png_bytes());
    assert_eq!(image.mime, "image/png");
    assert_eq!((image.width, image.height), (1, 1));
    assert_eq!(image.revised_prompt.as_deref(), Some("a polished red cube"));
    assert_eq!(image.provenance.request_id, "req-xai-1");
    assert_eq!(image.provenance.provider, "xai");
    assert_eq!(image.provenance.model, "grok-imagine-image");
}

#[test]
fn reference_images_go_in_the_provider_field_and_respect_caps() {
    let mut fixture = Fixture::http(|_port| {
        vec![Reply::json(json!({
            "data": [{ "b64_json": PNG_1X1 }],
        }))]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("xai", format!("{}/v1", fixture.base()));
    let provider = image_provider("xai").expect("xai row");
    let credential = xai_credential();
    let request = ImageRequest::new("make it blue").with_references(vec![reference()]);
    client
        .generate_image(provider, &credential, &request)
        .expect("edited image");
    fixture.join();

    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/images/edits");
    let body = requests[0].json();
    let image = &body["image"];
    assert_eq!(image["type"], "image_url");
    let url = image["url"].as_str().expect("data URL");
    assert!(url.starts_with("data:image/png;base64,"), "{url}");
    assert_body_value(&url, PNG_1X1);
    assert!(body.get("images").is_none(), "single ref uses `image`");

    let no_network = MediaClient::for_fixtures().with_caps(fixture_caps());
    let too_many =
        ImageRequest::new("x").with_references(vec![reference(), reference(), reference()]);
    let error = no_network
        .generate_image(provider, &credential, &too_many)
        .expect_err("three refs exceed xAI's cap of two");
    assert_eq!(
        error,
        MediaError::TooManyReferenceImages { limit: 2, got: 3 }
    );

    let openai = image_provider("openai").expect("openai row");
    let openai_cred = resolve_image_credential(openai, &env("OPENAI_API_KEY", "openai-test"), None)
        .expect("openai key");
    let error = no_network
        .generate_image(
            openai,
            &openai_cred,
            &ImageRequest::new("x").with_references(vec![reference()]),
        )
        .expect_err("GPT image rows have no edit endpoint");
    assert!(
        matches!(error, MediaError::ModelCannotEdit { .. }),
        "{error:?}"
    );

    let mut tiny = fixture_caps();
    tiny.max_reference_bytes = 10;
    let error = MediaClient::for_fixtures()
        .with_caps(tiny)
        .generate_image(provider, &credential, &request)
        .expect_err("reference exceeds the per-image cap");
    assert!(matches!(
        error,
        MediaError::OversizedReference { limit: 10, .. }
    ));

    let mut total = fixture_caps();
    total.max_total_reference_bytes = 100;
    let error = MediaClient::for_fixtures()
        .with_caps(total)
        .generate_image(
            provider,
            &credential,
            &ImageRequest::new("x").with_references(vec![reference(), reference()]),
        )
        .expect_err("two refs exceed the total cap");
    assert!(matches!(
        error,
        MediaError::OversizedReferenceTotal { limit: 100, .. }
    ));
}

fn assert_body_value(url: &str, expected: &str) {
    let encoded = url
        .split_once(',')
        .map(|(_, payload)| payload)
        .expect("data URL payload");
    assert_eq!(encoded, expected);
}

// ---------------------------------------------------------------------------
// Caps, allow-list, SSRF and timeout
// ---------------------------------------------------------------------------

#[test]
fn response_caps_and_mime_allow_list_are_enforced() {
    let mut oversized = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![
            Reply::json(json!({ "data": [{ "url": format!("{base}/big.png") }] })),
            Reply::bytes("image/png", vec![0u8; 100]),
        ]
    });
    let mut caps = fixture_caps();
    caps.max_image_bytes = 32;
    let client = MediaClient::for_fixtures()
        .with_caps(caps)
        .with_base_url("xai", format!("{}/v1", oversized.base()));
    let provider = image_provider("xai").expect("xai row");
    let error = client
        .generate_image(provider, &xai_credential(), &ImageRequest::new("x"))
        .expect_err("download larger than the cap");
    oversized.join();
    assert!(
        matches!(error, MediaError::OversizedResponse { limit: 32 }),
        "{error:?}"
    );

    let mut gif = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        let mut gif_body = b"GIF89a".to_vec();
        gif_body.extend_from_slice(&[1, 0, 1, 0]);
        gif_body.extend_from_slice(&[0u8; 16]);
        vec![
            Reply::json(json!({ "data": [{ "url": format!("{base}/anim.gif") }] })),
            Reply::bytes("image/gif", gif_body),
        ]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("xai", format!("{}/v1", gif.base()));
    let error = client
        .generate_image(provider, &xai_credential(), &ImageRequest::new("x"))
        .expect_err("GIF is not on the allow-list");
    gif.join();
    assert!(
        matches!(&error, MediaError::UnsupportedMime { mime, .. } if mime == "image/gif"),
        "{error:?}"
    );

    let loopback =
        Fixture::http(|_port| vec![Reply::json(json!({ "data": [{ "b64_json": PNG_1X1 }] }))]);
    let production = MediaClient::new()
        .with_caps(fixture_caps())
        .with_base_url("xai", format!("{}/v1", loopback.base()));
    let error = production
        .generate_image(provider, &xai_credential(), &ImageRequest::new("x"))
        .expect_err("production must refuse loopback");
    assert!(matches!(error, MediaError::UnsafeEndpoint(_)), "{error:?}");
    // The fixture never receives a request; dropping the handle detaches its accept loop.
    drop(loopback);
}

#[test]
fn unresponsive_provider_is_a_typed_timeout() {
    let fixture = Fixture::http(|_port| {
        vec![Reply::json(json!({ "data": [{ "b64_json": PNG_1X1 }] }))
            .delayed(Duration::from_secs(2))]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_timeout(Duration::from_millis(150))
        .with_base_url("xai", format!("{}/v1", fixture.base()));
    let provider = image_provider("xai").expect("xai row");
    let error = client
        .generate_image(provider, &xai_credential(), &ImageRequest::new("x"))
        .expect_err("read timeout");
    assert!(matches!(error, MediaError::Timeout(_)), "{error:?}");
    // The fixture thread is still sleeping; dropping the handle detaches it.
    drop(fixture);
}

// ---------------------------------------------------------------------------
// Video jobs
// ---------------------------------------------------------------------------

#[test]
fn video_submit_poll_completes_with_provenance() {
    let mut fixture = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![
            Reply::json(json!({
                "request_id": "vid-1",
                "status_url": format!("{base}/status/vid-1"),
                "response_url": format!("{base}/result/vid-1"),
            })),
            Reply::json(json!({ "status": "IN_QUEUE" })),
            Reply::json(json!({ "status": "IN_PROGRESS" })),
            Reply::json(json!({ "status": "COMPLETED" })),
            Reply::json(json!({ "video": { "url": format!("{base}/clip.mp4") } })),
            Reply::bytes("video/mp4", mp4_bytes()),
        ]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("fal-video", fixture.base());
    let provider = video_provider("fal-video").expect("fal video row");
    let credential =
        resolve_video_credential(provider, &env("FAL_KEY", "fal-test-key"), None).expect("key");
    let mut request = VideoRequest::new("a slow orbit").with_resolution("720p");
    request.duration = Some(8);
    request.audio = Some(true);
    request.aspect_ratio = Some("16:9".to_owned());

    let mut job = client
        .submit_video(provider, &credential, &request)
        .expect("submitted video job");
    assert_eq!(job.request_id, "vid-1");
    assert_eq!(job.model, "pixverse-v6");

    let mut completed = None;
    for _ in 0..10 {
        match client.poll_video(provider, &credential, &mut job) {
            Ok(VideoPoll::Pending { .. }) => continue,
            Ok(VideoPoll::Completed(video)) => {
                completed = Some(video);
                break;
            }
            Ok(VideoPoll::Failed { reason }) => panic!("unexpected failure: {reason}"),
            Err(error) => panic!("poll error: {error}"),
        }
    }
    fixture.join();

    let video = completed.expect("video completed");
    let requests = fixture.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/fal-ai/pixverse/v6/text-to-video");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Key fal-test-key")
    );
    let body = requests[0].json();
    assert_eq!(body["prompt"], "a slow orbit");
    assert_eq!(body["resolution"], "720p");
    assert_eq!(body["duration"], "8");
    assert_eq!(body["generate_audio"], true);
    assert!(
        body.get("aspect_ratio").is_none(),
        "pixverse-v6 has no aspect enum; unsupported keys are dropped"
    );
    assert_eq!(requests[1].path, "/status/vid-1");
    assert_eq!(requests[2].path, "/status/vid-1");
    assert_eq!(requests[3].path, "/status/vid-1");
    assert_eq!(requests[4].path, "/result/vid-1");
    assert_eq!(requests[5].path, "/clip.mp4");
    assert!(
        requests[5].header("authorization").is_none(),
        "the key must not follow the CDN URL"
    );

    assert_eq!(video.bytes, mp4_bytes());
    assert_eq!(video.mime, "video/mp4");
    assert_eq!(video.provenance.provider, "fal-video");
    assert_eq!(video.provenance.model, "pixverse-v6");
    assert_eq!(video.provenance.request_id, "vid-1");
    assert_eq!(video.provenance.prompt, "a slow orbit");
}

#[test]
fn video_failures_are_typed_and_models_are_refused() {
    let mut failed = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![
            Reply::json(json!({
                "request_id": "vid-2",
                "status_url": format!("{base}/status/vid-2"),
                "response_url": format!("{base}/result/vid-2"),
            })),
            Reply::json(json!({
                "status": "FAILED",
                "error": { "message": "content policy violation" },
            })),
        ]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("fal-video", failed.base());
    let provider = video_provider("fal-video").expect("fal video row");
    let credential =
        resolve_video_credential(provider, &env("FAL_KEY", "fal-test-key"), None).expect("key");
    let mut job = client
        .submit_video(provider, &credential, &VideoRequest::new("x"))
        .expect("submitted");
    match client.poll_video(provider, &credential, &mut job) {
        Ok(VideoPoll::Failed { reason }) => {
            assert!(reason.contains("content policy violation"), "{reason}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
    failed.join();

    let error = client
        .submit_video(
            provider,
            &credential,
            &VideoRequest::new("x").with_model("fal-ai/flux-2/klein/9b"),
        )
        .expect_err("image model is not a video model");
    assert_eq!(
        error,
        MediaError::NotVideoModel {
            model: "fal-ai/flux-2/klein/9b".to_owned()
        }
    );

    let mut deadline_fixture = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![Reply::json(json!({
            "request_id": "vid-3",
            "status_url": format!("{base}/status/vid-3"),
            "response_url": format!("{base}/result/vid-3"),
        }))]
    });
    let mut caps = fixture_caps();
    caps.video_deadline = Duration::from_millis(1);
    let deadline_client = MediaClient::for_fixtures()
        .with_caps(caps)
        .with_base_url("fal-video", deadline_fixture.base());
    let mut job = deadline_client
        .submit_video(provider, &credential, &VideoRequest::new("x"))
        .expect("submitted");
    thread::sleep(Duration::from_millis(2));
    let error = deadline_client
        .poll_video(provider, &credential, &mut job)
        .expect_err("deadline expired");
    assert_eq!(error, MediaError::DeadlineExceeded);
    deadline_fixture.join();
}

#[test]
fn video_poll_backoff_defers_requests_without_sleeping() {
    let mut fixture = Fixture::http(|port| {
        let base = format!("http://127.0.0.1:{port}");
        vec![
            Reply::json(json!({
                "request_id": "vid-4",
                "status_url": format!("{base}/status/vid-4"),
                "response_url": format!("{base}/result/vid-4"),
            })),
            Reply::json(json!({ "status": "IN_QUEUE" })),
        ]
    });
    let mut caps = fixture_caps();
    caps.poll_interval = Duration::from_millis(100);
    caps.poll_max = Duration::from_millis(200);
    let client = MediaClient::for_fixtures()
        .with_caps(caps)
        .with_base_url("fal-video", fixture.base());
    let provider = video_provider("fal-video").expect("fal video row");
    let credential =
        resolve_video_credential(provider, &env("FAL_KEY", "fal-test-key"), None).expect("key");
    let mut job = client
        .submit_video(provider, &credential, &VideoRequest::new("x"))
        .expect("submitted");
    match client.poll_video(provider, &credential, &mut job) {
        Ok(VideoPoll::Pending { retry_in }) => assert!(
            retry_in > Duration::ZERO && retry_in <= Duration::from_millis(100),
            "{retry_in:?}"
        ),
        other => panic!("expected first pending poll, got {other:?}"),
    }
    let before = fixture.requests().len();
    match client.poll_video(provider, &credential, &mut job) {
        Ok(VideoPoll::Pending { retry_in }) => {
            assert!(
                retry_in > Duration::ZERO && retry_in <= Duration::from_millis(200),
                "{retry_in:?}"
            );
        }
        other => panic!("expected deferred pending poll, got {other:?}"),
    }
    assert_eq!(
        fixture.requests().len(),
        before,
        "a not-yet-due poll must not issue an HTTP request"
    );
    assert!(job.backoff() > Duration::ZERO);
    fixture.join();
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

#[test]
fn managed_and_byok_keys_resolve_without_leaking_secrets() {
    let xai = image_provider("xai").expect("xai row");
    let empty = MapEnvironment::new();
    let error = resolve_image_credential(xai, &empty, None).expect_err("no key");
    let message = error.to_string();
    assert!(message.contains("XAI_API_KEY"), "{message}");
    assert!(message.contains("MODEL_API_KEY"), "{message}");

    let managed = ManagedCredential::new(Secret::new("managed-secret"), "https://managed.example");
    let error = resolve_image_credential(xai, &empty, Some(&managed))
        .expect_err("BYOK rows never consume a managed key");
    assert!(matches!(error, MediaError::MissingCredential { .. }));
    assert!(!error.to_string().contains("managed-secret"));

    let credential =
        resolve_image_credential(xai, &env("XAI_API_KEY", "xai-test-key"), Some(&managed))
            .expect("BYOK key");
    let debug = format!("{credential:?}");
    assert!(debug.contains("Secret(<redacted>)"), "{debug}");
    assert!(!debug.contains("xai-test-key"), "{debug}");

    let managed_provider = image_provider("nous-fal").expect("managed fal row");
    let credential =
        resolve_image_credential(managed_provider, &empty, Some(&managed)).expect("managed key");
    let debug = format!("{credential:?}");
    assert!(debug.contains("managed.example"), "{debug}");
    assert!(!debug.contains("managed-secret"), "{debug}");

    let error = resolve_image_credential(managed_provider, &empty, None)
        .expect_err("no managed gateway and no FAL_KEY");
    let message = error.to_string();
    assert!(message.contains("managed gateway"), "{message}");
    assert!(message.contains("FAL_KEY"), "{message}");

    let credential =
        resolve_image_credential(managed_provider, &env("FAL_KEY", "fal-direct-key"), None)
            .expect("managed row falls back to FAL_KEY");
    assert!(!format!("{credential:?}").contains("fal-direct-key"));
}

#[test]
fn provider_error_bodies_are_scrubbed_of_the_key() {
    let mut fixture = Fixture::http(|_port| {
        vec![Reply::json_status(
            401,
            json!({ "error": { "message": "bad key secret-key-123" } }),
        )]
    });
    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_base_url("xai", format!("{}/v1", fixture.base()));
    let provider = image_provider("xai").expect("xai row");
    let credential =
        resolve_image_credential(provider, &env("XAI_API_KEY", "secret-key-123"), None)
            .expect("key");
    let error = client
        .generate_image(provider, &credential, &ImageRequest::new("x"))
        .expect_err("401");
    fixture.join();
    let message = error.to_string();
    assert!(message.contains("HTTP 401"), "{message}");
    assert!(message.contains("[redacted]"), "{message}");
    assert!(!message.contains("secret-key-123"), "{message}");
    assert!(!format!("{error:?}").contains("secret-key-123"));
}

#[test]
fn portal_chat_schema_is_catalogued_but_refused() {
    let provider = image_provider("nous-portal").expect("portal row");
    assert_eq!(provider.schema, SchemaFamily::PortalChatCompletions);
    let managed = ManagedCredential::new(Secret::new("portal-secret"), "https://portal.example");
    let credential =
        resolve_image_credential(provider, &MapEnvironment::new(), Some(&managed)).expect("key");
    let error = MediaClient::for_fixtures()
        .generate_image(provider, &credential, &ImageRequest::new("x"))
        .expect_err("portal chat schema is not implemented");
    assert!(
        matches!(error, MediaError::UnsupportedSchema { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("chat-completions"), "{error}");
}

// ---------------------------------------------------------------------------
// HTTPS with pinned roots
// ---------------------------------------------------------------------------

struct TestCa {
    certificate: rcgen::Certificate,
    key: KeyPair,
    pem: String,
}

fn test_ca() -> TestCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes media test ca");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let key = KeyPair::generate().expect("CA key");
    let certificate = params.self_signed(&key).expect("CA certificate");
    let pem = certificate.pem();
    TestCa {
        certificate,
        key,
        pem,
    }
}

fn issue_certificate(
    ca: &TestCa,
    subject_alt_names: Vec<String>,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let mut params = CertificateParams::new(subject_alt_names).expect("leaf params");
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes media fixture");
    let key = KeyPair::generate().expect("leaf key");
    let certificate = params
        .signed_by(&key, &ca.certificate, &ca.key)
        .expect("leaf certificate");
    (
        certificate.der().clone(),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
}

fn server_config(
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .expect("server certificate"),
    )
}

#[test]
fn https_generations_use_the_pinned_root_store() {
    let ca = test_ca();
    let (certificate, key) = issue_certificate(&ca, vec!["127.0.0.1".to_owned()]);
    let config = server_config(certificate, key);
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind TLS fixture");
    let port = listener.local_addr().expect("TLS fixture address").port();
    let recorded = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&recorded);
    let handle = thread::spawn(move || {
        let Ok((tcp, _)) = listener.accept() else {
            return;
        };
        let Ok(connection) = ServerConnection::new(config) else {
            return;
        };
        let mut stream = StreamOwned::new(connection, tcp);
        let request = read_request(&mut stream);
        *captured.lock().expect("capture") = Some(request);
        let body = serde_json::to_vec(&json!({
            "data": [{ "b64_json": PNG_1X1, "revised_prompt": "tls" }],
        }))
        .expect("JSON");
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();
        stream.conn.send_close_notify();
        let _ = stream.flush();
    });

    let client = MediaClient::for_fixtures()
        .with_caps(fixture_caps())
        .with_tls_roots_pem(ca.pem.clone())
        .with_base_url("xai", format!("https://127.0.0.1:{port}/v1"));
    let provider = image_provider("xai").expect("xai row");
    let image: GeneratedImage = client
        .generate_image(
            provider,
            &xai_credential(),
            &ImageRequest::new("secure cube"),
        )
        .expect("HTTPS generation");
    handle.join().expect("TLS fixture thread");

    assert_eq!(image.bytes, png_bytes());
    assert_eq!(image.mime, "image/png");
    let request = recorded
        .lock()
        .expect("capture")
        .clone()
        .expect("recorded TLS request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/images/generations");
    assert_eq!(request.header("authorization"), Some("Bearer xai-test-key"));
}
