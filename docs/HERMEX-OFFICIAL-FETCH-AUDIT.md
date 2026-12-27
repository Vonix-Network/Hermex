# Hermex official Hermes/Nous fetch audit

Scope: every notification, update, announcement, catalog and notice fetch reachable from the
Hermex desktop app or local backend. Rule: Hermex must not silently pull official Hermes/Nous
feeds. Each pull is either repointed to a Hermex-owned endpoint/repository, routed through the
configurable Hermex backend (separate Hermex auth), or disabled/flagged until the Hermex backend
exists. Pure user-clicked links are listed separately so they are not mistaken for network pulls.

## Hermex backend configuration

`config_defaults.yaml` now carries:

```yaml
hermex:
  backend:
    base_url: ''
    notices_path: /v1/notices
    announcements_path: /v1/announcements
```

- Base URL override: `HERMEX_BACKEND_URL` or `hermex.backend.base_url`. Empty = disabled; there is
  no fallback to official Hermes/Nous URLs.
- Hermex auth is separate: `HERMEX_BACKEND_TOKEN` or `<profile home>/hermex-backend-auth.json`
  (`access_token`). Hermes/Nous credentials are never reused.
- `GET /api/hermex/backend/status` reports configured/disabled state and source.
- `GET /api/hermex/notices` and `GET /api/hermex/announcements` return
  `{notices: [], enabled: false, source: "disabled", reason: ...}` when unconfigured; when
  configured they call `<base_url>/v1/notices` or `/v1/announcements` with the Hermex bearer token.

## Dispositions (endpoint → status)

| Location | Endpoint / pull | Trigger | Disposition |
| --- | --- | --- | --- |
| `apps/desktop/src/lib/update-notes.ts` | `https://api.github.com/repos/NousResearch/hermes-agent/...` (+ `github.com/NousResearch/hermes-agent` links) | Update overlay notes | **Repointed** to `Vonix-Network/Hermex` releases/PRs; Hermex-owned repo, no official Hermes API. |
| `apps/desktop/src/app/capabilities/catalog/catalog-data.ts` | `https://nousresearch.github.io/hermes-agent/docs/api/{skills,plugins}.json` | Capabilities → Catalog browse / idle prefetch | **Disabled**. `CATALOG_BASE = ''`; `fetchCatalog` throws a visible "public catalog is disabled in Hermex" error and idle prefetch is a no-op. No network request. |
| `apps/desktop/src/lib/plugin-catalog.ts` | `https://hermes-agent.nousresearch.com/docs/api/plugins.json` fallback | Deep-link lookup when RPC missing | **Disabled**. `lookupFromFeed` returns `unavailable` without fetching; RPC `plugins.catalog.lookup` remains authoritative. |
| `apps/desktop/src/lib/plugin-catalog.ts` | `SUBMIT_MOD_URL`, docs links (`CATALOG_ORIGIN = https://hermes-agent.nousresearch.com/docs/...`) | User-clicked links | Submit URL **repointed** to `Vonix-Network/Hermex`; remaining docs links are click-only and **flagged** for Hermex docs. |
| `apps/desktop/src/store/free-tier-notices.ts` | `free_tier.status.notices` from connected remote Hermes backend | Remote gateway event/RPC | **Disabled**. `noticesFromWire` returns `[]`; no official/Nous free-tier notices render. |
| `apps/desktop/src/app/settings/update-channel-row.tsx` | `https://hermes-assets.nousresearch.com/releases/canary/index.html`, `https://hermesagent.com/...` | Clicked links | **Repointed** to `https://github.com/Vonix-Network/Hermex/releases`. |
| `apps/desktop/src/components/update-status.tsx` | `https://github.com/NousResearch/hermes-agent/releases`, `https://hermes-agent.nousresearch.com/` | Clicked links | **Repointed** to `https://github.com/Vonix-Network/Hermex/releases`. |
| `apps/desktop/src/store/crash-recovery-notice.ts` | `https://github.com/NousResearch/hermes-agent/issues` | Clicked help link | **Repointed** to `https://github.com/Vonix-Network/Hermex/issues`. |
| `apps/desktop/src/store/editorial-notices.ts` | No fetch/caller in v1.1.1; CMS data path only | None | **Disabled/unused**. Hermex backend exposes `/api/hermex/notices` for future wiring; unconfigured returns empty disabled payload. |
| Desktop bridge `apiStub` (`desktop/bridge/desktop-bridge.js`) | Remote `GET /api/hermes/update/check`, `/api/hermes/update/active-work`, `/api/hermes/update*` | Connected remote Hermes backend | **Intercepted/disabled** before remote transport. Check returns neutral Hermex response (`update_available: false`, official checks disabled); mutating update routes throw "Official Hermes backend updates are disabled in Hermex; update Hermex Desktop instead." |
| Local backend `src/web_ops.rs` `/api/hermes/update/check` | none (stub) | Renderer backend update check | Already neutral Hermex stub; reports current build, no remote pull. |
| Tauri `desktop/tauri/src/shell.rs` `hermes:updates:check` | `https://api.github.com/repos/Vonix-Network/Hermex/releases/latest` | App update check | Already **Hermex repo**, configurable with `HERMEX_RELEASES_REPO`; no official Hermes/Nous call. |
| `src/config_defaults.yaml` `model_catalog.url` | `https://hermes-assets.nousresearch.com/api/model-catalog.json` | None in Rust (no fetch implementation) | **Disabled** in default config (`url: ''`); no silent official model-catalog pull. |
| `src/web_skills.rs` official skill metadata | `NousResearch/hermes-agent` string in local skill rows | Installed skill listing | Metadata only; no network request. External `github:` / `skillssh:` installs remain explicit user actions. |
| `src/skills_sync.rs` / skill hub | Local optional skills; external hubs on explicit user install | Explicit CLI/UI action | Out of automatic-fetch scope; no silent startup/background fetch. |
| `src/shared_metrics.rs` | `welcome-api.nousresearch.com` / `inference-api.nousresearch.com` host classifiers | Local classification only | No network call added; inference URL is the configured provider endpoint, not a notice/update pull. |

