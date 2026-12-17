//! `hermes cron` over the production `cronjob_manage` tool surface.
//!
//! The tool is the only owner of the job store; this command lists, shows and
//! forwards lifecycle actions, then renders the same records the tool returns.
//! `run` is not implemented by the offline tool and its error is surfaced
//! verbatim rather than reported as a success.

use super::{pretty_json, table, tool_call};
use crate::error::AppError;
use crate::home::ProfileHome;
use clap::{Args, Subcommand};
use serde_json::{json, Value};

#[derive(Debug, Args)]
pub struct CronArgs {
    #[command(subcommand)]
    pub command: Option<CronCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CronCommand {
    /// List scheduled jobs
    List {
        /// Include disabled and completed jobs
        #[arg(long)]
        all: bool,
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show one scheduled job
    Show {
        /// Job ID or name
        job: String,
        /// Output JSON instead of formatted details
        #[arg(long)]
        json: bool,
    },
    /// Pause a scheduled job
    Pause {
        /// Job ID or name
        job: String,
    },
    /// Resume a paused job
    Resume {
        /// Job ID or name
        job: String,
    },
    /// Request a real run now, including delivery
    Run {
        /// Job ID or name
        job: String,
    },
    /// Remove a scheduled job
    #[command(alias = "rm", alias = "delete")]
    Remove {
        /// Job ID or name
        job: String,
    },
}

pub fn cron_command(home: &ProfileHome, args: CronArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(CronCommand::List {
        all: false,
        json: false,
    }) {
        CronCommand::List { all, json } => list(home, all, json),
        CronCommand::Show { job, json } => show(home, &job, json),
        CronCommand::Pause { job } => {
            let value = action(home, "pause", &job)?;
            let job = value.get("job").cloned().unwrap_or(Value::Null);
            Ok(format!(
                "Paused job: {} ({})\n",
                field(&job, "name"),
                field(&job, "job_id")
            ))
        }
        CronCommand::Resume { job } => {
            let value = action(home, "resume", &job)?;
            let job = value.get("job").cloned().unwrap_or(Value::Null);
            let mut output = format!(
                "Resumed job: {} ({})\n",
                field(&job, "name"),
                field(&job, "job_id")
            );
            if let Some(next) = job.get("next_run_at").and_then(Value::as_str) {
                output.push_str(&format!("  Next run: {next}\n"));
            }
            Ok(output)
        }
        CronCommand::Run { job } => {
            let value = action(home, "run", &job)?;
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Triggered job.");
            Ok(format!("{message}\n"))
        }
        CronCommand::Remove { job } => {
            let value = action(home, "remove", &job)?;
            let removed = value.get("removed_job").cloned().unwrap_or(Value::Null);
            Ok(format!(
                "Removed job: {} ({})\n",
                field(&removed, "name"),
                field(&removed, "id")
            ))
        }
    }
}

fn action(home: &ProfileHome, action: &str, job: &str) -> Result<Value, AppError> {
    tool_call(
        home,
        "cronjob_manage",
        &json!({"action": action, "job_id": job}),
    )
}

fn list(home: &ProfileHome, all: bool, as_json: bool) -> Result<String, AppError> {
    let mut value = tool_call(home, "cronjob_manage", &json!({"action": "list"}))?;
    if let Some(jobs) = value.get_mut("jobs").and_then(Value::as_array_mut) {
        if !all {
            jobs.retain(visible_without_all);
        }
        let count = jobs.len();
        value["count"] = json!(count);
    }
    let jobs = value
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if as_json {
        return pretty_json(&value);
    }
    if jobs.is_empty() {
        return Ok(format!(
            "No scheduled jobs in profile '{}'.\nCreate one with 'hermes cron create ...' or the /cron command in chat.\n",
            home.name
        ));
    }
    let rows = jobs
        .iter()
        .map(|job| {
            vec![
                field(job, "job_id").to_owned(),
                field(job, "name").to_owned(),
                field(job, "schedule").to_owned(),
                field(job, "repeat").to_owned(),
                field_or_dash(job, "next_run_at"),
                field(job, "deliver").to_owned(),
                field(job, "state").to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    Ok(table(
        &[
            "ID", "NAME", "SCHEDULE", "REPEAT", "NEXT RUN", "DELIVER", "STATUS",
        ],
        &rows,
    ))
}

fn visible_without_all(job: &Value) -> bool {
    let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    enabled || field(job, "state") == "paused"
}

fn show(home: &ProfileHome, reference: &str, as_json: bool) -> Result<String, AppError> {
    let value = tool_call(home, "cronjob_manage", &json!({"action": "list"}))?;
    let jobs = value
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let job = find_job(&jobs, reference)?;
    if as_json {
        return pretty_json(&job);
    }
    let mut output = format!("{} [{}]\n", field(&job, "job_id"), field(&job, "state"));
    for (label, key) in [
        ("Name", "name"),
        ("Schedule", "schedule"),
        ("Repeat", "repeat"),
        ("Next run", "next_run_at"),
        ("Deliver", "deliver"),
        ("Skills", "skills"),
        ("Prompt", "prompt_preview"),
    ] {
        let value = job.get(key);
        let text = match value {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        if !text.is_empty() {
            output.push_str(&format!("  {:<11}{text}\n", format!("{label}:")));
        }
    }
    Ok(output)
}

fn find_job(jobs: &[Value], reference: &str) -> Result<Value, AppError> {
    if reference.is_empty() {
        return Err(AppError::InvalidInput(
            "a job ID or name is required".to_owned(),
        ));
    }
    if let Some(job) = jobs.iter().find(|job| field(job, "job_id") == reference) {
        return Ok(job.clone());
    }
    let lower = reference.to_lowercase();
    let matches = jobs
        .iter()
        .filter(|job| field(job, "name").to_lowercase() == lower)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(AppError::InvalidInput(format!(
            "Job with ID or name {reference:?} not found. Use `hermes cron list` to inspect jobs."
        ))),
        [job] => Ok((*job).clone()),
        _ => {
            let ids = matches
                .iter()
                .map(|job| field(job, "job_id"))
                .collect::<Vec<_>>();
            Err(AppError::InvalidInput(format!(
                "Job name {reference:?} is ambiguous - matches {} jobs: {}. Use the job ID instead.",
                matches.len(),
                ids.join(", ")
            )))
        }
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn field_or_dash(value: &Value, key: &str) -> String {
    let text = field(value, key);
    if text.is_empty() {
        "-".to_owned()
    } else {
        text.to_owned()
    }
}
