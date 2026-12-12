# Changelog

## Unreleased

- Repaired the wave-18 independent-review findings for `execute_code`. The host workspace, the
  private script tree, and the RPC responses directory are now mounted read-only to the script;
  `read_file`, `search_files`, and `patch` run inside the sandbox against that mount, and the only
  host mutation path is a descriptor-relative `write_file` RPC that walks each component with
  `openat`/`openat2(O_NOFOLLOW|O_DIRECTORY)` from the already-open workspace fd. Workspace byte
  and new-entry quotas are charged at write time (defaults 64 MiB / 2048) with no periodic tree
  walk; a breach is fatal, overwrites count every byte, and the old path-based filesystem-dispatch
  workers are gone. The verified bubblewrap binary and resolved interpreter are pinned by opened
  fds and executed through `/proc/self/fd`, and the behavioral isolation probe (including the
  Python 3.8+ check) runs before any user code. Child cleanup uses `waitid(WNOWAIT)` so the zombie
  leader pins the PID/PGID while the group is signalled and the child is reaped afterward; a
  pidfd is used where available, and no signal is sent after a successful reap. Trusted workspace
  roots, configured cwds, write paths, and the private root reject credential/config/socket
  components; the private root also gets symlink, ownership, mode, broad-prefix, and
  home-containment checks. `terminal` now requires a fixed simple-utility allowlist and refuses
  workspace/relative executables such as `./payload.sh` in addition to its structural operator
  checks. Added adversarial tests for component replacement races, write-time byte/entry quota
  bursts, read-only workspace mutation, payload-script rejection, unsafe private roots,
  self-deleting verified executables, post-reap PID/PGID behaviour, FIFO/directory RPC requests,
  timeout/cancellation cleanup, and updated metadata. No release, full-parity, live-provider,
  deployment, push, restart, or production effect was added or performed; the lane remains
  Linux-only and fails closed.

- Repaired the wave-17 independent-review findings for `execute_code`. The bubblewrap backend is
  now accepted only after binary identity checks (regular executable, trusted owner/mode,
  `bubblewrap N.N.N` version shape, required `--help` surface, unknown-option refusal) and a
  behavioral sentinel probe run inside the exact sandbox shape. The probe proves a host file and
  host AF_UNIX socket are hidden, `/etc/passwd`/`/etc/shadow`/`/root`/`/sys`/`/dev/mem`/the parent
  PID are invisible, `/usr` is read-only, the declared workspace and TMPDIR are writable, a host
  loopback listener is unreachable, and the process has a fresh PID namespace. `/bin/true` and a
  forged version/help shim that strips sandbox arguments and runs unsandboxed are both refused
  before user code. A configured cwd must now be a real, symlink-free strict descendant of a
  trusted workspace root (`HERMES_EXECUTE_CODE_WORKSPACE_ROOT` or the profile `execute-code`
  directory); `/etc`, `/root`, `/run`, `/tmp`, `/var`, home roots, credential directories, and
  broad system roots are refused. Workspaces are opened with `openat2(NO_SYMLINKS|NO_MAGICLINKS)`
  and bind-mounted with `--bind-fd`, and per-call workspace byte/entry quotas are metered in
  addition to the kernel 64 MiB `RLIMIT_FSIZE`. RPC request files are opened
  `O_NOFOLLOW|O_NONBLOCK` and must be regular files, so a FIFO/device/directory cannot block the
  dispatcher; stdout/stderr are drained with nonblocking pumps instead of detached reader threads,
  and the synchronous dispatcher joins the execute_code worker before returning a timeout or
  cancellation outcome. The reusable RPC token was replaced by a per-call HMAC-SHA256 key and
  per-request tags embedded in `{seq, auth, body}` files; the module documents that the script can
  recover the key from its own memory, that same-uid ptrace/memory access is not prevented, and
  that redaction covers only exact occurrences (not split/encoded forms). `terminal` now uses a
  structural lexer: substitution, background operators, heredocs, process substitution,
  subshells, nested shells/interpreters/wrappers, signalling, persistence, namespace/privilege,
  PTY/handoff tools, and non-declared redirection targets are refused, with forbidden basenames
  matched after absolute paths (`/usr/bin/kill`, `/usr/bin/setsid`, `/bin/nohup`). Added
  adversarial tests for fake/forging bubblewrap shims, unsafe cwd roots and symlinked cwd, FIFO and
  directory RPC requests, bad HMAC tags, timeout/cancel sandbox cleanup, direct-path and
  nested-shell terminal bypasses, workspace byte/entry quotas, token non-exposure, and accurate
  verified-sandbox metadata (37 `execute_code` integration tests plus 10 focused unit tests). No
  release, full-parity, credential, external-network, deployment, push, or production effect was
  added or performed; the lane remains Linux-only and fails closed.

