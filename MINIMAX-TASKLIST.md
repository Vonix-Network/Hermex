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

## (2) UI-first providers — DONE on `worker/ui-first-providers` (audit + removal)

Owner requirement (new steer): providers must be set up entirely in the UI; audit ALL terminal/CLI
references in the Hermex UI (provider setup, auth, update, errors, empty states, help) and replace
with in-app UI flows; terminal only as an optional clearly-labeled advanced fallback. Report the
audit list of terminal mentions removed plus proof.
- **DONE** on branch `worker/ui-first-providers` (worktree `C:\Users\Pargon\Desktop\Hermex-wt-ui`).
  The full audit inventory (54 sites, with file:line and the replacement for each) is in the
  "Paused checkpoint — UI-first providers" section below; every one of those sites is now removed
  or replaced with in-app wording. The before/after per site is in `CHANGELOG.md` → "UI-first
  providers".
- **Proof**: the new source-level guard `tests/ui_first_providers.rs` reads the shipped UI strings
  and fails if any of them tells the user to open a terminal or run a command (4 passed / 0 failed);
  `cargo test --test oauth_seam` (1 passed) and `--test nous_removed` (5 passed) still pass with the
  new `status.state` field; `cargo check --lib` passes.
- **Also done**: the provider catalog now reports the provider's REAL runtime state
  (`status.state` = `signed_in` / `configured` / `error` / `signed_out`, derived from the credential
  store and the environment) so no card can show a mock "connected" state, and the renderer's
  `providerSignedIn()` treats that field as authoritative.
- **Still open for the integrator**: the upstream renderer's own "Update from your terminal" manual
  view title (upstream component, not overlay code); the renderer vitest suite and the Tauri crate
  build (CI-only on this host); and the SIWC seam (worker 1's backend).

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

**RESUMED and COMPLETED** (owner authorized the resume). The audit below is the record
of what was found; every site it lists has now been removed or replaced with in-app wording —
see the CHANGELOG entry "UI-first providers" for the before/after per site. The inventory is
kept because it is the regression reference for the new guard test.

### Lane / worktree

- Worktree `C:\Users\Pargon\Desktop\Hermex-wt-ui`, branch `worker/ui-first-providers`, based on
  `7de7b7c`. Main repo `Hermex-OMP` and the other worktrees were not edited by this lane.
- Brief: `C:\Users\Pargon\Desktop\venix-workers\brief-ui.md`.

### Files changed

The audit phase touched only the two docs. The completed implementation changes:

- `desktop/renderer-patches/apps/desktop/src/i18n/en_onboarding.ts` — onboarding sign-in copy.
- `desktop/renderer-patches/apps/desktop/src/store/onboarding.ts` — local-runtime + external sign-in copy.
- `desktop/renderer-patches/apps/desktop/src/app/settings/cloud-machines-copy.ts` — 32 locale sites.
- `desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.tsx` — terminal removal path removed.
- `desktop/renderer-patches/apps/desktop/src/components/onboarding/providers.tsx` — Terminal trail + real `state`.
- `desktop/renderer-patches/apps/desktop/src/types/hermes.ts` — `status.state` + `disconnect_command` doc.
- `desktop/renderer-patches/apps/desktop/src/app/chat/sidebar/section-states.tsx` — recovery command labelled advanced.
- `desktop/renderer-patches/apps/desktop/src/app/settings/providers-settings.terminal-disconnect.test.tsx` — NEW overlay test (in-app removal).
- `desktop/bridge/desktop-bridge.js` — CLI-ownership copy + SSH `update_command`.
- `desktop/tauri/src/shell.rs` — updater copy.
- `src/web_server.rs` — provider error copy + `status.state` in the catalog.
- `src/web_profiles.rs` — copied-subscription warning + `open-terminal` detail.
- `src/web_cloud.rs` — Cloud API 503 copy.
- `tests/ui_first_providers.rs` — NEW source-level guard.
- `MINIMAX-TASKLIST.md`, `CHANGELOG.md` — the checkpoint and the change record.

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

### Tests / checks run + results

Run on this host with the shared build target dir `C:/Users/Pargon/Desktop/hx-build-target`
(Smart App Control stayed ON; a fresh target dir cannot be used here — see Blockers).

- `cargo test --offline --test ui_first_providers` → **4 passed / 0 failed**
  (`shipped_ui_strings_never_instruct_a_terminal_or_cli_run`,
  `provider_setup_copy_points_at_the_in_app_action`,
  `the_terminal_tool_its_own_settings_still_mention_the_terminal`,
  `provider_catalog_status_is_derived_from_real_credentials`).
- `cargo test --offline --test oauth_seam` → **1 passed / 0 failed** (the CLI-login seam route).
- `cargo test --offline --test nous_removed` → **5 passed / 0 failed** (the provider catalog route:
  `web_provider_cards_show_hermex_router_coming_soon_without_local_nous` still passes with the
  new `status.state` field).
- `cargo check --offline --lib` → **PASS** ("Finished dev profile").
- `cargo check --offline --tests` → see the final report (all test targets compile).
- Renderer type-check / vitest: **NOT RUN** — no Node/pnpm on this host. The overlay is
  TypeScript that ships through `desktop/scripts/apply-renderer-patches.mjs`; the upstream
  checkout (`C:/Users/Pargon/Desktop/hermes-v111-ref`, v1.1.1 `4f198968`) IS present on this
  host and was used to verify the i18n type contract and the upstream test file names, but the
  vitest suite must run in CI.
- Tauri crate build/test: **NOT RUN** — Smart App Control blocks the newly built test binaries
  (see Blockers). CI-only.

### Blockers

- **Smart App Control / WDAC blocks newly created executables** on this host: a fresh cargo target
  dir cannot run a dependency build script ("An Application Control policy has blocked this file.
  (os error 4551)" — `proc-macro2`, `zerocopy`, `thiserror`, `chrono-tz`). The shared target dir
  `C:/Users/Pargon/Desktop/hx-build-target` (already warm from another lane) works, and that is
  what the runs above used. **SAC was not disabled and the block was not fought** — per the owner's
  instruction.
- **No Node/pnpm** → the renderer vitest suite and `desktop/bridge/desktop-bridge.test.mjs` cannot
  run locally; CI-only.
- **The upstream renderer's own copy for the manual-update view** (`apps/desktop/src/app/updates-overlay.tsx`,
  `updates.manualTitle` = "Update from your terminal") is upstream code, not overlay code.
  Overriding it means vendoring that component into the overlay — out of scope here; flagged in
  "What is still open".

### Status of each step (done / left)

1. **Renderer copy sweep** — DONE. The 4 onboarding i18n strings, the local-runtime notice and the
   external-sign-in failure now name the in-app action; the 32 `cloud-machines-copy.ts` sites lost
   the (dead) `hermex auth add nous` fallback.
2. **External provider flow** — DONE. The terminal-only removal path is gone from
   `providers-settings.tsx` and `components/onboarding/providers.tsx`; removal goes through the
   app's `DELETE /api/providers/oauth/{id}` route. (`disconnect_command` was never produced by the
   backend, so the path was already unreachable; it stays in the type as the optional advanced
   fallback.)
