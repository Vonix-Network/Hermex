# Hermex Team — Proposed Phase 1 Tasks (owner approval required)

Status: **PROPOSED** — these ten-plus tasks are drafted from `PORT-CHECKLIST.md` (all 218 items
closed), `docs/RELEASE-READINESS.md`, `docs/FULL-PORT-GAPS.md` and `docs/REBRAND-AUDIT.md`.
Per `TEAM.md` §4.1 each task names files, acceptance, a failing→passing test and a budget
(Builder ceiling 3M/150k, 90 min, $1.08 worst case). No task is dispatched until the owner
labels it approved and Phase 0 exits.

| ID | Title | Seat | Files (allowlist) | Test (fail → pass) | Budget |
|---|---|---|---|---|---|
| RB-01 | Env/home alias resolver: canonical `HERMEX_*` + deprecated `HERMES_*` Unix fallback, legacy-home detection, no silent break | Builder A | `src/home.rs`, `src/util.rs`, `src/config_store.rs`, `docs/MIGRATION-TO-HERMEX.md` | new `tests/rebrand_home.rs`: HERMEX wins, HERMES fallback warns once, Windows ignores HERMES_*, legacy `~/.hermes` detected | $1.08 |
| RB-02 | CLI front door & help assets say Hermex; keep oracle parity via explicit brand normalization + ADR | Builder A | `src/cli.rs`, `src/cli/help/**`, `scripts/parity/diff-cli.py`, `parity/BRAND-NORMALIZATION.md` | diff-cli unit test proves only brand tokens normalize; `cli_parity` 18/18 stays green; new `tests/cli_brand.rs` | $1.08 |
| RB-03 | Identity/default agent profile: `HERMES_AGENT_IDENTITY` → Hermex, SOUL seed, bridge `display_name: Hermex` | Builder A | `src/agent.rs`, `src/bundled_skills.rs`, `desktop/bridge/desktop-bridge.js` | update identity/seed tests; new test asserts old SOUL.md is never overwritten | $1.08 |
| RB-04 | Linux packaging/systemd/release asset renames with compat aliases | Builder A | `packaging/linux/**`, `packaging/hermes-agent.service`, `packaging/*.md`, `.github/workflows/release.yml` | `tests/packaging.rs` asserts `hermex` + `hermex.service` + legacy asset alias documented | $1.08 |
| RB-05 | Desktop user-visible brand patch in renderer build (not a fork) + bridge labels | Builder B | `desktop/scripts/patch-renderer-brand.mjs`, `desktop/bridge/desktop-bridge.js`, `desktop/tauri/tauri.conf.json` | `scripts/harness/renderer-chat-driver.test.mjs` brand-label test; bridge contract audit stays green | $1.08 |
| RB-06 | Brand audit CI gate: allowlist grep gate so Hermes strings cannot regress | Builder A | `scripts/parity/brand-audit.sh`, `.github/workflows/ci.yml`, `scripts/parity/allowlist.txt` | script test: fixture with stray "Hermes" fails; allowlisted LICENSE/UPSTREAM-PIN passes | $1.08 |
| D-01 | Desktop bridge gap wave 1: `connections.*` and `gatewayService.*` real implementations | Builder B | `desktop/bridge/desktop-bridge.js`, `desktop/tauri/src/*.rs`, `scripts/harness/contract_gaps.json` | `contract_inventory` gap count for these roots reaches 0; bridge contract test green | $1.08 |
| D-02 | Desktop HTTP/API gap wave: provider OAuth/config/session routes with upstream-shaped responses | Builder B | `src/dashboard.rs`, `src/*/routes*.rs`, `tests/dashboard.rs` | new `tests/dashboard_provider_routes.rs` covers start/poll/submit + 4xx shapes | $1.08 |
| D-03 | Windows unified installer/MSIX proof: WebView2 bootstrap assertions + Desktop+CLI e2e on windows-latest | Builder B | `packaging/windows/**`, `tests/windows_packaging.rs`, `.github/workflows/windows-install-e2e.yml` | workflow assertion `windows-install-e2e` creates Desktop + CLI shortcuts and preserves `.hermex` | $1.08 |
| P-01 | CLI family coverage expansion: implement next 10 uncovered upstream families from `parity/CLI-COVERAGE.md` | Builder A | `src/cli/**`, `src/cli/families.rs`, `parity/CLI-COVERAGE.md` | coverage script `27/65 -> 37/65`; per-family recorded cases pass | $1.08 |
| P-02 | Upstream drift daily issue script (no fetch/re-pin), owner weekly re-pin runbook check | Builder A | `scripts/parity/drift-check.py`, `.github/workflows/drift.yml`, `docs/UPSTREAM-DRIFT.md` | unit test: unchanged pin yields no issue; newer tag yields one issue update | $1.08 |
| G-01 | GPUI branch CI green on ubuntu/windows/macos + GPUI screenshots vs upstream baseline | Builder B | `desktop/gpui/**`, `.github/workflows/gpui.yml` (branch `feat/gpui-native-gui`) | GPUI Desktop workflow all three OS jobs green; `desktop/gpui/parity` diff passes | $1.08 |

Owner actions needed before dispatch: approve/label each task, create the machine account +
fork + sandbox container, and confirm the protected-path reviewer queue.
