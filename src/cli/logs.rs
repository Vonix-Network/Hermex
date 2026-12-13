//! `hermes logs`: tail the selected profile's durable session store.
//!
//! This candidate writes conversation records to `state.db` and no plain log
//! files, so the session transcript is the profile-local log source. Following
//! needs a watcher that does not exist yet and is refused instead of ignored.

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{SessionMessage, SessionStore};
use chrono::{DateTime, Local, Utc};
use clap::Args;

const MAX_SCANNED_SESSIONS: u32 = 64;

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// Number of entries to show (default: 50)
    #[arg(
        short = 'n',
        long = "limit",
        visible_alias = "lines",
        default_value_t = 50
    )]
    pub limit: u32,
    /// Follow the log in real time (like tail -f)
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Filter entries containing this session ID substring
    #[arg(long)]
    pub session: Option<String>,
}

pub fn logs_command(home: &ProfileHome, args: LogsArgs) -> Result<String, AppError> {
    if args.follow {
        return Err(AppError::InvalidInput(
            "live log following is unavailable: no log watcher is implemented in this candidate"
                .to_owned(),
        ));
    }
    if args.limit == 0 {
        return Err(AppError::InvalidInput(
            "--limit must be at least 1".to_owned(),
        ));
    }
    let state_path = home.state_path();
    if !state_path.is_file() {
        return Ok(format!(
            "No log entries in profile '{}': session store {} does not exist.\n",
            home.name,
            state_path.display()
        ));
    }

    let store = SessionStore::open(home)?;
    let sessions = store.list(MAX_SCANNED_SESSIONS)?;
    let mut messages: Vec<SessionMessage> = Vec::new();
    for session in sessions {
        if let Some(filter) = &args.session {
            if !session.id.contains(filter.as_str()) {
                continue;
            }
        }
        messages.extend(store.read_messages(&session.id)?);
    }
    messages.retain(|message| !message.content.is_empty());
    messages.sort_by_key(|message| (message.created_at, message.id));
    let start = messages.len().saturating_sub(args.limit as usize);
    let selected = &messages[start..];
    if selected.is_empty() {
        return Ok(format!(
            "No log entries in profile '{}' (session store {}).\n",
            home.name,
            state_path.display()
        ));
    }
    let mut output = String::new();
    for message in selected {
        let mut lines = message.content.lines();
        let first = lines.next().unwrap_or("");
        output.push_str(&format!(
            "{} {:<9} [{}] {}\n",
            stamp(message.created_at),
            message.role,
            message.session_id,
            first
        ));
        for line in lines {
            output.push_str(&format!("{:19} {line}\n", ""));
        }
    }
    Ok(output)
}

fn stamp(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .map(|instant| {
            instant
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| seconds.to_string())
}
