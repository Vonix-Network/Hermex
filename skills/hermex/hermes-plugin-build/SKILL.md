---
name: hermes-plugin-build
description: "Build and validate a Hermes plugin in the Zeryn Agents Hermes 1:1+ Rust port."
version: 1.1.0
author: Zeryn Agents (Hermex)
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [hermex, hermes, zeryn, plugins, plugin-build, plugin-manifest, lifecycle, contributions, provider-plugins]
    related_skills: [hermes-plugin-to-rust, hermex-agent]
---

# Hermes Plugin Build (Rust Port)

Derived from the upstream Hermes Agent v1.1.1 skill `skills/autonomous-ai-agents/hermes-agent/SKILL.md` (MIT), adapted to this repository's Zeryn Agents Hermes 1:1+ Rust port. Upstream Hermes ships more plugin surfaces than this port; treat this file as the contract of the Rust candidate, not as a description of the full Hermes product. Every ported package must carry a detailed description in `plugin.yaml`/its configurator row plus an original-upstream reference in its README; see `plugins/README.md` and `plugins/secure-input/README.md` for the shipped exemplar.

This skill covers native plugin work that exists in this port: manifest authoring and validation, in-process contribution registration, hosted plugin child processes, provider plugins, lifecycle state, and containment audit. It does not cover desktop UI plugins, TUI widgets, pet mascots, catalog search/install commands, or portable Agent Plugins v1 packages.

## When to Use

- You are writing, reviewing, or fixing a Hermes plugin for the Rust port: `plugin.yaml`, a hosted Python child, an in-process Rust contributor, or a provider plugin.
- You need to validate a manifest, inspect an activation plan, or check why a plugin or contribution is denied.
- You are testing install/update/remove/enable/disable behavior or containment classification.
- Porting an existing Python Hermes plugin implementation into Rust seams belongs to the sibling skill `hermes-plugin-to-rust`; load that first, then return here for the build contract.

## Ground Truth in This Repository

- `src/plugins.rs`: manifest parsing and validation, discovery, registry, activation plans, hosted JSON-RPC plugin host, lifecycle transactions, in-process contribution registry, isolation audit, OAuth client metadata.
- `src/provider/plugin.rs`: provider-plugin snapshots, layers, credentialed requests, external-process profiles, OAuth/Codex login helpers.
- `src/cli.rs`: `hermes plugins inspect` is the only implemented plugins subcommand. `hermes plugins list` deliberately replays the recorded oracle failure; do not use it to probe plugin state.
- `src/home.rs`: profiles resolve through `HERMES_HOME`; the Windows distribution defaults to `~/.hermex`, unix to `~/.hermes`, with named profiles under `profiles/<name>/`.
- Focused tests: `tests/plugin_lifecycle.rs`, `tests/plugin_host.rs`, `tests/plugin_contributions.rs`, `tests/provider_plugin.rs`, `tests/mcp_plugins.rs`.

## Workflow

### 1. Choose the plugin shape and directory layout

- Only `transport: in_process` is implemented. `entrypoint` must be a bounded relative path to a `.py` file (depth 1-4, no backslash, no `..`, no absolute or Windows-prefixed path).
- Manifests are `plugin.yaml` (or `plugin.yml`). `plugin.json` is refused with `unsupported_manifest_format`.
- One manifest is capped at 64 KiB. Unknown top-level fields are refused (`unknown_field`) because the raw schema uses `deny_unknown_fields`; do not copy fields from a newer upstream manifest without adding them to the Rust schema first.
- Discovery accepts a flat `<root>/<name>/plugin.yaml` (key `name`) or one nested category `<root>/<category>/<name>/plugin.yaml` (key `category/name`). It never descends deeper than two directory levels, skips dot-directories and `__` directories, and skips directories that do not contain a manifest.
- The caller passes discovery roots in priority order; a later root overrides an earlier root with the same key. The bundled scope is recorded first: a user/project directory with a different key that claims a bundled plugin's manifest name is rejected with `duplicate_plugin`; overriding a bundled plugin requires the same directory/key name.
- Discovery is deterministic and sorted by key. One rejected plugin never aborts the sweep; report it from the discovery report instead of failing the whole scan.
- Registry keys are at most two path segments, each starting alphanumeric and using only alphanumerics, `.`, `_`, `-`.

### 2. Declare the manifest fields this port supports

Required fields:

| Field | Contract |
|---|---|
| `name` | 1-64 bytes; lowercase first character; lowercase letters, digits, `_`, `.`, `-`. |
| `version` | 1-32 bytes; starts alphanumeric; contains at least one digit; alphanumerics plus `.`, `-`, `+`. |
| `description` | 1-2048 bytes; no control characters except newline and tab. |
| `transport` | `in_process` only. |
| `entrypoint` | Relative Python source path, depth 1-4; components use ASCII alphanumerics plus `.`, `_`, `-`; component length <=128; total <=256 bytes. |
| `capabilities` | Up to 16 unique capabilities from the fixed vocabulary. |

