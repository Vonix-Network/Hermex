//! The persistent improvement library: one directory per `(run, domain)`.
//!
//! Layout:
//!
//! ```text
//! root/<domain>/INDEX.md
//! root/<domain>/harnesses/<task-slug>/EXPERIENCE.md
//! root/<domain>/harnesses/<task-slug>/entry.json
//! root/<domain>/harnesses/<task-slug>/harness/<component path>
//! ```
//!
//! `root` is already the per-run root. [`crate::run_mark`] is the filesystem-safe
//! name a caller can use when choosing that root. A domain that contains a path
//! separator is stored under a slug, so a domain string cannot escape `root`.
//!
//! Writes go to a temp file in the destination directory and are renamed into
//! place. A tree that fails [`ComponentTree::validate`] is not written.
//!
//! [`Library::context_dir`] is the directory handed to an improver session. It is
//! `None` when this domain has no stored experience. The reference `context.build`
//! also copies rollouts through a benchmark adapter; this crate has no adapter,
//! so the portable piece is this directory.

use crate::atomic::atomic_write_str;
use crate::component::{Component, ComponentTree};
use crate::recursion::{ImprovementHarness, Lesson};
use crate::surface::SurfaceSpec;
use crate::ComponentId;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Component as PathComponent, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

pub use crate::runmark::slug;

const ENTRY_VERSION: u32 = 1;

/// Markers the reference refuses to store as evidence. A harness that carries
/// the grader's own output cannot be served to a later task.
const GRADER_VERDICT_MARKERS: &[&str] = &[
    "deterministic_eval_summary",
    "deterministic_eval_result",
    "judge_scope_and_deterministic_status",
    "Judge findings on the rendered result",
    "\"passed_count\"",
    "\"pass_rate\"",
    "\"test_pass_rate\"",
];

const SCAN_SUFFIXES: &[&str] = &[
    "md", "txt", "json", "csv", "tsv", "yaml", "yml", "html", "htm", "log", "py", "js", "sh",
    "xml", "ini", "toml", "patch", "diff",
];

