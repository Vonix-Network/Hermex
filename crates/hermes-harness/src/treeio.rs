//! Harness-tree disk I/O and repair: read, write, autotrigger, hooks, diversity.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{Component, ComponentId, ComponentTree, SurfaceSpec};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TreeIoError {
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tree validation failed: {0}")]
    Invalid(String),
}

/// Read every file on the editable surface from `dir`.
pub fn read_tree(
    surface: &SurfaceSpec,
    dir: &Path,
    rejected: &mut Vec<String>,
) -> Result<ComponentTree, TreeIoError> {
    if !dir.is_dir() {
        return Ok(ComponentTree::new());
    }

    let mut found = Vec::new();
    for path in list_files(dir)? {
        found.push((relative_posix(dir, &path)?, path));
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));

    let mut grouped: BTreeMap<ComponentId, Vec<Component>> = BTreeMap::new();
    for (rel, path) in found {
        if is_readme_stub(&rel) {
            continue;
        }
        if !surface.allows(&rel) {
            rejected.push(rel);
            continue;
        }
        let id = surface
            .component_for(&rel)
            .ok_or_else(|| TreeIoError::Invalid(format!("allowed path has no component: {rel}")))?;
        let bytes = fs::read(&path).map_err(|source| io_at(&path, source))?;
        let content = String::from_utf8_lossy(&bytes).into_owned();
        grouped
            .entry(id)
            .or_default()
            .push(Component { path: rel, content });
    }

    let mut tree = ComponentTree::new();
    for (id, components) in grouped {
        tree.set(id, components);
    }
    Ok(tree)
}

/// Materialise an exact editable tree at `dest`.
pub fn write_tree(
    surface: &SurfaceSpec,
    tree: &ComponentTree,
    dest: &Path,
    stubs: bool,
) -> Result<PathBuf, TreeIoError> {
    let mut files: BTreeMap<String, &str> = BTreeMap::new();
    for (_id, component) in tree.iter() {
        let rel = normalize_rel(&component.path)?;
        files.insert(rel, component.content.as_str());
    }

    fs::create_dir_all(dest).map_err(|source| io_at(dest, source))?;
    remove_surface_files(surface, dest)?;
    for (rel, content) in &files {
        write_rel(dest, rel, content.as_bytes())?;
    }
    if stubs {
        for rel in surface.always_on {
            let rel = normalize_rel(rel)?;
            if files.contains_key(&rel) {
                continue;
            }
            write_rel(dest, &rel, b"")?;
        }
    }
    Ok(dest.to_path_buf())
}

/// Give every skill a trigger line in always-on text; return names repaired.
pub fn autotrigger(
    surface: &SurfaceSpec,
    tree: &mut ComponentTree,
    always_on_max: Option<usize>,
) -> Vec<String> {
    let Some(guidance_path) = tool_guidance_path(surface) else {
        return Vec::new();
    };
    let cap = always_on_max.unwrap_or(surface.always_on_max);
    let skills = skill_entries(surface, tree);
    let mut repaired = Vec::new();
    for (name, description) in skills {
        if tree.always_on_text().contains(&name) {
            continue;
        }
        let line = surface.trigger_for(&name, &description);
        // `+ 2` is the blank line that joins a newly appended always-on file.
        if tree.always_on_len() + line.chars().count() + 2 > cap {
            continue;
        }
        let updated = append_trigger(&guidance_text(tree, guidance_path), &line);
        upsert_component(tree, ComponentId::ToolGuidance, guidance_path, updated);
        repaired.push(name);
    }
    repaired
}

