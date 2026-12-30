---
name: hermes-plugin-to-rust
description: "Port an upstream Hermes plugin into the Zeryn Agents Hermes 1:1+ Rust runtime."
version: 1.1.0
author: Zeryn Agents (Hermex)
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [hermex, hermes, zeryn, plugins, porting, rust, widget, manifest, provider-plugins, skills]
    related_skills: [hermes-plugin-build, hermex-agent]
---

# Hermes Plugin to Rust Port

Hermes is an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent. Derived from the upstream Hermes Agent v1.1.1 skill `skills/autonomous-ai-agents/hermes-agent/SKILL.md` (MIT), adapted for porting Python plugin features into this repository's Rust runtime. The pinned oracle tag/commit is recorded in `parity/UPSTREAM-PIN.json` (do not hard-code a local checkout path). This port deliberately implements a narrower plugin surface than upstream Hermes; do not claim parity for surfaces listed as unavailable below.

## Original and references (ported plugins and plugin-owned lanes)

Every ported plugin must document what it does and where it came from. `plugins/README.md` is the catalog; requirements and the shipped map:

| Ported item | Native owners | Upstream original |
|---|---|---|
| `secure-input` plugin package (`plugins/secure-input/`) | `src/secure_input.rs`, `src/tools.rs`, `src/gateway.rs`, `src/turns.rs`, `src/platforms/discord.rs` | `secure-input/__init__.py`, `store.py`, `discord_form.py`; Hermes gateway `secret` interactive control; pre-tool/result hooks (full table in `plugins/secure-input/README.md`) |
| Native plugin runtime | `src/plugins.rs`, `src/provider/plugin.rs` | `hermes_cli/plugins_manifest.py`, `plugins/plugin_loader.py`, `hermes_cli/plugins_cmd*.py`, `hermes_cli/plugin_isolation.py`, `hermes_cli/plugin_identity.py`, `hermes_cli/plugin_data.py` |
| MCP runtime + configurable toolsets | `src/mcp_runtime.rs`, `src/toolset_catalog.rs`, `src/web_tools.rs`, `src/web_mcp.rs`, `src/tools.rs` | `tools/mcp/transport.py`, `tools/mcp/manager.py`, `tools/mcp/schema.py`, `hermes_cli/web_routers/tools.py`, `hermes_cli/tools_config.py`, `tools/toolsets.py` |

Do not merge a ported plugin without: a detailed manifest `description` + README, an **Original and
references** section naming upstream files, a catalog entry in `plugins/README.md`, configurable
toolset row/description when it adds tools, and a `CHANGELOG.md` entry.

Use this skill to map an upstream Python seam to its Rust port, decide where behavior must fail closed, and verify the port against upstream semantics and existing Rust tests.

## When to Use

- You are porting a Hermes plugin-related Python module or behavior into `src/plugins.rs`, `src/provider/plugin.rs`, or the skills modules.
- You need to know which Rust seam owns a given upstream Python concept before editing code.
- You are reviewing a plugin port for parity gaps: manifest validation, discovery order, contribution ownership, host protocol, lifecycle recovery, or secret handling.
- You are porting skill tooling (guard, linter, AST audit, hub, quarantine install, sync) rather than plugin loading itself.
- For authoring or validating a plugin in the Rust port after the seam exists, load the sibling `hermes-plugin-build` skill.

## 1:1+ Conversion Workflow

Hermes is an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent. Converting an upstream plugin is a measured port, not a rewrite: map the upstream declaration to this repository's fail-closed seams, test it, then gate it.

