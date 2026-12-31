# Hermex move handoff — DESKTOP-LC1H94G / OMP (Dec 31, 2026)

Repo cloned to `C:\Users\Pargon\Desktop\Hermex-OMP`, branch `main`,
HEAD `7de7b7ca722434d610165c40892c2988ebd3d3e3`
(`docs: checkpoint handoff state for SIWC, UI-first providers, animated update screen, Claude import, Bug A/B`).
Working tree was clean at clone time. Toolchain on this machine: git 2.56.1, gh 2.108.0
(not logged in — clone was public HTTPS), cargo 1.101.0, omp 19.9.1.

## Read first, in this order

1. `MINIMAX-TASKLIST.md` — accurate checkpoint state, exact next step per item.
   Note: it was written at an earlier checkpoint (`74ab01b`); this clone is at `7de7b7ca`.
2. `CHANGELOG.md` — Unreleased section first; changelog every change, no exceptions.
3. This file (`HANDOFF-MOVE.md`).
4. `AGENTS.md`, `PORT_STATUS.md`, `PORT-CHECKLIST.md` as the tasklist directs.

## Work queue (resume in this order)

### 1. SIWC — Sign in with ChatGPT OAuth (FIRST)
Mapped only, no code written yet. Dynamic client registration, PKCE loopback
`http://127.0.0.1:<any-port>/auth/callback`, scopes
`openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`,
`store:false` + streaming. No client key/secret, no API-key fallback, plan/free model
list from the plan endpoint (not the API catalog), Luna included if the plan offers it.
Separate token store: removing API keys from Hermes must not affect Hermex ChatGPT
OAuth — prove it with a test. Current blockers in code are mapped in
`MINIMAX-TASKLIST.md` section (1) (`src/provider/runtime.rs` client-ID gate,
`src/cli/auth.rs` `--browser` PKCE rejection, `codex_available_models` catalog call).
Regression tests required: no client-ID gate, no silent API fallback, token refresh,
model list. Live verify in an isolated profile; owner browser login only if needed —
ask, never fake it.

### 2. UI-first providers
Audit not started. Providers must be set up entirely in the UI; audit ALL
terminal/CLI references in the Hermex UI (provider setup, auth, update, errors,
empty states, help) and replace with in-app flows. Terminal only as an optional,
clearly labeled advanced fallback. Report the audit list (string, file:line,
replacement flow) plus proof. Known terminal strings are listed in
`MINIMAX-TASKLIST.md` section (2).

### 3. Animated update screen (Hermes parity)
Not started. Implement the animated update screen (checking / downloading /
installing / restart states, progress, version from-to, error/retry in UI) wired to
the real `hermex update` mechanism, and fix backend/frontend version mismatch
detection (Bug B). Existing status-only UI and bridge points are mapped in
`MINIMAX-TASKLIST.md` section (3).

### 4. Claude import
Not started. Local import of the user's own Claude Code token / setup-token only,
user-supplied, clear account-risk warning label in UI, no bundled credentials, no
client impersonation in release. API-key and OpenRouter lanes remain clearly labeled
alternatives. Existing Codex/Qwen import code is the reference; see
`MINIMAX-TASKLIST.md` section (4).

### 5. P0 desktop bugs (Bug A / Bug B)
- Bug A: sidebar / session-list stale scopes (first start shows stale Murphy chats;
  local sessions disappear until a new conversation). Evidence gathered, fix not
  designed; lead is the crossed `(local, murphy)` request boundary.
- Bug B: running-vs-installed version skew / update blindness (Tauri never sets
  `bundleSwapPending`; plan: on-disk `--version` vs `build_version()` detection).
Full evidence and exact next steps: `MINIMAX-TASKLIST.md` section (5).

## Release target

Next release target is `v1.1.2-p4-rs` (p increments per release, resets on version
bump; Cargo version = target version; changelog carries upstream version + commit).
Latest published/installed/verified release is `v1.1.2-p3-rs`. Final `1.1.2` gate is
unchanged: full review + full E2E, zero untested except owner accounts/decisions,
changelog each change, never delete working features.

## Standing rules

- Changelog every change; keep status docs current.
- Verify live in the owner's surface with an isolated profile — CI/compile success
  alone is not proof.
- Never close, kill, repack, or modify the owner's running Hermex / Hermes /
  browser / other apps. Builder testing isolated and off-screen, separate profile /
  data directory / ports; stop only process IDs you spawned.
- Hermex is the product; Hermes is the upstream oracle and the owner's separate app.
- No bundled OAuth client IDs, no prohibited subscription-OAuth reuse, no gray
  credential reuse. Secrets only via the owner's secure entry — never ask for a key
  in chat, never invent one.
- Nothing is claimed done without proof in the surface the owner sees.

## Catch-up steer checkpoint (Dec 31, 2026 — DESKTOP-LC1H94G / OMP DeepSeek 1214)

