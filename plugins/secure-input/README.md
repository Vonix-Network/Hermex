# Secure Input (Hermex Rust plugin)

Native Rust implementation of the Hermes `secure-input` plugin for the Hermex port.

## Original and provenance

This is a Rust port, not a new invention. The oracle named in `src/secure_input.rs` is the Hermes
`secure-input` plugin package:

| Oracle / related source | What was ported |
|---|---|
| `secure-input/__init__.py` | `register(ctx)` hooks, `request_secret` / `list_secrets` tool names and schemas, `pre_tool_call`, `transform_terminal_output`, `transform_tool_result` hook wiring |
| `secure-input/store.py` | Per-profile secret store (`plugin-data/agent-plugin-secure-input-<hash>/store.json`), 24-hour expiry, session binding, `{{secret:NAME}}` substitution and output scrubbing |
| `secure-input/discord_form.py` | Private Discord form button / modal interaction and ephemeral acknowledgement contract |
| Hermes gateway interactive controls | `secret` server request with `SecretKind::Secret`; `InteractiveControlOpener::open_secret` / `InteractiveToolHost::ask_secret` in `src/turns.rs` and `src/gateway.rs` |
| Hermes tool interception pipeline | Guarded-argument refusal and just-before-run substitution in `src/tools.rs` |

Hermex-native implementation owners: `src/secure_input.rs` (store, tools, validation, scrub),
`src/tools.rs` (registration/interception/scrubbing), `src/gateway.rs` + `src/turns.rs` (Desktop
masked prompt), `src/platforms/discord.rs` (button/modal contract), and
`plugins/secure-input/plugin.yaml` + `__init__.py` (manifest/lifecycle entrypoint markers).
The plugin is listed and toggled as the `secure_input` toolset in the Desktop configurator
(`GET /api/tools/toolsets`, `PUT /api/tools/toolsets/secure_input`); its enable state persists in
`plugins.entries.secure-input.enabled` / `plugins.disabled` and is honored by
`secure_input::register_if_installed`.

The agent calls `request_secret(name, reason)` to ask for a password, API key or token through a
secure form instead of the chat:

- **Hermex Desktop** — a masked dialog (`secret` server request, `SecretKind::Secret`) shown by
  the window viewing the chat. Answer with `{"value": "..."}`; an empty value cancels.
- **Discord** — the adapter contract in `src/platforms/discord.rs`: `begin_secret_form()` returns
  the message body with the **Enter secret privately** button; a click from the requester returns
  `InteractionOutcome::Modal`, a modal submit returns `InteractionOutcome::SecretSubmitted` (an
  ephemeral acknowledgement body follows). The value is never posted in the channel.

The agent receives only a `{{secret:NAME}}` reference. Values are kept 24 hours, bound to the
session that asked, substituted into `terminal` / `execute_code` arguments just before the handler
runs, and scrubbed from tool results before the model sees them. Naming the store in a guarded
argument is blocked.

## Install into a Hermex profile

1. Copy this directory to `<profile>/plugins/secure-input/` (e.g. `~/.hermex/plugins/secure-input/`).
2. Validate the manifest: `hermex plugins inspect <profile>/plugins/secure-input/plugin.yaml --scope user --enable secure-input --grant secure-input:tools.override`
3. The binary auto-registers `request_secret` / `list_secrets` for gateway turns and the CLI
   runtime whenever `<profile>/plugins/secure-input/plugin.yaml` is present.

## Where it lives

| Piece | Path |
|---|---|
| Store, tools, argument guard, result scrub | `src/secure_input.rs` |
| Desktop prompt control (turn seam) | `src/turns.rs` (`InteractiveControlOpener::open_secret`, `InteractiveToolHost::ask_secret`) |
| Gateway `secret` control + plugin registration | `src/gateway.rs` (`open_bound_secret`, `execute_gateway_turn_inner`) |
| Tool interception / scrubbing hook | `src/tools.rs` (`prepare`, `run_prepared`, `production_for_home`, `gateway_registry_for_toolsets_with_code_config`) |
| Discord card + modal contract | `src/platforms/discord.rs` (`begin_secret_form`, `handle_interaction`, `SecretFormModal`) |
| Tests | `tests/secure_input.rs`, `tests/gateway_provider_turn.rs`, `tests/discord_adapter.rs` |

Settings: `plugins.entries.secure-input` is not read by the native path; the plugin is active when
this package is installed in the profile's `plugins/` folder.
