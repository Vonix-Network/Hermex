//! The eight-component tree: read, validate, diff, and merge.
//!
//! The edit contract is **omitted-is-inherited**: a proposal emits only what it
//! changes, and every component it does not mention is carried forward from the
//! current harness unchanged. That makes a proposal small, reviewable, and
//! mechanically mergeable.

use crate::{ComponentId, SurfaceSpec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// One component's content, addressed by its relative path in the harness tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Component {
    /// Relative path, e.g. `systemprompt.md` or `skills/deploy/SKILL.md`.
    pub path: String,
    /// Full text content.
    pub content: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TreeError {
    #[error("component path '{0}' is not part of this surface")]
    PathNotInSurface(String),
    #[error("component path '{0}' is empty")]
    EmptyPath(String),
    #[error(
        "always-on components are {actual} chars, over the {max} cap ({reason})",
        reason = .reason
    )]
    AlwaysOnOverCap {
        actual: usize,
        max: usize,
        reason: String,
    },
    #[error("always-on content must not be empty when the surface requires it")]
    EmptyAlwaysOn,
    #[error("skill '{0}' has no `description:` in its frontmatter")]
    SkillMissingDescription(String),
    #[error("skill '{name}' frontmatter name does not match its directory")]
    SkillNameMismatch { name: String },
    #[error("duplicate component path '{0}'")]
    DuplicatePath(String),
}

/// The harness: a validated map from component id to its ordered content set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentTree {
    entries: BTreeMap<ComponentId, Vec<Component>>,
}

impl ComponentTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace one component's content set wholesale.
    pub fn set(&mut self, id: ComponentId, components: Vec<Component>) {
        self.entries.insert(id, components);
    }

    /// Set a single always-on component from plain text.
    pub fn set_text(
        &mut self,
        id: ComponentId,
        path: impl Into<String>,
        content: impl Into<String>,
    ) {
        self.entries.insert(
            id,
            vec![Component {
                path: path.into(),
                content: content.into(),
            }],
        );
    }

    /// Read one component's content set.
    pub fn get(&self, id: ComponentId) -> Option<&[Component]> {
        self.entries.get(&id).map(|v| v.as_slice())
    }

    /// Concatenated text of the always-on components (c1..c4), in order.
    ///
    /// This is what competes with the agent's own output budget, so it is the
    /// quantity the cap applies to.
    pub fn always_on_text(&self) -> String {
        let mut out = String::new();
        for id in ComponentId::all().iter().filter(|c| c.is_always_on()) {
            if let Some(components) = self.entries.get(id) {
                for component in components {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(&component.content);
                }
            }
        }
        out
    }

    /// Character count of the always-on text.
    pub fn always_on_len(&self) -> usize {
        self.always_on_text().chars().count()
    }

    /// Total component count across all eight components.
    pub fn len(&self) -> usize {
        self.entries.values().map(|v| v.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every stored component, in component-id order.
    pub fn iter(&self) -> impl Iterator<Item = (ComponentId, &Component)> {
        self.entries
            .iter()
            .flat_map(|(id, components)| components.iter().map(move |component| (*id, component)))
    }

    /// Merge a proposal into this tree using the omitted-is-inherited contract.
    ///
    /// A proposal that names a component replaces it; a component it omits is
    /// carried forward unchanged. An empty content string for a named component
    /// **removes** it.
    pub fn apply(&mut self, proposal: &ComponentTree) -> Result<(), TreeError> {
        for (id, components) in &proposal.entries {
            if components.is_empty() {
                self.entries.remove(id);
            } else {
                self.entries.insert(*id, components.clone());
            }
        }
        Ok(())
    }

    /// Produce a proposal containing only the components that differ.
    ///
    /// This is the inverse of [`Self::apply`] and is what an editor returns.
    pub fn diff(&self, other: &ComponentTree) -> ComponentTree {
        let mut out = ComponentTree::new();
        for id in ComponentId::all() {
            let mine = self.entries.get(&id);
            let theirs = other.entries.get(&id);
            if mine != theirs {
                out.entries.insert(id, theirs.cloned().unwrap_or_default());
            }
        }
        out
    }

    /// Validate against a surface: paths, always-on cap, skill frontmatter.
    pub fn validate(&self, surface: &SurfaceSpec) -> Result<(), TreeError> {
        let mut seen = std::collections::BTreeSet::new();
        for (id, components) in &self.entries {
            for component in components {
                if component.path.trim().is_empty() {
                    return Err(TreeError::EmptyPath(id.as_str().to_string()));
                }
                if !seen.insert(component.path.clone()) {
                    return Err(TreeError::DuplicatePath(component.path.clone()));
                }
                if !surface.allows(&component.path) {
                    return Err(TreeError::PathNotInSurface(component.path.clone()));
                }
                if *id == ComponentId::Skills {
                    validate_skill(&component.path, &component.content)?;
                }
            }
        }

        let always_on = self.always_on_len();
        if always_on > surface.always_on_max {
            return Err(TreeError::AlwaysOnOverCap {
                actual: always_on,
                max: surface.always_on_max,
                reason: surface.always_on_cap_reason.clone(),
            });
        }
        if surface.reject_empty_always_on && always_on == 0 {
            return Err(TreeError::EmptyAlwaysOn);
        }
        Ok(())
    }
}

/// A skill must declare `name:` (matching its directory) and `description:`.
fn validate_skill(path: &str, content: &str) -> Result<(), TreeError> {
    let dir_name = path.split('/').rev().nth(1).unwrap_or_default().to_string();
    let front =
        frontmatter(content).ok_or_else(|| TreeError::SkillMissingDescription(dir_name.clone()))?;
    let mut has_description = false;
    let mut declared_name: Option<String> = None;
    for line in front.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("description:") {
            if !rest.trim().is_empty() {
                has_description = true;
            }
        } else if let Some(rest) = line.strip_prefix("name:") {
            declared_name = Some(rest.trim().trim_matches('"').to_string());
        }
    }
    if !has_description {
        return Err(TreeError::SkillMissingDescription(dir_name));
    }
    if let Some(name) = declared_name {
        if name != dir_name {
            return Err(TreeError::SkillNameMismatch { name: dir_name });
        }
    }
    Ok(())
}

