# Hermex full-review / E2E zero-untested audit plan (v1.1.2 gate)

Prepared 2027-01-01 (Good B, docs/CI lane) against `main` @ `1bb28cf` (release
`v1.1.2-p4-rs` published: tag object `78fc8055` → commit `7891718`). Read-only audit: no
feature files were edited; evidence comes from the repo (`tests/`, `src/`, `desktop/`,
`.github/workflows/`, `CHANGELOG.md`, `MINIMAX-TASKLIST.md`, `PORT_STATUS.md`, `docs/`) and from
the p4 CI/release run logs on GitHub. Anything only *claimed* in older docs and not re-run in
the runs listed below is marked **documented, not re-verified here**.

## 1. What "zero-untested" means for the final 1.1.2 gate

Every product surface must have at least one of:

1. **Rust unit/integration tests** executed on CI (`ci.yml`: Linux + Windows nextest, Tauri crate
   tests) or in `release.yml` `gate`;
2. **Workflow E2E** (`desktop.yml` renderer/Tauri/packaged smoke/agent-e2e/attach,
   `windows-install-e2e.yml`, `official-installer-e2e.yml`);
3. **Isolated live verification** on a built/installed artifact (the p4 isolated-profile pass is
   the current baseline: `CHANGELOG.md` top entry, `MINIMAX-TASKLIST.md` → "Isolated-profile live
   verification PASSED + `CHANGELOG.md` retitle `86f0de8`");
4. **Explicitly recorded owner-only / manual item** (no code can prove it without owner
   credentials/decisions/hardware), listed in §4.

No surface may be declared covered from source presence, compilation, or an old release's
evidence alone.

### Evidence runs used in this audit

| Run | Workflow | Commit/tag | Result |
|---|---|---|---|
| `53123103491` | CI (`main`) | `1bb28cf` | success — 10 jobs; Linux nextest 1992 passed / 1 skipped; Windows 1881 passed; Tauri 27 passed |
| `53123103529` | windows-install-e2e (`main`) | `1bb28cf` | success |
| `53118776709` | build-release (`v1.1.2-p4-rs`) | `7891718` | success — gate, Linux build, Windows build, release |
| `53118776685` | desktop (`v1.1.2-p4-rs`) | `7891718` | success — renderer, Tauri v2 Windows, agent-e2e, attach-release |
| `53118733746` / `53118733720` | CI / windows-install-e2e (`main`) | `7891718` | success |

Release verification (2027-01-01): 7 assets, `isDraft:false`, `isPrerelease:false`, latest;
sidecar `.sha256` and `SHA256SUMS` all OK; `hermex-windows-x64.zip` sha256
`1a617fa0…f4c` contains one unified `hermex.exe` (sha256 `65b10c20…2ec`); `hermex-linux-x64.tar.gz`
sha256 `b9553abd…bc7` lists `hermex` + `hermes-agent-rs` alias; alias tarball identical hash.

### Test inventory at this commit

- `tests/*.rs`: 150 files, 1770 `#[test]`/`#[tokio::test]` attributes.
- `src/`: 48 files with 231 test attributes (largest: `src/gateway.rs` 29, `src/secret_port.rs` 10,
  `src/provider.rs` 9, `src/logging.rs` 8).
- `desktop/tauri/src/`: 27 test attributes (run by CI job `Desktop Tauri tests (Windows)`).
- `desktop/bridge/desktop-bridge.test.mjs` (run via `node --test` in the desktop `renderer` job).
- `scripts/harness/*.test.mjs`: 2 files (run via `node --test` in the desktop `renderer` job).
- `desktop/renderer-patches/**` vitest files: **4 files, 14 test cases** — see gap G1.
- `scripts/harness/agent_e2e.py` / `desktop_e2e.mjs` (CI job `Agent end-to-end coverage`).
- `scripts/harness/hermex_harness.py` (CI job `Linux runtime harness (exact test binary)`).

## 2. Surface → evidence matrix

| Surface | Code / tests | CI or live evidence (this audit) | State |
|---|---|---|---|
| Core engine / agent loop / tools | `src/agent.rs`, `src/tools/`, `tests/agent*.rs`, `tests/tool*.rs`, `tests/tools_*.rs` | Linux 1992 + Windows 1881 nextest; `release.yml` gate; agent-e2e `tools` 11 (+1 external) | verified |
| CLI families / front door / profiles | `src/cli*.rs`, `tests/cli*.rs`, `tests/hermex_home.rs`, `tests/profiles.rs` | nextest both OS; runtime-harness `diff-cli --recorded` + `no-python-check`; agent-e2e `cli.families` 93, `config.migration` 23, `sessions` 5, `isolation` 3 | verified |
| Web server / REST API | `src/web_server.rs` (229 `/api` references), `tests/web_server.rs` (20 tests incl. `root_redirects_to_dashboard_and_trailing_slash_is_authenticated_dashboard`), `tests/web_api_routes.rs` (9), `tests/desktop_remaining.rs` (8) | nextest both OS; runtime-harness; isolated live (health/401, profiles, `/api/providers/oauth`, `/api/logs`, `/api/diagnostics/export`); **G2 root-route fix `6f22a5a`** (302 `/` → `/dashboard` preserving query, `/dashboard/` authenticated alias, static_dir unchanged; before/after isolated probes + web_server 20/20; CI pending push) | verified (G2 fixed in `6f22a5a`; CI on the fix commit pending push) |
| Gateway JSON-RPC / WebSocket / tickets | `src/gateway*`, `tests/gateway*.rs` (9 files incl. `gateway_core`, `gateway_provider_turn`, `gateway_winpipe`) | nextest both OS; agent-e2e `gateway` 8; runtime-harness gateway checks | verified |
| Providers (catalog, OAuth, custom endpoints, routing) | `tests/provider_*.rs` (19 files; `provider_siwc` 25, `provider_auth_flows`, `provider_catalog`, `provider_plugin`, `provider_hosted`, …) | nextest both OS; agent-e2e `providers.custom` 59, `providers.deploy_tls` 4; isolated live OAuth catalog all `signed_out` + legacy `openai-codex` device flow intact | verified for local/fixture paths; live third-party accounts owner-only (G9) |
| SIWC (ChatGPT plan OAuth) | `src/provider/siwc.rs`, `tests/provider_siwc.rs` (25) | nextest both OS; `p4_integration` SIWC token-store isolation; isolated live legacy flow check | verified fixture/protocol; live owner sign-in owner-only (G9); provider-id sharing owner decision (G11) |
| UI-first providers | `tests/ui_first_providers.rs` (5 source-guard tests), `tests/oauth_seam.rs` (6), provider-catalog state tests | nextest both OS; isolated live provider catalog states | verified |
| Bug A profile-scoped routing | `tests/p4_integration.rs::bug_a_*` (2), `tests/web_api_routes.rs::session_routes_honor_requested_profile…`, bridge tests | nextest both OS; isolated live (`default` vs `alpha`, unknown 404, `profile_totals {alpha:1, default:1}`); agent-e2e `desktop.ui` | verified |
| Bug B version skew | `tests/p4_integration.rs::bug_b_*` (3), `tests/cli_families2.rs` skew fixture, `tests/update_windows.rs` (4) | nextest both OS; agent-e2e `update.install` 19 (+1 external) | verified |
| Renderer saturation | `src/web_git.rs`, `src/cron/store.rs`, `src/persistence.rs`, `src/web_profiles.rs` tests; `tests/p4_integration.rs::renderer_saturation_*` (2) | nextest both OS; isolated live health/profiles checks | verified |
| Structured logging / redaction / panic / diagnostics | `src/logging.rs` (8 tests), `tests/cli_families2.rs::debug_bundle_exports_redacted_diagnostics_zip`, `tests/web_api_routes.rs::logs_route_reads_structured_log…`, `docs/logging.md` | nextest both OS; isolated live (JSONL `request_id`/hashed `session_id`, zero planted secret/prompt hits, `/api/logs`, HTTP+CLI diagnostics zips) | verified; panic-hook/rotation/frontend forwarding are unit-tested, not re-exercised live in p4 |
| Animated update screen | `src/cli/update.rs` 2 progress tests; `desktop/tauri/src/shell.rs`; `desktop/bridge/desktop-bridge.test.mjs` onProgress assertions; `desktop/renderer-patches/.../update-progress.test.ts` | nextest both OS; bridge `.mjs` in desktop renderer job; overlay vitest step added to `desktop.yml` `renderer` job in `0b33c32` (G1; CI run pending push) | verified in tests; overlay vitest CI run pending push (G1 in `0b33c32`) |
| Desktop shell (Tauri v2) | `desktop/tauri/src/*.rs` (27 tests) | CI job `Desktop Tauri tests (Windows)` 27 passed; desktop `Hermex desktop (Tauri v2, Windows)` job: build, packaged smoke (window, WebView2, close), packaged chat/restart (`windows-desktop-chat.ps1`) | verified |
| Desktop renderer overlay + bridge | 54 overlay files; bridge `.mjs` tests; `scripts/harness/contract_inventory.mjs`, `bridge_probe.mjs`, `audit-bridge-contract.mjs`; 4 overlay vitest files / 13 cases (`hermex-market` 2, `use-sidebar-background-refresh` 2, `providers-settings.terminal-disconnect` 2, `update-progress` 7) | desktop `renderer` job: overlay apply, `node --test` (5 tests: stream-fixture, renderer-chat-driver, brand patch, bridge), vite build, brand patch, embed bridge, **G1 overlay vitest step** (`0b33c32`; CI run pending push); runtime-harness runs contract inventory + bridge probe + audit script | verified; G1 in `0b33c32`, CI run pending push |
| Desktop UI E2E | `scripts/harness/agent_e2e.py`, `desktop_e2e.mjs` | desktop `Agent end-to-end coverage` job: 13/13 surfaces, 303 checks, 0 failed, 3 external (`owner-accounts`, `azure-signing`, `whatsapp-accounts`); `desktop.ui` 61 | verified |
| Update / install (Windows) | `tests/update_windows.rs` (4), `tests/windows_packaging.rs` (10), `tests/bundle_state_compat.rs` | nextest both OS; `windows-install-e2e` run `53123103529` (install, reinstall, cross-version upgrade from pinned `v1.0.8-p9-rs`, keep/purge uninstall, dummy Hermes isolation); agent-e2e `update.install` 19 | verified; MSIX/Autostart/Tray/real-Hermes install not in e2e (documented follow-up) |
| Official one-liner installer | `packaging/bootstrap/**`, `packaging/windows/install.ps1`, `packaging/linux/install.sh` | `official-installer-e2e.yml` last run `52376660581` on `ba00833` (2026-12-28), **before** `install.ps1`/`install.sh` changed at `83a0d9e` (2026-12-29); G3 push/pull_request paths widened to `packaging/**` + workflow file in `0b33c32` (CI run pending push; manual `gh workflow run official-installer-e2e.yml --ref main` still to do on final head) | gap G3 — paths fixed in `0b33c32`, e2e re-run pending |
| Packaging / Docker | `tests/packaging.rs` | nextest both OS | contract only; container runtime not run (D11) |
| Skills / MCP / plugins / cron / memory / media / messaging / delegate / platforms | `tests/skills*.rs`, `mcp_*.rs`, `plugin_*.rs`, `cron*.rs`, `media*.rs`, `platform*.rs`, `delegate*.rs`, etc. | nextest both OS; agent-e2e `tools` 11, `messaging` 4, `nous.router` 10 | verified |
| Parity / ratchets | `scripts/parity/*` | CI jobs: Rust fmt, Cargo deny, Brand audit ratchet (235/231), Clippy ratchet, Latency benchmarks ratchet, test-count ratchet (floor passed 1844; Linux current 1992 passed / 1 skipped); runtime-harness `diff-cli --recorded` (18/18), `no-python-check`, contract inventory 0 gaps | verified; `docs-check.sh`/`audit.py`/`gate.sh` manual/documented (G5); test-count baseline is a floor (G7) |
| Release pipeline / assets | `.github/workflows/release.yml`, `desktop.yml` `attach-release` | p4 tag runs `53118776709` + `53118776685`; 7 assets verified (sidecars + `SHA256SUMS` OK; unified exe inside zip) | verified |
| Installed binary on owner host | — | p4 release assets verified; installed binary on this host is still `v1.1.2-p3-rs` (`747ed3ab…`) per `PORT_STATUS.md` "Pinned identity" | owner/manual (G4) |
| Docs / status accuracy | `PORT_STATUS.md`, `MINIMAX-TASKLIST.md`, `CHANGELOG.md`, `docs/INTEGRATION-RUNBOOK.md` | p4 published + verified recorded; top-of-file status headers were stale at audit time | gap G6 (fixed in the same docs commit where noted) |

## 3. Gaps that are testable without owner decisions (ordered for the final gate)

- **G1 — Renderer overlay vitest files were not executed by any workflow — APPLIED in `0b33c32`
  (CI run pending push).** 4 files / 13 cases (`desktop/renderer-patches/apps/desktop/src/app/capabilities/market/hermex-market.test.tsx` 2,
  `.../chat/sidebar/use-sidebar-background-refresh.test.tsx` 2,
  `.../settings/providers-settings.terminal-disconnect.test.tsx` 2,
  `.../lib/update-progress.test.ts` 7). `desktop.yml` `renderer` job now has the step
  "Run Hermex renderer overlay tests (vitest)" after "Embed Hermex desktop bridge": checks the 4
  overlay files exist under `upstream/apps/desktop` and runs
  `pnpm exec vitest run <4 paths>` (upstream workspace: Node 26, pnpm 12, vitest 4.1.12,
  @testing-library/react, jsdom, `@` alias; `CI` set so no worker-slot Python helper).
  Committed as **`0b33c32`** `ci(workflows): run overlay vitest in desktop renderer; widen
  installer-e2e triggers` (+ CHANGELOG); not yet pushed — CI run on the final head pending
  (expected job: `desktop` → `renderer (upstream v1.1.1 React UI)`).
- **G2 — FIXED (`6f22a5a`).** `fix(web): redirect root to dashboard and serve trailing-slash
  dashboard` (`6f22a5a5169733f1c2d8466986b875c2969d4e96`): `GET`/`HEAD /` without `static_dir`
  returns `302 Found` `location: /dashboard` preserving the query string (`?token=` survives;
  redirect issues no cookie — protected `/dashboard` target does auth), `/dashboard/` serves the
  same authenticated dashboard as `/dashboard`, `static_dir` set still serves static
  `index.html` at `/`; new regression test
  `root_redirects_to_dashboard_and_trailing_slash_is_authenticated_dashboard` in
  `tests/web_server.rs` (web_server 20/20; `cargo test --lib` 206/206; fmt PASS; isolated
  before/after probes on port 19129, `%TEMP%\hermex-root-route-18256\home`, old binary sha256
  `5b646937…` vs fixed binary `7a5d3959…`, owner PID 35756 untouched, spawned PIDs 15396/13644
  stopped). CHANGELOG `## Unreleased` bullet. CI on `6f22a5a` pending push.
- **G3 — `official-installer-e2e` stale + path filter — paths widened in `0b33c32`; run
  pending.** Last run `52376660581` on `ba00833` (2026-12-28T20:13:51Z, success);
  `packaging/windows/install.ps1` and `packaging/linux/install.sh` changed later at `83a0d9e`
  (2026-12-29). `0b33c32` widens both `pull_request` and `push` paths to `packaging/**` +
  `.github/workflows/official-installer-e2e.yml` (no job steps/inputs changed; `workflow_dispatch`
  unchanged). **Still to do:** manual `gh workflow run official-installer-e2e.yml --ref main` on
  the final head and record the run (Windows PowerShell 5.1 + Linux sh one-liners; note the
  workflow pulls the live `https://hermex.vonix.network/installer` route, which serves main's
  bootstrap + latest release).
- **G4 — Installed-binary byte-identity for p4 not yet done.** The owner host still runs
  installed `v1.1.2-p3-rs`; p4 release exe sha256 is `65b10c20a3c2f5ba1bb3b92973b33796dd88c8492ccc0b7a48959fc0f9daa2ec`.
  **Action (owner or isolated copy, never touching the owner's running process):** update/install
  p4 in an isolated `LOCALAPPDATA`/`HERMEX_HOME` fixture or after owner closes the app, then
  confirm `hermex --version` reports `Hermex v1.1.2-p4-rs` and the installed exe sha256 equals the
  published zip's `hermex.exe`. (The existing `windows-install-e2e` proves the install/upgrade
  mechanics from a pinned older release, not p3→p4 byte identity.)
- **G5 — Parity/docs scripts not in CI — MANUAL/DOCUMENTED.** `scripts/parity/docs-check.sh`
  (drift-check, port-map, rules, cli-coverage, reconcile-obligations), `scripts/parity/gate.sh`,
  `scripts/parity/audit.py` are not invoked by any workflow (only `test-count.py`,
  `clippy-ratchet.py`, `brand-audit.py`, `diff-cli.py`, `no-python-check.sh` are). They depend
  on a pinned upstream v1.1.1 checkout (`parity/UPSTREAM-PIN.json` commit `4f1989…`), which is
  not cloned in any ci.yml job (runtime-harness clones the v1.0.8 desktop oracle only).
  Additionally `scripts/parity/parity_lib.py` still hard-codes `UPSTREAM_TAG = "v1.1.0"` while
  the pin is `v1.1.1`, and `parity/{PORT-MAP,CLI-COVERAGE,OBLIGATIONS-RECONCILED}.md` headers
  still say `v1.1.0` (not regenerated after `e44ba88`), so `docs-check.sh` would fail on drift
  today even with a v1.1.1 checkout. **Action:** treat as manual/documented for this gate — record
  a manual run on the final head only if the parity refresh is done; do not wire into CI without
  the refresh. (`gate.sh` is `--offline` + flock for a shared host; CI already runs the equivalent
  fmt/check/all-targets jobs.) Good A's G5 finding is recorded in `CHANGELOG.md` (`0b33c32`): the
  scripts need a pinned upstream checkout that no `ci.yml` job checks out, so they stay a
  manual/dev check rather than a CI step.
- **G6 — Stale status headers.** `PORT_STATUS.md` opened with "v1.1.2-p4-rs — candidate (in
  progress; NOT published)" and "latest release tag `v1.1.2-p3-rs`"; `MINIMAX-TASKLIST.md`
  "Current repo state" still said HEAD `74ab01b` and latest release p3. **Action:** correct them
  as part of the final-gate docs commit (done in the commit that added this file for
  `PORT_STATUS.md` top section/pinned identity and `MINIMAX-TASKLIST.md` "Current repo state").
  Also tick the `docs/INTEGRATION-RUNBOOK.md` §6 post-merge checklist with evidence at the gate.
