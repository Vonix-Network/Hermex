# Agent Zion — the agent runtime × Harness²

A clean-room Rust implementation of the **agent runtime fused with the
Harness² recursive-harnessing method**, built for minimum server requirements.

Three lineages:

- **The agent runtime** (`NousResearch/hermes-agent`) — the runtime: providers,
  tools, agent loop, server, CLI. Pinned authority recorded in the parent pin.
- **Harness²** (`google-research/harness2`, Apache-2.0) — the method: an agent's
  *harness* (prompts, tools, memory, skills, orchestration) is the thing being
  optimized, with model weights held fixed.
- **Cindy.app** — the product surface: a ready-from-day-one agent you can install
  and use, rather than a framework you assemble first. Fused as the operator
  console (13 live panels), the orb presence layer (20 renderers), browser voice,
  multi-harness substrate switching, deny-by-default Discord reach, and a
  first-run owner account. No Cindy code is used; what is borrowed is the
  *product shape* — that an agent runtime should be usable the moment it starts.

The public Lumio Rust repository is a reference only, never authority.

**Naming note:** Harness² and Cindy.app appear only in this README, as provenance.
The shipped console, CLI help and website describe the same capabilities in Agent
Zion's own terms — no third-party product names leak into the UI.

## Honest status

This is **not** a 1:1 parity claim against any lineage. What exists today is a
working agent core, a working harnessing layer, and a shipped operator console.

### Harness² coverage — measured, not claimed

Reference: 12,747 lines / 38 modules. Port: **12,162 lines across 22 modules,
zero `todo!()` remaining.** Every module that carries the method's logic is
implemented; what is not ported is the **benchmark dataset content** (which is
downloaded, not code) and the Python CLI, which `zion` replaces.

| Harness² module | Ref | Rust | State |
|---|---|---|---|
| `core/ledger.py` | 132 | 294 | **faithful** — identity, duplicate-before-counts |
| `core/prompts.py` | 1,163 | 1,712 | **ported** |
| `core/proposer.py` | 534 | 885 | **ported** — CLI + mock |
| `core/judge.py` | 155 | 714 | **ported** — rubric, CLI, deterministic |
| `core/report.py` | 165 | 320 | **ported** |
| `core/library.py` | 222 | 922 | **ported** — durable per-domain |
| `core/runmark.py` | 115 | 188 | **ported** |
| `core/tree.py` | 427 | 1,474 | **ported** — read/write, autotrigger, hooks, diversity, diff |
| `core/recursion.py` | 578 | 594 | **ported** |
| `core/selection.py` | 505 | 408 | **ported** |
| `core/schedule.py` | 850 | 430 | **ported** — task/domain/sweep, resume |
| `core/context.py` | 546 | 127 | **partial** — atomic writes only |
| `substrate/opencode.py` | 395 | 949 | **ported** |
| `substrate/base.py` | 83 | 102 | **ported** |
| `substrate/codex.py` | 480 | 383 | **ported** — `codex exec` argv, timeout, cost |
| `benchmarks/tasks.py` | 88 | 1,121 | **ported + expanded** |
| `benchmarks/jobbench.py` | 1,175 | 424 | **adapter ported** — dataset read from disk, not vendored |
| `benchmarks/lab.py` | — | 712 | **adapter ported** — `impl BenchmarkAdapter for LabAdapter` |
| `benchmarks/workbuddy.py` | — | 1,149 | **adapter ported** — `impl BenchmarkAdapter for WorkBuddyAdapter` |
| `benchmarks/wb_render.py` | — | 758 | **ported** |
| *(new)* driver | — | 320 | **wiring: Proposer → Recursion → Judge** |
| *(new)* sweep | — | 482 | **benchmark × substrate × judge × report in one call** |

All three benchmark adapters (JobBench, LAB, WorkBuddy) implement the
`BenchmarkAdapter` trait. What is **not** done is the dataset *content*: each
adapter reads its dataset from disk, and none is vendored into the repository.

**What is genuinely not done:**

| Gap | Why it matters |
|---|---|
| Benchmark **datasets** (JobBench/LAB/WorkBuddy content) | Downloaded from Hugging Face, not code. A sweep needs one materialised first. |
| Python `cli/*`, `install.py`, `preflight.py`, `demo.py` | Replaced by `zion harness …`; the Python originals are not ported. |
| A live model sweep | `CliProposer`/`CliJudge` exist, but no run has been executed against a real dataset with a real model. |
| `core/context.py` beyond atomic writes | Improver-context assembly is not ported. |

### It runs

```
$ zion harness demo --task smoke --k 1
task:     smoke
mode:     parallel
k:        1
R:        4
P:        3
identity: PASS (R=4k, P=3k)
```

`zion harness surface | validate --dir | demo | sweep` — the demo drives the real
`Driver`; the sweep drives adapter → substrate → judge → report.

**Honest limit:** the demo's proposer and judge are deterministic stubs. They prove
the wiring and the budget identity, not model quality. A quality claim requires a
live sweep against a real dataset.

