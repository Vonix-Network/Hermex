//! Skill revocation: the reviewed list of skills Hermex refuses to install, update or load.
//!
//! Ported from the pinned v1.1.0 oracle's `tools/skill_revocation.py`. The shipped list
//! (`assets/revoked-skills.json`, copied from `hermes_cli/data/revoked-skills.json`) plus the
//! last saved online copy under `<home>/cache/revoked-skills.json` both apply. Matching is by
//! GitHub repository (`owner/repo`) parsed from the identifier/metadata or by the content hash
//! `sha256:<16>` of a skill directory — never by skill name, since names are reused.

use crate::skills_guard::content_hash;
use crate::skills_hub::{hub_lock_path, resolve_lock_install_path, Provenance, SkillLock};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const REVOKED_SKILL_PREFIX: &str = "Revoked skill ";
const SHIPPED_LIST: &str = include_str!("../assets/revoked-skills.json");
const SKILLS_SH_PREFIXES: [&str; 4] = ["skills-sh/", "skills.sh/", "skils-sh/", "skils.sh/"];
const REGISTRY_PREFIXES: [&str; 5] = ["official/", "clawhub/", "lobehub/", "browse-sh/", "@"];
const REPO_METADATA: [&str; 3] = ["source_url", "repo_url", "upstream_repo"];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Revocation {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub action: String,
}

impl Revocation {
    /// Human reason plus listing date, matching the oracle's `Revocation.why()`.
    pub fn why(&self) -> String {
        let reason = self.reason.trim_end_matches(['.', ' ']);
        let reason = if reason.is_empty() {
            "no reason recorded"
        } else {
            reason
        };
        let date = if self.date.is_empty() {
            "undated"
        } else {
            self.date.as_str()
        };
        format!("{reason} (listed {date})")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRevoked(pub String);

impl Display for SkillRevoked {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SkillRevoked {}

#[derive(Debug, Deserialize)]
struct RevokedDocument {
    #[serde(default)]
    revoked: Vec<Value>,
}

fn parse_row(row: &Value) -> Option<Revocation> {
    let object = row.as_object()?;
    let field = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    };
    let repo = field("repo");
    let repo = if valid_repo(&repo) {
        repo
    } else {
        String::new()
    };
    let digest = field("hash");
    let digest = if valid_hash(&digest) {
        digest
    } else {
        String::new()
    };
    if repo.is_empty() && digest.is_empty() {
        return None;
    }
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Some(Revocation {
        repo,
        hash: digest,
        reason: object
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        date: object
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        action,
    })
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let owner_ok = owner
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && owner
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    let name_ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    owner_ok && name_ok
}

fn valid_hash(digest: &str) -> bool {
    let Some(rest) = digest.strip_prefix("sha256:") else {
        return false;
    };
    rest.len() == 16 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

fn parse_document(raw: &str) -> Vec<Revocation> {
    let raw = raw.trim_start_matches('\u{feff}');
    let Ok(document) = serde_json::from_str::<RevokedDocument>(raw) else {
        return Vec::new();
    };
    document.revoked.iter().filter_map(parse_row).collect()
}

fn read_list(path: &Path) -> Vec<Revocation> {
    fs::read_to_string(path)
        .map(|raw| parse_document(&raw))
        .unwrap_or_default()
}

static SHIPPED: LazyLock<Vec<Revocation>> = LazyLock::new(|| parse_document(SHIPPED_LIST));

/// The shipped list plus the last saved online copy, whatever its age. No network.
pub fn revocations(home: &Path) -> Vec<Revocation> {
    let mut entries = SHIPPED.clone();
    entries.extend(read_list(&saved_path(home)));
    entries
}

pub fn saved_path(home: &Path) -> PathBuf {
    home.join("cache").join("revoked-skills.json")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3]) {
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    index += 3;
                    continue;
                }
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalized_path_parts(path: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in percent_decode(path).split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_string()),
        }
    }
    parts
}

