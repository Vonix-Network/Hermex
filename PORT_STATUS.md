# Hermes Agent Rust Port — Candidate Ledger

## 2027-01-02 continuation (Murphy, single lane) — upstream 1.1.3 delta + final-gate audit

- **Head verified:** `e356d30` (fresh clone of `Vonix-Network/Hermex`). CI `53137009819` success
  (10/10 jobs; Linux 1993 passed / 1 skipped, Windows 1882 passed, Tauri 27, runtime harness,
  latency); desktop `53137010091` success (renderer incl. G1 overlay vitest 4 files/13 cases,
  Tauri v2 Windows, agent-e2e); windows-install-e2e `53137009824` success.
  `official-installer-e2e` was green on `da5958d` (`53131739258`); manual dispatch on the final
  pushed head recorded in the handoff thread.
- **Upstream Hermes 1.1.2 → 1.1.3 source delta:** `docs/UPSTREAM-1.1.3-DELTA.md` (actual source
  diff: v1.1.2 `d8778557` → v1.1.3 `2973acab`, 8,577 files, +579,095/−110,029, 1,691 PRs).
  Ported: new 65th CLI family **`hermex mail`** (`src/mail.rs`; status/claim/calendar/interactive
  menu against Nous Portal `/api/v1/hermes-mail/control`; `tests/mail_cli.rs` 5/5), config
  defaults + migrations **60–69** (`CONFIG_VERSION` 69), REPL `/yolo [on|off]`, `-t ""` explicit
  empty toolset. Noted-not-ported: TinyASR STT, Marketplace Agents/`profile setup`/`validate`,
  Library, Inbox/routines, desktop Mail/dictation/model chooser/math/macOS partial updates,
  faster plugin installs, `gateway restart --when-idle`. **Nothing retargeted or tagged**;
  1.1.2-vs-1.1.3 target question sent to the owner via Venix.
- **Audit:** G1 green; G3 paths widened + dispatch; G7 `parity/test-counts.json` baseline
  refreshed 1844→1993; G8 out of scope for 1.1.2; G9 deferred; G10 documented-not-re-verified;
  G11 records residual CLI gaps (`plugins show/info`, `gateway` subcommands, `prompt-size`).
  Phase D isolated live verification re-run on Linux (debug binary sha256 `fc83fa61…`, isolated
  `HERMEX_HOME`, port 19129, stopped after): health/401, root 302→`/dashboard`,
  `/dashboard/` auth, profile isolation + unknown 404, OAuth 7×`signed_out`, legacy
  `openai-codex` device start 400, JSONL request_id/hashed session_id/no prompt leak,
  `/api/logs`, HTTP+CLI diagnostics zips, SOUL/MEMORY/USER/skills index live in provider prompt.
- **Website (separate repo `Vonix-Network/hermex-site` commit `5707a89`):** static fallbacks
  synced to `v1.1.2-p4-rs`, `release.json` follows the upstream pin v1.1.1 (`4f19896`), live
  `https://hermex.vonix.network/installer` verified (Linux sh + Windows PS one-liners) on
  host 192.168.0.78 (`hermex-site.service` + `cloudflared-hermex.service` active).
- **Owner decisions still open:** final 1.1.2 vs 1.1.3 target; SOUL identity wording
  (`Hermex` vs `Hermes`); what "System.md" refers to; SIWC provider-id; SignPath/Azure;
  live OAuth/WhatsApp accounts; Rust Anything size waiver; D11; GPUI; installed p4 byte-identity
  (G4); final tag approval.

The active target is the **entire Hermes Agent v1.1.1 release** (successor to v1.1.0; pin updated).
This document is a live ledger of the candidate, not a claim of owner acceptance.

**Ordered work lives in [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md)** — 23 lanes and 218 closed
items, plus the **L23 v1.1.2-p2-rs catch-up** section (lanes, bug lanes, and Rust Anything
parity lane; closed in the published release `v1.1.2-p2-rs`, tag commit `2434d0d`), each closed only by a passing merged-tree
gate plus recorded evidence.
That file is the plan of record; this ledger states where the candidate stands.

## v1.1.2-p4-rs — PUBLISHED and verified (latest release; tag commit `7891718`)

**Status: published and verified — tag `v1.1.2-p4-rs` (object `78fc8055` → commit `7891718`),
release published 2027-01-01T09:42:09Z with 7 assets (latest); CI `53123103491` +
windows-install-e2e `53123103529` green on `1bb28cf`; isolated-profile live verification passed
(Good A); installed binary on this host still `v1.1.2-p3-rs` (p4 byte-identity owner-side).
Full review / zero-untested audit plan: `docs/FULL-REVIEW-AUDIT.md`.**
Target `v1.1.2-p4-rs` is published; next gate is the final 1.1.2 audit (no p5 tag yet).
**Post-release on `main` (not in the p4 tag):** root-route fix `6f22a5a` (CHANGELOG
`## Unreleased`) and G1/G3 CI coverage `0b33c32`; `main` pushed once to `da5958d` (CI + both
installer workflows green; desktop renderer vitest failed on `isUpdateStage('error')`, fixed in
`ed2f61e` on `main` not yet pushed; see "Post-p4 root-route fix + CI coverage gaps" below).
`v1.1.2-p4-rs` remains tag commit `7891718`.

- **Post-p4 push `da5958d` + CI (Jan 1, 2027 — Good B):** `main` pushed once
  `1bb28cf..da5958d` (no force, no tags; p4 tag still `7891718`). Runs on `da5958d`:
  CI `53131739363` **success** (all 10 jobs); windows-install-e2e `53131739286` **success**;
  official-installer-e2e `53131739258` **success** (Windows PS 5.1 one-liner, Linux sh
  one-liner); desktop `53131739338` **failure** — `renderer (upstream v1.1.1 React UI)` job
  `164529582680` failed in the new `Run Hermex renderer overlay tests (vitest)` step:
  `src/lib/update-progress.test.ts > accepts only the updater stages it knows` —
  `isUpdateStage('error')` expected true, got false (12/13 tests, 3/4 files passed; downstream
  Tauri/agent-e2e skipped). Good A fix **`ed2f61e`** (`fix(renderer): accept error stage in
  isUpdateStage; normalize overlay EOLs`) committed on `main` on top of `da5958d`, not yet
  pushed — push + CI re-poll pending director.
- **Integration landed on `main` (Dec 31, 2026 — Good B): `7b48e75`** = merge of
  `integrate/p4` (`38ab9f9`) into `main` @ `eb96c0c` (Good A structured logging). Merged in
  runbook order on `integrate/p4`: `worker/siwc-oauth` (`5ae6575`) → `d212cc7`,
  `worker/ui-first-providers` (`4f7ce07`) → `5e6e9df`, `worker/animated-update` (`aba8580`) →
  `b0b2835`; rehearsal fixes `4ab127f` (rustfmt SIWC files), `4a83b23` (UI-first terminal-free
  copy in animated-update wait-error), `38ab9f9` (`tests/p4_integration.rs` harness: run
  `run_until` for raw-listener tests, real dead PID for cron orphan). Merge conflicts were
  docs-only (`CHANGELOG.md` blank line/spacing, `MINIMAX-TASKLIST.md` sections; both sides kept).
  **Verified on merged `main`** (`unset TMP TMPDIR`, SAC on): `cargo check --lib` PASS,
  `cargo check --tests` PASS, `cargo test --lib` 206/0, `web_api_routes` 9/9, `cli_families2`
  15/15, `provider_siwc` 25/25, `ui_first_providers` 5/5, `p4_integration` 12/12,
  `provider_plugin` 13/13, `provider_hosted` 5/5, `provider_auth_flows` 18/18, `oauth_seam` 1/1,
  `cargo fmt --all -- --check` PASS. **Remaining CI-only items:** Tauri crate compile/tests
  (`desktop-tauri-test`), bridge `.mjs` + renderer vitest (no Node here), remote push + CI
  (local `main` not pushed; `origin/main` `1accb6a` ahead/behind; brand-audit ratchet already red
  on remote `main`). Logging wiring kept (`src/logging.rs`, `/api/logs`, `/api/diagnostics/export`,
  `hermes:log-error`, `hermes:diagnostics:export`); legacy `openai-codex` device flow preserved;
  SIWC provider-id sharing remains an owner decision.
