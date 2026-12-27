//! Backup/import round-trip and emergency-stop (`pause`/`resume`) CLI behavior.

use hermes_agent_rs::cli;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn run_cli(args: &[&str]) -> Result<String, String> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    cli::parse(args)
        .map_err(|error| error.to_string())
        .and_then(|cli| cli::execute(cli).map_err(|error| error.to_string()))
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-backup-estop-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

#[test]
fn backup_and_import_round_trip_files() {
    let _guard = env_lock();
    let root_a = temp_root("source");
    let root_b = temp_root("dest");
    std::env::set_var("HERMEX_HOME", &root_a);
    assert!(run_cli(&["hermes", "config", "set", "model.provider", "mock"]).is_ok());
    fs::create_dir_all(root_a.join("skills/demo")).unwrap();
    fs::write(root_a.join("skills/demo/SKILL.md"), "hello skill\n").unwrap();
    fs::write(root_a.join("notes.txt"), "backup content\n").unwrap();
    let zip = root_a.join("out.zip");
    let result = run_cli(&["hermes", "backup", "-o", zip.to_str().unwrap(), "-k", "0"])
        .expect("full backup");
    assert!(result.contains("Backup complete"), "{result}");
    assert!(zip.is_file());
    assert!(fs::metadata(&zip).unwrap().len() > 100);

    std::env::set_var("HERMEX_HOME", &root_b);
    let imported =
        run_cli(&["hermes", "import", zip.to_str().unwrap(), "--force"]).expect("import backup");
    assert!(imported.contains("Import complete"), "{imported}");
    assert_eq!(
        fs::read_to_string(root_b.join("skills/demo/SKILL.md")).unwrap(),
        "hello skill\n"
    );
    assert_eq!(
        fs::read_to_string(root_b.join("notes.txt")).unwrap(),
        "backup content\n"
    );
    std::env::remove_var("HERMEX_HOME");
    let _ = fs::remove_dir_all(root_a);
    let _ = fs::remove_dir_all(root_b);
}

#[test]
fn quick_backup_creates_a_state_snapshot_directory() {
    let _guard = env_lock();
    let root = temp_root("quick");
    std::env::set_var("HERMEX_HOME", &root);
    assert!(run_cli(&["hermes", "config", "set", "model.provider", "mock"]).is_ok());
    fs::write(root.join("state.db"), b"not-a-real-db-but-snapshotted").unwrap();
    let result = run_cli(&["hermes", "backup", "--quick", "-l", "unit"]).expect("quick backup");
    assert!(result.contains("State snapshot created:"), "{result}");
    let snapshots = root.join("state-snapshots");
    let entries: Vec<_> = fs::read_dir(&snapshots)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(entries.len(), 1);
    let snapshot = entries[0].path();
    assert!(snapshot.join("config.yaml").is_file());
    assert!(snapshot.join("state.db").is_file());
    assert!(snapshot.join("manifest.json").is_file());
    std::env::remove_var("HERMEX_HOME");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn pause_blocks_new_chat_turns_until_resumed() {
    let _guard = env_lock();
    let root = temp_root("estop");
    std::env::set_var("HERMEX_HOME", &root);
    assert!(run_cli(&["hermes", "config", "set", "model.provider", "mock"]).is_ok());
    let paused = run_cli(&["hermes", "pause", "--reason", "maintenance"]).expect("pause");
    assert!(
        paused.contains("Hermex paused") && paused.contains("maintenance"),
        "{paused}"
    );
    assert!(root.join("ESTOP").is_file());
    let error = run_cli(&["hermes", "-z", "hi", "--provider", "mock"]).unwrap_err();
    assert!(
        error.contains("paused") && error.contains("maintenance"),
        "{error}"
    );
    let resumed = run_cli(&["hermes", "resume"]).expect("resume");
    assert!(resumed.contains("Hermex resumed"), "{resumed}");
    assert!(!root.join("ESTOP").is_file());
    let answer = run_cli(&["hermes", "-z", "hi", "--provider", "mock"]).expect("chat after resume");
    assert!(answer.contains("mock: hi"), "{answer}");
    let again = run_cli(&["hermes", "resume"]).expect("idempotent resume");
    assert!(again.contains("not paused"), "{again}");
    std::env::remove_var("HERMEX_HOME");
    let _ = fs::remove_dir_all(root);
}
