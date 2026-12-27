# Hermes Agent Rust Port — Candidate Ledger

The active target is the **entire Hermes Agent v1.1.1 release** (successor to v1.1.0; pin updated).
This document is a live ledger of the candidate, not a claim of owner acceptance.

**Ordered work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 23 lanes, 218 items, each
closed only by a passing merged-tree gate plus recorded evidence. That file is the plan of
record; this ledger states where the candidate stands.

## Pinned identity

- Candidate root: this repository (`Vonix-Network/Hermex`, branch `main` after PR merges)
- Latest release tag: `v1.1.1-p3-rs` (remote provider error classification/logging + custom
  provider persistence; installed unified Windows proof in `CHANGELOG.md` and
  `docs/APP-FUNCTIONAL-SWEEP.md`)
- Upstream tag: `v1.1.1`
- Upstream commit: `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec` (`parity/UPSTREAM-PIN.json`)
- Upstream tree: `7855a0fa8d9dd1c9bf3c375fcc4838068df1daf3`
- Read-only upstream snapshot: `C:/Users/Richard/tools/hermes-v111` on this host
- Historical candidates: v1.0.3 (`0d1146454c1f98757ec420f14ab480c29dc8367e`) through v1.0.8
  (`8ce95b35dfb176543cdd12eb383958355ca9fb87`) and earlier slices; their pins and evidence
  remain in git history and `candidate-pins/`.

## Oracle inventory (v1.1.0)

Source: `parity/inventory/index.json` (inline obligations run `v1.1.0-inline-obligations`) and
`parity/UPSTREAM-PIN.json` (v1.1.0 snapshot; read-only):

| Family | Count |
|---|---:|
| exports | 52,866 |
| commands | 577 |
| flags | 2,591 |
| HTTP routes | 480 |
| environment variables | 586 |

CLI family coverage: **27 of 65** upstream subcommand families have a Rust front-door command
(`parity/CLI-COVERAGE.md`). The 18-case recorded v1.1.0 CLI corpus replays **18/18**
(`parity/cli-parity.json`). Counts bound the work; they are not a completion percentage.

## Candidate state

- 181 Rust source files / ~258k LOC; 135 tracked Rust integration-test targets, all runnable
  offline and locked.
- Oracle behavior recorded in `parity/app-cases/`, regenerated for v1.1.0 (D28);
  obligations/port-map/reconciliation/CLI coverage generated from the v1.1.0 tree.
- v1.1.0 delta ports revoked-skill refusal (shipped list, repo/URL/hash matching, install,
  update, load and `skills_list`/`skill_view` enforcement) with deterministic tests; remaining
  L22 gaps are recorded in `PORT-CHECKLIST.md`.
- Parity toolkit: `scripts/parity/gate.sh` (single-flight fmt/check/all-targets tests),
  `verify-all.sh` (gate + CLI corpus + standalone no-python), `diff-cli.py`, `audit.py`,
  `docs-check.sh` and the generators in `scripts/parity/`.
- Windows path: `x86_64-pc-windows-gnu` release binary cross-builds; named-pipe control
  transport, ConPTY helper bridge, profile ACL handling, per-user installer, tray launcher,
  Start Menu/autostart and MSIX manifest/build script are committed (D10). Windows-host
  install/launch proof is an owner follow-up on a Windows 10/11 laptop.
- Container path: multi-stage distroless non-root `Dockerfile` contract is covered by
  `tests/packaging.rs`; the image itself was not built or run because this host has no
  container runtime (D11).

## Verification commands

```bash
W=/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
E=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate
cd "$W"
export CARGO_BUILD_JOBS=1
scripts/parity/gate.sh --repo "$W" --target "$E/target" --label verify --wait 3600   # GATE_OK
scripts/parity/verify-all.sh --label verify-all                                      # VERIFY_OK
scripts/parity/docs-check.sh --upstream /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0  # DOCS_OK
scripts/parity/audit.py --binary "$E/target/release/hermes-agent-rs" --gate-log "$E/verify-all.log" --write
```

## Evidence status

