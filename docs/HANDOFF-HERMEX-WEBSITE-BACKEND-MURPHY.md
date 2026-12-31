# Hermex website / backend handoff — to Murphy (remote host)

Date: 2026-12-31 (America/New_York). Authority: owner steer in the builder session ("Hermex website
backend is handed to Murphy on remote (his own host) — stop duplicating that work. Write your handoff
state into MINIMAX-TASKLIST.md/docs ... so Murphy can harvest it").

This document is **informational handoff state only**. Nothing in the website, installer,
`~/DEV/hermex-site`, `release.json`, Cloudflare tunnels, or `Desktop/Hermex-Backend` is owned or
edited by the Windows builder lane any more. All of it is Murphy's lane on his own host.

## 1. Linux website host (`pop-os`, `vibegonex@192.168.0.78`) — read-only probe, 2026-12-31

| Item | State observed |
| --- | --- |
| Site directory | `/home/vibegonex/DEV/hermex-site` — **not a git repository** (no `.git`, no remote) |
| Live origin | `hermex-site.service` (user unit, `~/.config/systemd/user/`): `python3 ~/DEV/hermex-site/server.py --host 127.0.0.1 --port 9170 --dir ~/DEV/hermex-site`; PID 861812 started 02:00:30 |
| Tunnel | `cloudflared-hermex.service` → `cloudflared --config ~/.cloudflared/hermex.yml run 1fd6d686-2d5d-4433-b9a2-ca857fbee13f`; ingress for `hermex.vonix.network`, `hermexagent.online`, `www.hermexagent.online` → `http://127.0.0.1:9170`; 404 fallback |
| Release refresh | `hermex-site-updater.timer` (every 10 min) → `scripts/update-release.py`; writes `~/DEV/hermex-site/release.json` from GitHub `releases/latest` + `parity/UPSTREAM-PIN.json` |
| `release.json` now | `tag: v1.1.2-p3-rs`, `published_at: 2026-12-31T06:27:56Z`, `prerelease: false`, `patch: 3`, `package_version: 1.1.2-p3`, `msix_numeric: 1.1.2.3`; assets list includes `hermex-windows-x64.zip`, `hermes-agent-rs-linux-x64.tar.gz`, `hermex-linux-x64.tar.gz` and their `.sha256` |
| `release.json` mismatch | generated `upstream_version: 1.1.2` / `upstream_tag: v1.1.2` while `parity/UPSTREAM-PIN.json` is pinned to upstream `v1.1.1` (`4f19896`); `update-release.py` derives the upstream tag from the release tag parse instead of the pin |
| `index.html` (250 KB, modified 01:59, 02:01) | live page has 19 hits for `v1.1.2-p3-rs`; static fallback copy still contains stale strings: twitter meta `21 MB`, CLI coverage `27 of 65`, old `v1.1.0-p9-rs` / `v1.1.2-p1-rs` / `v1.1.2-p2-rs` fallbacks; earlier probe observed a "Pinned upstream Hermes v1.1.2" string not matching the v1.1.1 pin |
| `installer/install.ps1` (2,789 bytes, modified 02:01) | PS bootstrap served by `/installer` for PowerShell/Windows-UA requests; `installer/install.sh` (1,602 bytes, Dec 27) served for non-Windows UA. Earlier builder claim of a corrected bootstrap pointing at `vibegonex@192.168.0.78` was NOT re-verified here — plain `curl https://hermex.vonix.network/installer` returned the bootstrap before this handoff |
| `CHANGELOG.md` (26 KB, 02:01) | has 2026-12-31 entry "Installer links, version fallbacks, and copy updated to v1.1.2-p3-rs" |
| Live check (Windows, 03:20 EST) | `https://hermex.vonix.network/release.json` → 200, tag `v1.1.2-p3-rs`; `https://hermex.vonix.network/` → 200, 251,653 bytes, 19 × `v1.1.2-p3-rs` |
| Routes | `/`, `/preview`, `/installer`, `/installer/windows`, `/installer/linux`, `/installer/macos`, `?os=<name>`; verified by earlier read of `~/DEV/hermex-site/README.md` (`/installer` UA dispatch: non-Windows → `install.sh`, PowerShell UA or non-curl Windows UA → `install.ps1`, else `install.sh`) |
| Related | `~/DEV/vonix-webapp` holds Hermex auto-updater scripts; `~/DEV/Hermex-cli`, `~/DEV/Hermex-gpui`, `~/DEV/hermes-agent-rust` also exist on pop-os |

## 2. Open DNS / tunnel state (blocked, not resolved)

- `hermexagent.online` and `www.hermexagent.online` are already configured as tunnel ingress
  hostnames in `~/.cloudflared/hermex.yml` (pointing at the same `127.0.0.1:9170` origin), but
  **no DNS record exists** (read-only `getent hosts hermexagent.online` returned nothing; earlier
  probe confirmed no A/CNAME record).
- The Cloudflare `cert.pem` on pop-os is scoped to the `vonix.network` zone only, so creating
  records for `hermexagent.online` fails until a zone-scoped cert/login for that domain is done.
  Creating DNS records is an owner/Murphy action, not done by the builder.
- `hermex.vonix.network` is live through tunnel `1fd6d686-2d5d-4433-b9a2-ca857fbee13f`.

## 3. `Desktop/Hermex-Backend` (Windows workstation, `C:\Users\Richard\Desktop\Hermex-Backend`)

Standalone Rust service repository, **separate from the Hermex client checkout**, git `main` at
`1bac88a` (6 commits, all 2026-12-27, working tree clean, **no git remote configured**). It has
never been deployed. Cargo package `hermex-backend` v0.1.0 (edition 2021, `unsafe_code = "forbid"`,
axum 0.8 + tokio + rusqlite bundled + argon2 + reqwest rustls), MIT, `contract/openapi.yaml`
(OpenAPI 3.1; a test enforces route parity in both directions), ~46 test functions across
`tests/{auth,content,contract,diagnostics,portal_cloud,router}.rs`, `src/` modules: `auth/`
(password, store), `router/` (catalog, keys, ledger, pricing, translate, upstream, usage), plus
`admin.rs`, `cloud.rs`, `config.rs`, `content.rs`, `db.rs`, `diagnostics.rs`, `error.rs`, `http.rs`,
`lib.rs`, `main.rs`, `portal.rs`, `system.rs`, `tokens.rs`, `util.rs`.

Two databases: `auth.db` (Hermex Auth only: `accounts`, `sessions`, `login_throttle`) and
`core.db` (router keys/ledger/usage, diagnostics, notices/announcements/releases, cloud records).
Endpoints (per README + OpenAPI):

- System: `GET /healthz`, `GET /readyz`, `GET /v1/meta`; binary commands `serve`, `migrate`,
  `version`, `help`; default bind `127.0.0.1:8080`; env-only config, never logs secrets.
- Hermex Auth (Hermex-owned account DB, **not** Vonix Auth, no Vonix/Nous dependency):
  `POST /v1/auth/register|login|refresh|logout`, `GET /v1/auth/me`, `GET|DELETE /v1/auth/sessions`;
  Argon2id, opaque `hmx_s_`/`hmx_r_` tokens stored as SHA-256 only, rotating single-use refresh,
  per-email login throttling (5 failures → 300 s lockout, `429` + `Retry-After`).
- Hermex Router: `GET /v1/router/models` (public) and OpenAI-shaped `GET /v1/models`; keys
  `POST|GET /v1/router/keys`, `DELETE /v1/router/keys/{id}`; credits/ledger
  `GET /v1/router/credits|ledger`, admin grant `POST /v1/admin/accounts/{id}/credits`; inference
  `POST /v1/router/chat/completions` and `POST /v1/router/messages` (Anthropic-native for Claude;
  OpenAI↔Anthropic translation for Claude in chat completions; SSE with usage capture).
  Six real models with exact upstream pricing verified 2026-12-27:
  `deepseek-v4.1-flash-1214` (DeepSeek `deepseek-flash`), `deepseek-v4.1-flash-1017`
  (Alibaba Model Studio Singapore International snapshot), `claude-sonnet-5.5`,
  `gpt-5.6-luna`, `gpt-6-luna`, `glm-5.3-flash`; integer nano-USD cost engine with DeepSeek
  peak/off-peak calendar + Chinese public holidays (2026/2027 + `HERMEX_CN_HOLIDAYS`), Anthropic
  cache write/hit pricing, OpenAI >272K-token multipliers. Supply keys from env only
  (`HERMEX_{DEEPSEEK,MODELSTUDIO,ANTHROPIC,OPENAI,ZAI}_API_KEY` + `_BASE_URL` overrides).
- Diagnostics: `POST /v1/diagnostics/events` (1–100 events, ≤1 MiB, optional auth),
  `GET /v1/diagnostics/events|summary`, admin `POST /v1/admin/diagnostics/prune`; router upstream
  failures recorded as `provider_error` events with `source:"router"` (never API keys).
- Client content: `GET /v1/notices`, `GET /v1/announcements` (client wire shape, camelCase, epoch-ms
  windows), `GET /v1/updates/check?current_version=&channel=stable&platform=windows&arch=x86_64`
  (public; semver against release records stored in this backend only — no GitHub/Nous feed; 200
  with `latest_version:null` when no release matches); admin CRUD for notices/announcements/releases.
- Portal API for `hermex.vonix.network`: `GET /v1/portal/overview|account|credits|usage?days=N`
  and `/v1/portal/cloud/instances` (`coming_soon:true`, `purchasable:false`); CORS allowlist
  defaults to `https://hermex.vonix.network` and `https://hermexagent.online`
  (`HERMEX_CORS_ORIGINS`).
- Hermex Cloud skeleton: `GET /v1/cloud/tiers` (planned, `available:false`, `purchasable:false`),
  instance lifecycle `requested → running → stopped → running`, any non-terminated → terminated,
  audit rows in `cloud_instance_events`, `provisioner:"none"`; mutations `403 cloud_not_available`
  unless `HERMEX_CLOUD_ENABLED=true`; no purchase/checkout/signup/provisioning code path.
- Config table in `README.md` §Configuration (`HERMEX_BIND`, `HERMEX_DATA_DIR`, `HERMEX_AUTH_DB`,
  `HERMEX_CORE_DB`, `HERMEX_PUBLIC_URL`, `HERMEX_PORTAL_ORIGIN`, `HERMEX_SITE_ORIGIN`,
  `HERMEX_CORS_ORIGINS`, `HERMEX_ADMIN_TOKEN`, token TTLs, lockout, upstream timeout,
  `HERMEX_CLOUD_ENABLED`, `HERMEX_CLOUD_TIERS_JSON`, `HERMEX_CN_HOLIDAYS`, provider keys, `RUST_LOG`).
  `.env.example` holds placeholders only (no real values).
- Windows build note in README: GNU toolchain (`RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu`,
  `CC`/`AR` from `C:/Users/Richard/tools/mingw/bin`, `CARGO_BUILD_JOBS=2`); no MSVC linker.

**Status vs the live site (gap list for Murphy):** the live `hermex.vonix.network` is the static
Python site on pop-os above; `Hermex-Backend` is not deployed anywhere (no running service, no
remote configured, not present on pop-os under `~/DEV`). The site's portal/auth/cloud features
currently have no backend serving them. `/v1/updates/check` in this backend is the client update
feed; the site's `release.json` refresh is a separate GitHub poller.

## 4. What the builder lane keeps / stops

- **Stops:** editing `~/DEV/hermex-site`, `release.json`, installer scripts, tunnel configs, DNS
  records, or `Desktop/Hermex-Backend`; probing the live site further for fixes.
- **Keeps:** the Windows desktop bugs — Bug A stale sidebar/session-list scopes, Bug B backend
  p2 / frontend p3 update blindness, and the renderer saturation / unresponsive window.
- **Read-only evidence trail** (builder `target/`, not committed): `target/diag/handoff_probe.sh`,
  `handoff_probe2.sh`, `handoff_probe3.sh` (pop-os probes); `target/owner-checklist/probe_prompt.py`.
- Secrets: no token, tunnel credential, `.env` value, or private key is reproduced here; tunnel
  credentials live only on pop-os in `~/.cloudflared/` (0600).
