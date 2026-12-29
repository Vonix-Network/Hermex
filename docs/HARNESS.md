# Hermex full agent E2E harness

One repeatable end-to-end harness for every CLI family, real provider/API round-trips, tool calling,
sessions, gateway, messaging, config migration, Nous-removal/Hermex-Router boundaries, update/install
paths, Deploy HTTPS close-notify regression, and the Windows desktop UI. Results are emitted as a
machine-readable JSON report (`hermex.agent-e2e.v1`) with one pass/fail/external row per surface.

## Quick start

```bash
# Built unified/Tauri binary (CDP test binary for the desktop surface; see below)
python -u scripts/harness/agent_e2e.py \
  --binary dist/hermex-desktop-cdp-test/hermex-desktop.exe \
  --cdp-port 9223 \
  --json-out agent-e2e-report.json

# Wrapper (writes target/agent-e2e-report.json by default; use the CDP test binary)
HERMEX_CDP_PORT=9223 HERMEX_BINARY=dist/hermex-desktop-cdp-test/hermex-desktop.exe \
  scripts/harness/run-agent-e2e.sh

# CLI/API-only slice (no desktop window)
python -u scripts/harness/agent_e2e.py --binary target/release/hermes-agent-rs --skip-desktop
```

`desktop_e2e.mjs` also runs standalone with the CDP test executable:

```bash
node scripts/harness/desktop_e2e.mjs \
  --binary dist/hermex-desktop-cdp-test/hermex-desktop.exe \
  --cdp-port 9223 --json-out desktop-report.json
```

### CDP test executable

Release binaries keep WebView2 DevTools disabled. The CI desktop job builds a separate, unpackaged
test executable from `desktop/tauri` with `--config <override>` adding
`additionalBrowserArgs: "--remote-debugging-port=9223 --remote-allow-origins=* ..."` and
`--features tauri/devtools`. That test binary is uploaded as `hermex-desktop-cdp-test` and consumed
by the `agent-e2e` job; it is never shipped in the release archive.

## Isolation rules

- Each run uses a fresh temp `HERMEX_HOME`, decoy `HERMES_HOME`, temp WebView2 user-data folder, and
  a per-profile `HERMEX_DESKTOP_INSTANCE_PORT`; the desktop window is created hidden
  (`HERMEX_HARNESS_HIDDEN=1`) and never shown or focused.
- The harness snapshots pre-existing `hermex.exe` PIDs before/after and only kills its own spawned
  process trees; it never kills by image name and never touches an operator's running instance.
- WebView2 requires a valid Windows `USERPROFILE`/`TEMP`; the harness pins those to the real OS
  profile only for WebView2 while Hermex profile/storage stay in the isolated temp tree.
- The decoy `HERMES_HOME` must remain untouched (only its initial sentinel file).

## Coverage

- **cli.families**: every `--help` command family with a live action, expected exit code, and output
  sentinel (74 commands; deferred commands are checked in their dedicated surfaces).
- **chat.providers**: persisted named custom provider round-trip with model and bearer auth header.
- **providers.custom**: dashboard auth, health/status, model options + refresh (including
  signed-in `openai-codex` and every credentialed catalog/OAuth provider even when another route
  is active; Codex device `/start` -> poll -> token exchange sign-in completion against a loopback
  OAuth fixture stores fresh tokens and keeps Luna listed), own-client OAuth policy (the fixture
  supplies `HERMEX_CODEX_OAUTH_CLIENT_ID` via the profile `.env` and asserts the fixture received
  it; a binary scan asserts no upstream public CLI client IDs are bundled; start without a
  configured client ID returns HTTP 400 pointing at `HERMEX_CODEX_OAUTH_CLIENT_ID` /
  `HERMEX_XAI_OAUTH_CLIENT_ID`), custom endpoint local/remote scope + persistence across restart,
  remote error labels/logging, env round-trip, browser real-profile discovery, core API shapes, and
  no `unsupported_host`.
- **desktop.ui / TUI evidence**: on Windows the harness writes `upgrade-tui-evidence.txt` and
  `installer-tui-evidence.txt` next to the JSON report when `--json-out` is supplied; tests run
  hidden/isolated by default, and operator-instance tests are only performed when the owner
  explicitly lifts isolation.
- **tools**: terminal, file write/read, memory, skill view, cron create, delegate transcript, web
  search fixture.
