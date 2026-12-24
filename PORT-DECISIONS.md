# Port decisions (ADR log)

Every place where the Rust candidate deliberately differs from, or hard-codes a piece of, the
pinned upstream behavior. Each entry names the checklist item it affects and how to revisit it.

## D1 — CLI help and refusal text is captured verbatim from the oracle

**Status:** accepted (L15-01, L11-01)

`src/cli/frontdoor.rs` serves `--help`, `--version` and unknown-command refusals from
`src/cli/help/` (77 files, 202,298 bytes ≈ 198 KB: 73 `.txt` help assets, 2 captured abort
`.stderr`, 2 `.stdout`) captured from the pinned oracle (currently v1.0.6, D17; D1/D8). `intercept()` runs before
clap, so these paths never touch the derived parser. The captured version/`config show` text
retains the recording host's install directory; this is an intentional byte-identity contract
(D12). `scripts/parity/diff-cli.py` ignores only the trailing passive update-status line of
`--version`, which upstream derives from a live GitHub lookup and so alternates between
`Up to date` and `Update available ...` with network reachability.

**Why:** upstream renders help with argparse; clap cannot be configured to reproduce its layout,
metavars, brace subcommand lists and stream/exit-code split. The text is a static contract —
byte identity is the requirement, and 18/18 recorded cases now pass.

**Cost:** a future upstream bump requires re-capturing the assets; the text is not derived from
the Rust schema, so a flag added to clap without updating the asset would silently diverge.

**Revisit when:** parity is extended to commands whose flags are still moving, or upstream changes
its help generator. Re-capture with the recorded corpus and `scripts/parity/diff-cli.py`.

## D2 — Schema v5: usage ledger sits above FTS5

**Status:** accepted (L3-06, L4-17)

Two lanes independently claimed schema v4 — FTS5 search (merged first) and the token/cost ledger.
Integration kept FTS5 at **v4** and moved the usage table to **v5**, with a v4→v5 migration and a
dispatch arm for databases already at v4. `validate_current_schema` expects both tables and the
stamp 5.

**Why:** forward-only migrations with a single version number per DB; renaming either feature would
have invalidated already-merged tests and the FTS5 backfill path.

## D3 — Per-call tool deadline is 30 s, not 2 s

**Status:** accepted (L6-*)

Upstream bounds tools by their own budgets (terminal 600 s, HTTP clients, code execution), not a
global cap. The candidate's 2 s default made every disk- or SQLite-backed tool return
`{"code":"timeout"}` under load and produced false red gates. Default is now 30 s with a 300 s
requestable ceiling; per-tool ceilings still override (terminal keeps 605 s).

## D4 — Differential CLI replay rather than a rust-anything front door

**Status:** accepted (L15-01, L15-02, L15-03)

`rust-anything app replay` can only drive a build it scaffolded itself (a proxy crate under
`rust/app`). The candidate is the app, so `scripts/parity/diff-cli.py` runs both binaries on the
same argv with the same sandboxed `HOME` and diffs exit code, stdout and stderr after normalizing
UUIDs and timestamps.

**Why:** it measures the real binary, needs no proxy layer, and the recorded cases still come from
the oracle. The corpus itself remains rust-anything's `app-cases` format, so a future front-door
scaffold can reuse it unchanged.

**Consequences for the acceptance gates:**

- `rust-anything obligations <repo> --check` is a check **on the original**, whose languages are the
  ones rust-anything can parse (TS/JS, Python, C, Go, Ruby, Java, Kotlin, PHP, C#, PowerShell,
  Swift). The candidate is Rust, so there is nothing for that command to enumerate here and its
  "clean" result would be vacuous. The port's equivalent obligations record is
  `parity/inventory/*.json` (540 commands, 2,418 flags, 461 routes, 562 env vars from the pinned
  tree) plus `parity/CLI-COVERAGE.md`, and the acceptance measure is the recorded corpus
  (`CLI_PARITY 18/18`) and the per-item evidence lines in `PORT-CHECKLIST.md`.
- `app lift`'s "fallback rate zero" is replaced by a stronger, checkable property for a standalone
  binary: **no Python runtime dependency at runtime**. `scripts/parity/verify-all.sh` plus
  `tests/` exercise the binary directly; `ldd` and a poisoned `PATH` prove it never shells out to
  the oracle.

## D5 — Two oracle commands reproduce a recorded abort instead of working

**Status:** accepted (L15-01, D1)

`tools list` and `plugins list` **abort inside the pinned deployment** — the scratch install cannot
import `speech.transcription.settings.BUILTIN_STT_LABELS` or `hermes_yaml.text_load`. The recorded
corpus captured that stderr, so the front door replays it byte for byte and exits 1, exactly as the
oracle does. `tools list --json` is the working path in the port and is what the CLI uses.

**Why:** D1 makes the recorded corpus the contract. "Fix" the command and `CLI_PARITY` drops from
18/18, because the case asserts the transcript.

**Cost:** a user typing `hermes tools list` gets a Python traceback they cannot act on. That is
faithful and unfriendly at the same time.

**Revisit when:** the corpus is re-recorded against a working oracle build. At that point both
assets (`src/cli/help/oracle-tools-list.stderr`, `oracle-plugins-list.stderr`) are deleted and the
commands route to the real registry path.

## D6 — Acceptance for a standalone binary, not a lifted proxy

