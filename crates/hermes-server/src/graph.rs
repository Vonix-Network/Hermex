//! Workspace index for the console's knowledge graph.
//!
//! Walks a directory and returns nodes and edges the UI can draw. Kept
//! deliberately small and read-only: it never writes, never follows symlinks
//! out of the root, and stops at a fixed budget so a large tree cannot stall a
//! request.
//!
//! Two node kinds:
//!   dir  — a directory
//!   file — a regular file, tagged with its extension
//!
//! Edges are parent → child containment. That is the only relation this server
//! actually knows; inventing imports or call edges would be fiction.

use std::path::{Path, PathBuf};

/// Hard ceilings. A request that would exceed them returns what fits and says
/// so in `truncated`, rather than running long or allocating without bound.
const MAX_NODES: usize = 2_000;
const MAX_DEPTH: usize = 6;
const MAX_NAME: usize = 120;

#[derive(Debug, Clone)]
pub struct Node {
    pub id: usize,
    pub label: String,
    pub kind: &'static str,
    pub ext: String,
    pub depth: usize,
    pub size: u64,
    pub parent: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct Edge {
    pub source: usize,
    pub target: usize,
}

#[derive(Debug)]
pub struct Graph {
    pub root: String,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub truncated: bool,
    pub dirs: usize,
    pub files: usize,
}

impl Graph {
    pub fn to_json(&self) -> String {
        let nodes: Vec<String> = self
            .nodes
            .iter()
            .map(|n| {
                format!(
                    "{{\"id\":{},\"label\":{},\"kind\":{},\"ext\":{},\"depth\":{},\"size\":{},\"parent\":{}}}",
                    n.id,
                    json_string(&n.label),
                    json_string(n.kind),
                    json_string(&n.ext),
                    n.depth,
                    n.size,
                    match n.parent {
                        Some(p) => p.to_string(),
                        None => "null".to_string(),
                    }
                )
            })
            .collect();

        let edges: Vec<String> = self
            .edges
            .iter()
            .map(|e| format!("{{\"source\":{},\"target\":{}}}", e.source, e.target))
            .collect();

        format!(
            "{{\"root\":{},\"nodes\":[{}],\"edges\":[{}],\"truncated\":{},\"stats\":{{\"nodes\":{},\"edges\":{},\"dirs\":{},\"files\":{}}}}}",
            json_string(&self.root),
            nodes.join(","),
            edges.join(","),
            self.truncated,
            self.nodes.len(),
            self.edges.len(),
            self.dirs,
            self.files
        )
    }
}

/// Escape a string for JSON. Hand-rolled to avoid pulling a dependency into this
/// crate for one function; covers quotes, backslashes and control characters.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Directories that are never useful to draw, are usually enormous, and in the
/// case of `.git`/`.ssh`/`.aws` contain material that must not be listed.
const SKIP: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
    ".cargo",
    ".rustup",
    "vendor",
    ".ssh",
    ".aws",
    ".gnupg",
    "secrets",
];

/// File names that are never indexed, even inside an allowed directory. This
/// endpoint discloses filenames, so credential-bearing names are excluded by
/// allowlist logic: a dotfile is skipped unless it is a documented example.
const SKIP_FILES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "credentials",
    "credentials.json",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    "known_hosts",
];

/// Resolve the configured index root once, at startup.
///
/// The endpoint discloses filenames, so the root must not be caller-controlled.
/// `HERMES_GRAPH_ROOT` is read once, canonicalised here, and reused for every
/// request. Canonicalising removes `..` components, so a configured path cannot
/// be walked back out of itself later. `None` when unset or not a directory —
/// the caller reports that instead of falling back to something broader.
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