/// Validate a hooks file against the dispatch schema. `errs` is appended to.
pub fn check_hooks(surface: &SurfaceSpec, src: &str, errs: &mut Vec<String>) {
    let value = match serde_json::from_str::<serde_json::Value>(src) {
        Ok(value) => value,
        Err(err) => {
            errs.push(format!(
                "{} hooks file is not valid JSON: {err}",
                surface.name
            ));
            return;
        }
    };
    let Some(obj) = value.as_object() else {
        errs.push(format!("{} hooks file must be a JSON object", surface.name));
        return;
    };
    if obj.contains_key("event") || obj.contains_key("command") {
        push_hook_fields(surface, "hook", obj, errs);
        return;
    }
    for (key, entry) in obj {
        if let Some(items) = entry.as_array() {
            for (index, item) in items.iter().enumerate() {
                push_hook_value(surface, &format!("{key}[{index}]"), item, errs);
            }
        } else {
            push_hook_value(surface, key, entry, errs);
        }
    }
}

/// Pairwise line-Jaccard over candidate trees, so collapse to one body is visible.
pub fn diversity(trees: &[(String, ComponentTree)]) -> Vec<(String, String, f64)> {
    let sets: Vec<BTreeSet<String>> = trees.iter().map(|(_, tree)| line_set(tree)).collect();
    let mut out = Vec::new();
    for i in 0..trees.len() {
        for j in (i + 1)..trees.len() {
            out.push((
                trees[i].0.clone(),
                trees[j].0.clone(),
                jaccard(&sets[i], &sets[j]),
            ));
        }
    }
    out
}

/// Added / removed / modified paths between two trees.
pub fn diff_summary(
    before: &ComponentTree,
    after: &ComponentTree,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let before = path_index(before);
    let after = path_index(after);
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    for (path, content) in &after {
        match before.get(path) {
            None => added.push(path.clone()),
            Some(previous) if previous != content => modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            removed.push(path.clone());
        }
    }
    added.sort();
    removed.sort();
    modified.sort();
    (added, removed, modified)
}

fn io_at(path: impl AsRef<Path>, source: std::io::Error) -> TreeIoError {
    TreeIoError::Io {
        path: path.as_ref().to_path_buf(),
        source,
    }
}

fn list_files(dir: &Path) -> Result<Vec<PathBuf>, TreeIoError> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = fs::read_dir(&current).map_err(|source| io_at(&current, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| io_at(&current, source))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|source| io_at(&path, source))?;
            if kind.is_dir() {
                if path.file_name().and_then(|name| name.to_str()) == Some("__pycache__") {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() {
                out.push(path);
            }
        }
    }
    Ok(out)
}