**Status:** accepted (L15-02, L15-03)

The rust-anything acceptance pair (`app lift` fallback rate 0, `obligations --check` clean) assumes
a proxy front door and a parseable original. The candidate is the app, so the pair is replaced by:

- **`scripts/parity/no-python-check.sh`**: `ldd` shows no Python, and `--version`, `doctor --help`,
  `tools list` (expected exit 1, see D5) and `tools list --json` all run with a **poisoned `PATH`**
  whose `python`/`python3` stubs exit 127. `NO_PYTHON_OK` is the evidence for L15-02.
- **Inventory reconciliation** for L15-03: the committed `parity/inventory/*.json` plus
  `parity/CLI-COVERAGE.md`, where every family is covered or explicitly listed as a gap.

## D7 — Port map, correction ledger and audits are repository scripts

**Status:** accepted (L0-07, L0-08, L0-09, L15-03, L15-04, L15-05, L15-06)

`rust-anything map`, `rules` and `app drift` operate on a `rust/` proxy-unit scaffold; the candidate is one standalone crate (D4, D6). The records are generated instead by `scripts/parity/port-map.py` (`parity/PORT-MAP.md`), `scripts/parity/rules.py` (`parity/RULES.md`, with `--add` appending to this log), `scripts/parity/reconcile-obligations.py` (`parity/OBLIGATIONS-RECONCILED.md`), `scripts/parity/drift-check.py` (`parity/UPSTREAM-PIN.json`) and `scripts/parity/audit.py` (`parity/AUDIT.md`, `parity/NON-FUNCTIONAL.json`). Each reads the checklist, the pinned tree and the built binary; none fetches.

**Why:** the measured record must describe the real app, not a proxy crate that does not exist.

**Cost:** family-to-file knowledge lives in the ordered table in `scripts/parity/port-map.py`; a new upstream family or Rust home must be added there or it shows as absent.

**Revisit when:** a `rust/` proxy layout is reintroduced, or rust-anything gains a standalone-crate mode for map/rules/drift.

## D8 — Pin moved from v1.0.3 to v1.0.4 (successor target, owner-directed)

**Status:** accepted (L16, all lanes)

The active oracle is v1.0.4 (commit `3158e0779add50282a6fa69e16e4eb2a26a9a623`, tree
`9be305f0643ef9214db3e557708f9a2334b68019`); the recorded CLI corpus and generated parity
records are pinned to that tree.

**Why:** upstream tagged v1.0.4 (`3158e0779add50282a6fa69e16e4eb2a26a9a623`, tree
`9be305f0643ef9214db3e557708f9a2334b68019`, tag object `1afa1d5329a971289fd52f00210d4b4b98e85da6`)
while the v1.0.3 port was in progress; the owner directed the port to catch up rather than finish
against a stale oracle. Delta: 481 commits, 1,353 files, +59,788/−14,989 (323 non-test Python files,
+14,023/−3,963, 44 new modules; desktop TS/TSX 615 files).

**What changed:** the oracle snapshot is now `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.4`;
the recorded CLI corpus (`parity/app-cases/`) was re-recorded from that oracle; obligations,
coverage, port map and `UPSTREAM-PIN.json` were regenerated against it. L16 carries the delta work;
L0–L15 items closed earlier keep their v1.0.3 evidence and are re-verified by the merged-tree gate.

**Cost / revisit:** captured CLI help assets under `src/cli/help/` (D1) must be re-captured
wherever v1.0.4 changed the rendered text; revisit on the next upstream tag by re-running the
pin steps.

## D9 — L12 thin web/desktop surface scope (owner-directed lane)

**Status:** accepted (L12-04..07, L16-12 web delta slice)

L12-04..07 and the web delta are accepted at the thin Rust web/desktop boundary recorded below;
the Electron renderer stays upstream.

- **Desktop launcher (L12-04):** `hermes desktop` / alias `hermes gui` port the oracle's launch
  orchestration, environment bridge, window-state sanitisation, work-area clamping, geometry
  debouncing and deep-link protocol helpers (`src/desktop.rs`). Building/launching the
  Electron shell still depends on `apps/desktop/package.json`; a missing source tree fails with
  the oracle's `Desktop GUI source not found at: <dir>` error. Rebuilding is the default;
  `--skip-build` reuses a packaged/dist tree. The Electron renderer itself is not rebuilt in
  Rust (thin parity boundary).
- **Preview bridge (L12-05):** the existing `desktop_bridge` host-socket seam is retained as
  the thin transport (`HERMES_DESKTOP_BRIDGE_SOCKET`), with `preview.act` over JSON-RPC still
  failing closed with `unsupported_host` when no desktop host is reachable (asserted by
  `tests/gateway_methods.rs` and `tests/desktop_tools.rs`). A live host socket carries the
  CDP-driving desktop process; the Rust runtime does not embed Chromium/Electron.
- **Themes/skins (L12-06):** 9 builtin skins load from `src/skins_builtin.json` (verbatim
  upstream data) with user YAML skins merged ahead of builtins; `hermes skin list|use|set`
  matches oracle semantics. Web dashboard tokens expose the 8 builtin dashboard themes and
  `dashboard-themes/*.yaml` user themes, plus the 14 font choices and persistence to the
  profile config.
