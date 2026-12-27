//! v1.0.4 L16 port witnesses: media input, video_read, native manual compaction, and
//! outbound audio eviction. Public API only; no oracle code runs here.

use base64::Engine as _;
use hermes_agent_rs::audio_eviction::*;
use hermes_agent_rs::compress::*;
use hermes_agent_rs::media_input::*;
use hermes_agent_rs::video_read::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tmp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "hermes_agent_v104_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&p).unwrap();
    p
}

fn fixture() -> Option<PathBuf> {
    let p = PathBuf::from("/tmp/hermes_probe_test.mkv");
    let ok = p.is_file() && Command::new("ffmpeg").arg("-version").output().is_ok();
    ok.then_some(p)
}

fn audio_msg(parts: Vec<Value>) -> Value {
    json!({"role": "user", "content": parts})
}

#[test]
fn media_coercion_and_support_lookup() {
    assert_eq!(coerce_mode(Some(&json!(" Native "))), "native");
    assert_eq!(coerce_mode(Some(&json!("text"))), "text");
    assert_eq!(coerce_mode(Some(&json!("bogus"))), "auto");
    assert_eq!(coerce_mode(None), "auto");
    assert_eq!(coerce_capability_bool(Some(&json!(true))), Some(true));
    assert_eq!(coerce_capability_bool(Some(&json!("YES"))), Some(true));
    assert_eq!(coerce_capability_bool(Some(&json!(0))), Some(false));
    assert_eq!(coerce_capability_bool(Some(&json!("maybe"))), None);
    assert_eq!(coerce_capability_bool(None), None);
    assert_eq!(canonical_provider(" custom "), "custom");

    let cfg = json!({
        "model": {
            "provider": "custom",
            "default": "my-model",
            "supports_audio": true,
            "supports_vision": "yes",
            "supports_video": true
        }
    });
    assert_eq!(
        lookup_supports_audio("custom", "my-model", Some(&cfg), "custom"),
        Some(true)
    );
    assert_eq!(
        lookup_supports_vision("custom", "my-model", Some(&cfg), "custom"),
        Some(true)
    );
    // A route that is not the configured main model loses the capability overrides.
    assert_eq!(
        lookup_supports_audio("custom", "other-model", Some(&cfg), "custom"),
        None
    );
    let scoped = main_scoped_cfg(Some(&cfg), "custom", "other-model", "custom").unwrap();
    assert!(scoped["model"].get("supports_audio").is_none());
    assert!(scoped["model"].get("supports_vision").is_some());
    assert!(
        main_scoped_cfg(Some(&cfg), "custom", "my-model", "custom").unwrap()["model"]
            .get("supports_audio")
            .is_some()
    );

    let cfg2 = json!({"providers": {"custom": {"models": {"m2": {"supports_audio": "1"}}}}});
    assert_eq!(
        lookup_supports_audio("custom", "m2", Some(&cfg2), "custom"),
        Some(true)
    );

    // decide_media_input_mode
    let native_cfg = json!({"agent": {"audio_input_mode": "native", "video_input_mode": "native"}});
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "m",
            Some(&native_cfg),
            "custom",
            "codex_app_server"
        ),
        "text"
    );
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "m",
            Some(&native_cfg),
            "custom",
            "chat_completions"
        ),
        "native"
    );
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "m",
            Some(&native_cfg),
            "custom",
            "codex_responses"
        ),
        "native"
    );
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "m",
            Some(&native_cfg),
            "custom",
            "responses"
        ),
        "text"
    );
    let auto_cfg = json!({"agent": {"audio_input_mode": "auto"}});
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "unknown",
            Some(&auto_cfg),
            "custom",
            "chat_completions"
        ),
        "text"
    );
    let text_cfg = json!({"agent": {"audio_input_mode": "text", "video_input_mode": "text"}});
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "my-model",
            Some(&cfg),
            "custom",
            "chat_completions"
        ),
        "native"
    );
    assert_eq!(
        decide_media_input_mode(
            "audio",
            "custom",
            "m",
            Some(&text_cfg),
            "custom",
            "chat_completions"
        ),
        "text"
    );
    assert_eq!(
        decide_media_input_mode(
            "video",
            "custom",
            "my-model",
            Some(&cfg),
            "custom",
            "chat_completions"
        ),
        "native"
    );
    assert_eq!(
        decide_media_input_mode(
            "image",
            "custom",
            "m",
            Some(&native_cfg),
            "custom",
            "chat_completions"
        ),
        "text"
    );
}

#[test]
fn media_classification_hints_and_durations() {
    assert_eq!(
        split_media_paths(["a.txt", "b.wav", "c.mp4", "d.MP3"]),
        (
            vec!["a.txt".to_string()],
            vec!["b.wav".to_string(), "d.MP3".to_string()],
            vec!["c.mp4".to_string()]
        )
    );
    assert_eq!(fmt_duration(Some(3.14)), "3.1s");
    assert_eq!(fmt_duration(Some(125.0)), "2m05s");
    assert_eq!(fmt_duration(None), "length unknown");

    let group = json!({"type": "text", "text": "[Video frames from /tmp/v.mp4 | 4 frames; no audio track]"});
    assert_eq!(video_group_path(&group).as_deref(), Some("/tmp/v.mp4"));
    assert_eq!(
        video_group_path(&json!({"type": "text", "text": "plain"})),
        None
    );

    let msg = audio_msg(vec![
        json!({"type": "text", "text": "[Audio attached at: /tmp/a.mp3 | 8m00s]\n[Audio attached at: /tmp/b.ogg | 12.5s]"}),
        json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "mp3"}}),
        json!({"type": "input_audio", "input_audio": {"data": "Yg==", "format": "ogg"}}),
    ]);
    let msg_parts = sets(&msg);
    assert_eq!(
        audio_part_paths(msg_parts),
        vec![
            Some("/tmp/a.mp3".to_string()),
            Some("/tmp/b.ogg".to_string())
        ]
    );
    let seconds = audio_parts_seconds(msg_parts);
    assert_eq!(seconds.len(), 2);
    assert!(seconds[0].2 && (seconds[0].1 - 480.0).abs() < 1e-9);
    assert!(seconds[1].2 && (seconds[1].1 - 12.5).abs() < 1e-9);
    assert_eq!(
        audio_context_tokens(&msg),
        ((492.5_f64) as i64 as usize) * AUDIO_CONTEXT_TOKENS_PER_SECOND
    );

    let group_msg = json!({"role": "user", "content": [
        group,
        json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}}),
        json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}})
    ]});
    let gparts = sets(&group_msg);
    assert_eq!(
        audio_part_paths(gparts),
        vec![Some("/tmp/v.mp4".to_string())]
    );
}