- **G7 — `parity/test-counts.json` is a floor, not exact — RECORDED.** Baseline `passed: 1844` vs
  current Linux 1992 passed (1 skipped). Not a failure; baseline left unchanged. **Action:**
  optionally refresh the baseline at the final gate so a regression from 1992 would be caught.
- **G8 — Windows e2e follow-ups recorded by the workflow itself — RECORDED, not hidden.**
  `windows-install-e2e` log states: "Code signing/Authenticode, MSIX, -Autostart/-Tray opt-in
  paths, real Hermes installation, and provider/network flows remain follow-up coverage."
  **Action:** decide at the gate whether any of these is in scope for 1.1.2.
- **G9 — Live watchdog hang/reload and desktop perf baseline — DOCUMENTED FOLLOW-UP / OPTIONAL.**
  `docs/DESKTOP-PERF.md` says harness + methodology in place, Windows-host numbers pending;
  `HANDOFF-WINDOWS-AGENT-p4.md` lists "live watchdog validation on Windows (unit-tested
  detection; needs a real hang/reload test)" and "slow-boot live measurement". Isolated
  candidates exist (`scripts/desktop-perf/measure-desktop.ps1` refuses to run if another
  `hermex-desktop` is active; the harness uses hidden/isolated profiles/Cdp port 9223), but they
  exercise owner-facing Windows desktop surfaces and were **not run**. **Action:** optional
  isolated run (never touching owner processes/browser) or explicitly defer with owner approval;
  record numbers/decision.
