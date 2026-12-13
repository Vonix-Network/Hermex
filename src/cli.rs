use crate::agent::{Agent, AgentToolOptions};
use crate::config;
use crate::error::AppError;
use crate::gateway::{GatewayConfig, GatewayProviderConfig, GatewayServer};
use crate::home::{validate_profile_name, ProfileHome};
use crate::mcp;
use crate::operations;
use crate::persistence::SessionStore;
use crate::plugins;
use crate::provider;
use crate::tools;
use clap::{Args, Parser, Subcommand, ValueEnum};
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod cron;
mod logs;
mod memory;
mod models;
mod skills;

pub use cron::CronArgs;
pub use logs::LogsArgs;
pub use memory::MemoryArgs;
pub use models::{ModelArgs, ModelsArgs};
pub use skills::SkillsArgs;

#[derive(Debug, Parser)]
#[command(
    name = "hermes",
    version = "1.0.3",
    about = "Hermes Agent - AI assistant with tool-calling capabilities"
)]
pub struct Cli {
    #[arg(short = 'p', long = "profile", global = true)]
    pub profile: Option<String>,
    #[arg(long = "ignore-user-config", global = true)]
    pub ignore_user_config: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Chat(ChatArgs),
    Config(ConfigArgs),
    Profile(ProfileArgs),
    Sessions(SessionsArgs),
    Gateway(GatewayArgs),
    Tools(ToolsArgs),
    Project(ProjectArgs),
    Mcp(McpArgs),
    Plugins(PluginsArgs),
    Setup(SetupArgs),
    Update(UpdateArgs),
    Pm(PmArgs),
    Doctor(DoctorArgs),
    Status,
    /// Cron job management
    Cron(CronArgs),
    /// Manage the built-in memory store
    Memory(MemoryArgs),
    /// Search, install, configure, and manage skills
    Skills(SkillsArgs),
    /// List configured provider/model routes
    Models(ModelsArgs),
    /// Show or set the default model and provider
    Model(ModelArgs),
    /// View and filter Hermes log files
    Logs(LogsArgs),
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    #[arg(value_enum)]
    pub section: Option<SetupSectionArg>,
    #[arg(long)]
    pub non_interactive: bool,
    #[arg(long)]
    pub reset: bool,
    #[arg(long)]
    pub reconfigure: bool,
    #[arg(long)]
    pub quick: bool,
    #[arg(long)]
    pub portal: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SetupSectionArg {
    Model,
    Tts,
    Terminal,
    Gateway,
    Tools,
    Telemetry,
    Agent,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[arg(long)]
    pub gateway: bool,
    #[arg(long)]
    pub check: bool,
    #[arg(long)]
    pub plan: bool,
    #[arg(long = "list-venv-holders")]
    pub list_venv_holders: bool,
    #[arg(long = "no-backup")]
    pub no_backup: bool,
    #[arg(long)]
    pub backup: bool,
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[arg(long = "keep-stash")]
    pub keep_stash: bool,
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(long = "switch-branch")]
    pub switch_branch: bool,
    #[arg(long)]
    pub force: bool,
    #[arg(long = "force-venv")]
    pub force_venv: bool,
    #[arg(long = "set-channel", value_parser = parse_channel)]
    pub set_channel: Option<String>,
    #[arg(long = "install-id")]
    pub install_id: bool,
    #[arg(long, value_parser = parse_channel)]
    pub channel: Option<String>,
    #[arg(long = "no-gateway-restart")]
    pub no_gateway_restart: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    #[arg(long)]
    pub fix: bool,
    #[arg(long)]
    pub live: bool,
    #[arg(long)]
    pub ack: Option<String>,
}

#[derive(Debug, Args)]
pub struct PmArgs {
    #[command(subcommand)]
    pub command: PmCommand,
}

#[derive(Debug, Subcommand)]
pub enum PmCommand {
    Lock(PmLockArgs),
    Install(PmInstallArgs),
    Env {
        names: Vec<String>,
    },
    Doctor {
        #[arg(long)]
        repair: bool,
    },
    Repair,
    Environment(PmEnvironmentArgs),
    Gc,
    Bundle(PmBundleArgs),
    Status,
    Update(PmUpdateArgs),
}

#[derive(Debug, Args)]
pub struct PmLockArgs {
    #[arg(long)]
    pub bump: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Args)]
pub struct PmInstallArgs {
    pub names: Vec<String>,
    #[arg(long = "extra")]
    pub extra: Vec<String>,
    #[arg(long = "without")]
    pub without: Vec<String>,
    #[arg(long = "tools-only")]
    pub tools_only: bool,
    #[arg(long = "trust-recorded")]
    pub trust_recorded: bool,
    #[arg(long = "test-environment", num_args = 0..=1, default_missing_value = "")]
    pub test_environment: Option<String>,
    #[arg(long)]
    pub target: Option<String>,
}

#[derive(Debug, Args)]
pub struct PmEnvironmentArgs {
    pub name: String,
    #[arg(long = "extra")]
    pub extra: Vec<String>,
    #[arg(long = "requirement")]
    pub requirement: Vec<String>,
}

