//! WorkBuddy-Bench adapter: discovery, domains, prompts, base harness, tree gate.
//!
//! Ported from `harness2/benchmarks/workbuddy.py` and `benchmarks/tasks.py`,
//! reduced to the half that needs no network, no container and no model: which
//! tasks exist, what domain each belongs to, the prompt the agent received, the
//! stock harness tree, and the harness invariant a proposal must satisfy.
//!
//! On disk a WorkBuddy task is a Harbor-style directory:
//!
//! ```text
//! <dataset>/tasks/<task-id>/
//!     instruction.md          the task prompt, verbatim
//!     task.toml               metadata; `metadata.role` (code) or `metadata.category`
//!     environment/            the sandbox: Dockerfile, scorer, workspace.tar.gz
//!     tests/                  the hidden grading suite
//! ```
//!
//! Three invariants this module enforces rather than assumes:
//!
//! - **A task id is untrusted input.** It arrives from a split file or a CLI, so
//!   every id is validated as exactly one path component before it is joined onto
//!   a root. A traversal attempt is an error, never a read.
//! - **The answer key never reaches the agent.** `environment/`, `tests/`,
//!   `solution/` and a diagnostic `gold.patch` are grader assets, not task
//!   material: [`strip_answer_key`] drops them and
//!   [`BenchmarkAdapter::validate_tree`] rejects a harness that carries them.
//! - **A half-built task is an error, not an empty prompt.** A directory with
//!   `task.toml` but no `instruction.md` names the missing path instead of
//!   grading an agent on nothing.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use hermes_harness::surface::{opencode_like, SurfaceSpec};
use hermes_harness::{BenchPrompts, ComponentTree};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Task prompt filename, matching the reference `task_prompt`.
pub const INSTRUCTION: &str = "instruction.md";

/// Metadata filename discovery reads.
pub const TASK_TOML: &str = "task.toml";

/// Directory holding every task of a subset (`dataset: datasets/<id>/tasks`).
pub const TASKS_DIR: &str = "tasks";

/// Top-level directories that are the answer key, not the task.
///
/// `tests/` holds the hidden grading suite, `environment/` the scorer and the
/// packed workspace image, `solution/` the reference fix. The reference
/// `leak_globs` names the first two explicitly.
pub const LEAK_DIRS: &[&str] = &["tests", "environment", "solution"];

/// Single files that are answer key rather than task material.
pub const LEAK_FILES: &[&str] = &["gold.patch", "expected.patch"];

/// The three WorkBuddy subsets, in the reference's declaration order.
pub const SUBSETS: &[&str] = &["code", "web", "office"];

/// The stock harness's always-on files: the reference `base_harness` stub set,
/// present and empty.
pub const BASE_HARNESS_FILES: &[&str] = &[
    "systemprompt.md",
    "guardrails.md",
    "LongTermMEMORY.md",
    "tool_descriptions/tool_guidance.md",
];

/// The Jinja placeholder the composed prompt template must carry exactly once.
pub const JINJA_PLACEHOLDER: &str = "{{ instruction }}";

/// Where a WorkBuddy checkout lives.
#[derive(Debug, Clone)]
pub struct WorkBuddyRoots {
    pub dataset: PathBuf,
}

impl WorkBuddyRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self {
            dataset: dataset.into(),
        }
    }

    /// Directory holding one `task.toml` per task.
    ///
    /// Accepts a subset root (`<root>/tasks` when it exists) or a tasks
    /// directory itself, so one value serves a full checkout, a subset and a
    /// hand-built fixture.
    pub fn tasks_dir(&self) -> PathBuf {
        tasks_dir_of(&self.dataset)
    }

    /// Directory for one task, or an error naming a malformed id.
    pub fn task_dir(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        Ok(self.tasks_dir().join(validate_task_id(task_id)?))
    }
}

fn tasks_dir_of(root: &Path) -> PathBuf {
    let nested = root.join(TASKS_DIR);
    if nested.is_dir() {
        nested
    } else {
        root.to_path_buf()
    }
}

/// The metadata field that carries a subset's domain unit.
///
/// `code` groups by `role` (developer, algo, pm, ops, qa); `web` and `office`
/// group by `category`. This is the reference `domain_field`.
pub fn domain_field(subset: &str) -> Result<&'static str, AdapterError> {
    match subset {
        "code" => Ok("role"),
        "web" | "office" => Ok("category"),
        other => Err(unknown_subset(other)),
    }
}

fn unknown_subset(subset: &str) -> AdapterError {
    AdapterError::Invalid(format!(
        "unknown WorkBuddy subset {subset:?}; expected one of {SUBSETS:?}"
    ))
}

/// One task id and the domain the dataset assigns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: String,
    pub domain: String,
}

