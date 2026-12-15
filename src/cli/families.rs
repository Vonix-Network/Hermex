//! Remaining upstream command families.
//!
//! The pinned v1.0.3 CLI exposes 64 families under `hermes_cli/subcommands/`
//! plus a handful of parser-registered top-level commands. This module owns
//! the family matrix: each family is either wired to a real command in this
//! crate or refused with an argparse-shaped error that names the capability
//! the port does not have. The refusal text is emitted on stderr with exit
//! code 2, exactly like an argparse usage error.
//!
//! `FAMILIES.md` is the human matrix (the integrator owns the `parity/` copy).

use super::{
    config_ignored_error, display_secret, env_value, pretty_json, table, SessionsCommand,
    SessionsExportFormat, SessionsExportOnly,
};
use crate::agent::{self, SystemPromptInput, DEFAULT_SYSTEM_PROMPT_TOKENS, HERMES_AGENT_IDENTITY};
use crate::compress::Budget;
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{ExportFormat, SessionStore};
use crate::tools::{self, ToolRuntime};
use chrono::{DateTime, Local, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::frontdoor::FrontDoorError;

// ── Family matrix ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyStatus {
    Wired,
    Refused {
        capability: &'static str,
        usage: &'static str,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Family {
    /// Upstream module under `hermes_cli/subcommands/`.
    pub module: &'static str,
    /// Command name the upstream parser registers.
    pub command: &'static str,
    pub status: FamilyStatus,
}

const fn wired(module: &'static str, command: &'static str) -> Family {
    Family {
        module,
        command,
        status: FamilyStatus::Wired,
    }
}

const fn refused(
    module: &'static str,
    command: &'static str,
    capability: &'static str,
    usage: &'static str,
) -> Family {
    Family {
        module,
        command,
        status: FamilyStatus::Refused { capability, usage },
    }
}

/// The 64 families in the pinned oracle's `hermes_cli/subcommands/` tree.
pub const FAMILIES: &[Family] = &[
    refused(
        "acp.py",
        "acp",
        "Agent Client Protocol server integration",
        "usage: hermes acp [-h] [--accept-hooks] [--version] [--check] [--setup]\n                  [--setup-browser] [--yes]",
    ),
    refused(
        "approvals.py",
        "approvals",
        "approval-history mining and allowlist proposals",
        "usage: hermes approvals [-h] <subcommand> ...",
    ),
    refused(
        "auth.py",
        "auth",
        "pooled provider credential store (OAuth, device flow, priority, cooldowns)",
        "usage: hermes auth [-h]\n                   {add,list,remove,reset,priority,refresh,status,logout,disconnect,upgrade} ...",
    ),
    refused(
        "backup.py",
        "backup",
        "Hermes home backup archive writer",
        "usage: hermes backup [-h] [-o OUTPUT] [-q] [-l LABEL] [-k N]\n                     [--routines-paused]",
    ),
    refused(
        "browser.py",
        "browser",
        "real-profile browser control and sign-in export",
        "usage: hermes browser [-h] {close-profile,export-signins} ...",
    ),
    refused(
        "bundles.py",
        "bundles",
        "skill-bundle store",
        "usage: hermes bundles [-h] {list,show,create,delete,reload} ...",
    ),
    wired("checkpoints.py", "checkpoints"),
    refused(
        "clipboard.py",
        "clipboard",
        "device clipboard image access",
        "usage: hermes clipboard [-h] {image} ...",
    ),
    refused(
        "cloud.py",
        "cloud",
        "Hermes Cloud agent transfer API",
        "usage: hermes cloud [-h] {list,transfer,undo} ...",
    ),
    refused(
        "codex_runtime.py",
        "codex-runtime",
        "codex app-server runtime management",
        "usage: hermes codex-runtime [-h] {migrate} ...",
    ),
    wired("completion.py", "completion"),
    refused(
        "computer_use.py",
        "computer-use",
        "screen capture/input automation (computer-use)",
        "usage: hermes computer-use [-h] {install,status,doctor,permissions,screen} ...",
    ),
    refused(
        "computer_use_screen.py",
        "computer-use",
        "screen capture/input automation (computer-use)",
        "usage: hermes computer-use [-h] {install,status,doctor,permissions,screen} ...",
    ),
    wired("config.py", "config"),
    refused(
        "connectors.py",
        "connectors",
        "connector account registry and OAuth connect flows",
        "usage: hermes connectors [-h] {list,ls,accounts,connect,rename,disconnect} ...",
    ),
    refused(
        "console.py",
        "console",
        "safe interactive command console",
        "usage: hermes console [-h]",
    ),
    wired("cron.py", "cron"),
    refused(
        "curator.py",
        "curator",
        "background skill curator store and ledger",
        "usage: hermes curator [-h]\n                      {status,usage,run,pause,resume,pin,unpin,lock,unlock,list-unmanaged,adopt,restore,list-archived,archive,prune,backup,rollback,ledger,purge} ...",
    ),
    refused(
        "dashboard.py",
        "dashboard",
        "web dashboard server and process manager",
        "usage: hermes dashboard [-h] [--port PORT] [--host HOST] [--insecure]\n                        [--skip-build] [--isolated] [--stop] [--status]\n                        [--no-open]\n                        {register,password} ...",
    ),
    refused(
        "debug.py",
        "debug",
        "debug report upload/delete service",
        "usage: hermes debug [-h] {share,delete} ...",
    ),
    wired("doctor.py", "doctor"),
    wired("dump.py", "dump"),
    refused(
        "egress.py",
        "egress",
        "iron-proxy egress firewall manager",
        "usage: hermes egress [-h]\n                     {install,setup,start,stop,restart,reload,status,disable,config} ...",
    ),
    refused(
        "fallback.py",
        "fallback",
        "fallback provider chain store and live check",
        "usage: hermes fallback [-h] {list,ls,add,remove,rm,clear,check} ...",
    ),
    wired("gateway.py", "gateway"),
    refused(
        "gui.py",
        "desktop",
        "desktop app build/launch (gui.py registers `desktop`)",
        "usage: hermes desktop [-h] [--source] [--build-only] [--fake-boot]\n                      [--ignore-existing] [--hermes-root HERMES_ROOT]\n                      [--cwd CWD] [--skip-build] [--local] [--force-build]\n                      [--setup-tcc-identity] [--identity IDENTITY]\n                      [--install-apparmor-profile] [--close-preview]",
    ),
    wired("hooks.py", "hooks"),
    refused(
        "import_cmd.py",
        "import",
        "backup restore (zip import)",
        "usage: hermes import [-h] [--force] [--keep-host] [--messaging-off]\n                     [--routines-paused]\n                     zipfile",
    ),
    refused(
        "insights.py",
        "insights",
        "usage insights aggregation",
        "usage: hermes insights [-h] [--days DAYS] [--source SOURCE]",
    ),
    refused(
        "journey.py",
        "journey",
        "learning/memory timeline with TUI playback",
        "usage: hermes journey [-h] [--reveal 0..1] [--play] [--fps FPS]\n                      [--width WIDTH] [--height HEIGHT] [--no-color] [--json]\n                      {list,delete,edit} ...",
    ),
    refused(
        "login.py",
        "login",
        "OAuth login flow and portal credentials",
        "usage: hermes login [-h] [--provider PROVIDER] [--portal-url PORTAL_URL]\n                    [--inference-url INFERENCE_URL] [--client-id CLIENT_ID]\n                    [--scope SCOPE] [--no-browser] [--timeout TIMEOUT]\n                    [--ca-bundle CA_BUNDLE] [--insecure]",
    ),
    refused(
        "logout.py",
        "logout",
        "provider logout/credential clearing",
        "usage: hermes logout [-h] [--provider {nous,openai-codex,xai-oauth}]",
    ),
    wired("logs.py", "logs"),
    wired("mcp.py", "mcp"),
    wired("memory.py", "memory"),
    refused(
        "migrate.py",
        "migrate",
        "foreign-agent import/migration",
        "usage: hermes migrate [-h]\n                      {xai,relay,openclaw,claude-code,codex,cursor,grok-bot,openbot} ...",
    ),
    refused(
        "moa.py",
        "moa",
        "Mixture-of-Agents provider configuration",
        "usage: hermes moa [-h] {list,ls,configure,config,delete,rm} ...",
    ),
    wired("model.py", "model"),
    refused(
        "monitoring.py",
        "monitoring",
        "monitoring status backend",
        "usage: hermes monitoring [-h] {status} ...",
    ),
    refused(
        "pairing.py",
        "pairing",
        "DM pairing-code store",
        "usage: hermes pairing [-h] {list,approve,revoke,clear-pending} ...",
    ),
    refused(
        "pause.py",
        "pause",
        "emergency stop across cron/kanban/gateway",
        "usage: hermes pause [-h] [--reason REASON]",
    ),
    refused(
        "peer.py",
        "peer",
        "peer bot-to-bot DM registry",
        "usage: hermes peer [-h] {add,set,list,ls,remove,rm,dm,run,status,stop} ...",
    ),
    refused(
        "pets.py",
        "pets",
        "petdex animated pets",
        "usage: hermes pets [-h] {list,install,select,show,off,scale,remove,doctor} ...",
    ),
    wired("plugins.py", "plugins"),
    wired("profile.py", "profile"),
    wired("prompt_size.py", "prompt-size"),
    wired("secrets.py", "secrets"),
    refused(
        "security.py",
        "security",
        "OSV supply-chain audit",
        "usage: hermes security [-h] <subcommand> ...",
    ),
    wired("sessions.py", "sessions"),
    wired("setup.py", "setup"),
    wired("skills.py", "skills"),
    refused(
        "skin.py",
        "skin",
        "skin registry and switcher",
        "usage: hermes skin [-h] {list,use,set} ...",
    ),
    refused(
        "slack.py",
        "slack",
        "Slack app manifest generation",
        "usage: hermes slack [-h] {manifest} ...",
    ),
    wired("status.py", "status"),
    wired("tools.py", "tools"),
    refused(
        "uninstall.py",
        "uninstall",
        "uninstall/data-removal workflow",
        "usage: hermes uninstall [-h] [--full | --gui | --data |\n                        --migrate-from-source PATH] [--keep-checkout]\n                        [--force-stop] [--json] [--gui-summary] [--yes]\n                        [--dry-run]",
    ),
    wired("update.py", "update"),
    refused(
        "usage.py",
        "usage",
        "metered usage aggregation",
        "usage: hermes usage [-h] [--provider PROVIDER] [--json]",
    ),
    refused(
        "vault.py",
        "vault",
        "local secret vault store",
        "usage: hermes vault [-h] {add,list,rm,sources,key} ...",
    ),
    wired("verify.py", "verify"),
    refused(
        "webapp.py",
        "webapp",
        "web app build/registration server",
        "usage: hermes webapp [-h] [--host HOST] [--port PORT] [--no-open]\n                     [--force-build] [--skip-build] [--build-only | --status |\n                     --sign-out]\n                     {register,password} ...",
    ),
    refused(
        "webhook.py",
        "webhook",
        "dynamic webhook subscription store",
        "usage: hermes webhook [-h] {subscribe,add,list,ls,remove,rm,test} ...",
    ),
    refused(
        "whatsapp.py",
        "whatsapp",
        "WhatsApp integration setup",
        "usage: hermes whatsapp [-h] [--passkey-browser EXECUTABLE]",
    ),
    refused(
        "worktree.py",
        "worktree",
        "git worktree audit/prune/restore",
        "usage: hermes worktree [-h] {list,ls,audit,prune,restore} ...",
    ),
];

struct ExtraCommand {
    command: &'static str,
    capability: &'static str,
    usage: &'static str,
}

/// Parser-registered top-level commands that are outside the 64
/// `hermes_cli/subcommands/` modules. Their aliases (`learning`,
/// `memory-graph`) resolve to the same command upstream.
const EXTRA_REFUSALS: &[ExtraCommand] = &[
    ExtraCommand {
        command: "connector-transfer",
        capability: "connector transfer between installs",
        usage: "usage: hermes connector-transfer [-h]",
    },
    ExtraCommand {
        command: "learning",
        capability: "learning/memory timeline (alias of `journey`)",
        usage: "usage: hermes journey [-h] [--reveal 0..1] [--play] [--fps FPS]\n                      [--width WIDTH] [--height HEIGHT] [--no-color] [--json]\n                      {list,delete,edit} ...",
    },
    ExtraCommand {
        command: "lsp",
        capability: "LSP server management",
        usage: "usage: hermes lsp [-h] {status,list,install,install-all,restart,which} ...",
    },
    ExtraCommand {
        command: "memory-graph",
        capability: "learning/memory timeline (alias of `journey`)",
        usage: "usage: hermes journey [-h] [--reveal 0..1] [--play] [--fps FPS]\n                      [--width WIDTH] [--height HEIGHT] [--no-color] [--json]\n                      {list,delete,edit} ...",
    },
    ExtraCommand {
        command: "portal",
        capability: "Nous Portal login/model picker/tool gateway",
        usage: "usage: hermes portal [-h] {login,info,status,open,tools} ...",
    },
    ExtraCommand {
        command: "proxy",
        capability: "local OpenAI-compatible OAuth proxy",
        usage: "usage: hermes proxy [-h] {start,status,providers} ...",
    },
    ExtraCommand {
        command: "resume",
        capability: "emergency-stop resume (requires the pause store)",
        usage: "usage: hermes resume [-h]",
    },
    ExtraCommand {
        command: "send",
        capability: "outbound platform message delivery",
        usage: "usage: hermes send [-h] [-t TARGET] [-f PATH] [-s LINE]\n                   [--mention PHONE_OR_JID] [-l] [-q] [--json]\n                   [message]",
    },
    ExtraCommand {
        command: "serve",
        capability: "headless web server",
        usage: "usage: hermes serve [-h] [--port PORT] [--host HOST] [--insecure]\n                    [--skip-build] [--isolated] [--stop] [--status]\n                    [--ssh-session-token-file PATH] [--ssh-owner-nonce NONCE]",
    },
    ExtraCommand {
        command: "whatsapp-cloud",
        capability: "WhatsApp Business Cloud API setup",
        usage: "usage: hermes whatsapp-cloud [-h]",
    },
];

/// Port-owned front-door commands that have no upstream `subcommands/` module.
pub const PORT_COMMANDS: &[&str] = &["chat", "kanban", "models", "pm", "project"];

/// Refuse a family or extra command before clap can emit its own error.
pub fn intercept(raw: &[OsString]) -> Option<FrontDoorError> {
    let argv = raw
        .iter()
        .map(|token| token.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let (command, rest) = top_level_command(&argv)?;
    if let Some(family) = FAMILIES.iter().find(|family| family.command == command) {
        match family.status {
            FamilyStatus::Refused { capability, usage } => {
                return Some(refusal(command, capability, usage));
            }
            FamilyStatus::Wired => {
                if help_before_subcommand(rest) {
                    if let Some(text) = wired_help(command) {
                        return Some(FrontDoorError {
                            text: text.to_owned(),
                            code: 0,
                            stderr: false,
                        });
                    }
                }
                return None;
            }
        }
    }
    let extra = EXTRA_REFUSALS
        .iter()
        .find(|extra| extra.command == command)?;
    Some(refusal(command, extra.capability, extra.usage))
}

fn refusal(command: &str, capability: &str, usage: &str) -> FrontDoorError {
    FrontDoorError {
        text: format!(
            "{usage}\nhermes: error: '{command}' is not available in this port: {capability}. No action was taken.\nRun `hermes --help` to see available commands.\n"
        ),
        code: 2,
        stderr: true,
    }
}

fn top_level_command(argv: &[String]) -> Option<(&str, &[String])> {
    let mut index = 1;
    while index < argv.len() {
        let token = argv[index].as_str();
        if token == "--" {
            return argv
                .get(index + 1)
                .map(|command| (command.as_str(), &argv[index + 1..]));
        }
        if token == "-h" || token == "--help" || token == "-V" || token == "--version" {
            return None;
        }
        if token.starts_with('-') {
            let takes_value = matches!(
                token,
                "-p" | "--profile"
                    | "-m"
                    | "--model"
                    | "--provider"
                    | "--base-url"
                    | "--resume"
                    | "-r"
                    | "-z"
                    | "--oneshot"
                    | "-t"
                    | "--toolsets"
                    | "-s"
                    | "--skills"
                    | "--usage-file"
                    | "--in"
                    | "--cpu-profile"
            );
            if takes_value {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        return Some((token, &argv[index + 1..]));
    }
    None
}

fn help_before_subcommand(rest: &[String]) -> bool {
    rest.iter()
        .take_while(|token| token.starts_with('-'))
        .any(|token| token == "-h" || token == "--help")
}

fn wired_help(command: &str) -> Option<&'static str> {
    Some(match command {
        "checkpoints" => CHECKPOINTS_HELP,
        "completion" => COMPLETION_HELP,
        "dump" => DUMP_HELP,
        "hooks" => HOOKS_HELP,
        "prompt-size" => PROMPT_SIZE_HELP,
        "secrets" => SECRETS_HELP,
        "verify" => VERIFY_HELP,
        _ => return None,
    })
}

const VERIFY_HELP: &str = "usage: hermes verify [-h] [--detect-only] [--save] [--skip-start]
                     [--phase {bootstrap,build,test,start}] [--port PORT]
                     [--timeout TIMEOUT] [--ready-timeout READY_TIMEOUT]
                     [--json]
                     [path]

Detect how the current project is built, tested, and started (or load the
saved manifest at .hermes/environment.json), then run a verification pass:
bootstrap -> build -> test -> start in background -> poll readiness ->
teardown.

positional arguments:
  path                  Project root to verify (default: current directory)

options:
  -h, --help            show this help message and exit
  --detect-only         Only detect and print the recipe as JSON; run nothing
  --save                Save the recipe as .hermes/environment.json in the
                        project
  --skip-start          Run command phases but skip starting the app /
                        readiness poll
  --phase {bootstrap,build,test,start}
                        Run only the given phase(s); repeatable
  --port PORT           Override the port used for the readiness poll
  --timeout TIMEOUT     Per-phase timeout in seconds (default: 600)
  --ready-timeout READY_TIMEOUT
                        Readiness poll timeout in seconds (default: 60)
  --json                Emit a machine-readable JSON result
";

const DUMP_HELP: &str = "usage: hermes dump [-h] [--show-keys]

Output a compact, plain-text summary of your Hermes setup that can be copy-
pasted into Discord/GitHub for support context

options:
  -h, --help   show this help message and exit
  --show-keys  Show redacted API key prefixes (first/last 4 chars) instead of
               just set/not set
";

const PROMPT_SIZE_HELP: &str = "usage: hermes prompt-size [-h] [--platform PLATFORM] [--json]

Report the fixed prompt budget for a fresh session: system prompt total,
skills index, memory, user profile, and tool-schema JSON. Runs offline (no API
call).

options:
  -h, --help           show this help message and exit
  --platform PLATFORM  Platform to simulate (cli, telegram, discord, ...).
                       Default: cli
  --json               Emit the breakdown as JSON
";

const COMPLETION_HELP: &str = "usage: hermes completion [-h] [{bash,zsh,fish}]

positional arguments:
  {bash,zsh,fish}  Shell type (default: bash)

options:
  -h, --help       show this help message and exit
";

const SECRETS_HELP: &str =
    "usage: hermes secrets [-h] {list,bitwarden,bw,onepassword,op,1password} ...

Pull API keys from an external secret manager at process startup instead of
storing them in ~/.hermes/.env. Supports Bitwarden Secrets Manager and
1Password. See: https://hermes-agent.nousresearch.com/docs/user-guide/secrets/

positional arguments:
  {list,bitwarden,bw,onepassword,op,1password}
    list                List configured external secret sources
    bitwarden (bw)      Bitwarden Secrets Manager integration
    onepassword (op, 1password)
                        1Password (op:// references) integration

options:
  -h, --help            show this help message and exit
";

const HOOKS_HELP: &str = "usage: hermes hooks [-h] {list,ls,test,revoke,remove,rm,doctor} ...

Inspect shell-script hooks declared in ~/.hermes/config.yaml, test them
against synthetic payloads, and manage the first-use consent allowlist at
~/.hermes/shell-hooks-allowlist.json.

positional arguments:
  {list,ls,test,revoke,remove,rm,doctor}
    list (ls)           List configured hooks with matcher, timeout, and
                        consent status
    test                Fire every hook matching <event> against a synthetic
                        payload
    revoke (remove, rm)
                        Remove a command's allowlist entries (a running
                        gateway drops it within about 30 seconds)
    doctor              Check each configured hook: exec bit, allowlist, mtime
                        drift, JSON validity, and synthetic run timing

options:
  -h, --help            show this help message and exit
";

const CHECKPOINTS_HELP: &str = "usage: hermes checkpoints [-h] COMMAND ...

Manage the filesystem checkpoint store — the shadow git repo hermes uses to
snapshot working directories before write_file/patch/terminal calls. Lets you
see how much space checkpoints occupy, force a prune, or wipe the base.

positional arguments:
  COMMAND
    status        Show total size, project count, and per-project breakdown
    list          Alias for 'status'
    prune         Delete orphan/stale checkpoints and GC the store
    clear         Delete the entire checkpoint base (all /rollback history)
    clear-legacy  Delete only the legacy-<ts>/ archives from v1 migration

options:
  -h, --help      show this help message and exit
";

// ── New command arguments ───────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct VerifyArgs {
    pub path: Option<PathBuf>,
    #[arg(long = "detect-only")]
    pub detect_only: bool,
    #[arg(long)]
    pub save: bool,
    #[arg(long = "skip-start")]
    pub skip_start: bool,
    #[arg(long = "phase", value_enum)]
    pub phase: Vec<VerifyPhaseArg>,
    #[arg(long)]
    pub port: Option<u16>,
    #[arg(long, default_value_t = 600.0)]
    pub timeout: f64,
    #[arg(long = "ready-timeout", default_value_t = 60.0)]
    pub ready_timeout: f64,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VerifyPhaseArg {
    Bootstrap,
    Build,
    Test,
    Start,
}

#[derive(Debug, Args)]
pub struct DumpArgs {
    #[arg(long = "show-keys")]
    pub show_keys: bool,
}

#[derive(Debug, Args)]
pub struct PromptSizeArgs {
    #[arg(long, default_value = "cli")]
    pub platform: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

#[derive(Debug, Args)]
pub struct CompletionArgs {
    #[arg(value_enum, default_value_t = CompletionShell::Bash)]
    pub shell: CompletionShell,
}

#[derive(Debug, Args)]
pub struct SecretsArgs {
    #[command(subcommand)]
    pub command: Option<SecretsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SecretsCommand {
    /// List configured external secret sources
    List {
        #[arg(long)]
        json: bool,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Debug, Args)]
pub struct HooksArgs {
    #[command(subcommand)]
    pub command: Option<HooksCommand>,
}

#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// List configured hooks with matcher, timeout, and consent status
    #[command(alias = "ls")]
    List,
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Debug, Args)]
pub struct CheckpointsArgs {
    #[command(subcommand)]
    pub command: Option<CheckpointsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CheckpointsCommand {
    /// Show total size, project count, and per-project breakdown
    Status {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Alias for 'status'
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

// ── Config edit / migrate ───────────────────────────────────────────────────

pub fn edit_config(home: &ProfileHome, ignore_user_config: bool) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    let path = home.config_path();
    if !path.exists() {
        config::atomic_write(&path, &config::default_config())?;
        println!("Created {}", path.display());
    }
    let editor = std::env::var("EDITOR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("VISUAL")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            editor_candidates()
                .iter()
                .find(|candidate| command_on_path(candidate))
                .map(|candidate| (*candidate).to_owned())
        });
    let Some(editor) = editor else {
        return Ok(format!(
            "No editor found. Config file is at:\n  {}\n",
            path.display()
        ));
    };
    print!("Opening {} in {editor}...\n", path.display());
    let _ = std::io::stdout().flush();
    Command::new(&editor).arg(&path).status().map_err(|error| {
        AppError::InvalidInput(format!("could not launch editor {editor}: {error}"))
    })?;
    Ok(String::new())
}

fn editor_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["notepad", "code", "vim", "vi", "nano"]
    } else {
        &["nano", "vim", "vi", "code", "notepad"]
    }
}

fn command_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        let candidate = directory.join(name);
        let Ok(metadata) = fs::metadata(&candidate) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

pub fn migrate_config(home: &ProfileHome) -> Result<String, AppError> {
    let report = config::migrate(home)?;
    if !report.changed {
        return Ok("✓ Configuration is up to date!\n".to_owned());
    }
    let mut output = format!(
        "  Config version: {} → {}\n",
        report.from_version, report.to_version
    );
    if let Some(backup) = report.backup {
        output.push_str(&format!("  backup: {}\n", backup.display()));
    }
    output.push_str("✓ Configuration updated!\n");
    Ok(output)
}

// ── Dump ────────────────────────────────────────────────────────────────────

pub fn dump(home: &ProfileHome, ignore: bool, args: DumpArgs) -> Result<String, AppError> {
    let config_value = config::load(home, ignore).unwrap_or_default();
    let model = configured_model(&config_value);
    let provider = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("auto");
    let terminal = config::get(&config_value, "terminal.backend")
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("local");
    let toolsets = config_value
        .get("toolsets")
        .and_then(serde_yaml::Value::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_yaml::Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "(default)".to_owned());
    let mcp_servers = config_value
        .get("mcp_servers")
        .and_then(serde_yaml::Value::as_mapping)
        .map(|servers| servers.len())
        .unwrap_or(0);
    let memory_provider = config_value
        .get("memory")
        .and_then(|memory| memory.get("provider"))
        .and_then(serde_yaml::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("built-in");
    let mut platforms = Vec::new();
    for (label, key) in [
        ("telegram", "TELEGRAM_BOT_TOKEN"),
        ("discord", "DISCORD_BOT_TOKEN"),
        ("slack", "SLACK_BOT_TOKEN"),
        ("whatsapp", "WHATSAPP_ACCESS_TOKEN"),
    ] {
        if env_value(home, key).is_some() {
            platforms.push(label);
        }
    }
    let platforms = if platforms.is_empty() {
        "none".to_owned()
    } else {
        platforms.join(", ")
    };
    let cron_jobs = cron_job_count(home);
    let skills = skill_count(home);
    let mut lines = vec![
        "--- hermes dump ---".to_owned(),
        format!(
            "version:          {} ({}, {})",
            crate::operations::RELEASE_VERSION,
            crate::operations::RELEASE_DATE,
            crate::operations::UPSTREAM_COMMIT
        ),
        format!(
            "os:               {} {} {}",
            std::env::consts::OS,
            os_release(),
            std::env::consts::ARCH
        ),
        "python:           n/a (rust port)".to_owned(),
        "openai_sdk:       n/a".to_owned(),
        format!("profile:          {}", home.name),
        format!("hermes_home:      {}", home.home.display()),
        format!("model:            {model}"),
        format!("provider:         {provider}"),
        format!("terminal:         {terminal}"),
        String::new(),
        "api_keys:".to_owned(),
    ];
    for (env_key, label) in dump_api_keys() {
        let value = env_value(home, env_key);
        let display = match (args.show_keys, value.as_deref()) {
            (true, Some(value)) => display_secret(Some(value)),
            (_, Some(_)) => "set".to_owned(),
            (_, None) => "not set".to_owned(),
        };
        lines.push(format!("  {label:<20} {display}"));
    }
    lines.extend([
        String::new(),
        "features:".to_owned(),
        format!("  toolsets:           {toolsets}"),
        format!("  mcp_servers:        {mcp_servers}"),
        format!("  memory_provider:    {memory_provider}"),
        "  gateway:            unknown (no gateway supervisor in this port)".to_owned(),
        format!("  platforms:          {platforms}"),
        format!("  cron_jobs:          {cron_jobs}"),
        format!("  skills:             {skills}"),
        "--- end dump ---".to_owned(),
    ]);
    Ok(lines.join("\n") + "\n")
}

fn dump_api_keys() -> [(&'static str, &'static str); 11] {
    [
        ("OPENROUTER_API_KEY", "OpenRouter"),
        ("VOICE_TOOLS_OPENAI_KEY", "OpenAI (STT/TTS)"),
        ("EXA_API_KEY", "Exa"),
        ("PARALLEL_API_KEY", "Parallel"),
        ("FIRECRAWL_API_KEY", "Firecrawl"),
        ("TAVILY_API_KEY", "Tavily"),
        ("PERPLEXITY_API_KEY", "Perplexity"),
        ("BROWSERBASE_API_KEY", "Browserbase"),
        ("BROWSER_USE_API_KEY", "Browser Use"),
        ("FAL_KEY", "FAL"),
        ("ANTHROPIC_API_KEY", "Anthropic"),
    ]
}

fn os_release() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = fs::read_to_string("/proc/sys/kernel/osrelease") {
            let text = text.trim();
            if !text.is_empty() {
                return text.to_owned();
            }
        }
    }
    "unknown".to_owned()
}

fn cron_job_count(home: &ProfileHome) -> usize {
    let path = home.home.join("cron").join("jobs.json");
    let Ok(text) = fs::read_to_string(path) else {
        return 0;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    match value {
        Value::Array(jobs) => jobs.len(),
        Value::Object(mut object) => object
            .remove("jobs")
            .and_then(|jobs| jobs.as_array().map(Vec::len))
            .unwrap_or(0),
        _ => 0,
    }
}

fn skill_count(home: &ProfileHome) -> usize {
    let root = home.home.join("skills");
    let mut count = 0;
    let mut stack = vec![root];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() && entry.file_name() == "SKILL.md" {
                count += 1;
            }
        }
    }
    count
}

