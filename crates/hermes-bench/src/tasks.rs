//! Task-list benchmark adapter.
//!
//! `discover` and `select` follow `benchmarks/tasks.py`: find dataset task ids
//! and apply an `all` / `train` / `test` split file. Prompt text follows the
//! benchmark adapters that sit on top of that discovery (JobBench instructions,
//! Lab `task.json` with `criteria` removed, WorkBuddy `instruction.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::adapter::{AdapterError, BenchmarkAdapter};

/// Name used by the brief for this adapter. It is a benchmark adapter, not a process launcher.
pub type TasksSubstrate = TasksAdapter;

/// Roots of the three datasets `discover` knows how to walk.
#[derive(Debug, Clone)]
pub struct DatasetRoots {
    pub jb_repo: PathBuf,
    pub lab_repo: PathBuf,
    pub wb_repo: PathBuf,
}

/// One explicit task, used when a dataset checkout is not on disk.
#[derive(Debug, Clone)]
pub struct TaskEntry {
    pub id: String,
    pub domain: String,
    pub prompt: String,
}

impl TaskEntry {
    /// Build an in-memory task. The prompt is stored as the agent-facing text.
    pub fn new(
        id: impl Into<String>,
        domain: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            domain: domain.into(),
            prompt: prompt.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct TaskRec {
    domain: String,
    prompt: String,
    files: Option<PathBuf>,
}

/// Task catalog plus the harness invariants for that catalog.
#[derive(Debug, Clone)]
pub struct TasksAdapter {
    benchmark: String,
    catalog: BTreeMap<String, TaskRec>,
    split_file: Option<PathBuf>,
    base_harness: PathBuf,
    required_paths: Vec<String>,
}

impl TasksAdapter {
    /// Catalog owned by the caller. `benchmark` is the split-file `benchmark` field.
    pub fn in_memory(
        benchmark: impl Into<String>,
        entries: Vec<TaskEntry>,
        base_harness: impl Into<PathBuf>,
    ) -> Result<Self, AdapterError> {
        let mut catalog = BTreeMap::new();
        for entry in entries {
            validate_task_id(&entry.id)?;
            if entry.domain.trim().is_empty() {
                return Err(AdapterError::Invalid(format!(
                    "task {}: domain must be a nonempty string",
                    entry.id
                )));
            }
            if catalog.contains_key(&entry.id) {
                return Err(AdapterError::Invalid(format!(
                    "duplicate task id {}",
                    entry.id
                )));
            }
            catalog.insert(
                entry.id,
                TaskRec {
                    domain: entry.domain.trim().to_string(),
                    prompt: entry.prompt,
                    files: None,
                },
            );
        }
        Ok(Self {
            benchmark: benchmark.into(),
            catalog,
            split_file: None,
            base_harness: base_harness.into(),
            required_paths: vec!["systemprompt.md".to_string()],
        })
    }

    /// Walk a dataset checkout and load each task's agent-facing prompt.
    pub fn from_dataset(
        bench: &str,
        subset: Option<&str>,
        roots: &DatasetRoots,
        base_harness: impl Into<PathBuf>,
    ) -> Result<Self, AdapterError> {
        let found = discover(bench, subset, roots)?;
        let benchmark = split_benchmark_name(bench, subset)?;
        let mut catalog = BTreeMap::new();
        for (id, domain) in found {
            let (prompt, files) = load_prompt(bench, subset, roots, &id)?;
            catalog.insert(
                id,
                TaskRec {
                    domain,
                    prompt,
                    files,
                },
            );
        }
        Ok(Self {
            benchmark,
            catalog,
            split_file: None,
            base_harness: base_harness.into(),
            required_paths: vec!["systemprompt.md".to_string()],
        })
    }

    /// Attach a split file. `tasks("train")` and `tasks("test")` require one.
    pub fn set_split_file(&mut self, path: Option<PathBuf>) {
        self.split_file = path;
    }

    /// Replace the harness paths `validate_tree` requires to be present and non-empty.
    pub fn with_required_paths(mut self, paths: Vec<String>) -> Self {
        self.required_paths = paths;
        self
    }

    fn record(&self, task_id: &str) -> Result<&TaskRec, AdapterError> {
        self.catalog
            .get(task_id)
            .ok_or_else(|| AdapterError::Invalid(format!("unknown task id '{task_id}'")))
    }

    fn domain_map(&self) -> BTreeMap<String, String> {
        self.catalog
            .iter()
            .map(|(id, rec)| (id.clone(), rec.domain.clone()))
            .collect()
    }
}

impl BenchmarkAdapter for TasksAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        select(
            &self.domain_map(),
            split,
            self.split_file.as_deref(),
            &self.benchmark,
        )
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        Ok(self.record(task_id)?.domain.clone())
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        Ok(self.record(task_id)?.prompt.clone())
    }