fn sets(msg: &Value) -> &[Value] {
    msg["content"].as_array().unwrap()
}

#[test]
fn media_audio_parts_payload_and_digest() {
    assert_eq!(decoded_audio_bytes(1.0) as usize, 48_000);
    let part = audio_part(b"abc", "wav", Some(4.0)).unwrap();
    assert_eq!(part["type"], "input_audio");
    assert_eq!(part["input_audio"]["format"], "wav");
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"abc");
    assert_eq!(part["input_audio"]["data"], b64);
    assert_eq!(audio_payload(&part), (b64.clone(), "wav".to_string()));
    let digest = audio_payload_digest(&part);
    let expected = hex(&Sha256::digest(b64.as_bytes()));
    assert_eq!(digest, expected);
    assert_eq!(known_audio_part_seconds(&part), Some(4.0));
    assert!((audio_part_seconds_estimate(&part) - 4.0).abs() < 1e-9);
    assert_eq!(remember_duration(&part, Some(9.0)), ());
    assert_eq!(known_audio_part_seconds(&part), Some(9.0));
    assert!((audio_part_seconds_estimate(&part) - 9.0).abs() < 1e-9);
    assert_eq!(
        audio_payload(&json!({"type": "text", "text": "x"})),
        (String::new(), String::new())
    );
    assert_eq!(
        audio_payload_digest(&json!({"type": "text", "text": "x"})),
        ""
    );

    let file_id_part = json!({"type": "input_audio", "file_id": "f1"});
    let d = audio_payload_digest(&file_id_part);
    assert_eq!(d, hex(&Sha256::digest(b"f1")));

    // shortest valid-ish RIFF wav
    let dir = tmp_dir("wav");
    let wav = dir.join("tiny.wav");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&36u32.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&32000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&0u32.to_le_bytes());
    fs::write(&wav, &bytes).unwrap();
    assert_eq!(wav_seconds(&wav), Some(0.0));
    let _ = fs::remove_dir_all(&dir);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn media_native_turn_assembly_and_frame_sampling() {
    let dir = tmp_dir("assembly");
    let png = dir.join("pic.png");
    let png_bytes = [0x89u8, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 1, 2, 3];
    fs::write(&png, png_bytes).unwrap();
    let missing = dir.join("missing.png");

    let image_paths = vec![
        png.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
    ];
    let image_urls = vec!["https://example.com/x.png".to_string()];
    let (parts, skipped) = build_native_content_parts("look", &image_paths, Some(&image_urls));
    assert_eq!(skipped.len(), 1);
    assert_eq!(parts[0]["type"], "text");
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.starts_with("look"));
    assert!(text.contains("[Image attached at:"));
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[1]["type"], "image_url");
    assert!(parts[1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    assert_eq!(parts[2]["image_url"]["url"], "https://example.com/x.png");

    // build_native_media_parts skips unreadable audio/video
    let missing_audio = vec![dir.join("nope.wav").to_string_lossy().into_owned()];
    let (mparts, mskipped) =
        build_native_media_parts("media", &[], &missing_audio, &[], false, None);
    assert_eq!(mskipped.len(), 1);
    assert_eq!(mparts[0]["type"], "text");

    let out_dir = Path::new("/tmp/out");
    let (fps, runs) = frame_sampling_runs(
        "ffmpeg",
        Path::new("/tmp/src.mp4"),
        out_dir,
        Some(10.0),
        32,
        2.0,
        24,
    );
    assert!((fps - 2.0).abs() < 1e-9);
    assert_eq!(runs.len(), 2);
    let argv = runs[0].join(" ");
    assert!(argv.contains("-vf"));
    assert!(argv
        .contains("fps=2,scale='min(768,iw)':'min(768,ih)':force_original_aspect_ratio=decrease"));
    assert!(argv.contains("-q:v 4"));
    assert!(argv.contains("-frames:v 32"));
    assert!(argv.contains("frame_%04d.jpg"));
    let tail = runs[1].join(" ");
    assert!(tail.contains("scale='min(768,iw)':'min(768,ih)'"));
    assert!(tail.contains("-frames:v 24"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn media_probe_and_prepare_video_fixture() {
    let Some(src) = fixture() else {
        return;
    };
    let p = probe(&src);
    assert!(p.has_video && p.has_audio);
    let dur = p.duration.unwrap();
    assert!((dur - 1.0).abs() < 0.25, "duration {dur}");
    assert_eq!(media_kind(&src), Some("video"));

    let without = prepare_video(&src, false).unwrap();
    assert_eq!(without.kind, "video");
    assert!(without.hint.starts_with("[Video attached at: "));
    assert!(without.hint.contains("length") || without.hint.contains('s'));
    assert!(without.parts[0]["text"]
        .as_str()
        .unwrap()
        .starts_with("[Video frames from "));
    assert!(without.parts[1]["type"] == "image_url");
    assert!(without.parts.iter().all(|x| x["type"] != "input_audio"));

    let with = prepare_video(&src, true).unwrap();
    assert!(with.parts.iter().any(|x| x["type"] == "input_audio"));
    assert_eq!(with.parts[0]["type"], "text");
}

#[test]
fn video_model_video_id_and_frames_only_guard() {
    assert!(model_reads_video("gpt-6.3-astra"));
    assert!(model_reads_video("openai/gpt-6.3-astra-pro"));
    assert!(model_reads_video("gpt-6.3-astra-2026-01-01"));
    assert!(!model_reads_video("gpt-6.3-astrax"));
    assert!(!model_reads_video("gpt-5"));
    assert_eq!(video_id_for(""), "v-da39a3ee5e");
    assert_eq!(video_id_for("/tmp/x"), "v-e7ad2368a9");

    assert!(references_allowed());
    {
        let _guard = frames_only();
        assert!(!references_allowed());
        {
            let _inner = frames_only();
            assert!(!references_allowed());
        }
        assert!(!references_allowed());
    }
    assert!(references_allowed());
}

#[test]
fn video_group_replacement_and_call_items() {
    let Some(src) = fixture() else {
        return;
    };
    let src_str = src.to_string_lossy().to_string();
    let group = json!({"type": "text", "text": format!("[Video frames from {src_str} | 2 frames; no audio track]")});
    let image = json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}});
    let audio = json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}});
    let content = vec![
        group.clone(),
        image.clone(),
        audio.clone(),
        json!({"type": "text", "text": "hi"}),
    ];
    let (replaced, count) = replace_video_groups(&content);
    assert_eq!(count, 1);
    assert_eq!(replaced[0]["type"], "text");
    let text = replaced[0]["text"].as_str().unwrap();
    assert!(text.contains("[Video v-"));
    assert!(text.contains("read it with video_read]"));
    assert_eq!(replaced[1]["type"], "input_video_reference");
    assert_eq!(replaced[1]["execution"], "client");
    assert_eq!(replaced[1]["video_id"], video_id_for(&src_str));
    assert_eq!(replaced[2]["text"], "hi");

    // missing file leaves the group untouched
    let missing = vec![
        json!({"type": "text", "text": "[Video frames from /no/such/file.mp4 | 1 frame]"}),
        image.clone(),
    ];
    let (same, n) = replace_video_groups(&missing);
    assert_eq!(n, 0);
    assert_eq!(same.len(), 2);

    let msgs = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": content.clone()}),
        json!({"role": "assistant", "content": content.clone()}),
    ];
    let vids = conversation_videos(&msgs);
    assert_eq!(
        vids.get(&video_id_for(&src_str)).map(String::as_str),
        Some(src_str.as_str())
    );
    assert_eq!(vids.len(), 1);

    let args = json!({"type": "video_read_call", "video_id": "v-1", "start_seconds": 0});
    let (cid, serialized) = tool_call_from_item(
        &json!({"type": "video_read_call", "call_id": "c1", "video_id": "v-1"}),
    );
    assert_eq!(cid, "c1");
    assert!(!serialized.contains("c1"));
    let call = call_item(&args, "wire-7").unwrap();
    assert_eq!(call["call_id"], "wire-7");
    assert_eq!(call["execution"], "client");
    let call2 = call_item(&Value::String(args.to_string()), "wire-8").unwrap();
    assert_eq!(call2["call_id"], "wire-8");
    assert!(call_item(&json!({"type": "other"}), "id").is_none());
    assert!(call_item(&json!("not json"), "id").is_none());

    let meta_content = json!([{"type": "text", "text": "{\"duration_seconds\":1.0,\"width\":64,\"height\":48,\"source_fps\":25,\"has_audio\":true}"}]);
    let out = output_item("video_metadata_call", "wire-7", &meta_content);
    assert_eq!(out["type"], "video_metadata_call_output");
    assert_eq!(out["output"]["duration_seconds"], 1.0);
    assert_eq!(out["execution"], "client");

    let read_body =
        "video_read result {\"video_id\":\"v-1\",\"timestamps\":[0.5],\"audio_start\":0.0}";
    let read_content = json!([
        {"type": "text", "text": format!("[summary]\n{read_body}")},
        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}},
        {"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}}
    ]);
    let rout = output_item("video_read_call", "wire-9", &read_content);
    assert_eq!(rout["status"], "completed");
    assert_eq!(rout["output"]["frames"][0]["timestamp_seconds"], 0.5);
    assert_eq!(
        rout["output"]["frames"][0]["image_url"],
        "data:image/jpeg;base64,AA=="
    );
    assert_eq!(rout["output"]["audio"]["start_seconds"], 0.0);
    assert_eq!(
        rout["output"]["audio"]["audio_url"],
        "data:audio/wav;base64,YQ=="
    );

    let missing_out = output_item("video_read_call", "wire-10", &json!([]));
    assert!(missing_out["output"]
        .as_str()
        .unwrap()
        .contains("no longer available"));
}

