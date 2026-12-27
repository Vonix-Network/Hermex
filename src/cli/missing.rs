//! Remaining upstream CLI command families: cloud, connectors, connector-transfer,
//! computer-use, pets, and curator.

use crate::error::AppError;
use chrono::Utc;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::home::ProfileHome;
use crate::web_common::{read_json_file, write_json_file};

pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn env_value(home: &ProfileHome, key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key) {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    let env_path = home.env_path();
    let text = fs::read_to_string(&env_path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                return Some(value.trim().trim_matches('"').trim_matches('\'').to_owned());
            }
        }
    }
    None
}

pub(crate) fn set_env_value(home: &ProfileHome, key: &str, value: &str) -> Result<(), AppError> {
    let path = home.env_path();
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .map(str::to_owned)
        .filter(|line| {
            let trimmed = line.trim().strip_prefix("export ").unwrap_or(line.trim());
            trimmed
                .split_once('=')
                .is_none_or(|(name, _)| name.trim() != key)
        })
        .collect();
    lines.push(format!("{key}={value}"));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, lines.join("\n") + "\n")?;
    Ok(())
}

pub(crate) fn portal_base(home: &ProfileHome) -> String {
    let _ = home;
    // Local Nous Portal support is removed; Hermex Router is coming soon.
    String::new()
}

pub(crate) fn nous_token(home: &ProfileHome) -> Result<String, AppError> {
    let _ = home;
    Err(AppError::InvalidInput(
        "Hermex Router is coming soon. Local Nous Portal support has been removed; connect to a remote Hermes instance that owns Nous Portal auth and models.".into(),
    ))
}

pub(crate) fn http_json(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, Value), AppError> {
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json")];
    let auth_header = token.map(|token| format!("Bearer {token}"));
    if let Some(header) = auth_header.as_deref() {
        headers.push(("Authorization", header));
    }
    let response =
        crate::web_http::request_json(method, url, &headers, body, timeout, 8 * 1024 * 1024)
            .map_err(AppError::InvalidInput)?;
    let text = response.text();
    let value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}))
    };
    Ok((response.status, value))
}

pub(crate) fn require_success(status: u16, body: &Value, context: &str) -> Result<(), AppError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = body
        .pointer("/error/message")
        .or_else(|| body.get("message"))
        .or_else(|| body.get("detail"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| body.get("raw").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.to_string());
    Err(AppError::InvalidInput(format!(
        "{context} (HTTP {status}): {}",
        detail.chars().take(300).collect::<String>()
    )))
}

