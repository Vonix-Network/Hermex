//! `hermex home migrate`: explicit, opt-in copy of config/skills/sessions from a legacy
//! Hermes home into the canonical Hermex home. Credentials (`.env`, `auth.json`, OAuth
//! caches, SQLite state databases) are never copied.

use crate::error::AppError;
use clap::{Args, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Args)]
pub struct HomeArgs {
    #[command(subcommand)]
    pub command: HomeCommand,
}

#[derive(Debug, Subcommand)]
pub enum HomeCommand {
    /// Copy config, skills, and sessions from a legacy ~/.hermes home (never credentials)
    Migrate {
        /// Legacy Hermes home (default: $HOME/.hermes)
        #[arg(long)]
        from: Option<PathBuf>,
        /// Hermex home (default: $HOME/.hermex)
        #[arg(long)]
        to: Option<PathBuf>,
        /// Overwrite files that already exist in the destination
        #[arg(long)]
        force: bool,
        /// Show what would be copied without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the resolved canonical Hermex home path
    Path,
}

fn user_home() -> Result<PathBuf, AppError> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| AppError::InvalidInput("HOME is not set".into()))
}

fn skipped_credential(name: &str) -> bool {
    matches!(
        name,
        ".env" | "auth.json" | "state.db" | "state.db-wal" | "state.db-shm"
    ) || name.ends_with(".env")
        || name.contains("oauth")
        || name.contains("token")
        || name.contains("credential")
}

fn copy_tree(
    source: &Path,
    dest: &Path,
    force: bool,
    dry_run: bool,
    report: &mut Vec<String>,
) -> Result<(), AppError> {
    if !source.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    let mut entries: Vec<_> = fs::read_dir(source)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if skipped_credential(&name_text) {
            report.push(format!("skip credential {}", entry.path().display()));
            continue;
        }
        let target = dest.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            // Never recurse into runtime/cache/logs or nested profile credential stores.
            if matches!(
                name_text.as_ref(),
                "cache" | "logs" | "state" | "node_modules" | ".git"
            ) {
                report.push(format!("skip runtime dir {}", entry.path().display()));
                continue;
            }
            if name_text == "profiles" {
                copy_profiles(&entry.path(), &target, force, dry_run, report)?;
            } else {
                copy_tree(&entry.path(), &target, force, dry_run, report)?;
            }
        } else if file_type.is_file() {
            if target.exists() && !force {
                report.push(format!("keep existing {}", target.display()));
                continue;
            }
            report.push(format!("copy {}", entry.path().display()));
            if !dry_run {
                fs::copy(entry.path(), &target)?;
            }
        }
    }
    Ok(())
}

fn copy_profiles(
    source: &Path,
    dest: &Path,
    force: bool,
    dry_run: bool,
    report: &mut Vec<String>,
) -> Result<(), AppError> {
    fs::create_dir_all(dest)?;
    let mut entries: Vec<_> = fs::read_dir(source)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if entry.file_type()?.is_dir() {
            copy_tree(
                &entry.path(),
                &dest.join(entry.file_name()),
                force,
                dry_run,
                report,
            )?;
        }
    }
    Ok(())
}

pub fn home_command(args: HomeArgs) -> Result<String, AppError> {
    match args.command {
        HomeCommand::Path => Ok(format!("{}\n", user_home()?.join(".hermex").display())),
        HomeCommand::Migrate {
            from,
            to,
            force,
            dry_run,
        } => {
            let base = user_home()?;
            let source = from.unwrap_or_else(|| base.join(".hermes"));
            let dest = to.unwrap_or_else(|| base.join(".hermex"));
            if !source.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "legacy upstream home not found: {}",
                    source.display()
                )));
            }
            if source == dest {
                return Err(AppError::InvalidInput(
                    "source and destination homes are the same directory".into(),
                ));
            }
            let mut report = Vec::new();
            if !dry_run {
                fs::create_dir_all(&dest)?;
            }
            for name in ["config.yaml", "skills", "sessions"] {
                let src = source.join(name);
                let dst = dest.join(name);
                if src.is_dir() {
                    copy_tree(&src, &dst, force, dry_run, &mut report)?;
                } else if src.is_file() {
                    if dst.exists() && !force {
                        report.push(format!("keep existing {}", dst.display()));
                    } else {
                        report.push(format!("copy {}", src.display()));
                        if !dry_run {
                            fs::copy(&src, &dst)?;
                        }
                    }
                }
            }
            // Named profiles carry their own config/skills/sessions; credentials filtered above.
            let profiles = source.join("profiles");
            if profiles.is_dir() {
                copy_profiles(
                    &profiles,
                    &dest.join("profiles"),
                    force,
                    dry_run,
                    &mut report,
                )?;
            }
            if !dry_run {
                let _ = fs::write(
                    dest.join(".hermex-migrated-from-hermes"),
                    format!("source={}\n", source.display()),
                );
            }
            let mut out = String::new();
            out.push_str(&format!(
                "{}Hermex home migration from legacy profile: {} -> {}\n",
                if dry_run { "(dry run) " } else { "" },
                source.display(),
                dest.display()
            ));
            for line in &report {
                out.push_str(&format!("  {line}\n"));
            }
            out.push_str(
                "Credentials were never copied. Re-authenticate with `hermex auth add <provider>` and keep HERMEX_HOME set for scripts.\n",
            );
            Ok(out)
        }
    }
}