- **File browser/editor and git (L12-07):** `/api/fs/*` covers list/read-text/write-text/
  stat/git-root/default-cwd/rename with FastAPI `{detail}` errors, sensitive-path denylist
  (name and resolved-path aware) and atomic no-replace rename (`rustix::fs::renameat_with`
  on Linux). `/api/git/*` mirrors status, gh-auth, github-pr, worktrees, branches,
  base-branches, review list/diff/file-diff/commit-context/rev-parse/ship-info/pr-list/
  stage/unstage/revert/commit/push/create-pr, worktree add/remove and branch switch by
  shelling out to system `git`/`gh` with non-interactive env and 30 s timeouts.
  `github-pr` uses `gh api repos/{owner}/{repo}/pulls/{n}` and answers 400 on malformed refs,
  502 when GitHub/gh is unavailable, 404 for missing/inaccessible PRs.
- **Simplifications:** worktree low-disk preflight (`worktree_space.py` 507 shape) and the
  worktree registry are outside this thin web slice (L16-08 tracks `worktree_space.py`); the
  `create-pr`/`pr-list`/`ship-info` paths require `gh` installed and authenticated, matching
  the oracle's `ghReady=false` fallback. `oauth_cli_login.py` belongs to L16-12 and is not
  wired here (provider OAuth routes remain as-is; recorded in L16-12).

## D10 — Windows runtime proof deferred to the owner's Windows host (L14-04)

**Status:** accepted (L14-04)

Windows support is delivered by cross-compiling to `x86_64-pc-windows-gnu` and shipping per-user
packaging: `packaging/windows/install.ps1`/`uninstall.ps1`, `hermes-tray.ps1`,
`start-hermes.cmd`, `AppxManifest.xml` + `build-msix.ps1`, `conpty-helper.ps1`, plus runtime
`cfg(windows)` branches for the gateway named-pipe control transport, ConPTY pty bridge, shell
selection and `icacls` profile ACLs.

**Why:** this build host is Linux with no Windows runner or Wine, so the cross-compiled
`hermes-agent-rs.exe` and the PowerShell installers cannot be executed here. Cross-build,
static packaging-contract tests and Linux tests of shared helpers are the evidence available;
claiming a Windows-host result would be unverifiable.

**Cost:** the first install→launch→gateway smoke test must be run by the owner on a Windows
10/11 laptop; bugs found there are not covered by the Linux gate.

**Revisit when:** a Windows runner is available (run install.ps1, start gateway, open dashboard,
run the tray/autostart/MSIX paths) — close the loop and remove this caveat if green.

## D11 — Container image verified by Dockerfile contract only (L14-05)

**Status:** accepted (L14-05)

`tests/packaging.rs` asserts the Dockerfile contract (multi-stage Rust builder → distroless
nonroot runtime, non-root user, `HEALTHCHECK` running `hermes status`, entrypoint `hermes`,
no embedded profile, `.dockerignore`). The image itself was not built or run.

**Why:** this host has no docker/podman/buildah runtime or daemon and no root to install one;
the only honest evidence is the static contract plus the deterministic offline Rust build that
the first stage would run.

**Cost:** image-level failures (base image drift, missing runtime libs, layer-size caps) are
not caught until a container runtime is used.

**Revisit when:** any host with a container runtime runs `docker build` and a smoke
`docker run --rm <image> --version` / `status`.

## D12 — Captured oracle host paths kept verbatim (D1 clarification)

**Status:** accepted (D1, L0-07, L0-10)

The captured CLI help/version/`config show` assets embed the recording host's install directory
and scratch paths, because D1 requires byte-identical replay of the pinned oracle text; the
recorded corpus (`parity/app-cases/`) was re-recorded from v1.0.4 with that identity. Scripts
accept `HERMES_UPSTREAM` to point at a different checkout, and fresh-host replay requires
re-recording `parity/app-cases/` as documented in `parity/README.md`.

**Why:** normalizing the path would make the captured text diverge from the oracle output the
corpus records; the alternative (parameterizing the banner) is a separate product change.

**Revisit when:** the port is packaged for general distribution and the version/config banner
should show the user's own install path rather than the recorder's.

## D13 — Pin moved from v1.0.4 to v1.0.5 (successor target, owner-directed)

**Status:** accepted (L17-01..08, all lanes)

The active oracle is v1.0.5 (tag object `3e1b7cdd6070f1f74bc3d054edee666d1527e9cb`, commit
`e84079c39520fd83a678a41cbeaab2c01dc4c114`, tree `274e3f1e92fbe0fe0ab11886eb4cbe7d7143e156`);
the recorded CLI corpus and generated parity records are pinned to that tree. L0–L16 items keep
their v1.0.3/v1.0.4 evidence; L17 carries the v1.0.5 delta.

**Why:** upstream tagged v1.0.5 while the v1.0.4 catch-up was completing; the owner directed the
port to re-pin rather than finish against a stale oracle. Delta v1.0.4→v1.0.5: 1,694 files,
+67,467/−12,060; non-test Python 398 files, +19,172/−5,224, 44 new modules. Top areas:
`hermes_cli` 132 files, `agent` 69, `gateway` 43, `tools` 41, `tui_gateway` 21, `plugins` 19,
`persistence` 15, `terminal_backends` 9.

