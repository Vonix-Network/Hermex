//! Skills hub: source parsing, search-result shaping, install planning, provenance and the
//! lock file.
//!
//! Ported from the pinned v1.0.3 oracle's `tools/skills_hub*.py` (source adapters, the
//! `HubLockFile` provenance record and the `hermes_cli/skills_hub.py` install flow) with the
//! live network left out: everything here is pure parsing, planning and verification over
//! caller-supplied payloads and paths.
//!
//! **Lock format:** the oracle keeps provenance in `skills/.hub/lock.json`, but the brief asks
//! for a TOML lock. This crate has no `toml` dependency and the lane may not add one, so the
//! lock is encoded with `serde_json` (already a dependency) instead: `SkillLock::to_json` /
//! `SkillLock::from_json` are the serialisation contract. The name -> `Provenance` map and
//! every field round-trip losslessly; only the textual syntax differs from TOML.

use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::skill_linter as linter;
pub use crate::skills_ast_audit as ast_audit;
pub use crate::skills_dedup as dedup;
pub use crate::skills_guard as guard;
pub use crate::skills_sync as sync;

/// The canonical file that makes a directory an installed skill.
pub const SKILL_FILE: &str = "SKILL.md";
/// Provenance sidecar written inside an install target. `plan_install` reads it to tell a
/// reinstall of the same source from an overwrite of someone else's copy.
pub const PROVENANCE_FILE: &str = ".hub-provenance.json";

/// The accepted source spellings, quoted in the refusal for an unrecognised source.
pub const ACCEPTED_SOURCE_FORMS: &str =
    "official, github:owner/repo, github:owner/repo@ref, clawhub:<slug>, skillssh:<slug>, https://<url>";

/// Where a skill comes from.
///
/// `Github` keeps the optional git ref because `github:owner/repo@ref` must survive parsing
/// (it becomes the provenance's `resolved_ref`). `ClawHub`/`SkillsSh` carry their slug for the
/// same reason. `Custom` is a direct HTTPS URL to a `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Source {
    Official,
    #[serde(rename = "github")]
    Github {
        repo: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
    },
    #[serde(rename = "clawhub")]
    ClawHub {
        slug: String,
    },
    #[serde(rename = "skills-sh")]
    SkillsSh {
        slug: String,
    },
    Custom {
        url: String,
    },
}

impl Source {
    /// Canonical spelling: the exact form `parse_source` accepts for this value.
    pub fn identity(&self) -> String {
        match self {
            Self::Official => "official".to_string(),
            Self::Github { repo, git_ref } => match git_ref {
                Some(git_ref) => format!("github:{repo}@{git_ref}"),
                None => format!("github:{repo}"),
            },
            Self::ClawHub { slug } => format!("clawhub:{slug}"),
            Self::SkillsSh { slug } => format!("skillssh:{slug}"),
            Self::Custom { url } => url.clone(),
        }
    }

    /// Trust a freshly parsed entry starts at. The official catalog is curated; a GitHub
    /// repository is pinned to a fetched ref and content-hashed (`verified`); the community
    /// catalogs and arbitrary URLs are `unknown` until a scan vouches for them.
    pub fn default_trust(&self) -> TrustLevel {
        match self {
            Self::Official => TrustLevel::Official,
            Self::Github { .. } => TrustLevel::Verified,
            Self::ClawHub { .. } | Self::SkillsSh { .. } | Self::Custom { .. } => {
                TrustLevel::Unknown
            }
        }
    }

    /// Human-facing immutable-source URL recorded in provenance, when the source has one.
    pub fn upstream(&self) -> Option<String> {
        match self {
            Self::Official => None,
            Self::Github { repo, .. } => Some(format!("https://github.com/{repo}")),
            Self::ClawHub { slug } => Some(format!("https://clawhub.ai/skills/{slug}")),
            Self::SkillsSh { slug } => Some(format!("https://skills.sh/{slug}")),
            Self::Custom { url } => Some(url.clone()),
        }
    }

    /// Revision the bundle is pinned to: the explicit git ref, the catalog's `latest`, or the
    /// URL itself.
    pub fn resolved_ref(&self) -> String {
        match self {
            Self::Official => "pinned".to_string(),
            Self::Github { git_ref, .. } => git_ref.clone().unwrap_or_else(|| "HEAD".to_string()),
            Self::ClawHub { .. } => "latest".to_string(),
            Self::SkillsSh { .. } => "HEAD".to_string(),
            Self::Custom { url } => url.clone(),
        }
    }

    /// Registry adapter id recorded in the lock (`official`, `github`, ...).
    pub fn source_id(&self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::Github { .. } => "github",
            Self::ClawHub { .. } => "clawhub",
            Self::SkillsSh { .. } => "skills-sh",
            Self::Custom { .. } => "url",
        }
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.identity())
    }
}

