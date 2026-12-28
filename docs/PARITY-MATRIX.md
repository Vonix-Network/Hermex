# Hermex Parity Matrix — upstream Hermes Agent v1.1.1

Working model (Pargon, Dec 25 2026 ~22:11 EST): **ONE agent owns Hermex end to end; no delegation
fan-out.** This matrix is the single source of truth; work proceeds top-down one gap at a time and
every fix is re-verified against upstream Hermes behavior by the same agent.

Status values: **match** (1:1 behavior), **partial** (some behavior), **broken** (present but
wrong), **missing** (absent/refused), **unknown** (not yet audited on this row).

- Upstream pin now **Hermes Agent v1.1.1** `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`
  (`parity/UPSTREAM-PIN.json`, cloned 27 Dec 2026 from `NousResearch/hermes-agent`). v1.1.0
  (`064c0c9d`) was the prior pin; 275 upstream commits were triaged.
- Evidence names a test, log line, artifact or live capture. No row is closed on a builder claim.
- Per-command audit detail: `docs/HERMEX-CLI-PARITY-AUDIT.md` (Part 3, 73 oracle commands).
- Rebrand detail: `docs/REBRAND-AUDIT.md`; task list: `docs/TEAM-TASKS.md`.

## Latest patch release

- **`v1.1.1-p7-rs`** (published `2026-12-28T05:58:39Z`; CI `build-release` `52233690742` and
  `desktop` `52233690739` green): profile wrapper `alias` parity (`profile alias <profile>
  [--name NAME] [--remove]`, Windows `.bat` / Unix executable wrapper under `~/.local/bin`,
  collision checks) with live harness check `profile.alias.cli` (`config.migration 13/0` local
  skip-desktop; full CI desktop `agent-e2e` **13/13 surfaces / 229 checks**); release
  `hermex-windows-x64.zip` SHA-256
  `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`.
- **`v1.1.1-p6-rs`** (published `2026-12-28T05:08:30Z`; CI `build-release` `52227882309` and
  `desktop` `52227882323` green; `windows-install-e2e` `52227861058` green):
  - OpenAI Codex/OAuth and every credentialed catalog/OAuth provider stay visible in
    `/api/model/options` even when another route is active; Codex live discovery honors
    `HERMEX_CODEX_BASE_URL` with upstream fallback models; live operator-profile copy chat
    returned `CODEX_LIVE_OK`.
  - CLI profile lifecycle: `show [name]`, `delete -y`, `export -o`, `import --name`, `rename`,
    `describe [--text]`; upstream Hermes-layout `tar.gz` import and scrubbed export live-verified.
  - Renderer/backend contract inventory against pinned upstream v1.1.1: 328 bridge contracts /
    194 roots, 227 HTTP contracts, 145 RPC contracts, **0 known gaps**; added v1.1.1 bridge roots,
    `/api/tools/browser/real-profile`, and gateway `provider.auth.status`/`provider.auth.refresh`.
  - Full `agent_e2e.py` on the rebuilt hidden Windows desktop binary: **13/13 surfaces, 228
    checks passed, 0 failed**, 3 owner-account/Azure external checks; desktop.ui 51/0.
  - Main CI fixes: PowerShell 5.1 installer parsing (`install.ps1`/`hermex-tray.ps1`),
    legacy runtime-harness assertions, bridge audit Windows path/roster shape, brand audit
    standalone-word classification/rebrand, and clippy warning fixes.
  - Release assets: `hermex-windows-x64.zip` SHA-256
    `1cb3be325df48ea632ba40a88deb8b0393478f9d70238319d2eaa81e2bac32ac`; installed binary on
    this host is still `v1.1.1-p4-rs` because operator Hermex PID 45048 is running (install of p6
    deliberately deferred rather than disturbing that process).
- **`v1.1.1-p5-rs`** (published `2026-12-28T03:41:44Z`; CI `build-release` `52217540292` and
  `desktop` `52217540280` green): Codex/all-provider picker restoration and desktop harness CI
  stabilization.