| Layer | State |
|---|---|
| Provider transport (real HTTP, retries, credential redaction) | **implemented, tested** |
| Tools (`read_file`, `write_file`, `list_dir`, `exec`) + workspace jail | **implemented, tested** |
| Agent turn loop (multi-iteration, tool dispatch, budgets) | **implemented, tested** |
| Server (`/health`, `/status`, `/v1/chat`) + 35 routes + CLI | **implemented, tested** |
| Operator console — 13 panels, 20 assets, no bundler | **implemented, tested** |
| Orb presence layer — 20 renderers, lifecycle-driven | **implemented, tested** |
| Harness² 8-component tree + validation | **implemented, tested** |
| Harness² budget ledger (`R=4k`, `P=3k`) | **faithful** |
| Harness² recursion engine (Propose · Probe · Compose) | **implemented** — parallel + sequential |
| Harness² proposer (CLI + mock) and judge (rubric + CLI + deterministic) | **implemented, tested** |
| Harness² benchmark adapters (JobBench/LAB/WorkBuddy) | **all three implemented** — datasets read from disk |
| Discord transport (gateway, REST, deny-by-default channels) | **implemented, tested** (24 tests) |
| First-run owner account (PBKDF2, HttpOnly session) | **implemented, tested** |
| Approvals lane (600 s TTL, 32 slots, append-only audit) | **implemented, tested** |
| Session store (durable JSONL, profile-scoped) | **implemented** — not yet the console's backing store |
| Streaming (SSE) | not implemented |
| Cron / gateway runtime loops | flags only — no scheduler runs behind them |
| Agent spawn/stop API | not implemented (panel reports it) |
| Vision upload/analysis endpoint | not implemented (panel reports it) |
| Live model sweep against a real dataset | not run |

## Crates

| Crate | Responsibility |
|---|---|
| `zion-transport` | provider wire types, stream event shapes |
| `zion-core` | provider + tool contracts and bounded JSON rules |
| `zion-config` | YAML/environment configuration, profile scope, session store |
| `zion-provider` | real OpenAI-compatible HTTP provider (`ChatProvider` trait) |
| `zion-tools` | tool registry, workspace jail, file + exec tools |
| `zion-agent` | turn loop (`TurnRunner`), approval policy |
| `zion-harness` | Harness² layer: component tree, ledger, recursion, proposer, judge, library |
| `zion-bench` | substrates, benchmark adapters (JobBench/LAB/WorkBuddy), sweep |
| `zion-server` | HTTP server, 13-panel console, approvals, audit, graph index |
| `zion-discord` | gateway bot, REST with rate-limit retry, deny-by-default channels |
| `zion-cli` | `zion serve` / `chat` / `doctor` / `discord` / `harness` / `version` |

## The Harness² layer

`zion-harness` implements the method end to end: component tree, budget ledger,
recursion engine, proposer, judge and improvement library. The benchmark
adapters live in `zion-bench` alongside the substrates.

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

**Proposer and judge** are both real. The proposer runs CLI-backed or mock and
rejects any path off the surface inventory. The judge supports rubric, CLI and
deterministic modes, and a CLI failure is a typed error rather than a zero score.

## The product surface

The runtime ships as something you can use, not a framework you assemble first.
This is the part fused from Cindy.app's product shape:

| Capability | Where |
|---|---|
| Operator console, 13 live panels, no bundler or CDN | `crates/zion-server/assets/` |
| Orb presence layer, 20 renderers, state from the turn lifecycle | `orb-core.js` |
| Browser voice — STT, TTS, audio-graph capability probe | `zion-voice.js` |
| Multi-harness switching across substrates (OpenCode, Codex) | `zion-bench/src/opencode.rs`, `codex.rs` |
| Deny-by-default Discord reach | `crates/zion-discord` |
| First-run owner account, then sign-in | `crates/zion-server/src/auth.rs` |
| Approvals lane + append-only audit | `crates/zion-server/src/approvals.rs` |

Every panel renders an explicit *unavailable* state with its reason when the
server cannot answer, rather than a plausible default.


## Build and test

Linux (CachyOS, or any standard host) — no setup needed:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p zion-cli --release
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
| `ZION_BASE_URL` | provider base URL including the API version segment | `http://127.0.0.1:11434/v1` |
| `ZION_API_KEY_ENV` | name of the environment variable holding the credential | `ZION_API_KEY` |
| `ZION_MODEL` | model identifier | (config) |
| `ZION_WORKSPACE` | workspace root the tools are jailed to | current directory |
| `ZION_BIND` | server bind address | `127.0.0.1:8787` |

The credential **value** is never read at startup, logged, or stored — only the
variable name is used, and resolved per request. Provider error bodies and Debug
output are scrubbed of the credential before surfacing.

## Development process

Work is built as bounded candidate waves: one isolated `git worktree` per worker
off a pinned base, each worker returning a durable JSON result, with the parent
owner re-running every deterministic gate (build, tests, fmt, clippy) against the
frozen candidate before a merge. A worker's `candidate_complete` claim is never
accepted as evidence on its own.