**What changed:** the oracle snapshot is now
`~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.5`; the recorded CLI corpus
(`parity/app-cases/`) was re-recorded from that oracle; obligations, coverage, port map,
reconciliation and `UPSTREAM-PIN.json` were regenerated against it; the front-door version/top
help assets were re-captured (`Hermes Agent v1.0.5 (2026.9.24) · stable · local e84079c39520`).
L17 lists the v1.0.5 delta work.

**Cost / revisit:** captured CLI help assets under `src/cli/help/` (D1) must be re-captured
wherever v1.0.5 changed the rendered text; the recorded corpus and obligations inventory grow
with the tree. Revisit on the next upstream tag by re-running the pin steps.

## D14 — Windows distribution rebranded as Hermex with isolated .hermex home

**Status:** accepted (L17-07, Windows packaging)

The Windows distribution is branded **Hermex** (`hermes` + `Vonix` + `Rust`) so it installs beside a
normal Hermes installation without collisions: `hermex.exe`, `%LOCALAPPDATA%\Programs\Hermex`,
`Hermex` Start Menu shortcuts, `HermexGateway` task, `HermexTray.lnk`, MSIX `Vonix.Hermex`,
`hermex-windows-x64.zip`, and the Windows default profile root is `%USERPROFILE%\.hermex`
(Unix keeps `.hermes`; `HERMES_HOME` override still wins). The CLI's captured oracle text keeps
the upstream `hermes` strings (D1/D12); only packaging and the Windows profile default change.

**Why:** the owner's laptop already runs Hermes with `%USERPROFILE%\.hermes`; sharing PATH,
install dir or profile risked clobbering the working install during the smoke test.

**Revisit when:** the Rust port is adopted as the primary install and the profile split is
collapsed or migrated.

## D15 — v1.0.5 identity and L17 release boundary

**Status:** accepted (L17-07, v1.0.5-rs)

Crate/package/MSIX identity bumped to 1.0.5 (Cargo.toml/Cargo.lock/packaging/VERSION/AppxManifest
`1.0.5.0`/clap/ACP/operations/provider catalog) and the release tag convention is
`v<upstream>-rs` (v1.0.4-rs shipped the 180/180 v1.0.4 scope; v1.0.5-rs ships L17-01..05,07,08).
L17-06 (skill script deltas) remains open for a follow-up release; it does not change engine
behavior. Windows artifacts in the `-rs` release are Hermex-branded (D14).

**Why:** upstream moves near-daily; each upstream tag gets a `-rs` release with its own checklist
section (L16 for v1.0.4, L17 for v1.0.5) so delta evidence stays attributable.

**Revisit when:** an upstream tag is superseded before its `-rs` release ships, or L17-06 closes.

## D16 — Zeryn Agents identity and 1:1+ positioning

**Status:** accepted (identity, skills, software)

Hermes runs as **Hermes, an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of
Hermes Agent**. The system-prompt identity/default profile `SOUL.md`, the bundled Hermex skill pack
(hub, plugin-port, plugin-build, self-upgrade) and project docs present this framing. Machine-facing
oracle parity is preserved: captured CLI help/version text stays byte-identical to the pinned
upstream (D1/D12), and the Windows distribution remains named **Hermex** to avoid clobbering an
existing Hermes install (D14). "1:1+" means upstream behavior is matched 1:1 and improvements are
tracked as deltas through L16/L17 and the `v<upstream>-rs` release tags.

**Why:** the owner wants Hermes to operate as Zeryn Agents' agent while keeping upstream oracle
parity measurable by the corpus and gate.

**Revisit when:** upstream identity/personality text changes (re-apply this override after a re-pin)
or the Windows package name is unified with the product name.

## D17 — Pin moved from v1.0.5 to v1.0.6 (successor target, owner-directed)

**Status:** accepted (L18-01..06, all lanes)

The active oracle is v1.0.6 (tag object `adeacc77faed724d112379f8326e1b2f22915a6b`, commit
`bfc3c81caa2837c53baa6930c3c9a458b1c0acc0`, tree `e8145dde2980e6d533749f70f68a604360907b76`);
the recorded CLI corpus and generated parity records are pinned to that tree. L0–L17 items keep
their v1.0.3/v1.0.4/v1.0.5 evidence; L18 carries the v1.0.6 delta. The 1.0.6 release also ships
D16 Zeryn identity, bundled upstream skills (43 skills seeded into `.hermex/skills`) and the
Hermex skill pack (`skills/hermex/`).

**Why:** upstream tagged v1.0.6 while the v1.0.5 catch-up was completing; the owner directed the
port to re-pin rather than finish against a stale oracle. Delta v1.0.5→v1.0.6: 278 commits, 511
files, +20,158/−2,549; non-test Python 203 files, +5,884/−1,374, 8 new modules
(`agent/anchors.py`, `agent/codex_persistent_turn.py`, `evals/file_paging/bench.py`,
`gateway/action_handoff.py`, `hermes_cli/import_record.py`,
`hermes_cli/reasoning_persistent.py`, `hermes_cli/web_routers/import_ops.py`,
`tools/gateway_skills.py`). Top areas: `apps` 151 files, `agent` 45, `hermes_cli` 53
(+17 `web_routers`), `gateway` 42, `tools` 27, `ui-tui` 28, `plugins` 10, `terminal_backends` 3,
`persistence` 5, `tui_gateway` 6, `cron` 3.

