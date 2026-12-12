# Hermes Agent Rust Gateway Candidate Status

This worktree is a candidate-only successor repair targeting the pinned Hermes v1.0.2 oracle. It
is not accepted upstream parity, an official desktop backend, or a deployment artifact.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/omp-integration-runtime`
- Integration base commit: `f34f23a4ea4fbd358c3c4d01fa57e8c01f858151`
- Combined candidates: agent tool loop `6ad94f3636b746b2c3cf11a1b563995450ceb4a8`,
  durable gateway controls `7fd9fbda4b213245d50dd12f70d9994230fcd84b`
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle tag/commit: `v1.0.2` / `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Combined integration state

This worktree is the exact successor of the agent tool-loop candidate and the durable gateway
controls candidate on the runtime-wiring base. The candidates touch disjoint source and test
files; only the `CHANGELOG.md` and `PORT_STATUS.md` entries overlapped and both were preserved.
No source behavior was rewritten during integration.

Fresh whole-tree gates on this combined tree pass: `cargo fmt --all -- --check`,
`cargo check --all-targets --offline --locked`,
`cargo test --all-targets --offline --locked --no-fail-fast` (141 passed, 1 ignored),
and `cargo clippy --all-targets --all-features --offline --locked -- -D warnings`.
An isolated `HERMES_HOME` user-path smoke covered mock chat, `chat --tools` through a loopback
provider, `tools call`, the gateway loopback server-request push/answer fixture, MCP status,
plugin inspect, sessions list, and doctor. This remains a candidate-only source integration; no
release, deployment, publication, push, or production effect was performed.

## Candidate boundary

| Surface | Candidate state | Evidence boundary |
|---|---|---|
| JSON-RPC models, dispatch, replay | wired; focused unit regressions pass | in-memory only; `UPSTREAM_PARITY=false` |
| Unix control bootstrap | wired; private-root and inode checks added | AF_UNIX listener execution unavailable in this sandbox |
| Loopback WebSocket | wired; handshake deadline and 64-connection ceiling added | fresh parent full-test and direct integration runs passed; AF_UNIX remains unavailable |
| CLI/profile/config path | wired; selected home is ensured before command use | Unix adversarial symlink tests pass; Windows ACL/reparse behavior not executed |
| Provider text/streaming execution | wired for deterministic mock and loopback OpenAI-compatible fixtures | no live network provider or credential path |
| Bounded agent tool-call loop | wired for the six dispatchable `port_probe_*` tools only | catalogued oracle tools remain fail-closed `not_implemented`; no upstream tool parity |
| Durable persistence | wired; schema v3 stores assistant tool calls plus paired tool results | v1/v2 migration tests pass; no oracle byte-for-byte schema parity claim |
| Server-request/control push and replay | bounded in-memory approval/clarify/sudo/secret producer; loopback fixtures pass | no provider/tool trigger, vault prompt, persistence, or multi-actor policy |
| Provider/tool-triggered approvals, live MCP execution, live plugin execution | unsupported | control state machine has no provider/tool producer; MCP/plugin manifests are declarative and disabled by default |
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

## Bounded tool-call loop

`Agent::chat_with_tools_options` (and `hermes chat --tools`) is the only agent-facing production
path that executes tools. It sends explicit `tools` definitions for the six `port_probe_*` handlers,
accepts at most four calls per response and eight calls per turn by default, clamps every dispatch
to the tool runtime's timeout, and stops on cancellation without a follow-up provider request. Each
accepted round persists exactly one assistant tool-call row and one paired `tool` row per call in a
single SQLite transaction before the next provider call. Unknown, catalogued-only, malformed,
oversized, and out-of-scope calls are recorded as bounded tool errors and never reach a handler.

The text `chat` path refuses a provider response that contains tool calls. The mock provider remains
text-only. This is not upstream tool parity: the 85 catalogued oracle tools remain non-dispatchable,
and MCP/plugin execution is not implemented.

## Unsupported or unavailable behavior

Live network providers and credentials, the 85 catalogued oracle tool handlers,
provider/tool-triggered approvals, vault and multi-actor approval policy, live MCP/plugin
execution, desktop completion, public binds, Windows named pipes, and external
service/deployment behavior remain outside this candidate. AF_UNIX listener/control bootstrap was
unavailable in the managed sandbox; the loopback integration executed and passed in the fresh parent
run. Ignored tests are unavailable, not passed.

`UPSTREAM_PARITY=false`, `OFFICIAL_DESKTOP=false`, and `EFFECTS=NOT_PERFORMED` are intentional.