#[test]
fn video_serve_and_responses_sampling() {
    assert_eq!(
        serve(
            &json!({"type": "video_metadata_call", "video_id": "nope"}),
            &[]
        ),
        json!("Unknown video_id.")
    );
    assert_eq!(
        serve(&json!({"type": "nope"}), &[]),
        json!("Unknown video_id.")
    );

    let Some(src) = fixture() else {
        return;
    };
    let src_str = src.to_string_lossy().to_string();
    let vid = video_id_for(&src_str);
    let group =
        json!({"type": "text", "text": format!("[Video frames from {src_str} | 2 frames]")});
    let msgs = vec![
        json!({"role": "user", "content": [group, {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}}]}),
    ];

    let meta = serve(
        &json!({"type": "video_metadata_call", "video_id": vid}),
        &msgs,
    );
    let meta_val: Value = serde_json::from_str(meta.as_str().unwrap()).unwrap();
    assert!((meta_val["duration_seconds"].as_f64().unwrap() - 1.0).abs() < 0.25);
    assert_eq!(meta_val["width"], 64);
    assert_eq!(meta_val["height"], 48);
    assert_eq!(meta_val["has_audio"], true);

    let (probe_dur, probe_audio) = probe_video(&src);
    assert!(probe_dur.unwrap() > 0.0);
    assert_eq!(probe_audio, Some(true));

    let read = serve(
        &json!({"type": "video_read_call", "video_id": vid, "start_seconds": 0, "end_seconds": 1}),
        &msgs,
    );
    assert_eq!(read["_multimodal"], true);
    let content = read["content"].as_array().unwrap();
    assert!(content.iter().any(|p| p["type"] == "image_url"));
    assert!(content.iter().any(|p| p["type"] == "input_audio"));
    assert!(read["text_summary"]
        .as_str()
        .unwrap()
        .starts_with("[video_read v-"));

    let prepared = prepare_video_for_responses_default(&src).unwrap();
    assert!(prepared.frame_count > 0);
    assert!(prepared.parts.iter().any(|p| p["type"] == "input_audio"));
    assert!(!prepared.format_note(None).is_empty());
    assert!(prepared
        .format_note(Some("omitted_by_model"))
        .contains("audio omitted (model does not support audio)"));

    let with_audio = build_sampled_video_messages("what happens?", &prepared.parts, "note", true);
    assert_eq!(with_audio.len(), 1);
    let wa = with_audio[0]["content"].as_array().unwrap();
    assert!(wa[0]["text"]
        .as_str()
        .unwrap()
        .starts_with("[note]\n\nwhat happens?"));
    assert!(wa.iter().any(|p| p["type"] == "input_audio"));
    let without_audio =
        build_sampled_video_messages("what happens?", &prepared.parts, "note", false);
    let woa = without_audio[0]["content"].as_array().unwrap();
    assert!(woa.iter().all(|p| p["type"] != "input_audio"));

    let mut calls = 0usize;
    let mut saw_audio_second = false;
    let result = analyze_video_via_sampled_media::<_, _, String>(
        &src,
        "what happens?",
        Some("gpt-5"),
        |kwargs, _reason| {
            calls += 1;
            if calls == 1 {
                assert!(kwargs.to_string().contains("input_audio"));
                Err("unsupported content type: input_audio".to_string())
            } else {
                saw_audio_second = !kwargs.to_string().contains("input_audio");
                Ok("analysis".to_string())
            }
        },
        |messages, model, _max_tokens, _temperature| json!({"messages": messages, "model": model}),
    )
    .unwrap();
    assert_eq!(calls, 2);
    assert!(saw_audio_second);
    assert_eq!(result.0, "analysis");
    assert!(result
        .1
        .contains("audio omitted (model does not support audio)"));

    // Non-audio error does not retry.
    let mut attempts = 0;
    let err = analyze_video_via_sampled_media::<_, _, String>(
        &src,
        "p",
        None,
        |_kw, _r| {
            attempts += 1;
            Err("boom".to_string())
        },
        |messages, model, _, _| json!({"messages": messages, "model": model}),
    )
    .unwrap_err();
    assert_eq!(err, "boom");
    assert_eq!(attempts, 1);
}

