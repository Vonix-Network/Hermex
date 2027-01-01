//! `hermex auth` and `hermex logout`: pooled provider credentials and OAuth login.

use crate::config;
use crate::credential_pool::{self, PooledCredential};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::auth::{
    DeviceFlow, DeviceFlowConfig, HttpOAuthTransport, OAuthTokenStore, OAuthTokens, TokenLayout,
};
use crate::provider::runtime as provider_runtime;
use clap::{Args, Subcommand};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::time::Duration;

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    #[arg(long)]
    pub provider: Option<String>,
    #[arg(long = "portal-url")]
    pub portal_url: Option<String>,
    #[arg(long = "inference-url")]
    pub inference_url: Option<String>,
    #[arg(long = "client-id")]
    pub client_id: Option<String>,
    #[arg(long)]
    pub scope: Option<String>,
    #[arg(long = "no-browser")]
    pub no_browser: bool,
    #[arg(long)]
    pub timeout: Option<f64>,
    #[arg(long = "ca-bundle")]
    pub ca_bundle: Option<String>,
    #[arg(long)]
    pub insecure: bool,
}

#[derive(Debug, Args)]
pub struct LogoutArgs {
    /// Provider to log out from (default: active provider)
    #[arg(long)]
    pub provider: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Add a pooled credential
    Add {
        /// Provider id (for example: anthropic, openai-codex, openrouter)
        provider: String,
        /// Credential type to add
        #[arg(long = "type", value_name = "TYPE", value_parser = ["oauth", "api-key", "api_key"])]
        auth_type: Option<String>,
        /// Optional display label
        #[arg(long)]
        label: Option<String>,
        /// Place the new credential at this priority (0 = tried first under fill_first)
        #[arg(long)]
        priority: Option<i64>,
        /// API key value (otherwise prompted securely)
        #[arg(long = "api-key")]
        api_key: Option<String>,
        /// Nous portal base URL
        #[arg(long = "portal-url")]
        portal_url: Option<String>,
        /// Nous inference base URL
        #[arg(long = "inference-url")]
        inference_url: Option<String>,
        /// OAuth client id
        #[arg(long = "client-id")]
        client_id: Option<String>,
        /// OAuth scope override
        #[arg(long)]
        scope: Option<String>,
        /// Do not auto-open a browser for OAuth login
        #[arg(long = "no-browser")]
        no_browser: bool,
        /// openai-codex only: sign in with the browser PKCE flow instead of device code
        #[arg(long)]
        browser: bool,
        /// Force the OAuth consent prompt to issue a fresh refresh token
        #[arg(long = "force-consent")]
        force_consent: bool,
        /// OAuth/network timeout in seconds
        #[arg(long)]
        timeout: Option<f64>,
        /// Disable TLS verification for OAuth login
        #[arg(long)]
        insecure: bool,
        /// Custom CA bundle for OAuth login
        #[arg(long = "ca-bundle")]
        ca_bundle: Option<String>,
    },
    /// List pooled credentials
    List {
        /// Optional provider filter
        provider: Option<String>,
    },
    /// Remove a pooled credential by index, id, or label
    Remove {
        /// Provider id
        provider: String,
        /// Credential index, entry id, or exact label
        target: String,
    },
    /// Clear exhaustion status for a provider's credentials (all, or one target)
    Reset {
        /// Provider id
        provider: String,
        /// Optional credential index, entry id, or exact label
        target: Option<String>,
    },
    /// Move a pooled credential to a priority (0 = tried first under fill_first)
    Priority {
        /// Provider id
        provider: String,
        /// Credential index, entry id, or exact label
        target: String,
        /// New priority; others are renumbered
        priority: i64,
    },
    /// Refresh a pooled OAuth credential's tokens and clear its cooldown
    Refresh {
        /// Provider id
        provider: String,
        /// Credential index, entry id, or exact label
        target: Option<String>,
    },
    /// Show auth status for a provider
    Status {
        /// Provider id
        provider: String,
    },
    /// Log out a provider and clear stored auth state
    Logout {
        /// Provider id
        provider: String,
        /// Target account subject ID (for multi-account providers)
        #[arg(long)]
        sub: Option<String>,
    },
    /// Revoke provider account access and clear local credentials
    Disconnect {
        /// Provider id
        provider: String,
        /// Target account subject ID (for multi-account providers)
        #[arg(long)]
        sub: Option<String>,
    },
    /// Sign in with a Nous account, keeping your connectors
    Upgrade {
        /// Do not auto-open a browser for sign-in
        #[arg(long = "no-browser")]
        no_browser: bool,
        /// Network timeout in seconds
        #[arg(long)]
        timeout: Option<f64>,
    },
}

fn random_id() -> String {
    credential_pool::random_id().chars().take(6).collect()
}

fn normalized_provider(provider: &str) -> Result<String, AppError> {
    if let Some(message) = provider_runtime::removed_provider_message(provider) {
        return Err(AppError::InvalidInput(message.to_owned()));
    }
    let canonical = provider_runtime::canonical_provider(provider);
    if canonical.is_empty() {
        return Err(AppError::InvalidInput("provider id is required".into()));
    }
    let known = provider_runtime::supports(&canonical)
        || crate::provider::auth::ProviderFamily::from_id(&canonical).is_some()
        || canonical.starts_with(credential_pool::CUSTOM_POOL_PREFIX);
    if !known {
        return Err(AppError::InvalidInput(format!(
            "Unknown provider: {provider}. Available: anthropic, deepseek, fireworks, gemini, kimi-coding, minimax-oauth, ollama, openai-codex, openai-api, openrouter, xai, xai-oauth, zai"
        )));
    }
    Ok(canonical)
}

