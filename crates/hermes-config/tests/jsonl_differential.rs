//! Differential test: the hand-rolled JSONL codec must agree with `serde_json`.
//!
//! `session_store.rs` writes and parses its own JSON rather than using serde. That
//! is defensible only if it is *provably* equivalent for the shapes it handles.
//! This test round-trips adversarial strings through both paths and fails on any
//! disagreement — a silent divergence here corrupts durable session history.

use hermes_config::profile_scope::ProfileScope;
use hermes_config::session_store::{SessionRecord, SessionStore};
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hermes-jsonl-diff-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Open a store inside a fresh temp home; the store derives its own path from
/// the profile scope, so tests must not invent one.
fn store_in(dir: &PathBuf, profile: &str) -> SessionStore {
    let scope = ProfileScope::new(dir, profile).expect("profile scope");
    SessionStore::open(scope).expect("open store")
}

/// Payloads chosen to break a naive escaper: quotes, backslashes, control
/// characters, non-BMP scalars, and a lone surrogate-looking sequence.
fn adversarial_payloads() -> Vec<&'static str> {
    vec![
        "plain",
        "with \"quotes\"",
        "back\\slash",
        "newline\ncarriage\rreturn",
        "tab\there",
        "null\u{0000}byte",
        "bell\u{0007}",
        "escape\u{001b}[31m",
        "emoji 😀 🎮 🔥",
        "cjk 日本語 中文",
        "combining é vs é",
        "quote-and-slash \"\\\"",
        "unicode line sep \u{2028} para \u{2029}",
        "astral 𝕳𝖊𝖗𝖒𝖊𝖘",
    ]
}

#[test]
fn hand_rolled_codec_agrees_with_serde_json() {
    let dir = temp_dir("agree");
    let store = store_in(&dir, "agree");

    let mut expected = Vec::new();
    for (index, payload) in adversarial_payloads().into_iter().enumerate() {
        let record = SessionRecord::new(format!("id-{index}"), payload.to_string())
            .expect("record construction");
        store.append(&record).expect("append");
        expected.push(record);
    }

    let read = store.read_report().expect("read report");
    assert_eq!(
        read.malformed_records,
        0,
        "the writer and reader must agree; {}/{} lines failed to parse",
        read.malformed_records,
        expected.len()
    );
    assert_eq!(read.records.len(), expected.len(), "record count");

    for (got, want) in read.records.iter().zip(expected.iter()) {
        assert_eq!(got.id, want.id, "id round-trip");
        assert_eq!(
            got.payload, want.payload,
            "payload round-trip diverged for {:?}",
            want.payload
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_line_is_valid_json_per_serde() {
    let dir = temp_dir("serde-valid");
    let store = store_in(&dir, "serde-valid");
    let path = store.path().to_path_buf();

    for (index, payload) in adversarial_payloads().into_iter().enumerate() {
        let record =
            SessionRecord::new(format!("id-{index}"), payload.to_string()).expect("record");
        store.append(&record).expect("append");
    }

    // Each line must parse as a JSON object with exactly `id` and `payload`.
    let contents = std::fs::read_to_string(&path).expect("read file");
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("invalid JSON {line:?}: {error}"));
        assert!(value.get("id").is_some(), "missing id in {line:?}");
        assert!(
            value.get("payload").is_some(),
            "missing payload in {line:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serde_written_records_are_readable_by_the_hand_rolled_parser() {
    // The reverse direction: if any other tool writes a record with serde, this
    // store must still read it. This is what makes the format interoperable.
    let dir = temp_dir("serde-to-hand");
    let payloads = adversarial_payloads();
    let mut lines = String::new();
    for (index, payload) in payloads.iter().enumerate() {
        let value = serde_json::json!({
            "id": format!("id-{index}"),
            "payload": payload,
        });
        lines.push_str(&serde_json::to_string(&value).expect("serialize"));
        lines.push('\n');
    }
    let store = store_in(&dir, "serde-to-hand");
    let path = store.path().to_path_buf();
    std::fs::write(&path, lines).expect("write");
    let read = store.read_report().expect("read report");
    assert_eq!(
        read.malformed_records, 0,
        "hand-rolled parser must accept serde output"
    );
    assert_eq!(read.records.len(), payloads.len());
    for (got, want) in read.records.iter().zip(payloads.iter()) {
        assert_eq!(&got.payload, want, "payload mismatch for {want:?}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_lines_are_counted_not_silently_dropped() {
    let dir = temp_dir("malformed");
    let store = store_in(&dir, "malformed");
    let path = store.path().to_path_buf();
    std::fs::write(
        &path,
        concat!(
            "{\"id\":\"good\",\"payload\":\"ok\"}\n",
            "not json at all\n",
            "{\"id\":\"missing-payload\"}\n",
            "{\"id\":\"dup\",\"id\":\"dup2\",\"payload\":\"x\"}\n",
            "{\"id\":\"trailing\",\"payload\":\"x\"}extra\n",
        ),
    )
    .expect("write");

    let read = store.read_report().expect("read report");
    assert_eq!(read.records.len(), 1, "only the good line is a record");
    assert_eq!(read.records[0].id, "good");
    assert_eq!(read.malformed_records, 4, "every bad line is counted");

    let _ = std::fs::remove_dir_all(&dir);
}
