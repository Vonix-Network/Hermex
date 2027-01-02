use crate::agent::{Agent, AgentToolOptions};
use crate::config;
use crate::error::AppError;
use crate::gateway::{GatewayConfig, GatewayProviderConfig, GatewayServer};
use crate::home::{validate_profile_name, ProfileHome};
use crate::mcp;
use crate::operations;
use crate::plugins;
use crate::provider;
use crate::tools;
use clap::{Args, Parser, Subcommand, ValueEnum};
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod auth;
mod backup;
mod cron;
mod doctor;
pub(crate) mod extras;
pub mod families;
pub mod frontdoor;
mod home_migrate;
mod logs;
mod memory;
mod missing;
mod missing2;
pub(crate) mod models;
mod models_picker;
mod oneshot;
mod pause;
mod pm;
mod repl;
mod serve;
mod setup;
mod skills;
mod update;
mod usage;
pub mod worktree;

pub use cron::CronArgs;
pub use logs::LogsArgs;
pub use memory::MemoryArgs;
pub use models::{ModelArgs, ModelsArgs};
pub use skills::SkillsArgs;

/// A front-door rejection. Clap errors keep clap's formatting; captured
/// oracle responses are printed verbatim on the stream argparse chose.
#[derive(Debug)]
pub enum CliError {
    Clap(clap::Error),
    FrontDoor(frontdoor::FrontDoorError),
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Clap(error) => error.exit_code(),
            Self::FrontDoor(error) => error.code,
        }
    }

    pub fn print(&self) -> std::io::Result<()> {
        match self {
            Self::Clap(error) => error.print(),
            Self::FrontDoor(error) if error.stderr => {
                std::io::stderr().write_all(error.text.as_bytes())
            }
            Self::FrontDoor(error) => std::io::stdout().write_all(error.text.as_bytes()),
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Clap(error) => std::fmt::Display::fmt(error, formatter),
            Self::FrontDoor(error) => formatter.write_str(&error.text),
        }
    }
}

impl From<clap::Error> for CliError {
    fn from(error: clap::Error) -> Self {
        Self::Clap(error)
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "hermex",
    bin_name = "hermex",
    version = "1.1.2",
    about = "Hermex Agent - AI assistant with tool-calling capabilities"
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
    /// Manage pooled provider credentials (OAuth login, API keys, priority, cooldowns)
    Auth(auth::AuthArgs),
    /// Clear authentication for an inference provider
    Logout(auth::LogoutArgs),
    /// Back up the Hermex home directory to a zip file
    Backup(backup::BackupArgs),
    /// Restore a Hermex backup from a zip file
    Import(backup::ImportArgs),
    /// Deprecated: use `hermex auth` / `hermex model` / `hermex setup`
    Login(auth::LoginArgs),
    Config(ConfigArgs),
    Profile(ProfileArgs),
    Sessions(SessionsArgs),
    Gateway(GatewayArgs),
    /// Web dashboard server (Hermex local dashboard)
    Dashboard(DashboardArgs),
    Tools(ToolsArgs),
    Project(ProjectArgs),
    Mcp(McpArgs),
    Plugins(PluginsArgs),
    Setup(SetupArgs),
    #[command(alias = "upgrade")]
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
    /// List the provider catalog with pricing and capabilities
    Providers(ProvidersArgs),
    /// Show or set the default model and provider
    Model(ModelArgs),
    /// View and filter Hermes log files
    Logs(LogsArgs),
    /// Multi-profile collaboration board (tasks, links, comments)
    Kanban(KanbanArgs),
    /// Inspect / prune / clear the checkpoint store
    Checkpoints(families::CheckpointsArgs),
    /// Print a shell completion script
    Completion(families::CompletionArgs),
    /// Dump a setup summary for support/debugging
    Dump(families::DumpArgs),
    /// Inspect configured shell-script hooks
    Hooks(families::HooksArgs),
    /// Show a byte breakdown of the system prompt and tool schemas
    PromptSize(families::PromptSizeArgs),
    /// Inspect configured external secret sources
    Secrets(families::SecretsArgs),
    /// Detect a project's run recipe and smoke-test it
    Verify(families::VerifyArgs),
    /// Manage saved machines in the shared gateway-connections registry
    Machines(crate::machines::MachinesArgs),
    /// List, switch, and tweak skins
    Skin(SkinArgs),
    /// Build and launch the native desktop app
    #[command(alias = "gui")]
    Desktop(DesktopArgs),
    /// Start the headless Hermex backend server (REST + gateway WebSocket)
    Serve(serve::ServeArgs),
    /// Show account rate-limit windows without starting a session
    Usage(usage::UsageArgs),
    /// Audit, reclaim and restore accumulated git worktrees
    Worktree(worktree::WorktreeArgs),
    /// Manage dynamic webhook subscriptions
    Webhook(WebhookArgs),
    /// Configure the Mix of Agents provider/model slots
    Moa(extras::MoaArgs),
    /// Manage the fallback provider chain
    Fallback(extras::FallbackArgs),
    /// Approval-prompt tools (mine history into allowlist proposals, dry-run verdicts)
    Approvals(extras::ApprovalsArgs),
    /// Inspect gateway monitoring settings and export posture
    Monitoring(extras::MonitoringArgs),
    /// Show usage insights and analytics
    Insights(extras::InsightsArgs),
    /// Create, list, and manage skill bundles
    Bundles(extras::BundlesArgs),
    /// Read this machine's clipboard (device-local)
    Clipboard(extras::ClipboardArgs),
    /// Open the curated Hermex command console
    Console(extras::ConsoleArgs),
    /// Run the Hermex ACP (Agent Client Protocol) stdio adapter
    Acp(extras::AcpArgs),
    /// Emergency stop: pause cron/kanban dispatch and new gateway turns
    Pause(pause::PauseArgs),
    /// Lift the emergency stop set by `hermex pause`
    Resume(pause::ResumeArgs),
    /// Real-profile browsing helpers (close-profile, export-signins)
    Browser(extras::BrowserArgs),
    /// Manage DM pairing codes for user authorization
    Pairing(extras::PairingArgs),
    /// Manage the local encrypted autofill vault
    Vault(extras::VaultArgs),
    /// Timeline of learned skills + memories over time
    #[command(alias = "learning", alias = "memory-graph")]
    Journey(extras::JourneyArgs),
    /// Hermex Router (coming soon); legacy local Nous Portal setup is removed
    Portal(extras::PortalArgs),
    /// Slack integration helpers (manifest generation)
    Slack(extras::SlackArgs),
    /// Debug utilities for Hermex (allowlisted debug report)
    Debug(extras::DebugArgs),
    /// Inspect or migrate the Hermex home directory
    Home(home_migrate::HomeArgs),
    /// Manage the optional codex app-server runtime (migrate MCP config)
    CodexRuntime(extras::CodexRuntimeArgs),
    /// Claim and manage your Hermes Mail address, approvals, held mail, and calendar
    Mail(crate::mail::MailArgs),
    /// List and transfer Hermex Cloud agents
    Cloud(missing::CloudArgs),
    /// Manage hosted app connectors and their accounts
    Connectors(missing::ConnectorsArgs),
    /// Process a Desktop file transfer from standard input
    ConnectorTransfer(missing::ConnectorTransferArgs),
    /// Manage the Computer Use (cua-driver) backend
    ComputerUse(missing::ComputerUseArgs),
    /// Browse, install, and select petdex animated pets
    Pets(missing::PetsArgs),
    /// Curator skill lifecycle management
    Curator(missing::CuratorArgs),
    /// Manage iron-proxy egress firewall integration
    Egress(missing2::EgressArgs),
    /// Import another agent's setup or migrate retired models
    Migrate(missing2::MigrateArgs),
    /// Bot-to-bot DMs across peer gateways
    Peer(missing2::PeerArgs),
    /// Supply-chain audit against OSV.dev
    Security(missing2::SecurityArgs),
    /// Remove Hermex Agent from the system
    Uninstall(missing2::UninstallArgs),
    /// Open the Hermex Desktop workspace in a browser
    Webapp(missing2::WebappArgs),
    /// Configure WhatsApp and pair via QR code
    Whatsapp(missing2::WhatsappArgs),
    /// Set up WhatsApp Business Cloud API integration
    WhatsappCloud(missing2::WhatsappCloudArgs),
    /// Language Server Protocol management
    Lsp(missing2::LspArgs),
    /// Local OpenAI-compatible proxy to OAuth providers
    Proxy(missing2::ProxyArgs),
    /// Send a message to a configured platform
    Send(missing2::SendArgs),
}

#[derive(Debug, Args)]
pub struct WebhookArgs {
    #[command(subcommand)]
    pub command: WebhookCommand,
}

#[derive(Debug, Subcommand)]
pub enum WebhookCommand {
    /// Create a webhook subscription
    #[command(alias = "add")]
    Subscribe {
        /// Route name (used in URL: /webhooks/<name>)
        name: String,
        #[arg(long, default_value = "")]
        prompt: String,
        #[arg(long, default_value = "")]
        events: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long, default_value = "")]
        skills: String,
        #[arg(long, default_value = "log")]
        deliver: String,
        #[arg(long = "deliver-chat-id", default_value = "")]
        deliver_chat_id: String,
        #[arg(long, default_value = "")]
        secret: String,
        #[arg(long)]
        signature: Option<String>,
        #[arg(long = "route-profile")]
        route_profile: Option<String>,
        #[arg(long = "deliver-only")]
        deliver_only: bool,
        #[arg(long = "mirror-to-session")]
        mirror_to_session: bool,
        #[arg(long, default_value = "")]
        script: String,
        #[arg(long = "cron-job", default_value = "")]
        cron_job: String,
    },
    /// List all dynamic subscriptions
    #[command(alias = "ls")]
    List,
    /// Remove a subscription
    #[command(alias = "rm")]
    Remove { name: String },
    /// Send a test POST to a webhook route
    Test {
        name: String,
        #[arg(long, default_value = "")]
        payload: String,
    },
    /// Show events queued for a batched cron route
    Pending { name: String },
    /// Run a batched cron route's queued events now
    Flush { name: String },
}

