//! Profile lifecycle, model seeding, scrubbed export/import, managed scope, and the shared-profile
//! warning. Every fixture lives in its own private temp root; no real profile is touched.

use base64::Engine as _;
use hermes_agent_rs::config;
use hermes_agent_rs::home::{normalize_profile_name, ProfileHome};
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::profile_lifecycle::{
    apply_managed_overlay_from, create_profile, default_export_path, delete_profile,
    export_profile, import_profile, install_id, is_env_managed, is_key_managed, launch_model_seed,
    load_managed_env_from, managed_config_keys, pinned_terminal_backend_from, process_identity,
    rename_profile, shared_profile_warning, shared_profile_warning_for, use_profile,
    MAX_PROFILE_ARCHIVE_COMPRESSED_BYTES, PLACEHOLDER_ENV, PROFILE_DIRS,
};
use serde_json::json;
use serde_yaml::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn set_private_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_private_mode(_path: &Path, _mode: u32) {}

#[cfg(unix)]
fn assert_private_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, expected, "{}", path.display());
}

#[cfg(not(unix))]
fn assert_private_mode(path: &Path, _expected: u32) {
    let metadata = fs::symlink_metadata(path).unwrap();
    assert!(
        !metadata.permissions().readonly(),
        "{} must remain writable",
        path.display()
    );
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-profiles-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    set_private_mode(&root, 0o700);
    root
}

fn launch_home(root: &Path) -> ProfileHome {
    ProfileHome {
        root: root.to_path_buf(),
        home: root.to_path_buf(),
        name: "default".to_owned(),
    }
}

fn write_private(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
    set_private_mode(path, 0o600);
}

fn yaml(text: &str) -> Value {
    serde_yaml::from_str(text).unwrap()
}