/// One `(run, domain)` library.
#[derive(Debug, Clone)]
pub struct Library {
    pub root: PathBuf,
    pub domain: String,
    pub surface: SurfaceSpec,
    dir_name: String,
}

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("domain name {0:?} is empty or not a single filesystem component")]
    InvalidDomain(String),
    #[error("tree refused by surface: {0}")]
    InvalidTree(#[from] crate::TreeError),
    #[error("grader verdict would be stored as evidence: {0}")]
    GraderVerdict(String),
    #[error("unsafe component path '{0}'")]
    UnsafePath(String),
    #[error("missing index at {0} while harness entries exist")]
    MissingIndex(PathBuf),
    #[error("index at {0} is empty")]
    EmptyIndex(PathBuf),
    #[error("entry '{task_id}' is missing at {path}")]
    MissingEntry { task_id: String, path: PathBuf },
    #[error("entry '{task_id}' metadata is unreadable: {detail}")]
    EntryMeta { task_id: String, detail: String },
    #[error("entry '{task_id}' has a file off this surface: {path}")]
    OffSurface { task_id: String, path: String },
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EntryMeta {
    version: u32,
    task_id: String,
    seq: u64,
    lesson: Option<Lesson>,
}

impl Library {
    pub fn new(
        root: impl Into<PathBuf>,
        domain: impl Into<String>,
        surface: SurfaceSpec,
    ) -> Result<Self, LibraryError> {
        let domain = domain.into();
        let dir_name = domain_dirname(&domain)?;
        Ok(Self {
            root: root.into(),
            domain,
            surface,
            dir_name,
        })
    }

    fn domain_path(&self) -> PathBuf {
        self.root.join(&self.dir_name)
    }

    pub fn index_path(&self) -> PathBuf {
        self.domain_path().join("INDEX.md")
    }

    pub fn entry_dir(&self, task_id: &str) -> PathBuf {
        self.domain_path().join("harnesses").join(slug(task_id))
    }

    /// Whether `INDEX.md` is present. A missing file is `false`, not an error.
    pub fn exists(&self) -> bool {
        self.index_path().is_file()
    }

    /// Read `INDEX.md`.
    ///
    /// * `Ok(None)` — the domain has no index and no entries (nothing learned yet).
    /// * `Err(MissingIndex)` — entries exist but the index does not.
    /// * `Err(EmptyIndex)` — the index file exists and is empty.
    ///
    /// A missing index is never returned as an empty string.
    pub fn read_index(&self) -> Result<Option<String>, LibraryError> {
        let path = self.index_path();
        if !path.is_file() {
            if self.entry_count()? > 0 {
                return Err(LibraryError::MissingIndex(path));
            }
            return Ok(None);
        }
        let text = fs::read_to_string(&path)?;
        if text.is_empty() {
            return Err(LibraryError::EmptyIndex(path));
        }
        Ok(Some(text))
    }

    /// Directory handed to an improver session, or `None` when this domain is empty.
    ///
    /// Empty means there is no index, or the index exists and a successful listing
    /// finds no `EXPERIENCE.md`. A listing error while the index exists returns the
    /// directory: the domain is not known to be empty.
    pub fn context_dir(&self) -> Option<PathBuf> {
        if !self.exists() {
            return None;
        }
        let dir = self.domain_path();
        let entries = match fs::read_dir(dir.join("harnesses")) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
            Err(_) => return Some(dir),
        };
        let mut saw_error = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    saw_error = true;
                    continue;
                }
            };
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if entry.path().join("EXPERIENCE.md").is_file() {
                return Some(dir);
            }
        }
        if saw_error {
            Some(dir)
        } else {
            None
        }
    }

    fn has_entry(&self, task_id: &str) -> Result<bool, LibraryError> {
        let path = self.entry_dir(task_id).join("entry.json");
        match fs::metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Validate `tree`, then store it and rebuild `INDEX.md`.
    ///
    /// `lesson == None` still stores the harness. An invalid tree, an unsafe
    /// path, or a grader-verdict marker returns `Err` and leaves the previous
    /// index unchanged.
    pub fn append_entry(
        &self,
        task_id: &str,
        tree: &ComponentTree,
        lesson: Option<&Lesson>,
    ) -> Result<(), LibraryError> {
        if task_id.is_empty() {
            return Err(LibraryError::EntryMeta {
                task_id: task_id.to_string(),
                detail: "task id is empty".into(),
            });
        }
        let dir = self.domain_path();
        tree.validate(&self.surface)?;
        for (_id, component) in tree.iter() {
            safe_relative(&component.path)?;
            assert_tree_text_clean(&component.path, &component.content)?;
        }
        if let Some(lesson) = lesson {
            let blob = format!(
                "{}\n{}\n{}",
                lesson.dimension, lesson.statement, lesson.source_task
            );
            assert_tree_text_clean("lesson", &blob)?;
        }

        let existing = self.read_metas()?;
        let seq = existing
            .iter()
            .map(|meta| meta.seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let meta = EntryMeta {
            version: ENTRY_VERSION,
            task_id: task_id.to_string(),
            seq,
            lesson: lesson.cloned(),
        };
        let entry = self.entry_dir(task_id);
        let staging = staging_dir(&dir, task_id);
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        let publish = (|| -> Result<(), LibraryError> {
            write_entry_files(&staging, tree, &meta)?;
            let backup = swap_entry(&staging, &entry)?;
            let metas = self.read_metas()?;
            let index = render_index(&self.domain, &metas);
            atomic_write_str(&self.index_path(), &index)?;
            if let Some(backup) = backup {
                fs::remove_dir_all(&backup)?;
            }
            Ok(())
        })();
        if publish.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        publish
    }

    /// Rebuild the tree stored for `task_id`. A missing or off-surface file is an error.
    pub fn read_entry(&self, task_id: &str) -> Result<ComponentTree, LibraryError> {
        let entry = self.entry_dir(task_id);
        let meta_path = entry.join("entry.json");
        if !meta_path.is_file() {
            return Err(LibraryError::MissingEntry {
                task_id: task_id.to_string(),
                path: meta_path,
            });
        }
        let meta = read_meta(&meta_path)?;
        if meta.task_id != task_id {
            return Err(LibraryError::EntryMeta {
                task_id: task_id.to_string(),
                detail: format!("entry.json names '{}'", meta.task_id),
            });
        }
        let harness = entry.join("harness");
        if !harness.is_dir() {
            return Err(LibraryError::MissingEntry {
                task_id: task_id.to_string(),
                path: harness,
            });
        }
        let mut files = Vec::new();
        collect_files(&harness, &harness, &mut files)?;
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut grouped: std::collections::BTreeMap<ComponentId, Vec<Component>> =
            std::collections::BTreeMap::new();
        for (rel, path) in files {
            let id = self
                .surface
                .component_for(&rel)
                .ok_or_else(|| LibraryError::OffSurface {
                    task_id: task_id.to_string(),
                    path: rel.clone(),
                })?;
            let content = fs::read_to_string(&path)?;
            grouped
                .entry(id)
                .or_default()
                .push(Component { path: rel, content });
        }
        let mut tree = ComponentTree::new();
        for (id, components) in grouped {
            tree.set(id, components);
        }
        tree.validate(&self.surface)?;
        Ok(tree)
    }

    /// Lessons and task count stored in this domain, in append order.
    pub fn load_improvement_harness(&self) -> Result<ImprovementHarness, LibraryError> {
        let metas = match self.read_index()? {
            None => return Ok(ImprovementHarness::new()),
            Some(_) => self.read_metas()?,
        };
        let mut harness = ImprovementHarness::new();
        for meta in &metas {
            if let Some(lesson) = &meta.lesson {
                harness.learn(lesson.clone());
            }
            harness.note_task();
        }
        Ok(harness)
    }

    fn entry_count(&self) -> Result<usize, LibraryError> {
        Ok(self.read_metas()?.len())
    }

    fn read_metas(&self) -> Result<Vec<EntryMeta>, LibraryError> {
        let harnesses = self.domain_path().join("harnesses");
        if !harnesses.is_dir() {
            return Ok(Vec::new());
        }
        let mut metas = Vec::new();
        for entry in fs::read_dir(&harnesses)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let file_type = entry.file_type()?;
            if !file_type.is_dir() {
                return Err(LibraryError::EntryMeta {
                    task_id: name.into_owned(),
                    detail: "harnesses entry is not a directory".into(),
                });
            }
            let meta_path = entry.path().join("entry.json");
            if !meta_path.is_file() {
                return Err(LibraryError::EntryMeta {
                    task_id: name.into_owned(),
                    detail: format!("missing {}", meta_path.display()),
                });
            }
            metas.push(read_meta(&meta_path)?);
        }
        metas.sort_by(|left, right| {
            left.seq
                .cmp(&right.seq)
                .then(left.task_id.cmp(&right.task_id))
        });
        Ok(metas)
    }
}

