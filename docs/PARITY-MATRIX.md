# Hermex Parity Matrix — upstream Hermes Agent v1.1.1

Working model (Pargon, Dec 25 2026 ~22:11 EST): **ONE agent owns Hermex end to end; no delegation
fan-out.** This matrix is the single source of truth; work proceeds top-down one gap at a time and
every fix is re-verified against upstream Hermes behavior by the same agent.

Status values: **match** (1:1 behavior), **partial** (some behavior), **broken** (present but
wrong), **missing** (absent/refused), **unknown** (not yet audited on this row), **blocked**
(source/prerequisites not present on `main` or not validatable on this host).

- Upstream pin now **Hermes Agent v1.1.1** `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`
  (`parity/UPSTREAM-PIN.json`, cloned 27 Dec 2026 from `NousResearch/hermes-agent`). v1.1.0
  (`064c0c9d`) was the prior pin; 275 upstream commits were triaged.
- Evidence names a test, log line, artifact or live capture. No row is closed on a builder claim.
- Per-command audit detail: `docs/HERMEX-CLI-PARITY-AUDIT.md` (Part 3, 73 oracle commands).
- Rebrand detail: `docs/REBRAND-AUDIT.md`; task list: `docs/TEAM-TASKS.md`.

## Rust Anything parity lane (verification complete except `size` waiver pending; gate NOT passed)

- **Status:** safe-load lane final state: **299/299 recorded cases**; 29 fresh + 30 boundary
  held-out **0 fail**; fuzz/exhaustive corpora **0 mismatches**; clippy/fmt/tests/unsafe/lockfile/
  ported/panics/runtime/side-effects/literals/coverage/api/canary/build all pass. ONLY `size`
  fails in `parity/rust-anything/24-gate-final.json` (`passed: false`, `failed: ["size"]`; ~2,433
  Rust code lines vs 536; frozen `Cargo.toml` has no YAML crate). `[[size]]` waiver is pending
  user approval — **do not claim `rust-anything gate` passed.** Artifacts:
  `parity/rust-anything/{19..24...json}`, `parity/rust-anything/safe-load-rs/src/port.rs`.
- **Oracle pin:** upstream Hermes Agent v1.1.1
  `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec` (`parity/UPSTREAM-PIN.json`; read-only snapshot
  `C:/Users/Richard/tools/hermes-v111`). Workspace tool reports `rust-anything 6.0.0`
  (`rust-anything --version`; historical L0 verification recorded 5.3.0).
- **Commands:** `rust-anything --help`; `rust-anything setup` (register MCP server + workflow
  skill; `--agent <claude|codex|cursor|gemini|opencode>`, `--dry-run`, `--json`);
  `rust-anything go -- <slow command of this app>` (profile → bridge/record hot function → agent
  port → build/diff/gate → enable only on match; `--root`, `--function`, `--lang`, `--count`,
  `--rounds`, `--min-cases`, `--json`); `rust-anything gate` (definition-of-done verdict;
  `--json`, `--held-out-cases`, `--history`). Whole-app `rust-anything app record/replay` and
  `rust-anything obligations --check` remain in `PORT-CHECKLIST.md` "Gate commands".
- **Gate criteria:** `rust-anything gate` passes only when recorded behavior matches with no
  unaccepted known diffs/failures, held-out cases pass, the tests baseline is present and
  regression-free, and the recording was not silently reduced. Lane closure still requires
  "How a line is closed" (reachable production path, deterministic test/recorded case,
  fmt/check/all-targets green, recorded oracle case or accepted ADR, closing commit hash in **ev:**).
- **Policy — do not port upstream bugs:** Hermex must not reproduce upstream defects. Where
  upstream behavior is buggy, Hermex should do better while staying near/imperceptibly identical
  for normal users; record every intentional divergence/fix (root cause, upstream behavior,
  Hermex behavior, evidence) in this matrix, `PORT-CHECKLIST.md`/`PORT-DECISIONS.md`, and the Rust
  Anything report — never as a silent known difference.
- **Gate criteria current verdict:** `parity/rust-anything/24-gate-final.json` is
  `passed: false` with `failed: ["size"]` only; the `[[size]]` waiver is pending user approval,
  so `rust-anything gate` has **not** passed.
- **Bug → parity line mapping:** `BUG-01` → L23-01 (session system prompt/memory/skills/tools),
  `BUG-02` → L23-06 (reasoning fields), `BUG-03`/`BUG-04` → L23-07 (session list refresh/remote
  timeout), `BUG-05`/`BUG-06` → L23-08 (version/update), `BUG-07` → L23-03 (MCP/toolsets),
  `BUG-08` → L23-04 (plugin provenance/secure-input), `BUG-09` → L23-09 (auto-naming),
  `BUG-10` → L23-10 (Hermex Market), `BUG-11` → L23-11 (named custom provider resolution),
  `BUG-12` → L23-12 (Deploy exact-path assertion + plugin provenance literal),
  `BUG-13`/`BUG-14` → L23-13 (gateway auto-title race; CI fixture perms/clippy/brand baseline).
  When the Rust Anything worker names a unit/crate for a lane, attach its `gate --json` output
  before flipping that lane's status.