/// Lower-case `owner/repo` names a URL points at, or empty for a non-repository URL.
fn url_repos(url: &str) -> BTreeSet<String> {
    let Some((_scheme, rest)) = url.split_once("://") else {
        return BTreeSet::new();
    };
    let rest = rest.split(['#', '?']).next().unwrap_or(rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .trim_end_matches('.')
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let path = normalized_path_parts(path);
    let mut found = BTreeSet::new();
    if let Some(account) = host.strip_suffix(".github.io") {
        found.insert(format!("{account}/{host}"));
        if let Some(name) = path.first() {
            found.insert(format!("{account}/{name}"));
        }
        return found;
    }
    let mut rest = path.as_slice();
    let required = match host.as_str() {
        "github.com" | "raw.githubusercontent.com" | "codeload.github.com" | "skills.sh" => "",
        "api.github.com" => "repos",
        "cdn.jsdelivr.net" => "gh",
        _ => return found,
    };
    if !required.is_empty() {
        if rest.first().map(String::as_str) != Some(required) {
            return found;
        }
        rest = &rest[1..];
    }
    if rest.len() >= 2 {
        let owner = rest[0].to_ascii_lowercase();
        let mut name = rest[1].to_ascii_lowercase();
        if host == "cdn.jsdelivr.net" {
            name = name.split('@').next().unwrap_or(&name).to_string();
        }
        found.insert(format!("{owner}/{name}"));
    }
    found
}

/// Lower-case `owner/repo` of every GitHub repository an identifier and recorded metadata name.
pub fn source_repos(identifier: &str, source: &str, metadata: Option<&Value>) -> BTreeSet<String> {
    let source = source.trim().to_ascii_lowercase();
    let mut texts: Vec<String> = Vec::new();
    if let Some(metadata) = metadata.and_then(Value::as_object) {
        for key in REPO_METADATA {
            if let Some(value) = metadata.get(key).and_then(Value::as_str) {
                texts.push(value.trim().to_ascii_lowercase());
            }
        }
    }
    let lowered = identifier.trim().to_ascii_lowercase();
    let mut text = lowered
        .strip_prefix("well-known:")
        .unwrap_or(&lowered)
        .to_string();
    for prefix in SKILLS_SH_PREFIXES {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.to_string();
        }
    }
    let registry_source = REGISTRY_PREFIXES.contains(&format!("{source}/").as_str());
    let registry_identifier = REGISTRY_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix));
    if source == "github" || (!registry_source && !registry_identifier) {
        texts.push(text);
    }
    let mut found = BTreeSet::new();
    for text in texts {
        let repos = if text.contains("://") {
            url_repos(&text)
        } else {
            let mut parts = text.split('/').filter(|part| !part.is_empty());
            match (parts.next(), parts.next()) {
                (Some(owner), Some(name)) => {
                    let mut set = BTreeSet::new();
                    set.insert(format!("{owner}/{name}"));
                    set
                }
                _ => BTreeSet::new(),
            }
        };
        for repo in repos {
            let normalized = repo
                .strip_suffix(".git")
                .unwrap_or(&repo)
                .to_ascii_lowercase();
            if valid_repo(&normalized) {
                found.insert(normalized);
            }
        }
    }
    found
}

fn match_entry(
    entries: &[Revocation],
    repos: &BTreeSet<String>,
    content_hash: &str,
) -> Option<Revocation> {
    let digest = content_hash.trim().to_ascii_lowercase();
    let mut best: Option<&Revocation> = None;
    for entry in entries {
        let hit = repos.contains(&entry.repo) || (!digest.is_empty() && entry.hash == digest);
        if hit && best.is_none_or(|current| !entry.action.is_empty() && current.action.is_empty()) {
            best = Some(entry);
        }
    }
    best.cloned()
}

/// Refuse an install/update when this source or content is listed. No flag skips it.
pub fn refuse_install(
    home: &Path,
    identifier: &str,
    source: &str,
    metadata: Option<&Value>,
    content_hash: &str,
) -> Result<(), SkillRevoked> {
    let entries = revocations(home);
    let repos = source_repos(identifier, source, metadata);
    match match_entry(&entries, &repos, content_hash) {
        Some(entry) => Err(SkillRevoked(format!(
            "'{identifier}' is on the revoked skills list: {}. --force and --yes do not override this.",
            entry.why()
        ))),
        None => Ok(()),
    }
}