1. **Inspect the upstream `plugin.json`.** Record `manifest_version`, `capabilities`, `kind`, `transport`, `entrypoint`, `requires_env`/`optional_env`, `provides_tools`/`provides_hooks`, `platforms`, `provides_*`, `requires_auth`, and `oauth`. Upstream ships `plugin.json`; the Rust loader accepts only `plugin.yaml`/`plugin.yml` conceptual equivalents and refuses `plugin.json` with `unsupported_manifest_format`. Translate the fields into the Rust `RawPluginManifest`/`PluginManifest` schema (`src/plugins.rs`): only `manifest_version` 1 or 2 is accepted (newer fails with `unsupported_manifest_version`), only `transport: in_process`, unknown fields fail with `unknown_field`, and the capability list is closed (`unknown_capability`/`duplicate_capability`). Never add fields to YAML without adding them to the Rust schema and validation.
2. **Map capabilities to owner seams.** Map `plugin.json` capabilities to contributor kinds in `src/plugins.rs` (`PluginCapability` → `PluginContributionRegistry` registrars and `PluginContributor` settings: tools/`tools.override`, hooks, middleware, system prompts, auxiliary tasks, locales, platforms, dashboard auth, provider registrars) and, for `llm.*` capabilities, to provider-plugin seams in `src/provider/plugin.rs` (`ProviderPluginSnapshots`, `ProviderPluginLayer`, `ProviderPluginRuntime`, credentialed request allowlists, external-process/CLI provider profiles). Hosted plugins stay on the `PluginHost` JSON-RPC host with `required_capability` gating; provider backends must keep their catalog/bundled tier rules.
3. **Port and TDD.** Write focused failing tests for the mapped seam first (validation truth tables, error codes, ownership/unload, protocol denial, lifecycle recovery), then port pure validation/decision logic before I/O and process seams. Preserve exact structured errors (`PluginErrorCode`, `HubError`) and fail-closed boundaries: unknown fields/capabilities, newer schema versions, symlinks/path escapes, inline secrets, ungranted capabilities, inherited env/credentials.
4. **Lifecycle install/update/remove.** Exercise the port through `PluginLifecycle` (`src/plugins.rs`): `install` refuses duplicate keys, `update` validates the new manifest before touching the tree, enable/disable atomic with disabled winning, `remove` preserves plugin data unless `RemovePluginOptions { purge_data: true }`, interrupted transactions recover on open, and copy budgets (4096 files, 32 levels, 64 MiB) hold. Keep `plugin_data_namespace` stable.
5. **Gate.** Run the focused suites through the shared build slots, then the full gate:
   ```bash
   scripts/parity/cargo-slot.sh -- cargo test --offline --locked \
     --test plugin_lifecycle --test plugin_host --test plugin_contributions \
     --test provider_plugin --test mcp_plugins
   scripts/parity/gate.sh
   ```
   Record any deliberate 1:1+ delta (unsupported upstream surface or improvement) in `PORT-DECISIONS.md` and the active `L1x` checklist section.

## Upstream-to-Rust Map

Read the upstream file named in the oracle before changing the corresponding Rust module. The map below is the source of truth for where each concept lives in this repository.

### Manifest and discovery (`hermes_cli/plugins_manifest.py`, `hermes_cli/plugins.py`)

- Rust owner: `src/plugins.rs` (`parse_manifest`, `parse_manifest_file`, `PluginManifest::validate`, `discover_plugins`, `PluginRegistry`).
- Schema version: only 1 and 2 are supported. A newer manifest is refused with `unsupported_manifest_version`; the port fails closed where upstream may warn and load.
- Only `plugin.yaml`/`plugin.yml` is accepted; `plugin.json` returns `unsupported_manifest_format`. Only `transport: in_process` is accepted; others return `unsupported_transport`.
- Unknown manifest fields are errors (`unknown_field`). Capability lists are closed: unknown names (`unknown_capability`) and duplicates (`duplicate_capability`) are refused instead of being filtered.
- Discovery: flat or one category level (`MAX_DISCOVERY_DEPTH = 2`), deterministic sorted by key, later roots override earlier roots, dot and `__` directories skipped. Bundled manifest-name impostors are rejected with `duplicate_plugin`; overriding a bundled key requires the same directory/key name.
- `requires_env`/`optional_env` reject inline values/secrets (`inline_secret`), and env names must match the uppercase identifier grammar.

### Contributions and containment (`hermes_cli/plugins_context.py`, plugin registry helpers)

- Rust owner: `src/plugins.rs` (`PluginContributionRegistry`, `PluginContributor`, `PluginToolSpec`, typed registrars such as `PlatformContribution`, provider registrars, hooks, middleware, system prompts, auxiliary tasks, locales, dashboard auth).
- Ownership is `(profile_scope, plugin_id)`. `unload` restores displaced built-ins/owners. Preserve that ownership model; never overwrite another plugin's entry without going through the registry.
- Tool override: `override_builtin` needs a bundled contributor or the contributor's explicit `allow_tool_override` flag; otherwise return `ToolOverrideNotAllowed`. Shadowing another plugin's tool must emit a warning.
- Restricted provider backends (`LoginBackend`, `BrowserPageBackend`) require `bundled` or catalog tier `verified`/`official`; do not loosen tiers for test convenience.
- `audit_plugin_dir` classifies `portable`, `host`, or `in_process`. Keep its reason strings and verdict semantics stable; tests assert on the classification.