// ── Prompt size ─────────────────────────────────────────────────────────────

pub fn prompt_size(
    home: &ProfileHome,
    ignore: bool,
    args: PromptSizeArgs,
) -> Result<String, AppError> {
    let config_value = config::load(home, ignore)?;
    let model = configured_model(&config_value);
    let memory = agent::load_memory_injection(home);
    let prompt = agent::build_system_prompt(
        &SystemPromptInput::new(
            HERMES_AGENT_IDENTITY,
            &memory.text(),
            "",
            agent::HERMES_TOOL_GUIDANCE,
            agent::HERMES_OUTPUT_RULES,
        ),
        &Budget::new(DEFAULT_SYSTEM_PROMPT_TOKENS, 0),
    );
    let mut stable = String::new();
    let mut context = String::new();
    let mut volatile = String::new();
    for section in &prompt.sections {
        match section.kind {
            agent::SystemSection::Identity
            | agent::SystemSection::ToolGuidance
            | agent::SystemSection::OutputRules => {
                if !stable.is_empty() {
                    stable.push_str(agent::SYSTEM_PROMPT_SEPARATOR);
                }
                stable.push_str(&section.text);
            }
            agent::SystemSection::Project => context.push_str(&section.text),
            agent::SystemSection::Memory => volatile.push_str(&section.text),
        }
    }
    let skills_index = "";
    let runtime = ToolRuntime::production_for_home(home.clone()).without_background_processes();
    let definitions = runtime.definitions();
    let tools_json = serde_json::to_string(&definitions)
        .map_err(|error| AppError::Config(format!("prompt-size tools: {error}")))?;
    let size = |text: &str| json!({"chars": text.chars().count(), "bytes": text.len()});
    let sections = json!([
        [
            "stable (identity/guidance)",
            stable.chars().count(),
            stable.len()
        ],
        [
            "context (project files)",
            context.chars().count(),
            context.len()
        ],
        [
            "volatile (memory/profile)",
            volatile.chars().count(),
            volatile.len()
        ],
    ]);
    let data = json!({
        "platform": args.platform,
        "model": model,
        "system_prompt": size(&prompt.text),
        "skills_index": size(skills_index),
        "memory": size(&memory.memory.text),
        "user_profile": size(&memory.user.text),
        "tools": {"count": definitions.len(), "json_bytes": tools_json.len()},
        "sections": sections,
    });
    if args.json {
        return pretty_json(&data);
    }
    Ok(render_prompt_size(&data))
}

