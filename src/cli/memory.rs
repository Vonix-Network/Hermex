//! `hermes memory` over the profile's built-in `MEMORY.md` / `USER.md` store.
//!
//! Reads use the same entry delimiter and first-wins dedupe as the production
//! `memory` tool. Writes are forwarded to that tool so budgets, secret checks,
//! and atomic batch behavior stay in one owner.

use super::{pretty_json, tool_call};
use crate::error::AppError;
use crate::home::ProfileHome;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const ENTRY_DELIMITER: &str = "\n§\n";
const MAX_STORE_FILE_BYTES: usize = 1_048_576;

#[derive(Debug, Args)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub command: Option<MemoryCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// List entries in the built-in memory store
    List {
        /// Store to read: memory (facts about work) or user (facts about the user)
        #[arg(long, value_enum, default_value_t = MemoryTargetArg::Memory)]
        target: MemoryTargetArg,
        /// Output JSON instead of a numbered list
        #[arg(long)]
        json: bool,
    },
    /// Show the raw contents of a built-in memory store
    Show {
        /// Store to read: memory (facts about work) or user (facts about the user)
        #[arg(long, value_enum, default_value_t = MemoryTargetArg::Memory)]
        target: MemoryTargetArg,
    },
    /// Add an entry to a built-in memory store
    Add {
        /// Entry text to save
        content: String,
        /// Store to write: memory (facts about work) or user (facts about the user)
        #[arg(long, value_enum, default_value_t = MemoryTargetArg::Memory)]
        target: MemoryTargetArg,
    },
    /// Remove an entry from a built-in memory store
    Remove {
        /// Exact entry or unique span to remove
        old_text: String,
        /// Store to write: memory (facts about work) or user (facts about the user)
        #[arg(long, value_enum, default_value_t = MemoryTargetArg::Memory)]
        target: MemoryTargetArg,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MemoryTargetArg {
    Memory,
    User,
}

impl MemoryTargetArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::User => "user",
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Memory => "MEMORY.md",
            Self::User => "USER.md",
        }
    }
}

pub fn memory_command(home: &ProfileHome, args: MemoryArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(MemoryCommand::List {
        target: MemoryTargetArg::Memory,
        json: false,
    }) {
        MemoryCommand::List { target, json } => list(home, target, json),
        MemoryCommand::Show { target } => show(home, target),
        MemoryCommand::Add { content, target } => {
            write(home, target, "add", json!({"content": content}))
        }
        MemoryCommand::Remove { old_text, target } => {
            write(home, target, "remove", json!({"old_text": old_text}))
        }
    }
}

fn store_path(home: &ProfileHome, target: MemoryTargetArg) -> PathBuf {
    home.home.join("memories").join(target.filename())
}

fn read_store(path: &Path) -> Result<Option<String>, AppError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        return Err(AppError::InvalidInput(format!(
            "refusing to follow symlinked memory store {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(AppError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_STORE_FILE_BYTES as u64 {
        return Err(AppError::InvalidInput(format!(
            "{} exceeds the {MAX_STORE_FILE_BYTES} byte read limit",
            path.display()
        )));
    }
    Ok(Some(fs::read_to_string(path)?))
}

fn load_entries(home: &ProfileHome, target: MemoryTargetArg) -> Result<Vec<String>, AppError> {
    let Some(text) = read_store(&store_path(home, target))? else {
        return Ok(Vec::new());
    };
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in text.split(ENTRY_DELIMITER) {
        let entry = part.strip_prefix('\u{feff}').unwrap_or(part).trim();
        if !entry.is_empty() && seen.insert(entry.to_owned()) {
            entries.push(entry.to_owned());
        }
    }
    Ok(entries)
}

fn list(home: &ProfileHome, target: MemoryTargetArg, as_json: bool) -> Result<String, AppError> {
    let entries = load_entries(home, target)?;
    let path = store_path(home, target);
    if as_json {
        return pretty_json(&json!({
            "target": target.as_str(),
            "path": path.display().to_string(),
            "count": entries.len(),
            "entries": entries,
        }));
    }
    let noun = if entries.len() == 1 {
        "entry"
    } else {
        "entries"
    };
    let mut output = format!(
        "{}: {} {noun} ({})\n",
        target.filename(),
        entries.len(),
        path.display()
    );
    for (index, entry) in entries.iter().enumerate() {
        output.push_str(&format!(
            "  {}. {}\n",
            index + 1,
            entry.replace('\n', "\n     ")
        ));
    }
    Ok(output)
}

fn show(home: &ProfileHome, target: MemoryTargetArg) -> Result<String, AppError> {
    let path = store_path(home, target);
    match read_store(&path)? {
        Some(text) if !text.trim().is_empty() => {
            let mut output = text;
            if !output.ends_with('\n') {
                output.push('\n');
            }
            Ok(output)
        }
        _ => Ok(format!(
            "{} is empty: {}\n",
            target.filename(),
            path.display()
        )),
    }
}

fn write(
    home: &ProfileHome,
    target: MemoryTargetArg,
    action: &str,
    fields: Value,
) -> Result<String, AppError> {
    let mut arguments = fields;
    arguments["action"] = json!(action);
    arguments["target"] = json!(target.as_str());
    let value = tool_call(home, "memory", &arguments)?;
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Saved.");
    Ok(format!("{message}\n"))
}