fn read_secret_line(prompt: &str) -> Result<String, AppError> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(AppError::Io)?;
    let value = line.trim().to_owned();
    if value.is_empty() {
        return Err(AppError::InvalidInput(
            "an API key is required (pass --api-key or enter one)".into(),
        ));
    }
    Ok(value)
}

fn read_confirmation(prompt: &str, default_yes: bool) -> bool {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line).unwrap_or(0);
    if read == 0 {
        return false;
    }
    let answer = line.trim().to_ascii_lowercase();
    if answer.is_empty() {
        default_yes
    } else {
        answer.starts_with('y')
    }
}

fn update_config_for_provider(
    home: &ProfileHome,
    provider: &str,
    base_url: Option<&str>,
) -> Result<String, AppError> {
    config::set(home, "model.provider", provider)?;
    let current = config::load(home, false)?;
    if config::get(&current, "model.default").is_none() {
        if let Some(default_model) = crate::provider::catalog::default_model(provider) {
            config::set(home, "model.default", default_model)?;
        }
    }
    if let Some(url) = base_url.filter(|url| !url.trim().is_empty()) {
        config::set(home, "model.base_url", url.trim())?;
    }
    Ok(home.config_path().display().to_string())
}

fn print_device_instructions(verification_uri: &str, user_code: &str) {
    println!("To continue, follow these steps:\n");
    println!("  1. Open this URL in your browser:");
    println!("     {verification_uri}\n");
    println!("  2. Enter this code:");
    println!("     {user_code}\n");
    println!("Waiting for sign-in... (press Ctrl+C to cancel)");
}

fn add_credential(home: &ProfileHome, provider: &str, args: &AddArgs) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let requested = args
        .auth_type
        .as_deref()
        .map(|value| value.to_ascii_lowercase().replace('_', "-"));
    let oauth_default = matches!(
        provider.as_str(),
        "openai-codex" | "xai-oauth" | "minimax-oauth" | "openrouter"
    );
    let auth_type = match requested.as_deref() {
        Some("api-key") => "api_key",
        Some("oauth") => "oauth",
        Some(_) => "api_key",
        None if oauth_default => "oauth",
        None => "api_key",
    };
    if args.insecure || args.ca_bundle.is_some() {
        eprintln!(
            "note: --insecure/--ca-bundle are not supported by this build; using the system trust store."
        );
    }
    if auth_type == "api_key" {
        let token = match args.api_key.clone() {
            Some(key) if !key.trim().is_empty() => key.trim().to_owned(),
            Some(_) => {
                return Err(AppError::InvalidInput("--api-key must not be empty".into()));
            }
            None if std::io::stdin().is_terminal() => {
                read_secret_line(&format!("API key for {provider}: "))?
            }
            None => {
                return Err(AppError::InvalidInput(
                    "an API key is required in non-interactive mode (pass --api-key)".into(),
                ));
            }
        };
        let mut pool = credential_pool::load_pool(home, &provider)?;
        let index = pool.entries().len() + 1;
        let label = args
            .label
            .clone()
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| {
                credential_pool::label_from_token(&token, &format!("{provider}-api-{index}"))
            });
        let mut entry = PooledCredential::new(provider.clone(), random_id(), token);
        entry.label = label.clone();
        entry.auth_type = credential_pool::AUTH_TYPE_API_KEY.to_owned();
        entry.source = credential_pool::SOURCE_MANUAL.to_owned();
        if let Some(base_url) = args
            .inference_url
            .clone()
            .or_else(|| provider_runtime::default_base_url(&provider))
        {
            if !base_url.trim().is_empty() {
                entry.base_url = Some(base_url);
            }
        }
        let entry = pool
            .add_entry(entry)
            .map_err(|error| AppError::Config(error.to_string()))?;
        let mut output = format!(
            "Added {provider} credential #{}: \"{}\"\n",
            pool.entries().len(),
            label
        );
        if let Some(priority) = args.priority {
            let mut pool = credential_pool::load_pool(home, &provider)?;
            if let Some(moved) = pool.move_entry(&entry.id, priority) {
                output.push_str(&format!(
                    "Placed {provider} credential \"{}\" at priority {}\n",
                    moved.label, moved.priority
                ));
            }
        }
        return Ok(output);
    }

    // ---- OAuth login ----
    match provider.as_str() {
        "openai-codex" => login_codex(home, args),
        "xai-oauth" => {
            let env = provider_runtime::profile_environment(home);
            let config = DeviceFlowConfig::xai_with_client_id(args.client_id.as_deref(), &env)
                .map_err(|error| AppError::Config(error.message().to_owned()))?;
            login_generic_device(home, "xai-oauth", TokenLayout::Nested, config, args)
        }
        "minimax-oauth" => login_minimax_oauth(home, args),
        "qwen-oauth" => login_qwen_external(home, args),
        "openrouter" => login_openrouter(home, args),
        other => Err(AppError::Provider(format!(
            "`hermex auth add {other} --type oauth` is not implemented for auth type oauth; pass --api-key or --type api-key."
        ))),
    }
}