impl ImprovementHarness {
    /// Store one adopted task in `library`, then mirror it into this harness.
    ///
    /// Disk is updated first. Memory changes only after the index publish succeeds.
    pub fn save_task(
        &mut self,
        library: &Library,
        task_id: &str,
        tree: &ComponentTree,
        lesson: Option<&Lesson>,
    ) -> Result<(), LibraryError> {
        let new_entry = !library.has_entry(task_id)?;
        library.append_entry(task_id, tree, lesson)?;
        self.lessons
            .retain(|existing| existing.source_task != task_id);
        if let Some(lesson) = lesson {
            self.learn(lesson.clone());
        }
        if new_entry {
            self.note_task();
        }
        Ok(())
    }
}

fn assert_tree_text_clean(rel: &str, body: &str) -> Result<(), LibraryError> {
    for marker in GRADER_VERDICT_MARKERS {
        if rel.contains(marker) {
            return Err(LibraryError::GraderVerdict(format!(
                "harness file {rel:?} has grader-verdict marker {marker:?} in its NAME"
            )));
        }
    }
    if !suffix_scanned(rel) {
        return Ok(());
    }
    for marker in GRADER_VERDICT_MARKERS {
        if let Some(offset) = body.find(marker) {
            return Err(LibraryError::GraderVerdict(format!(
                "harness file {rel:?} contains grader-verdict marker {marker:?} at offset {offset}"
            )));
        }
    }
    Ok(())
}

