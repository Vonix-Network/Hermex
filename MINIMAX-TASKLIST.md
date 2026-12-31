# Hermex tasklist — Dec 31, 2026 (owner: Pargon)

Consult M4 advisor before plans and before declaring done. Changelog every change. Verify live in the
owner's surface, never claim from CI alone. Never close, kill, repack, or modify the owner's running
Hermex/Hermes instance.

## Owner steer (Dec 31 ~05:20 EST) — P0 checkpoint + ChatGPT plan OAuth (SIWC)

- **Checkpoint** current findings/progress here + docs + CHANGELOG (done in this commit; no code
  writes since docs commit 5cf02d8 at 03:23).
- **P0: Fix Sign in with ChatGPT (SIWC) in Hermex**: dynamic client registration, PKCE loopback
  `http://127.0.0.1:<any-port>/auth/callback`, scopes `openid profile email offline_access
  resource.invoke chatgpt.tokens.use.direct`, `store:false` + streaming. NO client key/secret
  required, NO API-key fallback (API key does not support plan/free models), plan/free model list
  from the plan endpoint (not the API catalog), Luna included if the plan offers it. Removing API
  keys from Hermes must NOT affect Hermex ChatGPT OAuth (separate token store) — prove it.
  Regression tests: no client ID gate, no silent API fallback, token refresh, model list.
- Earlier steer (still true): website backend handed to Murphy (see handoff doc); stay on desktop
  bugs after SIWC; versioning `v<version>-p<N>-rs`; never delete working features; live verify.

## P0 — Sign in with ChatGPT (SIWC) — active

- [ ] Map current SIWC / openai-codex OAuth implementation (Rust backend, Tauri, bridge, renderer
      onboarding) — find the client-ID gate and any silent API-key fallback.
- [ ] Dynamic client registration (no client key/secret), PKCE loopback callback
      `http://127.0.0.1:<any-port>/auth/callback`, scopes `openid profile email offline_access
      resource.invoke chatgpt.tokens.use.direct`, `store:false` + streaming.
- [ ] Plan/free model list from the plan endpoint (not `/v1/models` API catalog); include Luna
      when the plan offers it.
- [ ] Separate token store from Hermes API keys — prove that removing API keys from Hermes does not
      affect Hermex ChatGPT OAuth.
- [ ] Regression tests: no client ID gate, no silent API fallback, token refresh, model list.
- [ ] Live verify (owner browser login only if needed — ask, don't fake). Target `v1.1.2-p4-rs`
      after regression + full harness + live proof.

## P0 — desktop bugs (checkpoint findings, fix after SIWC)

### Bug A — sidebar / session-list stale scopes (hypothesis-stage evidence)

- [x] Read-only evidence gathered. Owner's running desktop: PID 6332 exited on its own ~02:41;
      fresh `hermex.exe desktop` at 04:19:19 PID 45856, then PID 22256 (heartbeat healthy,
      `stalls=0`, `reloads=0`). Never touched. Electron `Hermes.exe` PID 37804 (03:11, checkout
      `355e5a7bde`) also untouched.
- [x] Earlier 03:03 WebView2 localStorage copy (lossy: compressed leveldb) showed only conn-2
      snapshot `hermes.desktop.sidebar.snapshot.v1.registry%3Aconn-2...|all`; **fresh 04:22 copy
      shows the index + both `local|all` (19 rows, profile default, conn local, savedAt
      1798708763968) and conn-2 scope (savedAt 1798708773118)**. `hermex.connections` IS present
      (compressed, in 000844.ldb). So "missing local snapshot" is not solid evidence.
- [x] Fresh boot log: local primary published → conn-2 secondary takes active
      (`active key=conn:conn-2::murphy via=secondary conn=conn-2 profile=murphy`,
      `published connection=conn-2`) → then a crossed `conn:local::murphy via=secondary` route →
      `gateway-close role=secondary conn=local profile=default ... pruned idle route` → local
      default republished. Sidebar requests in the log are all `recents_profile=all`: 100 local,
      22 conn-2; conn-2 sidebar calls took 9.6–26.7 s and one `/api/profiles` hit 60 s ×3 timeout
      (remote slowness widens the race window).
- [x] Code map: upstream v1.1.1 `store/sidebar-snapshot.ts` keys snapshot by machine+profile;
      `use-session-list-actions.ts` refreshSessions guards on profile + `gatewayActivationEpoch`
      and retargets snapshot to the connection serving the next attempt (advisor: connection guard
      already exists — do NOT design the fix on "owns() only checks profile"). Overlay hook
      `use-sidebar-background-refresh.ts` (also in upstream v1.1.1 as uncommitted working-tree
      change; hook file not in v1.1.1 HEAD) revalidates on (connectionId, profile, pathname), focus,
      15 s poll; it calls `syncAllProfileAvatarsFromGateway({connectionId, profile})`.
      `use-background-sync.ts:1485` also calls it on (activeConnectionId, activeGatewayProfile).
      "Click + refreshes pfp" matches avatar sync. The crossed `conn:local::murphy` request in the
      fresh log is the prime lead (some surface asks for remote profile `murphy` on `local`).
- [ ] Next (after SIWC): find who requests `(local, murphy)` (grep profilePickConnectionId /
      resolveNewChatOwnerRoute / restore path), confirm the scope-mixing bug at that boundary,
      reproduce isolated, fix in overlay (minimal), regression test, live proof.

### Bug B — backend p2 / frontend p3 update blindness (checkpoint findings)

- [x] Installed `hermex.exe` = `v1.1.2-p3-rs` (SHA `747ed3ab…`, 62,434,304 bytes, mtime
      06:25:58, ctime 01:40:55). Backups: `.old` = `v1.1.0`; `.pre-v1.1.2-p2-rs.bak` =
      `v1.1.2-p1-rs`; `.pre-release-local-p2.bak` = `v1.1.2-p2-rs` (84,488,417 bytes).
- [x] `hermex update --check` on installed p3 → "already up to date (v1.1.2-p3-rs, release
      v1.1.2-p3-rs)". `update.log` last successful self-update = `v1.1.2-rs` (Dec 29); no
      p1/p2/p3 self-update entry; `update --yes` os error 32 (binary locked by running process),
      p3 exe restored by direct copy 01:40:55.
