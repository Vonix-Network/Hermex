# Hermex tasklist — checkpoint Dec 31, 2026 ~05:40 EST (owner: Pargon)

Work is moving to the other desktop. This file is the accurate handoff state. Nothing below is
claimed done without proof. Consult the M4 advisor before plans and before declaring done. Changelog
every change. Verify live in the owner's surface (isolated profile), never from CI alone. Never
close, kill, repack, or modify the owner's running Hermex/Hermes/browser/MiniMax instance.

## Current repo state

- Branch `main`, HEAD `74ab01b` (docs checkpoint), pushed to origin. Tracked tree clean; only
  untracked scratch files exist (see "Untracked files" at the end).
- Latest release: `v1.1.2-p3-rs` published, installed, verified (installed `hermex.exe` SHA-256
  `747ed3ab…`, reports `Hermex v1.1.2-p3-rs`).
- **No code changes were made since `5cf02d8` (03:23) / `74ab01b` (05:2x)** — the SIWC / providers /
  update-screen / Claude work below is at mapping/planning stage only.

## (1) Sign in with ChatGPT (SIWC) OAuth — mapped only, NO code written yet

Owner requirement: dynamic client registration, PKCE loopback
`http://127.0.0.1:<any-port>/auth/callback`, scopes `openid profile email offline_access
resource.invoke chatgpt.tokens.use.direct`, `store:false` + streaming. NO client key/secret
required, NO API-key fallback, plan/free model list from the plan endpoint (not API catalog), Luna
included if the plan offers it. Removing API keys from Hermes must NOT affect Hermex ChatGPT OAuth
(separate token store) — prove it. Regression tests: no client ID gate, no silent API fallback, token
refresh, model list. Live verify (owner browser login only if needed — ask, don't fake).

Root cause, current code (read-only mapping done):
- `src/provider/runtime.rs:926-938` `codex_oauth_client_id` / `missing_codex_oauth_client_id`:
  device flow REQUIRES a caller/profile/env client ID (`HERMEX_CODEX_OAUTH_CLIENT_ID`); error text
  explicitly says "Hermex does not bundle any public CLI OAuth client ID" and suggests
  `OPENAI_API_KEY` (the API-key fallback path the owner wants removed for SIWC).
- `src/cli/auth.rs:407-412`: `--browser` (PKCE) returns "The browser PKCE flow is not available in
  this build; rerun without --browser to use device code." — no loopback PKCE exists.
- Device flow only: `codex_request_device_code` (`auth.openai.com/api/accounts/deviceauth/usercode`,
  `/codex/device`) and `codex_poll_device_code` (redirect `{issuer}/deviceauth/callback`), tokens
  exchanged at `https://auth.openai.com/oauth/token` with `client_id`, `code=`, `redirect_uri`,
  `code_verifier` — no dynamic registration (`/oauth/register`) anywhere.
- Models: `codex_available_models` (`runtime.rs:1251`) calls
  `https://chatgpt.com/backend-api/codex/models?client_version=99.0.0` with headers
  `Authorization`, `User-Agent: codex_cli_rs/0.0.0 (Hermes Agent)`, `originator: codex_cli_rs` plus
  `codex_account_headers`; fallback `DEFAULT_CODEX_MODELS` = gpt-6-sol, gpt-6-luna, gpt-5.6-sol,
  gpt-5.6-terra, gpt-5.6-luna. This is what needs replacing with the plan endpoint + plan/free list
  (Luna if plan offers).
- Token store: `OAuthTokenStore::new(home, "openai-codex", TokenLayout::Nested)` writes
  `~/.hermex/auth.json` under `providers.openai-codex` (plus `auth_mode: chatgpt`); refresh via
  `codex_refresh_stored_tokens` (`runtime.rs:1396`, currently requires client ID at 1409). The
  owner's Hermes app uses a different home (`~/.hermes`), so separation is structural — must be
  proven with a test that removes/ignores Hermes API keys (`OPENAI_API_KEY`,
  `CUSTOM_ENDPOINT_OPENAI_API_KEY`) and still resolves the Hermex ChatGPT token.
- Upstream reference: searched upstream v1.1.1/tree — only docs + `hermes_cli/tools_config_post_setup.py`
  mention `chatgpt.tokens.use.direct` / `Sign in with ChatGPT` (those are MCP OAuth examples, not
  SIWC). A targeted search is still needed for the upstream SIWC loopback/registration reference
  (was running when work paused; the broad scan was slow, use targeted grep).

Exact next step: (a) find upstream SIWC reference if any, else design from the owner's spec; (b)
implement dynamic client registration + PKCE loopback listener on `127.0.0.1:<ephemeral-port>`
callback `/auth/callback`, scopes `openid profile email offline_access resource.invoke
chatgpt.tokens.use.direct`, `store:false` + streaming on requests; (c) remove the client-ID gate
for SIWC and remove any silent API-key fallback; (d) plan-endpoint model list (Luna when offered);
(e) tests: no client ID gate, no silent API fallback, token refresh, model list; (f) prove API-key
removal from Hermes doesn't affect Hermex ChatGPT OAuth; (g) live verify isolated (ask owner for
browser login only if needed); (h) changelog; target `v1.1.2-p4-rs`.