#[derive(Debug, Args)]
pub struct PmBundleArgs {
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    #[arg(long)]
    pub cache: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct PmUpdateArgs {
    pub names: Vec<String>,
    #[arg(long)]
    pub check: bool,
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long = "skip-target")]
    pub skip_target: Vec<String>,
    #[arg(long)]
    pub uv: bool,
    #[arg(long)]
    pub pnpm: bool,
    #[arg(long)]
    pub termux: bool,
}

#[derive(Debug, Args)]
pub struct ToolsArgs {
    #[command(subcommand)]
    pub command: ToolsCommand,
}

#[derive(Debug, Subcommand)]
pub enum ToolsCommand {
    /// List the dispatchable production registry and its explicit schemas.
    List,
    /// Dispatch one bounded tool call through the production runtime.
    Call {
        tool: String,
        #[arg(long, default_value = "{}")]
        arguments: String,
        #[arg(long, value_enum, default_value_t = ToolScopeArg::Local)]
        scope: ToolScopeArg,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
}

#[derive(Debug, Args)]
pub struct ProjectArgs {
    #[command(subcommand)]
    pub command: Option<ProjectCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// List active projects in the selected profile.
    List,
    /// Create a project, optionally anchored to a folder or repository.
    Create {
        name: String,
        #[arg(long)]
        path: Option<String>,
    },
    /// Show one project by slug, name, or id.
    Show { name: String },
    /// Switch the selected profile's active project.
    Switch { name: String },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ToolScopeArg {
    Local,
    Hosted,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpCommand,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Validate and register configured MCP servers, then print a declarative plan.
    Status {
        /// Explicitly enable a registered server for this plan; nothing is enabled by default.
        #[arg(long = "enable")]
        enable: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct PluginsArgs {
    #[command(subcommand)]
    pub command: PluginsCommand,
}

#[derive(Debug, Subcommand)]
pub enum PluginsCommand {
    /// Validate and register one bounded plugin manifest, then print a declarative plan.
    Inspect {
        manifest: PathBuf,
        #[arg(long, value_enum, default_value_t = PluginScopeArg::User)]
        scope: PluginScopeArg,
        /// Explicitly enable a registered plugin for this plan; nothing is enabled by default.
        #[arg(long = "enable")]
        enable: Vec<String>,
        /// Grant one declared capability as <plugin>:<capability>.
        #[arg(long = "grant")]
        grant: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PluginScopeArg {
    Bundled,
    User,
    Project,
}

#[derive(Debug, Args)]
pub struct ChatArgs {
    #[arg(short = 'q', long = "query", conflicts_with = "query_file")]
    pub query: Option<String>,
    #[arg(long = "query-file", conflicts_with = "query")]
    pub query_file: Option<String>,
    #[arg(long)]
    pub oneshot: bool,
    #[arg(short = 'Q', long)]
    pub quiet: bool,
    #[arg(short = 'm', long)]
    pub model: Option<String>,
    #[arg(long)]
    pub provider: Option<String>,
    #[arg(long)]
    pub base_url: Option<String>,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,
    #[arg(long)]
    pub resume: Option<String>,
    /// Enable the bounded tool-call loop for dispatchable port_probe tools.
    #[arg(long)]
    pub tools: bool,
    /// Maximum provider tool-call rounds when --tools is enabled.
    #[arg(long, requires = "tools")]
    pub max_tool_rounds: Option<u32>,
    /// Maximum total tool calls in one turn when --tools is enabled.
    #[arg(long, requires = "tools")]
    pub max_tool_calls: Option<u32>,
    /// Tool scope for the bounded loop when --tools is enabled.
    #[arg(long, value_enum, requires = "tools")]
    pub tool_scope: Option<ToolScopeArg>,
    /// Per-call tool timeout in milliseconds when --tools is enabled.
    #[arg(long, requires = "tools")]
    pub tool_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum OutputFormat {
    Text,
    StreamJson,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    Show,
    Get { key: String },
    Set { key: String, value: String },
    Unset { key: String },
    Path,
    EnvPath,
    Check,
    Edit,
    Migrate,
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    #[command(subcommand)]
    pub command: Option<ProfileCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    List,
    Use { name: String },
    Create { name: String },
    Show,
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
}

#[derive(Debug, Args)]
pub struct GatewayArgs {
    /// Explicit local address and port. The gateway never chooses a public default.
    #[arg(long)]
    pub bind: SocketAddr,
    /// Explicit private Unix control socket path. Windows named-pipe transport is outside this candidate.
    #[arg(long)]
    pub control_socket: std::path::PathBuf,
    /// Explicit readiness/discovery JSON path.
    #[arg(long)]
    pub readiness: std::path::PathBuf,
    /// Explicit discovery pointer path; defaults beside --control-socket.
    #[arg(long)]
    pub control_pointer: Option<std::path::PathBuf>,
    /// Reserved for a protected handoff; this candidate rejects it rather than exposing a bearer credential.
    #[arg(long)]
    pub issue_ticket: bool,
    /// Stable instance identity included in gateway contract responses.
    #[arg(long, default_value = "gateway-foundation")]
    pub instance_id: String,
    /// Explicit loopback OpenAI-compatible base URL for gateway-owned provider turns.
    /// Requires --provider-model. No public, TLS, or credential-bearing endpoint is accepted.
    #[arg(long, requires = "provider_model")]
    pub provider_base_url: Option<String>,
    /// Provider model owned by the gateway route. Requires --provider-base-url.
    #[arg(long, requires = "provider_base_url")]
    pub provider_model: Option<String>,
    /// Per provider HTTP operation timeout in milliseconds.
    #[arg(long, default_value_t = 5000, requires = "provider_base_url")]
    pub provider_timeout_ms: u64,
    /// Whole gateway provider turn deadline in milliseconds.
    #[arg(long, default_value_t = 60000, requires = "provider_base_url")]
    pub turn_timeout_ms: u64,
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Path,
}

fn parse_channel(value: &str) -> Result<String, String> {
    let valid = !value.is_empty()
        && value.len() <= 32
        && !value.starts_with('-')
        && !value.ends_with('-')
        && !value.contains("--")
        && value.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
        && !matches!(
            value,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        );
    valid
        .then(|| value.to_owned())
        .ok_or_else(|| "Invalid channel name".to_owned())
}

fn setup_section_name(section: Option<SetupSectionArg>) -> Option<&'static str> {
    section.map(|section| match section {
        SetupSectionArg::Model => "model",
        SetupSectionArg::Tts => "tts",
        SetupSectionArg::Terminal => "terminal",
        SetupSectionArg::Gateway => "gateway",
        SetupSectionArg::Tools => "tools",
        SetupSectionArg::Telemetry => "telemetry",
        SetupSectionArg::Agent => "agent",
    })
}
pub fn parse<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Cli::try_parse_from(args)
}

pub fn execute(cli: Cli) -> Result<String, AppError> {
    let home = ProfileHome::resolve(cli.profile.as_deref())?;
    // Resolve once, then establish the selected profile's private tree before any command reads
    // or writes config, state, profile metadata, or gateway paths.
    home.ensure()?;
    // Upstream exports the flag as HERMES_IGNORE_USER_CONFIG=1 and its
    // loaders honour that variable too (`config_backend.user_config_ignored`).
    let ignore_user_config = cli.ignore_user_config
        || std::env::var("HERMES_IGNORE_USER_CONFIG").is_ok_and(|value| value == "1");
    match cli.command {
        None => Ok(help_text()),
        Some(Command::Config(args)) => config_command(&home, ignore_user_config, args.command),
        Some(Command::Profile(args)) => profile_command(&home, ignore_user_config, args.command),
        Some(Command::Sessions(args)) => sessions_command(&home, args.command),
        Some(Command::Gateway(args)) => gateway_command(&home, args),
        Some(Command::Tools(args)) => tools_command(&home, args),
        Some(Command::Project(args)) => project_command(&home, args),
        Some(Command::Mcp(args)) => mcp_command(&home, ignore_user_config, args),
        Some(Command::Plugins(args)) => plugins_command(args),
        Some(Command::Setup(args)) => setup_command(&home, ignore_user_config, args),
        Some(Command::Update(args)) => update_command(&home, ignore_user_config, args),
        Some(Command::Pm(args)) => pm_command(&home, ignore_user_config, args),
        Some(Command::Doctor(args)) => doctor_command(&home, ignore_user_config, args),
        Some(Command::Status) => status(&home, ignore_user_config),
        Some(Command::Chat(args)) => chat(&home, ignore_user_config, args),
        Some(Command::Cron(args)) => cron::cron_command(&home, args),
        Some(Command::Memory(args)) => memory::memory_command(&home, args),
        Some(Command::Skills(args)) => skills::skills_command(&home, args),
        Some(Command::Models(args)) => models::models_command(&home, ignore_user_config, args),
        Some(Command::Model(args)) => models::model_command(&home, ignore_user_config, args),
        Some(Command::Logs(args)) => logs::logs_command(&home, args),
    }
}

/// Upstream `ConfigIgnoredError` refusal: a run that ignores user config
/// serves built-in defaults, so a settings-changing command is refused
/// instead of editing a view that is not the file.
fn config_ignored_error() -> AppError {
    AppError::InvalidInput(
        "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): \
         start Hermes without it to change settings"
            .to_owned(),
    )
}

fn setup_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: SetupArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    if !args.non_interactive {
        return Err(operations::unsupported_effect("interactive setup"));
    }
    if args.reset || args.reconfigure || args.quick || args.portal {
        return Err(operations::unsupported_effect(
            "setup configuration changes",
        ));
    }
    operations::setup_preflight(home, setup_section_name(args.section), ignore_user_config)
}

fn update_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: UpdateArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    if args.list_venv_holders {
        return Err(operations::unsupported_effect(
            "venv-holder process inspection",
        ));
    }
    if args.install_id {
        return Err(operations::unsupported_effect("install identity discovery"));
    }
    if args.gateway
        || args.no_backup
        || args.backup
        || args.yes
        || args.keep_stash
        || args.switch_branch
        || args.force
        || args.force_venv
        || args.set_channel.is_some()
        || args.no_gateway_restart
    {
        return Err(operations::unsupported_effect("live update"));
    }
    if !args.check && !args.plan {
        return Err(operations::unsupported_effect("live update"));
    }
    let mode = if args.plan { "plan" } else { "check" };
    operations::update_preflight(
        home,
        mode,
        args.branch.as_deref(),
        args.channel.as_deref(),
        ignore_user_config,
    )
}

fn doctor_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: DoctorArgs,
) -> Result<String, AppError> {
    if args.fix {
        return Err(operations::unsupported_effect("doctor repair"));
    }
    if args.live {
        return Err(operations::unsupported_effect("doctor live probes"));
    }
    if args.ack.is_some() {
        return Err(operations::unsupported_effect(
            "doctor advisory acknowledgement",
        ));
    }
    operations::doctor_preflight(home, ignore_user_config)
}

fn pm_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: PmArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    match args.command {
        PmCommand::Doctor { repair: false } => {
            operations::pm_preflight(home, "doctor", ignore_user_config)
        }
        PmCommand::Status => operations::pm_preflight(home, "status", ignore_user_config),
        PmCommand::Doctor { repair: true } => {
            Err(operations::unsupported_effect("pm doctor repair"))
        }
        PmCommand::Bundle(_) => Err(operations::unsupported_effect("package bundle staging")),
        PmCommand::Lock(_)
        | PmCommand::Install(_)
        | PmCommand::Env { .. }
        | PmCommand::Repair
        | PmCommand::Environment(_)
        | PmCommand::Gc
        | PmCommand::Update(_) => Err(operations::unsupported_effect("package-manager operation")),
    }
}

fn gateway_command(home: &ProfileHome, args: GatewayArgs) -> Result<String, AppError> {
    if args.issue_ticket {
        return Err(AppError::InvalidInput(
            "--issue-ticket is unavailable: this candidate has no protected credential handoff; no ticket was issued".to_owned(),
        ));
    }
    home.ensure()?;
    let control_pointer = args.control_pointer.unwrap_or_else(|| {
        args.control_socket
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("gateway.sock.path")
    });
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::Gateway(format!("runtime initialization failed: {error}")))?;
    runtime.block_on(async move {
        let server = GatewayServer::new(GatewayConfig {
            bind_addr: args.bind,
            instance_id: args.instance_id,
            profile_id: home.name.clone(),
            profile_home: home.home.clone(),
            control_socket_path: args.control_socket,
            control_pointer_path: control_pointer,
            readiness_path: args.readiness,
            provider: args
                .provider_base_url
                .zip(args.provider_model)
                .map(|(base_url, model)| {
                    GatewayProviderConfig::new(base_url, model).with_timeouts(
                        Duration::from_millis(args.provider_timeout_ms),
                        Duration::from_millis(args.turn_timeout_ms),
                    )
                }),
        });
        let gateway = server
            .bind()
            .await
            .map_err(|error| AppError::Gateway(error.to_string()))?;
        gateway
            .run()
            .await
            .map_err(|error| AppError::Gateway(error.to_string()))
    })?;
    Ok(String::new())
}

