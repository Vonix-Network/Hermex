use crate::agent::Agent;
use crate::config;
use crate::error::AppError;
use crate::gateway::{GatewayConfig, GatewayServer};
use crate::home::{validate_profile_name, ProfileHome};
use crate::persistence::SessionStore;
use crate::provider;
use clap::{Args, Parser, Subcommand, ValueEnum};
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(
    name = "hermes",
    version = "1.0.0-dev",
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
    Doctor,
    Status,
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
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Path,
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
    match cli.command {
        None => Ok(help_text()),
        Some(Command::Config(args)) => config_command(&home, cli.ignore_user_config, args.command),
        Some(Command::Profile(args)) => profile_command(&home, args.command),
        Some(Command::Sessions(args)) => sessions_command(&home, args.command),
        Some(Command::Gateway(args)) => gateway_command(&home, args),
        Some(Command::Doctor) => doctor(&home, cli.ignore_user_config),
        Some(Command::Status) => status(&home, cli.ignore_user_config),
        Some(Command::Chat(args)) => chat(&home, cli.ignore_user_config, args),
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
        ConfigCommand::Set { key, value } => {
            home.ensure()?;
            config::set(home, &key, &value)?;
            Ok(format!("set {key}\n"))
        }
        ConfigCommand::Unset { key } => Ok(format!(
            "{}\n",
            if config::unset(home, &key)? {
                "unset"
            } else {
                "not set"
            }
        )),
    }
}

fn profile_command(
    home: &ProfileHome,
    command: Option<ProfileCommand>,
) -> Result<String, AppError> {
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
    let (session, response) = agent.chat(&query, args.resume.as_deref(), None)?;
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

fn doctor(home: &ProfileHome, ignore: bool) -> Result<String, AppError> {
    let config_result = config::load(home, ignore);
    let state_exists = home.state_path().exists();
    let mut checks = serde_json::Map::new();
    checks.insert(
        "home".into(),
        json!({"path": home.home, "profile": home.name}),
    );
    checks.insert(
        "config".into(),
        match config_result {
            Ok(_) => json!("ok"),
            Err(error) => json!({"error": error.to_string()}),
        },
    );
    checks.insert(
        "state_db".into(),
        json!({"path": home.state_path(), "exists": state_exists}),
    );
    Ok(serde_json::to_string_pretty(&checks).unwrap() + "\n")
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
    "Use `hermes --help` for help. Commands: chat, config, profile, sessions, gateway, doctor, status\n"
        .into()
}
