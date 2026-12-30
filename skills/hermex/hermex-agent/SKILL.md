---
name: hermex-agent
description: "Use, configure, extend, and improve Hermex (Zeryn Agents 1:1+ Rust port of Hermes Agent): CLI, tools, memory, skills, profiles, desktop, gateway, plugins, and self-upgrade."
version: 1.2.0
author: Zeryn Agents (Hermex)
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [hermex, hermes, zeryn, setup, configuration, tools, toolsets, skills, memory, profiles, sessions, desktop, gateway, plugins, self-upgrade]
    homepage: https://github.com/Vonix-Network/Hermex
    related_skills: [hermes-agent, hermes-plugin-build, hermes-plugin-to-rust, hermex-self-upgrade]
---

# Hermex Agent

Hermex is the Zeryn Agents **1:1+ Rust port of Hermes Agent**. It preserves the upstream Hermes
Agent v1.1.1 default agent behavior, default skills, setup, memory, skills, and tool training, then
adds Hermex identity, Hermex distribution packaging, and a self-upgrade loop. The upstream
`hermes-agent` skill is bundled verbatim for upstream Hermes behavior; this skill is the hub for
Hermex itself and where it differs.

**Use the live CLI as ground truth:** `hermex --help` (or `hermes --help`), `hermex <command>
--help`, `hermex doctor`, and `hermex status`. For upstream behavior details, load
`hermex-agent` references below or the bundled `hermes-agent` skill and its references. Do not
claim a Hermex capability is absent without checking `--help`, the repository code, and the
focused tests.

## What is identical to Hermes

- The default agent profile behavior: `SOUL.md` identity slot, memory blocks (`MEMORY.md` and
  `USER.md`), skills index, tool guidance, and output rules are assembled into the system prompt
  and sent to the provider on every turn.
- The upstream Hermes v1.1.1 bundled skills tree (categories such as `apple/`,
  `autonomous-ai-agents/`, `creative/`, `devops/`, `email/`, `media/`, `note-taking/`,
  `productivity/`, `research/`, `social-media/`, `software-development/`, and `web/`) is shipped
  as the base training set. Hermex-specific additions live in `skills/hermex/`; extras never
  remove the base.
- The production tool surface for ordinary sessions: files, terminal/process, web, browser,
  memory, skills, cron, delegation, kanban, project, session search, A2A, media, connectors,
  desktop bridge, and MCP/plugin contributions, subject to toolset selection and install state.
- Setup/config concepts, profile isolation, session durability, provider routing, and the
  upstream CLI command families.

## Hermex-specific behavior

- **Identity:** Hermex identifies as "Hermex, an Agent by Zeryn Agents" (profile `SOUL.md` wins
  when present; otherwise `HERMES_AGENT_IDENTITY` is used). Never overwrite an existing
  user-authored `SOUL.md`.
- **Training to build upon itself:** save proven reusable procedures as skills with
  `skill_manage`, keep durable facts and lessons in memory, and improve Hermex's own tools,
  skills, setup, and workflows when evidence proves a better path. Use `hermex-self-upgrade` for
  an upstream Hermes catch-up or a new `v<ver>-rs` release.
- **Hermex profile root:** `HERMEX_HOME` wins; otherwise `%USERPROFILE%\.hermex` on Windows and
  `~/.hermex` on Unix (isolated from a normal Hermes install). Named profiles live under
  `profiles/<name>/`.
- **Hermex distribution:** single binary `hermex.exe` (crate `hermes-agent-rs`), Windows install
  under `%LOCALAPPDATA%\Programs\Hermex`, bundled `LICENSE` and `THIRD-PARTY-NOTICES.md`, updater
  with rollback and self-verification, and the Hermex Tauri desktop shell.

## Quick start

```bash
# Interactive chat / one-shot (production tools are enabled by default)
hermex
hermex chat -q "What can you do?"
hermex chat -q "Summarize this repo" --in .

# Setup, model, diagnostics, updates
hermex setup
hermex model
hermex doctor
hermex status
hermex update --check
hermex update --yes

# Surfaces
hermex desktop
hermex webapp
hermex dashboard
hermex gateway --bind 127.0.0.1:0 --control-socket ...
```

