# Integration runbook — v1.1.2-p4-rs (SIWC → UI-first → animated update)

Owner of this runbook: Good B (review/integration prep). Target: `v1.1.2-p4-rs`.
Last reviewed: Dec 31, 2026, on `DESKTOP-LC1H94G` (`C:\Users\Pargon\Desktop\Hermex-OMP`).
Nothing in this runbook is a claim of completed work; each step says what evidence closes it.

## 0. Ground rules (owner standing rules)

- **Hermex is the product**; Hermes (upstream oracle, tag v1.1.1, commit `4f198968`) is a
  separate running app. Never close, kill, repack, or modify the owner's Hermex / Hermes / browser
  / OMP session.
- **Smart App Control stays ON.** Do not disable SAC and do not fight blocks with retry loops.
  Locally run only **root** `cargo check` / `cargo test` / `cargo fmt`. Tauri build/test and full
  app verification go through **GitHub CI**; test from CI artifacts in isolation. SignPath signing
  is pending, so unsigned local Tauri binaries being SAC-blocked (`os error 4551`) is expected
  until signing lands — route around via CI, never treat it as a code failure.
- **Changelog every change**; `CHANGELOG.md` on `main` is reconciled by the director (worker A
  owns it). Each worker lane edits only its own worktree section.
- **Never delete working features**; if parity work conflicts with a working feature, keep the
  feature and report the conflict.
- **Keep legacy `openai-codex` device flow working.** SIWC provider-id sharing (reuse
  `openai-codex` vs a new provider id) is an **open owner decision** — proceed non-conflicting and
  flag it; do not silently change the legacy flow.