fn render_prompt_size(data: &Value) -> String {
    let prompt = &data["system_prompt"];
    let tools = &data["tools"];
    let mut lines = vec![
        format!(
            "Prompt-size breakdown (platform={}, model={})",
            data["platform"].as_str().unwrap_or("cli"),
            data["model"]
                .as_str()
                .filter(|value| !value.is_empty())
                .unwrap_or("unset")
        ),
        String::new(),
        format!(
            "  System prompt total : {:>8} B  ({:.1} KB, {} chars)",
            prompt["bytes"].as_u64().unwrap_or(0),
            prompt["bytes"].as_u64().unwrap_or(0) as f64 / 1024.0,
            prompt["chars"].as_u64().unwrap_or(0)
        ),
        String::new(),
        "  Major blocks:".to_owned(),
    ];
    for (label, key) in [
        ("skills index", "skills_index"),
        ("memory", "memory"),
        ("user profile", "user_profile"),
    ] {
        let bytes = data[key]["bytes"].as_u64().unwrap_or(0);
        lines.push(format!(
            "    {label:<19}: {bytes:>8} B  ({:.1} KB)",
            bytes as f64 / 1024.0
        ));
    }
    lines.push(String::new());
    lines.push("  Prompt tiers:".to_owned());
    if let Some(sections) = data["sections"].as_array() {
        for section in sections {
            let label = section[0].as_str().unwrap_or("");
            let bytes = section[2].as_u64().unwrap_or(0);
            lines.push(format!(
                "    {label:<36}: {bytes:>8} B  ({:.1} KB)",
                bytes as f64 / 1024.0
            ));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "  Tool schemas         : {:>8} B  ({:.1} KB, {} tools)",
        tools["json_bytes"].as_u64().unwrap_or(0),
        tools["json_bytes"].as_u64().unwrap_or(0) as f64 / 1024.0,
        tools["count"].as_u64().unwrap_or(0)
    ));
    lines.join("\n") + "\n"
}