#[derive(Debug, Args)]
pub struct SkinArgs {
    #[command(subcommand)]
    pub command: Option<CliSkinCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CliSkinCommand {
    /// List available skins
    List,
    /// Switch the active skin
    Use {
        /// Skin name
        name: String,
    },
    /// Set one color of the active skin (e.g. `skin set ui_tool '#00FFFF'`)
    Set {
        /// Color key (e.g. ui_tool, ui_accent, background)
        key: String,
        /// Hex color (#rrggbb)
        value: String,
        /// Target a specific skin instead of the active one
        #[arg(long)]
        skin: Option<String>,
    },
}

#[derive(Debug, Args)]
#[command(
    about = "Launch the Hermex desktop app. By default this launches the native Tauri desktop shell."
)]
pub struct DesktopArgs {
    /// Launch via `electron .` against apps/desktop/dist instead of the packaged app
    #[arg(long)]
    pub source: bool,
    /// Build the desktop app but do not launch it
    #[arg(long)]
    pub build_only: bool,
    /// Enable deterministic desktop boot delays for validating startup UI
    #[arg(long)]
    pub fake_boot: bool,
    /// Skip the installed Hermes runtime (~/.hermes/hermes-agent) so no local backend starts
    #[arg(long)]
    pub ignore_existing: bool,
    /// Override the Hermes source root used by Desktop (sets HERMES_DESKTOP_HERMES_ROOT)
    #[arg(long)]
    pub hermes_root: Option<String>,
    /// Initial project directory for Desktop chat sessions (sets HERMES_DESKTOP_CWD)
    #[arg(long)]
    pub cwd: Option<String>,
    /// Skip pnpm install/package and launch the existing unpacked app from apps/desktop/release
    #[arg(long)]
    pub skip_build: bool,
    /// Show the local-models UI in the desktop app
    #[arg(long)]
    pub local: bool,
    /// Force a full rebuild even if the content stamp matches
    #[arg(long)]
    pub force_build: bool,
    /// macOS only: create/import a self-signed code-signing certificate
    #[arg(long)]
    pub setup_tcc_identity: bool,
    /// Certificate name to create/use for --setup-tcc-identity
    #[arg(long, default_value = "Hermex Local Signing")]
    pub identity: String,
    /// Linux only: install an AppArmor profile and exit
    #[arg(long)]
    pub install_apparmor_profile: bool,
    /// Close the preview pane and exit its fullscreen
    #[arg(long)]
    pub close_preview: bool,
}

