//! Read-only view of the Harness² improvement library on disk.
//!
//! The library layout is owned by [`zion_harness::library`]:
//!
//! ```text
//! root/<domain>/INDEX.md
//! root/<domain>/harnesses/<task-slug>/entry.json
//! root/<domain>/harnesses/<task-slug>/EXPERIENCE.md
//! root/<domain>/harnesses/<task-slug>/harness/<component path>
//! ```
//!
//! This module only *reads* it. Two rules:
//!
//! 1. The root is resolved once at startup from `ZION_HARNESS_ROOT`. No request
//!    input reaches it, so the endpoint cannot be pointed at another directory.
//!    Unset means the feature is off and the endpoint says so.
//! 2. A library that exists but is inconsistent (entries without an index, an
//!    unreadable `entry.json`) is reported as an error for that domain rather
//!    than being silently rendered as empty. An empty list is a claim.

use std::path::{Path, PathBuf};

use zion_harness::recursion::Lesson;

/// Domains reported at most. A library with more is truncated and says so.
const MAX_DOMAINS: usize = 40;
/// Entries reported per domain.
const MAX_ENTRIES_PER_DOMAIN: usize = 60;
/// Characters kept from `INDEX.md` for the preview.
const INDEX_PREVIEW_CHARS: usize = 1_500;
/// Component files counted per stored harness.
const MAX_COMPONENT_FILES: usize = 64;

/// One stored harness entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub slug: String,
    pub task_id: String,
    pub seq: u64,
    pub lesson_dimension: Option<String>,
    pub lesson_statement: Option<String>,
    pub lesson_source_task: Option<String>,
    /// Component files present in the stored harness, relative to `harness/`.
    pub components: Vec<String>,
    /// Always-on characters, when the always-on files are readable.
    pub always_on_chars: Option<usize>,
    pub has_experience: bool,
}

/// One domain in the library.
#[derive(Debug, Clone, PartialEq)]
pub struct Domain {
    pub name: String,
    pub dir: String,
    pub entries: Vec<Entry>,
    pub truncated: bool,
    /// `INDEX.md` text, clipped. `None` when the file is absent.
    pub index_preview: Option<String>,
    /// Set when the domain on disk is inconsistent. The domain is still listed so
    /// the operator sees the problem instead of a shorter, cleaner list.
    pub error: Option<String>,
}

/// The whole library, as read.
#[derive(Debug, Clone, PartialEq)]
pub struct Library {
    pub root: String,
    pub domains: Vec<Domain>,
    pub truncated: bool,
    pub total_entries: usize,
    pub total_lessons: usize,
}

/// Resolve the configured library root once, at startup.
///
/// Same contract as the graph root: canonicalised here so a configured path
/// cannot be walked back out of itself later, and `None` when unset or not a
/// directory.
pub fn resolve_root(configured: Option<&str>) -> Option<PathBuf> {
    let raw = configured?;
    if raw.trim().is_empty() {
        return None;
    }
    let canonical = PathBuf::from(raw).canonicalize().ok()?;
    if canonical.is_dir() {
        Some(canonical)
    } else {
        None
    }
}

#[derive(Debug, serde::Deserialize)]
struct EntryMeta {
    version: u32,
    task_id: String,
    seq: u64,
    #[serde(default)]
    lesson: Option<Lesson>,
}