fn config_command(
    home: &ProfileHome,
    ignore: bool,
    command: Option<ConfigCommand>,
) -> Result<String, AppError> {
    match command.unwrap_or(ConfigCommand::Show) {
        ConfigCommand::Path => Ok(format!("{}\n", home.config_path().display())),
        ConfigCommand::EnvPath => Ok(format!("{}\n", home.env_path().display())),
        ConfigCommand::Show => {
            let value = config::load(home, ignore)?;
            serde_yaml::to_string(&value).map_err(|error| AppError::Config(error.to_string()))
        }
        ConfigCommand::Get { key } => {
            let loaded = config::load(home, ignore)?;
            let value = config::get(&loaded, &key).ok_or_else(|| {
                AppError::InvalidInput(format!("configuration key {key:?} is not set"))
            })?;
            Ok(format!("{}\n", config::scalar_text(value)))
        }
        ConfigCommand::Check => operations::config_check_report(home, ignore),
        ConfigCommand::Edit => {
            if ignore {
                return Err(config_ignored_error());
            }
            Err(operations::unsupported_effect("config edit"))
        }
        ConfigCommand::Migrate => {
            if ignore {
                return Err(config_ignored_error());
            }
            Err(operations::unsupported_effect("config migration"))
        }
        ConfigCommand::Set { key, value } => {
            if ignore {
                return Err(config_ignored_error());
            }
            home.ensure()?;
            config::set(home, &key, &value)?;
            Ok(format!("set {key}\n"))
        }
        ConfigCommand::Unset { key } => {
            if ignore {
                return Err(config_ignored_error());
            }
            Ok(format!(
                "{}\n",
                if config::unset(home, &key)? {
                    "unset"
                } else {
                    "not set"
                }
            ))
        }
    }
}