/// Read every task under `root` with its domain, sorted by id.
///
/// A directory is a task only when it carries `task.toml`; a directory with
/// neither that nor `instruction.md` is skipped, while a task missing its prompt
/// is an error.
pub fn discover_with_domains(root: &Path, subset: &str) -> Result<Vec<TaskInfo>, AdapterError> {
    let field = domain_field(subset)?;
    let tasks_dir = tasks_dir_of(root);
    if !tasks_dir.is_dir() {
        return Err(AdapterError::Invalid(format!(
            "no WorkBuddy tasks at {}: expected {TASKS_DIR}/*/{TASK_TOML} \
             (run the upstream dataset fetch for subset {subset:?})",
            tasks_dir.display()
        )));
    }
    let mut out = Vec::new();
    for dir in sorted_dirs(&tasks_dir)? {
        let toml_path = dir.join(TASK_TOML);
        if !toml_path.is_file() {
            continue;
        }
        let instruction = dir.join(INSTRUCTION);
        if !instruction.is_file() {
            return Err(AdapterError::Invalid(format!(
                "Missing task instructions: {}",
                instruction.display()
            )));
        }
        let id = file_name(&dir)?;
        let text = read_lossy(&toml_path)?;
        let domain = metadata_string(&text, field)
            .map_err(|err| AdapterError::Invalid(format!("{}: {err}", toml_path.display())))?;
        let domain = match domain {
            Some(value) if !value.trim().is_empty() => value.trim().to_string(),
            _ => {
                return Err(AdapterError::Invalid(format!(
                    "{}: metadata.{field} must be a nonempty string",
                    toml_path.display()
                )))
            }
        };
        out.push(TaskInfo { id, domain });
    }
    if out.is_empty() {
        return Err(AdapterError::Invalid(format!(
            "no WorkBuddy tasks at {}: expected {TASKS_DIR}/*/{TASK_TOML}",
            tasks_dir.display()
        )));
    }
    out.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(out)
}

/// Discover WorkBuddy task ids under `root`, stable sorted.
///
/// The domain field is inferred per task: `metadata.role` when it is present and
/// non-empty, otherwise `metadata.category`. Use [`discover_with_domains`] when
/// the subset is already known.
pub fn discover(root: &Path) -> Result<Vec<String>, AdapterError> {
    let tasks_dir = tasks_dir_of(root);
    if !tasks_dir.is_dir() {
        return Err(AdapterError::Invalid(format!(
            "no WorkBuddy tasks at {}: expected {TASKS_DIR}/*/{TASK_TOML}",
            tasks_dir.display()
        )));
    }
    let mut out = Vec::new();
    for dir in sorted_dirs(&tasks_dir)? {
        let toml_path = dir.join(TASK_TOML);
        if !toml_path.is_file() {
            continue;
        }
        let instruction = dir.join(INSTRUCTION);
        if !instruction.is_file() {
            return Err(AdapterError::Invalid(format!(
                "Missing task instructions: {}",
                instruction.display()
            )));
        }
        let text = read_lossy(&toml_path)?;
        let field = match metadata_string(&text, "role") {
            Ok(Some(role)) if !role.trim().is_empty() => "role",
            Ok(_) => "category",
            Err(err) => {
                return Err(AdapterError::Invalid(format!(
                    "{}: {err}",
                    toml_path.display()
                )))
            }
        };
        let domain = metadata_string(&text, field)
            .map_err(|err| AdapterError::Invalid(format!("{}: {err}", toml_path.display())))?;
        if domain.map(|value| value.trim().is_empty()).unwrap_or(true) {
            return Err(AdapterError::Invalid(format!(
                "{}: metadata.{field} must be a nonempty string",
                toml_path.display()
            )));
        }
        out.push(file_name(&dir)?);
    }
    if out.is_empty() {
        return Err(AdapterError::Invalid(format!(
            "no WorkBuddy tasks at {}: expected {TASKS_DIR}/*/{TASK_TOML}",
            tasks_dir.display()
        )));
    }
    out.sort();
    Ok(out)
}

/// Copy the agent-visible half of one task into `dest`, returning the files
/// written relative to `dest`, sorted.
///
/// Never writes an answer-key path, so a caller that renders first and asks
/// questions later cannot leak by accident.
pub fn strip_answer_key(task_dir: &Path, dest: &Path) -> Result<Vec<String>, AdapterError> {
    if !task_dir.is_dir() {
        return Err(AdapterError::Invalid(format!(
            "task directory does not exist: {}",
            task_dir.display()
        )));
    }
    let mut written = Vec::new();
    let mut stack = vec![task_dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut children = Vec::new();
        let entries = std::fs::read_dir(&current).map_err(|err| {
            AdapterError::Invalid(format!("cannot read {}: {err}", current.display()))
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                AdapterError::Invalid(format!("cannot read {}: {err}", current.display()))
            })?;
            children.push(entry.path());
        }
        children.sort();
        for path in children {
            let rel = relative_posix(task_dir, &path)?;
            if is_leak_path(&rel) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(|err| {
                AdapterError::Invalid(format!("cannot read {}: {err}", path.display()))
            })?;
            write_rel(dest, &rel, &bytes)?;
            written.push(rel);
        }
    }
    written.sort();
    Ok(written)
}

