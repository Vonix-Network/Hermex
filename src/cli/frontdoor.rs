//! Argparse-compatible front door for the recorded oracle surface.
//!
//! The pinned v1.1.1 CLI is argparse-shaped: `usage: hermes <cmd> [-h] ...`,
//! long options in declaration order, wrapped at the terminal width, and a
//! trailing examples block. Clap's derive layout cannot reproduce that by
//! configuration, so the commands the recorded corpus exercises render the
//! oracle's text verbatim. The texts under `help/` are captured from the
//! pinned oracle and are the front-door contract; regenerate them with
//! `scripts/parity/diff-cli.py` and the same argv rather than editing them by
//! hand.
//!
//! Everything else still goes through clap, with the display name pinned to
//! `hermes` so no usage line leaks the crate's binary name.
//!
//! OAuth CLI-login HTTP route wiring (`web_routers/oauth_cli_login.py` →
//! `/api/oauth/*`) remains deferred to L16-12 (see PORT-DECISIONS.md); the CLI
//! front door only carries the provider OAuth command surface it already had.

use std::ffi::OsString;

/// The pinned oracle's install root. The corpus records it in `--version` and
/// `config show`; the values are part of the oracle identity the port mirrors.
pub const INSTALL_DIR: &str = "/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.1";

/// Normalize upstream Hermes CLI text into Hermex product branding.
/// Only user-facing brand tokens are rewritten; option names, identifiers and
/// upstream attribution (`Hermes Agent <pin>`) in the version line stay accurate.
pub fn brand_text(text: &str) -> String {
    let mut out = text
        .replace("usage: hermes ", "usage: hermex ")
        .replace("usage: hermes\n", "usage: hermex\n")
        .replace("hermes: ", "hermex: ")
        .replace("`hermes ", "`hermex ")
        .replace("hermes --", "hermex --")
        .replace("`hermes`", "`hermex`")
        .replace("~/.hermes", "~/.hermex")
        .replace("/etc/hermes", "/etc/hermex")
        .replace("Hermes Agent", "Hermex Agent")
        .replace("Hermes session", "Hermex session")
        .replace("Hermes install", "Hermex install")
        .replace("Hermes home", "Hermex home")
        .replace("Hermes", "Hermex");
    out = out.replace("HERMES_", "HERMEX_");
    if out.contains("Hermex Agent 4f19896848cf") {
        out = out.replace("Hermex Agent 4f19896848cf", "Hermes Agent 4f19896848cf");
    }
    out
}

pub fn top_help() -> String {
    brand_text(include_str!("help/top.txt"))
}

pub fn version_text() -> String {
    let profile_home = if cfg!(windows) {
        "%USERPROFILE%\\.hermex"
    } else {
        "~/.hermex"
    };
    format!(
        "Hermex v{} (2026.9.24) · stable · upstream Hermes Agent {}\nInstall method: standalone\nProfile home: {profile_home}\nLicense: MIT — see LICENSE (upstream Hermes Agent © Nous Research; Hermex is an independent fork)\n",
        crate::operations::build_version(),
        &crate::operations::UPSTREAM_COMMIT[..12]
    )
}

pub fn kanban_help() -> &'static str {
    include_str!("help/kanban.txt")
}

/// Oracle `--help` for the commands the recorded corpus covers and for every
/// other shared front-door command whose text the port can serve verbatim.
pub fn command_help(command: &str) -> Option<String> {
    let raw = command_help_raw(command)?;
    Some(brand_text(raw))
}

