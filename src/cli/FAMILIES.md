# CLI family matrix

Pinned oracle: Hermes Agent v1.0.8 (`a6a705983d77be85fa50121eb5f7768f4f6c321d`),
`hermes_cli/subcommands/*.py` plus the parser-registered top-level commands in
`hermes_cli/main.py` / `hermes_cli/_parser.py`.

This is the integrator-facing copy's source: `parity/CLI-FAMILIES.md` is
integrator-owned, so this lane writes the matrix here and notes the move in its
report. The executable authority is `src/cli/families.rs` (`FAMILIES`); the
matrix and the code are checked against each other by
`tests/cli_families.rs::every_family_is_wired_or_refused`.

**Rule:** every family is either wired to a real command or refused before
clap with an argparse-shaped `usage:` block and a
`hermes: error: '<family>' is not available in this port: <capability>.`
line on stderr, exit `2`. No family is left to clap's generic
`unrecognized subcommand` error.

## The 64 `subcommands/` families

| # | Family (module) | CLI command | Status | Missing capability (refusals only) |
|---:|---|---|---|---|
| 1 | `acp.py` | `acp` | refused | Agent Client Protocol server integration |
| 2 | `approvals.py` | `approvals` | refused | approval-history mining and allowlist proposals |
| 3 | `auth.py` | `auth` | refused | pooled provider credential store (OAuth, device flow, priority, cooldowns) |
| 4 | `backup.py` | `backup` | refused | Hermes home backup archive writer |
| 5 | `browser.py` | `browser` | refused | real-profile browser control and sign-in export |
| 6 | `bundles.py` | `bundles` | refused | skill-bundle store |
| 7 | `checkpoints.py` | `checkpoints` | **wired** | `list`/`status` report the real checkpoint directory; `prune`/`clear` refuse |
| 8 | `clipboard.py` | `clipboard` | refused | device clipboard image access |
| 9 | `cloud.py` | `cloud` | refused | Hermes Cloud agent transfer API |
| 10 | `codex_runtime.py` | `codex-runtime` | refused | codex app-server runtime management |
| 11 | `completion.py` | `completion` | **wired** | static bash/zsh/fish scripts (nested flag completion is not generated) |
| 12 | `computer_use.py` | `computer-use` | refused | screen capture/input automation |
| 13 | `computer_use_screen.py` | `computer-use` | refused | screen capture/input automation (shares the `computer-use` command) |
| 14 | `config.py` | `config` | **wired** | `show get set unset path env-path check edit migrate`; edit launches `$EDITOR`, migrate runs the config ladder |
| 15 | `connectors.py` | `connectors` | refused | connector account registry and OAuth connect flows |
| 16 | `console.py` | `console` | refused | safe interactive command console |
| 17 | `cron.py` | `cron` | **wired** | real job store via `cronjob_manage` |
| 18 | `curator.py` | `curator` | refused | background skill curator store and ledger |
| 19 | `dashboard.py` | `dashboard` | refused | web dashboard server and process manager |
| 20 | `debug.py` | `debug` | refused | debug report upload/delete service |
| 21 | `doctor.py` | `doctor` | **wired** | bounded local preflight (`--fix`/`--live` refuse) |
| 22 | `dump.py` | `dump` | **wired** | reads profile config, env presence, cron/skills stores |
| 23 | `egress.py` | `egress` | refused | iron-proxy egress firewall manager |
| 24 | `fallback.py` | `fallback` | refused | fallback provider chain store and live check |
| 25 | `gateway.py` | `gateway` | **wired** | explicit local gateway with provider turns |
| 26 | `gui.py` | `desktop` | refused | desktop app build/launch (`gui.py` registers `desktop`) |
| 27 | `hooks.py` | `hooks` | **wired** | `list` parses `hooks:` + the consent allowlist; `test`/`revoke`/`doctor` refuse |
| 28 | `import_cmd.py` | `import` | refused | backup restore (zip import) |
| 29 | `insights.py` | `insights` | refused | usage insights aggregation |
| 30 | `journey.py` | `journey` | refused | learning/memory timeline with TUI playback |
| 31 | `login.py` | `login` | refused | OAuth login flow and portal credentials |
| 32 | `logout.py` | `logout` | refused | provider logout/credential clearing |
| 33 | `logs.py` | `logs` | **wired** | profile session store log surface (`--follow` refuses) |
| 34 | `mcp.py` | `mcp` | **wired** | declarative MCP status/activation plan |
| 35 | `memory.py` | `memory` | **wired** | built-in memory store list/show/add/remove/search |
| 36 | `migrate.py` | `migrate` | refused | foreign-agent import/migration |
| 37 | `moa.py` | `moa` | refused | Mixture-of-Agents provider configuration |
| 38 | `model.py` | `model` | **wired** | show/set the default model and provider |
| 39 | `monitoring.py` | `monitoring` | refused | monitoring status backend |
| 40 | `pairing.py` | `pairing` | refused | DM pairing-code store |
| 41 | `pause.py` | `pause` | refused | emergency stop across cron/kanban/gateway |
| 42 | `peer.py` | `peer` | refused | peer bot-to-bot DM registry |
| 43 | `pets.py` | `pets` | refused | petdex animated pets |
| 44 | `plugins.py` | `plugins` | **wired** | manifest validation/activation plan (`list` repeats the oracle failure) |
| 45 | `profile.py` | `profile` | **wired** | list/use/create/show over profile homes |
| 46 | `prompt_size.py` | `prompt-size` | **wired** | real system-prompt + tool-schema byte measurement |
| 47 | `secrets.py` | `secrets` | **wired** | `list` reports configured sources/references; Bitwarden/1Password setup refuses |
| 48 | `security.py` | `security` | refused | OSV supply-chain audit |
| 49 | `sessions.py` | `sessions` | **wired** | list/path/browse/export/repair over `state.db` |
| 50 | `setup.py` | `setup` | **wired** | non-interactive preflight (`--reset`/interactive refuse) |
| 51 | `skills.py` | `skills` | **wired** | local skills list/show; hub install/update refuse |
| 52 | `skin.py` | `skin` | refused | skin registry and switcher |
| 53 | `slack.py` | `slack` | refused | Slack app manifest generation |
| 54 | `status.py` | `status` | **wired** | profile/config/state summary |
| 55 | `tools.py` | `tools` | **wired** | registry list (`--json`) and one bounded call |
| 56 | `uninstall.py` | `uninstall` | refused | uninstall/data-removal workflow |
| 57 | `update.py` | `update` | **wired** | check/plan preflight (live apply refuses) |
| 58 | `usage.py` | `usage` | refused | metered usage aggregation |
| 59 | `vault.py` | `vault` | refused | local secret vault store |
| 60 | `verify.py` | `verify` | **wired** | recipe detection, manifest load/save, phase runner, start + readiness; compose recipes and the evidence ledger are not ported |
| 61 | `webapp.py` | `webapp` | refused | web app build/registration server |
| 62 | `webhook.py` | `webhook` | refused | dynamic webhook subscription store |
| 63 | `whatsapp.py` | `whatsapp` | refused | WhatsApp integration setup |
| 64 | `worktree.py` | `worktree` | **wired** | git worktree list/audit, prune, restore, archive, and worktree space preflight |