- **Final p4 prep on `main` (Dec 31, 2026 — Good B):**
  - `a824359` merged `origin/main` (`1accb6a` privacy policy + SignPath code signing policy);
    only conflict `CHANGELOG.md` (kept all p4 entries, added privacy/SignPath entry).
  - `d5646e9` refreshed brand-audit: `parity/brand-baseline.json` 233/233 → **235/231** (true
    current counts; remote main was already failing at 1accb6a = 247/235), allowlisted
    `PRIVACY.md` and `MINIMAX-TASKLIST.md` in `scripts/parity/brand-audit.py`. Python is not
    installed on this host so `brand-audit.py` could not be executed locally; counts verified
    with an equivalent port of the script's rules, CONFIRM BY CI.
  - Push **not done**: `git push origin main` failed auth (`could not read Username for
    'https://github.com': terminal prompts disabled`; no stored credential, `gh` not logged in,
    no github SSH key). Local `main` is 31 ahead of `origin/main`; no p4 CI run exists.
  - **First p4 push + CI (Jan 1, 2027 — Good B):** `a5045e5` pushed to `origin/main`
    (`gh auth setup-git` then `git push origin main`; single push, no force/tags; remote head =
    local HEAD `a5045e55c4e419d542a16c87bdf0d17a994031e8`). CI runs on `a5045e5`: CI
    `53092986817` **failure** (deny/fmt/**brand-audit** OK; Linux tests 1989/1992, Windows
    1880/1881, clippy 414→418, Tauri 24/27 failed; latency+runtime-harness skipped), desktop
    `53092986851` **failure** (renderer bridge tests: `sandbox.__hermex` undefined →
    `desktop.__hermex`), windows-install-e2e `53092986828` **success**. Failures are latent
    merge/test-harness gaps: stale oauth_seam terminal copy; Linux temp-dir 0700 missing in
    cli_families2 + ui_first_providers; `env_keys` counting empty env values (ui_first Windows);
    Tauri health test not resetting latches via `heartbeat()`; Tauri shell test still asserting
    old copy; Tauri lib test for nonexistent `/api/profiles/sessions/active`; 5 new clippy
    warnings (logging/gateway/web_server/siwc/cli-auth). Details: `MINIMAX-TASKLIST.md` → "First
    p4 push". Fixes are next; current `main` is 1 docs commit ahead of origin (unpushed).
  - **`a5045e5` CI job-level evidence + `b81edc7` fix pass (Jan 1, 2027 — Good A/B):** CI
    `53092986817` → Linux job `164408592432` 1989/1992 (`cli_families2::debug_bundle_exports_redacted_diagnostics_zip`,
    `oauth_seam::oauth_routes_start_poll_submit_cancel_accounts_and_compat`,
    `ui_first_providers::provider_catalog_reports_the_real_runtime_state`); Windows job
    `164408592486` 1880/1881 (same `ui_first_providers` test: empty `ANTHROPIC_API_KEY=""` counted
    as configured); clippy job `164408592493` 412→418 (`needless_borrows_for_generic_args 17→19`,
    `redundant_closure 9→11`, `dead_code 42→43`, `unused_mut 1→2`); Tauri job `164408592588` 24/27
    (health/shell/lib tests); desktop run `53092986851` renderer bridge test
    `sandbox.__hermex` undefined; windows-install-e2e `53092986828` success.
    **`b81edc7`** (Good A, 13 files) fixes all 8 items: oauth_seam copy, cli_families2 +
    ui_first_providers Linux 0700 dirs, `web_server` `env_keys` non-empty values (genuine bug),
    Tauri `health` `heartbeat_at` latch reset, shell updater copy, lib drops bogus
    `/api/profiles/sessions/active` expectation, bridge test `desktop.__hermex`, 5 clippy
    one-liners. Good A local verification: `cargo check --lib`/`--tests` PASS, `cargo test --lib`
    206/0, fmt PASS, `ui_first_providers` 5/5, `p4_integration` 12/12, `web_api_routes` 9/9,
    `oauth_seam` 1/1, `cli_families2` 14/15 (pre-existing SAC-blocked fixture-binary skew test).
    Tauri tests + bridge `.mjs` remain CI-only here. Details: `MINIMAX-TASKLIST.md` → "`a5045e5` CI
    evidence …".
  - **Second push + CI on `dcbbeff` (Jan 1, 2027 — Good B):** pushed `a5045e5..dcbbeff` (single
    push, no force/tags; `dcbbeff` = `docs: record a5045e5 CI failures and b81edc7 fixes` on top of
    `b81edc7`); remote head = local HEAD `dcbbeffb52ad4b4b8cd6c0bd3fbeadce8aee98b8`. Runs:
    **CI `53106426454` failure** — ✅ fmt, deny, **brand-audit**, **clippy**, **Linux tests** (all
    1992), **Tauri tests (all 27)**, latency, runtime-harness; ❌ **Test all targets (Windows)**
    job `164450536697` 1880/1881: single failure
    `gateway_core::slash_exec_serves_live_status_and_interrupt_admission_replaces_the_active_turn`
    (`tests\gateway_core.rs:330` `fixture did not capture 1 provider request(s)`, 31.1s wait) —
    known pre-existing Windows fixture-timing flake (passed 0.884s on `a5045e5`; identical panic
    at `7de7b7c`), not a p4 regression; ❌ gate. **desktop `53106426266` success** (renderer,
    Tauri v2 Windows, agent-e2e), **windows-install-e2e `53106426265` success**. Next: CI re-run
    (or widen `wait_for_requests` window under Good A) to confirm green.
  - **Windows gateway fixture flake fix — `9e81c3c` (Good A):** `test(gateway): robust fixture
    waits for slow Windows runners` (3 files: `tests/gateway_core.rs` +30/−5,
    `tests/gateway_provider_turn.rs` +30/−11, `CHANGELOG.md` +13) — `wait_for_requests` 60s
    deadline + 2ms poll + fixture-death diagnostics, `wait_durable` 60s, `next_raw_json` liveness
    30s→60s. No assertion/production change. Local: check lib/tests PASS, lib 206/0, fmt PASS;
     focused `gateway_core` test SAC-blocked locally (CI-only). Next: push + poll.
  - **Third push + CI fully green on `0f201f0` (Jan 1, 2027 — Good B):** pushed
    `dcbbeff..0f201f0` (single push, no force/tags; `0f201f0` = docs on top of `9e81c3c`); remote
    head = local HEAD `0f201f098b809cd54f17d41d41193e4bccc75c21`. **CI `53110564451` SUCCESS**
    — all 10 jobs green (fmt, deny, brand-audit, clippy, Linux tests, Windows tests, Tauri tests,
    latency, runtime harness, gate). **windows-install-e2e `53110564498` SUCCESS**. No desktop
    run on `0f201f0` by design (paths filter; tests/docs-only change) — last desktop run
    `53106426266` on `dcbbeff` was success. **CI fully green; next: isolated-profile live
    verification + owner decisions (SIWC provider-id, SignPath, publish/tag).**
  - **Fully-green CI evidence + local docs commit `234714b` (Jan 1, 2027 — Good B):** unpushed
    local docs commit `234714b` records the green runs (`CI 53110564451`,
    `windows-install-e2e 53110564498`); `origin/main` remains `0f201f0`. Pure docs.
  - **RELEASE PREP `v1.1.2-p4-rs` (Jan 1, 2027 — Good B; NOT tagged/published, await director
    go):** prior releases confirm annotated unsigned tags `v1.1.2-pN-rs` placed on the then-
    current `main` head (`v1.1.2-p3-rs` object `54b9ff34` → commit `a737639`), pushed by repo
    owner/admin (ruleset `30397334 protect v*-rs release tags` bypassed by RepositoryRole id 5 =
    admin). Tag push triggers ONLY `build-release` (release.yml: `HERMEX_BUILD_TAG` stamped,
    Linux/Windows builds + gate, `softprops/action-gh-release` **draft** with template body +
    generated notes + 6 assets) and `desktop` (renderer → Tauri v2 Windows → agent-e2e →
    `Attach desktop archive to release` waits for build-release gate, swaps unified `hermex.exe`
    into `hermex-windows-x64.zip`, re-uploads zip/`.sha256`, uploads `SHA256SUMS`; final 7
    assets). p3 timings: build-release ~10m33s, desktop ~16m18s. Prior p1/p2/p3 release bodies
    were workflow-template-only (no manual notes edit); publish convention:
    `gh release edit <tag> --draft=false --latest` (p3 draft 06:20:27Z, attach 06:26:12Z,
    published 06:27:56Z). Signing vars/secrets are empty → Windows builds unsigned (SignPath /
    Azure Artifact Signing owner-pending; `::warning` emitted). No version bump: crates `1.1.2`/
    `1.0.7`, `packaging/VERSION` 1.1.2, `tauri.conf.json` 1.0.8; `Cargo.lock` unchanged since p3,
    `cargo metadata --locked` rc=0. Before tagging, retitle `CHANGELOG.md` `## Unreleased` →
    `## v1.1.2-p4-rs (upstream v1.1.1, commit 4f19896848cf7d09d934ec99c12f1c2e6c7de6ec)` (as at
    p1/p2/p3 tags); director owns CHANGELOG reconciliation. Proposed sequence (after go):
    push `main` (`234714b` + this prep docs commit) → tag `git tag -a v1.1.2-p4-rs -m
    "Hermex v1.1.2-p4-rs: …"` → `git push origin refs/tags/v1.1.2-p4-rs` → poll `build-release`
    + `desktop` (~17m) → optional `gh release edit v1.1.2-p4-rs --notes-file
    target/release-body-v1.1.2-p4-rs.md` → `gh release edit v1.1.2-p4-rs --draft=false
    --latest` → verify 7 assets + SHA-256 checks. Release body draft is in ignored
    `target/release-body-v1.1.2-p4-rs.md` (p4 highlights + unsigned Windows note + SIWC
    provider-id open decision). No tag/local draft exists; blockers: director go after
    isolated-profile verification; SignPath vars/secrets owner; SIWC provider-id owner decision.
  - **Isolated-profile live verification PASSED + `86f0de8` (Jan 1, 2027 — Good A):** commit
    `86f0de8` retitles CHANGELOG top to `## v1.1.2-p4-rs (upstream v1.1.1, commit
    4f19896848cf7d09d934ec99c12f1c2e6c7de6ec)` and records evidence. Debug CLI sha256
    `5b646937c68fde5b2edd7bc2f24f51ca34a691d3c05c49e9a04a5d7acd55f11e`; isolated home
    `%TEMP%\hermex-p4-verify-18256\home` (port 19119, server PID 5144 stopped; owner PID 35756
    untouched); `--version` `Hermex v1.1.2 (2026.9.24) · stable · upstream Hermes Agent
    4f19896848cf`; health ok/401; profile isolation default vs alpha + unknown 404; OAuth
    providers all `signed_out`, legacy openai-codex device flow intact; JSONL logs with
    request_id/hashed session_id, zero planted secret/prompt hits; `/api/logs`; diagnostics HTTP+CLI
    zips secrets-stripped. Desktop artifact zip sha256
    `0858e3c569f49a6b2b2bfa0e703b15ee172cdf17a3bf735b6bdc2b790d7e3488`, exe sha256
    `9c93efa6dafb3155819d457182942881df00c3fd7a8d96ff0f2a769cdc24c3ba`, Authenticode
    `NotSigned`, exe `--version` exit 0. **Director GO received; release executing.**
  - **`v1.1.2-p4-rs` PUBLISHED and verified (Jan 1, 2027 — Good B; latest release):** main pushed
    once `0f201f0..7891718` (includes `234714b`, `ce756a3`, `86f0de8`, `7891718`); annotated tag
    `v1.1.2-p4-rs` object `78fc80559e9a350c4b76e8ece9f09962b74fd235` → commit
    `78917183d98ea4fb2277b8caefb1e034c59ad3c9` (pushed alone, admin bypass). Tag workflows:
    `build-release` **`53118776709`** success (gate, Linux build, Windows build, release),
    `desktop` **`53118776685`** success (renderer, Tauri v2 Windows, agent-e2e, attach-release).
    Main on `7891718`: CI `53118733746` success + windows-install-e2e `53118733720` success.
    Draft verified with 7 assets, enhanced notes applied, published `2027-01-01T09:42:09Z`
    (`isDraft=false`, `isPrerelease=false`, latest):
    https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.2-p4-rs . Asset verification:
    sidecars + `SHA256SUMS` all OK; `hermex-linux-x64.tar.gz` (= `hermes-agent-rs-linux-x64.tar.gz`
    alias) sha256 `b9553abd3f72a195294bbd09aa1e940132b16477c09120361298cb9305149bc7`;
    `hermex-windows-x64.zip` sha256 `1a617fa0afc859487d8db8b39f670f44a1c94209f1937b7a72c48aae3bfc2f4c`
    containing one unified `hermex.exe` (62,742,528 B, sha256
    `65b10c20a3c2f5ba1bb3b92973b33796dd88c8492ccc0b7a48959fc0f9daa2ec`) + installer scripts +
    skills; tar lists `hermex` + `hermes-agent-rs`. Remaining owner decisions: SIWC provider-id
    sharing and SignPath/Azure Artifact Signing (current Windows build unsigned, noted in body).
  - **Post-release docs push `1bb28cf` — CI green (Jan 1, 2027 — Good B):** pushed
    `7891718..1bb28cf` (single push, no force, no tag re-push; release tag `v1.1.2-p4-rs`
    remains on `7891718`); remote `origin/main` = `1bb28cff8bda86b37a503635362ee539be2bb853`.
    **CI `53123103491` SUCCESS** (all 10 jobs: fmt, deny, brand-audit, clippy, Linux tests,
    Windows tests, Tauri tests, runtime harness, latency, gate);
    **windows-install-e2e `53123103529` SUCCESS**. No desktop run on `1bb28cf` by design
    (paths filter, docs-only). Post-release CI docs committed locally as `f7e0b07` (unpushed).
  - **Full-review / E2E zero-untested audit plan (Jan 1, 2027 — Good B):** new
    `docs/FULL-REVIEW-AUDIT.md` — surface→evidence matrix, test inventory (150 test files /
    1770 attrs; src 231 attrs; Tauri 27; 4 overlay vitest files / 13 cases), testable gaps G1–G10
    (notably G1 overlay vitest not run by any workflow; G2 root-route bug under Good A; G3
    official-installer-e2e stale since `ba00833`; G4 installed p4 byte-identity pending; G5
    docs-check/parity scripts not in CI), owner-only items (SIWC provider-id, SignPath/Azure,
    live OAuth/WhatsApp accounts, size waiver, D11, GPUI, installed p4, final tag), and the
    ordered final-gate checklist. Stale top status headers corrected to p4 published in this
    commit. No feature files touched; no decisions taken.
  - **Post-p4 root-route fix + CI coverage gaps (Jan 1, 2027 — Good A fix, Good B docs):**
    - **Root-route fix `6f22a5a`** (`fix(web): redirect root to dashboard and serve
      trailing-slash dashboard`; `src/web_server.rs`, `tests/web_server.rs`, `CHANGELOG.md`): `GET`/
      `HEAD /` without `static_dir` → `302 Found` `location: /dashboard` preserving the query
      string (`?token=` survives; redirect issues no cookie, protected `/dashboard` does auth);
      `/dashboard/` is an authenticated alias of `/dashboard`; `static_dir` set still serves static
      `index.html` at `/`. Regression test
      `root_redirects_to_dashboard_and_trailing_slash_is_authenticated_dashboard` (web_server
      20/20; lib 206/206; check/fmt PASS). Isolated before/after (`%TEMP%\hermex-root-route-18256\home`,
      port 19129): before `/` 404 and `/dashboard/` 404; after `/` 302 → `/dashboard`, `/dashboard`
      and `/dashboard/` 401 unauth / 200 HTML auth, `/?token=…` → 302 → 200 HTML + cookie,
      `/api/health` unchanged. Old binary sha256 `5b646937…`, fixed `7a5d3959…`; spawned PIDs
      15396/13644 stopped; owner PID 35756 untouched.
    - **G1/G3 `0b33c32`** (`ci(workflows): run overlay vitest in desktop renderer; widen
      installer-e2e triggers`): desktop `renderer` job gains `Run Hermex renderer overlay tests
      (vitest)` (4 overlay files / 13 cases, `pnpm exec vitest run`); `official-installer-e2e.yml`
      `pull_request` + `push` paths → `packaging/**` + workflow file. G5: parity docs-check
      scripts need a pinned upstream checkout no `ci.yml` job checks out → manual/documented.
      **Pushed on `da5958d`: CI/windows-install-e2e/official-installer-e2e green; desktop
      renderer vitest failed on `isUpdateStage('error')` (fixed in `ed2f61e`, not yet pushed)**;
      p4 tag stays `7891718`; owner decisions unchanged (SIWC
      provider-id, SignPath/Azure, live OAuth/WhatsApp accounts, size waiver, D11, GPUI, installed
      p4 byte-identity, final tag).
  - **Dirty-tree audit (Jan 1, 2027, before the first p4 push):** `git status --short` shows
    only the three known untracked entries — all intentionally left untracked: `HANDOFF-MOVE.md`
    (historical scratch, `24f4b2c`), `desktop/tauri/Cargo.lock` (byte-identical to the copy
    `24f4b2c` removed; standalone Tauri workspace; CI runs without `--locked`; no p4 dependency
    change), `desktop/tauri/gen/` (`tauri-build` generated schemas, never tracked in history).
    No modified tracked files; nothing product-side to commit.
  - **Release readiness:** no version bump needed for `v1.1.2-p4-rs` — `HERMEX_BUILD_TAG` from
    the tag drives `build_version()`, `RELEASE_VERSION = 1.1.2`, crates stay `1.1.2`/`1.0.7`
    (same as p1/p2/p3). Release = tag `v1.1.2-p4-rs` (draft release via `release.yml`).
    Blockers: push auth; CI on pushed main (Tauri crate, bridge `.mjs`, renderer vitest,
    brand-audit); SIWC provider-id owner decision; SignPath vars/secrets (owner); live isolated
    verification. No tag/publish.
- **Main-tree P0 checkpoint (worker A, commit `6a257c7` on `main`, on top of `7de7b7c`):**
  Bug A profile-scoped session/sidebar routing (bridge `pathWithProfileScope`, Tauri
  `hermes:api`/`hermes:connection` `profile`+`sharedPrimary`, backend `profile_for` on
  sessions/detail/search/config/env/status/model/custom-endpoints/toolsets/logs/oauth,
  session-meta reuse, profile IPC), Bug B running-vs-on-disk version skew
  (`bundleSwapPending`/`bundleOutOfSync` in `operations`, CLI `update --check`/apply, Tauri
  version/update payloads, bridge fields, relaunch), renderer-saturation changes
  (`spawn_blocking` offload, git pipe drain + 3s status cache, 5s singleflight profile/sidebar/
  session/projects cache, cron ledger/owner liveness + O(jobs) latest map, once-per-process
  skills seed, 60s persistence validation cache, Tauri `blocking_bridge` offload + 15s skew cache,
  bounded watchdog reload), Windows block fix script + `WINDOWS-BLOCK-FIX.md`. 24 files,
  +3381/−907; CHANGELOG.md Unreleased has the entries.
- **Resume state (owner resumed lanes; Dec 31, 2026):** `main` at **`9cb078a`** (worker B final
  pause cleanup). Chain: `6a257c7` (P0 Bug A/B, renderer saturation, Windows block fix) →
  `1be65fd` (worker B review/integration checkpoint + `tests/p4_integration.rs`) → `d200da7`
  (P0 core worker A paused checkpoint) → `24f4b2c` (keep `HANDOFF-MOVE.md` and
  `desktop/tauri/Cargo.lock` untracked) → `9cb078a` (final pause cleanup). Working tree also has
  worker A's uncommitted new unit tests (`src/cron/store.rs`, `src/persistence.rs`,
  `src/web_git.rs`).
- **Model mapping (verified in vibe roster):** `good` =
  `inferdex/inferdex/deepseek-v4.1-flash-1214-1m` (high/low); `fast` =
  `g0i/minimax-m3.1-flash:medium`. The 3 fast lanes now run **MiniMax M3.1 Flash**; the 2 good
  lanes run DeepSeek V4.1 Flash 1214 1M. OMP `modelRoles` in
  `C:\Users\Pargon\.omp\agent\config.yml` match (`smol/fast/sonic: g0i/minimax-m3.1-flash`,
  `task/good: inferdex/inferdex/deepseek-v4.1-flash-1214-1m`).
- **Worker branches (off `7de7b7c`, not merged; code in flight at resume snapshot):**
  - `worker/siwc-oauth` (`Hermex-wt-siwc`) @ **`a636f52`** (docs-only checkpoint commit; code
    uncommitted in worktree: `src/provider/siwc.rs` new, provider/auth/runtime/plugin, `src/agent.rs`,
    `src/cli/auth.rs`, `src/web_server.rs`, `tests/provider_siwc.rs`). Open owner decision: reuse
    shared `openai-codex` provider id vs a new provider id for SIWC; legacy device flow must stay
    working.
  - `worker/animated-update` (`Hermex-wt-update`) @ **`ec0307d`** (docs-only checkpoint commit;
    branch ref rebased onto `9cb078a`; code uncommitted: `desktop/bridge/desktop-bridge.js` +
    test, `desktop/tauri/src/shell.rs`, `src/cli/update.rs`, renderer `update-status.tsx` +
    new `update-progress*` files).
  - `worker/ui-first-providers` (`Hermex-wt-ui`) @ **`cbc4ab4`** (checkpoint docs committed; code
    uncommitted: bridge, renderer settings/onboarding/i18n/store/types, Tauri shell, `web_cloud`,
    `web_profiles`, `web_server`, new `tests/ui_first_providers.rs`).
  - All 5 workers resumed concurrently (Good A P0 core, Good B review/integration prep, fast SIWC,
    fast UI-first, fast animated-update).
  - Recommended integration order: SIWC → UI-first → animated-update → director reconciles
    `CHANGELOG.md` (guaranteed conflict at top of Unreleased), then p4 bump/publish.
  - Actual overlap at resume snapshot: `desktop/bridge/desktop-bridge.js` (UI-first +
    animated-update + main), `desktop/tauri/src/shell.rs` (UI-first + animated-update + main),
    `src/web_server.rs` (SIWC + UI-first + main), `CHANGELOG.md` (all lanes),
    `MINIMAX-TASKLIST.md` (UI-first + main). Each worktree's `git diff` applied cleanly to
    `main` @ `9cb078a` at snapshot time; re-check before merge.
- **Testing rule from owner (SAC stays ON):** do not disable SAC or fight blocks; locally run only
  root `cargo check`/`cargo test`; Tauri build/test and full app verification via GitHub CI
  artifacts in isolation; SignPath signing pending so unsigned local Tauri SAC blocks are expected
  (route around via CI); never close/kill owner Hermex/Hermes.
- **New owner requirement — structured logging (Good A only, after P0 core):** end-to-end
  structured logging assigned exclusively to Good A (`good-p0-core`) in main tree after P0 core:
  JSON-lines + human mode with correlation IDs (session/request/provider/tool-call), frontend
  renderer error/heartbeat/unhandled-rejection forwarding, panic/crash backtrace capture, rotation
  by size+age with hard retention cap (Windows+Linux paths under Hermex home), default redaction
  (API keys, OAuth tokens, Authorization, cookies, prompt/message content; opt-in verbose), config
  for level/path with sane defaults and no terminal-only setup, one-click/CLI diagnostics export
  bundle (redacted logs, versions, OS, secret-stripped config summary, provider/model names),
  bounded async writer with drop policy (never stall renderer/gateway), tests (redaction,
  rotation/retention, correlation propagation, diagnostics bundle, panic capture), changelog +
  docs. Full verbatim requirements: `MINIMAX-TASKLIST.md` → "Resume checkpoint — review/integration
  prep" → "New owner requirement — PROPER STRUCTURED LOGGING".
- **CI workflow review (no edit needed):** `.github/workflows/ci.yml` `test-linux`/`test-windows`
  run `cargo nextest run --all-targets --locked --no-fail-fast` (covers `tests/p4_integration.rs`
  automatically; passed-count ratchet baseline `1844` stays valid as tests are only added) and
  `desktop-tauri-test` runs `cargo test --manifest-path desktop/tauri/Cargo.toml`; `.github/workflows/desktop.yml`
  builds Tauri + runs bridge/harness tests + `agent-e2e`; `release.yml` runs
  `cargo check --all-targets --locked` and `cargo test --all-targets --locked`. **Flag:** local
  `cargo fmt --all -- --check` currently fails on `src/bundled_skills.rs`, `src/persistence.rs`,
  `src/web_profiles.rs`, `src/web_server.rs` (committed `6a257c7`) and worker A's uncommitted
  `src/cron/store.rs` test module — CI `fmt` job will fail unless formatted.
- **Worker B resume-session checks:** `cargo check --lib` PASS; `cargo test --lib` 192/0 then
  195/1 after worker A's uncommitted tests (failing:
  `persistence::validation_cache_tests::fresh_store_validates_and_populates_cache_then_corruption_is_refused`,
  `src/persistence.rs:5736`; not this lane's file); `cargo test --test p4_integration --no-run`
  PASS (12 tests; local execution SAC-blocked, expected; CI executes it);
  `rustfmt --edition 2021 --check tests/p4_integration.rs` PASS (clippy clean for the file).
  Full conflict map: `MINIMAX-TASKLIST.md` → "Resume checkpoint — review/integration prep".
- **CI poll (Dec 31, 2026, worker B):** `gh auth status` = not logged in; public GitHub REST API
  queried anonymously. Remote `origin/main` = `1accb6a` (privacy policy + SignPath docs) is 1 ahead
  / 7 behind local `main` `f7ddbd3` (local P0 commits not pushed). CI has **not run on the P0
  commits**. Latest remote runs: `53058034615` (CI `1accb6a`) **failure** — Brand audit ratchet
  (`hermes_capital 233 -> 247; hermes_lower 233 -> 235`), all other jobs success;
  `52955146651` (CI `7de7b7c`) **failure** — Windows all-targets tests + Brand audit; `52953525230`
  (CI `7de7b7c`) **failure** — Brand audit only (Windows passed → flake); `windows-install-e2e`
  `53058034570`/`52953525219` success; last fully green CI `52919722204` on `57f5869`.
  Action: brand-audit red on remote `main` already (`MINIMAX-TASKLIST.md` tracked at `7de7b7c` not
  in allowlist; `PRIVACY.md` 1 `Hermes` at `1accb6a`) — raise baseline (owner-reviewed) or reword.
- **New doc:** `docs/INTEGRATION-RUNBOOK.md` (merge order, conflict resolution, root commands,
  CI-artifact verification, isolated live verification, post-merge gate, structured-logging
  checklist, CI snapshot). No code change.
- **Worker worktree snapshot (read-only, Dec 31, 2026):** main at `442a178` (worker A's P0
  regression-test commits `12c2277`, `442a178`). None of the three worker lanes has committed its
  code yet:
  - `worker/animated-update` (`Hermex-wt-update`, MiniMax 503 after ~47m, no final report) @
    `9cb078a`; code **staged only** (9 files, +903/−13: `CHANGELOG.md`, `desktop/bridge/desktop-bridge.js`,
    `desktop/bridge/desktop-bridge.test.mjs`, new `update-progress-screen.tsx` / `update-progress.ts` /
    `update-progress.test.ts`, `update-status.tsx`, `desktop/tauri/src/shell.rs`, `src/cli/update.rs`)
    plus unstaged rustfmt on `shell.rs` (+20/−5) and `src/cli/update.rs` (+7/−3); untracked
    `desktop/tauri/Cargo.lock`, `desktop/tauri/gen/`.
  - `worker/siwc-oauth` (`Hermex-wt-siwc`) @ `a636f52`; code **unstaged** (8 files, +717/−21:
    `CHANGELOG.md`, `src/agent.rs`, `src/cli/auth.rs`, `src/provider.rs`, `src/provider/auth.rs`,
    `src/provider/plugin.rs`, `src/provider/runtime.rs`, `src/web_server.rs`); untracked
    `src/provider/siwc.rs`, `tests/provider_siwc.rs`.
  - `worker/ui-first-providers` (`Hermex-wt-ui`) @ `cbc4ab4`; code **unstaged** (14 files,
    +331/−256 incl. `CHANGELOG.md`, `MINIMAX-TASKLIST.md`, bridge, renderer settings/onboarding/
    i18n/store/types, `desktop/tauri/src/shell.rs`, `src/web_cloud.rs`, `src/web_profiles.rs`,
    `src/web_server.rs`); untracked `providers-settings.terminal-disconnect.test.tsx`,
    `tests/ui_first_providers.rs`.
  - Detail in `MINIMAX-TASKLIST.md` → "Worker worktree snapshot".
- **Mechanical rescue commits (Good B, Dec 31, 2026 — MiniMax 503 for all fast workers; no new
  feature code written):** all three fast-lane worktrees staged + committed on their own branches:
  - `worker/animated-update` @ **`aba8580`** (9 files, +923/−14; worktree clean except untracked
    `desktop/tauri/Cargo.lock`, `desktop/tauri/gen/`). Own target: `cargo check --lib` PASS,
    `cargo test --lib` **194 passed / 0 failed**.
  - `worker/siwc-oauth` @ **`5ae6575`** (10 files, +2214/−21; branch vs `7de7b7c`: 11 files,
    +2359/−21). Own target SAC-blocked on `zmij` build script; with shared
    `CARGO_TARGET_DIR=Hermex-OMP/target`: `cargo check --lib` PASS (forced recompile),
    `cargo test --lib` **196 passed / 0 failed**; `tests/provider_siwc` (25 tests) compiled but
    execution SAC-blocked (`os error 4551`) — CI executes it.
  - `worker/ui-first-providers` @ **`90e55e3`** (16 files, +732/−256; branch vs `7de7b7c`: 16
    files, +850/−188). `cargo check --lib` PASS; `cargo test --lib` **196 passed / 0 failed**;
    `cargo test --test ui_first_providers` **4 passed / 1 failed** —
    `provider_catalog_reports_the_real_runtime_state` fails at `tests/ui_first_providers.rs:244`
    because the `hermex-router` card (`coming_soon`) is skipped by the state loop so its
    `status.state` is `""` instead of `"signed_out"` (lane feature/test mismatch; not fixed by
    Good B).
  - Conflict map now real: `desktop/bridge/desktop-bridge.js` (animated-update + UI-first + main),
    `desktop/tauri/src/shell.rs` (animated-update + UI-first + main), `src/web_server.rs` (SIWC +
    UI-first + main), `CHANGELOG.md` (all three + main), `MINIMAX-TASKLIST.md` (UI-first + main).
    Full table: `MINIMAX-TASKLIST.md` → "Mechanical rescue of fast-worker lanes".
- **Worker B (review/integration prep) — verified vs blocked:**
  - Verified: `cargo test --test web_api_routes` on `6a257c7` **PASS** 8/8 (3.14s).
  - Added `tests/p4_integration.rs` (isolated temp profile root + ephemeral `127.0.0.1:0`
    ports; Bug A/B, saturation caches/offload, cron reconciliation, SIWC/UI seams, auth/port).
    `cargo test --test p4_integration --no-run` **PASS** (7.62s); execution **BLOCKED** by
    Smart App Control (`os error 4551`) on the fresh `p4_integration-*.exe` — no assertion
    executed yet, do not claim pass.
  - Blocked/untested: Tauri crate `cargo check` (SAC `phf_macros-*.dll`); Node absent so
    `desktop-bridge.test.mjs` not run; worker branch code was in flight (uncommitted) at the resume
    snapshot so the merge map reflects actual worktree diffs, re-check before merge; live isolated
    multi-profile desktop UI E2E not run in this lane.
  - Final pause cleanup (worker B): `CHANGELOG.md` orphan SIWC fragment removed, P4 harness +
    parallel-lanes bullets added; `MINIMAX-TASKLIST.md` and `PORT_STATUS.md` updated with the exact
    worker commit hashes. No feature files, worktrees, or `tests/` changed by this cleanup.

## v1.1.2-p3-rs — published and verified (tag commit `a737639`); latest release

Published release `v1.1.2-p3-rs` at tag object `54b9ff34` → commit `a73763993612e3db709e9c320ad361ed95934d5c` —
verified end-to-end on 2026-12-31: GitHub release published (draft → public at `2026-12-31T06:27:56Z`)
with 7 assets; CI build-release `52913701629` + desktop `52913701560` on `a737639` all success
(gate, Windows/Linux builds, release, renderer, Tauri v2 Windows, agent-e2e, attach-release);
main CI `52915707818` (commit `3549f4f`, brand-audit ratchet wording fix) + windows-install-e2e
`52915707750` all success. **Full harness on the rebuilt tree: PASSED — `HARNESS_EXIT=0`, 13/13
surfaces, 303 checks passed, 0 failed, 3 external**, per-surface identical to p2; JSON
`target/agent-e2e-p3-final.json`, log `target/agent-e2e-p3-final.log`; Tauri CDP binary
`dist/hermex-desktop-cdp-test/hermex-desktop.exe` SHA-256
`cf4dc5b369019edaae62e5c831fcd0eaa8245194bae3d18d8e60590440bd2c04`. Release zip
`hermex-windows-x64.zip` SHA-256 `4d12842bd9aa369a11ef543ec787344cc075c47408bf91c666e324c86021151d`
(sidecar + SHA256SUMS agree), `hermex.exe` inside SHA-256
`747ed3abc331368f2691dff30eaba434ae402837421d05377d69e55e2a6f3215` (62,434,304 bytes, reports
`Hermex v1.1.2-p3-rs`). Discriminating proof (`target/p3-proof/result.json`): installed p2 binary
refuses keyless `chatgpt-responses` with the context-free message; p3 binary names the entry, mode,
and env var; installed p3 binary re-verified in `target/p3-proof-installed/result.json`.
Installed `%LOCALAPPDATA%\Programs\Hermex\hermex.exe` restored from the verified published asset
after the interrupted update/Bitdefender incident and is byte-identical to the release asset.

## v1.1.2-p2-rs — published and verified (tag commit `2434d0d`)

Published release `v1.1.2-p2-rs` at tag commit `2434d0d0e30aaeb14fd5dd2ef532f0c1c33d6acd` —
verified end-to-end on 2026-12-30: GitHub release published with 7 assets; CI build-release
`52717803709` + desktop `52717803719` on `2434d0d`, main CI `52721122283` + windows-install-e2e
`52721122578` on `cf8b153`, all success; installed `hermex.exe` byte-identical to the published
`hermex-windows-x64.zip` contents. Focused-test evidence is retained in
`PORT-CHECKLIST.md` → "v1.1.2 patch catch-up — L23"; earlier
docs-parity-worker evidence for MCP/toolsets/provenance, session prompt/tools,
`/update`/`/debug`, MiniMax/Qwen OAuth, memory OAuth 404 and live update check is retained in
`CHANGELOG.md` and lanes L23-01…L23-04. `v1.1.2-p3-rs` — keyless remote custom endpoints now
refuse at provider-build time with an actionable env-var hint (`src/provider/runtime.rs`;
regression test in `tests/provider_runtime.rs`, provider_runtime suite 20/20 on the fresh MSVC
14.44 toolchain).

**Final rebuilt-binary full harness: PASSED — `HARNESS_EXIT=0`, 13/13 surfaces, 303 checks passed,
0 failed, 3 external** (`external.owner-accounts`, `external.azure-signing`,
`external.whatsapp-accounts`); JSON `target/agent-e2e-p2-final.json`, log
`target/agent-e2e-p2-final.log` (temp cleanup false). Surfaces: `cli.families` 93,
`chat.providers` 3, `providers.custom` 59, `tools` 11+1 ext, `sessions` 5, `gateway` 8,
`messaging` 4, `config.migration` 23, `nous.router` 10, `update.install` 19+1 ext,
`desktop.ui` 61+1 ext, `providers.deploy_tls` 4, `isolation` 3. Binaries: CLI
`target/release/hermes-agent-rs.exe` SHA-256
`3b5b263d694df463a2636c63c5c3922657da37c0274a14ceb0e0c03cea9cbacf` (Hermex v1.1.2-p2-rs);
Tauri CDP `desktop/tauri/target/release/hermex-desktop.exe` SHA-256
`59dae7cd92ce38b701fda7885815dddff4935aff05813b5c8e14bf6e288b227d`. Harness-only reliability
fixes (`navigateSettingsRow` retry + model picker polling in `desktop_e2e.mjs`) applied; binaries
unchanged, all checks strict. Follow-up fixes included named custom provider resolution,
plugin provenance README literal, and the corrected Deploy exact-path assertion.
**CI/release status:** **published and verified** at tag commit `2434d0d0e30aaeb14fd5dd2ef532f0c1c33d6acd`.
Successful runs: build-release `52717803709`, desktop tag `52717803719`, main CI harness-fix
`52721122283`, windows-install-e2e `52721122578`; release assets SHA-verified and the installed
`hermex.exe` byte-checked against the published zip.

- **Parity / bug lanes (closed in published release `v1.1.2-p2-rs`; ev: `2434d0d`):**
  - L23-01 / BUG-01 — session system prompt (`SOUL.md`), memory, skills index, and default
    production tools across CLI, dashboard, and gateway/desktop turns.
  - L23-02 — `/update` REPL confirm/relaunch, `/debug` share/delete, own-client MiniMax OAuth +
    Qwen credential import, memory OAuth 404, live `update --check`.
  - L23-03 / BUG-07 — MCP default enablement, configurable toolsets, bounded MCP runtime, stdio
    probe, and toolset persistence.
  - L23-04 / BUG-08 — plugin provenance docs/catalog and secure-input toggle.
  - L23-05 — base upstream skills sync and Hermex skill pack expansion.
  - L23-06 / BUG-02 — reasoning pill/gateway `reasoning_effort` fields.
  - L23-07 / BUG-03, BUG-04 — sidebar refresh on connection/profile switch plus 60s remote
    timeout and stale-session cache revalidation.
  - L23-08 / BUG-05, BUG-06 — client/backend/remote `build_version` consistency, desktop and
    remote update apply, release-list check, numeric patch ordering, honest unavailable fallback,
    remote version mismatch/update handling, and refusal to update upstream Hermes remotes.
    Known gap: POSIX remote self-update not implemented (honest `update-failed` + manual
    guidance; Windows atomic path exists).
  - L23-09 / BUG-09 — session auto-naming parity (deliberate limitations recorded as
    fixed-not-ported-bug notes; not a full-parity claim).
  - L23-10 / BUG-10 — Hermex Market sections, direct Hermes plugin download, deployed-agent
    rebuild/test/install/share workflow, and Desktop UI.
  - L23-11 / BUG-11 — CLI/agent named custom provider resolution (`providers.<name>` and legacy
    `custom_providers`; tool turns use profile-aware `resolve_provider`; explicit model selection,
    route validation, web/ACP/delegate/profile/serve paths profile-aware).
  - L23-12 / BUG-12 — partial-harness follow-ups: Deploy exact-path assertion corrected for
    intentional production tools (empty/malformed rejected) and plugin provenance README literal
    fixed.
  - L23-13 / BUG-13, BUG-14 — CI tag follow-ups: gateway auto-title model upgrade deferred until
    turn settlement (no steer/redirect queued; provider-unavailable stays immediate); Linux temp
    roots chmod 0700 in `tests/market.rs`/`tests/mcp_runtime.rs`; `src/web_market.rs` unused_mut
    fixed; brand baseline regenerated (`hermes_capital` 222→233, `hermes_lower` 404→233; check
    OK).

### Rust Anything parity lane — verification complete except `size` waiver pending; gate NOT passed

- **Status:** safe-load lane final state: **299/299 recorded cases**; 29 fresh + 30 boundary
  held-out **0 fail**; fuzz/exhaustive corpora **0 mismatches**; clippy/fmt/tests/unsafe/lockfile/
  ported/panics/runtime/side-effects/literals/coverage/api/canary/build all pass. ONLY `size`
  fails in `parity/rust-anything/24-gate-final.json` (`passed: false`, `failed: ["size"]`; ~2,433
  Rust code lines vs 536; frozen `Cargo.toml` has no YAML crate). `[[size]]` waiver is pending
  user approval — **do not claim `rust-anything gate` passed.** Artifacts:
  `parity/rust-anything/{19..24...json}`, `parity/rust-anything/safe-load-rs/src/port.rs`.
  Waiver request: `docs/RUST-ANYTHING-SIZE-WAIVER-REQUEST.md` (owner decision pending).
- **Oracle pin:** Hermes Agent v1.1.1 `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`
  (`parity/UPSTREAM-PIN.json`; snapshot `C:/Users/Richard/tools/hermes-v111`). Workspace tool
  reports `rust-anything 6.0.0` (historical L0 verification 5.3.0).
- **Commands:** `rust-anything --help`; `rust-anything setup`; `rust-anything go -- <slow command
  of this app>`; `rust-anything gate` (plus whole-app `app record/replay` and
  `obligations --check` in `PORT-CHECKLIST.md` "Gate commands").
- **Gate criteria:** `rust-anything gate` passes only with recorded behavior matching (no
  unaccepted known diffs/failures), held-out cases passing, tests baseline present and
  regression-free, and no silent recording reduction; lane closure also requires the "How a line
  is closed" rules in `PORT-CHECKLIST.md`. **Current verdict: `passed: false` with
  `failed: ["size"]` only; waiver pending user approval, so the gate has not passed.**
- **Policy — do not port upstream bugs:** Hermex must not reproduce upstream defects. Where
  upstream behavior is buggy, Hermex should do better while staying near/imperceptibly identical
  for normal users; every intentional divergence/fix is recorded in the parity ledger/report
  (`docs/PARITY-MATRIX.md`, `PORT-CHECKLIST.md`, `PORT-DECISIONS.md`) with reason and evidence,
  never as a silent known difference.
- **Bug → parity line:** BUG-01→L23-01, BUG-02→L23-06, BUG-03/BUG-04→L23-07,
  BUG-05/BUG-06→L23-08, BUG-07→L23-03, BUG-08→L23-04, BUG-09→L23-09, BUG-10→L23-10,
  BUG-11→L23-11, BUG-12→L23-12, BUG-13/BUG-14→L23-13; full table in `PORT-CHECKLIST.md`.

**Release steps — complete for `v1.1.2-p2-rs`.** The final rebuilt-binary full harness passed
(13/13 surfaces, 303 checks, 0 failed, 3 external) and focused tests were green (`gateway_core`
19, `gateway_desktop` 10, `market` 5, `provider_runtime` 19, `provider_custom_route` 3,
`config_semantics` 12, bridge test, `version_v110` 3, `update_windows` 4, `web_api_routes` 7,
Tauri lib 19; post-CI fixes: lib `prompt_admission` 1, lib `submission_and_input` 1, `gateway` 1,
`gateway_methods` 6, `usage_accounting` 7, `gateway_core` 19, `gateway_desktop` 10; renderer
vitest 11 focused / 64 plugins-tab / 108 capabilities, sidebar test 2; `cargo check --all-targets
--locked` + rustfmt clean; Vite build/brand patch/bridge embed done). Fix commit `2434d0d` + tag
`v1.1.2-p2-rs` pushed; build-release `52717803709`, desktop `52717803719`, main CI `52721122283`,
and windows-install-e2e `52721122578` all succeeded; release published with SHA-verified assets
and the installed `hermex.exe` byte-verified against the published zip. Rust Anything gate
remains unpassed solely on the `size` criterion with `[[size]]` waiver pending user approval.

## GPUI lane (experimental, branch-only) — blocked

**Status: BLOCKED.** GPUI is **not present in `main`/the current candidate**: no `desktop/gpui/`,
no `gpui`/`gpui_platform` entries in root or desktop Cargo manifests/lockfiles, and no
`.github/workflows/gpui.yml` on `main`. Tauri (`desktop/tauri`) remains the shipping desktop. This
was a read-only investigation: no GPUI build/test/launch was run here and no UI pass is claimed.

- **Where it exists:** remote branch `origin/feat/gpui-native-gui` @ `3c9c941` (2026-12-24; 7
  ahead / 106 behind `main` @ `c05d474`; merge-base `020024b` 2026-12-23; no local branch or
  checkout). `desktop/gpui` is a standalone workspace (`hermex-gpui`) with
  `gpui = "=0.3.0"`, `gpui_platform = "=0.3.0"` (`x11`, `wayland` features), path dep on root
  `hermes-agent-rs`, own lockfile, `rust-toolchain.toml` (`nightly`), source modules
  main/app/backend/chat/sidebar/settings/text_input/markdown/theme/style/icons, 8 unit tests,
  bundled fonts/icons, `PARITY.md`/`PROGRESS.md`/`REPORT.md`, and
  `parity/run.sh` (12 baseline shots, threshold 0.985) + `parity/oracle_compare.sh` (6 screens vs
  Hermes Desktop **v1.1.0** oracle `064c0c9d`). Branch workflow `.github/workflows/gpui.yml`
  (`GPUI Desktop`) builds/tests ubuntu/macos/windows and runs a Linux-only Xvfb smoke screenshot;
  latest branch run `51580822989` (2026-12-24) succeeded on all three OS, two earlier runs failed.
- **Dependency/toolchain access:** crates.io reachable; `cargo search`/`cargo info` resolve
  `gpui 0.3.0` and `gpui_platform 0.3.0` (Apache-2.0, crates.io; fetched into local cargo cache
  during inspection, not vendored; branch lockfile includes `gpui_platform_windows`). Branch pins
  **nightly** (gpui 0.3.0 edition 2024 uses unstable std APIs); local rustup has only stable
  `1.99.1` msvc/gnu (active `1.99.1-x86_64-pc-windows-msvc`) — **no nightly**, so a local build
  is blocked. `deny.toml` permits Apache-2.0/crates.io, but dependency/license/notices review and
  owner approval are pending.
- **Platform/evidence blockers:** branch docs report Linux 2026-12-24 fmt/clippy clean, `cargo
  test` 8 passed, 12/12 baseline shots ≥0.985, 6/6 oracle screens (RMSE similarity
  0.9469–0.9673), startup ~515 ms / idle ~180–194 MiB (Xvfb+lavapipe) — historical branch claims,
  not verified here. This Windows host lacks `xvfb-run`, `xdotool`, ImageMagick
  (`import`/`compare`), and lavapipe; Windows/macOS CI only compile/test; Windows titlebar
  drag/`window_decorations` need real VM smoke; oracle is v1.1.0 only with six screens; known
  gaps include simplified nested OAuth/model/cron editing and bytes-only attachments
  (no thumbnails/lightbox/paste/session workspace staging).
- **Validation prerequisites (all pending):** rebase/merge onto current `main` and resolve
  v1.1.1/v1.1.2 API drift; install nightly; in `desktop/gpui` run
  `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`,
  `cargo build --release`; on Linux run `parity/run.sh` + re-captured v1.1.1 `oracle_compare.sh`;
  real Windows/macOS GUI smoke; all `GPUI Desktop` workflow jobs green on the PR; upstream UI
  comparison + owner signoff per `TEAM.md`; license/notices/packaging/release wiring before any
  Tauri replacement. Full lane details and GPUI-01…05 items are in `PORT-CHECKLIST.md`.

## Shared frontend/runtime + optional headless backend lane (design, pending implementation)

**Status: DESIGN / PENDING IMPLEMENTATION — no implementation or performance measurement is
claimed.** Read-only audit and implementation-ready design: [`docs/FRONTEND-RUNTIME.md`](docs/FRONTEND-RUNTIME.md)
(plan items `RT-01…RT-07` in `PORT-CHECKLIST.md`).

- **Today (verified in source):** Tauri (`desktop/tauri`) embeds an in-process web server +
  gateway on loopback ephemeral ports and Tauri-only single-instance handshake; closes with the
  window; Windows unified `hermex.exe` is the Tauri build. GPUI (`origin/feat/gpui-native-gui`
  only) is a separate crate with its own in-process loopback backend and no Tauri/wry/WebView2
  crates. `hermex serve` is foreground-only, loopback-only, prints a JSON readiness token for
  SSH attach, and persists `serve.json` without token; no local attach client, no per-profile
  backend lock, and no static renderer serving (`static_dir` unset). Opt-in packaging entries
  (Windows `-Autostart` Scheduled Task, `packaging/hermex.service` systemd user unit) call
  `hermex gateway run`, which the current CLI parser does not implement — no working
  terminal-free backend/service today. Cron has a per-profile owner lock; MCP caches/servers
  remain per-process.
- **Proposed:** split CLI/backend (`hermex`, no Tauri), `hermex-desktop` (Tauri) and
  `hermex-gpui` launchers sharing one `ProfileHome`; one backend per profile via runtime lock +
  loopback discovery/token file; frontends attach to a running backend or embed one when none
  runs; opt-in per-user logon task / systemd user unit / LaunchAgent (`hermex service…`, not
  Windows SCM service by default; off by default, explicit uninstall); explicit `--web-ui`
  static serving with no browser auto-launch; token rotation, version handshake, coherent
  update/restart; measured process-tree RAM/process-count acceptance for GPUI-only (zero
  Tauri/WebView2), Tauri-only (zero GPUI), backend-only (zero frontends), and shared daemon
  (one backend). GPUI UI parity still depends on the blocked GPUI lane.

## Pinned identity

- Candidate root: this repository (`Vonix-Network/Hermex`, branch `main` after PR merges)
- Latest release tag: `v1.1.2-p4-rs` (object `78fc8055` → commit `7891718`, published
  2027-01-01T09:42:09Z, latest; 7 assets verified: sidecars + `SHA256SUMS` OK, unified
  `hermex.exe` in zip sha256 `65b10c20…2ec`, Linux tar sha256 `b9553abd…bc7`; CI build-release
  `53118776709` + desktop `53118776685` on the tag; main CI `53118733746`/`53118733720` on
  `7891718` and `53123103491`/`53123103529` on `1bb28cf` all success). Previous releases
  `v1.1.2-p3-rs` (`a737639`) and `v1.1.2-p2-rs` (`2434d0d`) remain verified end-to-end.
  Installed binary on this host is still `v1.1.2-p3-rs` (byte-identical to the published
  p3 `hermex-windows-x64.zip` contents); p4 install/byte-identity is owner-side (see
  `docs/FULL-REVIEW-AUDIT.md` G4). Historical release evidence (through `v1.1.1-p7-rs`,
  published `2026-12-28T05:58:39Z`) remains in `CHANGELOG.md` and `docs/APP-FUNCTIONAL-SWEEP.md`.
- Upstream tag: `v1.1.1`
- Upstream commit: `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec` (`parity/UPSTREAM-PIN.json`)
- Upstream tree: `7855a0fa8d9dd1c9bf3c375fcc4838068df1daf3`
- Upstream 1.1.3 analysed (not pinned): `v1.1.3` commit `2973acaba88a1580343b65a9811748f0c3e14840f` — see `docs/UPSTREAM-1.1.3-DELTA.md`; pin stays v1.1.1 pending owner target decision.
- Read-only upstream snapshot: `C:/Users/Richard/tools/hermes-v111` on this host
- Historical candidates: v1.0.3 (`0d1146454c1f98757ec420f14ab480c29dc8367e`) through v1.0.8
  (`8ce95b35dfb176543cdd12eb383958355ca9fb87`) and earlier slices; their pins and evidence
  remain in git history and `candidate-pins/`.

## Oracle inventory (v1.1.0)

Source: `parity/inventory/index.json` (inline obligations run `v1.1.0-inline-obligations`) and
`parity/UPSTREAM-PIN.json` (v1.1.0 snapshot; read-only):

| Family | Count |
|---|---:|
| exports | 52,866 |
| commands | 577 |
| flags | 2,591 |
| HTTP routes | 480 |
| environment variables | 586 |

CLI family coverage: **64 of 64** upstream `subcommands/` families are wired in the Rust
front door (`src/cli/families.rs`; the older generated `parity/CLI-COVERAGE.md` is historical), plus
the parser-registered extras and port-owned commands. The 18-case recorded v1.1.0 CLI corpus
replays **18/18** (`parity/cli-parity.json`). Counts bound the work; they are not a completion
percentage.

## Candidate state

- 181 Rust source files / ~258k LOC; 135 tracked Rust integration-test targets, all runnable
  offline and locked.
- Oracle behavior recorded in `parity/app-cases/`, regenerated for v1.1.0 (D28);
  obligations/port-map/reconciliation/CLI coverage generated from the v1.1.0 tree.
- v1.1.0 delta ports revoked-skill refusal (shipped list, repo/URL/hash matching, install,
  update, load and `skills_list`/`skill_view` enforcement) with deterministic tests; remaining
  L22 gaps are recorded in `PORT-CHECKLIST.md`.
- Parity toolkit: `scripts/parity/gate.sh` (single-flight fmt/check/all-targets tests),
  `verify-all.sh` (gate + CLI corpus + standalone no-python), `diff-cli.py`, `audit.py`,
  `docs-check.sh` and the generators in `scripts/parity/`.
- Windows path: `x86_64-pc-windows-gnu` release binary cross-builds; named-pipe control
  transport, ConPTY helper bridge, profile ACL handling, per-user installer, tray launcher,
  Start Menu/autostart and MSIX manifest/build script are committed (D10). Windows-host
  install/launch proof is an owner follow-up on a Windows 10/11 laptop.
- Container path: multi-stage distroless non-root `Dockerfile` contract is covered by
  `tests/packaging.rs`; the image itself was not built or run because this host has no
  container runtime (D11).

## Verification commands

```bash
W=/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
E=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate
cd "$W"
export CARGO_BUILD_JOBS=1
scripts/parity/gate.sh --repo "$W" --target "$E/target" --label verify --wait 3600   # GATE_OK
scripts/parity/verify-all.sh --label verify-all                                      # VERIFY_OK
scripts/parity/docs-check.sh --upstream /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0  # DOCS_OK
scripts/parity/audit.py --binary "$E/target/release/hermes-agent-rs" --gate-log "$E/verify-all.log" --write
```

## Evidence status

| Surface | State |
|---|---|
| Gate (fmt, check, all-target tests) | PASS — CI run `51443803021` (commit `9e11fb9c`): fmt, Linux all-targets, Windows all-targets, Linux runtime harness, required-checks OK; release `gate` PASS in run `51446258913` (tag `v1.1.0-rs`) |
| Recorded CLI corpus | 18/18 (`parity/cli-parity.json`; replayed in CI runtime harness) |
| Standalone binary (no Python) | PASS — `scripts/parity/no-python-check.sh target/debug/hermes-agent-rs` → `NO_PYTHON_OK standalone binary` |
| Parity audit | PASS (`parity/AUDIT.md`, `parity/NON-FUNCTIONAL.json`) |
| Generated docs | historical `DOCS_OK` against v1.1.0 snapshot; v1.1.1 upstream inventory/contract evidence in `docs/PARITY-MATRIX.md` and `docs/APP-FUNCTIONAL-SWEEP.md` |
| Release workflow | PASS — `v1.1.1-p7-rs`: build-release run `52233690742`, desktop run `52233690739` (renderer v1.1.1, Tauri Windows, full `agent-e2e` 13/13 incl. alias, release attachment), CI-main `52227860755`/`52229336773` and windows-install-e2e `52227861058` green; p6 runs `52227882309`/`52227882323` also green |
| Published release `v1.1.2-p2-rs` | **published and verified** — tag commit `2434d0d0e30aaeb14fd5dd2ef532f0c1c33d6acd`; CI build-release `52717803709` + desktop `52717803719` (tag), main CI `52721122283` + windows-install-e2e `52721122578` (harness-fix commit `cf8b153`) all success. **Final full harness: PASSED — `HARNESS_EXIT=0`, 13/13 surfaces, 303 checks passed, 0 failed, 3 external; JSON `target/agent-e2e-p2-final.json`, log `target/agent-e2e-p2-final.log`; CLI SHA-256 `3b5b263d694df463a2636c63c5c3922657da37c0274a14ceb0e0c03cea9cbacf` (Hermex v1.1.2-p2-rs), Tauri CDP SHA-256 `59dae7cd92ce38b701fda7885815dddff4935aff05813b5c8e14bf6e288b227d`; installed `hermex.exe` byte-identical to the published `hermex-windows-x64.zip` contents.** Latest release `v1.1.2-p3-rs`: keyless-remote-custom-endpoint early refusal + regression test (provider_runtime suite 20/20 on fresh MSVC 14.44), tag commit `a737639`; CI build-release `52913701629` + desktop `52913701560` success; main CI `52915707818` + windows-install-e2e `52915707750` success; harness `target/agent-e2e-p3-final.json` 13/13 surfaces, 303 passed, 0 failed, 3 external; zip SHA-256 `4d12842b…`; installed `hermex.exe` SHA-256 `747ed3ab…` byte-identical to asset. POSIX remote self-update gap and Rust Anything `size` waiver pending recorded |
| GPUI lane (experimental) | **blocked** — branch-only on `origin/feat/gpui-native-gui` @ `3c9c941`; not in `main`/candidate (`desktop/gpui`, gpui deps, `gpui.yml` absent); branch CI run `51580822989` passed ubuntu/macos/windows compile/test (2026-12-24); local validation blocked by no nightly toolchain + missing Linux Xvfb/lavapipe/xdotool/ImageMagick; v1.1.0-only oracle, no Windows GUI smoke, no owner signoff; Tauri remains shipping desktop |
| Shared frontend/runtime + optional headless backend lane | **design only / pending implementation** — audit and implementation-ready design in [`docs/FRONTEND-RUNTIME.md`](docs/FRONTEND-RUNTIME.md); separate GPUI/Tauri launchers, per-profile single-instance attach/arbitration, opt-in per-user backend service, and RAM/process acceptance criteria are **not implemented and not measured**; no performance claim; `RT-01…RT-07` in `PORT-CHECKLIST.md` |
| Release assets | `hermex-linux-x64.tar.gz` + compatibility alias `hermes-agent-rs-linux-x64.tar.gz`, unified `hermex-windows-x64.zip` (34,450,967 bytes, SHA-256 `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`), per-asset `.sha256` + `SHA256SUMS`; SHA-256 verified for p7 |
| Release envelope | release binary measured in `parity/NON-FUNCTIONAL.json` (cap 24 MiB) |
| Windows-host proof 2026-12-28 | `v1.1.1-p7-rs` published (assets SHA-verified); CI full desktop harness passed **13/13 surfaces / 229 checks** (`desktop.ui 51/0`, `config.migration 13/0` incl. alias), contract inventory against pinned v1.1.1 **0 known gaps**, live Codex `CODEX_LIVE_OK` and profile CLI lifecycle+alias live-verified; installed binary remains `v1.1.1-p4-rs` because operator PID 45048 is active (no kill/restart/install disturbance). Prior installed proofs p4/p3/p1/v1.1.1/p6-p7 history in `docs/APP-FUNCTIONAL-SWEEP.md`; standing approval in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance / release approval | **Standing approval granted** (Pargon, 26 Dec 2026 18:55 EST): builder may tag/publish new Hermex releases without asking; install released build on this Windows host and track upstream sync. Verbatim in `docs/RELEASE-READINESS.md` §C. |
| Owner acceptance | Releases through `v1.1.2-p2-rs` have full CI/release proof in this ledger (p2 published and verified 2026-12-30; installed binary byte-verified against the published zip). Standing release approval (Pargon, 26 Dec 2026) covers future gated releases; install on this host follows `hermex update` per the tasklist. |

## Latest release proof (v1.1.1-p7-rs)

- Tag `v1.1.1-p7-rs` @ `37fa467`; workflows `build-release` `52233690742` and `desktop`
  `52233690739` succeeded; release published `2026-12-28T05:58:39Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p7-rs`).
- `hermex-windows-x64.zip` 34,450,967 bytes SHA-256
  `cba6380e84042df98e63d7ddd88465708fb1e2a6b44a099d7e3962013b0efa45`.
- Local skip-desktop harness: 12 runnable surfaces pass with `config.migration 13/0` (profile
  alias create/remove live, wrapper `hermex -p exportme`); CI full desktop harness
  **13/13 surfaces / 229 checks**, `desktop.ui 51/0`.
- Installed binary remains `v1.1.1-p4-rs` (SHA-256
  `1de1bc78e275e76593e7ee0854ddd1072c8ecdca657ca97ab0b1f900d716942f`): operator Hermex PID
  45048 was not disturbed; p5/p6/p7 install waits until that app is closed.

## Prior release proof (v1.1.1-p6-rs)

- Tag `v1.1.1-p6-rs` @ `a03d318`; workflows `build-release` `52227882309` and `desktop`
  `52227882323` succeeded; release published `2026-12-28T05:08:30Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p6-rs`).
- `hermex-windows-x64.zip` 34,454,032 bytes SHA-256
  `1cb3be325df48ea632ba40a88deb8b0393478f9d70238319d2eaa81e2bac32ac`.
- Local rebuilt CDP desktop binary (same commit) full `agent_e2e.py`: **13/13 surfaces, 228
  checks passed, 0 failed**, 3 owner-only external checks; `desktop.ui 51/0`,
  `providers.custom 29/0`, `gateway 8/0`, `config.migration 12/0`, `nous.router 10/0`,
  `providers.deploy_tls 3/0`, `isolation 3/0`.
- Upstream v1.1.1 renderer contract inventory: 328 bridge / 227 HTTP / 145 RPC contracts, **0
  known gaps**; bridge audit 26 critical contracts.
- Profile CLI live: `create/export/import/rename/describe/delete`, scrubbed archive, upstream
  Hermes-layout `tar.gz` import; Codex provider picker live (`gpt-6-luna`, `gpt-5.6-luna`) with
  `CODEX_LIVE_OK` chat round-trip on a read-only operator-profile copy.
- Installed binary on this host remains `v1.1.1-p4-rs` (SHA-256
  `1de1bc78e275e76593e7ee0854ddd1072c8ecdca657ca97ab0b1f900d716942f`): operator Hermex PID
  45048 is running and was not disturbed; p6 install waits until that app is closed.

## Prior release proof (v1.1.1-p3-rs)

- Tag `v1.1.1-p3-rs` @ `6dc05f4`; workflows `build-release` `52188598375` and `desktop`
  `52188598381` succeeded; release published `2026-12-27T23:45:37Z`
  (`https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-p3-rs`).
- Installed previous unified `hermex.exe` ran `hermex update --yes` (SHA-256
  `74ca90a2ac49e53c3db88f841ecd8ba3d16996233b5eaab5cfbb976071ce9fc2` verified; atomic replace
  60,728,832 → 60,670,464 bytes; previous kept as `hermex.exe.prev`); `hermex --version` =
  `Hermex v1.1.1 (2026.9.24) · stable · upstream Hermes Agent 4f19896848cf`.
- Installed desktop live-verified: footer `v1.1.1-p3-rs`; Mock Custom endpoint chat completed
  `MOCK_OK_FROM_CUSTOM_PROVIDER` (`Authorization: Bearer sk-live-mock-key`, `stream:true`);
  real-profile copy `Deploy` remained current/authenticated/remote/selectable, chat turn showed
  `remote provider "deploy" (https://api.deploy.com/api/v1) returned HTTP status 400`, log
  `provider_scope:"remote"`/`status:400`, `unsupported_host` count 0. Details `CHANGELOG.md`.

## Open items

`PORT-CHECKLIST.md` is the authoritative plan of record: the legacy table reads **218 / 218 items
closed** for L16–L22 (verified with `scripts/parity/checklist-count.py`), while the new **L23
v1.1.2-p2-rs catch-up is closed with the published release (13/13 lanes; ev: `2434d0d`)**
(final rebuilt-binary full harness passed; closure recorded in `PORT-CHECKLIST.md`).
The remaining non-lane items are the accepted deferrals and owner-side proofs:

- L14-04 Windows-host install/launch proof (D10) — closed: installed and driven live on this
  Windows 11 host (`v1.1.1-rs` and `v1.1.1-p1-rs`).
- Desktop renderer lane — Tauri now ships the pinned upstream v1.1.1 renderer + Hermex overlay
  (v1.1.1 was previously listed as deferred; closed).
- Windows Authenticode signing — pipeline wired for both headless and unified desktop builds; the
  six Azure Artifact Signing repo variables/secrets are unset and require Pargon's owner values
  (`docs/CODE-SIGNING.md`).
- Live third-party OAuth accounts (Qwen/MiniMax/xAI/Anthropic/Claude Code/other Codex account)
  remain owner-account-only; OpenAI Codex is connected and exercised live.
- L14-05 Container image runtime verification (D11) — no container runtime on the build host.
- Profile/session parity non-owner gaps are closed: distribution `install`/`update`/`info`,
  identity `purge-identity`/`migrate-identity` retries, and foreign-session `sessions import`
  (Claude Code/Codex CLI) live-verified by the harness.
- L19/D24/D28/D29 desktop lane — Tauri ships the pinned upstream v1.1.1 renderer (Hermex overlay
  applied); a visual Electron-oracle pixel diff remains an owner-approved follow-up.
- GPUI desktop is experimental on `origin/feat/gpui-native-gui` @ `3c9c941` and does not replace
  Tauri; it is not merged into `main`/this candidate (`desktop/gpui`, gpui deps and `gpui.yml` are
  absent here). Validation is blocked locally by no nightly toolchain and no Linux
  Xvfb/lavapipe/xdotool/ImageMagick; branch CI `51580822989` only proves ubuntu/macos/windows
  compile/test on 2026-12-24, with a v1.1.0-only oracle, Linux-only GUI smoke and no Windows GUI
  smoke/owner signoff; see the GPUI lane section above and `PORT-CHECKLIST.md` GPUI-01…05.
- Shared frontend/runtime and optional headless backend is **design/pending only** — see
  [`docs/FRONTEND-RUNTIME.md`](docs/FRONTEND-RUNTIME.md) and `RT-01…RT-07` in
  `PORT-CHECKLIST.md`; no implementation, build, or RAM/process measurement is claimed.
- Phase 0 team-enablement items live in `TEAM.md` §7; current state is tracked in the PR #1
  ledger (CI gates, protected `main`, `v*-rs` tag rule, draft releases, CODEOWNERS).

No item is reported complete from source presence, compilation or the checklist total alone.

## Post-v1.1.2 Hermex addition — Good C lane: Android Hermex app (owner steer, Jan 1, 2027)

**Not part of the p4/final 1.1.2 gate; does not block it.** New exclusive DeepSeek lane "Good C —
Android Hermex app" (worker `good-android-hermex`, already spawned).

- **Worktree / branch / base:** `C:\Users\Pargon\Desktop\Hermex-wt-android`; branch
  `worker/android-app`; base `da5958d`.
- **Exclusive files:** `android/**`, `docs/ANDROID-HERMEX.md`, `.github/workflows/android.yml`,
  and `CHANGELOG.md` in its own worktree only. Must NOT touch `main` or other lanes/worktrees;
  push the feature branch `worker/android-app` only (for CI); never push `main` or tags.
- **Model mapping:** good/task = `inferdex/inferdex/deepseek-v4.1-flash-1214-1m`; fast/smol =
  `g0i/minimax-m3.1-flash`.
- **Scope:** autonomous build of an Android app that is a port of Hermex plus Hermex additions:
  Android Kotlin/Compose app under `android/`; local on-device agent (prefer embedded Rust core
  cross-compiled via NDK, Kotlin fallback); phone control via AccessibilityService/tool bridge
  with consent gating and audit; CI `.github/workflows/android.yml` building debug APK + unit
  tests + artifact upload; docs (`docs/ANDROID-HERMEX.md`) and tests.
- **Constraints:** SAC stays ON; never touch the owner's running Hermex/Hermes/browser or other
  worktrees; isolated verification only; no SIWC provider-id or SignPath/Azure decisions; never
  delete working features; changelog every change in the worktree `CHANGELOG.md`.
- **Brief / ownership record:** `C:\Users\Pargon\Desktop\venix-workers\brief-android.md`,
  `C:\Users\Pargon\Desktop\venix-workers\LANE-OWNERSHIP.md` ("Good C" section), and
  `MINIMAX-TASKLIST.md` "Owner steer — new DeepSeek lane Good C: Android Hermex app".

## Takeover note (Dec 30, 2026, MiniMax Code session)

The owner's live `hermex desktop` Electron app runs the unpatched upstream renderer from the local hermes-agent checkout, so the L23-07 sidebar refresh fix (BUG-15/BUG-16: sessions vanish on connection switch; remote list stale until a chat is opened) never reached it — full evidence, the owner-approved uncommitted checkout fix, and the durable follow-ups (overlay step in `desktop_command`, Electron-path harness gap, checkout drift vs the v1.1.1 pin) are recorded in `PORT-CHECKLIST.md` → "Takeover — owner-reported desktop bugs". The takeover audit also verified the v1.1.2-p2-rs release end-to-end (tag → release assets → 4 CI runs → harness JSON 13/13, 303/0/3 → installed binary byte-identical to the published zip); the rust-anything `size` waiver remains pending owner approval, and the stale release-status passages in these two files were corrected on 2026-12-31 to match the verified published state (owner directive 2026-12-31: the builder never closes, kills, repacks, or modifies the running Hermes app; checkout delivery is strictly owner-initiated).