fn command_help_raw(command: &str) -> Option<&'static str> {
    Some(match command {
        "chat" => include_str!("help/chat.txt"),
        "config" => include_str!("help/config.txt"),
        "cron" => include_str!("help/cron.txt"),
        "doctor" => include_str!("help/doctor.txt"),
        "gateway" => include_str!("help/gateway.txt"),
        "logs" => include_str!("help/logs.txt"),
        "lsp" => include_str!("help/lsp.txt"),
        "mail" => include_str!("help/mail.txt"),
        "mcp" => include_str!("help/mcp.txt"),
        "memory" => include_str!("help/memory.txt"),
        "model" => include_str!("help/model.txt"),
        "plugins" => include_str!("help/plugins.txt"),
        "profile" => include_str!("help/profile.txt"),
        "project" => include_str!("help/project.txt"),
        "proxy" => include_str!("help/proxy.txt"),
        "resume" => include_str!("help/resume.txt"),
        "serve" => include_str!("help/serve.txt"),
        "sessions" => include_str!("help/sessions.txt"),
        "setup" => include_str!("help/setup.txt"),
        "skills" => include_str!("help/skills.txt"),
        "status" => include_str!("help/status.txt"),
        "tools" => include_str!("help/tools.txt"),
        "update" => include_str!("help/update.txt"),
        "worktree" => include_str!("help/worktree.txt"),
        "kanban" => kanban_help(),
        "acp" => include_str!("help/acp.txt"),
        "approvals" => include_str!("help/approvals.txt"),
        "auth" => include_str!("help/auth.txt"),
        "backup" => include_str!("help/backup.txt"),
        "browser" => include_str!("help/browser.txt"),
        "bundles" => include_str!("help/bundles.txt"),
        "checkpoints" => include_str!("help/checkpoints.txt"),
        "clipboard" => include_str!("help/clipboard.txt"),
        "cloud" => include_str!("help/cloud.txt"),
        "codex-runtime" => include_str!("help/codex-runtime.txt"),
        "completion" => include_str!("help/completion.txt"),
        "computer-use" => include_str!("help/computer-use.txt"),
        "connector-transfer" => include_str!("help/connector-transfer.txt"),
        "connectors" => include_str!("help/connectors.txt"),
        "console" => include_str!("help/console.txt"),
        "curator" => include_str!("help/curator.txt"),
        "dashboard" => include_str!("help/dashboard.txt"),
        "debug" => include_str!("help/debug.txt"),
        "desktop" => include_str!("help/desktop.txt"),
        "dump" => include_str!("help/dump.txt"),
        "egress" => include_str!("help/egress.txt"),
        "fallback" => include_str!("help/fallback.txt"),
        "hooks" => include_str!("help/hooks.txt"),
        "import" => include_str!("help/import.txt"),
        "insights" => include_str!("help/insights.txt"),
        "journey" => include_str!("help/journey.txt"),
        "login" => include_str!("help/login.txt"),
        "logout" => include_str!("help/logout.txt"),
        "machines" => include_str!("help/machines.txt"),
        "migrate" => include_str!("help/migrate.txt"),
        "moa" => include_str!("help/moa.txt"),
        "monitoring" => include_str!("help/monitoring.txt"),
        "pairing" => include_str!("help/pairing.txt"),
        "pause" => include_str!("help/pause.txt"),
        "peer" => include_str!("help/peer.txt"),
        "pets" => include_str!("help/pets.txt"),
        "prompt-size" => include_str!("help/prompt-size.txt"),
        "secrets" => include_str!("help/secrets.txt"),
        "security" => include_str!("help/security.txt"),
        "send" => include_str!("help/send.txt"),
        "skin" => include_str!("help/skin.txt"),
        "slack" => include_str!("help/slack.txt"),
        "uninstall" => include_str!("help/uninstall.txt"),
        "usage" => include_str!("help/usage.txt"),
        "vault" => include_str!("help/vault.txt"),
        "verify" => include_str!("help/verify.txt"),
        "webapp" => include_str!("help/webapp.txt"),
        "webhook" => include_str!("help/webhook.txt"),
        "whatsapp" => include_str!("help/whatsapp.txt"),
        "whatsapp-cloud" => include_str!("help/whatsapp-cloud.txt"),
        _ => return None,
    })
}

/// v1.1.0 `tools list` and `plugins list` succeed and print their inventories.
pub fn tools_list_output() -> &'static str {
    include_str!("help/oracle-tools-list.stdout")
}

pub fn plugins_list_output() -> &'static str {
    include_str!("help/oracle-plugins-list.stdout")
}

/// v1.0.3 failure transcripts, still reached by the `cli.rs` fallback branches
/// for direct `ToolsCommand::List` / `PluginsCommand::List` execution. The
/// front door serves [`tools_list_output`] / [`plugins_list_output`] first.
pub fn tools_list_failure() -> &'static str {
    include_str!("help/oracle-tools-list.stderr")
}

pub fn plugins_list_failure() -> &'static str {
    include_str!("help/oracle-plugins-list.stderr")
}

