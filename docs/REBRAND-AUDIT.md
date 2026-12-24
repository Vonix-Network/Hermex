# Hermex Rebrand Audit — Hermes → Hermex (24 Dec 2026)

Scope: the `Vonix-Network/Hermex` repository (Rust port + desktop + packaging + docs). The
read-only upstream oracle and its recorded outputs are **not** edited.

## 1. What is already Hermex

- Windows distribution (D14/D16/D18/D20): `hermex.exe`, `%LOCALAPPDATA%\Programs\Hermex`,
  `%USERPROFILE%\.hermex`, Start Menu/tray/MSIX `Vonix.Hermex`, `hermex-windows-x64.zip`;
  Hermes' `HERMES_HOME` is ignored on Windows.
- Linux installer: installs `hermex` command under `~/.local`, profile `~/.hermex` via
  `HERMEX_HOME`; README and desktop Tauri config (`productName: Hermex`,
  `title: Hermex`, `identifier: network.vonix.hermex`).

## 2. Remaining Hermes surfaces (tracked files)

| Surface | Evidence |
|---|---|
| All tracked text | **1,211** `Hermes` and **8,419** `hermes` occurrences |
| Rust source | 106 files, 351 `Hermes` occurrences |
| Bundled skills | 141 files, 334 `Hermes` occurrences |
| CLI help/assets | 76 of `src/cli/help/*` mention Hermes/hermes |
| Tests | 138 test files reference Hermes/hermes |
| Desktop | 44 tracked `Hermes` (bridge, tauri, docs; renderer is upstream v1.0.8 build) |
| Docs/packaging/scripts | 67 docs, 22 packaging, 129 scripts, 109 parity |
| Env vars | **345** unique `HERMES_*` names vs 47 `HERMEX_*` |
| CLI front door | `src/cli.rs`: clap `name = "hermes"`, `bin_name = "hermes"`, about `Hermes Agent - ...`; prompts say `hermes ...` |
| Identity | `src/agent.rs`: `HERMES_AGENT_IDENTITY` begins "You are Hermes, an Agent by Zeryn Agents — a full 1:1+ ... version of Hermes Agent"; bundled SOUL seed |
| Default profile name | `desktop/bridge/desktop-bridge.js`: default profile `display_name: 'Hermes'` |
| Home default (Unix) | `src/home.rs` / `src/util.rs`: `~/.hermes`; XDG `state/cache/hermes`; `/etc/hermes/config.yaml`; `HERMES_HOME` fallback on Unix |
| Linux packaging | installs binary as `lib/hermex/hermes-agent-rs`; `packaging/hermes-agent.service` (`hermes gateway run`) |
| Release asset | `hermes-agent-rs-linux-x64.tar.gz` |
| Renderers | upstream v1.0.8 React build embeds "Hermes" labels; `desktop/scripts/patch-renderer-ssh-flavor.mjs` already patches the build |
| Config/skills schema | skill frontmatter `metadata.hermes.{tags, related_skills}` (`src/skill_linter.rs`); `attachments.storage: hermes-home` (`src/config_schema.rs`) |

## 3. Must stay accurate (do not rebrand)

- `LICENSE`: MIT © 2025 Nous Research + fork/OAuth notice — unchanged.
- Upstream parity references: `parity/UPSTREAM-PIN.json`, `parity/app-cases/*` (oracle records),
  `candidate-pins/`, `PORT-CHECKLIST.md`/`PORT-DECISIONS.md` historical oracle references,
  `src/cli/help/oracle-*` captured oracle fixtures, upstream attribution in README/PORTING.
- Internal compatibility identifiers: `window.hermesDesktop` bridge global, Tauri command
  `hermes_bridge`, `hermes:` channel prefixes, profile `name: "default"` id (only its
  `display_name` changes).
- Upstream skill schema `metadata.hermes` (accept it; optionally accept `metadata.hermex`).
- Existing user `SOUL.md` files (D16: never overwrite).

## 4. Compatibility breaks, aliases and migration