- **G10 — Remote SSH live proof not re-run for p4 — DOCUMENTED-NOT-RE-VERIFIED.** Live remote
  checks (`conn-2`, profile `murphy`) are documented for `v1.1.1-rs`/p3 in
  `docs/APP-FUNCTIONAL-SWEEP.md` and `PORT_STATUS.md`; p4 isolated verification did not include a
  live SSH remote. Loopback/SSH unit tests (`tests/terminal_remote.rs`, `terminal_ssh.rs`) run on
  CI. **Action:** re-run the remote `echo` check on an isolated profile if remote access is
  available; otherwise record as documented-not-re-verified for p4 (done here).

## 4. Owner-only / manual items (record, do not decide)

| Item | State | Owner action |
|---|---|---|
| SIWC provider-id sharing (reuse `openai-codex` vs new id; alias point `siwc::SIWC_PROVIDER_ALIASES`, `HERMEX_SIWC_PROVIDER`) | open decision | owner chooses; no code change needed for default alias |
| SignPath / Azure Artifact Signing (`ARTIFACT_SIGNING_ENDPOINT/ACCOUNT/PROFILE`, `AZURE_CLIENT_ID/TENANT_ID/SUBSCRIPTION_ID`) | repo vars/secrets empty → Windows builds unsigned; `external.azure-signing` | owner configures; then workflow signs + Authenticode check must pass |
| Live third-party OAuth accounts (Qwen/MiniMax/xAI/Anthropic/Claude Code; other Codex account) | `external.owner-accounts`; OpenAI Codex/Deploy exercised outside deterministic fixtures | owner signs in live |
| Live WhatsApp/Meta Business accounts | `external.whatsapp-accounts` | owner |
| Rust Anything `size` waiver | gate `passed:false` on `size` only (~2,433 vs 536 lines) | owner approves waiver or accepts |
| Container image runtime (D11) | Dockerfile contract only; no container runtime on host | owner/host with docker/podman |
| GPUI desktop lane | branch-only `origin/feat/gpui-native-gui`, not in `main`/candidate | owner scope decision (out of 1.1.2) |
| Installed binary on owner host | still p3; p4 byte-identity pending (G4) | owner closes app / approves update |
| Owner acceptance / final tag | `v1.1.2-p4-rs` published; final 1.1.2/p5 tag only after gate + director go | director |

