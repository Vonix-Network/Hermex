//! Bundled skills sync and maintenance ops, ported from the v1.0.4 oracle's
//! `tools/skills_sync.py`, `tools/skills_sync_bundled_ops.py` and `tools/skill_usage.py`.
//! Includes a self-contained RFC 1321 MD5 because the crate has no `md5` dependency.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MANIFEST_FILE: &str = ".bundled_manifest";
/// Shipped reference paths per skill at its exact origin hash.
pub const REFERENCE_INVENTORY_FILE: &str = ".bundled_references.json";
pub const NO_BUNDLED_SKILLS_MARKER: &str = ".no-bundled-skills";
pub const CURATOR_SUPPRESSED_FILE: &str = ".curator_suppressed";
pub const ESSENTIAL_SKILLS: &[&str] = &["hermes-agent"];

const RUNTIME_CACHE_DIRS: &[&str] = &[
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".venv",
    "venv",
    ".git",
    "node_modules",
];

fn is_runtime_cache(rel: &Path, is_dir: bool) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_dir {
        return RUNTIME_CACHE_DIRS.contains(&name);
    }
    name.ends_with(".pyc")
        || name.ends_with(".pyo")
        || rel.components().any(|c| {
            c.as_os_str()
                .to_str()
                .map(|part| RUNTIME_CACHE_DIRS.contains(&part))
                .unwrap_or(false)
        })
}

/// RFC 1321 MD5 of `bytes`, returned as lowercase hex.
pub fn md5_hex(bytes: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut message = bytes.to_vec();
    let original_bits = (bytes.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&original_bits.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in message.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
    }
    out
}