// ── Completion ──────────────────────────────────────────────────────────────

pub fn completion(args: CompletionArgs) -> String {
    let commands = completion_commands();
    match args.shell {
        CompletionShell::Bash => bash_completion(&commands),
        CompletionShell::Zsh => zsh_completion(&commands),
        CompletionShell::Fish => fish_completion(&commands),
    }
}

fn completion_commands() -> Vec<&'static str> {
    let mut commands = FAMILIES
        .iter()
        .map(|family| family.command)
        .chain(EXTRA_REFUSALS.iter().map(|extra| extra.command))
        .chain(PORT_COMMANDS.iter().copied())
        .collect::<Vec<_>>();
    commands.sort_unstable();
    commands.dedup();
    commands
}

fn subcommands_for(command: &str) -> Option<&'static str> {
    Some(match command {
        "checkpoints" => "status list prune clear clear-legacy",
        "config" => "show edit get set unset path env-path check migrate",
        "cron" => "list show pause resume run remove",
        "hooks" => "list test revoke doctor",
        "kanban" => "init list ls",
        "mcp" => "status",
        "memory" => "list show add remove search",
        "model" => "show set",
        "models" => "list",
        "plugins" => "list inspect",
        "profile" => "list use create show",
        "project" => "list create show switch",
        "secrets" => "list bitwarden onepassword",
        "sessions" => "list path browse export repair",
        "skills" => "list show install update",
        "tools" => "list call",
        _ => return None,
    })
}

fn bash_completion(commands: &[&str]) -> String {
    let mut script = String::from(
        "# bash completion for hermes\n_hermes_complete() {\n    local cur prev\n    COMPREPLY=()\n    cur=\"${COMP_WORDS[COMP_CWORD]}\"\n    prev=\"${COMP_WORDS[COMP_CWORD-1]}\"\n    if [ \"$COMP_CWORD\" -eq 1 ]; then\n        COMPREPLY=( $(compgen -W \"",
    );
    script.push_str(&commands.join(" "));
    script.push_str(
        "\" -- \"$cur\") )\n        return 0\n    fi\n    case \"${COMP_WORDS[1]}\" in\n",
    );
    for command in commands {
        if let Some(subcommands) = subcommands_for(command) {
            script.push_str(&format!(
                "        {command}) COMPREPLY=( $(compgen -W \"{subcommands}\" -- \"$cur\") );;\n"
            ));
        }
    }
    script.push_str("    esac\n}\ncomplete -F _hermes_complete hermes\n");
    script
}

fn zsh_completion(commands: &[&str]) -> String {
    let mut script =
        String::from("#compdef hermes\n_hermes() {\n    local -a commands\n    commands=(\n");
    for command in commands {
        script.push_str(&format!("        '{command}:{command}'\n"));
    }
    script.push_str("    )\n    if (( CURRENT == 2 )); then\n        _describe 'command' commands\n        return\n    fi\n    case $words[2] in\n");
    for command in commands {
        if let Some(subcommands) = subcommands_for(command) {
            script.push_str(&format!(
                "        {command}) _values '{command} command' {subcommands};;\n"
            ));
        }
    }
    script.push_str("    esac\n}\n_hermes \"$@\"\n");
    script
}

fn fish_completion(commands: &[&str]) -> String {
    let mut script = String::from("# fish completion for hermes\n");
    for command in commands {
        script.push_str(&format!(
            "complete -c hermes -f -n '__fish_use_subcommand' -a '{command}'\n"
        ));
        if let Some(subcommands) = subcommands_for(command) {
            for subcommand in subcommands.split_whitespace() {
                script.push_str(&format!(
                    "complete -c hermes -f -n '__fish_seen_subcommand_from {command}' -a '{subcommand}'\n"
                ));
            }
        }
    }
    script
}

// ── Secrets ─────────────────────────────────────────────────────────────────

pub fn secrets(home: &ProfileHome, ignore: bool, args: SecretsArgs) -> Result<String, AppError> {
    match args.command {
        None => Ok(SECRETS_HELP.to_owned()),
        Some(SecretsCommand::List { json: as_json }) => {
            let config_value = config::load_unexpanded(home, ignore)?;
            let secrets = config_value
                .get("secrets")
                .cloned()
                .unwrap_or(serde_yaml::Value::Null);
            let bitwarden = secrets.get("bitwarden").cloned().unwrap_or_default();
            let onepassword = secrets.get("onepassword").cloned().unwrap_or_default();
            let bitwarden_token_env = bitwarden
                .get("access_token_env")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("BWS_ACCESS_TOKEN");
            let onepassword_token_env = onepassword
                .get("token_env")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("OP_SERVICE_ACCOUNT_TOKEN");
            let mut external_references = 0usize;
            count_external_references(&config_value, &mut external_references);
            let bitwarden_enabled = yaml_flag(&bitwarden, "enabled");
            let onepassword_enabled = yaml_flag(&onepassword, "enabled");
            let onepassword_mappings = onepassword
                .get("env")
                .and_then(serde_yaml::Value::as_mapping)
                .map(|map| map.len())
                .unwrap_or(0);
            let bitwarden_token = env_value(home, bitwarden_token_env).is_some();
            let onepassword_token = env_value(home, onepassword_token_env).is_some();
            if as_json {
                return pretty_json(&json!({
                    "profile": home.name,
                    "sources": [
                        {
                            "source": "bitwarden",
                            "enabled": bitwarden_enabled,
                            "token_env": bitwarden_token_env,
                            "token_present": bitwarden_token,
                            "project_id": bitwarden.get("project_id").and_then(serde_yaml::Value::as_str).unwrap_or(""),
                        },
                        {
                            "source": "onepassword",
                            "enabled": onepassword_enabled,
                            "token_env": onepassword_token_env,
                            "token_present": onepassword_token,
                            "mappings": onepassword_mappings,
                        }
                    ],
                    "external_references": external_references,
                }));
            }
            let rows = vec![
                vec![
                    "bitwarden".to_owned(),
                    yes_no(bitwarden_enabled),
                    if bitwarden_token { "set" } else { "not set" }.to_owned(),
                    format!("token {bitwarden_token_env}"),
                ],
                vec![
                    "onepassword".to_owned(),
                    yes_no(onepassword_enabled),
                    if onepassword_token { "set" } else { "not set" }.to_owned(),
                    format!("{onepassword_mappings} env mapping(s), token {onepassword_token_env}"),
                ],
            ];
            let mut output = format!("External secret sources (profile: {})\n\n", home.name);
            output.push_str(&table(&["SOURCE", "ENABLED", "TOKEN", "DETAIL"], &rows));
            output.push_str(&format!(
                "\nExternal references (op://, bws://): {external_references}\n"
            ));
            Ok(output)
        }
        Some(SecretsCommand::Other(tokens)) => {
            let name = tokens.first().map(String::as_str).unwrap_or("subcommand");
            Err(AppError::InvalidInput(format!(
                "secrets {name}: not available in this port (external secret-manager setup is not ported; use `hermes secrets list`); no action was taken"
            )))
        }
    }
}

fn count_external_references(value: &serde_yaml::Value, count: &mut usize) {
    match value {
        serde_yaml::Value::String(text) => {
            if let Some(reference) = config::parse_secret_reference(text) {
                if reference.kind != config::SecretKind::Environment {
                    *count += 1;
                }
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                count_external_references(item, count);
            }
        }
        serde_yaml::Value::Mapping(map) => {
            for (key, item) in map {
                count_external_references(key, count);
                count_external_references(item, count);
            }
        }
        serde_yaml::Value::Tagged(tagged) => count_external_references(&tagged.value, count),
        _ => {}
    }
}

fn yaml_flag(value: &serde_yaml::Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(serde_yaml::Value::as_bool)
        .unwrap_or(false)
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}

// ── Hooks ───────────────────────────────────────────────────────────────────

pub fn hooks(home: &ProfileHome, ignore: bool, args: HooksArgs) -> Result<String, AppError> {
    match args.command {
        None => Ok(HOOKS_HELP.to_owned()),
        Some(HooksCommand::List) => hooks_list(home, ignore),
        Some(HooksCommand::Other(tokens)) => {
            let name = tokens.first().map(String::as_str).unwrap_or("subcommand");
            Err(AppError::InvalidInput(format!(
                "hooks {name}: not available in this port (hook execution, consent prompts, and gateway reload are not ported; `hermes hooks list` is available); no action was taken"
            )))
        }
    }
}

