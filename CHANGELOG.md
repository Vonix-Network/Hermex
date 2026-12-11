# Changelog

## Unreleased

- Established a clean-room Rust workspace and durable migration ledger for the pinned Hermes Agent
  v1.0.0 port candidate.
- Added a profile-scoped CLI/config/persistence boundary, a deterministic local provider seam, and
  explicit fail-closed errors for unsupported provider routes.
- Added a loopback-only OpenAI-compatible provider route with bounded HTTP/JSON parsing and parser
  tests; non-loopback and HTTPS endpoints are refused.
