# Hermex desktop, gateway, release, and verification

## Desktop (Tauri v2)

- Windows ships one `hermex.exe` (Tauri v2 shell + embedded upstream React renderer with Hermex
  overlay + linked Rust backend crate `hermes-agent-rs`). `hermex desktop` launches it; the
  desktop starts the loopback REST web server and the loopback WebSocket gateway in-process.
- The app resolves the same `ProfileHome` as the CLI (`HERMEX_HOME`/`%USERPROFILE%\.hermex`),
  ensures the profile (seeding default SOUL/skills), and uses the configured provider route and
  credentials. Unknown/unconfigured providers fail fast with login guidance in chat.
- Renderer calls to `window.hermesDesktop` map through the Tauri bridge (`desktop/bridge`) to
  REST routes and gateway RPCs; block contract inventory against the pinned upstream renderer is
  checked by `scripts/harness/contract_inventory.mjs` and `scripts/desktop/audit-bridge-contract.mjs`.
- Desktop sessions use gateway-owned provider turns: `session.create` (usually `source:
  "desktop"`/`"webapp"`/`"gui"`), `session.activate/resume`, `prompt.submit`, streaming
  `message.start`/`message.delta`/`message.complete`, controls/clarify/secret, session mutations,
  history/search. Ordinary sessions get the profile system prompt + production tool runtime;
  explicit capability sessions (`clarify`, `code_execution`) get only their negotiated tools.
- Hidden/isolated testing: never close, restart, or focus-steal another user's running Hermex
  instance. Use an isolated profile (`HERMEX_HOME`) and hidden CDP (the harness uses a separate
  port and instance) for live verification.

## Dashboard, webapp, and serve/gateway

- `hermex dashboard` starts the local REST API + HTML admin surface (default `127.0.0.1:9120`,
  `webapp.port` / `HERMEX_DASHBOARD_PORT`). `POST /api/chat` streams SSE turns through the same
  agent loop/system prompt/tool runtime as CLI/desktop. Many `/api/*` routes cover providers,
  models, tools/toolsets, skills, cron, memory, sessions, profiles, messaging, env, security,
  logs, updates, and OAuth device flows.
- `hermex webapp` serves the Desktop workspace over the local gateway/web server; a browser can
  drive the same session APIs. `hermex gateway` exposes the explicit loopback JSON-RPC/WebSocket
  control plane with ticket auth, readiness/control files, provider turns, and session lifecycle;
  `serve` is the compatibility JSON bridge. Remote connections use explicit SSH/tunnel config and
  preserve profile ownership/isolation.

## Updates, releases, and compliance

- Release tags follow `v<upstream>-rs` and local patches `v<upstream>-pN-rs` (e.g.
  `v1.1.2-rs`, `v1.1.2-p1-rs`, `v1.1.2-p2-rs`). CI builds/tests and creates the draft release with
  `hermex-windows-x64.zip` + `hermex-windows-x64.zip.sha256` and Linux/desktop assets; publish
  with `gh release edit <tag> --draft=false --latest`.
- Installed Windows update (`hermex update --yes` / `upgrade --yes`): release metadata with
  bounded retries, archive/SHA-256 verification, optional Authenticode check, staged binary
  version/hash check, atomic rename-aside swap (works while target binary is running),
  `hermex.exe.prev` rollback, `LICENSE`/`THIRD-PARTY-NOTICES.md` installation, `--version` and
  `status` self-verification, receipt log, TUI/plain fallback. `--check` uses the live release
  feed on installed Windows builds; `--plan` is an offline preflight. Version matching accepts
  `-rs` and `-pN-rs` patch tags for base-version builds and treats distinct patch tags as updates.
- OAuth compliance: never bundle public third-party CLI OAuth client IDs or Google OAuth
  credentials. Codex/xAI/MiniMax OAuth use operator-supplied client IDs via profile `.env`/process
  env/`--client-id`; Qwen imports external CLI creds; API keys remain supported. See
  `docs/COMPLIANCE.md`, `LICENSE`, `THIRD-PARTY-NOTICES.md`.

## Self-upgrade loop and gates

1. Pin the new upstream tag/commit in `parity/UPSTREAM-PIN.json` and a fresh oracle checkout.
2. Diff commands/flags/routes/env/modules/skills/prompts; restore base upstream skills verbatim
   (Hermex extra skills live only in `skills/hermex/`).
3. Port deltas in file-owned lanes with focused unit/integration tests; record deliberate deltas
   in `PORT-DECISIONS.md` and checklist sections.
4. Run focused tests, formatting, brand/contract/clippy checks, and the E2E gate:
   - `scripts/harness/agent_e2e.py --binary <release.exe> --skip-desktop --json-out ...`
   - full desktop: `scripts/harness/agent_e2e.py --binary <hermex-desktop.exe> --cdp-port 9223 --json-out ...`
   - `scripts/parity/gate.sh`, `scripts/parity/verify-all.sh`, `scripts/parity/docs-check.sh`.
5. Update `CHANGELOG.md`/docs with observed evidence; bump version files in lockstep; commit and
   tag `v<upstream>-pN-rs`/`v<upstream>-rs`, wait for CI green, publish draft, verify assets.

## Known external boundaries (do not fake)

Some checks are owner/external-dependent: authenticated live third-party OAuth accounts, Azure
Artifact Signing credentials for Authenticode, live messaging/Meta accounts, real Electron-oracle
pixel diffs, a container runtime on hosts without one, and platform-specific host capabilities.
Harness surfaces report these as EXTERNAL rather than pass; always report them plainly.