/// Whether a task-relative path is answer key. Accepts `/` or `\` separators.
pub fn is_leak_path(rel: &str) -> bool {
    let normalized = rel.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    let first = normalized.split('/').next().unwrap_or(normalized);
    if LEAK_DIRS.contains(&first) {
        return true;
    }
    let name = normalized.rsplit('/').next().unwrap_or(normalized);
    LEAK_FILES.contains(&name)
}

/// The stock harness the improvement pass edits: the OpenCode-shaped surface
/// with its four always-on files present and empty.
pub fn base_harness_tree() -> ComponentTree {
    let surface = opencode_like();
    let mut tree = ComponentTree::new();
    for rel in BASE_HARNESS_FILES {
        if let Some(id) = surface.component_for(rel) {
            tree.set_text(id, *rel, "");
        }
    }
    tree
}

/// The reference `assert_jinja_safe`: the composed prompt template must carry
/// `{{ instruction }}` exactly once, at the very end, and no other brace pair.
///
/// Harbor renders the template with `StrictUndefined`, so a stray `{{` or `{%`
/// in always-on text or a skill description kills the job before the first
/// trial, and `{#` silently deletes text. Rejecting the proposal is the honest
/// alternative to a dead run.
pub fn assert_jinja_safe(composed: &str) -> Result<(), AdapterError> {
    let count = composed.matches(JINJA_PLACEHOLDER).count();
    if count != 1 {
        return Err(AdapterError::Invalid(format!(
            "composed template must contain the '{JINJA_PLACEHOLDER}' placeholder exactly once \
             (found {count}); Harbor substitutes the task instruction there, so a literal \
             placeholder in always-on text would inject the task twice"
        )));
    }
    let without = composed.replacen(JINJA_PLACEHOLDER, "", 1);
    for opener in ["{{", "{%", "{#"] {
        if let Some(at) = without.find(opener) {
            let line = without[..at].matches('\n').count() + 1;
            return Err(AdapterError::Invalid(format!(
                "always-on text or a skill/subagent description contains a Jinja brace pair \
                 ({opener:?} at line {line}); the composed prompt template renders with \
                 StrictUndefined, so any braces other than the one '{JINJA_PLACEHOLDER}' \
                 placeholder kill the job pre-trial (and '{{#' comments delete text \
                 silently). Use a single brace, or words."
            )));
        }
    }
    if !composed.trim_end().ends_with(JINJA_PLACEHOLDER) {
        return Err(AdapterError::Invalid(format!(
            "composed template must END with the instruction placeholder \
             '{JINJA_PLACEHOLDER}' (StrictUndefined render contract)"
        )));
    }
    Ok(())
}

/// What one subset contributes to the prompt builder — the reference `SUBSETS`
/// table, minus the parts that name a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubsetProfile {
    pub name: &'static str,
    pub dataset_id: &'static str,
    pub domain_field: &'static str,
    pub work: &'static str,
    pub domain_word: &'static str,
    pub deliverable_word: &'static str,
    pub yardstick: &'static str,
}

const CODE_WORK: &str = "Software maintenance in a real repository from a concise user request. The work product is a focused repository change, not an explanatory document. Surrounding code, public interfaces and the repository's own test suite are the available specification; preserve compatible behavior outside the requested change.";
const WEB_WORK: &str = "Building or repairing a self-contained web artifact from supplied assets and requirements. The delivered package must load in the stated environment and communicate through its rendered, interactive result; source code that never builds or renders is unfinished work.";
const OFFICE_WORK: &str = "Office and workspace operations over supplied files: extracting, reconciling, transforming or documenting data and producing exact spreadsheets, documents, JSON, reports or other requested files. Execution boundaries in the request—such as read-only or offline work—are part of the job.";

const CODE_YARDSTICK: &str = "Did it understand the requested observable behavior, locate the responsible code, reproduce or test the issue, keep the change scoped and idiomatic, run meaningful checks and review the diff?";
const WEB_YARDSTICK: &str = "Did it deliver at the exact runnable path, load without errors or missing assets, render the supplied content legibly, implement every named interaction and inspect the result rather than source alone?";
const OFFICE_YARDSTICK: &str = "Did it obey the workspace boundary, use every material source, apply cleaning and calculation rules reproducibly, write the exact artifacts and validate their contents and structure after writing?";