fn hooks_list(home: &ProfileHome, ignore: bool) -> Result<String, AppError> {
    let config_value = config::load(home, ignore)?;
    let hooks = config_value.get("hooks").cloned().unwrap_or_default();
    let approvals = read_hook_approvals(home);
    let mut shell_hooks: Vec<(String, String, Option<String>, i64, bool)> = Vec::new();
    if let Some(map) = hooks.as_mapping() {
        for (event, entries) in map {
            let Some(event) = event.as_str() else {
                continue;
            };
            if event == "output_spill" || event == "outbound" {
                continue;
            }
            let Some(entries) = entries.as_sequence() else {
                continue;
            };
            for entry in entries {
                let Some(command) = entry.get("command").and_then(serde_yaml::Value::as_str) else {
                    continue;
                };
                if command.trim().is_empty() {
                    continue;
                }
                let matcher = entry
                    .get("matcher")
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::to_owned);
                let timeout = entry
                    .get("timeout")
                    .and_then(serde_yaml::Value::as_i64)
                    .unwrap_or(60);
                let approved = approvals.iter().any(|(approved_event, approved_command)| {
                    approved_event == event && approved_command == command
                });
                shell_hooks.push((
                    event.to_owned(),
                    command.to_owned(),
                    matcher,
                    timeout,
                    approved,
                ));
            }
        }
    }
    let outbound = hooks
        .get("outbound")
        .and_then(serde_yaml::Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    if shell_hooks.is_empty() && outbound.is_empty() {
        return Ok(format!(
            "No shell hooks or outbound webhooks configured in {}/config.yaml.\nSee `hermes hooks --help` for the config schema and worked examples.\n",
            home.home.display()
        ));
    }
    let mut output = String::new();
    if shell_hooks.is_empty() {
        output.push_str("No shell hooks configured in config.yaml.\n");
    } else {
        output.push_str(&format!(
            "Configured shell hooks ({} total):\n\n",
            shell_hooks.len()
        ));
        shell_hooks.sort_by(|left, right| left.0.cmp(&right.0));
        let mut current_event = String::new();
        for (event, command, matcher, timeout, approved) in &shell_hooks {
            if *event != current_event {
                output.push_str(&format!("  [{event}]\n"));
                current_event = event.clone();
            }
            let matcher = matcher
                .as_ref()
                .map(|matcher| format!(" matcher={matcher:?}"))
                .unwrap_or_default();
            let status = if *approved {
                "✓ allowed"
            } else {
                "✗ not allowlisted"
            };
            output.push_str(&format!(
                "    - {command}{matcher} (timeout={timeout}s, {status})\n"
            ));
        }
        output.push('\n');
    }
    if !outbound.is_empty() {
        output.push_str(&format!(
            "Configured outbound webhooks ({} total):\n\n",
            outbound.len()
        ));
        for target in &outbound {
            let label = target
                .get("label")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("(unlabelled)");
            let url = target
                .get("url")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("");
            let events = target
                .get("events")
                .and_then(serde_yaml::Value::as_sequence)
                .map(|events| {
                    events
                        .iter()
                        .filter_map(serde_yaml::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            output.push_str(&format!(
                "  - {label}\n      url:     {url}\n      events:  {events}\n"
            ));
        }
        output.push('\n');
    }
    Ok(output)
}

fn read_hook_approvals(home: &ProfileHome) -> Vec<(String, String)> {
    let path = home.home.join("shell-hooks-allowlist.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .get("approvals")
        .and_then(Value::as_array)
        .map(|approvals| {
            approvals
                .iter()
                .filter_map(|entry| {
                    Some((
                        entry.get("event")?.as_str()?.to_owned(),
                        entry.get("command")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

// ── Checkpoints ─────────────────────────────────────────────────────────────

pub fn checkpoints(home: &ProfileHome, args: CheckpointsArgs) -> Result<String, AppError> {
    match args.command {
        None => checkpoints_status(home, 20),
        Some(CheckpointsCommand::Status { limit } | CheckpointsCommand::List { limit }) => {
            checkpoints_status(home, limit)
        }
        Some(CheckpointsCommand::Other(tokens)) => {
            let name = tokens.first().map(String::as_str).unwrap_or("subcommand");
            Err(AppError::InvalidInput(format!(
                "checkpoints {name}: not available in this port (checkpoint prune/clear are not ported; `hermes checkpoints list` reports the store); no action was taken"
            )))
        }
    }
}

struct CheckpointProject {
    workdir: String,
    last_touch: Option<i64>,
    state: &'static str,
}

fn checkpoints_status(home: &ProfileHome, limit: usize) -> Result<String, AppError> {
    let base = home.home.join("checkpoints");
    if !base.exists() {
        return Ok(format!(
            "Checkpoint base: {}\nTotal size:      0 B\n  store/         0 B\n  legacy-*       0 B\nProjects:        0\n",
            base.display()
        ));
    }
    let store = base.join("store");
    let store_size = directory_size(&store);
    let mut legacy_size = 0u64;
    let mut legacy_archives = Vec::new();
    let mut projects = Vec::new();
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if name == "store" || !kind.is_dir() {
                continue;
            }
            if name.starts_with("legacy-") {
                let size = directory_size(&entry.path());
                legacy_size += size;
                legacy_archives.push((name, size));
            } else if entry.path().join("HEAD").is_file() {
                let workdir = fs::read_to_string(entry.path().join("HERMES_WORKDIR"))
                    .map(|text| text.trim().to_owned())
                    .unwrap_or_else(|_| entry.path().display().to_string());
                projects.push(CheckpointProject {
                    state: if Path::new(&workdir).is_dir() {
                        "live"
                    } else {
                        "orphan"
                    },
                    last_touch: modified_seconds(&entry.path()),
                    workdir,
                });
            }
        }
    }
    if store.is_dir() {
        let projects_dir = store.join("projects");
        if let Ok(entries) = fs::read_dir(&projects_dir) {
            for entry in entries.flatten() {
                if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
                    continue;
                }
                let Ok(text) = fs::read_to_string(entry.path()) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let workdir = meta
                    .get("workdir")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if workdir.is_empty() {
                    continue;
                }
                let last_touch = meta.get("last_touch").and_then(Value::as_i64);
                projects.push(CheckpointProject {
                    state: if Path::new(&workdir).is_dir() {
                        "live"
                    } else {
                        "orphan"
                    },
                    last_touch,
                    workdir,
                });
            }
        }
    }
    projects.sort_by(|left, right| right.last_touch.cmp(&left.last_touch));
    let total_size = directory_size(&base);
    legacy_archives.sort_by(|left, right| right.1.cmp(&left.1));
    let mut output = format!(
        "Checkpoint base: {}\nTotal size:      {}\n  store/         {}\n  legacy-*       {}\nProjects:        {}\n",
        base.display(),
        format_bytes(total_size),
        format_bytes(store_size),
        format_bytes(legacy_size),
        projects.len()
    );
    if !projects.is_empty() {
        output.push('\n');
        output.push_str(&format!(
            "  {:<60}  {:>7}  {:>12}  STATE\n",
            "WORKDIR", "COMMITS", "LAST TOUCH"
        ));
        for project in projects.iter().take(limit.max(1)) {
            let workdir = clip_middle(&project.workdir, 60);
            output.push_str(&format!(
                "  {:<60}  {:>7}  {:>12}  {}\n",
                workdir,
                "-",
                project
                    .last_touch
                    .map(format_age)
                    .unwrap_or_else(|| "—".to_owned()),
                project.state
            ));
        }
    }
    if !legacy_archives.is_empty() {
        output.push_str(&format!("\nLegacy archives ({}):\n", legacy_archives.len()));
        for (name, size) in legacy_archives.iter().take(limit.max(1)) {
            output.push_str(&format!("  {name:<40}  {:>10}\n", format_bytes(*size)));
        }
        output.push_str("\nClear with: hermes checkpoints clear-legacy\n");
    }
    Ok(output)
}

fn directory_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    let mut visited = 0usize;
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 500_000 {
                return total;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                total = total.saturating_add(entry.metadata().map(|meta| meta.len()).unwrap_or(0));
            }
        }
    }
    total
}

fn modified_seconds(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_secs()).ok()
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_age(seconds: i64) -> String {
    let age = Utc::now().timestamp().saturating_sub(seconds);
    if age < 0 {
        "now".to_owned()
    } else if age < 60 {
        format!("{age}s ago")
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else if age < 86_400 {
        format!("{}h ago", age / 3600)
    } else {
        format!("{}d ago", age / 86_400)
    }
}

fn clip_middle(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let prefix = value
        .chars()
        .take(limit.saturating_sub(1))
        .collect::<String>();
    format!("…{prefix}")
}

// ── Sessions ────────────────────────────────────────────────────────────────

pub fn sessions_command(home: &ProfileHome, command: SessionsCommand) -> Result<String, AppError> {
    match command {
        SessionsCommand::Path => Ok(format!("{}\n", home.state_path().display())),
        SessionsCommand::List { limit } => sessions_list(home, limit),
        SessionsCommand::Browse {
            source,
            limit,
            all: _,
        } => sessions_browse(home, source, limit),
        SessionsCommand::Export {
            output,
            format,
            session_id,
            only,
            redact,
            force,
        } => sessions_export(home, output, format, session_id, only, redact, force),
        SessionsCommand::Repair {
            check_only,
            no_backup,
        } => sessions_repair(home, check_only, no_backup),
    }
}

fn sessions_list(home: &ProfileHome, limit: u32) -> Result<String, AppError> {
    if limit == 0 {
        return Err(AppError::InvalidInput(
            "--limit must be at least 1".to_owned(),
        ));
    }
    let rows = SessionStore::open(home)?.list(limit)?;
    if rows.is_empty() {
        return Ok("No sessions found.\n".to_owned());
    }
    pretty_json(&serde_json::to_value(rows).map_err(|error| AppError::Config(error.to_string()))?)
}

fn sessions_browse(
    home: &ProfileHome,
    source: Option<String>,
    limit: u32,
) -> Result<String, AppError> {
    if source.is_some() {
        return Err(AppError::InvalidInput(
            "sessions browse --source is unavailable: this port's session store has no source column, so no filter was applied"
                .to_owned(),
        ));
    }
    if limit == 0 {
        return Err(AppError::InvalidInput(
            "--limit must be at least 1".to_owned(),
        ));
    }
    let rows = SessionStore::open(home)?.list(limit)?;
    if rows.is_empty() {
        return Ok("No sessions found.\n".to_owned());
    }
    let rows = rows
        .into_iter()
        .map(|session| {
            vec![
                session.id,
                session
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| "(untitled)".to_owned()),
                session.message_count.to_string(),
                stamp(session.started_at),
                stamp(session.last_active_at),
                if session.ended_at.is_some() {
                    "ended".to_owned()
                } else {
                    "open".to_owned()
                },
            ]
        })
        .collect::<Vec<_>>();
    Ok(table(
        &[
            "ID",
            "TITLE",
            "MESSAGES",
            "STARTED",
            "LAST ACTIVE",
            "STATUS",
        ],
        &rows,
    ))
}

#[allow(clippy::too_many_arguments)]
fn sessions_export(
    home: &ProfileHome,
    output: Option<PathBuf>,
    format: SessionsExportFormat,
    session_id: Option<String>,
    only: Option<SessionsExportOnly>,
    redact: bool,
    force: bool,
) -> Result<String, AppError> {
    match format {
        SessionsExportFormat::Qmd => {
            return Err(AppError::InvalidInput(
                "sessions export --format qmd is unavailable: QMD rendering is not ported; use jsonl, md, or html"
                    .to_owned(),
            ))
        }
        SessionsExportFormat::Trace => {
            return Err(AppError::InvalidInput(
                "sessions export --format trace is unavailable: Claude Code trace rendering and Hugging Face upload are not ported; use jsonl, md, or html"
                    .to_owned(),
            ))
        }
        _ => {}
    }
    if only.is_some()
        && !matches!(
            format,
            SessionsExportFormat::Jsonl | SessionsExportFormat::Md
        )
    {
        return Err(AppError::InvalidInput(
            "sessions export --only user-prompts supports --format jsonl or md".to_owned(),
        ));
    }
    let store = SessionStore::open(home)?;
    let ids = match session_id {
        Some(session_id) => vec![resolve_session_id(&store, &session_id)?],
        None => store
            .list(1000)?
            .into_iter()
            .map(|session| session.id)
            .collect(),
    };
    if ids.is_empty() {
        return Ok("No sessions found to export.\n".to_owned());
    }

    let mut rendered = Vec::new();
    for id in &ids {
        let mut text = match (format, only) {
            (_, Some(SessionsExportOnly::UserPrompts)) => {
                render_user_prompts(&store, id, matches!(format, SessionsExportFormat::Md))?
            }
            (SessionsExportFormat::Jsonl, None) => {
                let exported = store.export_session_json(id)?;
                let value: Value = serde_json::from_str(&exported)
                    .map_err(|error| AppError::Config(format!("session export JSON: {error}")))?;
                serde_json::to_string(&value)
                    .map_err(|error| AppError::Config(format!("session export JSON: {error}")))?
                    + "\n"
            }
            (SessionsExportFormat::Md, None) => store.export_session(id, ExportFormat::Markdown)?,
            (SessionsExportFormat::Html, None) => store.export_session(id, ExportFormat::Html)?,
            (SessionsExportFormat::Qmd | SessionsExportFormat::Trace, None) => {
                unreachable!("refused above")
            }
        };
        if redact {
            text = tools::redact_display(&text);
        }
        rendered.push((id.clone(), text));
    }

    match format {
        SessionsExportFormat::Jsonl => {
            let Some(output) = output else {
                return Err(AppError::InvalidInput(
                    "JSONL export requires an output path (use - for stdout).".to_owned(),
                ));
            };
            let text = rendered
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<String>();
            if output == Path::new("-") {
                return Ok(text);
            }
            let target = if output.is_dir() || output.to_string_lossy().ends_with('/') {
                fs::create_dir_all(&output)?;
                output.join("sessions.jsonl")
            } else {
                output
            };
            if target.exists() && !force {
                return Err(AppError::InvalidInput(format!(
                    "refusing to overwrite {} (pass --force)",
                    target.display()
                )));
            }
            write_export(&target, &text)?;
            Ok(format!(
                "Exported {} session(s) to {}\n",
                rendered.len(),
                target.display()
            ))
        }
        SessionsExportFormat::Md | SessionsExportFormat::Html => {
            let extension = if format == SessionsExportFormat::Md {
                "md"
            } else {
                "html"
            };
            if output.as_deref() == Some(Path::new("-")) {
                if rendered.len() != 1 {
                    return Err(AppError::InvalidInput(
                        "stdout export requires exactly one session (pass --session-id)".to_owned(),
                    ));
                }
                return Ok(rendered.remove(0).1);
            }
            let directory = output.unwrap_or_else(|| home.home.join("session-exports"));
            fs::create_dir_all(&directory)?;
            for (id, text) in &rendered {
                let target = directory.join(format!("{id}.{extension}"));
                if target.exists() && !force {
                    return Err(AppError::InvalidInput(format!(
                        "refusing to overwrite {} (pass --force)",
                        target.display()
                    )));
                }
                write_export(&target, text)?;
            }
            Ok(format!(
                "Exported {} session(s) to {}\n",
                rendered.len(),
                directory.display()
            ))
        }
        SessionsExportFormat::Qmd | SessionsExportFormat::Trace => unreachable!("refused above"),
    }
}

fn render_user_prompts(
    store: &SessionStore,
    session_id: &str,
    markdown: bool,
) -> Result<String, AppError> {
    let messages = store.read_messages(session_id)?;
    let prompts = messages.iter().filter(|message| message.role == "user");
    if markdown {
        let mut output = format!("# {session_id}\n\n");
        for prompt in prompts {
            output.push_str(&prompt.content);
            output.push_str("\n\n");
        }
        return Ok(output);
    }
    let mut output = String::new();
    for prompt in prompts {
        let line = json!({
            "session_id": session_id,
            "role": prompt.role,
            "content": prompt.content,
            "created_at": prompt.created_at,
        });
        output.push_str(
            &serde_json::to_string(&line)
                .map_err(|error| AppError::Config(format!("session export JSON: {error}")))?,
        );
        output.push('\n');
    }
    Ok(output)
}

fn resolve_session_id(store: &SessionStore, requested: &str) -> Result<String, AppError> {
    if store.get(requested)?.is_some() {
        return Ok(requested.to_owned());
    }
    let matches = store
        .list(1000)?
        .into_iter()
        .filter(|session| session.id.starts_with(requested))
        .map(|session| session.id)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok(id.clone()),
        [] => Err(AppError::InvalidInput(format!(
            "session not found: {requested}"
        ))),
        _ => Err(AppError::InvalidInput(format!(
            "session id prefix {requested:?} is ambiguous ({} matches)",
            matches.len()
        ))),
    }
}

fn write_export(path: &Path, text: &str) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text)?;
    Ok(())
}

fn sessions_repair(
    home: &ProfileHome,
    check_only: bool,
    no_backup: bool,
) -> Result<String, AppError> {
    let path = home.state_path();
    if !path.is_file() {
        return Ok(format!(
            "No session database at {} (nothing to repair).\n",
            path.display()
        ));
    }
    if no_backup {
        return Err(AppError::InvalidInput(
            "sessions repair --no-backup is unavailable: recovery always restores a verified backup; no repair was attempted"
                .to_owned(),
        ));
    }
    if check_only {
        return match quick_check(&path) {
            Ok(()) => Ok(format!(
                "✓ {} opens cleanly — no repair needed.\n",
                path.display()
            )),
            Err(reason) => Err(AppError::InvalidInput(format!(
                "✗ {} does not open cleanly: {reason}",
                path.display()
            ))),
        };
    }
    let (store, report) = SessionStore::open_recovering(home)?;
    let _ = store;
    if report.quarantined.is_none() {
        return Ok(format!(
            "✓ {} opens cleanly — no repair needed.\n",
            path.display()
        ));
    }
    let mut output = format!(
        "✓ Repaired {} using backup {}\n",
        path.display(),
        report
            .restored_from
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(unknown)".to_owned())
    );
    if let Some(quarantined) = report.quarantined {
        output.push_str(&format!("  damaged copy: {}\n", quarantined.display()));
    }
    if let Some(rows_lost) = report.rows_lost {
        output.push_str(&format!(
            "  messages lost versus damaged file: {rows_lost}\n"
        ));
    }
    Ok(output)
}

fn quick_check(path: &Path) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags};
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    let check: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if check != "ok" {
        return Err(check);
    }
    let tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('sessions','messages')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if tables != 2 {
        return Err("missing sessions/messages tables".to_owned());
    }
    Ok(())
}