- **sessions**: CLI create/list/export/resume; gateway `session.mutate` rename/model/reasoning/
  workspace/archive receipts + config persistence.
- **gateway**: readiness, control-socket ticket (Windows named pipe), WebSocket streaming chat,
  transcript resume, provider auth status/refresh RPCs, read methods, port release.
- **messaging**: Telegram and Discord live loopback delivery (path/body/auth), Slack manifest.
- **config.migration**: legacy `~/.hermes` copy/marker (`.env` excluded), old config version
  migration, CLI profile lifecycle (scrubbed export, import, rename/describe/delete, alias
  create/remove, import of a standard upstream Hermes-layout `tar.gz` profile), profile
  distributions (`install` local/git manifest validation, `info`, `update` preserving user data and
  config, `--force-config`, refusal to overwrite without `--force`), foreign-session import
  (`sessions import` for Claude Code and Codex CLI fixtures + clear source/file errors), and
  profile identity (rename rekeys `sessions.profile` + `previous_names`; migrate-retry idempotent;
  delete + purge-retry idempotent).
- **nous.router**: Hermex Router coming-soon, no local Nous provider, removed handoff, rejected env
  write, cloud/portal placeholders, disabled official pulls/notices; Codex/OAuth provider cards
  remain listed and signed-in Codex Luna models stay selectable. 
- **update.install**: update plan, state compat, uninstall summary/dry-run, version/layout. On
  Windows adds enterprise upgrade checks: single-invocation first-try swap + self-verification +
  receipt log, upgrade while the target binary is locked by a live `serve` process, corrupt-download
  SHA-256 rollback (target unchanged), staged-version mismatch no-swap, already-latest no-op with
  no archive request, forced TUI frame evidence, installer TUI + plain fallback in an isolated
  `LOCALAPPDATA`/`USERPROFILE`, and license/notices staged into the install directory (including
  the in-place upgrade path).
- **providers.deploy_tls**: local CA+leaf HTTPS fixture that returns Deploy's exact 400 HTML if a
  TLS close_notify arrives before the response and rejects an empty `tools: []` array exactly like
  real Deploy; asserts no close_notify, expected request shape, gateway round-trip `DEPLOY_TLS_OK`,
  and the operator-shaped named `deploy` provider (`/api/v1`,
  `deepseek-ai/deepseek-v4.1-flash-1214`, streaming gateway turn through `serve` + gateway probe)
  omits `tools` and completes `DEPLOY_TLS_OK`.
- **desktop.ui**: hidden CDP desktop checks for pages, settings rows, appearance, providers,
  notifications, Machines target toggle, About/channel, model picker/Refresh, chat round-trip,
  recent-chat SWR (cached rows, route-return refresh without opening a chat, snapshot persistence),
  no reload loop, journal/log checks, and a reopen-with-hung-remote case (silent SSH socket) that
  asserts CDP responsiveness, heartbeat/bridge liveness, bounded remote timeout, and cached rows.
- **isolation**: decoy untouched, pre-existing operator PIDs preserved, harness home separate.
- **external**: only owner-account/decision items (third-party OAuth accounts, Azure signing
  secrets, live WhatsApp/Slack accounts).

The CI gate is the `agent-e2e` job in `.github/workflows/desktop.yml`; tag `attach-release` waits
on it before attaching the unified Windows archive.

## Desktop bridge contract check

`scripts/harness/contract_inventory.mjs` against the pinned upstream v1.1.1 renderer reports
328 bridge contracts across 194 roots, 227 HTTP contracts, 145 RPC contracts, and 0 known gaps.
The bridge audit lane adds `scripts/desktop/audit-bridge-contract.mjs` (26 critical contracts);
run it alongside:

```bash
node scripts/desktop/audit-bridge-contract.mjs
node --check desktop/bridge/desktop-bridge.js
```

Windows packaging and workflow contract checks (no Windows host or Wine needed):

```bash
CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target \
CARGO_BUILD_JOBS=1 cargo test --offline --locked --test windows_packaging
```

## Legacy Zeryn harness

The older Python harness (`scripts/harness/run.sh` / `hermex_harness.py`) remains in the tree for
historical parity fixtures, but it targets an older CLI surface and is not the release gate. Use
`agent_e2e.py` above for pass/fail coverage and CI.
