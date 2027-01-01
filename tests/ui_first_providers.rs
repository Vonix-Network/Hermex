//! UI-first providers: the shipped UI must never send a user to a terminal or a CLI
//! command for provider setup, sign-in, removal or updates.
//!
//! Provider setup is completable entirely in the Hermex app: the provider list,
//! API-key entry, account sign-in, auth status, sign-out and update all live in the
//! UI. The CLI commands keep working (1:1 Hermes parity) — they are only allowed as a
//! clearly labeled *optional advanced fallback*, never as the instruction a user
//! follows.
//!
//! This is a source-level guard because the renderer overlay is TypeScript that ships
//! through `desktop/scripts/apply-renderer-patches.mjs` and has no Rust test target.
//! It reads the shipped strings and fails when one of them tells the user to open a
//! terminal or run a command.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every shipped UI string that must not instruct a terminal/CLI run.
///
/// Each entry is (file, needle). The needle is the exact user-visible wording that
/// would send the user out of the app.
const FORBIDDEN: &[(&str, &str)] = &[
    // ── Renderer: onboarding / provider sign-in ────────────────────────────────
    (
        "desktop/renderer-patches/apps/desktop/src/i18n/en_onboarding.ts",
        "Sign in once in your terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/i18n/en_onboarding.ts",
        "Run this command in a terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/i18n/en_onboarding.ts",
        "Prefer the terminal? Run the command yourself",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/store/onboarding.ts",
        "in a terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/store/onboarding.ts",
        "hermes model` in a terminal",
    ),
    // ── Renderer: the cloud-machines copy (8 locales) ──────────────────────────
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/cloud-machines-copy.ts",
        "hermex auth add nous",
    ),
    // ── Renderer: the provider rows must not offer a terminal control ──────────
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.tsx",
        "onTerminalDisconnect",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.tsx",
        "runInTerminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.tsx",
        "disconnectInTerminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/components/onboarding/providers.tsx",
        "Terminal",
    ),
    // ── Tauri: the updater must name the in-app action ────────────────────────
    (
        "desktop/tauri/src/shell.rs",
        "Run `hermex update --yes` in a terminal",
    ),
    // ── Bridge: no CLI-only ownership claims ───────────────────────────────────
    (
        "desktop/bridge/desktop-bridge.js",
        "is managed by the Hermex CLI",
    ),
    // ── Backend: provider errors must name the in-app action ──────────────────
    (
        "src/web_server.rs",
        "Run `hermex auth add openai-codex --type oauth`",
    ),
    (
        "src/web_server.rs",
        "run `hermex auth add {provider_id}` manually",
    ),
    (
        "src/web_profiles.rs",
        "run `hermes -p {} auth add <provider>` to sign it in separately",
    ),
    (
        "src/web_profiles.rs",
        "Opening a terminal requires a desktop session.",
    ),
    ("src/web_cloud.rs", "use the Hermes Cloud portal or CLI"),
];

/// Files that legitimately talk about terminals or CLI commands: the terminal TOOL's
/// own settings (the user runs commands there on purpose), config key names, and
/// technical identifiers. They are not instructions to set a provider up.
const ALLOWED_TERMINAL_CONTEXT: &[(&str, &str)] = &[
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/constants.ts",
        "terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/types/hermes.ts",
        "terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/app/chat/sidebar/index.tsx",
        "terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/app/chat/sidebar/section-states.tsx",
        "terminal",
    ),
    (
        "desktop/renderer-patches/apps/desktop/src/app/settings/backup-settings.tsx",
        "terminal",
    ),
];

