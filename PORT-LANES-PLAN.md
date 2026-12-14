# 30-lane execution plan (remaining 96 items)

Goal: finish the port by running up to 30 OMP `deploy` lanes in parallel without the three things
that actually stop parallelism on this host — disk, compiles, and merge conflicts.

## The three constraints, and how this plan handles them

| Constraint | Reality | Rule |
|---|---|---|
| **Disk** | A lane-owned target dir is 5–9 GB. 30 of them is ~210 GB; the disk has ~35 GB free | **No lane owns a target dir.** Every lane builds through `scripts/parity/cargo-slot.sh`, which shares **4** slots (~32 GB total) under a per-slot `flock` |
| **CPU** | 4 cores. More than ~4 concurrent compiles is thrash | The slot lock caps compilation at 4; extra lanes queue instead of starving each other |
| **Merge conflicts** | Every wave so far that touched a shared file cost a conflict or a deletion incident | One lane = one file set, declared up front; integration seams are **reserved by the integrator first** (empty module + `pub mod` + cargo check + commit) |

Provider concurrency is the fourth unknown and is measured, not assumed: `probe-omp-concurrency.sh N`.
Deploy handled 5 concurrent; a 10-way probe decides whether 30 lanes can all be in flight or must be
staged in waves of ~10. If Deploy throttles, the overflow moves to the alternate DeepSeek provider.

## Waves

- **Wave 1 — foundations (10 lanes).** Anything other lanes compile against: parity harness, util,
  provider API modes/auth, persistence schema, tool executor, gateway tickets/lifecycle, session
  rules, CLI core, plugin lifecycle. Nothing here depends on wave 2.
- **Wave 2 — surfaces (10 lanes).** Tools families, terminal remotes, cron model, gateway surfaces,
  platforms, media/voice/vision, desktop/preview, CLI subcommands, skills hub, memory providers.
- **Wave 3 — close-out (10 lanes).** Everything that reads wave 2's output: handler parity sweep,
  MoA/goal loop/overrides/error copy, multi-gateway, TUI, restart supervision, packaging remainder,
  parity audits (L15-03/04/05/06), schema-parity reconciliation, provider plugins, Windows/Docker
  marked decisions.

Each wave: launch → monitor worktrees → integrate one lane at a time → gate after each merge →
close items in `PORT-CHECKLIST.md` → next wave. No lane is merged on its own report.

## Lane packets

| Lane | Items | Owns (exclusive) | Depends on |
|---|---|---|---|
| **W1-parity** | L0-07, L0-08, L0-09, L15-03, L15-04, L15-05, L15-06 | `parity/**`, `scripts/parity/**`, `PORT-DECISIONS.md` | — |
| **W1-util** | L1-04, L1-09 | `src/util.rs` | — |
| **W1-profiles** | L2-05, L2-06, L2-07, L2-10 | `src/home.rs`, `src/profile_lifecycle.rs` (new) | util |
| **W1-persist-schema** | L3-01, L3-02, L3-03, L3-04, L3-05 | `src/persistence.rs` | — |
| **W1-provider-modes** | L4-03, L4-08, L4-10, L4-11 | `src/provider/{api_mode,anthropic,gemini,ollama,bedrock,vertex}.rs` | — |
| **W1-provider-auth** | L4-06, L4-07 | `src/provider/auth.rs` | — |
| **W1-tool-exec** | L5-04, L5-05 | `src/tools.rs`, `src/agent.rs` (executor + approval call sites) | approvals |
| **W1-session-rules** | L5-09 | `src/session_rules.rs` (new) | persistence |
| **W1-gateway-core** | L9-01, L9-02, L9-03, L9-04 | `src/gateway.rs` | usage/title (done) |
| **W1-plugin-life** | L10-01, L10-03 | `src/plugins.rs` | — |
| **W2-tools-fs** | L6-03, L6-16 | `src/tools/filesystem.rs`, `src/tools/project.rs` | tool-exec |
| **W2-tools-shell** | L6-04 | `src/tools/process.rs` | tool-exec |
| **W2-tools-web** | L6-05, L6-13 | `src/tools/web.rs`, `src/tools/a2a.rs` | tool-exec, tls |
| **W2-tools-browser** | L6-06, L6-14 | `src/tools/browser.rs`, `src/tools/desktop_bridge.rs` | browser |
| **W2-tools-code** | L6-07 | `src/tools/code_execution.rs` | tool-exec |
| **W2-tools-mem** | L6-08, L6-09 | `src/tools/memory.rs`, `src/tools/skills.rs` | tool-exec |
| **W2-tools-kanban** | L6-10, L6-11 | `src/tools/kanban.rs`, `src/tools/delegate.rs` | tool-exec |
| **W2-tools-msg** | L6-12, L6-15 | `src/tools/discord.rs`, `src/tools/media.rs` | platforms, media |
| **W2-terminal** | L7-03, L7-04, L7-05, L7-07, L7-08, L7-09 | `src/terminal/**` | — |
| **W2-cron** | L8-01, L8-09 | `src/cron.rs`, `src/cron/**` | — |
| **W2-gateway-surfaces** | L9-05, L9-08, L9-09, L9-11, L9-12 | `src/gateway.rs` (surfaces module) | gateway-core |
| **W2-platforms** | L9-07 | `src/platforms/{telegram,slack,whatsapp,signal,matrix,webhook}.rs` | — |
| **W2-media** | L13-01, L13-02, L13-03, L13-04, L13-05 | `src/media.rs`, `src/speech.rs` | tls |
| **W2-cli-core** | L11-01, L11-03, L11-09, L11-10 | `src/cli.rs`, `src/cli/**` | — |
| **W2-cli-cmds** | L11-02, L11-05, L11-06, L11-07, L11-08 | `src/cli/{repl,setup,doctor,update,pm}.rs` | cli-core |
| **W3-desktop** | L12-04, L12-05, L12-06, L12-07 | `src/desktop.rs` (new), `src/web_server.rs` | web, tls |
| **W3-kernel-extras** | L5-11, L5-12, L5-13, L5-14 | `src/goal.rs`, `src/moa.rs`, `src/agent.rs` (overrides) | — |
| **W3-skills-memory** | L10-05, L10-06, L10-07, L10-08 | `src/skills_hub.rs`, `src/memory_providers.rs` (new) | plugin-life |
| **W3-plugins-contrib** | L10-02, L10-04, L4-16 | `src/plugins.rs` (contributions), `src/provider/plugin.rs` | plugin-life |
| **W3-sweep** | L6-17, L6-18, L4-12 | `src/tools.rs` (catalogue sweep), `src/provider/catalog.rs` | all W2 tools |

Out of scope, recorded rather than attempted: **L14-04** (Windows packaging — no runner here),
**L14-05** (image build — no container runtime; Dockerfile stays unverified).

## Rules every lane gets in its brief

1. Build **only** through `scripts/parity/cargo-slot.sh -- cargo …`; no lane-owned `CARGO_TARGET_DIR`.
2. Never run a bare `cargo test --all-targets`; the integrator gates centrally.
3. Touch only the owned files; anything else → BLOCKED, not an edit.
4. Report per item `closed|partial` **with the missing piece named**.
5. `--wait` on the gate; never invent a second gate.