/// How much the hub vouches for a skill's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustLevel {
    /// Shipped/curated by the project itself.
    Official,
    /// Third-party but pinned to a fetched revision and content hash.
    Verified,
    /// Community/arbitrary content: install only under an explicit policy.
    Unknown,
}

impl Display for TrustLevel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Official => "official",
            Self::Verified => "verified",
            Self::Unknown => "unknown",
        })
    }
}

/// One search result / install candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubEntry {
    pub name: String,
    pub source: Source,
    pub description: String,
    pub version: Option<String>,
    pub trust: TrustLevel,
}

impl HubEntry {
    /// Entry with trust derived from its source.
    pub fn new(name: impl Into<String>, source: Source, description: impl Into<String>) -> Self {
        let trust = source.default_trust();
        Self {
            name: name.into(),
            source,
            description: description.into(),
            version: None,
            trust,
        }
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    pub fn with_trust(mut self, trust: TrustLevel) -> Self {
        self.trust = trust;
        self
    }
}

/// What was installed and from where. This is the record the lock stores per skill name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub source: Source,
    pub resolved_ref: String,
    pub sha256: String,
    /// Unix epoch seconds.
    pub installed_at: i64,
    pub upstream: Option<String>,
    /// Upstream `.hub/lock.json` additions. Optional so v1 sidecars and locks decode unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_provenance: Option<serde_json::Value>,
}

/// Typed hub failures. Every refusal carries enough context to print a useful message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    /// A word that is not a source and not a URL.
    UnknownSource { raw: String },
    /// A recognised source prefix with an unusable payload.
    InvalidSource { raw: String, reason: String },
    /// A skill name that could escape or collide with the skills directory.
    InvalidSkillName { name: String },
    /// A catalog payload that does not have the expected shape.
    MalformedPayload { kind: &'static str, detail: String },
    /// The install target exists with a different (or no) provenance.
    DestinationConflict {
        target: PathBuf,
        existing: String,
        incoming: String,
    },
    /// Policy requires verification and the source is community/unknown.
    UnverifiedSource { name: String, trust: TrustLevel },
    /// No lock record for the skill.
    NotInstalled { name: String },
    /// The lock's recorded content hash differs from the planned bundle.
    HashMismatch {
        name: String,
        expected: String,
        found: String,
    },
    /// The lock records a different source for the same name.
    SourceMismatch {
        name: String,
        expected: String,
        found: String,
    },
    /// The plan's own digest does not match its contents (edited after planning).
    PlanTampered { name: String },
    /// The lock file could not be read/written.
    Io(String),
    /// The lock file's bytes were not a lock document.
    LockFormat(String),
}

impl Display for HubError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownSource { raw } => write!(
                f,
                "unrecognised skill source '{raw}': accepted forms are {ACCEPTED_SOURCE_FORMS}"
            ),
            Self::InvalidSource { raw, reason } => {
                write!(f, "invalid skill source '{raw}': {reason}")
            }
            Self::InvalidSkillName { name } => write!(
                f,
                "invalid skill name '{name}': use lowercase letters, digits, '-' and '_', \
                 starting with a letter"
            ),
            Self::MalformedPayload { kind, detail } => {
                write!(f, "malformed {kind} payload: {detail}")
            }
            Self::DestinationConflict {
                target,
                existing,
                incoming,
            } => write!(
                f,
                "refusing to overwrite {}: it was installed from {existing}, not {incoming}",
                target.display()
            ),
            Self::UnverifiedSource { name, trust } => write!(
                f,
                "refusing to install '{name}': verification is required and its trust level is {trust}"
            ),
            Self::NotInstalled { name } => write!(f, "'{name}' has no provenance record in the lock"),
            Self::HashMismatch {
                name,
                expected,
                found,
            } => write!(
                f,
                "hash mismatch for '{name}': lock records {expected}, plan expects {found}"
            ),
            Self::SourceMismatch {
                name,
                expected,
                found,
            } => write!(
                f,
                "source mismatch for '{name}': lock records {expected}, plan expects {found}"
            ),
            Self::PlanTampered { name } => {
                write!(f, "install plan for '{name}' was modified after planning")
            }
            Self::Io(detail) => write!(f, "skills hub I/O error: {detail}"),
            Self::LockFormat(detail) => write!(f, "invalid skill lock: {detail}"),
        }
    }
}

impl std::error::Error for HubError {}

/// Whether installation policy demands a verified source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationPolicy {
    /// `unknown` trust is refused (the default).
    RequireVerified,
    /// Community/unknown content may be installed (the caller made an explicit choice).
    AllowUnverified,
}

