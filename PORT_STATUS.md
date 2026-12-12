# Hermes Agent Rust Gateway Candidate Status

This worktree is a candidate-only successor repair targeting the pinned Hermes v1.0.2 oracle. It
is not accepted upstream parity, an official desktop backend, or a deployment artifact.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/omp-full-port-wave2`
- Candidate commit: `4975cd49fdd34f1f610b543b9450f13637300747`
- Candidate tree: `ba8dc86cdf19ce884aebd4f93636a99cd539b618`
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle tag/commit: `v1.0.2` / `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Combined integration state

This worktree is the exact successor of the bounded tools-parity candidate with the
self-owned terminal/process runtime, bounded persisted local cron registry, clarify tool-layer
contract, and session-bound interactive tool-turn executor integrated. Existing provider,
gateway, MCP, plugin, controls, and CLI behavior is unchanged except for these local contracts
and their explicit execution boundaries.

Fresh whole-tree gates on commit `4975cd49fdd34f1f610b543b9450f13637300747` pass:
`cargo fmt --all -- --check`, `cargo check --all-targets --offline --locked`,
`cargo test --all-targets --offline --locked --no-fail-fast` (222 passed, 1 ignored),
`cargo clippy --all-targets --all-features --offline --locked -- -D warnings`, and
`cargo build --release --offline --locked`. The release `tests/tool_turn.rs` loopback smoke
(seven tests: provider tool-loop resumption, host binding, foreign/malformed answers,
timeout/close, cancellation withdrawal, display redaction, and no-host fail-closed) passed on
the same tree. No release, deployment, publication, push, or production effect was performed.

## Tools parity wave 1

The 85-entry pinned catalogue was classified by side effect and context. The bounded local
handlers now reachable on the real user path are `jina_extract`, `memory`, `patch`,
`process_manage`, `read_file`, `search_files`, `session_search`, `skill_manage`, `skill_view`,
`skills_list`, `todo_list`, `web_extract`, `web_search`, and `write_file`; `terminal` and its
self-owned background-process path, plus `cronjob_manage`, are now also user-path-integrated.
The other 69 entries remain `catalog_only`.

| Class | Count | Examples / reason |
|---|---|---|
| Pure local agent state | 1 | `todo_list` — implemented |
| Local filesystem or process | 7 | `read_file`, `write_file`, `patch`, `search_files`, `terminal`, `execute_code`, `process_manage` |
| Desktop/UI bridge | 12 | `set_theme`, `show_tip`, `read_terminal`, `close_terminal`, `gui_tour`, `focus_pane`, `computer_use`, previews |
| Credential or connection state | 2 | `manage_connections`, `manage_catalog` |
| Network or external service | 53 | A2A, browser, Discord, Kanban, mobile, web, vision/video/image, TTS |
| Session/memory/agent loop | 3 | `memory`, `session_search`, `delegate_task` |
| Onboarding/project/skills state | 5 | `setup_beat`, `desktop_project`, `skill_manage`, `skill_view`, `skills_list` |
| Scheduler | 1 | `cronjob_manage` |
| User interaction | 1 | `clarify` — tool layer plus opt-in session-bound interactive turn seam |

Desktop-only tools were excluded because their only offline-observable behavior is an
"unavailable in this host" error, not a successful handler. Filesystem and process tools were
excluded from this wave because their upstream contracts include broad path/approval and
process-lifecycle semantics outside the no-escape/no-spawn boundary. `skills_list` was excluded
because the oracle creates and scans multiple skill roots and plugin sources; porting it would
be a separate local-discovery subsystem, not a bounded utility.

## Clarify tool-layer contract and interactive turn seam

`src/clarify.rs` ports the pinned v1.0.2 `tools/clarify_tool.py` tool-local contract: the exact
model-facing schema; `q0`..`qN` normalization; 1-5 questions; 4 choices and 8000 characters per
choice; blank-choice and all-blank rejection; first-choice `(Recommended)` decoration and
case-insensitive stripping; multi-select only with choices; list and JSON-array-string answer
parsing; `answered` / `skipped` / `unanswered` statuses; `submitted` / `timed_out` / `cancelled` /
`undelivered` outcomes; `notice` passthrough; and fail-closed rejection of malformed or unknown
answers. The schema and result grammar are differentially checked against a fixture captured from
the pinned oracle; the test never imports the oracle.

