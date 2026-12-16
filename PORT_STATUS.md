# Hermes Agent Rust Port Status

The active target is the **entire Hermes Agent v1.0.4 release** (successor to v1.0.3; see PORT-DECISIONS.md D8). This document is a live
candidate ledger, not a parity claim. The earlier six-item Rust slice remains a historical
candidate and is not accepted as the product.

**Ordered remaining work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 16 lanes, 162
items, each closed only by a passing gate plus recorded evidence. That file is the plan of
record; this ledger states where the candidate currently stands.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion`
- Branch: `port/full-v1.0.3-completion`
- Active candidate HEAD: `dfb93117e3b5c04fb5c33d2268816dffd8c5b67a`
- Active candidate tree: `b0aca51fbd677f079421d403af63c3f7e24a80c2`
- Candidate base: `b87b1a0fe06e56228cf82c84ff184c85544edeee`
- Candidate base tree: `2925fab1b60ff082126ad8ae2a1b051ea703b1ef`
- Candidate base label: interrupted-worker handoff checkpoint; not accepted (see the
  `hermes-rust-full-v1.0.3-muse-ember-build-review-20261213` pin)
- Inherited implementation candidate: prior candidate history (not accepted)
- Upstream tag: `v1.0.4`
- Upstream tag object: `1afa1d5329a971289fd52f00210d4b4b98e85da6`
- Upstream commit: `3158e0779add50282a6fa69e16e4eb2a26a9a623`
- Upstream tree: `9be305f0643ef9214db3e557708f9a2334b68019`
- Read-only upstream snapshot: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.4/`
- Wave pin: `candidate-pins/hermes-rust-full-v1.0.3-wave2-cli-20261212/PIN.json`
- Wave pin digest: not recorded in the supplied pin

## Oracle inventory

The pinned v1.0.3 checkout contains 31,253 tracked files: 13,835 Python files, 7,501
TypeScript/JavaScript files, 13 Rust files, 10,090 top-level test files, and 71 JavaScript
test files. The principal runtime families are `apps/`, `hermes_cli/`, `agent/`, `plugins/`,
`gateway/`, `skills/`, `web/`, `tools/`, `persistence/`, `tui_gateway/`, `cron/`, `ui-tui/`,
`terminal_backends/`, `speech/`, `acp_adapter/`, and `bots/`.

These counts establish scope only. They do not convert to a completion percentage.

## Full-release inventory

`SOURCE_PRESENT` means the pinned upstream contains the source. `WIRED` means the Rust
candidate's production path reaches it. `EXECUTED` means a real disposable user-path probe
exercised it. `VERIFIED` means parent-owned checks on the exact merged candidate confirmed it.