#[derive(Debug, Args)]
pub struct ProvidersArgs {
    /// Optional provider slug or alias to show in detail
    pub provider: Option<String>,
    /// Output JSON instead of a table
    #[arg(long)]
    pub json: bool,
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
    /// Roll back to the previous recorded update target (or a named target/sha)
    #[arg(long, value_name = "TARGET", num_args = 0..=1, default_missing_value = "")]
    pub rollback: Option<String>,
    /// Print the D7b saved-state compatibility report as JSON; exit 4 when blocked
    #[arg(long = "check-state-compat")]
    pub check_state_compat: bool,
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
    /// The oracle's `tools list` aborts in the pinned deployment; `--json`
    /// keeps the port's catalogue available.
    List {
        #[arg(long)]
        json: bool,
    },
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
    List {
        /// Print the machine form instead of the human summary.
        #[arg(long)]
        json: bool,
    },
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
    /// List installed plugins. The oracle aborts in the pinned deployment;
    /// this repeats its recorded failure instead of inventing another error.
    List,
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
pub struct KanbanArgs {
    /// Board slug to operate on. Defaults to the current board.
    #[arg(long, value_name = "<slug>")]
    pub board: Option<String>,
    #[command(subcommand)]
    pub command: Option<KanbanCommand>,
}

#[derive(Debug, Subcommand)]
pub enum KanbanCommand {
    /// Create kanban.db if missing (idempotent)
    Init,
    /// List tasks
    List,
    /// List tasks (oracle alias)
    Ls,
    /// Any other oracle subcommand: refused with a precise message until the
    /// port wires the matching board aggregate.
    #[command(external_subcommand)]
    Other(Vec<String>),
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
    /// Emit one machine-readable JSON object for the completed turn
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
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
    /// Disable the bounded tool-call loop (tools are enabled by default, as upstream).
    #[arg(long = "no-tools", hide = true)]
    pub no_tools: bool,
    /// Maximum provider tool-call rounds for the bounded tool loop (enabled by default).
    #[arg(long)]
    pub max_tool_rounds: Option<u32>,
    /// Maximum total tool calls in one turn for the bounded tool loop.
    #[arg(long)]
    pub max_tool_calls: Option<u32>,
    /// Tool scope for the bounded tool loop.
    #[arg(long, value_enum)]
    pub tool_scope: Option<ToolScopeArg>,
    /// Per-call tool timeout in milliseconds for the bounded tool loop.
    #[arg(long)]
    pub tool_timeout_ms: Option<u64>,
    /// Force the line-oriented interactive REPL even when stdin is not a TTY
    #[arg(long)]
    pub repl: bool,
    /// Run the chat session in a dedicated git worktree (v1.0.4 -w/--worktree)
    #[arg(short = 'w', long = "worktree")]
    pub worktree: bool,
    /// Attach one or more images to the opening message
    #[arg(long = "image")]
    pub image: Vec<String>,
    /// Comma-separated toolset names (upstream -t/--toolsets)
    #[arg(short = 't', long = "toolsets")]
    pub toolsets: Option<String>,
    /// Reasoning effort override (upstream --reasoning)
    #[arg(long = "reasoning")]
    pub reasoning: Option<String>,
    /// Comma-separated or repeated skill names (upstream -s/--skills)
    #[arg(short = 's', long = "skills")]
    pub skills: Vec<String>,
    /// Provider API key override (upstream --api-key)
    #[arg(long = "api-key")]
    pub api_key: Option<String>,
    /// Increase log verbosity (upstream -v/--verbose)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    pub verbose: u8,
    #[arg(long = "no-restore-cwd")]
    pub no_restore_cwd: bool,
    /// Run from another working directory (upstream --in)
    #[arg(long = "in")]
    pub in_dir: Option<String>,
    /// Continue a session, optionally by name (upstream -c/--continue)
    #[arg(short = 'c', long = "continue", num_args = 0..=1, default_missing_value = "latest")]
    pub continue_session: Option<String>,
    #[arg(long = "create-if-missing")]
    pub create_if_missing: bool,
    #[arg(long = "accept-hooks")]
    pub accept_hooks: bool,
    #[arg(long = "checkpoints")]
    pub checkpoints: bool,
    #[arg(long = "max-turns")]
    pub max_turns: Option<u32>,
    #[arg(long = "run-budget")]
    pub run_budget: Option<f64>,
    #[arg(long = "yolo")]
    pub yolo: bool,
    #[arg(long = "pass-session-id")]
    pub pass_session_id: bool,
    #[arg(long = "ignore-rules")]
    pub ignore_rules: bool,
    #[arg(long = "safe-mode")]
    pub safe_mode: bool,
    #[arg(long = "source")]
    pub source: Option<String>,
    #[arg(long = "tui")]
    pub tui: bool,
    #[arg(long = "native", alias = "tui-native")]
    pub native: bool,
    #[arg(long = "cli")]
    pub cli: bool,
    #[arg(long = "dev")]
    pub dev: bool,
    #[arg(long = "usage-file", hide = true)]
    pub usage_file: Option<String>,
    #[arg(long = "cpu-profile", hide = true)]
    pub cpu_profile: Option<String>,
}

impl Default for ChatArgs {
    fn default() -> Self {
        Self {
            query: None,
            query_file: None,
            oneshot: false,
            quiet: false,
            json: false,
            model: None,
            provider: None,
            base_url: None,
            format: OutputFormat::Text,
            resume: None,
            tools: false,
            no_tools: false,
            max_tool_rounds: None,
            max_tool_calls: None,
            tool_scope: None,
            tool_timeout_ms: None,
            repl: false,
            worktree: false,
            image: Vec::new(),
            toolsets: None,
            reasoning: None,
            skills: Vec::new(),
            api_key: None,
            verbose: 0,
            no_restore_cwd: false,
            in_dir: None,
            continue_session: None,
            create_if_missing: false,
            accept_hooks: false,
            checkpoints: false,
            max_turns: None,
            run_budget: None,
            yolo: false,
            pass_session_id: false,
            ignore_rules: false,
            safe_mode: false,
            source: None,
            tui: false,
            native: false,
            cli: false,
            dev: false,
            usage_file: None,
            cpu_profile: None,
        }
    }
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
    Use {
        name: String,
    },
    Create {
        name: String,
    },
    Show {
        name: Option<String>,
    },
    /// Delete a named profile (requires --yes; the profile home is removed)
    Delete {
        name: String,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Export a profile to a secret-scrubbed tar.gz archive
    Export {
        name: String,
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Import a profile from a tar.gz archive
    Import {
        archive: PathBuf,
        #[arg(long = "name", value_name = "NAME")]
        import_name: Option<String>,
    },
    /// Rename a named profile (for default, sets the presentation display name)
    Rename {
        old_name: String,
        new_name: String,
    },
    /// Read or set a profile's description (--auto requires an auxiliary model)
    Describe {
        name: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        auto: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(long = "all")]
        all_missing: bool,
    },
    /// Manage a shell wrapper alias that runs `hermex -p <profile>`
    Alias {
        name: String,
        #[arg(long)]
        remove: bool,
        #[arg(long = "name", value_name = "NAME")]
        alias_name: Option<String>,
    },
    /// Retry a deleted profile's session/routing identity purge
    PurgeIdentity {
        profile_name: String,
    },
    /// Retry a renamed profile's session/routing identity migration
    MigrateIdentity {
        old_name: String,
        new_name: String,
    },
    /// Install a profile distribution from a git URL or local directory
    Install {
        source: String,
        #[arg(long = "name", value_name = "NAME")]
        install_name: Option<String>,
        #[arg(long)]
        alias: bool,
        #[arg(long)]
        force: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Re-pull a distribution and apply updates (user data preserved)
    Update {
        profile_name: String,
        #[arg(long = "force-config")]
        force_config: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Show a profile's distribution manifest (version, requirements, source)
    Info {
        profile_name: String,
    },
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
}

#[derive(Debug, Args)]
pub struct DashboardArgs {
    /// Loopback port for the dashboard server (default upline webapp.port).
    #[arg(long, default_value_t = 9120)]
    pub port: u16,
    /// Loopback host to bind.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Do not open the default browser.
    #[arg(long = "no-open")]
    pub no_open: bool,
    /// Accepted for oracle CLI compatibility; loopback token auth remains enabled.
    #[arg(long)]
    pub insecure: bool,
    #[arg(long = "skip-build")]
    pub skip_build: bool,
    #[arg(long)]
    pub isolated: bool,
    #[arg(long)]
    pub stop: bool,
    #[arg(long)]
    pub status: bool,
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
    /// Browse stored sessions as a table (interactive picker is not ported)
    Browse {
        /// Filter by source (not modeled by this port's store)
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value_t = 500)]
        limit: u32,
        /// Include sessions with no messages (the store already lists them)
        #[arg(long)]
        all: bool,
    },
    /// Export sessions to JSONL, Markdown, or HTML
    Export {
        /// Output path, or '-' for stdout
        #[arg(value_name = "OUTPUT")]
        output: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = SessionsExportFormat::Jsonl)]
        format: SessionsExportFormat,
        /// Session ID or unique prefix to export
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Export only a filtered view
        #[arg(long, value_enum)]
        only: Option<SessionsExportOnly>,
        /// Redact secrets from exported content
        #[arg(long)]
        redact: bool,
        /// Overwrite an existing export file
        #[arg(long)]
        force: bool,
    },
    /// Repair a malformed state.db schema
    Repair {
        /// Only report whether the database opens cleanly
        #[arg(long = "check-only")]
        check_only: bool,
        /// Skip the backup (not available: recovery always restores a verified backup)
        #[arg(long = "no-backup")]
        no_backup: bool,
    },
    /// Import a Claude Code or Codex CLI session into Hermex
    Import {
        /// Which tool to import from (default: infer from path / list both)
        #[arg(long = "from", value_name = "SOURCE")]
        from: Option<String>,
        /// Foreign session log file (required in non-interactive use)
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionsExportFormat {
    Jsonl,
    Md,
    Html,
    Qmd,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionsExportOnly {
    #[value(name = "user-prompts")]
    UserPrompts,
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
/// v1.0.4 adds a top-level `hermes providers` command. The pinned front-door
/// table (non-owned) predates it and would refuse the name, so recognize the
/// command here before front-door interception and let clap parse it.
fn top_level_is_upgrade(args: &[std::ffi::OsString]) -> bool {
    let mut index = 1;
    while index < args.len() {
        let token = args[index].to_string_lossy();
        match token.as_ref() {
            "-p" | "--profile" => index += 2,
            "--ignore-user-config" => index += 1,
            _ if token.starts_with("--profile=") => index += 1,
            "upgrade" => return true,
            _ => return false,
        }
    }
    false
}

fn top_level_is_providers(args: &[std::ffi::OsString]) -> bool {
    let mut index = 1;
    while index < args.len() {
        let token = args[index].to_string_lossy();
        match token.as_ref() {
            "-p" | "--profile" => index += 2,
            "--ignore-user-config" => index += 1,
            _ if token.starts_with("--profile=") => index += 1,
            "providers" => return true,
            _ => return false,
        }
    }
    false
}

pub fn parse<I, T>(args: I) -> Result<Cli, CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args = args
        .into_iter()
        .map(Into::into)
        .collect::<Vec<std::ffi::OsString>>();
    let args = oneshot::normalize(args)?;
    if webhook_batch_invocation(&args) {
        return Cli::try_parse_from(args).map_err(CliError::from);
    }
    if top_level_is_providers(&args) || top_level_is_upgrade(&args) {
        return Cli::try_parse_from(args).map_err(CliError::from);
    }
    if let Some(error) = families::intercept(&args) {
        return Err(CliError::FrontDoor(error));
    }
    if let Some(error) = frontdoor::intercept(&args) {
        return Err(CliError::FrontDoor(error));
    }
    Cli::try_parse_from(args).map_err(CliError::from)
}

pub fn execute(cli: Cli) -> Result<String, AppError> {
    let home = ProfileHome::resolve(cli.profile.as_deref())?;
    // Resolve once, then establish the selected profile's private tree before any command reads
    // or writes config, state, profile metadata, or gateway paths.
    home.ensure()?;
    // Structured logging: JSON lines (or human format) under `<home>/logs/hermex.log` plus the
    // panic hook. Best-effort: a logging setup failure must never block a command.
    let _ = crate::logging::init_profile(&home);
    crate::logging::info(
        "cli",
        "command start",
        &[
            (
                "version",
                serde_json::json!(crate::operations::build_version()),
            ),
            ("os", serde_json::json!(std::env::consts::OS)),
        ],
    );
    // Upstream exports the flag as HERMES_IGNORE_USER_CONFIG=1 and its
    // loaders honour that variable too (`config_backend.user_config_ignored`).
    let ignore_user_config = cli.ignore_user_config
        || std::env::var("HERMEX_IGNORE_USER_CONFIG").is_ok_and(|value| value == "1")
        || std::env::var("HERMES_IGNORE_USER_CONFIG").is_ok_and(|value| value == "1");
    match cli.command {
        None => chat(&home, ignore_user_config, ChatArgs::default()),
        Some(Command::Config(args)) => config_command(&home, ignore_user_config, args.command),
        Some(Command::Profile(args)) => profile_command(&home, ignore_user_config, args.command),
        Some(Command::Sessions(args)) => sessions_command(&home, args.command),
        Some(Command::Gateway(args)) => gateway_command(&home, args),
        Some(Command::Dashboard(args)) => dashboard_command(&home, args),
        Some(Command::Tools(args)) => tools_command(&home, args),
        Some(Command::Project(args)) => project_command(&home, args),
        Some(Command::Mcp(args)) => mcp_command(&home, ignore_user_config, args),
        Some(Command::Plugins(args)) => plugins_command(args),
        Some(Command::Setup(args)) => setup::setup_command(&home, ignore_user_config, args),
        Some(Command::Update(args)) => update::update_command(&home, ignore_user_config, args),
        Some(Command::Pm(args)) => pm::pm_command(&home, ignore_user_config, args),
        Some(Command::Doctor(args)) => doctor::doctor_command(&home, ignore_user_config, args),
        Some(Command::Status) => status(&home, ignore_user_config),
        Some(Command::Chat(args)) => chat(&home, ignore_user_config, args),
        Some(Command::Auth(args)) => auth::auth_command(&home, args),
        Some(Command::Logout(args)) => auth::logout_command(&home, args),
        Some(Command::Backup(args)) => backup::backup_command(&home, args),
        Some(Command::Import(args)) => backup::import_command(&home, args),
        Some(Command::Login(args)) => auth::login_command(args),
        Some(Command::Cron(args)) => cron::cron_command(&home, args),
        Some(Command::Memory(args)) => memory::memory_command(&home, args),
        Some(Command::Skills(args)) => skills::skills_command(&home, args),
        Some(Command::Models(args)) => models::models_command(&home, ignore_user_config, args),
        Some(Command::Providers(args)) => {
            models::providers_command(&home, ignore_user_config, args)
        }
        Some(Command::Model(args)) => models::model_command(&home, ignore_user_config, args),
        Some(Command::Logs(args)) => logs::logs_command(&home, args),
        Some(Command::Kanban(args)) => kanban_command(&home, args),
        Some(Command::Checkpoints(args)) => families::checkpoints(&home, args),
        Some(Command::Completion(args)) => Ok(families::completion(args)),
        Some(Command::Dump(args)) => families::dump(&home, ignore_user_config, args),
        Some(Command::Hooks(args)) => families::hooks(&home, ignore_user_config, args),
        Some(Command::PromptSize(args)) => families::prompt_size(&home, ignore_user_config, args),
        Some(Command::Secrets(args)) => families::secrets(&home, ignore_user_config, args),
        Some(Command::Verify(args)) => families::verify(args),
        Some(Command::Skin(args)) => {
            let command = match args.command.unwrap_or(CliSkinCommand::List) {
                CliSkinCommand::List => crate::skin::SkinCommand::List,
                CliSkinCommand::Use { name } => crate::skin::SkinCommand::Use { name },
                CliSkinCommand::Set { key, value, skin } => {
                    crate::skin::SkinCommand::Set { key, value, skin }
                }
            };
            crate::skin::skin_command(&home, ignore_user_config, command)
        }
        Some(Command::Desktop(args)) => crate::desktop::desktop_command(&home, &args),
        Some(Command::Serve(args)) => serve::serve_command(&home, args),
        Some(Command::Usage(args)) => usage::usage_command(&home, args),
        Some(Command::Worktree(args)) => worktree::worktree_command(&home, args),
        Some(Command::Machines(args)) => crate::machines::run(&home, args),
        Some(Command::Webhook(args)) => webhook_command(&home, ignore_user_config, args),
        Some(Command::Pause(args)) => pause::pause_command(&home, args),
        Some(Command::Resume(_args)) => pause::resume_command(&home),
        Some(Command::Moa(args)) => extras::moa_command(&home, ignore_user_config, args),
        Some(Command::Fallback(args)) => extras::fallback_command(&home, ignore_user_config, args),
        Some(Command::Approvals(args)) => {
            extras::approvals_command(&home, ignore_user_config, args)
        }
        Some(Command::Monitoring(args)) => {
            extras::monitoring_command(&home, ignore_user_config, args)
        }
        Some(Command::Insights(args)) => extras::insights_command(&home, ignore_user_config, args),
        Some(Command::Bundles(args)) => extras::bundles_command(&home, args),
        Some(Command::Clipboard(args)) => extras::clipboard_command(args),
        Some(Command::Console(_args)) => extras::console_command(),
        Some(Command::Acp(args)) => extras::acp_command(&home, ignore_user_config, args),
        Some(Command::Browser(args)) => extras::browser_command(&home, ignore_user_config, args),
        Some(Command::Pairing(args)) => extras::pairing_command(&home, args),
        Some(Command::Vault(args)) => extras::vault_command(&home, ignore_user_config, args),
        Some(Command::Journey(args)) => extras::journey_command(&home, args),
        Some(Command::Portal(args)) => extras::portal_command(&home, ignore_user_config, args),
        Some(Command::Slack(args)) => extras::slack_command(&home, args),
        Some(Command::Debug(args)) => extras::debug_command(&home, ignore_user_config, args),
        Some(Command::Home(args)) => home_migrate::home_command(args),
        Some(Command::CodexRuntime(args)) => {
            extras::codex_runtime_command(&home, ignore_user_config, args)
        }
        Some(Command::Mail(args)) => crate::mail::mail_command(&home, args),
        Some(Command::Cloud(args)) => missing::cloud_command(&home, args),
        Some(Command::Connectors(args)) => missing::connectors_command(&home, args),
        Some(Command::ConnectorTransfer(_args)) => missing::connector_transfer_command(&home),
        Some(Command::ComputerUse(args)) => missing::computer_use_command(&home, args),
        Some(Command::Pets(args)) => missing::pets_command(&home, args),
        Some(Command::Curator(args)) => missing::curator_command(&home, args),
        Some(Command::Egress(args)) => missing2::egress_command(&home, args),
        Some(Command::Migrate(args)) => missing2::migrate_command(&home, args),
        Some(Command::Peer(args)) => missing2::peer_command(&home, args),
        Some(Command::Security(args)) => missing2::security_command(&home, args),
        Some(Command::Uninstall(args)) => missing2::uninstall_command(&home, args),
        Some(Command::Webapp(args)) => missing2::webapp_command(&home, args),
        Some(Command::Whatsapp(args)) => missing2::whatsapp_command(&home, args),
        Some(Command::WhatsappCloud(args)) => missing2::whatsapp_cloud_command(&home, args),
        Some(Command::Lsp(args)) => missing2::lsp_command(&home, args),
        Some(Command::Proxy(args)) => missing2::proxy_command(&home, args),
        Some(Command::Send(args)) => missing2::send_command(&home, args),
    }
}

/// True only for the batch-control front door (`webhook pending|flush`).
/// Every other `webhook` invocation keeps the recorded family refusal.
fn webhook_batch_invocation(args: &[std::ffi::OsString]) -> bool {
    let argv = args
        .iter()
        .map(|token| token.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let mut index = 1;
    while index < argv.len() {
        let token = argv[index].as_str();
        match token {
            "--" => {
                index += 1;
                break;
            }
            "-h" | "--help" | "-V" | "--version" => return false,
            _ => {}
        }
        if token.starts_with('-') {
            index += if top_level_flag_takes_value(token) {
                2
            } else {
                1
            };
            continue;
        }
        break;
    }
    if argv.get(index).map(String::as_str) != Some("webhook") {
        return false;
    }
    index += 1;
    let mut subcommand = None;
    while index < argv.len() {
        let token = argv[index].as_str();
        if token == "-h" || token == "--help" {
            return false;
        }
        if token.starts_with('-') {
            index += if top_level_flag_takes_value(token) {
                2
            } else {
                1
            };
            continue;
        }
        subcommand = Some(token);
        break;
    }
    matches!(subcommand, Some("pending") | Some("flush"))
}

fn top_level_flag_takes_value(token: &str) -> bool {
    matches!(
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
    )
}

fn webhook_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: WebhookArgs,
) -> Result<String, AppError> {
    let (action, name) = match args.command {
        WebhookCommand::Subscribe {
            name,
            prompt,
            events,
            description,
            skills,
            deliver,
            deliver_chat_id,
            secret,
            signature,
            route_profile,
            deliver_only,
            mirror_to_session,
            script,
            cron_job,
        } => {
            return extras::webhook_subscribe(
                home,
                &name,
                &prompt,
                &events,
                &description,
                &skills,
                &deliver,
                &deliver_chat_id,
                &secret,
                signature.as_deref(),
                route_profile.as_deref(),
                deliver_only,
                mirror_to_session,
                &script,
                &cron_job,
            );
        }
        WebhookCommand::List => return extras::webhook_list(home),
        WebhookCommand::Remove { name } => return extras::webhook_remove(home, &name),
        WebhookCommand::Test { name, payload } => {
            return extras::webhook_test(home, &name, Some(&payload));
        }
        WebhookCommand::Pending { name } => ("status", name),
        WebhookCommand::Flush { name } => ("flush", name),
    };
    let config = config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
    let webhook_config = config
        .get("platforms")
        .and_then(|platforms| platforms.get("webhook"));
    let enabled = webhook_config
        .and_then(|webhook| webhook.get("enabled"))
        .and_then(serde_yaml::Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return Err(AppError::InvalidInput(webhook_setup_hint(home)));
    }
    let name = name.trim().to_ascii_lowercase();
    let subscriptions = load_webhook_subscriptions(home);
    let route = subscriptions
        .as_object()
        .and_then(|map| {
            map.iter()
                .find(|(key, _)| key.trim().eq_ignore_ascii_case(name.as_str()))
                .map(|(_, value)| value)
        })
        .filter(|route| route.is_object())
        .ok_or_else(|| AppError::InvalidInput(format!("No subscription named '{name}'.")))?;
    if !route.get("batch").is_some_and(serde_json::Value::is_object) {
        return Err(AppError::InvalidInput(format!(
            "Route '{name}' does not batch events (subscribe with --cron-job and --batch-window)."
        )));
    }
    let base_url = webhook_base_url(webhook_config);
    let route_profile = route
        .get("profile")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("default");
    let prefix = if route_profile == "default" {
        String::new()
    } else {
        format!("/p/{route_profile}")
    };
    let path = format!("{prefix}/webhooks/{name}/batch");
    let body = format!("{{\"action\": \"{action}\"}}");
    let secret = route
        .get("secret")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let pin = route.get("signature").and_then(serde_json::Value::as_str);
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.extend(crate::platforms::webhook::batch_control_headers(
        pin,
        secret,
        body.as_bytes(),
        crate::platforms::webhook::unix_now(),
    ));
    let response = crate::platforms::webhook::http_request(
        "POST",
        &base_url,
        &path,
        &headers,
        Some(&body),
        Duration::from_secs(10),
    )
    .map_err(|error| AppError::InvalidInput(format!("webhook batch control failed: {error}")))?;
    if response.status != 200 {
        return Err(AppError::InvalidInput(format!(
            "webhook batch control failed: HTTP {}: {}",
            response.status,
            response.body.trim()
        )));
    }
    let state: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
        AppError::InvalidInput(format!(
            "webhook batch control returned invalid JSON: {error}"
        ))
    })?;
    let state = state.as_object().ok_or_else(|| {
        AppError::InvalidInput("webhook batch control returned a non-object response".to_string())
    })?;
    let cron_job = state
        .get("cron_job")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "webhook batch control response is missing 'cron_job'".to_string(),
            )
        })?;
    let running = state
        .get("running")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let running_note = if running {
        " (a batched run is in progress)"
    } else {
        ""
    };
    if action == "flush" {
        let flushed = state
            .get("flushed")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let started = state
            .get("started")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if started {
            return Ok(format!(
                "  Started a run of '{cron_job}' with {flushed} queued event(s).\n"
            ));
        }
        if flushed > 0 {
            return Ok(format!(
                "  {flushed} queued event(s) will start as soon as the current run of '{cron_job}' finishes.\n"
            ));
        }
        return Ok(format!("  Nothing queued for '{name}'{running_note}.\n"));
    }
    let pending = state
        .get("pending")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "webhook batch control response is missing 'pending'".to_string(),
            )
        })?;
    let mut output =
        format!("  {name}: {pending} event(s) waiting for '{cron_job}'{running_note}\n");
    if let Some(ids) = state
        .get("delivery_ids")
        .and_then(serde_json::Value::as_array)
    {
        for id in ids {
            if let Some(id) = id.as_str() {
                output.push_str(&format!("    - {id}\n"));
            }
        }
    }
    Ok(output)
}