- [x] Tauri `hermes:app:version` (lib.rs:400) returns one `build_version()` for version/
      appVersion/clientVersion/backendVersion → running p3 process reports p3 everywhere.
      Bridge `getVersion` (desktop-bridge.js:258) uses remote `remoteVersionFor` only when
      `scope.connectionId !== 'local'`; remote conn-2 pop-os: `~/.local/bin/hermex` wrapper →
      `~/.local/lib/hermex/hermes-agent-rs` = v1.0.8 (Dec 21), python `hermes` = 1.1.2, HTTP
      127.0.0.1:9122/api/status version 1.1.2. No `p2-rs` string in owner profile/WebView2 data
      (only old GitHub cache URLs). Tauri never sets `bundleSwapPending`/`bundleOutOfSync`
      (renderer VersionBundleNotice reads them from DesktopVersionInfo; Electron sets them, Tauri
      doesn't).
- [x] Advisor: frame cause as running-vs-installed skew, expected to be proven with a renamed-exe
      simulation; keep to one primitive (on-disk `--version` vs `build_version()`), surfaced as
      `bundleSwapPending` plus CLI `--check`/update message; heartbeat already carries `pid`.
- [ ] Next: implement running-vs-on-disk skew detection + regression tests (rename-aside simulation;
      overwriting a running Windows exe fails with sharing violation, so the sim must rename first),
      then live proof isolated.

### Renderer saturation / unresponsive window

- [x] Owner's PID 6332 log: heartbeat `healthy:false`, `stalls=8`, stalls 20–21 s, `/api/profiles`
      max 41,305 ms (60 s ×3 timeouts → `refreshProfiles failed after 3 attempt(s)`), conn-2
      sidebar 9.6–26.7 s, `/api/cron/jobs` 23.5 s, `/api/git/status` 11.4 s. Fresh 04:19 launch is
      healthy so far (`stalls=0`), conn-2 still 2–6.5 s per call.
- [ ] Next (after SIWC): prove cause (remote conn-2 slowness + main-thread blocking?) before fix.

## Handoff to Murphy — state written (not builder's lane)

- [x] `docs/HANDOFF-HERMEX-WEBSITE-BACKEND-MURPHY.md` (pop-os site, tunnel, DNS, Hermex-Backend
      contents); tasklist + CHANGELOG committed in `5cf02d8`.
- [ ] (Murphy) website copy fallbacks, `release.json` upstream_version mismatch, `hermexagent.online`
      DNS (ingress configured, no record, cert scoped to vonix.network), deploy decision for
      `Desktop/Hermex-Backend`.

## Done / shipped (for the record)

- [x] `v1.1.2-p3-rs` published + installed + verified (tag `a737639`; release 2026-12-31T06:27:56Z;
      CI 52913701629 / 52913701560; main CI 52915707818 / windows-install-e2e 52915707750; harness
      13/13 surfaces, 303 passed, 0 failed, 3 external; installed SHA-256 `747ed3ab…`).
- [x] Post-publish truth docs commit `57f5869`; brand-audit ratchet 233/233 (`3549f4f`); checkout
      commit `355e5a7bde` kept; Murphy handoff docs commit `5cf02d8`.

## P1 — providers (toward 1.1.2 final)

- [ ] Deploy provider 400 empty-tools proof + fix; Refresh-Models never empties; API keys
      first-class + pricing docs; OpenRouter PKCE verify; Copilot device flow (owner client ID);
      OAuth-gating docs; Hermex Router coming-soon.
- [ ] Resolve OpenAI 429 quota/billing on `gpt-5.6-luna` (owner-account state; note SIWC plan
      models may avoid this).

## P1 — docs

- [ ] Expand AGENTS.md into full agent guide; `docs/README.md` index; fold MINIMAX-HANDOFF/SUPPLEMENT
      into docs; cross-links; README/PORT_STATUS stale claims.

## Deferred past 1.1.2 (needs owner ratification)

- GPUI pixel-perfect lane; Hermex Cloud/Auth/website deployment; radio; notifications repoint;
  installer GUI/TUI; signing (Store/MSIX publisher undecided).

## Open owner decisions

- Rust Anything `size` waiver (passed:false on size only; waiver request in
  `docs/RUST-ANYTHING-SIZE-WAIVER-REQUEST.md`) — not self-waived.
- "Agent reads SOUL and identifies as Hermes" vs current SOUL.md ("You are Hermex…"), and what
  "System.md" refers to.

## Gate — 1.1.2 final (no `-p`)

- [ ] Full codebase review + zero-untested sweep + fix everything found + changelog; then bump 1.1.2,
      publish, install, verify live.