fn suffix_scanned(rel: &str) -> bool {
    match Path::new(rel).extension().and_then(|ext| ext.to_str()) {
        Some(ext) => SCAN_SUFFIXES.contains(&ext.to_ascii_lowercase().as_str()),
        None => true,
    }
}

/// One directory name for a domain. Separators are not preserved as path
/// separators. An empty name, `.`, `..`, or a Windows reserved device is refused.
pub fn domain_dirname(domain: &str) -> Result<String, LibraryError> {
    let trimmed = domain.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(LibraryError::InvalidDomain(domain.to_string()));
    }
    if !trimmed.contains('/') && !trimmed.contains('\\') {
        validate_component(trimmed).map_err(|_| LibraryError::InvalidDomain(domain.to_string()))?;
        return Ok(trimmed.to_string());
    }
    let slugged = slug(trimmed);
    validate_component(&slugged).map_err(|_| LibraryError::InvalidDomain(domain.to_string()))?;
    Ok(slugged)
}

fn validate_component(name: &str) -> Result<(), ()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        return Err(());
    }
    if name.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'
            )
    }) {
        return Err(());
    }
    let stem = name.split('.').next().unwrap_or(name);
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(());
    }
    Ok(())
}

fn safe_relative(path: &str) -> Result<(), LibraryError> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') || path.contains(':') {
        return Err(LibraryError::UnsafePath(path.to_string()));
    }
    let as_path = Path::new(path);
    if as_path.is_absolute() {
        return Err(LibraryError::UnsafePath(path.to_string()));
    }
    for component in as_path.components() {
        match component {
            PathComponent::Normal(_) => {}
            _ => return Err(LibraryError::UnsafePath(path.to_string())),
        }
    }
    Ok(())
}

fn staging_dir(domain_dir: &Path, task_id: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    domain_dir.join("harnesses").join(format!(
        ".{}-{}.{seq}.staging",
        slug(task_id),
        std::process::id()
    ))
}

fn write_entry_files(
    staging: &Path,
    tree: &ComponentTree,
    meta: &EntryMeta,
) -> Result<(), LibraryError> {
    let harness = staging.join("harness");
    fs::create_dir_all(&harness)?;
    for (_id, component) in tree.iter() {
        let dest = harness.join(&component.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_str(&dest, &component.content)?;
    }
    let meta_text = serde_json::to_string_pretty(meta).map_err(|err| LibraryError::EntryMeta {
        task_id: meta.task_id.clone(),
        detail: format!("serialize entry.json: {err}"),
    })?;
    atomic_write_str(&staging.join("entry.json"), &meta_text)?;
    atomic_write_str(
        &staging.join("EXPERIENCE.md"),
        &render_experience(meta, tree),
    )?;
    Ok(())
}

fn swap_entry(staging: &Path, entry: &Path) -> Result<Option<PathBuf>, LibraryError> {
    if let Some(parent) = entry.parent() {
        fs::create_dir_all(parent)?;
    }
    if entry.exists() {
        let backup = backup_path(entry)?;
        if backup.exists() {
            fs::remove_dir_all(&backup)?;
        }
        fs::rename(entry, &backup)?;
        if let Err(err) = fs::rename(staging, entry) {
            if let Err(restore_err) = fs::rename(&backup, entry) {
                return Err(LibraryError::Io(io::Error::other(format!(
                    "swap failed ({err}); restore also failed ({restore_err})"
                ))));
            }
            return Err(err.into());
        }
        return Ok(Some(backup));
    }
    fs::rename(staging, entry)?;
    Ok(None)
}

fn backup_path(entry: &Path) -> Result<PathBuf, LibraryError> {
    let parent = entry
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "entry has no parent"))?;
    let name = entry
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "entry has no file name"))?;
    let mut backup_name = std::ffi::OsString::from(".");
    backup_name.push(name);
    backup_name.push(format!(".{}.bak", std::process::id()));
    Ok(parent.join(backup_name))
}

