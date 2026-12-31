# Hermex tasklist — Dec 31, 2026 (owner: Pargon)

Consult M4 advisor before plans and before declaring done. Changelog every change. Verify live in the
owner's surface, never claim from CI alone. Never close, kill, repack, or modify the owner's running
Hermex/Hermes instance.

## Owner steer (Dec 31 ~03:00 EST)

- **Website backend is handed to Murphy on his own remote host.** Stop duplicating website work.
  Handoff state is written in [docs/HANDOFF-HERMEX-WEBSITE-BACKEND-MURPHY.md](docs/HANDOFF-HERMEX-WEBSITE-BACKEND-MURPHY.md)
  (what exists in `Desktop/Hermex-Backend`, what was probed on the pop-os site + installer,
  open DNS/tunnel state). Builder lane no longer edits `~/DEV/hermex-site`, `release.json`,
  installers, tunnels, DNS, or `Desktop/Hermex-Backend`.
- **Stay on desktop bugs:** Bug A stale sidebar/session-list scopes; Bug B backend p2 / frontend p3
  update blindness; renderer saturation / unresponsive window.

## P0 — active desktop bugs (target `v1.1.2-p4-rs`)

- [ ] **Bug A — sidebar / session-list stale scopes.** Partial evidence: WebView2 localStorage copy
      contains only remote conn-2 snapshot (`hermes.desktop.sidebar.snapshot.v1.registry:conn-2:ssh:vibegonex@192.168.0.78|all`),
      no local-scope snapshot, no `hermex.connections` key in the copy. Next: confirm at the backend
      session-listing boundary keyed by connection/profile identity; then fix in overlay + regression test.
- [ ] **Bug B — backend p2 / frontend p3 update blindness.** Installed binary is p3; remote conn-2
      `hermes-agent-rs` reports v1.0.8; renderer VersionHero shows `backendVersion` from bridge
      `getVersion`/`remoteVersionFor`. Next: read-only proof of which layer reports the mismatch
      before designing a detection/report fix (never stop the owner's process).
- [ ] **Renderer saturation / unresponsive window.** `desktop-heartbeat.json` shows
      `healthy:false`, 8 stalls; bridge log shows 60 s `/api/profiles` timeouts, 40 s max, watchdog
      renderer stalls 21 s; remote conn-2 pop-os is slow on `/api/profiles`,
      `/api/profiles/sessions/sidebar`, `/api/cron/jobs`. Needs proof of cause before fix.
- [ ] Regression tests for each fix, full `agent_e2e.py` 0 failed on rebuilt tree, live proof in the
      owner's surface, changelog, publish `v1.1.2-p4-rs` only after all of that.

## Handoff to Murphy — state written (not builder's lane)

- [x] Read-only inspect `Desktop/Hermex-Backend` and pop-os `~/DEV/hermex-site`, tunnels, DNS state.
- [x] Write `docs/HANDOFF-HERMEX-WEBSITE-BACKEND-MURPHY.md` and changelog the doc update.
- [ ] (Murphy) Website copy stale fallbacks (`21 MB`, `27 of 65`, `v1.1.0-p9-rs`/`p1`/`p2`, "Pinned
      upstream Hermes v1.1.2" vs pin v1.1.1); `release.json` `upstream_version` derivation mismatch.
- [ ] (Murphy) `hermexagent.online` DNS records (ingress already in `~/.cloudflared/hermex.yml`;
      `cert.pem` scoped to `vonix.network` only; no A/CNAME record).
- [ ] (Murphy) Decide deployment of `Desktop/Hermex-Backend` (not deployed; no git remote; 6 commits
      2026-12-27; 46 tests; OpenAPI contract; six-model router with exact pricing).

## Done / shipped (for the record)

- [x] `v1.1.2-p3-rs` published + installed + verified (tag `a737639`; release 2026-12-31T06:27:56Z;
      CI 52913701629 / 52913701560; main CI 52915707818 / windows-install-e2e 52915707750; harness
      13/13 surfaces, 303 passed, 0 failed, 3 external; installed SHA-256 `747ed3ab…`).
- [x] Post-publish truth docs commit `57f5869` (PORT_STATUS, PORT-CHECKLIST, PARITY-MATRIX, CHANGELOG).
- [x] Brand-audit ratchet kept at 233/233 (`3549f4f`).
- [x] Checkout commit `355e5a7bde` in `C:\Users\Richard\AppData\Local\hermes\hermes-agent` kept.

## P1 — providers (toward 1.1.2 final)

- [ ] Deploy provider 400 empty-tools proof + fix; restore openai-codex + Luna live; Refresh-Models
      never empties; API keys first-class + pricing docs; SIWC loopback PKCE; OpenRouter PKCE verify;
      Copilot device flow (owner client ID); OAuth-gating docs; Hermex Router coming-soon.
- [ ] Resolve OpenAI 429 quota/billing on `gpt-5.6-luna` (owner-account state).

## P1 — docs

- [ ] Expand AGENTS.md into full agent guide; `docs/README.md` index; fold MINIMAX-HANDOFF/SUPPLEMENT
      into docs; cross-links; README/PORT_STATUS stale claims.

## Deferred past 1.1.2 (needs owner ratification)

- GPUI pixel-perfect lane; Hermex Cloud/Auth/website deployment; radio; notifications repoint;
  installer GUI/TUI; signing (Store/MSIX publisher undecided).

## Open owner decisions

- Rust Anything `size` waiver (passed:false on size only; waiver request in
  `docs/RUST-ANYTHING-SIZE-WAIVER-REQUEST.md`) — not self-waived.
- "Agent reads SOUL and identifies as Hermes" vs current SOUL.md ("You are Hermex…"), and what
  "System.md" refers to.

## Gate — 1.1.2 final (no `-p`)

- [ ] Full codebase review + zero-untested sweep + fix everything found + changelog; then bump 1.1.2,
      publish, install, verify live.
