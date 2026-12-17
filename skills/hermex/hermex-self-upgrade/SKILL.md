---
name: hermex-self-upgrade
description: "Catch Hermes by Zeryn Agents up to a new upstream Hermes tag and cut the next v<ver>-rs release."
version: 1.0.6
author: Zeryn Agents (Hermex)
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [hermex, hermes, self-upgrade, upstream, releases, parity, checklist, gate]
    related_skills: [hermex-agent, hermes-plugin-to-rust]
---

# Hermex Self-Upgrade (Upstream Catch-Up Loop)

Hermes is an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent. "1:1+" means every upstream tag gets a measured delta and its own `-rs` release: upstream behavior matched 1:1, with improvements recorded as explicit deltas (L16/L17 style checklist sections + ADRs). Use this loop whenever upstream publishes a new tag or the owner asks to catch up.

## Loop

### 1. Watch upstream tags and pin the oracle

- Watch `NousResearch/hermes-agent` tags; pick the next release tag `v<upstream>` (e.g. v1.0.5 → v1.0.6).
- Make a fresh oracle checkout for that tag under the oracle tree (never mutate an earlier pinned checkout):
  `~/DEV/hermes-agent-rust/hermes-agent-upstream-<tag>`.
- Record the tag and commit in `parity/UPSTREAM-PIN.json` (`scripts/parity/drift-check.py` reads it; `scripts/parity/fetch-obligations.py` refreshes inventory inputs when needed).

### 2. Diff and measure the delta

- Diff the pinned tree against the previous oracle: new/changed commands, flags (`parity/inventory/*.json`), routes, env vars, Python modules, skills (`skills/**`), prompt text and release scripts.
- Capture CLI help/abort assets from the new oracle into `src/cli/help/` when D1 requires byte identity; run `scripts/parity/diff-cli.py` against the recorded corpus.
- Decide per delta: port it, or record a deliberate difference in `PORT-DECISIONS.md` with an ADR entry (`scripts/parity/rules.py --add` appends).

### 3. Open the checklist section and ADR pin

- Add the next checklist section (`L1x`) to `PORT-CHECKLIST.md` with one line per delta, each tied to evidence (test name, corpus case, command output).
- Add/refresh the ADR pin in `PORT-DECISIONS.md` (tag, date, identity/delta notes — e.g. keep D16 Zeryn Agents identity override and D14 Hermex Windows naming).
- Re-pin `scripts/corpus/`, `parity/inventory/`, and obligations reconciliation:
  `scripts/parity/fetch-obligations.py`, `scripts/parity/reconcile-obligations.py`,
  `scripts/parity/checklist-count.py`, `scripts/parity/port-map.py`.

### 4. File-owned delta lanes in one shared checkout

- Split deltas into file-owned lanes (each lane owns an explicit file set; no lane edits files it does not own) in the single shared checkout — do not create alternate worktrees or private target dirs.
- Parallel lanes use `scripts/parity/cargo-slot.sh` for builds/tests (shared target slots + lock). Lanes commit only their owned paths and report `STATUS`, `COMMIT`, `FILES`, `TESTS`, `CHECKLIST`, `BLOCKERS`.
- Re-apply the D16 identity text after re-pinning prompt-builder code: `HERMES_AGENT_IDENTITY` in `src/agent.rs`, default `SOUL.md` seeding in `src/bundled_skills.rs`/`src/home.rs`.

### 5. Gate, verify, docs-check

- Integration owner runs the full gate: `scripts/parity/gate.sh`.
- Run `scripts/parity/verify-all.sh` and `scripts/parity/docs-check.sh`; `scripts/parity/no-python-check.sh` proves the binary has no Python runtime dependency.
- Update `CHANGELOG.md`, `PORT_STATUS.md`, `MIGRATION_LEDGER.json` (if schema/behavior migrations changed) and any generated parity records.

### 6. Bump version and release

- Bump the version in lockstep: `Cargo.toml`, `Cargo.lock`, `packaging/VERSION`, `packaging/windows/AppxManifest.xml`, clap/ACP/version strings, and `assets/provider_catalog.json` (`hermes-agent <ver>`). Tests pin these (`tests/provider_catalog.rs`, `tests/version_v*.rs`).
- Commit, then tag the release as `v<upstream>-rs` (e.g. `v1.0.6-rs`; the tag family is `v*-rs`). Do not reuse or move an existing `v*-rs` tag.
- CI publishes the Linux tarball (`hermes-agent-<ver>-x86_64-unknown-linux-gnu.tar.gz`) and the Windows zip `hermex-windows-x64.zip` (staged by `scripts/windows-build.sh`, containing `hermex.exe`, installer scripts, tray, `start-hermex.cmd`, README).
- Confirm the release workflow ran green on the tag and the published assets match the tag.

## Verification

```bash
scripts/parity/gate.sh
scripts/parity/verify-all.sh
scripts/parity/docs-check.sh
```

## Pitfalls

- Never claim "1:1" for a delta with no checklist line and evidence; unsupported or intentionally deferred upstream surfaces belong in `PORT-DECISIONS.md` and the checklist as deltas, not silent omissions.
- Never overwrite a user's `SOUL.md` when re-seeding; only seed when missing.
- Never hand-edit captured oracle help/abort assets; regenerate them from the new pinned oracle.
- Never bump `Cargo.toml` alone — all version-pinned files must move together.
- Never create private `target/` dirs or separate worktrees for delta lanes; use the shared slots.