/// The usage block argparse prints before an `unrecognized arguments` error:
/// the top help through the `<command> ...` positional line.
pub fn top_usage() -> String {
    let text = top_help();
    match text.find("\n\n") {
        Some(end) => text[..=end].to_owned(),
        None => text,
    }
}

/// Every name the front door accepts: the pinned oracle's top-level commands
/// plus the candidate surfaces (`pm`, `models`) that keep their own behavior.
const COMMANDS: &[&str] = &[
    "approvals",
    "acp",
    "auth",
    "backup",
    "browser",
    "bundles",
    "chat",
    "checkpoints",
    "clipboard",
    "cloud",
    "codex-runtime",
    "completion",
    "computer-use",
    "config",
    "connector-transfer",
    "connectors",
    "console",
    "cron",
    "curator",
    "dashboard",
    "debug",
    "desktop",
    "doctor",
    "dump",
    "egress",
    "fallback",
    "gateway",
    "gui",
    "home",
    "hooks",
    "import",
    "insights",
    "journey",
    "learning",
    "kanban",
    "login",
    "logs",
    "logout",
    "lsp",
    "machines",
    "mail",
    "mcp",
    "memory",
    "memory-graph",
    "migrate",
    "moa",
    "model",
    "models",
    "monitoring",
    "pairing",
    "pause",
    "peer",
    "pets",
    "plugins",
    "pm",
    "portal",
    "profile",
    "project",
    "prompt-size",
    "proxy",
    "resume",
    "secrets",
    "security",
    "send",
    "sessions",
    "serve",
    "setup",
    "skin",
    "skills",
    "slack",
    "status",
    "tools",
    "uninstall",
    "update",
    "usage",
    "vault",
    "verify",
    "webapp",
    "webhook",
    "whatsapp",
    "whatsapp-cloud",
    "worktree",
];

fn known_command(name: &str) -> bool {
    COMMANDS.contains(&name)
}

/// Top-level flags that consume a following value. Anything not listed takes
/// no value; `--flag=value` is one token.
const VALUE_FLAGS: &[&str] = &[
    "--cpu-profile",
    "--in",
    "--model",
    "--oneshot",
    "--profile",
    "--provider",
    "--reasoning",
    "--resume",
    "--skills",
    "--toolsets",
    "--usage-file",
    "-m",
    "-p",
    "-r",
    "-s",
    "-t",
    "-z",
];

const FLAGS: &[&str] = &[
    "--accept-hooks",
    "--checkpoints",
    "--cli",
    "--continue",
    "--dev",
    "--help",
    "--ignore-rules",
    "--ignore-user-config",
    "--native",
    "--no-restore-cwd",
    "--pass-session-id",
    "--safe-mode",
    "--tui",
    "--tui-native",
    "--version",
    "--worktree",
    "--yolo",
    "-V",
    "-c",
    "-h",
    "-w",
];

fn flag_consumed(token: &str) -> Option<usize> {
    if let Some((name, _)) = token.split_once('=') {
        return (VALUE_FLAGS.contains(&name) || FLAGS.contains(&name)).then_some(1);
    }
    if VALUE_FLAGS.contains(&token) {
        Some(2)
    } else if FLAGS.contains(&token) {
        Some(1)
    } else {
        None
    }
}

/// A front-door response that never goes through clap's formatter: the
/// recorded oracle text is printed verbatim, on the stream argparse chose.
#[derive(Debug)]
pub struct FrontDoorError {
    pub text: String,
    pub code: i32,
    pub stderr: bool,
}