fn stamp(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .map(|instant| {
            instant
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| seconds.to_string())
}

// ── Verify ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct Recipe {
    name: String,
    kind: String,
    #[serde(default)]
    bootstrap: Vec<String>,
    #[serde(default)]
    build: Vec<String>,
    #[serde(default)]
    test: Vec<String>,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(rename = "readinessPath")]
    readiness_path: String,
    #[serde(default)]
    evidence: Vec<String>,
}

impl Recipe {
    fn from_value(raw: &Value) -> Option<Self> {
        let name = raw
            .get("name")
            .or_else(|| raw.get("appLabel"))
            .and_then(Value::as_str)?
            .trim()
            .to_owned();
        if name.is_empty() {
            return None;
        }
        let kind = raw
            .get("kind")
            .or_else(|| raw.get("appKind"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .trim()
            .to_owned();
        let start = raw
            .get("start")
            .or_else(|| raw.get("startCommand"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let port = raw
            .get("port")
            .or_else(|| raw.get("startPort"))
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            })
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let readiness_path = raw
            .get("readinessPath")
            .or_else(|| raw.get("readiness_path"))
            .and_then(Value::as_str)
            .filter(|value| value.starts_with('/'))
            .unwrap_or("/")
            .to_owned();
        Some(Self {
            name,
            kind,
            bootstrap: string_list(raw, &["bootstrap", "installCommands"]),
            build: string_list(raw, &["build", "buildCommands"]),
            test: string_list(raw, &["test", "testCommands"]),
            start,
            port,
            readiness_path,
            evidence: string_list(raw, &["evidence"]),
        })
    }
}

fn string_list(raw: &Value, keys: &[&str]) -> Vec<String> {
    for key in keys {
        let Some(value) = raw.get(*key) else {
            continue;
        };
        if let Some(text) = value.as_str() {
            let text = text.trim();
            if !text.is_empty() {
                return vec![text.to_owned()];
            }
        }
        if let Some(items) = value.as_array() {
            let values = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if !values.is_empty() {
                return values;
            }
        }
    }
    Vec::new()
}

fn manifest_path(root: &Path) -> PathBuf {
    root.join(".hermes").join("environment.json")
}

fn load_manifest(root: &Path) -> Option<Recipe> {
    let text = fs::read_to_string(manifest_path(root)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let raw = value.get("recipe").unwrap_or(&value);
    Recipe::from_value(raw)
}

fn save_manifest(root: &Path, recipe: &Recipe) -> Result<PathBuf, AppError> {
    let path = manifest_path(root);
    let parent = path
        .parent()
        .ok_or_else(|| AppError::InvalidInput("manifest path has no parent".to_owned()))?;
    fs::create_dir_all(parent)?;
    let payload = json!({
        "version": 1,
        "recipe": recipe,
        "updatedAt": Utc::now().to_rfc3339(),
    });
    let mut text = serde_json::to_string_pretty(&payload)
        .map_err(|error| AppError::Config(format!("verify manifest: {error}")))?;
    text.push('\n');
    fs::write(&path, text)?;
    Ok(path)
}

fn detect_recipe(root: &Path) -> Option<Recipe> {
    if let Some(recipe) = detect_node(root) {
        return Some(recipe);
    }
    detect_python(root)
        .or_else(|| detect_simple(root))
        .or_else(|| detect_java(root))
        .or_else(|| detect_make(root))
        .or_else(|| detect_compose(root))
}

fn detect_package_manager(root: &Path) -> Option<&'static str> {
    for (file, manager) in [
        ("pnpm-lock.yaml", "pnpm"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
        ("uv.lock", "uv"),
        ("poetry.lock", "poetry"),
        ("Pipfile.lock", "pipenv"),
    ] {
        if root.join(file).exists() {
            return Some(manager);
        }
    }
    None
}

fn detect_node(root: &Path) -> Option<Recipe> {
    let text = fs::read_to_string(root.join("package.json")).ok()?;
    let package: Value = serde_json::from_str(&text).ok()?;
    let scripts = package.get("scripts").and_then(Value::as_object);
    let mut deps = BTreeSet::new();
    for section in ["dependencies", "devDependencies"] {
        if let Some(values) = package.get(section).and_then(Value::as_object) {
            deps.extend(values.keys().cloned());
        }
    }
    let package_manager = detect_package_manager(root);
    let framework = [
        (["next"].as_slice(), "nextjs", "Next.js", Some(3000u16)),
        (
            ["@sveltejs/kit"].as_slice(),
            "sveltekit",
            "SvelteKit",
            Some(5173),
        ),
        (["astro"].as_slice(), "astro", "Astro", Some(4321)),
        (
            ["@remix-run/dev", "@remix-run/react"].as_slice(),
            "remix",
            "Remix",
            Some(3000),
        ),
        (
            ["react-scripts"].as_slice(),
            "cra",
            "Create React App",
            Some(3000),
        ),
        (["vite"].as_slice(), "vite", "Vite", Some(5173)),
    ]
    .into_iter()
    .find(|(names, _, _, _)| names.iter().any(|name| deps.contains(*name)))
    .map(|(_, kind, label, port)| (kind, label, port))
    .unwrap_or(("node", "Node.js app", None));
    let runner = |entry: &str| match package_manager {
        Some("pnpm") => format!("pnpm {entry}"),
        Some("bun") => format!("bun run {entry}"),
        Some("yarn") => format!("yarn {entry}"),
        _ => format!("npm run {entry}"),
    };
    let scripts = scripts.cloned().unwrap_or_default();
    let start_script = ["dev", "start"]
        .into_iter()
        .find(|name| scripts.contains_key(*name));
    let build = ["build", "typecheck"]
        .into_iter()
        .filter(|name| scripts.contains_key(*name))
        .map(runner)
        .collect::<Vec<_>>();
    let test = ["test", "check", "lint"]
        .into_iter()
        .filter(|name| scripts.contains_key(*name))
        .map(runner)
        .collect::<Vec<_>>();
    let bootstrap = match package_manager {
        Some("pnpm") => "pnpm install".to_owned(),
        Some("bun") => "bun install".to_owned(),
        Some("yarn") => "yarn install".to_owned(),
        _ => "npm install".to_owned(),
    };
    let mut evidence = vec!["Detected package.json".to_owned()];
    if let Some(manager) = package_manager {
        evidence.push(format!("Package manager: {manager}"));
    }
    evidence.push(format!(
        "Scripts: {}",
        scripts.keys().cloned().collect::<Vec<_>>().join(", ")
    ));
    let (kind, label, default_port) = framework;
    let start = start_script.map(runner);
    let port = start_script
        .and_then(|name| scripts.get(name).and_then(Value::as_str))
        .and_then(infer_port)
        .or(default_port);
    Some(Recipe {
        name: label.to_owned(),
        kind: kind.to_owned(),
        bootstrap: vec![bootstrap],
        build,
        test,
        start,
        port,
        readiness_path: "/".to_owned(),
        evidence,
    })
}

fn infer_port(command: &str) -> Option<u16> {
    let parts = command.split_whitespace().collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        if matches!(*part, "--port" | "-p") {
            if let Some(port) = parts.get(index + 1).and_then(|value| parse_port(value)) {
                return Some(port);
            }
        }
        if let Some(value) = part.strip_prefix("--port=") {
            if let Some(port) = parse_port(value) {
                return Some(port);
            }
        }
        if let Some(value) = part.strip_prefix("PORT=") {
            if let Some(port) = parse_port(value) {
                return Some(port);
            }
        }
    }
    None
}

fn parse_port(value: &str) -> Option<u16> {
    value
        .trim_matches(|character: char| !character.is_ascii_digit())
        .parse()
        .ok()
        .filter(|port| *port > 0)
}

fn detect_python(root: &Path) -> Option<Recipe> {
    let pyproject = fs::read_to_string(root.join("pyproject.toml")).ok();
    let requirements = fs::read_to_string(root.join("requirements.txt")).ok();
    let manage_py = root.join("manage.py").exists();
    if pyproject.is_none()
        && requirements.is_none()
        && !manage_py
        && !root.join("setup.py").exists()
    {
        return None;
    }
    let lower = format!(
        "{}\n{}",
        pyproject.as_deref().unwrap_or(""),
        requirements.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    let install = match detect_package_manager(root) {
        Some("uv") => "uv sync".to_owned(),
        Some("poetry") => "poetry install".to_owned(),
        Some("pipenv") => "pipenv install".to_owned(),
        _ if pyproject.is_some() && requirements.is_none() => "pip install -e .".to_owned(),
        _ => "pip install -r requirements.txt".to_owned(),
    };
    let pytest = if root.join("tests").is_dir() {
        vec!["pytest".to_owned()]
    } else {
        Vec::new()
    };
    if manage_py || lower.contains("django") {
        return Some(Recipe {
            name: "Django app".to_owned(),
            kind: "django".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: vec!["python manage.py test".to_owned()],
            start: Some("python manage.py runserver 0.0.0.0:8000".to_owned()),
            port: Some(8000),
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Django project".to_owned()],
        });
    }
    if lower.contains("fastapi") || lower.contains("uvicorn") {
        let module = if root.join("main.py").exists() {
            "main"
        } else if root.join("app.py").exists() {
            "app"
        } else {
            "main"
        };
        return Some(Recipe {
            name: "FastAPI app".to_owned(),
            kind: "fastapi".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: pytest,
            start: Some(format!("uvicorn {module}:app --host 0.0.0.0 --port 8000")),
            port: Some(8000),
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected FastAPI/Uvicorn dependency".to_owned()],
        });
    }
    if lower.contains("flask") {
        let module = if root.join("app.py").exists() {
            "app.py"
        } else {
            "main.py"
        };
        return Some(Recipe {
            name: "Flask app".to_owned(),
            kind: "flask".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: pytest,
            start: Some(format!(
                "flask --app {module} run --host 0.0.0.0 --port 5000"
            )),
            port: Some(5000),
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Flask dependency".to_owned()],
        });
    }
    Some(Recipe {
        name: "Python project".to_owned(),
        kind: "python".to_owned(),
        bootstrap: vec![install],
        build: Vec::new(),
        test: if pytest.is_empty() {
            vec!["python -m unittest discover".to_owned()]
        } else {
            pytest
        },
        start: None,
        port: None,
        readiness_path: "/".to_owned(),
        evidence: vec!["Detected Python project".to_owned()],
    })
}

fn detect_simple(root: &Path) -> Option<Recipe> {
    if root.join("go.mod").exists() {
        return Some(Recipe {
            name: "Go project".to_owned(),
            kind: "go".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["go build ./...".to_owned()],
            test: vec!["go test ./...".to_owned()],
            start: if root.join("main.go").exists() {
                Some("go run .".to_owned())
            } else {
                None
            },
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected go.mod".to_owned()],
        });
    }
    if root.join("Cargo.toml").exists() {
        return Some(Recipe {
            name: "Rust project".to_owned(),
            kind: "rust".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["cargo build".to_owned()],
            test: vec!["cargo test".to_owned()],
            start: if root.join("src").join("main.rs").exists() {
                Some("cargo run".to_owned())
            } else {
                None
            },
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Cargo.toml".to_owned()],
        });
    }
    None
}

fn detect_java(root: &Path) -> Option<Recipe> {
    if root.join("pom.xml").exists() {
        return Some(Recipe {
            name: "Maven project".to_owned(),
            kind: "maven".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["mvn package".to_owned()],
            test: vec!["mvn test".to_owned()],
            start: None,
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected pom.xml".to_owned()],
        });
    }
    if root.join("build.gradle").exists() || root.join("build.gradle.kts").exists() {
        let gradle = if root.join("gradlew").exists() {
            "./gradlew"
        } else {
            "gradle"
        };
        return Some(Recipe {
            name: "Gradle project".to_owned(),
            kind: "gradle".to_owned(),
            bootstrap: Vec::new(),
            build: vec![format!("{gradle} build")],
            test: vec![format!("{gradle} test")],
            start: None,
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Gradle build file".to_owned()],
        });
    }
    None
}

fn detect_make(root: &Path) -> Option<Recipe> {
    let text = fs::read_to_string(root.join("Makefile")).ok()?;
    let targets = parse_make_targets(&text);
    let pick = |names: &[&str]| {
        names
            .iter()
            .find(|name| targets.iter().any(|target| target == *name))
            .map(|name| vec![format!("make {name}")])
            .unwrap_or_default()
    };
    Some(Recipe {
        name: "Makefile-driven project".to_owned(),
        kind: "make".to_owned(),
        bootstrap: pick(&["install", "setup", "bootstrap"]),
        build: pick(&["build", "compile"]),
        test: pick(&["test", "check"]),
        start: pick(&["run", "start", "serve", "dev"]).into_iter().next(),
        port: None,
        readiness_path: "/".to_owned(),
        evidence: vec![format!("Targets: {}", targets.join(", "))],
    })
}

fn parse_make_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in text.lines() {
        if line.starts_with('\t') || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
        {
            continue;
        }
        targets.push(name.to_owned());
    }
    targets
}

fn detect_compose(root: &Path) -> Option<Recipe> {
    for name in [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ] {
        if root.join(name).exists() {
            return Some(Recipe {
                name: "docker-compose project".to_owned(),
                kind: "compose".to_owned(),
                bootstrap: Vec::new(),
                build: vec!["docker compose build".to_owned()],
                test: Vec::new(),
                start: Some("docker compose up".to_owned()),
                port: None,
                readiness_path: "/".to_owned(),
                evidence: vec![format!("Detected {name}")],
            });
        }
    }
    None
}

struct PhaseOutcome {
    phase: &'static str,
    command: String,
    exit_code: Option<i32>,
    duration: f64,
    output: String,
    timed_out: bool,
}

impl PhaseOutcome {
    fn ok(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out
    }
}

struct ReadinessOutcome {
    url: String,
    ready: bool,
    status_code: Option<u16>,
    duration: f64,
    error: Option<String>,
    output: String,
}

pub fn verify(args: VerifyArgs) -> Result<String, AppError> {
    if args.timeout <= 0.0 {
        return Err(AppError::InvalidInput(
            "--timeout must be greater than zero".to_owned(),
        ));
    }
    if args.ready_timeout < 0.0 {
        return Err(AppError::InvalidInput(
            "--ready-timeout must be zero or greater".to_owned(),
        ));
    }
    if args.port == Some(0) {
        return Err(AppError::InvalidInput(
            "--port must be between 1 and 65535".to_owned(),
        ));
    }
    let requested = args.path.unwrap_or_else(|| PathBuf::from("."));
    let root = fs::canonicalize(&requested).map_err(|error| {
        AppError::InvalidInput(format!(
            "error: not a directory: {}: {error}",
            requested.display()
        ))
    })?;
    if !root.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "error: not a directory: {}",
            root.display()
        )));
    }
    let manifest = load_manifest(&root);
    let (mut recipe, source) = match manifest {
        Some(recipe) => (recipe, "manifest"),
        None => match detect_recipe(&root) {
            Some(recipe) => (recipe, "detected"),
            None => {
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "ok": false,
                            "error": "no-recipe",
                            "root": root.display().to_string(),
                        }))
                        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"no-recipe\"}".to_owned())
                    );
                }
                return Err(AppError::InvalidInput(format!(
                    "No recognizable project found at {}.\nCreate {} to define a recipe manually.",
                    root.display(),
                    manifest_path(&root).display()
                )));
            }
        },
    };
    if let Some(port) = args.port {
        recipe.port = Some(port);
    }
    let mut preamble = String::new();
    if args.save {
        let path = save_manifest(&root, &recipe)?;
        if !args.json {
            preamble.push_str(&format!("Saved manifest: {}\n", path.display()));
        }
    }
    if args.detect_only {
        let payload = json!({"source": source, "recipe": recipe});
        let text = if args.json {
            serde_json::to_string(&payload)
        } else {
            serde_json::to_string_pretty(&payload)
        }
        .map_err(|error| AppError::Config(format!("verify recipe: {error}")))?;
        return Ok(preamble + &text + "\n");
    }

    let selected = |phase: VerifyPhaseArg| args.phase.is_empty() || args.phase.contains(&phase);
    let mut phases: Vec<PhaseOutcome> = Vec::new();
    let mut readiness: Option<ReadinessOutcome> = None;
    let mut failed = false;

    if recipe.kind == "compose"
        && (selected(VerifyPhaseArg::Build)
            || (selected(VerifyPhaseArg::Start) && !args.skip_start))
    {
        return Err(AppError::InvalidInput(
            "verify for docker-compose recipes is unavailable: the live-container safety probe (`docker compose ps`) is not ported, so no build or start command was run".to_owned(),
        ));
    }

    for (phase, command) in [
        (VerifyPhaseArg::Bootstrap, recipe.bootstrap.clone()),
        (VerifyPhaseArg::Build, recipe.build.clone()),
        (VerifyPhaseArg::Test, recipe.test.clone()),
    ] {
        if !selected(phase) {
            continue;
        }
        for command in command {
            let outcome = run_phase(&root, phase_name(phase), &command, args.timeout)?;
            let ok = outcome.ok();
            phases.push(outcome);
            if !ok {
                failed = true;
                break;
            }
        }
        if failed {
            break;
        }
    }

    if !failed
        && !args.skip_start
        && selected(VerifyPhaseArg::Start)
        && recipe.start.is_some()
        && phases.iter().all(PhaseOutcome::ok)
    {
        let outcome = run_start(
            &root,
            recipe.start.as_deref().unwrap_or_default(),
            recipe.port.unwrap_or(8000),
            &recipe.readiness_path,
            args.ready_timeout,
        )?;
        failed = !outcome.ready;
        readiness = Some(outcome);
    }

    let ok = !failed
        && phases.iter().all(PhaseOutcome::ok)
        && readiness.as_ref().map(|r| r.ready).unwrap_or(true);
    let report = render_verify(&recipe, source, &phases, readiness.as_ref());
    if args.json {
        let payload = json!({
            "recipe": recipe.name,
            "ok": ok,
            "source": source,
            "phases": phases.iter().map(|phase| json!({
                "phase": phase.phase,
                "command": phase.command,
                "exitCode": phase.exit_code,
                "duration": round3(phase.duration),
                "ok": phase.ok(),
                "timedOut": phase.timed_out,
                "outputTail": phase.output,
            })).collect::<Vec<_>>(),
            "readiness": readiness.as_ref().map(|readiness| json!({
                "url": readiness.url,
                "ready": readiness.ready,
                "statusCode": readiness.status_code,
                "duration": round3(readiness.duration),
                "error": readiness.error,
                "outputTail": readiness.output,
            })),
        });
        println!(
            "{}",
            serde_json::to_string(&payload)
                .map_err(|error| AppError::Config(format!("verify result: {error}")))?
        );
    } else {
        print!("{preamble}{report}");
    }
    if ok {
        Ok(String::new())
    } else {
        Err(AppError::InvalidInput("verify failed".to_owned()))
    }
}

