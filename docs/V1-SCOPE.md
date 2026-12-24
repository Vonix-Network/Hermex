# Hermex v1 — Tight Scope and Launch-Sprint Amendment

Owner direction (24 Dec 2026, Pargon): v1 is **upstream parity + full Hermex rebrand +
Tauri properly wired + CI/harness green + installer works**. GPUI, new features and
re-pins beyond upstream v1.1.0 are post-v1. Scope discipline is the speed lever.

**Full 1:1 parity order (24 Dec, Pargon verbatim):** "We want 1:1 commands and usage of the
products, apart from a name change, there is 0 difference. Make it stop holding back and steer it
fully." Every command, subcommand, flag, slash command, default behavior, TUI/chat experience,
output format and exit code must match Hermes exactly — only the name Hermex differs. The 41
refused commands, 23 unsupported chat flags and 67 missing slash commands listed in
`docs/HERMEX-CLI-PARITY-AUDIT.md` are in scope to implement, not defer. P0 CLI parity
(`CLI-P0`) lands ahead of RB-02; remaining CLI/command/slash work continues as `CLI-P1`,
`CLI-P2`, `CMD-41`, `SLASH-67` through PRs/gates/changelog.

## 1. In scope for v1

1. **Upstream parity**: faithful to pinned upstream Hermes Agent v1.1.0 (`064c0c9d`), all
   checks in `PORT-CHECKLIST.md` (218/218 closed) and the recorded CLI corpus 18/18 stay green.
2. **Full Hermex rebrand**: user-facing labels, CLI help/version, default agent profile name,
   identity/SOUL seed, config/home defaults, docs, desktop UI/bridge labels, Linux
   packaging/service/release asset names. `LICENSE` (MIT © Nous Research), upstream/parity
   oracle records and internal compat identifiers (`window.hermesDesktop`, `hermes_bridge`,
   `metadata.hermes`) stay accurate. Every compat break ships with the alias/migration plan in
   `docs/REBRAND-AUDIT.md` — no silent breakage.
3. **Tauri desktop properly wired**: Tauri is the shipping desktop (owner 24 Dec: stays main
   until a 1:1 Rust-native UI is proven; GPUI is not being worked). In-process web server +
   gateway, renderer bridge (`window.hermesDesktop`), provider route/key binding, real streamed
   chat + restart persistence, contract inventory 0 gaps, packaged launch on Windows.
4. **CI/harness green on main**: required checks (`All required checks pass`, both desktop
   jobs, `windows-install-e2e`), Clippy ratchet, cargo-deny, passed-test ratchet, latency
   ratchet, runtime harness 0 FAIL/0 SKIP, CLI parity 18/18.
5. **Installer works**: `hermex-windows-x64.zip` + `hermex-desktop-windows.zip` install
   side-by-side on a real Windows host (D10 proof), CLI + desktop launch, `.hermex` profile
   isolation, uninstall keeps profile unless `-Purge`.
6. **No known crash/data-loss paths** on the shipped paths.

## 2. Out of scope (explicitly cut from v1)

- GPUI native desktop (`feat/gpui-native-gui`) — post-v1, not worked tonight.
- New features beyond upstream parity; upstream re-pins after v1.1.0; desktop renderer re-pin
  from v1.0.8; D25 companion repo; Linux desktop packaging; signing certificates/external
  blockers (unsigned builds with SHA-256 remain labelled as such).
- Full label sweep of upstream-derived 141 bundled skills (upstream parity text; only Hermex's
  own skill pack and user-facing docs are rebranded; seed-time substitution is a later option).

## 3. Launch-sprint amendments to TEAM.md §7 (pending owner/Pargon sign-off)

- **Builders A and B start together** (A: core/gateway/CLI/parity/rebrand; B: Tauri wiring,
  installer, desktop rebrand). Luna review + owner merges remain the gate; max two open agent
  PRs, only one touching `src/gateway.rs`.
- **Phase 0 exit proof parallelized**: ten `CI` workflow_dispatch runs on the same unchanged
  `main` commit (parallel-safe concurrency group), plus PR #1 green and the main push run.
  Pargon to accept the equivalent proof.
- **Build speed**: sccache in CI (all Rust compile jobs); cargo-nextest trialled for test jobs
  with the passed-test ratchet kept in sync; Pargon's Windows PC for heavy Windows host runs.
- **Latency ratchet**: CI benchmark for startup, gateway round-trip and tool-dispatch surface
  with a recorded baseline (`parity/latency-baseline.json`) failing on regression.
- **Budgets**: per-task ceilings unchanged; temporary launch-sprint daily cap proposal
  `$25 warn / $40 hard stop` (Pargon approves the number before it applies; circuit breakers
  stay intact).

## 4. Tonight's STABLE bar (Pargon, 24 Dec, ~3 h window)

- Phase 0 exit met or equivalent proof Pargon accepts.
- Rebrand compat plan landed or safely staged with aliases.
- Tauri wiring verified working (CI contract + packaged chat/restart + Windows host).
- CI/harness green on `main`.
- Installer path proven on the Windows host.
- No known crash/data-loss paths.

Full rebrand label sweep and remaining v1 tasks continue after STABLE without delaying the
launch-sprint proof.