## 5. Ordered audit checklist for the final 1.1.2 gate

Each item needs observed output on the final head, not assumption.

**Phase 0 — code & docs complete**
- [x] G2 root-route fix landed in `6f22a5a` with regression test
      `root_redirects_to_dashboard_and_trailing_slash_is_authenticated_dashboard` (web_server 20/20,
      lib 206/206, fmt PASS, isolated before/after on port 19129); CHANGELOG `## Unreleased` entry.
      **CI on the fix commit still pending push.**
- [ ] G1 renderer overlay vitest step added to `desktop.yml` in `0b33c32` and green on CI
      (4 files / 13 cases) — run pending push.
- [x] G6 status headers corrected (`PORT_STATUS.md` top + Pinned identity, `MINIMAX-TASKLIST.md`
      "Current repo state"); `docs/INTEGRATION-RUNBOOK.md` §6 checklist to tick at the gate; CHANGELOG
      entries added for p4, G2 root-route fix, and pending G1/G3 commit.
- [ ] `git status --short` shows only the 3 intentionally-untracked files (`HANDOFF-MOVE.md`,
      `desktop/tauri/Cargo.lock`, `desktop/tauri/gen/`).

**Phase A — static & build gates (CI `ci.yml` on final main head)**
- [ ] Rust fmt; Cargo deny; Brand audit ratchet; Clippy ratchet; test-count ratchet.
- [ ] Test all targets (Linux) and (Windows) both green (no new flake; record counts).
- [ ] Linux runtime harness (diff-cli recorded, no-python, `hermex_harness.py`, contract
      inventory 0 gaps, bridge probe, bridge audit script).