### Hosted process and isolation (`plugins_host` / dashboard host path)

- Rust owner: `src/plugins.rs` (`PluginHost`, `PluginHostConfig`, `PluginAsgiRequest`, `HostedHttpAdmission`, `PluginIsolationMode`, `plugin_isolation_mode`, `PluginRestartTracker`).
- Newline-delimited JSON-RPC 2.0, protocol version 1. `initialize` checks protocol, plugin name, version, and negotiated capabilities; a child cannot declare a capability the manifest did not grant.
- `tools/list` and `tools/call` require `tools.override` on both sides. Denial must happen before writing to the child. Do not add a method without deciding its capability requirement in `required_capability`.
- Child environment is cleared, then `PATH` and allowlisted variables are passed (max 64). `working_dir` must be absolute and existing. Drop must terminate and reap the child.
- `HostedHttpAdmission` carries only a boolean across the boundary; never pass a token or gateway credential into the child. Hosted HTTP is buffered; do not claim streaming/SSE/WebSocket support.
- `HERMES_PLUGIN_HOST_PROCESS=1` forces in-process isolation inside a hosted child. Restart budget: 3 deaths per 600 s, backoff 0.5/1.0/1.5 s, fourth death refused.
- `ProviderPluginSnapshots`, `tree_fingerprint`, `ProviderPluginLayer`, `ProviderPluginRuntime` in `src/provider/plugin.rs` handle provider plugin snapshots/layers. Provider plugin loading takes a snapshot so a failed reload keeps the previous layer serving.

### Provider plugins and credentialed calls (`providers/plugin_reload.py`, provider request helpers)

- Rust owner: `src/provider/plugin.rs`.
- Preserve `prepare_credentialed_request` / `credentialed_provider_request` origin allowlists and no-redirect behavior. The plugin declares hosts; it never receives the bearer token.
- `ExternalProcessProfile` and `parse_provider_profiles` cover CLI-backed providers, including login environment handling and secret env var lists. Keep argument/env lists validated and avoid shell interpolation.
- OAuth declarations live on `PluginManifest.oauth`; admission checks reject a client id that shadows a core sign-in provider, require env vars to be declared in `requires_env`/`optional_env`, and reject `oauth:` in a plugin directory named `custom`.

### Lifecycle (`hermes_cli/plugins_transaction.py`, plugin lifecycle commands)

- Rust owner: `src/plugins.rs` (`PluginLifecycle`, `PluginLifecycleState`, `PluginTransactionJournal`, `PluginTransactionObserver`, `RemovePluginOptions`).
- `PluginLifecycle::open` requires an absolute home, locks `.plugin-lifecycle/lock`, and recovers interrupted transactions before returning.
- Layout: `plugins/`, `plugin-data/<namespace>`, `.plugin-lifecycle/state.json`, `.plugin-lifecycle/journal.json`, `.plugin-lifecycle/transactions/`.
- `PLUGIN_LIFECYCLE_FORMAT_VERSION = 1`; unknown versions fail instead of being migrated silently.
- Disable wins over enable when both lists contain a key. `remove` keeps data unless `purge_data: true`. Data namespaces come from `plugin_data_namespace` and must stay stable.
- Copy/validation budgets: 4096 files, 32 levels, 64 MiB. Refuse symlinked source roots and path escapes.

### Skill tooling ports (`tools/skill_linter.py`, `tools/skills_guard.py`, `tools/skills_ast_audit.py`, `tools/skills_hub.py`, sync modules)