/// Build an index rooted at `root`.
///
/// Returns `None` when the path does not exist or is not a directory — the
/// caller turns that into an honest 404 rather than an empty graph.
pub fn index(root: &Path) -> Option<Graph> {
    if !root.is_dir() {
        return None;
    }

    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let display = canonical.display().to_string();

    let mut nodes: Vec<Node> = Vec::new();
    let mut edges: Vec<Edge> = Vec::new();
    let mut truncated = false;
    let mut dirs = 0usize;
    let mut files = 0usize;

    // (path, depth, parent id) — the root is its own parent for edge purposes,
    // so its immediate children still get a containment edge.
    let mut queue: Vec<(PathBuf, usize, Option<usize>)> = vec![(canonical.clone(), 0, Some(0))];

    // Root node first so ids are stable and parents always exist before children.
    nodes.push(Node {
        id: 0,
        label: canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| display.clone()),
        kind: "dir",
        ext: String::new(),
        depth: 0,
        size: 0,
        parent: None,
    });
    dirs += 1;

    let mut head = 0usize;
    while head < queue.len() {
        let (dir, depth, parent) = queue[head].clone();
        head += 1;

        if depth >= MAX_DEPTH {
            continue;
        }

        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            // Unreadable directory: skip it rather than failing the whole index.
            Err(_) => continue,
        };

        let mut batch: Vec<_> = entries.flatten().collect();
        batch.sort_by_key(|e| e.file_name());

        for entry in batch {
            if nodes.len() >= MAX_NODES {
                truncated = true;
                break;
            }

            let name = entry.file_name().to_string_lossy().to_string();

            // Deny-list first: these names must never reach the payload.
            if SKIP_FILES.contains(&name.as_str()) {
                continue;
            }
            // Then skip dotfiles, allowing only documented examples.
            if name.starts_with('.') && !name.ends_with(".example") {
                continue;
            }
            if SKIP.contains(&name.as_str()) {
                continue;
            }

            let path = entry.path();

            // Never follow a symlink out of the tree.
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }

            let is_dir = meta.is_dir();
            let id = nodes.len();

            let label = if name.chars().count() > MAX_NAME {
                name.chars().take(MAX_NAME).collect::<String>() + "…"
            } else {
                name.clone()
            };

            let ext = if is_dir {
                String::new()
            } else {
                path.extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            };

            nodes.push(Node {
                id,
                label,
                kind: if is_dir { "dir" } else { "file" },
                ext,
                depth: depth + 1,
                size: if is_dir { 0 } else { meta.len() },
                parent,
            });

            if let Some(p) = parent {
                edges.push(Edge {
                    source: p,
                    target: id,
                });
            }

            if is_dir {
                dirs += 1;
                queue.push((path, depth + 1, Some(id)));
            } else {
                files += 1;
            }
        }

        if truncated {
            break;
        }
    }

    Some(Graph {
        root: display,
        nodes,
        edges,
        truncated,
        dirs,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_path_returns_none() {
        assert!(index(Path::new("definitely/not/here/xyzzy")).is_none());
    }

    #[test]
    fn file_path_returns_none() {
        // A file is not a directory, so there is nothing to index.
        let f = std::env::temp_dir().join("hermes_graph_probe.txt");
        std::fs::write(&f, b"x").unwrap();
        assert!(index(&f).is_none());
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn indexes_a_real_tree() {
        let root = std::env::temp_dir().join(format!("hermes_graph_{}", std::process::id()));
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("a.rs"), b"fn main(){}").unwrap();
        std::fs::write(sub.join("b.md"), b"# hi").unwrap();

        let g = index(&root).expect("root is a directory");

        // root + sub + a.rs + b.md
        assert_eq!(
            g.nodes.len(),
            4,
            "nodes: {:?}",
            g.nodes.iter().map(|n| &n.label).collect::<Vec<_>>()
        );
        assert_eq!(g.dirs, 2);
        assert_eq!(g.files, 2);
        assert_eq!(g.edges.len(), 3, "root->sub, root->a.rs, sub->b.md");
        assert!(!g.truncated);

        // every edge points at a real node and parents precede children
        for e in &g.edges {
            assert!(e.source < g.nodes.len());
            assert!(e.target < g.nodes.len());
            assert!(e.source < e.target);
        }

        let json = g.to_json();
        assert!(json.contains("\"nodes\":4"));
        assert!(json.contains("\"b.md\""));
        assert!(json.contains("\"md\""));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_dot_dirs_and_heavy_dirs() {
        let root = std::env::temp_dir().join(format!("hermes_graph_skip_{}", std::process::id()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("keep.txt"), b"x").unwrap();

        let g = index(&root).expect("directory");
        let labels: Vec<&str> = g.nodes.iter().map(|n| n.label.as_str()).collect();
        assert!(!labels.contains(&".git"));
        assert!(!labels.contains(&"node_modules"));
        assert!(labels.contains(&"keep.txt"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn never_indexes_secret_files() {
        let root = std::env::temp_dir().join(format!("hermes_graph_sec_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=hunter2").unwrap();
        std::fs::write(root.join("id_rsa"), b"-----BEGIN").unwrap();
        std::fs::write(root.join("credentials"), b"{}").unwrap();
        std::fs::write(root.join(".env.example"), b"TOKEN=").unwrap();
        std::fs::write(root.join("ok.txt"), b"x").unwrap();

        let g = index(&root).unwrap();
        let labels: Vec<&str> = g.nodes.iter().map(|n| n.label.as_str()).collect();
        assert!(
            !labels.contains(&".env"),
            "secret file leaked into the index"
        );
        assert!(!labels.contains(&"id_rsa"));
        assert!(!labels.contains(&"credentials"));
        assert!(
            labels.contains(&".env.example"),
            "documented example is allowed"
        );
        assert!(labels.contains(&"ok.txt"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_root_rejects_unset_and_bad_paths() {
        assert!(resolve_root(None).is_none());
        assert!(resolve_root(Some("")).is_none());
        assert!(resolve_root(Some("   ")).is_none());
        assert!(resolve_root(Some("definitely/not/here")).is_none());

        let root = std::env::temp_dir().join(format!("hermes_graph_res_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let got = resolve_root(root.to_str()).expect("a real directory resolves");
        assert!(got.is_dir());
        assert!(!got.to_string_lossy().contains(".."));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn json_escapes_hostile_names() {
        let s = json_string("a\"b\\c\nd");
        assert!(s.starts_with('"') && s.ends_with('"'));
        assert!(s.contains("\\\""));
        assert!(s.contains("\\\\"));
        assert!(s.contains("\\n"));
        // no raw newline survives
        assert!(!s[1..s.len() - 1].contains('\n'));
    }
}