fn profile_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    command: Option<ProfileCommand>,
) -> Result<String, AppError> {
    // Creating a profile writes its config; selecting one writes the
    // active-profile marker. Both change settings, so an ignored run
    // (which upstream never lets through for `profile`) refuses them.
    if ignore_user_config
        && matches!(
            command,
            Some(ProfileCommand::Create { .. } | ProfileCommand::Use { .. })
        )
    {
        return Err(config_ignored_error());
    }
    match command.unwrap_or(ProfileCommand::Show) {
        ProfileCommand::Show => Ok(format!(
            "name: {}\nhome: {}\nroot: {}\n",
            home.name,
            home.home.display(),
            home.root.display()
        )),
        ProfileCommand::Create { name } => {
            validate_profile_name(&name)?;
            let target = ProfileHome {
                root: home.root.clone(),
                home: if name == "default" {
                    home.root.clone()
                } else {
                    home.root.join("profiles").join(&name)
                },
                name,
            };
            if let Ok(metadata) = fs::symlink_metadata(&target.home) {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(AppError::InvalidInput(format!(
                        "profile {:?} is not a private directory",
                        target.name
                    )));
                }
            }
            if target.home.is_dir() && fs::read_dir(&target.home)?.next().is_some() {
                return Err(AppError::InvalidInput(format!(
                    "profile {:?} already exists",
                    target.name
                )));
            }
            target.ensure()?;
            config::atomic_write(&target.config_path(), &config::default_config())?;
            Ok(format!("created {}\n", target.name))
        }
        ProfileCommand::Use { name } => {
            validate_profile_name(&name)?;
            let target = ProfileHome {
                root: home.root.clone(),
                home: if name == "default" {
                    home.root.clone()
                } else {
                    home.root.join("profiles").join(&name)
                },
                name: name.clone(),
            };
            if !target.home.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "profile {name:?} does not exist"
                )));
            }
            target.ensure()?;
            atomic_text_write(&home.root.join("active_profile"), &name)?;
            Ok(format!("active profile: {name}\n"))
        }
        ProfileCommand::List => {
            let mut names = vec!["default".to_owned()];
            let profiles = home.root.join("profiles");
            if let Ok(metadata) = fs::symlink_metadata(&profiles) {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(AppError::InvalidInput(
                        "profile directory is not a private directory".to_owned(),
                    ));
                }
            }
            if profiles.is_dir() {
                for entry in fs::read_dir(profiles)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir()
                        && validate_profile_name(&entry.file_name().to_string_lossy()).is_ok()
                    {
                        names.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            names.sort();
            Ok(names.join("\n") + "\n")
        }
    }
}

