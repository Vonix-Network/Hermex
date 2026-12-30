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
  `HERMEX_XAI_OAUTH_CLIENT_ID` / `HERMEX_MINIMAX_OAUTH_CLIENT_ID`), MiniMax own-client device
  flow (`providers.minimax.oauth-start` + `providers.minimax.oauth-signin-completes` poll and flat
  auth state), debug public summary upload/delete with a loopback paste fixture (allowlisted
  summary only, pending auto-delete tracking, dpaste fallback/delete refusal, `/debug` no-upload
  notice), custom endpoint local/remote scope + persistence across restart,
  remote error labels/logging, env round-trip, browser real-profile discovery, core API shapes, and
  no `unsupported_host`. `/api/tools/toolsets` checks verify real configurable rows with
  descriptions/tool lists; MCP API checks create a stdio fixture server, verify the
  `mcp-<name>` row is enabled by default with its description/tools, probe it through
  `/api/mcp/servers/{name}/test`, toggle it off/on through `/api/tools/toolsets/{name}` with
  persistence, round-trip a builtin toolset (`todo`), and delete it. Version consistency checks
  assert CLI `--version`, `/api/status`, `/api/health`, and `system.stats` report the same
  `build_version` (`version.cli-identity`, `version.api.matches-cli`,
  `version.api.system-stats-parity`) and that update-check reports the running build
  (`version.update-check.current-consistent`). Hermex Market API checks cover
  `api.market.overview` (`.hermex-coming-soon`, `.hermes-available`,
  `.deploy-reasoning-levels`, `.deploy-profiles`), `api.market.hermes.catalog` plus query
  filtering, and a local-git `api.market.hermes.download-local-git` fixture (gated by
  `HERMEX_MARKET_ALLOW_LOCAL_SOURCES`; reported `external` when git is unavailable). Remote
  version/update mismatch handling and the honest unavailable-version fallback are covered by the
  desktop bridge test `desktop/bridge/desktop-bridge.test.mjs` (scoped `getVersion` remote
  `backendVersion` with readiness and `/api/status` fallback, remote update check, managed remote
  update receipt/refusal, target-changed skip, and no hardcoded `1.1.1` fallback).
- **desktop.ui / TUI evidence**: on Windows the harness writes `upgrade-tui-evidence.txt` and
  `installer-tui-evidence.txt` next to the JSON report when `--json-out` is supplied; tests run
  hidden/isolated by default, and operator-instance tests are only performed when the owner
  explicitly lifts isolation.
- **tools**: terminal, file write/read, memory, skill view, cron create, delegate transcript, web
  search fixture; profile system-prompt check (`SOUL.md`, `MEMORY.md`, skills index), default
  production tool advertisement without `--tools`, and `tool.mcp.default-enabled-stdio`: a
  default-enabled `mcp_servers.harness` stdio fixture is advertised as `mcp__harness__echo` and
  called by CLI `chat` with no `--tools` flag; `plugin.provenance.descriptions-and-references`
  checks the secure-input manifest/README and `plugins/README.md` catalog references. New Rust
  regressions: `tests/mcp_runtime.rs` (loopback Streamable-HTTP fixture, default enablement,
  schema passthrough, filters, tool call, toolset rows/toggles, name sanitize/clamp).
- **sessions**: CLI create/list/export/resume (with profile system prompt/memory/skills on every
  turn, including default tool-enabled chat); gateway `session.mutate`
  rename/model/reasoning/workspace/archive receipts + config persistence.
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
  receipt log, live release-feed `update --check` against the isolated installed-path fixture,
  upgrade while the target binary is locked by a live `serve` process, corrupt-download
  SHA-256 rollback (target unchanged), staged-version mismatch no-swap, already-latest no-op with
  no archive request, forced TUI frame evidence, `/update --yes` REPL relaunch to the updated
  binary, installer TUI + plain fallback in an isolated `LOCALAPPDATA`/`USERPROFILE`, and
  license/notices staged into the install directory (including the in-place upgrade path).
- **providers.deploy_tls**: local CA+leaf HTTPS fixture that returns Deploy's exact 400 HTML if a
  TLS close_notify arrives before the response and rejects an empty `tools: []` array exactly like
  real Deploy; asserts no close_notify, expected request shape, gateway round-trip `DEPLOY_TLS_OK`,
  and the operator-shaped named `deploy` provider (`/api/v1`,
  `deepseek-ai/deepseek-v4.1-flash-1214`, streaming gateway turn through `serve` + gateway probe)
  completes `DEPLOY_TLS_OK`. The gateway exact-path assertion accepts intentional production
  tools but rejects explicit empty `"tools":[]`/malformed entries and requires any present tools
  to be non-empty valid OpenAI function-tool objects (auth/model/stream assertions kept); no
  product path emits `"tools":[]` (`tests/provider_deploy_shape.rs` pins this).
