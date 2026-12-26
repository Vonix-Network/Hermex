# Hermex Parity Matrix — upstream Hermes Agent v1.1.0

Working model (Pargon, Dec 25 2026 ~22:11 EST): **ONE agent owns Hermex end to end; no delegation
fan-out.** This matrix is the single source of truth; work proceeds top-down one gap at a time and
every fix is re-verified against upstream Hermes behavior by the same agent.

Status values: **match** (1:1 behavior), **partial** (some behavior), **broken** (present but
wrong), **missing** (absent/refused), **unknown** (not yet audited on this row).

- Upstream oracle: `~/.hermes/hermes-agent` (host Hermes Agent v1.1.1) with parity pin v1.1.0
  `064c0c9df2d1df27a813b5978bcd11fd757dcb2d` (`parity/UPSTREAM-PIN.json`).
- Evidence names a test, log line, artifact or live capture. No row is closed on a builder claim.
- Per-command audit detail: `docs/HERMEX-CLI-PARITY-AUDIT.md` (Part 3, 73 oracle commands).
- Rebrand detail: `docs/REBRAND-AUDIT.md`; task list: `docs/TEAM-TASKS.md`.

## Executive summary

| Area | Status | Evidence |
|---|---|---|
| Single binary / installer / update | **partial/in-progress** | p5 merged: unified `hermex.exe` hosts CLI+Tauri (`hermex desktop` / `hermex update`); local MinGW builds need `WebView2Loader.dll` beside the exe; not yet CI/released |
| CLI top-level commands | **partial** — 51/64 family entries wired + `serve`, `resume`, `portal`, `learning`/`memory-graph`; 17 still refused | `src/cli/families.rs`; list below; `tests/cli_families.rs` 9/9 pass |
| CLI flags / chat flags / slash commands | **partial** | `ChatArgs` top-level flags wired; REPL slash extensions (`/whoami`, `/profile`, `/context`, `/usage`, `/title`, `/save`, `/compress`, `/reasoning`, `/tools`, `/toolsets`, `/approvals`, `/yolo`, `/verbose`, `/skin`, `/diff`, `/stop`, `/reload`); full upstream slash compare pending |
| TUI (banner, editor, history, completion, animated logo) | **partial** | `src/cli/repl.rs` OMP-style 20-frame launch logo in interactive TTY + rustyline + exit summary; PTY visual proof pending |
| Desktop shell (Tauri v2) | **partial** | embedded renderer live: Hermex branding, local roster, Codex chat completes in ~2s (`HELLOUI`, `AGAIN` live via CDP; fix: JS-safe `authority_epoch`); remote roster/API/WS ticket verified over SSH fake harness |
| Gateway / providers | **partial** | `src/provider/runtime.rs`: all catalog routes + per-mode transport; live Codex `PONG`/`STREAMOK` and desktop turns; signed-out fails fast (~0.4s); other providers not yet live-tested |
| Connections / remote SSH | **partial** | `desktop/tauri/src/remote.rs`: real OpenSSH `serve --json` launch, `-L` forwards, `/api/profiles` roster (`default` + `Remote Work` verified), remote ticket WS URL, `/api/health` proxy; live remote UI chat still unverified |
| Rebrand RB-01 / RB-02 / RB-04 | **missing** | `docs/REBRAND-AUDIT.md` §2–6 |
| Ticket close-button lane | **unknown/external** | separate dispatch, no ticket-channel code in Hermex repo |

## Fix order (top-down, one gap per pass)

1. **P0-1 OpenAI/Codex provider support + setup/login** — fresh-reset `hermex setup` / Settings →
  Providers must list every upstream provider (Nous, OpenAI/Codex OAuth, Anthropic, OpenRouter,
  xAI, Gemini, DeepSeek/catalog, custom endpoints, local/Ollama) and complete a Codex login.
  Evidence target: fresh `.hermex` on Pargon's laptop + live Codex login + completed turn.
2. **P0-2 Local chat end-to-end + bounded failure** — send → streamed reply completes; no silent
  `Waiting for response`; signed-out/misconfigured provider fails immediately with login guidance.
  Evidence: desktop chat E2E (mock and live provider) + live laptop.
3. **P0-3 Remote connection transport** — real remote agents load and remote chat works end-to-end
  (SSH gateway attach/tunnel or remote URL gateway proxy), while local profiles stay only under
  This computer. Evidence: remote roster + remote message on live laptop.
4. **P0-4 Single `hermex.exe` shipping** — finish p5 draft, CI green, release assets contain one
  `hermex.exe`; `hermex` (chat), `hermex desktop`, `hermex update` verified live. No separate
  `hermex-desktop.exe` / half-update state.
5. **P1 CLI command surface** — implement the 41 refused top-level commands below (High severity
  first), then close remaining partials; recorded parity corpus + diff-cli evidence.
