//! Bundled Hermex skills seeding and system-prompt skills-index helpers.
//!
//! Mirrors the oracle's profile seeding (`skills_sync`) and the `## Skills` /
//! `<available_skills>` block rendered by `agent/prompt_builder.py::_render_skills_index`
//! from `<home>/skills/**/SKILL.md` frontmatter.

use crate::home::ProfileHome;
use crate::skills_sync::{self, SyncResult};
use serde_yaml::Value as YamlValue;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Environment override pointing at an unpacked bundled skills directory.
pub const BUNDLED_SKILLS_ENV: &str = "HERMEX_BUNDLED_SKILLS";

/// Default description width in the system-prompt index (`SKILL_PROMPT_DESC_LIMIT`).
pub const SKILL_PROMPT_DESC_LIMIT: usize = 60;

/// Directories never scanned for skills (`EXCLUDED_SKILL_DIRS` in `agent/skill_utils.py`).
const EXCLUDED_SKILL_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".hermes-dist",
    ".venv",
    "venv",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

/// Progressive-disclosure support directories inside a skill package.
const SKILL_SUPPORT_DIRS: &[&str] = &["references", "templates", "assets", "scripts"];

/// Oracle's `PLATFORM_MAP`: frontmatter platform names mapped to `std::env::consts::OS` spellings.
fn normalized_platform_name(platform: &str) -> &str {
    match platform {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn current_os_platform() -> &'static str {
    match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Resolve the bundled skills directory: `<exe_dir>/skills` when it exists, else
/// `HERMEX_BUNDLED_SKILLS` when set to an existing directory.
pub fn resolve_bundled_skills_dir(exe: Option<&Path>, env_value: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = exe
        .and_then(Path::parent)
        .map(|parent| parent.join("skills"))
    {
        if dir.is_dir() {
            return Some(dir);
        }
    }
    let value = env_value?.trim();
    if value.is_empty() {
        return None;
    }
    let dir = PathBuf::from(value);
    dir.is_dir().then_some(dir)
}

/// Bundled skills directory shipped beside the executable, else `HERMEX_BUNDLED_SKILLS`.
pub fn bundled_skills_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok();
    let env_value = env::var(BUNDLED_SKILLS_ENV).ok();
    resolve_bundled_skills_dir(exe.as_deref(), env_value.as_deref())
}

/// Seed bundled skills into an explicit profile home. Safe to call repeatedly:
/// `skills_sync::sync_skills` copies missing skills only and preserves user edits.
pub fn seed_profile_skills_from(bundled_dir: &Path, home: &ProfileHome) -> SyncResult {
    skills_sync::sync_skills(bundled_dir, &home.skills_dir())
}

/// Seed the bundled skills tree located for this executable into the profile's
/// `<home>/skills` directory. Best-effort; `None` when no bundled tree is available.
pub fn seed_profile_skills(home: &ProfileHome) -> Option<SyncResult> {
    let bundled = bundled_skills_dir()?;
    // `profile.ensure()` runs before every SessionStore open; syncing hashes every bundled file
    // (and reads the manifest) each time. Seed once per process per profile skills tree; explicit
    // `seed_profile_skills_from` callers still re-sync, and long-lived processes that upgrade
    // bundled skills refresh on restart.
    static SEEDED: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    let skills_dir = home.skills_dir();
    if let Ok(mut seeded) = SEEDED
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
    {
        if seeded.contains(&skills_dir) {
            return None;
        }
        seeded.insert(skills_dir.clone());
    }
    Some(seed_profile_skills_from(&bundled, home))
}

/// Seed `<home>/SOUL.md` with the default identity when it does not exist.
/// Never overwrites an existing user `SOUL.md`. Returns whether the file was written.
pub fn seed_default_soul(home: &ProfileHome) -> bool {
    let path = home.soul_file();
    if fs::symlink_metadata(&path).is_ok() {
        return false;
    }
    let mut content = String::from(crate::agent::HERMES_AGENT_IDENTITY);
    content.push('\n');
    fs::write(&path, content).is_ok()
}

/// Load `<home>/SOUL.md` as the identity block (`agent/prompt_builder.py::load_soul_md`).
/// UTF-8 with optional BOM, trimmed; `None` when missing, unreadable or blank.
pub fn load_soul_identity(home: &ProfileHome) -> Option<String> {
    let bytes = fs::read(home.soul_file()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Normalize a skill's `description` frontmatter field before clipping.
fn normalize_skill_description(raw: &str) -> String {
    raw.trim().trim_matches(['\'', '"']).to_owned()
}

fn is_clip_trail(character: char) -> bool {
    character.is_whitespace()
        || matches!(
            character,
            '.' | ',' | ';' | ':' | '-' | '\u{2013}' | '\u{2014}' | '(' | '/'
        )
}

/// Clip a skill description at a word boundary (`skill_utils.py::clip_skill_description`).
pub fn clip_skill_description(desc: &str, limit: usize) -> String {
    let chars: Vec<char> = desc.chars().collect();
    if chars.len() <= limit {
        return desc.to_owned();
    }
    let head_len = limit.saturating_sub(2);
    let head = &chars[..head_len.min(chars.len())];
    match head.iter().rposition(|character| character.is_whitespace()) {
        None | Some(0) => {
            let keep = limit.saturating_sub(3).min(chars.len());
            let mut out: String = chars[..keep].iter().collect();
            out.push_str("...");
            out
        }
        Some(boundary) => {
            let kept: String = head[..boundary].iter().collect();
            format!("{}...", kept.trim_end_matches(is_clip_trail))
        }
    }
}

/// Split the YAML frontmatter delimited by `\n---\s*\n` after the opening `---`.
fn split_frontmatter(rest: &str) -> Option<&str> {
    let mut search = 0;
    while let Some(relative) = rest[search..].find("\n---") {
        let marker = search + relative;
        let after = &rest[marker + 4..];
        let trimmed = after.trim_start_matches([' ', '\t', '\r']);
        if trimmed.starts_with('\n') {
            return Some(&rest[..marker]);
        }
        search = marker + 1;
    }
    None
}

/// Parse YAML frontmatter with the oracle's key:value fallback when YAML is malformed.
fn parse_frontmatter(content: &str) -> BTreeMap<String, YamlValue> {
    let mut out = BTreeMap::new();
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let Some(rest) = content.strip_prefix("---") else {
        return out;
    };
    let Some(yaml) = split_frontmatter(rest) else {
        return out;
    };
    if let Ok(YamlValue::Mapping(map)) = serde_yaml::from_str::<YamlValue>(yaml) {
        for (key, value) in map {
            if let Some(key) = key.as_str() {
                out.insert(key.to_owned(), value);
            }
        }
        return out;
    }
    for line in yaml.trim().split('\n') {
        if let Some((key, value)) = line.split_once(':') {
            out.insert(
                key.trim().to_owned(),
                YamlValue::String(value.trim().to_owned()),
            );
        }
    }
    out
}

fn yaml_scalar_string(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::String(text) => Some(text.clone()),
        YamlValue::Number(number) => Some(number.to_string()),
        YamlValue::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// `skill_matches_platform`: absent `platforms` matches every OS; otherwise one listed
/// platform must match the current host.
fn skill_matches_platform(frontmatter: &BTreeMap<String, YamlValue>) -> bool {
    let Some(raw) = frontmatter.get("platforms") else {
        return true;
    };
    let listed: Vec<String> = match raw {
        YamlValue::String(platform) => vec![platform.clone()],
        YamlValue::Sequence(platforms) => platforms.iter().filter_map(yaml_scalar_string).collect(),
        _ => Vec::new(),
    };
    let platforms: Vec<String> = listed
        .into_iter()
        .map(|platform| platform.trim().to_ascii_lowercase())
        .filter(|platform| !platform.is_empty())
        .collect();
    if platforms.is_empty() {
        return true;
    }
    let current = current_os_platform();
    platforms
        .iter()
        .any(|platform| current.starts_with(normalized_platform_name(platform)))
}

/// Collect `SKILL.md` files below `dir`, pruning excluded/runtime directories and the
/// support directories of a skill package. Directory symlinks are not followed.
fn collect_skill_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    let has_skill_md = entries.iter().any(|path| {
        path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md") && path.is_file()
    });
    for path in entries {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if file_name == "SKILL.md" {
            if path.is_file() {
                out.push(path);
            }
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        if EXCLUDED_SKILL_DIRS.contains(&file_name) {
            continue;
        }
        if has_skill_md && SKILL_SUPPORT_DIRS.contains(&file_name) {
            continue;
        }
        collect_skill_files(&path, out);
    }
}

/// Category label for a skill file relative to the skills root: the directories above
/// the skill directory, or the skill directory itself for a top-level skill.
fn skill_category(relative_dir: &Path) -> String {
    let parts: Vec<&str> = relative_dir
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        "general".to_owned()
    } else if parts.len() == 1 {
        parts[0].to_owned()
    } else {
        parts[..parts.len() - 1].join("/")
    }
}

/// Render the upstream-shaped `## Skills` block for `<skills_dir>/**/SKILL.md`.
///
/// Returns `""` when the skills directory is missing/empty or when `available_tools`
/// is `Some` and none of the skills tools are exposed.
pub fn skills_index_prompt(
    skills_dir: &Path,
    available_tools: Option<&BTreeSet<String>>,
) -> String {
    if let Some(tools) = available_tools {
        let has_skills_tool = ["skills_list", "skill_view", "skill_manage"]
            .iter()
            .any(|tool| tools.contains(*tool));
        if !has_skills_tool {
            return String::new();
        }
    }
    if !skills_dir.is_dir() {
        return String::new();
    }
    let mut files = Vec::new();
    collect_skill_files(skills_dir, &mut files);
    files.sort();
    if let Ok(filter) = std::env::var("HERMEX_SKILLS") {
        let wanted: Vec<String> = filter
            .split(',')
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
        if !wanted.is_empty() && !wanted.iter().any(|value| value == "*" || value == "all") {
            files.retain(|file| {
                let text = file.to_string_lossy().to_ascii_lowercase();
                wanted.iter().any(|name| text.contains(name))
            });
        }
    }

    let mut skills_by_category: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for skill_file in files {
        let content = fs::read_to_string(&skill_file).unwrap_or_default();
        let frontmatter = parse_frontmatter(&content);
        if !skill_matches_platform(&frontmatter) {
            continue;
        }
        let relative_dir = skill_file
            .strip_prefix(skills_dir)
            .ok()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new(""));
        let dir_name = skill_file
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let name = frontmatter
            .get("name")
            .and_then(YamlValue::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(dir_name);
        if name.is_empty() {
            continue;
        }
        let description = frontmatter
            .get("description")
            .and_then(yaml_scalar_string)
            .map(|raw| normalize_skill_description(&raw))
            .map(|raw| clip_skill_description(&raw, SKILL_PROMPT_DESC_LIMIT))
            .unwrap_or_default();
        skills_by_category
            .entry(skill_category(relative_dir))
            .or_default()
            .push((name.to_owned(), description));
    }
    if skills_by_category.is_empty() {
        return String::new();
    }

    let mut index_lines: Vec<String> = Vec::new();
    for (category, entries) in &skills_by_category {
        let mut sorted: Vec<&(String, String)> = entries.iter().collect();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        let mut seen = BTreeSet::new();
        let mut rows: Vec<(&str, &str)> = Vec::new();
        for (name, description) in sorted {
            if seen.insert(name.as_str()) {
                rows.push((name.as_str(), description.as_str()));
            }
        }
        let indent = if rows.len() == 1 { "  " } else { "    " };
        if rows.len() > 1 {
            index_lines.push(format!("  {category}:"));
        }
        for (name, description) in rows {
            if description.is_empty() {
                index_lines.push(format!("{indent}- {name}"));
            } else {
                index_lines.push(format!("{indent}- {name}: {description}"));
            }
        }
    }

    let basic_tools = if available_tools.is_some_and(|tools| !tools.contains("web_search")) {
        "terminal"
    } else {
        "web_search or terminal"
    };
    format!(
        "## Skills\n\
Before replying, scan the skills below. If a skill matches or is even partially relevant to your task, you MUST load it with skill_view(name) and follow its instructions. Err on the side of loading — it is always better to have context you don't need than to miss critical steps, pitfalls, or established workflows. Skills contain specialized knowledge — API endpoints, tool-specific commands, and proven workflows that outperform general-purpose approaches. Load the skill even if you think you could handle the task with basic tools like {basic_tools}. Skills also encode the user's preferred approach, conventions, and quality standards for tasks like code review, planning, and testing — load them even for tasks you already know how to do, because the skill defines how it should be done here.\n\
If a skill has issues, fix it with skill_manage(action='patch').\n\
After difficult/iterative tasks, offer to save as a skill. If a skill you loaded was missing steps, had wrong commands, or needed pitfalls you discovered, update it before finishing.\n\
\n\
<available_skills>\n\
{}\n\
</available_skills>\n\
\n\
Only proceed without loading a skill if genuinely none are relevant to the task.",
        index_lines.join("\n")
    )
}