fn load_webhook_subscriptions(home: &ProfileHome) -> serde_json::Value {
    let path = home.home.join("webhook_subscriptions.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return json!({});
    };
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_else(|_| json!({}))
}

fn webhook_setup_hint(home: &ProfileHome) -> String {
    let home_display = home.home.display();
    format!(
        "Webhook platform is not enabled. To set it up:

  1. Run the gateway setup wizard:
     hermex gateway setup

  2. Or manually add to {home_display}/config.yaml:
     platforms:
       webhook:
         enabled: true
         extra:
           port: 8644
           secret: \"your-global-hmac-secret\"

  3. Or set environment variables in {home_display}/.env:
     WEBHOOK_ENABLED=true
     WEBHOOK_PORT=8644
     WEBHOOK_SECRET=your-global-secret

  Then start the gateway: hermex gateway run"
    )
}

fn webhook_base_url(webhook_config: Option<&serde_yaml::Value>) -> String {
    let extra = webhook_config.and_then(|webhook| webhook.get("extra"));
    let raw_host = extra
        .and_then(|extra| extra.get("host"))
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("");
    let host = if raw_host.is_empty() || raw_host == "0.0.0.0" || raw_host == "::" {
        "localhost"
    } else {
        raw_host
    };
    let display_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let port = extra
        .and_then(|extra| extra.get("port"))
        .and_then(|port| {
            port.as_u64()
                .or_else(|| port.as_str().and_then(|value| value.trim().parse().ok()))
        })
        .unwrap_or(8644);
    format!("http://{display_host}:{port}")
}

