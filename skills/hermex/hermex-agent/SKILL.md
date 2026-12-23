---
name: hermex-agent
description: "Hub for Hermes by Zeryn Agents (Hermex): CLI, profiles, dashboard, bundled skills and the 1:1+ Rust port."
version: 1.1.0
author: Zeryn Agents (Hermex)
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [hermex, hermex-agent, zeryn, hermes, profiles, cli, dashboard, skills, packaging]
    related_skills: [hermes-plugin-to-rust, hermes-plugin-build, hermex-self-upgrade]
---

# Hermex Agent (Hermes by Zeryn Agents)

Hermes is an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent. This repository is the Rust implementation (`hermes-agent-rs`); the Windows distribution is branded **Hermex** (`hermes` + `Vonix` + `Rust`). Machine-facing CLI help/version text stays byte-identical to the pinned upstream oracle (D1/D12); identity and distribution branding are tracked in `PORT-DECISIONS.md` (D14/D16).

This skill is the hub for the Hermex pack. Load the sibling skill that matches the job:

| Skill | Load when |
|---|---|
| `hermes-plugin-to-rust` | Porting an upstream Python Hermes plugin or skill-tooling seam into the Rust runtime. |
| `hermes-plugin-build` | Authoring, validating or testing a plugin in the Rust port (`plugin.yaml`, contributions, host process, lifecycle). |
| `hermex-self-upgrade` | Catching up to a new upstream Hermes tag and cutting the next `v<ver>-rs` release. |

## Binary and profiles

- Crate/binary name: `hermes-agent-rs`. Shipped Windows binary: `hermex.exe` inside `hermex-windows-x64.zip`.
- Profile root: `HERMES_HOME` when set; otherwise `~/.hermes` on unix and `%USERPROFILE%\.hermex` on Windows (isolated from a normal Hermes install). Named profiles live under `profiles/<name>/`.
- Profile files: `config.yaml`, `.env`, `auth.json`, `state.db`, `SOUL.md`, `sessions/`, `skills/`, `memories/`. `home.ensure()` seeds bundled skills and writes the default Zeryn Agents `SOUL.md` only when the file is missing — user-authored SOULs are never overwritten.
- System prompt: identity comes from the profile `SOUL.md` (falling back to `HERMES_AGENT_IDENTITY`), followed by memory blocks, skills index, project context, tool guidance and output rules.

## Windows / Hermex packaging

- Install directory: `%LOCALAPPDATA%\Programs\Hermex`; installed executable `hermex.exe` (previous binary kept as `hermex.exe.prev`).
- Installer: `packaging/windows/install.ps1` (per-user, no admin) copies the binary, `hermex-tray.ps1`, `start-hermex.cmd`, `uninstall.ps1`, adds the install dir to user `PATH`, creates `%USERPROFILE%\.hermex` and restricts its ACL with `icacls`.
- Tray: `hermex-tray.ps1` (WinForms `NotifyIcon`) — Open Dashboard, Start/Stop Gateway, Edit Config, Exit.
- Autostart: Scheduled Task `HermexGateway` (`hermex.exe gateway run` at logon, `-Autostart`) and Startup shortcut `HermexTray.lnk` (`-Tray`).
- MSIX: `packaging/windows/AppxManifest.xml`, identity `Vonix.Hermex`, full-trust desktop bridge. Native Win32 tray/window, named-pipe gateway transport, ConPTY and real Windows-host verification remain open L14-04 items.
- Stage the distribution with `scripts/windows-build.sh` → `dist/windows/hermex-windows-x64/` and `dist/windows/hermex-windows-x64.zip`.

## Dashboard

- Built-in server-rendered dashboard listens on `127.0.0.1:9120` (config `webapp.port`, override with `HERMES_DASHBOARD_PORT`). The tray and Start Menu shortcut open `http://127.0.0.1:9120`.
- The dashboard is read-only HTML (one inline stylesheet, no external assets).

## CLI families

`hermes`/`hermex` exposes one binary with family commands including: `chat`, `gateway`, `dashboard`, `webapp`, `webhook`, `sessions`, `config`, `skills`, `plugins`, `cron`, `memory`, `mcp`, `model`, `auth`, `login`/`logout`, `tools`, `cron`, `kanban`, `profile`, `project`, `secrets`, `security`, `vault`, `backup`, `update`, `doctor`, `status`, `usage`, `insights`, `logs`, `monitoring`, `machines`, `pairing`, `peer`, `moa`, `skin`, `desktop`, `browser`, `computer-use`, `codex-runtime`, `whatsapp`, `slack`, `acp`, `curator`, `bundles`, `hooks`, `worktree`, `verify`, `version`. Some commands replay recorded upstream behavior where upstream itself fails (e.g. `plugins list`, `tools list` without `--json`); see `PORT-DECISIONS.md` D5.

## Bundled skills

- `skills/` ships the upstream v1.0.5 skill tree (categories such as `apple/`, `autonomous-ai-agents/`, `creative/`, `productivity/`, `research/`, `software-development/`, `web/`) plus this `skills/hermex/` pack.
- Profile seeding (`ProfileHome::ensure` → `bundled_skills::seed_profile_skills`) copies missing bundles into `<home>/skills/` and preserves user edits (tracked by `.bundled_manifest`). `HERMEX_BUNDLED_SKILLS` overrides the bundled tree; `<exe_dir>/skills` wins.
- Skill index in the system prompt comes from `<home>/skills/**/SKILL.md` frontmatter (`name`, `description`, `platforms`).

## Verification

Focused tests for skills/identity:

```bash
scripts/parity/cargo-slot.sh -- cargo test --offline --locked \
  --test identity_zeryn --test skills_bundle --test skills_v105
```

Full acceptance gate for engine changes: `scripts/parity/gate.sh` and `scripts/parity/verify-all.sh`; docs/parity records: `scripts/parity/docs-check.sh`.