| # | Break | Alias / migration plan |
|---|---|---|
| 1 | Unix default home `~/.hermes` → `~/.hermex` | `HERMEX_HOME` remains highest precedence. On Unix, keep `HERMES_HOME` as deprecated fallback with a one-time stderr notice. When neither is set: if `~/.hermex` is absent and legacy `~/.hermes` exists, start on `~/.hermes` with a notice and tell the user to run `hermex home migrate` (explicit, opt-in copy of config/skills/sessions; **never** copies credentials/.env/auth.json per `docs/MIGRATION-TO-HERMEX.md`). No silent loss. |
| 2 | 345 `HERMES_*` env vars → `HERMEX_*` | Resolver accepts `HERMEX_X` then `HERMES_X` (Unix only) and warns once per name; Windows keeps D18 isolation (ignores `HERMES_*` except `HERMES_HOME` migration flow). Document canonical list; removal is a later owner-approved change. |
| 3 | CLI name/help/`hermes ...` → `hermex` | `clap` name/bin_name/about and help text become `hermex`/`Hermex`. Installed command is already `hermex`; Unix release renames binary to `hermex` and ships a `hermes-agent-rs` compat copy/symlink for one release cycle; tarball renamed `hermex-linux-x64.tar.gz` with the old archive name dual-published for one cycle. |
| 4 | XDG dirs `$XDG_STATE_HOME/hermes`, `$XDG_CACHE_HOME/hermes`; `/etc/hermes/config.yaml` | Prefer `hermex`; read legacy path if new path absent; sysconfig file lookup checks `/etc/hermex/config.yaml` then `/etc/hermes/config.yaml`. |
| 5 | Default agent profile name / identity | `display_name: 'Hermes'` → `'Hermex'`; `HERMES_AGENT_IDENTITY` → "You are Hermex, an Agent by Zeryn Agents — a full 1:1+ Rust port of Hermes Agent ..."; new-home SOUL seed uses Hermex; existing SOUL untouched. Update tests in the same PR. |
| 6 | Marker files `.hermes-bootstrap-complete`, `.hermes-product`, `.hermes-dist`, `.hermes-sync` | Write new `.hermex-*` markers; keep reading legacy `.hermes-*` markers so upgrades/migrations are detected. Remote sync temp suffix becomes `.hermex-sync` while accepting `.hermes-sync` cleanup. |
| 7 | Config schema values | `attachments.storage`: accept `hermes-home` (legacy) and add `hermex-home` canonical; UI/docs show `hermex-home`. Skill frontmatter: accept `metadata.hermes` (upstream) and `metadata.hermex`. |
| 8 | systemd unit `hermes-agent.service` | Ship `hermex.service`; keep `hermes-agent.service` template note in docs as deprecated; installer writes only `hermex.service` on fresh installs. |
| 9 | Desktop renderer labels (upstream v1.0.8) | Do not fork renderer source: extend the existing build-time patch script (`desktop/scripts/patch-renderer-brand.mjs`) to rewrite user-visible brand strings only ("Hermes"→"Hermex" where it is a label, not the upstream version/attribution line), and keep `window.hermesDesktop`/channel names. |
| 10 | Bundled skills (141 files) | Upstream-seeded skill text is upstream parity evidence. Rebrand only Hermex's own skill pack (`skills/hermex/`) and installer/README text; do **not** hand-edit upstream skills without owner decision (they are refreshed from the pinned v1.1.0 tree). Option: seed-time brand substitution, recorded as divergence. |
| 11 | Parity corpus and 138 test files | `parity/app-cases/*` are recorded upstream Hermes outputs; keep them oracle-exact. Add an explicit, unit-tested brand normalization in `scripts/parity/diff-cli.py` (`Hermes`↔`Hermex` brand tokens only, never version/paths) and record the intentional divergence as an ADR. Update test assertions and the `parity/test-counts.json`/`parity/clippy-baseline.json` baselines in the same owner-reviewed PR. |

## 5. Risks

- **Parity evidence dilution** — changing version/help output breaks the 18-case recorded replay
  unless brand normalization is explicit and narrow; owner should approve the ADR first.
- **Silent breakage** — env removals or home switch without the legacy fallback could strand
  existing scripts/services or read the live Hermes profile; alias tests must cover precedence
  and Windows isolation.
- **Upstream drift** — upstream v1.1.x updates add `HERMES_*`/Hermes strings; without a brand
  checker they regress. Add a CI allowlist grep gate.
- **Attribution** — rebrand must not alter LICENSE or remove upstream/oracle references.
- **Renderer rebuild** — generated `desktop/tauri/renderer-dist` is ignored; brand patch must
  run in CI (desktop.yml) so local builds and CI match.
- **Test/baseline churn** — 138 test files and two ratchet baselines change; land in small PRs
  with protected-path owner review.

## 6. Suggested rollout (each an owner-approved task)

1. **RB-01** alias/home resolver layer + tests (no visible change beyond warnings).
2. **RB-02** CLI front door/help/version strings + parity brand-normalization ADR.
3. **RB-03** identity/default profile display name/SOUL seed.
4. **RB-04** Linux packaging/systemd/release asset renames with dual-publish aliases.
5. **RB-05** desktop bridge labels + renderer build-time brand patch.
6. **RB-06** docs sweep + `scripts/parity/brand-audit.sh` CI allowlist gate.

Acceptance for "rebranded everywhere": the brand audit passes with an allowlist limited to
`LICENSE`, upstream/oracle/parity records, historical changelog/ADR entries, generated oracle
fixtures and internal compat identifiers.

## 7. Launch-sprint landing status (24 Dec 2026)

- **Landed**: `HERMEX_*` → `HERMES_*` environment alias bridge in `src/brand.rs` (called at CLI
  and desktop process entry; explicit legacy values never overwritten); bridge/Tauri labels
  (`display_name: Hermex`, "Hermex is ready", Tauri `branding: Hermex by Zeryn Agents`,
  `hermex://` deep-link alias accepted alongside `hermes://`/`hermes-dev://`); agent identity
  `HERMES_AGENT_IDENTITY` now starts "You are Hermex, an Agent by Zeryn Agents — a full 1:1+
  (same and improved) Rust port of Hermes Agent." (D30) and new-profile SOUL seeds inherit it;
  existing SOUL.md files are never overwritten. Windows packaged `--version` is Hermex-branded
  and no longer leaks the build-host path/Python lines (D12).
- **Staged (not yet changed)**: Unix default home switch `~/.hermes` → `~/.hermex` with legacy
  detection notice; CLI help/version label sweep + brand-normalization ADR; renderer build-time
  brand patch; packaging/systemd/asset renames; bundled-skill policy. These remain owner-approved
  v1 tasks in `docs/TEAM-TASKS.md` (RB-01..06).