fn read_yaml(path: &Path) -> Value {
    serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn create_bootstraps_a_private_layout_and_seeds_the_model() {
    let root = temp_root("create");
    let launch = launch_home(&root);
    write_private(
        &root.join("config.yaml"),
        "\
model:
  default: lab-model
  provider: custom:lab
providers:
  lab:
    base_url: https://lab.example/v1
    key_env: LAB_KEY
",
    );

    let worker = create_profile(&root, "Worker", Some(&launch)).unwrap();
    assert_eq!(worker.name, "worker");
    assert_eq!(worker.home, root.join("profiles/worker"));
    assert_private_mode(&worker.home, 0o700);
    for &directory in PROFILE_DIRS {
        assert!(
            worker.home.join(directory).is_dir(),
            "missing layout dir {directory}"
        );
        assert_private_mode(&worker.home.join(directory), 0o700);
    }
    assert_private_mode(&worker.config_path(), 0o600);
    assert_eq!(
        fs::read_to_string(worker.env_path()).unwrap(),
        PLACEHOLDER_ENV
    );
    assert_private_mode(&worker.env_path(), 0o600);

    let seeded = read_yaml(&worker.config_path());
    assert_eq!(
        seeded,
        launch_model_seed(&read_yaml(&root.join("config.yaml")))
    );
    assert_eq!(
        config::get(&seeded, "model.default").and_then(Value::as_str),
        Some("lab-model")
    );
    assert_eq!(
        config::get(&seeded, "providers.lab.base_url").and_then(Value::as_str),
        Some("https://lab.example/v1")
    );

    assert_eq!(
        hermes_agent_rs::profile_lifecycle::list_profiles(&root).unwrap(),
        vec!["default".to_owned(), "worker".to_owned()]
    );
}

#[test]
fn profiles_do_not_share_config_env_or_state() {
    let root = temp_root("isolation");
    let alpha = create_profile(&root, "alpha", None).unwrap();
    let beta = create_profile(&root, "beta", None).unwrap();
    assert_ne!(alpha.home, beta.home);

    config::atomic_write(
        &alpha.config_path(),
        &yaml("model:\n  provider: mock\n  default: alpha-model\n"),
    )
    .unwrap();
    write_private(&alpha.env_path(), "OPENAI_API_KEY=alpha-secret\n");
    write_private(&alpha.home.join("memories/MEMORY.md"), "alpha memory\n");
    SessionStore::open(&alpha).unwrap();

    let alpha_config = config::load(&alpha, false).unwrap();
    let beta_config = config::load(&beta, false).unwrap();
    assert_eq!(
        config::get(&alpha_config, "model.default").and_then(Value::as_str),
        Some("alpha-model")
    );
    assert!(config::get(&beta_config, "model.provider").is_none());
    assert!(!beta.state_path().exists());
    assert!(!beta.home.join("memories/MEMORY.md").exists());
    assert_eq!(
        fs::read_to_string(beta.env_path()).unwrap(),
        PLACEHOLDER_ENV
    );
    assert!(!fs::read_to_string(beta.env_path())
        .unwrap()
        .contains("alpha-secret"));

    // The process-level resolver keeps title-cased labels on the same lowercase home.
    let resolved =
        ProfileHome::resolve_from(Some("ALPHA"), Some(root.clone().into_os_string()), None)
            .unwrap();
    assert_eq!(resolved.home, alpha.home);
}

#[test]
fn rename_moves_the_home_and_retargets_the_active_marker() {
    let root = temp_root("rename");
    let work = create_profile(&root, "work", None).unwrap();
    use_profile(&root, "work").unwrap();
    assert_eq!(
        fs::read_to_string(root.join("active_profile")).unwrap(),
        "work\n"
    );

    let team = rename_profile(&root, "work", "Team").unwrap();
    assert_eq!(team.name, "team");
    assert_eq!(team.home, root.join("profiles/team"));
    assert!(!work.home.exists());
    assert!(team.home.is_dir());
    assert_eq!(
        fs::read_to_string(root.join("active_profile")).unwrap(),
        "team\n"
    );
    assert_eq!(
        hermes_agent_rs::profile_lifecycle::list_profiles(&root).unwrap(),
        vec!["default".to_owned(), "team".to_owned()]
    );
}

#[test]
fn delete_removes_the_home_and_resets_the_active_marker() {
    let root = temp_root("delete");
    let temp = create_profile(&root, "temp", None).unwrap();
    use_profile(&root, "temp").unwrap();
    let removed = delete_profile(&root, "temp").unwrap();
    assert_eq!(removed, temp.home);
    assert!(!temp.home.exists());
    assert!(!root.join("active_profile").exists());

    let error = delete_profile(&root, "default").unwrap_err().to_string();
    assert!(
        error.contains("Cannot delete the default profile"),
        "{error}"
    );
    use_profile(&root, "default").unwrap();
    assert!(!root.join("active_profile").exists());
}

#[test]
fn create_refuses_duplicates_reserved_and_traversal_names() {
    let root = temp_root("create-errors");
    create_profile(&root, "MyWork", None).unwrap();
    assert!(root.join("profiles/mywork").is_dir());
    let duplicate = create_profile(&root, "mywork", None)
        .unwrap_err()
        .to_string();
    assert!(duplicate.contains("already exists"), "{duplicate}");
    let default = create_profile(&root, "default", None)
        .unwrap_err()
        .to_string();
    assert!(default.contains("built-in profile"), "{default}");
    let traversal = create_profile(&root, "../escape", None)
        .unwrap_err()
        .to_string();
    assert!(traversal.contains("invalid profile name"), "{traversal}");
    let reserved = create_profile(&root, "hermes", None)
        .unwrap_err()
        .to_string();
    assert!(reserved.contains("reserved"), "{reserved}");
    assert_eq!(normalize_profile_name(" MyWork ").unwrap(), "mywork");
}

#[test]
fn shared_profile_warning_requires_another_live_install_on_the_same_home() {
    let root = temp_root("shared-warning");
    let work = create_profile(&root, "work", None).unwrap();
    let key = fs::canonicalize(&work.home)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let own = install_id(Path::new(env!("CARGO_MANIFEST_DIR")));
    let pid = std::process::id();

    #[cfg(target_os = "linux")]
    {
        let identity = process_identity(pid).expect("Linux process identity");
        let other = json!({
            "install": "other-install",
            "hermes_home": key,
            "pid": identity.pid,
            "create_time": identity.create_time,
            "boot_start": identity.boot_start,
            "boot_id": identity.boot_id,
        });
        let warning = shared_profile_warning_for(&work.home, &own, std::slice::from_ref(&other));
        assert!(
            warning.contains("Another Hermes installation is using this profile"),
            "{warning}"
        );
        assert!(shared_profile_warning_for(&work.home, &own, &[]).is_empty());
        let mut same_install = other.clone();
        same_install["install"] = json!(own.as_str());
        assert!(shared_profile_warning_for(&work.home, &own, &[same_install]).is_empty());
        let mut dead_pid = other.clone();
        dead_pid["pid"] = json!(u32::MAX);
        assert!(shared_profile_warning_for(&work.home, &own, &[dead_pid]).is_empty());
        assert!(shared_profile_warning_for(
            &root.join("elsewhere"),
            &own,
            std::slice::from_ref(&other)
        )
        .is_empty());

        write_private(&root.join("spawn-ledger.json"), &json!([other]).to_string());
        let warning = shared_profile_warning(&work).unwrap();
        assert!(warning.contains("Another Hermes installation"), "{warning}");
    }

    #[cfg(not(target_os = "linux"))]
    {
        // Process identity/liveness comes from /proc on Linux. On platforms without a
        // process probe the ledger row cannot be proven live, so the warning must stay
        // quiet rather than warn on a reused pid.
        assert!(process_identity(pid).is_none());
        let other = json!({
            "install": "other-install",
            "hermes_home": key,
            "pid": pid,
            "create_time": 0.0,
            "boot_start": null,
            "boot_id": null,
        });
        assert!(shared_profile_warning_for(&work.home, &own, &[]).is_empty());
        assert!(
            shared_profile_warning_for(&work.home, &own, std::slice::from_ref(&other)).is_empty()
        );
        write_private(&root.join("spawn-ledger.json"), &json!([other]).to_string());
        assert!(shared_profile_warning(&work).unwrap().is_empty());
    }
}

#[test]
fn model_seed_copies_the_selected_endpoint_definition() {
    let source = yaml(
        "\
model:
  default: lab-model
  provider: custom:lab
providers:
  lab:
    base_url: https://lab.example/v1
    key_env: LAB_KEY
    api_mode: chat_completions
  other:
    base_url: https://other.example/v1
custom_providers:
  - name: Legacy Lab
    base_url: https://legacy.example/v1
    provider_key: legacy-lab
",
    );
    let seed = launch_model_seed(&source);
    let expected = yaml(
        "\
model:
  default: lab-model
  provider: custom:lab
providers:
  lab:
    base_url: https://lab.example/v1
    key_env: LAB_KEY
    api_mode: chat_completions
",
    );
    assert_eq!(seed, expected);

    let legacy = launch_model_seed(&yaml(
        "\
model:
  default: legacy-model
  provider: legacy-lab
custom_providers:
  - name: Legacy Lab
    base_url: https://legacy.example/v1
    provider_key: legacy-lab
",
    ));
    assert_eq!(legacy["custom_providers"].as_sequence().unwrap().len(), 1);
    assert_eq!(
        legacy["custom_providers"][0]["name"].as_str(),
        Some("Legacy Lab")
    );

    let tuning = launch_model_seed(&yaml(
        "\
model:
  default: tuned-model
  provider: custom
providers:
  custom:
    extra_body:
      routing: local
",
    ));
    assert_eq!(
        tuning["providers"]["custom"]["extra_body"]["routing"].as_str(),
        Some("local")
    );

    let disabled = launch_model_seed(&yaml(
        "\
model:
  default: lab-model
  provider: custom:lab
providers:
  lab:
    enabled: false
    base_url: https://lab.example/v1
",
    ));
    assert!(disabled.get("providers").is_none());
    assert!(launch_model_seed(&yaml("model: ''\n"))
        .as_mapping()
        .unwrap()
        .is_empty());
}

#[test]
fn fresh_profile_seed_keeps_environment_references_raw() {
    let root = temp_root("seed-refs");
    let launch = launch_home(&root);
    write_private(
        &root.join("config.yaml"),
        "\
model:
  default: remote-model
  provider: custom:remote
providers:
  remote:
    base_url: ${REMOTE_BASE_URL}
    key_env: ${REMOTE_KEY_ENV}
",
    );
    let profile = create_profile(&root, "remote", Some(&launch)).unwrap();
    let config_text = fs::read_to_string(profile.config_path()).unwrap();
    assert!(config_text.contains("${REMOTE_BASE_URL}"), "{config_text}");
    assert!(config_text.contains("${REMOTE_KEY_ENV}"), "{config_text}");
    assert_eq!(
        read_yaml(&profile.config_path()),
        launch_model_seed(&read_yaml(&root.join("config.yaml")))
    );
}

#[test]
fn export_scrubs_planted_secrets_and_restores_a_working_profile() {
    let root = temp_root("export");
    let profile = create_profile(&root, "dist", None).unwrap();
    write_private(
        &profile.config_path(),
        "\
model:
  provider: mock
  default: demo
providers:
  lab:
    api_key: sk-live-PLANTED1234567890
    base_url: https://lab.example/v1
voice:
  api_key: ${VOICE_API_KEY}
",
    );
    write_private(
        &profile.env_path(),
        "OPENAI_API_KEY=sk-env-PLANTED1234567890\n",
    );
    write_private(
        &profile.home.join("auth.json"),
        "{\"access_token\":\"PLANTED-access-token\"}\n",
    );
    write_private(
        &profile.home.join("skills/demo/notes.md"),
        "OPENAI_API_KEY=ghp_PLANTED1234567890abcdef\nAuthorization: Bearer PLANTED-bearer-token-value\n",
    );
    write_private(
        &profile.home.join("memories/MEMORY.md"),
        "user prefers concise reports\n",
    );

    let archive = root.join("exports/dist.tar.gz");
    let exported = export_profile(&profile, "dist", &archive).unwrap();
    assert_eq!(exported, archive);
    assert!(archive.is_file());
    let raw = fs::read(&archive).unwrap();
    let raw_text = String::from_utf8_lossy(&raw);
    assert!(
        !raw_text.contains("PLANTED"),
        "secret leaked into the archive"
    );

    let restored_root = temp_root("import");
    let restored = import_profile(&restored_root, &archive, Some("restored")).unwrap();
    assert_eq!(restored.name, "restored");
    assert!(restored.home.is_dir());
    assert_private_mode(&restored.home, 0o700);
    for &directory in PROFILE_DIRS {
        assert!(restored.home.join(directory).is_dir(), "{directory}");
    }
    assert!(!restored.home.join("auth.json").exists());
    assert_eq!(
        fs::read_to_string(restored.env_path()).unwrap(),
        PLACEHOLDER_ENV
    );

    let imported = config::load_unexpanded(&restored, false).unwrap();
    assert_eq!(
        config::get(&imported, "model.default").and_then(Value::as_str),
        Some("demo")
    );
    assert_eq!(
        config::get(&imported, "providers.lab.api_key").and_then(Value::as_str),
        Some("***")
    );
    assert_eq!(
        config::get(&imported, "voice.api_key").and_then(Value::as_str),
        Some("${VOICE_API_KEY}")
    );
    let notes = fs::read_to_string(restored.home.join("skills/demo/notes.md")).unwrap();
    assert!(!notes.contains("PLANTED"), "{notes}");
    assert!(!notes.contains("ghp_"), "{notes}");

    let default_path = default_export_path(&restored, "restored").unwrap();
    assert_eq!(
        default_path.parent().unwrap(),
        restored.root.join("profile-exports").as_path()
    );
    assert!(default_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("restored-"));

    let default_error = import_profile(&restored_root, &archive, Some("default"))
        .unwrap_err()
        .to_string();
    assert!(
        default_error.contains("Cannot import as 'default'"),
        "{default_error}"
    );
    let exists_error = import_profile(&restored_root, &archive, Some("restored"))
        .unwrap_err()
        .to_string();
    assert!(exists_error.contains("already exists"), "{exists_error}");
}

const COMPRESSED_FIXTURE_CONFIG: &str = "\
_config_version: 59
# nonsecret profile fixture for compressed gzip import
_config_version: 59
# nonsecret profile fixture for compressed gzip import
_config_version: 59
# nonsecret profile fixture for compressed gzip import
_config_version: 59
# nonsecret profile fixture for compressed gzip import
";

/// Standard GNU tar `w:gz` archive (compressed deflate blocks) with one `sample/config.yaml`.
const COMPRESSED_GZIP_FIXTURE_BASE64: &str = "\
H4sIADkKKmsC/+3RsQrCMBCA4cx9igN3TbUV9GVKqWkJNE1IWlGf3lLBxVVE9P+W/7jhlku1C73ZNH5obbe+1q5Xb6dne62X6tfqoiye87LP812+VaLVB0xprKOI+lPV4/PV2cRk/XCU8pCtZPBDMk00o4ToW9sbae1lnOJcH6XxLkSTkjlJd7NBrAs+jtnPn1IAAAAAAAAAAAAAAAAA8EXuFHiK1AAoAAA=";

/// The same tar payload split across two compressed gzip members.
const COMPRESSED_CONCATENATED_FIXTURE_BASE64: &str = "\
H4sIAAAAAAAA/92RwQrCMAyGd95TBLxrq5ugLzNKTUehbUrSDfXpHRO87OhQ8bt84T8kgV9MzAF3lpLz/fZmYqhWR00clZqtllZN27zmOdf6oPcVqPVfWTJIMQzwiVO/SPdsvhuRxVM6Q3uqN5AoCVrGApnJ+YDg/LUMPJkYLMXMKIIX6O8+g4+ZuNR/v+rbXb3DA+YJqTToAwAAH4sIAAAAAAAA/+3BAQ0AAADCoPdPbQ8HFAAAAAAAAAAA8GYL6OVEGCQAAA==";

#[test]
fn import_profile_reads_standard_compressed_gzip_members() {
    let root = temp_root("compressed-import");
    let archive = root.join("compressed.tar.gz");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(COMPRESSED_GZIP_FIXTURE_BASE64)
        .unwrap();
    fs::write(&archive, &bytes).unwrap();

    let profile = import_profile(&root, &archive, Some("compressed")).unwrap();
    assert_eq!(profile.name, "compressed");
    assert_eq!(
        fs::read_to_string(profile.config_path()).unwrap(),
        COMPRESSED_FIXTURE_CONFIG
    );

    let inferred_root = temp_root("compressed-import-inferred");
    let inferred = import_profile(&inferred_root, &archive, None).unwrap();
    assert_eq!(inferred.name, "sample");
    assert_eq!(
        fs::read_to_string(inferred.config_path()).unwrap(),
        COMPRESSED_FIXTURE_CONFIG
    );
}

#[test]
fn import_profile_reads_concatenated_compressed_gzip_members() {
    let root = temp_root("concatenated-import");
    let archive = root.join("concatenated.tar.gz");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(COMPRESSED_CONCATENATED_FIXTURE_BASE64)
        .unwrap();
    fs::write(&archive, &bytes).unwrap();

    let profile = import_profile(&root, &archive, Some("concatenated")).unwrap();
    assert_eq!(profile.name, "concatenated");
    assert_eq!(
        fs::read_to_string(profile.config_path()).unwrap(),
        COMPRESSED_FIXTURE_CONFIG
    );
}

#[test]
fn import_profile_rejects_corrupt_gzip_and_oversized_archives() {
    let root = temp_root("corrupt-gzip");
    let archive = root.join("corrupt.tar.gz");
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(COMPRESSED_GZIP_FIXTURE_BASE64)
        .unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&archive, &bytes).unwrap();

    let corrupt = import_profile(&root, &archive, Some("corrupt"))
        .unwrap_err()
        .to_string();
    assert!(corrupt.contains("gzip"), "{corrupt}");
    assert!(!root.join("profiles/corrupt").exists());

    let oversized_root = temp_root("compressed-limit");
    let oversized_archive = oversized_root.join("oversized.tar.gz");
    let sparse = fs::File::create(&oversized_archive).unwrap();
    sparse
        .set_len(MAX_PROFILE_ARCHIVE_COMPRESSED_BYTES + 1)
        .unwrap();
    drop(sparse);
    let oversized = import_profile(&oversized_root, &oversized_archive, Some("oversized"))
        .unwrap_err()
        .to_string();
    assert!(oversized.contains("compressed limit"), "{oversized}");
    assert!(!oversized_root.join("profiles/oversized").exists());
}

