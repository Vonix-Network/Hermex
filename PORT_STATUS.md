# Hermes Agent Rust Port — Candidate Ledger

The active target is the **entire Hermes Agent v1.1.0 release** (successor to v1.0.8; D28).
This document is a live ledger of the candidate, not a claim of owner acceptance.

**Ordered work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 23 lanes, 218 items, each
closed only by a passing merged-tree gate plus recorded evidence. That file is the plan of
record; this ledger states where the candidate stands.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion`
- Branch: `ci/full-hermex-verification`
- Active candidate HEAD: `9e11fb9c30ea406c6fac463f718b3f4cd984ccf8` (tag `v1.1.0-rs`, annotated tag object `c4175aea4ba018a09146b1f608eebc73b164cb7a`)
- Active candidate tree: `1dc49625024cff093aa24a3d39ac02dea7002249`
- Upstream tag: `v1.1.0` (tag object `da0bc9ced4a3a70c3c2458c23bd4fa187012638a`)
- Upstream commit: `064c0c9df2d1df27a813b5978bcd11fd757dcb2d`
- Upstream tree: `cafe8345752c572fa74e948fd2df5e61d61eed22`
- Read-only upstream snapshot: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0/`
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
| Owner acceptance | NOT YET — Windows-host install/launch proof and final owner review pending |

## Open items

Checklist arithmetic and the authoritative open list are rendered in `PORT-CHECKLIST.md`; the
open lanes are the v1.0.6–v1.1.0 catch-ups (L18, L20, L21, L22), desktop UI parity (L19, D24/D25), and the
Windows-host proof (L14-04) and container-image runtime verification (L14-05), recorded as
accepted ADRs D10/D11 with their revisit conditions. No item is reported complete from source
presence, compilation or the checklist total alone.