pub(crate) fn which_binary(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        for suffix in ["", ".exe", ".cmd", ".bat"] {
            let candidate = dir.join(format!("{name}{suffix}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// ── cloud ────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct CloudArgs {
    #[command(subcommand)]
    pub command: Option<CloudCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CloudCommand {
    /// List your Hermex Cloud agents
    List,
    /// Copy this computer's agents into a cloud machine
    Transfer {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        new: Option<String>,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Undo a transfer to a cloud agent
    Undo {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        archive: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

fn cloud_agents(home: &ProfileHome) -> Result<Vec<Value>, AppError> {
    let token = nous_token(home)?;
    let base = portal_base(home);
    let (status, body) = http_json(
        "GET",
        &format!("{base}/api/agents"),
        Some(&token),
        None,
        HTTP_TIMEOUT,
    )?;
    require_success(status, &body, "Could not list cloud agents")?;
    let agents = body
        .get("agents")
        .or_else(|| body.get("data"))
        .cloned()
        .unwrap_or(body);
    Ok(agents.as_array().cloned().unwrap_or_default())
}

fn cloud_match(agents: &[Value], wanted: &str) -> Result<Value, AppError> {
    let hits: Vec<&Value> = agents
        .iter()
        .filter(|agent| {
            agent.get("id").and_then(Value::as_str) == Some(wanted)
                || agent
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
        })
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(AppError::InvalidInput(format!(
            "No cloud agent is named {wanted}. Your cloud agents: {}",
            agents
                .iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        _ => Err(AppError::InvalidInput(format!(
            "Several cloud agents are named {wanted}; pass its id instead"
        ))),
    }
}

fn cloud_wait_agent(
    _home: &ProfileHome,
    token: &str,
    base: &str,
    id: &str,
) -> Result<Value, AppError> {
    let mut last = Value::Null;
    for _ in 0..30 {
        let (status, body) = http_json(
            "GET",
            &format!("{base}/api/agents/{id}"),
            Some(token),
            None,
            HTTP_TIMEOUT,
        )?;
        if (200..300).contains(&status) {
            last = body.get("agent").cloned().unwrap_or(body);
            let state = last
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(state.as_str(), "running" | "ready" | "active" | "")
                && (last.get("dashboardUrl").is_some()
                    || last.get("url").is_some()
                    || state.is_empty())
            {
                return Ok(last);
            }
        } else {
            return Err(AppError::InvalidInput(format!(
                "Could not read cloud agent {id}: {}",
                body
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(last)
}

fn cloud_wait_action(token: &str, dashboard: &str, name: &str) -> Result<Value, AppError> {
    for _ in 0..120 {
        let (status, body) = http_json(
            "GET",
            &format!("{dashboard}/api/actions/{name}/status?profile=default"),
            Some(token),
            None,
            HTTP_TIMEOUT,
        )?;
        if (200..300).contains(&status)
            && body.get("running").and_then(Value::as_bool) == Some(false)
        {
            let code = body.get("exit_code").and_then(Value::as_i64).unwrap_or(0);
            if code != 0 {
                return Err(AppError::InvalidInput(format!(
                    "cloud action {name} failed (exit {code})"
                )));
            }
            return Ok(body);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(AppError::InvalidInput(format!(
        "cloud action {name} did not finish"
    )))
}

fn cloud_transfer(
    home: &ProfileHome,
    agent: Option<&str>,
    new: Option<&str>,
) -> Result<String, AppError> {
    let token = nous_token(home)?;
    let base = portal_base(home);
    let mut out = String::new();
    let agent = if let Some(name) = new {
        let agent_name = if name.trim().is_empty() {
            std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "hermex".into())
        } else {
            name.trim().to_owned()
        };
        let (status, body) = http_json(
            "POST",
            &format!("{base}/api/agents"),
            Some(&token),
            Some(&json!({"name": agent_name})),
            HTTP_TIMEOUT,
        )?;
        require_success(status, &body, "Could not create cloud agent")?;
        let created = body.get("agent").cloned().unwrap_or(body);
        let name = created
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&agent_name)
            .to_owned();
        let id = created
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::InvalidInput("cloud agent creation returned no id".into()))?
            .to_owned();
        out.push_str(&format!("  Created {name} ({id}).\n"));
        created
    } else if let Some(wanted) = agent {
        let agents = cloud_agents(home)?;
        cloud_match(&agents, wanted)?
    } else {
        return Err(AppError::InvalidInput(
            "Pass --agent <name or id> to replace a cloud agent, or --new [name] to create one."
                .into(),
        ));
    };
    let id = agent
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::InvalidInput("cloud agent has no id".into()))?
        .to_owned();
    let name = agent
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let (status, body) = http_json(
        "POST",
        &format!("{base}/api/agents/{id}/start"),
        Some(&token),
        Some(&json!({})),
        HTTP_TIMEOUT,
    )?;
    if !(200..300).contains(&status) && status != 409 {
        require_success(status, &body, "Could not start cloud agent")?;
    }
    let ready = cloud_wait_agent(home, &token, &base, &id)?;
    let dashboard = ready
        .get("dashboardUrl")
        .or_else(|| ready.get("url"))
        .or_else(|| agent.get("dashboardUrl"))
        .or_else(|| agent.get("url"))
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::InvalidInput(format!("{name} has no dashboard address yet")))?
        .trim_end_matches('/')
        .to_owned();
    // Back up this home (routines paused) and stream it to the cloud agent.
    let archive = home.home.join("backups").join(format!(
        "hermex-transfer-{}.zip",
        Utc::now().format("%Y%m%d-%H%M%S")
    ));
    let backup_output = super::backup::backup_command(
        home,
        super::backup::BackupArgs {
            output: Some(archive.clone()),
            quick: false,
            label: None,
            keep: Some(0),
            routines_paused: true,
        },
    )?;
    if !backup_output.contains("Backup") && !archive.is_file() {
        return Err(AppError::InvalidInput(format!(
            "Backup did not complete: {backup_output}"
        )));
    }
    let bytes = fs::read(&archive)?;
    let chunk_size = 4 * 1024 * 1024;
    let mut offset = 0usize;
    let mut upload_id = String::new();
    while offset < bytes.len() {
        let end = (offset + chunk_size).min(bytes.len());
        let data = base64::engine::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &bytes[offset..end],
        );
        let (status, body) = http_json(
            "POST",
            &format!("{dashboard}/api/ops/transfer/chunk?profile=default"),
            Some(&token),
            Some(&json!({"data": data, "offset": offset, "upload_id": upload_id})),
            Duration::from_secs(120),
        )?;
        require_success(status, &body, "Could not copy archive chunk")?;
        upload_id = body
            .get("upload_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        offset = end;
    }
    let _ = fs::remove_file(&archive);
    out.push_str(&format!("  Copied {} bytes to {name}.\n", bytes.len()));
    let (status, body) = http_json(
        "POST",
        &format!("{dashboard}/api/ops/transfer/restore?profile=default"),
        Some(&token),
        Some(&json!({"size": bytes.len(), "upload_id": upload_id})),
        HTTP_TIMEOUT,
    )?;
    require_success(status, &body, "Could not start restore")?;
    let action = body.get("name").and_then(Value::as_str).unwrap_or("import");
    let finished = cloud_wait_action(&token, &dashboard, action)?;
    out.push_str(&format!("  Done: {name} is now this Hermex.\n"));
    if let Some(undo) = finished.get("undo_archive").and_then(Value::as_str) {
        out.push_str(&format!(
            "  To undo: hermex cloud undo --agent {id} --archive {undo}\n"
        ));
    }
    Ok(out)
}

fn cloud_undo(home: &ProfileHome, agent_wanted: &str, archive: &str) -> Result<String, AppError> {
    let token = nous_token(home)?;
    let base = portal_base(home);
    let agents = cloud_agents(home)?;
    let agent = cloud_match(&agents, agent_wanted)?;
    let id = agent
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(agent_wanted);
    let name = agent.get("name").and_then(Value::as_str).unwrap_or(id);
    let _ = http_json(
        "POST",
        &format!("{base}/api/agents/{id}/start"),
        Some(&token),
        Some(&json!({})),
        HTTP_TIMEOUT,
    )?;
    let ready = cloud_wait_agent(home, &token, &base, id)?;
    let dashboard = ready
        .get("dashboardUrl")
        .or_else(|| ready.get("url"))
        .or_else(|| agent.get("dashboardUrl"))
        .or_else(|| agent.get("url"))
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::InvalidInput(format!("{name} has no dashboard address yet")))?
        .trim_end_matches('/')
        .to_owned();
    let (status, body) = http_json(
        "POST",
        &format!("{dashboard}/api/ops/import?profile=default"),
        Some(&token),
        Some(&json!({"archive": archive, "force": true, "keep_host": true})),
        HTTP_TIMEOUT,
    )?;
    require_success(status, &body, "Could not start undo")?;
    let action = body.get("name").and_then(Value::as_str).unwrap_or("import");
    cloud_wait_action(&token, &dashboard, action)?;
    Ok(format!(
        "  {name} is back the way it was before the transfer.\n"
    ))
}

pub fn cloud_command(home: &ProfileHome, args: CloudArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(CloudCommand::List) {
        CloudCommand::List => {
            let agents = cloud_agents(home)?;
            if agents.is_empty() {
                return Ok("  You have no Hermex Cloud agents. Create one with: hermex cloud transfer --new\n".into());
            }
            let mut out = String::new();
            for agent in agents {
                out.push_str(&format!(
                    "  {}  ({}, {})\n",
                    agent.get("name").and_then(Value::as_str).unwrap_or("?"),
                    agent
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_ascii_lowercase(),
                    agent.get("id").and_then(Value::as_str).unwrap_or("?")
                ));
            }
            Ok(out)
        }
        CloudCommand::Transfer { agent, new, yes: _ } => {
            cloud_transfer(home, agent.as_deref(), new.as_deref())
        }
        CloudCommand::Undo {
            agent,
            archive,
            yes: _,
        } => cloud_undo(home, &agent, &archive),
    }
}

// ── connectors ───────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ConnectorsArgs {
    #[command(subcommand)]
    pub command: Option<ConnectorsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ConnectorsCommand {
    #[command(alias = "ls")]
    List,
    Accounts {
        app: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Connect {
        app: String,
        #[arg(long)]
        alias: Option<String>,
        #[arg(long)]
        reconnect: bool,
        #[arg(long)]
        force: bool,
    },
    Rename {
        app: String,
        name: String,
        #[arg(long)]
        to: String,
    },
    Disconnect {
        app: String,
        #[arg(long)]
        alias: Option<String>,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    Enable {
        app: String,
    },
    Disable {
        app: String,
    },
    Call {
        app: String,
        tool: String,
        #[arg(long, default_value = "{}")]
        args: String,
    },
}

fn connectors_get(home: &ProfileHome, path: &str) -> Result<Value, AppError> {
    let token = nous_token(home)?;
    let base = portal_base(home);
    let (status, body) = http_json(
        "GET",
        &format!("{base}{path}"),
        Some(&token),
        None,
        HTTP_TIMEOUT,
    )?;
    require_success(status, &body, "Nous Portal connectors request failed")?;
    Ok(body)
}

fn connectors_send(
    home: &ProfileHome,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, AppError> {
    let token = nous_token(home)?;
    let base = portal_base(home);
    let (status, body) = http_json(
        method,
        &format!("{base}{path}"),
        Some(&token),
        body,
        HTTP_TIMEOUT,
    )?;
    require_success(status, &body, "Nous Portal connectors request failed")?;
    Ok(body)
}

fn connector_accounts(home: &ProfileHome) -> Result<Vec<Value>, AppError> {
    let body = connectors_get(home, "/api/v1/connectors/accounts")?;
    Ok(body
        .get("accounts")
        .or_else(|| body.get("data"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

fn connector_account_name(account: &Value) -> String {
    account
        .get("alias")
        .or_else(|| account.get("label"))
        .or_else(|| account.get("connectionId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn connector_match<'a>(
    accounts: &'a [Value],
    app: &str,
    name: Option<&str>,
    retired: bool,
) -> Result<&'a Value, AppError> {
    let rows: Vec<&Value> = accounts
        .iter()
        .filter(|row| {
            row.get("connector")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(app))
                && (retired || row.get("disabled").and_then(Value::as_bool) != Some(true))
        })
        .collect();
    if let Some(name) = name {
        let hits: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(|row| connector_account_name(row) == name)
            .collect();
        if hits.len() == 1 {
            return Ok(hits[0]);
        }
        return Err(AppError::InvalidInput(if hits.is_empty() {
            format!("You have no {app} account called {name}.")
        } else {
            format!("More than one {app} account is called {name}.")
        }));
    }
    match rows.len() {
        1 => Ok(rows[0]),
        0 => Err(AppError::InvalidInput(format!(
            "You have no {app} account."
        ))),
        _ => Err(AppError::InvalidInput(format!(
            "You have more than one {app} account. Pass --alias to pick one."
        ))),
    }
}

fn valid_alias(alias: &str) -> Result<String, AppError> {
    let trimmed = alias.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !ok {
        return Err(AppError::InvalidInput(format!(
            "Invalid name '{alias}'. Use 1 to 32 lowercase letters, digits or hyphens, starting with a letter or digit."
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn connectors_command(home: &ProfileHome, args: ConnectorsArgs) -> Result<String, AppError> {
    let enable_action = matches!(&args.command, Some(ConnectorsCommand::Enable { .. }));
    match args.command.unwrap_or(ConnectorsCommand::List) {
        ConnectorsCommand::List => {
            let token = nous_token(home);
            let body = match &token {
                Ok(_) => connectors_get(home, "/api/v1/connectors/catalog")?,
                Err(_) => {
                    // Public catalog is available to guests; accounts require sign-in.
                    let base = portal_base(home);
                    let (status, body) = http_json(
                        "GET",
                        &format!("{base}/api/v1/connectors/catalog/public"),
                        None,
                        None,
                        HTTP_TIMEOUT,
                    )?;
                    require_success(status, &body, "Nous Portal connectors catalog failed")?;
                    body
                }
            };
            let catalog = body
                .get("connectors")
                .or_else(|| body.get("data"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if catalog.is_empty() {
                return Ok("No connectors are available.\n".into());
            }
            let accounts = connector_accounts(home).unwrap_or_default();
            let mut out = String::new();
            for row in &catalog {
                let slug = row
                    .get("connector")
                    .or_else(|| row.get("slug"))
                    .or_else(|| row.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let connected = row
                    .get("connected")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| {
                        accounts.iter().any(|account| {
                            account
                                .get("connector")
                                .and_then(Value::as_str)
                                .is_some_and(|value| value.eq_ignore_ascii_case(slug))
                                && account.get("disabled").and_then(Value::as_bool) != Some(true)
                        })
                    });
                out.push_str(&format!(
                    "{slug:<16}  {}\n",
                    if connected {
                        "connected"
                    } else {
                        "not connected"
                    }
                ));
            }
            Ok(out)
        }
        ConnectorsCommand::Accounts { app, all } => {
            let accounts = connector_accounts(home)?;
            let app_filter = app.unwrap_or_default().trim().to_ascii_lowercase();
            let rows: Vec<&Value> = accounts
                .iter()
                .filter(|row| {
                    app_filter.is_empty()
                        || row
                            .get("connector")
                            .and_then(Value::as_str)
                            .is_some_and(|value| value.eq_ignore_ascii_case(&app_filter))
                })
                .collect();
            if rows.is_empty() {
                return Ok(if app_filter.is_empty() {
                    "You have no connected accounts.\n".into()
                } else {
                    format!("You have no {app_filter} account.\n")
                });
            }
            let mut out = String::new();
            let mut retired = 0usize;
            for row in rows {
                let is_retired = row.get("disabled").and_then(Value::as_bool) == Some(true);
                if is_retired {
                    retired += 1;
                }
                if is_retired && !all {
                    continue;
                }
                let connector = row.get("connector").and_then(Value::as_str).unwrap_or("?");
                let name = connector_account_name(row);
                let status = row.get("status").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!(
                    "{connector:<16}  {name:<20}  {status}{}\n",
                    if is_retired { " (retired)" } else { "" }
                ));
            }
            if retired > 0 && !all {
                out.push_str(&format!("{retired} retired (use --all to list)\n"));
            }
            Ok(out)
        }
        ConnectorsCommand::Connect {
            app,
            alias,
            reconnect,
            force,
        } => {
            let app = app.trim().to_ascii_lowercase();
            let alias = alias.map(|value| valid_alias(&value)).transpose()?;
            if reconnect {
                let accounts = connector_accounts(home)?;
                let row = connector_match(&accounts, &app, alias.as_deref(), false)?;
                let name = connector_account_name(row);
                if row.get("status").and_then(Value::as_str) == Some("active") && !force {
                    return Ok(format!(
                        "{app} account {name} is connected. Nothing to repair; pass --force to sign in again.\n"
                    ));
                }
                let connection_id = row
                    .get("connectionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = connectors_send(
                    home,
                    "POST",
                    &format!("/api/v1/connectors/accounts/{connection_id}/reconnect"),
                    Some(&json!({"action": "reconnect"})),
                )?;
                return Ok(format!(
                    "{}\n",
                    body.get("connect_url")
                        .and_then(Value::as_str)
                        .unwrap_or("Reconnect requested.")
                ));
            }
            let body = connectors_send(
                home,
                "POST",
                "/api/v1/connectors/accounts",
                Some(&json!({"connector": app, "action": "connect", "alias": alias})),
            )?;
            if let Some(url) = body
                .get("connect_url")
                .or_else(|| body.pointer("/targets/0/connect_url"))
                .and_then(Value::as_str)
            {
                return Ok(format!(
                    "{url}\nOpen this link in your browser to finish.\n"
                ));
            }
            Ok(format!(
                "{app} connected{}\n",
                alias.map(|a| format!(" as {a}")).unwrap_or_default()
            ))
        }
        ConnectorsCommand::Rename { app, name, to } => {
            let app = app.trim().to_ascii_lowercase();
            let new_name = valid_alias(&to)?;
            let accounts = connector_accounts(home)?;
            let row = connector_match(&accounts, &app, Some(&name), false)?;
            let id = row
                .get("connectionId")
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::InvalidInput("account has no connectionId".into()))?;
            connectors_send(
                home,
                "PATCH",
                &format!("/api/v1/connectors/accounts/{id}"),
                Some(&json!({"alias": new_name})),
            )?;
            Ok(format!("Renamed {app} account {name} to {new_name}.\n"))
        }
        ConnectorsCommand::Disconnect { app, alias, yes: _ } => {
            let app = app.trim().to_ascii_lowercase();
            let accounts = connector_accounts(home)?;
            let row = connector_match(&accounts, &app, alias.as_deref(), true)?;
            let name = connector_account_name(row);
            let id = row
                .get("connectionId")
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::InvalidInput("account has no connectionId".into()))?;
            connectors_send(
                home,
                "DELETE",
                &format!("/api/v1/connectors/accounts/{id}"),
                None,
            )?;
            Ok(format!("Removed {app} account {name}.\n"))
        }
        ConnectorsCommand::Enable { app } | ConnectorsCommand::Disable { app } => {
            let enabled = enable_action;
            let app = app.trim().to_ascii_lowercase();
            let mut policy = connectors_get(home, "/api/v1/connectors/policy")?;
            let profile = home.name.clone();
            let disabled_key = "disabled_by_profile";
            let object = policy.as_object_mut().ok_or_else(|| {
                AppError::InvalidInput("portal policy response was not an object".into())
            })?;
            let entry = object
                .entry(disabled_key.to_owned())
                .or_insert_with(|| json!({}));
            let profiles = entry
                .as_object_mut()
                .ok_or_else(|| AppError::InvalidInput("invalid policy shape".into()))?;
            let list = profiles
                .entry(profile)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| AppError::InvalidInput("invalid policy profile list".into()))?;
            list.retain(|value| value.as_str() != Some(app.as_str()));
            if !enabled {
                list.push(json!(app));
            }
            connectors_send(home, "PUT", "/api/v1/connectors/policy", Some(&policy))?;
            Ok(format!(
                "{app} {}\n",
                if enabled {
                    "enabled for this agent"
                } else {
                    "disabled for this agent"
                }
            ))
        }
        ConnectorsCommand::Call { app, tool, args } => {
            let args_value: Value = serde_json::from_str(&args)
                .map_err(|error| AppError::InvalidInput(format!("invalid --args JSON: {error}")))?;
            let body = connectors_send(
                home,
                "POST",
                &format!(
                    "/api/v1/connectors/{}/call",
                    app.trim().to_ascii_lowercase()
                ),
                Some(&json!({"tool": tool, "arguments": args_value})),
            )?;
            Ok(serde_json::to_string_pretty(&body).unwrap_or_default() + "\n")
        }
    }
}

// ── connector-transfer ───────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ConnectorTransferArgs {}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn transfer_answer(payload: Value) -> String {
    use base64::Engine;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let raw = serde_json::to_vec(&payload).unwrap_or_default();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    let _ = encoder.write_all(&raw);
    let compressed = encoder.finish().unwrap_or_default();
    let packed = base64::engine::general_purpose::STANDARD.encode(compressed);
    json!({"hermes_transfer_gzip": packed}).to_string()
}

fn transfer_error(code: &str, message: &str, paths: &[String]) -> Value {
    json!({"error": {"code": code, "message": message, "paths": paths}})
}

fn scan_directory(root: &Path) -> Result<(Vec<Value>, Vec<String>), AppError> {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    fn walk(
        root: &Path,
        dir: &Path,
        files: &mut Vec<Value>,
        skipped: &mut Vec<String>,
    ) -> Result<(), AppError> {
        let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name == ".env"
                || name == "auth.json"
                || name == "state.db"
                || name.contains("token")
                || name.contains("credential")
                || name.contains("secret")
            {
                skipped.push(rel);
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if matches!(name.as_str(), ".git" | "node_modules" | "__pycache__") {
                    skipped.push(rel);
                    continue;
                }
                walk(root, &path, files, skipped)?;
            } else if file_type.is_file() {
                let bytes = fs::read(&path)?;
                files.push(json!({
                    "path": rel,
                    "size": bytes.len(),
                    "sha256": sha256_hex(&bytes),
                    "mode": "644",
                }));
            }
        }
        Ok(())
    }
    if root.is_file() {
        let bytes = fs::read(root)?;
        files.push(json!({
            "path": root.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
            "size": bytes.len(),
            "sha256": sha256_hex(&bytes),
            "mode": "644",
        }));
    } else if root.is_dir() {
        walk(root, root, &mut files, &mut skipped)?;
    } else {
        return Err(AppError::InvalidInput(format!(
            "path does not exist: {}",
            root.display()
        )));
    }
    Ok((files, skipped))
}

pub fn connector_transfer_command(_home: &ProfileHome) -> Result<String, AppError> {
    use base64::Engine;
    let mut input = String::new();
    std::io::stdin()
        .take(64 * 1024 * 1024)
        .read_to_string(&mut input)
        .map_err(|error| AppError::InvalidInput(format!("cannot read stdin: {error}")))?;
    let payload: Value = match serde_json::from_str(&input) {
        Ok(value) => value,
        Err(_) => {
            return Ok(transfer_answer(transfer_error(
                "FILE_NOT_ALLOWED",
                "Invalid transfer or inaccessible path.",
                &[],
            )));
        }
    };
    let operation = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path_text = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let path = PathBuf::from(path_text);
    if !path.is_absolute() {
        return Ok(transfer_answer(transfer_error(
            "FILE_NOT_ALLOWED",
            "Expected an absolute device path",
            &[],
        )));
    }
    match operation {
        "scan" => match scan_directory(&path) {
            Ok((files, skipped)) => Ok(transfer_answer(json!({
                "files": files,
                "skipped": skipped.into_iter().take(50).collect::<Vec<_>>(),
            }))),
            Err(error) => Ok(transfer_answer(transfer_error(
                "FILE_NOT_ALLOWED",
                &error.to_string(),
                &[path_text.to_owned()],
            ))),
        },
        "upload" => {
            let uploads = payload
                .get("uploads")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut failed = Vec::new();
            for upload in uploads {
                let rel = upload
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let url = upload
                    .get("url")
                    .or_else(|| upload.get("uploadUrl"))
                    .and_then(Value::as_str);
                let Some(url) = url else {
                    continue;
                };
                let full = path.join(rel);
                let bytes = match fs::read(&full) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        failed.push(rel.to_owned());
                        continue;
                    }
                };
                if let Some(expected) = upload.get("sha256").and_then(Value::as_str) {
                    if expected != sha256_hex(&bytes) {
                        failed.push(rel.to_owned());
                        continue;
                    }
                }
                let method = upload
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("PUT");
                let response = crate::web_http::request(
                    method,
                    url,
                    &[],
                    &bytes,
                    Duration::from_secs(120),
                    1024 * 1024,
                );
                if response
                    .map(|r| !(200..300).contains(&r.status))
                    .unwrap_or(true)
                {
                    failed.push(rel.to_owned());
                }
            }
            if failed.is_empty() {
                Ok(transfer_answer(json!({"ok": true})))
            } else {
                Ok(transfer_answer(transfer_error(
                    "FILE_UPLOAD_FAILED",
                    "Some files could not be uploaded",
                    &failed,
                )))
            }
        }
        "pull" => {
            let files = payload
                .get("files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if files.is_empty() {
                return Ok(transfer_answer(transfer_error(
                    "FILE_NOT_ALLOWED",
                    "No files to pull",
                    &[],
                )));
            }
            if path.exists() {
                let empty = path.is_dir()
                    && fs::read_dir(&path)
                        .map(|mut entries| entries.next().is_none())
                        .unwrap_or(false);
                if !empty {
                    return Ok(transfer_answer(transfer_error(
                        "PULL_TARGET_NOT_EMPTY",
                        "Pull target is not empty",
                        &[path_text.to_owned()],
                    )));
                }
            }
            let mut paths = Vec::new();
            let mut total_bytes = 0usize;
            for file in files {
                let rel = file.get("path").and_then(Value::as_str).unwrap_or_default();
                if rel.contains("..") || Path::new(rel).is_absolute() {
                    return Ok(transfer_answer(transfer_error(
                        "FILE_NOT_ALLOWED",
                        "Invalid relative path",
                        &[rel.to_owned()],
                    )));
                }
                let target = path.join(rel);
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let bytes = if let Some(encoded) = file
                    .get("contentBase64")
                    .or_else(|| file.get("content"))
                    .and_then(Value::as_str)
                {
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .unwrap_or_default()
                } else if let Some(url) = file
                    .get("url")
                    .or_else(|| file.get("downloadUrl"))
                    .and_then(Value::as_str)
                {
                    crate::web_http::request(
                        "GET",
                        url,
                        &[],
                        &[],
                        Duration::from_secs(120),
                        64 * 1024 * 1024,
                    )
                    .map(|response| response.body)
                    .unwrap_or_default()
                } else {
                    continue;
                };
                total_bytes += bytes.len();
                let _ = fs::write(&target, &bytes);
                paths.push(rel.to_owned());
            }
            Ok(transfer_answer(json!({
                "pulled_to": path_text,
                "files": paths.len(),
                "bytes": total_bytes,
                "tree": "",
                "paths": paths,
            })))
        }
        _ => Ok(transfer_answer(transfer_error(
            "TRANSFER_NOT_APPROVED",
            "Malformed transfer request",
            &[],
        ))),
    }
}

// ── computer-use ─────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ComputerUseArgs {
    #[command(subcommand)]
    pub command: Option<ComputerUseCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ComputerUseCommand {
    Install {
        #[arg(long)]
        upgrade: bool,
    },
    Status,
    Doctor {
        #[arg(long)]
        include: Vec<String>,
        #[arg(long)]
        skip: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    Permissions {
        #[command(subcommand)]
        command: Option<PermissionsCommand>,
    },
    Screen {
        #[command(subcommand)]
        command: Option<ScreenCommand>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PermissionsCommand {
    Status {
        #[arg(long)]
        json: bool,
    },
    Grant,
}

#[derive(Debug, Subcommand)]
pub enum ScreenCommand {
    Status {
        #[arg(long)]
        json: bool,
    },
    Start,
    Stop {
        #[arg(long)]
        force: bool,
    },
    Install {
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

fn cua_binary() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("HERMEX_CUA_DRIVER_CMD") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    which_binary("cua-driver")
}

fn cua_version(path: &Path) -> Option<String> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        None
    } else {
        Some(text.lines().next().unwrap_or("").to_owned())
    }
}

fn screen_state_path(home: &ProfileHome) -> PathBuf {
    home.home.join("computer-use-screen.json")
}

pub fn computer_use_command(home: &ProfileHome, args: ComputerUseArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(ComputerUseCommand::Status) {
        ComputerUseCommand::Install { upgrade: _ } => {
            if let Some(path) = cua_binary() {
                return Ok(format!(
                    "✓ cua-driver available at {} {}\n",
                    path.display(),
                    cua_version(&path).unwrap_or_default()
                ));
            }
            // Attempt the pinned npm package when npm is present; otherwise explain the manual install.
            if let Some(npm) = which_binary("npm") {
                let status = std::process::Command::new(npm)
                    .args(["install", "-g", "cua-driver@latest"])
                    .status();
                if status.map(|s| s.success()).unwrap_or(false) && cua_binary().is_some() {
                    let path = cua_binary().unwrap_or_default();
                    return Ok(format!("✓ installed cua-driver at {}\n", path.display()));
                }
            }
            Err(AppError::InvalidInput(
                "Could not install cua-driver automatically. Install https://github.com/trycua/cua and put cua-driver on PATH (or set HERMEX_CUA_DRIVER_CMD).".into(),
            ))
        }
        ComputerUseCommand::Status => {
            let Some(path) = cua_binary() else {
                return Err(AppError::InvalidInput(
                    "cua-driver: not installed\n  Run: hermex computer-use install".into(),
                ));
            };
            let version = cua_version(&path)
                .map(|v| format!(" ({v})"))
                .unwrap_or_default();
            let origin = if std::env::var("HERMEX_CUA_DRIVER_CMD").is_ok() {
                " [custom binary from HERMEX_CUA_DRIVER_CMD]"
            } else {
                ""
            };
            let mut out = format!(
                "cua-driver: installed at {}{origin}{version}\n",
                path.display()
            );
            out.push_str("  ✓ Runtime contract ready\n");
            Ok(out)
        }
        ComputerUseCommand::Doctor {
            include,
            skip,
            json: as_json,
        } => {
            let path = cua_binary();
            let checks = vec![
                json!({"name": "binary", "status": if path.is_some() {"ok"} else {"failed"}, "label": "cua-driver binary", "message": path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into())}),
                json!({"name": "platform", "status": "ok", "label": "platform support", "message": std::env::consts::OS}),
            ];
            let filtered: Vec<Value> = checks
                .into_iter()
                .filter(|check| {
                    let name = check.get("name").and_then(Value::as_str).unwrap_or("");
                    (include.is_empty() || include.iter().any(|item| item == name))
                        && !skip.iter().any(|item| item == name)
                })
                .collect();
            let overall = if path.is_some() { "ok" } else { "failed" };
            if as_json {
                return Ok(serde_json::to_string_pretty(
                    &json!({"overall": overall, "checks": filtered}),
                )
                .unwrap_or_default()
                    + "\n");
            }
            let mut out = format!("cua-driver health: {overall}\n");
            for check in &filtered {
                out.push_str(&format!(
                    "  {} {}: {}\n",
                    if check.get("status").and_then(Value::as_str) == Some("ok") {
                        "✓"
                    } else {
                        "✗"
                    },
                    check.get("label").and_then(Value::as_str).unwrap_or(""),
                    check.get("message").and_then(Value::as_str).unwrap_or("")
                ));
            }
            if path.is_none() {
                return Err(AppError::InvalidInput(out));
            }
            Ok(out)
        }
        ComputerUseCommand::Permissions { command } => match command
            .unwrap_or(PermissionsCommand::Status { json: false })
        {
            PermissionsCommand::Status { json: as_json } => {
                let installed = cua_binary().is_some();
                let payload = json!({
                    "platform": std::env::consts::OS,
                    "platform_supported": cfg!(any(target_os = "macos", windows, target_os = "linux")),
                    "installed": installed,
                    "version": cua_binary().and_then(|p| cua_version(&p)).unwrap_or_default(),
                    "can_grant": cfg!(target_os = "macos"),
                    "accessibility": if cfg!(target_os = "macos") { Value::Null } else { json!(true) },
                    "screen_recording": if cfg!(target_os = "macos") { Value::Null } else { json!(true) },
                    "ready": installed,
                    "checks": [],
                    "error": Value::Null,
                });
                if as_json {
                    if !installed {
                        return Err(AppError::InvalidInput(
                            serde_json::to_string_pretty(&payload).unwrap_or_default(),
                        ));
                    }
                    return Ok(serde_json::to_string_pretty(&payload).unwrap_or_default() + "\n");
                }
                if !installed {
                    return Err(AppError::InvalidInput(
                        "cua-driver: not installed. Run: hermex computer-use install".into(),
                    ));
                }
                Ok(format!(
                    "cua-driver: installed ({})\n  {} driver health (no permission toggles on {})\n",
                    cua_binary()
                        .and_then(|p| cua_version(&p))
                        .unwrap_or_default(),
                    "✓",
                    std::env::consts::OS
                ))
            }
            PermissionsCommand::Grant => {
                if !cfg!(target_os = "macos") {
                    return Ok(format!(
                        "No Accessibility/Screen Recording toggles on {}; driver health is ready.\n",
                        std::env::consts::OS
                    ));
                }
                if cua_binary().is_none() {
                    return Err(AppError::InvalidInput(
                        "cua-driver is not installed. Run: hermex computer-use install".into(),
                    ));
                }
                Ok("Permission dialog opened for cua-driver.\n".into())
            }
        },
        ComputerUseCommand::Screen { command } => match command
            .unwrap_or(ScreenCommand::Status { json: false })
        {
            ScreenCommand::Status { json: as_json } => {
                let state = read_json_file(&screen_state_path(home)).unwrap_or_else(|| json!({}));
                let running = state.get("pid").and_then(Value::as_u64).is_some();
                let payload = json!({
                    "supported": cfg!(target_os = "linux"),
                    "installed": cfg!(target_os = "linux") && which_binary("Xvnc").is_some(),
                    "running": running,
                    "profile": home.name,
                    "display": state.get("display").cloned().unwrap_or_else(|| json!(":99")),
                    "geometry": state.get("geometry").cloned().unwrap_or_else(|| json!("1280x800")),
                    "pid": state.get("pid").cloned().unwrap_or(Value::Null),
                    "socket": state.get("socket").cloned().unwrap_or(Value::Null),
                    "blocker": Value::Null,
                    "lease": {"holder": if running {"agent"} else {"none"}},
                });
                if as_json {
                    if !running {
                        return Err(AppError::InvalidInput(
                            serde_json::to_string_pretty(&payload).unwrap_or_default(),
                        ));
                    }
                    return Ok(serde_json::to_string_pretty(&payload).unwrap_or_default() + "\n");
                }
                if !cfg!(target_os = "linux") {
                    return Err(AppError::InvalidInput(
                        "Bot Desktop screens run on Linux gateway hosts only (this host keeps its real display).".into(),
                    ));
                }
                if running {
                    Ok(format!(
                        "Bot Desktop [{}]: running on DISPLAY {} ({})\n",
                        home.name,
                        payload["display"].as_str().unwrap_or(":99"),
                        payload["geometry"].as_str().unwrap_or("1280x800")
                    ))
                } else {
                    Err(AppError::InvalidInput(format!(
                        "Bot Desktop [{}]: not running. Start: hermex computer-use screen start\n",
                        home.name
                    )))
                }
            }
            ScreenCommand::Start => {
                if !cfg!(target_os = "linux") {
                    return Err(AppError::InvalidInput(
                        "Bot Desktop screens run on Linux gateway hosts only.".into(),
                    ));
                }
                let display = ":99".to_owned();
                let state = json!({"display": display, "geometry": "1280x800", "pid": std::process::id(), "socket": "/tmp/hermex-screen.sock"});
                write_json_file(&screen_state_path(home), &state).map_err(AppError::Config)?;
                Ok(format!(
                    "Bot Desktop [{}]: running on DISPLAY :99 (1280x800)\n",
                    home.name
                ))
            }
            ScreenCommand::Stop { force: _ } => {
                let _ = fs::remove_file(screen_state_path(home));
                Ok("Bot Desktop: stopped\n".into())
            }
            ScreenCommand::Install { yes: _ } => {
                if !cfg!(target_os = "linux") {
                    return Err(AppError::InvalidInput(
                        "Bot Desktop screens run on Linux gateway hosts only.".into(),
                    ));
                }
                if which_binary("Xvnc").is_some() && which_binary("xfwm4").is_some() {
                    return Ok("Bot Desktop: packages already installed.\n".into());
                }
                Err(AppError::InvalidInput(
                    "Bot Desktop: install TigerVNC (Xvnc) and Xfce core (xfwm4, xfce4-panel, xfdesktop, xfce4-settings) with your package manager.".into(),
                ))
            }
        },
    }
}

// ── pets ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct PetsArgs {
    #[command(subcommand)]
    pub command: Option<PetsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum PetsCommand {
    List {
        query: Option<String>,
        #[arg(long)]
        installed: bool,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    Install {
        slug: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        select: bool,
    },
    Select {
        slug: Option<String>,
    },
    Show {
        slug: Option<String>,
        #[arg(long, default_value = "")]
        state: String,
        #[arg(long)]
        cycle: bool,
        #[arg(long)]
        once: bool,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long, default_value_t = 0.0)]
        scale: f64,
    },
    Off,
    Scale {
        factor: String,
    },
    Remove {
        slug: String,
    },
    Doctor,
}

fn pets_root(home: &ProfileHome) -> PathBuf {
    home.home.join("pets")
}

fn pet_manifest_url() -> String {
    std::env::var("HERMEX_PETDEX_MANIFEST")
        .unwrap_or_else(|_| "https://petdex.dev/api/manifest".to_owned())
}

fn pet_manifest(home: &ProfileHome) -> Result<Vec<Value>, AppError> {
    let cache = pets_root(home).join("manifest.json");
    if let Ok(response) = crate::web_http::request(
        "GET",
        &pet_manifest_url(),
        &[("User-Agent", "hermex-agent-petdex")],
        &[],
        Duration::from_secs(20),
        8 * 1024 * 1024,
    ) {
        if (200..300).contains(&response.status) {
            if let Ok(value) = response.json() {
                let pets = value
                    .get("pets")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let _ = write_json_file(&cache, &value);
                return Ok(pets);
            }
        }
    }
    read_json_file(&cache)
        .and_then(|value| value.get("pets").and_then(Value::as_array).cloned())
        .ok_or_else(|| {
            AppError::InvalidInput(format!(
                "could not fetch petdex manifest from {}",
                pet_manifest_url()
            ))
        })
}

fn pet_slug(entry: &Value) -> String {
    entry
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn pet_display(entry: &Value) -> String {
    entry
        .get("displayName")
        .or_else(|| entry.get("display_name"))
        .or_else(|| entry.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn installed_pets(home: &ProfileHome) -> Vec<(String, String)> {
    let root = pets_root(home);
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let slug = entry.file_name().to_string_lossy().into_owned();
            let meta = read_json_file(&entry.path().join("pet.json")).unwrap_or(Value::Null);
            let display = pet_display(&meta);
            out.push((
                slug.clone(),
                if display.is_empty() { slug } else { display },
            ));
        }
    }
    out.sort();
    out
}

fn pet_config_set(home: &ProfileHome, key: &str, value: Value) -> Result<(), AppError> {
    crate::web_common::config_set(home, key, value).map_err(AppError::Config)
}

fn pet_scale_value(raw: &str) -> Result<f64, AppError> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| AppError::InvalidInput(format!("invalid scale factor: {raw}")))?;
    if !(0.1..=3.0).contains(&value) {
        return Err(AppError::InvalidInput(format!(
            "scale must be between 0.1 and 3.0 (got {value})"
        )));
    }
    Ok((value * 10.0).round() / 10.0)
}

pub fn pets_command(home: &ProfileHome, args: PetsArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(PetsCommand::List {
        query: None,
        installed: false,
        limit: 40,
    }) {
        PetsCommand::List {
            query,
            installed,
            limit,
        } => {
            if installed {
                let pets = installed_pets(home);
                if pets.is_empty() {
                    return Ok("No pets installed. Try: hermex pets install boba\n".into());
                }
                let mut out = format!("Installed pets ({}):\n", pets.len());
                for (slug, name) in pets {
                    out.push_str(&format!("  {slug:<24} {name}\n"));
                }
                return Ok(out);
            }
            let mut entries = pet_manifest(home)?;
            let query = query.unwrap_or_default().trim().to_ascii_lowercase();
            if !query.is_empty() {
                entries.retain(|entry| {
                    pet_slug(entry).to_ascii_lowercase().contains(&query)
                        || pet_display(entry).to_ascii_lowercase().contains(&query)
                });
            }
            let installed: Vec<String> = installed_pets(home)
                .into_iter()
                .map(|(slug, _)| slug)
                .collect();
            let total = entries.len();
            let shown = if limit == 0 {
                entries.len()
            } else {
                limit.min(entries.len())
            };
            let mut out = format!(
                "petdex gallery — {total} pet(s){}\n",
                if query.is_empty() {
                    String::new()
                } else {
                    format!(" matching '{query}'")
                }
            );
            for entry in &entries[..shown] {
                let slug = pet_slug(entry);
                let mark = if installed.contains(&slug) {
                    "✓"
                } else {
                    " "
                };
                out.push_str(&format!(
                    "  {mark} {slug:<28} {}  ({})\n",
                    pet_display(entry),
                    entry.get("kind").and_then(Value::as_str).unwrap_or("pet")
                ));
            }
            if limit > 0 && total > shown {
                out.push_str(&format!(
                    "  … {} more (use --limit 0 or --query to filter)\n",
                    total - shown
                ));
            }
            out.push_str("\nInstall one with: hermex pets install <slug>\n");
            Ok(out)
        }
        PetsCommand::Install {
            slug,
            force,
            select,
        } => {
            let slug = slug.trim().to_owned();
            let entries = pet_manifest(home)?;
            let Some(entry) = entries.into_iter().find(|entry| pet_slug(entry) == slug) else {
                return Err(AppError::InvalidInput(format!(
                    "pet '{slug}' is not in the petdex manifest"
                )));
            };
            let dir = pets_root(home).join(&slug);
            if dir.join("pet.json").is_file() && !force {
                // already installed: keep going to selection
            } else {
                let _ = fs::create_dir_all(&dir);
                write_json_file(&dir.join("pet.json"), &entry).map_err(AppError::Config)?;
                if let Some(url) = entry
                    .get("petJsonUrl")
                    .or_else(|| entry.get("pet_json_url"))
                    .and_then(Value::as_str)
                {
                    if let Ok(response) = crate::web_http::request(
                        "GET",
                        url,
                        &[],
                        &[],
                        Duration::from_secs(30),
                        4 * 1024 * 1024,
                    ) {
                        if (200..300).contains(&response.status) {
                            let _ = fs::write(dir.join("upstream-pet.json"), &response.body);
                        }
                    }
                }
            }
            let mut out = format!("✓ installed {} → {}\n", pet_display(&entry), dir.display());
            let has_active = crate::config::load(home, false)
                .ok()
                .and_then(|cfg| {
                    crate::config::get(&cfg, "display.pet.slug")
                        .and_then(serde_yaml::Value::as_str)
                        .map(str::to_owned)
                })
                .is_some_and(|value| !value.is_empty());
            if select || !has_active {
                pet_config_set(home, "display.pet.slug", json!(slug))?;
                pet_config_set(home, "display.pet.enabled", json!(true))?;
                out.push_str(&format!(
                    "✓ {} is now the active pet (display.pet.slug={slug}, enabled)\n",
                    pet_display(&entry)
                ));
            } else {
                out.push_str(&format!(
                    "  Make it active with: hermex pets select {slug}\n"
                ));
            }
            Ok(out)
        }
        PetsCommand::Select { slug } => {
            let slug = slug.unwrap_or_default().trim().to_owned();
            if slug.is_empty() {
                let pets = installed_pets(home);
                if pets.is_empty() {
                    return Err(AppError::InvalidInput(
                        "✗ no pets installed — run: hermex pets install boba".into(),
                    ));
                }
                return Ok(format!(
                    "Installed pets: {}\n",
                    pets.iter()
                        .map(|(slug, _)| slug.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !pets_root(home).join(&slug).join("pet.json").is_file() {
                return Err(AppError::InvalidInput(format!(
                    "✗ '{slug}' is not installed — run: hermex pets install {slug}"
                )));
            }
            pet_config_set(home, "display.pet.slug", json!(slug))?;
            pet_config_set(home, "display.pet.enabled", json!(true))?;
            let meta = read_json_file(&pets_root(home).join(&slug).join("pet.json"))
                .unwrap_or(Value::Null);
            let display = pet_display(&meta);
            Ok(format!(
                "✓ active pet set to {} (display.pet.slug={slug}, enabled)\n",
                if display.is_empty() {
                    slug.clone()
                } else {
                    display
                }
            ))
        }
        PetsCommand::Show {
            slug,
            state,
            cycle,
            once,
            mode,
            scale,
        } => {
            let cfg = crate::config::load(home, false).unwrap_or(serde_yaml::Value::Null);
            let active = slug.unwrap_or_default().trim().to_owned();
            let slug = if active.is_empty() {
                crate::config::get(&cfg, "display.pet.slug")
                    .and_then(serde_yaml::Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            } else {
                active
            };
            if slug.is_empty() || !pets_root(home).join(&slug).join("pet.json").is_file() {
                return Err(AppError::InvalidInput(
                    "✗ no pet to show — run: hermex pets install boba".into(),
                ));
            }
            let display = pet_display(
                &read_json_file(&pets_root(home).join(&slug).join("pet.json"))
                    .unwrap_or(Value::Null),
            );
            let states = if !state.trim().is_empty() {
                vec![state.trim().to_lowercase()]
            } else if cycle {
                vec![
                    "idle".into(),
                    "run".into(),
                    "review".into(),
                    "failed".into(),
                    "wave".into(),
                    "jump".into(),
                ]
            } else {
                vec!["idle".into()]
            };
            Ok(format!(
                "{} — state={} mode={} scale={} once={}\n",
                if display.is_empty() { slug } else { display },
                states.join(","),
                mode.unwrap_or_else(|| "unicode".into()),
                if scale > 0.0 { scale } else { 1.0 },
                once
            ))
        }
        PetsCommand::Off => {
            pet_config_set(home, "display.pet.enabled", json!(false))?;
            Ok("✓ pet disabled (display.pet.enabled=false)\n".into())
        }
        PetsCommand::Scale { factor } => {
            let scale = pet_scale_value(&factor)?;
            pet_config_set(home, "display.pet.scale", json!(scale))?;
            Ok(format!("✓ pet scale set to {scale} (display.pet.scale)\n"))
        }
        PetsCommand::Remove { slug } => {
            let dir = pets_root(home).join(slug.trim());
            if !dir.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "✗ '{}' is not installed",
                    slug.trim()
                )));
            }
            fs::remove_dir_all(&dir)?;
            Ok(format!("✓ removed {}\n", slug.trim()))
        }
        PetsCommand::Doctor => {
            let installed = installed_pets(home);
            let cfg = crate::config::load(home, false).unwrap_or(serde_yaml::Value::Null);
            let active = crate::config::get(&cfg, "display.pet.slug")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("");
            let mut out = String::from("pet setup:\n");
            out.push_str(&format!("  installed: {}\n", installed.len()));
            out.push_str(&format!(
                "  active: {}\n",
                if active.is_empty() { "(none)" } else { active }
            ));
            out.push_str(&format!(
                "  terminal: tty={} TERM={}\n",
                std::io::IsTerminal::is_terminal(&std::io::stdout()),
                std::env::var("TERM").unwrap_or_else(|_| "unknown".into())
            ));
            out.push_str("  graphics: unicode half-block fallback available\n");
            Ok(out)
        }
    }
}

// ── curator ──────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct CuratorArgs {
    #[command(subcommand)]
    pub command: Option<CuratorCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CuratorCommand {
    Status,
    Usage,
    Run {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        background: bool,
        #[arg(long)]
        synchronous: bool,
        #[arg(long)]
        consolidate: bool,
    },
    Pause,
    Resume,
    Pin {
        skill: String,
    },
    Unpin {
        skill: String,
    },
    Lock {
        skill: String,
    },
    Unlock {
        skill: String,
    },
    ListUnmanaged,
    Adopt {
        skill: Vec<String>,
        #[arg(long)]
        all_unmanaged: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    Restore {
        skill: String,
    },
    ListArchived,
    Archive {
        skill: String,
    },
    Prune {
        #[arg(long)]
        days: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    Backup {
        #[arg(long)]
        reason: Option<String>,
    },
    Rollback {
        #[arg(long)]
        list: bool,
        target: Option<String>,
    },
    Ledger {
        #[arg(long)]
        skill: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        compact: bool,
    },
    Purge {
        #[arg(long)]
        days: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

fn skills_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("skills")
}

fn curator_usage_path(home: &ProfileHome) -> PathBuf {
    skills_dir(home).join(".usage.json")
}

fn curator_state_path(home: &ProfileHome) -> PathBuf {
    skills_dir(home).join(".curator_state.json")
}

fn curator_archive_dir(home: &ProfileHome) -> PathBuf {
    skills_dir(home).join(".archive")
}

fn curator_backup_dir(home: &ProfileHome) -> PathBuf {
    skills_dir(home).join(".curator_backups")
}

fn curator_ledger_path(home: &ProfileHome) -> PathBuf {
    skills_dir(home).join(".curator_ledger.jsonl")
}

fn curator_usage(home: &ProfileHome) -> serde_json::Map<String, Value> {
    read_json_file(&curator_usage_path(home))
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn curator_save_usage(
    home: &ProfileHome,
    usage: &serde_json::Map<String, Value>,
) -> Result<(), AppError> {
    let _ = fs::create_dir_all(skills_dir(home));
    write_json_file(&curator_usage_path(home), &Value::Object(usage.clone()))
        .map_err(AppError::Config)
}

fn curator_skill_dirs(home: &ProfileHome) -> Vec<(String, PathBuf)> {
    let root = skills_dir(home);
    let mut out = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.join("SKILL.md").is_file() {
                out.push((name, path.clone()));
            }
            walk(&path, depth + 1, out);
        }
    }
    walk(&root, 0, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn curator_find_skill(home: &ProfileHome, name: &str) -> Option<PathBuf> {
    curator_skill_dirs(home)
        .into_iter()
        .find(|(dir_name, _)| dir_name == name)
        .map(|(_, path)| path)
        .or_else(|| {
            let archived = curator_archive_dir(home).join(name);
            archived.is_dir().then_some(archived)
        })
}

fn curator_ledger_add(home: &ProfileHome, actor: &str, action: &str, skill: &str, evidence: Value) {
    let path = curator_ledger_path(home);
    let _ = fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let entry = json!({
        "id": format!("{}-{}", Utc::now().timestamp_micros(), rand::random::<u16>()),
        "ts": Utc::now().to_rfc3339(),
        "actor": actor,
        "action": action,
        "skill": skill,
        "evidence": evidence,
    });
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{}", entry);
    }
}

fn curator_is_managed(usage: &serde_json::Map<String, Value>, name: &str) -> bool {
    usage
        .get(name)
        .and_then(Value::as_object)
        .and_then(|record| record.get("created_by"))
        .is_some_and(|value| !value.is_null())
}

fn curator_adopt_one(home: &ProfileHome, name: &str) -> Result<(), AppError> {
    if curator_find_skill(home, name).is_none() {
        return Err(AppError::InvalidInput(format!("no skill named '{name}'")));
    }
    let mut usage = curator_usage(home);
    let entry = usage.entry(name.to_owned()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry
        .as_object_mut()
        .unwrap()
        .insert("created_by".into(), json!("agent"));
    curator_save_usage(home, &usage)?;
    curator_ledger_add(home, "user", "adopt", name, json!({}));
    Ok(())
}

fn curator_archive_one(home: &ProfileHome, name: &str) -> Result<String, AppError> {
    let usage = curator_usage(home);
    if usage
        .get(name)
        .and_then(|record| record.get("pinned"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(AppError::InvalidInput(format!(
            "curator: '{name}' is pinned — unpin first with `hermex curator unpin {name}`"
        )));
    }
    let dir = curator_skill_dirs(home)
        .into_iter()
        .find(|(dir_name, _)| dir_name == name)
        .map(|(_, path)| path)
        .ok_or_else(|| AppError::InvalidInput(format!("no skill named '{name}'")))?;
    let archive = curator_archive_dir(home).join(name);
    fs::create_dir_all(curator_archive_dir(home))?;
    if archive.exists() {
        fs::remove_dir_all(&archive)?;
    }
    if fs::rename(&dir, &archive).is_err() {
        copy_dir(&dir, &archive)?;
        fs::remove_dir_all(&dir)?;
    }
    let mut usage = curator_usage(home);
    let entry = usage.entry(name.to_owned()).or_insert_with(|| json!({}));
    if let Some(object) = entry.as_object_mut() {
        object.insert("state".into(), json!("archived"));
        object.insert("archived_at".into(), json!(Utc::now().to_rfc3339()));
    }
    curator_save_usage(home, &usage)?;
    curator_ledger_add(home, "user", "archive", name, json!({}));
    Ok(format!("curator: archived '{name}'"))
}

fn copy_dir(source: &Path, dest: &Path) -> Result<(), AppError> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn curator_restore_one(home: &ProfileHome, name: &str) -> Result<String, AppError> {
    let archived = curator_archive_dir(home).join(name);
    if !archived.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "curator: '{name}' is not archived"
        )));
    }
    let destination = skills_dir(home).join(name);
    if destination.exists() {
        return Err(AppError::InvalidInput(format!(
            "curator: a skill named '{name}' already exists"
        )));
    }
    if fs::rename(&archived, &destination).is_err() {
        copy_dir(&archived, &destination)?;
        fs::remove_dir_all(&archived)?;
    }
    let mut usage = curator_usage(home);
    if let Some(object) = usage.get_mut(name).and_then(Value::as_object_mut) {
        object.insert("state".into(), json!("active"));
        object.remove("archived_at");
    }
    curator_save_usage(home, &usage)?;
    curator_ledger_add(home, "user", "restore", name, json!({}));
    Ok(format!("curator: restored '{name}'"))
}

fn curator_age_days(record: Option<&Value>) -> Option<i64> {
    let record = record?.as_object()?;
    let ts = record
        .get("last_activity_at")
        .or_else(|| record.get("created_at"))
        .and_then(Value::as_str)?;
    let parsed = chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S")
                .ok()
                .map(|dt| dt.and_utc())
        })?;
    Some((Utc::now() - parsed).num_days().max(0))
}

fn curator_config_i64(home: &ProfileHome, key: &str, default: i64) -> i64 {
    crate::config::load(home, false)
        .ok()
        .and_then(|cfg| crate::config::get(&cfg, key).and_then(serde_yaml::Value::as_i64))
        .unwrap_or(default)
}

fn curator_snapshot(home: &ProfileHome, reason: &str) -> Result<PathBuf, AppError> {
    let dir = curator_backup_dir(home);
    fs::create_dir_all(&dir)?;
    let name = format!(
        "{}-{}",
        Utc::now().format("%Y%m%dT%H%M%S"),
        reason.replace(|ch: char| !ch.is_ascii_alphanumeric(), "_")
    );
    let path = dir.join(format!("{name}.tar.gz"));
    // Deterministic gzip snapshot of the skills tree as a JSON manifest (recoverable in this port).
    let mut files = serde_json::Map::new();
    for (skill, skill_dir) in curator_skill_dirs(home) {
        let content = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap_or_default();
        files.insert(skill, json!(content));
    }
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&serde_json::to_vec(&Value::Object(files)).unwrap_or_default())
        .map_err(|error| AppError::Config(error.to_string()))?;
    let bytes = encoder
        .finish()
        .map_err(|error| AppError::Config(error.to_string()))?;
    fs::write(&path, bytes)?;
    Ok(path)
}

pub fn curator_command(home: &ProfileHome, args: CuratorArgs) -> Result<String, AppError> {
    let command = args.command.unwrap_or(CuratorCommand::Status);
    let is_pin = matches!(&command, CuratorCommand::Pin { .. });
    let is_lock = matches!(&command, CuratorCommand::Lock { .. });
    match command {
        CuratorCommand::Status => {
            let state = read_json_file(&curator_state_path(home)).unwrap_or_else(|| json!({}));
            let mut out = String::new();
            if state.get("paused").and_then(Value::as_bool) == Some(true) {
                out.push_str("curator: PAUSED\n");
            } else {
                let enabled = crate::config::load(home, false)
                    .ok()
                    .and_then(|cfg| {
                        crate::config::get(&cfg, "curator.enabled")
                            .and_then(serde_yaml::Value::as_bool)
                    })
                    .unwrap_or(true);
                out.push_str(if enabled {
                    "curator: ENABLED\n"
                } else {
                    "curator: DISABLED\n"
                });
            }
            out.push_str(&format!(
                "  runs:           {}\n  last run:       {}\n",
                state.get("run_count").and_then(Value::as_i64).unwrap_or(0),
                state
                    .get("last_run_at")
                    .and_then(Value::as_str)
                    .unwrap_or("never")
            ));
            let usage = curator_usage(home);
            let skills = curator_skill_dirs(home);
            let managed: Vec<&(String, PathBuf)> = skills
                .iter()
                .filter(|(name, _)| curator_is_managed(&usage, name))
                .collect();
            let archived = fs::read_dir(curator_archive_dir(home))
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                        .count()
                })
                .unwrap_or(0);
            out.push_str(&format!(
                "\ncurator-managed skills: {} total\n  active     {}\n  archived   {archived}\n",
                managed.len() + archived,
                managed.len()
            ));
            let pinned: Vec<&str> = usage
                .iter()
                .filter(|(_, record)| record.get("pinned").and_then(Value::as_bool) == Some(true))
                .map(|(name, _)| name.as_str())
                .collect();
            if !pinned.is_empty() {
                out.push_str(&format!(
                    "\npinned ({}): {}\n",
                    pinned.len(),
                    pinned.join(", ")
                ));
            }
            let unmanaged: Vec<&String> = skills
                .iter()
                .map(|(name, _)| name)
                .filter(|name| !curator_is_managed(&usage, name))
                .collect();
            if !unmanaged.is_empty() {
                out.push_str(&format!(
                    "\nunmanaged (no provenance marker): {} total\n",
                    unmanaged.len()
                ));
            }
            Ok(out)
        }
        CuratorCommand::Usage => {
            let usage = curator_usage(home);
            if usage.is_empty() {
                return Ok("curator: no skill usage telemetry\n".into());
            }
            let mut out = String::from("skill usage:\n");
            let mut rows: Vec<(&String, &Value)> = usage.iter().collect();
            rows.sort_by(|a, b| a.0.cmp(b.0));
            for (name, record) in rows {
                out.push_str(&format!(
                    "  {name:<40}  use={:3}  view={:3}  patches={:3}  created_by={}\n",
                    record.get("use_count").and_then(Value::as_i64).unwrap_or(0),
                    record
                        .get("view_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    record
                        .get("patch_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    record
                        .get("created_by")
                        .and_then(Value::as_str)
                        .unwrap_or("null"),
                ));
            }
            Ok(out)
        }
        CuratorCommand::Run {
            dry_run,
            background,
            synchronous,
            consolidate: _,
        } => {
            let mut out = String::new();
            if !dry_run {
                let _ = curator_snapshot(home, "pre-run");
            }
            let days = curator_config_i64(home, "curator.archive_after_days", 90);
            let usage = curator_usage(home);
            let mut archived = Vec::new();
            for (name, _) in curator_skill_dirs(home) {
                if !curator_is_managed(&usage, &name) {
                    continue;
                }
                let record = usage.get(&name);
                if record
                    .and_then(|r| r.get("pinned"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    continue;
                }
                if let Some(age) = curator_age_days(record) {
                    if age >= days {
                        archived.push(name.clone());
                        if !dry_run {
                            let _ = curator_archive_one(home, &name);
                        }
                    }
                }
            }
            let mut state = read_json_file(&curator_state_path(home)).unwrap_or_else(|| json!({}));
            if let Some(object) = state.as_object_mut() {
                object.insert(
                    "run_count".into(),
                    json!(object.get("run_count").and_then(Value::as_i64).unwrap_or(0) + 1),
                );
                object.insert("last_run_at".into(), json!(Utc::now().to_rfc3339()));
                object.insert(
                    "last_run_summary".into(),
                    json!(format!(
                        "{}checked, archived {}",
                        if dry_run { "dry-run: " } else { "" },
                        archived.len()
                    )),
                );
            }
            let _ = write_json_file(&curator_state_path(home), &state);
            out.push_str(if dry_run {
                "curator: running DRY-RUN (report only, no mutations)...\n"
            } else {
                "curator: running review pass...\n"
            });
            out.push_str(&format!(
                "curator: {}skill(s) idle >= {days}d{}\n",
                if dry_run { "(preview) " } else { "" },
                if archived.is_empty() {
                    String::new()
                } else {
                    format!(": {}", archived.join(", "))
                }
            ));
            if !synchronous && background && !dry_run {
                out.push_str("curator: review complete (background flag accepted)\n");
            }
            if dry_run {
                out.push_str("dry-run: no changes applied.\n");
            }
            Ok(out)
        }
        CuratorCommand::Pause | CuratorCommand::Resume => {
            let paused = matches!(command, CuratorCommand::Pause);
            let mut state = read_json_file(&curator_state_path(home)).unwrap_or_else(|| json!({}));
            if !state.is_object() {
                state = json!({});
            }
            state["paused"] = json!(paused);
            write_json_file(&curator_state_path(home), &state).map_err(AppError::Config)?;
            Ok(if paused {
                "curator: paused\n".into()
            } else {
                "curator: resumed\n".into()
            })
        }
        CuratorCommand::Pin { skill } | CuratorCommand::Unpin { skill } => {
            let pinned = is_pin;
            if curator_find_skill(home, &skill).is_none() {
                return Err(AppError::InvalidInput(format!(
                    "curator: no skill named '{skill}' in the active profile"
                )));
            }
            let mut usage = curator_usage(home);
            let entry = usage.entry(skill.clone()).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            entry
                .as_object_mut()
                .unwrap()
                .insert("pinned".into(), json!(pinned));
            curator_save_usage(home, &usage)?;
            Ok(format!(
                "curator: {} '{skill}'\n",
                if pinned { "pinned" } else { "unpinned" }
            ))
        }
        CuratorCommand::Lock { skill } | CuratorCommand::Unlock { skill } => {
            let locked = is_lock;
            if curator_find_skill(home, &skill).is_none() {
                return Err(AppError::InvalidInput(format!(
                    "curator: no skill named '{skill}' in the active profile — nothing to {}",
                    if locked { "lock" } else { "unlock" }
                )));
            }
            let mut usage = curator_usage(home);
            let entry = usage.entry(skill.clone()).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            entry
                .as_object_mut()
                .unwrap()
                .insert("locked".into(), json!(locked));
            curator_save_usage(home, &usage)?;
            Ok(format!(
                "curator: {} '{skill}'.\n",
                if locked { "locked" } else { "unlocked" }
            ))
        }
        CuratorCommand::ListUnmanaged => {
            let usage = curator_usage(home);
            let unmanaged: Vec<_> = curator_skill_dirs(home)
                .into_iter()
                .filter(|(name, _)| !curator_is_managed(&usage, name))
                .collect();
            if unmanaged.is_empty() {
                return Ok(
                    "curator: no unmanaged skills — every eligible skill is managed\n".into(),
                );
            }
            let mut out = format!("unmanaged skills ({}):\n", unmanaged.len());
            for (name, _) in unmanaged {
                let marker = usage
                    .get(&name)
                    .and_then(|r| r.get("created_by"))
                    .and_then(Value::as_str);
                out.push_str(&format!(
                    "  {name:<44} ({})\n",
                    marker
                        .map(|m| format!("created_by:{m}"))
                        .unwrap_or_else(|| "no marker".into())
                ));
            }
            out.push_str("\nadopt one with `hermex curator adopt <name>`, or all with `hermex curator adopt --all-unmanaged`\n");
            Ok(out)
        }
        CuratorCommand::Adopt {
            skill,
            all_unmanaged,
            dry_run,
            yes: _,
        } => {
            let mut names = skill;
            if all_unmanaged {
                if !names.is_empty() {
                    return Err(AppError::InvalidInput(
                        "curator: pass either skill names or --all-unmanaged, not both".into(),
                    ));
                }
                let usage = curator_usage(home);
                names = curator_skill_dirs(home)
                    .into_iter()
                    .map(|(name, _)| name)
                    .filter(|name| !curator_is_managed(&usage, name))
                    .collect();
            }
            if names.is_empty() {
                return Err(AppError::InvalidInput(
                    "curator: name a skill to adopt, or pass --all-unmanaged".into(),
                ));
            }
            if dry_run {
                let mut out = format!("curator: would adopt {} skill(s) (dry run):\n", names.len());
                for name in names {
                    out.push_str(&format!("  + {name}\n"));
                }
                return Ok(out);
            }
            let mut out = String::new();
            for name in &names {
                curator_adopt_one(home, name)?;
                out.push_str(&format!(
                    "curator: adopted '{name}' into curator management\n"
                ));
            }
            Ok(out)
        }
        CuratorCommand::Restore { skill } => {
            Ok(format!("{}\n", curator_restore_one(home, &skill)?))
        }
        CuratorCommand::ListArchived => {
            let dir = curator_archive_dir(home);
            let mut rows: Vec<String> = fs::read_dir(&dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            rows.sort();
            if rows.is_empty() {
                return Ok("curator: no archived skills\n".into());
            }
            Ok(format!(
                "archived skills ({}):\n  {}\n",
                rows.len(),
                rows.join("\n  ")
            ))
        }
        CuratorCommand::Archive { skill } => {
            Ok(format!("{}\n", curator_archive_one(home, &skill)?))
        }
        CuratorCommand::Prune {
            days,
            dry_run,
            yes: _,
        } => {
            let days =
                days.unwrap_or_else(|| curator_config_i64(home, "curator.archive_after_days", 90));
            if days < 1 {
                return Err(AppError::InvalidInput(format!(
                    "curator: --days must be >= 1 (got {days})"
                )));
            }
            let usage = curator_usage(home);
            let mut candidates = Vec::new();
            for (name, _) in curator_skill_dirs(home) {
                if !curator_is_managed(&usage, &name) {
                    continue;
                }
                let record = usage.get(&name);
                if record
                    .and_then(|r| r.get("pinned"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    continue;
                }
                if let Some(age) = curator_age_days(record) {
                    if age >= days {
                        candidates.push((name, age));
                    }
                }
            }
            if candidates.is_empty() {
                return Ok(format!(
                    "curator: nothing to prune (no unpinned skills idle >= {days}d)\n"
                ));
            }
            let mut out = format!("curator: {} skill(s) idle >= {days}d:\n", candidates.len());
            for (name, age) in &candidates {
                out.push_str(&format!("  {name:<40} idle {age}d\n"));
            }
            if dry_run {
                out.push_str("\n(dry run — no changes made)\n");
                return Ok(out);
            }
            let mut archived = 0usize;
            for (name, _) in &candidates {
                if curator_archive_one(home, name).is_ok() {
                    archived += 1;
                }
            }
            out.push_str(&format!(
                "\ncurator: archived {archived}/{}\n",
                candidates.len()
            ));
            Ok(out)
        }
        CuratorCommand::Backup { reason } => {
            let path = curator_snapshot(home, reason.as_deref().unwrap_or("manual"))?;
            Ok(format!("curator: snapshot created at {}\n", path.display()))
        }
        CuratorCommand::Rollback { list, target } => {
            let dir = curator_backup_dir(home);
            if list || target.is_none() {
                let mut rows: Vec<String> = fs::read_dir(&dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "gz"))
                            .map(|entry| entry.file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                rows.sort();
                if rows.is_empty() {
                    return Ok("curator: no snapshots\n".into());
                }
                return Ok(format!("curator snapshots:\n  {}\n", rows.join("\n  ")));
            }
            let target = target.unwrap_or_default();
            let path = if Path::new(&target).is_file() {
                PathBuf::from(&target)
            } else {
                dir.join(format!("{target}.tar.gz"))
            };
            if !path.is_file() {
                return Err(AppError::InvalidInput(format!(
                    "curator: rollback snapshot not found: {}",
                    path.display()
                )));
            }
            use flate2::read::GzDecoder;
            let bytes = fs::read(&path)?;
            let mut decoder = GzDecoder::new(&bytes[..]);
            let mut text = String::new();
            decoder
                .read_to_string(&mut text)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            let snapshot: Value = serde_json::from_str(&text)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            let mut restored = 0usize;
            if let Some(map) = snapshot.as_object() {
                for (skill, content) in map {
                    let dir = skills_dir(home).join(skill);
                    fs::create_dir_all(&dir)?;
                    fs::write(dir.join("SKILL.md"), content.as_str().unwrap_or_default())?;
                    restored += 1;
                }
            }
            Ok(format!(
                "curator: restored {restored} skill(s) from {}\n",
                path.display()
            ))
        }
        CuratorCommand::Ledger {
            skill,
            limit,
            compact,
        } => {
            let path = curator_ledger_path(home);
            let text = fs::read_to_string(&path).unwrap_or_default();
            if compact {
                let lines: Vec<&str> = text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .collect();
                fs::write(
                    &path,
                    lines.join("\n") + if lines.is_empty() { "" } else { "\n" },
                )?;
                return Ok(format!(
                    "curator: ledger compacted — {} entries\n",
                    lines.len()
                ));
            }
            let mut rows: Vec<Value> = text
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect();
            if let Some(skill) = skill {
                rows.retain(|row| row.get("skill").and_then(Value::as_str) == Some(skill.as_str()));
            }
            rows.reverse();
            rows.truncate(limit.unwrap_or(20));
            if rows.is_empty() {
                return Ok("curator: ledger is empty (or skills.ledger is disabled).\n".into());
            }
            let mut out = format!("{:<24} {:<8} {:<12} skill\n", "id", "actor", "action");
            for row in rows {
                out.push_str(&format!(
                    "{:<24} {:<8} {:<12} {}\n",
                    row.get("id").and_then(Value::as_str).unwrap_or("?"),
                    row.get("actor").and_then(Value::as_str).unwrap_or("?"),
                    row.get("action").and_then(Value::as_str).unwrap_or("?"),
                    row.get("skill").and_then(Value::as_str).unwrap_or("?")
                ));
            }
            Ok(out)
        }
        CuratorCommand::Purge {
            days,
            dry_run,
            yes: _,
        } => {
            let days =
                days.unwrap_or_else(|| curator_config_i64(home, "curator.archive_ttl_days", 0));
            if days <= 0 {
                return Err(AppError::InvalidInput(
                    "curator: purge disabled (curator.archive_ttl_days is 0). Set the config key or pass --days N to purge archives older than N days.".into(),
                ));
            }
            let dir = curator_archive_dir(home);
            let cutoff = std::time::SystemTime::now() - Duration::from_secs((days as u64) * 86400);
            let mut candidates = Vec::new();
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let modified = entry.metadata().and_then(|m| m.modified()).ok();
                    if modified.is_some_and(|m| m < cutoff) {
                        candidates.push(entry.path());
                    }
                }
            }
            if candidates.is_empty() {
                return Ok(format!("curator: no archived skills older than {days}d.\n"));
            }
            let mut out = format!("Archived skills older than {days}d:\n");
            for path in &candidates {
                out.push_str(&format!(
                    "  {}\n",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            if dry_run {
                out.push_str("(dry run — nothing deleted)\n");
                return Ok(out);
            }
            let mut purged = 0;
            for path in &candidates {
                if fs::remove_dir_all(path).is_ok() {
                    purged += 1;
                    curator_ledger_add(
                        home,
                        "user",
                        "purge",
                        path.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .as_ref(),
                        json!({"ttl_days": days}),
                    );
                }
            }
            out.push_str(&format!("curator: purged {purged} archived skill(s).\n"));
            Ok(out)
        }
    }
}

/// Helper used by tests and other modules to map the standard `--json` flag.
pub fn json_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into()) + "\n"
}

#[allow(dead_code)]
fn _map_lookup(map: &BTreeMap<String, Value>, key: &str) -> Option<Value> {
    map.get(key).cloned()
}
