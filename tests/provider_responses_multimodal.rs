//! Codex Responses multimodal encoding (L16-09): image/audio parts, explicit audio
//! degradation, assistant image replay placeholder, video reference forwarding and
//! fail-closed raw video.

use hermes_agent_rs::provider::openai_responses;
use hermes_agent_rs::provider::{ProviderContentPart, ProviderMessage};

fn encoded(messages: &[ProviderMessage]) -> serde_json::Value {
    openai_responses::encode_request("gpt-6.2-sol", messages, &[], None, false)
        .expect("encode responses request")
}

#[test]
fn user_parts_encode_images_valid_audio_audio_reference_and_files() {
    let message = ProviderMessage::user("look and listen").with_parts(vec![
        ProviderContentPart::ImageUrl {
            url: "https://example.invalid/cat.png".into(),
            detail: Some("high".into()),
        },
        ProviderContentPart::InputAudio {
            data: "UklGRg==".into(),
            format: Some("wav".into()),
        },
        ProviderContentPart::AudioFileId("file_audio_1".into()),
        ProviderContentPart::VideoReference {
            video_id: "vid_123".into(),
        },
    ]);
    let body = encoded(&[message]);
    let content = body["input"][0]["content"]
        .as_array()
        .expect("content parts");
    assert_eq!(
        content[0],
        serde_json::json!({"type": "input_text", "text": "look and listen"})
    );
    assert_eq!(
        content[1],
        serde_json::json!({
            "type": "input_image",
            "image_url": "https://example.invalid/cat.png",
            "detail": "high"
        })
    );
    assert_eq!(
        content[2],
        serde_json::json!({
            "type": "input_audio",
            "audio_url": "data:audio/wav;base64,UklGRg=="
        })
    );
    assert_eq!(
        content[3],
        serde_json::json!({"type": "input_audio", "file_id": "file_audio_1"})
    );
    assert_eq!(
        content[4],
        serde_json::json!({
            "type": "input_video_reference",
            "execution": "client",
            "video_id": "vid_123"
        })
    );
}

#[test]
fn invalid_or_non_user_audio_degrades_to_explicit_text() {
    let message = ProviderMessage::user("").with_parts(vec![
        ProviderContentPart::InputAudio {
            data: "not base64!".into(),
            format: Some("wav".into()),
        },
        ProviderContentPart::AudioUrl("https://example.invalid/clip.wav".into()),
        ProviderContentPart::InputAudio {
            data: "UklGRg==".into(),
            format: Some("flac".into()),
        },
    ]);
    let body = encoded(&[message]);
    let content = body["input"][0]["content"]
        .as_array()
        .expect("content parts");
    assert_eq!(content.len(), 3);
    for part in content {
        assert_eq!(part["type"], "input_text");
        let text = part["text"].as_str().expect("omission text");
        assert!(text.starts_with("[audio omitted: "), "{text}");
    }

    let assistant = ProviderMessage::assistant_tool_calls("", Vec::new()).with_parts(vec![
        ProviderContentPart::InputAudio {
            data: "UklGRg==".into(),
            format: Some("wav".into()),
        },
    ]);
    let body = encoded(&[assistant]);
    assert_eq!(
        body["input"][0]["content"][0],
        serde_json::json!({
            "type": "output_text",
            "text": "[audio omitted: only user messages can carry audio]"
        })
    );
}

#[test]
fn assistant_image_replay_becomes_placeholder_and_video_reference_is_user_only() {
    let assistant =
        ProviderMessage::assistant_tool_calls("seeing this", Vec::new()).with_parts(vec![
            ProviderContentPart::ImageUrl {
                url: "https://example.invalid/cat.png".into(),
                detail: None,
            },
            ProviderContentPart::VideoReference {
                video_id: "vid_ignored".into(),
            },
        ]);
    let body = encoded(&[assistant]);
    assert_eq!(
        body["input"][0]["content"],
        serde_json::json!([
            {"type": "output_text", "text": "seeing this"},
            {"type": "output_text", "text": "[Assistant image omitted during replay]"}
        ])
    );
}

#[test]
fn raw_video_fails_closed_for_user_and_tool_messages() {
    let user = ProviderMessage::user("watch").with_parts(vec![ProviderContentPart::Video {
        media_type: "video/mp4".into(),
    }]);
    let error = openai_responses::encode_request("gpt-6.2-sol", &[user], &[], None, false)
        .expect_err("raw video must fail closed");
    assert!(
        error.message.contains("does not support video/mp4 input"),
        "{}",
        error.message
    );

    let tool =
        ProviderMessage::tool("call_1", "fetch", "").with_parts(vec![ProviderContentPart::Video {
            media_type: "video".into(),
        }]);
    let error = openai_responses::encode_request("gpt-6.2-sol", &[tool], &[], None, false)
        .expect_err("raw video in tool output must fail closed");
    assert!(
        error.message.contains("does not support video input"),
        "{}",
        error.message
    );
}

#[test]
fn tool_output_parts_keep_supported_parts_and_drop_unrelated_video_reference() {
    let tool = ProviderMessage::tool("call_1", "fetch", "result text").with_parts(vec![
        ProviderContentPart::ImageUrl {
            url: "https://example.invalid/result.png".into(),
            detail: None,
        },
        ProviderContentPart::InputAudio {
            data: "UklGRg==".into(),
            format: Some("ogg".into()),
        },
        ProviderContentPart::VideoReference {
            video_id: "vid_tool".into(),
        },
    ]);
    let body = encoded(&[tool]);
    assert_eq!(
        body["input"][0]["output"],
        serde_json::json!([
            {"type": "input_text", "text": "result text"},
            {"type": "input_image", "image_url": "https://example.invalid/result.png"},
            {"type": "input_audio", "audio_url": "data:audio/ogg;base64,UklGRg=="}
        ])
    );
}