## Click-only links (now Hermex-owned; no official portal handoff)

Renderer overlay now replaces the official billing/cloud/support/docs/mobile links with
Hermex-owned URLs (GitHub repo/releases/issues) and removes official Nous portal fallbacks:

- `app/settings/billing/*`: fallback portal URLs removed; local billing is a Hermex Router
  coming-soon placeholder with no Sign in/portal links (`portal_url: null`). A remote Hermes's own
  `portal_url` may still open when the remote account screen is used.
- `lib/hermes-cloud-agents.ts`: `PORTAL_AGENTS_URL = ''`; cloud sign-in returns a Hermex Router
  coming-soon notification; no official portal URL.
- `app/shell/terms-butterbar.tsx`, `app/shell/model-picker/benchmark-help-popover.tsx`,
  `components/boot-failure-overlay.tsx`, `components/send-diagnostics-dialog.tsx`,
  `app/pet-generate/components/generate-unavailable.tsx`, `lib/error-surface.ts`, `lib/docs.ts`,
  `app/settings/web-access-settings.tsx`, `app/chat/sidebar/section-states.tsx`,
  `store/shared-metrics.ts`, `app/discovery/tray-qr.tsx`, `store/mobile-app-notice.ts`,
  `components/remote-setup/light-welcome.tsx`, `lib/plugin-catalog.ts`: repointed to
  `github.com/Vonix-Network/Hermex` (repo/releases/issues).
- `app/settings/providers-settings.tsx` / `web_server.rs` provider `docs_url` / `portal_url` values:
  provider sign-in/documentation links remain provider-specific (and local `nous` is removed).
- Remaining official URLs in the renderer source are docs/install-command text (`hermes-agent.nousresearch.com/install.sh`
  in remote-install i18n copy) and `DESIGN.md` bundled documentation; neither is fetched by the app.

## Verification

- `cargo check --lib` after Rust changes: no errors.
- Node bridge test (`node --test desktop/bridge/desktop-bridge.test.mjs`): pass.
- Live: update/channel/update-notes checks make no `api.github.com/NousResearch` or
  `hermes-agent.nousresearch.com`/`nousresearch.github.io` requests; remote `/api/hermes/update/check`
  returns the disabled neutral response; `/api/hermex/backend/status` reports disabled with no
  official pulls; `/api/hermex/notices` returns `enabled: false, notices: []` while unconfigured.