- Repaired the independent-review findings for the capability-gated `execute_code` lane. The child
  now runs inside a mandatory Linux bubblewrap sandbox with fresh user, mount, PID, network, IPC,
  and UTS namespaces; read-only `/usr` and interpreter-prefix mounts; a fresh namespace `/proc`,
  minimal `/dev`, private `/tmp`, and only the private call directory plus the explicit script
  workspace writable. Host home (except the interpreter prefix), `/root`, `/etc` credential data,
  `/sys`, host devices, and ambient network are not mounted. Kernel-enforced CPU/file-size/core/
  fd/process limits are installed by a pre-exec wrapper. Missing bubblewrap, failed namespaces,
  unsupported platforms, and unavailable sandboxed interpreters fail closed before any script
  runs; there is no unsandboxed or `unshare`/`systemd-run` fallback and no Windows claim.

  The RPC token/call capability is delivered on the child's stdin instead of the environment and
  is scrubbed from captured output. The parent holds no-follow directory descriptors, opens
  requests with `O_NOFOLLOW`, removes each request before dispatch, enforces a monotonic sequence
  and call id, caps queue enumeration, and publishes responses through a mode-0600 temporary file
  plus `fsync` and atomic `renameat`, rejecting replay, gaps, duplicates, cross-call files,
  symlink replacement, and queue overrun. `terminal` now runs in the same bubblewrap sandbox with
  a strict foreground policy that refuses `&`, `setsid`/`nohup`/`disown`, signalling, namespace/
  privilege tools, service managers, heredocs, and host-absolute redirection targets. The complete
  sandbox job is killed and reaped on success, error, timeout, cancellation, and malformed RPC;
  `--die-with-parent` covers parent exit, and capture readers are joined deterministically. The
  interpreter probe now cleans up its child on cancellation. Added adversarial tests for missing
  bubblewrap, host-file/network/subprocess escape, terminal policy, descendant cleanup, probe
  cancellation, atomic and symlink-safe response publication, sequence replay/gaps, token
  non-exposure, and repeated complete responses (25 `execute_code` tests plus six focused unit
  tests). Documentation now describes the real sandbox backend and refusal conditions. No live
  provider, credentials, external network, release, deployment, publication, push, or production
  effect was added or performed.

- Added the bounded, capability-gated `execute_code` lane (`src/tools/code_execution.rs` and the
  private `src/tools/execute_code_stub.py` RPC module). `execute_code` is absent from the default
  production registry; a gateway session must negotiate the separate explicit
  `toolsets: ["code_execution"]` capability (optionally together with `clarify`), and `clarify`
  never implies it. The handler runs one Python 3.8+ process per call in a private mode-0700
  directory, rebuilds the child environment from a non-secret allowlist (no ambient `HERMES_*`,
  tokens, passwords, or provider credentials), resolves the interpreter and cwd explicitly,
  reports a deleted configured cwd as `cwd_fallback`, canonicalizes a symlinked cwd, caps the
  script at 12 KiB, and enforces the caller deadline/300-second ceiling, cancellation, a 50-call
  budget, and exact head/tail stdout/stderr truncation metadata. On timeout or cancellation the
  child process group is killed and reaped, and the private directory is removed.
  Scripts can call `read_file`, `write_file`, `search_files`, `patch`, and a foreground-only
  `terminal` through a token-authenticated file RPC bridge. The file tools are the existing
  workspace-confined Rust handlers; terminal workdirs and arguments are confined, and lifecycle
  commands are refused conservatively. Web stubs return structured `not_implemented` results and
  never touch the network. There is no persistent kernel, remote backend, MCP/plugin loading,
  PTY/background terminal, per-call approval prompt, or OS isolation claim; `clarify`-only and
  ordinary sessions keep their existing surfaces. Added 15 adversarial execute_code tests plus a
  loopback gateway capability/tool-round witness, and updated the catalogue classification to 16
  user-path-integrated, one capability-gated dispatchable (`execute_code`), and 68 catalog-only
  entries. No live provider, credential, external network, release, deployment, publication,
  push, service restart, or production effect was added or performed.

