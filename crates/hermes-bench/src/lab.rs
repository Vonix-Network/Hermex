//! LAB (harvey-labs) adapter: dataset discovery, task prompts, base tree, and
//! harness invariants.
//!
//! Ported from `harness2/benchmarks/lab.py` and `harness2/benchmarks/tasks.py`
//! (`discover("lab")` / `select(..., benchmark="lab")`). The dataset is public
//! (`github.com/harveyai/harvey-labs`) and is **not** vendored here — this module
//! reads a checkout from disk and never downloads. On disk a task is:
//!
//! ```text
//! <checkout>/tasks/<practice-area>/<task>/task.json
//! <checkout>/tasks/<practice-area>/<task>/documents/...
//! ```
//!
//! Upstream's discovery root is `lab_repo() / "tasks"`, while this crate's field
//! is named `dataset`; [`resolve_tasks_root`] accepts either the checkout root
//! (the directory holding `tasks/`) or `tasks/` itself, so both readings work.
//!
//! Three invariants this module enforces rather than assumes:
//!
//! - **`criteria` never reaches the prompt.** It is the answer key and it lives
//!   in the same `task.json` as the instructions, so the prompt is rendered from
//!   a parsed object with `criteria` removed — never from the raw file. Upstream
//!   says the same thing in one line: `_task_json` is "the ONLY place this
//!   adapter reads a task".
//! - **A task id is untrusted input.** It arrives from a split file or a CLI, so
//!   [`split_task_id`] rejects traversal instead of joining it onto a root.
//! - **A missing `task.json` is an error naming the path**, not an empty prompt
//!   that would silently grade an agent on nothing.
//!
//! Out of scope, because they need the upstream Python runner or a live model:
//! `execute`, `delivered`, `trajectory`, `deliverable_files`, `deliverable_text`,
//! and `score`. Those keep the trait defaults, which return
//! [`AdapterError::Unimplemented`] — an error, never a zero score.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Directory under a checkout root that holds `<practice-area>/<task>/`.
pub const TASKS_DIR: &str = "tasks";

/// The one file that defines a task, and the answer key's carrier.
pub const TASK_JSON: &str = "task.json";

/// Directory inside a task holding the data room.
pub const DOCUMENTS: &str = "documents";

/// Directory holding the unmodified tree a run starts from.
pub const BASE_HARNESS: &str = "base_harness";

/// Paths that must never appear in an agent-editable tree. Upstream declares
/// `leak_globs=("task.json",)` for LAB: the grading criteria live inside it.
pub const LEAK_GLOBS: &[&str] = &["task.json"];

/// Upstream `task_prompt(..., max_chars=12_000)`.
pub const PROMPT_MAX_CHARS: usize = 12_000;

/// The rendered prompt must say deliverables go here. Relative writes are not
/// auto-routed, so anything outside it is invisible to grading.
pub const OUTPUT_RULE: &str = "output/";

/// The rendered prompt must say binary documents are readable only this way.
pub const READ_DOC: &str = "read_doc.py";

/// Where a LAB checkout lives.
#[derive(Debug, Clone)]
pub struct LabRoots {
    /// Checkout root (holding `tasks/`), or the `tasks/` directory itself.
    pub dataset: PathBuf,
}

impl LabRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self {
            dataset: dataset.into(),
        }
    }
}

/// The directory that directly holds `<practice-area>/<task>/task.json`.
///
/// A `dataset` that already points at `tasks/` is used as-is; a checkout root is
/// descended into. Preferring the nested directory keeps `discover` correct for
/// both readings of [`LabRoots::dataset`].
pub fn resolve_tasks_root(dataset: &Path) -> PathBuf {
    let nested = dataset.join(TASKS_DIR);
    if nested.is_dir() {
        return nested;
    }
    dataset.to_path_buf()
}

/// Split a LAB task id into `(practice_area, task)`. Rejects path traversal.
pub fn split_task_id(task_id: &str) -> Result<(String, String), AdapterError> {
    if task_id.trim().is_empty() {
        return Err(AdapterError::Invalid("task id is empty".into()));
    }
    if task_id.contains("..") {
        return Err(AdapterError::Invalid(format!(
            "malformed LAB task id {task_id:?}: contains `..`"
        )));
    }
    if task_id.contains('\\') {
        return Err(AdapterError::Invalid(format!(
            "malformed LAB task id {task_id:?}: contains a backslash"
        )));
    }
    if task_id.starts_with('/') || task_id.starts_with('~') || task_id.contains(':') {
        return Err(AdapterError::Invalid(format!(
            "malformed LAB task id {task_id:?}: must be relative"
        )));
    }
    let (domain, task) = task_id.split_once('/').ok_or_else(|| {
        AdapterError::Invalid(format!(
            "malformed LAB task id {task_id:?} (expected '<practice-area>/<task>')"
        ))
    })?;
    if domain.is_empty() || task.is_empty() || task.contains('/') {
        return Err(AdapterError::Invalid(format!(
            "malformed LAB task id {task_id:?} (expected exactly '<practice-area>/<task>')"
        )));
    }
    Ok((domain.to_string(), task.to_string()))
}