/// The plan for installing one entry into a profile's skills directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    pub entry: HubEntry,
    /// The profile skills directory the plan was made against (the target's parent).
    pub base_dir: PathBuf,
    /// `base_dir/<name>`.
    pub target: PathBuf,
    /// Bundle-relative files to write, root first.
    pub files: Vec<String>,
    /// In-memory bundle bytes keyed by bundle-relative path (empty for a metadata-only plan).
    pub bundle: BTreeMap<String, Vec<u8>>,
    /// Sum of `bundle` byte lengths.
    pub total_bytes: usize,
    pub provenance: Provenance,
    pub policy: VerificationPolicy,
}

impl InstallPlan {
    /// Where the provenance sidecar goes.
    pub fn sidecar_path(&self) -> PathBuf {
        self.target.join(PROVENANCE_FILE)
    }

    /// Switch the install policy after planning.
    pub fn with_policy(mut self, policy: VerificationPolicy) -> Self {
        self.policy = policy;
        self
    }
}

/// Parse a user-supplied source string.
pub fn parse_source(raw: &str) -> Result<Source, HubError> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if raw.is_empty() {
        return Err(HubError::UnknownSource {
            raw: raw.to_string(),
        });
    }
    if lower == "official" {
        return Ok(Source::Official);
    }
    if let Some(rest) = strip_prefix_ci(raw, "github:") {
        return parse_github(rest).map_err(|reason| unable(raw, reason));
    }
    if let Some(rest) = strip_prefix_ci(raw, "clawhub:") {
        let slug = validate_slug(rest, "clawhub slug")?;
        return Ok(Source::ClawHub { slug });
    }
    if let Some(rest) = strip_prefix_ci(raw, "skillssh:") {
        let slug = validate_slug(rest, "skillssh slug")?;
        return Ok(Source::SkillsSh { slug });
    }
    if lower.starts_with("https://") {
        return validate_url(raw)
            .map(|url| Source::Custom { url })
            .map_err(|reason| unable(raw, reason));
    }
    if lower.starts_with("http://") {
        return Err(unable(
            raw,
            "plain http URLs are refused; use an https:// URL",
        ));
    }
    Err(HubError::UnknownSource {
        raw: raw.to_string(),
    })
}

fn unable(raw: &str, reason: impl Into<String>) -> HubError {
    HubError::InvalidSource {
        raw: raw.to_string(),
        reason: reason.into(),
    }
}

fn strip_prefix_ci<'a>(raw: &'a str, prefix: &str) -> Option<&'a str> {
    let head = raw.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        raw.get(prefix.len()..)
    } else {
        None
    }
}

fn parse_github(rest: &str) -> Result<Source, String> {
    if rest.is_empty() {
        return Err("expected owner/repo after 'github:'".to_string());
    }
    let (repo, git_ref) = match rest.split_once('@') {
        Some((repo, git_ref)) => (repo, Some(git_ref)),
        None => (rest, None),
    };
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return Err("expected owner/repo (one or more non-empty path segments)".to_string());
    }
    for part in &parts {
        if *part == ".." || !is_safe_segment(part) {
            return Err(format!("unsafe repository segment '{part}'"));
        }
    }
    let git_ref = match git_ref {
        Some(git_ref) => {
            let git_ref = git_ref.trim();
            if git_ref.is_empty() {
                return Err("empty git ref after '@'".to_string());
            }
            for part in git_ref.split('/') {
                if part.is_empty() || part == "." || part == ".." || !is_safe_segment(part) {
                    return Err(format!("unsafe git ref '{git_ref}'"));
                }
            }
            Some(git_ref.to_string())
        }
        None => None,
    };
    Ok(Source::Github {
        repo: parts.join("/"),
        git_ref,
    })
}

fn validate_slug(raw: &str, field: &str) -> Result<String, HubError> {
    let slug = raw.trim();
    if slug.is_empty() {
        return Err(unable(raw, format!("empty {field}")));
    }
    let mut chars = slug.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_alphanumeric() => {}
        _ => return Err(unable(raw, format!("{field} must start alphanumerically"))),
    }
    for part in slug.split('/') {
        if part.is_empty() || part == "." || part == ".." || !is_safe_segment(part) {
            return Err(unable(raw, format!("unsafe {field}")));
        }
    }
    Ok(slug.to_string())
}

fn validate_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("URL contains whitespace or control characters".to_string());
    }
    let rest = &raw["https://".len()..];
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || host == "." || host == ".." || host.contains('@') {
        return Err("URL has no usable host".to_string());
    }
    Ok(raw.to_string())
}

/// The lock file lives at `<skills_dir>/.hub/lock.json`.
pub fn hub_lock_path(skills_dir: &Path) -> PathBuf {
    skills_dir.join(".hub").join("lock.json")
}