- Final sweep closure live: local `/api/portal`, `/api/providers/oauth`, `billing.state`,
  `subscription.state`, billing/subscription mutations, `/api/cloud/machines`, `/api/cloud/agents`
  all return Hermex Router coming-soon payloads with `portal_url: null`; Account & Plan and
  Add machine → Hermex Cloud render the coming-soon notice with no Sign in button or official URL;
  built renderer dist has no `portal.nousresearch.com` outside `DESIGN.md`; `/api/env` hides and
  rejects `NOUS_*`; CLI `cloud`/`cloud transfer`/`cloud undo` fail with the migration message;
  `hermex secrets --help` no longer lists `secrets list`. Details/evidence in
  `docs/APP-FUNCTIONAL-SWEEP.md`.

## Local Nous Portal removal + Hermex Router placeholder

Local Hermex no longer hosts the official Nous Portal provider. Nous remains usable only through a
connected remote Hermes instance (that instance owns its own Nous auth/models; Hermex only relays
the connection).

- `assets/provider_catalog.json`: `nous` entry removed from the local provider catalog.
- `config_defaults.yaml`: `nous:` provider block removed; `cron.chronos.portal_url` and
  `model_catalog.url` official Nous endpoints cleared (`''`); no default points at Nous.
- `src/provider/runtime.rs`: `removed_provider_message()` returns clear migration guidance for
  `nous`/`nous-portal`/`nousresearch` legacy config (connect to a remote Hermes instance) and for
  `hermex-router` ("coming soon"); `supports`/`validate_route`/`resolve_auth`/`build_provider`
  fail closed with that message and never call Nous endpoints.
- `src/provider.rs` route resolution rejects legacy Nous config with the same message before any
  network/registry work; other configured providers stay usable.
- `src/web_server.rs`: local model option rows no longer include `NOUS_API_KEY`; `/api/env` hides
  `NOUS_*` keys and rejects writes; `/api/providers/oauth` replaces the Nous card with
  `id: hermex-router`, `name: Hermex Router`, `flow: coming_soon`, `available: false`,
  `coming_soon: true`; `/api/providers/oauth/nous*` returns 410 with migration guidance;
  `/api/model/info`, `/api/model/options`, `/api/model/set`, `/api/model/recommended-default`
  degrade legacy `provider: nous` configs with the remote-Hermes message (no crash, no Nous row).
- `src/web_files.rs` (`/api/providers/oauth/nous/handoff`), `src/web_system.rs` (`/api/portal`),
  `src/web_cloud.rs` (cloud machines/agents): return the Hermex Router coming-soon / local-Nous
  removed notice; no Nous portal URL or auth state is read or called.
- CLI: `hermex auth add|status|list|upgrade|refresh|logout nous` refuse with the migration
  message; `hermex auth list` hides legacy Nous credential entries; `hermex portal` prints the
  Hermex Router coming-soon notice; portal client (`nous_token`) fails before any HTTP call;
  `hermex proxy providers/status` drops `nous`; local voice/STT provider lists drop `nous`.
- Renderer overlay (`desktop/renderer-patches/`): onboarding/Providers show
  **Hermex Router — Coming soon** (disabled placeholder, no auth flow) instead of Nous Portal;
  attempts to start local Nous OAuth are blocked with a notice; all other providers keep working.
- Remote Hermes instances are untouched: the desktop bridge forwards a remote connection's own
  `model.options` (including `provider: nous`) unchanged; `desktop/bridge/desktop-bridge.test.mjs`
  proves remote Nous options pass through while official remote update checks stay intercepted.
 - Media/CLI sweep cleanup: `src/media.rs` no longer lists local `nous-fal`, `nous-portal` image
   providers or `nous-fal-video` video provider (`tests/media.rs` 13/13); `logout --help` now
   offers only `{openai-codex,xai-oauth}`, and `portal`, `setup --portal`, `cloud`, `proxy`,
   `debug` help text no longer advertises local Nous sign-in. Bare `/skills` in the REPL now runs
   its review/status subcommand. Full evidence: `docs/APP-FUNCTIONAL-SWEEP.md`.
 - Tests: `tests/nous_removed.rs` proves catalog/runtime/defaults absence, `hermex-router` coming
   soon card, env hiding/rejection, legacy legacy config degradation, and remote-instance path via
   bridge test.
