//! `hermex pause` / `hermex resume` — the global emergency stop.

use crate::error::AppError;
use crate::estop;
use crate::home::ProfileHome;
use clap::Args;

#[derive(Debug, Args)]
pub struct PauseArgs {
    /// Optional reason stored in the sentinel and shown to users
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct ResumeArgs {}

pub fn pause_command(home: &ProfileHome, args: PauseArgs) -> Result<String, AppError> {
    let already = estop::is_engaged(home);
    let path = estop::engage(home, args.reason.as_deref())?;
    let state = estop::state(home);
    let reason = state
        .and_then(|(_, reason)| reason)
        .map(|reason| format!(" — reason: {reason}"))
        .unwrap_or_default();
    let verb = if already {
        "Still paused"
    } else {
        "Hermex paused"
    };
    Ok(format!(
        "⏸️  {verb}{reason}\n    sentinel: {}\n    Cron dispatch, kanban dispatch, and new gateway turns (messaging and interactive\n    CLI, TUI and Desktop turns alike) are on hold. In-flight work keeps running.\n    Run `hermex resume` to lift the pause.\n",
        path.display()
    ))
}

pub fn resume_command(home: &ProfileHome) -> Result<String, AppError> {
    if estop::disengage(home) {
        Ok("▶️  Hermex resumed — dispatch picks up on the next tick.\n".to_owned())
    } else {
        Ok(format!(
            "Hermex is not paused (no sentinel at {}).\n",
            estop::sentinel_path(home).display()
        ))
    }
}
