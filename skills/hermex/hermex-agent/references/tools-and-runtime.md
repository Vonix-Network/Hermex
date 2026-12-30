# Hermex tools and runtime

Hermex uses one provider-agnostic agent/tool loop in Rust. Ordinary CLI `chat`/REPL sessions and
ordinary desktop/gateway sessions run the production tool runtime by default; the system prompt
describes the tool surface and skills index, and the provider receives OpenAI-style tool
definitions (or the Responses/Anthropic/Gemini equivalents, selected by API mode).

## Core tool families

- **Files/workspace:** `read_file`, `write_file`, `patch`, `apply_patch`, `search_files`,
  `list_dir` — atomic writes, workspace confinement, secret-like/unsafe-path refusals, bounded
  results. File tools resolve their workspace root from the session/production root; use an
  explicit absolute path or run from the intended workspace.
- **Terminal/process:** `terminal`, `process_manage` — bounded foreground commands, output/exit
  codes, background process registry where the runtime supports it (single-call CLI commands
  with no persistent owner fail closed). `execute_code` is exposed only for sessions that
  negotiate the `code_execution` capability (gateway) or where registered by the runtime.
- **Web:** `web_search`, `web_extract`, `web_fetch`, `web_crawl`, `jina_extract` — provider
  configuration from env/config; loopback fixtures supported in tests; failures are bounded.
- **Memory:** `memory` — add/replace/remove/search over the profile's `memories/MEMORY.md`
  (`target: "memory"`) and `USER.md` (`target: "user"`). Writes respect budgets, secret checks,
  and the `memory.write_approval` gate (stage/approve/reject via `/memory` or `hermex memory`).
- **Skills:** `skills_list`, `skill_view`, `skill_manage` — read the profile skills tree,
  progressively disclose references/templates/scripts, and create/patch/write files atomically.
  `skills.write_approval` stages pending writes for `/skills` review. The bundled skills tree is
  seeded into profiles without overwriting user edits; see `profiles-memory-skills.md`.
- **Scheduling/automation:** `cronjob_manage` (create/list/pause/resume/remove/run over
  `cron/jobs.json`), `delegate_task` (bounded child agent work with queued fan-out/keys/fail-fast),
  kanban tools (`kanban_*`), `project`, `session_search`, `todo_list`.
- **Browser/desktop/computer-use:** `browser_*` CDP helpers + real-profile discovery,
  desktop bridge tools, `computer_use` (reports prerequisites/permissions; desktop interaction
  stays background-first where supported), media/image/video tools, connectors/A2A/mobile tools.
- **Secure input/vault:** `request_secret`, `list_secrets`, `secure_input` helpers register only
  when the profile has the secure-input plugin/state; secret values are redacted from results and
  logs. `hermex vault` manages the local encrypted store; external secret-manager providers are
  configuration-dependent.
- **MCP and plugins:** Configured `mcp_servers` are enabled by default (`enabled: false` or
  `disabled: true` turns one off). The runtime reads the upstream config shape
  (`command`/`args`/`env`/`cwd`/`url`/`headers`/`timeout_seconds`/`tools.include`/`tools.exclude`),
  connects over stdio or Streamable HTTP, calls `initialize`, `notifications/initialized`, and
  `tools/list`, applies include/exclude filters, and registers tools as
  `mcp__<sanitized_server>__<sanitized_tool>` (64-char clamp with stable hash suffix). MCP tools
  register in `production_for_home` (CLI and gateway/desktop default sessions) and are preserved
  across builtin toolset selections; disable the server to remove them. Native plugin
  contributions add tools to the same registry; provider plugins can register credentialed
  provider routes. Plugin tools carry the contributor's ownership/scope and are unloaded cleanly.
  `GET /api/tools/toolsets` lists configurable builtins, the installed `secure_input` plugin row,
  and `mcp-<server>` rows with descriptions/tool lists; `PUT /api/tools/toolsets/{name}` toggles
  builtins via `platform_toolsets.cli`, `stt` via `stt.enabled`, MCP via
  `mcp_servers.<server>.enabled`, and `secure_input` via plugin config. Oracle references:
  `src/mcp_runtime.rs`, `src/toolset_catalog.rs`, `plugins/README.md`.

## Tool search and filtering

`tools.tool_search.enabled` defaults to `auto` (see `config_defaults.yaml`). Given a list of
deferrable tools, the runtime exposes bridge tools (`tool_search`, `tool_describe`, `tool_call`)
and keeps core tools visible; `listing`/`defer`/limits control the catalog. `-t/--toolsets` (and
`HERMEX_TOOLSETS` for the production runtime) filters the visible tool registry. Explicit gateway
capability sessions (`clarify`, `code_execution`) are least-privilege: only the negotiated tools
are exposed.

## Execution bounds and approvals

- `AgentToolOptions` bounds `max_rounds`, `max_calls`, `max_calls_per_round`, per-call timeout,
  and whole-turn deadline. Cancellation is cooperative; a cancelled turn never commits a
  fabricated assistant/tool result.
- Malformed/duplicate/oversized/unknown/unauthorized tool calls are refused before dispatch and
  paired with a bounded error result. Handler errors/panics are contained.
- Approval policy (`src/approval.rs`: yolo/ask/deny floors, deny globs, allowlist, threat patterns)
  and write-approval gates (`src/write_approval.rs`) can stage/deny sensitive operations. The
  `clarify` tool parks a gateway turn for a user answer only when an authenticated interactive
  host is attached; otherwise it reports the oracle's unavailable error.
- Results are size-capped and secret-redacted; file writes are atomic and confined; process
  output and provider error bodies are bounded.

## Runtime wiring

- CLI: `Agent::open` builds a profile-bound `ToolRuntime::production_for_home(home)`; the
  system prompt (`Agent::tool_system_prompt`) includes `SOUL.md`, memory blocks, the skills
  index (only when skills tools are exposed), tool guidance, and output rules.
- Dashboard/web `/api/chat`: `Agent::open` with the same system prompt and production tools;
  streaming SSE returns typed deltas/errors.
- Desktop gateway: `execute_gateway_turn_inner` builds the profile-bound production runtime for
  ordinary desktop/webapp/gui sessions (with the interactive host), or the least-privilege
  capability registry for explicit `clarify`/`code_execution` sessions. Provider requests carry
  the system prompt on every turn. Detached side agents carry the profile system prompt too.
- Provider modes: OpenAI Chat Completions (`system` message), OpenAI Responses (`instructions`),
  Anthropic Messages (top-level `system`), Gemini (`systemInstruction`), Ollama, Bedrock, Vertex,
  and Azure/Foundry adapters all receive the same system prompt slot; empty tools arrays are
  omitted for Deploy-compatible endpoints.

## Quick verification

```bash
hermex tools list --json
hermex tools call read_file '{"path":"README.md"}'
hermex profile show
hermex memory --help
hermex skills list
hermex doctor
```

Use `scripts/harness/agent_e2e.py` for live loopback witnesses (tool cases, profile prompt/memory/
skills, default production tools) and `tests/agent_tool_loop.rs`, `tests/tool_turn.rs`,
`tests/provider_runtime.rs`, `tests/gateway_provider_turn.rs` for focused runtime invariants.