- `src/skill_linter.rs`: advisory SKILL.md linter ported from v1.0.4 oracle. Rules cover frontmatter/name/description/body sections, marketing words, shell utility references, incident-log density, platforms gating, and forbidden files. Findings never block; preserve rule ids and severities.
- `src/skills_guard.rs`: scanner ported from v1.0.4 oracle (`SCANNER_VERSION = "skills-guard-v18"`). Preserve `scan_text`, `scan_file`, `scan_skill`, `scan_bundle`, `check_structure`, `should_allow_install`, `format_scan_report`, `resolve_trust_level`, `determine_verdict`, and digest helpers. Verdict policy is trust-aware: builtin always allowed, agent-created dangerous prompts, trusted dangerous blocks, community non-safe blocks; `--force` never overrides hard blocks.
- `src/skills_ast_audit.rs`: diagnostic AST hints for Python files, not a security gate. `ast_scan_path` scans `.py` files only and `format_ast_report` groups findings by file.
- `src/skills_hub.rs`: source parsing (`parse_source`), plan construction (`plan_install`, `plan_install_bundle`), lock verification (`verify_install`), provider entry parsers, and lock path helpers. Verification defaults to `RequireVerified`; plan tampering, hash mismatch, and source mismatch must remain distinct errors.
- `src/skills_hub_install.rs`: quarantine and install pipeline (`quarantine_bundle`, `install_from_quarantine`, `discard_quarantine`, `uninstall_skill`, path validation, audit log). Validate every bundle-relative path and install parent category; reject symlinks and path escapes.
- `src/skills_sync.rs` and `src/skills_sync_optional.rs`: bundled skill discovery/sync/reset/ensure/diff, manifest suppression, and optional-skill provenance restore/backfill.
- `src/skills_report_export.rs`, `src/skills_citation.rs`, `src/skills_cohort.rs`: upstream skill script ports (report parsing/Markdown export, grounded citation ledger/provenance/reports, cohort table reconciliation). Markdown outputs are byte-identical; Word/PDF exports honestly report `documents_env_missing` instead of faking success.

### CLI and runtime boundaries

- `hermes plugins inspect` validates one manifest, registers it under the chosen scope, and prints a declarative plan. `hermes plugins list` repeats the recorded oracle failure and is not a working probe.
- `hermes skills list` and `hermes skills show` read the profile `skills/` directory through the skill tools. `hermes skills install` and `hermes skills update` report that the skills hub is unavailable in this candidate; library hub/install seams exist for future wiring but are not exposed by those commands.
- Local skills live under `$HERMES_HOME/skills/` (unix default `~/.hermes/skills/`, Windows default `~/.hermex/skills/`; named profiles under `profiles/<name>/skills/`). Use `HERMES_HOME` rather than hardcoding the platform default.

## Porting Procedure

1. Locate the upstream Python file and function under the pinned v1.1.1 oracle. Copy its exact error categories and truth tables into notes; list behavior the Rust port intentionally refuses.
2. Find the Rust owner from the map above and its tests (`tests/plugin_lifecycle.rs`, `tests/plugin_host.rs`, `tests/plugin_contributions.rs`, `tests/provider_plugin.rs`, `tests/mcp_plugins.rs`, `tests/skills_hub.rs`, `tests/skills_parity.rs`, `tests/skills_v105.rs`).
3. Port the pure validation/decision layer first, then I/O and process seams. Keep failure closed on unknown fields, unknown capabilities, newer schema versions, symlinks, path escapes, inline secrets, and ungranted capabilities.
4. Preserve strings that tests or user-facing reports pin (verdicts, error codes, report headings). Do not re-pin tests just because wording changed incidentally in upstream.
5. Add or update only focused tests for the changed contract. Run the build through `scripts/parity/cargo-slot.sh`; never create private target directories.

## Verification

Focused commands for the affected suites:

```bash
scripts/parity/cargo-slot.sh -- cargo test --offline --locked \
  --test plugin_lifecycle --test plugin_host --test plugin_contributions \
  --test provider_plugin --test mcp_plugins

scripts/parity/cargo-slot.sh -- cargo test --offline --locked \
  --test skills_hub --test skills_parity --test skills_v105
```

For parity docs or generated records changed alongside the port:

```bash
scripts/parity/docs-check.sh
```

## Pitfalls

- Do not copy upstream YAML fields into fixtures without checking `RawPluginManifest`; unknown fields fail with `unknown_field`.
- Do not treat the Rust port as full Hermes parity in user-facing copy. Surfaces like desktop UI plugins, TUI widgets, pet mascots, skills hub CLI install/update, and streaming hosted HTTP are not implemented here.
- Do not let a plugin host retain credentials, inherit the parent environment, or declare capabilities beyond the manifest; each is a deliberate fail-closed boundary.
- Do not bypass quarantine validation or path canonicalization when porting skill installation. Validate bundle-relative paths and install categories before moving files into the skills directory.
- Do not replace structured errors (`PluginErrorCode`, `HubError` variants) with free-form strings; callers and tests match on them.