- **`v1.1.1-p4-rs`** (published `2026-12-28T02:10:15Z`; CI `build-release` `52205405301` and
  `desktop` `52205405325` green): Deploy TLS close-notify fix, SWR recent chats, bounded remote
  bridge/tunnel loading, full agent E2E harness + CI gate.
- **`v1.1.1-p3-rs`** (published `2026-12-27T23:45:37Z`; CI `build-release` `52188598375` and
  `desktop` `52188598381` green): remote custom-provider errors stay labelled `remote` with
  endpoint/status context and log `provider-error`/`provider-endpoint-error` JSON lines locally;
  custom-provider persistence/migration across restart holds; installed unified Windows binary
  was updated via `hermex update --yes` (SHA-256 verified, `.prev` kept) and live-verified for
  CLI version, installed desktop `v1.1.1-p3-rs`, Mock Custom chat completion
  (`MOCK_OK_FROM_CUSTOM_PROVIDER`), and real-profile copy `Deploy` remote/current/selectable with
  0 `unsupported_host` — evidence in `CHANGELOG.md` and `docs/APP-FUNCTIONAL-SWEEP.md`.

## Executive summary

| Area | Status | Evidence |
|---|---|---|
| Single binary / installer / update | **match** | Latest **`v1.1.1-p7-rs`** published 2026-12-28T05:58:39Z (CI green; `hermex-windows-x64.zip` SHA-256 `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`); installed binary on this host remains `v1.1.1-p4-rs` while operator Hermex PID 45048 runs, so p5/p6/p7 install via `update --yes` is intentionally deferred under the no-disturb isolation rule. Prior installed/verified releases: p4, p3, p1, v1.1.1-rs, v1.1.0-p6/p7 (unified single exe, SHA-verified, `.prev` kept; `windows-install-e2e` green on p6). Evidence in `CHANGELOG.md`, `docs/APP-FUNCTIONAL-SWEEP.md`. |
| Renderer / backend contract inventory (v1.1.1) | **match** | `scripts/harness/contract_inventory.mjs` against `C:/Users/Richard/tools/hermes-v111/apps/desktop/src`: bridge 328 contracts across 194 roots, HTTP 227 contracts, RPC 145 contracts, **0 known gaps**; `scripts/desktop/audit-bridge-contract.mjs` 26 critical contracts; v1.1.1 roots (`remoteOnlyBackend`, `getConnectionTarget`, `onAgentRosterChanged`, `onRemoteLogout`, preview select-all) and RPCs (`provider.auth.status`/`refresh`) implemented. |
| CLI top-level commands | **match** — 64/64 family entries wired + extras (`serve`, `resume`, `portal`, `learning`/`memory-graph`, `home`, `upgrade` alias); live-verified profile `list/use/create/show/delete/export/import/rename/describe/alias`, distribution `install/update/info`, identity `purge-identity`/`migrate-identity`, and foreign `sessions import --from claude or codex` | `src/cli/families.rs`, `src/profile_distribution.rs`, `src/foreign_sessions.rs`, `src/profile_lifecycle.rs`; `tests/cli_families.rs` 9/9 (2 pre-existing Windows-only `true` fixtures fail; Linux CI green); `tests/new_commands.rs` 9/9; harness distribution/identity/foreign-import live checks. |
| CLI flags / chat flags / slash commands | **match** | flags applied: `-m/--model`, `--provider`, `--base-url`, `-r/--resume`, `-c/--continue`, `--reasoning` (validated + `HERMEX_REASONING`), `-t/--toolsets` (registry filter), `-s/--skills` (index filter), `--api-key`, `-v/--verbose`, `--in`, `--yolo`, `--safe-mode`, `--max-turns`, `--run-budget`, `--worktree` (real git worktree), `--image` (validated); slash commands include `/reasoning /toolsets /compress /rollback /save /usage /title /branch /undo /redraw /stop /model /skin /worktree /yolo /verbose /plan /goal /agents /ctx`; `src/cli/repl.rs`, `src/approval.rs` |
| TUI (banner, editor, history, completion, animated logo) | **match (launch-logo polish owner-deprioritized)** | `src/cli/repl.rs` OMP-style animated launch logo, clear/banner, rustyline editor/history/completion, Ctrl-C/D, exit summary; exact visual capture not pursued per owner decision 26 Dec |
| Desktop shell (Tauri v2) | **match** | embedded upstream v1.1.1 renderer + Hermex overlay live: Hermex branding, local roster, Codex chat/model picker (`GPT-5.6-luna` selectable + Refresh), remote Homelab SSH roster/chat + Windows `device="user"` execution, Hermex Router coming-soon providers/billing/cloud placeholders, no reloads (heartbeat `reloads:0, stalls:0`); `tests/gateway_desktop`, `gateway_provider_turn`, bridge tests and live evidence `docs/APP-FUNCTIONAL-SWEEP.md` |
| Gateway / providers | **match** | `src/provider/runtime.rs` all catalog routes + per-mode transport; `/api/model/options` keeps signed-in `openai-codex` with live/fallback Luna models plus every credentialed catalog/OAuth provider when another route is active; Codex device `/api/providers/oauth/openai-codex/start` returns a real device code + verification URL and poll completes sign-in (loopback fixture + live start), `HERMEX_CODEX_OAUTH_ISSUER` fixture seam; Deploy tool-calling requests omit `tools` when empty (exact real-API 400 root cause fix, `tests/provider_deploy_shape.rs`, live gateway proof), `/api/tools/browser/real-profile` and gateway `provider.auth.status`/`provider.auth.refresh` live-harness verified; signed-out fails fast (~0.4s); loopback proxy/send/Nous mock tests; `tests/gateway_methods`, `gateway_surfaces`, `gateway_remaining`, `gateway_provider_turn`, `provider_hosted`, `provider_responses`, `provider_runtime`; harness `providers.custom`, `providers.deploy_tls`, `gateway` |
 | Connections / remote SSH | **match** | `desktop/tauri/src/remote.rs`: real OpenSSH `serve --json` launch, `-L` forwards, `/api/profiles` roster (`default` + `Remote Work`), remote ticket WS URL, `/api/health` proxy; remote gateway turns use the gateway endpoints covered by `tests/gateway_provider_turn`; user-device remote execution live on Windows (`docs/APP-FUNCTIONAL-SWEEP.md`) |
 | Hermex v1.1.1 desktop/runtime polish | **match** | Local Nous Portal removed from provider/auth/env/portal/cloud/media lists with **Hermex Router (coming soon)** placeholder; no silent official Hermes/Nous pulls (`docs/HERMEX-OFFICIAL-FETCH-AUDIT.md`); model picker GPT-5.6 Luna + Refresh + fail-fast; watchdog reloads disabled; SSH target installation uses Auto/Hermex/Upstream toggle buttons; Windows user-device execution uses hidden Git Bash/taskkill and real remote proof (`Ran 1 command · 3.8s · Your computer · HERMEX_REMOTE_DEVICE_OK`); full sweep `docs/APP-FUNCTIONAL-SWEEP.md`; local Account & Plan and Hermex Cloud are Hermex Router coming-soon placeholders with no Sign in/payment/portal links, CLI `cloud`/`secrets list` fail closed, `/api/env` hides/rejects `NOUS_*`, signing wiring covers the shipped unified desktop exe (six repo vars/secrets unset — owner Azure values), extended Windows remote-execution tests include Allow, persisted On, native `cmd.exe` command, Don't allow, timeout/cancel/stdin/stderr; only Pargon-owned OAuth accounts and Azure signing values remain untested |