type AddArgs = AuthCommandAddArgs;

/// Field bundle shared by the `add` subcommand (keeps the handler signature small).
#[derive(Clone, Debug)]
pub struct AuthCommandAddArgs {
    pub auth_type: Option<String>,
    pub label: Option<String>,
    pub priority: Option<i64>,
    pub api_key: Option<String>,
    pub portal_url: Option<String>,
    pub inference_url: Option<String>,
    pub client_id: Option<String>,
    pub scope: Option<String>,
    pub no_browser: bool,
    pub browser: bool,
    pub force_consent: bool,
    pub timeout: Option<f64>,
    pub insecure: bool,
    pub ca_bundle: Option<String>,
}

fn login_codex(home: &ProfileHome, args: &AddArgs) -> Result<String, AppError> {
    let mut output = String::new();
    // Already signed in with a non-expiring Hermex Codex token?
    if !args.force_consent {
        let store = OAuthTokenStore::new(home, "openai-codex", TokenLayout::Nested);
        if let Ok(Some(tokens)) = store.load() {
            let access = tokens.access_token().expose().to_owned();
            if !provider_runtime::codex_access_token_expiring(&access, 120) {
                provider_runtime::mark_provider_active_if_unset(home, "openai-codex")?;
                let path = update_config_for_provider(home, "openai-codex", None)?;
                provider_runtime::select_codex_default_model(home, &access);
                return Ok(format!(
                    "Already signed in to OpenAI Codex; reusing stored credentials.\n  Config updated: {path} (model.provider=openai-codex)\n"
                ));
            }
        }
    }
    // Adopt a Codex CLI login when present (upstream prompts; non-interactive adopts).
    if let Some((access, refresh)) = provider_runtime::codex_import_cli_tokens() {
        println!("Found existing Codex CLI credentials at ~/.codex/auth.json");
        let import = if std::io::stdin().is_terminal() {
            read_confirmation(
                "Import these credentials? (a separate login is recommended) [y/N]: ",
                false,
            )
        } else {
            true
        };
        if import {
            provider_runtime::codex_save_login(home, &access, &refresh)?;
            provider_runtime::mark_provider_active_if_unset(home, "openai-codex")?;
            let path = update_config_for_provider(home, "openai-codex", None)?;
            provider_runtime::select_codex_default_model(home, &access);
            output.push_str("Credentials imported.\n");
            output.push_str(&format!(
                "  Config updated: {path} (model.provider=openai-codex)\n"
            ));
            return Ok(output);
        }
    }
    if args.browser {
        // The Sign in with ChatGPT lane: a PKCE loopback flow on
        // http://127.0.0.1:<port>/auth/callback. No client secret, no API key.
        return login_chatgpt_plan(home, args);
    }
    let start = provider_runtime::codex_request_device_code(home, args.client_id.as_deref())?;
    output.push_str("To continue, follow these steps:\n\n");
    output.push_str("  1. Open this URL in your browser:\n");
    output.push_str(&format!("     {}\n\n", start.verification_uri));
    output.push_str("  2. Enter this code:\n");
    output.push_str(&format!("     {}\n\n", start.user_code));
    output.push_str("Waiting for sign-in... (press Ctrl+C to cancel)\n");
    print!("{output}");
    let _ = std::io::stdout().flush();
    let timeout = Duration::from_secs(
        args.timeout
            .map(|s| (s * 60.0) as u64)
            .unwrap_or(900)
            .max(30),
    );
    let (access, refresh) = provider_runtime::codex_poll_device_code(&start, timeout)?;
    provider_runtime::codex_save_login(home, &access, &refresh)?;
    provider_runtime::mark_provider_active_if_unset(home, "openai-codex")?;
    let path = update_config_for_provider(
        home,
        "openai-codex",
        Some(
            provider_runtime::default_base_url("openai-codex")
                .as_deref()
                .unwrap_or(""),
        ),
    )?;
    provider_runtime::select_codex_default_model(home, &access);
    Ok(format!(
        "\n✓ Logged in to openai-codex\n  Config updated: {path} (model.provider=openai-codex)\n"
    ))
}

/// Sign in with ChatGPT: the ChatGPT plan OAuth lane.
///
/// A first-time registration sends `client_id=dynamic_agent_client`, the agent
/// name hint and this host's stable `ext_agent_host_id`; the callback returns the
/// issued client id, which is saved and reused for later sign-ins. The token
/// exchange uses the issued client id and needs no client secret.
fn login_chatgpt_plan(home: &ProfileHome, args: &AddArgs) -> Result<String, AppError> {
    use crate::provider::siwc::{self, SiwcCallbackListener, SIWC_CALLBACK_TIMEOUT};
    let provider = siwc::provider_id();
    let host_id = siwc::load_or_create_host_id(&home.home)
        .map_err(|error| AppError::Provider(error.message().to_owned()))?;
    let registration = provider_runtime::siwc_registration(home)?.unwrap_or_default();
    let listener = SiwcCallbackListener::bind()
        .map_err(|error| AppError::Provider(error.message().to_owned()))?;
    let redirect_uri = listener.redirect_uri().to_owned();
    let authorization = siwc::start_authorization(&registration, &host_id, &redirect_uri);
    let timeout = args
        .timeout
        .map(|seconds| (seconds * 60.0) as u64)
        .map(|minutes| std::time::Duration::from_secs(minutes))
        .unwrap_or(SIWC_CALLBACK_TIMEOUT);
    println!("To continue, open this URL in your browser:\n");
    println!("  {}\n", authorization.authorize_url);
    if !args.no_browser {
        open_browser(&authorization.authorize_url);
    }
    let _ = std::io::stdout().flush();
    let callback = listener
        .wait(timeout)
        .map_err(|error| AppError::Provider(error.message().to_owned()))?;
    crate::provider::siwc::complete_sign_in(
        home,
        &provider,
        &registration,
        &authorization,
        &callback,
    )
    .map_err(|error| AppError::Provider(error.message().to_owned()))?;
    let path = update_config_for_provider(home, &provider, Some(siwc::SIWC_RESOURCE))?;
    let _ = path;
    Ok(format!(
        "\n✓ Signed in to ChatGPT ({provider})\n  Config updated: {path} (model.provider={provider}, model.base_url={})\n",
        siwc::SIWC_RESOURCE
    ))
}

