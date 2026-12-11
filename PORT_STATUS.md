# Hermes Agent Rust Gateway Candidate Status

This worktree is a candidate-only successor repair targeting the pinned Hermes v1.0.2 oracle. It
is not accepted upstream parity, an official desktop backend, or a deployment artifact.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/gateway-foundation`
- Repair base commit: `007387470e3e2124b6127b2bd9cd68eac3571700`
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle tag/commit: `v1.0.2` / `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Candidate boundary

| Surface | Candidate state | Evidence boundary |
|---|---|---|
| JSON-RPC models, dispatch, replay | wired; focused unit regressions pass | in-memory only; `UPSTREAM_PARITY=false` |
| Unix control bootstrap | wired; private-root and inode checks added | AF_UNIX listener execution unavailable in this sandbox |
| Loopback WebSocket | wired; handshake deadline and 64-connection ceiling added | fresh parent full-test and direct integration runs passed; AF_UNIX remains unavailable |
| CLI/profile/config path | wired; selected home is ensured before command use | Unix adversarial symlink tests pass; Windows ACL/reparse behavior not executed |
| Provider execution, tools, approvals, MCP, durable persistence | unsupported | not wired or claimed |
| Windows named pipes and official desktop behavior | unsupported | no Windows compatibility claim |

The control socket, pointer, and readiness paths must be absolute and under the validated private
`ProfileHome` root. Every component from that trusted root to each publication parent is checked for
directory type, ownership, and private mode; publication/removal is bound to device/inode identity,
and final symlinks are rejected. The platform-limited residual is same-user replacement between
metadata checks and rename; no live AF_UNIX adversarial race execution was available here.

Runtime shutdown owns synchronous drop cleanup: tickets are revoked, child task sets are dropped or
aborted, and exact control records are removed even when the serving future is cancelled. WebSocket
handshakes are bounded to 10 seconds and 64 pending accepted connections; control accepts are capped
at 32. Permits release on every task exit, refusal, timeout, and error.

Only profile-scoped interactive tickets are minted because this candidate has no consumers for host
or non-interactive grants. The descriptor advertises only the implemented in-memory create fields;
provider, tool, API-key, and client-environment inputs are not advertised and sensitive create fields
are rejected before request-id state is frozen.

`client.hello.replay_epoch` is accepted and ignored as in the pinned oracle; per-session
`session_epochs` and watermarks remain authoritative. Implicit latest selection filters
authenticated owner first, maps the CLI family to both `cli` and `oneshot`, and uses a monotonic
creation sequence, including for `session-9`/`session-10` ordering.

## Unsupported or unavailable behavior

Provider execution, assistant generation, approvals, tools/toolsets, MCP, plugins, durable session
storage, restart persistence, desktop completion, public binds, Windows named pipes, and external
service/deployment behavior remain outside this candidate. AF_UNIX listener/control bootstrap was
unavailable in the managed sandbox; the loopback integration executed and passed in the fresh parent
run. Ignored tests are unavailable, not passed.

`UPSTREAM_PARITY=false`, `OFFICIAL_DESKTOP=false`, and `EFFECTS=NOT_PERFORMED` are intentional.
