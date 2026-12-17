use std::collections::BTreeMap;

use base64::Engine as _;
use serde_json::{json, Value};

use hermes_agent_rs::video_generation::*;

struct FakeUploader {
    uploads: Vec<(String, String)>,
    fail_image_free: bool,
}
impl FakeUploader {
    fn new() -> Self {
        Self {
            uploads: Vec::new(),
            fail_image_free: false,
        }
    }
}
impl MediaUploader for FakeUploader {
    fn upload(&mut self, data: &[u8], mime: &str, kind: &str) -> Result<String, UploadRefusal> {
        if self.fail_image_free && kind == "image" {
            return Err(UploadRefusal {
                code: FREE_CREDITS_EXHAUSTED.to_owned(),
                message: "free credits".to_owned(),
            });
        }
        let name = format!("{kind}{}", self.uploads.len());
        self.uploads.push((kind.to_owned(), mime.to_owned()));
        let _ = data;
        Ok(format!("https://v3.fal.media/files/{name}"))
    }
}

fn wav(seconds: f64, rate: u32, width: u16) -> Vec<u8> {
    let channels = 2u16;
    let frames = (seconds * rate as f64) as u32;
    let data_len = frames * width as u32 * channels as u32;
    let block_align = width * channels;
    let byte_rate = rate * block_align as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&(width * 8).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(out.len() + data_len as usize, 0);
    out
}

fn data_url(bytes: &[u8], mime: &str) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn png_1x1() -> String {
    data_url(
        &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0],
        "image/png",
    )
}

fn ok_submit(_endpoint: &str, _payload: &Value) -> Result<SubmitHandle, String> {
    Ok(SubmitHandle {
        request_id: "req-1".to_owned(),
    })
}
fn ok_wait(_h: &SubmitHandle) -> Result<Value, String> {
    Ok(json!({"video": {"url": "https://cdn.example/out.mp4", "duration": 5.0}}))
}

fn run(
    family_id: &str,
    args: Value,
    managed: bool,
    rollout: &RolloutState,
    uploader: &mut FakeUploader,
    jobs: &mut Vec<(String, Value)>,
    uploads: &mut usize,
) -> Value {
    let mut submit = |ep: &str, payload: &Value| {
        jobs.push((ep.to_owned(), payload.clone()));
        Ok(SubmitHandle {
            request_id: "req-1".to_owned(),
        })
    };
    let mut wait = ok_wait;
    let result = generate_fal(
        Some(family_id),
        "go",
        &args,
        managed,
        rollout,
        uploader,
        &mut submit,
        &mut wait,
    );
    *uploads += uploader.uploads.len();
    result
}