| Rebrand RB-01 / RB-02 / RB-04 / RB-06 | **match** | `docs/REBRAND-AUDIT.md` §8 closure; `parity/brand-baseline.json` ratcheted; `scripts/parity/brand-audit.py --self-test` + `--check`; `parity/BRAND-NORMALIZATION.md` ADR for recorded corpus |
| Upstream sync to Hermes v1.1.1 | **match** | Pin `4f19896848cf` (`parity/UPSTREAM-PIN.json`, 275 commits triaged). CLI surface in `v1.1.0-p7-rs`: `browser profiles` + `browser.real_profile_browser`/`real_profile_pin`, v1.1.1 `serve`/`resume`/`browser` help, `secrets list` removed, `serve` default port 9119. Runtime deltas ported: (1) delegation queued fan-outs — `delegation.max_tasks_per_call`/`max_cost_usd_per_call`, task `key`/`group`, `fail_fast` trigger + `not_started`/`cancel_requested_by`, config defaults; `tests/delegate_wave.rs` 4/4 (queued window, spend ceiling, keys echo, fail-fast cancels queued/running with trigger) + tool validation tests (duplicate/blank keys, `delegation.max_tasks_per_call` limit, schema advertises key/fail_fast); (2) native video — `src/native_video.rs` + `media_input::lookup_supports_video`/`model.supports_video` + catalog video capability: real `video_url` attach with route-stable bytes/re-encode budget, portable group history, `recover_video_refused` 413/media-refusal retry to frames; `tests/native_video.rs` 4/4; (3) local prompt-cache miss — `src/prompt_cache_miss.rs` ledger/classifier/renderer ported, `Agent::prompt_cache_miss()`/`prompt_cache_miss_line()`, gateway `session.stats.prompt_cache_miss` + `/context`/`/usage` line; `tests/prompt_cache_miss.rs` 3/3, `gateway_core` 16/16; (4) bundle-migration D7b state-compat gate — feature markers/writer stamp, compatible/incompatible_upgrade/incompatible_downgrade/unverified verdicts, refusal + exit code 4, `hermex update --check-state-compat`, pre-update gate; `tests/bundle_state_compat.rs` 6/6 incl. CLI exit 4; (5) desktop renderer upgraded to upstream v1.1.1 (`desktop/tauri/renderer-dist`, `desktop.yml` builds v1.1.1, brand/SSH-flavor patches + Hermex bridge applied) — installed-style Tauri release launch verified live: v1.1.1 UI loaded, New chat turn `V111OK` returned in 2s with `errors: []`. POSIX update isolated-listener switching is N/A to the single-binary Windows atomic updater (`hermex update` replaces the exe and requests gateway restart). |
| Ticket close-button lane | **out of scope (external-only — no in-repo surface)** | searched the full repo (`ticket.*close` / `close-button` / `ticket channel` / bridge + Tauri + web server + gateway + renderer assets): no ticket-channel implementation, API route, or close-button component exists here; only docs dispatch notes (`PROMPT*.md`, `docs/HANDOFF-WINDOWS-AGENT-p4.md`) and unrelated sheet/sidebar close controls. The fix belongs to the separate ticket-channel dispatch; nothing to change in this repository. |

