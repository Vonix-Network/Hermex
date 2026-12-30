# Hermex plugins and plugin-owned lanes

Every ported plugin or plugin-owned lane in Hermex ships a detailed description in its manifest
or configurator row **and** a reference to the original upstream source it was ported from.
Keep this catalog current when adding or changing a plugin package, native plugin lane, or MCP
surface.

## Shipped plugin packages

| Package | Description | Enable / configure | Original and references |
|---|---|---|---|
| [`secure-input/`](secure-input/README.md) | Ask the user for a password, API key or token through a secure form (masked Desktop dialog or private Discord modal). The agent receives a `{{secret:NAME}}` reference; values are substituted into `terminal`/`execute_code` arguments just before execution and scrubbed from tool output. Tools: `request_secret` (interactive), `list_secrets`. | Install `plugins/secure-input/` under `<profile>/plugins/`; listed/toggled as `secure_input` in `GET /api/tools/toolsets` and `PUT /api/tools/toolsets/secure_input` (persists `plugins.entries.secure-input.enabled` / `plugins.disabled`, honored by `secure_input::register_if_installed`). | Oracle: Hermes `secure-input` plugin (`__init__.py`, `store.py`, `discord_form.py`) plus Hermes gateway `secret` interactive control and tool interception pipeline. Native owners: `src/secure_input.rs`, `src/tools.rs`, `src/gateway.rs`, `src/turns.rs`, `src/platforms/discord.rs`. Full map: [`secure-input/README.md`](secure-input/README.md). |

Full provenance map and oracle-file ownership for the shipped package:
`plugins/secure-input/README.md` (manifest: `plugins/secure-input/plugin.yaml`).

## Ported plugin/MCP lanes built into the binary

These are upstream features ported into Rust rather than separately installable plugin packages;
their catalog/API rows carry the same upstream references.

| Lane | Description | Upstream original |
|---|---|---|
| Native plugin runtime | Manifest validation (`plugin.yaml`/`plugin.yml`, `manifest_version` 1/2), discovery order, in-process contributions (tools, hooks, middleware, prompt sections, providers, locales, platforms), hosted Python child JSON-RPC, provider plugins, lifecycle install/update/remove/recovery, containment audit. | `hermes_cli/plugins_manifest.py`, `plugins/plugin_loader.py`, `hermes_cli/plugins_cmd*.py`, `hermes_cli/plugin_isolation.py`, `hermes_cli/plugin_identity.py`, `hermes_cli/plugin_data.py` (mapped in `skills/hermex/hermes-plugin-to-rust/SKILL.md`). |
| MCP runtime and configurator toolsets | Reads normal `mcp_servers` config (`command`/`args`/`env`/`url`/`headers`/`enabled`/`tools.include`/`tools.exclude`, `enabled` default true), connects over stdio or Streamable HTTP, initializes, discovers `tools/list` (paginated), filters tools, and registers `mcp__<server>__<tool>` (sanitized, clamped to 64 chars with stable hash suffix). Tools are registered in the default CLI/desktop/gateway production runtime; servers can be toggled via `/api/tools/toolsets` (`mcp-<name>`) or `/api/mcp/servers/{name}/enabled`; `/api/mcp/servers/{name}/test` probes both HTTP and stdio. | `tools/mcp/transport.py`, `tools/mcp/manager.py`, `tools/mcp/schema.py`, `hermes_cli/web_routers/tools.py` (`get_toolsets`, `toggle_toolset`), `hermes_cli/tools_config.py` (`_get_effective_configurable_toolsets`, `_save_platform_tools`), `tools/toolsets.py` (`CONFIGURABLE_TOOLSETS`, `_get_platform_tools`). Native owners: `src/mcp_runtime.rs`, `src/toolset_catalog.rs`, `src/web_tools.rs`, `src/web_mcp.rs`, `src/tools.rs`. |

## Checklist for a new ported plugin

1. Ship `plugin.yaml` with a detailed `description` (what it does, tools/hooks, user-visible
   behavior, limits) and `plugins/<name>/README.md` with install/enable steps.
2. Add an **Original and references** section or table naming the upstream package/files and the
   exact native Rust owners; if it is Hermex-native rather than ported, say so explicitly.
3. Register a configurable toolset row with a description and upstream reference when the plugin
   adds tools (`src/toolset_catalog.rs`), and honor its enable state in the runtime.
4. Add the package row to this catalog and record the change in `CHANGELOG.md`.
