//! Profile SOUL.md identity parity, the upstream-shaped skills index, and bundled
//! skills seeding (copy missing, preserve user edits, executable-relative lookup).

use hermes_agent_rs::agent::{
    Agent, SystemPromptInput, SystemSection, HERMES_AGENT_IDENTITY,
};
use hermes_agent_rs::bundled_skills::{
    clip_skill_description, load_soul_identity, resolve_bundled_skills_dir,
    seed_profile_skills_from, skills_index_prompt, SKILL_PROMPT_DESC_LIMIT,
};
use hermes_agent_rs::compress::Budget;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::ProviderRoute;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "hermes-skills-bundle-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create test root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict test root");
    }
    root
}

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = temp_root(label);
    let home = ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
        .expect("resolve test profile home");
    home.ensure().expect("ensure test profile home");
    (root, home)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, content).expect("write test file");
}

fn mock_agent(home: ProfileHome) -> Agent {
    Agent::open(
        home,
        ProviderRoute {
            provider: "mock".into(),
            model: "mock".into(),
            base_url: None,
        },
    )
    .expect("open mock agent")
}

fn skill_md(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\nbody for {name}\n")
}

// ---------------------------------------------------------------------------
// SOUL.md identity
// ---------------------------------------------------------------------------

#[test]
fn soul_identity_reads_soul_md_with_bom_trim_and_falls_back_when_blank() {
    let (root, home) = temp_home("soul-load");
    fs::remove_file(home.soul_file()).expect("remove seeded SOUL.md");
    assert_eq!(load_soul_identity(&home), None, "missing SOUL.md is None");

    fs::write(home.soul_file(), "\u{feff}\n  Custom soul identity.  \n").expect("write SOUL.md");
    assert_eq!(
        load_soul_identity(&home).as_deref(),
        Some("Custom soul identity.")
    );

    fs::write(home.soul_file(), " \n\t\r\n ").expect("write blank SOUL.md");
    assert_eq!(load_soul_identity(&home), None, "blank SOUL.md is None");
    fs::write(home.soul_file(), [0xff, 0xfe, 0x00]).expect("write invalid UTF-8 SOUL.md");
    assert_eq!(load_soul_identity(&home), None, "non-UTF-8 SOUL.md is None");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn agent_system_prompt_uses_soul_md_identity_and_falls_back_to_oracle_identity() {
    let (root, home) = temp_home("soul-agent");
    fs::write(home.soul_file(), "\u{feff}\n  I am the profile soul.  \n")
        .expect("write SOUL.md");
    let agent = mock_agent(home.clone());

    let prompt = agent.system_prompt("PROJECT-CONTEXT", &Budget::new(10_000, 0));
    let identity = prompt
        .section(SystemSection::Identity)
        .expect("identity section present");
    assert_eq!(identity.text, "I am the profile soul.");
    assert!(!prompt.text.contains(HERMES_AGENT_IDENTITY));
    assert!(prompt.text.contains("I am the profile soul."));

    fs::write(home.soul_file(), "   \n\t").expect("blank SOUL.md");
    let prompt = agent.system_prompt("PROJECT-CONTEXT", &Budget::new(10_000, 0));
    let identity = prompt
        .section(SystemSection::Identity)
        .expect("identity section present");
    assert!(
        identity.text.contains(HERMES_AGENT_IDENTITY),
        "blank SOUL.md must fall back to HERMES_AGENT_IDENTITY"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn agent_system_prompt_elides_oversized_soul_md_without_starving_other_sections() {
    let (root, home) = temp_home("soul-budget");
    let huge_soul = format!("SOUL-MARKER {}", "soul detail ".repeat(5_000));
    fs::write(home.soul_file(), huge_soul).expect("write huge SOUL.md");
    let agent = mock_agent(home);

    let prompt = agent.system_prompt("PROJECT-MARK", &Budget::new(320, 0));
    assert!(prompt.truncated, "oversized SOUL.md must be budget-elided");
    assert!(prompt.used_tokens <= 320, "{} > 320", prompt.used_tokens);
    assert!(prompt.text.contains("PROJECT-MARK"));
    let identity = prompt
        .section(SystemSection::Identity)
        .expect("identity section present");
    assert!(identity.truncated);
    assert!(identity.text.contains("SOUL-MARKER"));
    let _ = fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// Skills index
// ---------------------------------------------------------------------------

#[test]
fn skills_index_missing_empty_or_without_skills_tools_is_empty() {
    let root = temp_root("index-empty");
    let missing = root.join("missing");
    assert_eq!(skills_index_prompt(&missing, None), "");
    let empty = root.join("empty");
    fs::create_dir_all(&empty).expect("create empty skills dir");
    assert_eq!(skills_index_prompt(&empty, None), "");

    write_file(
        &root.join("populated/demo/SKILL.md"),
        &skill_md("demo", "Demo skill."),
    );
    let populated = root.join("populated");
    assert!(!skills_index_prompt(&populated, None).is_empty());
    let no_skill_tools: BTreeSet<String> = BTreeSet::from(["terminal".to_owned()]);
    assert_eq!(
        skills_index_prompt(&populated, Some(&no_skill_tools)),
        "",
        "index is hidden when no skills tool is registered"
    );
    let with_skill_view: BTreeSet<String> = BTreeSet::from(["skill_view".to_owned()]);
    assert!(skills_index_prompt(&populated, Some(&with_skill_view)).contains("- demo: Demo skill."));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn skills_index_matches_upstream_shape_clipping_platform_filter_and_pruning() {
    let root = temp_root("index-format");
    let skills = root.join("skills");
    write_file(
        &skills.join("computer-use/SKILL.md"),
        "---\nname: computer-use\ndescription: 'Drive the desktop.'\n---\n",
    );
    write_file(
        &skills.join("cat/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: A very long description that should be clipped cleanly at a word boundary for the skills index.\n---\n",
    );
    write_file(
        &skills.join("cat/beta/SKILL.md"),
        "---\nname: beta\ndescription: Hidden on this platform\nplatforms: [plan9]\n---\n",
    );
    write_file(
        &skills.join("cat/gamma/SKILL.md"),
        "---\nname: gamma\n---\n",
    );
    write_file(
        &skills.join("cat/alpha/scripts/helper/SKILL.md"),
        &skill_md("helper", "Nested script skill must be pruned."),
    );
    write_file(
        &skills.join("__pycache__/ignored/SKILL.md"),
        &skill_md("ignored", "Runtime cache must be pruned."),
    );

    write_file(
        &skills.join("solo/SKILL.md"),
        &skill_md("solo", "Solo description."),
    );

    let prompt = skills_index_prompt(&skills, None);
    assert!(prompt.starts_with("## Skills\nBefore replying, scan the skills below."));
    assert!(prompt.contains("basic tools like web_search or terminal."));
    assert!(prompt.contains("skill_manage(action='patch')"));
    assert!(prompt.ends_with(
        "</available_skills>\n\nOnly proceed without loading a skill if genuinely none are relevant to the task."
    ));

    let block = prompt
        .split_once("<available_skills>\n")
        .expect("opening available_skills tag")
        .1
        .split_once("\n</available_skills>")
        .expect("closing available_skills tag")
        .0;
    let expected = concat!(
        "  cat:\n",
        "    - alpha: A very long description that should be clipped cleanly at...\n",
        "    - gamma\n",
        "  - computer-use: Drive the desktop.\n",
        "  - solo: Solo description.",
    );
    assert_eq!(block, expected);
    assert!(!prompt.contains("beta"));
    assert!(!prompt.contains("helper"));
    assert!(!prompt.contains("ignored"));

    // The terminal-only fallback phrase appears when web_search is not registered.
    let tools: BTreeSet<String> = BTreeSet::from(["skills_list".to_owned()]);
    let no_web = skills_index_prompt(&skills, Some(&tools));
    assert!(no_web.contains("basic tools like terminal."));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn skill_description_clipping_is_char_aware_and_word_bounded() {
    let exact = "x".repeat(SKILL_PROMPT_DESC_LIMIT);
    assert_eq!(clip_skill_description(&exact, SKILL_PROMPT_DESC_LIMIT), exact);

    let long = "A very long description that should be clipped cleanly at a word boundary for the skills index.";
    let clipped = clip_skill_description(long, SKILL_PROMPT_DESC_LIMIT);
    assert_eq!(
        clipped,
        "A very long description that should be clipped cleanly at..."
    );
    assert!(clipped.chars().count() <= SKILL_PROMPT_DESC_LIMIT);
    assert!(clipped.ends_with("..."));

    // No word boundary: hard cut at limit - 3 and append ellipsis.
    let unbroken = "é".repeat(80);
    let clipped = clip_skill_description(&unbroken, SKILL_PROMPT_DESC_LIMIT);
    assert_eq!(clipped.chars().count(), SKILL_PROMPT_DESC_LIMIT);
    assert_eq!(clipped.chars().filter(|c| *c == 'é').count(), 57);
    assert!(clipped.ends_with("..."));
}

#[test]
fn agent_system_prompt_renders_profile_skills_index_before_memory() {
    let (root, home) = temp_home("prompt-skills");
    write_file(
        &home.skills_dir().join("demo/SKILL.md"),
        &skill_md("demo", "Demo skill."),
    );
    write_file(
        &home.home.join("memories/MEMORY.md"),
        "profile fact: uses skills",
    );
    let agent = mock_agent(home);

    let prompt = agent.system_prompt("PROJECT-CONTEXT", &Budget::new(10_000, 0));
    assert!(prompt.text.contains("## Skills"));
    assert!(prompt.text.contains("<available_skills>"));
    assert!(prompt.text.contains("  - demo: Demo skill."));
    let skills_at = prompt.text.find("## Skills").expect("skills index present");
    let memory_at = prompt
        .text
        .find("MEMORY (your personal notes)")
        .expect("memory block present");
    assert!(
        skills_at < memory_at,
        "skills index must precede the memory blocks"
    );
    let memory = prompt
        .section(SystemSection::Memory)
        .expect("memory section present");
    assert!(memory.text.contains("## Skills"));
    assert!(memory.text.contains("profile fact: uses skills"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn build_system_prompt_renders_skills_in_memory_section_when_attached() {
    let input = SystemPromptInput::new("IDENT", "MEMORY", "PROJECT", "TOOLS", "OUTPUT")
        .with_skills("## Skills\n<available_skills>\n  - demo: Demo.\n</available_skills>");
    let prompt = hermes_agent_rs::agent::build_system_prompt(&input, &Budget::new(10_000, 0));
    assert_eq!(
        prompt
            .sections
            .iter()
            .map(|section| section.kind)
            .collect::<Vec<_>>(),
        hermes_agent_rs::agent::SYSTEM_PROMPT_ORDER
    );
    let memory = prompt
        .section(SystemSection::Memory)
        .expect("memory section present");
    assert!(memory.text.starts_with("## Skills"));
    assert!(memory.text.ends_with("MEMORY"));
    let position = |needle: &str| prompt.text.find(needle).expect("marker present");
    assert!(position("IDENT") < position("## Skills"));
    assert!(position("## Skills") < position("MEMORY"));
    assert!(position("MEMORY") < position("PROJECT"));
    assert!(position("PROJECT") < position("TOOLS"));
    assert!(position("TOOLS") < position("OUTPUT"));
}

// ---------------------------------------------------------------------------
// Bundled skills seeding
// ---------------------------------------------------------------------------

#[test]
fn bundled_skills_lookup_prefers_executable_sibling_then_env() {
    let root = temp_root("lookup");
    let install = root.join("install");
    fs::create_dir_all(&install).expect("create install dir");
    let exe = install.join("hermex.exe");
    let sibling = install.join("skills");
    fs::create_dir_all(&sibling).expect("create sibling skills dir");
    let env_skills = root.join("env-skills");
    fs::create_dir_all(&env_skills).expect("create env skills dir");

    assert_eq!(
        resolve_bundled_skills_dir(Some(&exe), Some(env_skills.to_str().unwrap())),
        Some(sibling.clone()),
        "executable-relative skills/ wins over the env override"
    );

    fs::remove_dir_all(&sibling).expect("remove sibling skills");
    assert_eq!(
        resolve_bundled_skills_dir(Some(&exe), Some(env_skills.to_str().unwrap())),
        Some(env_skills.clone()),
        "env override applies when no skills/ ships beside the executable"
    );
    assert_eq!(
        resolve_bundled_skills_dir(Some(&exe), Some("   ")),
        None
    );
    assert_eq!(resolve_bundled_skills_dir(Some(&exe), None), None);
    assert_eq!(
        resolve_bundled_skills_dir(Some(&exe), Some(root.join("absent").to_str().unwrap())),
        None
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn seed_profile_skills_copies_missing_skills_and_preserves_user_edits() {
    let root = temp_root("seed");
    let bundled = root.join("bundled-skills");
    write_file(
        &bundled.join("cat/widget/SKILL.md"),
        &skill_md("widget", "Widget skill."),
    );
    write_file(
        &bundled.join("cat/widget/references/guide.md"),
        "widget guide\n",
    );
    write_file(
        &bundled.join("cat/gadget/SKILL.md"),
        &skill_md("gadget", "Gadget skill."),
    );

    let (home_root, home) = temp_home("seed-home");
    let first = seed_profile_skills_from(&bundled, &home);
    assert_eq!(first.copied, vec!["gadget".to_owned(), "widget".to_owned()]);
    assert!(first.updated.is_empty());
    assert!(first.user_modified.is_empty());
    let widget_skill = home.skills_dir().join("cat/widget/SKILL.md");
    let widget_guide = home.skills_dir().join("cat/widget/references/guide.md");
    assert!(widget_skill.is_file());
    assert_eq!(fs::read_to_string(&widget_guide).unwrap(), "widget guide\n");
    assert!(home.skills_dir().join("cat/gadget/SKILL.md").is_file());

    // User edits a seeded skill; upstream also updates that skill and adds a new one.
    fs::write(&widget_skill, "---\nname: widget\ndescription: My edited widget.\n---\n")
        .expect("edit widget skill");
    fs::write(home.skills_dir().join("cat/widget/notes.md"), "my notes\n")
        .expect("add user note");
    fs::write(
        &bundled.join("cat/widget/SKILL.md"),
        &skill_md("widget", "Upstream widget skill v2."),
    )
    .expect("update bundled widget");
    write_file(
        &bundled.join("cat/sprocket/SKILL.md"),
        &skill_md("sprocket", "Sprocket skill."),
    );

    let second = seed_profile_skills_from(&bundled, &home);
    assert_eq!(second.copied, vec!["sprocket".to_owned()]);
    assert_eq!(second.user_modified, vec!["widget".to_owned()]);
    assert!(
        second.updated.is_empty(),
        "gadget is unchanged upstream and must not be rewritten"
    );
    let preserved = fs::read_to_string(&widget_skill).expect("widget skill still present");
    assert!(
        preserved.contains("My edited widget."),
        "user-edited skill must not be overwritten: {preserved}"
    );
    assert!(!preserved.contains("Upstream widget skill v2."));
    assert!(home.skills_dir().join("cat/widget/notes.md").is_file());
    assert!(
        fs::read_to_string(home.skills_dir().join("cat/sprocket/SKILL.md"))
            .expect("new bundled skill seeded")
            .contains("Sprocket skill.")
    );

    let _ = fs::remove_dir_all(home_root);
    let _ = fs::remove_dir_all(root);
}