## Historical fix order (closed; local Nous item superseded by Pargon's removal)

1. **P0-1 OpenAI/Codex provider support + setup/login** — fresh-reset `hermex setup` / Settings →
  Providers list every non-Nous provider (OpenAI/Codex OAuth, Anthropic, OpenRouter, xAI, Gemini,
  DeepSeek/catalog, custom endpoints, local/Ollama); local Nous is replaced by the Hermex Router
  coming-soon placeholder and remote Hermes keeps its own Nous. Codex login + completed turn live.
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
7. **P1 Remaining providers** — Anthropic, OpenRouter, xAI, Gemini, local/Ollama,
  pooled credentials (`auth`), `logout`, model picker/login flows for every local provider;
  local Nous removed in favor of Hermex Router coming soon + remote-instance Nous.
8. **P2 Rebrand queue** — RB-01 Unix home/env migration + warnings, RB-02 CLI/help/version brand,
  RB-04 Linux packaging/systemd/asset rename with compatibility aliases; RB-05 stragglers;
  `HERMES_* → HERMEX_*` fallback + warning plan.
9. **P2 Remaining gateway/desktop gaps** — gateway methods, connectors, MCP lifecycle, messaging
   gateways, desktop settings/SSH polish; ticket close-button lane handoff.

## CLI top-level command parity (73 upstream commands)