- [ ] Latency benchmarks ratchet; Desktop Tauri tests (Windows) 27+.

**Phase B — desktop & E2E**
- [ ] `desktop` workflow on final head/tag: renderer (node tests + overlay vitest), Tauri v2
      Windows build, packaged smoke, packaged chat/restart, agent-e2e 13/13 surfaces, 0 failed,
      3 external only.
- [ ] `windows-install-e2e` green on final main head.
- [ ] G3 `official-installer-e2e` paths widened to `packaging/**` (applied pending commit/push) and
      dispatched + green on final main head (Windows PS 5.1 + Linux sh one-liners).
- [ ] G5 docs-check/parity scripts: manual/documented for this gate (depends on pinned upstream
      v1.1.1 checkout + parity refresh not done); record manual run only if refreshed.
- [ ] G7 test-count baseline unchanged (floor 1844; Linux 1992 passed); optionally refresh at gate.
- [ ] G8 Windows e2e follow-ups (MSIX/Autostart/Tray/real Hermes/provider-network) decided in/out;
      G9 desktop perf + live watchdog optional isolated run or owner deferral; G10 remote SSH live
      proof documented-not-re-verified (or re-run isolated).

**Phase C — release (if a new tag is cut)**
- [ ] Annotated tag on final pushed main head; `build-release` + `desktop` tag runs green.
- [ ] Draft has 7 assets; `SHA256SUMS` + sidecars verified; zip has one unified `hermex.exe`;
      tar lists `hermex` + `hermes-agent-rs`; hashes recorded in `PORT_STATUS.md`.