fn login_minimax_oauth(home: &ProfileHome, args: &AddArgs) -> Result<String, AppError> {
    use crate::provider::minimax::{
        poll_token, random_state, request_user_code, MiniMaxOAuthConfig,
    };
    let env = provider_runtime::profile_environment(home);
    let mut config = MiniMaxOAuthConfig::from_env(args.client_id.as_deref(), &env)
        .map_err(|error| AppError::Provider(error.message().to_owned()))?;
    if let Some(scope) = args
        .scope
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        config = config.with_scope(scope);
    }
    if let Some(seconds) = args.timeout {
        config = config.with_request_timeout(Duration::from_secs_f64(seconds.clamp(1.0, 300.0)));
    }
    let http = HttpOAuthTransport;
    let pkce = crate::provider::auth::Pkce::generate();
    let state = random_state();
    let authorization = request_user_code(&http, &config, &pkce, &state).map_err(|error| {
        AppError::Provider(format!("MiniMax login failed: {}", error.message()))
    })?;
    print_device_instructions(&authorization.verification_uri, &authorization.user_code);
    if !args.no_browser {
        open_browser(&authorization.verification_uri);
    }
    let _ = std::io::stdout().flush();
    let tokens = poll_token(
        &http,
        &config,
        &authorization.user_code,
        pkce.verifier(),
        authorization.expired_in,
        authorization.interval_ms,
    )
    .map_err(|error| AppError::Provider(format!("MiniMax login failed: {}", error.message())))?;
    provider_runtime::minimax_save_login(home, &tokens, &config)?;
    provider_runtime::mark_provider_active_if_unset(home, "minimax-oauth")?;
    let path = update_config_for_provider(home, "minimax-oauth", Some(&config.inference_base_url))?;
    Ok(format!(
        "\n✓ Logged in to minimax-oauth\n  Config updated: {path} (model.provider=minimax-oauth)\n"
    ))
}

fn login_qwen_external(home: &ProfileHome, _args: &AddArgs) -> Result<String, AppError> {
    let user_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            AppError::Config("HOME or USERPROFILE is required for Qwen CLI tokens".into())
        })?;
    let token_path = crate::provider::auth::qwen_cli_token_path(&user_home);
    let text = std::fs::read_to_string(&token_path).map_err(|error| {
        AppError::Provider(format!(
            "Qwen CLI credentials not found or unreadable at {}: {error}. Qwen OAuth was discontinued on 2026-04-15; pick an API-key provider in `hermex model` instead (for example `DASHSCOPE_API_KEY` / `alibaba`).",
            token_path.display()
        ))
    })?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
        AppError::Provider(format!(
            "Invalid Qwen CLI credentials at {}: {error}",
            token_path.display()
        ))
    })?;
    let access = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::Provider("Qwen CLI credentials are missing access_token.".into())
        })?;
    let mut store = credential_pool::read_auth_store(home)?;
    if !store.contains_key("version") {
        store.insert("version".into(), serde_json::json!(1));
    }
    {
        let providers = store
            .entry("providers".to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Config("auth store providers field is not an object".into())
            })?;
        let state = providers
            .entry("qwen-oauth".to_owned())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AppError::Config("auth store qwen-oauth state is not an object".into())
            })?;
        state.insert("access_token".into(), serde_json::json!(access));
        state.insert(
            "source".into(),
            serde_json::json!({ "kind": "qwen_cli", "path": token_path.display().to_string() }),
        );
    }
    let unset_active = store
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if unset_active {
        store.insert(
            "active_provider".into(),
            serde_json::Value::String("qwen-oauth".to_owned()),
        );
    }
    credential_pool::write_auth_store(home, &store)?;
    provider_runtime::mark_provider_active_if_unset(home, "qwen-oauth")?;
    let config_path = update_config_for_provider(home, "qwen-oauth", None)?;
    Ok(format!(
        "Added qwen-oauth from Qwen CLI token file ({}).\n  Config updated: {config_path} (model.provider=qwen-oauth)\n",
        token_path.display()
    ))
}