- Repaired the successor-review findings on the gateway provider turn. Tool-round persistence now
  crosses an explicit `ToolRoundCommitFence` on a gateway-owned turn: the fence checks the exact
  admission/execution-generation terminal claim and appends the assistant tool-call and paired
  tool-result rows on the worker's store while holding the same gateway-state lock that
  `prompt.cancel` uses to claim cancellation. A provider or tool round that finishes after the
  cancel receipt therefore writes no rows. `prompt.cancel` also invalidates every clarify control
  and parked turn tracked for the admission before returning the receipt, and response dispatch
  rejects a frame for a terminal admission, so a previously issued late answer cannot settle an
  answer. `open_bound_clarify` refuses new controls for a terminal admission. Added loopback tests
  for a delayed tool-call round released after cancellation (live and durable transcripts contain
  only the user row), an uncancelled completion-first tool round, and a cancelled clarify followed
  by its old answer frame (control stays cancelled, no answered row, exactly one cancelled
  `message.complete`), plus an answered-first late-cancel replay. No provider, credential,
  deployment, publication, push, or production effect was added or performed.

- Repaired the independent review findings on the gateway provider turn. A capability session
  now builds an explicit per-capability registry (`gateway_registry_for_toolsets`): a
  `toolsets: ["clarify"]` session exposes exactly the `clarify` definition, and no production
  probe, file, process, web, cron, memory, or skill tool is registered; unknown capabilities fail
  closed and the registry constructor never reads `SEARXNG_URL`, `JINA_READER_URL`, or
  `JINA_API_KEY`. Cancellation and completion now share one terminal claim under the gateway
  lock: `prompt.cancel` writes the receipt first, and `finish_gateway_turn` either observes that
  claim and emits one cancelled completion or wins the lock and records completion, with a
  deterministic in-flight-provider race test for both orders. `prompt.submit` validates every
  supplied `submission_id` / `input_id` atomically, rejects a changed payload on any existing
  alias, and only ever inserts a vacant alias. The final assistant row is committed by the
  gateway only after the terminal claim and gateway quotas are checked, so a quota/persistence
  failure emits an error without a durable assistant success; empty successful content is
  terminal with empty text but is stored in neither transcript. Added adversarial loopback
  tests for the capability surface, cancellation/completion ordering, empty content, and the
  final quota edge, plus unit coverage for alias conflicts and capability registry construction.
  No public bind, external network, credential path, release, deployment, publication, push, or
  production effect was added or performed.

- Added the bounded gateway-owned provider/session turn runner. A gateway started with an
  explicit loopback OpenAI-compatible `--provider-base-url` and `--provider-model` can execute a
  provider turn for an authenticated session that negotiated the single `toolsets: ["clarify"]`
  capability. The provider route, model, toolset, subject, session, control generation, and
  execution generation are gateway-owned; prompt-level `model_override`, attachments, and any
  unknown route/credential/client-environment field fail closed. The provider call and the
  bounded tool loop run on a detached thread with provider/tool/round caps and a whole-turn
  deadline, so the gateway event loop keeps answering `ping` while a clarify turn is parked.
  `prompt.cancel`, `session.close`, and runtime shutdown cancel the active turn; a closed or
  rebound generation emits no terminal event. Success emits the existing `message.start` ->
  `message.complete` lifecycle; failure emits `error` -> `message.complete` with empty text and
  no fabricated assistant row. Tool rounds persist the assistant tool-call row and its paired
  tool results atomically through the existing durable store. Ordinary `session.submit`, the
  default production registry (which still omits `clarify`), and existing RPC methods are
  unchanged when the capability is absent. No public bind, external network, credential path,
  release, deployment, publication, push, or production effect was added or performed.