/// Discover LAB task ids under `root`, stable sorted.
///
/// `root` is the directory holding `<practice-area>/<task>/task.json`; a checkout
/// root is accepted too. Mirrors upstream's `root.glob("*/*/task.json")`, so a
/// directory without `task.json` is not a task.
pub fn discover(root: &Path) -> Result<Vec<String>, AdapterError> {
    Ok(discover_map(root)?.into_keys().collect())
}

/// Task id to practice area, sorted by id.
fn discover_map(root: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
    let root = resolve_tasks_root(root);
    let mut tasks = BTreeMap::new();
    for domain_dir in read_sorted_dirs(&root)? {
        let domain = file_name_str(&domain_dir)?.to_string();
        for task_dir in read_sorted_dirs(&domain_dir)? {
            if !task_dir.join(TASK_JSON).is_file() {
                continue;
            }
            let task = file_name_str(&task_dir)?;
            let id = format!("{domain}/{task}");
            // A name the id grammar cannot express is not addressable, so it is
            // not a task — the same set upstream's glob yields after validation.
            if split_task_id(&id).is_err() {
                continue;
            }
            tasks.insert(id, domain.clone());
        }
    }
    if tasks.is_empty() {
        return Err(AdapterError::Invalid(format!(
            "No lab tasks found at {}. Run harness2-setup lab.",
            root.display()
        )));
    }
    Ok(tasks)
}

/// LAB behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct LabAdapter {
    pub roots: LabRoots,
}

impl LabAdapter {
    pub fn new(roots: LabRoots) -> Self {
        Self { roots }
    }

    fn tasks_root(&self) -> PathBuf {
        resolve_tasks_root(&self.roots.dataset)
    }

    /// The directory holding one task's `task.json` and `documents/`.
    fn task_dir(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        let (domain, task) = split_task_id(task_id)?;
        Ok(self.tasks_root().join(domain).join(task))
    }

    /// `task.json` parsed with `criteria` removed — the only place a task is read.
    fn task_json(&self, task_id: &str) -> Result<Value, AdapterError> {
        let path = self.task_dir(task_id)?.join(TASK_JSON);
        let text = fs::read_to_string(&path).map_err(|err| {
            AdapterError::Invalid(format!(
                "task.json missing or unreadable for {task_id}: {}: {err}",
                path.display()
            ))
        })?;
        let mut data: Value = serde_json::from_str(&text).map_err(|err| {
            AdapterError::Invalid(format!(
                "task.json for {task_id} is not valid JSON: {}: {err}",
                path.display()
            ))
        })?;
        if !data.is_object() {
            return Err(AdapterError::Invalid(format!(
                "task.json for {task_id} must be a JSON object: {}",
                path.display()
            )));
        }
        // The answer key shares a file with the instructions; strip it here so no
        // later step can accidentally render it.
        if let Some(obj) = data.as_object_mut() {
            obj.remove("criteria");
        }
        Ok(data)
    }
}

