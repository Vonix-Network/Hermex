# Hermes Rust — Hermes × Harness²

A clean-room Rust implementation of the **Hermes Agent runtime fused with the
Harness² recursive-harnessing method**, built for minimum server requirements.

Two lineages:

- **Hermes Agent** (`NousResearch/hermes-agent`) — the runtime: providers, tools,
  agent loop, server, CLI. Pinned authority recorded in the parent pin.
- **Harness²** (`google-research/harness2`, Apache-2.0) — the method: an agent's
  *harness* (prompts, tools, memory, skills, orchestration) is the thing being
  optimized, with model weights held fixed.

The public Lumio Rust repository is a reference only, never authority.

## Honest status

This is **not** a 1:1 parity claim, and the gap is large. What exists today is a
working agent core plus a **partial** harnessing layer.

### Harness² coverage — measured, not claimed

The reference is 12,747 lines across 38 modules. The port covers **3 modules
(~9% by line count)**. This is a foundation, not a port.

| Harness² module | Ref lines | Port state |
|---|---|---|
| `core/ledger.py` | 132 | **faithful** — budget identity, duplicate-before-counts, USD aggregation |
| `core/tree.py` | 427 | **partial** — `SurfaceSpec`, path validation, always-on cap, skill frontmatter. Missing `read_tree`/`write_tree`, `autotrigger`, `check_hooks`, `diversity`, `diff_summary` |
| `core/recursion.py` | 578 | **simplified** — sequential loop with a caller-supplied probe closure. Theirs builds `2k` (INV, DOM) specs and `k` independent AGG compositions through a thread pool |
| `core/prompts.py` | 1,163 | **not ported** — the proposal prompts |
| `core/proposer.py` | 534 | **not ported** — the model-backed editor |
| `core/schedule.py` | 850 | **not ported** — run_task/run_domain/run_sweep/resume |
| `core/selection.py` | 505 | **not ported** — candidate ranking, adoption reflection |
| `core/context.py` | 546 | **not ported** — improver context assembly |
| `core/library.py` | 222 | **not ported** — the real per-domain improvement harness |
| `benchmarks/*` | 4,155 | **not ported** — JobBench, LAB, WorkBuddy |
| `substrate/*` | 992 | **not ported** — OpenCode + Codex executors |
| `judge.py` / `report.py` / `runmark.py` | 435 | **not ported** |
| `cli/*` | 1,037 | **not ported** |

**The decisive gap:** `Recursion::run` takes a `probe` closure that the caller
supplies. There is no proposer, no judge, no benchmark, no substrate, no CLI — so
the harness layer **cannot be run against anything**. It is a tested data model,
a budget ledger, and a recursion skeleton.

| Layer | State |
|---|---|
| Provider transport (real HTTP, retries, credential redaction) | **implemented, tested** |
| Tools (`read_file`, `write_file`, `list_dir`, `exec`) + workspace jail | **implemented, tested** |
| Agent turn loop (multi-iteration, tool dispatch, budgets) | **implemented, tested** |
| Server (`/health`, `/status`, `/v1/chat`) + CLI | **implemented, tested** |
| Harness² 8-component tree + validation | **partial** (see table above) |
| Harness² budget ledger (`R=4k`, `P=3k`) | **faithful** |
| Harness² recursion engine | **skeleton** — no proposer, judge, or benchmark |
| Harness² benchmark adapters (JobBench/LAB/WorkBuddy) | not implemented |
| Streaming (SSE) | not implemented |
| Gateway, cron, credential store | not implemented |
| Multi-platform adapters (Discord/Telegram/…) | Discord transport in progress |
| Persistent session store | not implemented (server holds sessions in memory) |

**Minimum path to a runnable harness:** `prompts.py` → `proposer.py` →
`substrate/opencode.py` → one benchmark adapter → `judge.py` (~3,500 lines).

## Crates

| Crate | Responsibility |
|---|---|
| `hermes-transport` | provider wire types, stream event shapes |
| `hermes-core` | provider + tool contracts and bounded JSON rules |
| `hermes-config` | YAML/environment configuration, profile scope, session store |
| `hermes-provider` | real OpenAI-compatible HTTP provider (`ChatProvider` trait) |
| `hermes-tools` | tool registry, workspace jail, file + exec tools |
| `hermes-agent` | turn loop (`TurnRunner`), approval policy |
| `hermes-harness` | Harness² layer: component tree, ledger, recursion, improvement harness |
| `hermes-server` | HTTP server |
| `hermes-cli` | `hermes serve` / `chat` / `doctor` / `version` |

## The Harness² layer

`hermes-harness` implements **part** of the method — the three pieces below are
real and tested, but see the coverage table above before believing the layer is
complete. There is no proposer, judge, or benchmark, so it cannot yet be run.

**The eight components** (`c1..c8`) — system prompt, guardrails, memory, tool
guidance, subagents, skills, scripts, plugins — as a validated, diffable map.
The edit contract is **omitted-is-inherited**: a proposal emits only what it
changes, so every unmentioned component is carried forward unchanged. The four
always-on components share a character cap because every token there competes
with the agent's own output budget.

**The budget ledger** makes a run auditable instead of trusted. A recursion run
has a fixed shape — `R = 4k` rollouts (`k` base + `2k` candidate probes + `k`
finals) and `P = 3k` sessions (`k` invariant + `k` domain + `k` compositions) —
and `Ledger::assert_identity()` rejects any run that does not land exactly on it.
Duplicate labels are checked *before* counts, because a duplicated label means two
stages wrote the same run id and one silently overwrote the other: a candidate the
ledger counts was never produced, yet the totals still look right.

**Recursion** runs Propose–Probe–Compose in parallel or sequential mode and
carries adopted harnesses plus evidence-backed lessons into a persistent
`ImprovementHarness` for the next task. It is contrastive — no ground truth is
required.


## Build and test

Linux (CachyOS, or any standard host) — no setup needed:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p hermes-cli --release
```

Windows without Visual Studio Build Tools — this host's situation. Set once:

```bash
rustup toolchain install 1.99.1-x86_64-pc-windows-gnu
rustup override set 1.99.1-x86_64-pc-windows-gnu
export PATH="/c/Users/Pargon/AppData/Local/Microsoft/WinGet/Packages/\
BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin:$PATH"
```

See `docs/HOST-CONSTRAINTS.md` for why — and for the Smart App Control limitation
that blocks **execution** of freshly built binaries on that machine.

## Configuration

| Variable | Meaning | Default |
|---|---|---|
| `HERMES_BASE_URL` | provider base URL including the API version segment | `http://127.0.0.1:11434/v1` |
| `HERMES_API_KEY_ENV` | name of the environment variable holding the credential | `HERMES_API_KEY` |
| `HERMES_MODEL` | model identifier | (config) |
| `HERMES_WORKSPACE` | workspace root the tools are jailed to | current directory |
| `HERMES_BIND` | server bind address | `127.0.0.1:8787` |

The credential **value** is never read at startup, logged, or stored — only the
variable name is used, and resolved per request. Provider error bodies and Debug
output are scrubbed of the credential before surfacing.

## Development process

Work is built as bounded candidate waves: one isolated `git worktree` per worker
off a pinned base, each worker returning a durable JSON result, with the parent
owner re-running every deterministic gate (build, tests, fmt, clippy) against the
frozen candidate before a merge. A worker's `candidate_complete` claim is never
accepted as evidence on its own.