6. **P1 CLI flags / slash / TUI** — chat flags, slash commands, full TUI parity including
  animated launch logo/banner (OMP/Hermes parity), theme/skin behavior.
7. **P1 Remaining providers** — Nous Portal, Anthropic, OpenRouter, xAI, Gemini, local/Ollama,
  pooled credentials (`auth`), `logout`, model picker/login flows for every upstream provider.
8. **P2 Rebrand queue** — RB-01 Unix home/env migration + warnings, RB-02 CLI/help/version brand,
  RB-04 Linux packaging/systemd/asset rename with compatibility aliases; RB-05 stragglers;
  `HERMES_* → HERMEX_*` fallback + warning plan.
9. **P2 Remaining gateway/desktop gaps** — gateway methods, connectors, MCP lifecycle, messaging
   gateways, desktop settings/SSH polish; ticket close-button lane handoff.

## CLI top-level command parity (73 upstream commands)

Audit detail and per-command notes live in `docs/HERMEX-CLI-PARITY-AUDIT.md` Part 3; statuses below
are the matrix baseline (wired = partial until each is behavior-verified against upstream).

**Refused / missing (17):** `cloud`, `computer-use`, `connectors`, `curator`, `egress`, `migrate`,
`peer`, `pets`, `security`, `uninstall`, `webapp`, `whatsapp`, `connector-transfer`, `lsp`, `proxy`,
`send`, `whatsapp-cloud`.

**Wired / partial (51 family entries + extras):** `acp`, `approvals`, `auth`, `backup`, `browser`,
`bundles`, `checkpoints`, `clipboard`, `codex-runtime`, `completion`, `config`, `console`, `cron`,
`dashboard`, `debug`, `doctor`, `dump`, `fallback`, `gateway`, `desktop`, `hooks`, `import`,
`insights`, `journey`, `login`, `logout`, `logs`, `mcp`, `memory`, `moa`, `model`, `monitoring`,
`pairing`, `pause`, `plugins`, `profile`, `prompt-size`, `secrets`, `sessions`, `setup`, `skills`,
`skin`, `slack`, `status`, `tools`, `update`, `usage`, `vault`, `verify`, `webhook`, `worktree`,
plus candidate extras `chat`, `serve`, `resume`, `portal`, `learning`, `memory-graph`, `models`,
`pm`, `providers`.

**Port-owned extras (not upstream):** `models`, `pm`, `providers` — verify reserved names/parity.

Per-row requirement: capture upstream `hermes <cmd> --help` behavior and Hermex `hermex <cmd> --help`
(+ execution where safe), set match/partial/broken/missing with evidence path. Flip wired rows
one at a time as each subcommand/flag matches; do not mark a whole command match while any used
subcommand differs.

## CLI flags / chat flags

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Bare `hermex` | chat/TUI default | chat default | **partial** | `tests/cli_families2.rs`; TUI visual parity pending |
| Top-level flags (`-m/--model`, `--provider`, `--base-url`, `-r/--resume`, `-c/--continue`, `--tui/--native/--cli/--dev`, `--reasoning`, `-t/--toolsets`, `-s/--skills`, `--api-key`, `-v/--verbose`, `--in`, `--yolo`, `--checkpoints`, `--safe-mode`, `--ignore-rules`, `--accept-hooks`, `--pass-session-id`, `--no-restore-cwd`, `--create-if-missing`, `--max-turns`, `--run-budget`, `--source`, `--usage-file`, `--cpu-profile`, `--image`) | accepted + wired upstream | accepted in CLI-P0; many no-op/partial | **partial** | `docs/HERMEX-CLI-PARITY-AUDIT.md` Part 2 |
| `-z/--oneshot`, `--worktree`, `--prompt-size` | upstream features | not yet compared | **unknown** | audit required |
| `chat` subcommand flags | full upstream parser | subset; some refuse/no-op | **partial** | CLI audit Part 2 |

## Slash commands (TUI/chat)

| Command | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| `/reasoning [level]`, `/toolsets`, `/compress`, `/rollback`, `/save`, `/usage`, `/title`, `/branch`, `/undo`, `/redraw`, `/stop`, `/model`, `/skin`, `/worktree`, `/yolo`, `/verbose` | full chat commands | not confirmed in `src/cli/repl.rs` handle_slash | **unknown** | capture upstream slash inventory + live compare |

## TUI

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Launch clear + banner | clear screen + banner | compact Hermex banner (CLI-P0) | **partial** | `src/cli/repl.rs`; visual capture pending |
| Animated launch logo / OMP-style animation | animated logo/banner on launch | wired in interactive TTY launch | **partial** | `src/cli/repl.rs::play_launch_animation`; PTY visual capture pending |
| Line editor / history / completion / Ctrl-C/L/D / paste | full TUI editor | rustyline editor wired | **partial** | CLI-P0 tests; live PTY compare pending |
| Themes/skins | full skin system/prompt | basic skin subset | **partial** | CLI audit `skin` |
| Exit summary/resume hint | exit summary | wired | **match** | CLI-P0 PTY test |

