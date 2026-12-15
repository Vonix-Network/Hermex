//! Official optional-skill provenance: hub-lock backfill and restore, ported from
//! `tools/skills_sync_optional.py` (v1.0.4).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::skills_hub::{hub_lock_path, HubError, Provenance, SkillLock, Source};
use crate::skills_sync::{dir_hash, normalize_relative_path, read_skill_name};

const EXCLUDED_SKILL_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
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
    ".restore-backups",
];

const SKILL_SUPPORT_DIRS: &[&str] = &["references", "templates", "assets", "scripts"];

const RUNTIME_CACHE_DIRS: &[&str] = &["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];

fn is_skill_excluded(rel: &Path, root: &Path) -> bool {
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    if parts
        .iter()
        .any(|part| EXCLUDED_SKILL_DIRS.contains(&part.as_str()))
    {
        return true;
    }
    for idx in 1..parts.len().saturating_sub(1) {
        if SKILL_SUPPORT_DIRS.contains(&parts[idx].as_str()) {
            let mut prefix = root.to_path_buf();
            for part in &parts[..idx] {
                prefix.push(part);
            }
            if prefix.join("SKILL.md").exists() {
                return true;
            }
        }
    }
    false
}

/// Recursively collect every non-excluded `SKILL.md` under `root`, sorted.
pub fn iter_skill_mds(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_skill_mds(root, root, &mut out);
    out.sort();
    out
}

fn collect_skill_mds(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            if rel
                .components()
                .any(|c| matches!(c, Component::Normal(p) if EXCLUDED_SKILL_DIRS.contains(&p.to_string_lossy().as_ref())))
            {
                continue;
            }
            collect_skill_mds(root, &path, out);
        } else if meta.is_file() && entry.file_name() == "SKILL.md" {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            if !is_skill_excluded(rel, root) {
                out.push(path);
            }
        }
    }
}

fn is_runtime_cache(path: &Path, skill_dir: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(skill_dir) else {
        return false;
    };
    let parts: Vec<String> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    if parts
        .iter()
        .take(parts.len().saturating_sub(1))
        .any(|part| RUNTIME_CACHE_DIRS.contains(&part.as_str()))
    {
        return true;
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if RUNTIME_CACHE_DIRS.contains(&name) && path.is_dir() {
            return true;
        }
    }
    let suffix = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    (suffix == "pyc" || suffix == "pyo") && path.with_extension("py").is_file()
}

/// Package files relative to `skill_dir`, excluding generated runtime caches.
pub fn skill_file_list(skill_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect_files(skill_dir, skill_dir, &mut out);
    out.sort();
    out
}

