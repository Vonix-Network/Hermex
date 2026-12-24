//! Zeryn Agents identity (D16): system-prompt identity, default profile SOUL seeding,
//! and the bundled `skills/hermex/` skill pack.

use hermes_agent_rs::agent::HERMES_AGENT_IDENTITY;
use hermes_agent_rs::bundled_skills::load_soul_identity;
use hermes_agent_rs::home::ProfileHome;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const IDENTITY_PREFIX: &str =
    "You are Hermex, an Agent by Zeryn Agents — a full 1:1+ (same and improved) Rust port of Hermes Agent.";

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-identity-zeryn-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create test root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("restrict test root");
    }
    root
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = temp_root(label);
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve test profile home");
    home.ensure().expect("ensure test profile home");
    (root, home)
}

fn hermex_skills_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/hermex")
}

fn frontmatter(content: &str) -> Vec<(String, String)> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let rest = body
        .strip_prefix("---")
        .expect("frontmatter opens with ---");
    let end = rest.find("\n---").expect("frontmatter closes with ---");
    rest[..end]
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim();
            if key.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
                return None;
            }
            Some((key.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

fn field<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

#[test]
fn identity_starts_with_zeryn_agents_one_to_one_plus_framing() {
    assert!(
        HERMES_AGENT_IDENTITY.starts_with(IDENTITY_PREFIX),
        "unexpected identity prefix: {}",
        HERMES_AGENT_IDENTITY
    );
    assert!(HERMES_AGENT_IDENTITY.contains("Be direct:"));
}

#[test]
fn default_profile_seeds_soul_when_missing_and_preserves_custom_soul() {
    let (root, home) = temp_home("soul-seed");
    assert!(home.soul_file().is_file(), "ensure() must seed SOUL.md");
    assert_eq!(
        load_soul_identity(&home).as_deref(),
        Some(HERMES_AGENT_IDENTITY),
        "seeded SOUL.md must be the Zeryn Agents identity"
    );

    // Remove the seeded file and confirm a second ensure() seeds it again.
    fs::remove_file(home.soul_file()).expect("remove seeded SOUL.md");
    home.ensure().expect("re-ensure profile home");
    assert_eq!(
        load_soul_identity(&home).as_deref(),
        Some(HERMES_AGENT_IDENTITY)
    );

    // Existing custom SOUL.md is never overwritten.
    let custom = "Custom user-authored soul identity.\n";
    fs::write(home.soul_file(), custom).expect("write custom SOUL.md");
    home.ensure().expect("ensure after custom SOUL");
    assert_eq!(
        load_soul_identity(&home).as_deref(),
        Some("Custom user-authored soul identity.")
    );
    assert_eq!(
        fs::read_to_string(home.soul_file()).expect("read custom SOUL.md"),
        custom
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn hermex_skill_pack_has_four_skills_with_required_frontmatter() {
    let dir = hermex_skills_dir();
    for name in [
        "hermex-agent",
        "hermes-plugin-to-rust",
        "hermes-plugin-build",
        "hermex-self-upgrade",
    ] {
        let path = dir.join(name).join("SKILL.md");
        let content =
            fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        let fields = frontmatter(&content);
        assert_eq!(field(&fields, "name"), Some(name), "{}", path.display());
        for required in ["description", "version", "author", "license", "platforms"] {
            let value = field(&fields, required)
                .unwrap_or_else(|| panic!("{} missing {required}", path.display()));
            assert!(!value.is_empty(), "{} has empty {required}", path.display());
        }
        assert!(
            field(&fields, "author").is_some_and(|author| author.contains("Zeryn Agents")),
            "{} author must contain Zeryn Agents",
            path.display()
        );
    }
    assert!(dir.join("README.md").is_file(), "hermex README.md missing");
}

#[test]
fn hermex_skill_pack_content_and_legacy_dir_removal() {
    let dir = hermex_skills_dir();
    let plugin_port =
        fs::read_to_string(dir.join("hermes-plugin-to-rust/SKILL.md")).expect("read plugin port");
    for needle in [
        "manifest_version",
        "src/plugins.rs",
        "src/provider/plugin.rs",
    ] {
        assert!(
            plugin_port.contains(needle),
            "hermes-plugin-to-rust/SKILL.md must mention {needle}"
        );
    }
    let self_upgrade =
        fs::read_to_string(dir.join("hermex-self-upgrade/SKILL.md")).expect("read self-upgrade");
    for needle in ["v*-rs", "gate.sh", "verify-all.sh"] {
        assert!(
            self_upgrade.contains(needle),
            "hermex-self-upgrade/SKILL.md must mention {needle}"
        );
    }
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/external-plugin-ports");
    assert!(
        !legacy.exists(),
        "skills/external-plugin-ports must be removed"
    );
}