/// The reference `SUBSETS` table.
pub fn subset_profile(subset: &str) -> Result<SubsetProfile, AdapterError> {
    match subset {
        "code" => Ok(SubsetProfile {
            name: "code",
            dataset_id: "wb-bench-code-v1.0",
            domain_field: "role",
            work: CODE_WORK,
            domain_word: "role",
            deliverable_word: "repository change",
            yardstick: CODE_YARDSTICK,
        }),
        "web" => Ok(SubsetProfile {
            name: "web",
            dataset_id: "wb-bench-web-v1.0",
            domain_field: "category",
            work: WEB_WORK,
            domain_word: "web-work category",
            deliverable_word: "web artifact",
            yardstick: WEB_YARDSTICK,
        }),
        "office" => Ok(SubsetProfile {
            name: "office",
            dataset_id: "wb-bench-office-v1.0",
            domain_field: "category",
            work: OFFICE_WORK,
            domain_word: "office-work category",
            deliverable_word: "workspace artifact",
            yardstick: OFFICE_YARDSTICK,
        }),
        other => Err(unknown_subset(other)),
    }
}

/// Distinct domains across a task list, sorted — the reference
/// `reference_domain_order`.
pub fn domain_order(infos: &[TaskInfo]) -> Vec<String> {
    let set: BTreeSet<&str> = infos.iter().map(|info| info.domain.as_str()).collect();
    set.into_iter().map(str::to_string).collect()
}

/// WorkBuddy behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct WorkBuddyAdapter {
    pub roots: WorkBuddyRoots,
    subset: String,
    split_file: Option<PathBuf>,
    base_dir: PathBuf,
}

impl WorkBuddyAdapter {
    /// The cell at `roots.dataset`, with the subset inferred from the dataset
    /// directory name (`wb-bench-code-v1.0` → `code`) and defaulting to `office`.
    pub fn new(roots: WorkBuddyRoots) -> Self {
        let subset = infer_subset(&roots.dataset);
        Self::with_subset(roots, subset)
    }

    /// One subset cell: `code`, `web` or `office`.
    pub fn with_subset(roots: WorkBuddyRoots, subset: impl Into<String>) -> Self {
        let base_dir = roots.dataset.join("base_harness");
        Self {
            roots,
            subset: subset.into(),
            split_file: None,
            base_dir,
        }
    }

    /// Attach a split file; `tasks("train")` and `tasks("test")` require one.
    pub fn with_split_file(mut self, path: Option<PathBuf>) -> Self {
        self.split_file = path;
        self
    }

    /// Materialise the base harness somewhere other than `<dataset>/base_harness`.
    pub fn with_base_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.base_dir = dir.into();
        self
    }

    /// The subset this cell scores.
    pub fn subset(&self) -> &str {
        &self.subset
    }

    /// The split-file `benchmark` field for this cell (`wb-office`).
    pub fn benchmark(&self) -> String {
        format!("wb-{}", self.subset)
    }

    /// The surface the base harness and every proposal live on.
    pub fn surface(&self) -> SurfaceSpec {
        opencode_like()
    }

    /// Every task of this subset with its domain.
    pub fn catalogue(&self) -> Result<Vec<TaskInfo>, AdapterError> {
        discover_with_domains(&self.roots.tasks_dir(), &self.subset)
    }

    /// The reference `workbuddy_prompts`: the subset's prompt profile.
    ///
    /// Only the fields that need no model are filled. The role/category lens
    /// text lives in the reference's `WORKBUDDY_DOMAINS` and is applied by the
    /// prompt builder, not by discovery.
    pub fn prompts(&self) -> Result<BenchPrompts, AdapterError> {
        let profile = subset_profile(&self.subset)?;
        let mut prompts = BenchPrompts::new(profile.work);
        prompts.domain_word = profile.domain_word.to_string();
        prompts.deliverable_word = profile.deliverable_word.to_string();
        prompts.yardstick = profile.yardstick.to_string();
        Ok(prompts)
    }
}

fn infer_subset(dataset: &Path) -> String {
    let name = dataset
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string();
    for subset in SUBSETS {
        if name.contains(subset) {
            return (*subset).to_string();
        }
    }
    "office".to_string()
}

