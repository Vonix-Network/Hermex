# CLI family matrix

Pinned oracle: Hermes Agent v1.1.1 (`4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`),
`hermes_cli/subcommands/*.py` plus the parser-registered top-level commands in
`hermes_cli/main.py` / `hermes_cli/_parser.py`.

The executable authority is `src/cli/families.rs` (`FAMILIES`, `PORT_COMMANDS`,
`EXTRA_REFUSALS`). The parser/front-door intent is that every oracle family is either wired to a
real command or refused before clap with an argparse-shaped `usage:` block and a
`hermes: error: '<family>' is not available in this port: <capability>.` line on stderr, exit `2`.
No family is left to clap's generic `unrecognized subcommand` error.

**Current status (v1.1.2 + upstream v1.1.3 `mail`):** all 65 `subcommands/` families are wired in `FAMILIES` (including the
port-owned `dashboard`, `desktop`/`gui`, `login`/`logout`, `auth`, `import`, `migrate`, `update`,
`profile`, `sessions`, `serve`/`resume` and `portal` surfaces), and the parser-registered extras
are wired or explicitly scoped in `src/cli.rs`. Historical refusal rows from earlier audit passes
have been removed; capability boundaries inside individual commands are documented in the
per-command help assets (`src/cli/help/`) and the harness output.

| # | Family module | CLI command | Status |
|---:|---|---|---|
| 1 | `acp.py` | `acp` | wired |
| 2 | `approvals.py` | `approvals` | wired |
| 3 | `auth.py` | `auth` | wired |
| 4 | `backup.py` | `backup` | wired |
| 5 | `browser.py` | `browser` | wired |
| 6 | `bundles.py` | `bundles` | wired |
| 7 | `checkpoints.py` | `checkpoints` | wired |
| 8 | `clipboard.py` | `clipboard` | wired |
| 9 | `cloud.py` | `cloud` | wired |
| 10 | `codex_runtime.py` | `codex-runtime` | wired |
| 11 | `completion.py` | `completion` | wired |
| 12 | `computer_use.py` | `computer-use` | wired |
| 13 | `computer_use_screen.py` | `computer-use` | wired (same command) |
| 14 | `config.py` | `config` | wired |
| 15 | `connectors.py` | `connectors` | wired |
| 16 | `console.py` | `console` | wired |
| 17 | `cron.py` | `cron` | wired |
| 18 | `curator.py` | `curator` | wired |
| 19 | `dashboard.py` | `dashboard` | wired |
| 20 | `debug.py` | `debug` | wired |
| 21 | `doctor.py` | `doctor` | wired |
| 22 | `dump.py` | `dump` | wired |
| 23 | `egress.py` | `egress` | wired |
| 24 | `fallback.py` | `fallback` | wired |
| 25 | `gateway.py` | `gateway` | wired |
| 26 | `gui.py` | `desktop` | wired |
| 27 | `hooks.py` | `hooks` | wired |
| 28 | `import_cmd.py` | `import` | wired |
| 29 | `insights.py` | `insights` | wired |
| 30 | `journey.py` | `journey` | wired |
| 31 | `login.py` | `login` | wired |
| 32 | `logout.py` | `logout` | wired |
| 33 | `logs.py` | `logs` | wired |
| 34 | `mail.py` | `mail` | wired (upstream v1.1.3 addition) |
| 35 | `mcp.py` | `mcp` | wired |
| 36 | `memory.py` | `memory` | wired |
| 37 | `migrate.py` | `migrate` | wired |
| 38 | `moa.py` | `moa` | wired |
| 39 | `model.py` | `model` | wired |
| 40 | `monitoring.py` | `monitoring` | wired |
| 41 | `pairing.py` | `pairing` | wired |
| 42 | `pause.py` | `pause` | wired |
| 43 | `peer.py` | `peer` | wired |
| 44 | `pets.py` | `pets` | wired |
| 45 | `plugins.py` | `plugins` | wired |
| 46 | `profile.py` | `profile` | wired (incl. distribution, identity, import/export) |
| 47 | `prompt_size.py` | `prompt-size` | wired |
| 48 | `secrets.py` | `secrets` | wired (setup subcommands refused; `list` removed upstream v1.1.1) |
| 49 | `security.py` | `security` | wired |
| 50 | `sessions.py` | `sessions` | wired (incl. foreign `import`) |
| 51 | `setup.py` | `setup` | wired |
| 52 | `skills.py` | `skills` | wired |
| 53 | `skin.py` | `skin` | wired |
| 54 | `slack.py` | `slack` | wired |
| 55 | `status.py` | `status` | wired |
| 56 | `tools.py` | `tools` | wired |
| 57 | `uninstall.py` | `uninstall` | wired |
| 58 | `update.py` | `update` / `upgrade` | wired |
| 59 | `usage.py` | `usage` | wired |
| 60 | `vault.py` | `vault` | wired |
| 61 | `verify.py` | `verify` | wired |
| 62 | `webapp.py` | `webapp` | wired |
| 63 | `webhook.py` | `webhook` | wired |
| 64 | `whatsapp.py` | `whatsapp` | wired |
| 65 | `worktree.py` | `worktree` | wired |

## Parser-registered top-level extras

`connector-transfer`, `learning`, `memory-graph`, `lsp`, `portal`, `proxy`, `resume`, `send`,
`serve`, `whatsapp-cloud` are dispatched through `src/cli.rs`/`src/cli/families.rs` alongside the
65 families; `serve`, `resume`, `portal`, `learning` and `memory-graph` carry live implementations,
while platform-specific capability limits fail closed with an explicit diagnostic.

## Port-owned front-door commands

| Command | Status | Notes |
|---|---|---|
| `chat` | wired | `-q/--query`, `--query-file`, `--json`, `--format stream-json`, production tool loop enabled by default (`--tools` accepted, hidden `--no-tools`) |
| `models` | wired | provider registry defaults + configured route |
| `pm` | wired | doctor/status preflight; install/update/bundle surface reports its boundary |
| `project` | wired | list/create/show/switch via `desktop_project` |
| `kanban` | wired | project board operations via the Rust store |

## One-shot query contract

Top-level `-q/--query`, `-z/--oneshot PROMPT`, and `--query-file PATH`
(`-` reads stdin) normalise to `chat`; bare piped stdin is also a prompt.
Usage/input failures exit `2` with an `Error:` line; provider/turn failures
exit `1`. `--json` prints one `{"type":"final","session_id":...,"content":...}`
object. Implemented in `src/cli/oneshot.rs`.

## Evidence

- `tests/cli_families.rs::every_family_is_wired_or_refused` walks every row of `FAMILIES` and
  asserts either `--help` succeeds with a `usage: hermes …` block or the command exits `2` with the
  refusal and named capability.
- `tests/cli_families.rs` also covers one-shot exit codes/JSON, sessions browse/export/repair,
  config edit/migrate, and auxiliary commands.
- `scripts/harness/agent_e2e.py` `cli.families` executes a live action for every family.
