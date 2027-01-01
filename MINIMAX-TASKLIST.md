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

## Paused checkpoint — UI-first providers (worker 2, `worker/ui-first-providers`)

Owner order: PAUSE NOW. State below is the **audit phase**; **no code change was made** — the
worktree tree was clean at pause time apart from this checkpoint's docs (`MINIMAX-TASKLIST.md`,
`CHANGELOG.md`).

### Lane / worktree

- Worktree `C:\Users\Pargon\Desktop\Hermex-wt-ui`, branch `worker/ui-first-providers`, based on
  `7de7b7c`. Main repo `Hermex-OMP` and the other worktrees were not edited by this lane.
- Brief: `C:\Users\Pargon\Desktop\venix-workers\brief-ui.md`.

### Files changed

- `MINIMAX-TASKLIST.md` (this section), `CHANGELOG.md` (checkpoint entry). No source file touched.

### Audit done — terminal/CLI references found (NOT yet removed)

Full inventory of user-visible strings that still tell the user to use a terminal/CLI. Counted by
distinct string sites (a site = one user-visible sentence/field): **54 sites** in 4 groups.

**Group 1 — renderer onboarding / providers copy (42 sites)**

- `desktop/renderer-patches/apps/desktop/src/i18n/en_onboarding.ts:53` —
  `flowSubtitles.external`: 'Sign in once in your terminal, then come back to chat'
- `.../i18n/en_onboarding.ts:76` — `externalPending`: "…Run this command in a terminal, then come
  back and pick \"I've signed in\""
- `.../i18n/en_onboarding.ts:78` — `qwenOAuthDiscontinued`: "…Run this command in a terminal, pick
  an API-key Qwen provider…"
- `.../i18n/en_onboarding.ts:95` — `cliSignIn.runYourself`: 'Prefer the terminal? Run the command
  yourself'
- `desktop/renderer-patches/apps/desktop/src/store/onboarding.ts:375` — `WEBAPP_LOCAL_RUNTIME_DOWN`:
  "…or run `hermes model` in a terminal, or choose another model."
- `.../store/onboarding.ts:1691` — `recheckExternalSignin` failure: "Run \`${provider.cli_command}\`
  in a terminal first."
- `desktop/renderer-patches/apps/desktop/src/app/settings/cloud-machines-copy.ts` — **32 sites**
  (4 each in de/es/fr/ja/zh/zh-Hant/ru/ar): every `scopeRequiredHint`, `signInAgain`,
  `insufficient_scope`, `portal_signin_required` and `unknown_account` message embeds the CLI
  fallback, e.g. l.222 (de) "Melde dich erneut bei Nous an (Anbieter-Einstellungen oder \`hermex
  auth add nous\`)"; l.606 (zh) "请重新登录 Nous（在提供商设置中，或运行 \`hermex auth add nous\`）".
- `desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.tsx` — the terminal
  *flow*, not just copy: `useCanRunInTerminal()` (l.78-85), `connectedRowModel`'s
  `terminalDisconnect` (l.614) with the `Terminal` trail icon (l.609), the "disconnect … in
  terminal" aria-label (l.705), the `copy.disconnectInTerminal` tip (l.731) and
  `handleTerminalDisconnect` (l.929-961) which runs `provider.disconnect_command` in the embedded
  terminal. This is the last provider path that *requires* a terminal.
- `desktop/renderer-patches/apps/desktop/src/components/onboarding/providers.tsx:187` — the
  `ProviderRow` trail renders `Terminal` for `flow === 'external'` providers.

**Group 2 — Tauri shell updater copy (7 sites)**

- `desktop/tauri/src/shell.rs:435` — "Self-update failed (exited with {status_label}). Run
  \`hermex update --yes\` in a terminal."
- `desktop/tauri/src/shell.rs:437` — "Self-update failed: {tail}. Run \`hermex update --yes\` in a
  terminal."
- `desktop/tauri/src/shell.rs:479-481` — `"command": "hermex update --yes"` + "The updater
  finished without replacing the installed Hermex binary… Run \`hermex update --yes\` in a terminal
  and check its output."
- `desktop/tauri/src/shell.rs:496-498` — `"command"` + "Could not resolve the running Hermex
  binary: {error}. Run \`hermex update --yes\` in a terminal."
- `desktop/tauri/src/shell.rs:511-513` — `"command"` + "Could not start the updater: {error}. Run
  \`hermex update --yes\` in a terminal."

**Group 3 — bridge copy (3 sites)**

- `desktop/bridge/desktop-bridge.js:1383` and `:1815` — "Profile archive export is managed by the
  Hermex CLI."
- `desktop/bridge/desktop-bridge.js:1495` — `update_command: 'hermex update --yes
  --no-gateway-restart'` (the field the update overlay shows as a command to run).

**Group 4 — backend web error strings (2 sites)**

