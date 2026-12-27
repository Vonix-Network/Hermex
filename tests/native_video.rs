use hermes_agent_rs::media_input::lookup_supports_video;
use hermes_agent_rs::native_video::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hermex_native_video_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn video_messages(path: &str, tail: &str) -> Vec<Value> {
    vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": format!("[Video frames from {path} | 1 frame in order; no soundtrack]")},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}},
            {"type": "text", "text": tail},
        ]
    })]
}

#[test]
fn video_capability_override_and_route_gate() {
    let cfg = json!({"model": {"provider": "custom", "default": "m1", "supports_video": true}});
    assert_eq!(
        lookup_supports_video("custom", "m1", Some(&cfg), "custom"),
        Some(true)
    );
    assert_eq!(
        lookup_supports_video("custom", "other", Some(&cfg), "custom"),
        None
    );
    let state = NativeVideoState::new();
    assert!(route_takes_video(
        &state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom"
    ));
    assert!(!route_takes_video(
        &state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "codex_responses",
        Some(&cfg),
        "custom"
    ));
}

#[test]
fn attach_swaps_video_group_for_real_file_and_keeps_bytes_stable() {
    let bytes = b"\x00\x00\x00\x18ftypmp42dummyvideo-bytes";
    let path = temp_file("clip.mp4", bytes);
    let path_str = path.to_string_lossy().into_owned();
    let cfg = json!({"model": {"provider": "custom", "default": "m1", "supports_video": true}});
    let mut state = NativeVideoState::new();
    let messages = video_messages(&path_str, "what happens in this clip?");
    let out = attach_native_videos(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(state.native_video_sent());
    let content = out[0]["content"].as_array().unwrap();
    assert_eq!(
        content[0]["text"],
        format!("[Video file with its soundtrack: {path_str}]")
    );
    assert_eq!(content[1]["type"], "video_url");
    let url = content[1]["video_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:video/mp4;base64,"));
    let decoded = video_url_bytes(&out);
    assert_eq!(decoded, vec![bytes.to_vec()]);
    // Frame image was skipped; trailing text kept.
    assert!(content
        .iter()
        .any(|part| part["type"] == "text" && part["text"] == "what happens in this clip?"));

    // A second turn with the same clip repeats the exact same bytes (cache-stable).
    let again = attach_native_videos(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert_eq!(video_url_bytes(&again), vec![bytes.to_vec()]);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn non_video_route_leaves_frames_untouched() {
    let path = temp_file("clip.mp4", b"dummy");
    let path_str = path.to_string_lossy().into_owned();
    let cfg = json!({"model": {"provider": "custom", "default": "m1", "supports_video": false}});
    let mut state = NativeVideoState::new();
    let messages = video_messages(&path_str, "describe");
    let out = attach_native_videos(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert_eq!(out, messages);
    assert!(!state.native_video_sent());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn refusal_recovery_retries_frames_and_remembers_media_refusing_route() {
    let bytes = b"dummyvideo-bytes-for-recovery";
    let path = temp_file("recover.mp4", bytes);
    let path_str = path.to_string_lossy().into_owned();
    let cfg = json!({"model": {"provider": "custom", "default": "m1", "supports_video": true}});
    let messages = video_messages(&path_str, "describe");
    let mut state = NativeVideoState::new();
    let out = attach_native_videos(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(!video_url_bytes(&out).is_empty());

    // 413 retires the sent clip: the retry sends frames.
    assert!(recover_video_refused(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        Some(413),
        "payload too large"
    ));
    assert!(!state.native_video_sent());
    let retried = attach_native_videos(
        &mut state,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(video_url_bytes(&retried).is_empty(), "{retried:?}");
    assert_eq!(retried, messages);

    // Re-attach once (frames alone don't set native_video_sent); force a fresh native send by
    // forgetting the clip via a second state sharing the config.
    let mut fresh = NativeVideoState::new();
    let out2 = attach_native_videos(
        &mut fresh,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(!video_url_bytes(&out2).is_empty());
    // 400 about media parts remembers the route refused raw video.
    assert!(recover_video_refused(
        &mut fresh,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        Some(400),
        "invalid value: 'video_url' in content part"
    ));
    assert!(fresh
        .refused_routes()
        .contains(&route_key("custom", "m1", "http://127.0.0.1:9/v1")));
    let refused = attach_native_videos(
        &mut fresh,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(video_url_bytes(&refused).is_empty());
    // Unrelated server errors are not treated as video refusals.
    let mut unrelated = NativeVideoState::new();
    let _ = attach_native_videos(
        &mut unrelated,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "chat_completions",
        Some(&cfg),
        "custom",
        &messages,
    );
    assert!(!recover_video_refused(
        &mut unrelated,
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        Some(500),
        "internal error"
    ));
    let _ = fs::remove_dir_all(path.parent().unwrap());
}