/// Upstream `ConfigIgnoredError` refusal: a run that ignores user config
/// serves built-in defaults, so a settings-changing command is refused
/// instead of editing a view that is not the file.
pub(crate) fn config_ignored_error() -> AppError {
    AppError::InvalidInput(
        "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): \
         start Hermex without it to change settings"
            .to_owned(),
    )
}

fn dashboard_command(home: &ProfileHome, args: DashboardArgs) -> Result<String, AppError> {
    if args.stop || args.status {
        return Err(AppError::InvalidInput(
            "dashboard --stop/--status is not available in this candidate; run the dashboard in the foreground".to_owned(),
        ));
    }
    let bind: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .map_err(|error| {
            AppError::InvalidInput(format!("invalid dashboard bind address: {error}"))
        })?;
    home.ensure()?;
    let mut config = crate::web_server::WebServerConfig::new(home.clone());
    config.bind_addr = bind;
    let home_for_file = home.home.clone();
    let no_open = args.no_open;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::Gateway(format!("runtime initialization failed: {error}")))?;
    runtime.block_on(async move {
        let server = crate::web_server::WebServer::new(config).bind().await?;
        let addr = server.local_addr();
        let url = format!("http://{addr}/dashboard?token={}", server.token());
        let url_file = home_for_file.join("dashboard.url");
        let _ = fs::write(&url_file, format!("{url}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&url_file, fs::Permissions::from_mode(0o600));
        }
        println!("Hermex dashboard: {url}");
        if !no_open {
            open_dashboard_browser(&url);
        }
        server.run().await.map(|_| String::new())
    })
}