- `src/web_server.rs:1776` — "Not signed in to Codex. Run \`hermex auth add openai-codex --type
  oauth\`." (raised by `codex_models_for_home`; surfaces in the model picker).
- `src/web_server.rs:3530` — "{provider_id} uses an external CLI; run \`hermex auth add
  {provider_id}\` manually" (the OAuth start route's answer when a provider has no in-app sign-in).

Near-misses deliberately NOT counted (data/technical, not instructions to the user): the
`cli_command` fields at `src/web_server.rs:3006/3011/3016/3021/3027/3060` (they feed the card's
optional advanced-fallback command), `src/web_profiles.rs:937` (`hermes -p <name> auth add`),
`src/web_profiles.rs:1833/1935` (`hermes setup` command payloads), `src/web_cloud.rs:63` ("use the
Hermes Cloud portal or CLI"). Flagged for the integrator, not changed here.

### What remains (next step, in order)

1. **Renderer copy sweep**: replace the Group-1 strings with in-app wording — "Sign in under
   Settings → Providers", "Update in app", "Settings → Providers → API keys" — and drop the
   "run … in a terminal" instructions. The 32 `cloud-machines-copy.ts` sites are one pattern × 8
   locales → one pattern edit each.
2. **External provider flow**: `handleTerminalDisconnect` is the last flow that *requires* a
   terminal. Make the primary action an in-app removal where the backend can do it
   (`DELETE /api/providers/oauth/{id}` already handles `anthropic`; `claude-code` and other
   external providers answer 400 "cannot be disconnected automatically") and keep the terminal
   command only as an explicitly labeled "Advanced: run the command yourself" disclosure. The
   `Terminal` trail icons (`providers-settings.tsx:609`, `components/onboarding/providers.tsx:187`)
   become `ChevronRight` once the flow is in-app.
3. **Updater copy**: Group 2/3 → "The update failed. Try Update again in the app."; keep
   `update_command` only as a labeled advanced fallback.
4. **Backend strings**: Group 4 → name the in-app action ("Sign in to ChatGPT under Settings →
   Providers"); `cli_command` stays as data for the optional advanced fallback.
5. **Provider catalog = real runtime state**: `oauth_catalog_route` (`src/web_server.rs:2986-3119`)
   already derives `status.logged_in` from `auth.json` + env keys. Gap: the card exposes only
   `logged_in` (no `error`/`expired`/`signed_out`), and the renderer's `providerSignedIn()` treats
   any `logged_in` as connected. A real per-provider state field is needed (configured /
   signed-in / error) so the list can never show a mock state.
6. **SIWC seam (worker 1 dependency)**: the UI needs a `flow: 'pkce'` provider card driven by the
   existing `POST /api/providers/oauth/{id}/start` route (`src/web_server.rs:3567`+ handles
   `submit`/`poll`). Worker 1 owns the OAuth backend; this lane only wires the card to the
   existing routes/types. **Interface needed from worker 1**: (a)
   `/api/providers/oauth/openai-codex/start` answers `{"flow":"pkce","auth_url":"http://127.0.0.1:<port>/auth/callback",…}`
   with no client-id gate; (b) the provider card carries the plan's real model list. No OAuth code
   was written here.

### Tests / checks run + results

- `git status --short` → clean (before this checkpoint's docs). Branch `worker/ui-first-providers`
  at `7de7b7c`.
- Audit greps (read-only) over `desktop/renderer-patches/**`, `desktop/bridge/**`,
  `desktop/tauri/src/*.rs`, `src/web_*.rs`, `src/web_server.rs`; every site listed above was
  opened and read, not just grep-matched.
- **Rust build/test: BLOCKED on this host.** `cargo build --tests --offline` fails with
  "An Application Control policy has blocked this file. (os error 4551)" when Cargo executes a
  dependency build script (`proc-macro2`, `zerocopy`, `thiserror`, `chrono-tz`). Reproduced in
  three target dirs (worktree `target/`, `%TEMP%\hermex-wt-ui-target`). A standalone `rustc`
  binary runs, and a build-script exe copied from the integrator tree runs, so the block hits
  *newly created* executables in those dirs (WDAC / Smart App Control), not the toolchain.
  → **No `cargo test` could run in this lane**; a Rust regression test for the changed backend
  strings still has to be run by the integrator / CI.
- **Node/pnpm are not installed** on this host (`node: command not found`), so the renderer vitest
  suite and `desktop/bridge/desktop-bridge.test.mjs` could not run either. Regression coverage must
  therefore be a source-level guard: a Rust test that reads the shipped UI strings
  (`desktop/renderer-patches/**`, `desktop/tauri/src/shell.rs`, `desktop/bridge/desktop-bridge.js`)
  and fails on terminal-instruction patterns, plus the existing bridge test for bridge strings —
  runnable in CI.

### Blockers

- **WDAC / Smart App Control blocks cargo build scripts on this host** → no local Rust test run
  (blocker for "tests green" evidence; integrator/CI must run them).
- **No Node/pnpm** → no local renderer test run; use a source-level guard test.
- **Upstream renderer is not vendored**: `desktop/renderer-patches/**` is an overlay copied over the
  pinned upstream `v1.1.1` tree at build time (`desktop/scripts/apply-renderer-patches.mjs`), and
  the upstream checkout (`C:/Users/Richard/tools/hermes-v111`) is not on this machine → the overlay
  cannot be type-checked locally. New i18n keys in `en_onboarding.ts` must also exist in upstream's
  `Translations['onboarding']` type or the upstream build fails → **prefer rewording existing string
  fields** over adding new keys, or confirm the upstream type first.

### Next step (resume)

Step 1+2 (renderer copy sweep + external-provider in-app removal) in one commit; step 3+4 (updater
+ backend copy) in a second; step 5 (real runtime state in the catalog) with a Rust test; then
step 6 (SIWC card) once worker 1's route answers `flow: "pkce"`.