fn path_is_redirect(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

/// Resolve a lock-file `install_path` under `skills_dir` refusing traversal, symlink redirects,
/// escapes and the skills root itself.
pub fn resolve_lock_install_path(
    skills_dir: &Path,
    install_path: &str,
    skill_name: &str,
) -> Result<PathBuf, HubError> {
    let raw = if install_path.trim().is_empty() {
        skill_name
    } else {
        install_path
    };
    let normalized = crate::skills_sync::normalize_relative_path(raw)
        .map_err(|reason| HubError::Io(format!("Unsafe install path: {install_path}: {reason}")))?;
    let normalized = normalized.to_string_lossy().replace('\\', "/");
    if normalized.is_empty() || normalized == "." {
        return Err(HubError::Io(format!("Unsafe install path: {install_path}")));
    }
    let safe_name = validate_skill_name(skill_name)?;
    if normalized.split('/').next_back() != Some(safe_name.as_str()) {
        return Err(HubError::Io(format!("Unsafe install path: {install_path}")));
    }
    let root = std::fs::canonicalize(skills_dir)
        .map_err(|error| HubError::Io(format!("{}: {error}", skills_dir.display())))?;
    let mut target = skills_dir.to_path_buf();
    for part in normalized.split('/') {
        target.push(part);
        if path_is_redirect(&target) {
            return Err(HubError::Io(format!("Unsafe install path: {install_path}")));
        }
    }
    if let Ok(resolved) = std::fs::canonicalize(&target) {
        if resolved == root || !resolved.starts_with(&root) {
            return Err(HubError::Io(format!("Unsafe install path: {install_path}")));
        }
    }
    Ok(target)
}

fn category_skill_dirs(directory: &Path) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let has_skill = !crate::skills_sync::discover_bundled_skills(&path).is_empty()
            || path.join(SKILL_FILE).is_file();
        if has_skill {
            names.push(name);
        }
    }
    names.sort();
    names
}

/// Refuse installs that would overwrite a category bucket or nest inside another skill.
pub fn check_install_target(skills_dir: &Path, install_dir: &Path) -> Result<(), HubError> {
    let root = std::fs::canonicalize(skills_dir).unwrap_or_else(|_| skills_dir.to_path_buf());
    let mut ancestor = install_dir.parent();
    while let Some(dir) = ancestor {
        if dir == skills_dir || dir == root {
            break;
        }
        if dir.join(SKILL_FILE).is_file() {
            return Err(HubError::Io(format!(
                "Refusing to install into '{}': it is an existing skill directory, not a category.",
                dir.file_name().and_then(|n| n.to_str()).unwrap_or("")
            )));
        }
        ancestor = dir.parent();
    }
    if !install_dir.exists() {
        return Ok(());
    }
    if !install_dir.is_dir() {
        return Err(HubError::Io(format!(
            "Refusing to install: '{}' already exists and is not a directory.",
            install_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
        )));
    }
    if !install_dir.join(SKILL_FILE).exists() {
        let nested = category_skill_dirs(install_dir);
        if !nested.is_empty() {
            return Err(HubError::Io(format!(
                "Refusing to overwrite category directory '{}' which contains {} skill(s): {}.",
                install_dir.display(),
                nested.len(),
                nested.join(", ")
            )));
        }
    }
    Ok(())
}

/// Allowed component characters once path separators are split off. Keeps `..` impossible
/// even before the explicit component checks.
fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '@' | '+'))
}

pub fn validate_skill_name(name: &str) -> Result<String, HubError> {
    let name = name.trim();
    let mut chars = name.chars();
    let first_ok = matches!(chars.next(), Some(ch) if ch.is_ascii_lowercase());
    let rest_ok =
        chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_'));
    let reserved = name.is_empty() || RESTRICTED_NAMES.contains(&name);
    if !first_ok || !rest_ok || reserved || name.len() > 64 {
        return Err(HubError::InvalidSkillName {
            name: name.to_string(),
        });
    }
    Ok(name.to_string())
}

const RESTRICTED_NAMES: &[&str] = &["skill", "readme", "index", "unnamed-skill"];

/// Plan an install of `entry` into the profile skills directory `dest`.
///
/// The target is `dest/<name>` and the bundle root must contain `SKILL.md`. An existing target
/// is only writable when its provenance sidecar names the same source; anything else (a
/// different source, a hand-written directory, an unreadable sidecar) is refused rather than
/// silently overwritten.
pub fn plan_install(entry: &HubEntry, dest: &Path) -> Result<InstallPlan, HubError> {
    let name = validate_skill_name(&entry.name)?;
    let target = dest.join(&name);
    let files = vec![SKILL_FILE.to_string()];
    let provenance = Provenance {
        source: entry.source.clone(),
        resolved_ref: entry.source.resolved_ref(),
        sha256: plan_digest(entry, &files),
        installed_at: now_epoch(),
        upstream: entry.source.upstream(),
        identifier: None,
        trust_level: None,
        scan_verdict: None,
        content_hash: None,
        install_path: None,
        files: None,
        updated_at: None,
        metadata: None,
        scan_provenance: None,
    };

    if target.exists() {
        let existing = read_sidecar_identity(&target);
        let incoming = entry.source.identity();
        if existing.as_deref() != Some(incoming.as_str()) {
            return Err(HubError::DestinationConflict {
                target,
                existing: existing.unwrap_or_else(|| "<no provenance>".to_string()),
                incoming,
            });
        }
    }

    Ok(InstallPlan {
        entry: entry.clone(),
        base_dir: dest.to_path_buf(),
        target,
        files,
        bundle: BTreeMap::new(),
        total_bytes: 0,
        provenance,
        policy: VerificationPolicy::RequireVerified,
    })
}