fn relative_posix(root: &Path, path: &Path) -> Result<String, TreeIoError> {
    let rel = path.strip_prefix(root).map_err(|_| {
        TreeIoError::Invalid(format!(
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
                return Err(TreeIoError::Invalid(format!(
                    "path escapes the harness: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(out)
}

/// README files seeded beside editable components are not harness content.
fn is_readme_stub(rel: &str) -> bool {
    rel.rsplit('/').next() == Some("README.md")
}

fn normalize_rel(rel: &str) -> Result<String, TreeIoError> {
    let replaced = rel.trim().replace('\\', "/");
    let mut normalized = replaced.as_str();
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest;
    }
    if normalized.is_empty()
        || Path::new(normalized).is_absolute()
        || normalized
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(TreeIoError::Invalid(format!(
            "path escapes the harness: {rel}"
        )));
    }
    Ok(normalized.to_string())
}

fn remove_surface_files(surface: &SurfaceSpec, dest: &Path) -> Result<(), TreeIoError> {
    for path in list_files(dest)? {
        let rel = relative_posix(dest, &path)?;
        if surface.allows(&rel) {
            fs::remove_file(&path).map_err(|source| io_at(&path, source))?;
        }
    }
    Ok(())
}

fn write_rel(dest: &Path, rel: &str, bytes: &[u8]) -> Result<(), TreeIoError> {
    let path = join_rel(dest, rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| io_at(parent, source))?;
    }
    fs::write(&path, bytes).map_err(|source| io_at(&path, source))
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() && part != "." {
            path.push(part);
        }
    }
    path
}

fn tool_guidance_path(surface: &SurfaceSpec) -> Option<&'static str> {
    surface
        .always_on
        .iter()
        .copied()
        .find(|path| surface.component_for(path) == Some(ComponentId::ToolGuidance))
}

fn skill_entries(surface: &SurfaceSpec, tree: &ComponentTree) -> Vec<(String, String)> {
    let Some(components) = tree.get(ComponentId::Skills) else {
        return Vec::new();
    };
    let mut ordered: Vec<&Component> = components.iter().collect();
    ordered.sort_by(|left, right| left.path.cmp(&right.path));
    let mut by_name: BTreeMap<String, String> = BTreeMap::new();
    for component in ordered {
        let Some(name) = skill_name(surface, &component.path) else {
            continue;
        };
        if by_name.contains_key(&name) {
            continue;
        }
        let description = skill_description_or_fallback(&component.content, &name);
        by_name.insert(name, description);
    }
    by_name.into_iter().collect()
}

fn skill_name(surface: &SurfaceSpec, path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let prefix = format!("{}/", surface.skill_dir.trim_matches('/'));
    let rest = path.strip_prefix(&prefix)?;
    let mut parts = rest.split('/');
    let name = parts.next()?;
    let file = parts.next()?;
    if file != "SKILL.md"
        || parts.next().is_some()
        || name.is_empty()
        || name == "."
        || name == ".."
    {
        return None;
    }
    Some(name.to_string())
}

fn skill_description(content: &str) -> String {
    let head: String = content.chars().take(600).collect();
    for line in head.lines() {
        if let Some(rest) = line.strip_prefix("description:") {
            let desc = rest.trim().trim_end_matches('.');
            if !desc.is_empty() {
                return desc.to_string();
            }
        }
    }
    String::new()
}

fn skill_description_or_fallback(content: &str, name: &str) -> String {
    let desc = skill_description(content);
    if desc.is_empty() {
        format!("the {name} workflow applies")
    } else {
        desc
    }
}

fn guidance_text(tree: &ComponentTree, path: &str) -> String {
    tree.get(ComponentId::ToolGuidance)
        .and_then(|components| components.iter().find(|component| component.path == path))
        .map(|component| component.content.clone())
        .unwrap_or_default()
}

fn append_trigger(current: &str, line: &str) -> String {
    if current.trim().is_empty() {
        line.to_string()
    } else {
        let mut out = current.trim_end().to_string();
        out.push('\n');
        out.push_str(line);
        out
    }
}

fn upsert_component(tree: &mut ComponentTree, id: ComponentId, path: &str, content: String) {
    let mut components = tree.get(id).unwrap_or_default().to_vec();
    if let Some(existing) = components
        .iter_mut()
        .find(|component| component.path == path)
    {
        existing.content = content;
    } else {
        components.push(Component {
            path: path.to_string(),
            content,
        });
    }
    tree.set(id, components);
}

fn push_hook_value(
    surface: &SurfaceSpec,
    key: &str,
    entry: &serde_json::Value,
    errs: &mut Vec<String>,
) {
    let Some(obj) = entry.as_object() else {
        errs.push(format!(
            "{} hooks: entry '{key}' must be an object with string `event` and `command`",
            surface.name
        ));
        return;
    };
    push_hook_fields(surface, key, obj, errs);
}

fn push_hook_fields(
    surface: &SurfaceSpec,
    key: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
    errs: &mut Vec<String>,
) {
    require_string_field(surface, key, obj, "event", errs);
    require_string_field(surface, key, obj, "command", errs);
}

fn require_string_field(
    surface: &SurfaceSpec,
    key: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    errs: &mut Vec<String>,
) {
    match obj.get(field) {
        Some(serde_json::Value::String(_)) => {}
        Some(_) => errs.push(format!(
            "{} hooks: entry '{key}' `{field}` must be a string",
            surface.name
        )),
        None => errs.push(format!(
            "{} hooks: entry '{key}' is missing string `{field}`",
            surface.name
        )),
    }
}

fn line_set(tree: &ComponentTree) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for (path, content) in path_index(tree) {
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            set.insert(format!("{path}:{line}"));
        }
    }
    set
}