fn open_dashboard_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = crate::util::hidden_command("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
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
                    GatewayProviderConfig::new(base_url, model)
                        .with_provider("custom")
                        .with_profile_home(home.clone())
                        .with_timeouts(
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
        ConfigCommand::Show => show_configuration(home, ignore),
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
            families::edit_config(home, ignore)
        }
        ConfigCommand::Migrate => {
            if ignore {
                return Err(config_ignored_error());
            }
            families::migrate_config(home)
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
            Some(
                ProfileCommand::Create { .. }
                    | ProfileCommand::Use { .. }
                    | ProfileCommand::Delete { .. }
                    | ProfileCommand::Import { .. }
                    | ProfileCommand::Rename { .. }
                    | ProfileCommand::Describe { .. }
                    | ProfileCommand::Alias { .. }
                    | ProfileCommand::PurgeIdentity { .. }
                    | ProfileCommand::MigrateIdentity { .. }
                    | ProfileCommand::Install { .. }
                    | ProfileCommand::Update { .. }
            )
        )
    {
        return Err(config_ignored_error());
    }
    match command.unwrap_or(ProfileCommand::Show { name: None }) {
        ProfileCommand::Show { name } => {
            let target = match name {
                Some(name) => crate::profile_lifecycle::profile_home(&home.root, &name)?,
                None => home.clone(),
            };
            if !target.home.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "Profile '{}' does not exist.",
                    target.name
                )));
            }
            Ok(format!(
                "name: {}\nhome: {}\nroot: {}\n",
                target.name,
                target.home.display(),
                target.root.display()
            ))
        }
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
        ProfileCommand::List => Ok(profile_list_output(home)?),
        ProfileCommand::Delete { name, yes } => {
            if !yes {
                return Err(AppError::InvalidInput(
                    "profile delete requires --yes (interactive confirmation is unavailable in this command)."
                        .to_owned(),
                ));
            }
            let path = crate::profile_lifecycle::delete_profile(&home.root, &name)?;
            Ok(format!("Deleted profile '{name}' ({})\n", path.display()))
        }
        ProfileCommand::Export { name, output } => {
            let output = match output {
                Some(path) => path,
                None => crate::profile_lifecycle::default_export_path(home, &name)?,
            };
            let path = crate::profile_lifecycle::export_profile(home, &name, &output)?;
            Ok(format!("✓ Exported '{name}' to {}\n", path.display()))
        }
        ProfileCommand::Import {
            archive,
            import_name,
        } => {
            let profile = crate::profile_lifecycle::import_profile(
                &home.root,
                &archive,
                import_name.as_deref(),
            )?;
            Ok(format!(
                "✓ Imported profile '{}' at {}\n",
                profile.name,
                profile.home.display()
            ))
        }
        ProfileCommand::Rename { old_name, new_name } => {
            let renamed =
                crate::profile_lifecycle::rename_profile(&home.root, &old_name, &new_name)?;
            if old_name.trim() == "default" {
                Ok(format!("Display name set: {new_name}\n"))
            } else {
                Ok(format!(
                    "Profile renamed: {old_name} -> {new_name}\nPath: {}\n",
                    renamed.home.display()
                ))
            }
        }
        ProfileCommand::Alias {
            name,
            remove,
            alias_name,
        } => profile_alias_command(home, &name, remove, alias_name.as_deref()),
        ProfileCommand::PurgeIdentity { profile_name } => {
            crate::profile_lifecycle::purge_profile_identity(&home.root, &profile_name)
        }
        ProfileCommand::MigrateIdentity { old_name, new_name } => {
            crate::profile_lifecycle::migrate_profile_identity(&home.root, &old_name, &new_name)
        }
        ProfileCommand::Install {
            source,
            install_name,
            alias,
            force,
            yes,
        } => {
            let workdir = std::env::temp_dir().join(format!(
                "hermex_dist_preview_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&workdir)?;
            let preview = crate::profile_distribution::plan_install(
                &home.root,
                &source,
                &workdir,
                install_name.as_deref(),
            );
            let _ = std::fs::remove_dir_all(&workdir);
            let preview = preview?;
            let plan_text = crate::profile_distribution::render_install_plan(&preview);
            if !yes {
                return Err(AppError::InvalidInput(format!(
                    "{plan_text}\nprofile install requires --yes (-y) to proceed non-interactively."
                )));
            }
            let plan = crate::profile_distribution::install_distribution(
                &home.root,
                &source,
                install_name.as_deref(),
                force,
                alias,
            )?;
            Ok(format!(
                "{plan_text}{}",
                crate::profile_distribution::render_install_success(&plan)
            ))
        }
        ProfileCommand::Update {
            profile_name,
            force_config,
            yes,
        } => {
            let target = crate::profile_lifecycle::profile_home(&home.root, &profile_name)?;
            let current = crate::profile_distribution::read_manifest(&target.home)?;
            if !yes {
                let source = current
                    .as_ref()
                    .map(|manifest| manifest.source.as_str())
                    .unwrap_or("(no source)");
                let version = current
                    .as_ref()
                    .map(|manifest| manifest.version.as_str())
                    .unwrap_or("?");
                return Err(AppError::InvalidInput(format!(
                    "\nUpdate '{}' from: {source}\n  Currently at version {version}\n  {}\n  User data (memories, sessions, auth, .env) will NOT be touched.\nprofile update requires --yes (-y) to proceed non-interactively.",
                    target.name,
                    if force_config {
                        "--force-config set: config.yaml WILL be overwritten."
                    } else {
                        "config.yaml will be preserved (pass --force-config to overwrite)."
                    }
                )));
            }
            let plan = crate::profile_distribution::update_distribution(
                &home.root,
                &profile_name,
                force_config,
            )?;
            Ok(crate::profile_distribution::render_update_success(&plan))
        }
        ProfileCommand::Info { profile_name } => {
            crate::profile_distribution::profile_info_output(&home.root, &profile_name)
        }
        ProfileCommand::Describe {
            name,
            text,
            auto,
            overwrite: _,
            all_missing,
        } => {
            if all_missing && !auto {
                return Err(AppError::InvalidInput(
                    "profile describe: --all requires --auto".to_owned(),
                ));
            }
            if all_missing && (name.is_some() || text.is_some()) {
                return Err(AppError::InvalidInput(
                    "profile describe: --all is mutually exclusive with a profile name / --text"
                        .to_owned(),
                ));
            }
            if name.is_none() && !all_missing {
                return Err(AppError::InvalidInput(
                    "profile describe: profile name is required (or --all --auto)".to_owned(),
                ));
            }
            if text.is_some() && auto {
                return Err(AppError::InvalidInput(
                    "profile describe: --text is mutually exclusive with --auto".to_owned(),
                ));
            }
            if auto {
                return Err(AppError::InvalidInput(
                    "Auto-description requires a configured auxiliary model.".to_owned(),
                ));
            }
            let name = name.expect("validated profile name");
            let target = crate::profile_lifecycle::profile_home(&home.root, &name)?;
            if !target.home.is_dir() {
                return Err(AppError::InvalidInput(format!(
                    "Error: profile '{name}' not found"
                )));
            }
            let meta_path = target.home.join("profile.yaml");
            let mut meta = fs::read_to_string(&meta_path)
                .ok()
                .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
                .unwrap_or_else(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
            if !meta.is_mapping() {
                meta = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
            }
            let meta_map = meta.as_mapping_mut().expect("mapping");
            if let Some(text) = text {
                meta_map.insert(
                    serde_yaml::Value::String("description".to_owned()),
                    serde_yaml::Value::String(text.clone()),
                );
                meta_map.insert(
                    serde_yaml::Value::String("description_auto".to_owned()),
                    serde_yaml::Value::Bool(false),
                );
                config::atomic_write(&meta_path, &meta)?;
                return Ok(format!("Description updated for '{name}'.\n"));
            }
            let description = meta_map
                .get(serde_yaml::Value::String("description".to_owned()))
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("")
                .to_owned();
            if description.is_empty() {
                Ok(format!("(no description set for '{name}')\n"))
            } else {
                let auto = meta_map
                    .get(serde_yaml::Value::String("description_auto".to_owned()))
                    .and_then(serde_yaml::Value::as_bool)
                    .unwrap_or(false);
                Ok(format!(
                    "{}{description}\n",
                    if auto { "[auto] " } else { "" }
                ))
            }
        }
    }
}

fn profile_wrapper_dir() -> Result<PathBuf, AppError> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            AppError::Config("cannot resolve the home directory for profile aliases".to_owned())
        })?;
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if std::env::var_os("HOME").is_none() || home == PathBuf::from(profile) {
                return Ok(home.join(".local").join("bin"));
            }
        }
    }
    Ok(home.join(".local").join("bin"))
}

fn profile_wrapper_path(alias: &str) -> Result<PathBuf, AppError> {
    let dir = profile_wrapper_dir()?;
    #[cfg(windows)]
    {
        Ok(dir.join(format!("{alias}.bat")))
    }
    #[cfg(not(windows))]
    {
        Ok(dir.join(alias))
    }
}

fn profile_wrapper_is_ours(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut buffer = [0u8; 8192];
    let Ok(read) = file.read(&mut buffer) else {
        return false;
    };
    let text = String::from_utf8_lossy(&buffer[..read]);
    text.contains("hermex -p") || text.contains("hermes -p")
}

pub(crate) fn profile_alias_command(
    home: &ProfileHome,
    name: &str,
    remove: bool,
    alias_name: Option<&str>,
) -> Result<String, AppError> {
    let alias = alias_name.unwrap_or(name).trim().to_ascii_lowercase();
    validate_profile_name(&alias)?;
    let wrapper = profile_wrapper_path(&alias)?;
    if remove {
        if !wrapper.is_file() || !profile_wrapper_is_ours(&wrapper) {
            return Ok(format!("No alias '{}' found to remove.\n", alias));
        }
        fs::remove_file(&wrapper)?;
        return Ok(format!("✓ Removed alias '{alias}'\n"));
    }
    let target = crate::profile_lifecycle::profile_home(&home.root, name)?;
    if !target.home.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "Profile '{name}' does not exist. Create it with: hermex profile create {name}"
        )));
    }
    if wrapper.is_file() && !profile_wrapper_is_ours(&wrapper) {
        return Err(AppError::InvalidInput(format!(
            "'{alias}' conflicts with an existing file ({})",
            wrapper.display()
        )));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        let names: Vec<String> = if cfg!(windows) {
            vec![
                format!("{alias}.bat"),
                format!("{alias}.cmd"),
                format!("{alias}.exe"),
                alias.clone(),
            ]
        } else {
            vec![alias.clone()]
        };
        for dir in std::env::split_paths(&paths) {
            for candidate_name in &names {
                let candidate = dir.join(candidate_name);
                if candidate.is_file() && candidate != wrapper {
                    return Err(AppError::InvalidInput(format!(
                        "'{alias}' conflicts with an existing command ({})",
                        candidate.display()
                    )));
                }
            }
        }
    }
    if let Some(parent) = wrapper.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    let contents = format!("@echo off\r\nhermex -p {} %*\r\n", target.name);
    #[cfg(not(windows))]
    let contents = format!(
        "#!/bin/sh\nexec hermex -p {} \"$@\"\n",
        shell_quote(&target.name)
    );
    fs::write(&wrapper, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&wrapper)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&wrapper, permissions)?;
    }
    let mut output = format!("✓ Alias created: {}\n", wrapper.display());
    let in_path = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir == wrapper.parent().unwrap_or(Path::new("")))
    });
    if !in_path {
        if let Some(parent) = wrapper.parent() {
            output.push_str(&format!("⚠ {} is not in your PATH.\n", parent.display()));
        }
    }
    Ok(output)
}

#[cfg(not(windows))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn sessions_command(
    home: &ProfileHome,
    command: Option<SessionsCommand>,
) -> Result<String, AppError> {
    families::sessions_command(home, command.unwrap_or(SessionsCommand::List { limit: 20 }))
}

fn project_command(home: &ProfileHome, args: ProjectArgs) -> Result<String, AppError> {
    let (arguments, human) = match args.command {
        None => {
            return Ok("Usage: hermex project <list|create|switch>\n".to_owned());
        }
        Some(ProjectCommand::List { json }) => (json!({"action": "list"}), !json),
        Some(ProjectCommand::Create { name, path }) => {
            let mut value = json!({"action": "create", "name": name});
            if let Some(path) = path {
                value["path"] = json!(path);
            }
            (value, false)
        }
        Some(ProjectCommand::Show { name }) => (json!({"action": "show", "name": name}), false),
        Some(ProjectCommand::Switch { name }) => (json!({"action": "switch", "name": name}), false),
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
    if human {
        let value: serde_json::Value = serde_json::from_str(&outcome.content)
            .map_err(|error| AppError::Config(format!("project list: {error}")))?;
        if value["projects"]
            .as_array()
            .map(|projects| projects.is_empty())
            .unwrap_or(true)
        {
            return Ok("No projects yet. Create one with `hermex project create <name>`.\n".into());
        }
        let rows = value["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|project| {
                vec![
                    project["name"].as_str().unwrap_or("").to_owned(),
                    project["slug"].as_str().unwrap_or("").to_owned(),
                    project["status"].as_str().unwrap_or("").to_owned(),
                    project["path"].as_str().unwrap_or("").to_owned(),
                ]
            })
            .collect::<Vec<_>>();
        return Ok(table(&["NAME", "SLUG", "STATUS", "PATH"], &rows));
    }
    Ok(format!("{}\n", outcome.content))
}