/// Extract the leading `---`-delimited frontmatter block.
fn frontmatter(content: &str) -> Option<String> {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface() -> SurfaceSpec {
        crate::surface::opencode_like()
    }

    fn tree_with_prompt(text: &str) -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", text);
        tree
    }

    #[test]
    fn omitted_components_are_inherited() {
        let mut base = tree_with_prompt("base prompt");
        base.set_text(ComponentId::Guardrails, "guardrails.md", "base guards");

        let mut proposal = ComponentTree::new();
        proposal.set_text(ComponentId::SystemPrompt, "systemprompt.md", "new prompt");

        base.apply(&proposal).unwrap();

        assert_eq!(
            base.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "new prompt"
        );
        // The omitted guardrails survived unchanged.
        assert_eq!(
            base.get(ComponentId::Guardrails).unwrap()[0].content,
            "base guards"
        );
    }

    #[test]
    fn diff_emits_only_changed_components() {
        let base = tree_with_prompt("a");
        let mut changed = tree_with_prompt("b");
        changed.set_text(ComponentId::Memory, "LongTermMEMORY.md", "new memory");

        let proposal = base.diff(&changed);
        assert!(proposal.get(ComponentId::SystemPrompt).is_some());
        assert!(proposal.get(ComponentId::Memory).is_some());
        assert!(proposal.get(ComponentId::Guardrails).is_none());
    }

    #[test]
    fn diff_then_apply_round_trips() {
        let base = tree_with_prompt("a");
        let mut target = tree_with_prompt("b");
        target.set_text(ComponentId::Guardrails, "guardrails.md", "g");
        target.set_text(ComponentId::Memory, "LongTermMEMORY.md", "m");

        let proposal = base.diff(&target);
        let mut merged = base.clone();
        merged.apply(&proposal).unwrap();

        assert_eq!(merged, target);
    }

    #[test]
    fn empty_component_in_proposal_removes_it() {
        let mut base = tree_with_prompt("a");
        base.set_text(ComponentId::Guardrails, "guardrails.md", "g");

        let mut proposal = ComponentTree::new();
        proposal.set(ComponentId::Guardrails, vec![]);
        base.apply(&proposal).unwrap();

        assert!(base.get(ComponentId::Guardrails).is_none());
    }

    #[test]
    fn always_on_cap_is_enforced() {
        let s = surface();
        let big = "x".repeat(s.always_on_max + 1);
        let tree = tree_with_prompt(&big);
        let err = tree.validate(&s).unwrap_err();
        assert!(matches!(err, TreeError::AlwaysOnOverCap { .. }));
    }

    #[test]
    fn always_on_within_cap_validates() {
        let tree = tree_with_prompt("small prompt");
        tree.validate(&surface()).unwrap();
    }

    #[test]
    fn unknown_path_is_rejected() {
        let mut tree = tree_with_prompt("a");
        tree.set_text(ComponentId::Plugins, "not/a/real/path.txt", "x");
        let err = tree.validate(&surface()).unwrap_err();
        assert!(matches!(err, TreeError::PathNotInSurface(_)));
    }

    #[test]
    fn skill_without_description_is_rejected() {
        let mut tree = tree_with_prompt("a");
        tree.set_text(
            ComponentId::Skills,
            "skills/deploy/SKILL.md",
            "---\nname: deploy\n---\nbody",
        );
        let err = tree.validate(&surface()).unwrap_err();
        assert!(matches!(err, TreeError::SkillMissingDescription(_)));
    }

    #[test]
    fn skill_with_mismatched_name_is_rejected() {
        let mut tree = tree_with_prompt("a");
        tree.set_text(
            ComponentId::Skills,
            "skills/deploy/SKILL.md",
            "---\nname: other\ndescription: does things\n---\nbody",
        );
        let err = tree.validate(&surface()).unwrap_err();
        assert!(matches!(err, TreeError::SkillNameMismatch { .. }));
    }

    #[test]
    fn valid_skill_passes() {
        let mut tree = tree_with_prompt("a");
        tree.set_text(
            ComponentId::Skills,
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: ships it\n---\nbody",
        );
        tree.validate(&surface()).unwrap();
    }

    #[test]
    fn duplicate_paths_are_rejected() {
        let mut tree = tree_with_prompt("a");
        tree.set(
            ComponentId::Guardrails,
            vec![
                Component {
                    path: "guardrails.md".into(),
                    content: "a".into(),
                },
                Component {
                    path: "guardrails.md".into(),
                    content: "b".into(),
                },
            ],
        );
        let err = tree.validate(&surface()).unwrap_err();
        assert!(matches!(err, TreeError::DuplicatePath(_)));
    }
}