fn read_source(root: &Path, relative: &str) -> String {
    let path = root.join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

#[test]
fn shipped_ui_strings_never_instruct_a_terminal_or_cli_run() {
    let root = repo_root();

    for (relative, needle) in FORBIDDEN {
        let source = read_source(&root, relative);
        assert!(
            !source.contains(needle),
            "{relative} still tells the user to use a terminal/CLI ({needle:?}); \
             provider setup must be completable in the app"
        );
    }
}

#[test]
fn provider_setup_copy_points_at_the_in_app_action() {
    let root = repo_root();

    // The onboarding failure copy names the in-app place to fix it.
    let onboarding = read_source(
        &root,
        "desktop/renderer-patches/apps/desktop/src/store/onboarding.ts",
    );
    assert!(
        onboarding.contains("Sign in under Settings → Providers"),
        "the external sign-in failure must name the in-app action"
    );

    // The updater copy names the in-app action.
    let shell = read_source(&root, "desktop/tauri/src/shell.rs");
    assert!(
        shell.contains("Try Update again in the app"),
        "the updater failure must tell the user to retry in the app"
    );
}

#[test]
fn the_terminal_tool_its_own_settings_still_mention_the_terminal() {
    // The guard above must not have gutted the terminal TOOL: the user runs commands
    // there on purpose, and that setting keeps its own wording.
    let root = repo_root();
    let constants = read_source(
        &root,
        "desktop/renderer-patches/apps/desktop/src/app/settings/constants.ts",
    );
    assert!(
        constants.contains("Terminal Output Limit"),
        "the terminal tool's own settings keep their copy"
    );
    assert!(
        ALLOWED_TERMINAL_CONTEXT
            .iter()
            .all(|(relative, _)| root.join(relative).exists()),
        "the allow-list must point at files that exist"
    );
}

/// The provider catalog must describe REAL runtime state: a provider card's status
/// comes from the stored credentials / environment, never from a hardcoded row.
#[test]
fn provider_catalog_status_is_derived_from_real_credentials() {
    let root = repo_root();
    let server = read_source(&root, "src/web_server.rs");

    // The catalog reads the credential store and the process environment to decide
    // `logged_in`; it must not answer a fixed "signed in" for every provider.
    assert!(
        server.contains("auth.json"),
        "the provider catalog must read the stored credentials"
    );
    assert!(
        server.contains("logged_in"),
        "the provider catalog must report the logged-in state"
    );
    assert!(
        !server.contains("\"logged_in\": json!(true)"),
        "the provider catalog must not hardcode a signed-in state"
    );
}

/// The provider catalog must report the provider's REAL runtime state: a card whose
/// credential is stored shows `signed_in`, a card with nothing stored shows
/// `signed_out`. No mock "connected" row may ever ship.
#[tokio::test]
async fn provider_catalog_reports_the_real_runtime_state() {
    use hermes_agent_rs::home::ProfileHome;
    use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "hermex-ui-first-providers-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");

    let mut config = WebServerConfig::new(home.clone());
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    let runtime = WebServer::new(config).bind().await.unwrap();
    let api = runtime.desktop_api();

    // Nothing is stored yet: every provider must read as signed out, never as
    // connected.
    let cards = api
        .request("GET", "/api/providers/oauth", None)
        .await
        .expect("provider catalog");
    let providers = cards["value"]["providers"]
        .as_array()
        .expect("providers array")
        .clone();
    assert!(!providers.is_empty());
    for card in &providers {
        let id = card["id"].as_str().unwrap_or("");
        let state = card["status"]["state"].as_str().unwrap_or("");
        assert_eq!(
            state, "signed_out",
            "provider {id} has no stored credential but reports {state:?}"
        );
        assert_eq!(card["status"]["logged_in"], false, "provider {id}");
    }

    // Store a credential for one provider: that card must read as signed in and
    // the others must stay signed out — the state follows the store, not a
    // static row.
    let auth = serde_json::json!({
        "providers": {
            "minimax-oauth": { "tokens": { "access_token": "test-token" } }
        }
    });
    fs::write(
        home.home.join("auth.json"),
        serde_json::to_vec_pretty(&auth).expect("auth json"),
    )
    .expect("write auth store");

    let cards = api
        .request("GET", "/api/providers/oauth", None)
        .await
        .expect("provider catalog");
    let providers = cards["value"]["providers"]
        .as_array()
        .expect("providers array")
        .clone();
    let signed_in = providers
        .iter()
        .filter(|card| card["status"]["state"] == "signed_in")
        .filter_map(|card| card["id"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        signed_in,
        vec!["minimax-oauth"],
        "only the provider with a stored credential may read as signed in"
    );

    let _ = fs::remove_dir_all(&root);
}