- [ ] Publish `--draft=false --latest`; release URL/latest confirmed.

**Phase D — isolated live verification (never touch owner processes)**
- [ ] Fresh isolated `HERMEX_HOME`, non-default port; debug or release CLI + desktop artifact.
- [ ] Re-run the p4 checklist: `--version`, health ok/401, profile isolation (default vs alpha,
      unknown 404), `/api/providers/oauth` real states, legacy `openai-codex` device flow,
      JSONL logs (`request_id`, hashed `session_id`, zero planted secret/prompt hits),
      `/api/logs`, HTTP+CLI diagnostics export (secrets stripped), and **root route `GET /`**.
- [ ] Server PID stopped after; owner Hermex/Hermes PIDs unchanged before/after.

**Phase E — owner-only / manual signoff (§4)**
- [ ] G4 installed p4 (or final) binary updated in isolated copy or by owner; `--version` and
      sha256 match the published zip's `hermex.exe`.
- [ ] SIWC provider-id decision recorded; SignPath/Azure signing configured or explicitly
      deferred (unsigned note in release body); live OAuth/WhatsApp accounts checked if owner
      provides them; Rust Anything size waiver decided; perf/watchdog/remote optional items
      recorded or deferred with owner approval.

**Gate sign-off**
- [ ] All Phase 0–D boxes checked; every Phase E item has a recorded state (done or
      owner-deferred). Then — and only then — director authorizes any final 1.1.2/p5 tag.

## 6. Honest boundaries of this audit

- No Rust tests were executed for this document on the local host (SAC ON; CI is the execution
  environment); evidence is from CI logs/runs and repo files read on 2027-01-01.
- Python and Node are not installed on this host, so `brand-audit.py`, `hermex_harness.py`,
  `contract_inventory.mjs`, vitest, and `docs-check.sh` were not run locally.
- The p4 isolated-profile live verification was performed by Good A and is recorded in
  `CHANGELOG.md` / `MINIMAX-TASKLIST.md`; this audit read that record rather than re-running it.
- Older release proofs (p1–p3, v1.1.1 series) are in `PORT_STATUS.md` / `CHANGELOG.md` and were
  not re-executed here.