Optional fields: `manifest_version` (default 1; supported 1-2; a newer manifest fails closed with `unsupported_manifest_version`), `kind` (`standalone` default, `backend`, `exclusive`, `platform`, `model-provider`), `provides_tools` and `provides_hooks` (unique identifiers up to 64 entries, <=128 bytes each, alphanumerics plus `_`, `.`, `:`, `-`), `requires_env` and `optional_env` (up to 32 entries of bare env names or metadata mappings with only `name`, `description`, `prompt`, `password`; inline `value`, `default`, or `secret` fails with `inline_secret`), `requires_auth`, `provides_browser_providers`, `provides_web_providers`, `platforms`, `provides_locales`, and `oauth`.

Capability vocabulary (exact strings): `tools.override`, `llm.provider_override`, `llm.model_override`, `llm.agent_id_override`, `llm.profile_override`, `llm.task_override`, `llm.side_question`, `llm.session_fork`, `conversation.cards`, `gateway.platform_actions`. Unknown capabilities fail with `unknown_capability`; duplicates fail with `duplicate_capability`.

Environment names must match `[A-Z_][A-Z0-9_]*` and be at most 64 bytes. Put secrets in the profile `.env` or OAuth flow, never in the manifest.

### 3. Register in-process contributions

Use `PluginContributionRegistry::new(launch_scope)` and build a `PluginContributor::new(profile_scope, plugin_id, manifest_name)`. Set `bundled`, `allow_tool_override`, and `catalog_tier` explicitly on the contributor; defaults are restrictive. Ownership and unload are keyed by `(profile_scope, plugin_id)`.

- `register_tool`: tool name <=128 bytes using alphanumerics plus `_`, `-`, `.`, `:`; toolset <=128 bytes; schema must be a JSON object within the bounded schema size. `override_builtin: true` requires a bundled contributor or `allow_tool_override`; otherwise it fails with `ToolOverrideNotAllowed`. Shadowing another plugin's tool emits a warning through `drain_warnings()`.
- Platforms, dashboard auth providers, provider registrars, hooks, middleware, system prompt sections, auxiliary tasks, locale directories, and event subscriptions each have typed registration methods on the same registry. Registration returns an error for invalid identifiers, wrong scope, or denied provider tier; it does not panic.
- Provider kinds: `LoginBackend` and `BrowserPageBackend` are restricted to bundled contributors or catalog tiers `verified`/`official`. Other provider registrars (`ImageGenProvider`, `VideoGenProvider`, `WebSearchProvider`, `BrowserProvider`, `TerminalEnvironmentProvider`, `SecretSource`, `TtsProvider`, `TranscriptionProvider`, `DelegationProvider`) validate their own declarations and settings.
- `unload` removes only that contributor's entries and restores displaced built-ins or earlier owners. Callers should hold one registry per launch/profile scope.

### 4. Host a plugin child process

`PluginHost::start` / `PluginHost::spawn` launches a Python child over newline-delimited JSON-RPC 2.0.

- Protocol version is `PLUGIN_PROTOCOL_VERSION = 1`. `initialize` must return matching `protocol`, matching plugin `name` and `version`, and a `capabilities` list. The child may declare only capabilities the manifest granted; duplicates, unknown names, wrong protocol, and identity mismatches are refused before the host is marked initialized.
- Inherent method capabilities: `tools/list` and `tools/call` require `tools.override` in both the manifest and negotiated child capabilities. A denied call never reaches the child. Other declared capabilities can be required by the caller through `call_with_capability`. `profile_call` and `asgi_request` are dedicated bounded methods that are refused before `initialize`.
- `PluginHostConfig::new(command, working_dir)` defaults: 5 s start timeout, 10 s call timeout, 1 MiB max message. Timeouts accept 1-120000 ms; message limit accepts 1 KiB-16 MiB. `working_dir` must be absolute and exist.
- The child environment is cleared, then `PATH` and the configured allowlist (max 64 entries) are passed. The child receives only its working directory. Drop terminates and reaps the process.
- Hosted HTTP requests use `PluginAsgiRequest` and `HostedHttpAdmission::for_request(authenticated)` or `from_route_guard`. Only a boolean admission crosses the process boundary; gateway credentials never cross. Responses are buffered, not streamed.
- `PluginRestartTracker`: at most 3 deaths within 600 s; backoff is 0.5 s, 1.0 s, 1.5 s; a fourth death inside the window is refused. `restart_targets` skips the plugin that was loading when the host exited.

### 5. Install, enable, and remove through lifecycle

