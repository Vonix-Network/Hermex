# Changelog

## Unreleased

- Added a candidate-only native Rust `gateway` module using the pinned Hermes Agent v1.0.2
  oracle contracts at commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
- Added bounded `/api/ws` WebSocket serving with `gateway.ready`, `runtime.describe`,
  `client.hello`, profiles, in-memory sessions, replay, and prompt admission receipts.
- Added one-use, expiry-bound, instance/profile/purpose-bound tickets and exact
  `hermes-gateway-v1` subprotocol validation. Query-string tickets are rejected.
- Prompt admission emits receipt and failure lifecycle events with
  `provider_unavailable`; it does not fabricate provider output, tools, approvals, MCP, or
  durable storage.
- Added the explicit `hermes gateway --bind HOST:PORT` CLI entrypoint and loopback/contract tests.
