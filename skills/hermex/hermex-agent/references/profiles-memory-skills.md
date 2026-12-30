# Hermex profiles, memory, and skills

## Profiles and paths

- `ProfileHome` resolves `HERMEX_HOME` first (or legacy `HERMES_HOME` only on Unix when Hermex
  home is not set), else `%USERPROFILE%\.hermex` on Windows / `~/.hermex` on Unix.
- Named profiles live under `<root>/profiles/<name>/`; the default profile is the root itself.
  The sticky active profile is tracked by the CLI's profile commands.
- A profile directory holds `config.yaml`, `.env`, `auth.json`, `state.db`, `SOUL.md`,
  `skills/`, `memories/`, `sessions/`, `cron/`, `logs/`, and tool/plugin data. Secrets (`auth.json`,
  `.env`, OAuth tokens/cookies) are never copied by profile export/import; recreate them through
  provider login/API-key flows.
- `home.ensure()` creates private directories, seeds missing bundled skills, and writes a default
  `SOUL.md` only if none exists. It never overwrites user-authored `SOUL.md` or user-edited skills.

## SOUL.md (identity)

- `SOUL.md` is the first system-prompt section (persona/identity). It is read as UTF-8 (optional
  BOM) and trimmed; a missing/blank/unreadable file falls back to `HERMES_AGENT_IDENTITY`
  ("Hermex, an Agent by Zeryn Agents…").
- The default Hermex identity keeps the upstream Hermes behavior contract (direct answers,
  concise reporting, no filler, earned depth) while identifying as Hermex and encouraging
  self-improvement through skills/memory.
- Existing profiles keep their `SOUL.md`; users may customize it at any time. Because the prompt
  is rebuilt each turn, edits take effect without restarting Hermex.

## Built-in memory

- Files: `<profile>/memories/MEMORY.md` (agent notes/facts) and `USER.md` (user profile). Missing
  files are empty blocks and never errors.
- Format: entries separated by a line containing `§` (`\n§\n` delimiter). Blank entries and exact
  duplicates are dropped. Character budgets default to 2,200 (`MEMORY.md`) and 1,375 (`USER.md`);
  oldest whole entries are dropped to fit, never split.
- Prompt rendering: a bordered block titled `MEMORY (your personal notes)` / `USER PROFILE (who
  the user is)` with percentage and character counts.
- Tools/commands: `memory` tool (`target`, `action` add/replace/remove/search) and `hermex
  memory` CLI; `/memory` manages pending write approvals when `memory.write_approval` is on.
- Persist durable facts/preferences/lessons; do not store secrets (secret-like content is
  rejected before disk by the tool path).

## Skills store and index

- Location: `<profile>/skills/**/SKILL.md` plus optional support dirs `references/*.md`,
  `templates/`, `scripts/`, `assets/`. The skills index scans frontmatter `name`, `description`,
  `platforms`, and category path; platform gating hides unsupported skills.
- Seeding: `ProfileHome::ensure` syncs the bundled skills tree (next to the executable or
  `HERMEX_BUNDLED_SKILLS`) into `<profile>/skills/`, preserving user edits via the sync manifest
  and `.bundled_manifest`/provenance. Hermex ships the upstream Hermes v1.1.1 base skill tree
  **and** the extra `skills/hermex/` pack (Hermex hub, plugin authoring/porting, self-upgrade).
- `skill_view` returns `SKILL.md` plus a `linked_files` map; call again with `file_path` to read
  a reference/template/script. `skills_list` supports category filtering. `skill_manage` supports
  atomic batches of create/patch/write_file/remove_file/delete with secret checks and bounded
  content; `skills.write_approval` stages writes under `pending/skills/` for `/skills` review.
- Skills are the self-improvement mechanism: after solving a reusable problem, create or patch
  a skill with clear trigger conditions, steps, and verification. Keep the hub concise and put
  details in `references/` so progressive disclosure works.

## Sessions and durability

- Sessions live in `<profile>/state.db` (SQLite, WAL where available). Rows store messages,
  tool-call pairs, usage, and session metadata; recovery/repair commands protect damaged stores.
- CLI `sessions list|export|import|repair|...`, gateway `session.create/resume/info/history/
  mutate/interrupt/branch/...`, and `hermex resume` use the same durable store. Foreign-session
  import (`sessions import --from claude|codex`) merges roles and records provenance; system rows
  are not stored as transcript messages because the prompt is rebuilt from the current profile.
- `session.store` owner checks prevent cross-profile reads/writes; profile rename/delete migrates
  or purges session/routing identity with retryable commands.

## Provider/config/credentials

- Config precedence: explicit CLI overrides > profile config > profile `.env`/process env >
  stored auth/credential pool. API keys stay in `.env` or `auth.json`, never in `config.yaml`.
- OAuth tokens are stored per provider; runtime refreshes expiring tokens where configured
  (Codex, xAI, MiniMax; own client IDs required). Profile `.env` can hold `HERMEX_*_CLIENT_ID`
  values and custom provider keys.
- `auth.json` contains provider credentials; redact/never echo secrets in prompts, logs, or
  session exports. Use `hermex auth status`/`doctor` for safe diagnostics.

## Authoring checklist for a Hermex skill

1. Put `SKILL.md` under `<profile>/skills/<category>/<name>/` (or create with `skill_manage`).
2. Include frontmatter `name`, `description`, `version`, `author`, `license`, `platforms`; keep
   the description short and trigger-oriented (it appears in the system-prompt index).
3. Put deep material in `references/` (Markdown) and use `skill_view(name, file_path)`.
4. State exact commands/tools, preconditions, safety boundaries, and how to verify.
5. Test with `hermex skills list` / `skill_view` and focused Rust tests (`skills_bundle`,
   `identity_zeryn`, `skills_v105`) plus the E2E harness when the prompt/tool behavior changes.
