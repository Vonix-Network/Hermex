# Hermes Agent Rust Gateway Candidate Status

This worktree is a candidate-only successor repair targeting the pinned Hermes v1.0.2 oracle. It
is not accepted upstream parity, an official desktop backend, or a deployment artifact.

## Pinned identity

- Candidate root: `/home/vibegonex/DEV/hermes-agent-rust-worktrees/omp-execute-code-wave19`
- Branch: `omp/execute-code-wave19`
- Immediate base: resolved from the candidate's Git parent; this status file intentionally does not
  duplicate a self-referential commit/tree that would become stale on the next metadata successor.
- Successor repair: this worktree. Its exact final commit/tree are recorded in the completion
  packet rather than self-referentially in this file.
- Read-only oracle: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2`
- Oracle tag/commit: `v1.0.2` / `750c82d8c6ea29fe0d431cd71d4baef86692eb64`

## Combined integration state

This worktree is a wave-19 successor repair of the bounded tools-parity candidate with the
self-owned terminal/process runtime, bounded persisted local cron registry, clarify tool-layer
contract, session-bound interactive tool-turn executor, and the gateway-owned loopback
provider/session turn runner integrated. It adds the separate, capability-gated local
`execute_code` lane; ordinary and `clarify`-only sessions keep their existing surfaces. Existing
provider, gateway, MCP, plugin, controls, and CLI behavior is unchanged except for these local
contracts and their explicit execution boundaries. The wave-9 repair (retained here) hardens the
gateway provider turn: the negotiated capability is the entire tool surface,
cancellation/completion have one terminal claim, gateway tool-round rows are fenced against a
winning cancellation claim, pending clarify controls are invalidated before a cancel receipt
returns, submission aliases are validated atomically, and the final durable assistant row is
committed only after the gateway quota/lifecycle decision.

Wave-19 gate evidence is recorded in the completion packet for this worktree. The repair targets
forty-plus focused `execute_code` integration tests plus the focused `code_execution` unit tests;
the exact pass/fail counts for the parent's fmt/check/test/clippy/release commands are reported
with the successor commit/tree. This file makes no release, live-provider, deployment, or
full-parity claim, and no publication, push, restart, or production effect was performed.

## Tools parity wave 1

The 85-entry pinned catalogue was classified by side effect and context. The bounded local
handlers now reachable on the real user path are `jina_extract`, `memory`, `patch`,
`process_manage`, `read_file`, `search_files`, `session_search`, `skill_manage`, `skill_view`,
`skills_list`, `todo_list`, `web_extract`, `web_search`, and `write_file`; `terminal` and its
self-owned background-process path, plus `cronjob_manage`, are now also user-path-integrated.
The other 68 entries remain `catalog_only`; `execute_code` is different: it is
`dispatchable` only through the explicit `code_execution` gateway capability and is absent from
the default CLI/registry surface.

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

Wave 6 identified the remaining boundary as gateway ownership of the provider turn. Wave 7 adds
that owner for one explicitly bounded route. A gateway started with both an explicit loopback
`--provider-base-url` and `--provider-model` (or the equivalent `GatewayConfig.provider` in an
embedding host) can execute a provider turn for an authenticated session that negotiated the
single `toolsets: ["clarify"]` capability. `GatewayProviderConfig::validate` rejects a public,
non-loopback, TLS, query/fragment, or credential-bearing URL before the TCP listener exists, and
the local provider adapter repeats the loopback check before every connection. No provider
credential is accepted or sent: the loopback request carries no `Authorization` or cookie header.
The route, model, toolset, subject, profile, session, control-binding generation, and execution
generation are gateway-owned; `session.create` rejects a caller route/credential/client
environment, a capability session may not name a different model, and `prompt.submit` rejects
`model_override`, attachments, and unknown route fields before any provider request.

`prompt.submit` for a capability session admits the turn as `started`, appends the user row,
increments the session execution generation, and spawns one detached worker. The worker opens the
existing durable store, binds an interactive host to the exact generation, builds the
capability-scoped registry (`gateway_registry_for_toolsets`: exactly the negotiated definitions,
so a `clarify` session has no production probe, file, process, web, cron, memory, or skill tool),
and commits back under the gateway lock exactly once if the session and generation still match.
Provider calls, tool dispatch, and the clarify wait never hold the gateway event loop; a `ping`
succeeds while the turn is parked. The loop is capped at four provider rounds, eight calls per
turn, four calls per response, a bounded provider I/O timeout, and a whole-turn deadline that also
clamps each dispatch to the remaining time. `prompt.cancel`, `session.close`, and runtime shutdown
cancel the active token; close also closes the control binding and wakes a parked clarify. The
cancel path additionally invalidates every clarify control and parked turn opened by the
admission, under the same gateway lock and before returning the cancel receipt, so a later
response frame cannot pass `ControlPlane::resolve_frame` or settle an answer. Cancellation and
completion share one terminal claim under the gateway lock: the first writer wins, a later
completion observes the cancelled receipt and emits exactly one cancelled `message.complete`
without an assistant row, and a late cancel observes the completed receipt without a second
event. Success emits the existing `message.start` -> `message.complete` lifecycle; failure emits
`error` -> `message.complete` with empty text and no fabricated assistant row; cancellation emits
`message.complete` with status `cancelled`. No RPC method was added.

The durable transcript is the process-random `gateway-<epoch>-<session-N>` row. A successful turn
leaves user -> final-assistant rows; each tool round is one assistant tool-call row plus its paired
tool-result rows in a single SQLite transaction, in provider call order. The gateway supplies an
atomic tool-round commit fence: it checks the admission's terminal claim and performs that SQLite
append under the gateway-state lock, so a round that completes after cancellation commits nothing.
The gateway's in-memory snapshot mirrors the user row immediately and the final assistant row only
after success; tool rounds are not mirrored into the in-memory transcript. The worker defers the
final assistant row:
`finish_gateway_turn` checks the terminal claim and the gateway quotas, then commits that row
durably before writing the in-memory success row or the receipt, so a quota failure cannot report
an error while SQLite retains a contradictory assistant success. Empty successful content is
terminal with empty text and is stored in neither transcript, keeping resume and the live
snapshot aligned. `tests/gateway_provider_turn.rs` runs the real loopback gateway and provider
fixture across fifteen tests covering default-path refusal, bounded capability negotiation, the
clarify-only tool surface with rejected `write_file` and `web_search` calls, no filesystem side
effect, and a zero-connection ambient-web sentinel, route-owned provider request/response, a
clarify round trip with ping liveness, answered-first completion, and foreign/replay answer
rejection, cancellation-versus-completion ordering in both directions, a delayed tool-call round
released after cancellation with no assistant tool-call/tool-result rows in either transcript,
completion-first tool-round persistence, a cancelled clarify whose previously issued answer frame
is rejected with exactly one cancelled lifecycle outcome, an empty successful response, a final
quota edge with no durable assistant row, timeout with no partial text, close during clarify with
no terminal event, per-session exclusivity/execution generation, and public/credential route
rejection. This is loopback candidate evidence, not a live deployment, upstream acceptance, or
provider credential path.

### Wave 8 independent-review repair

- **Capability allowlist (high).** `gateway_registry_for_toolsets` replaces the production
  registry on the gateway turn. A `clarify` session gets exactly one definition; the constructor
  never calls `WebProviderConfig::from_env`, so ambient SearXNG/Jina endpoints and credentials
  are not loaded. A provider-initiated `write_file`/probe/terminal/web call is rejected by the
  runtime (`not_implemented` or `unknown_tool`) before any handler runs; the loopback tests prove
  the attempted workspace write did not occur and a SearXNG/Jina sentinel configured through the
  environment saw zero connections.
- **Cancellation race (high).** The receipt is the single terminal claim. `prompt.cancel` and
  `finish_gateway_turn` run under the same gateway lock; the first writer sets the outcome, the
  other preserves it. The final assistant row is deferred to the winning completion path, so a
  cancelled turn cannot later become completed or emit a second terminal event. A delayed
  loopback provider response deterministically exercises cancellation-wins; a completed turn
  followed by `prompt.cancel` exercises completion-wins.
- **Alias idempotency (medium).** `prompt.submit` validates every supplied `submission_id` and
  `input_id` before admission. Any existing alias with a changed payload conflicts on that exact
  field; a replay binds only vacant aliases and never overwrites an occupied entry. Unit tests
  cover each alias independently, both conflicting directions, and rebinding a fresh alias.
- **Quota/durable ordering (medium).** The agent defers the final assistant row
  (`defer_final_assistant_commit`). The gateway checks the terminal claim and all message/text
  quotas first, then commits the durable row, then the in-memory row and receipt. A quota failure
  emits `quota_exceeded` with no assistant row in either transcript.
- **Empty success (low).** Chosen policy: a successful completion with empty content is terminal
  with `message.complete.text == ""`, but no empty assistant row is written durably or in memory.
  The empty-response loopback test asserts both transcript counts stay at one user row.
- **Metadata (low).** Source comments, `CHANGELOG.md`, and this file now describe the actual
  capability-scoped provider-runner behavior and the reviewed base; no full-parity or live
  provider claim is made.

### Wave 9 successor-review repair

- **Tool-round persistence fence (high).** `AgentToolOptions` carries an optional
  `ToolRoundCommitFence`. The gateway-owned turn supplies `GatewayToolRoundFence`, which takes
  the gateway-state lock, verifies that the exact admission/execution generation is still the
  active turn and has no terminal receipt, then appends the assistant tool-call and tool-result
  rows on the worker's store before releasing the lock. `prompt.cancel` claims the terminal
  receipt under the same lock, so a delayed tool-call round either commits before cancellation
  or writes nothing. Ordinary non-gateway callers keep the direct append. A loopback test delays
  a tool-call provider response, cancels, releases the response, and asserts the live and
  durable transcripts contain only the user row; a second turn proves an uncancelled tool round
  still commits both rows before the final assistant row.
- **Late clarify settlement (high).** A gateway admission tracks the clarify controls it opened
  in `ActiveTurn::pending_controls`. `prompt.cancel` collects them under the lock, writes the
  terminal cancelled receipt, then cancels each control and each parked turn before returning
  the receipt. `dispatch_control_response` also rejects a frame that names a tracked control
  whose admission receipt is terminal. A previously issued answer frame therefore cannot pass
  `resolve_frame` or settle the parked wait, and `open_bound_clarify` refuses to open a new
  control for a terminal admission. The loopback test cancels a real clarify, submits the old
  answer frame, and asserts the control stays cancelled, no answered tool row is durably
  written, and exactly one cancelled `message.complete` exists. The answered-first
  clarify round trip also replays a late cancel without a second lifecycle event.
- **Host-seam comment (low).** The `tool_turn_handle` comment now distinguishes the host-only
  embedding seam from the explicit authenticated loopback provider runner that installs it; no
  provider, credential, or deployment claim was added.

Remaining deliberate limits: the control plane has no per-question `clarify.lock`, so timeout and
cancel return no partial locked answers (`{answers: {}, outcome}`); its server-side bounds
(512-byte choices, 4 KiB prompts, no duplicate choices) are stricter than the tool layer's oracle
bounds and a valid tool-layer prompt outside them fails before a control opens; production
`agent.redact.redact_approval_display(..., prose=True)` is not ported, so the gateway host supplies
the conservative `redact_display` (token-shape masking) and other surfaces must supply their own
`DisplayRedactor`. The tool-layer shaper echoes raw answers, but the dispatch result pipeline
still scrubs configured secrets and token shapes; control frames, views, and replay metadata
never carry answers. No provider default path registers `clarify`, and no approval/interactive
tool besides `clarify` is wired to this seam yet. A provider operation that started before the
whole-turn deadline can overrun it by at most one configured provider I/O timeout (bounded to
30 s); the worker is detached rather than joined on close, so it exits after its current bounded
step. On a gateway-owned turn the tool-round commit fence then refuses any row after the terminal
claim; the non-gateway host seam still records its own cooperatively cancelled tool result. The
durable row is left open on gateway close, and there is no streaming/token-delta path, provider
credential, live network, or provider fallback/rotation.

## Candidate boundary

| Surface | Candidate state | Evidence boundary |
|---|---|---|
| JSON-RPC models, dispatch, replay | wired; focused unit regressions pass | in-memory only; `UPSTREAM_PARITY=false` |
| Unix control bootstrap | wired; private-root and inode checks added | AF_UNIX listener execution unavailable in this sandbox |
| Loopback WebSocket | wired; handshake deadline and 64-connection ceiling added | fresh parent full-test and direct integration runs passed; AF_UNIX remains unavailable |
| CLI/profile/config path | wired; selected home is ensured before command use | Unix adversarial symlink tests pass; Windows ACL/reparse behavior not executed |
| Provider text/streaming execution | wired for deterministic mock and loopback OpenAI-compatible fixtures; a gateway-owned loopback provider turn runs behind the explicit session capability | no live network provider, credential path, or streaming gateway deltas |
| Bounded agent/tool-call loop | wired for six `port_probe_*` witnesses plus the real `todo_list`
  and local file/process handlers on the CLI/embedding paths; the negotiated gateway turn uses only its capability registry (`clarify`, `code_execution`, or both) | every other catalogued oracle tool remains fail-closed `not_implemented` on those paths |
| Capability-gated `execute_code` | bounded per-call Python process inside a behaviorally verified Linux bubblewrap user/mount/PID/network/IPC/UTS namespace set, read-only runtime mounts, trusted symlink-free workspace opened with `openat2(NO_SYMLINKS|BENEATH)` and bound read-only by descriptor, size-bounded scratch tmpfs, hard descriptor-relative write-time byte/entry accounting, pinned bubblewrap/interpreter fds, per-request HMAC RPC capability, no-follow nonblocking regular-file requests, sequence-checked atomic response publication, fixed-allowlist structural terminal policy, waitid-before-reap process cleanup, no internal filesystem workers, output caps, and explicit capability negotiation; adversarial tests pass | Linux-only bubblewrap backend; the script cannot write the host workspace directly (RPC-only) and the sandboxed script can recover its own RPC key; same-uid ptrace is not prevented and scratch directory-entry count is not separately capped beyond the tmpfs byte ceiling; no persistent kernel, remote backend, web/network, per-call approval prompt, MCP/plugin, PTY, Windows job/app-container backend, or full oracle parity; unsupported platforms, unverifiable bubblewrap, failed sentinels, and unsafe workspaces fail closed |
| Durable persistence | wired; schema v3 stores assistant tool calls plus paired tool results, including gateway provider tool rounds | v1/v2 migration tests pass; no oracle byte-for-byte schema parity claim |
| Server-request/control push, replay, and interactive tool turns | bounded in-memory approval/clarify/sudo/secret producer plus the host-side and negotiated-gateway session-bound clarify turn; loopback fixtures pass | no vault prompt, approval-turn producer, multi-actor policy, or provider-triggered approval beyond clarify |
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

`Agent::chat_with_tools_options`, `hermes chat --tools`, and the negotiated gateway provider turn
are the agent-facing production paths that execute tools. The CLI and embedding paths send explicit
`tools` definitions for the production registry (the six `port_probe_*` witnesses, `todo_list`, and
the local file/process/web/cron/memory/skill handlers). The negotiated gateway turn is different:
`gateway_registry_for_toolsets` sends only the session capability's definitions, so a
`toolsets: ["clarify"]` turn offers exactly `clarify`, a `toolsets: ["code_execution"]` turn offers
exactly `execute_code`, and both may be negotiated together. Both surfaces
accept at most four calls per response and eight calls per turn by default, clamp every dispatch to
the tool runtime's timeout (and, on a gateway turn, to the whole-turn remainder), and stop on
cancellation without a follow-up provider request. Each accepted round persists exactly one
assistant tool-call row and one paired `tool` row per call in a single SQLite transaction before
the next provider call. Unknown, catalogued-only, malformed, oversized, and out-of-scope calls are
recorded as bounded tool errors and never reach a handler.

`todo_list` is the first oracle-named handler on that path. Its schema and normalization rules were
differentially checked against fixtures captured from the pinned `tools/todo_tool.py` (dedupe,
order, caps, merge, parent repair, rollback); state lives in one in-memory store per `ToolRuntime`
and is never persisted or written to disk. Like the oracle's per-agent `TodoStore`, a new runtime
starts empty, so `hermes tools call todo_list` does not carry state between separate invocations.

The text `chat` path refuses a provider response that contains tool calls. The mock provider remains
text-only. This is not full upstream tool parity: every other catalogued oracle tool remains
non-dispatchable on these paths (`clarify` is reachable only through the opt-in host-side
interactive turn seam or a negotiated gateway capability), and MCP/plugin execution is not
implemented.

## Capability-gated execute_code

`execute_code` is not in the default production registry and `clarify` never implies it. A gateway
session must explicitly negotiate `toolsets: ["code_execution"]` (optionally with `clarify`), and
the negotiated capability is the entire provider-turn tool surface. A plain
`hermes tools call execute_code` remains a catalogued `not_implemented` refusal. There is no
per-call approval prompt in this wave: the explicit capability is the authorization boundary.

Each call is refused before any script runs unless a Linux bubblewrap backend is available and
behaviorally verified. The default is `/usr/bin/bwrap` (or `HERMES_EXECUTE_CODE_BWRAP`, an
absolute executable). Identity checks require a root-owned (implicit path) or effective-uid-owned
(explicit path) non-group/other-writable regular executable, a `bubblewrap N.N.N` `--version`
shape, the required `--help` option surface, and a non-zero exit for an unknown option. The
behavioral sentinel probe then runs inside the exact sandbox shape and requires all of: a host
file and host AF_UNIX socket are invisible, `/etc/passwd`, `/etc/shadow`, `/root`, `/sys`,
`/dev/mem`, and the parent PID are invisible, `/usr`, the workspace, and the private script tree
are read-only, the private home and `/tmp` scratch tmpfs and the RPC request directory are
writable (responses are read-only), a host loopback listener is unreachable, and the process is
in a fresh PID namespace.
The probe also requires Python 3.8+, so it is the first configurable-interpreter code executed
and user code only starts after it succeeds. A `/bin/true`-style shim and a forged version/help
shim that strips sandbox arguments and runs unsandboxed are both refused before user code.
Missing bubblewrap, a failed probe, an unavailable interpreter, or a non-Linux/Windows platform
fails closed with a handler error. There is no `systemd-run`, `unshare`, chroot, or unsandboxed
same-user fallback, and no Windows job/app-container backend is implemented. Both the verified
bubblewrap binary and the resolved interpreter are opened once and executed through
`/proc/self/fd/<fd>`; replacing the pathname after verification cannot substitute another
program.

The child runs with read-only `/usr`/interpreter-prefix mounts, `/proc` from the fresh PID
namespace, bubblewrap's minimal `/dev`, a private `/tmp` tmpfs with a kernel `--size` ceiling, a
read-only mode-0700 per-call directory under `HERMES_EXECUTE_CODE_TMPDIR` (or the process temp
directory), a size-bounded home/TMPDIR tmpfs, and the explicit script workspace. Only
`/etc/ld.so.cache` and `/etc/localtime` are mounted from `/etc`; `/etc/passwd`, `/etc/shadow`,
and other `/etc` data are not. The workspace is the private per-call directory by default or a
configured `HERMES_EXECUTE_CODE_CWD` that is a real, absolute, symlink-free strict descendant of
a trusted workspace root (`HERMES_EXECUTE_CODE_WORKSPACE_ROOT` or the profile
`execute-code` directory; the private root is a test seam). The trusted root must be owned by the
effective uid (or root), not group/other-writable, not a broad system/runtime/temp/credential
directory, and mode 0700 under a temp root. Credential/config/socket components (`.ssh`, `.aws`,
`.gnupg`, `.kube`, `.docker`, `.azure`, `.config`, `*.sock`) are rejected throughout the trusted
root, configured cwd, write paths, and the private root. The private root itself is checked for
symlink-free components, a real directory, effective-uid/root ownership, group/other access, broad
system/runtime prefixes, and home containment; exact host temp roots (`/tmp`, `/var/tmp`, `$TMPDIR`)
are the only allowed world-accessible bases and the 0700 random child is the isolation unit.
`/etc`, `/root`, `/run`, `/tmp`, `/var`, the host root, home roots, credential directories, and
broad system/runtime trees are refused as workspace roots. The workspace is opened with
descriptor-relative no-follow walks plus `openat2(NO_SYMLINKS|NO_MAGICLINKS|BENEATH)` and
bind-mounted read-only with `--ro-bind-fd` rather than a replaceable host path; a symlinked cwd is
refused. A missing configured directory falls back to the private directory with `cwd_fallback`.
A pyvenv `home = ...` base prefix is mounted read-only when present.

The script cannot write the host workspace directly: it is mounted read-only, as is the private
script/RPC tree except for the request directory. `read_file`, `search_files`, and `patch` run
inside the sandbox (reads/searches against the read-only mount; `patch` applies its replacement
locally). The only host mutation path is `write_file`, which starts from the already-open workspace
directory fd and walks each component with `openat`/`openat2(O_NOFOLLOW|O_DIRECTORY)`, never
re-resolving a host path. It refuses symlinked or non-directory parents and charges bytes and new
entries at write time (defaults 64 MiB / 2048; operator values are clamped to those hard ceilings);
a quota breach is fatal and kills the call. This is hard accounting, not a periodic tree sample:
overwrites count every byte written and there is no sampler window.
The private home and `/tmp` tmpfs mounts are kernel-size-bounded scratch. The child request queue is
also bounded at RPC time: at most 32 entries and 67,364,864 bytes, with each request capped at
2,105,152 bytes; the stub preflights the queue and the parent rechecks it from its pinned directory
descriptor. Kernel-enforced limits also cover CPU time, per-file size (3 MiB), core dumps, file
descriptors, and process count.

The child environment is rebuilt from a non-secret allowlist (`PATH=/usr/bin:/bin:/usr/sbin:/sbin`,
private `HOME`/`TMPDIR`, locale/TZ, shell/user names, and Python UTF-8 settings). A
per-call HMAC-SHA256 key and call id are delivered as a single JSON line on the child's stdin,
never in the environment or the command line; each request file carries only `{seq, auth, body}`
with a per-request HMAC tag, never the reusable key. The stub holds the key in module memory; the
sandboxed script can recover it, and same-uid ptrace/memory access is not prevented where the
kernel allows it. Redaction replaces exact key occurrences in captured output and RPC errors; it
does not catch split, encoded, transformed, or child-recovered forms, and no complete secret
protection is claimed. File RPC requests are JSON files in a private directory; the parent holds
directory file descriptors, opens requests with `O_NOFOLLOW|O_NONBLOCK`, requires regular-file
metadata before reading, rejects FIFOs/devices/directories/symlinks/oversize files, removes each
request before dispatch, requires a strictly monotonic sequence and a valid HMAC tag, and
publishes responses through a mode-0600 temporary file plus `fsync` and atomic `renameat`.
Malformed JSON and bad tags are answered without blocking; a non-regular request file fails the
call. Replay, gaps, duplicates, wrong-operation files, cross-call files, and queue overrun fail
closed. The RPC allow-list is exactly `write_file` and `terminal`; no host-workspace
`read_file`/`search_files`/`patch` handler is reachable, so the old path-based filesystem
dispatch (and its detached workers) is gone from this lane. `read_file`/`search_files`/`patch`
run in the sandbox stub against the read-only mount, and `patch` sends its new content through
the quota-accounted `write_file` RPC.

`terminal` is a foreground `/bin/sh -c` child in the same bubblewrap sandbox, with the same
read-only runtime/workspace mounts, size-bounded scratch, and no network. Its command line is
validated by a structural lexer plus a fixed simple-utility allowlist (`cat`, `head`, `tail`,
`grep`, `printf`, `echo`, `wc`, checksum tools, and similar non-executing utilities; utilities
whose options execute another program, such as `sort --compress-program` or `diff --paginate`,
are not allowlisted).
NUL/newline, quotes/subshells, `$`/backtick substitution, command separators/pipelines,
background `&`, heredocs, process substitution, environment assignments, and non-declared
redirection targets are refused. Every command-start word must be in the allowlist; absolute
command paths are accepted only under `/usr/bin`, `/bin`, `/usr/sbin`, or `/sbin`, and path
traversal (`..`) plus workspace/relative executables (`./payload.sh`, `payload.sh`,
`/tmp/payload.sh`) are refused before execution. Forbidden basenames remain refused after
absolute paths (`/usr/bin/kill -0 1`, `/usr/bin/setsid`, `/bin/nohup`, shells, interpreters,
`find`/`xargs`, `env`/`timeout`, service managers, namespace/privilege tools, persistence tools,
and PTY/screen/tmux/script tools). Workdirs are opened relative to the pinned workspace fd, not
re-canonicalized by path. These checks are defense in depth; a permitted utility still runs its
own code, so the OS sandbox remains the confinement boundary. Web stubs return structured
`not_implemented` results and never load a provider or make a network call.

Every completion path owns and joins/reaps the complete job: success, error, timeout, cancellation,
malformed RPC, quota breach, and normal parent exit (`--die-with-parent`). On Linux the direct
child is observed with `waitid(WNOWAIT|WNOHANG)`, keeping its PID unrecycled until `wait()` reaps
it. Normal completion does not signal an old process group; cancellation and timeout signal only
the unreaped direct child through its pidfd when available (otherwise `Child::kill`), then wait.
The fresh PID namespace plus `--die-with-parent` bounds descendants without an unrelated-process
group broadcast.
stdout/stderr are drained with nonblocking pipes on the dispatch thread; there are no detached
capture reader threads and no internal filesystem-dispatch workers, and the synchronous dispatcher
joins the execute_code worker before returning a timeout or cancellation outcome. The script is
capped at 12 KiB, the wall deadline at the caller's remaining time or 300 seconds, the tool-call
budget at 50, and stdout/stderr at 50 KB/10 KB with exact `stdout_bytes_*`/`stderr_bytes_*`
metadata and head/tail truncation. The private directory is removed after the job.

This is an OS-enforced local sandbox, not the oracle's whole-script approval, lifecycle identity,
container/remote, or general secret-sanitizer design. The script cannot write its host workspace
directly (read-only mount); all such mutations go through the descriptor-relative, hard-quota
`write_file` RPC, and `read_file`/`search_files`/`patch` are sandbox-local. Persistent kernels,
remote/container backends, per-call approval, MCP/plugin loading, web tools, credential injection,
PTY/background terminal, Windows support, and cross-session state are not implemented. Same-uid
ptrace/memory access and recovery of the per-call RPC key from the script's own memory remain
outside the confinement guarantee; scratch directory-entry count is not separately capped beyond
the tmpfs byte ceiling. The capability remains opt-in and is not full upstream parity, a
live-provider claim, or a release-readiness claim.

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
(`clarify` and `execute_code` are opt-in through a configured loopback gateway capability),
provider/tool-triggered approvals beyond that seam, vault and multi-actor approval policy, live
MCP/plugin execution, desktop completion, public binds, Windows named pipes, and external
service/deployment behavior remain outside this candidate. `execute_code` runs behind a
behaviorally verified Linux bubblewrap namespace sandbox with read-only runtime mounts, a
trusted symlink-free workspace, private TMPDIR, no ambient network, workspace quotas, and
deterministic job/worker cleanup; it is not full parity for the oracle's persistent kernel,
approval/lifecycle-identity cluster, remote/container backends, general secret sanitizer, or web
tools. The backend is Linux-only and fails closed when bubblewrap, its identity/behavior probe,
the required namespaces, or the isolation sentinels are unavailable. The sandboxed script can
recover its own RPC key and same-uid ptrace/memory access is not prevented; redaction is exact
string replacement only. Windows job/app-container support is not implemented.
AF_UNIX listener/control bootstrap was unavailable in the managed sandbox; the loopback
integration executed and passed in the fresh parent run. Ignored tests are unavailable, not
passed.

`UPSTREAM_PARITY=false`, `OFFICIAL_DESKTOP=false`, and `EFFECTS=NOT_PERFORMED` are intentional.