    fn task_files(&self, task_id: &str) -> Result<Option<PathBuf>, AdapterError> {
        Ok(self.record(task_id)?.files.clone())
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        Ok(self.base_harness.clone())
    }

    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let mut problems = Vec::new();
        for path in tree.keys() {
            if let Err(problem) = check_rel_path(path) {
                problems.push(problem);
            }
        }
        for required in &self.required_paths {
            match tree.get(required) {
                None => problems.push(format!("missing required harness file {required}")),
                Some(body) if body.trim().is_empty() => {
                    problems.push(format!("{required} must be non-empty"));
                }
                Some(_) => {}
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(AdapterError::Invalid(problems.join("\n")))
        }
    }
}

/// Task id to dataset domain, sorted by id.
///
/// `jb` reads `dataset/main/*/*/task_folder/TASK_INSTRUCTIONS.txt`.
/// `lab` reads `tasks/*/*/task.json`.
/// `wb` reads `datasets/wb-bench-{subset}-v1.0/tasks/*/task.toml` for
/// `office`, `web`, or `code`.
pub fn discover(
    bench: &str,
    subset: Option<&str>,
    roots: &DatasetRoots,
) -> Result<BTreeMap<String, String>, AdapterError> {
    let (tasks, root, message_subset) = match bench {
        "jb" => {
            let root = roots.jb_repo.join("dataset").join("main");
            (discover_jb(&root)?, root, subset)
        }
        "lab" => {
            let root = roots.lab_repo.join("tasks");
            (discover_lab(&root)?, root, subset)
        }
        "wb" if matches!(subset, Some("office" | "web" | "code")) => {
            let subset = subset.unwrap_or("office");
            let root = roots
                .wb_repo
                .join("datasets")
                .join(format!("wb-bench-{subset}-v1.0"))
                .join("tasks");
            (discover_wb(&root, subset)?, root, Some(subset))
        }
        _ => {
            return Err(AdapterError::Invalid(format!(
                "Unknown benchmark/subset: {bench}/{}",
                subset.unwrap_or("None")
            )));
        }
    };
    if tasks.is_empty() {
        return Err(AdapterError::Invalid(missing_tasks_message(
            bench,
            message_subset,
            &root,
        )));
    }
    Ok(tasks)
}

/// Apply an `all` / `train` / `test` split. Without a file, only `all` is valid.
pub fn select(
    tasks: &BTreeMap<String, String>,
    split: &str,
    path: Option<&Path>,
    benchmark: &str,
) -> Result<Vec<String>, AdapterError> {
    if split != "all" && split != "train" && split != "test" {
        return Err(AdapterError::Invalid(format!(
            "Unknown split '{split}'; use all, train, or test"
        )));
    }
    let Some(path) = path else {
        if split != "all" {
            return Err(AdapterError::Invalid(
                "--split train/test requires --split-file; create one with python scripts/split_tasks.py, or use --split all"
                    .to_string(),
            ));
        }
        return Ok(tasks.keys().cloned().collect());
    };

    let text = read_lossy(path)?;
    let data: Value = serde_json::from_str(&text).map_err(|_| {
        AdapterError::Invalid(format!(
            "{}: expected a split for {benchmark}",
            path.display()
        ))
    })?;
    let Some(obj) = data.as_object() else {
        return Err(AdapterError::Invalid(format!(
            "{}: expected a split for {benchmark}",
            path.display()
        )));
    };
    if obj.get("benchmark").and_then(Value::as_str) != Some(benchmark) {
        return Err(AdapterError::Invalid(format!(
            "{}: expected a split for {benchmark}",
            path.display()
        )));
    }
    let train = parse_id_list(path, "train", obj.get("train"))?;
    let test = parse_id_list(path, "test", obj.get("test"))?;
    let train_set: BTreeSet<&str> = train.iter().map(String::as_str).collect();
    let test_set: BTreeSet<&str> = test.iter().map(String::as_str).collect();
    if train_set.intersection(&test_set).next().is_some() {
        return Err(AdapterError::Invalid(format!(
            "{}: train and test overlap",
            path.display()
        )));
    }
    let mut unknown: Vec<&str> = train_set
        .union(&test_set)
        .copied()
        .filter(|id| !tasks.contains_key(*id))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        let shown = unknown
            .iter()
            .take(5)
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AdapterError::Invalid(format!(
            "{}: task IDs absent from the dataset: [{shown}]",
            path.display()
        )));
    }
    let mut chosen = if split == "all" {
        train_set
            .union(&test_set)
            .copied()
            .map(str::to_string)
            .collect::<Vec<_>>()
    } else if split == "train" {
        train
    } else {
        test
    };
    chosen.sort();
    Ok(chosen)
}

