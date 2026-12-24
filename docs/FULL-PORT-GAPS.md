# Hermex Full-Port Gap Fill — definitive backlog

Prepared for the SOL completion pass. Source of truth for code/contract gaps is
`scripts/harness/contract_gaps.json` + `contract_inventory.mjs` (run `node scripts/harness/contract_inventory.mjs`
and `scripts/desktop/audit-bridge-contract.mjs`); source of truth for upstream parity is
`PORT-CHECKLIST.md`; desktop release criteria are `desktop/ACCEPTANCE.md`. Goal: close every item
below to **finished implementation**, not preview/placeholder/stub-excuses (only genuine platform
refusals documented with ADR and usable UI behavior).

## 0. Hard targets
- `contract_inventory.mjs`: bridge/HTTP/gateway unmatched gaps driven to **0** except explicitly
  documented platform refusals (no "preview", "not available in this build", `unsupported(...)`).
- UI 1:1 with upstream Hermes Desktop v1.0.8 renderer (no renderer visual changes).
- Harness 0 FAIL / 0 SKIP, with cover assertions for every closed gap.
- D16 identity, D18/D20 `HERMEX_HOME`/`.hermex` isolation preserved; no new crates unless strictly
  justified; no `unsafe`.

## 1. Bridge gaps (baseline 182 across 188 `window.hermesDesktop` roots)
From `scripts/harness/contract_gaps.json` — implement real bridge/tauri capabilities or clean
upstream-equivalent local behavior:
- **connections registry**: `connections.list/save/remove/setPrimary/setLaunchMode/setLastUsed/test/onChanged/updateManaged/updateAll`
- **gatewayService**: `get/set/onChanged` (background gateway toggle/service state; local embedded service lifecycle semantics)
- **cloud/remote/SSH**: `cloud.machines`, cloud sign-in helpers, `getSyncStatus`, remote/SSH connection config, profile backend set/clear/confirm
- **HUD / overlay / pet**: `hud.*` (open/close/move/bounds/frost/ignore-mouse/session/goto/layout/cursor/windowing), `petOverlay.*`, ambient cues
- **preview guest / browser**: `beginPreviewGuestActivity`, `endPreviewGuestActivity`, `capturePreview`, `executePreviewGuestScript`, `previewGuestHidden`, `reachPreviewUrl`, `openBrowserWindow`, popout lifecycle events, navigation events
- **files/attachments/staging**: `getStagedFile*`, `stageFileForAttach`, `preparedSubmissions`, `watchPreviewFile/stopPreviewFileWatch/onPreviewFileChanged`, `readFileDataUrl*`, `saveImageFromUrl/saveImageBuffer/saveGatewayFile/saveTextFileAs/savePastedText`, `readWindowBelow`, `dataUrlReadMax.get/set`
- **terminal/git**: `terminal.*`, `git`, `gitRoot`, `openSessionInTerminal`, `openSessionWindow`, `openDir`, `revealPath`
- **desktop plugins**: `desktopPluginsRoot`, `adoptDesktopHalf`, `install/remove/reconcileDesktopPlugins*`, `getPluginWsUrl`, `probePluginRepo`, plugin file read
- **shell/window/menus**: `windowControls`, `windowRelay`, `minimizeToTray`, `setTranslucency`, `setKeepAwake`, `getOnBattery`, `onPowerResume`, `selectPaths`, `selectSavePath`, `openExternal`, `onDeepLink/signalDeepLinkReady`, `relaunchApp`, `onF12Shortcut/setF12ShortcutActive/setDisableF12`, `onUndoShortcut/setArchiveUndoShortcutActive`, `contextMenu*`, `readClipboard/writeClipboard/saveClipboardImage`, `resolveFavicon/fetchLinkTitle`
- **logs/metrics/updater**: `getRecentLogs`, `logLine`, `reportRendererError`, `desktopMetrics.*`, `takeCrashRecoveryNotices`, `updates.*`, `updateHold.*`, `freeTierChallenge.run`, `wakeIndicator.*`
- **misc preload roots**: `chatOnboarding`, `onboarding` helpers, `mcpOauth`, `userDevice`, `secretStorageEncryption`, `themes`, `uninstall`, `recycleBackend`, `refreshServedProfile`, `drop/sync/migratePreviewSigninsForProfile`, `getAudioWsUrl`, `getGatewayFileStreamUrl`, `loginPreferences`, `quickEntry`, etc.
Every method should match upstream preload/semantics (sync-void vs async, arrays/objects, unsubscribe
returns, event routing). Unmapped lazy-proxy fallthrough is not an implementation.