impl BenchmarkAdapter for LabAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let found = discover_map(&self.roots.dataset)?;
        // Upstream LAB splits are `all` / `train` / `test` only: a practice area
        // is not a split (unlike JobBench's profession filter), and this frozen
        // struct carries no split file.
        crate::tasks::select(&found, split, None, "lab")
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        Ok(split_task_id(task_id)?.0)
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let task = self.task_json(task_id)?;
        Ok(render_prompt(task_id, &task))
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        let candidate = self.tasks_root().join(BASE_HARNESS);
        if candidate.is_dir() {
            return Ok(candidate);
        }
        Err(AdapterError::Invalid(format!(
            "this LAB checkout has no base harness at {}; upstream composes it with the \
             opencode renderer at run time, so a checkout used without that renderer must \
             ship the unmodified tree there",
            candidate.display()
        )))
    }

    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let mut problems = Vec::new();
        let body = always_on_text(tree);
        if !body.contains(OUTPUT_RULE) {
            problems.push(format!(
                "the always-on harness text must say deliverables go to `output/<filename>` \
                 explicitly -- relative write/edit paths are NOT auto-routed and anything \
                 outside {OUTPUT_RULE} is invisible to grading"
            ));
        }
        if !body.contains(READ_DOC) {
            problems.push(
                "the always-on harness text must say .docx/.pdf/.pptx/.xlsx are readable only \
                 via `python3 scripts/read_doc.py <path>` -- the `read` tool cannot parse them \
                 and the agent will silently 'read' binary noise"
                    .to_string(),
            );
        }
        for path in tree.keys() {
            if matches_leak_glob(path) {
                problems.push(format!(
                    "answer key leaked into the tree: {path} (LAB's grading criteria live in \
                     {TASK_JSON})"
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(AdapterError::Invalid(problems.join(" | ")))
        }
    }
}

/// Concatenated text of the always-on files present in `tree`.
///
/// Upstream checks the rendered prompt on the opencode cell and `AGENTS.md` on
/// the codex cell; both are "the always-on text the agent sees every turn". This
/// crate's surfaces share the opencode-like always-on set, so the check is the
/// same one against that set, with absent files contributing nothing.
fn always_on_text(tree: &BTreeMap<String, String>) -> String {
    let surface = hermes_harness::surface::opencode_like();
    let mut out = String::new();
    for path in surface.always_on {
        let Some(body) = tree.get(*path) else {
            continue;
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(body);
    }
    out
}

/// Whether a tree path matches one of [`LEAK_GLOBS`], as upstream's
/// `assert_no_leak_paths` does (`fnmatch` against the relative path and against
/// `*/<pattern>`).
fn matches_leak_glob(path: &str) -> bool {
    let rel = path.replace('\\', "/");
    let rel = rel.trim_start_matches(['.', '/']);
    LEAK_GLOBS
        .iter()
        .any(|glob| rel == *glob || rel.ends_with(&format!("/{glob}")))
}

/// Render the answer-free markdown view of a task, upstream's frozen `tts_lab`
/// wording, capped at [`PROMPT_MAX_CHARS`] characters.
fn render_prompt(task_id: &str, task: &Value) -> String {
    let mut parts = vec![
        format!("# TASK {task_id}"),
        format!("**Title:** {}", json_str(task.get("title"))),
        format!("**Work type:** {}", json_str(task.get("work_type"))),
    ];
    if let Some(tags) = task.get("tags").and_then(Value::as_array) {
        if !tags.is_empty() {
            let joined = tags
                .iter()
                .map(|tag| match tag {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("**Tags:** {joined}"));
        }
    }
    parts.push(format!(
        "\n## Instructions\n{}",
        json_str(task.get("instructions")).trim()
    ));
    if let Some(deliverables) = task.get("deliverables").and_then(Value::as_object) {
        if !deliverables.is_empty() {
            let lines = deliverables
                .iter()
                .map(|(name, desc)| {
                    let desc = json_str(Some(desc));
                    if !desc.is_empty() && desc != *name {
                        format!("- `{name}` — {desc}")
                    } else {
                        format!("- `{name}`")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            parts.push(format!("\n## Deliverables\n{lines}"));
        }
    }
    let rendered = parts.join("\n\n");
    if rendered.chars().count() > PROMPT_MAX_CHARS {
        rendered.chars().take(PROMPT_MAX_CHARS).collect()
    } else {
        rendered
    }
}

fn json_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn read_sorted_dirs(root: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(root)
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

fn file_name_str(path: &Path) -> Result<&str, AdapterError> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AdapterError::Invalid(format!("non-utf8 path {}", path.display())))?;
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(AdapterError::Invalid(format!(
            "malformed path component {}",
            path.display()
        )));
    }
    Ok(name)
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Build a fixture checkout: two practice areas, three tasks, one stray dir,
    /// data rooms, and a base harness. Layout is the checkout-root form, so
    /// `resolve_tasks_root` has to find `tasks/`.
    fn fixture(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("hermes-lab-{label}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let tasks = root.join(TASKS_DIR);
        for (domain, task, body) in [
            (
                "antitrust-competition",
                "merger-memo",
                r#"{
                    "title": "Merger memo",
                    "work_type": "analyze",
                    "tags": ["antitrust", "memo"],
                    "instructions": "  Analyse the merger.  ",
                    "criteria": "SECRET ANSWER KEY",
                    "deliverables": {"memo.md": "the memo", "appendix.md": "appendix.md"}
                }"#,
            ),
            (
                "contracts",
                "review-msa",
                r#"{
                    "title": "MSA review",
                    "work_type": "review",
                    "instructions": "Review the MSA.",
                    "criteria": "SECRET ANSWER KEY"
                }"#,
            ),
            (
                "contracts",
                "draft-nda",
                r#"{
                    "title": "NDA",
                    "work_type": "draft",
                    "instructions": "Draft an NDA."
                }"#,
            ),
        ] {
            let dir = tasks.join(domain).join(task);
            fs::create_dir_all(dir.join(DOCUMENTS)).unwrap();
            fs::write(dir.join(TASK_JSON), body).unwrap();
        }
        // A directory with no task.json must be ignored by discover.
        fs::create_dir_all(tasks.join("contracts").join("stray")).unwrap();
        // The unmodified tree every run starts from.
        let base = tasks.join(BASE_HARNESS);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("systemprompt.md"), "base").unwrap();
        root
    }

    fn adapter(root: &Path) -> LabAdapter {
        LabAdapter::new(LabRoots::new(root))
    }

    fn clean_tree() -> BTreeMap<String, String> {
        let mut tree = BTreeMap::new();
        tree.insert(
            "systemprompt.md".to_string(),
            "Write every deliverable to output/<filename>.\nRead .docx with \
             `python3 scripts/read_doc.py <path>`.\n"
                .to_string(),
        );
        tree.insert("guardrails.md".to_string(), String::new());
        tree
    }

    #[test]
    fn discover_finds_tasks_in_stable_order() {
        let root = fixture("discover");
        let found = discover(&root).unwrap();
        assert_eq!(
            found,
            vec![
                "antitrust-competition/merger-memo",
                "contracts/draft-nda",
                "contracts/review-msa"
            ]
        );
        // The same discovery works when `dataset` already points at `tasks/`.
        assert_eq!(discover(&root.join(TASKS_DIR)).unwrap(), found);
    }

    #[test]
    fn discover_ignores_dirs_without_task_json() {
        let root = fixture("stray");
        let found = discover(&root).unwrap();
        assert!(!found.iter().any(|id| id.contains("stray")), "{found:?}");
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn empty_dataset_names_the_setup_command() {
        let root = std::env::temp_dir().join("hermes-lab-absent-does-not-exist");
        let err = discover(&root).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("No lab tasks found"), "{message}");
        assert!(message.contains("harness2-setup lab."), "{message}");
    }

    #[test]
    fn tasks_all_is_sorted_and_other_splits_need_a_file() {
        let root = fixture("splits");
        let adapter = adapter(&root);
        assert_eq!(
            adapter.tasks("all").unwrap(),
            vec![
                "antitrust-competition/merger-memo",
                "contracts/draft-nda",
                "contracts/review-msa"
            ]
        );
        let err = adapter.tasks("train").unwrap_err();
        assert!(err.to_string().contains("--split-file"), "{err}");
        // A practice area is not a split, unlike JobBench's profession filter.
        let err = adapter.tasks("contracts").unwrap_err();
        assert!(err.to_string().contains("Unknown split"), "{err}");
    }

    #[test]
    fn domain_of_is_the_practice_area_and_ids_are_validated() {
        let adapter = adapter(Path::new("unused"));
        assert_eq!(
            adapter
                .domain_of("antitrust-competition/merger-memo")
                .unwrap(),
            "antitrust-competition"
        );
        for bad in [
            "../etc/passwd",
            "contracts/../x",
            "/contracts/x",
            "contracts",
            "",
        ] {
            assert!(split_task_id(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn task_prompt_renders_the_answer_free_view() {
        let root = fixture("prompt");
        let prompt = adapter(&root)
            .task_prompt("antitrust-competition/merger-memo")
            .unwrap();
        assert!(
            prompt.contains("# TASK antitrust-competition/merger-memo"),
            "{prompt}"
        );
        assert!(prompt.contains("**Title:** Merger memo"), "{prompt}");
        assert!(prompt.contains("**Work type:** analyze"), "{prompt}");
        assert!(prompt.contains("**Tags:** antitrust, memo"), "{prompt}");
        assert!(
            prompt.contains("## Instructions\nAnalyse the merger."),
            "{prompt}"
        );
        assert!(prompt.contains("- `memo.md` — the memo"), "{prompt}");
        assert!(prompt.contains("- `appendix.md`\n"), "{prompt}");
        assert!(!prompt.contains("SECRET ANSWER KEY"), "{prompt}");
        assert!(!prompt.contains("criteria"), "{prompt}");
    }

    #[test]
    fn task_prompt_omits_empty_sections() {
        let root = fixture("plain");
        let prompt = adapter(&root).task_prompt("contracts/draft-nda").unwrap();
        assert!(!prompt.contains("**Tags:**"), "{prompt}");
        assert!(!prompt.contains("## Deliverables"), "{prompt}");
        assert!(prompt.contains("Draft an NDA."), "{prompt}");
    }

    #[test]
    fn task_prompt_is_capped_at_twelve_thousand_chars() {
        let root = fixture("cap");
        let dir = root.join(TASKS_DIR).join("contracts").join("huge");
        fs::create_dir_all(&dir).unwrap();
        let long = "x".repeat(PROMPT_MAX_CHARS * 2);
        fs::write(
            dir.join(TASK_JSON),
            serde_json::json!({"title": "Huge", "instructions": long}).to_string(),
        )
        .unwrap();
        let prompt = adapter(&root).task_prompt("contracts/huge").unwrap();
        assert_eq!(prompt.chars().count(), PROMPT_MAX_CHARS);
    }

    #[test]
    fn missing_task_json_names_the_path() {
        let root = fixture("missing");
        let err = adapter(&root).task_prompt("contracts/nope").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("task.json"), "{message}");
        assert!(message.contains("contracts"), "{message}");
        assert!(message.contains("nope"), "{message}");
    }

    #[test]
    fn invalid_json_is_an_error_not_an_empty_prompt() {
        let root = fixture("badjson");
        let dir = root.join(TASKS_DIR).join("contracts").join("torn");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(TASK_JSON), "{ not json").unwrap();
        let err = adapter(&root).task_prompt("contracts/torn").unwrap_err();
        assert!(err.to_string().contains("not valid JSON"), "{err}");
    }

    #[test]
    fn base_harness_is_found_and_absence_is_an_error() {
        let root = fixture("base");
        let base = adapter(&root).base_harness().unwrap();
        assert!(base.ends_with(BASE_HARNESS));
        assert!(base.is_dir());

        let bare = std::env::temp_dir().join(format!(
            "hermes-lab-nobase-{}-{:?}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
        ));
        let dir = bare.join(TASKS_DIR).join("contracts").join("task1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(TASK_JSON),
            serde_json::json!({"title": "T", "instructions": "Do it."}).to_string(),
        )
        .unwrap();
        let err = adapter(&bare).base_harness().unwrap_err();
        assert!(err.to_string().contains(BASE_HARNESS), "{err}");
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn validate_tree_accepts_a_tree_with_both_rules() {
        adapter(Path::new("unused"))
            .validate_tree(&clean_tree())
            .unwrap();
    }

    #[test]
    fn validate_tree_lists_every_problem() {
        let mut tree = BTreeMap::new();
        tree.insert("systemprompt.md".to_string(), "be helpful".to_string());
        tree.insert("guardrails.md".to_string(), "be careful".to_string());
        let err = adapter(Path::new("unused"))
            .validate_tree(&tree)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("output/<filename>"), "{message}");
        assert!(message.contains("read_doc.py"), "{message}");
    }

    #[test]
    fn validate_tree_rejects_the_answer_key() {
        let adapter = adapter(Path::new("unused"));
        let mut tree = clean_tree();
        tree.insert(TASK_JSON.to_string(), "{\"criteria\":\"x\"}".to_string());
        let err = adapter.validate_tree(&tree).unwrap_err();
        assert!(err.to_string().contains(TASK_JSON), "{err}");

        let mut nested = clean_tree();
        nested.insert(
            "skills/leak/task.json".to_string(),
            "{\"criteria\":\"x\"}".to_string(),
        );
        assert!(adapter.validate_tree(&nested).is_err());
    }

    #[test]
    fn unimplemented_operations_are_errors_not_zero_scores() {
        let root = fixture("unimpl");
        let adapter = adapter(&root);
        let run = root.join("run");
        assert!(matches!(
            BenchmarkAdapter::execute(&adapter, "contracts/review-msa", None, "r1", None),
            Err(AdapterError::Unimplemented(_))
        ));
        assert!(matches!(
            BenchmarkAdapter::delivered(&adapter, &run),
            Err(AdapterError::Unimplemented(_))
        ));
        assert!(matches!(
            BenchmarkAdapter::trajectory(&adapter, &run, 200),
            Err(AdapterError::Unimplemented(_))
        ));
        assert!(matches!(
            BenchmarkAdapter::deliverable_text(&adapter, &run),
            Err(AdapterError::Unimplemented(_))
        ));
        let score = BenchmarkAdapter::score(&adapter, &run, "contracts/review-msa").unwrap_err();
        assert!(matches!(score, AdapterError::Unimplemented(_)));
        assert!(score.to_string().contains("not a zero"));
    }
}