## Other parser-registered top-level commands

These are not `subcommands/*.py` modules but are advertised by the oracle's
top-level help. They are refused the same way (`src/cli/families.rs`,
`EXTRA_REFUSALS`).

| Command | Status | Missing capability |
|---|---|---|
| `connector-transfer` | refused | connector transfer between installs |
| `learning` | refused | learning/memory timeline (alias of `journey`) |
| `lsp` | refused | LSP server management |
| `memory-graph` | refused | learning/memory timeline (alias of `journey`) |
| `portal` | refused | Nous Portal login/model picker/tool gateway |
| `proxy` | refused | local OpenAI-compatible OAuth proxy |
| `resume` | refused | emergency-stop resume (requires the pause store) |
| `send` | refused | outbound platform message delivery |
| `serve` | refused | headless web server |
| `whatsapp-cloud` | refused | WhatsApp Business Cloud API setup |

## Port-owned front-door commands

| Command | Status | Notes |
|---|---|---|
| `chat` | wired | `-q/--query`, `--query-file`, `--json`, `--format stream-json`, bounded `--tools` loop |
| `models` | wired | provider registry defaults + configured route |
| `pm` | wired (partial) | doctor/status preflight; install/update/bundle refuse |
| `project` | wired | list/create/show/switch via `desktop_project` |
| `kanban` | wired (partial) | init/list/ls via `kanban_list`; other board verbs refuse |

## One-shot query contract

Top-level `-q/--query`, `-z/--oneshot PROMPT`, and `--query-file PATH`
(`-` reads stdin) normalise to `chat`; bare piped stdin is also a prompt.
Usage/input failures exit `2` with an `Error:` line; provider/turn failures
exit `1`. `--json` prints one `{"type":"final","session_id":...,"content":...}`
object. Implemented in `src/cli/oneshot.rs`.

## Evidence

- `tests/cli_families.rs::every_family_is_wired_or_refused` walks every row of
  `FAMILIES` and asserts either `--help` succeeds with a `usage: hermes …`
  block or the command exits `2` with the refusal and named capability.
- `tests/cli_families.rs` also covers one-shot exit codes/JSON, sessions
  browse/export/repair, config edit/migrate, and the auxiliary commands.
- Runtime: `cargo test --offline --locked --test cli_families --test cli`.
