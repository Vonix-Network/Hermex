# Oracle screenshots — provenance

All PNGs in this directory are **real renders of the Hermes Desktop v1.1.0 webapp
renderer** (the oracle), captured headlessly in Chrome 156 at a 1280×780 viewport,
device scale factor 1, from the upstream release snapshot. They are the visual
reference for `desktop/gpui`.

## Source

- Upstream snapshot (read-only): `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`
- Renderer bundle commit reported by `/api/health`: `064c0c9df2d1df27a813b5978bcd11fd757dcb2d`
  (version `1.1.0`, displayVersion `1.1.0`)
- Product: Hermes Desktop v1.1.0, portal shell (`hermes.desktop.agentShell.v1 = true`),
  skin `portal` (`hermes-desktop-theme-v2 = portal`), theme `dark` or `light`
  (`hermes-desktop-mode-v1`).

The v1.1.0 shipping renderer uses the **global nav rail + Chats sidebar** layout
(not the older icon-only rail shown in the docs' `redesign-*.png`, which predates
commits `61c7946f94` / `dfeafb775e` / `23d28e8ce3`). The docs images remain useful
for detail styling (settings, composer, transcript), but this directory is the
oracle of record.

## Capture environment

- Gateway: `hermes-oracle webapp --no-open --skip-build --port 9131` with
  `HOME=/tmp/hor HERMES_HOME=/tmp/hor` (isolated profile), headless Chrome 156,
  `--headless=new --hide-scrollbars --force-device-scale-factor=1 --password-store=basic`.
- Overlay suppression: `/tmp/hor/config.yaml` `onboarding.run: false`, and
  `/tmp/hor/ui-preferences.json` carrying all six `hermes.desktop.guidance.v1` marks
  (`firstTimeSplash: seen`, `renameSplash: not_applicable`, `starterIdeas: hidden`,
  `usageStatsOffer: cleared`, `checkIn: dismissed`, `developerViewOffer: declined`),
  plus `hermes-desktop-theme-v2: portal` and `hermes-desktop-mode-v1: dark|light`.
- Seeded profile: 4 GUI sessions via `persistence_assembly.open_persistence` +
  `SessionRepository.create/set_title/set_pinned` + `MessageRepository.append`:
  - pinned: `Q4 launch plan for Portal` (16d), `Weekly investor update draft` (17d),
    `Hiring loop: staff designer` (19d)
  - recent: `Outline the 3 key milestones for the Q4 desktop workspace launch.`
    (`s-q4-launch`, one user turn + one assistant markdown turn with a numbered list,
    bold leads, inline code, and an arrow).
  The seeding procedure matches the gateway's own persistence stack; no UI or
  renderer code was modified.

## Files

| File | Route | Theme | Viewport | Notes |
|---|---|---|---|---|
| `landing-dark-1280x780.png` | `#/` | dark | 1280×780 | Landing / new-chat with seeded sidebar |
| `landing-light-1280x780.png` | `#/` | light | 1280×780 | Landing / new-chat, light theme |
| `conversation-dark-1280x780.png` | `#/s-q4-launch` | dark | 1280×780 | User bubble + assistant numbered list |
| `conversation-light-1280x780.png` | `#/s-q4-launch` | light | 1280×780 | Same transcript, light theme |
| `settings-dark-1280x780.png` | `#/settings` | dark | 1280×780 | Settings root page |
| `model-picker-dark-1280x780.png` | `#/` + model pill click | dark | 1280×780 | Model picker overlay open |

`dom/*.html` are the saved DOM snapshots of the same renders (useful for copying
class tokens, labels, and ordering without re-capturing).

## Reproduction

Scripts (scratch, outside repo): `oracle-scripts/{oracle-shot.sh,shot.mjs,seed_chats.py}`
under `/home/vibegonex/.hermes/profiles/murphy/cache/scratch/hermex-gpui/`.
`oracle-shot.sh` mints a one-use launch ticket on port 9131 and `shot.mjs` drives
Chrome over CDP (env: `POST_EVAL`, `POST_WAIT`, `SAVE_DOM`).

Hash navigation after launch is done via `POST_EVAL` (`window.location.hash = '#/s-q4-launch'`),
since the launch URL's fragment carries the ticket. The model picker is opened by
dispatching a synthetic `pointerdown`/`mousedown`/`pointerup`/`mouseup`/`click`
sequence on `[data-testid="model-pill"]`.