- **desktop.ui**: hidden CDP desktop checks for pages, settings rows, appearance, providers,
  notifications, Machines target toggle, About/channel, model picker/Refresh, chat round-trip
  (including captured request system prompt with the profile `SOUL.md`, `MEMORY.md`, and skills
  index plus production tools), Hermex Market UI (`desktop.market.page-opens`,
  `.hermex-coming-soon`, `.hermes-catalog`, `.no-disabled-catalog-error`), reasoning pill
  resolution (`desktop.reasoning-pill.resolved-after-create`), session auto-naming
  (`desktop.session.auto-name`), client/backend version parity (`desktop.version.api-status`,
  `desktop.version.client-backend-parity`), recent-chat SWR (cached rows, route-return refresh
  without opening a chat, snapshot persistence), no reload loop, journal/log checks, and a
  reopen-with-hung-remote case (silent SSH socket) that asserts CDP responsiveness,
  heartbeat/bridge liveness, bounded remote timeout, and cached rows.
- **v1.1.2-p2-rs check status:** the checks above exist in `scripts/harness/agent_e2e.py` and
  `scripts/harness/desktop_e2e.mjs` in the working tree. Feature workers report focused tests
  green (`gateway_core` 19, `gateway_desktop` 10, `market` 5, `provider_runtime` 19,
  `provider_custom_route` 3, `config_semantics` 12, desktop bridge test, `version_v110` 3,
  `update_windows` 4, `web_api_routes` 7, Tauri lib 19; renderer vitest 11 focused / 64
  plugins-tab / 108 capabilities, sidebar test 2; `cargo check --all-targets --locked` + rustfmt
  clean). **Final rebuilt-binary full harness: PASSED — `HARNESS_EXIT=0`, 13/13 surfaces, 303
  checks passed, 0 failed, 3 external** (`external.owner-accounts`, `external.azure-signing`,
  `external.whatsapp-accounts`); JSON `target/agent-e2e-p2-final.json`, log
  `target/agent-e2e-p2-final.log` (temp cleanup false). Surfaces: `cli.families` 93,
  `chat.providers` 3, `providers.custom` 59, `tools` 11+1 ext, `sessions` 5, `gateway` 8,
  `messaging` 4, `config.migration` 23, `nous.router` 10, `update.install` 19+1 ext,
  `desktop.ui` 61+1 ext, `providers.deploy_tls` 4, `isolation` 3. Binary SHA-256: CLI
  `target/release/hermes-agent-rs.exe`
  `3b5b263d694df463a2636c63c5c3922657da37c0274a14ceb0e0c03cea9cbacf` (Hermex v1.1.2-p2-rs);
  Tauri CDP `desktop/tauri/target/release/hermex-desktop.exe`
  `59dae7cd92ce38b701fda7885815dddff4935aff05813b5c8e14bf6e288b227d`. Harness-only reliability
  fixes (`navigateSettingsRow` retry + model picker polling in `desktop_e2e.mjs`) applied;
  binaries unchanged, all checks strict. Follow-up fixes included named custom provider
  resolution, plugin provenance README literal, and the corrected Deploy exact-path assertion.
  Commit `f656f44` + tag `v1.1.2-p2-rs` were pushed; CI `52713510107` / build-release
  `52713520049` failed on gateway auto-title race (upgrade now deferred until turn settlement,
  only when no steer/redirect queued; provider-unavailable immediate; legacy fixtures
  explicit/updated), Linux temp-root permissions (`tests/market.rs`/`tests/mcp_runtime.rs`
  chmod 0700 on Unix), `unused_mut` in `src/web_market.rs`, and regenerated brand baseline
  (`hermes_capital` 222→233, `hermes_lower` 404→233; check OK), while desktop E2E jobs passed.
  Post-CI tests passing: lib `prompt_admission` 1, lib `submission_and_input` 1, `gateway` 1,
  `gateway_methods` 6, `usage_accounting` 7, `gateway_core` 19, `gateway_desktop` 10. Fix commit
  + tag move + CI rerun are in progress; **no release is published yet**.
- **isolation**: decoy untouched, pre-existing operator PIDs preserved, harness home separate.
- **external**: only owner-account/decision items (third-party OAuth accounts, Azure signing
  secrets, live WhatsApp/Slack accounts).

The CI gate is the `agent-e2e` job in `.github/workflows/desktop.yml`; tag `attach-release` waits
on it before attaching the unified Windows archive. The **full harness must pass (0 failed) on
the rebuilt final tree before any release** — the final rebuilt-binary hidden desktop
`agent_e2e.py --cdp-port 9223` run has **PASSED** (13/13 surfaces, 303 checks, 0 failed, 3
external). Commit `f656f44` + tag `v1.1.2-p2-rs` were pushed but CI `52713510107` /
build-release `52713520049` failed on the follow-up items above (desktop E2E jobs passed); fix
commit + tag move + CI rerun are in progress and **no release is published yet**.

## Rust Anything parity lane