#[test]
fn video_error_predicates_and_note_statuses() {
    assert!(is_codex_video_unsupported_error(
        "Codex Responses does not support video"
    ));
    assert!(!is_codex_video_unsupported_error("other"));
    assert!(is_audio_unsupported_error("audio input is not supported"));
    assert!(is_audio_unsupported_error(
        "Unsupported content type: input_audio"
    ));
    assert!(is_audio_unsupported_error("Invalid value: 'input_audio'"));
    assert!(!is_audio_unsupported_error("audio too large"));

    let base = PreparedVideoMedia {
        parts: vec![],
        frame_count: 12,
        duration: Some(33.26),
        audio_status: "included".into(),
        max_audio_seconds: 24.0,
    };
    assert_eq!(
        base.format_note(None),
        "Video sampled for Responses API: 12 frames across 33.3s; audio included"
    );
    assert!(base
        .format_note(Some("truncated"))
        .contains("audio included (first 24s)"));
    assert!(base.format_note(Some("none")).contains("no audio track"));
    assert!(base
        .format_note(Some("oversized"))
        .contains("audio omitted (exceeded 10 MiB limit)"));
    assert!(base
        .format_note(Some("failed"))
        .contains("audio extraction failed"));
    assert!(base.format_note(Some("weird")).contains("weird"));
    let no_dur = PreparedVideoMedia {
        duration: None,
        audio_status: "none".into(),
        ..base.clone()
    };
    assert_eq!(
        no_dur.format_note(None),
        "Video sampled for Responses API: 12 frames (first 24s at 1 fps); no audio track"
    );
}

#[test]
fn audio_eviction_core_shapes_and_markers() {
    assert_eq!(
        audio_marker(RETIRED, Some("/tmp/a.wav")),
        json!({"type": "text", "text": "[audio omitted: an earlier clip was removed to stay under the request's audio limit; file at /tmp/a.wav]"})
    );
    assert_eq!(
        audio_marker(COMPACTED, None),
        json!({"type": "text", "text": "[audio omitted: removed at context compaction]"})
    );
    assert_eq!(
        video_marker("this model does not take video input", "/tmp/v.mp4"),
        json!({"type": "text", "text": "[video omitted: this model does not take video input; file at /tmp/v.mp4]"})
    );
    assert_eq!(decoded_audio_bytes(2.0) as usize, 96_000);
    assert_eq!(outbound_audio_budget_seconds(0.0), 1200.0);
    assert_eq!(outbound_audio_budget_seconds(-5.0), 1200.0);
    assert_eq!(outbound_audio_budget_seconds(300.0), 300.0);
    assert_eq!(outbound_audio_budget_seconds(9999.0), 9999.0);

    let mut state = AudioEvictionState::new(Some("s1".into()));
    assert_eq!(state.budget_seconds(), 1200.0);
    state.retired_keys().insert("k".into());
    assert!(state.retired_keys().contains("k"));
    state.session_id = Some("s2".into());
    assert!(!state.retired_keys().contains("k"));
    state.set_budget_seconds(0.0);
    assert_eq!(state.effective_budget_seconds(), 1200.0);
    state.set_budget_seconds(100.0);
    assert_eq!(state.budget_seconds(), 100.0);

    let msg = audio_msg(vec![
        json!({"type": "text", "text": "[Audio attached at: /tmp/a.wav | 10.0s]\n[Audio attached at: /tmp/b.wav | 10.0s]\n[Audio attached at: /tmp/c.wav | 10.0s]"}),
        json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}}),
        json!({"type": "input_audio", "input_audio": {"data": "Yg==", "format": "wav"}}),
        json!({"type": "input_audio", "input_audio": {"data": "Yw==", "format": "wav"}}),
    ]);
    let (under, n) = retire_outbound_audio(std::slice::from_ref(&msg), None, 100.0);
    assert_eq!(n, 0);
    assert_eq!(under, vec![msg.clone()]);

    let mut retired = HashSet::new();
    let (over, n) = retire_outbound_audio(std::slice::from_ref(&msg), Some(&mut retired), 15.0);
    assert!(n > 0);
    assert!(!retired.is_empty());
    let parts = over[0]["content"].as_array().unwrap();
    assert!(serde_json::to_string(&over)
        .unwrap()
        .contains("an earlier clip was removed"));
    assert!(parts
        .iter()
        .any(|p| p["type"] == "text" && p["text"].as_str().unwrap().contains("[audio omitted:")));
    // already-retired clips stay retired even if now under budget
    let (again, _) = retire_outbound_audio(&over, Some(&mut retired), 1000.0);
    assert!(serde_json::to_string(&again)
        .unwrap()
        .contains("[audio omitted:"));

    let (stripped, sn) = strip_audio_parts(std::slice::from_ref(&msg), UNSUPPORTED);
    assert_eq!(sn, 3);
    assert!(serde_json::to_string(&stripped)
        .unwrap()
        .contains("this model does not take audio input"));
    let (collapsed, cn) = collapse_video_groups(
        &[json!({"role": "user", "content": [
            {"type": "text", "text": "[Video frames from /tmp/v.mp4 | 2 frames]"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}},
            {"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}},
            {"type": "text", "text": "keep"}
        ]})],
        "no video",
        None,
    );
    assert_eq!(cn, 1);
    let cparts = collapsed[0]["content"].as_array().unwrap();
    assert_eq!(cparts.len(), 2);
    assert_eq!(
        cparts[0]["text"],
        "[video omitted: no video; file at /tmp/v.mp4]"
    );
    assert_eq!(cparts[1]["text"], "keep");

    // only restricts group indices
    let multi = vec![
        json!({"role": "user", "content": [
            {"type": "text", "text": "[Video frames from /tmp/a.mp4 | 1 frame]"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}}
        ]}),
        json!({"role": "user", "content": [
            {"type": "text", "text": "[Video frames from /tmp/b.mp4 | 1 frame]"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}}
        ]}),
    ];
    let (only_one, count) = collapse_video_groups(&multi, "r", Some(&[0]));
    assert_eq!(count, 1);
    let oparts = only_one[0]["content"].as_array().unwrap();
    assert!(oparts[0]["text"]
        .as_str()
        .unwrap()
        .contains("file at /tmp/a.mp4"));
    assert!(serde_json::to_string(&only_one[1])
        .unwrap()
        .contains("/tmp/b.mp4"));

    assert!(has_audio_or_video(std::slice::from_ref(&msg)));
    assert!(!has_audio_or_video(&[
        json!({"role": "user", "content": "hi"})
    ]));
}

