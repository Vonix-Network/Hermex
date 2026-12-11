# Hermes Agent Rust Gateway Foundation Status

This worktree is a candidate successor repair. It is not accepted parity, an official desktop
backend, or a deployment artifact.

## Pinned identity

- Worktree: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/gateway-foundation`
- Branch: `port/gateway-foundation`
- Parent candidate: `3450109575b2eae6997cbc63a79c5f6c2aa70517`
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle commit: `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Gateway inventory

| Surface | Oracle witnesses | WIRED | VERIFIED IN THIS CANDIDATE | UPSTREAM_PARITY |
|---|---|---:|---:|---:|
| Canonical JSON-RPC models and dispatch | `apps/shared/src/gateway-contract.openrpc.json`, `tui_gateway/contracts/canonical*.py` | TRUE | TRUE (inline/unit vectors) | FALSE |
| Unix control bootstrap | `gateway/control_socket.py`, `gateway/runtime_bootstrap.py`, `tests/gateway/test_normal_runtime_boot.py` | TRUE | helper/security vectors EXECUTED; AF_UNIX integration IGNORED because sandbox denies AF_UNIX | FALSE |
| Authenticated WebSocket boundary | `tui_gateway/ws.py`, `gateway/runtime_bootstrap.py` | TRUE | UNIT NEGATIVES; loopback integration blocked by sandbox | FALSE |
| In-memory authority and replay | `tui_gateway/contracts/canonical_sessions.py`, `canonical_hello.py` | TRUE | TRUE (unit tests) | FALSE |
| Provider execution, tools, approvals, MCP, persistence | oracle runtime registries | FALSE | FALSE | FALSE |
| Desktop/native behavior and Windows named pipes | oracle desktop/runtime paths | FALSE | FALSE; explicit unsupported boundary | FALSE |

## Implemented candidate boundary

`GatewayConfig` requires explicit control-socket, pointer, readiness, logical profile ID, and
profile-home paths. On Unix, runtime startup publishes a private newline-delimited control socket
plus atomically written discovery records, bounds control reads/writes at two seconds, tracks and
joins control/WS children, revokes tickets before shutdown, and removes only the exact files created
by that runtime instance. The control verbs are `identify`, `status`, and `session-ticket`; bootstrap
tickets expire after 30 seconds and are one-use. Identify and status are distinct envelopes.
The filesystem checks reject symlink components and verify the effective UID/private modes of the
owned subtree; this candidate does not claim adversarial race-safety because listener publication
cannot execute in the managed sandbox.

TCP is loopback-only. The WebSocket handshake requires exactly `hermes-gateway-v1` plus one
ticket subprotocol, redeems the ticket once, and binds the resulting subject/profile/capabilities
to the connection. Query credentials are rejected after percent-decoding. Session and prompt
operations enforce capabilities, subject ownership, attachment, quotas, and concurrency-safe
idempotency. Prompt admission remains explicitly non-durable and reports `provider_unavailable`
without fabricated assistant text.

`session.list` supports only the live in-memory scope in this wave; the canonical `stored` scope
returns a deterministic `unsupported` error because no durable store is present. `prompt.submit`
is a bounded, idempotent synthetic `provider_unavailable` backend only.

The canonical `ping` method returns `{ "pong": true }`; the liveness surface also implements
`gateway.ping`, `gateway.capabilities`, and `client.capabilities` with reduced capability flags.
Ready and runtime fields omit unresolved skin data, and `durable-admission-v1` is not advertised.
Notifications run through the ordinary dispatcher and suppress only the reply.

The CLI `--issue-ticket` flag is intentionally rejected because this candidate has no protected
credential handoff; it never prints or logs a bearer ticket. Windows named pipes, native provider
execution, approvals/tools/MCP, desktop behavior, and durable persistence remain explicit
unsupported boundaries.

## Verification evidence

The required locked commands are recorded in `MIGRATION_LEDGER.json`. Formatting, offline locked
checking, the full test command, and clippy pass in the latest parent run. The TCP loopback
integration test executed and passed. The actual Unix control-socket integration is separately
marked ignored/manual because this sandbox denies AF_UNIX listener creation; unit/helper and CLI
security tests execute without listener creation.

## Explicitly unsupported or unverified

Provider execution, assistant generation, approvals, tools/toolsets, MCP, plugins, durable
session storage, restart persistence, desktop completion, public binds, Windows named-pipe
compatibility, unresolved skin/profile metadata, and deployment/publication/service changes remain
outside this candidate.

`UPSTREAM_PARITY=false`, `OFFICIAL_DESKTOP=false`, and `EFFECTS=NOT_PERFORMED` remain intentional.