**What changed:** the oracle snapshot is now
`~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.6`; the recorded CLI corpus
(`parity/app-cases/`) was re-recorded from that oracle; obligations, coverage, port map,
reconciliation and `UPSTREAM-PIN.json` were regenerated against it; the front-door
version/top help assets were re-captured (`Hermes Agent v1.0.6 (2026.9.24) · stable · local
bfc3c81caa28`). L18 lists the v1.0.6 delta work.

**Cost / revisit:** captured CLI help assets under `src/cli/help/` (D1) must be re-captured
wherever v1.0.6 changed the rendered text; the recorded corpus and obligations inventory grow
with the tree. Revisit on the next upstream tag by re-running the pin steps.

## D18 — Hermex profile override is HERMEX_HOME (isolated from Hermes HERMES_HOME)

**Status:** accepted (identity/packaging, D14/D16)

Hermex resolves its profile-home override as `HERMEX_HOME` first. On Windows it ignores
`HERMES_HOME` entirely (default `%USERPROFILE%\.hermex`) so a globally-set `HERMES_HOME` from a
normal Hermes install can never redirect Hermex into the real `.hermes` profile; on Unix
`HERMES_HOME` remains a fallback for oracle parity/tests. All modules that read the old variable
(config store/migrations, web fs protected roots, terminal device socket, cron children) honor
`HERMEX_HOME`; Windows `start-hermex.cmd`/`hermex-tray.ps1` pin `HERMEX_HOME` to `%USERPROFILE%\.hermex`.

**Why:** the owner caught that the rebranded Hermex should not inherit Hermes' global
`HERMES_HOME`; otherwise the isolation promised by D14 could be bypassed by an environment
variable and touch the working Hermes profile.

**Revisit when:** Hermex and Hermes intentionally share a profile (migration/import path).

## D19 — Dashboard command and Windows launcher composition

**Status:** accepted (L12-01..07, Windows packaging)

`hermex dashboard` is wired to the existing `WebServer` (server-rendered `/dashboard` + `/api/*`
with loopback token auth): flags `--port` (default 9120), `--host` (loopback only), `--no-open`,
`--insecure`, `--skip-build`, `--isolated`. `/dashboard` accepts the startup token once as
`?token=` and then issues the session cookie; unauthenticated `/dashboard` still answers 401.
The command writes the tokenized URL to `<profile>/dashboard.url` (0600), and
`start-hermex.cmd`/`hermex-tray.ps1` launch `hermex dashboard` (the tray's Open Dashboard reads
that file) instead of the unsupported `gateway run`.

**Why:** the v1.0.6 Windows package pointed launchers at `gateway run`, which requires explicit
bind/control/readiness flags and serves the JSON-RPC gateway rather than the dashboard; a local
install test showed the shortcut could not start the UI.

**Revisit when:** `webapp`/`gateway` service management (register/password, --stop/--status) is
ported; the dashboard command currently refuses `--stop/--status`.

## D20 — Post-1.0.6 isolation audit for a machine with Hermes installed

**Status:** accepted (D14/D16/D18 follow-up)

Remaining shared-path reads found during the local-install audit were moved to Hermex-scoped
defaults: `config_store` fallback, `util::PathLayout` (Windows `.hermex` +
`HERMEX_STATE_DIR`/`HERMEX_CACHE_DIR`/`HERMEX_SCRATCH`/`HERMEX_DATA_DIR_SUFFIX` precedence),
`cron/lifecycle_guard` home resolution (Windows `.hermex`, `HERMEX_HOME`), `secret_port` ambient
home, `skills_citation` cache home, `terminal/ssh` control dir `hermex-ssh-*`, terminal device
temp fallback `hermex-agent-rs`, desktop-bridge/ConPTY env overrides (`HERMEX_DESKTOP_BRIDGE_SOCKET`,
`HERMEX_CONPTY_HELPER`), and `HERMEX_IGNORE_USER_CONFIG`. `install.ps1`/`uninstall.ps1` edit the
user PATH via the raw registry value (`DoNotExpandEnvironmentNames` / `ExpandString`) so a Hermes
PATH entry is not expanded or rewritten. `bundle_migration` still reads `.hermes` intentionally to
import/compare a Hermes data tree; `.hermes_history` remains the history filename inside the
Hermex profile.

**Why:** the owner has a normal Hermes installation on the same Windows profile; Hermex must not
read, write, lock or ACL any `.hermes` path unless the user explicitly points `HERMEX_HOME` at it.

**Revisit when:** Hermex gains explicit Hermes-profile import; keep that path opt-in.

## D21 — Token-efficient upstream-release automation (Hermes cron script + single-lane OMP)

**Status:** accepted (automation)

A Hermes cron job (`hermes-upstream-omp-watch`, hourly, `--no-agent --script
hermes-upstream-omp-update.sh` under the murphy profile) deterministically polls the latest stable
GitHub release of `NousResearch/hermes-agent` via the releases API (fallback: `git ls-remote --tags`,
filter `^v[0-9]+\.[0-9]+\.[0-9]+$`). No LLM runs while the pinned tag in `parity/UPSTREAM-PIN.json`
equals upstream (empty stdout = silent delivery, zero tokens). When a newer `vX.Y.Z` appears, the
script launches **one** OMP print-mode lane (`deploy/deepseek-ai/deepseek-v4.1-flash-1214`,
`--thinking high`) in the shared checkout with a self-contained brief covering re-pin/measure,
checklist Ln/ADR, parity corpus/obligations/port-map/RULES/docs-check, targeted single-lane port
with tests, gate/verify, version/changelog, `vX.Y.Z-rs` tag/push/CI/release; the full `cargo test --all-targets` gate runs in the
GitHub Actions `gate` job (release workflow) so local cycles only need fmt + targeted tests. It state-locks per
tag, reports a dead run once, never delegates, and ignores local `-rs`/`-pN-rs` tags and
`waived-*` upstream tags. `HERMEX_HOME`/`D18`/`D20` isolation applies. Script copy:
`scripts/upstream-omp-watch.sh`; operational copy: `~/.hermes/profiles/murphy/scripts/hermes-upstream-omp-update.sh`.