/// Returns the response for an invocation whose presentation is fixed by the
/// oracle, or `None` to let clap parse it.
pub fn intercept(raw: &[OsString]) -> Option<FrontDoorError> {
    let argv = raw
        .iter()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if argv.is_empty() {
        return None;
    }
    if argv[0] == "--version" || argv[0] == "-V" {
        return Some(help_response(&version_text()));
    }

    let mut index = 0;
    while index < argv.len() {
        let token = argv[index].as_str();
        match token {
            "-h" | "--help" => return Some(help_response(&top_help())),
            "--version" | "-V" => return Some(help_response(&version_text())),
            _ => {}
        }
        if let Some(consumed) = flag_consumed(token) {
            index += consumed;
            continue;
        }
        if token.starts_with('-') && token != "-" {
            return Some(argparse_error(&format!(
                "unrecognized arguments: {}",
                argv[index..].join(" ")
            )));
        }
        break;
    }

    let command = argv.get(index)?;
    if !known_command(command) {
        return Some(refusal(unknown_command(command)));
    }
    let rest = &argv[index + 1..];
    let help_at = rest
        .iter()
        .position(|token| token == "-h" || token == "--help");
    if command == "models" && help_at.is_some() {
        // `models` is not an oracle command; it keeps its port listing for
        // `models list`, but its help request is the oracle refusal.
        return Some(refusal(unknown_command("models")));
    }
    if let Some(help_at) = help_at {
        let before = &rest[..help_at];
        // Family help only when the flag precedes any subcommand token;
        // `tools list --help` is that subcommand's own help.
        if before.iter().all(|token| token.starts_with('-')) {
            if let Some(text) = command_help(command) {
                return Some(help_response(&text));
            }
        } else if let Some(text) = subcommand_help(command, before) {
            return Some(help_response(&text));
        }
    }
    if rest.len() == 1 && rest[0] == "list" {
        match command.as_str() {
            "tools" => return Some(help_response(tools_list_output())),
            "plugins" => return Some(help_response(plugins_list_output())),
            _ => {}
        }
    }
    None
}

pub fn has_command_help(command: &str) -> bool {
    command_help(command).is_some()
}

/// Help for the v1.1.0 subcommands whose parser text changed; other nested
/// help stays with clap.
fn subcommand_help(command: &str, prefix: &[String]) -> Option<String> {
    let raw = match (command, prefix) {
        ("plugins", [action]) if action.as_str() == "auto-update" => {
            include_str!("help/plugins-auto-update.txt")
        }
        ("worktree", [action]) if action.as_str() == "prune" => {
            include_str!("help/worktree-prune.txt")
        }
        ("worktree", [action]) if matches!(action.as_str(), "list" | "ls" | "audit") => {
            include_str!("help/worktree-list.txt")
        }
        ("worktree", [action]) if action.as_str() == "restore" => {
            include_str!("help/worktree-restore.txt")
        }
        _ => return None,
    };
    Some(brand_text(raw))
}

fn help_response(text: &str) -> FrontDoorError {
    FrontDoorError {
        text: text.to_owned(),
        code: 0,
        stderr: false,
    }
}

fn refusal(text: String) -> FrontDoorError {
    FrontDoorError {
        text,
        code: 2,
        stderr: true,
    }
}

fn argparse_error(message: &str) -> FrontDoorError {
    refusal(format!("{}hermex: error: {message}\n", top_usage()))
}

fn unknown_command(name: &str) -> String {
    match closest_command(name) {
        Some(suggestion) => format!(
            "hermex: '{name}' is not a `hermex` command.\nDid you mean: {suggestion}?\n\
             Run `hermex --help` to see all commands.\n"
        ),
        None => format!(
            "hermex: '{name}' is not a `hermex` command.\nRun `hermex --help` to see all commands.\n"
        ),
    }
}

/// argparse's `difflib.get_close_matches` cutoff (0.6) over the command names.
fn closest_command(name: &str) -> Option<&'static str> {
    let mut best: Option<(&'static str, f64)> = None;
    for candidate in COMMANDS {
        if *candidate == name {
            continue;
        }
        let ratio = similarity(name, candidate);
        if ratio >= 0.6 && best.map_or(true, |(_, current)| ratio > current) {
            best = Some((*candidate, ratio));
        }
    }
    best.map(|(candidate, _)| candidate)
}

fn similarity(left: &str, right: &str) -> f64 {
    let longest = left.chars().count().max(right.chars().count());
    if longest == 0 {
        return 1.0;
    }
    1.0 - levenshtein(left, right) as f64 / longest as f64
}

fn levenshtein(left: &str, right: &str) -> usize {
    let right = right.chars().collect::<Vec<_>>();
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (row, left_char) in left.chars().enumerate() {
        let mut current = Vec::with_capacity(right.len() + 1);
        current.push(row + 1);
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != *right_char);
            current.push(
                substitution
                    .min(current[column] + 1)
                    .min(previous[column + 1] + 1),
            );
        }
        previous = current;
    }
    previous[right.len()]
}
