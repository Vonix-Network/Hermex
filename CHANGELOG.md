# Changelog

## Unreleased
- Added candidate-only `setup --non-interactive`, `update --check/--plan`, `doctor`, and
  `pm` preflight wiring. Reports are local, deterministic, redacted, and profile-scoped;
  interactive setup, live updates, package installation, and bundle staging fail closed.

- Corrected the migration scope to the entire Hermes Agent v1.0.3 release, pinned to upstream
  commit `0d1146454c1f98757ec420f14ab480c29dc8367e` and tree
  `e457870982bb1b3092ad159e3d94a2a58d070a46`.
- Added the full-port candidate pin, v1.0.3 source inventory, complete-surface wave plan, and
  explicit non-acceptance state for the historical bounded Rust slice.
- Preserved the untouched Rust baseline evidence: two deterministic offline locked gate runs,
  each with 5 tests passed, 0 failed, and 0 ignored.

## Historical bounded slice

- Established a clean-room Rust workspace and durable migration ledger for the earlier pinned
  Hermes Agent candidate.
- Added a profile-scoped CLI/config/persistence boundary, a deterministic local provider seam, and
  explicit fail-closed errors for unsupported provider routes.
- Added a loopback-only OpenAI-compatible provider route with bounded HTTP/JSON parsing and parser
  tests; non-loopback and HTTPS endpoints are refused.