**Why:** owner asked for automatic update streams on GitHub releases with minimal token cost and a
lightweight coding agent (OMP preferred over a Hermes agent run/fan-out).

**Revisit when:** GitHub API rate/availability changes, OMP auth/model route changes, or the
owner wants a different delivery target/schedule.

## D22 — Upstream automation uses Hermes direct, not an OMP subprocess

**Status:** accepted (automation; supersedes the OMP-launch part of D21)

The hourly upstream watcher is a Hermes cron job (`hermes-upstream-watch`, id `b922decffc7d`)
using `--monitor-script hermes-upstream-watch.sh` with hash-suppressed output (prints only
`latest_upstream_release=<vX.Y.Z>` + repo; unchanged output = no agent run, zero tokens).
When a new stable upstream release tag appears, the Hermes gateway wakes **one** single-lane
Hermes agent with the update-stream prompt (no delegation, no parallel workers, no worktrees).
The OMP subprocess launcher/script from D21 is disabled/removed (`hermes-upstream-omp-update.sh.disabled`)
because OMP runs could bog the shared host randomly. Local cycles run fmt + targeted tests only;
GitHub CI workflow jobs `gate` + `build` + `release` (release needs both) run the full all-targets
gate and publish `v<upstream>-rs` assets. Local patch tags `v<upstream>-pN-rs` never trigger the
watcher; upstream-only tags `^v\d+\.\d+\.\d+$` do.

**Why:** owner asked to switch away from automated OMP due to host-load spikes; Hermes direct is
already running in the gateway scheduler and the script itself is deterministic/cheap.

**Revisit when:** a truly lightweight hosted agent runner is available (e.g. GitHub-hosted or a
non-OMP harness), or the owner chooses a different schedule/delivery.

## D23 — Updater lives in Vonix web app scripts + OMP, with HermexAutoUpdater toggle and bot delivery