fn jaccard(left: &BTreeSet<String>, right: &BTreeSet<String>) -> f64 {
    let union = left.union(right).count();
    if union == 0 {
        1.0
    } else {
        left.intersection(right).count() as f64 / union as f64
    }
}

fn path_index(tree: &ComponentTree) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for (_id, component) in tree.iter() {
        files.insert(component.path.clone(), component.content.clone());
    }
    files
}

#[cfg(test)]
mod tests {
    use super::join_rel;
    use super::*;
    use crate::{opencode_like, Component, ComponentId, ComponentTree};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "hermes-v1-treeio-{label}-{}-{nanos}",
                std::process::id()
            ));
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

    fn place(dir: &Path, rel: &str, content: &str) {
        let path = join_rel(dir, rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn skill(name: &str, body: &str) -> Component {
        Component {
            path: format!("skills/{name}/SKILL.md"),
            content: body.to_string(),
        }
    }

    #[test]
    fn v1_treeio_read_collects_surface_and_rejects_off_surface() {
        let scratch = Scratch::new("read");
        let root = scratch.path();
        place(root, "systemprompt.md", "sys");
        place(root, "guardrails.md", "guard");
        place(root, "LongTermMEMORY.md", "mem");
        place(root, "tool_descriptions/tool_guidance.md", "tools");
        place(
            root,
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: ships\n---\n",
        );
        place(root, "skills/alpha/SKILL.md", "alpha-body");
        place(root, "sub_agents/probe/AGENT.md", "agent");
        place(root, "scripts/pack.py", "print(1)\n");
        place(root, "plugin/guard.ts", "export {}");
        place(root, "skills/README.md", "stub skill");
        place(root, "plugin/README.md", "stub plugin");
        place(root, "notes/loose.txt", "nope");
        place(root, "scripts/pack.sh", "echo");
        place(root, "skills/deploy/notes.md", "off");

        let surface = opencode_like();
        let mut rejected = vec!["preexisting".to_string()];
        let tree = read_tree(&surface, root, &mut rejected).unwrap();

        assert_eq!(
            tree.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "sys"
        );
        assert_eq!(
            tree.get(ComponentId::Guardrails).unwrap()[0].content,
            "guard"
        );
        assert_eq!(tree.get(ComponentId::Memory).unwrap()[0].content, "mem");
        assert_eq!(
            tree.get(ComponentId::ToolGuidance).unwrap()[0].content,
            "tools"
        );
        assert_eq!(
            tree.get(ComponentId::Subagents).unwrap()[0].content,
            "agent"
        );
        assert_eq!(
            tree.get(ComponentId::Scripts).unwrap()[0].content,
            "print(1)\n"
        );
        assert_eq!(
            tree.get(ComponentId::Plugins).unwrap()[0].content,
            "export {}"
        );
        let skills = tree.get(ComponentId::Skills).unwrap();
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].path, "skills/alpha/SKILL.md");
        assert_eq!(skills[1].path, "skills/deploy/SKILL.md");
        assert!(skills
            .iter()
            .all(|component| component.content != "stub skill"));
        assert_eq!(
            rejected,
            vec![
                "preexisting".to_string(),
                "notes/loose.txt".to_string(),
                "scripts/pack.sh".to_string(),
                "skills/deploy/notes.md".to_string(),
            ]
        );
    }

    #[test]
    fn v1_treeio_read_missing_dir_is_empty() {
        let scratch = Scratch::new("missing");
        let missing = scratch.path().join("does-not-exist");
        let mut rejected = vec!["keep".to_string()];
        let tree = read_tree(&opencode_like(), &missing, &mut rejected).unwrap();
        assert!(tree.is_empty());
        assert_eq!(rejected, vec!["keep".to_string()]);
    }

    #[test]
    fn v1_treeio_write_round_trip_preserves_bytes() {
        let scratch = Scratch::new("round");
        let surface = opencode_like();
        let mut tree = ComponentTree::new();
        tree.set_text(
            ComponentId::SystemPrompt,
            "systemprompt.md",
            "prompt\nline\n",
        );
        tree.set(
            ComponentId::Skills,
            vec![skill(
                "deploy",
                "---\nname: deploy\ndescription: ships it\n---\nbody\n",
            )],
        );
        tree.set_text(ComponentId::Scripts, "scripts/pack.py", "print('x')\n");

        let dest = write_tree(&surface, &tree, scratch.path(), false).unwrap();
        assert_eq!(dest, scratch.path());
        let mut rejected = Vec::new();
        let loaded = read_tree(&surface, scratch.path(), &mut rejected).unwrap();
        assert!(rejected.is_empty());
        assert_eq!(
            loaded.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "prompt\nline\n"
        );
        assert_eq!(
            loaded.get(ComponentId::Skills).unwrap()[0].content,
            "---\nname: deploy\ndescription: ships it\n---\nbody\n"
        );
        assert_eq!(
            loaded.get(ComponentId::Scripts).unwrap()[0].content,
            "print('x')\n"
        );
    }

    #[test]
    fn v1_treeio_write_stubs_emit_empty_always_on() {
        let scratch = Scratch::new("stubs");
        let surface = opencode_like();
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::Scripts, "scripts/pack.py", "print(1)\n");
        write_tree(&surface, &tree, scratch.path(), true).unwrap();

        for rel in surface.always_on {
            let path = join_rel(scratch.path(), rel);
            assert!(path.is_file(), "{rel} stub missing");
            assert_eq!(fs::read_to_string(path).unwrap(), "");
        }
        assert_eq!(
            fs::read_to_string(join_rel(scratch.path(), "scripts/pack.py")).unwrap(),
            "print(1)\n"
        );
    }

    #[test]
    fn v1_treeio_write_without_stubs_omits_undefined_always_on() {
        let scratch = Scratch::new("nostubs");
        let surface = opencode_like();
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", "only this");
        write_tree(&surface, &tree, scratch.path(), false).unwrap();

        assert_eq!(
            fs::read_to_string(scratch.path().join("systemprompt.md")).unwrap(),
            "only this"
        );
        assert!(!scratch.path().join("guardrails.md").exists());
        assert!(!scratch.path().join("LongTermMEMORY.md").exists());
        assert!(!scratch
            .path()
            .join("tool_descriptions")
            .join("tool_guidance.md")
            .exists());
    }

    #[test]
    fn v1_treeio_write_drops_stale_surface_files_and_keeps_foreign() {
        let scratch = Scratch::new("stale");
        let surface = opencode_like();
        place(
            scratch.path(),
            "skills/old/SKILL.md",
            "---\nname: old\ndescription: gone\n---\n",
        );
        place(scratch.path(), "skills/README.md", "keep stub");
        place(scratch.path(), "notes/keep.txt", "foreign");

        let mut tree = ComponentTree::new();
        tree.set(ComponentId::Skills, vec![skill("new", "fresh")]);
        write_tree(&surface, &tree, scratch.path(), false).unwrap();

        assert!(!join_rel(scratch.path(), "skills/old/SKILL.md").exists());
        assert_eq!(
            fs::read_to_string(join_rel(scratch.path(), "skills/new/SKILL.md")).unwrap(),
            "fresh"
        );
        assert_eq!(
            fs::read_to_string(join_rel(scratch.path(), "skills/README.md")).unwrap(),
            "keep stub"
        );
        assert_eq!(
            fs::read_to_string(join_rel(scratch.path(), "notes/keep.txt")).unwrap(),
            "foreign"
        );
    }

    #[test]
    fn v1_treeio_write_rejects_parent_escape() {
        let scratch = Scratch::new("escape");
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::Scripts, "../outside.py", "print(1)\n");
        let err = write_tree(&opencode_like(), &tree, scratch.path(), false).unwrap_err();
        assert!(matches!(err, TreeIoError::Invalid(_)));
        assert!(!scratch.path().join("outside.py").exists());
    }

    #[test]
    fn v1_treeio_autotrigger_appends_description_line_in_name_order() {
        let surface = opencode_like();
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", "base prompt");
        tree.set(
            ComponentId::Skills,
            vec![
                skill("zeta", "# zeta\nno frontmatter\n"),
                skill(
                    "alpha",
                    "---\nname: alpha\ndescription: shipping a release.\n---\nDo the thing.\n",
                ),
            ],
        );

        let repaired = autotrigger(&surface, &mut tree, None);
        assert_eq!(repaired, vec!["alpha".to_string(), "zeta".to_string()]);

        let line_alpha = surface.trigger_for("alpha", "shipping a release");
        let line_zeta = surface.trigger_for("zeta", "the zeta workflow applies");
        let guidance = tree.get(ComponentId::ToolGuidance).unwrap();
        assert_eq!(guidance.len(), 1);
        assert_eq!(guidance[0].path, "tool_descriptions/tool_guidance.md");
        assert_eq!(guidance[0].content, format!("{line_alpha}{line_zeta}"));
        assert!(tree.always_on_text().contains(&line_alpha));
        assert!(tree.always_on_len() <= surface.always_on_max);
    }

    #[test]
    fn v1_treeio_autotrigger_skips_named_skills_and_over_cap() {
        let surface = opencode_like();
        let mut named = ComponentTree::new();
        named.set_text(
            ComponentId::Guardrails,
            "guardrails.md",
            "use alpha carefully",
        );
        named.set(
            ComponentId::Skills,
            vec![
                skill("alpha", "---\ndescription: already named\n---\n"),
                skill("beta", "---\ndescription: needs a line\n---\n"),
            ],
        );
        let repaired = autotrigger(&surface, &mut named, None);
        assert_eq!(repaired, vec!["beta".to_string()]);
        let beta_line = surface.trigger_for("beta", "needs a line");
        let guidance = named.get(ComponentId::ToolGuidance).unwrap();
        assert_eq!(guidance[0].content, beta_line);
        assert!(!guidance[0].content.contains("`alpha`"));

        let mut capped = ComponentTree::new();
        capped.set_text(ComponentId::SystemPrompt, "systemprompt.md", "0123456789");
        capped.set(
            ComponentId::Skills,
            vec![skill("pack", "---\nname: pack\n---\n")],
        );
        let line = surface.trigger_for("pack", "the pack workflow applies");
        let too_small = 10 + line.chars().count() + 1;
        assert!(autotrigger(&surface, &mut capped, Some(too_small)).is_empty());
        assert!(capped.get(ComponentId::ToolGuidance).is_none());
        assert_eq!(capped.always_on_len(), 10);

        let fits = 10 + line.chars().count() + 2;
        let repaired = autotrigger(&surface, &mut capped, Some(fits));
        assert_eq!(repaired, vec!["pack".to_string()]);
        assert_eq!(capped.always_on_len(), fits);
    }

    #[test]
    fn v1_treeio_check_hooks_reports_shape_errors() {
        let surface = opencode_like();
        let mut errs = Vec::new();
        check_hooks(&surface, "{not json", &mut errs);
        check_hooks(&surface, "[]", &mut errs);
        check_hooks(&surface, "\"text\"", &mut errs);
        check_hooks(
            &surface,
            r#"{"build":{"event":1,"command":"echo"}}"#,
            &mut errs,
        );
        check_hooks(&surface, r#"{"build":{"command":"echo"}}"#, &mut errs);
        check_hooks(&surface, r#"{"build":["nope"]}"#, &mut errs);
        assert!(errs.len() >= 6, "errs={errs:?}");
        assert!(errs.iter().any(|msg| msg.contains("not valid JSON")));
        assert!(errs.iter().any(|msg| msg.contains("must be a JSON object")));
        assert!(errs
            .iter()
            .any(|msg| msg.contains("`event` must be a string")));
        assert!(errs
            .iter()
            .any(|msg| msg.contains("missing string `event`")));
        assert!(errs.iter().any(|msg| msg.contains("must be an object")));
        assert!(errs.iter().all(|msg| msg.contains(surface.name)));
    }

    #[test]
    fn v1_treeio_check_hooks_accepts_event_and_command_entries() {
        let surface = opencode_like();
        let mut errs = vec!["prior".to_string()];
        check_hooks(
            &surface,
            r#"{"event":"Stop","command":"check.sh"}"#,
            &mut errs,
        );
        check_hooks(
            &surface,
            r#"{"build":{"event":"PostToolUse","command":"lint.sh"}}"#,
            &mut errs,
        );
        check_hooks(
            &surface,
            r#"{"hooks":[{"event":"Stop","command":"check.sh"}]}"#,
            &mut errs,
        );
        assert_eq!(errs, vec!["prior".to_string()]);
    }

    #[test]
    fn v1_treeio_diversity_pairwise_line_jaccard() {
        let mut left = ComponentTree::new();
        left.set_text(
            ComponentId::SystemPrompt,
            "systemprompt.md",
            "alpha\nbeta\n\n",
        );
        let mut right = ComponentTree::new();
        right.set_text(
            ComponentId::SystemPrompt,
            "systemprompt.md",
            "beta\ngamma\n",
        );
        let mut same = left.clone();
        same.set_text(ComponentId::Memory, "LongTermMEMORY.md", "   \n");

        let pairs = diversity(&[
            ("left".to_string(), left.clone()),
            ("right".to_string(), right),
            ("same".to_string(), same),
        ]);
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[0].0, "left");
        assert_eq!(pairs[0].1, "right");
        assert!((pairs[0].2 - (1.0 / 3.0)).abs() < 1e-12);
        assert_eq!(pairs[1].0, "left");
        assert_eq!(pairs[1].1, "same");
        assert!((pairs[1].2 - 1.0).abs() < 1e-12);
        assert!(pairs.iter().all(|(_, _, sim)| (0.0..=1.0).contains(sim)));

        let mut empty_a = ComponentTree::new();
        empty_a.set_text(ComponentId::SystemPrompt, "systemprompt.md", "\n  \n");
        let empty_b = ComponentTree::new();
        let blanks = diversity(&[("a".to_string(), empty_a), ("b".to_string(), empty_b)]);
        assert!((blanks[0].2 - 1.0).abs() < 1e-12);

        let mut only = ComponentTree::new();
        only.set_text(ComponentId::Scripts, "scripts/pack.py", "print(1)\n");
        let disjoint = diversity(&[
            ("a".to_string(), only),
            ("b".to_string(), ComponentTree::new()),
        ]);
        assert!((disjoint[0].2 - 0.0).abs() < 1e-12);
        assert!(diversity(&[]).is_empty());
        assert_eq!(
            diversity(&[("solo".to_string(), ComponentTree::new())]).len(),
            0
        );
    }

    #[test]
    fn v1_treeio_diff_summary_sorted_paths() {
        let mut before = ComponentTree::new();
        before.set_text(ComponentId::SystemPrompt, "systemprompt.md", "same");
        before.set_text(ComponentId::Guardrails, "guardrails.md", "old");
        before.set_text(ComponentId::Scripts, "scripts/z.py", "z");
        before.set_text(ComponentId::Plugins, "plugin/a.ts", "a");

        let mut after = ComponentTree::new();
        after.set_text(ComponentId::SystemPrompt, "systemprompt.md", "same");
        after.set_text(ComponentId::Guardrails, "guardrails.md", "new");
        after.set_text(ComponentId::Scripts, "scripts/m.py", "m");
        after.set_text(ComponentId::Memory, "LongTermMEMORY.md", "mem");

        let (added, removed, modified) = diff_summary(&before, &after);
        assert_eq!(
            added,
            vec!["LongTermMEMORY.md".to_string(), "scripts/m.py".to_string()]
        );
        assert_eq!(
            removed,
            vec!["plugin/a.ts".to_string(), "scripts/z.py".to_string()]
        );
        assert_eq!(modified, vec!["guardrails.md".to_string()]);
    }
}