| Surface | State |
|---|---|
| Gate (fmt, check, all-target tests) | PASS — CI run `51443803021` (commit `9e11fb9c`): fmt, Linux all-targets, Windows all-targets, Linux runtime harness, required-checks OK; release `gate` PASS in run `51446258913` (tag `v1.1.0-rs`) |
| Recorded CLI corpus | 18/18 (`parity/cli-parity.json`; replayed in CI runtime harness) |
| Standalone binary (no Python) | PASS — `scripts/parity/no-python-check.sh target/debug/hermes-agent-rs` → `NO_PYTHON_OK standalone binary` |
| Parity audit | PASS (`parity/AUDIT.md`, `parity/NON-FUNCTIONAL.json`) |
| Generated docs | `DOCS_OK` (`scripts/parity/docs-check.sh --upstream .../hermes-agent-upstream-v1.1.0`) |
| Release workflow | PASS — build-release run `51446258913` (gate, Linux/Windows builds, `release`); desktop run `51446258808` (renderer v1.0.8, Tauri Windows, smoke, release attachment) PASS; windows-install-e2e run `51443803124` PASS |
| Release assets | `hermes-agent-rs-linux-x64.tar.gz`, `hermex-windows-x64.zip`, `hermex-desktop-windows.zip` + `.sha256` each; all three SHA-256 files matched downloaded assets |
| Release envelope | release binary measured in `parity/NON-FUNCTIONAL.json` (cap 24 MiB) |
| Windows-host proof 2026-12-27 | `v1.1.1-rs` published/installed via `hermex update --yes` (SHA verified, atomic replace, `.prev` kept); installed desktop verified version/model list/Refresh/Providers Hermex Router/no Nous/remote user-device execution. Sweep-closure patch `v1.1.1-p1-rs` adds local billing/cloud coming-soon placeholders, environment/secrets and signing wiring, extended Windows remote execution (Allow/persisted On/`cmd.exe`/Don't allow/timeout/cancel), and is installed/verified live; details `docs/APP-FUNCTIONAL-SWEEP.md`. Standing release approval recorded in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance / release approval | **Standing approval granted** (Pargon, 26 Dec 2026 18:55 EST): builder may tag/publish new Hermex releases without asking; install released build on this Windows host and track upstream sync. Verbatim in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance | Published `v1.1.1-rs` and `v1.1.1-p1-rs`; upgraded installed binary via `hermex update --yes` on this Windows host (unified, SHA-verified, `.prev` kept); live desktop/CLI verification includes model list/Refresh, Hermex Router billing/cloud placeholders, no official feeds, extended remote execution, and full sweep `docs/APP-FUNCTIONAL-SWEEP.md`. |

## Latest release proof (v1.1.1-p3-rs)

- Tag `v1.1.1-p3-rs` @ `6dc05f4`; workflows `build-release` `52188598375` and `desktop`
  `52188598381` succeeded; release published `2026-12-27T23:45:37Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p3-rs`).
- Installed previous unified `hermex.exe` ran `hermex update --yes` (SHA-256
  `74ca90a2ac49e53c3db88f841ecd8ba3d16996233b5eaab5cfbb976071ce9fc2` verified; atomic replace
  60,728,832 → 60,670,464 bytes; previous kept as `hermex.exe.prev`); `hermex --version` =
  `Hermex v1.1.1 (2026.9.24) · stable · upstream Hermes Agent 4f19896848cf`.
- Installed desktop live-verified: footer `v1.1.1-p3-rs`; Mock Custom endpoint chat completed
  `MOCK_OK_FROM_CUSTOM_PROVIDER` (`Authorization: Bearer sk-live-mock-key`, `stream:true`);
  real-profile copy `Deploy` remained current/authenticated/remote/selectable, chat turn showed
  `remote provider "deploy" (https://api.deploy.com/api/v1) returned HTTP status 400`, log
  `provider_scope:"remote"`/`status:400`, `unsupported_host` count 0. Details `CHANGELOG.md`.

## Open items

`PORT-CHECKLIST.md` is the authoritative plan of record and currently reads **218 / 218 items
closed** (L18, L20, L21, L22 and L19 included; verified with `scripts/parity/checklist-count.py`).
No checklist lane item remains open. The remaining non-lane items are the accepted deferrals and
owner-side proofs:

- L14-04 Windows-host install/launch proof (D10) — closed: installed and driven live on this
  Windows 11 host (`v1.1.1-rs` and `v1.1.1-p1-rs`).
- Desktop renderer lane — Tauri now ships the pinned upstream v1.1.1 renderer + Hermex overlay
  (v1.1.1 was previously listed as deferred; closed).
- Windows Authenticode signing — pipeline wired for both headless and unified desktop builds; the
  six Azure Artifact Signing repo variables/secrets are unset and require Pargon's owner values
  (`docs/CODE-SIGNING.md`).
- Live third-party OAuth accounts (Qwen/MiniMax/xAI/Anthropic/Claude Code/other Codex account)
  remain owner-account-only; OpenAI Codex is connected and exercised live.
- L14-05 Container image runtime verification (D11) — no container runtime on the build host.
- L19/D24/D28/D29 desktop lane — Tauri ships the pinned upstream v1.1.1 renderer (Hermex overlay
  applied); a visual Electron-oracle pixel diff remains an owner-approved follow-up.
- GPUI desktop is experimental on `feat/gpui-native-gui` and does not replace Tauri.
- Phase 0 team-enablement items live in `TEAM.md` §7; current state is tracked in the PR #1
  ledger (CI gates, protected `main`, `v*-rs` tag rule, draft releases, CODEOWNERS).

No item is reported complete from source presence, compilation or the checklist total alone.