## GPUI lane (experimental, branch-only) — blocked

- **Status: BLOCKED / not in `main` or the current candidate.** No `desktop/gpui`, no `gpui`
  dependency in root/desktop `Cargo.toml`/`Cargo.lock`, and no `.github/workflows/gpui.yml` on
  `main` (Tauri remains the shipping desktop). Source lives only on remote branch
  `origin/feat/gpui-native-gui` @ `3c9c941` (2026-12-24; 7 ahead / 106 behind `main` @ `c05d474`;
  merge-base `020024b` 2026-12-23); there is no local branch/checkout. No GPUI build, test, or
  launch was run in this investigation, and no GPUI UI pass is claimed.
- **Exists on branch:** standalone `desktop/gpui` workspace (`hermex-gpui`, `gpui = "=0.3.0"`,
  `gpui_platform = "=0.3.0"` with `x11`/`wayland`, path dependency on root crate, own lockfile,
  nightly `rust-toolchain.toml`), source modules (main/app/backend/chat/sidebar/settings/
  text_input/markdown/theme/style/icons), 8 unit tests, bundled fonts/icons, parity docs
  (`PARITY.md`, `PROGRESS.md`, `REPORT.md`), screenshot harness (`parity/run.sh` 12 baselines
  ≥0.985; `oracle_compare.sh` 6 oracle screens vs Hermes Desktop v1.1.0 `064c0c9d`), and
  `GPUI Desktop` workflow (ubuntu/macos/windows build/test/release + Linux-only Xvfb smoke).
  Latest branch CI run `51580822989` (2026-12-24) succeeded on ubuntu/macos/windows; the
  workflow is absent on `main`.
- **Dependency / toolchain access:** crates.io is reachable — `cargo search`/`cargo info` resolve
  `gpui 0.3.0` and `gpui_platform 0.3.0` (Apache-2.0, crates.io; fetched to local cargo cache
  during inspection, not vendored; branch lockfile includes `gpui_platform_windows`). Branch
  pins nightly because gpui 0.3.0 (edition 2024) uses unstable std APIs; local rustup has only
  stable `1.99.1` msvc/gnu and **no nightly** → local build **blocked**. `deny.toml` allows
  Apache-2.0 and crates.io, but license/notices/owner dependency review is pending.
- **Platform blockers:** branch docs claim (Linux, 2026-12-24) fmt/clippy clean, 8 tests pass,
  12/12 baseline shots, 6/6 oracle screens (RMSE similarity 0.9469–0.9673), startup ~515 ms /
  idle ~180–194 MiB on Xvfb+lavapipe — historical branch claims, not verified on this host or
  current `main`. This Windows host lacks `xvfb-run`, `xdotool`, ImageMagick (`import`/`compare`),
  and lavapipe; Windows/macOS CI compile/test only; Windows titlebar drag/`window_decorations`
  still need real VM smoke; oracle coverage is 6 screens from **v1.1.0 only** (no v1.1.1 oracle,
  no approval dialogs/transient states, simplified nested OAuth/model/cron forms, bytes-only
  attachments without thumbnails/lightbox/paste/session workspace staging).
- **Validation plan:** rebase/merge onto current `main` and resolve v1.1.1/v1.1.2 API drift;
  install nightly and run in `desktop/gpui`: `cargo fmt -- --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo build --release`; on Linux
  run `parity/run.sh` + `oracle_compare.sh` with the oracle re-captured against current v1.1.1
  (`4f19896848cf`); real Windows/macOS GUI smoke; all `GPUI Desktop` workflow jobs green on the
  PR; upstream UI comparison and owner signoff per `TEAM.md`; add license/notices/packaging/
  release wiring before any Tauri replacement.

## Shared frontend/runtime + optional headless backend lane (design, pending implementation)

- **Status: DESIGN ONLY / PENDING IMPLEMENTATION.** Read-only audit and implementation-ready
  design: **`docs/FRONTEND-RUNTIME.md`**; checklist items `RT-01…RT-07` in `PORT-CHECKLIST.md`.
  **No implementation, build, or RAM/process measurement is claimed**; no current behavior is
  changed by this lane.