fn split_benchmark_name(bench: &str, subset: Option<&str>) -> Result<String, AdapterError> {
    match bench {
        "jb" => Ok("jb".to_string()),
        "lab" => Ok("lab".to_string()),
        "wb" => {
            let subset = subset.ok_or_else(|| {
                AdapterError::Invalid("Unknown benchmark/subset: wb/None".to_string())
            })?;
            Ok(format!("wb-{subset}"))
        }
        _ => Err(AdapterError::Invalid(format!(
            "Unknown benchmark/subset: {bench}/{}",
            subset.unwrap_or("None")
        ))),
    }
}

fn load_prompt(
    bench: &str,
    subset: Option<&str>,
    roots: &DatasetRoots,
    id: &str,
) -> Result<(String, Option<PathBuf>), AdapterError> {
    validate_task_id(id)?;
    match bench {
        "jb" => {
            let dir = roots
                .jb_repo
                .join("dataset")
                .join("main")
                .join(id)
                .join("task_folder");
            let text = read_lossy(&dir.join("TASK_INSTRUCTIONS.txt"))?;
            Ok((text, Some(dir)))
        }
        "lab" => {
            let dir = roots.lab_repo.join("tasks").join(id);
            let text = read_lossy(&dir.join("task.json"))?;
            let prompt = render_lab_prompt(id, &text, 12_000)?;
            let docs = dir.join("documents");
            let files = docs.is_dir().then_some(docs);
            Ok((prompt, files))
        }
        "wb" => {
            let subset = subset.ok_or_else(|| {
                AdapterError::Invalid("wb subset is required to read instruction.md".to_string())
            })?;
            let dir = roots
                .wb_repo
                .join("datasets")
                .join(format!("wb-bench-{subset}-v1.0"))
                .join("tasks")
                .join(id);
            let text = read_lossy(&dir.join("instruction.md"))?;
            Ok((text, Some(dir)))
        }
        _ => Err(AdapterError::Invalid(format!(
            "Unknown benchmark/subset: {bench}/{}",
            subset.unwrap_or("None")
        ))),
    }
}