#[test]
fn audio_route_prepare_recovery_and_stale_strip() {
    let msg = audio_msg(vec![
        json!({"type": "text", "text": "[Audio attached at: /tmp/a.wav | 10.0s]"}),
        json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}}),
    ]);

    // route does not support audio -> stripped
    let mut st = AudioEvictionState::new(Some("s".into()));
    st.api_mode = "chat_completions".into();
    st.provider = "custom".into();
    st.model = "m".into();
    let out = prepare_audio_for_route(&mut st, None, vec![msg.clone()]);
    assert!(serde_json::to_string(&out)
        .unwrap()
        .contains("this model does not take audio input"));

    // route override supports audio -> preserved
    let cfg = json!({"model": {"provider": "custom", "default": "m", "supports_audio": true}});
    let mut st2 = AudioEvictionState::new(Some("s".into()));
    st2.api_mode = "chat_completions".into();
    st2.provider = "custom".into();
    st2.model = "m".into();
    st2.requested_provider = "custom".into();
    let out2 = prepare_audio_for_route(&mut st2, Some(&cfg), vec![msg.clone()]);
    assert!(serde_json::to_string(&out2)
        .unwrap()
        .contains("\"type\":\"input_audio\""));

    // video group collapsed when vision unsupported
    let vmsg = json!({"role": "user", "content": [
        {"type": "text", "text": "[Video frames from /tmp/v.mp4 | 2 frames]"},
        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA=="}}
    ]});
    let mut st3 = AudioEvictionState::new(None);
    st3.api_mode = "chat_completions".into();
    let out3 = prepare_audio_for_route(&mut st3, None, vec![vmsg]);
    assert!(serde_json::to_string(&out3)
        .unwrap()
        .contains("this model does not take video input"));

    assert!(is_audio_too_large_error_text("AUDIO_TOO_LARGE"));
    assert!(is_audio_too_large_error_text("audio input is too large"));
    assert!(is_audio_too_large_error(&json!("audio_too_large")));
    assert!(is_audio_too_large_error(
        &json!({"error": {"code": "audio_too_large"}})
    ));
    assert!(is_audio_too_large_error(
        &json!({"error": {"message": "audio input is too large"}})
    ));
    assert!(!is_audio_too_large_error(&json!({"error": "rate limit"})));

    let mut state = AudioEvictionState::new(Some("s".into()));
    let mut api = vec![msg.clone()];
    let retry = RetryState::default();
    let mut mock = retry.clone();
    assert!(!recover_audio_too_large(
        &mut state,
        &json!("other"),
        &mut api,
        Some(&mut mock)
    ));
    assert!(!mock.audio_too_large_retry_attempted);
    assert!(recover_audio_too_large(
        &mut state,
        &json!("audio_too_large"),
        &mut api,
        Some(&mut mock)
    ));
    assert!(mock.audio_too_large_retry_attempted);
    assert_eq!(state.budget_seconds(), 5.0);
    assert!(serde_json::to_string(&api)
        .unwrap()
        .contains("[audio omitted:"));
    // second recovery attempt latches false
    assert!(!recover_audio_too_large(
        &mut state,
        &json!("audio_too_large"),
        &mut api,
        Some(&mut mock)
    ));
    // no clips => false
    let mut state2 = AudioEvictionState::default();
    let mut no_clips = vec![json!({"role": "user", "content": "hello"})];
    assert!(!recover_audio_too_large(
        &mut state2,
        &json!("audio_too_large"),
        &mut no_clips,
        None
    ));
    assert!(!retry.audio_too_large_retry_attempted);

    let older = audio_msg(vec![
        json!({"type": "text", "text": "[Audio attached at: /tmp/old.wav | 5.0s]"}),
        json!({"type": "input_audio", "input_audio": {"data": "YQ==", "format": "wav"}}),
    ]);
    let anchor = audio_msg(vec![
        json!({"type": "text", "text": "[Audio attached at: /tmp/new.wav | 5.0s]"}),
        json!({"type": "input_audio", "input_audio": {"data": "Yg==", "format": "wav"}}),
    ]);
    let stale = vec![
        older.clone(),
        json!({"role": "assistant", "content": "ok"}),
        anchor.clone(),
    ];
    let kept = strip_stale_audio_and_video(&stale, 0..0);
    assert!(kept[0]
        .to_string()
        .contains("removed at context compaction"));
    assert!(kept[2].to_string().contains("\"type\":\"input_audio\""));
    let spared = strip_stale_audio_and_video(&stale, 0..1);
    assert!(spared[0].to_string().contains("\"type\":\"input_audio\""));
}