`PluginLifecycle::open(home)` requires an absolute home, takes `.plugin-lifecycle/lock`, and recovers any interrupted transaction before returning.

- Layout: installed trees under `plugins/`, profile data under `plugin-data/<namespace>`, state in `.plugin-lifecycle/state.json`, journal in `.plugin-lifecycle/journal.json`, transaction staging in `.plugin-lifecycle/transactions/`.
- Format version is 1; an unsupported state version is refused rather than migrated in place.
- `install` refuses a second install of the same key. `update` requires an installed plugin and validates the new manifest before touching the installed tree. Enable/disable are atomic and idempotent; when both lists name a key, disabled wins.
- `remove` preserves plugin data unless `RemovePluginOptions { purge_data: true }` is passed.
- `plugin_data_namespace(key)` is stable and collision-resistant (`agent-plugin-<slug>-<sha256[:8]>`); never derive the data directory by raw string concatenation.
- Tree budget while copying/validating: 4096 files, 32 directory levels, 64 MiB. Symlinked source roots and escaping relative paths are refused.

### 6. Audit containment and isolation

`audit_plugin_dir(plugin_dir, manifest)` returns an `IsolationReport` with a verdict and reasons:

- `portable`: no `__init__.py` or no host-coupled escapes; candidate for hosted isolation.
- `host`: plugin relies on in-process host surfaces such as `kind: 'platform'`, `ctx.register_platform`, `ctx.register_cli_command`, dashboard streaming, registry patching, or direct tool registry registration.
- `in_process`: other coupled plugin code that cannot be isolated.

Isolation mode: `plugins.isolation` accepts `host` (trimmed, case-insensitive, `-` normalized to `_`) or falls back to `in_process` for unknown values. Inside a hosted child, `HERMES_PLUGIN_HOST_PROCESS=1` forces `in_process`. Treat in-process mode as trusted code; it is not a sandbox.

## Examples

Minimal manifest for `plugins/acme-tools/plugin.yaml`:

```yaml
name: acme-tools
version: "0.1.0"
manifest_version: 2
description: "Acme lookup and maintenance tools."
kind: standalone
transport: in_process
entrypoint: __init__.py
capabilities: [tools.override]
provides_tools: [acme_lookup, acme_status]
provides_hooks: []
requires_env: []
optional_env: []
```

Validate and plan from the CLI:

```bash
# Validate the manifest and print a declarative activation plan.
hermes plugins inspect /path/to/acme-tools/plugin.yaml --scope user

# Generate a plan that enables the plugin and grants one declared capability.
hermes plugins inspect /path/to/acme-tools/plugin.yaml \
  --scope user --enable acme-tools --grant acme-tools:tools.override
```

The inspect output is declarative: `declarative: true`, `loaded: false`, `imported: false`. Plugins are not active unless explicitly enabled and every required capability is granted.

Declarative planning in Rust:

```rust
use hermes_agent_rs::plugins::{
    parse_manifest, PluginActivationPolicy, PluginRegistry, PluginScope,
};

fn plan_acme(source_root: &std::path::Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let manifest = parse_manifest(include_str!("plugin.yaml"))?;
    let mut registry = PluginRegistry::new();
    registry.register(PluginScope::User, source_root, manifest)?;

    let mut policy = PluginActivationPolicy::new();
    policy.enable("acme-tools");
    policy.grant("acme-tools", hermes_agent_rs::plugins::PluginCapability::ToolsOverride);

    Ok(registry.activation_plan(&policy).into_iter().map(|p| p.key).collect())
}
```

## Verification

Run the focused plugin tests through the shared build slots (do not write to a private target dir):

```bash
scripts/parity/cargo-slot.sh -- cargo test --offline --locked \
  --test plugin_lifecycle --test plugin_host --test plugin_contributions \
  --test provider_plugin --test mcp_plugins
```

Before handing off a docs or parity-record change, also run:

```bash
scripts/parity/docs-check.sh
```

## Pitfalls

- Do not add a manifest field to YAML without adding it to `RawPluginManifest` and validating it in `PluginManifest::validate`; otherwise the whole manifest is refused with `unknown_field`.
- Do not treat `manifest_version` newer than 2 as forward-compatible; this port fails closed.
- Do not pass inline secrets in `requires_env`/`optional_env`; use bare names plus profile environment/OAuth configuration.
- Do not rely on `hermes plugins list` or `hermes skills install`; both are intentionally unavailable in this candidate. Use library seams for validation and lifecycle work.
- Do not report a plugin as isolated merely because it does not use `kind: platform`; run `audit_plugin_dir` and inspect its reasons.
- Do not widen provider registration tiers or disable the manifest capability gate to make a fixture pass; test fixtures should declare the capabilities and tiers they need.