fn sessions_command(
    home: &ProfileHome,
    command: Option<SessionsCommand>,
) -> Result<String, AppError> {
    match command.unwrap_or(SessionsCommand::List { limit: 20 }) {
        SessionsCommand::Path => Ok(format!("{}\n", home.state_path().display())),
        SessionsCommand::List { limit } => {
            let rows = SessionStore::open(home)?.list(limit)?;
            Ok(serde_json::to_string_pretty(&rows)
                .map_err(|error| AppError::Config(error.to_string()))?
                + "\n")
        }
    }
}

fn project_command(home: &ProfileHome, args: ProjectArgs) -> Result<String, AppError> {
    let arguments = match args.command {
        None => {
            return Ok("Usage: hermes project <list|create|switch>\n".to_owned());
        }
        Some(ProjectCommand::List) => json!({"action": "list"}),
        Some(ProjectCommand::Create { name, path }) => {
            let mut value = json!({"action": "create", "name": name});
            if let Some(path) = path {
                value["path"] = json!(path);
            }
            value
        }
        Some(ProjectCommand::Show { name }) => json!({"action": "show", "name": name}),
        Some(ProjectCommand::Switch { name }) => json!({"action": "switch", "name": name}),
    };
    let runtime =
        tools::ToolRuntime::production_for_home(home.clone()).without_background_processes();
    let outcome = runtime.dispatch(
        tools::DispatchRequest::new("desktop_project", &arguments.to_string())
            .scope(tools::Scope::Local),
    );
    if outcome.status != tools::DispatchStatus::Ok {
        let code = outcome.code.map(|code| code.as_str()).unwrap_or("internal");
        return Err(AppError::InvalidInput(format!(
            "project command {} ({code}): {}",
            outcome.status.as_str(),
            outcome.content
        )));
    }
    Ok(format!("{}\n", outcome.content))
}

