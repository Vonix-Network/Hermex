# Hermex CLI reference (Hermex-specific notes)

The live CLI help and `scripts/parity/` corpus are authoritative. This page groups the Hermex
surface and the differences from a plain upstream Hermes install. Commands accept the global
`--profile <name>`/`-p`, `--ignore-user-config`, and output/help flags where supported.

## Chat and sessions

- `hermex` / `hermes` opens the interactive REPL on a TTY; `hermex chat` is the explicit command.
- `hermex chat -q "prompt"` runs one turn; `--query-file FILE` reads a prompt, `-` reads stdin.
- Production tools are **enabled by default** for CLI chat and the REPL (same production tool
  runtime as the rest of Hermex). Hidden `--no-tools` opts out; `--tools` remains accepted for
  compatibility. `-t/--toolsets`, `--max-tool-rounds`, `--max-tool-calls`, `--tool-scope`, and
  `--tool-timeout-ms` bound the loop.
- Flags: `-m/--model`, `--provider`, `--base-url`, `--api-key`, `-r/--resume`, `-c/--continue`,
  `--reasoning`, `-s/--skills`, `--image`, `--json`, `--format stream-json`, `-Q/--quiet`,
  `--max-turns`, `--run-budget`, `--worktree`, `--in DIR`, `--yolo`, `--safe-mode`, `--repl`,
  `--tui`/`--native`/`--cli`, `--pass-session-id`, `--ignore-rules`, `--ignore-user-config`.
- Session flags honor profile ownership; sessions are durable in `<profile>/state.db`.
- `hermex sessions list|path|browse|export|repair|import` (plus repair/routing/profile helpers)
  manage stored sessions; `sessions import --from claude|codex [path]` imports foreign logs.
- `/help` in the REPL lists slash commands (`/model`, `/sessions`, `/resume`, `/new`, `/status`,
  `/doctor`, `/update`, `/debug`, `/memory`, `/skills`, `/tools`, `/toolsets`, `/approvals`,
  `/yolo`, `/verbose`, `/compress`, `/diff`, `/stop`, `/reload`, `/branch`, `/undo`, `/worktree`,
  `/rollback`, `/ctx`, `/plan`, `/goal`, `/agents`, `/usage`, etc.). `/update` relaunches the
  current binary's updater (TTY confirmation, or `/update --yes`; non-TTY requires `--yes`).
- `/debug` shows a local redacted report without uploading; `/debug upload` uses the public
  paste flow; `/mem`/memory and `/skills` route pending write approvals.

## Profiles and home

- `hermex profile list|use|create|show|delete|export|import|rename|describe|alias|install|update|info|purge-identity|migrate-identity`.
- Profiles are isolated under `<root>/profiles/<name>/` (default profile is the root). Profile
  export scrubs secrets; distribution install/update validates `profile.yaml`/manifest, preserves
  user data, and pauses imported cron jobs unless forced.
- `hermex home path|migrate` reports or migrates a legacy `~/.hermes` layout to Hermex
  `~/.hermex`/`HERMEX_HOME` (excluding secrets on copy unless explicitly handled).
- `hermex config show|get|set|check|path|edit|migrate`; `--ignore-user-config` refuses user-file
  writes and reads.

## Models, providers, and auth

- `hermex model` / `hermex model set <provider/model|alias>` / `hermex models` /
  `hermex providers` / `hermex pricing` surface the catalog, aliases, defaults, and current route.
- `hermex auth add <provider>` supports API-key providers and OAuth where configured;
  `hermex auth list|status|refresh|remove`, `hermex login`, `hermex logout`.
- **OAuth policy:** no public third-party CLI OAuth client IDs are bundled. Codex requires
  `HERMEX_CODEX_OAUTH_CLIENT_ID`; xAI requires `HERMEX_XAI_OAUTH_CLIENT_ID`; MiniMax requires
  `HERMEX_MINIMAX_OAUTH_CLIENT_ID` (profile `.env`, process env, or `--client-id` where exposed).
  Qwen OAuth imports an existing external Qwen CLI credential file and sends no OAuth client.
  API keys remain the supported default; see `docs/COMPLIANCE.md`.
- Custom endpoints are configured under `model.*`/`providers.<id>` in `config.yaml` (or the
  dashboard); `--provider custom --base-url ... --model ...` works for loopback and HTTPS routes.

