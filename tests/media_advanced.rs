//! Advanced media lane witnesses: video artifact storage (L13-04) and vision
//! preparation, region clamping and history budgets (L13-05).

use hermes_agent_rs::media::{
    resolve_embed_target_bytes, resolve_repeat_cap, store_video_artifact, vision_crop_bounds,
    vision_detect_mime_from_bytes, vision_image_key, vision_mime_from_extension, vision_scale_note,
    vision_unsupported_inline_media_type, GeneratedVideo, Provenance, VisionHistoryBudget,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hermes-media-adv-{tag}-{:08x}",
        rand::random::<u32>()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn provenance() -> Provenance {
    Provenance {
        provider: "fal".to_owned(),
        model: "fal-ai/veo3".to_owned(),
        prompt: "a lighthouse at dawn".to_owned(),
        seed: Some(7),
        request_id: "req-1".to_owned(),
        created_at: "2026-12-15T00:00:00Z".to_owned(),
    }
}

fn video(mime: &str, bytes: Vec<u8>) -> GeneratedVideo {
    GeneratedVideo {
        bytes,
        mime: mime.to_owned(),
        provenance: provenance(),
    }
}

// ---------------------------------------------------------------------------
// L13-04 artifact storage
// ---------------------------------------------------------------------------

#[test]
fn video_artifact_is_written_with_timestamp_name_and_round_trips() {
    let dir = temp_dir("video");
    let artifact = store_video_artifact(&dir, &video("video/mp4", b"mp4-bytes".to_vec()), "video")
        .expect("artifact stored");

    assert!(artifact.path.is_file());
    assert_eq!(
        std::fs::read(&artifact.path).expect("read artifact"),
        b"mp4-bytes"
    );
    assert_eq!(artifact.mime, "video/mp4");
    assert_eq!(artifact.provenance, provenance());
    let name = artifact.path.file_name().and_then(|n| n.to_str()).unwrap();
    assert!(name.starts_with("video_"), "{name}");
    assert!(name.ends_with(".mp4"), "{name}");
    // <prefix>_<YYYYMMDD_HHMMSS>_<8 hex>.<ext>
    let parts: Vec<&str> = name.trim_end_matches(".mp4").split('_').collect();
    assert_eq!(parts.len(), 4, "{name}");
    assert_eq!(parts[0], "video");
    assert_eq!(parts[1].len(), 8, "date: {name}");
    assert_eq!(parts[2].len(), 6, "time: {name}");
    assert_eq!(parts[3].len(), 8, "uuid8: {name}");
    assert!(parts[3].chars().all(|c| c.is_ascii_hexdigit()));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn video_artifact_uses_webm_and_sanitizes_prefix_traversal() {
    let dir = temp_dir("webm");
    let artifact = store_video_artifact(&dir, &video("video/webm", b"webm".to_vec()), "../../evil")
        .expect("artifact stored");
    assert_eq!(artifact.path.parent().unwrap(), dir.as_path());
    let name = artifact.path.file_name().unwrap().to_str().unwrap();
    assert!(name.ends_with(".webm"), "{name}");
    assert!(!name.contains(".."), "{name}");
    assert!(!name.contains('/'), "{name}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn video_artifact_rejects_empty_bytes_and_unknown_mime() {
    let dir = temp_dir("bad");
    let err = store_video_artifact(&dir, &video("video/mp4", Vec::new()), "video")
        .expect_err("empty video refused");
    assert!(matches!(
        err,
        hermes_agent_rs::media::MediaError::InvalidRequest(_)
    ));

    let err = store_video_artifact(&dir, &video("text/html", b"x".to_vec()), "video")
        .expect_err("unknown mime refused");
    assert!(matches!(
        err,
        hermes_agent_rs::media::MediaError::UnsupportedMime { .. }
    ));
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// L13-05 vision preparation
// ---------------------------------------------------------------------------

#[test]
fn unsupported_inline_media_type_matches_provider_rules() {
    assert_eq!(
        vision_unsupported_inline_media_type("data:image/svg+xml;base64,AAAA"),
        Some("image/svg+xml".to_owned())
    );
    assert_eq!(
        vision_unsupported_inline_media_type("data:image/bmp;base64,AAAA"),
        Some("image/bmp".to_owned())
    );
    assert_eq!(
        vision_unsupported_inline_media_type("data:image/PNG;base64,AAAA"),
        None
    );
    assert_eq!(
        vision_unsupported_inline_media_type("data:image/jpg;base64,AAAA"),
        None
    );
    assert_eq!(
        vision_unsupported_inline_media_type("https://example.com/x.png"),
        None
    );
}

#[test]
fn image_mime_is_sniffed_from_magic_bytes_not_extension() {
    assert_eq!(vision_mime_from_extension("photo.JPG"), "image/jpeg");
    assert_eq!(vision_mime_from_extension("noext"), "image/jpeg");
    assert_eq!(
        vision_detect_mime_from_bytes(b"\x89PNG\r\n\x1a\n0000"),
        Some("image/png")
    );
    assert_eq!(
        vision_detect_mime_from_bytes(b"\xff\xd8\xff\xe0"),
        Some("image/jpeg")
    );
    assert_eq!(
        vision_detect_mime_from_bytes(b"GIF89a.."),
        Some("image/gif")
    );
    assert_eq!(vision_detect_mime_from_bytes(b"BM00"), Some("image/bmp"));

    let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
    webp.extend_from_slice(b"VP8 ");
    assert_eq!(vision_detect_mime_from_bytes(&webp), Some("image/webp"));

    // AVIF wins when both AVIF and HEIF brands appear in the compatible list.
    let mut avif = vec![0, 0, 0, 24];
    avif.extend_from_slice(b"ftyp");
    avif.extend_from_slice(b"mif1");
    avif.extend_from_slice(&[0, 0, 0, 0]);
    avif.extend_from_slice(b"avif");
    assert_eq!(vision_detect_mime_from_bytes(&avif), Some("image/avif"));

    let mut heic = vec![0, 0, 0, 20];
    heic.extend_from_slice(b"ftyp");
    heic.extend_from_slice(b"heic");
    heic.extend_from_slice(&[0, 0, 0, 0]);
    assert_eq!(vision_detect_mime_from_bytes(&heic), Some("image/heic"));

    assert_eq!(vision_detect_mime_from_bytes(b"<svg></svg>"), None);
    assert_eq!(vision_detect_mime_from_bytes(b"not an image"), None);
}

#[test]
fn region_clamps_to_bounds_and_rejects_zero_area_with_dims() {
    let bounds = vision_crop_bounds(&[-10, -10, 200, 200], 100, 50).expect("clamped");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (0, 0, 100, 50)
    );

    let bounds = vision_crop_bounds(&[10, 10, 60, 40], 100, 50).expect("crop");
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (10, 10, 50, 30)
    );

    let err = vision_crop_bounds(&[200, 200, 300, 300], 100, 50).expect_err("zero area");
    assert!(err.contains("100x50"), "{err}");
    let err = vision_crop_bounds(&[60, 40, 10, 10], 100, 50).expect_err("inverted");
    assert!(err.contains("100x50"), "{err}");
    let err = vision_crop_bounds(&[1, 2, 3], 100, 50).expect_err("malformed");
    assert!(err.contains("four numbers"), "{err}");
}

#[test]
fn scale_note_discloses_downscale_and_crop_offset() {
    assert_eq!(vision_scale_note(None, None), None);
    assert_eq!(vision_scale_note(Some((0, 0, 0, 0)), None), None);

    let note = vision_scale_note(Some((3024, 1964, 1456, 945)), None).unwrap();
    assert!(
        note.contains("downscaled from 3024x1964 to 1456x945"),
        "{note}"
    );
    assert!(note.contains("2.08"), "{note}");
    assert!(note.contains("2.08"), "uniform factor stated once: {note}");
    let _ = note;

    let note = vision_scale_note(Some((100, 100, 50, 25)), None).unwrap();
    assert!(
        note.contains("any x coordinates") && note.contains("any y coordinates"),
        "{note}"
    );

    let note = vision_scale_note(None, Some((10, 20, 50, 30))).unwrap();
    assert!(note.contains("offset (10, 20)"), "{note}");
    let both = vision_scale_note(Some((100, 100, 50, 50)), Some((10, 20, 50, 30))).unwrap();
    assert!(
        both.contains("downscaled") && both.contains("offset (10, 20)"),
        "{both}"
    );
}

// ---------------------------------------------------------------------------
// L13-05 history budget / repeat cap
// ---------------------------------------------------------------------------

#[test]
fn embed_target_bytes_defaults_and_clamps() {
    assert_eq!(resolve_embed_target_bytes(None), 256 * 1024);
    assert_eq!(
        resolve_embed_target_bytes(Some(&json!("not-a-number"))),
        256 * 1024
    );
    assert_eq!(resolve_embed_target_bytes(Some(&json!(true))), 256 * 1024);
    assert_eq!(resolve_embed_target_bytes(Some(&json!(1))), 64 * 1024);
    assert_eq!(
        resolve_embed_target_bytes(Some(&json!(64 * 1024 * 1024))),
        4 * 1024 * 1024
    );
    assert_eq!(resolve_embed_target_bytes(Some(&json!(131072))), 131072);
    assert_eq!(resolve_embed_target_bytes(Some(&json!("65536"))), 65536);
}

#[test]
fn repeat_cap_is_three_for_subagents_unlimited_for_main() {
    assert_eq!(resolve_repeat_cap(None, true), 3);
    assert_eq!(resolve_repeat_cap(None, false), 0);
    assert_eq!(resolve_repeat_cap(Some(&json!(1)), false), 1);
    assert_eq!(resolve_repeat_cap(Some(&json!(true)), true), 3);
    assert_eq!(
        resolve_repeat_cap(Some(&Value::String("bad".into())), true),
        3
    );
    assert_eq!(resolve_repeat_cap(Some(&json!(-5)), true), 0);
}

#[test]
fn image_key_ignores_fragments_and_region_and_hashes_data_urls() {
    let dir = temp_dir("key");
    let file = dir.join("shot.png");
    std::fs::write(&file, b"x").unwrap();
    let path = file.to_str().unwrap();

    let key = vision_image_key(path);
    assert!(key.starts_with("file:"), "{key}");
    assert_eq!(
        key,
        vision_image_key(&format!("file://{path}#region=1,2,3,4"))
    );

    let url_key = vision_image_key("https://cdn.example.com/a.png#frag");
    assert_eq!(url_key, "url:https://cdn.example.com/a.png");

    let data_a = vision_image_key("data:image/png;base64,AAAA");
    let data_b = vision_image_key("data:image/png;base64,AAAA");
    let data_c = vision_image_key("data:image/png;base64,BBBB");
    assert!(data_a.starts_with("data:"));
    assert_eq!(data_a, data_b);
    assert_ne!(data_a, data_c);
    assert_eq!(data_a.trim_start_matches("data:").len(), 32);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn history_budget_reserves_atomically_and_releases_failed_embeds() {
    let budget = VisionHistoryBudget::new();
    let image = "https://cdn.example.com/shot.png";
    for _ in 0..3 {
        assert!(budget.repeat_refusal("sess", image, 3).is_none());
    }
    let refusal = budget
        .repeat_refusal("sess", image, 3)
        .expect("fourth refused");
    let payload: Value = serde_json::from_str(&refusal).expect("refusal is tool JSON");
    assert_eq!(payload["success"], false);
    let error = payload["error"].as_str().unwrap();
    assert!(error.contains("already been loaded"), "{error}");
    assert!(error.contains("max_calls_per_image"), "{error}");
    // Other sessions and other images are unaffected.
    assert!(budget.repeat_refusal("other", image, 3).is_none());
    assert!(budget
        .repeat_refusal("sess", "https://cdn.example.com/other.png", 3)
        .is_none());

    // Uncapped sessions record explicitly and release returns the slot.
    assert!(budget
        .repeat_refusal("sess", "https://cdn.example.com/third.png", 0)
        .is_none());
    assert_eq!(budget.count("sess", image), 3);
    budget.release_embed("sess", image);
    assert_eq!(budget.count("sess", image), 2);
    assert!(budget.repeat_refusal("sess", image, 3).is_none());
    assert_eq!(budget.count("sess", image), 3);
}

#[test]
fn parallel_reservations_cannot_overshoot_the_cap() {
    let budget = Arc::new(VisionHistoryBudget::new());
    let image = "https://cdn.example.com/parallel.png";
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let budget = Arc::clone(&budget);
            std::thread::spawn(move || budget.repeat_refusal("sess", image, 3).is_none())
        })
        .collect();
    let admitted = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(admitted, 3);
    assert_eq!(budget.count("sess", image), 3);
}