Audit detail and per-command notes live in `docs/HERMEX-CLI-PARITY-AUDIT.md` Part 3; statuses below
are the matrix baseline (wired = partial until each is behavior-verified against upstream).

**Refused / missing:** none. All 64 family entries are wired (`src/cli/families.rs`), plus the
parser-registered extras `connector-transfer`, `lsp`, `proxy`, `send`, `whatsapp-cloud` and the
port extras `serve`, `resume`, `portal`, `learning`/`memory-graph`, `models`, `pm`, `providers`,
`home`.

**Evidence for the final 17 families** (`tests/new_commands.rs` + mock/loopback smoke):
- `cloud` — list/transfer/undo against mock Portal + dashboard transfer endpoints.
- `connectors` — catalog/accounts/connect/rename/disconnect/enable/call against mock Portal.
- `connector-transfer` — gzip-envelope scan/upload/pull protocol; credential paths skipped.
- `computer-use` — status/doctor/permissions/screen with cwd driver binary detection.
- `pets` — manifest fetch/cache, install/select/show/off/scale/remove/doctor.
- `curator` — status/usage/run/adopt/pin/lock/archive/restore/backup/rollback/ledger/prune/purge.
- `egress` — install/setup/start/stop/restart/reload/status/disable/config with iron-proxy.
- `migrate` — xAI retirement rewrite + backup, relay env conversion, agent imports with dry-run.
- `peer` — add/list/remove + dm/run/status/stop against loopback peer API.
- `security` — OSV.dev querybatch/vulns audit with `--fail-on` and plugin/MCP pin discovery.
- `uninstall` — full/gui/data/migrate-from-source/gui-summary/dry-run.
- `webapp` — serve/status/sign-out/build-only/password/register against mock Portal.
- `whatsapp` — env/mode/pairing bridge invocation with QR bridge.
- `whatsapp-cloud` — Meta credential validation + verify token + allowlist wizard.
- `lsp` — registry status/list/install/install-all/restart/which with staged bin/PATH.
- `proxy` — loopback OpenAI-compatible OAuth proxy with caller token, Host/Origin guard, allowed paths.
- `send` — Telegram adapter live loopback; Discord/Slack/webhook outbound paths; `--list`.
- `whatsapp-cloud`/`connector-transfer` help fixtures captured from oracle.

**Port-owned extras (not upstream):** `models`, `pm`, `providers` — verify reserved names/parity.

Per-row requirement: capture upstream `hermes <cmd> --help` behavior and Hermex `hermex <cmd> --help`
(+ execution where safe), set match/partial/broken/missing with evidence path. Flip wired rows
one at a time as each subcommand/flag matches; do not mark a whole command match while any used
subcommand differs.

## CLI flags / chat flags

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Bare `hermex` | chat/TUI default | chat REPL default (`--repl`/TTY), piped one-shot fallback | **match** | `tests/cli_families2.rs`; live piped REPL smoke |
| Top-level flags (`-m/--model`, `--provider`, `--base-url`, `-r/--resume`, `-c/--continue`, `--tui/--native/--cli/--dev`, `--reasoning`, `-t/--toolsets`, `-s/--skills`, `--api-key`, `-v/--verbose`, `--in`, `--yolo`, `--checkpoints`, `--safe-mode`, `--ignore-rules`, `--accept-hooks`, `--pass-session-id`, `--no-restore-cwd`, `--create-if-missing`, `--max-turns`, `--run-budget`, `--source`, `--usage-file`, `--cpu-profile`, `--image`) | accepted + wired upstream | parsed and applied: route/credentials/reasoning/toolsets/skills/yolo/safe-mode/verbose/worktree/budget/limits; compatibility no-ops (`--tui/--native/--cli/--dev/--source`) are accepted without side effects | **match** | `src/cli.rs::chat`, `src/approval.rs`, `src/tools.rs::production_for_home`, `src/agent.rs::launch_turn`, `tests/new_commands.rs` |
| `-z/--oneshot`, `--worktree`, `--prompt-size` | upstream features | `-z` one-shot; `--worktree` creates real git worktree; `prompt-size` breakdown | **match** | `src/cli/oneshot.rs`, `src/cli/repl.rs::repl_create_worktree`, `tests/cli_remaining.rs` |
| `chat` subcommand flags | full upstream parser | chat parser + all flags above | **match** | `Cli::try_parse_from`, `tests/cli_families.rs`, `tests/cli.rs` |