impl BenchmarkAdapter for WorkBuddyAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let map: BTreeMap<String, String> = self
            .catalogue()?
            .into_iter()
            .map(|info| (info.id, info.domain))
            .collect();
        crate::tasks::select(&map, split, self.split_file.as_deref(), &self.benchmark())
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        let id = validate_task_id(task_id)?;
        self.catalogue()?
            .into_iter()
            .find(|info| info.id == id)
            .map(|info| info.domain)
            .ok_or_else(|| {
                AdapterError::Invalid(format!(
                    "unknown task id {id:?} in WorkBuddy subset {:?} at {}",
                    self.subset,
                    self.roots.tasks_dir().display()
                ))
            })
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let path = self.roots.task_dir(task_id)?.join(INSTRUCTION);
        let bytes = std::fs::read(&path).map_err(|err| {
            AdapterError::Invalid(format!(
                "task instructions missing: {}: {err}",
                path.display()
            ))
        })?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn task_files(&self, task_id: &str) -> Result<Option<PathBuf>, AdapterError> {
        let dir = self.roots.task_dir(task_id)?;
        Ok(dir.is_dir().then_some(dir))
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        hermes_harness::treeio::write_tree(
            &self.surface(),
            &base_harness_tree(),
            &self.base_dir,
            true,
        )
        .map_err(|err| {
            AdapterError::Invalid(format!(
                "cannot materialise the base harness at {}: {err}",
                self.base_dir.display()
            ))
        })?;
        Ok(self.base_dir.clone())
    }

    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let surface = self.surface();
        let mut problems = Vec::new();
        for (path, body) in tree {
            let normalized = path.replace('\\', "/");
            if normalized.is_empty()
                || normalized.starts_with('/')
                || normalized.contains(':')
                || normalized
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                problems.push(format!(
                    "{path}: path must be a relative forward-slash path with no '.' or '..'"
                ));
                continue;
            }
            if is_leak_path(&normalized) {
                problems.push(format!(
                    "answer key leaked into the tree: {path} (a WorkBuddy task's tests/, \
                     environment/, solution/ and gold.patch are grader assets)"
                ));
                continue;
            }
            if !surface.allows(&normalized) {
                problems.push(format!("{path}: not part of the {} surface", surface.name));
                continue;
            }
            if body.contains('\u{0}') {
                problems.push(format!("{path}: contains a NUL byte"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(AdapterError::Invalid(problems.join("\n")))
        }
    }
}

/// One task id: exactly one non-empty, non-dot path component.
///
/// WorkBuddy ids are bare directory names (`task-0042`), so a separator is
/// already malformed; rejecting it here is what keeps `task_dir` a join rather
/// than a guess.
pub fn validate_task_id(task_id: &str) -> Result<&str, AdapterError> {
    let trimmed = task_id.trim();
    if trimmed.is_empty() {
        return Err(AdapterError::Invalid(
            "malformed WorkBuddy task id: empty".to_string(),
        ));
    }
    if trimmed.contains('\\')
        || trimmed.contains('/')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.contains("..")
        || trimmed == "."
    {
        return Err(AdapterError::Invalid(format!(
            "malformed WorkBuddy task id {task_id:?}: expected one directory name with no \
             separators, no '..' and no drive prefix"
        )));
    }
    Ok(trimmed)
}

fn sorted_dirs(root: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    let entries = std::fs::read_dir(root)
        .map_err(|err| AdapterError::Invalid(format!("cannot read {}: {err}", root.display())))?;
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            AdapterError::Invalid(format!("cannot read {}: {err}", root.display()))
        })?;
        if entry.path().is_dir() {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn file_name(path: &Path) -> Result<String, AdapterError> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AdapterError::Invalid(format!("non-utf8 path {}", path.display())))?;
    Ok(name.to_string())
}

fn read_lossy(path: &Path) -> Result<String, AdapterError> {
    let bytes = std::fs::read(path)
        .map_err(|err| AdapterError::Invalid(format!("cannot read {}: {err}", path.display())))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn relative_posix(root: &Path, path: &Path) -> Result<String, AdapterError> {
    let rel = path.strip_prefix(root).map_err(|_| {
        AdapterError::Invalid(format!(
            "path {} is outside {}",
            path.display(),
            root.display()
        ))
    })?;
    let mut out = String::new();
    for (index, component) in rel.components().enumerate() {
        if index > 0 {
            out.push('/');
        }
        match component {
            std::path::Component::Normal(part) => out.push_str(&part.to_string_lossy()),
            _ => {
                return Err(AdapterError::Invalid(format!(
                    "path escapes the task dir: {}",
                    path.display()
                )))
            }
        }
    }
    Ok(out)
}

fn write_rel(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), AdapterError> {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() && part != "." {
            path.push(part);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            AdapterError::Invalid(format!("cannot create {}: {err}", parent.display()))
        })?;
    }
    std::fs::write(&path, bytes)
        .map_err(|err| AdapterError::Invalid(format!("cannot write {}: {err}", path.display())))
}