- **Verified current state:** Tauri (`desktop/tauri`) embeds web server + gateway in-process
  on loopback ephemeral ports with a Tauri-only single-instance handshake and closes with the
  window; Windows unified `hermex.exe` is the Tauri build. GPUI (`origin/feat/gpui-native-gui`
  only) is a separate crate with in-process loopback backend and no `tauri`/`wry`/`webview2-com`
  crates. `hermex serve` is foreground-only, loopback-only, prints a JSON readiness token for
  SSH attach, persists `serve.json` without token, and has no local attach client, per-profile
  backend lock, or static renderer serving. Opt-in packaging entries (Windows `-Autostart`
  Scheduled Task, Linux `packaging/hermex.service`) invoke `hermex gateway run`, which the
  current CLI parser does not implement — there is no working terminal-free backend/service
  today. Cron has a per-profile owner lock; MCP caches/servers are per-process.
- **Proposed:** separate CLI/backend (`hermex`, zero Tauri) + `hermex-desktop` (Tauri) +
  `hermex-gpui` launchers sharing one `ProfileHome`; per-profile single-instance lock +
  loopback discovery/token file; frontends attach to a running backend or embed one when none
  runs; opt-in per-user backend service (Windows logon Scheduled Task, not SCM service by
  default; Linux systemd user unit; macOS LaunchAgent; disabled by default, explicit
  uninstall); explicit `--web-ui` static serving with no browser auto-launch; token rotation,
  version handshake, update/restart coherence; measured process/RSS acceptance (GPUI-only zero
  Tauri/WebView2, Tauri-only zero GPUI, backend-only zero frontends, shared daemon one
  backend). GPUI UI parity remains blocked on the GPUI lane.
- **Evidence:** `docs/FRONTEND-RUNTIME.md` §2 (current state with files/symbols) and §3–§6
  (design/acceptance). Status stays **design/pending** until RT items land with recorded
  evidence.

## Latest patch release

