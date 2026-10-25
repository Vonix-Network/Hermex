//! The editable surface of one agent framework.
//!
//! Everything that differs between agent frameworks lives here as data — paths,
//! caps, frontmatter rules, trigger-line shape — so the tree logic exists once.

use crate::ComponentId;

/// The editable surface of one agent framework.
#[derive(Debug, Clone)]
pub struct SurfaceSpec {
    /// Surface name, e.g. `hermes` or `opencode`.
    pub name: &'static str,
    /// Paths that are always on and count against the cap.
    pub always_on: &'static [&'static str],
    /// Character cap on the concatenated always-on text.
    pub always_on_max: usize,
    /// Why the cap exists, quoted in the error.
    pub always_on_cap_reason: String,
    /// Directory holding on-demand skills.
    pub skill_dir: &'static str,
    /// Directory holding subagents.
    pub subagent_dir: &'static str,
    /// Directory holding scripts.
    pub script_dir: &'static str,
    /// Directory holding plugins, when the surface supports them.
    pub plugin_dir: Option<&'static str>,
    /// Reject a harness whose always-on text is empty.
    pub reject_empty_always_on: bool,
    /// Template for an auto-trigger line; `{name}` and `{desc}` are substituted.
    pub trigger_line: &'static str,
}

impl SurfaceSpec {
    /// Whether a relative path belongs to this surface.
    pub fn allows(&self, path: &str) -> bool {
        if self.always_on.contains(&path) {
            return true;
        }
        let under = |dir: &str, suffix: &str| -> bool {
            path.starts_with(dir) && path.len() > dir.len() + 1 && path.ends_with(suffix)
        };
        under(self.skill_dir, "/SKILL.md")
            || under(self.subagent_dir, "/AGENT.md")
            || under(self.script_dir, ".py")
            || self.plugin_dir.map(|d| under(d, ".ts")).unwrap_or(false)
    }

    /// The component a path belongs to, if any.
    pub fn component_for(&self, path: &str) -> Option<ComponentId> {
        if self.always_on.contains(&path) {
            return Some(match path {
                p if p.contains("system") => ComponentId::SystemPrompt,
                p if p.contains("guard") => ComponentId::Guardrails,
                p if p.contains("MEMORY") || p.contains("memory") => ComponentId::Memory,
                _ => ComponentId::ToolGuidance,
            });
        }
        if path.starts_with(self.skill_dir) {
            return Some(ComponentId::Skills);
        }
        if path.starts_with(self.subagent_dir) {
            return Some(ComponentId::Subagents);
        }
        if path.starts_with(self.script_dir) {
            return Some(ComponentId::Scripts);
        }
        if self
            .plugin_dir
            .map(|d| path.starts_with(d))
            .unwrap_or(false)
        {
            return Some(ComponentId::Plugins);
        }
        None
    }

    /// Render an auto-trigger line for a skill.
    pub fn trigger_for(&self, name: &str, description: &str) -> String {
        self.trigger_line
            .replace("{name}", name)
            .replace("{desc}", description)
    }
}

/// A surface shaped like an OpenCode-style agent: four always-on files, skills,
/// subagents, scripts, and plugins.
///
/// The cap of 24,000 characters is carried from the reference implementation,
/// whose rationale is that every always-on token competes with the agent's own
/// output budget.
pub fn opencode_like() -> SurfaceSpec {
    SurfaceSpec {
        name: "opencode-like",
        always_on: &[
            "systemprompt.md",
            "guardrails.md",
            "LongTermMEMORY.md",
            "tool_descriptions/tool_guidance.md",
        ],
        always_on_max: 24_000,
        always_on_cap_reason: "every token here competes with the agent's own output budget"
            .to_string(),
        skill_dir: "skills",
        subagent_dir: "sub_agents",
        script_dir: "scripts",
        plugin_dir: Some("plugin"),
        reject_empty_always_on: false,
        trigger_line: "- When {desc}, load the `{name}` skill.\n",
    }
}

/// Convenience alias for [`opencode_like`].
pub fn opencode_like_surface() -> SurfaceSpec {
    opencode_like()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface() -> SurfaceSpec {
        opencode_like()
    }

    #[test]
    fn always_on_paths_are_allowed() {
        let s = surface();
        for path in s.always_on {
            assert!(s.allows(path), "{path} should be allowed");
        }
    }

    #[test]
    fn structured_paths_are_allowed() {
        let s = surface();
        assert!(s.allows("skills/deploy/SKILL.md"));
        assert!(s.allows("sub_agents/probe/AGENT.md"));
        assert!(s.allows("scripts/pack.py"));
        assert!(s.allows("plugin/guard.ts"));
    }

    #[test]
    fn unrelated_paths_are_rejected() {
        let s = surface();
        assert!(!s.allows("random.txt"));
        assert!(!s.allows("skills/deploy/notes.md"));
        assert!(!s.allows("scripts/pack.sh"));
    }

    #[test]
    fn component_mapping_is_correct() {
        let s = surface();
        assert_eq!(
            s.component_for("systemprompt.md"),
            Some(ComponentId::SystemPrompt)
        );
        assert_eq!(
            s.component_for("skills/x/SKILL.md"),
            Some(ComponentId::Skills)
        );
        assert_eq!(s.component_for("plugin/p.ts"), Some(ComponentId::Plugins));
        assert_eq!(s.component_for("nope.txt"), None);
    }

    #[test]
    fn trigger_line_substitutes() {
        let line = surface().trigger_for("deploy", "shipping a release");
        assert!(line.contains("`deploy`"));
        assert!(line.contains("shipping a release"));
    }
}