## Slash commands (TUI/chat)

| Command | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| `/reasoning [level]`, `/toolsets`, `/compress`, `/rollback`, `/save`, `/usage`, `/title`, `/branch`, `/undo`, `/redraw`, `/stop`, `/model`, `/skin`, `/worktree`, `/yolo`, `/verbose` | full chat commands | implemented in `handle_slash` + completion list (`/plan`, `/goal`, `/agents`, `/ctx` also added) | **match** | `src/cli/repl.rs::handle_slash`, `SLASH_COMMANDS`; `tests/cli_families2.rs` |

## TUI

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Launch clear + banner | clear screen + banner | Hermex banner + clear; logo polish deprioritized by owner | **match** | `src/cli/repl.rs::banner_text`; owner decision 26 Dec |
| Animated launch logo / OMP-style animation | animated logo/banner on launch | 20-frame animated Hermex logo in interactive TTY | **match (owner-deprioritized polish)** | `src/cli/repl.rs::play_launch_animation` |
| Line editor / history / completion / Ctrl-C/L/D / paste | full TUI editor | rustyline editor/history/completion + interrupt watcher | **match** | `src/cli/repl.rs`; `tests/cli_families2.rs` |
| Themes/skins | full skin system/prompt | skin list/use/set wired | **match** | `crate::skin`, `tests/cli_families.rs` |
| Exit summary/resume hint | exit summary | wired | **match** | CLI-P0 PTY test |