`clarify` is opt-in, not part of the default production registry. `register_clarify_tool` adds
its exact definition, and only `ToolRuntime::dispatch_interactive` may run it; the synchronous
`ToolRuntime::dispatch` path still reports `not_implemented`/refuses it, so the 2 s default / 5 s
maximum deadline is never extended. An interactive tool without a host returns the oracle's
`Clarify tool is not available in this execution context.` error and never fabricates an answer.

`src/turns.rs` implements the bounded session-bound turn executor that was previously the missing
seam. A pending turn is bound to the authenticated profile, subject, session, control-binding
generation, session execution generation, and the control plane's opaque `srq-` request id. The
gateway exposes a host-only `tool_turn_handle()` (no JSON-RPC method) that mints an
`InteractiveToolHost` for one session. The handler parks its own dispatch worker on the pending
turn; the gateway event loop stays free. A response frame accepted by `ControlPlane::resolve_frame`
is copied into the matching pending turn under the same gateway-state lock, one-shot; foreign,
stale-generation, expired, malformed, and replayed answers fail closed. `session.close`, rebinding,
a viewer error, runtime shutdown, and a cooperative dispatch/agent cancel end pending turns without
an answer. A cooperative cancel also withdraws the displayed clarify control (best-effort and
idempotent), so a late answer cannot settle a turn whose cancelled tool result was already
persisted. Counts are bounded per session/global, and the wait deadlines match the control TTL.
`tests/tool_turn.rs` runs the real loopback gateway plus a loopback OpenAI-compatible provider
fixture, answers a parked `clarify` turn while proving a `ping` still succeeds, checks a two-call
round persists assistant-tool-call -> clarify result -> echo result -> assistant in order, covers a
provider-loop cancel with no follow-up request, and refuses host binding for a foreign subject or
missing/closed session. `tests/cli.rs` proves the ordinary `hermes chat --tools` path neither
advertises nor executes `clarify`. `tests/turns.rs` covers identity binding, one-shot settlement,
timeout/cancel, close/rebind, and pending limits.

Wave 6 confirms the remaining boundary is owner-facing, not a wiring detail: the gateway does not
execute provider turns. `session.submit` records a terminal `provider_unavailable` admission, and
`hermes chat --tools` uses a separate local persistence session with no gateway session identity.
`GatewayRuntime::tool_turn_handle()` is a host-only capability with no production caller, so no
authenticated gateway session currently reaches `clarify` through a real user path. Exposing it
honestly requires a gateway-owned provider/session turn runner that owns the provider route and
deadline, attaches this host for the authenticated session, and emits the normal gateway events;
until that runner exists, only an embedding host or the loopback tests can attach the host.
No RPC endpoint, public bind, or credential path was added.

Remaining deliberate limits: the control plane has no per-question `clarify.lock`, so timeout and
cancel return no partial locked answers (`{answers: {}, outcome}`); its server-side bounds
(512-byte choices, 4 KiB prompts, no duplicate choices) are stricter than the tool layer's oracle
bounds and a valid tool-layer prompt outside them fails before a control opens; production
`agent.redact.redact_approval_display(..., prose=True)` is not ported, so the gateway host supplies
the conservative `redact_display` (token-shape masking) and other surfaces must supply their own
`DisplayRedactor`. The tool-layer shaper echoes raw answers, but the dispatch result pipeline
still scrubs configured secrets and token shapes; control frames, views, and replay metadata
never carry answers. No provider default path registers `clarify`, and no
approval/interactive tool besides `clarify` is wired to this seam yet.

## Candidate boundary

| Surface | Candidate state | Evidence boundary |
|---|---|---|
| JSON-RPC models, dispatch, replay | wired; focused unit regressions pass | in-memory only; `UPSTREAM_PARITY=false` |
| Unix control bootstrap | wired; private-root and inode checks added | AF_UNIX listener execution unavailable in this sandbox |
| Loopback WebSocket | wired; handshake deadline and 64-connection ceiling added | fresh parent full-test and direct integration runs passed; AF_UNIX remains unavailable |
| CLI/profile/config path | wired; selected home is ensured before command use | Unix adversarial symlink tests pass; Windows ACL/reparse behavior not executed |
| Provider text/streaming execution | wired for deterministic mock and loopback OpenAI-compatible fixtures | no live network provider or credential path |
| Bounded agent/tool-call loop | wired for six `port_probe_*` witnesses plus the real `todo_list`
  and local file/process handlers; opt-in `clarify` runs through the interactive turn executor | every other catalogued oracle tool remains fail-closed `not_implemented` |