/// Read the library under `root`.
///
/// Returns `None` when the root is not a readable directory, so the caller can
/// answer with an honest 404 rather than an empty library.
pub fn read(root: &Path) -> Option<Library> {
    if !root.is_dir() {
        return None;
    }
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut domains = Vec::new();
    let mut truncated = false;
    let mut total_entries = 0usize;
    let mut total_lessons = 0usize;

    let read_dir = match std::fs::read_dir(&canonical) {
        Ok(read) => read,
        Err(_) => return None,
    };
    let mut dirs: Vec<_> = read_dir.flatten().collect();
    dirs.sort_by_key(|entry| entry.file_name());

    for entry in dirs {
        if domains.len() >= MAX_DOMAINS {
            truncated = true;
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let domain = read_domain(&entry.path(), &name);
        total_entries += domain.entries.len();
        total_lessons += domain
            .entries
            .iter()
            .filter(|entry| entry.lesson_statement.is_some())
            .count();
        domains.push(domain);
    }

    Some(Library {
        root: canonical.display().to_string(),
        domains,
        truncated,
        total_entries,
        total_lessons,
    })
}

fn read_domain(path: &Path, name: &str) -> Domain {
    let index_path = path.join("INDEX.md");
    let mut error = None;
    let index_preview = match std::fs::read_to_string(&index_path) {
        Ok(text) => {
            if text.trim().is_empty() {
                error = Some("INDEX.md is empty".to_string());
                None
            } else if text.chars().count() > INDEX_PREVIEW_CHARS {
                Some(text.chars().take(INDEX_PREVIEW_CHARS).collect())
            } else {
                Some(text)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            error = Some(format!("INDEX.md is unreadable: {err}"));
            None
        }
    };

    let harnesses = path.join("harnesses");
    let mut entries = Vec::new();
    let mut truncated = false;
    if harnesses.is_dir() {
        let mut dirs: Vec<_> = match std::fs::read_dir(&harnesses) {
            Ok(read) => read.flatten().collect(),
            Err(err) => {
                if error.is_none() {
                    error = Some(format!("harnesses directory is unreadable: {err}"));
                }
                Vec::new()
            }
        };
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            if entries.len() >= MAX_ENTRIES_PER_DOMAIN {
                truncated = true;
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let slug = entry.file_name().to_string_lossy().to_string();
            if slug.starts_with('.') {
                continue;
            }
            match read_entry(&entry.path(), slug) {
                Ok(entry) => entries.push(entry),
                Err(message) => {
                    if error.is_none() {
                        error = Some(message);
                    }
                }
            }
        }
        // Newest sequence last: the library appends, so order by `seq` then slug.
        entries.sort_by(|left, right| {
            left.seq
                .cmp(&right.seq)
                .then_with(|| left.task_id.cmp(&right.task_id))
        });
    } else if index_preview.is_some() && error.is_none() {
        error = Some("INDEX.md exists but the harnesses directory does not".to_string());
    }

    Domain {
        name: name.to_string(),
        dir: path.display().to_string(),
        entries,
        truncated,
        index_preview,
        error,
    }
}

fn read_entry(path: &Path, slug: String) -> Result<Entry, String> {
    let meta_path = path.join("entry.json");
    let raw = std::fs::read_to_string(&meta_path)
        .map_err(|err| format!("{slug}/entry.json is unreadable: {err}"))?;
    let meta: EntryMeta = serde_json::from_str(&raw)
        .map_err(|err| format!("{slug}/entry.json does not parse: {err}"))?;
    if meta.version == 0 {
        return Err(format!("{slug}/entry.json has version 0"));
    }

    let harness_dir = path.join("harness");
    let mut components = Vec::new();
    if harness_dir.is_dir() {
        collect_components(&harness_dir, &harness_dir, &mut components);
    }
    components.sort();
    let always_on_chars = always_on_chars(&harness_dir);

    Ok(Entry {
        slug,
        task_id: meta.task_id,
        seq: meta.seq,
        lesson_dimension: meta.lesson.as_ref().map(|lesson| lesson.dimension.clone()),
        lesson_statement: meta.lesson.as_ref().map(|lesson| lesson.statement.clone()),
        lesson_source_task: meta
            .lesson
            .as_ref()
            .map(|lesson| lesson.source_task.clone()),
        components,
        always_on_chars,
        has_experience: path.join("EXPERIENCE.md").is_file(),
    })
}

fn collect_components(root: &Path, dir: &Path, out: &mut Vec<String>) {
    if out.len() >= MAX_COMPONENT_FILES {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_COMPONENT_FILES {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_components(root, &path, out);
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map(|rest| {
                rest.components()
                    .map(|component| component.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_else(|_| entry.file_name().to_string_lossy().to_string());
        out.push(relative);
    }
}

fn always_on_chars(harness_dir: &Path) -> Option<usize> {
    let surface = zion_harness::surface::opencode_like();
    let mut total = 0usize;
    let mut saw_any = false;
    for relative in surface.always_on {
        match std::fs::read_to_string(harness_dir.join(relative)) {
            Ok(text) => {
                saw_any = true;
                total += text.chars().count();
            }
            Err(_) => continue,
        }
    }
    if saw_any {
        Some(total)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_library(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("zion_lib_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let entry = root.join("deploy").join("harnesses").join("ship-it");
        std::fs::create_dir_all(entry.join("harness")).unwrap();
        std::fs::write(
            root.join("deploy").join("INDEX.md"),
            "# deploy\n\n- one entry\n",
        )
        .unwrap();
        std::fs::write(
            entry.join("entry.json"),
            serde_json::json!({
                "version": 1,
                "task_id": "ship-it",
                "seq": 1,
                "lesson": {
                    "dimension": "domain",
                    "statement": "read the changelog first",
                    "source_task": "ship-it"
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(entry.join("EXPERIENCE.md"), "# experience\n").unwrap();
        std::fs::write(
            entry.join("harness").join("systemprompt.md"),
            "You are careful.",
        )
        .unwrap();
        std::fs::create_dir_all(entry.join("harness").join("skills").join("deploy")).unwrap();
        std::fs::write(
            entry
                .join("harness")
                .join("skills")
                .join("deploy")
                .join("SKILL.md"),
            "---\nname: deploy\ndescription: ships\n---\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn reads_domains_entries_lessons_and_components() {
        let root = build_library("read");
        let library = read(&root).expect("library reads");
        assert_eq!(library.domains.len(), 1);
        let domain = &library.domains[0];
        assert_eq!(domain.name, "deploy");
        assert!(domain.error.is_none(), "{:?}", domain.error);
        assert!(domain
            .index_preview
            .as_deref()
            .unwrap()
            .contains("# deploy"));
        assert_eq!(domain.entries.len(), 1);
        let entry = &domain.entries[0];
        assert_eq!(entry.task_id, "ship-it");
        assert_eq!(entry.seq, 1);
        assert_eq!(entry.lesson_dimension.as_deref(), Some("domain"));
        assert_eq!(
            entry.lesson_statement.as_deref(),
            Some("read the changelog first")
        );
        assert!(entry.has_experience);
        assert!(entry.components.contains(&"systemprompt.md".to_string()));
        assert!(entry
            .components
            .contains(&"skills/deploy/SKILL.md".to_string()));
        assert_eq!(
            entry.always_on_chars,
            Some("You are careful.".chars().count())
        );
        assert_eq!(library.total_entries, 1);
        assert_eq!(library.total_lessons, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_entry_is_reported_not_hidden() {
        let root = build_library("broken");
        let entry = root.join("deploy").join("harnesses").join("ship-it");
        std::fs::write(entry.join("entry.json"), "{not json").unwrap();
        let library = read(&root).unwrap();
        let domain = &library.domains[0];
        assert!(domain.entries.is_empty());
        let error = domain.error.as_deref().unwrap_or_default();
        assert!(error.contains("entry.json"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_index_is_an_error_not_an_empty_domain() {
        let root = build_library("empty_index");
        std::fs::write(root.join("deploy").join("INDEX.md"), "   \n").unwrap();
        let library = read(&root).unwrap();
        assert_eq!(
            library.domains[0].error.as_deref(),
            Some("INDEX.md is empty")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_root_reads_as_none() {
        assert!(read(Path::new("definitely/not/here/xyzzy")).is_none());
        assert!(resolve_root(None).is_none());
        assert!(resolve_root(Some("")).is_none());
        assert!(resolve_root(Some("definitely/not/here")).is_none());
    }

    #[test]
    fn dot_directories_are_skipped() {
        let root = build_library("dots");
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        let library = read(&root).unwrap();
        assert!(library
            .domains
            .iter()
            .all(|domain| domain.name != ".hidden"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