- Verified the host-side interactive turn seam against the real loopback gateway and provider
  tool loop, and kept `clarify` out of the default registry. A cooperative cancel now withdraws
  the pending clarify control (best-effort, idempotent) once the parked wait observes it, so a
  late viewer answer cannot settle a turn the provider loop already reported cancelled. Added
  gateway host-binding negative controls (foreign subject, missing/closed session, no JSON-RPC
  host method), a provider-cancellation persistence witness, a two-call ordering witness, and a
  `hermes chat --tools` default-path refusal witness. At that stage no production gateway path
  executed a provider turn (`session.submit` remained terminal `provider_unavailable`), so no
  authenticated gateway session could then reach `clarify`; the gateway-owned provider/session
  turn runner was added by the next entry. No RPC endpoint, public bind, credential path, release,
  deployment, publication, push, or production effect was added or performed.

- Added the session-bound interactive tool-turn executor in `src/turns.rs` and wired `clarify`
  through it. A pending turn is bound to profile, subject, session, control-binding generation,
  execution generation, and the control plane's opaque `srq-` request id; the gateway settles a
  parked worker only after `ControlPlane::resolve_frame` accepts the owner's answer. Timeout,
  cancellation, viewer error, `session.close`, rebinding, and runtime shutdown end the turn
  without an answer; foreign, stale, expired, malformed, and replayed answers fail closed; pending
  counts are bounded. `ToolRuntime::dispatch_interactive` gives interactive tools an explicit
  deadline separate from the unchanged synchronous 5 s cap. `register_clarify_tool` remains opt-in
  (the default registry is unchanged), and `tests/tool_turn.rs` runs the real loopback gateway plus
  a loopback provider fixture, proves a `ping` succeeds while a clarify worker is parked, and
  checks durable assistant-tool-call -> tool-result ordering. No provider default path, approval
  producer, release, deployment, publication, push, or production effect was performed.

- Added a catalog-only `clarify` tool-layer contract in `src/clarify.rs`, ported from the
  pinned v1.0.2 `tools/clarify_tool.py`: exact schema, `q0`..`qN` normalization, 1-5 questions,
  4-choice and 8000-character bounds, blank/all-blank rejection, first-choice `(Recommended)`
  decoration and stripping, multi-select list/JSON-array parsing, skipped/unanswered statuses,
  timeout/cancel/undelivered outcomes with notice passthrough, and fail-closed malformed/foreign
  answer rejection. It is deliberately not registered or reachable: the agent `ToolRuntime` has
  no authenticated session identity or long-lived callback wait, and the gateway control plane
  has no agent tool-turn executor or tool waiter. `clarify` remains catalog-only; tests use an
  oracle-captured fixture and a negative no-callback smoke, and no answer is fabricated. No
  release, deployment, publication, push, or production effect was performed.

- Added a bounded persisted local `cronjob_manage` handler. It supports `create`, `list`,
  `update`, `pause`, `resume`, and `remove` with private profile-local atomic storage and bounded
  interval, delay, ISO-8601, and IANA timezone validation. `run`, `run_now`, `trigger`, and
  `cancel` remain explicit `not_implemented` refusals because scheduler/provider/delivery paths
  are not present. Catalogue classification is now 16 user-path-integrated and 69 catalog-only
  entries. No release, deployment, publication, push, or production effect was performed.

- Extended the bounded process lane with a self-owned terminal background runtime. `terminal(background=true)`
  now starts sanitized, process-group-isolated children and returns opaque runtime-owned IDs;
  `process_manage` implements `list`, `poll`, `log`, `wait`, `kill`, `write`, `submit`, and
  `close` with bounded output/input, timeout, retention, and foreign-ID rejection. PTYs,
  foreground calls, notifications, cross-session/crash recovery, `persist_on_release`, and
  `handoff` remain explicitly unsupported. Catalogue classification is now 15 user-path-integrated
  and 70 catalog-only entries. No release, deployment, publication, push, or production effect
  was performed.