## 2. HTTP route gaps (baseline 188 unmatched templates)
Implement real routes + exact upstream response types for renderer calls, especially:
- settings + provider configuration flows: `/api/providers/oauth/*` accounts/start/poll/submit/handoff/sessions, custom endpoints CRUD/validate/activate (done validate live probe), env reveal/validate, config schema/defaults/issues, model options/info/recommended/auxiliary/moa/set, providers/toolsets config/models/select
- sessions + profiles: `/api/sessions*` search, transcripts, mutations (rename/pin/archive/delete/project membership/branch), `/api/profiles*` (create/clone/delete/soul/setup-command/export/import/assets), sidebar/pull-requests/recents/cron/messaging slices
- billing/subscription/usage: `/api/billing*`, `/api/subscription*`, `/api/analytics/usage`, portal endpoints fallbacks
- logs/backup/messaging/voice/cloud/plugins/mcp/desktop-plugins/files/git/cron delivery etc.
- Behaviour must be real where local capability exists (files, sessions, config, providers, validation)
  and structured upstream-shaped unsupported/empty responses otherwise — never crash shapes.

## 3. Gateway RPC gaps (baseline 88 unmatched methods)
Implement/verify actual JSON-RPC coverage for renderer calls: sessions (`session.*`, canonical
create/resume/activate/capture/transcript/mutations), prompt flow (`prompt.submit/steer/cancel/queue/
background/btw/receipt`), controls (approval/clarify/secret/control.*), onboarding/shared_metrics/
free_tier, billing/subscription/vault/i18n, cloud, plugins, model runtime, events replay/handshake,
workspace/files, cron; accept desktop params (`source:"desktop"`, canonical fields, overrides) and
return upstream result types. No `-32601 unknown method` for renderer-used methods; no `invalid_params`
for canonical desktop payloads.

## 4. Upstream backend parity still open in PORT-CHECKLIST (19 unchecked lines)
- **L18-01..05** v1.0.6 backend deltas: agent runtime (anchors/codex persistent turn/etc), CLI/hermes_cli, gateway/tui_gateway, tools/plugins/skills, persistence/terminal/cron/speech.
- **L20-04..06** v1.0.7 deltas: gateway/TUI attachments/prompt suggestions/side questions; runtime/provider/error-classification (Gemini/Vertex URL helpers etc); persistence/dashboard-auth/`gateway migrate`.
- **L21-04..06** v1.0.8 deltas: webhook event batching (`--batch-window`/`--batch-max`), cloud/gateway/skills CLI deltas, model-picker/gateway Windows update/remaining backend delta.
- **L22-04..06** v1.1.0 deltas: targeted CLI subcommands (`approvals test`, `plugins manifest/validate --require-sdk/--force`, `connectors call`, `update --check-state-compat`, `gateway restart --listener-only`, `sessions recover --allow-partial`), `hermes_cli/plugin_sdk`/connectors/backend dataset+tool delta, and upstream desktop renderer + Windows update/ACL/relaunch surfaces (desktop lane owns its pin; real Windows runner required). Skill revocation (L22-02) is ported with tests.
Each line closes only with upstream-equivalent implementation/tests + parity evidence or an ADR gap.

## 5. Desktop product completion (no longer previewer)
- Remove all preview wording/unsupported placeholder errors from desktop/bridge, docs, README, CHANGELOG,
  acceptance and packaging; ship as full Hermex Desktop.
- Shell features: native menus/tray opt-in, notifications permission+click routing, file dialogs,
  clipboard, drag/drop, external links, deep links/single-instance, zoom/shortcuts/accessibility,
  window controls/top-bar 1:1, terminal/PTY (Windows ConPTY + Unix PTY), preview pane/browser guest/popouts,
  file preview/watch, updater check/download/install/relaunch, backend lifecycle clean exit no orphans.
- Packaging: unified Windows installer + MSIX (Desktop + backend/CLI + bundled skills + launchers +
  WebView2 bootstrapper; `%LOCALAPPDATA%\Programs\Hermex`; `.hermex`; keep profile on uninstall unless
  `--purge`), Linux packaging if offered, signed builds when certificate is supplied.
- Verification: close all `desktop/ACCEPTANCE.md` checkboxes with evidence; contract tests for
  bridge/HTTP/RPC inventory; harness 0 FAIL/0 SKIP; cargo fmt/check/tests + Windows CI; perf/soak numbers
  vs Electron; security review (loopback auth, CSP/capabilities, secrets/ACL, updater checksum);
  owner Windows-host smoke checklist (D10).
