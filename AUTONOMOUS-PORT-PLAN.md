# Hermes Agent native Rust port — full v1.0.3 execution plan

> **Historical:** this plan predates D8. The active oracle is v1.0.4 (`parity/UPSTREAM-PIN.json`); see `PORT-CHECKLIST.md` for current work.

## Scope correction

The earlier records described a bounded six-item slice and treated v1.0.2 as the active oracle. That is superseded. The active request is the **entire Hermes Agent**, pinned to upstream **v1.0.3**, not a partial CLI, gateway, or runtime slice.

The bounded Rust branches and worktrees remain historical candidates only. They are not merged, accepted, or evidence of full parity. A later upstream release creates a successor target and does not silently alter this pin.

## Pinned target

- Release tag: `v1.0.3`
- Tag object: `be3ead9c1f29aa2236dfcc5f46f33122f15cb95a`
- Resolved commit: `0d1146454c1f98757ec420f14ab480c29dc8367e`
- Resolved tree: `e457870982bb1b3092ad159e3d94a2a58d070a46`
- Read-only oracle: `hermes-agent-upstream-v1.0.3/`
- Candidate pin: `candidate-pins/hermes-rust-full-v1.0.3-scope-20261212.json`
- Candidate pin digest: `sha256:c39fab8a32d273dab1ff821c529b8ff8eaf5889b747344d40ce1b8f4c13ff94c`

The pinned v1.0.3 checkout contains 31,253 tracked files: 13,835 Python files, 7,501 TypeScript/JavaScript files, 13 Rust files, 10,090 top-level test files, and 71 JavaScript test files. The largest executable families are `apps/`, `hermes_cli/`, `agent/`, `plugins/`, `gateway/`, `skills/`, `web/`, `tools/`, `persistence/`, `tui_gateway/`, `cron/`, `ui-tui/`, `terminal_backends/`, `speech/`, `acp_adapter/`, and `bots/`.

## Port contract

The Rust candidate must reproduce the pinned release's user-visible behavior across the complete supported product: CLI and setup/update/doctor/packaging; agent turns, providers, context, approvals, and recovery; profiles, configuration, persistence, sessions, memory, and skills; tools, toolsets, MCP, plugins, delegation, and background jobs; gateway and platform adapters; TUI, ACP, web, and desktop integration; terminal backends; tests, fixtures, documentation, licensing, and release artifacts required for the Rust distribution.

Rust changes the implementation language, not the product contract. No silent feature removal, generic fallback, fabricated success, or redesign is allowed. A compatibility bridge may be used as temporary migration scaffolding, but the final candidate must execute natively in Rust and every bridge must have a removal gate.

## Operating rules

- Hermes/Oro owns the target pin, scope, evidence, acceptance, and owner-facing report.
- Implementation lanes may use isolated worktrees, but workers return candidates only; no worker accepts its own code.
- Every surface tracks `SOURCE_PRESENT`, `WIRED`, `EXECUTED`, and `VERIFIED` separately.
- Catalogs, schemas, compiling handlers, source presence, process status, and worker reports are not execution evidence.
- Parent gates run on the merged exact candidate; material edits create successor pins and invalidate downstream evidence.
- Deployment, publication, external push, credentials, messaging effects, billing, DNS, production mutation, and irreversible operations are outside this candidate.

## Wave order

0. Freeze the v1.0.3 oracle, extract the complete source/runtime inventory, capture CLI/protocol/persistence baselines, and preserve the untouched Rust baseline.
1. Establish the shared native Rust foundation: workspace layout, async/runtime boundaries, error model, identity/profile scope, configuration, logging, packaging, and fixture harness.
2. Port persistence and durable state: sessions, messages, events, migrations, resume/replay, retention, recovery, and profile isolation.
3. Port the agent kernel: turn lifecycle, context/compression, provider registry, streaming, tool calls, approvals, interruption, cancellation, and failure semantics.
4. Port the complete tools/toolsets surface, terminal backends, filesystem/web/media/process capabilities, MCP, plugins, and explicit refusal paths for anything not yet wired.
5. Port skills, memory, onboarding, cron/background jobs, delegation/subagents, scheduling, and cross-session continuity.
6. Port the gateway lifecycle and wire contract: discovery/bootstrap, tickets, WebSocket, JSON-RPC, readiness, profile/session routing, streaming, reconnect/replay, and negative authorization cases.
7. Port every supported platform adapter and bot route, preserving platform-specific schemas, delivery, retries, permissions, and isolation.
8. Port TUI, ACP, web dashboard, desktop, mobile/voice integration points, and official-client user paths.
9. Port setup/update/doctor/import/export, runtime environments, installers, documentation, licenses, release packaging, and cross-platform behavior.
10. Run merged-tree differential verification against raw v1.0.3 captures, negative controls, full tests, packaged-runtime probes, performance measurements, and the required independent read-only review.

## Per-surface completion contract

Each inventory row needs all of the following before it can close:

1. exact upstream source and contract evidence;
2. a native Rust implementation;
3. a production registration/factory and real call path;
4. deterministic unit/integration tests plus a real disposable user-path witness;
5. upstream-vs-Rust differential evidence, including errors and defaults;
6. a negative control proving the gate rejects a mutated candidate;
7. parent-owned verification on the merged candidate.

Unsupported work remains explicitly `UNIMPLEMENTED`/`TOOL_NOT_PORTED` and fails the full-port acceptance bar. It is never counted as parity.

## Parent baseline

The untouched candidate base is `9ae5fe6d2d78cf816df277f0f6d58a00dd7e6e50` (tree `bb1a02d3b0e4128804ddbe9a0e3d6a9a85c12626`). Two isolated baseline runs passed: `cargo fmt --all -- --check`, offline locked `cargo check --all-targets`, offline locked `cargo test --all-targets --no-fail-fast` (5 passed, 0 failed, 0 ignored across 3 test targets), and strict offline locked Clippy. Logs are under `/home/vibegonex/.hermes/profiles/murphy/cache/scratch/hermes-rust-baseline-v1.0.3/`.

## Acceptance bar

No full-port claim or Hermes acceptance until the v1.0.3 manifest has no required `UNIMPLEMENTED` entries, every required surface has an executable user-path witness, raw upstream/Rust behavior is differentially checked, negative controls prove the gates can fail, the exact merged candidate passes deterministic gates, and the required independent read-only verifier confirms that exact candidate. Acceptance remains separate from deployment or publication authority.
