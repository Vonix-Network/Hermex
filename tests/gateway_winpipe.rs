//! Cross-platform checks for the Windows named-pipe control endpoint naming helper.
//!
//! The wire transport itself is compiled only on Windows; the deterministic name derivation is
//! pure string logic so it is verified on Linux as well.

use hermes_agent_rs::gateway::windows_control_pipe_name;
use std::path::Path;

#[test]
fn pipe_name_is_deterministic_and_properly_prefixed() {
    let path = Path::new(r"C:\Users\alice\.hermes\profiles\default\gateway.sock");
    let first = windows_control_pipe_name(path);
    let second = windows_control_pipe_name(path);
    assert_eq!(first, second);
    assert!(
        first.starts_with(r"\\.\pipe\hermes-"),
        "unexpected pipe name prefix: {first}"
    );
    let suffix = first.trim_start_matches(r"\\.\pipe\hermes-");
    assert!(!suffix.is_empty());
    assert!(suffix.len() <= 32);
    assert!(suffix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
    assert!(first.len() < 256);
}

#[test]
fn pipe_name_is_scoped_by_control_path_not_file_name() {
    let profile_a = Path::new(r"C:\Users\alice\.hermes\profiles\default\gateway.sock");
    let profile_b = Path::new(r"C:\Users\alice\.hermes\profiles\work\gateway.sock");
    let same_name_other_home = Path::new(r"C:\Users\bob\.hermes\profiles\default\gateway.sock");
    let unix_like_a = Path::new("/home/alice/.hermes/profiles/default/gateway.sock");
    let unix_like_b = Path::new("/home/alice/.hermes/profiles/work/gateway.sock");

    let names = [
        windows_control_pipe_name(profile_a),
        windows_control_pipe_name(profile_b),
        windows_control_pipe_name(same_name_other_home),
        windows_control_pipe_name(unix_like_a),
        windows_control_pipe_name(unix_like_b),
    ];
    for (index, left) in names.iter().enumerate() {
        for right in &names[index + 1..] {
            assert_ne!(
                left, right,
                "distinct control paths must not share a pipe name"
            );
        }
    }
}

#[test]
fn pipe_name_does_not_leak_path_characters() {
    let hostile = Path::new(r"C:\Users\alice\my profile\..\evil\gateway.sock");
    let name = windows_control_pipe_name(hostile);
    let suffix = name.trim_start_matches(r"\\.\pipe\hermes-");
    assert!(!name.contains("alice"));
    assert!(!suffix.contains('/'));
    assert!(!suffix.contains('\\'));
    assert!(!suffix.contains(' '));
}