fn read_meta(path: &Path) -> Result<EntryMeta, LibraryError> {
    let text = fs::read_to_string(path)?;
    let meta: EntryMeta = serde_json::from_str(&text).map_err(|err| LibraryError::EntryMeta {
        task_id: path.display().to_string(),
        detail: err.to_string(),
    })?;
    if meta.version != ENTRY_VERSION {
        return Err(LibraryError::EntryMeta {
            task_id: meta.task_id,
            detail: format!("version {} != {ENTRY_VERSION}", meta.version),
        });
    }
    Ok(meta)
}

fn render_experience(meta: &EntryMeta, tree: &ComponentTree) -> String {
    let mut lines = vec![
        format!("# {}", meta.task_id),
        String::new(),
        format!("- task: `{}`", meta.task_id),
        format!("- components: {}", inventory(tree)),
        String::new(),
    ];
    if let Some(lesson) = &meta.lesson {
        lines.push("## Transferable lesson".into());
        lines.push(format!("- **dimension**: {}", lesson.dimension));
        lines.push(format!("- **statement**: {}", lesson.statement));
        lines.push(format!("- **source**: {}", lesson.source_task));
        lines.push(String::new());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn render_index(domain: &str, metas: &[EntryMeta]) -> String {
    let mut lines = vec![
        format!("# Library — {domain}"),
        String::new(),
        "Each entry is an earlier task in THIS domain whose harness was chosen, stored with its FULL component tree and why it was picked. Browse this index, then open the entries that look relevant.".into(),
        String::new(),
    ];
    if metas.is_empty() {
        lines.push("_(empty — this is the first task in this domain)_".into());
    }
    for meta in metas {
        let name = slug(&meta.task_id);
        lines.push(format!("## `harnesses/{name}/`"));
        lines.push(format!("- task: `{}`", meta.task_id));
        lines.push(format!("- harness: `harnesses/{name}/harness/`"));
        lines.push(format!("- experience: `harnesses/{name}/EXPERIENCE.md`"));
        if let Some(lesson) = &meta.lesson {
            lines.push(format!("- lesson: {}", lesson.statement));
        }
        lines.push(String::new());
    }
    let mut text = lines.join("\n");
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn inventory(tree: &ComponentTree) -> String {
    let mut skills = 0usize;
    let mut sub_agents = 0usize;
    let mut scripts = 0usize;
    let mut plugins = 0usize;
    for (id, _component) in tree.iter() {
        match id {
            ComponentId::Skills => skills += 1,
            ComponentId::Subagents => sub_agents += 1,
            ComponentId::Scripts => scripts += 1,
            ComponentId::Plugins => plugins += 1,
            _ => {}
        }
    }
    let mut bits = Vec::new();
    if skills > 0 {
        bits.push(format!("{skills} skills"));
    }
    if sub_agents > 0 {
        bits.push(format!("{sub_agents} sub_agents"));
    }
    if scripts > 0 {
        bits.push(format!("{scripts} scripts"));
    }
    if plugins > 0 {
        bits.push(format!("{plugins} plugins"));
    }
    if bits.is_empty() {
        bits.push("always-on edits only".into());
    }
    format!(
        "{}; {} always-on chars",
        bits.join(", "),
        tree.always_on_len()
    )
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), LibraryError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(LibraryError::UnsafePath(entry.path().display().to_string()));
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| LibraryError::UnsafePath(path.display().to_string()))?;
            let rel = rel
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        } else {
            return Err(LibraryError::UnsafePath(path.display().to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::opencode_like;
    use crate::ComponentId;
    use std::sync::atomic::AtomicU64;

    struct Temp {
        path: PathBuf,
    }

    impl Temp {
        fn new(label: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hermes-harness-w3-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn prompt(text: &str) -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", text);
        tree
    }

    fn lesson(task: &str, statement: &str) -> Lesson {
        Lesson {
            dimension: "invariant".into(),
            statement: statement.into(),
            source_task: task.into(),
        }
    }

    #[test]
    fn append_then_read_back() {
        let tmp = Temp::new("readback");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        assert!(lib.read_index().unwrap().is_none());
        assert!(lib.context_dir().is_none());

        let tree = prompt("charge on the invoice date");
        let learned = lesson("task-1", "state the invoice date before the amount");
        lib.append_entry("task-1", &tree, Some(&learned)).unwrap();

        let index = lib.read_index().unwrap().expect("index");
        assert!(index.contains("task-1"), "{index}");
        assert!(index.contains("invoice date"), "{index}");
        assert!(index.contains("billing"), "{index}");

        let loaded = lib.read_entry("task-1").unwrap();
        assert_eq!(
            loaded.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "charge on the invoice date"
        );

        let mut second = prompt("charge on the invoice date");
        second.set_text(
            ComponentId::Guardrails,
            "guardrails.md",
            "never invent a fee",
        );
        lib.append_entry("task-2", &second, None).unwrap();
        let index = lib.read_index().unwrap().unwrap();
        assert!(
            index.contains("task-1") && index.contains("task-2"),
            "{index}"
        );
        let again = lib.read_entry("task-2").unwrap();
        assert_eq!(
            again.get(ComponentId::Guardrails).unwrap()[0].content,
            "never invent a fee"
        );

        let harness = lib.load_improvement_harness().unwrap();
        assert_eq!(harness.tasks_seen, 2);
        assert_eq!(harness.lessons.len(), 1);
        assert_eq!(harness.lessons[0].statement, learned.statement);
        assert!(lib.context_dir().unwrap().join("INDEX.md").is_file());
    }

    #[test]
    fn domains_are_isolated_and_cannot_escape_the_root() {
        let tmp = Temp::new("domains");
        let billing = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        let support = Library::new(&tmp.path, "support", opencode_like()).unwrap();
        billing
            .append_entry("t1", &prompt("bill"), Some(&lesson("t1", "bill it")))
            .unwrap();
        assert!(support.read_index().unwrap().is_none());
        assert!(support.context_dir().is_none());
        let billing_index = billing.read_index().unwrap().unwrap();
        assert!(!billing_index.contains("support"));

        let nested = Library::new(&tmp.path, "foo/../../../outside", opencode_like()).unwrap();
        nested.append_entry("t9", &prompt("inside"), None).unwrap();
        let root = fs::canonicalize(&tmp.path).unwrap();
        let index = fs::canonicalize(nested.index_path()).unwrap();
        assert!(
            index.starts_with(&root),
            "index {} escaped {}",
            index.display(),
            root.display()
        );
        assert_ne!(slug("a/b"), slug("a_b"));
        assert_eq!(slug("task-1"), slug("task-1"));
    }

    #[test]
    fn invalid_tree_is_refused_and_writes_nothing() {
        let tmp = Temp::new("invalid");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        let surface = opencode_like();
        let bad = prompt(&"x".repeat(surface.always_on_max + 1));
        let err = lib.append_entry("nope", &bad, None).unwrap_err();
        assert!(matches!(err, LibraryError::InvalidTree(_)), "{err}");
        assert!(!lib.entry_dir("nope").exists());
        assert!(lib.read_index().unwrap().is_none());
        assert!(lib.context_dir().is_none());
    }

    #[test]
    fn path_escape_is_refused() {
        let tmp = Temp::new("escape");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        let mut tree = prompt("a");
        tree.set_text(
            ComponentId::Skills,
            "skills/../../outside/SKILL.md",
            "---\nname: outside\ndescription: leaves the tree\n---\nbody\n",
        );
        let err = lib.append_entry("nope", &tree, None).unwrap_err();
        assert!(matches!(err, LibraryError::UnsafePath(_)), "{err}");
        assert!(!lib.entry_dir("nope").exists());
        assert!(lib.read_index().unwrap().is_none());
    }

    #[test]
    fn grader_verdict_is_refused() {
        let tmp = Temp::new("verdict");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        let bad = prompt("the report includes \"pass_rate\" from the grader");
        let err = lib.append_entry("t", &bad, None).unwrap_err();
        assert!(matches!(err, LibraryError::GraderVerdict(_)), "{err}");
        assert!(lib.read_index().unwrap().is_none());
    }

    #[test]
    fn atomic_stage_does_not_replace_the_index() {
        let tmp = Temp::new("atomic");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        lib.append_entry(
            "task-a",
            &prompt("alpha"),
            Some(&lesson("task-a", "keep alpha")),
        )
        .unwrap();
        let before = fs::read(lib.index_path()).unwrap();

        let staged = crate::atomic::stage_atomic(&lib.index_path(), b"CORRUPT-PARTIAL").unwrap();
        assert!(staged.is_file());
        assert_ne!(
            fs::read_to_string(&staged).unwrap(),
            fs::read_to_string(lib.index_path()).unwrap()
        );
        assert_eq!(fs::read(lib.index_path()).unwrap(), before);
        assert!(!fs::read_to_string(lib.index_path())
            .unwrap()
            .contains("CORRUPT"));
        let _ = fs::remove_file(&staged);

        lib.append_entry("task-b", &prompt("beta"), None).unwrap();
        let after = lib.read_index().unwrap().unwrap();
        assert!(
            after.contains("task-a") && after.contains("task-b"),
            "{after}"
        );
        assert!(!after.contains("CORRUPT"));
        assert!(lib.index_path().is_file());
    }

    #[test]
    fn missing_index_with_entries_is_an_error() {
        let tmp = Temp::new("missing-index");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        lib.append_entry("task-a", &prompt("alpha"), None).unwrap();
        fs::remove_file(lib.index_path()).unwrap();
        let err = lib.read_index().unwrap_err();
        assert!(matches!(err, LibraryError::MissingIndex(_)), "{err}");
    }

    #[test]
    fn save_task_matches_disk() {
        let tmp = Temp::new("save");
        let lib = Library::new(&tmp.path, "billing", opencode_like()).unwrap();
        let mut harness = ImprovementHarness::new();
        let learned = lesson("task-1", "shorter prompts");
        harness
            .save_task(&lib, "task-1", &prompt("short"), Some(&learned))
            .unwrap();
        assert_eq!(harness.tasks_seen, 1);
        assert_eq!(harness.lessons.len(), 1);
        let loaded = lib.load_improvement_harness().unwrap();
        assert_eq!(loaded.tasks_seen, harness.tasks_seen);
        assert_eq!(loaded.lessons, harness.lessons);
    }

    #[test]
    fn empty_domain_is_refused() {
        let err = domain_dirname("   ").unwrap_err();
        assert!(matches!(err, LibraryError::InvalidDomain(_)));
        assert!(domain_dirname("..").is_err());
        assert_eq!(domain_dirname("billing").unwrap(), "billing");
    }
}
