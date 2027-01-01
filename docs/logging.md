# Structured logging and diagnostics

Hermex writes one structured log stream per profile profile home: `logs/hermex.log`
on both Windows (`%USERPROFILE%\.hermex\logs\hermex.log` or `%HERMEX_HOME%\logs\hermex.log`)
and Linux/macOS (`~/.hermex/logs/hermex.log`). No terminal or extra setup is needed: the
defaults work out of the box.

## Record format

Every record has a timestamp, level, component (module), message and any correlation ids:

```json
{"ts":"2026-12-31T18:00:00.000Z","level":"INFO","component":"provider","msg":"provider response","session_id":"sha256:...","request_id":"a1b2c3d4e5f6","provider":"openai","model":"gpt-5.6-luna","duration_ms":812}
```

`logging.format: human` switches to a readable single-line mode with the same fields:

```
2026-12-31T18:00:00.000Z INFO provider [session=sha256:... ] [req=a1b2c3d4e5f6] [provider=openai]: provider response model=gpt-5.6-luna duration_ms=812
```

Correlation ids:

- `session_id` — durable session id, **hashed** (`sha256:<12 hex>`) by default; truncated only
  with `logging.verbose: true`.
- `request_id` — random id minted for every web request, gateway RPC and agent turn; safe to show
  verbatim so one run can be followed across web, gateway, agent and desktop logs.
- `provider` — provider name (never a key/URL with credentials).
- `tool_call_id` — provider tool-call id, hashed by default (or truncated with `verbose`).

## Components

| component | writer |
| --- | --- |
| `cli` | CLI command start/finish, diagnostics export |
| `web` | web server requests (method, path, status, duration_ms, profile) |
| `gateway` | gateway JSON-RPC requests (method, status, duration_ms, profile) |
| `provider` | provider model calls (model, finish_reason, token usage, duration_ms) |
| `tools` | tool calls (tool, status, duration_ms) |
| `frontend` | renderer `error`, `unhandledrejection`, `console.error`, `slow-api`, bridge loads |
| `desktop` | Tauri shell/provider/watchdog/heartbeat-stall events |
| `panic` | panic payload, location and captured backtrace (written synchronously) |

## Configuration

`config.yaml` (`logging:` section; environment overrides in parentheses):

```yaml
logging:
  level: INFO          # DEBUG, INFO, WARNING, ERROR (HERMEX_LOG_LEVEL)
  format: json         # json (default) or human (HERMEX_LOG_FORMAT)
  path: ''             # optional absolute or profile-relative path (HERMEX_LOG_PATH)
  max_size_mb: 5       # rotate when the active file would exceed this
  backup_count: 5      # number of rotated files kept (0 = none)
  max_age_days: 7      # rotated files older than this are deleted
  max_total_mb: 25     # hard cap across active + rotated files; oldest are deleted first
  verbose: false       # opt-in verbose ids/content (HERMEX_LOG_VERBOSE); secrets stay redacted
  queue_capacity: 4096 # bounded writer queue (drops records when full)
```

Defaults are `INFO` + JSON at `<home>/logs/hermex.log`, 5 MB per file, 5 backups, 7 days,
25 MB total. A missing/invalid section falls back to defaults; a failed log setup never blocks a
command.

## Redaction (on by default)

- API keys, OAuth/Bearer/JWT/scheme tokens, `Authorization` headers, `Cookie`/`Set-Cookie`
  values, URL credentials, private keys and `key=value` secret assignments are replaced by
  `[REDACTED]`.
- Sensitive field names (`api_key`, `token`, `access_token`, `refresh_token`, `oauth_token`,
  `authorization`, `cookie`, `password`, `secret`, `client_secret`, `private_key`, …) are
  always `[REDACTED]`, even with `verbose: true`.
- Prompt/message content fields (`content`, `prompt`, `messages`, `text`, `body`, `arguments`,
  `*_content`) are replaced with `[REDACTED] (N chars)` unless `logging.verbose: true`.
- Session and tool-call ids are hashed by default; `verbose: true` truncates them instead.

## Bounded writer

Records are rendered and `try_send`ed to a bounded `sync_channel`; one background thread drains
batches to the rotating file. When the queue is full the record is dropped and a counter
(`log_dropped`) increments — a full disk or slow filesystem can never stall the renderer, web
server or gateway.

## Panic capture

`logging::init` installs a process panic hook. It writes the panic payload, source location and a
force-captured `std::backtrace::Backtrace` to the log **synchronously** (bypassing the queue)
before running the previous hook, so a crash record is on disk before the process exits.

## Diagnostics export (one click / one command)

- CLI: `hermex debug bundle [--out <zip>] [--json]`
- Web API: `POST /api/diagnostics/export` with optional `{"path": "...", "frontend_version": "..."}`
- Desktop bridge: `desktop.exportDiagnostics({ frontend_version })` → Tauri
  `hermes:diagnostics:export`

The bundle is a zip containing:

- `summary.json` — app/backend/frontend versions, release date, upstream commit, OS/arch, home
  path, logging summary, log file list, and a config summary with secrets stripped: configured
  provider names, custom endpoint names, MCP server names, top-level config keys, and only the
  active `provider`/`model` names.
- `logs/<file>.log` — recent lines (512 KiB per file, 1 MiB total) re-redacted before packing;
  prompt/message content is not included.
- `README.txt`.

`hermex logs` / `GET /api/logs` continues to return the profile session transcript for that CLI
command, while `GET /api/logs?lines=N` returns the recent structured log lines (re-redacted).

## Renderer forwarding

`desktop-bridge.js` already hooks `window.error`, `unhandledrejection`, `console.error` and
slow API calls; every reported error is sent over `hermes:log-error`, which the Tauri shell now
writes into the shared structured stream (component `frontend`) in addition to the legacy
`desktop-bridge.log`. Tauri native events (provider, backend, gateway, watchdog stalls and
reloads) go through the same logger under component `desktop`.