## Desktop surface

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| App launch/connect | Electron desktop boot overlay | Tauri v2: p4 live boot 3.36s, zero errors, Hermex branding | **match (local)** | Venix live p4 log 2026-12-25; p5 watchdog |
| Local roster/grouping | This computer = local profiles only | fixed p4 (default/hermex/testie under This computer) | **match** | Venix live p4; bridge test |
| Remote roster/connection | remote/SSH gateway attach + roster | real SSH `serve --json` + `-L` tunnels; roster/WS ticket/API verified via fake-ssh harness | **partial** | live CDP invoke 2026-12-26: `hermes:remote:roster` → `default` + `Remote Work`; `hermes:remote:api /api/health` → ok; live remote chat UI pending |
| Remote chat | end-to-end remote gateway | connection failed / never connects | **missing** | "remote doesn't appear to be able to connect" |
| SSH setup selector | Hermex/Hermes target selection | added p4 in both SSH forms | **match UI / transport missing** | p4 renderer artifact + tests |
| Local chat send → reply | streamed turn completes | `hi` stuck "Waiting for response", never completes | **broken** | Venix live p4; p5 fail-fast draft |
| Provider setup/login | every provider incl. OpenAI/Codex OAuth | OpenAI/Codex login/provider support broken on fresh reset | **broken/missing** | Pargon Dec 25 |
| Settings/Agent settings | full screens | old `e.state` crash fixed p3/p4 | **partial** | bridge tests; p3 log |
| Update flow | `hermes update` / UI prompt | desktop copy `hermex update`; single-binary updater drafted p5 | **partial** | p5 working tree |
| Installer/uninstall/coexistence | per-user install | p3/p4 unified zip + Desktop shortcut; single-exe p5 draft | **partial** | windows-install-e2e CI; p5 pending |
| Watchdog/hang recovery | none upstream (Electron) | p4 heartbeat/watchdog reload; unit-tested | **match (live reload proof pending)** | `desktop/tauri/src/health.rs` tests |

## Gateway / protocols

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Local WS gateway `hermes-gateway-v1` | full JSON-RPC surface | sessions/submit/controls/compat subset | **partial** | contract probes; `docs/REVIEW-2026-12-16.md` |
| Provider turns | streaming provider response + tools | worker exists; missing credentials silently hang/no completion | **broken** | Pargon live p4; p5 fail-fast draft |
| Connectors / MCP / messaging gateways | full hosted connectors/MCP lifecycle/Slack/WhatsApp/etc | stubs/state-only; commands missing | **missing/partial** | `src/gateway.rs`; CLI audit |

## Providers

| Provider | Status | Evidence / next check |
|---|---|---|
| Nous Portal | **unknown/broken** | `portal` command refused; portal login endpoints partial |
| OpenAI / Codex OAuth | **broken** | Pargon: "doesn't even have support for OpenAI providers"; fresh-reset login target |
| Anthropic | **unknown** | provider catalog/auth present; live login/turn unverified |
| OpenRouter | **unknown** | catalog present; live key/login unverified |
| xAI/Grok, Gemini, DeepSeek, Qwen/MiniMax | **unknown** | catalog entries; live login/turn unverified |
| Custom OpenAI-compatible endpoints | **partial** | agents desktop/web settings support; live turn unverified |
| Local/Ollama | **unknown** | local provider support needs live check |
| Pooled credentials `auth`, `logout` | **missing** | CLI commands refused |

## Rebrand / compatibility queue

| Item | Hermex | Status | Evidence |
|---|---|---|---|
| RB-03 identity/SOUL seed | landed | **match** | D30 |
| RB-05 renderer brand + `hermex update` copy | landed p3/p4; 0 Hermes labels in CI renderer assets | **match** | renderer artifact check |
| RB-06 brand audit ratchet | landed | **match** | CI brand audit |
| RB-02 CLI/help/version | still `usage: hermes`, `Hermes Agent v1.1.0` | **missing** | `src/cli/help/*`, binary `--version` |
| RB-04 Linux packaging/systemd/asset names | old `hermes-agent-rs` / `hermes-agent.service` / tar name | **missing** | `packaging/linux`, `release.yml` |
| RB-01 Unix home migration + env fallback warnings | alias bridge exists; migration/warnings not | **missing/partial** | `src/brand.rs`, `docs/MIGRATION-TO-HERMEX.md` |

## Audit method (per row)

1. Capture upstream behavior from `~/.hermes/hermes-agent` (help, source, or live CLI/Desktop run).
2. Capture Hermex behavior on the same input (binary/Desktop; fresh `.hermex` where relevant).
3. Set status match/partial/broken/missing; record evidence path/test/log line.
4. Work top-down one row at a time; re-verify against upstream before flipping a row; changelog every change.