fn collect_files(skill_dir: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || is_runtime_cache(&path, skill_dir) {
            continue;
        }
        if meta.is_dir() {
            collect_files(skill_dir, &path, out);
        } else if meta.is_file() {
            if let Ok(rel) = path.strip_prefix(skill_dir) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

fn safe_rel_install_path(path: &Path, base: &Path) -> Result<String, String> {
    let rel = path
        .strip_prefix(base)
        .map_err(|_| format!("Unsafe optional skill path: {}", path.display()))?;
    let normalized = normalize_relative_path(&rel.to_string_lossy())
        .map_err(|_| format!("Unsafe optional skill path: {}", path.display()))?;
    let value = normalized.to_string_lossy().replace('\\', "/");
    if value.is_empty() || value == "." {
        return Err(format!("Unsafe optional skill path: {}", path.display()));
    }
    Ok(value)
}

/// `(SKILL.md, skill dir, install path)` for every safe official optional skill.
pub fn iter_optional_skills(optional_dir: &Path) -> Vec<(PathBuf, PathBuf, String)> {
    let mut out = Vec::new();
    for skill_md in iter_skill_mds(optional_dir) {
        let src = skill_md
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| optional_dir.to_path_buf());
        if let Ok(install_path) = safe_rel_install_path(&src, optional_dir) {
            out.push((skill_md, src, install_path));
        }
    }
    out
}

/// Official optional skills keyed by both folder name and frontmatter name.
pub fn optional_skill_index(optional_dir: &Path) -> BTreeMap<String, (String, String, PathBuf)> {
    let mut index = BTreeMap::new();
    for (skill_md, src, install_path) in iter_optional_skills(optional_dir) {
        let folder = src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let value = (folder.clone(), install_path, src);
        let front = read_skill_name(&skill_md, &folder);
        index.insert(folder, value.clone());
        index.insert(front, value);
    }
    index
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse the hub lock, returning `None` when missing or unreadable (mirrors `_load_hub_lock`).
pub fn load_hub_lock_lenient(skills_dir: &Path) -> Option<SkillLock> {
    let raw = fs::read_to_string(hub_lock_path(skills_dir)).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    SkillLock::from_json(raw).ok()
}

/// Hub-lock install paths as normalized POSIX strings.
pub fn read_hub_install_paths(skills_dir: &Path) -> BTreeSet<String> {
    let Some(lock) = load_hub_lock_lenient(skills_dir) else {
        return BTreeSet::new();
    };
    lock.installed
        .values()
        .filter_map(|entry| entry.install_path.clone())
        .map(|path| path.trim_matches('/').to_string())
        .filter(|path| !path.is_empty())
        .collect()
}

fn index_installed_skill_dirs_by_name(skills_dir: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let root = fs::canonicalize(skills_dir).unwrap_or_else(|_| skills_dir.to_path_buf());
    let mut index: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for skill_md in iter_skill_mds(skills_dir) {
        let Some(parent) = skill_md.parent() else {
            continue;
        };
        let resolved = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if !resolved.starts_with(&root) {
            continue;
        }
        let name = parent
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        index.entry(name).or_default().push(parent.to_path_buf());
    }
    index
}

fn relocated_dest(
    src_name: &str,
    skills_dir: &Path,
    index: &BTreeMap<String, Vec<PathBuf>>,
) -> Option<(PathBuf, String)> {
    let candidates = index.get(src_name)?;
    if candidates.len() != 1 {
        return None;
    }
    let dest = candidates[0].clone();
    let install_path = safe_rel_install_path(&dest, skills_dir).ok()?;
    Some((dest, install_path))
}

/// Mark already-present official optional skills byte-identical to the repo source as hub-installed.
pub fn backfill_optional_provenance(
    skills_dir: &Path,
    optional_dir: &Path,
) -> Result<Vec<String>, HubError> {
    if !optional_dir.exists() {
        return Ok(Vec::new());
    }
    let lock_path = hub_lock_path(skills_dir);
    let mut lock = load_hub_lock_lenient(skills_dir).unwrap_or_else(SkillLock::new);
    let mut existing_paths: BTreeSet<String> = lock
        .installed
        .values()
        .filter_map(|entry| entry.install_path.clone())
        .collect();
    let mut backfilled = Vec::new();
    let mut dir_index: Option<BTreeMap<String, Vec<PathBuf>>> = None;
    for (_skill_md, src, mut install_path) in iter_optional_skills(optional_dir) {
        let lock_name = src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if lock_name.is_empty()
            || lock.installed.contains_key(&lock_name)
            || existing_paths.contains(&install_path)
        {
            continue;
        }
        let mut dest = skills_dir.join(&install_path);
        if !dest.is_dir() {
            if dir_index.is_none() {
                dir_index = Some(index_installed_skill_dirs_by_name(skills_dir));
            }
            let Some((found_dest, found_path)) =
                relocated_dest(&lock_name, skills_dir, dir_index.as_ref().unwrap())
            else {
                continue;
            };
            dest = found_dest;
            install_path = found_path;
        }
        if existing_paths.contains(&install_path) || dir_hash(&dest) != dir_hash(&src) {
            continue;
        }
        let content_hash =
            crate::skills_guard::content_hash(&dest).unwrap_or_else(|_| dir_hash(&dest));
        let timestamp = now_epoch();
        let provenance = Provenance {
            source: Source::Official,
            resolved_ref: "backfilled".to_string(),
            sha256: content_hash.clone(),
            installed_at: timestamp,
            upstream: None,
            identifier: Some(format!("official/{install_path}")),
            trust_level: Some("builtin".to_string()),
            scan_verdict: Some("backfilled".to_string()),
            content_hash: Some(content_hash),
            install_path: Some(install_path.clone()),
            files: Some(skill_file_list(&dest)),
            updated_at: Some(timestamp),
            metadata: Some(json!({"backfilled_from": "optional-skills"})),
            scan_provenance: None,
        };
        lock.insert(lock_name.clone(), provenance);
        existing_paths.insert(install_path);
        backfilled.push(lock_name);
    }
    if !backfilled.is_empty() {
        lock.save(&lock_path)?;
    }
    Ok(backfilled)
}

fn copy_dir_filtered(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    collect_and_copy(src, src, dest)
}

fn collect_and_copy(skill_root: &Path, dir: &Path, dest_root: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let from = entry.path();
        if is_runtime_cache(&from, skill_root) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&from) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = from
            .strip_prefix(skill_root)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path escape"))?;
        let to = dest_root.join(rel);
        if meta.is_dir() {
            fs::create_dir_all(&to)?;
            collect_and_copy(skill_root, &from, dest_root)?;
        } else {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn move_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_dir_filtered(src, dest)?;
            fs::remove_dir_all(src)
        }
    }
}