#[test]
fn refusal_table_covers_every_reference_error_type() {
    let rollout = RolloutState::shipped();
    let cases: Vec<(&str, Value, bool, &str, &str)> = vec![
        (
            "happy-wan",
            json!({"reference_video_urls": ["https://e.com/a.mp4"]}),
            true,
            "reference_unsupported",
            "does not take reference_video_urls",
        ),
        (
            "grok-imagine-1.5",
            json!({"reference_image_urls": ["https://e.com/a.png"]}),
            true,
            "reference_pending_rollout",
            "not enabled for billing",
        ),
        (
            "wan-3.0",
            json!({"reference_image_urls": ["https://e.com/a.png"]}),
            false,
            "",
            "",
        ),
        (
            "wan-3.0",
            json!({"reference_image_urls": ["https://e.com/a.png"]}),
            true,
            "",
            "",
        ),
        (
            "wan-3.0",
            json!({"reference_video_urls": ["https://e.com/a.mp4"]}),
            false,
            "",
            "",
        ),
        (
            "kling-o3",
            json!({"reference_image_urls": ["https://e.com/a.png", "https://e.com/b.png", "https://e.com/c.png", "https://e.com/d.png", "https://e.com/e.png", "https://e.com/f.png", "https://e.com/g.png", "https://e.com/h.png"]}),
            true,
            "too_many_references",
            "at most 7 items",
        ),
        (
            "wan-2.6",
            json!({"reference_image_urls": ["https://e.com/a.png"]}),
            false,
            "reference_unsupported",
            "does not take reference_image_urls",
        ),
        (
            "wan-2.6",
            json!({"reference_video_urls": []}),
            false,
            "modality_unsupported",
            "has no text endpoint",
        ),
        (
            "grok-imagine-1.5",
            json!({"reference_image_urls": []}),
            false,
            "",
            "",
        ),
        (
            "happy-horse",
            json!({"reference_image_urls": ["https://e.com/a.png"]}),
            false,
            "",
            "",
        ),
        (
            "seedance-2.0",
            json!({"reference_audio_urls": ["https://e.com/a.wav"]}),
            false,
            "audio_reference_without_visual",
            "alongside reference audio",
        ),
        (
            "wan-3.0",
            json!({"video_url": "https://e.com/a.mp4"}),
            false,
            "modality_unsupported",
            "cannot edit a source video",
        ),
        (
            "kling-v4.5-preview",
            json!({"end_image_url": "https://e.com/e.png"}),
            false,
            "end_image_without_start",
            "needs image_url",
        ),
        (
            "wan-3.0",
            json!({"camera_motion": "zoom"}),
            false,
            "camera_motion_unsupported",
            "has no camera controls",
        ),
        (
            "ltx-2.5",
            json!({"camera_motion": "zoom"}),
            false,
            "invalid_camera_motion",
            "is not one of ltx-2.5's",
        ),
        (
            "ltx-2.5",
            json!({"end_image_url": ""}),
            false,
            "invalid_media_argument",
            "must be a non-empty string",
        ),
    ];
    for (family_id, args, managed, expected_type, expected_snippet) in cases {
        let mut uploader = FakeUploader::new();
        let mut jobs = Vec::new();
        let mut uploads = 0;
        let result = run(
            family_id,
            args,
            managed,
            &rollout,
            &mut uploader,
            &mut jobs,
            &mut uploads,
        );
        if expected_type.is_empty() {
            assert_eq!(result["success"], json!(true), "{family_id}: {result}");
        } else {
            assert_eq!(result["success"], json!(false), "{family_id}: {result}");
            assert_eq!(
                result["error_type"],
                json!(expected_type),
                "{family_id}: {result}"
            );
            assert!(
                result["error"].as_str().unwrap().contains(expected_snippet),
                "{family_id}: {result}"
            );
            assert!(
                jobs.is_empty() && uploader.uploads.is_empty(),
                "{family_id}: refused jobs must not submit or upload"
            );
        }
    }
}

