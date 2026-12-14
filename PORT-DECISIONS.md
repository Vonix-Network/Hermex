# Port decisions (ADR log)

Every place where the Rust candidate deliberately differs from, or hard-codes a piece of, the
pinned upstream behavior. Each entry names the checklist item it affects and how to revisit it.

## D1 — CLI help and refusal text is captured verbatim from the oracle

**Status:** accepted (L15-01, L11-01)

`src/cli/frontdoor.rs` serves `--help`, `--version` and unknown-command refusals from 25 text
assets in `src/cli/help/` (≈120 KB) captured from the pinned v1.0.3 oracle. `intercept()` runs
before clap, so these paths never touch the derived parser.

**Why:** upstream renders help with argparse; clap cannot be configured to reproduce its layout,
metavars, brace subcommand lists and stream/exit-code split. The text is a static contract —
byte identity is the requirement, and 18/18 recorded cases now pass.

**Cost:** a future upstream bump requires re-capturing the assets; the text is not derived from
the Rust schema, so a flag added to clap without updating the asset would silently diverge.

**Revisit when:** parity is extended to commands whose flags are still moving, or upstream changes
its help generator. Re-capture with the recorded corpus and `scripts/parity/diff-cli.py`.

## D2 — Schema v5: usage ledger sits above FTS5

**Status:** accepted (L3-06, L4-17)

Two lanes independently claimed schema v4 — FTS5 search (merged first) and the token/cost ledger.
Integration kept FTS5 at **v4** and moved the usage table to **v5**, with a v4→v5 migration and a
dispatch arm for databases already at v4. `validate_current_schema` expects both tables and the
stamp 5.

**Why:** forward-only migrations with a single version number per DB; renaming either feature would
have invalidated already-merged tests and the FTS5 backfill path.

## D3 — Per-call tool deadline is 30 s, not 2 s

**Status:** accepted (L6-*)

Upstream bounds tools by their own budgets (terminal 600 s, HTTP clients, code execution), not a
global cap. The candidate's 2 s default made every disk- or SQLite-backed tool return
`{"code":"timeout"}` under load and produced false red gates. Default is now 30 s with a 300 s
requestable ceiling; per-tool ceilings still override (terminal keeps 605 s).

## D4 — Differential CLI replay rather than a rust-anything front door

**Status:** accepted (L15-01)

`rust-anything app replay` can only drive a build it scaffolded itself (a proxy crate under
`rust/app`). The candidate is the app, so `scripts/parity/diff-cli.py` runs both binaries on the
same argv with the same sandboxed `HOME` and diffs exit code, stdout and stderr after normalizing
UUIDs and timestamps.

**Why:** it measures the real binary, needs no proxy layer, and the recorded cases still come from
the oracle. The corpus itself remains rust-anything's `app-cases` format, so a future front-door
scaffold can reuse it unchanged.