- Single-lane Hermex builder now on `DESKTOP-LC1H94G` (`C:\Users\Pargon\Desktop\Hermex-OMP`, branch `main`,
  HEAD `7de7b7ca`); main PC `DESKTOP-QQOELTK` MiniMax worker is **paused** — do not restart or duplicate
  there (CPU cooling).
- Product is **Hermex**; upstream Hermes (tag v1.1.1, commit `4f198968`) is the oracle and the owner's
  separate running app. Never close/kill/repack owner Hermes/Hermex; builder tests are isolated/off-screen.
  Upstream reference clone for this session: `C:\Users\Pargon\Desktop\hermes-v111-ref` (not committed).
- Owner P0 order for this lane:
  1. **Session list stale scopes (Bug A)** — Murphy homelab first start shows 149 old chats, `+` click
     refreshes pfp/rows; local Hermex 19 chats vanish until a new conversation. Prime lead: crossed
     `(local, murphy)` request boundary in bridge `apiStub` (remote connectionId vs profile).
  2. **Update mismatch (Bug B)** — `hermex update` says up to date while backend p2 / frontend p3;
     add on-disk `--version` vs `build_version()` skew detection (`bundleSwapPending`, CLI message,
     bridge fields).
  3. **Renderer saturation** — heartbeat stall 21 s no auto-reload (currently diagnostics-only by
     design), per-session N+1 `/api/sessions` 2.5–3.6 s, `/api/profiles` up to 40.8 s, sidebar 9.7–26.7 s,
     cron 23.5 s. Need batch/cache/debounce, non-blocking renderer, timeouts/cancellation, state-safe
     watchdog with regression tests (slow-backend / click / stall) before re-enabling any auto-reload.
  4. **Sign in with ChatGPT (SIWC)** — dynamic client registration, PKCE loopback 127.0.0.1 any port
     `/auth/callback`, scopes `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`,
     `store:false` + streaming; plan/free models (Luna when offered); no client key/secret; no silent
     API-key fallback (API keys cannot serve free/plan models; removing Hermes keys must not affect
     Hermex plan OAuth). Separate token store (`~/.hermex/auth.json`) proven by test.
  5. **UI-first providers** — audit/remove terminal/CLI setup references from UI; terminal only as
     optional labeled advanced fallback.
  6. **Animated update screen** — parity states (checking/downloading/installing/restart), progress,
     version from→to, error/retry wired to real `hermex update`.
  7. **Claude import** — local import of the user's own Claude Code token/setup token only, clear
     account-risk warning in UI, no bundled credentials, no client impersonation; API key + OpenRouter
     OAuth remain sanctioned lanes.
- Owner verification checklist: agent reads SOUL/identity correctly, System.md + Memory, Skills,
  Plugins with detailed info, website installer handed to Murphy (remote; do NOT duplicate website
  backend work here), Refresh Models never empty, Codex `openai-codex` + Luna live, Deploy
  empty-tools 400 proof, `hermex upgrade` first-try self-verify, installer GUI/TUI official one-liner
  only (no script-policy disabling), docs/AGENTS.md organization, sidebar-fix commit hook issue in
  Hermes checkout (do not revert fix).
- Open owner decisions (do not block silently): Rust-Anything `size` waiver (~2433 vs 536 lines),
  SOUL identity wording, signing publisher, GPUI (Tauri ships until parity approved); OpenAI 429 was
  quota/billing (not auth).
- Release discipline unchanged: `v<version>-p<N>-rs`, final 1.1.2 only after full review + full-agent
  E2E with zero untested except owner accounts/decisions; changelog every change; never delete working
  features/providers/models; verify live in isolated profile.
- Environment note: this Windows host has cargo/rustc 1.99.1 (MSVC auto-installed), git, gh (not logged
  in), omp, no Node/npm/pnpm/Python on PATH; renderer overlay builds via GitHub Actions `desktop.yml`
  (Node 26 + pnpm 12 from upstream v1.1.1 checkout). Local Rust checks use `cargo` against the root
  crate and `desktop/tauri` (shared Cargo target may be heavy; isolated target dirs as needed).

## Bug A root cause locked + implementation start (Dec 31, 2026 — DESKTOP-LC1H94G)

- Root cause: bridge local `hermes:api` never appends ambient `?profile=`; Tauri `hermes:api`
  ignores `request.profile`; Tauri local `hermes:connection` hardcodes `profile: "default"` and omits
  `sharedPrimary: true`, so renderer shared-primary routing misses and secondary/local routes cross
  (`conn:local::murphy` in boot log); `web_server.rs::session_detail` / `search_sessions` ignore
  `?profile=`; `web_profiles.rs::session_row` reloads `sessions-meta.json` per row.
- Implementing first P0 fix now: bridge + Tauri path profile scoping, Tauri local descriptor
  `profile`/`sharedPrimary`/`registryScoped`, backend `profile_for` in session list/detail/search,
  per-profile meta reuse, regression tests, isolated multi-profile verification, changelog. See
  `MINIMAX-TASKLIST.md` "Bug A / gateway root cause locked".