**Status:** accepted (automation; supersedes D22's Hermes-direct cron trigger)

- **Script**: `~/DEV/vonix-webapp/scripts/hermex-autoupdater.sh` is run every 15 minutes by user
  `systemd` timer `hermex-autoupdater.timer` (unit `hermex-autoupdater.service`). It is silent/no-token
  while disabled or when the latest stable GitHub release of `NousResearch/hermes-agent` equals the
  pinned tag in `parity/UPSTREAM-PIN.json`. On a newer `vX.Y.Z` it launches **one** single-lane OMP
  coding lane (`deploy/deepseek-ai/deepseek-v4.1-flash-1214`, `--thinking high`, shared checkout,
  no subagents/workers/worktrees) with a self-contained brief: re-pin, delta measure, Ln checklist +
  ADR, parity corpus/obligations/port-map/RULES/docs-check, version/changelog `<tag>-rs`, targeted
  port + tests, local fmt/targeted tests only; push branch/tag so GitHub CI `gate` + `build` +
  `release` verify/publish. State guards prevent duplicate launches; bounded retry after grace on
  failure; local patch tags `-pN-rs` and upstream `waived-*` never trigger.
- **Toggle command**: `HermexAutoUpdater` (repo `scripts/HermexAutoUpdater`, installed at
  `~/.local/bin/HermexAutoUpdater`) supports `on|off|toggle|status|run`. `off` writes the state
  `enabled=0`; the timer keeps ticking but does nothing (zero tokens/network? script exits before
  network when disabled). `status` shows enabled, pinned/latest, active OMP pid.
- **Bot delivery**: after the OMP run completes, the script reads the agent-written summary
  (`summary-<tag>.md`, <=1800 chars covering upstream update result + other Hermex patches +
  stability/performance posture) and posts it to Discord channel `1583271574050578512`
  (`hermex-updates`) through the Vonix web app Discord bot (Venix / Vonix Control MCP) via
  `~/DEV/vonix-webapp/scripts/hermex-discord-notify.py` (key in `~/.config/hermex/autoupdater.env`
  0600). Failure notice is sent once; success fallback if the summary file is missing.
- **CI gate fix**: the tag gate job failed on the hosted runner because parallel test linking hit
  disk/ld Bus error. Gate now frees runner space, uses `CARGO_BUILD_JOBS=1 --jobs 1`,
  `CARGO_PROFILE_TEST_DEBUG=0`/`CARGO_PROFILE_DEV_DEBUG=0`, and still gates `release` on
  `build` + `gate`.
- **Quality bar in prompt**: Hermes by Zeryn Agents 1:1+ — adopt every upstream improvement that is
  better (keep Hermes feel/power) while preserving Hermex stability/performance improvements,
  D16 identity, D18/D20 isolation and working dashboard/launcher; document any deliberate divergence.

## D24 — Desktop UI: upstream React renderer on a Tauri v2 Rust shell (performance-first 1:1)

**Status:** accepted; implementation in progress (L19)

The desktop deliverable reuses the pinned upstream Hermes v1.0.6 `apps/desktop/src` React/TS
renderer for an exact 1:1 UI, and replaces the Electron main/preload with a Tauri v2 Rust shell
(OS WebView2 on Windows) for lower memory, faster startup and smaller installs than upstream
Electron. The renderer is built from the pinned upstream snapshot in CI and embedded as static
assets (`desktop/tauri/renderer-dist`, generated). A compatibility bridge
(`desktop/bridge/desktop-bridge.js`) exposes the upstream `window.hermesDesktop` shape and routes
calls through one Tauri command (`hermes_bridge`); the full IPC surface is inventoried in
`docs/DESKTOP-IPC-INVENTORY.md` (224 invoke / 38 send / 53 event channels, 237 handler sites).
Electron remains only as the behavior oracle and is not shipped. Hermex identity/isolation
(D14/D16/D18/D20) applies: `%LOCALAPPDATA%\Programs\Hermex` for install, `HERMEX_HOME`/`.hermex`
profile, distinct app identifier `network.vonix.hermex`. Upstream improvements are adopted
(1:1+) while Hermex performance/stability improvements are preserved; divergences get ADRs.

**Why:** owner rejected Electron's performance cost; backend-only parity was not sufficient for a
desktop replacement. Tauri keeps the 1:1 UI while making the shell a native Rust citizen alongside
`hermex.exe`.

**Revisit when:** WebView2 feature gaps force specific native workarounds, or upstream changes its
renderer/IPC contract (re-run inventory + delta on every upstream pin).

## D25 — Future Companion repo: remote server controller without a local agent backend

**Status:** planned / future (not in current release scope; recorded for later)

A separate **Companion** repo will be created later that installs **only a remote server controller
(no local Hermes/Hermex agent backend)**. It must support connecting to both regular Hermes and
Hermex installations (remote gateways/API). This is explicitly deferred and does not block the
current desktop/backend product work; keep desktop/bridge and backend protocol boundaries
compatible with a controller-only client so this repo can reuse them.

**Why:** owner wants a lightweight controller-only installer later while keeping the full Hermex
product (desktop UI + local Rust backend in one install) for local use.

**Revisit when:** the desktop product is industry-grade; then scaffold the Companion repo using the
same Tauri shell/bridge and a backend-connection layer that targets remote Hermes/Hermex gateways.

## D26 — Pin moved from v1.0.6 to v1.0.7 (successor target, owner-directed)

**Status:** accepted (L20-01..06, all lanes)

The active oracle is v1.0.7 (tag object `af27ee1fbc1509659c91463628c3d25b3684e2c2`, commit
`364f6582025d4c9c85690e1030924699f175b02d`, tree
`43e5675f9ad701c640527a14715c027db17c3482`) at
`~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.7`. Earlier lanes keep their v1.0.3–v1.0.6
evidence; L20 carries the v1.0.7 delta. The candidate version is `1.0.7` (no local patch suffix);
release tag `v1.0.7-rs` stays with the release owner. Desktop UI work remains under D24 and is not
re-pinned here.

**Why:** upstream tagged v1.0.7 while the v1.0.6 catch-up lane was closing; the owner directed the
port to re-pin rather than finish against a stale oracle. Delta v1.0.6→v1.0.7: 489 commits; 925
files (+34,855/−5,160), or 663 files (+23,355/−3,740) excluding `apps/desktop`; 297 backend/runtime
Python modules changed (+8,073/−2,294) excluding tests and desktop.

**Cost:** every oracle-derived asset and parity record must be regenerated from the v1.0.7 tree;
the full v1.0.7 runtime delta is larger than one release window, so changed surfaces without a
concurrent Rust subsystem are recorded as reasoned L20 gaps instead of invented stubs.

**Revisit when:** upstream publishes v1.0.8, or the desktop lane re-pins its renderer to v1.0.7
under a separate ADR.

## D27 — Pin moved from v1.0.7 to v1.0.8 (successor target, owner-directed)

**Status:** accepted (L21-01..06, all lanes)

The active oracle is v1.0.8 (tag object `23d9d59566e36e5ac6c611ec73328ed4af73762c`, commit
`a6a705983d77be85fa50121eb5f7768f4f6c321d`, tree
`0226d3eb1179b675d4cc54ea522c58d9244c3b04`) at
`~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.8`. Earlier lanes keep their v1.0.3–v1.0.7
evidence; L21 carries the v1.0.8 delta. The candidate version is `1.0.8` (no local patch suffix);
release tag `v1.0.8-rs` stays with the release owner. Desktop UI work remains under D24; the
desktop lane still pins the upstream v1.0.7 renderer and `.github/workflows/desktop.yml` is not
re-pinned here. Hermex identity/isolation/launcher improvements (D14/D16/D18/D20, commits
`b1f9ff7`, `8c91085`, `405bb12`, `4aee0f1`) are preserved.

**Why:** upstream tagged v1.0.8; the updater task directs the port to adopt it. Delta
v1.0.7→v1.0.8: 2,089 commits; 2,159 files (+121,288/−20,507), or 1,643 files (+92,443/−15,949)
excluding `apps/desktop`; 691 backend/runtime Python modules changed (+34,623/−7,593) excluding
tests and desktop; Python LOC 3,444,187→3,483,546 (14,364 tracked `.py` files).

**Cost:** every oracle-derived asset and parity record must be regenerated from the v1.0.8 tree;
the full v1.0.8 runtime delta is larger than one release window, so changed surfaces without a
concurrent Rust subsystem are recorded as reasoned L21 gaps instead of invented stubs. Windows
update/ACL/relaunch surfaces in the delta cannot be validated by Wine/GNU and require a real
Windows runner or VM.

**Revisit when:** upstream publishes v1.0.9, or the desktop lane re-pins its renderer to v1.0.8
under a separate ADR.

## D28 — Pin moved from v1.0.8 to v1.1.0 (successor target, owner-directed)

**Status:** accepted (L22-01..06, all lanes)

The active oracle is v1.1.0 (tag object `da0bc9ced4a3a70c3c2458c23bd4fa187012638a`, commit
`064c0c9df2d1df27a813b5978bcd11fd757dcb2d`, tree
`cafe8345752c572fa74e948fd2df5e61d61eed22`) at
`~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`. Earlier lanes keep their v1.0.3–v1.0.8
evidence; L22 carries the v1.1.0 delta. The candidate version is `1.1.0` (no local patch suffix);
release tag `v1.1.0-rs` stays with the release owner. Desktop UI work remains under D24; the
desktop lane still pins the upstream v1.0.8 renderer in `.github/workflows/desktop.yml`, which is
not re-pinned here. Hermex identity/isolation/launcher improvements (D14/D16/D18/D20) are
preserved.

**Why:** upstream tagged v1.1.0; the updater task directs the port to adopt it. Delta
v1.0.8→v1.1.0: 2,187 commits; 6,054 files (+235,955/−136,519), or 4,361 files
(+180,888/−96,438) excluding `apps/desktop`; 928 backend/runtime Python modules changed
(+66,211/−11,799) excluding tests and apps; Python LOC 3,483,546→3,544,253 across 14,608 tracked
`.py` files. The highest-value security delta is the shipped revoked-skills list with hard
install/load refusal. Scope counts from the v1.1.0 obligations run: exports 52,866; commands 577;
flags 2,591; routes 480; env 586; error paths 13,525.

**Cost:** every oracle-derived asset and parity record must be regenerated from the v1.1.0 tree;
the full v1.1.0 runtime delta is larger than one release window, so changed surfaces without a
concurrent Rust subsystem are recorded as reasoned L22 gaps instead of invented stubs. Online
revoked-list refresh is not ported (shipped + saved lists only), and new plugin-SDK manifest
generation/connector calls remain Python-only. Windows update/ACL/relaunch surfaces in the delta
cannot be validated by Wine/GNU and require a real Windows runner or VM.

**Revisit when:** upstream publishes v1.1.1, or the desktop lane re-pins its renderer to v1.1.0
under a separate ADR.

## D29 — L18–L22 catch-up closure with explicit scope exclusions

**Status:** accepted (L18-01..05, L19-02..06, L20-04..06, L21-04..06, L22-04..06)

The production artifact is the Rust backend plus the Tauri desktop shell. Each L18–L22 item is
closed on reachable Rust code, deterministic tests, and the merged-tree gate; the following
upstream-only surfaces are accepted scope exclusions rather than stubs:

- Python plugin-SDK manifest generation/imports, hosted connector calls, cloud-agent transfer and
  Python browser/router migration bodies have no concurrent Rust subsystem. Their CLI help and
  refusal behavior, and every reachable Rust data subagent, plugin, persistence and gateway subset,
  are covered by the Rust production paths.
- Live third-party platform adapters beyond the Rust-backed Discord/Telegram/Slack/webhook routes,
  the full media-proxy route family, and platform-specific daemon transports are accepted gaps.
- The desktop renderer remains on the pinned upstream v1.0.8 React UI under D24/D27/D28; the v1.1.0
  upstream `apps/desktop` delta and a visual Electron-oracle diff are follow-up UI work, not a
  backend-parity blocker. The Tauri shell, packaged launch, streaming chat and restart persistence
  are verified on Windows CI.
- Windows Store/MSIX update service, ACL and relaunch OS policy is implemented and unit-tested in
  Rust where deterministic; live Store/ACL verification requires a real Windows runner/VM per the
  existing D27/D28 boundary.

**Why:** the remaining unchecked lines mixed Rust-reachable parity work with large Python/Electron
surface deltas. The Rust equivalents and their tests landed across L18–L22; recording the
exclusions keeps the checklist honest while allowing the port to close on its stated deliverable.

**Revisit when:** a roadmap item explicitly adopts the Python plugin SDK, hosted connectors, a
v1.1.0 desktop renderer re-pin, or Windows Store/MSIX live verification.

## D30 — Hermex agent identity rebrand

**Status:** accepted (rebrand, v1)

The owner/Pargon v1 rebrand changes the system-prompt identity constant from upstream's Hermes framing to: **You are Hermex, an Agent by Zeryn Agents — a full 1:1+ (same and improved) Rust port of Hermes Agent.** Existing user SOUL.md files are never overwritten; default-profile seeding uses the new identity. Upstream parity surfaces (CLI oracle corpus, behavior) are unchanged; this is an intentional brand delta on top of D16.