fn login_generic_device(
    home: &ProfileHome,
    provider: &str,
    layout: TokenLayout,
    mut config: DeviceFlowConfig,
    args: &AddArgs,
) -> Result<String, AppError> {
    if let Some(client_id) = args
        .client_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        config.client_id = client_id.trim().to_owned();
    }
    if let Some(scope) = args
        .scope
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        config = config.with_scope(scope);
    }
    if let Some(seconds) = args.timeout {
        config = config.with_request_timeout(Duration::from_secs_f64(seconds.clamp(1.0, 300.0)));
    }
    let http = HttpOAuthTransport;
    let flow = DeviceFlow::new(config, &http);
    let authorization = flow
        .authorize()
        .map_err(|error| AppError::Provider(format!("Login failed: {}", error.message())))?;
    let verification = authorization
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| authorization.verification_uri.clone());
    print_device_instructions(&verification, &authorization.user_code);
    let _ = std::io::stdout().flush();
    let tokens = flow
        .poll(&authorization)
        .map_err(|error| AppError::Provider(format!("Login failed: {}", error.message())))?;
    let store = OAuthTokenStore::new(home, provider, layout);
    store
        .save(&tokens)
        .map_err(|error| AppError::Config(error.to_string()))?;
    provider_runtime::mark_provider_active_if_unset(home, provider)?;
    let path = update_config_for_provider(
        home,
        provider,
        provider_runtime::default_base_url(provider).as_deref(),
    )?;
    Ok(format!(
        "✓ Logged in to {provider}\n  Config updated: {path} (model.provider={provider})\n"
    ))
}

fn login_openrouter(home: &ProfileHome, args: &AddArgs) -> Result<String, AppError> {
    // OpenRouter OAuth is a PKCE loopback/headless flow: authorize URL, user pastes the
    // returned code or it arrives on http://127.0.0.1:<port>/callback, then exchange it
    // for a long-lived API key.
    const AUTH_URL: &str = "https://openrouter.ai/auth";
    const KEYS_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
    let pkce = crate::provider::auth::Pkce::generate();
    let http = HttpOAuthTransport;
    let timeout_secs = args.timeout.unwrap_or(300.0).clamp(10.0, 900.0);
    let listen = std::net::TcpListener::bind("127.0.0.1:0").map_err(AppError::Io)?;
    let port = listen.local_addr().map_err(AppError::Io)?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let auth_url = format!(
        "{AUTH_URL}?callback_url={}&code_challenge={}&code_challenge_method=S256",
        urlencode(&redirect),
        pkce.challenge()
    );
    print!(
        "Open this URL to authorize Hermex with OpenRouter:\n  {auth_url}\n\nWaiting for the OpenRouter callback or paste the code shown: "
    );
    let _ = std::io::stdout().flush();
    if !args.no_browser {
        open_browser(&auth_url);
    }
    let code = wait_for_callback_code(listen, timeout_secs)?;
    let body = json!({
        "code": code,
        "code_verifier": pkce.verifier(),
        "code_challenge_method": "S256",
    })
    .to_string();
    let response = http
        .post_json(KEYS_URL, &body, Duration::from_secs(20))
        .map_err(|error| AppError::Provider(format!("OpenRouter code exchange failed: {error}")))?;
    if response.status != 200 {
        let detail = String::from_utf8_lossy(&response.body);
        return Err(AppError::Provider(format!(
            "OpenRouter code exchange failed (HTTP {}). {}",
            response.status,
            detail.trim()
        )));
    }
    let payload: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|_| AppError::Provider("OpenRouter code exchange returned non-JSON.".into()))?;
    let key = payload
        .get("key")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::Provider("OpenRouter code exchange response did not include a 'key'.".into())
        })?
        .to_owned();
    let mut pool = credential_pool::load_pool(home, "openrouter")?;
    let index = pool.entries().len() + 1;
    let label = args
        .label
        .clone()
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| {
            credential_pool::label_from_token(&key, &format!("openrouter-oauth-{index}"))
        });
    let mut entry = PooledCredential::new("openrouter", random_id(), key);
    entry.label = label.clone();
    entry.auth_type = credential_pool::AUTH_TYPE_API_KEY.to_owned();
    entry.source = credential_pool::SOURCE_MANUAL.to_owned();
    pool.add_entry(entry)
        .map_err(|error| AppError::Config(error.to_string()))?;
    provider_runtime::mark_provider_active_if_unset(home, "openrouter")?;
    let path = update_config_for_provider(home, "openrouter", None)?;
    Ok(format!(
        "Added openrouter OAuth credential: \"{label}\"\n  Config updated: {path} (model.provider=openrouter)\n"
    ))
}