- Added the first oracle-named tool handler: `todo_list`, ported from the pinned v1.0.2
  `tools/todo_tool.py`. It keeps the oracle's in-memory revisioned store semantics (dedupe by
  id, priority order, 256-item and 4000-character caps, merge-by-id, parent repair, rejected-write
  rollback) and is reachable through `hermes tools call todo_list` and `hermes chat --tools`.
  Its schema and handler outputs are differentially checked against fixtures captured from the
  pinned oracle; the catalogue moves from 85 catalog-only entries to 84 catalog-only and one
  user-path-integrated entry. No other tool, provider, persistence, gateway, MCP, plugin, or
  controls behavior changed.
- Added a bounded in-memory server-request producer seam (`GatewayRuntime::control_handle`)
  that pushes approval, clarify, sudo, and secret JSON-RPC request frames to attached,
  authenticated viewers that advertised `server_requests`. Unanswered producer requests are
  replay-visible through `session.resume` / `session.create` snapshots, `session.events.since`,
  and the folded `client.hello` result. Subject/session/generation ownership, one-shot
  settlement, close cancellation, bounded pending limits, and fail-closed malformed/foreign/
  duplicate/expired answers are enforced; no provider/tool trigger, vault prompt, secret
  persistence, or multi-actor approval policy is added.
- Added an explicitly bounded agent/provider tool-call loop over the six dispatchable
  `port_probe_*` tools. Provider tool-call and tool-result message shapes are a new
  opt-in seam; the text and mock chat paths stay text-only, and a provider that returns
  tool calls on the text path is refused. `hermes chat --tools` exposes the loop without
  changing existing chat output contracts.
- Extended durable sessions to schema v3 with assistant tool-call and paired `tool`
  result rows. A tool round is persisted atomically after a bounded dispatch, so an
  assistant call cannot be stored without its result; v1 and v2 stores migrate forward
  without losing rows. Catalogued oracle tools remain `not_implemented` and are never
  dispatched.
- Repaired the pinned v1.0.2 candidate boundary: cancellation-safe runtime cleanup, bounded and
  deadline-protected WebSocket admission, private-root control publication, randomized CLI profile
  writes, strict forwarded-subject parsing, owner-filtered numeric latest selection (including the
  CLI/oneshot family), and oracle
  replay-epoch semantics.
- Narrowed ticket minting and runtime descriptors to implemented candidate consumers. Host and
  non-interactive grants, provider/tool parameters, API keys, and client environments are rejected
  or omitted rather than advertised. This remains candidate-only; parity and official desktop
  compatibility are not claimed.
- Repaired the candidate gateway boundary with explicit private Unix control-socket,
  pointer, readiness, logical profile identity, and separate profile-home paths. The control
  protocol implements distinct `identify`/`status`, bounded two-second I/O, and one-use 30-second
  `session-ticket` bootstrap verbs; accepted control and WebSocket children are tracked and joined.
- Restricted this wave to loopback TCP. WebSocket handshakes require the exact base and
  ticket subprotocols; ticket grants are subject/profile/capability-bound and only SHA-256
  digests are retained. Percent-decoded query credentials are rejected.
- Added bounded in-memory session, text, message, event-ring, and frame quotas; random
  runtime/session replay epochs; correct stale-cursor/epoch snapshot signaling; and
  request-id plus submission-id/input-id idempotency under the state lock.
- Corrected the advertised canonical `ping`, ready, client.hello, session, event, and
  prompt shapes, and added the reduced `gateway.ping`, `gateway.capabilities`, and
  `client.capabilities` liveness surface. Notifications now execute through the dispatcher but
  produce no response. Outbound WebSocket serialization/send is bounded.
- Prompt submission is explicitly non-durable and returns `provider_unavailable` lifecycle
  failure events without fabricated assistant text. Provider execution, desktop behavior,
  persistence, and Windows named-pipe compatibility remain outside this candidate; stored
  session listing returns deterministic `unsupported` rather than pretending to persist. The CLI
  `--issue-ticket` flag rejects the request because no protected credential handoff exists.