| Surface | Upstream evidence | Rust candidate state | Required witness |
|---|---|---|---|
| CLI/front door | `cli.py`, `run_agent.py`, `hermes_cli/` | PARTIAL: the recorded 18-case oracle corpus replays **18/18 byte-for-byte** (help texts, version banner, exit codes 0/1/2, stream split) through `src/cli/frontdoor.rs` + captured argparse text; `cron`, `memory`, `skills`, `models`, `model`, `logs` and `kanban` are wired; 16 of 64 upstream subcommand families have a Rust command. Remaining upstream families still parse as unknown commands | Full command/flag matrix for the remaining 48 families; `--ignore-user-config` behavior already enforced |
| Setup/update/doctor/packaging | `pm/`, `scripts/install.sh`, `scripts/bundles/native.py`, `pyproject.toml`, `package.json` | PARTIAL: redacted preflight reports, a real installer (`scripts/install.sh` with dry-run plan, in-place upgrade, `--uninstall`/`--purge`, `--rollback`), a systemd user unit, a deterministic bundle tarball with `SHA256SUMS`, `update --channel stable|beta|dev`, and a multi-stage non-root `Dockerfile` that has **not** been built; Windows packaging out of scope | Disposable install/update/doctor/package probes on supported hosts |
| Identity, profiles, configuration | `hermes_constants.py`, `hermes_scope.py`, `hermes_cli/config*`, profile modules | PARTIAL: bounded profile/config path exists plus a bounded `config check` (strict shape validation, `_config_version` stamp vs the pinned latest of 58, missing keys against the candidate defaults only; no values emitted, `edit`/`migrate` fail closed); v1.0.3 semantics unproven | Profile isolation, merge, permissions, env, migration, and negative controls |
| Persistence and sessions | `persistence/`, `persistence_assembly.py`, `sqlite_support.py`, `session_*` | PARTIAL: schema v5 with forward migrations from v1/v2/v3/v4, FTS5 search with backfill, durable session titles, retention/pruning with `PruneReport`, deterministic Markdown/HTML export with goldens, a per-session token/cost usage ledger, corruption refusal and concurrency tests; upstream's full persistence family (assembly, foreign import, export variants, recovery tooling) still absent | Round trips, migrations, restart/replay, retention, corruption, isolation |
| Agent turn kernel | `run_agent.py`, `agent/`, `session_rules/` | PARTIAL: local mock seam only | Provider streaming, compression, interruption, cancellation, recovery, failure parity |
| Providers and model routing | `providers/`, `model_tools.py`, provider configuration | PARTIAL: deterministic registry (`mock`, `custom`, `anthropic`, `gemini`, `ollama`, `openai-responses`), loopback OpenAI-compatible transport with SSE and tool calls, encoders/decoders for chat, Responses, Anthropic Messages, Gemini `generateContent` and Ollama `/api/chat`, a 41-row provider catalog with provenance and pricing, API-key resolution (config → provider env → `MODEL_API_KEY` → profile `auth.json`) with a redacted `Secret`; Bedrock, Vertex, Azure, OAuth device flow and provider plugins absent | Recorded request/response fixtures per API mode, auth refusal text, fallback chains |
| Tools and toolsets | `tools/`, `toolsets.py`, `toolset_distributions.py`, `agent/tool_executor.py` | PARTIAL: 85 catalogued built-ins are pinned; 41 are classified user-path integrated, 1 is capability-dispatchable, 18 have host-contract handlers, 24 have external-contract handlers, and `clarify` is an interactive capability seam; full handler/user-path parity remains unproven | Complete catalog-to-handler join and one real witness per handler family |
| Terminal backends | `terminal_backends/`, `tools/terminal*` | PARTIAL: `TerminalBackend` trait with a working local backend (shell selection, cwd, env allowlist, timeout/kill, exit codes, bounded head+tail capture) and a process registry (ownership, wait/kill, output logs, reaping, secret-name redaction); Docker, SSH, Modal, Daytona, Vercel are typed `BackendUnavailable` refusals; no PTY | Real backend contracts per provider, PTY handling, file sync, sudo/askpass |
| Filesystem/web/media/process tools | `tools/`, `browser/`, `speech/` | SOURCE_PRESENT only | Scoped capability, redaction, limits, errors, and disposable runtime probes |
| Approvals and controls | `approval/`, `tools/`, session control paths | SOURCE_PRESENT only | Allow/deny, interruption, replay, foreign-scope, timeout, and audit cases |
| MCP and plugins | `plugins/`, plugin catalog, MCP integration paths | SOURCE_PRESENT only | Discovery, loading, isolation, protocol, failure, and explicit refusal cases |
| Skills, memory, onboarding | `skills/`, `optional-skills/`, `agent/memory*`, onboarding modules | SOURCE_PRESENT only | Install/use/update, profile scope, persistence, and cross-session probes |
| Cron and background jobs | `cron/`, automation/session rules | PARTIAL: job model and store, real `run`/`run_now`/`trigger` execution, in-process `Scheduler::tick` with atomic claim, process-group cancellation with run records, script/no-agent mode with verbatim stdout and empty-silence, ownership lease with heartbeat/boot-id/pid death checks and orphan adoption, missed-run ledger with incidents and backoff, and delivery **payload** production; monitor change-gating (`monitor_script`/`monitor_url`) and a live detached worker remain | Schedule, delivery, restart recovery, cancellation, retention, and ownership |
| Delegation/subagents | `agent/subagents/`, delegation tools, provider routing | PARTIAL: `src/delegate.rs` schedules subagents with validated task specs and caps, per-child session/profile isolation (tested in both directions), `completed|failed|cancelled|timed_out` returns with partial output, 2 h default / 24 h max timeouts, per-child and whole-batch cancellation, bounded fan-out (4/16) with deterministic ordering; provider execution sits behind a `SubagentExecutor` seam whose `unavailable()` fails closed, so no real child agent runs yet | Isolation, limits, return contracts, cancellation, and parent handoff |
| Gateway lifecycle/wire | `gateway/`, `tui_gateway/` | PARTIAL: WebSocket JSON-RPC server with tickets, session lifecycle (`create/resume/close/detach/list/info/active_list/title/interrupt/usage`), `prompt.submit|receipt|cancel`, `control.*`, `client.*`, `groups.*`, `approvals.mode`, `skills.changed`, event replay (`session.events.since`) and `tool.start|output|complete` events; 30 of the oracle's 127 method strings served, with absent hosts refusing precisely (`method_not_available`/`unsupported_host`) | Remaining methods (`activate/history/status/stats/mutate/delete/archive/prune`, `commands.*`, `tools.*`, hosted-task verbs), platform adapters, ACP |
| Platform adapters/bots | `gateway/platforms/`, `bots/`, `plugins/platforms/` | SOURCE_PRESENT only | Adapter contracts, permissions, retries, delivery, and namespace isolation |
| TUI and ACP | `ui-tui/`, `tui_gateway/`, `acp_adapter/` | SOURCE_PRESENT only | Official client/editor paths, streaming, resize, slash commands, reconnect |
| Desktop and web | `apps/desktop/`, `web/`, `website/` | PARTIAL: `src/web_server.rs` serves an HTTP/1.1 core (capped parser, constant-time token auth on `/api/*`, traversal-checked static with MIME/`HEAD`, health/sessions/search routes) plus an SSE chat surface with cancel-on-disconnect, resumed events and capped uploads; no dashboard, no desktop shell, no preview-pane bridge | Real desktop bootstrap and web/dashboard paths against the Rust runtime |
| Voice/mobile integrations | `speech/`, mobile/desktop packages and platform bridges | SOURCE_PRESENT only | Capture/transcription/delivery and platform-specific runtime witnesses |
| Tests, fixtures, docs, licenses | `tests/`, `tests-js/`, docs, `LICENSE`, release metadata | SOURCE_PRESENT only | Rust replacement coverage, raw captures, negative controls, packaged artifacts |