/// Plan an install with the fetched bundle bytes attached. File names are validated and sorted;
/// the plan digest is the canonical content hash over the bundle so a tampered file list or byte
/// change is caught by [`verify_install`].
pub fn plan_install_bundle(
    entry: &HubEntry,
    dest: &Path,
    bundle: &BTreeMap<String, Vec<u8>>,
) -> Result<InstallPlan, HubError> {
    validate_skill_name(&entry.name)?;
    let mut normalized: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in bundle {
        let rel = crate::skills_sync::normalize_relative_path(path)
            .map_err(|reason| malformed("bundle", format!("{path}: {reason}")))?;
        let rel = rel.to_string_lossy().replace('\\', "/");
        normalized.insert(rel, bytes.clone());
    }
    if !normalized.contains_key(SKILL_FILE) {
        return Err(malformed(
            "bundle",
            format!("bundle has no {SKILL_FILE} at its root"),
        ));
    }
    let mut plan = plan_install(entry, dest)?;
    let files: Vec<String> = normalized.keys().cloned().collect();
    let content_hash = crate::skills_guard::bundle_content_hash(&normalized);
    plan.files = files.clone();
    plan.total_bytes = normalized.values().map(Vec::len).sum();
    plan.provenance.sha256 = content_hash.clone();
    plan.provenance.content_hash = Some(content_hash);
    plan.provenance.files = Some(files);
    plan.bundle = normalized;
    Ok(plan)
}

fn read_sidecar_identity(target: &Path) -> Option<String> {
    let bytes = std::fs::read(target.join(PROVENANCE_FILE)).ok()?;
    let provenance: Provenance = serde_json::from_slice(&bytes).ok()?;
    Some(provenance.source.identity())
}

/// Content digest of a planned bundle. Fetched bytes are hashed with [`sha256_hex`] and recorded
/// in `Provenance::sha256`; this planning digest covers the entry and the file list so a plan
/// cannot be edited between planning and verification.
fn plan_digest(entry: &HubEntry, files: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"hermes-skill-plan\0");
    hasher.update(entry.name.as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.source.identity().as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.version.as_deref().unwrap_or("-").as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.description.as_bytes());
    for file in files {
        hasher.update(b"\0");
        hasher.update(file.as_bytes());
    }
    hex_digest(hasher)
}

/// Hex SHA-256 of arbitrary bytes, for callers recording fetched bundle content.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_digest(hasher)
}

fn hex_digest(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn now_epoch() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(_) => 0,
    }
}

/// Verify a finished install against the lock, using the plan's policy.
pub fn verify_install(plan: &InstallPlan, lock: &SkillLock) -> Result<(), HubError> {
    verify_install_with_policy(plan, lock, plan.policy)
}

/// Verify with an explicit policy (the CLI's `--force` path passes `AllowUnverified`).
pub fn verify_install_with_policy(
    plan: &InstallPlan,
    lock: &SkillLock,
    policy: VerificationPolicy,
) -> Result<(), HubError> {
    let name = &plan.entry.name;
    if policy == VerificationPolicy::RequireVerified && plan.entry.trust == TrustLevel::Unknown {
        return Err(HubError::UnverifiedSource {
            name: name.clone(),
            trust: plan.entry.trust,
        });
    }

    let expected = if plan.bundle.is_empty() {
        plan_digest(&plan.entry, &plan.files)
    } else {
        crate::skills_guard::bundle_content_hash(&plan.bundle)
    };
    if plan.provenance.sha256 != expected {
        return Err(HubError::PlanTampered { name: name.clone() });
    }

    let recorded = lock
        .get(name)
        .ok_or_else(|| HubError::NotInstalled { name: name.clone() })?;
    if recorded.sha256 != plan.provenance.sha256 {
        return Err(HubError::HashMismatch {
            name: name.clone(),
            expected: recorded.sha256.clone(),
            found: plan.provenance.sha256.clone(),
        });
    }
    if recorded.source.identity() != plan.entry.source.identity() {
        return Err(HubError::SourceMismatch {
            name: name.clone(),
            expected: recorded.source.identity(),
            found: plan.entry.source.identity(),
        });
    }
    Ok(())
}