/// `metadata.<field>` from a `task.toml`, or `None` when the key is absent.
///
/// A minimal line reader, not a TOML parser: the reference reads one scalar
/// string out of `[metadata]`. Anything it cannot read as a string is an error,
/// never a silent default.
fn metadata_string(text: &str, field: &str) -> Result<Option<String>, String> {
    let mut in_metadata = false;
    let mut found = None;
    for (index, raw) in text.lines().enumerate() {
        let line = strip_hash_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                return Err(format!("line {}: unsupported table syntax", index + 1));
            }
            in_metadata = line == "[metadata]";
            continue;
        }
        if !in_metadata {
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            return Err(format!("line {}: expected key = value", index + 1));
        };
        if key.trim() != field {
            continue;
        }
        found = Some(parse_toml_string(raw_value.trim())?);
    }
    Ok(found)
}

fn strip_hash_comment(line: &str) -> &str {
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_literal {
            if ch == '\'' {
                in_literal = false;
            }
            continue;
        }
        if in_basic {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_basic = false;
            }
            continue;
        }
        match ch {
            '"' => in_basic = true,
            '\'' => in_literal = true,
            '#' => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(value: &str) -> Result<String, String> {
    if let Some(inner) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(esc) = chars.next() else {
                    return Err("unterminated string escape".to_string());
                };
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => return Err(format!("unsupported string escape \\{other}")),
                }
                continue;
            }
            if ch == '"' {
                closed = true;
                break;
            }
            out.push(ch);
        }
        if !closed || chars.next().is_some() {
            return Err("metadata value is not a string".to_string());
        }
        return Ok(out);
    }
    if let Some(inner) = value.strip_prefix('\'') {
        let Some(end) = inner.find('\'') else {
            return Err("metadata value is not a string".to_string());
        };
        if end + 1 != inner.len() {
            return Err("metadata value is not a string".to_string());
        }
        return Ok(inner[..end].to_string());
    }
    Err("metadata value is not a string".to_string())
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("hermes-wb-{label}-{}-{nanos}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn place(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    /// A subset root: three tasks over two categories, grader assets, a stray dir.
    fn fixture(label: &str) -> Scratch {
        let scratch = Scratch::new(label);
        for (id, category, body) in [
            ("task-a", "doc-ops", "Reconcile the ledger.\n"),
            ("task-b", "data-file-ops", "Build the workbook.\n"),
            ("task-c", "doc-ops", "Extract the fields.\n"),
        ] {
            place(
                scratch.path(),
                &format!("tasks/{id}/task.toml"),
                &format!("[metadata]\ncategory = \"{category}\"\ntags = [\"x\"]\n"),
            );
            place(scratch.path(), &format!("tasks/{id}/instruction.md"), body);
            place(
                scratch.path(),
                &format!("tasks/{id}/environment/scorer.py"),
                "SECRET GRADER\n",
            );
            place(
                scratch.path(),
                &format!("tasks/{id}/tests/test.sh"),
                "SECRET TEST\n",
            );
        }
        fs::create_dir_all(scratch.path().join("tasks/not-a-task")).unwrap();
        scratch
    }

    fn adapter(scratch: &Scratch) -> WorkBuddyAdapter {
        WorkBuddyAdapter::with_subset(WorkBuddyRoots::new(scratch.path()), "office")
    }

    #[test]
    fn discover_returns_sorted_ids_and_skips_dirs_without_metadata() {
        let scratch = fixture("discover");
        let found = discover(scratch.path()).unwrap();
        assert_eq!(found, vec!["task-a", "task-b", "task-c"]);
        assert!(!found.iter().any(|id| id == "not-a-task"));
        assert_eq!(discover(&scratch.path().join("tasks")).unwrap(), found);
    }

    #[test]
    fn discover_reads_role_for_code_and_category_for_office() {
        let scratch = Scratch::new("fields");
        place(
            scratch.path(),
            "tasks/t1/task.toml",
            "[metadata]\nrole = \"qa\"\ncategory = \"doc-ops\"\n",
        );
        place(scratch.path(), "tasks/t1/instruction.md", "Fix it.\n");
        assert_eq!(
            discover_with_domains(scratch.path(), "code").unwrap()[0].domain,
            "qa"
        );
        assert_eq!(
            discover_with_domains(scratch.path(), "office").unwrap()[0].domain,
            "doc-ops"
        );
        let err = discover_with_domains(scratch.path(), "sec").unwrap_err();
        assert!(
            err.to_string().contains("unknown WorkBuddy subset"),
            "{err}"
        );
        assert_eq!(domain_field("code").unwrap(), "role");
        assert!(domain_field("office").is_ok());
    }

    #[test]
    fn discover_rejects_a_task_without_instructions() {
        let scratch = Scratch::new("noinst");
        place(
            scratch.path(),
            "tasks/broken/task.toml",
            "[metadata]\ncategory = \"x\"\n",
        );
        let err = discover(scratch.path()).unwrap_err();
        assert!(
            err.to_string().contains("Missing task instructions"),
            "{err}"
        );
        assert!(err.to_string().contains("broken"), "{err}");
        assert!(discover_with_domains(scratch.path(), "office").is_err());
    }

    #[test]
    fn empty_and_missing_roots_are_errors_naming_the_layout() {
        let scratch = Scratch::new("empty");
        let err = discover(scratch.path()).unwrap_err();
        assert!(err.to_string().contains("no WorkBuddy tasks at"), "{err}");
        assert!(err.to_string().contains("task.toml"), "{err}");
        assert!(discover(&scratch.path().join("nope")).is_err());
        let adapter = adapter(&scratch);
        assert!(adapter.tasks("all").is_err());
        assert!(adapter.catalogue().is_err());
    }

    #[test]
    fn task_ids_must_be_one_component() {
        for bad in [
            "../etc/passwd",
            "a/b",
            "a\\b",
            "..",
            ".",
            "",
            "   ",
            "C:/x",
            "task-a/../task-b",
        ] {
            assert!(validate_task_id(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(validate_task_id(" task-a ").unwrap(), "task-a");
        assert!(validate_task_id("task.0042").is_ok());
        let roots = WorkBuddyRoots::new("unused");
        assert!(roots.task_dir("../x").is_err());
    }

    #[test]
    fn tasks_domain_prompt_and_files_come_from_disk() {
        let scratch = fixture("read");
        let adapter = adapter(&scratch);
        assert_eq!(
            adapter.tasks("all").unwrap(),
            vec!["task-a", "task-b", "task-c"]
        );
        assert_eq!(adapter.domain_of("task-b").unwrap(), "data-file-ops");
        assert_eq!(
            adapter.task_prompt("task-a").unwrap(),
            "Reconcile the ledger.\n"
        );
        assert_eq!(adapter.benchmark(), "wb-office");
        assert_eq!(adapter.subset(), "office");
        let files = adapter.task_files("task-a").unwrap().unwrap();
        assert!(files.ends_with("task-a"));
        assert!(adapter.task_files("ghost").unwrap().is_none());
        assert!(adapter.domain_of("ghost").is_err());
        assert!(adapter.task_prompt("../instruction.md").is_err());
        assert_eq!(
            domain_order(&adapter.catalogue().unwrap()),
            vec!["data-file-ops", "doc-ops"]
        );
        let code_roots = WorkBuddyRoots::new("datasets/wb-bench-code-v1.0");
        assert_eq!(
            WorkBuddyAdapter::new(code_roots).subset(),
            "code",
            "subset inferred from the dataset dir name"
        );
    }

    #[test]
    fn split_file_selects_train_and_rejects_a_foreign_benchmark() {
        let scratch = fixture("split");
        let split = scratch.path().join("split.json");
        fs::write(
            &split,
            r#"{"benchmark":"wb-office","train":["task-a"],"test":["task-c"]}"#,
        )
        .unwrap();
        let cell = adapter(&scratch).with_split_file(Some(split));
        assert_eq!(cell.tasks("train").unwrap(), vec!["task-a"]);
        assert_eq!(cell.tasks("test").unwrap(), vec!["task-c"]);
        // With a split file attached, `all` is the union of the two halves —
        // the reference `select` behaviour, not every task on disk.
        assert_eq!(cell.tasks("all").unwrap(), vec!["task-a", "task-c"]);

        let wrong = scratch.path().join("wrong.json");
        fs::write(&wrong, r#"{"benchmark":"wb-code","train":[],"test":[]}"#).unwrap();
        let foreign = adapter(&scratch).with_split_file(Some(wrong));
        let err = foreign.tasks("train").unwrap_err();
        assert!(
            err.to_string().contains("expected a split for wb-office"),
            "{err}"
        );
    }

    #[test]
    fn strip_answer_key_drops_tests_environment_solution_and_gold_patch() {
        let scratch = fixture("strip");
        let task = scratch.path().join("tasks/task-a");
        place(&task, "workspace/src/main.rs", "fn main() {}\n");
        place(&task, "solution/fix.patch", "SECRET\n");
        place(&task, "gold.patch", "SECRET\n");
        let dest = scratch.path().join("rendered");
        let written = strip_answer_key(&task, &dest).unwrap();
        assert_eq!(
            written,
            vec![
                "instruction.md".to_string(),
                "task.toml".to_string(),
                "workspace/src/main.rs".to_string(),
            ]
        );
        assert!(dest.join("instruction.md").is_file());
        assert!(dest.join("workspace/src/main.rs").is_file());
        assert!(!dest.join("tests").exists());
        assert!(!dest.join("environment").exists());
        assert!(!dest.join("solution").exists());
        assert!(!dest.join("gold.patch").exists());
        assert!(is_leak_path("tests/test.sh"));
        assert!(is_leak_path("./environment/scorer.py"));
        assert!(is_leak_path("nested/gold.patch"));
        assert!(!is_leak_path("workspace/src/tests.rs"));
        assert!(strip_answer_key(&scratch.path().join("ghost"), &dest).is_err());
    }

    #[test]
    fn base_harness_materialises_four_empty_always_on_files() {
        let scratch = fixture("base");
        let adapter = adapter(&scratch).with_base_dir(scratch.path().join("h0"));
        let dir = adapter.base_harness().unwrap();
        for rel in BASE_HARNESS_FILES {
            let path = dir.join(rel);
            assert!(path.is_file(), "{rel} missing");
            assert_eq!(fs::read_to_string(path).unwrap(), "");
        }
        assert_eq!(base_harness_tree().len(), 4);
        assert_eq!(adapter.surface().name, "opencode-like");
        let prompts = adapter.prompts().unwrap();
        assert_eq!(prompts.domain_word, "office-work category");
        assert_eq!(prompts.deliverable_word, "workspace artifact");
        assert!(prompts.work.contains("Execution boundaries"));
        assert!(subset_profile("web")
            .unwrap()
            .work
            .contains("self-contained"));
        assert!(subset_profile("nope").is_err());
        assert!(
            WorkBuddyAdapter::with_subset(WorkBuddyRoots::new("x"), "sec")
                .prompts()
                .is_err()
        );
    }

    #[test]
    fn validate_tree_accepts_a_clean_surface_and_lists_every_problem() {
        let scratch = fixture("validate");
        let adapter = adapter(&scratch);
        let mut clean = BTreeMap::new();
        clean.insert("systemprompt.md".to_string(), "Be careful.".to_string());
        clean.insert(
            "skills/reconcile/SKILL.md".to_string(),
            "---\nname: reconcile\ndescription: reconciling ledgers\n---\n".to_string(),
        );
        adapter.validate_tree(&clean).unwrap();

        let mut dirty = BTreeMap::new();
        dirty.insert("tests/test.sh".to_string(), "x".to_string());
        dirty.insert("environment/scorer.py".to_string(), "x".to_string());
        dirty.insert("sub/gold.patch".to_string(), "x".to_string());
        dirty.insert("notes/loose.txt".to_string(), "x".to_string());
        dirty.insert("../escape.md".to_string(), "x".to_string());
        dirty.insert("C:/abs.md".to_string(), "x".to_string());
        dirty.insert("systemprompt.md".to_string(), "nul\0byte".to_string());
        let err = adapter.validate_tree(&dirty).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("answer key leaked"), "{message}");
        assert!(message.contains("tests/test.sh"), "{message}");
        assert!(message.contains("sub/gold.patch"), "{message}");
        assert!(message.contains("notes/loose.txt"), "{message}");
        assert!(message.contains(".."), "{message}");
        assert!(message.contains("relative forward-slash"), "{message}");
        assert!(message.contains("NUL byte"), "{message}");
    }

    #[test]
    fn jinja_gate_accepts_one_trailing_placeholder_only() {
        assert!(assert_jinja_safe("Do the work.\n\n{{ instruction }}").is_ok());
        assert!(assert_jinja_safe("x\n{{ instruction }}\n{{ instruction }}").is_err());
        let err = assert_jinja_safe("Use {{ name }} here.\n{{ instruction }}").unwrap_err();
        assert!(err.to_string().contains("Jinja brace pair"), "{err}");
        assert!(err.to_string().contains("line 1"), "{err}");
        assert!(assert_jinja_safe("no placeholder").is_err());
        assert!(assert_jinja_safe("{% if x %}\n{{ instruction }}").is_err());
        assert!(assert_jinja_safe("{{ instruction }}\ntrailing text").is_err());
        assert!(assert_jinja_safe("a { single } brace\n{{ instruction }}").is_ok());
    }

    #[test]
    fn unimplemented_methods_stay_errors_not_panics() {
        let scratch = fixture("unimpl");
        let adapter = adapter(&scratch);
        let run = scratch.path().join("run");
        assert!(matches!(
            BenchmarkAdapter::execute(&adapter, "task-a", None, "run-1", None),
            Err(AdapterError::Unimplemented(_))
        ));
        let score = BenchmarkAdapter::score(&adapter, &run, "task-a").unwrap_err();
        assert!(score.to_string().contains("not a zero"), "{score}");
        assert!(matches!(
            BenchmarkAdapter::deliverable_text(&adapter, &run),
            Err(AdapterError::Unimplemented(_))
        ));
    }
}
