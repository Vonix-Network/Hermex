# Hermes Agent Rust Port — Candidate Ledger

The active target is the **entire Hermes Agent v1.1.1 release** (successor to v1.1.0; pin updated).
This document is a live ledger of the candidate, not a claim of owner acceptance.

**Ordered work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 23 lanes, 218 items, each
closed only by a passing merged-tree gate plus recorded evidence. That file is the plan of
record; this ledger states where the candidate stands.

## Pinned identity

- Candidate root: this repository (`Vonix-Network/Hermex`, branch `main` after PR merges)
- Latest release tag: `v1.1.1-p7-rs` (profile alias parity plus p6's Codex/all-provider
  picker restoration, CLI profile lifecycle, v1.1.1 bridge/HTTP/RPC contract closure,
  installer/harness/CI fixes; published `2026-12-28T05:58:39Z`; installed binary on this host
  remains `v1.1.1-p4-rs` while operator PID 45048 runs; evidence in `CHANGELOG.md` and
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

CLI family coverage: **64 of 64** upstream `subcommands/` families are wired in the Rust
front door (`src/cli/families.rs`; the older generated `parity/CLI-COVERAGE.md` is historical), plus
the parser-registered extras and port-owned commands. The 18-case recorded v1.1.0 CLI corpus
replays **18/18** (`parity/cli-parity.json`). Counts bound the work; they are not a completion
percentage.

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
| Generated docs | historical `DOCS_OK` against v1.1.0 snapshot; v1.1.1 upstream inventory/contract evidence in `docs/PARITY-MATRIX.md` and `docs/APP-FUNCTIONAL-SWEEP.md` |
| Release workflow | PASS — `v1.1.1-p7-rs`: build-release run `52233690742`, desktop run `52233690739` (renderer v1.1.1, Tauri Windows, full `agent-e2e` 13/13 incl. alias, release attachment), CI-main `52227860755`/`52229336773` and windows-install-e2e `52227861058` green; p6 runs `52227882309`/`52227882323` also green |
| Release assets | `hermex-linux-x64.tar.gz` + compatibility alias `hermes-agent-rs-linux-x64.tar.gz`, unified `hermex-windows-x64.zip` (34,450,967 bytes, SHA-256 `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`), per-asset `.sha256` + `SHA256SUMS`; SHA-256 verified for p7 |
| Release envelope | release binary measured in `parity/NON-FUNCTIONAL.json` (cap 24 MiB) |
| Windows-host proof 2026-12-28 | `v1.1.1-p7-rs` published (assets SHA-verified); CI full desktop harness passed **13/13 surfaces / 229 checks** (`desktop.ui 51/0`, `config.migration 13/0` incl. alias), contract inventory against pinned v1.1.1 **0 known gaps**, live Codex `CODEX_LIVE_OK` and profile CLI lifecycle+alias live-verified; installed binary remains `v1.1.1-p4-rs` because operator PID 45048 is active (no kill/restart/install disturbance). Prior installed proofs p4/p3/p1/v1.1.1/p6-p7 history in `docs/APP-FUNCTIONAL-SWEEP.md`; standing approval in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance / release approval | **Standing approval granted** (Pargon, 26 Dec 2026 18:55 EST): builder may tag/publish new Hermex releases without asking; install released build on this Windows host and track upstream sync. Verbatim in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance | Releases through `v1.1.1-p7-rs` published under standing approval; installed p4 binary live-verified on this host; p6/p7 live-verified from the release/CI builds; install of p5/p6/p7 deferred while operator PID 45048 is running. |

## Latest release proof (v1.1.1-p7-rs)

- Tag `v1.1.1-p7-rs` @ `37fa467`; workflows `build-release` `52233690742` and `desktop`
  `52233690739` succeeded; release published `2026-12-28T05:58:39Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p7-rs`).
- `hermex-windows-x64.zip` 34,450,967 bytes SHA-256
  `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`.
- Local skip-desktop harness: 12 runnable surfaces pass with `config.migration 13/0` (profile
  alias create/remove live, wrapper `hermex -p exportme`); CI full desktop harness
  **13/13 surfaces / 229 checks**, `desktop.ui 51/0`.
- Installed binary remains `v1.1.1-p4-rs` (SHA-256
  `1de1bc78e275e76593e7ee0854ddd1072c8ecdca657ca97ab0b1f900d716942f`): operator Hermex PID
  45048 was not disturbed; p5/p6/p7 install waits until that app is closed.

## Prior release proof (v1.1.1-p6-rs)

- Tag `v1.1.1-p6-rs` @ `a03d318`; workflows `build-release` `52227882309` and `desktop`
  `52227882323` succeeded; release published `2026-12-28T05:08:30Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p6-rs`).
- `hermex-windows-x64.zip` 34,454,032 bytes SHA-256
  `1cb3be325df48ea632ba40a88deb8b0393478f9d70238319d2eaa81e2bac32ac`.
- Local rebuilt CDP desktop binary (same commit) full `agent_e2e.py`: **13/13 surfaces, 228
  checks passed, 0 failed**, 3 owner-only external checks; `desktop.ui 51/0`,
  `providers.custom 29/0`, `gateway 8/0`, `config.migration 12/0`, `nous.router 10/0`,
  `providers.deploy_tls 3/0`, `isolation 3/0`.
- Upstream v1.1.1 renderer contract inventory: 328 bridge / 227 HTTP / 145 RPC contracts, **0
  known gaps**; bridge audit 26 critical contracts.
- Profile CLI live: `create/export/import/rename/describe/delete`, scrubbed archive, upstream
  Hermes-layout `tar.gz` import; Codex provider picker live (`gpt-6-luna`, `gpt-5.6-luna`) with
  `CODEX_LIVE_OK` chat round-trip on a read-only operator-profile copy.
- Installed binary on this host remains `v1.1.1-p4-rs` (SHA-256
  `1de1bc78e275e76593e7ee0854ddd1072c8ecdca657ca97ab0b1f900d716942f`): operator Hermex PID
  45048 is running and was not disturbed; p6 install waits until that app is closed.

## Prior release proof (v1.1.1-p3-rs)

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
- Profile/session parity non-owner gaps are closed: distribution `install`/`update`/`info`,
  identity `purge-identity`/`migrate-identity` retries, and foreign-session `sessions import`
  (Claude Code/Codex CLI) live-verified by the harness.
- L19/D24/D28/D29 desktop lane — Tauri ships the pinned upstream v1.1.1 renderer (Hermex overlay
  applied); a visual Electron-oracle pixel diff remains an owner-approved follow-up.
- GPUI desktop is experimental on `feat/gpui-native-gui` and does not replace Tauri.
- Phase 0 team-enablement items live in `TEAM.md` §7; current state is tracked in the PR #1
  ledger (CI gates, protected `main`, `v*-rs` tag rule, draft releases, CODEOWNERS).

No item is reported complete from source presence, compilation or the checklist total alone.