- **`v1.1.2-p2-rs` — working candidate; fixed locally, focused tests pass; final rebuilt-binary
  full harness passed; fix commit pending CI rerun; release not yet published.** Uncommitted working-tree work on top of
  published `v1.1.2-p1-rs` (upstream Hermes v1.1.1 `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`).
  Commit `f656f44` + tag `v1.1.2-p2-rs` were pushed; CI `52713510107` / build-release
  `52713520049` failed on follow-up items while desktop E2E jobs passed (no release published
  yet; fix commit + tag move + CI rerun in progress); feature workers report focused tests green
  (counts/evidence in `PORT-CHECKLIST.md` L23). **Final rebuilt-binary full
  harness: PASSED — `HARNESS_EXIT=0`, 13/13 surfaces, 303 checks passed, 0 failed, 3 external**
  (`external.owner-accounts`, `external.azure-signing`, `external.whatsapp-accounts`); JSON
  `target/agent-e2e-p2-final.json`, log `target/agent-e2e-p2-final.log` (temp cleanup false).
  Surfaces: `cli.families` 93, `chat.providers` 3, `providers.custom` 59, `tools` 11+1 ext,
  `sessions` 5, `gateway` 8, `messaging` 4, `config.migration` 23, `nous.router` 10,
  `update.install` 19+1 ext, `desktop.ui` 61+1 ext, `providers.deploy_tls` 4, `isolation` 3.
  Binaries: CLI `target/release/hermes-agent-rs.exe` SHA-256
  `3b5b263d694df463a2636c63c5c3922657da37c0274a14ceb0e0c03cea9cbacf` (Hermex v1.1.2-p2-rs);
  Tauri CDP `desktop/tauri/target/release/hermex-desktop.exe` SHA-256
  `59dae7cd92ce38b701fda7885815dddff4935aff05813b5c8e14bf6e288b227d`. Harness-only reliability
  fixes (`navigateSettingsRow` retry + model picker polling in `desktop_e2e.mjs`) applied;
  binaries unchanged, checks strict. Follow-up fixes included named custom provider resolution
  (`provider_runtime` 19, `provider_custom_route` 3, `config_semantics` 12 passed),
  `plugins/README.md` literal `plugins/secure-input/README.md`, and corrected Deploy exact-path
  assertion. Post-CI follow-up fixes landed: gateway auto-title race (upgrade deferred to turn
  settlement; tests lib `prompt_admission` 1, lib `submission_and_input` 1, `gateway` 1,
  `gateway_methods` 6, `usage_accounting` 7, `gateway_core` 19, `gateway_desktop` 10), Linux
  fixture permissions (`tests/market.rs`, `tests/mcp_runtime.rs` chmod 0700 on Unix), clippy
  `unused_mut` in `src/web_market.rs`, and brand baseline regeneration (`hermes_capital`
  222→233, `hermes_lower` 404→233; check OK). Every line still closes only with the closing
  commit hash in **ev:** and CI/release publication; **fix commit + tag move + CI rerun in
  progress; release not yet published.**
  - Session system prompt/memory/skills/default production tools for CLI, dashboard, and desktop
    gateway turns (`src/agent.rs`, `src/gateway.rs`, `src/tools.rs`; Rust regressions in
    `tests/provider_runtime.rs`, `tests/gateway_provider_turn.rs`; harness `tool.prompt.*`,
    `desktop.chat.system-prompt-soul-memory-skills`, `desktop.chat.production-tools-advertised`).
  - `/update` REPL confirm/relaunch, `/debug` share/delete, own-client MiniMax OAuth + Qwen
    import, memory OAuth 404, live `update --check` (`src/cli/repl.rs`, `src/cli/extras.rs`,
    `src/provider/minimax.rs`, `src/cli/update.rs`, `src/web_memory.rs`; `tests/provider_minimax.rs`,
    harness `debug.*`, `providers.minimax.*`, `upgrade.check.uses-live-release-feed`,
    `upgrade.slash-command.relaunch`).
  - MCP default enablement + configurable toolsets + bounded runtime (`src/mcp_runtime.rs`,
    `src/toolset_catalog.rs`, `src/web_tools.rs`, `src/web_mcp.rs`; `tests/mcp_runtime.rs`,
    harness `api.mcp.*`, `api.toolsets.*`, `tool.mcp.default-enabled-stdio`).
  - Plugin provenance docs + secure-input toggle (`plugins/README.md`,
    `plugins/secure-input/README.md`, `src/secure_input.rs`; harness
    `plugin.provenance.descriptions-and-references`); base upstream skills sync + Hermex skill
    pack expansion (`skills/**`).
  - Reasoning pill/gateway policy fields (`src/gateway.rs::session_reasoning_fields`,
    `src/gateway/compat.rs::session_mutate`; harness
    `desktop.reasoning-pill.resolved-after-create`).
  - Sidebar refresh on connection/profile switch + bounded remote timeout/cache revalidation
    (`use-sidebar-background-refresh.ts`, `desktop-bridge.js`, `desktop/tauri/src/remote.rs`;
    renderer test + `desktop.remote-hung.*`).
  - Client/backend version consistency (`src/operations.rs::build_version`,
    `/api/status`/`/api/health`/`system.stats`, `serve --json` readiness `version`, Tauri
    `hermes:app:version`), desktop update apply (`hermes:updates:apply`, `updates_check`
    release-list + fallback, honest updater output classification), numeric patch-tag ordering
    in updater (`src/cli/update.rs`), and remote mismatch/update handling (bridge `getVersion`
    with scoped remote `backendVersion` from readiness or remote `/api/status`; scoped
    `/api/hermes/update/check` for Hermex SSH remotes; `hermes:remote:update-managed` pre/post
    versions + scope restore + receipt; honest refusal for upstream Hermes remotes; empty
    unavailable fallback instead of hardcoded `1.1.1`); harness `version.*`, `desktop.version.*`,
    bridge test `desktop/bridge/desktop-bridge.test.mjs`. Known gap: POSIX remote self-update not
    implemented (honest `update-failed` with manual guidance; Windows has the atomic path).
  - Session auto-naming parity (`src/agent.rs`, `src/gateway.rs`, `src/persistence.rs`;
    `tests/gateway_core.rs`/`tests/gateway_desktop.rs`; harness `desktop.session.auto-name`).
    Post-CI follow-up defers the model title upgrade until the gateway turn settles (and only
    when no `session.steer`/redirect follow-up is queued), removing single-slot/ScriptedProvider
    contention while the instant derived title + `session.title`/`session.info` still fire at
    turn start and the provider-unavailable path still starts immediately (lib `prompt_admission`
    1, lib `submission_and_input` 1, `gateway` 1, `gateway_methods` 6, `usage_accounting` 7,
    `gateway_core` 19, `gateway_desktop` 10). Deliberate limitations / fixed-not-ported-bug notes
    (not a full-parity claim): no auxiliary provider/model pinning or `response_format`/
    `max_tokens` knobs; upgrade uses the configured gateway route, now serialized after turn
    settlement; no auxiliary call in provider-unavailable path.
  - Hermex Market sections/direct Hermes plugin download/deployed-agent workflow/UI
    (`src/web_market.rs`, `tests/market.rs`, `capabilities/market/hermex-market.tsx`, harness
    `api.market.*`, `desktop.market.*`); CHANGELOG bullet appended.
  - CLI/agent named custom provider resolution (`providers.<name>` and legacy
    `custom_providers`): tool turns use profile-aware `resolve_provider`, shared custom endpoint
    lookup handles `providers.<name>` plus legacy `custom_providers` (list/dict), explicit named
    provider selects the entry's stored model, and route validation requires a configured
    provider with base URL; web `/api/chat`, ACP, delegate child, profile model assignment, and
    serve gateway keyless detection use profile-aware resolution (`src/agent.rs`,
    `src/custom_endpoints.rs`, `src/provider.rs`, `src/config.rs`, `src/acp.rs`,
    `src/delegate.rs`, `src/web_profiles.rs`, `src/cli/serve.rs`, `src/web_server.rs`;
    `tests/provider_runtime.rs` 19, `tests/provider_custom_route.rs` 3,
    `tests/config_semantics.rs` 12 passed). Deploy exact-path harness assertion corrected for
    intentional production tools (rejects empty/malformed tools; keeps auth/model/stream/
    `DEPLOY_TLS_OK`); `plugins/README.md` explicitly includes
    `plugins/secure-input/README.md`. CI tag follow-ups: gateway auto-title upgrade deferral,
    Linux temp-root `0700` perms in `tests/market.rs`/`tests/mcp_runtime.rs`, `src/web_market.rs`
    `unused_mut`, and regenerated brand baseline (`scripts/parity/brand-audit.py --write`;
    `hermes_capital` 222→233, `hermes_lower` 404→233; check OK). Commit `f656f44` + tag
    `v1.1.2-p2-rs` were pushed; CI `52713510107` / build-release `52713520049` failed on these
    items (desktop E2E jobs passed); no release published yet — fix commit + tag move + CI rerun
    in progress.
