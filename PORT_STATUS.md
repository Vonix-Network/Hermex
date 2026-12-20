# Hermes Agent Rust Port — Candidate Ledger

The active target is the **entire Hermes Agent v1.0.8 release** (successor to v1.0.7; D27).
This document is a live ledger of the candidate, not a claim of owner acceptance.

**Ordered work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 20 lanes, 212 items, each
closed only by a passing merged-tree gate plus recorded evidence. That file is the plan of
record; this ledger states where the candidate stands.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion`
- Branch: `port/full-v1.0.3-completion`
- Active candidate HEAD: `8ce95b35dfb176543cdd12eb383958355ca9fb87` (tag `v1.0.8-rs`)
- Active candidate tree: `53e500f2a0a22b4840edb20c6d7f376dc3cfa35e`
- Upstream tag: `v1.0.8` (tag object `23d9d59566e36e5ac6c611ec73328ed4af73762c`)
- Upstream commit: `a6a705983d77be85fa50121eb5f7768f4f6c321d`
- Upstream tree: `0226d3eb1179b675d4cc54ea522c58d9244c3b04`
- Read-only upstream snapshot: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.8/`
- Historical candidates: v1.0.3 (`0d1146454c1f98757ec420f14ab480c29dc8367e`) and earlier slices;
  their pins and evidence remain in git history and `candidate-pins/`.

## Oracle inventory (v1.0.8)

Source: `parity/inventory/index.json` (inline obligations run `v1.0.8-inline-obligations`) and
`parity/UPSTREAM-PIN.json` (v1.0.8 snapshot; read-only):

| Family | Count |
|---|---:|
| exports | 49,547 |
| commands | 567 |
| flags | 2,527 |
| HTTP routes | 477 |
| environment variables | 577 |

CLI family coverage: **26 of 65** upstream subcommand families have a Rust front-door command
(`parity/CLI-COVERAGE.md`). The 18-case recorded v1.0.8 CLI corpus replays **18/18**
(`parity/cli-parity.json`). Counts bound the work; they are not a completion percentage.

## Candidate state

- 138 Rust source files / ~194k LOC; 110+ tracked Rust integration-test targets, all runnable
  offline and locked.
- Oracle behavior recorded in `parity/app-cases/`, regenerated for v1.0.8 (D27);
  obligations/port-map/reconciliation/CLI coverage generated from the v1.0.8 tree.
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
scripts/parity/docs-check.sh --upstream /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.8  # DOCS_OK
scripts/parity/audit.py --binary "$E/target/release/hermes-agent-rs" --gate-log "$E/verify-all.log" --write
```

## Evidence status

| Surface | State |
|---|---|
| Gate (fmt, check, all-target tests) | PASS — GitHub CI `gate` on run `50606147542` (tag `v1.0.8-rs`, commit `8ce95b35`); last local owned run `GATE_OK suites=126 passed=1655 failed=0` (`v106-gate.log`) |
| Recorded CLI corpus | 18/18 (`parity/cli-parity.json`) |
| Standalone binary (no Python) | `NO_PYTHON_OK` |
| Parity audit | PASS (`parity/AUDIT.md`, `parity/NON-FUNCTIONAL.json`) |
| Generated docs | `DOCS_OK` (`scripts/parity/docs-check.sh`) |
| Release envelope | release binary measured in `parity/NON-FUNCTIONAL.json` (cap 24 MiB) |
| Owner acceptance | NOT YET — Windows-host install/launch proof and final owner review pending |

## Open items

Checklist arithmetic and the authoritative open list are rendered in `PORT-CHECKLIST.md`; the
open lanes are the v1.0.6–v1.0.8 catch-ups (L18, L20, L21), desktop UI parity (L19, D24/D25), and the
Windows-host proof (L14-04) and container-image runtime verification (L14-05), recorded as
accepted ADRs D10/D11 with their revisit conditions. No item is reported complete from source
presence, compilation or the checklist total alone.