fn urlencode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn open_browser(url: &str) {
    let _ = if cfg!(windows) {
        crate::util::hidden_command("cmd")
            .args(["/C", "start", "", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
}

fn wait_for_callback_code(
    listener: std::net::TcpListener,
    timeout_secs: f64,
) -> Result<String, AppError> {
    use std::io::{Read, Write};
    // Read a pasted code from stdin on a helper thread when not a callback path.
    let mut stdin_thread = Some(std::thread::spawn(|| {
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).unwrap_or(0) > 0 {
            Some(line.trim().to_owned())
        } else {
            None
        }
    }));
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_secs);
    let listener_raw = listener;
    let _ = listener_raw.set_nonblocking(true);
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(AppError::Provider(
                "OpenRouter authorization timed out.".into(),
            ));
        }
        match listener_raw.accept() {
            Ok((mut stream, _)) => {
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let target = request.split_whitespace().nth(1).unwrap_or("/callback");
                let code = target
                    .split_once("code=")
                    .map(|(_, rest)| rest.split('&').next().unwrap_or(""))
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let body = if code.is_empty() {
                    "OpenRouter authorization failed: no code returned."
                } else {
                    "Hermex is authorized. You can close this tab."
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
                if !code.is_empty() {
                    return Ok(code);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if stdin_thread
                    .as_ref()
                    .is_some_and(|handle| handle.is_finished())
                {
                    if let Some(handle) = stdin_thread.take() {
                        if let Ok(Some(code)) = handle.join() {
                            if !code.is_empty() {
                                return Ok(code);
                            }
                        }
                    }
                    // stdin closed and no callback yet: keep waiting until timeout.
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(error) => return Err(AppError::Io(error)),
        }
    }
}

fn list_credentials(home: &ProfileHome, provider_filter: Option<&str>) -> Result<String, AppError> {
    let filter = match provider_filter {
        Some(provider) if !provider.trim().is_empty() => Some(normalized_provider(provider)?),
        _ => None,
    };
    let mut providers: Vec<String> = if let Some(filter) = filter.clone() {
        vec![filter]
    } else {
        let mut names = std::collections::BTreeSet::new();
        for known in [
            "anthropic",
            "minimax-oauth",
            "openai-codex",
            "openrouter",
            "xai-oauth",
        ] {
            names.insert(known.to_owned());
        }
        if let Ok(store) = credential_pool::read_auth_store(home) {
            for (name, _) in store
                .get("credential_pool")
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flatten()
            {
                if provider_runtime::removed_provider_message(name).is_none() {
                    names.insert(name.clone());
                }
            }
            for (name, _) in store
                .get("providers")
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flatten()
            {
                if provider_runtime::removed_provider_message(name).is_none() {
                    names.insert(name.clone());
                }
            }
        }
        names.into_iter().collect()
    };
    providers.sort();
    let mut output = String::new();
    let mut any = false;
    for provider in providers {
        let pool = credential_pool::load_pool(home, &provider)?;
        let entries = pool.entries();
        if entries.is_empty() {
            continue;
        }
        any = true;
        output.push_str(&format!("{provider} ({} credentials):\n", entries.len()));
        for (index, entry) in entries.iter().enumerate() {
            let status = entry
                .last_status
                .as_deref()
                .filter(|status| *status != credential_pool::STATUS_OK)
                .map(|status| format!(" status={status}"))
                .unwrap_or_default();
            output.push_str(&format!(
                "  #{}  {:<20} {:<7} id={} priority={} {}{}\n",
                index + 1,
                entry.label,
                entry.auth_type,
                entry.id,
                entry.priority,
                entry.source,
                status
            ));
        }
        output.push('\n');
    }
    if !any {
        output.push_str("No pooled credentials stored.\n");
    }
    Ok(output)
}

fn remove_credential(home: &ProfileHome, provider: &str, target: &str) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let mut pool = credential_pool::load_pool(home, &provider)?;
    let (index, matched, error) = pool.resolve_target(target);
    let (Some(index), Some(_matched)) = (index, matched) else {
        return Err(AppError::InvalidInput(format!(
            "{} Provider: {provider}.",
            error.unwrap_or_else(|| "No credential target provided.".into())
        )));
    };
    let removed = pool.remove_index(index).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "No credential matching \"{target}\" for provider {provider}."
        ))
    })?;
    // A singleton-seeded row re-seeds from `providers.<id>` on the next load: clear it too
    // when that was the last credential for this provider.
    if matches!(
        removed.source.as_str(),
        "device_code" | "oauth" | "hermes_pkce"
    ) && pool.entries().is_empty()
    {
        let mut store = credential_pool::read_auth_store(home)?;
        if let Some(providers) = store
            .get_mut("providers")
            .and_then(serde_json::Value::as_object_mut)
        {
            providers.remove(&provider);
        }
        credential_pool::write_auth_store(home, &store)?;
    }
    Ok(format!(
        "Removed {provider} credential #{index} ({})\n",
        removed.label
    ))
}

fn reset_credentials(
    home: &ProfileHome,
    provider: &str,
    target: Option<&str>,
) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let mut pool = credential_pool::load_pool(home, &provider)?;
    match target {
        Some(target) if !target.trim().is_empty() => {
            let (_, matched, error) = pool.resolve_target(target);
            let Some(matched) = matched else {
                return Err(AppError::InvalidInput(format!(
                    "{} Provider: {provider}.",
                    error.unwrap_or_else(|| "No credential target provided.".into())
                )));
            };
            pool.reset_status(&matched.id);
        }
        _ => {
            pool.reset_statuses();
        }
    }
    Ok(format!(
        "Cleared exhaustion status for {provider} credentials.\n"
    ))
}

fn priority_credential(
    home: &ProfileHome,
    provider: &str,
    target: &str,
    priority: i64,
) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let mut pool = credential_pool::load_pool(home, &provider)?;
    let (_, matched, error) = pool.resolve_target(target);
    let Some(matched) = matched else {
        return Err(AppError::InvalidInput(format!(
            "{} Provider: {provider}.",
            error.unwrap_or_else(|| "No credential target provided.".into())
        )));
    };
    let moved = pool.move_entry(&matched.id, priority).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "No credential matching \"{target}\" for provider {provider}."
        ))
    })?;
    Ok(format!(
        "Set {provider} credential \"{}\" to priority {}\n",
        moved.label, moved.priority
    ))
}

