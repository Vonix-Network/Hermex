# Hermes Agent Rust Port Status

Status is intentionally bounded: this is an executable candidate, not a parity claim.

## Pinned identity

- Candidate base: `b8f485f2fad7ad832b5c08ee134afe1132032069`
- Upstream oracle: `hermes-agent-upstream/` at `2e0157dd930767521e3f9ed1a7f61a7b59a0576d` (`v1.0.0`)
- Rust Anything reference: `_reference/rust-anything/` at `43c0a4c4f9398091feb05762e6a51acc02fb65d8`
- Upstream snapshot and Rust Anything snapshot are read-only.

## Release inventory (source evidence, not completion)

The pinned upstream contains 30,844 files in the checked-out snapshot. The principal executable
areas below were inventoried from the filesystem and source entry points; README counts are not used.

| Surface | Exact upstream evidence | Candidate state | Gate / blocker |
|---|---|---|---|
| CLI/front door | `hermes_cli/main.py`, `run_agent.py`, `python3 -m hermes_cli.main --help` | WIRED: bounded Rust front door | Exact help capture and candidate smoke test |
| Home/profile selection | `hermes_constants.py`, `hermes_cli/main.py::_apply_profile_override`, `hermes_cli/profiles.py` | WIRED: named/default profile isolation | Temp-home negative-control integration tests |
| Config | `hermes_cli/config.py`, `config_defaults.py`, `config_backend.py` | WIRED: YAML merge/get/set/unset/path, atomic writes | Round-trip and malformed-config tests |
| Persistence | `persistence_assembly.py`, `persistence/sqlite/` | WIRED: bounded SQLite session/message store | Session isolation and reopen tests; full schema deferred |
| Agent/provider route | `run_agent.py`, `agent/conversation_loop.py`, `providers/base.py`, `providers/__init__.py` | WIRED: local `mock` plus loopback-only OpenAI-compatible route; unsupported routes fail closed | Deterministic chat and HTTP parser fixtures; socket round trip blocked by sandbox |
| Tools/toolsets | `tools/`, `agent/tool_executor.py`, `tools/schemas.py` | SOURCE_PRESENT: no candidate tool execution yet | Requires tool registry and recorded tool-call cases |
| Gateway/adapters | `gateway/`, `gateway/platforms/`, `bots/` | SOURCE_PRESENT: no candidate server/adapters | Local protocol capture first; no live messaging effects |
| Skills/memory/cron | `skills/`, `agent/memory_*`, `cron/` | SOURCE_PRESENT: no candidate implementation | Profile-scoped stores and scheduler contracts |
| Delegation/MCP/plugins | `agent/subagents/`, `mcp/`, `plugins/`, `providers/` | SOURCE_PRESENT: no candidate implementation | Plugin/MCP protocol inventory and safe fixtures |
| TUI/ACP/desktop/web | `tui_gateway/`, `acp_adapter/`, `ui-tui/`, `apps/desktop/`, `web/` | SOURCE_PRESENT: no candidate implementation | Separate protocol and platform gates |
| Setup/update/doctor/packaging | `hermes_cli/subcommands/`, `pm/`, `scripts/`, `pyproject.toml`, `package.json` | WIRED: bounded doctor/status; other paths explicit error | Platform-specific release tests |

## Current bounded slice

Catalog items: 6. Source-present: 6. Wired: 6. Executable: 6. Candidate execution checks: 6/6.
Upstream parity verified: 0/6; the exact captures exercise the paths but do not establish full
behavioral parity. The six items are front door, home/profile, config, persistence, provider route,
and agent chat. The local `mock` provider is a test-safe seam; it is not upstream provider parity.

## Evidence log

- `python3 -m hermes_cli.main --help` in an isolated `HERMES_HOME` exited 0; capture included the
  upstream `hermes` parser, global flags, and command list. The isolated process created only its
  own temporary home.
- Candidate build/test gates passed offline: `cargo fmt --all -- --check` (0), `CARGO_BUILD_JOBS=1
  cargo check --all-targets --offline --locked` (0), `CARGO_BUILD_JOBS=1 cargo test --all-targets
  --offline --locked` (0; 2 unit tests and 3 integration tests), and `CARGO_BUILD_JOBS=1 cargo clippy --all-targets
  --all-features --offline --locked -- -D warnings` (0).
- `cargo run --offline -- --help` exited 0; the candidate help artifact stdout SHA-256 is
  `b8bf9440cee3093eb61521de453efb8f6e238384631c5cedd0adc48494967b45` (Cargo's build status is
  emitted on stderr, so the direct binary capture is the stable help artifact).
- Final disposable fixture artifact: `/tmp/hermes-rs-evidence-final.3rqoic/`. Candidate front door
  `--help` exited 0 (stdout SHA-256
  `b8bf9440cee3093eb61521de453efb8f6e238384631c5cedd0adc48494967b45`). Candidate config path,
  profile creation, dotted config write/read, local mock chat, session listing, profile listing, and
  doctor all exited 0. The negative provider control exited 1 with a fail-closed unsupported-provider
  error (stderr SHA-256 `5702936064a9f806390c404859f0674155cdb2afc15dc6dde606218851d31919`).
  The fixture created only `profiles/alpha/config.yaml` mode 0600 and `profiles/alpha/state.db`
  mode 0600 under the disposable home.
- Oracle/candidate normalized `config path` output was identical (`<HOME>/config.yaml`), while the
  full upstream `--help` capture exited 0 with stdout SHA-256
  `91e4bc6a38369d1b8271ee5fe07b243a6514dc1ab23c3d3140c9d5319ba5b9e7`; candidate help is not
  claimed byte-identical and remains a bounded subset.
- A real localhost socket integration test was attempted with `TcpListener::bind("127.0.0.1:0")`
  and exited 1 with `EPERM` / `Operation not permitted` from the execution sandbox before the
  candidate provider ran. Deterministic URL and HTTP-response parser tests pass; the wire round trip
  is therefore not marked executed or verified.
- `cargo run --offline -- --help` and `cargo test --offline --test cli_help` in the pinned Rust
  Anything tree were blocked before compilation because the local index lacks locked `ignore 0.4.35`.
- `cargo run -- --help` was retried and was blocked by DNS resolution for `index.crates.io`.
  Rust Anything source was still inspected for its actual `app record`, `app front-door`, `app
  replay`, `app lift`, `diff`, and `gate` flow and its CLI-help tests.

## Next bounded slice

Re-run the loopback HTTP wire fixture in an environment permitting disposable localhost binds, then
record the provider request/response against the upstream custom-provider path and add agent
request/response wire captures plus tool-call negative controls. Gateway protocol work remains
deferred until the core session lease and profile scope are measured.

## Unsupported / deferred

Everything outside the current six-item slice is intentionally non-executable. No network provider,
credential handling, messaging, deployment, publication, or production mutation is enabled. This is
the exact reason the candidate is not reported as parity-complete.

## Commands

```sh
cargo fmt --all -- --check
cargo test --all-targets --offline
cargo clippy --all-targets --all-features --offline -- -D warnings
cargo run --offline -- --help
```

The first command that cannot resolve the local cache should be reported with its exact exit code;
network access is not assumed.
