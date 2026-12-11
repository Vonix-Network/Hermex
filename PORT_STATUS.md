# Hermes Agent Rust Gateway Foundation Status

This worktree is a bounded candidate implementation. It does not claim desktop compatibility,
full parity, or acceptance.

## Pinned identity

- Worktree: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/gateway-foundation`
- Branch: `port/gateway-foundation`
- Candidate base: `9ae5fe6d2d78cf816df277f0f6d58a00dd7e6e50`
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle commit: `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Gateway inventory

| Surface | Oracle source witnesses | SOURCE_PRESENT | WIRED | EXECUTED | VERIFIED | UPSTREAM_PARITY |
|---|---|---:|---:|---:|---:|---:|
| JSON-RPC and canonical contracts | `tui_gateway/contracts/base.py`, `canonical.py`, `canonical_sessions.py`, `canonical_hello.py`, `events.py` | TRUE | TRUE | TRUE | TRUE (candidate tests) | FALSE |
| Ticket and WebSocket boundary | `gateway/runtime_bootstrap.py`, `tui_gateway/ws.py`, `hermes_cli/web_server_boundary.py` | TRUE | TRUE | TRUE | TRUE (candidate tests) | FALSE |
| In-memory session admission | `canonical_sessions.py`, `tests/gateway/test_normal_runtime_boot.py` | TRUE | TRUE | TRUE | TRUE (candidate tests) | FALSE |
| Provider execution/tools/approvals/MCP/storage | corresponding oracle registries and runtime modules | TRUE | FALSE | FALSE | FALSE | FALSE |
| Existing CLI/config/provider behavior | existing candidate Rust modules; oracle CLI witnesses | TRUE | TRUE | TRUE | TRUE (existing tests) | FALSE |

## Implemented candidate boundary

The server binds only to the caller-supplied address, serves only `/api/ws`, requires the exact
base and ticket WebSocket subprotocols, sends `gateway.ready` first, and rejects query-string
tickets. Tickets are cryptographically generated, one-use, expiry-bound, and bound to instance,
profile, and purpose.

The runtime implements deterministic in-memory `profiles.list`, `session.create`,
`session.resume`, `session.list`, `session.events.since`, and `prompt.submit`. Prompt admission
stores the user message, returns a receipt with `provider_unavailable`, and emits `message.start`,
`error`, and error-status `message.complete` events with empty text. No provider or assistant
response is generated.

The bounded CLI entrypoint is `hermes gateway --bind HOST:PORT`; `--issue-ticket` prints one
ticket to stdout for a local client. It does not auto-start a daemon or modify services.

## Verification evidence

- `cargo fmt --all -- --check` — passed.
- `cargo test --offline --locked --all-targets` — passed: 7 library unit tests, 4 CLI
  integration tests, and 1 real loopback WebSocket integration test.
- `cargo clippy --offline --locked --all-targets --all-features -- -D warnings` — passed.
- The loopback test exercised query-ticket rejection, exact subprotocol selection, first
  `gateway.ready`, runtime description, parse error `-32700`, unknown method `-32601`, canonical
  admission/replay, and the no-fabricated-provider-output assertion.

## Explicitly unsupported

Provider execution, assistant generation, approvals, tools/toolsets, MCP, plugins, durable
session storage, desktop completion, deployment, publication, and service changes remain outside
this candidate slice. `5001 storage_unavailable` is reserved for unavailable internal state; the
candidate does not turn in-memory state into durable storage.