3. **Updater copy** — DONE. The Tauri updater messages name "Try Update again in the app"; the
   bridge's managed-SSH `update_command` is `null` (Hermex Desktop updates that remote itself).
4. **Backend strings** — DONE. `src/web_server.rs`, `src/web_profiles.rs` and `src/web_cloud.rs`
   name the in-app place instead of a CLI command.
5. **Provider catalog = real runtime state** — DONE. `GET /api/providers/oauth` gained
   `status.state` (`signed_in` / `configured` / `error` / `signed_out`), derived from the credential
   store and the environment; the renderer's `providerSignedIn()` treats it as authoritative.
6. **SIWC seam** — NOT DONE here, and deliberately: the OAuth backend belongs to worker 1. This
   lane wired the UI to the EXISTING routes/types only (`POST /api/providers/oauth/{id}/start`
   already answers the `pkce` / `device_code` / `cli_login` shapes the renderer knows). Nothing in
   this branch changes the SIWC provider id or the OAuth flow. **Interface still needed from
   worker 1** (unchanged): `POST /api/providers/oauth/openai-codex/start` must answer
   `{"flow":"pkce","auth_url":"http://127.0.0.1:<port>/auth/callback",…}` with no client-id gate,
   and the provider card must carry the plan's real model list. **Owner decision outstanding:** whether
   SIWC reuses the `openai-codex` provider id or gets its own — this lane did not pick one, and
   the legacy `openai-codex` device flow is untouched and still working.

### What is still open (not done by this lane)

- The upstream renderer overlay cannot be type-checked or unit-tested on this host (no Node/pnpm);
  the vitest suite and `desktop/bridge/desktop-bridge.test.mjs` must run in CI.
- The Tauri crate cannot be built on this host (Smart App Control blocks the newly built test
  binaries) → the Tauri crate's own tests and the desktop build are CI-only.
- The upstream `apps/desktop/src/app/updates-overlay.tsx` manual view still renders upstream's
  "Update from your terminal" title (upstream's own `updates.manualTitle`) when a backend answers
  with `manual: true`. This lane removed the terminal INSTRUCTION from every message it ships
  (the Tauri copy, the bridge copy and the backend copy); overriding upstream's i18n title would
  mean vendoring a large upstream component into the overlay, which is out of scope here.
- The `cli_command` / `update_command` / `disconnect_command` fields still carry the CLI commands —
  intentionally, as the clearly labeled optional advanced fallback (the CLI keeps working 1:1).