#[test]
fn every_kind_is_read_and_checked_before_any_upload() {
    let rollout = RolloutState::shipped();
    let dir = std::env::temp_dir().join(format!("vg-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let still = dir.join("a.png");
    std::fs::write(
        &still,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
    )
    .unwrap();
    let fake_video = dir.join("v.mp4");
    std::fs::write(&fake_video, b"not a video at all").unwrap();
    let mut uploader = FakeUploader::new();
    let mut jobs = Vec::new();
    let mut uploads = 0;
    let result = run(
        "seedance-2.0",
        json!({"reference_image_urls": ["https://e.com/a.png"], "reference_video_urls": [fake_video.to_string_lossy()]}),
        false,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(
        result["error_type"],
        json!("invalid_reference_input"),
        "{result}"
    );
    assert!(result["error"].as_str().unwrap().contains("video"));
    assert!(jobs.is_empty() && uploader.uploads.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn managed_reference_audio_must_be_owned_pcm_wav_with_a_duration() {
    let rollout = RolloutState::shipped();
    let good_wav = data_url(&wav(2.0, 44100, 2), "audio/wav");
    let good_png = png_1x1();

    let bad_cases: Vec<(String, &str)> = vec![
        ("HtTpS://e.com/a.wav".to_owned(), "must be local"),
        (
            data_url(
                &wav(3.0, 44100, 2)[..wav(3.0, 44100, 2).len() - 2],
                "audio/wav",
            ),
            "incomplete",
        ),
        (
            data_url(b"ID3\x04\0\0\0\0\0\0\xff\xfb\xff\xfb", "audio/mpeg"),
            "ffmpeg -i in.mp3",
        ),
        (data_url(&wav(2.0, 44100, 3), "audio/wav"), "16-bit PCM"),
        (data_url(&wav(2.0, 11025, 2), "audio/wav"), "16-bit PCM"),
        (
            data_url(&wav(1.0, 44100, 2), "audio/wav"),
            "each clip must be 2-45 s",
        ),
    ];
    for (clip, needle) in bad_cases {
        let mut uploader = FakeUploader::new();
        let mut jobs = Vec::new();
        let mut uploads = 0;
        let result = run(
            "happy-wan",
            json!({"duration": 5, "reference_audio_urls": [clip], "reference_image_urls": [good_png]}),
            true,
            &rollout,
            &mut uploader,
            &mut jobs,
            &mut uploads,
        );
        assert_eq!(result["success"], json!(false), "{result}");
        assert!(
            result["error"].as_str().unwrap().contains(needle),
            "{needle}: {result}"
        );
        assert!(jobs.is_empty() && uploader.uploads.is_empty());
    }

    let mut uploader = FakeUploader::new();
    let mut jobs = Vec::new();
    let mut uploads = 0;
    let no_duration = run(
        "happy-wan",
        json!({"reference_audio_urls": [good_wav], "reference_image_urls": [good_png]}),
        true,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(
        no_duration["error_type"],
        json!("reference_needs_duration"),
        "{no_duration}"
    );

    let remote = run(
        "happy-wan",
        json!({"duration": 5, "reference_audio_urls": ["https://e.com/a.wav"], "reference_image_urls": [good_png]}),
        true,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(
        remote["error_type"],
        json!("reference_not_owned"),
        "{remote}"
    );

    let two_long = vec![data_url(&wav(30.0, 16000, 2), "audio/wav"); 2];
    let too_long = run(
        "happy-wan",
        json!({"duration": 5, "reference_audio_urls": two_long, "reference_image_urls": [good_png]}),
        true,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert!(
        too_long["error"].as_str().unwrap().contains("at most 45 s"),
        "{too_long}"
    );

    let mut uploader = FakeUploader::new();
    let mut jobs = Vec::new();
    let mut uploads = 0;
    let good = run(
        "happy-wan-prime",
        json!({"duration": 5, "reference_audio_urls": [good_wav], "reference_image_urls": [good_png]}),
        true,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(good["success"], json!(true), "{good}");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0, "alibaba/happy-wan/prime/reference-to-video");
    assert_eq!(
        jobs[0].1["reference_audio_urls"],
        json!(["https://v3.fal.media/files/audio1"])
    );
    assert_eq!(
        jobs[0].1["reference_image_urls"],
        json!(["https://v3.fal.media/files/image0"])
    );
    assert_eq!(
        uploader.uploads,
        vec![
            ("image".to_owned(), "image/png".to_owned()),
            ("audio".to_owned(), "audio/wav".to_owned())
        ]
    );
}

#[test]
fn managed_route_offers_what_the_production_gateway_admits() {
    let rollout = RolloutState::shipped();
    let caps = capabilities("happy-wan", true, &rollout);
    assert_eq!(caps["max_reference_audios"], json!(10));
    assert_eq!(caps["max_reference_videos"], json!(0));
    assert!(caps.get("unsupported_reasons").is_none(), "{caps:?}");
    let kling = capabilities("kling-v4.5-preview", true, &rollout);
    assert_eq!(kling["supports_end_image"], json!(true));
    assert!(kling.get("unsupported_reasons").is_none());
    let grok = capabilities("grok-imagine-1.5", true, &rollout);
    assert_eq!(grok["max_reference_images"], json!(0));
    assert!(grok["unsupported_reasons"]["reference_image_urls"]
        .as_str()
        .unwrap()
        .contains("not enabled for billing"));
    for fid in all_family_ids() {
        assert_eq!(
            capabilities(fid, true, &rollout)["max_reference_videos"],
            json!(0),
            "{fid}"
        );
    }
}

#[test]
fn end_frames_reach_the_endpoint_and_managed_follows_its_rollout_switch() {
    for (family_id, switch) in [
        ("kling-v4.5-preview", Some(ROLLOUT_KLING_45_END_FRAME)),
        ("happy-wan", None),
        ("happy-wan-prime", None),
    ] {
        let endpoint = family(family_id).unwrap().image_endpoint.unwrap();
        for (managed, enabled) in [(false, false), (true, false), (true, true)] {
            let mut rollout = RolloutState::shipped();
            if let Some(key) = switch {
                rollout.set(key, enabled);
            }
            let held = switch.is_some() && managed && !enabled;
            let caps = capabilities(family_id, managed, &rollout);
            assert_eq!(
                caps["supports_end_image"] == json!(!held),
                true,
                "{family_id} {managed} {enabled}"
            );
            let mut uploader = FakeUploader::new();
            let mut jobs = Vec::new();
            let mut uploads = 0;
            let result = run(
                family_id,
                json!({"duration": 5, "image_url": "https://s.png", "end_image_url": "https://e.png"}),
                managed,
                &rollout,
                &mut uploader,
                &mut jobs,
                &mut uploads,
            );
            if held {
                assert_eq!(
                    result["error_type"],
                    json!("end_image_pending_rollout"),
                    "{result}"
                );
                assert!(result["error"].as_str().unwrap().contains("FAL_KEY"));
                assert!(jobs.is_empty());
                continue;
            }
            assert_eq!(result["success"], json!(true), "{result}");
            assert_eq!(jobs.len(), 1);
            let (target, payload) = &jobs[0];
            assert_eq!(target, endpoint);
            assert_eq!(payload["start_image_url"], json!("https://s.png"));
            assert_eq!(payload["end_image_url"], json!("https://e.png"));
            if family_id == "kling-v4.5-preview" {
                assert_eq!(payload["duration"], json!(5));
            }
        }
    }
}

#[test]
fn media_inputs_validate_and_build_strict_payloads() {
    let rollout = RolloutState::shipped();
    let mut caps = capabilities("grok-imagine-1.5", false, &rollout);
    let edited = check_media_request(
        &caps,
        &json!({"video_url": "https://e.com/a.mp4", "resolution": "auto"}),
    )
    .unwrap();
    assert_eq!(edited["video_url"], json!("https://e.com/a.mp4"));
    assert_eq!(edited["resolution"], json!("auto"));
    let bad = check_media_request(
        &caps,
        &json!({"video_url": "https://e.com/a.mp4", "resolution": "1080p"}),
    )
    .unwrap_err();
    assert!(
        bad.contains("resolution must be one of auto, 480p, 720p"),
        "{bad}"
    );
    assert!(check_media_request(
        &caps,
        &json!({"video_url": "https://e.com/a.mp4", "seed": 1})
    )
    .unwrap_err()
    .contains("seed not supported"));

    let mut uploader = FakeUploader::new();
    let mut submitted = None;
    let mut submit = |ep: &str, payload: &Value| {
        submitted = Some((ep.to_owned(), payload.clone()));
        Ok(SubmitHandle {
            request_id: "req-edit".to_owned(),
        })
    };
    let result = generate_fal(
        Some("grok-imagine-1.5"),
        "make it blue",
        &json!({"video_url": "https://e.com/a.mp4", "resolution": "auto"}),
        true,
        &rollout,
        &mut uploader,
        &mut submit,
        &mut ok_wait,
    );
    assert_eq!(result["success"], json!(true), "{result}");
    assert_eq!(result["operation"], json!("edit"));
    let (ep, payload) = submitted.unwrap();
    assert_eq!(ep, "xai/grok-imagine-video/edit-video");
    assert_eq!(payload["video_url"], json!("https://e.com/a.mp4"));
    assert_eq!(payload["resolution"], json!("auto"));

    caps = capabilities("infinitalk", false, &rollout);
    assert_eq!(caps["audio_input"]["default_resolution"], json!("480p"));
    let err = check_media_request(&caps, &json!({"audio_url": "https://e.com/a.wav"})).unwrap_err();
    assert!(err.contains("image_url (the face to animate) is required"));
    let avatar = check_media_request(
        &caps,
        &json!({"audio_url": "https://e.com/a.wav", "image_url": "https://e.com/f.png", "duration": 10}),
    ).unwrap();
    let mut uploader = FakeUploader::new();
    let payload = build_media_payload(
        &INFINITALK,
        &avatar,
        "talk",
        Some("https://e.com/f.png"),
        false,
        None,
        &mut uploader,
    )
    .unwrap();
    assert_eq!(payload["audio_url"], json!("https://e.com/a.wav"));
    assert_eq!(payload["image_url"], json!("https://e.com/f.png"));
    assert_eq!(frames_for_duration(Some(10)), Some(249));
    assert_eq!(frames_for_duration(None), None);
    assert_eq!(frames_for_duration(Some(30)), Some(721));
    assert_eq!(frames_for_duration(Some(2)), Some(49));
    assert_eq!(
        output_seconds(
            &INFINITALK,
            &json!({"num_frames": 145}).as_object().unwrap().clone(),
            &json!({})
        ),
        Some(5.8)
    );
    assert_eq!(
        output_seconds(&GROK_EDIT, &serde_json::Map::new(), &json!({"duration": 4})),
        Some(4.0)
    );
}

#[test]
fn direct_route_inlines_images_and_managed_audio_can_fall_back_to_inline_images() {
    let rollout = RolloutState::shipped();
    let mut uploader = FakeUploader::new();
    let mut jobs = Vec::new();
    let mut uploads = 0;
    let result = run(
        "wan-3.0",
        json!({"image_url": png_1x1()}),
        false,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(result["success"], json!(true), "{result}");
    assert_eq!(jobs[0].0, "alibaba/wan-3.0/image-to-video");
    assert!(jobs[0].1["start_image_url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    assert!(uploader.uploads.is_empty());

    let dir = std::env::temp_dir().join(format!("vg-inline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let still = dir.join("face.png");
    std::fs::write(
        &still,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
    )
    .unwrap();
    let mut uploader = FakeUploader::new();
    uploader.fail_image_free = true;
    let mut jobs = Vec::new();
    let mut uploads = 0;
    let result = run(
        "infinitalk",
        json!({"audio_url": "https://e.com/a.wav", "image_url": still.to_string_lossy()}),
        true,
        &rollout,
        &mut uploader,
        &mut jobs,
        &mut uploads,
    );
    assert_eq!(result["success"], json!(true), "{result}");
    assert!(
        jobs[0].1["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "{:?}",
        jobs[0]
    );
    assert_eq!(result["duration_seconds"], json!(5.0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wav_parser_accepts_pcm_and_rejects_inconsistent_chunks() {
    assert!((pcm_wav_seconds(&wav(2.0, 44100, 2)).unwrap() - 2.0).abs() < 0.01);
    let mut mono = wav(3.0, 16000, 2);
    let data_start = 44;
    let _ = &mut mono;
    assert!(pcm_wav_seconds(&mono[..data_start]).is_err());
    let mut bad_rate = wav(2.0, 44100, 2);
    bad_rate[28..32].copy_from_slice(&(1u32).to_le_bytes());
    assert!(pcm_wav_seconds(&bad_rate)
        .unwrap_err()
        .contains("16-bit PCM"));
    assert!(pcm_wav_seconds(b"ID3\x04\xff\xfb\xff\xfb")
        .unwrap_err()
        .contains("ffmpeg -i in.mp3"));
}

#[test]
fn reference_specs_cover_every_documented_family() {
    let expected = [
        "kling-o3",
        "wan-3.0",
        "wan-3.0-prime",
        "wan-2.6",
        "happy-wan",
        "happy-wan-prime",
        "minimax-h3",
        "minimax-h3-max",
        "minimax-h3-max-turbo",
        "grok-imagine-1.5",
        "grok-imagine",
        "gemini-omni-flash",
        "happy-horse",
        "seedance-2.0",
        "seedance-2.0-mini",
        "seedance-2.0-fast",
        "seedance-2.5",
    ];
    for fid in expected {
        assert!(reference_endpoint(fid).is_some(), "{fid}");
    }
    let refs: BTreeMap<String, Vec<String>> =
        BTreeMap::from([("image".to_owned(), vec!["https://e.com/a.png".to_owned()])]);
    assert!(refusal(
        "seedance-2.0",
        &refs,
        false,
        &RolloutState::shipped(),
        None,
        None,
        None,
        None,
        None
    )
    .is_none());
    let empty: BTreeMap<String, Vec<String>> = BTreeMap::from([("image".to_owned(), Vec::new())]);
    let (message, kind) = refusal(
        "grok-imagine-1.5",
        &empty,
        false,
        &RolloutState::shipped(),
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(kind, "missing_reference_images");
    assert!(message.contains("needs at least 1 item(s)"), "{message}");
    let fields = payload_fields("seedance-2.0", &refs, false);
    assert_eq!(
        fields.get("image_urls"),
        Some(&vec!["https://e.com/a.png".to_owned()])
    );
    let managed_fields = payload_fields("happy-wan", &refs, true);
    assert_eq!(
        managed_fields.get("reference_image_urls"),
        Some(&vec!["https://e.com/a.png".to_owned()])
    );
}