Rust Anything is the separate 1:1 Hermes functionality parity driver (recorded upstream Python
oracle behavior replayed against Rust units), complementary to this E2E harness. **Status:
verification complete except `size`; `rust-anything gate` NOT passed — `[[size]]` waiver pending
user approval.** Safe-load lane final state: **299/299 recorded cases**; 29 fresh + 30 boundary
held-out **0 fail**; fuzz/exhaustive corpora **0 mismatches**; clippy/fmt/tests/unsafe/lockfile/
ported/panics/runtime/side-effects/literals/coverage/api/canary/build all pass. ONLY `size` fails
in `parity/rust-anything/24-gate-final.json` (`passed: false`, `failed: ["size"]`; ~2,433 Rust
code lines vs 536; frozen `Cargo.toml` has no YAML crate). `[[size]]` waiver pending user
approval — do not claim gate passed. Artifacts: `parity/rust-anything/{19..24...json}`,
`parity/rust-anything/safe-load-rs/src/port.rs`.

- **Oracle pin:** Hermes Agent v1.1.1 `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`
  (`parity/UPSTREAM-PIN.json`; snapshot `C:/Users/Richard/tools/hermes-v111`). Workspace tool
  reports `rust-anything 6.0.0` (`rust-anything --version`).
- **Commands:** `rust-anything --help`; `rust-anything setup`;
  `rust-anything go -- <slow command of this app>`; `rust-anything gate` (plus `app record` /
  `app replay` and `obligations --check` in `PORT-CHECKLIST.md`).
- **Gate criteria:** `rust-anything gate` passes only when recorded behavior matches with no
  unaccepted known diffs/failures, held-out cases pass, the tests baseline is present and
  regression-free, and the recording was not silently reduced. Lane closure still requires
  "How a line is closed" in `PORT-CHECKLIST.md`; bug lanes and mapping live there and in
  `docs/PARITY-MATRIX.md`.
- **Policy — do not port upstream bugs:** Hermex must not reproduce upstream defects. Where
  upstream behavior is buggy, Hermex should do better while remaining near/imperceptibly
  identical for normal users; every intentional divergence or fix must be recorded in the parity
  ledger/report (e.g., `docs/PARITY-MATRIX.md`, `PORT-CHECKLIST.md`, `PORT-DECISIONS.md`) with
  its reason and evidence, never silently accepted as a known difference.
- **Release gate:** full `agent_e2e.py --cdp-port 9223` (0 failed) and the final rebuilt-binary
  harness have passed; CI on tag `f656f44` failed on post-CI follow-up items (now fixed, fix
  commit + tag move + CI rerun in progress), repository fmt/check/all-targets gate and
  CI/release workflows remain pending, and **release is not yet published**. Rust Anything
  `gate --json` is **not passed**: it is `passed: false` solely on `failed: ["size"]`, with the
  `[[size]]` waiver pending user approval.

## GPUI parity harness (branch-only, blocked)

The GPUI desktop is **not in `main`**; its screenshot gates exist only on
`origin/feat/gpui-native-gui` @ `3c9c941` (`desktop/gpui/parity/run.sh`,
`oracle_compare.sh`, `PARITY.md`, `PROGRESS.md`, `REPORT.md`, and
`.github/workflows/gpui.yml`). They are not invoked by `agent_e2e.py`, and no GPUI run has been
performed on this host or current tree.

- **Prerequisites (unmet locally):** nightly Rust (`desktop/gpui/rust-toolchain.toml`; gpui 0.3.0
  edition 2024 uses unstable std APIs); crates.io `gpui`/`gpui_platform 0.3.0` (reachable;
  fetched into the local cargo cache during this inspection, not vendored); Linux X11/Xvfb +
  lavapipe Vulkan ICD + `xdotool` + ImageMagick 6 (`import`/`compare`) for screenshots. This
  Windows host has no nightly toolchain and none of `xvfb-run`, `xdotool`, `import`, or `compare`.
- **What the branch harness checks:** `parity/run.sh` renders 12 deterministic fixture shots
  (`--fixture`, fixed `HERMEX_GPUI_FIXED_NOW`, isolated temp `HERMEX_HOME`) and requires ≥0.985
  normalized-RMSE similarity against committed baselines; `parity/oracle_compare.sh` compares 6
  screens against oracle captures from Hermes Desktop **v1.1.0** (`064c0c9d`, threshold 0.90).
  The `GPUI Desktop` workflow runs fmt/clippy/test/release on ubuntu/macos/windows plus a
  Linux-only Xvfb smoke screenshot; latest branch run `51580822989` passed all three OS
  compile/test on 2026-12-24. It does not run the baseline/oracle comparison scripts, does not
  prove Windows/macOS GUI behavior, and the workflow is absent on `main`.
- **To validate:** rebase onto current `main`, install nightly, build/test `desktop/gpui`, run
  `parity/run.sh` and a re-captured v1.1.1 `oracle_compare.sh` on Linux, then real Windows/macOS
  GUI smoke (titlebar drag, resize, chat/settings/attachments) and owner signoff per `TEAM.md`;
  gate all `GPUI Desktop` workflow jobs. Tauri remains the shipping desktop; do not claim GPUI
  works until these pass.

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
