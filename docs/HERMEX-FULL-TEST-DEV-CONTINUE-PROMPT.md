# HERMEX — FULL TEST + DEVELOPMENT CONTINUE PROMPT
*From Pargon, Dec 25, 2026 ~03:33 EST. Hand this to the working agents; when their work is done, hand off to the Windows agent for final testing + development on Pargon's laptop (DESKTOP-QQOELTK).*

## Mission (unchanged, non-negotiable)
Hermex is a **1:1 port of Hermes Agent** (Rust, repo `Vonix-Network/Hermex`, site hermex.vonix.network). Same commands, same usage, same behavior — **only the name differs: Hermex everywhere Hermes was**, down to the default agent profile name, UI copy, CLI help, installer, shortcuts. Zero difference otherwise. Do not hold back, do not ship a subset and call it parity. Preserve license attribution and upstream-parity accuracy; flag any compatibility break with a migration/alias path.

Tauri is the shipping desktop. GPUI is post-v1 secondary — no UI rewrite work until 1:1 parity is proven.

## Where things stand (Dec 25, 2026 ~03:26 EST)
- Stable bar hit Dec 24 inside Pargon's 3-hour target: 11/11 CI, Windows install/launch proven in CI.
- CLI-P0 merged Dec 24 ~05:32 EST (PR #6, main `76f9252`): bare `hermex` opens chat, top-level flags, banner/editor/history/completion, Windows console fixes.
- **v1.1.0-p3-rs published Dec 25 ~03:07 EST** (PR #10 + #11) and **installed + verified live on Pargon's laptop by Venix**: zip SHA-256 `904b5fda827e6e7355a9ce05d1bb179db6d507e98f87a13204a9463a33a51418` matched, both exes replaced (desktop 56,221,184 bytes, CLI 27,228,160), fresh `desktop-bridge.log` boot with **zero error lines** — no `e.state`, no gateway 1006, no `Resume not_found`, no error spam.
- p3 fixed: `e.state is not a function` (UserDeviceBridge shape), gateway dial 1006 (loopback-only desktop gateway), `unknown (update)`/`Unknown` (version info shape), stuck "New agent · Loading…" (roster from `/api/profiles`), renderer branding (0 Hermes labels, `hermex update` copy), error-spam cap, Desktop shortcut in installer, Windows zip bundles desktop+CLI together (web installer can no longer half-update), older `preparedSubmissions`/`connections.save`/`readPreparedJournal` bridge gaps.

## Known open defects — fix all of these
1. **Local agents showing under the remote (RETURNING issue, Pargon Dec 25 ~03:25 EST).** Agents belonging to "This computer" appear under the remote connection grouping. Check against the p3 roster fix (`getAgentRoster` / `/api/profiles`): grouping must put local profiles under This computer only, remote profiles under their connection only. Regression-test the grouping, not just the roster contents.
2. **SSH setup UI missing the Hermex/Hermes selector (Pargon Dec 25 ~03:25 EST).** No way to choose Hermex vs Hermes backend/target in the SSH setup flow. Restore/add the selector, 1:1 with upstream where it exists.
3. **Desktop hang / no watchdog (Dec 25 ~03:21 EST, p2).** `hermex-desktop` wedged: window unresponsive, process + gateway alive, memory normal, `desktop-bridge.log` frozen for over an hour (identical hash), no crash dump, no recovery. p3 fixed the preceding errors, but the failure mode itself is unaddressed: add a renderer heartbeat/watchdog so a frozen renderer is detected, logged, and recovered (or at minimum surfaced) instead of silently dead.
4. **Slow boot.** p3 ready at 12,576ms on Pargon's laptop; config phase alone 7,914ms. Profile and cut it — upstream feel is the bar.
5. **`Resume failed: JsonRpcGatewayError: not_found` x2** (p2 log). Not reproduced on p3 boot; if it recurs, Venix will send exact log lines/session IDs. Chase it in code regardless — durable-session hydration must not silently drop sessions.
6. **Ticket close button** (separate dispatch, same night): close button reported ticket channels "not connected", Pargon deleted ~6 channels manually. Root-cause the channel→ticket mapping, make orphaned/existing channels closable and ideally self-healing. (Runs in its own thread; don't duplicate, just don't regress it.)

## Remaining parity work (full 1:1, not optional)
- 41 refused commands still to implement.
- Remaining chat flags and most slash commands.
- Rebrand queue: RB-02 CLI/help, RB-04 Linux packaging, RB-01 Unix home migration (`~/.hermes → ~/.hermex`, legacy detection + opt-in migrate, no credential copy), RB-05 renderer brand (done in p3 — verify no stragglers, incl. SSH setup and agent grouping screens).
- `HERMES_* → HERMEX_*` env vars with fallback + warning per the compat plan.
- Then TW/P tasks from TEAM.md / docs/TEAM-TASKS.md.

## Full test pass (every agent, before handoff)
Run the complete test surface and report results with evidence, not claims:
1. Full CI suite green on the exact commit being handed off (name the commit).
2. CLI parity: every command + flag vs upstream behavior, incl. bare `hermex`, chat flags, slash commands, exit summary, resume.
3. Desktop: cold boot, gateway connect (local + remote + SSH), sessions load/resume, agent roster grouping (local vs remote — defect #1), SSH setup incl. Hermex/Hermes selector (defect #2), settings screens (the old `e.state` crash site), update flow (`hermex update`, web installer updates CLI+desktop together), Desktop shortcut, uninstall.
4. Branding sweep: grep the shipped artifacts for `Hermes` — only protocol strings (`window.hermesDesktop`, `/api/hermes/*`, `/hermes://`) and license attribution may remain.
5. Log hygiene: fresh `desktop-bridge.log` with zero error lines on a clean boot; error dedupe working.
6. Hang resilience: kill/wedge the renderer and show the watchdog catching it (defect #3).
7. Changelog updated with every change — **always changelog, no exceptions** (Pargon's standing rule for all his repos).

## Handoff to the Windows agent (final testing + development)
When the working agents finish the above:
1. Cut a release (next `v1.1.0-pN-rs`) with checksums, or hand over the exact commit + build artifacts if a release isn't warranted yet — say which and why.
2. Write the handoff note: what changed, what was tested and how (evidence), what's still open, exact install steps for Pargon's laptop, and the verification checklist (branding, top-bar version, no Unknown chip, New agent enabled, local/remote grouping correct, SSH selector present, clean log, boot time).
3. **Windows agent then does final testing + development on Pargon's actual laptop** — install, launch, run the checklist on the real surface, pull the fresh log, fix anything that only breaks on his machine, and report back with evidence. CI-green is not delivered; his screen is the proof.
4. Never close or disturb Pargon's browser or any call in it. Computer-use work routes around both.

## Working rules
- Lean tokens, fast cycles: DeepSeek V4.1 Flash 1214 for heavy everyday work, MiniMax M4 for design/heavy specialist, Luna/Sol only for final review. Short bounded sessions, frozen scope per task, no re-litigating settled decisions.
- Deploy-as-finished: completed work ships as it lands and is verified live; irreversible steps follow their gated plan.
- Verify before claiming: stopped/started/posted/fixed/submitted/installed — read the state back on the surface Pargon sees.
- Report in the Hermex thread with: commit/release, what was fixed, test evidence, what's still open, next step. One message, no chunking.
