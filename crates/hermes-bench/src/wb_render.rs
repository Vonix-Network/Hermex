//! WorkBuddy rendering: turn a task directory into an agent-readable tree.
//!
//! Ported from `harness2/benchmarks/wb_render.py`, reduced to the half that
//! needs no Python interpreter and no network: reading a task directory and
//! writing the text a reader (or a selector) can act on.
//!
//! Two rules this module keeps from the reference:
//!
//! - **An allowlist, not a denylist.** [`admit`] returns the task-relative path
//!   only for the parts of a task the agent was given: `instruction.md`,
//!   `task.toml`, and the author-supplied `workspace/` tree. Everything else in
//!   a WorkBuddy task directory is grader output (`tests/`, `environment/`,
//!   `gold.patch`), and reading it is the leak the reference module exists to
//!   prevent.
//! - **A binary artifact is named and sized, never guessed.** An image becomes a
//!   stub that says so; it is never base64'd or OCR'd into the evidence, because
//!   a reader cannot check either.
//!
//! Rendering is deterministic: files are sorted, no timestamps, no host paths.

use std::path::{Path, PathBuf};
use thiserror::Error;

/// Largest file the renderer will inline as text. Bigger is stubbed with its size.
pub const MAX_INLINE_BYTES: usize = 2_000_000;

/// Files the renderer accepts at a task root, in the order they are rendered.
pub const ROOT_FILES: &[&str] = &["instruction.md", "task.toml"];

/// Directory holding the author-supplied work material.
pub const WORKSPACE_DIR: &str = "workspace";

/// Top-level directories that are grader output, never rendered.
pub const FORBIDDEN_DIRS: &[&str] = &["tests", "environment", "solution", "grading", "verifier"];

/// Single files that are grader output, never rendered.
pub const FORBIDDEN_FILES: &[&str] = &["gold.patch", "expected.patch", "score.json"];

/// Suffixes rendered as text.
pub const TEXT_SUFFIXES: &[&str] = &[
    ".md",
    ".txt",
    ".json",
    ".csv",
    ".tsv",
    ".yaml",
    ".yml",
    ".html",
    ".htm",
    ".log",
    ".py",
    ".js",
    ".mjs",
    ".cjs",
    ".ts",
    ".tsx",
    ".jsx",
    ".css",
    ".sh",
    ".xml",
    ".ini",
    ".toml",
    ".rs",
    ".go",
    ".java",
    ".c",
    ".h",
    ".cpp",
    ".sql",
    ".gitignore",
    ".env",
    ".cfg",
    ".conf",
    ".lock",
];

/// Suffixes named and sized, never inlined.
pub const IMAGE_SUFFIXES: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico"];

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("task has no {0}")]
    Missing(String),
}

/// What one render produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Directory the tree was written to.
    pub dir: PathBuf,
    /// Files written, relative to `dir`, sorted.
    pub files: Vec<String>,
}

/// One rendered artifact: its display name, byte size, and rendered text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Path relative to the task directory, forward slashes.
    pub name: String,
    /// Size on disk in bytes.
    pub size: u64,
    /// Rendered text: the file's own text, or a stub naming what it is.
    pub body: String,
}