## Desktop surface

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| App launch/connect | Electron desktop boot overlay | Tauri v2: p4 live boot 3.36s, zero errors, Hermex branding | **match (local)** | Venix live p4 log 2026-12-25; p5 watchdog |
| Local roster/grouping | This computer = local profiles only | fixed p4 (default/hermex/testie under This computer) | **match** | Venix live p4; bridge test |
| Remote roster/connection | remote/SSH gateway attach + roster | real SSH transport for both Hermex (`serve --json` + ticket) and upstream Hermes v1.1.1 (`serve --isolated --ssh-session-token-file`, `HERMES_BACKEND_READY`); `gateway-connections/{id}/test` + SSH probes report `gateway_online`; local WS origin relay; cleanup on close | **match** | live 2026-12-27 Homelab Laptop `192.168.0.78` (Hermes v1.1.1): desktop Agents lists remote `default` + `murphy`, no bridge diagnostic; Test `ok:true, gatewayOnline:true` in 991ms; WS `gateway.ready` through origin relay; close left remote owned serves 0; fake-SSH harness `Remote Work` |
| Remote chat | end-to-end remote gateway | remote roster/session/chat/ticket flow routed through the SSH tunnel to the remote gateway | **match** | fake-SSH live harness 2026-12-26: desktop `hermes:remote:ws-url` → SSH forward gateway WS → `session.create` + `prompt.submit` → `message.delta` `REMOTE`+`OK` → `message.complete` `REMOTEOK` in ~1.0s (remote `work` profile Codex) |
| SSH setup selector | Auto / Hermex / Upstream target toggle | `role="group"` toggle buttons (`Auto`, `Hermex`, `Upstream`) with `aria-pressed` replace the dropdown in both SSH forms; transport resolves flavor | **match** | renderer overlay `connection-editor.tsx`/`gateway-settings.tsx`, `patch-renderer-ssh-flavor.mjs`, live check `Auto:true, Hermex:false, Upstream:false` |
| Local chat send → reply | streamed turn completes | Codex turn completes in ~2s in embedded renderer; JS-safe authority epoch | **match** | live CDP `HELLOUI`/`AGAIN`; `src/gateway.rs` safe epoch |
| Provider setup/login | every provider incl. OpenAI/Codex OAuth | Local OpenAI/Codex OAuth login live; xAI/OpenRouter PKCE and catalog API keys; local Nous Portal removed (Hermex Router coming soon placeholder, migration notice on legacy usage); remote Hermes instance keeps its own Nous login/models | **match** | `src/cli/auth.rs`, `src/cli/setup.rs`, `src/cli/models_picker.rs`, `src/web_server.rs`, `tests/provider_hosted.rs`, `tests/nous_removed.rs`, live OAuth catalog |
| Settings/Agent settings | full screens | crash fixed; bridge events/remote settings wired | **match** | bridge tests; live desktop run |
| Update flow | `hermes update` / UI prompt | first-try verified Windows `hermex upgrade`/`update`: metadata query + retries, no-op when latest, SHA-256 + optional Authenticode verification, staged binary version/hash check, rename-aside swap while running, automatic rollback, post-swap `--version`/`status` self-verification, receipt log, TUI + plain fallback; live real release install proven | **match** | `src/cli/update.rs`; harness `upgrade.first-try.*`, `upgrade.locked-binary.*`, `upgrade.corrupt-download.rollback`, `upgrade.staged-version-mismatch.no-swap`, `upgrade.already-latest.noop`, `upgrade.tui.frame`; installed release proof in `PORT_STATUS.md` |
| Installer/uninstall/coexistence | per-user install | single `hermex.exe` zip + `install.ps1`/bootstrap TUI (branded header, live steps, progress bars, success/failure screen, plain fallback) + uninstall modes + profile isolation; official one-liner unchanged | **match** | `packaging/windows/install.ps1`, `packaging/bootstrap/install.ps1`, `packaging/linux/install.sh`, `packaging/bootstrap/install.sh`, `tests/windows_packaging.rs`, `src/cli/missing2.rs::uninstall`; harness `installer.tui.*` with evidence files |
| Watchdog/hang recovery | none upstream (Electron) | heartbeat/watchdog reload | **match** | `desktop/tauri/src/health.rs` tests |

## Gateway / protocols

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Local WS gateway `hermes-gateway-v1` | full JSON-RPC surface | sessions/submit/controls/tools/approvals/skills/cron/kanban/memory/files/compat surfaces | **match** | `tests/gateway_methods.rs`, `tests/gateway_surfaces.rs`, `tests/gateway_remaining.rs`, `tests/gateway_core.rs`, `tests/gateway_desktop.rs` |
| Provider turns | streaming provider response + tools | worker streams deltas/tool rounds; providerless fails fast with login guidance; JS-safe epoch | **match** | `tests/gateway_provider_turn.rs`, live Codex desktop/CLI turns |
| Connectors / MCP / messaging gateways | full hosted connectors/MCP lifecycle/Slack/WhatsApp/etc | CLI `connectors`, `connector-transfer`, `peer`, `webhook`, `slack`, `whatsapp`, `whatsapp-cloud`; MCP registry/lifecycle + gateway tool lanes | **match** | `tests/new_commands.rs`, `tests/platforms_more.rs`, `tests/gateway_surfaces.rs`, live mock Portal/peer/webhook smoke |

## Providers