- **`v1.1.2-p1-rs`** (latest published tag; `c05d474`): OAuth fork-credential audit and policy
  fix (own-client Codex/xAI OAuth, no bundled upstream public client IDs) plus license and
  notices packaging (`LICENSE`, `THIRD-PARTY-NOTICES.md` staged in archives/installers/upgrade);
  content recorded in `CHANGELOG.md`. Release-workflow/asset proof for p2 is pending; historical
  p7/p6 proof below is preserved.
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
| Single binary / installer / update | **match (published through `v1.1.2-p1-rs`); p2 candidate fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | Latest published tag **`v1.1.2-p1-rs`** (`c05d474`; own-client OAuth audit/policy + license/notices packaging). Current working candidate **`v1.1.2-p2-rs`** is uncommitted, fixed locally with focused tests passing, and has passed the final rebuilt-binary full harness; **fix commit pending CI rerun; release not yet published** (commit `f656f44` + tag `v1.1.2-p2-rs` pushed; CI `52713510107` / build-release `52713520049` failed on follow-up items; desktop E2E jobs passed; no release asset/published release yet). Installed binary on this host remains `v1.1.1-p4-rs` while operator Hermex PID 45048 runs, so installs via `update --yes` are intentionally deferred under the no-disturb isolation rule. Prior published/verified: `v1.1.1-p7-rs` (CI `52233690742`/`52233690739` green; `hermex-windows-x64.zip` SHA-256 `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`), p6, p4, p3, p1, v1.1.1-rs, v1.1.0-p6/p7 (unified single exe, SHA-verified, `.prev` kept; `windows-install-e2e` green on p6). Evidence in `CHANGELOG.md`, `docs/APP-FUNCTIONAL-SWEEP.md`. |
| v1.1.2-p2-rs patch catch-up (working tree) | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | Uncommitted L23 lanes in `PORT-CHECKLIST.md` (system prompt/memory/skills/tools, `/update`+`/debug`+MiniMax/Qwen/memory OAuth, MCP runtime/toolsets, plugin provenance/secure-input, upstream skills sync, reasoning pill, sidebar refresh/remote timeout, version/update consistency, session auto-naming, Hermex Market, named custom provider resolution, Deploy harness/plugin-literal follow-ups, CI tag follow-ups (auto-title race/Linux perms/clippy/brand)). Workers report focused tests green (gateway_core 19, gateway_desktop 10, market 5, provider_runtime 19, provider_custom_route 3, config_semantics 12, bridge test, version_v110 3, update_windows 4, web_api_routes 7, Tauri lib 19; renderer vitest 11/64/108, sidebar test 2; `cargo check --all-targets --locked` + rustfmt clean; Vite build/brand patch/bridge embed done). **Final rebuilt-binary full harness: PASSED — `HARNESS_EXIT=0`, 13/13 surfaces, 303 checks passed, 0 failed, 3 external; JSON `target/agent-e2e-p2-final.json`, log `target/agent-e2e-p2-final.log`; harness-only reliability fixes applied, binaries unchanged, checks strict.** Commit `f656f44` + tag `v1.1.2-p2-rs` were pushed; CI `52713510107` / build-release `52713520049` failed on follow-up items (desktop E2E jobs passed); **fix commit + tag move + CI rerun in progress; release not yet published.** Still pending: CI/release workflows, release assets; Rust Anything `size` waiver pending user approval. |
| GPUI desktop lane (experimental) | **blocked — branch-only, not in `main`** | Source only on `origin/feat/gpui-native-gui` @ `3c9c941` (`desktop/gpui` standalone crate `hermex-gpui`, `gpui`/`gpui_platform 0.3.0`, 157 files / 19,276 insertions, `PARITY.md`/`PROGRESS.md`/`REPORT.md`, `parity/run.sh` + `oracle_compare.sh`, `.github/workflows/gpui.yml`); no `desktop/gpui`/gpui deps/workflow on `main`; 7 ahead / 106 behind `main`; latest branch CI run `51580822989` passed all three OS compile/test (2026-12-24). Local blockers: no nightly toolchain (branch pins nightly for gpui 0.3.0 unstable APIs); Windows host lacks Linux Xvfb/lavapipe/xdotool/ImageMagick; oracle is v1.1.0 only; no Windows GUI smoke or owner signoff. Tauri remains shipping desktop. |
| Shared frontend/runtime + optional headless backend lane | **design only / pending implementation** | Audit + design in `docs/FRONTEND-RUNTIME.md`; separate GPUI/Tauri launchers, opt-in per-user headless backend service, per-profile attach/arbitration, and RAM/process acceptance are **not implemented or measured** (no performance claim); `RT-01…RT-07` in `PORT-CHECKLIST.md`. |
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
| Desktop update apply + version identity (v1.1.2-p2-rs) | UI update check/apply, version display, and remote mismatch/update handling | `hermes:updates:apply` runs the unified updater (`update --yes --no-gateway-restart`) and only reports updated on `Hermex upgraded:`; `updates_check` reads `/releases?per_page=30` with `/releases/latest` fallback and selects the highest non-draft tag; `/api/status`, `/api/health`, `system.stats`, `serve --json` readiness, and Tauri `hermes:app:version` use `operations::build_version()`; numeric patch ordering in `src/cli/update.rs`; bridge scoped `getVersion` reports remote `backendVersion` (readiness or remote `/api/status` fallback), scoped `/api/hermes/update/check` reports remote behind state for Hermex SSH remotes and refuses upstream Hermes remotes, `hermes:remote:update-managed` runs remote updater with pre/post versions/restore/receipt and busy+target-changed guards, unavailable fallback is empty (no hardcoded `1.1.1`). Known gap: POSIX remote self-update not implemented (honest `update-failed` + manual guidance; Windows atomic path) | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/operations.rs`, `src/web_server.rs`, `src/web_system.rs`, `src/cli/serve.rs`, `desktop/tauri/src/lib.rs`, `desktop/tauri/src/shell.rs`, `desktop/tauri/src/remote.rs`, `desktop/bridge/desktop-bridge.js`, `desktop/bridge/desktop-bridge.test.mjs`, `src/cli/update.rs`; bridge test passed; operations 2 + update 3 unit tests; `version_v110` 3; `update_windows` 4; `web_api_routes` 7; Tauri lib 19; `cargo check --all-targets --locked` + rustfmt clean; harness `version.*`, `desktop.version.*` (final harness passed) |
| Session list refresh / remote stale sessions (v1.1.2-p2-rs) | sidebar refresh on connection/profile switch; bounded remote timeout with cached rows | per-`(connectionId, profile)` refresh scope revalidates on same-route scope change (not path-only) plus gateway-open refresh; SSH bridge timeout and Tauri clamp raised to 60s so cold tunnels are not cut at 20s while hung-remote reopen stays responsive | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `use-sidebar-background-refresh.ts` + `use-sidebar-background-refresh.test.tsx` (2 passed); `desktop/bridge/desktop-bridge.js`; `desktop/tauri/src/remote.rs`; harness `desktop.sidebar.*`, `desktop.remote-hung.*` (final harness passed) |
| Hermex Market (v1.1.2-p2-rs) | Hermex coming-soon section, Hermes plugin catalog/download, deployed-agent rebuild/test/install/share | `/api/market/overview`, `/api/market/hermes/{catalog,download}` (4 pinned built-ins, cache/refresh, download with SHA/subdir/size/symlink guards), `/api/market/deployments` create/list/get/cancel/install/share with real async agent spawn, validation-gated install and local share; Desktop Capabilities page renders `HermexMarket` and Plugins catalog reads the backend when the bridge exists | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/web_market.rs`, `tests/market.rs` 5 passed; `cargo check --all-targets --locked` passed; `capabilities/market/hermex-market.tsx` + `hermex-market.test.tsx` (vitest 11 focused / 64 plugins-tab / 108 capabilities passed), `catalog-data.ts`, `capabilities/index.tsx`; Vite build + brand patch (5,578 labels/45 files) + bridge embed; harness `api.market.*`, `desktop.market.*` (final harness passed) |
| Session auto-naming (v1.1.2-p2-rs) | new session gets a derived title then optional model upgrade | instant deterministic derived title (upstream `agent/title_generator.py` rules, word-boundary 48-char ellipsis) persisted and emitted (`session.title`, refreshed `session.info`); bounded best-effort provider JSON upgrade respects `auxiliary.title_generation.enabled`/`model_upgrade_enabled`/`language`; explicit/hydrated titles preserved; race-safe provenance blocks late model overwrite; duplicates ` #2`; hidden/oneshot/tool/cron skipped; provider failure never fails turn; retries derived placeholders on turns 2–3. Deliberate limitations (fixed-not-ported-bug notes; not full parity): no aux provider/model pinning or `response_format`/`max_tokens`; upgrade uses configured gateway route, now serialized after turn settlement (BUG-13 post-CI fix); no aux call when provider unavailable | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/agent.rs`, `src/gateway.rs` (`maybe_auto_title_for_turn`, `spawn_auto_title_upgrade`), `src/persistence.rs`; `tests/gateway_core.rs` 19 passed, `tests/gateway_desktop.rs` 10 passed; harness `desktop.session.auto-name` (final harness passed) |
| Installer/uninstall/coexistence | per-user install | single `hermex.exe` zip + `install.ps1`/bootstrap TUI (branded header, live steps, progress bars, success/failure screen, plain fallback) + uninstall modes + profile isolation; official one-liner unchanged | **match** | `packaging/windows/install.ps1`, `packaging/bootstrap/install.ps1`, `packaging/linux/install.sh`, `packaging/bootstrap/install.sh`, `tests/windows_packaging.rs`, `src/cli/missing2.rs::uninstall`; harness `installer.tui.*` with evidence files |
| Watchdog/hang recovery | none upstream (Electron) | heartbeat/watchdog reload | **match** | `desktop/tauri/src/health.rs` tests |
| GPUI native desktop (experimental) | pure-Rust GPUI shell (`hermex-gpui`) on `feat/gpui-native-gui` | branch-only: GPUI app shell + in-process backend, fixture parity screenshots; not merged into `main` and not shipped; Tauri remains shipping desktop; requires nightly toolchain, Linux Xvfb/lavapipe parity or Windows/macOS GUI smoke, v1.1.1 oracle re-capture, CI matrix green, owner signoff | **blocked** | `origin/feat/gpui-native-gui` @ `3c9c941`: `desktop/gpui/Cargo.toml`, `src/*.rs`, `PARITY.md`, `PROGRESS.md`, `REPORT.md`, `parity/run.sh`, `parity/oracle_compare.sh`, `.github/workflows/gpui.yml`; branch CI run `51580822989`; no evidence on current `main` |

## Gateway / protocols

| Function | Upstream | Hermex | Status | Evidence |
|---|---|---|---|---|
| Local WS gateway `hermes-gateway-v1` | full JSON-RPC surface | sessions/submit/controls/tools/approvals/skills/cron/kanban/memory/files/compat surfaces | **match** | `tests/gateway_methods.rs`, `tests/gateway_surfaces.rs`, `tests/gateway_remaining.rs`, `tests/gateway_core.rs`, `tests/gateway_desktop.rs` |
| Provider turns | streaming provider response + tools | worker streams deltas/tool rounds; providerless fails fast with login guidance; JS-safe epoch | **match** | `tests/gateway_provider_turn.rs`, live Codex desktop/CLI turns |
| Connectors / MCP / messaging gateways | full hosted connectors/MCP lifecycle/Slack/WhatsApp/etc | CLI `connectors`, `connector-transfer`, `peer`, `webhook`, `slack`, `whatsapp`, `whatsapp-cloud`; MCP registry/lifecycle + gateway tool lanes | **match** | `tests/new_commands.rs`, `tests/platforms_more.rs`, `tests/gateway_surfaces.rs`, live mock Portal/peer/webhook smoke |
| MCP runtime + configurable toolsets (v1.1.2-p2-rs) | real configurator rows and default-enabled MCP tools | `/api/tools/toolsets` returns builtin rows, `secure_input`, and `mcp-<name>` rows (enabled by default); `PUT` persists `platform_toolsets.cli`, `stt.enabled`, `mcp_servers.<name>.enabled`, plugin config; `src/mcp_runtime.rs` connects stdio/Streamable HTTP, paginates `tools/list`, calls tools, filters include/exclude, sanitizes/clamps `mcp__server__tool`, caches 60s and invalidates on config mutations; stdio probe via `/api/mcp/servers/{name}/test`; `secure_input` respects disable config | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/mcp_runtime.rs`, `src/toolset_catalog.rs`, `src/web_tools.rs`, `src/web_mcp.rs`, `src/tools.rs`, `src/secure_input.rs`; `tests/mcp_runtime.rs`, `tests/web_api_routes.rs`; harness `api.toolsets.*`, `api.mcp.*`, `tool.mcp.default-enabled-stdio` (final harness passed) |
| Session reasoning policy fields (v1.1.2-p2-rs) | Desktop reasoning pill resolves after create/resume; `session.mutate` updates effort | session create/info/snapshot always emit `reasoning_effort`, `reasoning_effort_wire`, `service_tier`, `fast` (`""` default, `none` disabled, `ultra` → wire `max`); `session_mutate` updates fields | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/gateway.rs` (`session_reasoning_fields`, validation), `src/gateway/compat.rs::session_mutate`; gateway tests in `tests/gateway_core.rs`/`tests/gateway_desktop.rs`; harness `desktop.reasoning-pill.resolved-after-create` (final harness passed) |
| Plugin provenance + secure-input toggle (v1.1.2-p2-rs) | plugin cards/manifests lacked descriptions and original-source mapping | `plugins/README.md` catalog, `secure-input` README oracle-file-to-Rust map, manifest description owner/original, skill pack provenance table; plugin disablement respected in registration | **fixed locally; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `plugins/README.md`, `plugins/secure-input/README.md`, `plugins/secure-input/plugin.yaml`, `skills/hermex/**`, `src/secure_input.rs`; harness `plugin.provenance.descriptions-and-references` (final harness passed) |
| Base skills sync + Hermex skill pack (v1.1.2-p2-rs) | base skills drift from pinned v1.1.1 and thin Hermex plugin/agent guidance | synced `computer-use` (+references), `hermes-agent`, `microsoft-office`, `pdf`; expanded `hermex-agent` + four reference docs, `hermes-plugin-build`, `hermes-plugin-to-rust`, `hermex-self-upgrade`, README oracle/provenance | **fixed locally; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `skills/autonomous-ai-agents/**`, `skills/productivity/**`, `skills/hermex/**`; skill-index rendering via `tool.prompt.soul-memory-skills` (final harness passed) |
| Named custom provider resolution (v1.1.2-p2-rs) | default tool-enabled CLI chat rejected configured `providers.<name>` / legacy `custom_providers` with `unsupported provider` | tool turns bypassed profile-aware `resolve_provider` for the deterministic registry; shared custom endpoint lookup missed legacy `custom_providers`; explicit named-provider model selection and route validation were not profile-aware | **fixed locally, focused tests pass; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `src/agent.rs`, `src/custom_endpoints.rs`, `src/provider.rs`, `src/config.rs`, `src/acp.rs`, `src/delegate.rs`, `src/web_profiles.rs`, `src/cli/serve.rs`, `src/web_server.rs`; `tests/provider_runtime.rs` 19 passed, `tests/provider_custom_route.rs` 3 passed, `tests/config_semantics.rs` 12 passed |
| Deploy exact-path harness check + plugin provenance literal (v1.1.2-p2-rs) | harness exact-path assertion rejected intentional production tools; catalog lacked the literal `plugins/secure-input/README.md` | gateway sessions now advertise production tools; harness did not validate malformed/empty tools; README used a relative label only | **fixed locally; final rebuilt-binary full harness passed — fix commit pending CI rerun; release not yet published** | `scripts/harness/agent_e2e.py` exact-path block (rejects explicit empty `"tools":[]`/malformed; requires non-empty valid OpenAI function tools; keeps auth/model/stream/`DEPLOY_TLS_OK`); `tests/provider_deploy_shape.rs` pins no empty tools; `plugins/README.md` literal verified against check |
| CI tag follow-ups (v1.1.2-p2-rs) | CI `52713510107` / build-release `52713520049` failed on gateway auto-title race, Linux fixture perms, clippy `unused_mut`, brand baseline | model title upgrade ran concurrently with gateway turn provider call; temp roots lacked Unix 0700 perms; unused mut in market route; brand baseline drift from intentional Hermes wording | **fixed locally, focused tests pass; fix commit pending CI rerun; release not yet published** | `src/gateway.rs`, `tests/gateway.rs`, `tests/gateway_methods.rs`, `tests/usage_accounting.rs`, `tests/gateway_core.rs`, `tests/market.rs`, `tests/mcp_runtime.rs`, `src/web_market.rs`, `parity/brand-baseline.json`; upgrade deferred until turn settlement (no steer/redirect queued; provider-unavailable immediate); lib `prompt_admission` 1, lib `submission_and_input` 1, `gateway` 1, `gateway_methods` 6, `usage_accounting` 7, `gateway_core` 19, `gateway_desktop` 10; brand baseline `hermes_capital` 222→233, `hermes_lower` 404→233 (check OK) |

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