/// Return the task-relative path of `path`, or an error when it is not agent-visible.
///
/// Every read in this module goes through here. The check is an allowlist:
/// a path must be one of [`ROOT_FILES`] or live under [`WORKSPACE_DIR`], and must
/// not name a [`FORBIDDEN_DIRS`] or [`FORBIDDEN_FILES`] component anywhere.
pub fn admit(task_dir: &Path, path: &Path) -> Result<String, RenderError> {
    let rel = path.strip_prefix(task_dir).map_err(|_| RenderError::Io {
        path: path.to_path_buf(),
        message: format!("is not inside the task dir {}", task_dir.display()),
    })?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            _ => {
                return Err(RenderError::Io {
                    path: path.to_path_buf(),
                    message: "path escapes the task dir".to_string(),
                })
            }
        }
    }
    if parts.is_empty() {
        return Err(RenderError::Io {
            path: path.to_path_buf(),
            message: "is the task dir itself, not a file in it".to_string(),
        });
    }
    let rel = parts.join("/");
    if let Some(bad) = parts
        .iter()
        .find(|part| FORBIDDEN_DIRS.contains(&part.as_str()))
    {
        return Err(RenderError::Io {
            path: path.to_path_buf(),
            message: format!(
                "wb_render refuses to open {rel:?}: {bad:?} is grader output written by the \
                 verifier stage of the same trial, and reading it is the leak this module \
                 replaces. Agent-visible paths are {ROOT_FILES:?} and {WORKSPACE_DIR}/**."
            ),
        });
    }
    let name = parts.last().map(String::as_str).unwrap_or_default();
    if FORBIDDEN_FILES.contains(&name) {
        return Err(RenderError::Io {
            path: path.to_path_buf(),
            message: format!("wb_render refuses to open {rel:?}: {name:?} is grader output"),
        });
    }
    let top = parts.first().map(String::as_str).unwrap_or_default();
    let allowed = (parts.len() == 1 && ROOT_FILES.contains(&top))
        || (top == WORKSPACE_DIR && parts.len() > 1);
    if !allowed {
        return Err(RenderError::Io {
            path: path.to_path_buf(),
            message: format!(
                "wb_render refuses to open {rel:?}: the allowlist is {ROOT_FILES:?} and \
                 {WORKSPACE_DIR}/**. Everything else in a WB task directory is grader output \
                 written by the verifier stage of the same trial, and reading it is the leak \
                 this module replaces."
            ),
        });
    }
    Ok(rel)
}