fn phase_name(phase: VerifyPhaseArg) -> &'static str {
    match phase {
        VerifyPhaseArg::Bootstrap => "bootstrap",
        VerifyPhaseArg::Build => "build",
        VerifyPhaseArg::Test => "test",
        VerifyPhaseArg::Start => "start",
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn render_verify(
    recipe: &Recipe,
    source: &str,
    phases: &[PhaseOutcome],
    readiness: Option<&ReadinessOutcome>,
) -> String {
    let mut output = format!(
        "Recipe: {} ({}) — source: {source}\n\n",
        recipe.name, recipe.kind
    );
    if phases.is_empty() {
        output.push_str("  (no phases executed)\n");
    } else {
        let width = phases
            .iter()
            .map(|phase| phase.phase.len())
            .max()
            .unwrap_or(5);
        for phase in phases {
            let status = if phase.ok() {
                "PASS"
            } else if phase.timed_out {
                "TIMEOUT"
            } else {
                "FAIL"
            };
            output.push_str(&format!(
                "  {:width$}  {status:<7}  {:6.1}s  {}\n",
                phase.phase,
                phase.duration,
                phase.command,
                width = width
            ));
        }
    }
    if let Some(readiness) = readiness {
        let width = phases
            .iter()
            .map(|phase| phase.phase.len())
            .max()
            .unwrap_or(5)
            .max(5);
        output.push_str(&format!(
            "  {:width$}  {:<7}  {:6.1}s  {}\n",
            "start",
            if readiness.ready { "PASS" } else { "FAIL" },
            readiness.duration,
            recipe.start.as_deref().unwrap_or(""),
            width = width
        ));
        output.push_str(&format!(
            "\nReadiness: {} -> {}\n",
            readiness.url,
            readiness_status(readiness)
        ));
    }
    output.push_str(&format!(
        "\nResult: {}\n",
        if result_ok(phases, readiness) {
            "OK"
        } else {
            "FAILED"
        }
    ));
    for phase in phases.iter().filter(|phase| !phase.ok()) {
        output.push_str(&format!(
            "\n--- output tail: {} ({}) ---\n{}\n",
            phase.phase,
            phase.command,
            phase.output.trim_end()
        ));
    }
    if let Some(readiness) = readiness {
        if !readiness.ready && !readiness.output.is_empty() {
            output.push_str(&format!(
                "\n--- output tail: start ---\n{}\n",
                readiness.output.trim_end()
            ));
        }
    }
    output
}

fn result_ok(phases: &[PhaseOutcome], readiness: Option<&ReadinessOutcome>) -> bool {
    phases.iter().all(PhaseOutcome::ok)
        && readiness.map(|readiness| readiness.ready).unwrap_or(true)
}

fn readiness_status(readiness: &ReadinessOutcome) -> String {
    if readiness.ready {
        format!(
            "ready (HTTP {})",
            readiness
                .status_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "response".to_owned())
        )
    } else {
        format!(
            "not ready ({})",
            readiness.error.as_deref().unwrap_or("timeout")
        )
    }
}

