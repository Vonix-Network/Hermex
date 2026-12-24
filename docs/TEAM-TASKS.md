# Hermex Team — v1 Sprint Task List (owner/Pargon approval required)

Status: **APPROVED (Pargon/Venix, 24 Dec 2026)** — all 12 tasks, machine account/fork/sandbox,
$25 warn / $40 hard-stop sprint cap and three expiring cargo-deny unmaintained-only exceptions
approved. Scope in `docs/V1-SCOPE.md`; GPUI and new features are post-v1. Builders A and B start
together under the launch-sprint amendment (Luna review + owner merges remain the gate; at most
two open agent PRs, only one touching `src/gateway.rs`). Per-task ceiling per TEAM.md §5:
3M/150k tokens, 90 active min, $1.08 worst case.

| ID | Title | Seat | Files (allowlist) | Test / evidence (fail → pass) |
|---|---|---|---|---|
| RB-01 | Env/home compatibility layer: canonical `HERMEX_*` aliases bridged to `HERMES_*`, legacy `~/.hermes` detection notice, no silent home switch | Builder A | `src/brand.rs`, `src/home.rs`, `src/util.rs`, `src/main.rs`, `docs/MIGRATION-TO-HERMEX.md` | `tests/rebrand_compat.rs` / brand unit tests; existing isolation tests stay green |
| RB-02 | CLI front door/help/version say Hermex; oracle parity kept via explicit brand normalization + ADR | Builder A | `src/cli.rs`, `src/cli/help/**`, `scripts/parity/diff-cli.py`, `parity/BRAND-NORMALIZATION.md` | diff-cli brand-normalization unit test; recorded corpus 18/18; new `tests/cli_brand.rs` |
| RB-03 | Identity/default profile: `HERMES_AGENT_IDENTITY` → Hermex, SOUL seed, bridge default `display_name: Hermex`, Tauri branding | Builder A | `src/agent.rs`, `src/bundled_skills.rs`, `desktop/bridge/desktop-bridge.js`, `desktop/tauri/src/lib.rs` | identity/seed tests updated; old SOUL.md never overwritten; bridge contract audit green |
| RB-04 | Linux packaging/systemd/release asset renames with compat aliases | Builder A | `packaging/linux/**`, `packaging/hermes-agent.service`, `packaging/*.md`, `.github/workflows/release.yml` | `tests/packaging.rs` asserts `hermex` + `hermex.service` + documented legacy asset alias |
| RB-05 | Desktop renderer build-time brand patch (no fork) | Builder B | `desktop/scripts/patch-renderer-brand.mjs`, `.github/workflows/desktop.yml` | renderer chat driver test asserts Hermex labels; oracle attribution preserved |
| RB-06 | Brand-audit CI gate with allowlist (LICENSE/upstream/parity/internal compat) | Builder A | `scripts/parity/brand-audit.sh`, `scripts/parity/brand-allowlist.txt`, `.github/workflows/ci.yml` | fixture with stray "Hermes" fails; allowlisted paths pass |
| TW-01 | Tauri wiring verification + fixes: packaged streamed chat, restart persistence, provider route/key binding, deep links | Builder B | `desktop/tauri/src/lib.rs`, `desktop/bridge/desktop-bridge.js`, `scripts/harness/windows-desktop-chat.*` | `desktop` Windows job + contract inventory 0 gaps; packaged chat/restart E2E green |
| TW-02 | Tauri API/bridge gap closure: upstream renderer HTTP/RPC surfaces with contract tests | Builder B | `desktop/bridge/**`, `desktop/tauri/src/**`, `src/dashboard.rs`, `tests/dashboard.rs` | `contract_inventory.mjs` 0 gaps; harness 0 FAIL/0 SKIP |
| TW-03 | Windows installer/MSIX host proof (D10): fresh install, Desktop+CLI launch, coexistence, uninstall keep/purge | Builder B | `packaging/windows/**`, `tests/windows_packaging.rs`, `.github/workflows/windows-install-e2e.yml` | `windows-install-e2e` green + Pargon Windows-host proof recorded |
| CI-01 | Sprint CI speed/proof: sccache, cargo-nextest, parallel `workflow_dispatch` CI runs | Builder A | `.github/workflows/ci.yml`, `.github/workflows/desktop.yml`, `.github/workflows/release.yml` | 10 parallel green runs on unchanged main; test-count ratchet matches |
| L-01 | Latency benchmark gate: startup, gateway control round-trip, tool surface timing with baseline/ratchet | Builder A | `scripts/harness/latency_bench.py`, `parity/latency-baseline.json`, `.github/workflows/ci.yml`, `docs/LATENCY.md` | baseline recorded; CI fails when metric regresses past budget |
| P-01 | CLI family coverage expansion: next 10 uncovered upstream families | Builder A | `src/cli/**`, `src/cli/families.rs`, `parity/CLI-COVERAGE.md` | coverage `27/65 -> 37/65`; per-family recorded cases pass |

Owner/Pargon actions needed for a fast yes:
1. Approve this task list (reply with task IDs or "all 12").
2. Approve machine account + fork + sandbox setup (builder push path).
3. Approve the temporary launch-sprint daily cap (`$25 warn / $40 stop` proposed; number before
   it applies).
4. Accept the equivalent Phase 0 exit proof: ten parallel `CI` workflow_dispatch runs on the
   same unchanged `main` commit + PR #1 green + main push run.
5. Confirm the three cargo-deny unmaintained-only ignores (chrono, chrono-tz, rustls-pemfile;
   expiring, tracked as dependency tasks) are acceptable security exceptions.