fn tools_command(home: &ProfileHome, args: ToolsArgs) -> Result<String, AppError> {
    // One call per process: a background child would be unreachable (and is
    // reaped) once this runtime drops, so `terminal` refuses the spawn here.
    let runtime =
        tools::ToolRuntime::production_for_home(home.clone()).without_background_processes();
    match args.command {
        ToolsCommand::List => {
            let names = runtime
                .registry()
                .names()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let limits = runtime.limits();
            pretty_json(&json!({
                "count": names.len(),
                "names": names,
                "definitions": runtime.definitions(),
                "catalogue": {
                    "oracle_tag": tools::ORACLE_TAG,
                    "oracle_commit": tools::ORACLE_COMMIT,
                    "oracle_tool_count": tools::ORACLE_TOOL_COUNT,
                    "classes": tools::catalogue_class_counts(),
                    "note": "listed names are bound to handlers; all other catalogued oracle tools remain non-dispatchable"
                },
                "limits": {
                    "max_argument_bytes": limits.max_argument_bytes,
                    "max_result_bytes": limits.max_result_bytes,
                    "default_timeout_ms": limits.default_timeout.as_millis(),
                    "max_timeout_ms": limits.max_timeout.as_millis(),
                }
            }))
        }
        ToolsCommand::Call {
            tool,
            arguments,
            scope,
            timeout_ms,
        } => {
            let scope = match scope {
                ToolScopeArg::Local => tools::Scope::Local,
                ToolScopeArg::Hosted => tools::Scope::Hosted,
            };
            let mut request = tools::DispatchRequest::new(&tool, &arguments).scope(scope);
            if let Some(millis) = timeout_ms {
                request = request.timeout(Duration::from_millis(millis));
            }
            let outcome = runtime.dispatch(request);
            if outcome.status != tools::DispatchStatus::Ok {
                let code = outcome.code.map(|code| code.as_str()).unwrap_or("internal");
                return Err(AppError::InvalidInput(format!(
                    "tool '{}' {} ({code}): {}",
                    outcome.tool,
                    outcome.status.as_str(),
                    outcome.content
                )));
            }
            pretty_json(&json!({
                "tool": outcome.tool,
                "status": outcome.status.as_str(),
                "content": outcome.content,
                "truncated": outcome.truncated,
                "redacted": outcome.redacted,
            }))
        }
    }
}

fn mcp_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: McpArgs,
) -> Result<String, AppError> {
    match args.command {
        McpCommand::Status { enable } => {
            let config = config::load_unexpanded(home, ignore_user_config)?;
            let specs = configured_mcp_servers(&config)?;
            let mut registry = mcp::McpRegistry::new();
            for spec in specs {
                registry
                    .register(mcp::McpScope::User, &home.home, spec)
                    .map_err(AppError::from)?;
            }
            for name in &enable {
                if registry.get(name).is_none() {
                    return Err(AppError::InvalidInput(format!(
                        "unknown MCP server {name:?}; no activation plan was produced"
                    )));
                }
            }
            let mut policy = mcp::ActivationPolicy::new();
            for name in enable {
                policy.enable(name);
            }
            let plan = registry.activation_plan(&policy);
            let active = plan
                .iter()
                .filter(|server| server.state == mcp::ServerActivationState::Active)
                .count();
            let servers = plan.iter().map(mcp_plan_json).collect::<Vec<_>>();
            pretty_json(&json!({
                "declarative": true,
                "external_effects": false,
                "profile": home.name,
                "source_root": home.home.display().to_string(),
                "count": servers.len(),
                "active": active,
                "servers": servers,
            }))
        }
    }
}

fn plugins_command(args: PluginsArgs) -> Result<String, AppError> {
    match args.command {
        PluginsCommand::Inspect {
            manifest,
            scope,
            enable,
            grant,
        } => {
            let file = fs::File::open(&manifest)?;
            let mut text = String::new();
            file.take((plugins::MAX_PLUGIN_MANIFEST_BYTES as u64) + 1)
                .read_to_string(&mut text)?;
            if text.len() > plugins::MAX_PLUGIN_MANIFEST_BYTES {
                return Err(AppError::InvalidInput(format!(
                    "plugin manifest exceeds the {} byte limit",
                    plugins::MAX_PLUGIN_MANIFEST_BYTES
                )));
            }
            let manifest_value = plugins::parse_manifest(&text).map_err(AppError::from)?;
            let parent = manifest
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let source_root = fs::canonicalize(parent)?;
            let scope = match scope {
                PluginScopeArg::Bundled => plugins::PluginScope::Bundled,
                PluginScopeArg::User => plugins::PluginScope::User,
                PluginScopeArg::Project => plugins::PluginScope::Project,
            };
            let mut registry = plugins::PluginRegistry::new();
            registry
                .register(scope, &source_root, manifest_value)
                .map_err(AppError::from)?;
            for name in &enable {
                if registry.get(name).is_none() {
                    return Err(AppError::InvalidInput(format!(
                        "unknown plugin {name:?}; no activation plan was produced"
                    )));
                }
            }
            let mut policy = plugins::PluginActivationPolicy::new();
            for name in enable {
                policy.enable(name);
            }
            for value in grant {
                let (name, capability) = value.split_once(':').ok_or_else(|| {
                    AppError::InvalidInput(format!(
                        "grant {value:?} must use the <plugin>:<capability> form"
                    ))
                })?;
                if registry.get(name).is_none() {
                    return Err(AppError::InvalidInput(format!(
                        "unknown plugin {name:?}; no capability was granted"
                    )));
                }
                let capability =
                    plugins::PluginCapability::parse(capability).map_err(AppError::from)?;
                policy.grant(name, capability);
            }
            let plan = registry.activation_plan(&policy);
            let active = plan
                .iter()
                .filter(|plugin| plugin.state == plugins::PluginActivationState::Active)
                .count();
            let plugins = plan.iter().map(plugin_plan_json).collect::<Vec<_>>();
            pretty_json(&json!({
                "declarative": true,
                "loaded": false,
                "imported": false,
                "manifest": source_root.join(manifest_value_path(&manifest)).display().to_string(),
                "source_root": source_root.display().to_string(),
                "scope": scope.as_str(),
                "count": plugins.len(),
                "active": active,
                "plugins": plugins,
            }))
        }
    }
}