#[test]
fn managed_scope_pins_leaves_and_preserves_user_siblings() {
    let root = temp_root("managed");
    let managed_dir = root.join("managed");
    fs::create_dir_all(&managed_dir).unwrap();
    write_private(
        &managed_dir.join("config.yaml"),
        "\
model:
  provider: managed-provider
providers:
  lab:
    url: managed-url
    enabled: true
terminal:
  backend: docker
toolsets: [managed]
",
    );
    write_private(
        &managed_dir.join(".env"),
        "# administrator policy\nMANAGED_TOKEN=abc123\nexport MANAGED_REGION=us-east-1\n",
    );

    let user = yaml(
        "\
model:
  default: user-model
providers:
  lab:
    key: user-key
toolsets: [user]
custom_user_key: preserved
",
    );
    let managed = config::load_managed_config_from(&managed_dir)
        .unwrap()
        .expect("managed layer");
    let merged = config::merge_layers(user, managed, Value::Mapping(Default::default()));
    assert_eq!(
        config::get(&merged, "model.default").and_then(Value::as_str),
        Some("user-model")
    );
    assert_eq!(
        config::get(&merged, "model.provider").and_then(Value::as_str),
        Some("managed-provider")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.url").and_then(Value::as_str),
        Some("managed-url")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.key").and_then(Value::as_str),
        Some("user-key")
    );
    assert_eq!(
        config::get(&merged, "custom_user_key").and_then(Value::as_str),
        Some("preserved")
    );
    assert_eq!(
        config::get(&merged, "toolsets").and_then(Value::as_sequence),
        Some(&vec![Value::String("managed".to_owned())])
    );

    let keys = managed_config_keys(&managed_dir).unwrap();
    assert!(keys.contains("model.provider"));
    assert!(keys.contains("providers.lab.url"));
    assert!(keys.contains("terminal.backend"));
    assert!(is_key_managed(&managed_dir, "providers.lab.url").unwrap());
    assert!(!is_key_managed(&managed_dir, "providers.lab.key").unwrap());

    let environment = load_managed_env_from(&managed_dir).unwrap();
    assert_eq!(
        environment.get("MANAGED_TOKEN").map(String::as_str),
        Some("abc123")
    );
    assert_eq!(
        environment.get("MANAGED_REGION").map(String::as_str),
        Some("us-east-1")
    );
    assert!(is_env_managed(&managed_dir, "MANAGED_TOKEN").unwrap());
    assert!(!is_env_managed(&managed_dir, "USER_TOKEN").unwrap());
    assert_eq!(
        pinned_terminal_backend_from(&managed_dir)
            .unwrap()
            .as_deref(),
        Some("docker")
    );

    let mut overlay = yaml("model:\n  default: user-model\ncustom_user_key: preserved\n");
    apply_managed_overlay_from(&mut overlay, &managed_dir).unwrap();
    assert_eq!(
        config::get(&overlay, "model.provider").and_then(Value::as_str),
        Some("managed-provider")
    );
    assert_eq!(
        config::get(&overlay, "model.default").and_then(Value::as_str),
        Some("user-model")
    );
    assert_eq!(
        config::get(&overlay, "custom_user_key").and_then(Value::as_str),
        Some("preserved")
    );
}

#[test]
fn renaming_default_sets_a_display_name_without_changing_its_id() {
    let root = temp_root("display-name");
    let display = rename_profile(&root, "default", "Root Personality").unwrap();
    assert_eq!(display.name, "default");
    let metadata = read_yaml(&root.join("profile.yaml"));
    assert_eq!(
        config::get(&metadata, "display_name").and_then(Value::as_str),
        Some("Root Personality")
    );
    assert_eq!(
        hermes_agent_rs::profile_lifecycle::list_profiles(&root).unwrap(),
        vec!["default".to_owned()]
    );
}