| Durable persistence | wired; schema v3 stores assistant tool calls plus paired tool results | v1/v2 migration tests pass; no oracle byte-for-byte schema parity claim |
| Server-request/control push, replay, and interactive tool turns | bounded in-memory approval/clarify/sudo/secret producer plus the host-side session-bound clarify turn; loopback fixtures pass | host-side clarify trigger only; no vault prompt, persistence, provider default path, or multi-actor policy |
| Provider/tool-triggered approvals (other than host-side clarify), live MCP execution, live plugin execution | unsupported | no approval-turn producer; MCP/plugin manifests are declarative and disabled by default |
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
path that executes tools. It sends explicit `tools` definitions for the six `port_probe_*` witnesses
and `todo_list`, accepts at most four calls per response and eight calls per turn by default, clamps
every dispatch to the tool runtime's timeout, and stops on cancellation without a follow-up provider
request. Each accepted round persists exactly one assistant tool-call row and one paired `tool` row
per call in a single SQLite transaction before the next provider call. Unknown, catalogued-only,
malformed, oversized, and out-of-scope calls are recorded as bounded tool errors and never reach a
handler.

`todo_list` is the first oracle-named handler on that path. Its schema and normalization rules were
differentially checked against fixtures captured from the pinned `tools/todo_tool.py` (dedupe,
order, caps, merge, parent repair, rollback); state lives in one in-memory store per `ToolRuntime`
and is never persisted or written to disk. Like the oracle's per-agent `TodoStore`, a new runtime
starts empty, so `hermes tools call todo_list` does not carry state between separate invocations.

The text `chat` path refuses a provider response that contains tool calls. The mock provider remains
text-only. This is not full upstream tool parity: every other catalogued oracle tool remains
non-dispatchable on this path (`clarify` is reachable only through the opt-in host-side
interactive turn seam), and MCP/plugin execution is not implemented.

## Self-owned process runtime

`terminal(background=true)` creates an opaque `proc_<16 hex>` record in a process-local registry
owned by the current `ToolRuntime`. The command runs through `/bin/sh -c` with a sanitized
allowlisted environment, private mode-0700 `HOME` and `TMPDIR`, absolute existing workdir, bounded
command/input/output, and piped stdin/stdout/stderr. `process_manage` supports `list`, `poll`,
`log`, `wait`, `kill`, `write`, `submit`, and `close` for records owned by that runtime. Foreign
or malformed IDs fail closed; arbitrary PIDs are never accepted. Finished records remain readable
for 30 minutes, the registry retains at most 64 records, and live children are terminated when
the owning runtime drops.

This is bounded process-local behavior, not full upstream receipt or desktop parity: cross-session
retention, crash recovery, completion notifications, PTYs, foreground terminal calls,
`persist_on_release`, and `handoff` remain unsupported. `kill` targets only the direct child;
descendants that keep pipes open are not signalled.

## Bounded local cron registry

`cronjob_manage` persists profile-local job records in `<HERMES_HOME>/cron/jobs.json` with a
private mode-0700 directory and mode-0600 file, symlink/mode checks, staged fsync, atomic rename,
read-back verification, and an in-process per-home writer lock. The implemented offline actions
are `create`, `list`, `update`, `pause`, `resume`, and `remove`. It validates bounded interval,
one-shot delay, ISO-8601, and pinned IANA timezone forms. `run`, `run_now`, `trigger`, and `cancel`
are explicit `not_implemented` refusals and do not mutate stored bytes; there is no scheduler,
provider execution, messaging delivery, or external network path in this candidate.

Live network providers and credentials, the remaining catalogued oracle tool handlers
(`clarify` is host-side opt-in only), provider/tool-triggered approvals beyond that seam, vault
and multi-actor approval policy, live MCP/plugin execution, desktop completion, public binds,
Windows named pipes, and external service/deployment behavior remain outside this candidate. AF_UNIX listener/control bootstrap was
unavailable in the managed sandbox; the loopback integration executed and passed in the fresh parent
run. Ignored tests are unavailable, not passed.

`UPSTREAM_PARITY=false`, `OFFICIAL_DESKTOP=false`, and `EFFECTS=NOT_PERFORMED` are intentional.
