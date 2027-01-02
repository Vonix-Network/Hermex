# Upstream Hermes 1.1.2 → 1.1.3 source delta (and what Hermex ported)

Recorded 2027-01-02 from the **actual upstream source**, not release notes: a partial
clone of `https://github.com/NousResearch/hermes-agent.git` with both tags fetched
(`--filter=blob:none --no-checkout`, `git fetch --depth 1500 origin tag v1.1.2 tag v1.1.3`),
then `git diff v1.1.2^{} v1.1.3^{}` and per-path numstat/diffs.

## 1. Tags, ancestry, size

| | v1.1.2 | v1.1.3 |
|---|---|---|
| tag object | `e143806669d1f8ae13c5d965afc4959afe017f7a` | `bf04ff279dd92c4920dbb9c09d852a5d7196c833` |
| commit | `d8778557d325ba4ad5c7da02ec9717c7e7b72e66` (2026-12-27) | `2973acaba88a1580343b65a9811748f0c3e14840f` (2027-01-01) |
| release | v1.1.2 (patch rollup, 343 PRs since v1.1.1) | v1.1.3 (patch rollup, 1,691 PRs) |

- `git diff v1.1.2^{} v1.1.3^{}` = **8,577 files changed, +579,095 / −110,029**
  (matches the v1.1.3 release body's measurement at `2973acab88a1`).
- Ancestry nuance: the v1.1.2 tag is **not** an ancestor of v1.1.3; their merge-base is
  v1.1.1 (`4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`). `git rev-list v1.1.2..v1.1.3` = 6,435
  commits; `git rev-list v1.1.3..v1.1.2` = 153 commits (release-branch-only commits).
  The v1.1.3 release body reports 6,212 non-merge commits / 1,691 merged PRs.
- Hermex's pinned oracle is still **v1.1.1** (`4f19896848cf`, `parity/UPSTREAM-PIN.json`), so
  the 1.1.2→1.1.3 window is only part of the upstream drift (v1.1.1→v1.1.2 is another 1,139
  commits / 2,583 files, +144,361/−38,416).

### Diff by area (git numstat, v1.1.2 → v1.1.3)

| Area | Files | Insertions | Deletions |
|---|---:|---:|---:|
| `apps/` (desktop + docs app + shared) | 3,434 | 244,045 | 25,579 |
| `tests/` | 2,327 | 201,187 | 43,182 |
| `agent/` | 365 | 37,647 | 20,224 |
| `hermes_cli/` | 474 | 26,000 | 4,012 |
| `gateway/` | 250 | 11,774 | 2,697 |
| `tools/` | 129 | 9,453 | 2,480 |
| `scripts/` | 84 | 8,000 | 449 |
| `ui-tui/` | 134 | 6,291 | 718 |
| `agent-catalog/` (new) | 106 | 4,496 | 0 |
| `plugins/` | 104 | 3,948 | 3,471 |
| `plugin-catalog/` | 311 | 3,800 | 1,040 |
| `persistence/` | 75 | 2,684 | 1,494 |
| `tui_gateway/` | 73 | 2,488 | 661 |
| `speech/` | 36 | 2,130 | 330 |
| `approval/` | 32 | 1,796 | 243 |
| `web/` | 53 | 1,599 | 526 |
| `pm/` | 33 | 1,451 | 243 |
| `cron/` | 27 | 1,089 | 196 |
| `terminal_backends/` | 23 | 1,081 | 173 |
| `browser/` | 11 | 810 | 95 |
| `skills/` | 99 | 509 | 151 |

## 2. User-visible updates (release highlights) verified in source

The v1.1.3 release body lists five highlights plus "also in the window". Each was checked
against the diff:

1. **Marketplace "Agents" tab (13 ready-made agents)** — new `agent-catalog/` tree
   (`agent-catalog/bundled/*` with 13 agents: competitor-watch, daily-newspaper,
   decision-coach, design-critic, game-development-studio, inbox-manager, meeting-recap,
   pr-supervisor, qa-walker, refund-tracker, research-desk, study-coach, x-pulse), new
   `hermes_cli/agent_catalog.py` (940 lines), new `hermes_cli/marketplace/` package
   (`lifecycle.py` 885, `install.py` 817, `ownership.py` 548, `dependencies.py` 486,
   `updates.py` 284, `setup.py` 276, `recall.py` 140), new `hermes_cli/agent_validate.py`
   (631), `hermes_cli/agent_files.py` (618), new `profile setup`/`profile validate`
   subcommands, `.github/workflows/agent-catalog-ci.yml`.
2. **TinyASR on-device speech-to-text default** — new `speech/transcription/tinyasr.py`
   (360) + `tinyasr_models.py` (93; 40 model packs, revision `0b8ad96c…`), new
   `speech/transcription/languages.py`, `stt.local.model` default `base` → `tinyasr`,
   migrations v67/v69, `hermes tools post-setup` key `local_stt`; OpenAI `whisper-1` etc.
   marked retiring (2027-02-26, successor `gpt-transcribe`).
3. **Routine by typing what/when** — desktop routine flows under
   `apps/desktop/src/app/routines/*` (routine-ask, routine-sheet, routine-schedule,
   routine-model, routine-runs, routine-machines, dismissal), new `cron/routine_offer.py`,
   `gateway/session_cron_fork.py` (288), cron scheduler prompt/inbox changes
   (`cron/scheduler_prompt.py`, `cron/inbox.py`, `cron/occurrences.py`).
4. **Library (favorites, collections, saved searches)** — new
   `hermes_cli/library_items_cache.py` (70) + `hermes_cli/web_routers/library_items.py` (91),
   `persistence/` item-store changes, desktop Library UI
   (`apps/desktop/src/app/library/*`, `api/library-items.ts`, 61 files changed).
5. **In-app Browser popups/tabs** — `apps/desktop` browser surface changes and
   `browser/` + `tools/browser_use_cli.py`/`browser_use_shot.py` changes (old
   `tools/browser_use_page.py` removed, 571 lines).

Also in the window (source-verified):
- **Hermes Mail** — new CLI subcommand `hermes_cli/subcommands/mail.py` (36) + new
  `hermes_cli/mail_ui.py` (493) + new `tools/hermes_mail_native.py` (187, human UI only, not an
  LLM tool) calling `POST /api/v1/hermes-mail/control` on Nous Portal with the user's Nous
  OAuth bearer; new desktop Mail page (`apps/desktop/src/app/mail/*`, store `mail.ts`);
  `/mail` in CLI/TUI.
- **Dictation** — composer dictation strip/transcript (`apps/desktop/src/app/chat/composer/
  portal/portal-dictation-*.tsx`, `use-surface-dictation.ts`, `land-dictation.ts`).
- **Inbox routines** — new desktop `apps/desktop/src/app/inbox/*` (unread filter, archive,
  mark-all-read) + cron inbox support.
- **Per-chat model chooser** — desktop chat model switch (`model_switch_mark.py`,
  `hermes_cli/model_switch_providers.py`, desktop chat controls).
- **Math in terminal / preview** — new `agent/latex_macros.py`, desktop
  `preview-math.tsx`, `remark-math-strict.ts`, `tests/hermes_cli/test_cli_math_unicode.py`.
- **macOS partial updates** — `apps/desktop/electron/updater/app-installer*.ts`,
  `appimage*.ts`, `managed-ssh-update.ts`.
- **Faster plugin installs** — `hermes_cli/plugins_cmd.py` (+232/−44), `plugin_host.py`
  (+133/−18), `plugin_host_child.py` (+176/−39).
- **Voice notes after whisper-1 shutdown** — `speech/transcription/settings.py` retiring-model
  list/successor, OpenAI language-list models, `speech/` 36 files.

## 3. Backend CLI / config changes in the source diff

`hermes_cli/subcommands/` changes (all 13 files in the diff):

- **new `mail` family** (`mail.py`): `mail status`, `mail claim [USERNAME]`,
  `mail calendar [--rotate]` (registered in `_registry.py`). New family count upstream: 65.
- `gateway.py`: `gateway restart --when-idle` (not available on Windows).
- `profile.py`: new `profile setup <PROFILE>` (review/retry Marketplace agent plugins) and
  `profile validate <PATH> [--catalog-entry FILE] [--json]` (agent-package admission checks).
- `sessions.py`: `--min-cost` / `--max-cost` removed (now argparse errors naming the removal).
- `hooks.py` / `insights.py` / `migrate.py` / `slack.py` / `tools.py`: help/copy updates
  (`tools post-setup` key `local_stt`; slack manifest caps at Slack's 25 slash commands).
- `cli.py`: `-t ""` / empty toolsets is an explicit "no tools" pick (was silently the default);
  `/yolo [on|off|true|false]` argument parsing; `HERMES_TURN_LINEAGE` worktree cwd claim;
  paste-reference expansion in plugin slash commands.

Config defaults (`hermes_cli/config_defaults.py`) + migrations (`config_migrations.py`):

- `_config_version` 61 → **69**; new steps 60–69:
  - 60: reset persisted LSP defaults (`enabled` true→false, `install_strategy` auto→manual);
  - 61: drop saved `voice.gpt_live.model: gpt-live-1.1`;
  - 62: drop saved `tts.gemini.model: gemini-2.5-flash-preview-tts` (retires 2027-01-30);
  - 63: paste collapse limits 5→50 lines (both keys), 2,000→10,000 chars;
  - 64: drop saved `compression.hygiene_hard_message_limit: 400` when compression is on;
  - 65: upgrade an unedited previous default `SOUL.md` with the reporting paragraph;
  - 66/68: record core-era Raft/SimpleX/SMS/IRC platform use (left-core ledger);
  - 67: drop seeded `stt.local.model: base` (TinyASR default);
  - 69: drop seeded Nous STT selection (`stt.provider: nous` / `use_gateway`).
- New defaults: `session_search.allow_cross_profile: true`, `agent.codex_websocket: true`,
  `browser.chromium_sandbox: auto`, `dashboard.hsts: false`, `tts.gemini.model:
  gemini-3.8-flash-tts` (+ `style: ''`), `stt.local.model: tinyasr`; removed
  `agent.empty_response_guard.cost_threshold_usd`; `display.show_cost` removed.
- `hermes_cli/default_soul.py`: default SOUL gains a reporting paragraph; `UpgradeDefaultSoul`
  effect in migration 65.

## 4. What Hermex ported in this change (on top of `e356d30`)

| Upstream 1.1.3 update | Hermex change | Verification |
|---|---|---|
| `hermes mail` CLI family (65th family) | new `src/mail.rs` (Portal `POST /api/v1/hermes-mail/control` client with Nous bearer from `TOOL_GATEWAY_USER_TOKEN` / `HERMEX_NOUS_ACCESS_TOKEN` / `NOUS_ACCESS_TOKEN` / `auth.json` `providers.nous` or `credential_pool.nous`; Portal base from `HERMES_PORTAL_BASE_URL` / `NOUS_PORTAL_BASE_URL` / `HERMEX_PORTAL_BASE_URL` / stored `portal_base_url` / default `https://portal.nousresearch.com`); `mail status`, `mail claim [USERNAME]`, `mail calendar [--rotate]`, interactive menu; turn-lineage + TTY refusals; `src/cli/help/mail.txt`; wired in `FAMILIES`/`COMMANDS`; harness `mail status` check | new `tests/mail_cli.rs` 5/5 (live loopback fake Portal: status view, bearer header, calendar two-call flow, no-token sign-in message, 401 expired message, help); `cli_families` 9/9; `cli_remaining` 11/11 |
| config defaults + migrations 60–69 | `CONFIG_VERSION` 59→**69**; `MIGRATION_VERSIONS` + `LEGACY_KEY_STEPS` updated; steps 60–64, 67, 69 implemented in `src/config.rs`; 65 `UpgradeDefaultSoul` effect in `src/config_migrations.rs`; 66/68 advance the stamp (no left-core ledger in Hermex); defaults updated (paste 50/50/10000, LSP false/manual, tts.gemini 3.8 + style, session_search.allow_cross_profile, agent.codex_websocket, browser.chromium_sandbox, dashboard.hsts, empty_response_guard cost threshold removed) | `config_semantics` 12/12, `config_v104` 14/14, lib 230/230, `cli` 25/25, `profiles` 14/14 |
| `/yolo [on\|off]` | REPL `/yolo` accepts on/off/true/false/1/0/yes/no; unknown value prints `usage: /yolo [on|off] (got …)` | existing REPL/unit coverage + compiled |
| `-t ""` explicit empty toolset pick | `HERMEX_TOOLSETS=""` now retains zero tools instead of falling back to the profile default | `tools`/`cli` tests + live prompt capture |
| Mail / delta docs | this file; CHANGELOG/PORT_STATUS/MINIMAX-TASKLIST/FULL-REVIEW-AUDIT updated | docs |

## 5. Applies to Hermex but NOT ported yet (recorded, not silently dropped)

| Update | Source size | Why not in this pass / boundary |
|---|---|---|
| TinyASR STT engine (default local model) | `speech/transcription/tinyasr.py` 360 + `tinyasr_models.py` 93 + `languages.py`; requires `hermes-asr` binary/model downloads (~35 MB packs) | Hermex's `/api/audio/transcribe` currently answers "No speech-to-text provider is configured" (web_audio.rs); `stt.local.model` default kept `base` so nothing claims TinyASR before the engine exists. Migration 67 drops the seeded `base` key but the default still resolves to `base`. |
| Marketplace Agents + `profile setup`/`validate` | `agent-catalog/` (106 files, 4,496 lines), `agent_catalog.py` 940, `marketplace/` 7 modules (3,466 lines), `agent_validate.py` 631 | Hermex's `web_market.rs` is the separate Hermex Market; new agent-package lifecycle/admission checks not ported. `profile setup`/`profile validate` remain unrecognized subcommands. |
| Library (favorites/collections/saved searches) | new web router 91 + cache 70 + persistence item store + desktop 61 files | No library store/routes in Hermex yet. |
| Inbox routines (unread filter/archive), routine-from-text | desktop `inbox/*` + `routines/*`, `cron/routine_offer.py`, `gateway/session_cron_fork.py` 288 | Desktop/frontend + gateway surfaces; Hermex renderer stays pinned upstream v1.1.1. |
| Desktop Mail page, dictation, per-chat model chooser, math preview, macOS partial updates, in-app browser tabs | `apps/desktop` 3,434 files / 244k insertions | Desktop frontend is the pinned upstream v1.1.1 React renderer + Hermex overlay; upgrading it is a separate renderer lane. |
| Faster plugin installs | `plugins_cmd.py` +232, `plugin_host*.py` +309 | Hermex `plugins.rs` has its own install lifecycle; upstream optimization not ported. |
| `gateway restart --when-idle` | 3 lines in `subcommands/gateway.py` | Hermex's `gateway` clap command is the foundation server (`--bind --control-socket --readiness`); the upstream `gateway run/start/restart/status` subcommands are still an unwired parser gap (`docs/FRONTEND-RUNTIME.md`), so there is no `gateway restart` to extend. |
| `sessions --min-cost/--max-cost` removal error | `subcommands/sessions.py` | Hermex `sessions` never exposed those flags; nothing to remove. |
| `session_search.allow_cross_profile` behavior | default key added; tool behavior | `src/tools/session_search.rs` still searches only the active profile store; the key is mirrored for config parity. |
| `agent.codex_websocket`, `browser.chromium_sandbox`, `dashboard.hsts` runtime behavior | defaults mirrored | Code paths are not implemented in Hermex yet; keys are inert config defaults. |
| Bundled skills refresh | `skills/` 99 files (+509/−151) | Hermex ships its own curated `skills/` tree; no wholesale sync performed. |
| Plugin catalog refresh | `plugin-catalog/` 311 files (+3,800/−1,040) | Hermex's catalog is its own embedded/curated list. |
| SOUL default reporting paragraph | `default_soul.py` + migration 65 effect | Migration 65 upgrades an unedited **upstream-default** SOUL.md (`You are Hermes Agent, built by Nous Research…`); Hermex's own seeded SOUL identity is `You are Hermex, an Agent by Zeryn Agents…` and is unchanged pending the owner identity decision. |

## 6. Final-gate target question (1.1.2 vs 1.1.3)

Facts: Hermex `v1.1.2-p4-rs` is pinned to upstream **v1.1.1** (`4f19896848cf`); the desktop
renderer is the pinned v1.1.1 React UI; the current final gate (`docs/FULL-REVIEW-AUDIT.md`)
is for the 1.1.2 line. Upstream v1.1.3 is a 6,212-commit / 8,577-file rollup that also
replaces much of the desktop UI (3,434 files under `apps/`).

Recommendation (for the owner via Venix): **keep the current final 1.1.2 gate on the 1.1.2
line (pinned upstream v1.1.1), with the 1.1.3 updates above ported/noted; treat 1.1.3 as the
next port cycle (pin + renderer upgrade + Marketplace/TinyASR/Library lanes), not a silent
retarget of this gate.** If the owner wants the final target to be 1.1.3, the pin
(`parity/UPSTREAM-PIN.json`), version/tag line, renderer pin and the unported rows in §5
become gate scope; nothing was retargeted or tagged here.