## Key paths (profile layout)

| Path | Purpose |
|---|---|
| `~/.hermex/config.yaml` | Main config (settings, not secrets); named profiles under `profiles/<name>/config.yaml` |
| `~/.hermex/.env` | API keys and secrets only (`HERMEX_HOME` overrides the root) |
| `~/.hermex/SOUL.md` | Persona/identity block; seeded once when missing and never overwritten |
| `~/.hermex/memories/MEMORY.md` | Agent notes/facts; entries separated by a line containing `§` |
| `~/.hermex/memories/USER.md` | User profile facts; same entry format |
| `~/.hermex/skills/` | Bundled + user/agent skills; each `SKILL.md` has frontmatter (`name`, `description`, `platforms`) |
| `~/.hermex/state.db` | Durable sessions, messages, usage, cron and related state |
| `~/.hermex/auth.json` | Provider credentials/OAuth token state (never commit) |
| `~/.hermex/logs/` | Update and diagnostic logs |

On Windows the default root is `%USERPROFILE%\.hermex`; the installed app path is
`%LOCALAPPDATA%\Programs\Hermex\hermex.exe`. Profile commands (`profile show/use/create/export/
import/rename/describe/alias/install/update/info/purge-identity/migrate-identity`) manage isolated
profiles without touching user data unless explicitly requested.

## Session prompt, memory, skills, and tools

- The system prompt is built fresh on every provider turn in this order: **identity** (profile
  `SOUL.md` or Hermex default), **skills index** + **memory** (`MEMORY.md`/`USER.md`), project
  context, **tool guidance**, and **output rules**.
- Memory blocks are character-budgeted (`agent.memory_char_limit`, default 2,200; user profile
  1,375). Oldest whole entries are dropped to fit; entries are never split. Use the `memory`
  tool or `hermex memory` commands to add/list/search/remove entries.
- The skills index is generated from `<profile>/skills/**/SKILL.md` frontmatter. It is shown only
  when the skills tools (`skills_list`, `skill_view`, `skill_manage`) are available. Use
  `skills_list`, `skill_view(name, file_path)` for linked references/templates/scripts, and
  `skill_manage` to create/patch skills; `skills.write_approval` can stage writes for
  `/skills pending|diff|approve|reject`.
- Production tools are available by default in CLI `chat`/REPL and in ordinary desktop gateway
  sessions. `--toolsets`/`-t` filters CLI tools; hidden `--no-tools` opts a CLI turn out of the
  tool loop; explicit gateway capability sessions (`clarify`, `code_execution`) keep a
  least-privilege surface. Progressive tool search (`tools.tool_search`) may expose
  `tool_search`/`tool_describe`/`tool_call` bridges for deferred tools.
- Tool calls are bounded by rounds, call counts, per-call timeouts, result caps, cancellation, and
  approval/write gates. Never fabricate tool output; report a blocker if a tool fails.

## CLI families (orientation)

Hermex ships the upstream family surface in one binary: `chat`, `serve`, `gateway`, `dashboard`,
`webapp`, `desktop`, `profile`, `sessions`, `config`, `model`/`models`, `auth`/`login`/`logout`,
`tools`, `skills`, `memory`, `cron`, `mcp`, `plugins`, `bundles`, `kanban`, `project`, `worktree`,
`checkpoints`, `backup`/`import`, `update`/`upgrade`, `doctor`, `status`, `usage`, `logs`,
`monitoring`, `insights`, `journey` (`learning`/`memory-graph`), `curator`, `moa`, `security`,
`vault`, `egress`, `proxy`, `send`, `slack`, `whatsapp`/`whatsapp-cloud`, `pairing`, `peer`,
`machines`, `browser`, `computer-use`, `codex-runtime`, `acp`, `a2a`, `hooks`, `approvals`,
`skin`, `pets`, `tips`, `verify`, `uninstall`, `debug`, `completion`, `version`, and more.

Some commands replay upstream failure/oracle behavior intentionally (for example `plugins list`
without `--json`, or `secrets list` removed upstream). Large or platform-specific families have
focused help pages and fail-closed boundaries; read `references/cli-reference.md` and run `--help`
before assuming behavior.