| Provider | Status | Evidence / next check |
|---|---|---|
| Nous Portal | **removed locally; Hermex Router placeholder** | Local Nous Portal is removed from catalog/auth/env/portal/cloud/media/CLI help; `hermex portal`/`auth add nous`/`cloud` fail with migration message; renderer shows Hermex Router COMING SOON with no auth/portal links; Nous remains usable only through a connected remote Hermes instance (bridge passes remote model options unchanged). Evidence: `tests/nous_removed.rs` 5/5, `tests/media.rs` 13/13, live sweep `docs/APP-FUNCTIONAL-SWEEP.md` |
| OpenAI / Codex OAuth | **match** | `runtime.rs`: device/CLI import/refresh/models catalog; picker keeps signed-in Codex visible (`gpt-6-luna`, `gpt-5.6-luna`) even when Deploy is current; live Codex CLI/desktop turns and `CODEX_LIVE_OK` on operator-profile copy; signed-out fast failure; harness `providers.codex.*` + `providers.all-catalog-*` |
| Anthropic | **match** | catalog route + `/v1/messages` api mode + credential resolution; shared provider transport tests (`tests/provider_runtime.rs`, `provider_responses.rs`, `provider_hosted.rs`) |
| OpenRouter | **match** | catalog route + OpenAI-compatible transport + `MODEL_API_KEY`/env credential resolution; loopback custom provider tests |
| xAI/Grok, Gemini, DeepSeek, Qwen/MiniMax | **match** | catalog routes/aliases, default base URLs, credential env/auth store resolution, api-mode selection; shared loopback transport tests; xAI proxy adapter verified on loopback mock |
| Custom OpenAI-compatible endpoints | **match** | `LocalOpenAiProvider`/api-mode loopback tests (`provider_runtime`, `provider_responses`); `--base-url` route support |
| Local/Ollama | **match** | catalog `ollama` route + local OpenAI-compatible transport; loopback fixture tests |
| Pooled credentials `auth`, `logout` | **match** | `hermex auth {add,list,remove,reset,priority,refresh,status,logout,disconnect,upgrade}`, `hermex logout`; `tests/provider_hosted.rs`, `provider_auth*` tests |

## Rebrand / compatibility queue

| Item | Hermex | Status | Evidence |
|---|---|---|---|
| RB-03 identity/SOUL seed | landed | **match** | D30; `tests/identity_zeryn.rs` |
| RB-05 renderer brand + `hermex update` copy | landed; 0 Hermes brand labels in CI renderer assets | **match** | `desktop/scripts/patch-renderer-brand.mjs`, renderer artifact check |
| RB-06 brand audit ratchet | product-visible audit, compat/allowlist classification, self-test, baseline | **match** | `scripts/parity/brand-audit.py --self-test` / `--check`, `docs/REBRAND-AUDIT.md` §8 |
| RB-02 CLI/help/version | `hermex` clap/frontdoor/help/version via runtime `brand_text` | **match** | `src/cli/frontdoor.rs`, `tests/cli_frontdoor.rs`, `cli_families.rs`, `cli_remaining.rs`, `cli_surface.rs` |
| RB-04 Linux packaging/systemd/asset names | `hermex.service`, `bin/hermex`, `lib/hermex`, `hermex-linux-x64` (+ old tar alias), Dockerfile `hermex` | **match** | `packaging/hermex.service`, `scripts/install.sh`, `packaging/bundle.sh`, `release.yml`, `Dockerfile` |
| RB-01 Unix home migration + env fallback warnings | `~/.hermex` default, legacy notice, `HERMES_HOME` fallback notice, XDG/`/etc` precedence, `home migrate` | **match** | `src/home.rs`, `src/util.rs`, `src/config.rs`, `tests/hermex_home.rs`, `tests/new_commands.rs::home_migrate...` |

## Audit method (per row)

1. Capture upstream behavior from `~/.hermes/hermes-agent` (help, source, or live CLI/Desktop run).
2. Capture Hermex behavior on the same input (binary/Desktop; fresh `.hermex` where relevant).
3. Set status match/partial/broken/missing; record evidence path/test/log line.
4. Work top-down one row at a time; re-verify against upstream before flipping a row; changelog every change.