fn walk_files(root: &Path, current: &Path, include_cache: bool, out: &mut Vec<(String, PathBuf)>) {
    let Ok(read) = fs::read_dir(current) else {
        return;
    };
    let mut entries: Vec<_> = read.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_dir = meta.file_type().is_dir();
        if !include_cache && is_runtime_cache(&rel, is_dir) {
            continue;
        }
        if is_dir {
            walk_files(root, &path, include_cache, out);
        } else if meta.file_type().is_file() {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

fn hash_dir(directory: &Path, include_runtime_cache: bool) -> String {
    let mut files = Vec::new();
    walk_files(directory, directory, include_runtime_cache, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut bytes = Vec::new();
    for (rel, path) in files {
        bytes.extend_from_slice(rel.as_bytes());
        if let Ok(content) = fs::read(&path) {
            bytes.extend_from_slice(&content);
        }
    }
    md5_hex(&bytes)
}

/// MD5 of package relative paths + content, excluding generated runtime state.
pub fn dir_hash(directory: &Path) -> String {
    hash_dir(directory, false)
}

/// Legacy hash including runtime cache entries, used to prove pre-filter origin matches.
pub fn dir_hash_with_runtime_cache(directory: &Path) -> String {
    hash_dir(directory, true)
}

/// Strict walk for an ownership proof with exclusions: an unreadable directory
/// is an error, never silently skipped.
fn strict_walk_files(
    root: &Path,
    current: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<()> {
    let read = fs::read_dir(current)?;
    let mut entries = Vec::new();
    for entry in read {
        entries.push(entry?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            strict_walk_files(root, &path, out)?;
        } else if meta.file_type().is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

fn strict_hash_dir(
    directory: &Path,
    include_runtime_cache: bool,
    excluded: &BTreeSet<PathBuf>,
) -> std::io::Result<String> {
    let mut files = Vec::new();
    strict_walk_files(directory, directory, &mut files)?;
    let mut selected: Vec<(String, PathBuf)> = files
        .into_iter()
        .filter(|(rel, _)| !excluded.contains(rel))
        .filter(|(rel, _)| include_runtime_cache || !is_runtime_cache(rel, false))
        .map(|(rel, path)| (rel.to_string_lossy().replace('\\', "/"), path))
        .collect();
    selected.sort_by(|a, b| a.0.cmp(&b.0));
    let mut bytes = Vec::new();
    for (rel, path) in selected {
        bytes.extend_from_slice(rel.as_bytes());
        bytes.extend_from_slice(&fs::read(&path)?);
    }
    Ok(md5_hex(&bytes))
}

fn dir_hash_excluded(
    directory: &Path,
    include_runtime_cache: bool,
    excluded: Option<&BTreeSet<PathBuf>>,
) -> String {
    match excluded {
        None => hash_dir(directory, include_runtime_cache),
        Some(excluded) => {
            strict_hash_dir(directory, include_runtime_cache, excluded).unwrap_or_default()
        } // a partial hash cannot prove ownership
    }
}

fn matches_origin_hash(
    directory: &Path,
    origin_hash: &str,
    user_hash: Option<&str>,
    excluded: Option<&BTreeSet<PathBuf>>,
) -> bool {
    if origin_hash.is_empty() {
        return false;
    }
    let current = if user_hash.is_none() || excluded.is_some() {
        dir_hash_excluded(directory, false, excluded)
    } else {
        user_hash.unwrap_or_default().to_string()
    };
    current == origin_hash || dir_hash_excluded(directory, true, excluded) == origin_hash
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceInventoryEntry {
    pub hash: String,
    pub paths: Vec<String>,
}

/// Read `.bundled_references.json` beside the manifest; malformed data is ignored.
pub fn read_reference_inventory(skills_dir: &Path) -> BTreeMap<String, ReferenceInventoryEntry> {
    let path = skills_dir.join(REFERENCE_INVENTORY_FILE);
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(text) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (name, value) in map {
        let Some(entry) = value.as_object() else {
            continue;
        };
        let Some(hash) = entry.get("hash").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(paths) = entry.get("paths").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let mut parsed = Vec::with_capacity(paths.len());
        let mut valid = true;
        for item in paths {
            match item.as_str() {
                Some(text) => parsed.push(text.to_string()),
                None => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            out.insert(
                name,
                ReferenceInventoryEntry {
                    hash: hash.to_string(),
                    paths: parsed,
                },
            );
        }
    }
    out
}

/// Write the reference inventory atomically (sorted keys, trailing newline).
pub fn write_reference_inventory(
    skills_dir: &Path,
    inventory: &BTreeMap<String, ReferenceInventoryEntry>,
) {
    let Ok(encoded) = serde_json::to_string(inventory) else {
        return;
    };
    let mut data = encoded;
    data.push('\n');
    if fs::create_dir_all(skills_dir).is_err() {
        return;
    }
    let target = skills_dir.join(REFERENCE_INVENTORY_FILE);
    let tmp = skills_dir.join(".bundled_references.json.tmp");
    if fs::write(&tmp, data.as_bytes()).is_err() {
        return;
    }
    if let Ok(meta) = fs::metadata(&target) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    if fs::rename(&tmp, &target).is_err() {
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        if fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn collect_reference_files(
    root: &Path,
    directory: &Path,
    out: &mut BTreeSet<PathBuf>,
) -> std::io::Result<()> {
    let read = match fs::read_dir(directory) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut entries = Vec::new();
    for entry in read {
        entries.push(entry?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let is_dir = fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if is_dir {
            if is_runtime_cache(&rel, true) {
                continue;
            }
            collect_reference_files(root, &path, out)?;
        } else if let Ok(meta) = fs::metadata(&path) {
            if meta.is_file() && !is_runtime_cache(&rel, false) {
                out.insert(rel);
            }
        }
    }
    Ok(())
}

/// Shipped reference paths relative to `directory`.
fn reference_paths(directory: &Path) -> std::io::Result<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    collect_reference_files(directory, &directory.join("references"), &mut out)?;
    Ok(out)
}

fn has_symlink(path: &Path) -> std::io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        return Ok(true);
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            if has_symlink(&entry?.path())? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Local additions for an update-clean package, or `None` when it must be kept.
///
/// A hash-bound inventory remembers shipped references even after upstream
/// removes them. Old installations can prove an exact origin after excluding
/// only paths absent from today's source; ambiguous histories stay protected.
fn local_reference_additions(
    directory: &Path,
    source: &Path,
    origin_hash: &str,
    inventory: Option<&ReferenceInventoryEntry>,
) -> Option<BTreeSet<PathBuf>> {
    let refs = directory.join("references");
    if has_symlink(&refs).ok()? {
        return None; // copying through links could read or overwrite outside the skill
    }
    let owned: BTreeSet<PathBuf> = if inventory.is_some_and(|entry| entry.hash == origin_hash) {
        inventory
            .map(|entry| entry.paths.iter().map(PathBuf::from).collect())
            .unwrap_or_default()
    } else {
        let empty = BTreeSet::new();
        if matches_origin_hash(directory, origin_hash, None, Some(&empty)) {
            return Some(empty); // pristine pre-inventory installs accept upstream deletions
        }
        reference_paths(source).ok()?
    };
    let additions: BTreeSet<PathBuf> = reference_paths(directory)
        .ok()?
        .difference(&owned)
        .cloned()
        .collect();
    for rel in &additions {
        let target = source.join(rel);
        if target.exists() || target.is_symlink() {
            return None; // file/file or file/directory collision
        }
        for parent in rel.ancestors().skip(1) {
            let ancestor = source.join(parent);
            if ancestor.is_file() || ancestor.is_symlink() {
                return None;
            }
        }
        let is_bytecode_cache = matches!(
            rel.extension().and_then(|ext| ext.to_str()),
            Some("pyc") | Some("pyo")
        );
        if is_bytecode_cache && source.join(rel.with_extension("py")).exists() {
            return None; // upstream's .py would reclassify this file as disposable cache
        }
    }
    if !matches_origin_hash(directory, origin_hash, None, Some(&additions)) {
        return None;
    }
    Some(additions)
}

fn reference_path_strings(skill_src: &Path) -> Vec<String> {
    let mut paths: Vec<String> = reference_paths(skill_src)
        .unwrap_or_default()
        .into_iter()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    paths.sort();
    paths
}

fn read_hub_install_paths(skills_dir: &Path) -> BTreeSet<String> {
    let path = skills_dir.join(".hub").join("lock.json");
    let Ok(bytes) = fs::read(path) else {
        return BTreeSet::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(serde_json::Value::Object(data)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return BTreeSet::new();
    };
    let Some(installed) = data.get("installed").and_then(serde_json::Value::as_object) else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    for entry in installed.values() {
        if let Some(install_path) = entry
            .as_object()
            .and_then(|object| object.get("install_path"))
            .and_then(serde_json::Value::as_str)
        {
            if !install_path.is_empty() {
                out.insert(install_path.trim_matches('/').to_string());
            }
        }
    }
    out
}

pub(crate) fn read_skill_name(skill_md: &Path, fallback: &str) -> String {
    let Ok(bytes) = fs::read(skill_md) else {
        return fallback.to_string();
    };
    let content = String::from_utf8_lossy(&bytes);
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let Some(rest) = content.strip_prefix("---") else {
        return fallback.to_string();
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let Some(end) = rest.find("\n---") else {
        return fallback.to_string();
    };
    let yaml = &rest[..end];
    if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(yaml) {
        if let Some(name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|v| v.as_str())
        {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    fallback.to_string()
}

fn excluded_skill_path(rel: &Path) -> bool {
    rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(|part| {
                matches!(
                    part,
                    "archive" | ".archive" | "__pycache__" | ".venv" | "venv" | "node_modules"
                )
            })
            .unwrap_or(false)
    })
}

/// `(skill_name, skill_dir)` for every non-excluded `SKILL.md` under `bundled_dir`.
pub fn discover_bundled_skills(bundled_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut mds = Vec::new();
    find_named(bundled_dir, "SKILL.md", &mut mds);
    let mut out = Vec::new();
    for md in mds {
        let rel = md.strip_prefix(bundled_dir).unwrap_or(&md);
        // The `skills/` root is allowed; category names are not excluded unless runtime cache.
        let check_rel: PathBuf = rel
            .to_string_lossy()
            .split('/')
            .skip(1)
            .collect::<PathBuf>();
        if excluded_skill_path(&check_rel) {
            continue;
        }
        let parent = md.parent().unwrap_or(bundled_dir).to_path_buf();
        let fallback = parent
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let name = read_skill_name(&md, &fallback);
        out.push((name, parent));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn find_named(root: &Path, name: &str, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = read.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if let Some(name_str) = path.file_name().and_then(|n| n.to_str()) {
                if RUNTIME_CACHE_DIRS.contains(&name_str) || name_str == ".archive" {
                    continue;
                }
            }
            find_named(&path, name, out);
        } else if meta.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(name) {
            out.push(path);
        }
    }
}

fn manifest_path(skills_dir: &Path) -> PathBuf {
    skills_dir.join(MANIFEST_FILE)
}

/// Read `{skill_name: origin_hash}`; v1 plain-name lines become empty hashes.
pub fn read_manifest(skills_dir: &Path) -> BTreeMap<String, String> {
    let bytes = match fs::read(manifest_path(skills_dir)) {
        Ok(bytes) => bytes,
        Err(_) => return BTreeMap::new(),
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((name, hash)) = line.split_once(':') {
            out.insert(name.trim().to_string(), hash.trim().to_string());
        } else {
            out.insert(line.to_string(), String::new());
        }
    }
    out
}

/// Atomic v2 manifest write (`name:hash` lines sorted by name).
pub fn write_manifest(skills_dir: &Path, entries: &BTreeMap<String, String>) -> Result<(), String> {
    fs::create_dir_all(skills_dir).map_err(|e| e.to_string())?;
    let mut data = String::new();
    for (name, hash) in entries {
        data.push_str(name);
        data.push(':');
        data.push_str(hash);
        data.push('\n');
    }
    let target = manifest_path(skills_dir);
    let tmp = skills_dir.join(".bundled_manifest.tmp");
    fs::write(&tmp, data.as_bytes()).map_err(|e| e.to_string())?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
    Ok(())
}

/// Curator-pruned bundled skill names (`.curator_suppressed`, `#` comments ignored).
pub fn read_suppressed_names(skills_dir: &Path) -> BTreeSet<String> {
    let path = skills_dir.join(CURATOR_SUPPRESSED_FILE);
    let Ok(bytes) = fs::read(path) else {
        return BTreeSet::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.is_empty() && !line.starts_with('#') {
            out.insert(line.to_string());
        }
    }
    out
}

/// Add/remove a name in `.curator_suppressed`; returns whether the file changed.
pub fn set_suppressed_name(skills_dir: &Path, name: &str, add: bool) -> Result<bool, String> {
    let mut names = read_suppressed_names(skills_dir);
    let changed = if add {
        names.insert(name.to_string())
    } else {
        names.remove(name)
    };
    if !changed {
        return Ok(false);
    }
    let text: String = names.iter().map(|n| format!("{n}\n")).collect();
    fs::write(skills_dir.join(CURATOR_SUPPRESSED_FILE), text).map_err(|e| e.to_string())?;
    Ok(true)
}

fn copy_file(src: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dest)?;
    Ok(())
}

fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    let mut files = Vec::new();
    walk_files(src, src, false, &mut files);
    for (rel, path) in files {
        copy_file(&path, &dest.join(rel))?;
    }
    // Ensure empty directories are preserved as Python copytree does.
    copy_empty_dirs(src, dest);
    Ok(())
}

fn copy_empty_dirs(src: &Path, dest: &Path) {
    let Ok(read) = fs::read_dir(src) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if RUNTIME_CACHE_DIRS.contains(&name) {
                    continue;
                }
            }
            let _ = fs::create_dir_all(dest.join(entry.file_name()));
            copy_empty_dirs(&path, &dest.join(entry.file_name()));
        }
    }
}

fn remove_dir_all_writable(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut perms = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o700);
    }
    #[cfg(not(unix))]
    {
        perms.set_readonly(false);
    }
    let _ = fs::set_permissions(path, perms);
    fn make_children_writable(dir: &Path) {
        if let Ok(read) = fs::read_dir(dir) {
            for entry in read.filter_map(|e| e.ok()) {
                let path = entry.path();
                if path.is_dir() {
                    make_children_writable(&path);
                    if let Ok(meta) = fs::metadata(&path) {
                        let mut perms = meta.permissions();
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            perms.set_mode(0o700);
                        }
                        #[cfg(not(unix))]
                        {
                            perms.set_readonly(false);
                        }
                        let _ = fs::set_permissions(&path, perms);
                    }
                }
            }
        }
    }
    make_children_writable(path);
    fs::remove_dir_all(path)
}

/// `dest.with_suffix(".bak")` as the oracle's pathlib defines it.
fn backup_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let backup = match name.rfind('.') {
        Some(index) if index > 0 => format!("{}.bak", &name[..index]),
        _ => format!("{name}.bak"),
    };
    dest.with_file_name(backup)
}

fn replace_skill_dir(
    skill_src: &Path,
    dest: &Path,
    local_references: &BTreeSet<PathBuf>,
) -> std::io::Result<()> {
    let backup = backup_path(dest);
    if fs::symlink_metadata(&backup).is_ok() {
        // It may hold the user's only copy of something: never delete it.
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists; move it aside to resume updates",
                backup.display()
            ),
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(dest, &backup)?;
    let copy_result = (|| -> std::io::Result<()> {
        // Copy additions first, before the package copy installs read-only modes.
        for rel in local_references {
            let target = dest.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(backup.join(rel), &target)?;
        }
        copy_dir(skill_src, dest)
    })();
    match copy_result {
        Ok(()) => {
            let _ = remove_dir_all_writable(&backup);
            Ok(())
        }
        Err(err) => {
            if backup.exists() {
                if dest.exists() {
                    let _ = remove_dir_all_writable(dest);
                }
                if !dest.exists() {
                    let _ = fs::rename(&backup, dest);
                }
            }
            Err(err)
        }
    }
}

fn recover_orphan_backup(dest: &Path) {
    let backup = backup_path(dest);
    if backup.exists() && !dest.exists() {
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::rename(&backup, dest);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncResult {
    pub copied: Vec<String>,
    pub updated: Vec<String>,
    pub skipped: usize,
    pub user_modified: Vec<String>,
    pub cleaned: Vec<String>,
    pub suppressed: Vec<String>,
    pub relocated: Vec<String>,
    pub total_bundled: usize,
    pub shadowed_by_external: Vec<String>,
    pub skipped_opt_out: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Upper bounds when the profile opted out; empty means use [`ESSENTIAL_SKILLS`].
    pub essential_skills: Option<Vec<String>>,
    /// Names supplied by `external_dirs`; local copies are not written.
    pub external_names: BTreeSet<String>,
}

/// Sync bundled skills from `bundled_dir` into `skills_dir` using `.bundled_manifest`.
/// The opt-out marker is read from `skills_dir`'s parent (`HERMES_HOME`).
pub fn sync_skills(bundled_dir: &Path, skills_dir: &Path) -> SyncResult {
    sync_skills_with_options(bundled_dir, skills_dir, &SyncOptions::default())
}

pub fn sync_skills_with_options(
    bundled_dir: &Path,
    skills_dir: &Path,
    options: &SyncOptions,
) -> SyncResult {
    let mut result = SyncResult::default();
    if !bundled_dir.exists() {
        return result;
    }
    let _ = fs::create_dir_all(skills_dir);
    let home = skills_dir.parent().unwrap_or(skills_dir);
    let essential_only = home.join(NO_BUNDLED_SKILLS_MARKER).exists();
    result.skipped_opt_out = essential_only;
    let essential: Vec<String> = options
        .essential_skills
        .clone()
        .unwrap_or_else(|| ESSENTIAL_SKILLS.iter().map(|s| s.to_string()).collect());
    let mut bundled = discover_bundled_skills(bundled_dir);
    if essential_only {
        bundled.retain(|(name, _)| essential.contains(name));
    }
    result.total_bundled = bundled.len();
    let suppressed = read_suppressed_names(skills_dir);
    let mut manifest = read_manifest(skills_dir);
    let mut reference_inventory = read_reference_inventory(skills_dir);

    let mut active_index: Option<BTreeMap<String, Vec<PathBuf>>> = None;
    let mut hub_paths: Option<BTreeSet<String>> = None;

    for (skill_name, skill_src) in &bundled {
        if suppressed.contains(skill_name) && !essential.contains(skill_name) {
            result.suppressed.push(skill_name.clone());
            continue;
        }
        let rel = skill_src.strip_prefix(bundled_dir).unwrap_or(skill_src);
        let dest = skills_dir.join(rel);
        let bundled_hash = dir_hash(skill_src);
        recover_orphan_backup(&dest);
        if !dest.exists() && manifest.contains_key(skill_name) {
            let origin_hash = manifest.get(skill_name).cloned().unwrap_or_default();
            if !origin_hash.is_empty() {
                let index = active_index.get_or_insert_with(|| build_active_index(skills_dir));
                let candidates = index.get(skill_name).cloned().unwrap_or_default();
                for candidate in candidates {
                    if candidate == dest || !candidate.is_dir() {
                        continue;
                    }
                    let rel_posix = candidate
                        .strip_prefix(skills_dir)
                        .unwrap_or(&candidate)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let hub = hub_paths.get_or_insert_with(|| read_hub_install_paths(skills_dir));
                    if hub.contains(&rel_posix) {
                        continue; // hub-owned skills are never moved by bundled sync
                    }
                    if local_reference_additions(
                        &candidate,
                        skill_src,
                        &origin_hash,
                        reference_inventory.get(skill_name),
                    )
                    .is_none()
                    {
                        continue;
                    }
                    if let Some(parent) = dest.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Ok(()) = fs::rename(&candidate, &dest) {
                        let old_rel = candidate
                            .strip_prefix(skills_dir)
                            .unwrap_or(&candidate)
                            .to_string_lossy()
                            .replace('\\', "/");
                        result.relocated.push(format!("{skill_name} ({old_rel})"));
                        if let Some(entries) = active_index.as_mut() {
                            entries.remove(skill_name);
                        }
                        break;
                    }
                }
            }
        }
        if options.external_names.contains(skill_name) {
            result.shadowed_by_external.push(skill_name.clone());
            result.skipped += 1;
            if dest.exists() && dir_hash(&dest) == bundled_hash {
                let _ = remove_dir_all_writable(&dest);
                manifest.remove(skill_name);
            }
        } else if !manifest.contains_key(skill_name) {
            if dest.exists() {
                result.skipped += 1;
                if dir_hash(&dest) == bundled_hash {
                    manifest.insert(skill_name.clone(), bundled_hash.clone());
                }
            } else if copy_dir(skill_src, &dest).is_ok() {
                result.copied.push(skill_name.clone());
                manifest.insert(skill_name.clone(), bundled_hash.clone());
            }
        } else if dest.exists() {
            let origin_hash = manifest.get(skill_name).cloned().unwrap_or_default();
            if !origin_hash.is_empty() && bundled_hash == origin_hash {
                result.skipped += 1;
            } else if origin_hash.is_empty() {
                let user_hash = dir_hash(&dest);
                manifest.insert(skill_name.clone(), user_hash);
                result.skipped += 1;
            } else {
                match local_reference_additions(
                    &dest,
                    skill_src,
                    &origin_hash,
                    reference_inventory.get(skill_name),
                ) {
                    None => result.user_modified.push(skill_name.clone()),
                    Some(additions) => {
                        if replace_skill_dir(skill_src, &dest, &additions).is_ok() {
                            manifest.insert(skill_name.clone(), bundled_hash.clone());
                            result.updated.push(skill_name.clone());
                        }
                    }
                }
            }
        } else {
            result.skipped += 1;
        }
        if manifest.get(skill_name).map(String::as_str) == Some(bundled_hash.as_str()) {
            // Source paths are known only for this exact baseline, never from a modified copy.
            reference_inventory.insert(
                skill_name.clone(),
                ReferenceInventoryEntry {
                    hash: bundled_hash,
                    paths: reference_path_strings(skill_src),
                },
            );
        }
    }

    if !essential_only {
        let bundled_names: BTreeSet<String> = bundled.iter().map(|(n, _)| n.clone()).collect();
        let removed: Vec<String> = manifest
            .keys()
            .filter(|name| !bundled_names.contains(*name))
            .cloned()
            .collect();
        if !removed.is_empty() {
            let mut present = BTreeSet::new();
            let mut mds = Vec::new();
            find_named(skills_dir, "SKILL.md", &mut mds);
            for md in mds {
                let rel = md.strip_prefix(skills_dir).unwrap_or(&md);
                if excluded_skill_path(rel) {
                    continue;
                }
                let fallback = md
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                present.insert(read_skill_name(&md, fallback));
            }
            let archive = skills_dir.join(".archive");
            if let Ok(read) = fs::read_dir(&archive) {
                for entry in read.filter_map(|e| e.ok()) {
                    if entry.path().is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            present.insert(name.to_string());
                        }
                    }
                }
            }
            for name in removed {
                if !present.contains(&name) {
                    manifest.remove(&name);
                    result.cleaned.push(name);
                }
            }
        }
    }

    // Category DESCRIPTION.md files.
    let mut descriptions = Vec::new();
    find_named(bundled_dir, "DESCRIPTION.md", &mut descriptions);
    for desc in descriptions {
        let rel = desc.strip_prefix(bundled_dir).unwrap_or(&desc);
        let dest = skills_dir.join(rel);
        if essential_only {
            let parent = dest.parent().unwrap_or(skills_dir);
            let allowed = bundled.iter().any(|(_, src)| {
                let d = skills_dir.join(src.strip_prefix(bundled_dir).unwrap_or(src));
                d.parent() == Some(parent)
            });
            if !allowed {
                continue;
            }
        }
        if !dest.exists() {
            let _ = copy_file(&desc, &dest);
        }
    }
    reference_inventory.retain(|name, _| manifest.contains_key(name));
    write_reference_inventory(skills_dir, &reference_inventory);
    let _ = write_manifest(skills_dir, &manifest);
    result
}

fn build_active_index(skills_dir: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let mut mds = Vec::new();
    find_named(skills_dir, "SKILL.md", &mut mds);
    let mut index: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for md in mds {
        let rel = md.strip_prefix(skills_dir).unwrap_or(&md);
        if excluded_skill_path(rel) {
            continue;
        }
        let parent = md.parent().unwrap_or(skills_dir).to_path_buf();
        let fallback = parent
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let name = read_skill_name(&md, &fallback);
        index.entry(name).or_default().push(parent);
    }
    index
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetResult {
    pub ok: bool,
    pub action: String,
    pub message: String,
    pub synced: Option<SyncResult>,
}

fn fail_reset(action: &str, message: String) -> ResetResult {
    ResetResult {
        ok: false,
        action: action.to_string(),
        message,
        synced: None,
    }
}

/// Reset a bundled skill's manifest entry; `restore` also deletes the user copy before syncing.
pub fn reset_bundled_skill(
    name: &str,
    skills_dir: &Path,
    bundled_dir: &Path,
    restore: bool,
) -> ResetResult {
    let mut manifest = read_manifest(skills_dir);
    let bundled: BTreeMap<String, PathBuf> =
        discover_bundled_skills(bundled_dir).into_iter().collect();
    let in_manifest = manifest.contains_key(name);
    let is_bundled = bundled.contains_key(name);
    if !in_manifest && !is_bundled {
        return fail_reset(
            "not_in_manifest",
            format!("'{name}' is not a tracked bundled skill. Nothing to reset."),
        );
    }
    let mut deleted_user_copy = false;
    if restore {
        let Some(src) = bundled.get(name) else {
            return fail_reset(
                "bundled_missing",
                format!(
                    "'{name}' has no bundled source — manifest entry preserved but cannot restore from bundled (skill was removed upstream)."
                ),
            );
        };
        let rel = src.strip_prefix(bundled_dir).unwrap_or(src);
        let dest = skills_dir.join(rel);
        if dest.exists() {
            deleted_user_copy = true;
            if let Err(err) = remove_dir_all_writable(&dest) {
                return fail_reset(
                    "not_reset",
                    format!(
                        "Could not delete user copy at {}: {err}. Manifest entry preserved — nothing was changed.",
                        dest.display()
                    ),
                );
            }
        }
    }
    if in_manifest {
        manifest.remove(name);
        let _ = write_manifest(skills_dir, &manifest);
    }
    let synced = sync_skills(bundled_dir, skills_dir);
    let (action, message) = if !restore {
        (
            "manifest_cleared",
            format!(
                "Cleared manifest entry for '{name}'. Future `hermes update` runs will re-baseline against your current copy and accept upstream changes."
            ),
        )
    } else if deleted_user_copy {
        (
            "restored",
            format!("Restored '{name}' from bundled source."),
        )
    } else {
        (
            "restored",
            format!("Restored '{name}' (no prior user copy, re-copied from bundled)."),
        )
    };
    ResetResult {
        ok: true,
        action: action.to_string(),
        message,
        synced: Some(synced),
    }
}

const OWN_REPO_PREFIXES: &[&str] = &[
    "nousresearch/hermes-agent/skills/",
    "skills-sh/nousresearch/hermes-agent/",
];

/// Bundled skill name an install identifier means, else `None`.
pub fn bundled_skill_for_install(identifier: &str, bundled_dir: &Path) -> Option<String> {
    let ident = identifier.trim().trim_matches('/');
    let lowered = ident.to_ascii_lowercase();
    if ident.contains('/')
        && !OWN_REPO_PREFIXES
            .iter()
            .any(|prefix| lowered.starts_with(prefix))
    {
        return None;
    }
    let name = ident.rsplit('/').next()?;
    if discover_bundled_skills(bundled_dir)
        .iter()
        .any(|(n, _)| n == name)
    {
        Some(name.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnsureResult {
    pub ok: bool,
    pub action: String,
    pub path: Option<PathBuf>,
    pub message: String,
}

/// Make bundled `name` active. `hub_installed` names are never overwritten.
pub fn ensure_bundled_skill(
    name: &str,
    skills_dir: &Path,
    bundled_dir: &Path,
    hub_installed: bool,
) -> EnsureResult {
    let bundled: BTreeMap<String, PathBuf> =
        discover_bundled_skills(bundled_dir).into_iter().collect();
    let Some(src) = bundled.get(name) else {
        return EnsureResult {
            ok: false,
            action: "bundled_missing".to_string(),
            path: None,
            message: format!("'{name}' is not a bundled skill."),
        };
    };
    let rel = src.strip_prefix(bundled_dir).unwrap_or(src);
    let dest = skills_dir.join(rel);
    if hub_installed {
        return EnsureResult {
            ok: true,
            action: "hub_shadowed".to_string(),
            path: None,
            message: format!(
                "'{name}' is a built-in skill, but a skill installed from the hub uses the same name and shadows it. To get the built-in back: `hermes skills uninstall {name}`, then `hermes skills install {name}`."
            ),
        };
    }
    let mut active: Option<PathBuf> = None;
    let mut mds = Vec::new();
    find_named(skills_dir, "SKILL.md", &mut mds);
    for md in mds {
        let rel = md.strip_prefix(skills_dir).unwrap_or(&md);
        if excluded_skill_path(rel) {
            continue;
        }
        let fallback = md
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if read_skill_name(&md, fallback) == name {
            active = md.parent().map(Path::to_path_buf);
            break;
        }
    }
    if active.is_none() && dest.join("SKILL.md").is_file() {
        active = Some(dest.clone());
    }
    if let Some(path) = active {
        return EnsureResult {
            ok: true,
            action: "present".to_string(),
            path: Some(path),
            message: String::new(),
        };
    }
    let skill_md = dest.join("SKILL.md");
    if skill_md.exists() {
        return EnsureResult {
            ok: false,
            action: "not_restored".to_string(),
            path: Some(dest),
            message: format!(
                "Could not copy the built-in skill '{name}': the directory holds a different skill's SKILL.md"
            ),
        };
    }
    let mut has_symlink = false;
    fn check_links(dir: &Path, found: &mut bool) {
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        for entry in read.filter_map(|e| e.ok()) {
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.file_type().is_symlink() {
                    *found = true;
                } else if meta.is_dir() {
                    check_links(&path, found);
                }
            }
        }
    }
    if dest.exists() {
        check_links(&dest, &mut has_symlink);
    }
    if has_symlink {
        return EnsureResult {
            ok: false,
            action: "not_restored".to_string(),
            path: Some(dest.clone()),
            message: format!(
                "Could not copy the built-in skill '{name}' to {}: the leftover directory contains a symlink or junction",
                dest.display()
            ),
        };
    }
    // Fill missing files only; existing user files win.
    let mut files = Vec::new();
    walk_files(src, src, false, &mut files);
    for (rel, path) in files {
        let target = dest.join(rel);
        if !target.exists() {
            if let Err(err) = copy_file(&path, &target) {
                return EnsureResult {
                    ok: false,
                    action: "not_restored".to_string(),
                    path: Some(dest.clone()),
                    message: format!(
                        "Could not copy the built-in skill '{name}' to {}: {err}",
                        dest.display()
                    ),
                };
            }
        }
    }
    let mut manifest = read_manifest(skills_dir);
    manifest.insert(name.to_string(), dir_hash(src));
    let _ = write_manifest(skills_dir, &manifest);
    let _ = set_suppressed_name(skills_dir, name, false);
    EnsureResult {
        ok: true,
        action: "restored".to_string(),
        path: Some(dest),
        message: String::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModifiedBundledSkill {
    pub name: String,
    pub dest: PathBuf,
    pub bundled_src: PathBuf,
}

/// Bundled skills kept because the user edited them.
pub fn list_user_modified_bundled_skills(
    skills_dir: &Path,
    bundled_dir: &Path,
) -> Vec<ModifiedBundledSkill> {
    let manifest = read_manifest(skills_dir);
    if manifest.is_empty() {
        return Vec::new();
    }
    let inventory = read_reference_inventory(skills_dir);
    let mut out = Vec::new();
    for (name, src) in discover_bundled_skills(bundled_dir) {
        let Some(origin_hash) = manifest.get(&name).filter(|h| !h.is_empty()) else {
            continue;
        };
        let rel = src.strip_prefix(bundled_dir).unwrap_or(&src);
        let dest = skills_dir.join(rel);
        if dest.exists()
            && local_reference_additions(&dest, &src, origin_hash, inventory.get(&name)).is_none()
        {
            out.push(ModifiedBundledSkill {
                name,
                dest,
                bundled_src: src,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    /// `modified` | `added` | `removed` | `binary`
    pub status: String,
    pub diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResult {
    pub ok: bool,
    pub name: String,
    pub found: bool,
    pub modified: bool,
    pub message: String,
    pub diffs: Vec<DiffEntry>,
}

fn skill_file_list(root: &Path) -> BTreeSet<String> {
    let mut files = Vec::new();
    walk_files(root, root, false, &mut files);
    files.into_iter().map(|(rel, _)| rel).collect()
}

fn unified_diff(stock: &str, user: &str, rel: &str) -> String {
    let stock_lines: Vec<&str> = stock.lines().collect();
    let user_lines: Vec<&str> = user.lines().collect();
    let mut out = String::new();
    out.push_str(&format!("--- stock/{rel}\n+++ yours/{rel}\n"));
    let max = stock_lines.len().max(user_lines.len());
    let mut in_hunk = false;
    for idx in 0..max {
        let a = stock_lines.get(idx).copied();
        let b = user_lines.get(idx).copied();
        if a == b {
            if in_hunk {
                out.push('\n');
                in_hunk = false;
            }
            continue;
        }
        if !in_hunk {
            let start = idx + 1;
            out.push_str(&format!(
                "@@ -{start},{} +{start},{} @@\n",
                stock_lines.len().saturating_sub(idx),
                user_lines.len().saturating_sub(idx)
            ));
            in_hunk = true;
        }
        if let Some(line) = a {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        if let Some(line) = b {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Diff the user's copy of a bundled skill against stock.
pub fn diff_bundled_skill(name: &str, skills_dir: &Path, bundled_dir: &Path) -> DiffResult {
    let fail = |found: bool, message: String| DiffResult {
        ok: false,
        name: name.to_string(),
        found,
        modified: false,
        message,
        diffs: Vec::new(),
    };
    let bundled: BTreeMap<String, PathBuf> =
        discover_bundled_skills(bundled_dir).into_iter().collect();
    let Some(src) = bundled.get(name) else {
        return fail(
            false,
            format!(
                "'{name}' is not a tracked bundled skill (no stock version to diff against). Hub-installed skills use `hermes skills inspect`."
            ),
        );
    };
    let rel = src.strip_prefix(bundled_dir).unwrap_or(src);
    let dest = skills_dir.join(rel);
    if !dest.exists() {
        return fail(
            true,
            format!("No local copy of '{name}' found at {}.", dest.display()),
        );
    }
    let user_files = skill_file_list(&dest);
    let stock_files = skill_file_list(src);
    let all: BTreeSet<String> = user_files.union(&stock_files).cloned().collect();
    let mut diffs = Vec::new();
    for rel_path in all {
        let in_stock = stock_files.contains(&rel_path);
        let in_user = user_files.contains(&rel_path);
        if !in_stock {
            diffs.push(DiffEntry {
                path: rel_path.clone(),
                status: "added".to_string(),
                diff: format!("+ only in your copy: {rel_path}"),
            });
            continue;
        }
        if !in_user {
            diffs.push(DiffEntry {
                path: rel_path.clone(),
                status: "removed".to_string(),
                diff: format!("- only in stock: {rel_path}"),
            });
            continue;
        }
        let Ok(user_bytes) = fs::read(dest.join(&rel_path)) else {
            continue;
        };
        let Ok(stock_bytes) = fs::read(src.join(&rel_path)) else {
            continue;
        };
        let user_text = if user_bytes.contains(&0) {
            None
        } else {
            String::from_utf8(user_bytes.clone()).ok()
        };
        let stock_text = if stock_bytes.contains(&0) {
            None
        } else {
            String::from_utf8(stock_bytes.clone()).ok()
        };
        match (user_text, stock_text) {
            (Some(u), Some(s)) if u != s => diffs.push(DiffEntry {
                path: rel_path.clone(),
                status: "modified".to_string(),
                diff: unified_diff(&s, &u, &rel_path),
            }),
            (None, _) | (_, None) if user_bytes != stock_bytes => diffs.push(DiffEntry {
                path: rel_path.clone(),
                status: "binary".to_string(),
                diff: "<binary file differs>".to_string(),
            }),
            _ => {}
        }
    }
    let modified = !diffs.is_empty();
    let message = if modified {
        format!(
            "'{name}' differs from the stock version in {} file(s).",
            diffs.len()
        )
    } else {
        format!("'{name}' matches the stock version.")
    };
    DiffResult {
        ok: true,
        name: name.to_string(),
        found: true,
        modified,
        message,
        diffs,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptOutResult {
    pub ok: bool,
    pub changed: bool,
    pub marker: String,
    pub message: String,
}

/// Toggle `.no-bundled-skills` in `home`.
pub fn set_bundled_skills_opt_out(home: &Path, enabled: bool) -> OptOutResult {
    let marker = home.join(NO_BUNDLED_SKILLS_MARKER);
    let existed = marker.exists();
    let result = if enabled {
        fs::create_dir_all(home)
            .and_then(|_| {
                fs::write(
                    &marker,
                    "This profile opted out of bundled-skill seeding (`hermes skills opt-out`).\nDelete this file to re-enable sync on the next `hermes update`.\n",
                )
            })
            .map_err(|e| e.to_string())
    } else if existed {
        fs::remove_file(&marker).map_err(|e| e.to_string())
    } else {
        Ok(())
    };
    if let Err(err) = result {
        return OptOutResult {
            ok: false,
            changed: false,
            marker: marker.to_string_lossy().to_string(),
            message: format!(
                "Could not update opt-out marker at {}: {err}",
                marker.display()
            ),
        };
    }
    let changed = enabled != existed;
    let message = match (enabled, changed) {
        (true, true) => "Opted out of bundled skills. Future install / update / sync runs will not seed bundled skills into this profile.",
        (true, false) => "Already opted out — marker was already present.",
        (false, true) => "Opted back in. The next `hermes update` (or `hermes skills opt-in --sync`) will re-seed bundled skills.",
        (false, false) => "Not opted out — no marker to remove.",
    };
    OptOutResult {
        ok: true,
        changed,
        marker: marker.to_string_lossy().to_string(),
        message: message.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkipReason {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemovePristineResult {
    pub ok: bool,
    pub removed: Vec<String>,
    pub skipped: Vec<SkipReason>,
    pub dry_run: bool,
    pub message: String,
}

/// Delete manifest-tracked bundled skills byte-identical to their origin hash.
pub fn remove_pristine_bundled_skills(
    skills_dir: &Path,
    bundled_dir: &Path,
    dry_run: bool,
) -> RemovePristineResult {
    let mut manifest = read_manifest(skills_dir);
    let bundled: BTreeMap<String, PathBuf> =
        discover_bundled_skills(bundled_dir).into_iter().collect();
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    for (name, origin_hash) in manifest.clone() {
        let Some(src) = bundled.get(&name) else {
            skipped.push(SkipReason {
                name,
                reason: "no bundled source (removed upstream)".to_string(),
            });
            continue;
        };
        let rel = src.strip_prefix(bundled_dir).unwrap_or(src);
        let dest = skills_dir.join(rel);
        if !dest.exists() {
            if !dry_run {
                manifest.remove(&name);
            }
            continue;
        }
        if !matches_origin_hash(&dest, &origin_hash, None, None) {
            skipped.push(SkipReason {
                name,
                reason: "user-modified (kept)".to_string(),
            });
            continue;
        }
        if !dry_run {
            if let Err(err) = remove_dir_all_writable(&dest) {
                skipped.push(SkipReason {
                    name,
                    reason: format!("delete failed: {err}"),
                });
                continue;
            }
            manifest.remove(&name);
        }
        removed.push(name);
    }
    if !dry_run && !removed.is_empty() {
        let _ = write_manifest(skills_dir, &manifest);
    }
    let verb = if dry_run { "Would remove" } else { "Removed" };
    RemovePristineResult {
        ok: true,
        message: format!(
            "{verb} {} pristine bundled skill(s); kept {}.",
            removed.len(),
            skipped.len()
        ),
        removed,
        skipped,
        dry_run,
    }
}

/// Validate a bundle-relative path and return it normalized; rejects absolute paths, `..` and
/// Windows drive prefixes.
pub fn normalize_relative_path(raw: &str) -> Result<PathBuf, String> {
    let replaced = raw.replace('\\', "/");
    let path = Path::new(&replaced);
    if path.is_absolute() {
        return Err(format!("absolute path not allowed: {raw}"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path escapes bundle: {raw}"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("empty relative path: {raw}"));
    }
    Ok(out)
}
