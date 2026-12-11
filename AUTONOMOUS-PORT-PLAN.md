# Hermes Agent native Rust port — autonomous execution plan

## Target

The target is the latest pinned upstream release at the time of the current wave. The current live tag is `v1.0.2`, commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. The v1.0.0 reference remains preserved at `hermes-agent-upstream/`; the v1.0.2 reference is `hermes-agent-upstream-v1.0.2/` and is read-only.

A later upstream release creates a successor target and does not silently alter this candidate.

## Operating rules

- Hermes/Oro owns pins, scope, evidence, acceptance, and owner-facing reporting.
- Codex CLI workers implement bounded lanes in isolated worktrees.
- Workers return candidates only; no worker accepts its own code.
- Every lane tracks `SOURCE_PRESENT`, `WIRED`, `EXECUTED`, and `VERIFIED` separately.
- No deployment, publication, external push, credential change, messaging effect, production mutation, or irreversible operation is in scope.
- A Python compatibility bridge may be used as migration scaffolding, but the final candidate must run natively in Rust.

## Wave order

1. Rebaseline the source inventory and gateway/desktop wire contract against v1.0.2.
2. Establish shared Rust foundation, async runtime, error/identity/config contracts, and fixture harness.
3. Port profile, persistence, session, event, resume, and migration semantics.
4. Implement the canonical gateway vertical slice: ticket, WebSocket, JSON-RPC, ready, profile list, session create/resume, prompt streaming.
5. Integrate provider/runtime execution and prove the official desktop user path.
6. Port tools, approvals, MCP, plugins, and tool-result streaming.
7. Port skills, memory, cron/background jobs, delegation, and recovery.
8. Port platform adapters, ACP/TUI/web contracts, full CLI, setup, update, import/export, and packaging.
9. Run merged-tree differential verification, cross-platform gates, performance measurements, and independent review.

## Acceptance bar

No 100% claim until the v1.0.2 manifest has no required `UNIMPLEMENTED` entries, every required user path has an executable witness, raw upstream/Rust behavior is differentially checked, negative controls prove the gates can fail, the merged candidate passes deterministic gates, and an independent read-only verifier confirms the exact candidate.

Acceptance remains separate from deployment or publication authority.

## Current checkpoint

- Bounded CLI slice checkpoint: `4dd4dffea1128e0a57ee5ca451219c17aa5936d6`.
- This checkpoint is not parity-complete and is not accepted as a full port.
- The v1.0.2 source refresh is being prepared before the next implementation lane.