/// The hub's provenance lock: skill name -> where its bytes came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLock {
    /// Schema version; only 1 is understood.
    #[serde(default = "lock_version")]
    pub version: u32,
    #[serde(default)]
    pub installed: BTreeMap<String, Provenance>,
}

fn lock_version() -> u32 {
    1
}

impl Default for SkillLock {
    fn default() -> Self {
        Self::new()
    }
}

impl SkillLock {
    pub fn new() -> Self {
        Self {
            version: 1,
            installed: BTreeMap::new(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Provenance> {
        self.installed.get(name)
    }

    /// Record (or replace) a skill's provenance.
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        provenance: Provenance,
    ) -> Option<Provenance> {
        self.installed.insert(name.into(), provenance)
    }

    pub fn remove(&mut self, name: &str) -> Option<Provenance> {
        self.installed.remove(name)
    }

    pub fn len(&self) -> usize {
        self.installed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.installed.is_empty()
    }

    /// Serialise to the lock's JSON document (see the module note on TOML).
    pub fn to_json(&self) -> Result<String, HubError> {
        serde_json::to_string_pretty(self).map_err(|error| HubError::LockFormat(error.to_string()))
    }

    /// Parse a lock document, refusing unknown schema versions.
    pub fn from_json(raw: &str) -> Result<Self, HubError> {
        let lock: Self =
            serde_json::from_str(raw).map_err(|error| HubError::LockFormat(error.to_string()))?;
        if lock.version != 1 {
            return Err(HubError::LockFormat(format!(
                "unsupported lock version {}",
                lock.version
            )));
        }
        Ok(lock)
    }

    pub fn load(path: &Path) -> Result<Self, HubError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::from_json(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::new()),
            Err(error) => Err(HubError::Io(format!("{}: {error}", path.display()))),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), HubError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| HubError::Io(format!("{}: {error}", parent.display())))?;
        }
        let raw = self.to_json()?;
        std::fs::write(path, format!("{raw}\n"))
            .map_err(|error| HubError::Io(format!("{}: {error}", path.display())))
    }
}

/// Outcome of comparing one installed hub skill against its upstream bundle.
///
/// Port of `tools/skills_hub_install.py::check_for_skill_updates`' status vocabulary for the
/// offline official catalog. Every failure mode is an explicit status: an unreadable/unsafe lock
/// path is `InvalidInstall`, a missing install directory is `Orphaned`, and a source this
/// candidate cannot fetch is `Unavailable` — never `UpToDate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate {
        current_hash: String,
        latest_hash: String,
    },
    UpdateAvailable {
        current_hash: String,
        latest_hash: String,
    },
    Orphaned,
    InvalidInstall {
        reason: String,
    },
    Unavailable,
    Revoked {
        notice: String,
    },
}

impl UpdateStatus {
    /// Row label matching the oracle's `check_for_skill_updates` status strings.
    pub fn label(&self) -> &'static str {
        match self {
            Self::UpToDate { .. } => "up_to_date",
            Self::UpdateAvailable { .. } => "update_available",
            Self::Orphaned => "orphaned",
            Self::InvalidInstall { .. } => "invalid_install",
            Self::Unavailable => "unavailable",
            Self::Revoked { .. } => "revoked",
        }
    }

    pub fn is_update_available(&self) -> bool {
        matches!(self, Self::UpdateAvailable { .. })
    }
}

/// One row of the `hermes skills check` update report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubUpdateCheck {
    pub name: String,
    pub identifier: String,
    pub source: Source,
    pub status: UpdateStatus,
}

impl HubUpdateCheck {
    pub fn source_id(&self) -> &'static str {
        self.source.source_id()
    }
}

