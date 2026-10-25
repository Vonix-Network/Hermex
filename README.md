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

Reference: 12,747 lines / 38 modules. Coverage: **~68% of reference lines across
19 modules**, with the orchestration layer implemented and **verified running end
to end**. This is not a complete port — the benchmark datasets and the Codex
substrate are not ported — but it is no longer a library without a driver.

| Harness² module | Ref | Rust | State |
|---|---|---|---|
| `core/ledger.py` | 132 | 294 | **faithful** — identity, duplicate-before-counts |
| `core/prompts.py` | 1,163 | 1,712 | **ported** |
| `core/proposer.py` | 534 | 885 | **ported** — CLI + mock |
| `core/judge.py` | 155 | 714 | **ported** — rubric, CLI, deterministic |
| `core/report.py` | 165 | 320 | **ported** |
| `core/library.py` | 222 | 922 | **ported** — durable per-domain |
| `core/runmark.py` | 115 | 188 | **ported** |
| `core/tree.py` | 427 | 927 + 547 | **ported** — read/write, autotrigger, hooks, diversity, diff |
| `core/recursion.py` | 578 | 594 | **ported** |
| `core/selection.py` | 505 | 408 | **ported** — ids, pool, render, adoption |
| `core/schedule.py` | 850 | 430 | **ported** — task/domain/sweep, resume |
| `core/context.py` | 546 | 127 | **partial** — atomic writes only |
| `substrate/opencode.py` | 395 | 949 | **ported** |
| `substrate/base.py` | 83 | 102 | **ported** |
| `benchmarks/tasks.py` | 88 | 1,121 | **ported + expanded** |
| *(new)* driver | — | 320 | **wiring: Proposer → Recursion → Judge** |

**Still not ported (~32% of reference lines):**

| Missing | Lines | Why it matters |
|---|---|---|
| `benchmarks/jobbench.py` | 1,175 | JobBench dataset + scoring |
| `benchmarks/lab.py` | 1,005 | LAB dataset |
| `benchmarks/workbuddy.py` | 1,029 | WorkBuddy dataset |
| `benchmarks/wb_render.py` | 577 | WorkBuddy rendering |
| `benchmarks/jb_opencode_runner.py` | 281 | JobBench runner |
| `substrate/codex.py` | 480 | Codex executor |
| `cli/*` (Python) | 1,037 | replaced by `hermes harness …` |
| `install` / `preflight` / `demo` | 736 | setup + demo scripts |
| `config.py` | 189 | replaced by `hermes-config` |

### It runs

```
$ hermes harness demo --task smoke --k 1
task:     smoke
mode:     parallel
k:        1
R:        4
P:        3
usd:      0.000000
composed: 104 chars always-on
identity: PASS (R=4k, P=3k)
```

`hermes harness surface` prints the editable surface; `hermes harness validate
--dir <path>` reads a real harness tree off disk and validates it. The demo drives
the **real** `Driver`: a proposer emits invariant and domain edits, each candidate
is materialised on disk and judged, the recursion composes the winner, and the
budget identity is asserted before the command exits 0.

**What is still not real:** the demo proposer and judge are deterministic stubs.
The `CliProposer` and `CliJudge` exist and shell out to a coding CLI, but no live
model run has been executed against a real benchmark task — that needs a benchmark
dataset (not ported) and credentials.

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