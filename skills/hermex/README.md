# Hermex skill pack

Guidance pack for Hermes by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent, implemented in Rust in this repository (`hermes-agent-rs`; Windows distribution **Hermex**).

## Contents

| Path | Purpose | Load when |
|---|---|---|
| `hermex-agent/SKILL.md` | Hub: identity, binary/profile layout, Windows Hermex install/tray/task/MSIX, dashboard `127.0.0.1:9120`, CLI families, bundled skills. | You need orientation on this Rust port or where a command/profile/dashboard lives. |
| `hermes-plugin-to-rust/SKILL.md` | Upstream Python plugin/skill-tooling seams → Rust owners; 1:1+ conversion workflow (`plugin.json` → `src/plugins.rs` / `src/provider/plugin.rs`), parity gaps, focused tests. | You are porting an upstream plugin or skill-tooling behavior into Rust. |
| `hermes-plugin-build/SKILL.md` | Author and validate a plugin in the Rust port: `plugin.yaml`, in-process contributions, hosted plugin process, provider plugins, lifecycle, containment audit. | You are building, reviewing, or validating a Rust-port plugin or manifest. |
| `hermex-self-upgrade/SKILL.md` | Upstream catch-up loop: watch upstream tags, fresh oracle checkout, diff/measure, `L1x` checklist + ADR pin, re-pin corpus/obligations, file-owned delta lanes, gate/verify-all/docs-check, version bump, tag `v<ver>-rs`, CI assets. | You are catching up to a new upstream Hermes tag or cutting a `v<ver>-rs` release. |

This README is an index, not a skill: it has no frontmatter and no top-level `SKILL.md`. Each subdirectory is a standalone skill whose `SKILL.md` carries valid frontmatter (`name`, `description`, `version`, `author`, `license`, `platforms`).

## Load order

1. Read `hermex-agent/SKILL.md` for port scope, binary/profile layout and sibling links.
2. Building or validating a plugin: `hermes-plugin-build/SKILL.md`.
3. Porting upstream behavior: `hermes-plugin-to-rust/SKILL.md` first, then `hermes-plugin-build/SKILL.md` when implementing/verifying.
4. Upstream catch-up or release: `hermex-self-upgrade/SKILL.md`.

## Provenance and license

- Identity framing: D16 in `PORT-DECISIONS.md` — Hermes is an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent.
- Derived from the upstream Hermes Agent v1.1.1 skill `skills/autonomous-ai-agents/hermes-agent/SKILL.md` (MIT), adapted to the Rust runtime and Zeryn Agents identity; the pinned oracle is recorded in `parity/UPSTREAM-PIN.json`.
- License: MIT. Local pack skills are `version: 1.1.0`, `author: Zeryn Agents (Hermex)`.
- Ported plugins keep detailed descriptions and original-source references: see `plugins/README.md`, `plugins/secure-input/README.md`, and the "Original and references" table in `hermes-plugin-to-rust/SKILL.md`.
- Windows naming/profiles follow D14 (`hermex.exe`, `.hermex`, `Programs\Hermex`, `HermexGateway`, `Vonix.Hermex`, `hermex-windows-x64.zip`).