/// Check installed hub skills for upstream changes using a caller-supplied bundle fetcher.
///
/// Mirrors the oracle's fail-closed order: resolve the lock's install path first (unsafe paths
/// report `invalid_install`), skip fetching when the install directory is gone (`orphaned`), and
/// only then fetch from the source matching the lock record. A fetcher returning `None`
/// (`unavailable`) is never reported as up to date.
pub fn check_hub_updates<F>(
    lock: &SkillLock,
    skills_dir: &Path,
    name: Option<&str>,
    fetch: F,
) -> Vec<HubUpdateCheck>
where
    F: Fn(&str, &Provenance) -> Option<BTreeMap<String, Vec<u8>>>,
{
    let mut results = Vec::new();
    let home = skills_dir.parent().unwrap_or(skills_dir);
    let revocations = crate::skill_revocation::revocations(home);
    for (skill_name, entry) in &lock.installed {
        if name.is_some_and(|wanted| wanted != skill_name.as_str()) {
            continue;
        }
        let identifier = entry.identifier.clone().unwrap_or_default();
        if let Some(revoked) = crate::skill_revocation::match_installed(entry, &revocations) {
            results.push(HubUpdateCheck {
                name: skill_name.clone(),
                identifier,
                source: entry.source.clone(),
                status: UpdateStatus::Revoked {
                    notice: crate::skill_revocation::installed_notice(skill_name, &revoked),
                },
            });
            continue;
        }
        let install_rel = entry.install_path.clone().unwrap_or_default();
        let install_dir = match resolve_lock_install_path(skills_dir, &install_rel, skill_name) {
            Ok(path) => path,
            Err(error) => {
                results.push(HubUpdateCheck {
                    name: skill_name.clone(),
                    identifier,
                    source: entry.source.clone(),
                    status: UpdateStatus::InvalidInstall {
                        reason: error.to_string(),
                    },
                });
                continue;
            }
        };
        if !install_dir.is_dir() {
            results.push(HubUpdateCheck {
                name: skill_name.clone(),
                identifier,
                source: entry.source.clone(),
                status: UpdateStatus::Orphaned,
            });
            continue;
        }
        let Some(bundle) = fetch(&identifier, entry) else {
            results.push(HubUpdateCheck {
                name: skill_name.clone(),
                identifier,
                source: entry.source.clone(),
                status: UpdateStatus::Unavailable,
            });
            continue;
        };
        let current_hash = entry.content_hash.clone().unwrap_or_default();
        let latest_hash = crate::skills_guard::bundle_content_hash(&bundle);
        let status = if current_hash == latest_hash {
            UpdateStatus::UpToDate {
                current_hash,
                latest_hash,
            }
        } else {
            UpdateStatus::UpdateAvailable {
                current_hash,
                latest_hash,
            }
        };
        results.push(HubUpdateCheck {
            name: skill_name.clone(),
            identifier,
            source: entry.source.clone(),
            status,
        });
    }
    results
}

// ---------------------------------------------------------------------------
// Search-result shaping
// ---------------------------------------------------------------------------

/// Shape a GitHub repository-search payload into hub entries.
///
/// Accepts `{"items": [{...}]}` (the REST search envelope). Each item needs `full_name` (or
/// `owner.login` + `name`); `description`, `name`, `default_branch` and `version` are optional.
pub fn entries_from_github(payload: &str) -> Result<Vec<HubEntry>, HubError> {
    let root = parse_payload(payload, "github")?;
    let items = root
        .get("items")
        .ok_or_else(|| malformed("github", "missing 'items' array"))?;
    let items = items
        .as_array()
        .ok_or_else(|| malformed("github", "'items' is not an array"))?;

    let mut entries = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| malformed("github", format!("item {index} is not an object")))?;
        let repo = match object.get("full_name").and_then(|value| value.as_str()) {
            Some(full_name) => full_name.to_string(),
            None => {
                let owner = object
                    .get("owner")
                    .and_then(|owner| owner.get("login"))
                    .and_then(|login| login.as_str())
                    .ok_or_else(|| {
                        malformed(
                            "github",
                            format!("item {index} has no 'full_name' or owner login"),
                        )
                    })?;
                let name = object
                    .get("name")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| malformed("github", format!("item {index} has no 'name'")))?;
                format!("{owner}/{name}")
            }
        };
        let source = parse_github(&repo)
            .map_err(|reason| malformed("github", format!("item {index}: {reason}")))?;
        let description = optional_str(object.get("description"), "github", index)?;
        let display_name = object
            .get("name")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(&repo).to_string());
        let version = match optional_str(object.get("version"), "github", index)? {
            version if version.trim().is_empty() => None,
            version => Some(version),
        };
        let mut entry = HubEntry::new(display_name, source, description);
        entry.version = version;
        entries.push(entry);
    }
    Ok(entries)
}