/// The entry matching a hub lock record by recorded source or hash.
pub fn match_installed(record: &Provenance, entries: &[Revocation]) -> Option<Revocation> {
    let identifier = record.identifier.as_deref().unwrap_or("");
    let repos = source_repos(
        identifier,
        record.source.source_id(),
        record.metadata.as_ref(),
    );
    match_entry(
        entries,
        &repos,
        record.content_hash.as_deref().unwrap_or(""),
    )
}

fn notice(name: &str, entry: &Revocation, remove: &str) -> String {
    let mut parts = vec![format!(
        "{REVOKED_SKILL_PREFIX}'{name}' will not load: {}.",
        entry.why()
    )];
    if !entry.action.is_empty() {
        parts.push(entry.action.clone());
    }
    parts.push("Its files were kept.".to_string());
    parts.push(remove.to_string());
    parts.join(" ")
}

pub fn installed_notice(name: &str, entry: &Revocation) -> String {
    notice(
        name,
        entry,
        &format!("Remove it with `hermes skills uninstall {name}`."),
    )
}

fn path_is_within(path: &Path, folder: &Path) -> bool {
    if path.starts_with(folder) {
        return true;
    }
    match (fs::canonicalize(path), fs::canonicalize(folder)) {
        (Ok(path), Ok(folder)) => path.starts_with(folder),
        _ => false,
    }
}

fn lock_install_dir(skills_dir: &Path, name: &str, record: &Provenance) -> Option<PathBuf> {
    let install_rel = record
        .install_path
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| name.to_string());
    resolve_lock_install_path(skills_dir, &install_rel, name).ok()
}

/// Why the hub install holding `skill_md` is revoked, else `None`.
pub fn installed_refusal(skill_dir: &Path, home: &Path) -> Option<String> {
    let skills_dir = home.join("skills");
    let lock = SkillLock::load(&hub_lock_path(&skills_dir)).ok()?;
    if lock.is_empty() {
        return None;
    }
    let entries = revocations(home);
    for (name, record) in &lock.installed {
        let Some(entry) = match_installed(record, &entries) else {
            continue;
        };
        let Some(folder) = lock_install_dir(&skills_dir, name, record) else {
            continue;
        };
        if path_is_within(skill_dir, &folder) {
            return Some(installed_notice(name, &entry));
        }
    }
    None
}

/// Why this skill must not load, or `None`. Hub installs match through their lock record;
/// any skill, a hand-copied one included, also matches by the hash of the files on disk.
pub fn load_refusal(skill_dir: &Path, home: &Path) -> Option<String> {
    if let Some(notice) = installed_refusal(skill_dir, home) {
        return Some(notice);
    }
    let entries = revocations(home);
    let hashed: Vec<Revocation> = entries.into_iter().filter(|e| !e.hash.is_empty()).collect();
    if hashed.is_empty() {
        return None;
    }
    let hash = content_hash(skill_dir).ok()?;
    let entry = match_entry(&hashed, &BTreeSet::new(), &hash)?;
    let name = skill_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    Some(notice(
        name,
        &entry,
        &format!("Remove it by deleting {}.", skill_dir.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_list_refuses_named_repo_and_never_registry_skill() {
        let home = std::env::temp_dir().join("hermex-revocation-unit-home");
        let err =
            refuse_install(&home, "artifactprairie/r3f-drei-kit", "github", None, "").unwrap_err();
        assert!(err
            .0
            .starts_with("'artifactprairie/r3f-drei-kit' is on the revoked skills list: "));
        assert!(err.0.ends_with("--force and --yes do not override this."));
        assert!(refuse_install(&home, "github:artifactprairie/r3f-drei-kit", "", None, "").is_ok());
        assert!(refuse_install(&home, "official/foo/bar", "official", None, "").is_ok());
    }

    #[test]
    fn url_matching_normalizes_case_and_repo_hosts() {
        let repos = source_repos("https://github.com/OWNER/Repo.git", "custom", None);
        assert!(repos.contains("owner/repo"));
        let repos = source_repos(
            "https://raw.githubusercontent.com/o/r/main/SKILL.md",
            "",
            None,
        );
        assert!(repos.contains("o/r"));
        let repos = source_repos("https://owner.github.io/project", "", None);
        assert!(repos.contains("owner/owner.github.io"));
        assert!(repos.contains("owner/project"));
        assert!(source_repos("https://example.com/o/r", "", None).is_empty());
    }
}