fn refresh_credential(
    home: &ProfileHome,
    provider: &str,
    target: Option<&str>,
) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let mut pool = credential_pool::load_pool(home, &provider)?;
    if let Some(target) = target.filter(|target| !target.trim().is_empty()) {
        let (_, matched, error) = pool.resolve_target(target);
        if matched.is_none() {
            return Err(AppError::InvalidInput(format!(
                "{} Provider: {provider}.",
                error.unwrap_or_else(|| "No credential target provided.".into())
            )));
        }
    }
    if provider == "openai-codex" {
        provider_runtime::codex_refresh_stored_tokens(home)?;
        let mut pool = credential_pool::load_pool(home, &provider)?;
        pool.reset_statuses();
        return Ok("Refreshed openai-codex OAuth tokens.\n".to_owned());
    }
    if provider == "minimax-oauth" {
        provider_runtime::minimax_refresh_stored_tokens(home, true)?;
        let mut pool = credential_pool::load_pool(home, &provider)?;
        pool.reset_statuses();
        return Ok("Refreshed minimax-oauth OAuth tokens.\n".to_owned());
    }
    if let Some(family) = crate::provider::auth::ProviderFamily::from_id(&provider) {
        if family.is_oauth() {
            let store = OAuthTokenStore::new(home, family.id(), family.token_layout());
            let Some(tokens) = store
                .load()
                .map_err(|error| AppError::Config(error.message().to_owned()))?
            else {
                return Err(AppError::Provider(format!(
                    "No stored OAuth tokens for {provider}."
                )));
            };
            let (token_url, client_id) = match family {
                crate::provider::auth::ProviderFamily::Xai => {
                    let env = provider_runtime::profile_environment(home);
                    let client_id = crate::provider::auth::oauth_client_id_from_env(
                        &env,
                        crate::provider::auth::XAI_OAUTH_CLIENT_ID_ENV,
                    )
                    .ok_or_else(|| {
                        AppError::Config(format!(
                            "xAI OAuth token refresh requires your own xAI-issued OAuth client ID. Set {} in the profile .env or process environment, or use XAI_API_KEY instead.",
                            crate::provider::auth::XAI_OAUTH_CLIENT_ID_ENV
                        ))
                    })?;
                    (
                        crate::provider::auth::XAI_OAUTH_TOKEN_URL.to_owned(),
                        client_id,
                    )
                }
                _ => {
                    return Err(AppError::Provider(format!(
                        "Token refresh for {provider} is not wired in this build; sign in again with `hermex auth add {provider} --type oauth`."
                    )))
                }
            };
            let http = HttpOAuthTransport;
            let config = crate::provider::auth::RefreshConfig::new(token_url, client_id);
            let refreshed = crate::provider::auth::refresh_tokens(&http, &config, &tokens)
                .map_err(|error| {
                    AppError::Provider(format!("Token refresh failed: {}", error.message()))
                })?;
            store
                .save(&refreshed)
                .map_err(|error| AppError::Config(error.to_string()))?;
            let mut pool = credential_pool::load_pool(home, &provider)?;
            pool.reset_statuses();
            return Ok(format!("Refreshed {provider} OAuth tokens.\n"));
        }
    }
    // API-key credentials have nothing to refresh; clear cooldowns.
    pool.reset_statuses();
    Ok(format!(
        "Cleared cooldown/status for {provider} credentials (API keys need no refresh).\n"
    ))
}

fn auth_status(home: &ProfileHome, provider: &str) -> Result<String, AppError> {
    let provider = normalized_provider(provider)?;
    let pool = credential_pool::load_pool(home, &provider)?;
    let entries = pool.entries();
    let mut output = format!("provider: {provider}\n");
    let config_value = config::load(home, false)?;
    let configured = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_owned);
    output.push_str(&format!(
        "configured model.provider: {}\n",
        configured.as_deref().unwrap_or("(unset)")
    ));
    let credential = provider_runtime::family_credential(home, &provider)?;
    if let Some(credential) = credential.as_ref() {
        output.push_str("stored: yes\n");
        output.push_str(&format!("source: {:?}\n", credential.source));
    } else if !entries.is_empty() {
        output.push_str("stored: yes (credential pool)\n");
    } else {
        output.push_str("stored: no\n");
    }
    if provider == "openai-codex" {
        let store = OAuthTokenStore::new(home, "openai-codex", TokenLayout::Nested);
        if let Ok(Some(tokens)) = store.load() {
            let expiring =
                provider_runtime::codex_access_token_expiring(tokens.access_token().expose(), 120);
            output.push_str(&format!(
                "codex_token: {}\n",
                if expiring {
                    "expiring/expired"
                } else {
                    "valid"
                }
            ));
        }
    }
    output.push_str(&format!("pool entries: {}\n", entries.len()));
    if entries.is_empty() && credential.is_none() {
        let hint = if provider == "openai-codex"
            || provider == "xai-oauth"
            || provider == "minimax-oauth"
            || provider == "openrouter"
        {
            format!("run `hermex auth add {provider} --type oauth`")
        } else {
            let keys = crate::provider::catalog::find(&provider)
                .map(|entry| entry.api_key_env_vars.join(" / "))
                .unwrap_or_default();
            format!(
                "set {} or run `hermex auth add {provider} --api-key <key>`",
                keys
            )
        };
        output.push_str(&format!("login: {hint}\n"));
    }
    Ok(output)
}