/// Shape a ClawHub listing payload into hub entries.
///
/// Accepts `{"items": [...]}` or `{"skills": [...]}`. Items may be flat (`slug`,
/// `displayName`/`name`, `summary`/`description`, `latestVersion`) or wrapped
/// (`{"skill": {...}, "latestVersion": ..., "owner": ...}`), matching the two listing shapes the
/// oracle's adapter flattens.
pub fn entries_from_clawhub(payload: &str) -> Result<Vec<HubEntry>, HubError> {
    let root = parse_payload(payload, "clawhub")?;
    let items = root
        .get("items")
        .or_else(|| root.get("skills"))
        .ok_or_else(|| malformed("clawhub", "missing 'items'/'skills' array"))?;
    let items = items
        .as_array()
        .ok_or_else(|| malformed("clawhub", "'items'/'skills' is not an array"))?;

    let mut entries = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let outer = item
            .as_object()
            .ok_or_else(|| malformed("clawhub", format!("item {index} is not an object")))?;
        let inner = match outer.get("skill").and_then(|value| value.as_object()) {
            Some(inner) => inner,
            None => outer,
        };
        let slug = inner
            .get("slug")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|slug| !slug.is_empty())
            .ok_or_else(|| malformed("clawhub", format!("item {index} has no string 'slug'")))?;
        let name = inner
            .get("displayName")
            .or_else(|| inner.get("name"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| slug.to_string());
        let description = optional_str(
            inner.get("summary").or_else(|| inner.get("description")),
            "clawhub",
            index,
        )?;
        let version = clawhub_version(inner, outer, index)?;
        let mut entry = HubEntry::new(
            name,
            Source::ClawHub {
                slug: slug.to_string(),
            },
            description,
        );
        entry.version = version;
        entries.push(entry);
    }
    Ok(entries)
}

fn clawhub_version(
    inner: &serde_json::Map<String, serde_json::Value>,
    outer: &serde_json::Map<String, serde_json::Value>,
    index: usize,
) -> Result<Option<String>, HubError> {
    let raw = inner
        .get("latestVersion")
        .or_else(|| outer.get("latestVersion"))
        .or_else(|| inner.get("version"));
    let Some(value) = raw else {
        return Ok(None);
    };
    if let Some(version) = value.as_str() {
        return Ok(Some(version.to_string()));
    }
    if let Some(version) = value.get("version").and_then(|value| value.as_str()) {
        return Ok(Some(version.to_string()));
    }
    Err(malformed(
        "clawhub",
        format!("item {index} has a latestVersion that is neither a string nor a version object"),
    ))
}

/// Shape a skills.sh search payload into hub entries. Accepts `{"skills": [...]}`; items need an
/// `id` (or `source` + `skillId`) with at least `owner/repo/skill` segments.
pub fn entries_from_skillssh(payload: &str) -> Result<Vec<HubEntry>, HubError> {
    let root = parse_payload(payload, "skills.sh")?;
    let items = root
        .get("skills")
        .ok_or_else(|| malformed("skills.sh", "missing 'skills' array"))?;
    let items = items
        .as_array()
        .ok_or_else(|| malformed("skills.sh", "'skills' is not an array"))?;
    let mut entries = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| malformed("skills.sh", format!("item {index} is not an object")))?;
        let canonical = match object.get("id").and_then(|v| v.as_str()) {
            Some(id) if id.matches('/').count() >= 2 => id.trim().to_string(),
            _ => {
                let repo = object
                    .get("source")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        malformed(
                            "skills.sh",
                            format!("item {index} has no string 'id' or 'source'"),
                        )
                    })?;
                let skill_id = object
                    .get("skillId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        malformed("skills.sh", format!("item {index} has no string 'skillId'"))
                    })?;
                format!("{}/{}", repo.trim_matches('/'), skill_id.trim_matches('/'))
            }
        };
        let parts: Vec<&str> = canonical.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 3 {
            return Err(malformed(
                "skills.sh",
                format!("item {index}: canonical id '{canonical}' needs owner/repo/skill"),
            ));
        }
        let repo = format!("{}/{}", parts[0], parts[1]);
        let default_name = parts[parts.len() - 1];
        let name = object
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_name)
            .to_string();
        let description = match object.get("description").and_then(|v| v.as_str()) {
            Some(desc) if !desc.trim().is_empty() => desc.trim().to_string(),
            _ => {
                let installs = object
                    .get("installs")
                    .and_then(|v| v.as_i64())
                    .map(|n| format!(" · {} installs", format_thousands(n)))
                    .unwrap_or_default();
                format!("Indexed by skills.sh from {repo}{installs}")
            }
        };
        let mut entry = HubEntry::new(
            name,
            Source::SkillsSh {
                slug: canonical.clone(),
            },
            description,
        );
        entry.trust = entry.source.default_trust();
        entries.push(entry);
    }
    Ok(entries)
}

fn format_thousands(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

fn parse_payload(payload: &str, kind: &'static str) -> Result<serde_json::Value, HubError> {
    let root: serde_json::Value = serde_json::from_str(payload)
        .map_err(|error| malformed(kind, format!("invalid JSON: {error}")))?;
    if !root.is_object() {
        return Err(malformed(kind, "top level is not an object"));
    }
    Ok(root)
}

fn optional_str(
    value: Option<&serde_json::Value>,
    kind: &'static str,
    index: usize,
) -> Result<String, HubError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(malformed(
            kind,
            format!("item {index} has a non-string description/name field"),
        )),
    }
}

fn malformed(kind: &'static str, detail: impl Into<String>) -> HubError {
    HubError::MalformedPayload {
        kind,
        detail: detail.into(),
    }
}