## Tools, skills, memory, plugins, MCP

- `hermex tools list [--json]`, `hermex tools call <tool> '<json>'`, toolset configuration and
  `tools` subcommands. The production runtime exposes files, terminal/process, web, browser,
  memory, skills, cron, delegation, kanban, project, session search, A2A, media, connectors,
  desktop bridge, and registered plugin/skill tools.
- `hermex skills list|show|install|update|...`; profile skills live under `skills/`, seeded from
  the bundled tree next to the executable or `HERMEX_BUNDLED_SKILLS`; user edits are preserved.
- `hermex memory` (status/setup/off/reset plus list/show/add/remove/search via the memory
  subcommand family where available) manages `memories/MEMORY.md` and `USER.md`.
- `hermex plugins inspect|list|...`, `hermex mcp ...`, `hermex bundles ...`; native plugin
  manifests use `plugin.yaml`/`plugin.yml` with `transport: in_process`. Configured `mcp_servers`
  are enabled by default and surfaced as `mcp-<name>` toolset rows; see `hermes-plugin-build`,
  `hermes-plugin-to-rust`, and `plugins/README.md` (descriptions + original-source references).

## Automation and integrations

- `hermex cron list|show|pause|resume|run|remove` (and job management via the `cronjob_manage`
  tool); `hermex kanban`; `hermex project`; `hermex worktree`; `hermex checkpoints`;
  `hermex backup`/`import`; `hermex verify`; `hermex hooks`; `hermex approvals`.
- Messaging: `hermex send`, `slack`, `whatsapp`, `whatsapp-cloud`, `pairing`, `peer`, `machines`;
  `hermex gateway` exposes the local loopback WebSocket/JSON-RPC control plane and readiness
  files; `hermex serve` is the compatibility/JSON bridge.
- `hermex acp` serves the Agent Client Protocol over stdio; `hermex proxy` is the loopback
  OpenAI-compatible OAuth proxy; `hermex a2a`/`egress`/`security` expose agent/egress/audit
  surfaces.
- `hermex browser profiles` discovers Chromium profiles; `computer-use` reports host
  prerequisites and capability status; `codex-runtime` manages external Codex runtime state.

## Desktop, web, diagnostics, and updates

- `hermex desktop` launches the Tauri desktop app (Windows: `hermex.exe`); `hermex webapp` serves
  the Desktop workspace in a browser; `hermex dashboard` serves the local REST API/HTML dashboard
  (`webapp.port`, default `9120`, override `HERMEX_DASHBOARD_PORT`).
- `hermex doctor`, `status`, `usage`, `logs`, `monitoring`, `insights`, `journey`/`learning`/
  `memory-graph`, `curator`, `moa`, `skin`, `pets`, `tips`, `completion`, `version`.
- `hermex update --check` on installed Windows builds queries the release feed; `--plan` is an
  offline deterministic preflight. `hermex update --yes` / `hermex upgrade --yes` downloads the
  release archive and SHA-256 sidecar, verifies archive + optional Authenticode + staged binary
  version/hash, swaps atomically with rollback (`hermex.exe.prev`), installs `LICENSE` and
  `THIRD-PARTY-NOTICES.md`, self-verifies `--version` + `status`, and writes a receipt. `--rollback`
  restores a recorded target. TUI frames fall back to plain output when not a TTY / `NO_COLOR`.
- `hermex debug share` uploads only an allowlisted public summary (config keys, log scan counts,
  version/platform; never log text, messages, paths, or env values), defaults to `--expire 1`,
  requires confirmation (or `--yes` non-interactively), falls back to dpaste with a warning,
  tracks paste.rs uploads in `pastes/pending.json`, and supports `debug delete <urls...>` for
  paste.rs only. `debug --local` prints the redacted report. `--nous` fails closed.
- `hermex uninstall --dry-run` / `--gui-summary` report the install plan; real uninstall mutates
  only with explicit non-dry-run intent in an isolated profile.

## Exit codes and failures

Hermex fails closed on invalid routes, missing credentials, unsafe paths, malformed provider
requests, and unsupported host capabilities. Prefer the printed error/receipt to guessing; use
`hermex doctor --live`/`doctor` and focused logs to diagnose. Machine-readable commands use
`--json` where documented and return non-zero on failure.
