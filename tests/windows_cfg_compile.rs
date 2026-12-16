//! Platform-neutral checks for the cfg-split permission helpers in
//! `util::fs_permissions`. On Unix they verify the mode bits; on non-Unix they
//! verify the fallback paths (readonly flag and caller-supplied mode).

use hermes_agent_rs::util::fs_permissions;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path(label: &str) -> std::path::PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "hermes-win-cfg-{label}-{}-{n}",
        std::process::id()
    ))
}

#[test]
fn set_mode_round_trips_owner_only_attributes() {
    let path = temp_path("file");
    let _ = fs::remove_file(&path);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    fs_permissions::set_open_options_mode(&mut options, 0o600);
    options.open(&path).expect("create");
    fs_permissions::set_mode(&path, 0o600).expect("set mode");
    let metadata = fs::symlink_metadata(&path).expect("metadata");
    assert_eq!(fs_permissions::metadata_mode(&metadata, 0o600), 0o600);
    let _ = fs::remove_file(&path);
}

#[test]
fn dir_builder_creates_directory_with_private_mode() {
    let path = temp_path("dir");
    let _ = fs::remove_dir_all(&path);
    fs_permissions::dir_builder(0o700)
        .create(&path)
        .expect("mkdir");
    let metadata = fs::symlink_metadata(&path).expect("metadata");
    assert!(metadata.is_dir());
    assert_eq!(fs_permissions::metadata_mode(&metadata, 0o700), 0o700);
    fs::remove_dir_all(&path).expect("cleanup");
}