/// Read one admitted file's bytes.
pub fn read_admitted(task_dir: &Path, path: &Path) -> Result<Vec<u8>, RenderError> {
    admit(task_dir, path)?;
    std::fs::read(path).map_err(|err| RenderError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

/// `(image, N bytes -- not inlined)` and why.
pub fn image_stub(name: &str, size: u64) -> String {
    let _ = name;
    format!(
        "(image, {size} bytes -- not inlined)\nImages are named and sized, never rendered into \
         text: a base64 blob or an OCR guess in an evidence file is noise to a reader and invites \
         reasoning about pixels nobody actually looked at."
    )
}

/// `(ext file, N bytes -- binary, not rendered)`.
pub fn binary_stub(name: &str, size: u64) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_else(|| "no-extension".to_string());
    format!("({ext} file, {size} bytes -- binary, not rendered)")
}

/// Whether a suffix is rendered as text.
pub fn is_text(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    TEXT_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// Whether a suffix is an image.
pub fn is_image(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    IMAGE_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// Render one admitted file to text, or to the stub that says why not.
pub fn render_file(task_dir: &Path, path: &Path, name: &str) -> Result<Entry, RenderError> {
    let bytes = read_admitted(task_dir, path)?;
    let size = bytes.len() as u64;
    let body = if is_image(name) {
        image_stub(name, size)
    } else if is_text(name) {
        if bytes.len() > MAX_INLINE_BYTES {
            format!(
                "(text file, {size} bytes -- over the {MAX_INLINE_BYTES}-byte inline limit, not \
                 rendered)"
            )
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        }
    } else {
        binary_stub(name, size)
    };
    Ok(Entry {
        name: name.to_string(),
        size,
        body,
    })
}

/// Every agent-visible artifact of one task, in stable name order.
///
/// A task with no `instruction.md` is [`RenderError::Missing`], not an empty
/// render: an empty render is indistinguishable from a rollout that produced
/// nothing.
pub fn entries(task_dir: &Path) -> Result<Vec<Entry>, RenderError> {
    if !task_dir.is_dir() {
        return Err(RenderError::Io {
            path: task_dir.to_path_buf(),
            message: "task directory does not exist".to_string(),
        });
    }
    let instruction = task_dir.join("instruction.md");
    if !instruction.is_file() {
        return Err(RenderError::Missing("instruction.md".to_string()));
    }
    let mut out = Vec::new();
    for rel in ROOT_FILES {
        let path = task_dir.join(rel);
        if !path.is_file() {
            continue;
        }
        out.push(render_file(task_dir, &path, rel)?);
    }
    let workspace = task_dir.join(WORKSPACE_DIR);
    if workspace.is_dir() {
        let mut files = Vec::new();
        collect_files(&workspace, &mut files)?;
        files.sort();
        for path in files {
            let rel = admit(task_dir, &path)?;
            out.push(render_file(task_dir, &path, &rel)?);
        }
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(out)
}

/// The rendered artifacts as one document: a size index, then each body.
pub fn flat_text(task_dir: &Path) -> Result<String, RenderError> {
    let rendered = entries(task_dir)?;
    Ok(flat_text_of(&rendered))
}

/// [`flat_text`] over already-rendered entries.
pub fn flat_text_of(rendered: &[Entry]) -> String {
    if rendered.is_empty() {
        return String::new();
    }
    let mut parts = vec![
        "## Files produced\n".to_string()
            + &rendered
                .iter()
                .map(|entry| format!("- {} ({} bytes)", entry.name, entry.size))
                .collect::<Vec<_>>()
                .join("\n"),
    ];
    for entry in rendered {
        parts.push(format!("## {}\n{}", entry.name, entry.body));
    }
    parts.join("\n\n")
}

/// Rendered artifact body characters, excluding the `## Files produced` index.
///
/// This is the reference's `delivered` predicate: a rollout that produced
/// nothing scores 0 body characters, and a stub-only render scores only its stub.
pub fn body_chars(task_dir: &Path) -> Result<usize, RenderError> {
    Ok(body_chars_of(&entries(task_dir)?))
}

/// [`body_chars`] over already-rendered entries.
pub fn body_chars_of(rendered: &[Entry]) -> usize {
    rendered
        .iter()
        .map(|entry| entry.body.trim().len())
        .sum::<usize>()
}

/// Deliverable names only: the proposer's view, from agent-authored sources.
pub fn listing(task_dir: &Path) -> Result<Vec<String>, RenderError> {
    Ok(entries(task_dir)?
        .into_iter()
        .map(|entry| format!("{} ({} bytes)", entry.name, entry.size))
        .collect())
}

/// Render `task_dir` into `dest`. Deterministic; no network.
///
/// Writes the agent-visible files byte-for-byte — the renderer produces text for
/// reading, not a rewritten task — plus a `RENDERED.md` index that states what
/// was rendered and what was withheld.
pub fn render_task(task_dir: &Path, dest: &Path) -> Result<Rendered, RenderError> {
    let rendered = entries(task_dir)?;
    let mut files = Vec::new();
    for rel in ROOT_FILES {
        let source = task_dir.join(rel);
        if !source.is_file() {
            continue;
        }
        let bytes = read_admitted(task_dir, &source)?;
        write_rel(dest, rel, &bytes)?;
        files.push(rel.to_string());
    }
    let workspace = task_dir.join(WORKSPACE_DIR);
    if workspace.is_dir() {
        let mut found = Vec::new();
        collect_files(&workspace, &mut found)?;
        found.sort();
        for path in found {
            let rel = admit(task_dir, &path)?;
            let bytes = read_admitted(task_dir, &path)?;
            write_rel(dest, &rel, &bytes)?;
            files.push(rel);
        }
    }
    files.sort();

    let index = render_index(&rendered);
    write_rel(dest, "RENDERED.md", index.as_bytes())?;
    files.push("RENDERED.md".to_string());
    files.sort();
    Ok(Rendered {
        dir: dest.to_path_buf(),
        files,
    })
}

fn render_index(rendered: &[Entry]) -> String {
    let mut out = String::from(
        "# RENDERED TASK\n\n\
         Agent-visible material only. `tests/`, `environment/`, `solution/`, `grading/`, \
         `verifier/`, `gold.patch` and `score.json` are grader output and are never copied.\n\n\
         ## Files\n\n",
    );
    for entry in rendered {
        let kind = if is_image(&entry.name) {
            "image"
        } else if is_text(&entry.name) {
            "text"
        } else {
            "binary"
        };
        out.push_str(&format!(
            "- `{}` — {} bytes, {}\n",
            entry.name, entry.size, kind
        ));
    }
    out.push_str(&format!("\nBody characters: {}\n", body_chars_of(rendered)));
    out
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), RenderError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current).map_err(|err| RenderError::Io {
            path: current.clone(),
            message: err.to_string(),
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| RenderError::Io {
                path: current.clone(),
                message: err.to_string(),
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                // Grader output nested under a workspace is still grader output.
                if FORBIDDEN_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push(path);
            } else if path.is_file() {
                if FORBIDDEN_FILES.contains(&name.as_str()) {
                    continue;
                }
                out.push(path);
            }
        }
    }
    Ok(())
}

fn write_rel(dest: &Path, rel: &str, bytes: &[u8]) -> Result<(), RenderError> {
    let mut path = dest.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() && part != "." && part != ".." {
            path.push(part);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| RenderError::Io {
            path: parent.to_path_buf(),
            message: err.to_string(),
        })?;
    }
    std::fs::write(&path, bytes).map_err(|err| RenderError::Io {
        path: path.clone(),
        message: err.to_string(),
    })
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
                .join(format!("hermes-wbr-{label}-{}-{nanos}", std::process::id()));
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

    fn place(root: &Path, rel: &str, body: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    /// One task directory with agent material and every grader asset.
    fn task(label: &str) -> Scratch {
        let scratch = Scratch::new(label);
        place(scratch.path(), "instruction.md", b"Reconcile the ledger.\n");
        place(
            scratch.path(),
            "task.toml",
            b"[metadata]\ncategory = \"doc-ops\"\n",
        );
        place(scratch.path(), "workspace/src/main.rs", b"fn main() {}\n");
        place(scratch.path(), "workspace/data/rows.csv", b"a,b\n1,2\n");
        place(scratch.path(), "workspace/logo.png", b"\x89PNG\r\n\x1a\n");
        place(scratch.path(), "workspace/blob.bin", &[0u8, 159, 146, 150]);
        place(scratch.path(), "tests/test.sh", b"SECRET TEST\n");
        place(scratch.path(), "environment/scorer.py", b"SECRET GRADER\n");
        place(scratch.path(), "gold.patch", b"SECRET PATCH\n");
        scratch
    }

    #[test]
    fn admit_allows_instruction_metadata_and_workspace_only() {
        let scratch = task("admit");
        let root = scratch.path();
        assert_eq!(
            admit(root, &root.join("instruction.md")).unwrap(),
            "instruction.md"
        );
        assert_eq!(admit(root, &root.join("task.toml")).unwrap(), "task.toml");
        assert_eq!(
            admit(root, &root.join("workspace/src/main.rs")).unwrap(),
            "workspace/src/main.rs"
        );
        for rel in [
            "tests/test.sh",
            "environment/scorer.py",
            "gold.patch",
            "solution/fix.patch",
            "grading/rubric.json",
            "verifier/score.json",
            "notes/loose.txt",
        ] {
            let err = admit(root, &root.join(rel)).unwrap_err();
            assert!(err.to_string().contains("refuses to open"), "{rel}: {err}");
        }
        let outside = scratch.path().parent().unwrap().join("elsewhere.md");
        assert!(admit(root, &outside).is_err());
        assert!(admit(root, root).is_err());
    }

    #[test]
    fn entries_render_text_images_and_binaries_differently() {
        let scratch = task("entries");
        let rendered = entries(scratch.path()).unwrap();
        let names: Vec<&str> = rendered.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "instruction.md",
                "task.toml",
                "workspace/blob.bin",
                "workspace/data/rows.csv",
                "workspace/logo.png",
                "workspace/src/main.rs",
            ]
        );
        let main = rendered
            .iter()
            .find(|e| e.name == "workspace/src/main.rs")
            .unwrap();
        assert_eq!(main.body, "fn main() {}\n");
        let png = rendered
            .iter()
            .find(|e| e.name == "workspace/logo.png")
            .unwrap();
        assert!(png.body.contains("(image,"), "{}", png.body);
        assert!(!png.body.contains("PNG"), "image must not be inlined");
        let bin = rendered
            .iter()
            .find(|e| e.name == "workspace/blob.bin")
            .unwrap();
        assert!(bin.body.contains("binary, not rendered"), "{}", bin.body);
        assert!(rendered.iter().all(|e| !e.body.contains("SECRET")));
        assert!(rendered.iter().all(|e| !e.name.contains("tests/")));
    }

    #[test]
    fn missing_instruction_is_an_error_not_an_empty_render() {
        let scratch = Scratch::new("missing");
        place(
            scratch.path(),
            "task.toml",
            b"[metadata]\ncategory = \"x\"\n",
        );
        let err = entries(scratch.path()).unwrap_err();
        assert!(matches!(err, RenderError::Missing(_)));
        assert!(
            err.to_string().contains("task has no instruction.md"),
            "{err}"
        );
        assert!(render_task(scratch.path(), &scratch.path().join("out")).is_err());
        let ghost = scratch.path().join("ghost");
        assert!(entries(&ghost).is_err());
        assert!(body_chars(&ghost).is_err());
    }

    #[test]
    fn flat_text_has_an_index_and_one_section_per_file() {
        let scratch = task("flat");
        let text = flat_text(scratch.path()).unwrap();
        assert!(text.starts_with("## Files produced\n"), "{text}");
        assert!(text.contains("- instruction.md ("), "{text}");
        assert!(
            text.contains("## workspace/src/main.rs\nfn main() {}\n"),
            "{text}"
        );
        assert!(!text.contains("SECRET"), "{text}");
        assert_eq!(text.matches("## Files produced").count(), 1);
        let listing = listing(scratch.path()).unwrap();
        assert_eq!(listing.len(), 6);
        assert!(listing[0].starts_with("instruction.md ("));
        assert!(flat_text_of(&[]).is_empty());
    }

    #[test]
    fn body_chars_excludes_the_index_and_counts_real_content() {
        let scratch = task("chars");
        let chars = body_chars(scratch.path()).unwrap();
        let rendered = entries(scratch.path()).unwrap();
        assert_eq!(chars, body_chars_of(&rendered));
        let text_only: usize = rendered
            .iter()
            .filter(|e| is_text(&e.name))
            .map(|e| e.body.trim().len())
            .sum();
        assert!(chars > text_only, "stubs contribute their own body text");
        assert!(chars > 20);
        let flat = flat_text(scratch.path()).unwrap();
        assert!(
            flat.len() > chars,
            "flat text carries the index and headings on top of the bodies"
        );
    }

    #[test]
    fn render_task_writes_only_agent_visible_files_plus_an_index() {
        let scratch = task("render");
        let dest = scratch.path().join("out");
        let rendered = render_task(scratch.path(), &dest).unwrap();
        assert_eq!(rendered.dir, dest);
        assert_eq!(
            rendered.files,
            vec![
                "RENDERED.md".to_string(),
                "instruction.md".to_string(),
                "task.toml".to_string(),
                "workspace/blob.bin".to_string(),
                "workspace/data/rows.csv".to_string(),
                "workspace/logo.png".to_string(),
                "workspace/src/main.rs".to_string(),
            ]
        );
        assert_eq!(
            fs::read_to_string(dest.join("instruction.md")).unwrap(),
            "Reconcile the ledger.\n"
        );
        assert_eq!(
            fs::read(dest.join("workspace/logo.png")).unwrap(),
            b"\x89PNG\r\n\x1a\n",
            "bytes are copied verbatim, not stubbed on disk"
        );
        assert!(!dest.join("tests").exists());
        assert!(!dest.join("environment").exists());
        assert!(!dest.join("gold.patch").exists());
        let index = fs::read_to_string(dest.join("RENDERED.md")).unwrap();
        assert!(index.contains("# RENDERED TASK"), "{index}");
        assert!(
            index.contains("`workspace/src/main.rs` — 13 bytes, text"),
            "{index}"
        );
        assert!(
            index.contains("`workspace/logo.png` — 8 bytes, image"),
            "{index}"
        );
        assert!(index.contains("Body characters:"), "{index}");
    }

    #[test]
    fn render_task_is_deterministic_across_two_runs() {
        let scratch = task("determinism");
        let first = scratch.path().join("out1");
        let second = scratch.path().join("out2");
        let a = render_task(scratch.path(), &first).unwrap();
        let b = render_task(scratch.path(), &second).unwrap();
        assert_eq!(a.files, b.files);
        for rel in &a.files {
            assert_eq!(
                fs::read(first.join(rel)).unwrap(),
                fs::read(second.join(rel)).unwrap(),
                "{rel} differs between runs"
            );
        }
        let index = fs::read_to_string(first.join("RENDERED.md")).unwrap();
        assert!(
            !index.contains(&first.display().to_string()),
            "the index must not embed host paths"
        );
    }

    #[test]
    fn nested_grader_output_inside_a_workspace_is_still_withheld() {
        let scratch = Scratch::new("nested");
        place(scratch.path(), "instruction.md", b"Do it.\n");
        place(scratch.path(), "workspace/keep.txt", b"keep me\n");
        place(scratch.path(), "workspace/tests/hidden.txt", b"SECRET\n");
        place(scratch.path(), "workspace/gold.patch", b"SECRET\n");
        let rendered = entries(scratch.path()).unwrap();
        let names: Vec<&str> = rendered.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["instruction.md", "workspace/keep.txt"]);
        let dest = scratch.path().join("out");
        let out = render_task(scratch.path(), &dest).unwrap();
        assert_eq!(
            out.files,
            vec![
                "RENDERED.md".to_string(),
                "instruction.md".to_string(),
                "workspace/keep.txt".to_string(),
            ]
        );
        assert!(!dest.join("workspace/tests").exists());
        assert!(!dest.join("workspace/gold.patch").exists());
    }

    #[test]
    fn suffix_classification_and_stubs_are_stable() {
        assert!(is_text("a.md"));
        assert!(is_text("A.CSV"));
        assert!(is_text("x.tsx"));
        assert!(!is_text("a.png"));
        assert!(!is_text("a.xlsx"));
        assert!(is_image("a.PNG"));
        assert!(!is_image("a.txt"));
        let image = image_stub("a.png", 1234);
        assert!(
            image.starts_with("(image, 1234 bytes -- not inlined)"),
            "{image}"
        );
        assert!(image.contains("never rendered into text"), "{image}");
        let bin = binary_stub("a.xlsx", 99);
        assert_eq!(bin, "(.xlsx file, 99 bytes -- binary, not rendered)");
        assert_eq!(
            binary_stub("noext", 5),
            "(no-extension file, 5 bytes -- binary, not rendered)"
        );
        let root = Path::new("unused");
        assert!(admit(root, Path::new("unused/../escape.md")).is_err());
        assert!(admit(root, Path::new("unused")).is_err());
    }

    #[test]
    fn oversized_text_is_stubbed_rather_than_inlined() {
        let scratch = Scratch::new("oversize");
        place(scratch.path(), "instruction.md", b"Go.\n");
        let big = vec![b'x'; MAX_INLINE_BYTES + 1];
        place(scratch.path(), "workspace/big.txt", &big);
        let rendered = entries(scratch.path()).unwrap();
        let entry = rendered
            .iter()
            .find(|e| e.name == "workspace/big.txt")
            .unwrap();
        assert_eq!(entry.size as usize, MAX_INLINE_BYTES + 1);
        assert!(entry.body.contains("over the"), "{}", entry.body);
        assert!(entry.body.contains("inline limit"), "{}", entry.body);
        assert!(entry.body.len() < 200, "a stub, not 2MB of text");
    }
}