- Isolated verification only: separate profile root (`HERMEX_HOME`/temp dir), non-default ports
  (never `9119`, never the owner's WebView2 data dir), stop only PIDs you spawned.
- No claims without proof. `cargo check` / compile success alone is not proof of runtime behavior.

## 1. Merge order (branch/worktree state)

Branches are cut from `7de7b7c`; `main` is ahead (Bug A/B, renderer saturation, Windows block
fix, worker B docs/tests). Merge order is **SIWC → UI-first → animated-update**, then director
reconciles `CHANGELOG.md` and bumps `v1.1.2-p4-rs`.

1. **`worker/siwc-oauth`** (`C:\Users\Pargon\Desktop\Hermex-wt-siwc`) — Sign in with ChatGPT OAuth
   backend. Least overlap with `main`; defines the SIWC status/token/start/poll interface UI-first
   consumes. Checkpoint commit `a636f52` (docs) + lane code in the worktree.
2. **`worker/ui-first-providers`** (`C:\Users\Pargon\Desktop\Hermex-wt-ui`) — UI-first providers,
   terminal/CLI reference removal. Checkpoint commit `cbc4ab4` (docs) + lane code in the worktree.
   Wire SIWC entry points to the interface from step 1.
3. **`worker/animated-update`** (`C:\Users\Pargon\Desktop\Hermex-wt-update`) — animated update
   screen wired to the real updater. Checkpoint commit `ec0307d` (branch ref rebased onto
   `9cb078a`) + lane code in the worktree. Consumes Bug B skew fields (`bundleSwapPending`,
   `bundleOutOfSync`, `runningVersion`, `installedVersion`, `skewMessage`) from `main`; do not add
   a second version-comparison primitive.
4. **Director**: reconcile `CHANGELOG.md` Unreleased (guaranteed conflict at top), dedupe entries,
   bump version to `v1.1.2-p4-rs` (Cargo version = target version; upstream version + commit in
   changelog), tag/publish. Worker A also lands structured logging on `main` after P0 core (see §7).

Before merging each branch: re-check `git -C <worktree> status` / `git log --oneline -3` — lanes
may still have uncommitted work in the worktree; the lane owner must commit on its branch (or the
director applies the worktree diff and records that) before merge.

### Merge commands (run on `main`, after the lane has committed)

```bash
cd /c/Users/Pargon/Desktop/Hermex-OMP
git status --short                                  # expect clean except known untracked
git fetch origin                                    # if network/auth allows
git merge --no-ff worker/siwc-oauth                 # or: git rebase/cherry-pick the branch commits
# resolve conflicts (see §2), run root cargo check/test (§3), commit the merge
```

If a lane only has worktree edits (uncommitted), the lane owner commits on the branch first.
Never merge a worktree's uncommitted diff by hand without recording which files came from where.

## 2. Conflict resolution points (expected overlaps)

Actual in-flight overlap observed while lanes were editing (re-check with
`git diff --stat 7de7b7c..<branch>` once committed):

| File | Lanes overlapping | Resolution rule |
| --- | --- | --- |
| `desktop/bridge/desktop-bridge.js` | SIWC (status/start/poll seams) + UI-first (copy, `update_command`, `downloadArchive`) + animated-update (`updates.onProgress`/stage wiring) + `main` (`pathWithProfileScope`, skew fields, `relaunchApp`, `updates.status`/`relaunch`) | Keep `main`'s `pathWithProfileScope`, `bundleSwapPending`/`bundleOutOfSync` fields and `hermes:profile:*`; layer UI-first copy and animated-update `onProgress` on top; SIWC only adds provider OAuth calls. |
| `desktop/tauri/src/shell.rs` | UI-first (terminal-free update error copy) + animated-update (`updates_apply` progress streaming / stage events) + `main` (`attach_skew_to_updater_result`, `classify_updater_run`) | Keep `attach_skew_to_updater_result` after `classify_updater_run`; keep UI-first in-app copy (no "run in a terminal"); animated-update emits real updater stage/percent, never a timer. |
| `desktop/tauri/src/lib.rs` / `native.rs` | `main` (`hermes:api` profile scope, `hermes:connection` `sharedPrimary`, `version_payload` skew, `hermes:app:relaunch`, `hermes:profile:*`, `updates_status` skew) | Keep `main`'s profile-scope + skew; animated-update may extend `updates:status`/`updates:apply` payloads; UI-first only copy. |
| `src/web_server.rs` | SIWC (`oauth_catalog_route` / `oauth_cli_route` start/poll seams) + UI-first (provider card copy / `cli_command` / terminal-free messages) + `main` (`profile_for` on routes, `dispatch_blocking`, `path_with_profile_scope` callers) | Keep `profile_for` resolution on every touched route; keep `main`'s `oauth_catalog_route` profile scope; apply SIWC flow/route additions and UI-first copy on top. |
| `CHANGELOG.md` | all lanes + `main` | Guaranteed conflict at the top of `## Unreleased`. Director reconciles: keep every lane's entry, dedupe, correct any orphaned fragment; worker B's `tests/p4_integration.rs` entry stays. |
| `MINIMAX-TASKLIST.md` | UI-first + `main` (worker B docs) | Keep `main`'s checkpoint sections and append the lane's checkpoint; do not rewrite worker B's resume/pause sections. |
| `src/provider/*`, `src/cli/auth.rs`, `src/agent.rs` | SIWC only | No other lane expected; keep legacy `openai-codex` device flow working (SIWC is additive). |
| `src/cli/update.rs` | animated-update only (on top of `main` Bug B skew) | Keep `main`'s `skew_guidance_lines`/`skew_guidance` behavior and add the `HERMEX_UPDATE_PROGRESS` stage stream. |
| `tests/*` | worker A owns `tests/cli_families2.rs`, `tests/web_api_routes.rs`; worker B owns `tests/p4_integration.rs`; lanes add `tests/provider_siwc.rs`, `tests/ui_first_providers.rs` | Do not overwrite another owner's test file; merge additively. |

Resolution discipline: after each merge, run the root checks in §3 before merging the next lane;
do not stack merges on a red tree.

## 3. Root commands (local, SAC-safe)

Run from `C:\Users\Pargon\Desktop\Hermex-OMP` (root crate only; no Tauri crate locally):

```bash
cargo check --lib
cargo check --tests
cargo fmt --all -- --check
cargo test --lib
cargo test --test web_api_routes
cargo test --test p4_integration --no-run     # compile only; execution may be SAC-blocked
```

Notes:
- Root `cargo test` binaries may be SAC-blocked locally (`os error 4551`) — expected; do not
  retry-loop. CI executes them.
- `cargo fmt --all -- --check` must be clean before pushing: CI `fmt` job fails otherwise. Known
  pre-existing formatting drift from `6a257c7` was flagged in `MINIMAX-TASKLIST.md`; the lane that
  lands the next commit should format touched files (do not reformat unrelated files silently).
- `cargo test --test p4_integration` (local) is expected to pass once SAC allows execution; the
  suite is isolated (temp profile root + ephemeral `127.0.0.1:0` ports, never the owner's home).
- `tests/cli_families2.rs` fixture test may fail locally only because the fixture binary is
  SAC-blocked — verify on CI.

## 4. CI verification (authoritative for Tauri + full app)

CI workflows (`.github/workflows/`):
- `ci.yml` — `fmt`, `test-linux` (`cargo nextest run --all-targets --locked --no-fail-fast` +
  `scripts/parity/test-count.py` ratchet, baseline `parity/test-counts.json` passed=1844),
  `test-windows` (`cargo nextest run --all-targets --locked`), `runtime-harness`, `clippy`
  (ratchet `parity/clippy-baseline.json`), `deny`, `desktop-tauri-test`
  (`cargo test --manifest-path desktop/tauri/Cargo.toml` on windows-latest), `latency`,
  `brand-audit`, `all-checks-pass`.
  `--all-targets` auto-discovers `tests/p4_integration.rs` on both OSes.
- `desktop.yml` — renderer build (`apply-renderer-patches.mjs`, brand patch), Node tests
  (`node --test … desktop/bridge/desktop-bridge.test.mjs`), Tauri build (`tauri build --no-bundle`),
  `agent-e2e` from artifacts; triggers on `desktop/**`/`packaging/**`/harness paths and tags
  `v*-rs`.
- `release.yml` — `cargo check --all-targets --locked`, `cargo test --all-targets --locked`,
  release build + asset upload; `windows-install-e2e.yml` — install/self-update E2E.

What must be verified from CI artifacts (not locally):
1. `test-linux` and `test-windows` green, including `p4_integration` and lane tests
   (`provider_siwc`, `ui_first_providers`, `cli_families2`, `web_api_routes`).
2. `fmt` and `clippy` ratchet green.
3. `desktop-tauri-test` green (Tauri crate unit tests: health/watchdog, shell updater, remote).
4. `desktop.yml` `agent-e2e` (13/13 surfaces on the rebuilt tree) and `node --test` bridge tests.
5. `brand-audit` ratchet not exceeded (new UI copy must not add `Hermes`/`hermes` product words
   outside the allowlist; tests/docs are allowlisted).
6. Release artifact SHA-256 + installed-binary byte identity for `v1.1.2-p4-rs` (director step).

From CI artifacts, download and test in isolation:
- Linux test binary (`hermex-linux-bin` artifact from `test-linux`) or release asset.
- Tauri CDP/desktop build (`hermex-desktop.exe`) from `desktop.yml`; run with an isolated
  `HERMEX_HOME` and non-default ports, never the owner's profile.

If `gh` is not authenticated on this host (`gh auth status` → "not logged into any GitHub
hosts"), CI cannot be polled from this host; check runs in the GitHub UI or after
`gh auth login` (owner credential only — never ask for a token in chat).

### CI snapshot observed from this host (Dec 31, 2026)

- `gh auth status` → **not logged into any GitHub hosts**. `git ls-remote` / `git fetch origin`
  work anonymously (public HTTPS), and the **public GitHub REST API answers without auth**
  (`curl -s https://api.github.com/repos/Vonix-Network/Hermex/actions/runs?...`), so CI runs
  can be polled anonymously; job **logs** need admin rights (403), annotations are public.
- **Remote `origin/main` is ahead of local `main` by 1 commit and behind by 7** (merge-base
  `7de7b7c`): remote `main` = `1accb6a` "docs: add privacy policy and SignPath code signing
  policy" (`PRIVACY.md`, `README.md`, `CHANGELOG.md` +9 lines); local `main` = `f7ddbd3` with
  `6a257c7..f7ddbd3` (P0 Bug A/B, renderer saturation, Windows block fix, worker A/B docs and
  `tests/p4_integration.rs`) **not yet pushed**. The director must reconcile `origin/main` before
  pushing: `CHANGELOG.md` differs only by the privacy bullet (`--ignore-all-space` diff = +9
  lines) but remote `CHANGELOG.md` is LF while local is CRLF, so a plain merge shows a whole-file
  conflict — merge content, keep one line-ending convention, keep both entries.
- **CI has NOT yet run on the P0 commits** (`6a257c7..f7ddbd3` are local only). The latest runs
  on remote `main` are pre-P0:
  - Run **`53058034615`** (CI, `main`, `1accb6a`, 2026-12-31T23:51:17Z, completed, **failure**):
    Cargo deny **success**, Test all targets (Windows) **success**, Test all targets (Linux)
    **success**, Desktop Tauri tests (Windows) **success**, Rust fmt **success**, Clippy ratchet
    **success**, Latency **success**, Linux runtime harness **success**, **Brand audit ratchet
    failure** (`brand-audit: hermes_capital rose 233 -> 247; hermes_lower rose 233 -> 235`),
    All required checks pass **failure** (caused by brand audit).
  - Run **`52955146651`** (CI, `main`, `7de7b7c`, 2026-12-31T11:19:05Z, completed, **failure**):
    **Test all targets (Windows) failure** (step "Test all locked targets", exit 1),
    **Brand audit ratchet failure** (`hermes_capital rose 233 -> 246; hermes_lower rose 233 -> 235`),
    all other jobs success, All required checks pass failure.
  - Run **`52953525230`** (CI, `main`, `7de7b7c`, 2026-12-31T11:07:30Z, completed, **failure**):
    Brand audit ratchet failure (233 -> 246; 235), Test all targets (Windows) **success**, all
    other jobs success.
  - `windows-install-e2e` on `1accb6a` (`53058034570`) and `7de7b7c` (`52953525219`): **success**.
  - Last fully green CI run on `main`: `52919722204` on `57f5869` (p3 docs) — all jobs success.
- **Interpretation / action items:**
  - **Brand-audit ratchet is red on remote `main` already at `7de7b7c` and `1accb6a`**:
    `MINIMAX-TASKLIST.md` (tracked at `7de7b7c`, not in the brand-audit allowlist) adds
    `Hermes`/`hermes` words; `PRIVACY.md` adds 1 capital `Hermes` at `1accb6a`. The director /
    worker A must either raise `parity/brand-baseline.json` (owner-reviewed) or reword the
    non-allowlisted files so the CI `brand-audit` job goes green before p4 publish. Docs added by
    worker B (`docs/**` is allowlisted) do not affect the ratchet.
  - **Windows test flake at `7de7b7c`:** same sha passed Windows in `52953525230` (11:07) and
    failed in `52955146651` (11:19); logs need admin auth — re-run CI after the p4 merge and
    check `test-windows`; if it fails, inspect the failing test name from the CI UI/artifact.
  - **`fmt` and `clippy` were green on remote `main` at `7de7b7c`** (which lacks `6a257c7`); the
    local fmt drift in `6a257c7` files is only visible once `6a257c7` is pushed, so run
    `cargo fmt --all -- --check` on the merged tree before pushing.

## 5. Isolated live app verification (never touch owner's Hermex/Hermes)

Use a fresh temp profile root and non-default ports; only stop PIDs you spawned.

```bash
# Isolated home (PowerShell or bash); never point at the owner's ~/.hermex or ~/.hermes
export HERMEX_HOME="$(mktemp -d)/hermex-p4-verify"
# Start a headless backend on a non-default loopback port (9119 is the `serve` default)
hermex serve --port 19119 --profile default
# Or run a built binary with `--profile`/HERMEX_HOME overrides
```

Checklist (each item needs observed output, not assumption):
- **Bug A (profile scoping):** create a second profile (`murphy`) in the isolated home with its
  own sessions; start the backend/serve; confirm `/api/sessions` (default), `/api/sessions?profile=murphy`,
  `/api/sessions/{id}?profile=murphy`, `/api/sessions/search?q=…&profile=murphy`,
  `/api/profiles/sessions/sidebar?recents_profile=murphy|all`, `/api/status?profile=murphy`,
  `/api/config?profile=murphy` return only that profile's rows; unknown profile → 404. In the
  desktop app (from CI artifact), confirm sidebar shows each profile's own sessions on first
  start and `+` does not swap profiles.
- **Bug B (version skew):** with an isolated copy of `hermex.exe`, simulate running-vs-on-disk skew
  (copy newer/older binary aside); confirm `hermex update --check` and the app's update screen
  report "Restart Hermex to load the update" (swap pending) or "Reinstall or repair Hermex"
  (out of sync), never "up to date" while versions differ.
- **Renderer saturation:** with the isolated backend, confirm `/api/health` answers promptly while
  `/api/profiles`, sidebar, `/api/git/status`, `/api/cron/jobs` are requested; heartbeat stalls
  do not produce a reload loop; logs show bounded watchdog reloads only.
- **SIWC:** sign-in start/poll returns the expected flow shape (`pkce` with `auth_url` / device
  flow); plan model list fetched; no API-key fallback; separate token store under the isolated
  home; legacy `openai-codex` device flow still works. Owner-account live sign-in is owner-only —
  do not attempt to sign in as the owner.
- **UI-first providers:** every provider flow (add/configure, API key, OAuth entry, model select,
  auth status, sign-out) completes in the UI; no shipped UI string tells the user to run a
  terminal command for provider setup (terminal only as labeled advanced fallback).
- **Animated update screen:** stages checking → downloading → installing → restarting → done/failed
  reflect real updater progress (not a timer); failure shows the real error + retry/close; a failed
  artifact verification lands on failure, never half-applied.
- **Structured logging (after Good A lands):** see §7.
- **No owner disturbance:** confirm the owner's Hermex/Hermes PIDs are unchanged before/after.

## 6. Post-merge gate checklist (director signs off)

- [x] SIWC branch merged; legacy `openai-codex` device flow test passes (CI on `e356d30`;
      isolated device start 400 `HERMEX_CODEX_OAUTH_CLIENT_ID` 2027-01-02); SIWC provider-id
      decision deferred to owner (open in `docs/FULL-REVIEW-AUDIT.md` §4).
- [x] UI-first branch merged; terminal-reference audit list + count recorded; UI grep-guard test
      passes; provider catalog reflects runtime login state (p4 published; CI on `e356d30`).
- [x] Animated-update branch merged; real progress from updater; Bug B skew regression test
      passes; failed verification lands on failure screen (p4 published; desktop CI `53137010091`).
- [x] `CHANGELOG.md` reconciled (no orphan fragments, every lane entry present); version
      `v1.1.2-p4-rs` target with upstream version + commit in the changelog header.
- [x] Root: `cargo check --lib`, `cargo check --tests`, `cargo fmt --all -- --check`,
      `cargo test --lib`, `cargo test --test web_api_routes`, `cargo test --test cli_families2`,
      `cargo test --test p4_integration` — local + CI on `e356d30` (lib 230, mail 5, families 9,
      remaining 11, config 12/14, profiles 14; full CI 10/10 jobs).
- [x] CI `ci.yml` all required jobs green on `e356d30` — run `53137009819` (fmt, test-linux,
      test-windows, runtime-harness, clippy, deny, desktop-tauri-test, latency, brand-audit,
      all-checks-pass).
- [x] CI `desktop.yml` green on `e356d30` — run `53137010091` (renderer incl. overlay vitest,
      Tauri build, agent-e2e).
- [ ] Release assets published + SHA-verified (p4: 7 assets verified); installed binary on the
      owner host still `v1.1.2-p3-rs` — `hermex --version` p4 / byte-identity remains owner-side
      (G4).
- [x] Isolated live verification (§5 / FULL-REVIEW-AUDIT Phase D) done on Linux 2027-01-02;
      evidence recorded in `PORT_STATUS.md`, `docs/FULL-REVIEW-AUDIT.md`, `CHANGELOG.md`.
- [x] Owner's running Hermex/Hermes untouched (no owner processes on the Linux host; server PID
      stopped after isolated checks).

## 7. Structured-logging verification checklist (after Good A lands on `main`)

Good A owns `src/logging*`, Tauri logging forwarding, bridge logging, renderer error forwarding,
logging tests, and logging changelog entries. Verify each owner requirement:

1. **Structured + human modes:** JSON-lines output has timestamp, level, component/module, and
   correlation IDs for session/request/provider/tool-call; one run traceable across backend,
   gateway, and Tauri frontend; human-readable mode still available.
2. **Frontend forwarding:** renderer errors, heartbeat stalls, and unhandled rejections appear in
   the same log stream (check isolated app + log file).
3. **Panic/crash capture:** a simulated panic writes backtrace to the log before exit.
4. **Rotation/retention:** rotation by size and age with a hard retention cap; correct paths under
   the Hermex home on Windows and Linux; no unbounded growth (fill/rotate in isolated home).
5. **Redaction by default:** API keys, OAuth tokens, `Authorization` headers, cookies, and
   prompt/message content never land in logs (grep a run with secrets set in an isolated profile;
   IDs hashed/truncated; verbose opt-in only).
6. **Config:** level + path configurable with sane defaults; no terminal-only setup.
7. **Diagnostics export:** one-click/CLI bundle contains redacted recent logs, app/backend/frontend
   versions, OS, secret-stripped config summary, provider/model names only; inspect the bundle
   for leaked secrets before attaching.
8. **Bounded async writer:** drop policy present; logging never stalls the renderer/gateway
   (re-run the saturation check in §5 while logging is verbose).
9. **Tests:** redaction, rotation/retention, correlation propagation, diagnostics bundle contents,
   panic capture — present and green in CI.
10. **Changelog + docs:** logging entry in `CHANGELOG.md` and docs update.