#[test]
fn compress_thresholds_and_routes() {
    assert_eq!(resolve_compact_threshold(None, None), 200_000);
    assert_eq!(
        resolve_compact_threshold(None, Some(&json!(300_000))),
        291_808
    );
    assert_eq!(resolve_compact_threshold(None, Some(&json!(10_000))), 1_808);
    assert_eq!(resolve_compact_threshold(None, Some(&json!(1_000))), 1_024);
    assert_eq!(
        resolve_compact_threshold(Some(&json!(5_000)), Some(&json!(300_000))),
        5_000
    );
    assert_eq!(
        resolve_compact_threshold(Some(&json!(500_000)), Some(&json!(300_000))),
        291_808
    );
    assert_eq!(
        resolve_compact_threshold(Some(&json!(50_000)), None),
        50_000
    );
    assert_eq!(resolve_compact_threshold(Some(&json!(true)), None), 200_000);
    assert_eq!(resolve_compact_threshold(Some(&json!(12.5)), None), 200_000);
    assert_eq!(resolve_compact_threshold(Some(&json!(0)), None), 200_000);
    assert_eq!(resolve_compact_threshold(Some(&json!(-3)), None), 200_000);

    assert!(is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex"
    ));
    assert!(is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex/"
    ));
    assert!(is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codex/v1"
    ));
    assert!(!is_official_codex_base_url(
        "https://chatgpt.com/backend-api/codexevil"
    ));
    assert!(!is_official_codex_base_url(
        "http://chatgpt.com/backend-api/codex"
    ));
    assert!(!is_official_codex_base_url(
        "https://chatgpt.com:8443/backend-api/codex"
    ));
    assert!(!is_official_codex_base_url(
        "https://proxy.example/backend-api/codex"
    ));

    assert_eq!(
        normalize_route_base_url("HTTPS://API.OpenAI.COM:443/v1/?a=1"),
        "https://api.openai.com/v1/?a=1"
    );
    assert_eq!(
        normalize_route_base_url("https://Example.COM:443/Responses/"),
        "https://example.com/Responses"
    );
    assert_eq!(
        normalize_route_base_url("https://x.test/p?"),
        "https://x.test/p?"
    );
    assert_eq!(
        wire_model_identity(Some("gpt-6.3-astra-900k")).as_deref(),
        Some("gpt-6.3-astra")
    );
    assert_eq!(
        strip_codex_context_variant_suffix(Some("gpt-6.3-astra-900k")),
        "gpt-6.3-astra"
    );
    assert_eq!(strip_codex_context_variant_suffix(None), "");
    assert_eq!(wire_model_identity(Some("   ")), None);
    assert_is_truthy();

    let f = classify_responses_route(
        Some("openai-codex"),
        Some("https://chatgpt.com/backend-api/codex"),
        None,
        None,
    );
    assert!(f.is_codex_backend && !f.is_xai_responses);
    let f2 = classify_responses_route(
        Some("custom"),
        Some("https://chatgpt.com/backend-api/codex/x"),
        None,
        None,
    );
    assert!(f2.is_codex_backend);
    let f3 = classify_responses_route(
        Some("custom"),
        Some("https://chatgpt.com/backend-api/other"),
        None,
        None,
    );
    assert!(!f3.is_codex_backend);
    let f4 = classify_responses_route(Some("xai"), Some("https://api.x.ai/v1"), None, None);
    assert!(f4.is_xai_responses);

    assert_eq!(
        classify_responses_issuer(true, false, Some("https://api.x.ai/v1"), None),
        "xai_responses"
    );
    let mut ep = EndpointQuirks::default();
    ep.issuer_kind = "endpoint-x".into();
    assert_eq!(
        classify_responses_issuer(false, true, None, Some(&ep)),
        "endpoint-x"
    );
    assert_eq!(
        classify_responses_issuer(false, true, None, None),
        "codex_backend"
    );
    assert_eq!(
        classify_responses_issuer(false, false, Some("https://API.OpenAI.COM/v1/"), None),
        "other:https://api.openai.com/v1"
    );
}

fn assert_is_truthy() {
    assert!(is_truthy_value(Some(&json!("ON"))));
    assert!(is_truthy_value(Some(&json!("yes"))));
    assert!(is_truthy_value(Some(&json!(true))));
    assert!(is_truthy_value(Some(&json!(1))));
    assert!(!is_truthy_value(Some(&json!("false"))));
    assert!(!is_truthy_value(Some(&json!(0))));
    assert!(!is_truthy_value(None));
}

fn agent() -> NativeCompactionAgent {
    NativeCompactionAgent {
        api_mode: Some("codex_responses".into()),
        provider: Some("openai-codex".into()),
        model: Some("gpt-6.3-astra".into()),
        base_url: Some("https://chatgpt.com/backend-api/codex".into()),
        codex_responses_native_compaction: NativeCompactionMode::Enabled,
        context_compressor: Some(CompressorState::default()),
        client_responses_create: true,
        ..Default::default()
    }
}