## (2) UI-first providers — audit NOT started, no terminal references removed yet

Owner requirement (new steer): providers must be set up entirely in the UI; audit ALL terminal/CLI
references in the Hermex UI (provider setup, auth, update, errors, empty states, help) and replace
with in-app UI flows; terminal only as an optional clearly-labeled advanced fallback. Report the
audit list of terminal mentions removed plus proof.
- Known terminal references found so far (code, not yet audited in UI): bridge
  `probeLocalBackend` error "Hermex backend service not wired yet"; Shell update messages mention
  `hermex update --yes` and "Run `hermex update --yes` in a terminal" (`desktop/tauri/src/shell.rs`
  lines ~435-500, `desktop-bridge.js` update strings and "Hermex CLI is installed on the remote
  host"); providers/components likely contain "set ... in .env" hints.
Exact next step: run a full audit over `desktop/renderer-patches/**` + `desktop/bridge/*.js` +
`desktop/tauri/src/*.rs` + `src/web_*.rs` error strings for terminal/CLI wording, list each
(user-visible string, file:line, replacement in-app flow), then replace.

## (3) Animated update screen (Hermes parity) — NOT started

Owner requirement: official Hermes has an update screen with animation Hermex is missing; implement
animated update screen (checking/downloading/installing/restart states, progress, version from→to,
error/retry in UI) wired to the real `hermex update` mechanism, and fix backend/frontend version
mismatch detection.
- Existing UI: `desktop/renderer-patches/apps/desktop/src/components/update-status.tsx`
  (`VersionHero`, `VersionBundleNotice`, `UpdateStatusCard`, `useUpdateStatusView`) — status text
  only, no animation; `$updateStatus` / `$backendUpdateStatus` in store/updates; bridge
  `updates: { check, apply }` → Tauri `updates_check` / `updates_apply` (`shell.rs:489+` runs
  `hermex update --yes --no-gateway-restart` and classifies output; no streaming progress).
- Backend/frontend version mismatch detection is Bug B below (design: on-disk `--version` vs
  `build_version()`, `bundleSwapPending`, CLI message).
Exact next step: read Hermes update screen source in the checkout
(`C:\Users\Richard\AppData\Local\hermes\hermes-agent\apps\desktop\src`) for the animation /
state machine, port via `desktop/renderer-patches/`, wire to the real updater (progress events from
`hermex update`), add regression tests.

## (4) Claude parity: local import of user's own Claude Code token/setup-token — NOT started

Owner requirement: reuse what Hermes had — local import of the user's own Claude Code token/setup
token, user-supplied only, clear account-risk warning label in UI, no bundled credentials, no client
impersonation in release; API key and OpenRouter lanes remain clearly labeled alternatives.
- Mapped: Hermex already imports Codex CLI tokens (`codex_import_cli_tokens` reading
  `~/.codex/auth.json`) and Qwen creds (`~/.qwen/oauth_creds.json`, `provider/auth.rs:2313`);
  no Claude Code import found yet (`~/.claude/.credentials.json` / setup token). Checkout Hermes has
  the reference.
Exact next step: locate Hermes' Claude Code import in the checkout, port with warning UI copy,
tests (no bundled creds, no impersonation, import uses user's own token only).

## (5) P0 desktop bugs — status, evidence, exact next step

### Bug A — sidebar / session-list stale scopes — evidence gathered, fix NOT designed

Owner symptom: first start shows Murphy (149 old chats, stale pfp); clicking + refreshes pfp and
chats; then local Hermex loses its sessions (19) until opening a new conversation reveals them.

Evidence (read-only; owner processes untouched):
- Owner's `hermex.exe desktop` PID 6332 exited on its own ~02:41; fresh launches 04:19:19 PID 45856
  and later PID 22256 (heartbeat healthy, `stalls=0`). Electron `Hermes.exe` PID 37804 (03:11,
  checkout `355e5a7bde`) also untouched.
- Earlier 03:03 WebView2 localStorage copy was lossy (leveldb is Snappy-compressed): showed only
  conn-2 snapshot. Fresh 04:22 copy has the index + both `local|all` (19 rows, profile default,
  conn local, savedAt 1798708763968) and `registry:conn-2...|all` (savedAt 1798708773118), and
  `hermex.connections` IS present (compressed, in 000844.ldb). So "missing local snapshot" is NOT
  solid evidence.
- Fresh boot log order: local primary published → conn-2 secondary becomes active
  (`active key=conn:conn-2::murphy via=secondary conn=conn-2 profile=murphy`,
  `published connection=conn-2`) → crossed `conn:local::murphy via=secondary` route →
  `gateway-close role=secondary conn=local profile=default ... pruned idle route` → local default
  republished. Sidebar requests in the whole log are all `recents_profile=all`: 100 local, 22
  conn-2; conn-2 sidebar took 9.6–26.7 s, one `/api/profiles` 60 s ×3 timeout.
- Code: upstream v1.1.1 `store/sidebar-snapshot.ts` keys by machine+profile;
  `use-session-list-actions.ts` refreshSessions guards on profile + `gatewayActivationEpoch` and
  retargets snapshot to the serving connection (advisor: connection guard already exists — do NOT
  design on "owns() only checks profile"). Overlay hook
  `use-sidebar-background-refresh.ts` (same file exists as uncommitted working-tree change in
  upstream v1.1.1; not in v1.1.1 HEAD) revalidates on (connectionId, profile, pathname), focus,
  15 s poll, and calls `syncAllProfileAvatarsFromGateway({connectionId, profile})`.
  `use-background-sync.ts:1485` also calls it with (activeConnectionId, activeGatewayProfile).
  "Click + refreshes pfp" matches avatar sync.
- Prime lead: who requests `(local, murphy)` (the crossed route in the fresh boot log)?

Exact next step: trace the `conn:local::murphy` request origin (grep
`profilePickConnectionId` / `resolveNewChatOwnerRoute` / restore path in upstream renderer),
confirm scope mixing at that boundary, reproduce isolated (temp profile + isolated exe), fix
minimally via `desktop/renderer-patches/`, regression test, live proof. Do not use the lossy 03:03
copy as evidence.

### Bug B — backend p2 / frontend p3 update blindness — findings complete, fix NOT written

Evidence:
- Installed `hermex.exe` = `v1.1.2-p3-rs` (SHA `747ed3ab…`, 62,434,304 bytes; mtime 06:25:58,
  ctime 01:40:55). Backups: `.old` = `v1.1.0`; `.pre-v1.1.2-p2-rs.bak` = `v1.1.2-p1-rs`;
  `.pre-release-local-p2.bak` = `v1.1.2-p2-rs` (84,488,417 bytes).
- `hermex update --check` on installed p3 → "already up to date (v1.1.2-p3-rs, release
  v1.1.2-p3-rs)". `update.log` last successful self-update = `v1.1.2-rs` (Dec 29); no p1/p2/p3
  entry; `update --yes` failed os error 32 (locked binary); p3 restored by direct copy 01:40:55.
- Tauri `hermes:app:version` (`desktop/tauri/src/lib.rs:400`) returns one `build_version()` for
  version/appVersion/clientVersion/backendVersion. Bridge `getVersion` (`desktop-bridge.js:258`)
  uses remote `remoteVersionFor` only when `scope.connectionId !== 'local'`. Remote conn-2
  pop-os: `~/.local/bin/hermex` wrapper → `~/.local/lib/hermex/hermes-agent-rs` = v1.0.8 (Dec 21);
  python `hermes` = 1.1.2; HTTP 127.0.0.1:9122/api/status version 1.1.2. No `p2-rs` string in
  owner profile/WebView2 data (only old GitHub cache URLs). Tauri never sets
  `bundleSwapPending`/`bundleOutOfSync` (Electron sets them; Tauri doesn't).
- Advisor: frame as running-vs-installed skew; single primitive = on-disk `--version` vs
  `build_version()`, surfaced as `bundleSwapPending` + CLI `--check`/update message; heartbeat
  already carries `pid`.

Exact next step: implement running-vs-on-disk skew detection in `shell.rs` / `lib.rs` + CLI
`update --check` message + bridge fields, regression tests (rename-aside simulation; overwriting a
running Windows exe fails with sharing violation so the sim must rename first), isolated live proof.

### Renderer saturation / unresponsive window — evidence, cause NOT proven

- Owner PID 6332 log: heartbeat `healthy:false`, `stalls=8`, stalls 20–21 s, `/api/profiles` max
  41,305 ms (60 s ×3 timeouts → `refreshProfiles failed after 3 attempt(s)`), conn-2 sidebar
  9.6–26.7 s, `/api/cron/jobs` 23.5 s, `/api/git/status` 11.4 s. Fresh 04:19 launch healthy
  (`stalls=0`), conn-2 still 2–6.5 s/call.
Exact next step: prove cause (remote conn-2 slowness + main-thread blocking) before fix.

## Handoff to Murphy (website/backend — not builder's lane)

- `docs/HANDOFF-HERMEX-WEBSITE-BACKEND-MURPHY.md` committed (`5cf02d8`): pop-os `~/DEV/hermex-site`
  (not git; `hermex-site.service` 127.0.0.1:9170; tunnel `cloudflared-hermex.service` /
  `hermex.yml`; `release.json` at v1.1.2-p3-rs with `upstream_version` mismatch vs pin v1.1.1;
  stale `index.html` fallbacks `21 MB`, `27 of 65`, old tags), `hermexagent.online` DNS absent
  (ingress configured; cert scoped to vonix.network), `Desktop/Hermex-Backend` (git `1bac88a`, 6
  commits, no remote, never deployed, 46 tests). Open for Murphy: copy fixes, DNS, deploy decision.

## Open owner decisions

- Rust Anything `size` waiver (passed:false on size only; `docs/RUST-ANYTHING-SIZE-WAIVER-REQUEST.md`)
  — not self-waived.
- "Agent reads SOUL and identifies as Hermes" vs current SOUL.md ("You are Hermex…"), and what
  "System.md" refers to.
- OpenAI 429 quota/billing on `gpt-5.6-luna` (owner-account state; SIWC plan models may avoid it).

## Done / shipped (for the record)

- `v1.1.2-p3-rs` published + installed + verified (tag `a737639`; release 2026-12-31T06:27:56Z;
  CI 52913701629 / 52913701560; main CI 52915707818 / windows-install-e2e 52915707750; harness
  13/13 surfaces, 303 passed, 0 failed, 3 external; installed SHA-256 `747ed3ab…`).
- Docs commits: `57f5869` (p3 release truth), `5cf02d8` (Murphy handoff), `74ab01b` (desktop-bug
  checkpoint + SIWC plan). Brand-audit ratchet 233/233 (`3549f4f`). Checkout commit `355e5a7bde`
  kept.

## Untracked scratch files in repo root (NOT committed; do not commit)

`Hermex-main.zip`, `MINIMAX-HANDOFF.md`, `MINIMAX-SUPPLEMENT.md`, `PROMPT.md`, `PROMPT-v2.md`,
`desktop/tauri/Cargo.lock`, `desktop/tauri/gen/`, `dist/`, `dragon-manual/`,
`g00000000000*.jsonl` (copied session snapshot lines), `parity/rust-anything/*.meta`,
`scripts/harness/__pycache__/`.
