//! `hermes skills` over the profile's local `skills/` index.
//!
//! The production `skills_list` / `skill_view` tools own discovery, name
//! resolution, frontmatter parsing, and bounded reads. Registry-backed
//! install/update stays refused until the skills hub exists.

use super::{pretty_json, table, tool_call};
use crate::error::AppError;
use crate::home::ProfileHome;
use clap::{Args, Subcommand};
use serde_json::{json, Value};

#[derive(Debug, Args)]
pub struct SkillsArgs {
    #[command(subcommand)]
    pub command: Option<SkillsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SkillsCommand {
    /// List installed skills
    List {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show a skill's SKILL.md content
    Show {
        /// Skill name from `hermes skills list`
        name: String,
    },
    /// Install a skill from a registry
    Install {
        /// Skill identifier, e.g. owner/repo/skill
        identifier: String,
    },
    /// Update installed hub skills
    Update {
        /// Specific skill to update (default: all)
        name: Option<String>,
    },
}

pub fn skills_command(home: &ProfileHome, args: SkillsArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(SkillsCommand::List { json: false }) {
        SkillsCommand::List { json } => list(home, json),
        SkillsCommand::Show { name } => show(home, &name),
        SkillsCommand::Install { identifier } => Err(AppError::InvalidInput(format!(
            "skill installation for {identifier:?} is unavailable: the skills hub is not \
             implemented in this candidate, so no skill was installed"
        ))),
        SkillsCommand::Update { name } => Err(AppError::InvalidInput(format!(
            "skill update{} is unavailable: the skills hub is not implemented in this candidate, \
             so no skill was updated",
            name.map(|name| format!(" for {name:?}"))
                .unwrap_or_default()
        ))),
    }
}

fn list(home: &ProfileHome, as_json: bool) -> Result<String, AppError> {
    let value = tool_call(home, "skills_list", &json!({}))?;
    if as_json {
        return pretty_json(&value);
    }
    let skills = value
        .get("skills")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if skills.is_empty() {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("No skills found in skills/ directory.");
        return Ok(format!("{message}\n"));
    }
    let rows = skills
        .iter()
        .map(|skill| {
            vec![
                text(skill, "name"),
                skill
                    .get("category")
                    .and_then(Value::as_str)
                    .filter(|category| !category.is_empty())
                    .unwrap_or("-")
                    .to_owned(),
                one_line(&text(skill, "description")),
            ]
        })
        .collect::<Vec<_>>();
    Ok(table(&["NAME", "CATEGORY", "DESCRIPTION"], &rows))
}

fn show(home: &ProfileHome, name: &str) -> Result<String, AppError> {
    let value = tool_call(home, "skill_view", &json!({"name": name}))?;
    let mut output = text(&value, "content");
    if !output.ends_with('\n') {
        output.push('\n');
    }
    if value
        .get("content_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        output.push_str("[content truncated at the skill_view limit]\n");
    }
    Ok(output)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