fn clear_provider(home: &ProfileHome, provider: &str) -> Result<bool, AppError> {
    let mut store = credential_pool::read_auth_store(home)?;
    let mut cleared = false;
    if let Some(providers) = store
        .get_mut("providers")
        .and_then(serde_json::Value::as_object_mut)
    {
        if providers.remove(provider).is_some() {
            cleared = true;
        }
    }
    if let Some(pool) = store
        .get_mut("credential_pool")
        .and_then(serde_json::Value::as_object_mut)
    {
        if pool.remove(provider).is_some() {
            cleared = true;
        }
    }
    if store
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|active| active == provider)
    {
        store.remove("active_provider");
        cleared = true;
    }
    if cleared {
        credential_pool::write_auth_store(home, &store)?;
    }
    Ok(cleared)
}

fn display_provider_name(provider: &str) -> String {
    match provider {
        "openai-codex" => "OpenAI Codex".to_owned(),
        "xai-oauth" => "xAI Grok OAuth".to_owned(),
        other => other.to_owned(),
    }
}

pub fn logout_provider(home: &ProfileHome, requested: Option<&str>) -> Result<String, AppError> {
    let target = match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some(provider) => normalized_provider(provider)?,
        None => {
            let store = credential_pool::read_auth_store(home)?;
            store
                .get("active_provider")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let config_value = config::load(home, false).ok()?;
                    config::get(&config_value, "model.provider")
                        .and_then(serde_yaml::Value::as_str)
                        .map(str::to_owned)
                })
                .ok_or_else(|| {
                    AppError::InvalidInput("No provider is currently logged in.".into())
                })?
        }
    };
    let config_value = config::load(home, false)?;
    let configured_provider = config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_owned);
    let reset_config = configured_provider.as_deref() == Some(target.as_str());
    let cleared = clear_provider(home, &target)?;
    if !cleared && !reset_config {
        return Ok(format!(
            "No auth state found for {}.\n",
            display_provider_name(&target)
        ));
    }
    if reset_config {
        let _ = config::unset(home, "model.provider");
        let _ = config::unset(home, "model.base_url");
    }
    let mut output = format!("Logged out of {}.\n", display_provider_name(&target));
    if !reset_config {
        output.push_str("Model provider configuration was unchanged.\n");
    } else if std::env::var("OPENROUTER_API_KEY").is_ok() {
        output.push_str("Hermex will use OpenRouter for inference.\n");
    } else {
        output.push_str("Run `hermex model` or configure an API key to use Hermex.\n");
    }
    Ok(output)
}

pub fn auth_command(home: &ProfileHome, args: AuthArgs) -> Result<String, AppError> {
    match args.command {
        AuthCommand::Add {
            provider,
            auth_type,
            label,
            priority,
            api_key,
            portal_url,
            inference_url,
            client_id,
            scope,
            no_browser,
            browser,
            force_consent,
            timeout,
            insecure,
            ca_bundle,
        } => {
            let add_args = AddArgs {
                auth_type,
                label,
                priority,
                api_key,
                portal_url,
                inference_url,
                client_id,
                scope,
                no_browser,
                browser,
                force_consent,
                timeout,
                insecure,
                ca_bundle,
            };
            add_credential(home, &provider, &add_args)
        }
        AuthCommand::List { provider } => list_credentials(home, provider.as_deref()),
        AuthCommand::Remove { provider, target } => remove_credential(home, &provider, &target),
        AuthCommand::Reset { provider, target } => {
            reset_credentials(home, &provider, target.as_deref())
        }
        AuthCommand::Priority {
            provider,
            target,
            priority,
        } => priority_credential(home, &provider, &target, priority),
        AuthCommand::Refresh { provider, target } => {
            refresh_credential(home, &provider, target.as_deref())
        }
        AuthCommand::Status { provider } => auth_status(home, &provider),
        AuthCommand::Logout { provider, .. } => logout_provider(home, Some(&provider)),
        AuthCommand::Disconnect { provider, .. } => {
            // Local revocation: clear stored credentials; provider-side token revocation is
            // not exposed by the OAuth servers for these public clients.
            let provider = normalized_provider(&provider)?;
            let cleared = clear_provider(home, &provider)?;
            if cleared {
                Ok(format!(
                    "Disconnected {} and cleared local credentials.\n",
                    display_provider_name(&provider)
                ))
            } else {
                Ok(format!(
                    "No auth state found for {}.\n",
                    display_provider_name(&provider)
                ))
            }
        }
        AuthCommand::Upgrade { .. } => Err(AppError::InvalidInput(
            "Hermex Router is coming soon. Local Nous Portal support has been removed; connect to a remote Hermes instance that owns Nous Portal auth and models.".to_owned(),
        )),
    }
}

pub fn logout_command(home: &ProfileHome, args: LogoutArgs) -> Result<String, AppError> {
    logout_provider(home, args.provider.as_deref())
}

/// `hermex login`: upstream keeps this parser for old scripts and prints a deprecation notice.
pub fn login_command(_args: LoginArgs) -> Result<String, AppError> {
    Ok("The 'hermex login' command has been removed.\nUse 'hermex auth' to manage credentials,\n'hermex model' to select a provider, or 'hermex setup' for full setup.\n".to_owned())
}

#[allow(dead_code)]
fn _unused(_: OAuthTokens) {}