No row is `VERIFIED`. The full-release candidate is not accepted.

## Parent baseline

The inherited implementation candidate was checked once in its own isolated worktree at
`79b40ae6f1c76eee74c2146e8872cf75cdc44158`. This is candidate evidence, not v1.0.3 parity.

| Gate | Exit |
|---|---:|
| `cargo fmt --all -- --check` | 0 |
| `cargo check --all-targets --offline --locked` | 0 |
| `cargo test --all-targets --offline --locked --no-fail-fast` | 0 |
| `cargo clippy --all-targets --all-features --offline --locked -- -D warnings` | 0 |

The test run had 21 test targets: 298 passed, 0 failed, and 1 ignored. Raw logs are retained at
`/home/vibegonex/.hermes/profiles/murphy/cache/scratch/omp-wave19-baseline-20261212/`.

The current full-port worktree contains the inherited bounded tools/gateway implementation plus
27 Rust source files and 19 Rust integration-test files. Those counts describe the candidate tree,
not coverage of the 31,253-file v1.0.3 oracle.

## Historical bounded slice

The prior Rust slice has a working local mock/provider seam and bounded CLI/profile/config/
persistence behavior, but it was built against older release records and has no full v1.0.3
wire or user-path proof. It remains a candidate input for reuse, not a completion claim.

## Acceptance blockers

- Full v1.0.3 source inventory has not been ported into native Rust.
- Gateway, adapters, tools, MCP/plugins, skills/memory/cron, delegation, TUI/ACP, desktop/web,
  voice/mobile, and complete provider/runtime behavior remain unwired.
- Differential captures, mutation-negative controls, and exact merged-candidate verification are
  not complete; packaging is only a local metadata preflight.
- No independent read-only verifier has reviewed a full v1.0.3 candidate.
- No deployment, publication, messaging, credential, or production effect is authorized.

## Required next step

Start the full v1.0.3 inventory/foundation wave from the pinned scope. Preserve every prior
candidate; do not narrow the mission back to a bounded slice or update the status to green from
source presence alone.