fn tools_command(home: &ProfileHome, args: ToolsArgs) -> Result<String, AppError> {
    // One call per process: a background child would be unreachable (and is
    // reaped) once this runtime drops, so `terminal` refuses the spawn here.
    let runtime =
        tools::ToolRuntime::production_for_home(home.clone()).without_background_processes();
    match args.command {
        ToolsCommand::List { json } => {
            if !json {
                return Err(AppError::OracleFailure(
                    frontdoor::tools_list_failure()
                        .trim_end_matches('\n')
                        .to_owned(),
                ));
            }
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
        PluginsCommand::List => Err(AppError::OracleFailure(
            frontdoor::plugins_list_failure()
                .trim_end_matches('\n')
                .to_owned(),
        )),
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

fn chat(home: &ProfileHome, ignore: bool, mut args: ChatArgs) -> Result<String, AppError> {
    if args.worktree {
        let (path, label) = repl::repl_create_worktree(home)?;
        std::env::set_current_dir(&path).map_err(|error| {
            AppError::InvalidInput(format!(
                "worktree {label}: cannot enter {}: {error}",
                path.display()
            ))
        })?;
    }
    if args.yolo {
        std::env::set_var("HERMEX_YOLO", "1");
    }
    if args.safe_mode {
        std::env::set_var("HERMEX_SAFE_MODE", "1");
    }
    if args.verbose > 0 {
        std::env::set_var("HERMEX_VERBOSE", args.verbose.to_string());
    }
    if let Some(reasoning) = args.reasoning.as_deref() {
        if crate::agent::ReasoningConfig::parse(&serde_json::Value::String(reasoning.to_owned()))
            .is_none()
        {
            return Err(AppError::InvalidInput(format!(
                "Unknown reasoning level: {reasoning}. Use none, minimal, low, medium, high, xhigh, max, or ultra."
            )));
        }
        std::env::set_var("HERMEX_REASONING", reasoning);
    }
    if let Some(toolsets) = args.toolsets.as_deref() {
        std::env::set_var("HERMEX_TOOLSETS", toolsets);
    }
    if !args.skills.is_empty() {
        std::env::set_var("HERMEX_SKILLS", args.skills.join(","));
    }
    if let Some(api_key) = args.api_key.as_deref() {
        let provider_hint = args.provider.as_deref().unwrap_or("");
        let canonical = provider::runtime::canonical_provider(provider_hint);
        if let Some(entry) = crate::provider::catalog::find(&canonical) {
            for name in &entry.api_key_env_vars {
                std::env::set_var(name, api_key);
            }
        }
    }
    if !args.image.is_empty() {
        std::env::set_var("HERMEX_IMAGES", args.image.join(","));
    }
    if let Some((_, reason)) = crate::estop::state(home) {
        let detail = reason
            .map(|reason| format!(" — reason: {reason}"))
            .unwrap_or_default();
        return Err(AppError::InvalidInput(format!(
            "Hermex is paused{detail}. Run `hermex resume` to lift the pause."
        )));
    }
    if let Some(dir) = args.in_dir.clone() {
        std::env::set_current_dir(&dir).map_err(|error| {
            AppError::InvalidInput(format!("--in {dir}: cannot change directory: {error}"))
        })?;
    }
    if args.resume.is_none() {
        if let Some(session) = args.continue_session.clone() {
            args.resume = Some(session);
        }
    }
    let wants_repl = args.query.is_none()
        && args.query_file.is_none()
        && (args.repl || args.tui || args.native || std::io::stdin().is_terminal());
    if wants_repl {
        let route = provider::route_with_base_url(
            &config::load(home, ignore)?,
            args.provider.as_deref(),
            args.model.as_deref(),
            args.base_url.as_deref(),
        )?;
        let agent = Agent::open(home.clone(), route)?;
        return repl::run(home, ignore, agent, args);
    }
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
    let (session, response) = if !args.no_tools {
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
        OutputFormat::StreamJson => Ok(serde_json::to_string(
            &json!({"type":"final","session_id":session,"content":response}),
        )
        .unwrap()
            + "\n"),
        OutputFormat::Text if args.json => Ok(serde_json::to_string(
            &json!({"type":"final","session_id":session,"content":response}),
        )
        .unwrap()
            + "\n"),
        OutputFormat::Text if args.quiet || args.oneshot => Ok(format!("{response}\n")),
        OutputFormat::Text => Ok(format!("{response}\nSession: {session}\n")),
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

/// Create a private (0700) directory tree under the profile root.
pub(super) fn ensure_private_dir(home: &ProfileHome, path: &Path) -> Result<(), AppError> {
    crate::home::ensure_private_tree(path, Some(&home.root))
}

/// Atomically write a pretty JSON document into a private directory.
pub(super) fn atomic_json_write(path: &Path, value: &serde_json::Value) -> Result<(), AppError> {
    let text =
        serde_json::to_string_pretty(value).map_err(|error| AppError::Config(error.to_string()))?;
    atomic_text_write(path, &(text + "\n"))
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

/// `hermes config show`: the oracle's read-only summary block. Defaults are
/// the oracle's (`config_show.py`), so a fresh profile home renders exactly
/// the recorded text while a populated config still reports its own values.
fn show_configuration(home: &ProfileHome, ignore: bool) -> Result<String, AppError> {
    let config_value = config::load(home, ignore)?;
    let section = |out: &mut String, title: &str| {
        out.push('\n');
        out.push_str("◆ ");
        out.push_str(title);
        out.push('\n');
    };
    let mut out = String::new();
    out.push('\n');
    out.push_str("┌─────────────────────────────────────────────────────────┐\n");
    out.push_str("│              ☤ Hermex Configuration                    │\n");
    out.push_str("└─────────────────────────────────────────────────────────┘\n");

    section(&mut out, "Paths");
    out.push_str(&format!(
        "  Config:       {}\n",
        home.config_path().display()
    ));
    out.push_str(&format!("  Secrets:      {}\n", home.env_path().display()));
    out.push_str(&format!("  Install:      {}\n", frontdoor::INSTALL_DIR));

    section(&mut out, "API Keys");
    for (env_key, label) in [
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
    ] {
        out.push_str(&format!(
            "  {label:<14} {}\n",
            display_secret(env_value(home, env_key).as_deref())
        ));
    }

    section(&mut out, "Model");
    let model = config_value.get("model");
    let model_text = match model {
        None => "not set".to_owned(),
        Some(serde_yaml::Value::String(text)) => text.clone(),
        Some(value) => python_repr(value),
    };
    out.push_str(&format!("  Model:        {model_text}\n"));
    let max_turns = config_value
        .get("agent")
        .and_then(|agent| agent.get("max_turns"))
        .cloned()
        .unwrap_or(serde_yaml::Value::Null);
    out.push_str(&format!("  Max turns:    {}\n", python_repr(&max_turns)));

    section(&mut out, "Display");
    let display = config_value.get("display");
    let show_reasoning = yaml_bool(display, "show_reasoning", true);
    let bell_complete = yaml_bool(display, "bell_on_complete", false);
    let bell_prompt = yaml_bool(display, "bell_on_prompt", false);
    let preview = display.and_then(|display| display.get("user_message_preview"));
    let first_lines = preview
        .and_then(|preview| preview.get("first_lines"))
        .and_then(serde_yaml::Value::as_u64)
        .unwrap_or(2);
    let last_lines = preview
        .and_then(|preview| preview.get("last_lines"))
        .and_then(serde_yaml::Value::as_u64)
        .unwrap_or(2);
    let personality = display
        .and_then(|display| display.get("personality"))
        .and_then(serde_yaml::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("none");
    out.push_str(&format!("  Personality:  {personality}\n"));
    out.push_str(&format!(
        "  Reasoning:    {}\n",
        if show_reasoning { "on" } else { "off" }
    ));
    out.push_str(&format!(
        "  Bell:         complete={}, prompt={}\n",
        if bell_complete { "on" } else { "off" },
        if bell_prompt { "on" } else { "off" }
    ));
    out.push_str(&format!(
        "  User preview: first {first_lines} line(s), last {last_lines} line(s)\n"
    ));

    section(&mut out, "Terminal");
    let terminal = config_value.get("terminal");
    let backend = terminal
        .and_then(|terminal| terminal.get("backend"))
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("local");
    let working_dir = terminal
        .and_then(|terminal| terminal.get("cwd"))
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or(".");
    let timeout = terminal
        .and_then(|terminal| terminal.get("timeout"))
        .and_then(serde_yaml::Value::as_u64)
        .unwrap_or(180);
    out.push_str(&format!("  Backend:      {backend}\n"));
    out.push_str(&format!("  Working dir:  {working_dir}\n"));
    out.push_str(&format!("  Timeout:      {timeout}s\n"));

    section(&mut out, "Timezone");
    let timezone = config_value
        .get("timezone")
        .and_then(serde_yaml::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("(server-local)");
    out.push_str(&format!("  Timezone:     {timezone}\n"));

    section(&mut out, "Context Compression");
    let compression = config_value.get("compression");
    let enabled = yaml_bool(compression, "enabled", true);
    out.push_str(&format!(
        "  Enabled:      {}\n",
        if enabled { "yes" } else { "no" }
    ));
    if enabled {
        let threshold = compression
            .and_then(|compression| compression.get("threshold"))
            .and_then(serde_yaml::Value::as_f64)
            .unwrap_or(0.50);
        let target_ratio = compression
            .and_then(|compression| compression.get("target_ratio"))
            .and_then(serde_yaml::Value::as_f64)
            .unwrap_or(0.20);
        let protect_last = compression
            .and_then(|compression| compression.get("protect_last_n"))
            .and_then(serde_yaml::Value::as_u64)
            .unwrap_or(20);
        let protect_first = compression
            .and_then(|compression| compression.get("protect_first_n"))
            .and_then(serde_yaml::Value::as_u64)
            .unwrap_or(3);
        let compression_model = config_value
            .get("auxiliary")
            .and_then(|auxiliary| auxiliary.get("compression"))
            .and_then(|compression| compression.get("model"))
            .and_then(serde_yaml::Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("(auto)");
        out.push_str(&format!("  Threshold:    {:.0}%\n", threshold * 100.0));
        out.push_str(&format!(
            "  Target ratio: {:.0}% of threshold preserved\n",
            target_ratio * 100.0
        ));
        out.push_str(&format!("  Protect last: {protect_last} messages\n"));
        out.push_str(&format!(
            "  Protect first: {protect_first} non-system head messages\n"
        ));
        out.push_str(&format!("  Model:        {compression_model}\n"));
    }

    section(&mut out, "Messaging Platforms");
    for (label, env_key) in [
        ("Telegram:", "TELEGRAM_BOT_TOKEN"),
        ("Discord:", "DISCORD_BOT_TOKEN"),
    ] {
        let state = if env_value(home, env_key).is_some() {
            "configured"
        } else {
            "not configured"
        };
        out.push_str(&format!("  {label:<13} {state}\n"));
    }

    out.push('\n');
    out.push_str(&"─".repeat(60));
    out.push('\n');
    out.push_str("  hermex config edit     # Edit config file\n");
    out.push_str("  hermex config set <key> <value>\n");
    out.push_str("  hermex setup           # Run setup wizard\n");
    out.push('\n');
    Ok(out)
}

fn yaml_bool(value: Option<&serde_yaml::Value>, key: &str, fallback: bool) -> bool {
    value
        .and_then(|value| value.get(key))
        .and_then(serde_yaml::Value::as_bool)
        .unwrap_or(fallback)
}

/// `hermes profile list`: the oracle's fixed-width table.
fn profile_list_output(home: &ProfileHome) -> Result<String, AppError> {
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
        for entry in fs::read_dir(&profiles)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && validate_profile_name(&entry.file_name().to_string_lossy()).is_ok()
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    let mut out = format!(
        "\n {:16} {:28} {:12} {:12} {}\n",
        "Profile", "Model", "Gateway", "Alias", "Distribution"
    );
    out.push_str(&format!(
        " {}    {}    {}    {}    {}\n",
        "─".repeat(15),
        "─".repeat(27),
        "─".repeat(11),
        "─".repeat(11),
        "─".repeat(20)
    ));
    for name in names {
        let marker = if name == home.name { " ◆" } else { "  " };
        let profile_home = if name == "default" {
            home.root.join("config.yaml")
        } else {
            profiles.join(&name).join("config.yaml")
        };
        let model = profile_model(&profile_home);
        out.push_str(&format!(
            "{marker}{name:<15} {:<28} {:<12} {:<12} {}\n",
            model, "stopped", "—", "—"
        ));
    }
    out.push('\n');
    Ok(out)
}

fn profile_model(config_path: &Path) -> String {
    let Ok(text) = fs::read_to_string(config_path) else {
        return "—".to_owned();
    };
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return "—".to_owned();
    };
    let model = match value.get("model") {
        Some(serde_yaml::Value::String(model)) => model.clone(),
        Some(serde_yaml::Value::Mapping(mapping)) => mapping
            .get(&serde_yaml::Value::String("default".into()))
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    let model = model.chars().take(26).collect::<String>();
    if model.is_empty() {
        "—".to_owned()
    } else {
        model
    }
}

/// Read a credential from the process environment or the profile's `.env`,
/// mirroring the oracle's `get_env_value` lookup.
fn env_value(home: &ProfileHome, key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key) {
        if !value.is_empty() {
            return Some(value);
        }
    }
    let text = fs::read_to_string(home.env_path()).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// The oracle's `mask_secret(value, head=4, tail=4, floor=12, placeholder="***")`.
fn display_secret(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "(not set)".to_owned();
    };
    let value = value
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    let length = value.chars().count();
    if length == 0 {
        "(not set)".to_owned()
    } else if length < 12 {
        "***".to_owned()
    } else {
        let head = value.chars().take(4).collect::<String>();
        let tail = value
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        format!("{head}...{tail}")
    }
}

/// Python's `repr` for the config subtrees `config show` prints inline.
fn python_repr(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::Null => "None".to_owned(),
        serde_yaml::Value::Bool(value) => {
            if *value {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        serde_yaml::Value::Number(number) => number.to_string(),
        serde_yaml::Value::String(text) => format!("'{text}'"),
        serde_yaml::Value::Sequence(items) => format!(
            "[{}]",
            items.iter().map(python_repr).collect::<Vec<_>>().join(", ")
        ),
        serde_yaml::Value::Mapping(mapping) => format!(
            "{{{}}}",
            mapping
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(key), python_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        serde_yaml::Value::Tagged(tagged) => python_repr(&tagged.value),
    }
}

fn kanban_command(home: &ProfileHome, args: KanbanArgs) -> Result<String, AppError> {
    let runtime =
        tools::ToolRuntime::production_for_home(home.clone()).without_background_processes();
    let mut arguments = json!({});
    if let Some(board) = &args.board {
        arguments["board"] = json!(board);
    }
    let dispatch = |arguments: &serde_json::Value| {
        let outcome = runtime.dispatch(
            tools::DispatchRequest::new("kanban_list", &arguments.to_string())
                .scope(tools::Scope::Local),
        );
        if outcome.status != tools::DispatchStatus::Ok {
            let code = outcome.code.map(|code| code.as_str()).unwrap_or("internal");
            return Err(AppError::InvalidInput(format!(
                "kanban board {} ({code}): {}",
                outcome.status.as_str(),
                outcome.content
            )));
        }
        serde_json::from_str::<serde_json::Value>(&outcome.content)
            .map_err(|error| AppError::Config(format!("kanban board: {error}")))
    };
    match args.command {
        None => Ok(frontdoor::kanban_help().to_owned()),
        Some(KanbanCommand::Init) => {
            dispatch(&arguments)?;
            let mut out = format!(
                "Kanban DB initialized at {}\n\n",
                home.home.join("kanban.db").display()
            );
            let profiles = profile_names(home)?;
            out.push_str(&format!(
                "Discovered {} profile(s) on disk; any of these can be an --assignee:\n",
                profiles.len()
            ));
            for name in &profiles {
                out.push_str(&format!("  {name}\n"));
            }
            out.push_str(
                "\nNext step: start the gateway so ready tasks actually get picked up.\n  hermex gateway start\n\nThe gateway hosts an embedded dispatcher that ticks every 60 seconds\nby default (config: kanban.dispatch_interval_seconds). Without a\nrunning gateway, tasks stay in 'ready' forever.\n",
            );
            Ok(out)
        }
        Some(KanbanCommand::List | KanbanCommand::Ls) => {
            let board = dispatch(&arguments)?;
            let tasks = board["tasks"].as_array().cloned().unwrap_or_default();
            if tasks.is_empty() {
                return Ok("(no matching tasks)\n".to_owned());
            }
            let rows = tasks
                .iter()
                .map(|task| {
                    vec![
                        task["id"].as_str().unwrap_or("").to_owned(),
                        task["status"].as_str().unwrap_or("").to_owned(),
                        task["title"].as_str().unwrap_or("").to_owned(),
                    ]
                })
                .collect::<Vec<_>>();
            Ok(table(&["ID", "STATUS", "TITLE"], &rows))
        }
        Some(KanbanCommand::Other(tokens)) => {
            let name = tokens.first().map(String::as_str).unwrap_or("subcommand");
            Err(AppError::InvalidInput(format!(
                "kanban {name}: not available in this candidate (no ported backing surface); \
                 `hermex kanban --help` lists the oracle subcommands"
            )))
        }
    }
}

fn profile_names(home: &ProfileHome) -> Result<Vec<String>, AppError> {
    let mut names = vec!["default".to_owned()];
    let profiles = home.root.join("profiles");
    if profiles.is_dir() {
        for entry in fs::read_dir(&profiles)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && validate_profile_name(&entry.file_name().to_string_lossy()).is_ok()
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}