## Plugins, MCP, and Hermex extensions

Hermex ships the native plugin runtime (`src/plugins.rs`, `src/provider/plugin.rs`): manifest
validation (`plugin.yaml`/`plugin.yml`), in-process contribution registration (tools, hooks,
middleware, system-prompt sections, providers, locales, platforms, auxiliary tasks), hosted
Python plugin child processes over JSON-RPC, provider plugins, lifecycle install/update/remove
with recovery, and containment audit. Upstream Python plugin seams map to Rust owners via
`hermes-plugin-to-rust`; authoring and validating in Hermex uses `hermes-plugin-build`. MCP servers
are a default production feature: `mcp_servers.<name>` entries are enabled unless `enabled: false`/
`disabled: true`, connect over stdio or Streamable HTTP, register `mcp__<server>__<tool>` tools in
the default CLI/desktop/gateway runtime, and appear as `mcp-<server>` rows in
`GET /api/tools/toolsets` (toggle via `PUT /api/tools/toolsets/mcp-<name>` or
`PUT /api/mcp/servers/<name>/enabled`). All configured toolsets, installed plugin toolsets (for
example `secure_input`), and MCP servers are listed/toggled by the configurator; toggling a builtin
toolset persists `platform_toolsets.cli` and `agent.disabled_toolsets` is subtracted last. Portable
bundles work through `hermex bundles`; plugin tools and skills extend the same agent without
changing the base prompt contract. Ported plugins carry detailed descriptions and original-source
references (`plugins/README.md`, `plugins/secure-input/README.md`).

## Desktop, gateway, and remote

The Windows desktop app is a single Tauri v2 executable embedding the upstream React renderer +
Hermex overlay, the REST API (`WebServer`), and the WebSocket/JSON-RPC gateway. Desktop sessions
create through the gateway and run provider turns with the same profile system prompt and
production tool runtime. The dashboard (`hermex dashboard`) is the local REST/HTML admin surface;
`webapp` serves the Desktop workspace in a browser. Remote machines/SSH and user-device execution
use the Machines/remote bridge with explicit isolation; never disturb another running Hermex
profile/process while testing.

## Self-improvement and release loop

1. **Improve skills/memory:** write durable facts to memory and reusable procedures to skills; keep
   trigger conditions and verification steps concrete.
2. **Extend Hermex:** implement/verify in the Rust source, add focused tests, update
   `CHANGELOG.md`; for upstream catch-up follow `hermex-self-upgrade` (fresh oracle pin, delta
   measurement, checklist/ADR, gates, version bump, tag `v<ver>-rs`, CI assets).
3. **Verify:** run focused Rust tests, `scripts/parity/gate.sh`/`verify-all.sh`/`docs-check.sh`
   where applicable, and the agent E2E harness
   (`scripts/harness/agent_e2e.py` and `scripts/harness/desktop_e2e.mjs`) for changed runtime or
   desktop surfaces.
4. **Compliance:** never bundle public third-party CLI OAuth client IDs; Codex/xAI/MiniMax OAuth
   require operator-supplied client IDs (API-key paths remain supported). See
   `docs/COMPLIANCE.md` and `LICENSE`/`THIRD-PARTY-NOTICES.md`.

## References (load with `skill_view`)

| Reference | Use it for |
|---|---|
| `references/cli-reference.md` | Commands, flags, profiles, chat/tool defaults, updates, diagnostics, and release/support commands |
| `references/tools-and-runtime.md` | Production tool catalog, tool search, approvals/write gates, memory/skills tool behavior, and runtime limits |
| `references/profiles-memory-skills.md` | Profile layout, SOUL, memory format/budgets, skills authoring/indexing/provenance, sessions and migration |
| `references/desktop-gateway-and-release.md` | Tauri desktop, gateway provider turns, web surfaces, remote/SSH, update/rollback, tags, compliance, and harnesses |

For the base upstream Hermes hub, also load `hermes-agent` (`skill_view(name='hermes-agent')`) and
its `references/` files. Hermex-specific port/plugin authoring lives in `hermes-plugin-to-rust`,
`hermes-plugin-build`, and `hermex-self-upgrade`.