#[test]
fn compress_settings_capabilities_and_context_management() {
    let (mode, th) = native_compaction_settings(&json!({}));
    assert_eq!(mode, NativeCompactionMode::Auto);
    assert_eq!(th, None);
    let (mode, th) = native_compaction_settings(&json!({"codex_responses_native": "AUTO"}));
    assert_eq!(mode, NativeCompactionMode::Auto);
    assert_eq!(th, None);
    let (mode, th) = native_compaction_settings(&json!({
        "codex_responses_native": "true",
        "codex_responses_compact_threshold": 12345
    }));
    assert_eq!(mode, NativeCompactionMode::Enabled);
    assert_eq!(th, Some(12_345));
    let (mode, th) = native_compaction_settings(&json!({
        "codex_responses_native": 0,
        "codex_responses_compact_threshold": true
    }));
    assert_eq!(mode, NativeCompactionMode::Disabled);
    assert_eq!(th, None);
    let (mode, _) = native_compaction_settings(&json!({"codex_responses_native": 2}));
    assert_eq!(mode, NativeCompactionMode::Enabled);

    let mut a = agent();
    assert!(is_codex_compaction_route(&a));
    assert!(native_compaction_enabled(&a));
    a.codex_responses_native_compaction = NativeCompactionMode::Auto;
    assert!(native_compaction_enabled(&a));
    a.provider = Some("custom".into());
    assert!(!native_compaction_enabled(&a));
    a.codex_responses_native_compaction = NativeCompactionMode::Enabled;
    assert!(native_compaction_enabled(&a));
    a.native_compaction_rejected = true;
    assert!(!native_compaction_enabled(&a));

    assert!(is_native_compaction_model(
        Some("gpt-6.3-astra"),
        Some("openai-codex"),
        Some("https://chatgpt.com/backend-api/codex")
    ));
    assert!(is_native_compaction_model(
        Some("gpt-5.6-sol"),
        Some("custom"),
        None
    ));
    assert!(!is_native_compaction_model(
        Some("gpt-5"),
        Some("custom"),
        None
    ));
    assert!(is_direct_openai_route("", true));
    assert!(is_direct_openai_route("https://api.openai.com/v1", false));
    assert!(!is_direct_openai_route("https://proxy.example/v1", false));

    let mut a = agent();
    a.context_compressor.as_mut().unwrap().threshold_tokens = Some(100_000);
    let cm = native_compaction_context_management(&a, true, false, None).unwrap();
    assert_eq!(
        cm,
        vec![json!({"type": "compaction", "compact_threshold": 91_808})]
    );

    // runtime capability gates
    let mut caps = HashMap::new();
    caps.insert("native_compaction".to_string(), false);
    let mut blocked = a.clone();
    blocked.runtime_capabilities = Some(caps);
    assert!(native_compaction_context_management(&blocked, true, false, None).is_none());
    let mut caps2 = HashMap::new();
    caps2.insert("native_compaction".to_string(), true);
    let mut allowed = a.clone();
    allowed.runtime_capabilities = Some(caps2);
    assert!(native_compaction_context_management(&allowed, true, false, None).is_some());

    let mut b = a.clone();
    b.compression_enabled = false;
    assert!(native_compaction_context_management(&b, true, false, None).is_none());
    let mut b = a.clone();
    b.compression_checkpoint_required = true;
    assert!(native_compaction_context_management(&b, true, false, None).is_none());
    assert!(native_compaction_context_management(&a, false, true, None).is_none());
    let mut q = EndpointQuirks::default();
    q.native_compaction = false;
    assert!(native_compaction_context_management(&a, true, false, Some(&q)).is_none());
    let mut ineligible = a.clone();
    ineligible.model = Some("gpt-5".into());
    ineligible.provider = Some("custom".into());
    assert!(native_compaction_context_management(&ineligible, false, false, None).is_none());

    // untrusted proxy requires capabilities trust or direct route
    let mut proxy = agent();
    proxy.base_url = Some("https://proxy.example/v1".into());
    proxy.provider = Some("custom".into());
    proxy.model = Some("gpt-5.6-sol".into());
    assert!(native_compaction_context_management(&proxy, false, false, None).is_none());
    proxy
        .capabilities
        .insert("openai_native_compaction".to_string(), true);
    assert!(native_compaction_context_management(&proxy, false, false, None).is_some());

    assert_eq!(
        resolve_native_compaction_capabilities(
            Some("gpt-6.3-astra"),
            Some("https://chatgpt.com/backend-api/codex"),
            Some("openai-codex"),
            true
        )
        .get("native_compaction"),
        Some(&true)
    );
    assert_eq!(
        resolve_native_compaction_capabilities(
            Some("gpt-5"),
            Some("https://proxy/v1"),
            Some("custom"),
            false
        )
        .get("native_compaction"),
        Some(&false)
    );

    assert!(is_native_compaction_rejection(
        "Unknown field: context_management",
        Some(400)
    ));
    assert!(!is_native_compaction_rejection(
        "Unknown field: context_management",
        Some(500)
    ));
    assert!(!is_native_compaction_rejection(
        "invalid context_management value",
        Some(422)
    ));
    assert!(!is_native_compaction_rejection("rate limited", Some(400)));
}

#[test]
fn compress_checkpoints_and_compacted_messages() {
    let item = json!({"type": "reasoning", "encrypted_content": "e1"});
    assert!(!has_compaction_checkpoint(std::slice::from_ref(&item)));
    let cp = json!({"type": "compaction", "encrypted_content": "c1"});
    assert!(has_compaction_checkpoint(&[item.clone(), cp.clone()]));
    assert!(!has_compaction_checkpoint(&[
        json!({"type": "compaction", "encrypted_content": "  "})
    ]));

    let prior = vec![
        json!({"type": "compaction", "encrypted_content": "old"}),
        item.clone(),
    ];
    let new = vec![item.clone()];
    let merged = merge_interim_reasoning_items(&prior, &new);
    assert!(merged
        .iter()
        .any(|v| v.get("encrypted_content") == Some(&json!("old"))));
    assert!(merged.iter().any(|v| v["encrypted_content"] == "e1"));
    let new_cp = vec![cp.clone()];
    let merged2 = merge_interim_reasoning_items(&prior, &new_cp);
    assert_eq!(merged2, vec![cp.clone()]);

    let messages = vec![
        json!({"role": "user", "content": "u1", "_db_persisted": true}),
        json!({"role": "assistant", "content": "a1", "codex_reasoning_items": [
            {"type": "compaction", "encrypted_content": "older"},
            {"type": "reasoning", "encrypted_content": "r1"}
        ]}),
        json!({"role": "assistant", "content": "a2", "codex_reasoning_items": [
            {"type": "reasoning", "encrypted_content": "r2"}
        ]}),
    ];
    assert_eq!(
        newest_checkpoint_carrier(&messages, "codex_reasoning_items"),
        Some(1)
    );
    let payloads = checkpoint_payloads(&messages);
    assert!(payloads.contains("older"));
    assert!(!payloads.contains("r1"));

    let incoming = vec![json!({
        "type": "compaction", "encrypted_content": "newcp",
        "_issuer_kind": "codex_backend", "_issuer_model": "gpt-6.3-astra", "_codex_output_index": 0
    })];
    let built = build_compacted_messages(&messages, &incoming);
    assert!(built[0].get("_db_persisted").is_none());
    let last = built
        .iter()
        .rposition(|m| m["role"] == "assistant")
        .unwrap();
    let items = built[last]["codex_reasoning_items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["encrypted_content"] == "newcp"));
    // older shadowed checkpoint was dropped before the newest carrier
    let all_items: Vec<&Value> = built
        .iter()
        .filter_map(|m| m.get("codex_reasoning_items").and_then(Value::as_array))
        .flat_map(|a| a.iter())
        .collect();
    assert!(all_items.iter().all(|i| i["encrypted_content"] != "older"));
    assert!(all_items.iter().any(|i| i["encrypted_content"] == "r2"));
    assert!(has_new_native_compaction_checkpoint(&messages, &built));
    assert!(!has_new_native_compaction_checkpoint(&messages, &messages));

    let no_assistant = vec![json!({"role": "user", "content": "u"})];
    let built2 = build_compacted_messages(&no_assistant, &incoming);
    assert_eq!(built2.len(), 2);
    assert_eq!(built2[1]["role"], "assistant");
    assert_eq!(built2[1]["content"], NATIVE_COMPACTION_CHECKPOINT_NOTICE);
    assert_eq!(built2[1]["codex_reasoning_items"], json!(incoming));

    let mut shadow = messages.clone();
    shadow[2]["codex_reasoning_items"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "compaction", "encrypted_content": "latest"}));
    let removed = drop_shadowed_checkpoints(&mut shadow, "codex_reasoning_items", Some(2));
    assert_eq!(removed, vec![1usize]);
    assert!(shadow[1].get("codex_reasoning_items").is_some());
    let kept_items = shadow[1]["codex_reasoning_items"].as_array().unwrap();
    assert!(kept_items.iter().all(|i| i["encrypted_content"] != "older"));
    assert!(kept_items.iter().any(|i| i["encrypted_content"] == "r1"));
}