fn move_to_restore_backup(
    skills_dir: &Path,
    backup_root: &Path,
    path: &Path,
) -> Result<String, HubError> {
    let rel = path
        .strip_prefix(skills_dir)
        .map_err(|_| HubError::Io(format!("skill path escapes skills dir: {}", path.display())))?;
    let mut target = backup_root.join(rel);
    let mut suffix = 0u32;
    while target.exists() {
        suffix += 1;
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("skill");
        target = backup_root
            .join(rel)
            .with_file_name(format!("{name}-{suffix}"));
    }
    move_dir(path, &target).map_err(|e| HubError::Io(format!("{}: {e}", path.display())))?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// Result of `restore_official_optional_skill`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreResult {
    pub ok: bool,
    pub message: String,
    pub restored: Vec<String>,
    pub backfilled: Vec<String>,
    pub backed_up: Vec<String>,
    pub backup_dir: String,
}

/// Restore one or all official optional skills from repo source. `restore=false` only backfills
/// exact-match provenance; `restore=true` also backs up matching active copies and installs the
/// official source into its canonical path.
pub fn restore_official_optional_skill(
    skills_dir: &Path,
    optional_dir: &Path,
    name: &str,
    restore: bool,
) -> Result<RestoreResult, HubError> {
    let index = optional_skill_index(optional_dir);
    let targets: Vec<(String, String, PathBuf)> =
        if !index.is_empty() && (name == "all" || name == "*") {
            let mut unique: BTreeMap<String, (String, String, PathBuf)> = BTreeMap::new();
            for value in index.values() {
                unique.insert(value.1.clone(), value.clone());
            }
            let mut values: Vec<_> = unique.into_values().collect();
            values.sort_by(|a, b| a.1.cmp(&b.1));
            values
        } else if let Some(value) = index.get(name) {
            vec![value.clone()]
        } else {
            let message = if index.is_empty() {
                "No official optional skills directory found.".to_string()
            } else {
                format!("Official optional skill not found: {name}")
            };
            return Ok(RestoreResult {
                ok: false,
                message,
                restored: Vec::new(),
                backfilled: Vec::new(),
                backed_up: Vec::new(),
                backup_dir: String::new(),
            });
        };
    let mut restored = Vec::new();
    let mut backed_up = Vec::new();
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_root = skills_dir
        .join(".restore-backups")
        .join(format!("official-optional-{timestamp}"));
    if restore {
        for (folder_name, install_path, src) in &targets {
            let dest = skills_dir.join(install_path);
            let canonical_ok = dest.exists() && dir_hash(&dest) == dir_hash(src);
            let front_name = read_skill_name(&src.join("SKILL.md"), folder_name);
            let names = [folder_name.clone(), front_name];
            for md in iter_skill_mds(skills_dir) {
                let Some(match_dir) = md.parent() else {
                    continue;
                };
                if match_dir == dest || !match_dir.exists() {
                    continue;
                }
                let dir_name = match_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                let match_front = read_skill_name(&md, &dir_name);
                if dir_name == *folder_name || names.iter().any(|n| n == &match_front) {
                    backed_up.push(move_to_restore_backup(skills_dir, &backup_root, match_dir)?);
                }
            }
            if dest.exists() && !canonical_ok {
                backed_up.push(move_to_restore_backup(skills_dir, &backup_root, &dest)?);
            }
            if !dest.exists() {
                copy_dir_filtered(src, &dest)
                    .map_err(|e| HubError::Io(format!("{}: {e}", dest.display())))?;
                restored.push(folder_name.clone());
            }
        }
    }
    let backfilled = backfill_optional_provenance(skills_dir, optional_dir)?;
    Ok(RestoreResult {
        ok: true,
        message: "Official optional skill repair complete.".to_string(),
        restored,
        backfilled,
        backed_up: backed_up.clone(),
        backup_dir: if backed_up.is_empty() {
            String::new()
        } else {
            backup_root.to_string_lossy().to_string()
        },
    })
}