fn render_lab_prompt(
    task_id: &str,
    json_text: &str,
    max_chars: usize,
) -> Result<String, AdapterError> {
    let mut data: Value = serde_json::from_str(json_text)
        .map_err(|err| AdapterError::Invalid(format!("task.json for {task_id}: {err}")))?;
    if let Some(obj) = data.as_object_mut() {
        obj.remove("criteria");
    }
    let title = json_str(data.get("title"));
    let work_type = json_str(data.get("work_type"));
    let mut parts = vec![
        format!("# TASK {task_id}"),
        format!("**Title:** {title}"),
        format!("**Work type:** {work_type}"),
    ];
    if let Some(tags) = data.get("tags").and_then(Value::as_array) {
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
    let instructions = json_str(data.get("instructions"));
    parts.push(format!("\n## Instructions\n{}", instructions.trim()));
    if let Some(deliverables) = data.get("deliverables").and_then(Value::as_object) {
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
    if rendered.chars().count() > max_chars {
        Ok(rendered.chars().take(max_chars).collect())
    } else {
        Ok(rendered)
    }
}

fn json_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn discover_jb(root: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
    let mut tasks = BTreeMap::new();
    for domain_dir in read_sorted_dirs(root)? {
        let domain = file_name_str(&domain_dir)?;
        for task_dir in read_sorted_dirs(&domain_dir)? {
            let marker = task_dir.join("task_folder").join("TASK_INSTRUCTIONS.txt");
            if !marker.is_file() {
                continue;
            }
            let task = file_name_str(&task_dir)?;
            let id = format!("{domain}/{task}");
            tasks.insert(id, domain.to_string());
        }
    }
    Ok(tasks)
}

fn discover_lab(root: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
    let mut tasks = BTreeMap::new();
    for domain_dir in read_sorted_dirs(root)? {
        let domain = file_name_str(&domain_dir)?;
        for task_dir in read_sorted_dirs(&domain_dir)? {
            if !task_dir.join("task.json").is_file() {
                continue;
            }
            let task = file_name_str(&task_dir)?;
            let id = format!("{domain}/{task}");
            tasks.insert(id, domain.to_string());
        }
    }
    Ok(tasks)
}

fn discover_wb(root: &Path, subset: &str) -> Result<BTreeMap<String, String>, AdapterError> {
    let field = if subset == "code" { "role" } else { "category" };
    let mut tasks = BTreeMap::new();
    for task_dir in read_sorted_dirs(root)? {
        let toml_path = task_dir.join("task.toml");
        if !toml_path.is_file() {
            continue;
        }
        let text = read_lossy(&toml_path)?;
        let domain = match metadata_string(&text, field) {
            Ok(Some(value)) if !value.trim().is_empty() => value.trim().to_string(),
            Ok(_) => {
                return Err(AdapterError::Invalid(format!(
                    "{}: metadata.{field} must be a nonempty string",
                    toml_path.display()
                )));
            }
            Err(err) => {
                return Err(AdapterError::Invalid(format!(
                    "{}: {err}",
                    toml_path.display()
                )));
            }
        };
        let instructions = task_dir.join("instruction.md");
        if !instructions.is_file() {
            return Err(AdapterError::Invalid(format!(
                "Missing task instructions: {}",
                instructions.display()
            )));
        }
        let name = file_name_str(&task_dir)?.to_string();
        tasks.insert(name, domain);
    }
    Ok(tasks)
}

fn missing_tasks_message(bench: &str, subset: Option<&str>, root: &Path) -> String {
    let mut message = format!(
        "No {bench} tasks found at {}. Run harness2-setup {bench}",
        root.display()
    );
    if let Some(subset) = subset {
        message.push_str(" --subset ");
        message.push_str(subset);
    }
    message.push('.');
    message
}

fn parse_id_list(
    path: &Path,
    name: &str,
    value: Option<&Value>,
) -> Result<Vec<String>, AdapterError> {
    let Some(Value::Array(items)) = value else {
        return Err(AdapterError::Invalid(format!(
            "{}: {name} must be a list of task IDs",
            path.display()
        )));
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_str() else {
            return Err(AdapterError::Invalid(format!(
                "{}: {name} must be a list of task IDs",
                path.display()
            )));
        };
        if ids.iter().any(|existing| existing == id) {
            return Err(AdapterError::Invalid(format!(
                "{}: duplicate task IDs in {name}",
                path.display()
            )));
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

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
                    other => {
                        return Err(format!("unsupported string escape \\{other}"));
                    }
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

fn read_lossy(path: &Path) -> Result<String, AdapterError> {
    let bytes = fs::read(path)
        .map_err(|err| AdapterError::Invalid(format!("cannot read {}: {err}", path.display())))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn validate_task_id(id: &str) -> Result<(), AdapterError> {
    if id.is_empty()
        || id.contains('\\')
        || id.contains('\0')
        || id.starts_with('/')
        || id
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(AdapterError::Invalid(format!("malformed task id '{id}'")));
    }
    Ok(())
}

fn check_rel_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty path".to_string());
    }
    if path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
    {
        return Err(format!(
            "{path}: path must be a relative forward-slash path"
        ));
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!("{path}: path must not contain '.' or '..'"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::adapter::BenchmarkAdapter;

    fn sample_adapter(base: &Path) -> TasksAdapter {
        TasksAdapter::in_memory(
            "tasks",
            vec![
                TaskEntry::new("ledger-2", "accounting", "Sum ledger two."),
                TaskEntry::new("ledger-1", "accounting", "Sum every signed amount."),
                TaskEntry::new("memo-9", "writing", "Draft the memo."),
            ],
            base,
        )
        .expect("adapter")
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "hermes-bench-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temp");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn domain_of_and_task_prompt() {
        let root = TempDir::new("mem");
        let adapter = sample_adapter(root.path());
        assert_eq!(adapter.domain_of("ledger-1").unwrap(), "accounting");
        assert_eq!(adapter.domain_of("memo-9").unwrap(), "writing");
        assert_eq!(
            adapter.task_prompt("ledger-1").unwrap(),
            "Sum every signed amount."
        );
        let missing = adapter.domain_of("nope").unwrap_err();
        assert!(missing.to_string().contains("unknown task id"));
        assert!(adapter.task_prompt("nope").is_err());
        assert_eq!(adapter.task_files("ledger-1").unwrap(), None);
    }

    #[test]
    fn validate_tree_accepts_a_system_prompt() {
        let root = TempDir::new("ok-tree");
        let adapter = sample_adapter(root.path());
        let mut tree = BTreeMap::new();
        tree.insert(
            "systemprompt.md".to_string(),
            "Reconcile the ledger.\n".to_string(),
        );
        tree.insert(
            "skills/demo/SKILL.md".to_string(),
            "name: demo\n".to_string(),
        );
        assert!(adapter.validate_tree(&tree).is_ok());
    }

    #[test]
    fn validate_tree_lists_every_problem() {
        let root = TempDir::new("bad-tree");
        let adapter = sample_adapter(root.path());
        let mut tree = BTreeMap::new();
        tree.insert("../secret".to_string(), "x".to_string());
        tree.insert("systemprompt.md".to_string(), "   ".to_string());
        tree.insert("C:/abs.md".to_string(), "nope".to_string());
        let err = adapter.validate_tree(&tree).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(".."), "{message}");
        assert!(
            message.contains("systemprompt.md must be non-empty"),
            "{message}"
        );
        assert!(message.contains("C:/abs.md"), "{message}");
    }

    #[test]
    fn split_all_is_sorted_and_train_requires_a_file() {
        let root = TempDir::new("split-all");
        let adapter = sample_adapter(root.path());
        assert_eq!(
            adapter.tasks("all").unwrap(),
            vec!["ledger-1", "ledger-2", "memo-9"]
        );
        let err = adapter.tasks("train").unwrap_err();
        assert!(err.to_string().contains("--split-file"), "{err}");
        let bad = adapter.tasks("dev").unwrap_err();
        assert!(bad.to_string().contains("Unknown split 'dev'"), "{bad}");
    }

    #[test]
    fn split_file_selects_train_and_rejects_overlap() {
        let root = TempDir::new("split-file");
        let mut adapter = sample_adapter(root.path());
        let path = root.path().join("split.json");
        fs::write(
            &path,
            r#"{"benchmark":"tasks","train":["memo-9","ledger-1"],"test":["ledger-2"]}"#,
        )
        .unwrap();
        adapter.set_split_file(Some(path.clone()));
        assert_eq!(adapter.tasks("train").unwrap(), vec!["ledger-1", "memo-9"]);
        assert_eq!(adapter.tasks("test").unwrap(), vec!["ledger-2"]);
        assert_eq!(
            adapter.tasks("all").unwrap(),
            vec!["ledger-1", "ledger-2", "memo-9"]
        );

        let overlap = root.path().join("overlap.json");
        fs::write(
            &overlap,
            r#"{"benchmark":"tasks","train":["ledger-1"],"test":["ledger-1"]}"#,
        )
        .unwrap();
        adapter.set_split_file(Some(overlap));
        let err = adapter.tasks("all").unwrap_err();
        assert!(err.to_string().contains("overlap"), "{err}");

        let wrong = root.path().join("wrong.json");
        fs::write(
            &wrong,
            r#"{"benchmark":"other","train":["ledger-1"],"test":[]}"#,
        )
        .unwrap();
        adapter.set_split_file(Some(wrong));
        let err = adapter.tasks("all").unwrap_err();
        assert!(
            err.to_string().contains("expected a split for tasks"),
            "{err}"
        );
    }

    #[test]
    fn select_rejects_duplicate_and_unknown_ids() {
        let mut tasks = BTreeMap::new();
        tasks.insert("a".to_string(), "d".to_string());
        let root = TempDir::new("dup");
        let dup = root.path().join("dup.json");
        fs::write(&dup, r#"{"benchmark":"jb","train":["a","a"],"test":[]}"#).unwrap();
        let err = select(&tasks, "train", Some(&dup), "jb").unwrap_err();
        assert!(
            err.to_string().contains("duplicate task IDs in train"),
            "{err}"
        );

        let unknown = root.path().join("unknown.json");
        fs::write(
            &unknown,
            r#"{"benchmark":"jb","train":["missing"],"test":[]}"#,
        )
        .unwrap();
        let err = select(&tasks, "all", Some(&unknown), "jb").unwrap_err();
        assert!(
            err.to_string()
                .contains("task IDs absent from the dataset: ['missing']"),
            "{err}"
        );
    }

    #[test]
    fn discover_jb_maps_domain_and_rejects_unknown_benchmark() {
        let root = TempDir::new("jb");
        let task = root
            .path()
            .join("dataset")
            .join("main")
            .join("accounting")
            .join("task1")
            .join("task_folder");
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("TASK_INSTRUCTIONS.txt"), "Do the books.\n").unwrap();
        let roots = DatasetRoots {
            jb_repo: root.path().to_path_buf(),
            lab_repo: root.path().join("missing-lab"),
            wb_repo: root.path().join("missing-wb"),
        };
        let found = discover("jb", None, &roots).unwrap();
        assert_eq!(
            found.get("accounting/task1").map(String::as_str),
            Some("accounting")
        );
        let adapter =
            TasksAdapter::from_dataset("jb", None, &roots, root.path().join("base")).unwrap();
        assert_eq!(adapter.domain_of("accounting/task1").unwrap(), "accounting");
        assert_eq!(
            adapter.task_prompt("accounting/task1").unwrap(),
            "Do the books.\n"
        );
        let files = adapter.task_files("accounting/task1").unwrap().unwrap();
        assert!(files.ends_with("task_folder"));
        let err = discover("nope", None, &roots).unwrap_err();
        assert!(
            err.to_string()
                .contains("Unknown benchmark/subset: nope/None"),
            "{err}"
        );
    }

    #[test]
    fn discover_wb_metadata_and_missing_instructions() {
        let root = TempDir::new("wb");
        let tasks = root
            .path()
            .join("datasets")
            .join("wb-bench-office-v1.0")
            .join("tasks");
        let ok = tasks.join("alpha");
        fs::create_dir_all(&ok).unwrap();
        fs::write(
            ok.join("task.toml"),
            "[metadata]\ncategory = \"finance\" # unit\nrole = \"analyst\"\n",
        )
        .unwrap();
        fs::write(ok.join("instruction.md"), "File the report.\n").unwrap();
        let broken = tasks.join("beta");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("task.toml"), "[metadata]\ncategory = \"\"\n").unwrap();
        let roots = DatasetRoots {
            jb_repo: root.path().join("jb"),
            lab_repo: root.path().join("lab"),
            wb_repo: root.path().to_path_buf(),
        };
        let err = discover("wb", Some("office"), &roots).unwrap_err();
        assert!(
            err.to_string()
                .contains("metadata.category must be a nonempty string"),
            "{err}"
        );

        fs::remove_dir_all(&broken).unwrap();
        let missing_doc = tasks.join("gamma");
        fs::create_dir_all(&missing_doc).unwrap();
        fs::write(
            missing_doc.join("task.toml"),
            "[metadata]\ncategory = \"ops\"\n",
        )
        .unwrap();
        let err = discover("wb", Some("office"), &roots).unwrap_err();
        assert!(
            err.to_string().contains("Missing task instructions"),
            "{err}"
        );

        fs::remove_dir_all(&missing_doc).unwrap();
        let found = discover("wb", Some("office"), &roots).unwrap();
        assert_eq!(found.get("alpha").map(String::as_str), Some("finance"));
        let adapter =
            TasksAdapter::from_dataset("wb", Some("office"), &roots, root.path().join("base"))
                .unwrap();
        assert_eq!(adapter.domain_of("alpha").unwrap(), "finance");
        assert_eq!(adapter.task_prompt("alpha").unwrap(), "File the report.\n");
        assert_eq!(adapter.benchmark, "wb-office");
    }

    #[test]
    fn lab_prompt_strips_criteria() {
        let root = TempDir::new("lab");
        let dir = root.path().join("tasks").join("tax").join("memo");
        fs::create_dir_all(dir.join("documents")).unwrap();
        fs::write(
            dir.join("task.json"),
            r#"{
                "title": "Memo",
                "work_type": "draft",
                "tags": ["tax"],
                "instructions": "Write a memo.",
                "criteria": "SECRET ANSWER",
                "deliverables": {"memo.md": "the memo"}
            }"#,
        )
        .unwrap();
        let roots = DatasetRoots {
            jb_repo: root.path().join("jb"),
            lab_repo: root.path().to_path_buf(),
            wb_repo: root.path().join("wb"),
        };
        let adapter =
            TasksAdapter::from_dataset("lab", None, &roots, root.path().join("base")).unwrap();
        let prompt = adapter.task_prompt("tax/memo").unwrap();
        assert!(prompt.contains("# TASK tax/memo"), "{prompt}");
        assert!(prompt.contains("Write a memo."), "{prompt}");
        assert!(prompt.contains("`memo.md`"), "{prompt}");
        assert!(!prompt.contains("SECRET ANSWER"), "{prompt}");
        assert!(adapter
            .task_files("tax/memo")
            .unwrap()
            .unwrap()
            .ends_with("documents"));
        assert_eq!(adapter.base_harness().unwrap(), root.path().join("base"));
    }

    #[test]
    fn base_harness_returns_the_configured_path() {
        let root = TempDir::new("base");
        let base = root.path().join("base");
        let adapter = sample_adapter(&base);
        assert_eq!(adapter.base_harness().unwrap(), base);
    }

    #[test]
    fn unimplemented_methods_return_err() {
        let root = TempDir::new("unimpl");
        let adapter = sample_adapter(root.path());
        let run = root.path().join("run");
        let execute = BenchmarkAdapter::execute(&adapter, "ledger-1", None, "run-1", None);
        assert!(matches!(execute, Err(AdapterError::Unimplemented(_))));
        let delivered = BenchmarkAdapter::delivered(&adapter, &run);
        assert!(matches!(delivered, Err(AdapterError::Unimplemented(_))));
        let trajectory = BenchmarkAdapter::trajectory(&adapter, &run, 200);
        assert!(matches!(trajectory, Err(AdapterError::Unimplemented(_))));
        let files = BenchmarkAdapter::deliverable_files(&adapter, &run);
        assert!(matches!(files, Err(AdapterError::Unimplemented(_))));
        let text = BenchmarkAdapter::deliverable_text(&adapter, &run);
        assert!(matches!(text, Err(AdapterError::Unimplemented(_))));
        let score = BenchmarkAdapter::score(&adapter, &run, "ledger-1").unwrap_err();
        assert!(matches!(score, AdapterError::Unimplemented(_)));
        assert!(score.to_string().contains("not a zero"));
    }

    #[test]
    fn empty_dataset_names_the_setup_command() {
        let root = TempDir::new("empty");
        let roots = DatasetRoots {
            jb_repo: root.path().join("jb"),
            lab_repo: root.path().join("lab"),
            wb_repo: root.path().join("wb"),
        };
        let err = discover("lab", None, &roots).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("No lab tasks found"), "{message}");
        assert!(message.contains("harness2-setup lab."), "{message}");
    }
}