fn configured_mcp_servers(config: &serde_yaml::Value) -> Result<Vec<mcp::McpServerSpec>, AppError> {
    let Some(value) = config::get(config, "mcp_servers") else {
        return Ok(Vec::new());
    };
    match value {
        serde_yaml::Value::Null => Ok(Vec::new()),
        serde_yaml::Value::Mapping(map) if map.is_empty() => Ok(Vec::new()),
        serde_yaml::Value::Mapping(_) => {
            let mut document = serde_yaml::Mapping::new();
            document.insert(
                serde_yaml::Value::String("mcp_servers".to_owned()),
                value.clone(),
            );
            let manifest = serde_yaml::to_string(&serde_yaml::Value::Mapping(document))
                .map_err(|error| AppError::Config(error.to_string()))?;
            mcp::parse_manifest(&manifest).map_err(AppError::from)
        }
        _ => Err(AppError::Config(
            "configuration key mcp_servers must be a mapping".to_owned(),
        )),
    }
}

fn mcp_plan_json(server: &mcp::PlannedMcpServer) -> serde_json::Value {
    let (state, reason) = match server.state {
        mcp::ServerActivationState::Active => ("active", None),
        mcp::ServerActivationState::Disabled(mcp::ActivationDenial::ManifestDisabled) => {
            ("disabled", Some("manifest_disabled"))
        }
        mcp::ServerActivationState::Disabled(mcp::ActivationDenial::NotExplicitlyEnabled) => {
            ("disabled", Some("not_explicitly_enabled"))
        }
    };
    json!({
        "name": &server.name,
        "transport": server.transport.as_str(),
        "capabilities": server.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
        "trust": match server.trust {
            mcp::McpTrust::Untrusted => "untrusted",
            mcp::McpTrust::Full => "full",
        },
        "external_process": server.external_process,
        "network_required": server.network_required,
        "state": state,
        "reason": reason,
    })
}

fn plugin_plan_json(plugin: &plugins::PlannedPlugin) -> serde_json::Value {
    let (state, reason) = match plugin.state {
        plugins::PluginActivationState::Active => ("active", None),
        plugins::PluginActivationState::Disabled => ("disabled", Some("not_explicitly_enabled")),
        plugins::PluginActivationState::Denied => ("denied", Some("capabilities_not_granted")),
    };
    json!({
        "name": &plugin.name,
        "version": &plugin.version,
        "transport": plugin.transport.as_str(),
        "capabilities": plugin.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
        "pending_capabilities": plugin.pending_capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
        "state": state,
        "reason": reason,
    })
}

fn manifest_value_path(path: &Path) -> PathBuf {
    path.file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("plugin.yaml"))
}

fn pretty_json(value: &serde_json::Value) -> Result<String, AppError> {
    serde_json::to_string_pretty(value)
        .map(|text| text + "\n")
        .map_err(|error| AppError::Config(error.to_string()))
}

/// Dispatch one production tool call and surface its own refusal text.
///
/// Tools report handler failures as `{"success": false, "error": ...}` with a
/// successful dispatch status; both transport failures and handler failures
/// become command errors so no caller can print an empty success.
fn tool_call(
    home: &ProfileHome,
    tool: &str,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    let runtime =
        tools::ToolRuntime::production_for_home(home.clone()).without_background_processes();
    let outcome = runtime.dispatch(
        tools::DispatchRequest::new(tool, &arguments.to_string())
            .scope(tools::Scope::Local)
            .timeout(tools::MAX_TOOL_TIMEOUT),
    );
    if outcome.status != tools::DispatchStatus::Ok {
        let message = serde_json::from_str::<serde_json::Value>(&outcome.content)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or(outcome.content);
        return Err(AppError::InvalidInput(message));
    }
    let value: serde_json::Value = serde_json::from_str(&outcome.content).map_err(|error| {
        AppError::InvalidInput(format!("tool {tool:?} returned non-JSON output: {error}"))
    })?;
    if value.get("success").and_then(serde_json::Value::as_bool) == Some(false) {
        let message = value
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("tool call failed");
        return Err(AppError::InvalidInput(message.to_owned()));
    }
    Ok(value)
}

/// Render a plain two-space-separated table with the header on the first row.
fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths = headers
        .iter()
        .map(|header| header.chars().count())
        .collect::<Vec<_>>();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(index) {
                *width = (*width).max(cell.chars().count());
            }
        }
    }
    let mut output = String::new();
    let header = headers
        .iter()
        .map(|header| header.to_string())
        .collect::<Vec<_>>();
    push_table_row(&mut output, &header, &widths);
    for row in rows {
        push_table_row(&mut output, row, &widths);
    }
    output
}

fn push_table_row(output: &mut String, cells: &[String], widths: &[usize]) {
    for (index, cell) in cells.iter().enumerate() {
        output.push_str(cell);
        if index + 1 < cells.len() {
            let padding = widths
                .get(index)
                .copied()
                .unwrap_or_else(|| cell.chars().count())
                .saturating_sub(cell.chars().count());
            output.extend(std::iter::repeat(' ').take(padding + 2));
        }
    }
    output.push('\n');
}