fn run_phase(
    root: &Path,
    phase: &'static str,
    command: &str,
    timeout: f64,
) -> Result<PhaseOutcome, AppError> {
    let started = Instant::now();
    let log = temporary_log()?;
    let log_path = log.path().to_path_buf();
    let mut child = spawn_shell(command, root, &log)?;
    let deadline = started + Duration::from_secs_f64(timeout);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = log_path.as_path();
                return Err(AppError::Io(error));
            }
        }
        if Instant::now() >= deadline {
            kill_tree(&mut child);
            timed_out = true;
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let duration = started.elapsed().as_secs_f64();
    let output = read_log(&log_path);
    drop(log);
    let _ = fs::remove_file(&log_path);
    Ok(PhaseOutcome {
        phase,
        command: command.to_owned(),
        exit_code: status.and_then(|status| status.code()),
        duration,
        output: tail_chars(&output, 2000),
        timed_out,
    })
}

fn run_start(
    root: &Path,
    command: &str,
    port: u16,
    readiness_path: &str,
    ready_timeout: f64,
) -> Result<ReadinessOutcome, AppError> {
    let started = Instant::now();
    let log = temporary_log()?;
    let log_path = log.path().to_path_buf();
    let mut child = spawn_shell(command, root, &log)?;
    let (ready, status_code, error) =
        poll_readiness(port, readiness_path, Duration::from_secs_f64(ready_timeout));
    kill_tree(&mut child);
    let output = read_log(&log_path);
    drop(log);
    let _ = fs::remove_file(&log_path);
    Ok(ReadinessOutcome {
        url: format!("http://127.0.0.1:{port}{readiness_path}"),
        ready,
        status_code,
        duration: started.elapsed().as_secs_f64(),
        error,
        output: tail_chars(&output, 2000),
    })
}

struct LogFile {
    path: PathBuf,
}

impl LogFile {
    fn path(&self) -> &Path {
        &self.path
    }
}

fn temporary_log() -> Result<LogFile, AppError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path =
        std::env::temp_dir().join(format!("hermes-verify-{}-{nanos}.log", std::process::id()));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    drop(file);
    Ok(LogFile { path })
}

fn spawn_shell(command: &str, root: &Path, log: &LogFile) -> Result<std::process::Child, AppError> {
    let output = fs::OpenOptions::new().append(true).open(log.path())?;
    let mut process = if cfg!(windows) {
        let mut process = Command::new("cmd");
        process.arg("/C").arg(format!("{command} 2>&1"));
        process
    } else {
        let mut process = Command::new("sh");
        process.arg("-c").arg(format!("{command} 2>&1"));
        process
    };
    process
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output))
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    process.spawn().map_err(AppError::Io)
}

fn kill_tree(child: &mut std::process::Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(format!("-{pid}"))
            .status();
        for _ in 0..100 {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn poll_readiness(port: u16, path: &str, timeout: Duration) -> (bool, Option<u16>, Option<String>) {
    let deadline = Instant::now() + timeout;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut last_error = None;
    loop {
        if Instant::now() >= deadline {
            return (false, None, last_error);
        }
        let attempt = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1));
        let error = match attempt {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let request = format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                if stream.write_all(request.as_bytes()).is_ok() {
                    use std::io::BufRead;
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() {
                        if let Some(status) = line
                            .split_whitespace()
                            .nth(1)
                            .and_then(|code| code.parse::<u16>().ok())
                        {
                            return (true, Some(status), None);
                        }
                    }
                }
                "server accepted the connection but returned no HTTP status".to_owned()
            }
            Err(error) => error.to_string(),
        };
        last_error = Some(error);
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    text.chars().skip(count - limit).collect()
}

// ── Shared helpers ──────────────────────────────────────────────────────────

fn configured_model(config_value: &serde_yaml::Value) -> String {
    match config_value.get("model") {
        Some(serde_yaml::Value::String(model)) => model.clone(),
        Some(serde_yaml::Value::Mapping(mapping)) => mapping
            .get(&serde_yaml::Value::String("default".into()))
            .or_else(|| mapping.get(&serde_yaml::Value::String("model".into())))
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}