#[test]
fn compress_extract_route_and_manual_flow() {
    let resp = json!({
        "status": "completed",
        "output": [
            {"type": "reasoning", "encrypted_content": "r1"},
            {"type": "compaction", "encrypted_content": "cp1"},
            {"type": "compaction", "encrypted_content": "   "}
        ]
    });
    let extracted = extract_compaction_items(&resp, "codex_backend", Some("gpt-6.3-astra"));
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted[0]["type"], "compaction");
    assert_eq!(extracted[0]["encrypted_content"], "cp1");
    assert_eq!(extracted[0]["_issuer_kind"], "codex_backend");
    assert_eq!(extracted[0]["_issuer_model"], "gpt-6.3-astra");
    assert_eq!(extracted[0]["_codex_output_index"], 1);
    let incomplete = json!({"status": "incomplete", "output": [{"type": "compaction", "encrypted_content": "cp"}]});
    assert!(extract_compaction_items(&incomplete, "codex_backend", None).is_empty());
    let none = json!({"status": "completed", "output": [{"type": "message"}]});
    assert!(extract_compaction_items(&none, "codex_backend", None).is_empty());

    let mut a = agent();
    assert!(resolve_native_manual_route(&a, true, None).is_some());
    assert!(resolve_native_manual_route(&a, true, Some("   ")).is_some());
    assert!(resolve_native_manual_route(&a, true, Some("topic")).is_none());
    assert!(resolve_native_manual_route(&a, false, None).is_none());
    let mut bad = a.clone();
    bad.api_mode = Some("responses".into());
    assert!(resolve_native_manual_route(&bad, true, None).is_none());
    let mut bad = a.clone();
    bad.context_compressor = None;
    assert!(resolve_native_manual_route(&bad, true, None).is_none());
    let mut bad = a.clone();
    bad.client_responses_create = false;
    assert!(resolve_native_manual_route(&bad, true, None).is_none());
    let mut bad = a.clone();
    bad.codex_reasoning_replay_enabled = false;
    assert!(resolve_native_manual_route(&bad, true, None).is_none());

    let messages = vec![
        json!({"role": "user", "content": "older"}),
        json!({"role": "assistant", "content": "reply"}),
    ];
    let mut sent: Option<Value> = None;
    let mut stale_checked = false;
    let mut check_stale = |state: &CompressorState| {
        stale_checked = true;
        assert!(!state.awaiting_real_usage_after_compression);
    };
    let out = try_native_manual_compaction(
        &mut a,
        &messages,
        Some("system prompt"),
        true,
        None,
        Some(&mut check_stale),
        |req| {
            sent = Some(req.clone());
            Ok(json!({
                "status": "completed",
                "output": [
                    {"type": "compaction", "encrypted_content": "cp-new"},
                    {"type": "reasoning", "encrypted_content": "r-new"}
                ]
            }))
        },
    )
    .unwrap();
    assert!(stale_checked);
    let req = sent.unwrap();
    assert_eq!(req["stream"], true);
    assert!(req.get("context_management").is_none());
    assert_eq!(
        req["input"].as_array().unwrap().last().unwrap(),
        &json!({"type": "compaction_trigger"})
    );
    assert_eq!(req["input"][0]["role"], "system");
    assert_eq!(req["input"][0]["content"], "system prompt");
    assert_eq!(
        req["reasoning_config"],
        json!({"enabled": true, "effort": "low"})
    );
    let st = a.context_compressor.as_ref().unwrap();
    assert!(st.awaiting_real_usage_after_compression);
    assert_eq!(st.last_compression_rough_tokens, 0);
    assert!(st.last_compression_made_progress);
    assert!(st.last_summary_error.is_none());
    assert!(!st.last_compress_aborted);
    assert!(!st.last_compress_refused_would_grow);
    assert!(!st.last_summary_fallback_used);
    assert!(!st.last_feasibility_skip);
    let last = out.iter().rposition(|m| m["role"] == "assistant").unwrap();
    let items = out[last]["codex_reasoning_items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["encrypted_content"] == "cp-new"));
    // Only the compaction checkpoint rides codex_reasoning_items; plaintext reasoning is not persisted.
    assert!(items.iter().all(|i| i["encrypted_content"] != "r-new"));

    // failure outcomes return None and leave flags untouched
    let mut fail_agent = agent();
    let fail =
        try_native_manual_compaction(&mut fail_agent, &messages, None, true, None, None, |_| {
            Err("network".into())
        });
    assert!(fail.is_none());
    let st = fail_agent.context_compressor.as_ref().unwrap();
    assert!(!st.awaiting_real_usage_after_compression);
    assert!(!st.last_compression_made_progress);

    let mut incomplete_agent = agent();
    let fail2 = try_native_manual_compaction(
        &mut incomplete_agent,
        &messages,
        None,
        true,
        None,
        None,
        |_| {
            Ok(
                json!({"status": "incomplete", "output": [{"type": "compaction", "encrypted_content": "x"}]}),
            )
        },
    );
    assert!(fail2.is_none());
    let empty_agent = agent();
    let mut empty_a = empty_agent;
    assert!(
        try_native_manual_compaction(&mut empty_a, &[], None, true, None, None, |_| Ok(
            json!({"status": "completed", "output": []})
        ))
        .is_none()
    );

    // wrapper: native only for force with empty focus; falls back on native None
    let wrapper_agent = agent();
    let mut w = wrap_compress_with_native_manual(
        true,
        Some("topic"),
        None,
        |_msgs| Some(vec![json!({"fallback": true})]),
        |_req| Ok(json!({"status": "completed", "output": []})),
    );
    let mut wa = wrapper_agent.clone();
    assert_eq!(w(&mut wa, &messages), Some(vec![json!({"fallback": true})]));

    let mut native_called = 0usize;
    {
        let mut w2 = wrap_compress_with_native_manual(
            true,
            None,
            None,
            |_msgs| Some(vec![]),
            |_req| {
                native_called += 1;
                Ok(
                    json!({"status": "completed", "output": [{"type": "compaction", "encrypted_content": "c"}]}),
                )
            },
        );
        let mut wa2 = wrapper_agent.clone();
        assert!(w2(&mut wa2, &messages).is_some());
        assert!(w2(&mut wa2, &messages).is_some());
    }
    assert_eq!(native_called, 2);
}