fn chat(home: &ProfileHome, ignore: bool, args: ChatArgs) -> Result<String, AppError> {
    let query = match (args.query, args.query_file) {
        (Some(query), None) => query,
        (None, Some(path)) if path == "-" => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            input
        }
        (None, Some(path)) => fs::read_to_string(path)?,
        (None, None) => {
            return Err(AppError::InvalidInput(
                "chat requires -q/--query or --query-file for non-interactive use".into(),
            ))
        }
        (Some(_), Some(_)) => unreachable!(),
    };
    let route = provider::route_with_base_url(
        &config::load(home, ignore)?,
        args.provider.as_deref(),
        args.model.as_deref(),
        args.base_url.as_deref(),
    )?;
    let agent = Agent::open(home.clone(), route)?;
    let (session, response) = if args.tools {
        let mut options = AgentToolOptions::default();
        if let Some(rounds) = args.max_tool_rounds {
            options.max_rounds = rounds;
        }
        if let Some(calls) = args.max_tool_calls {
            options.max_calls = calls;
        }
        if let Some(scope) = args.tool_scope {
            options.scope = match scope {
                ToolScopeArg::Local => tools::Scope::Local,
                ToolScopeArg::Hosted => tools::Scope::Hosted,
            };
        }
        if let Some(millis) = args.tool_timeout_ms {
            options.timeout = Some(Duration::from_millis(millis));
        }
        agent.chat_with_tools_options(&query, args.resume.as_deref(), None, &options)?
    } else {
        agent.chat(&query, args.resume.as_deref(), None)?
    };
    match args.format {
        OutputFormat::Text if args.quiet || args.oneshot => Ok(format!("{response}\n")),
        OutputFormat::Text => Ok(format!("{response}\nSession: {session}\n")),
        OutputFormat::StreamJson => Ok(serde_json::to_string(
            &json!({"type":"final","session_id":session,"content":response}),
        )
        .unwrap()
            + "\n"),
    }
}

fn status(home: &ProfileHome, ignore: bool) -> Result<String, AppError> {
    let config_value = config::load(home, ignore)?;
    let route = provider::route(&config_value, None, None);
    Ok(serde_json::to_string_pretty(&json!({
        "profile": home.name,
        "home": home.home,
        "config": home.config_path(),
        "state_db": home.state_path(),
        "provider": route.as_ref().map(|r| r.provider.as_str()).unwrap_or("unconfigured"),
        "model": route.as_ref().map(|r| r.model.as_str()).unwrap_or(""),
    }))
    .unwrap()
        + "\n")
}

fn atomic_text_write(path: &Path, value: &str) -> Result<(), AppError> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| AppError::InvalidInput("path has no parent".into()))?;
    validate_private_write_parent(parent)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(AppError::InvalidInput(format!(
                "refusing to replace symlink: {}",
                path.display()
            )))
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(AppError::InvalidInput(format!(
                "atomic text destination is not a regular file: {}",
                path.display()
            )))
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| AppError::InvalidInput("path has no file name".into()))?
        .to_string_lossy();
    let (temp, mut file) = (0..16)
        .find_map(|_| {
            let candidate = parent.join(format!(".{file_name}.tmp-{}", random_suffix()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(file) => Some(Ok((candidate, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(AppError::Io(error))),
            }
        })
        .ok_or_else(|| {
            AppError::InvalidInput("could not allocate private temporary file".into())
        })??;

    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let result = (|| {
        file.write_all(value.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(AppError::Io)
}

fn random_suffix() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn validate_private_write_parent(parent: &Path) -> Result<(), AppError> {
    if !parent.is_absolute() {
        return Err(AppError::InvalidInput(format!(
            "atomic text parent must be absolute: {}",
            parent.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = effective_uid_for_cli()?;
        let mut current = PathBuf::new();
        for component in parent.components() {
            current.push(component);
            if current == Path::new("/") {
                continue;
            }
            let metadata = fs::symlink_metadata(&current)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "atomic text parent has unsafe component: {}",
                    current.display()
                )));
            }
            if current == parent && (metadata.uid() != uid || metadata.mode() & 0o077 != 0) {
                return Err(AppError::InvalidInput(format!(
                    "atomic text parent is not private: {}",
                    parent.display()
                )));
            }
        }
    }
    #[cfg(not(unix))]
    if !parent.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "atomic text parent is unavailable: {}",
            parent.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn effective_uid_for_cli() -> Result<u32, AppError> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status")?;
        status
            .lines()
            .find(|line| line.starts_with("Uid:"))
            .and_then(|line| line.split_whitespace().nth(2))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| AppError::InvalidInput("effective UID is unavailable".to_owned()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(AppError::InvalidInput(
            "effective UID is unavailable".to_owned(),
        ))
    }
}

fn help_text() -> String {
    "Use `hermes --help` for help. Commands: chat, config, profile, sessions, gateway, tools, project, mcp, plugins, setup, update, pm, doctor, status, cron, memory, skills, models, model, logs\n"
        .into()
}
