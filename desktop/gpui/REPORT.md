# Hermex GPUI Desktop — Performance Report

Measured on 2026-12-24 with the release binary `desktop/gpui/target/release/hermex-gpui`
(70.1 MB, built with `cargo build --release`, nightly `rustc 1.102.0-nightly (e25a27c33 2026-12-10)`).
This is after the portal redesign (bundled fonts + artwork/noise tiles added to the binary).

## Host and method

- Host: Linux 7.0.11, x86_64, 4 CPU cores, 15 GB RAM, no hardware Vulkan display in the test harness.
- Display: `Xvfb :95 -screen 0 1280x780x24`, `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json` (lavapipe software Vulkan), `HERMEX_GPUI_FIXED_NOW=1767225600`.
- Fixture run: `--fixture --new-chat --mode light` (isolated temporary profile, seeded config/sessions, scripted streaming provider).
- Real-profile run: `--new-chat --mode light` with a fresh isolated `HERMEX_HOME` (the production backend path: web server + gateway + `DesktopApi`, no fixture provider or seeded profile).
- **Startup metric:** wall-clock from spawning the process to `xdotool search --sync --onlyvisible --name '^Hermex$'` returning the mapped top-level window (the GPUI event loop has created and shown the interactive window; backend readiness is logged separately by the process).
- **Idle RAM metric:** `VmRSS` / `VmHWM` / `Threads` from `/proc/<pid>/status` 20 s after launch, with no interaction and no chat turn running.

## Startup (time to visible interactive window)

| Run | Fixture profile | Real profile (non-fixture) |
| --- | ---: | ---: |
| 1 | 510 ms | 506 ms |
| 2 | 519 ms | 514 ms |
| 3 | 518 ms | 512 ms |
| 4 | 512 ms | — |
| **Median** | **515.0 ms** | **512.0 ms** |
| **Min / Max** | 510 / 519 ms | 506 / 514 ms |

Backend-ready log lines from the same runs:

- Fixture: 76.3–82.2 ms (median ~80.0 ms) for seeding the fixture profile, binding the loopback web server, and starting the gateway.
- Real profile: 5.0–22.2 ms (typical 18–22 ms) for binding the loopback web server and starting the gateway; window creation/render dominates the remaining ~500 ms.

**Budget:** `< 1 s` to interactive — met in every measured run (worst case 519 ms).

## Idle memory (20 s after launch, 1280x780)

| Profile | VmRSS | VmHWM | Threads | `ps` RSS |
| --- | ---: | ---: | ---: | ---: |
| Fixture (`--fixture --new-chat`) | 185,088 kB (~180.8 MiB) | 185,088 kB | 41 | 184,460 kB |
| Real profile (`--new-chat`, isolated `HERMEX_HOME`, run 1) | 198,824 kB (~194.2 MiB) | 198,824 kB | 41 | 198,292 kB |
| Real profile (`--new-chat`, isolated `HERMEX_HOME`, run 2) | 197,700 kB (~193.1 MiB) | 197,700 kB | 41 | 197,056 kB |

Most of this footprint is the GPU/UI stack (Vulkan lavapipe software rasterizer + bundled fonts/artwork/noise tiles + in-process Tokio runtimes for web, gateway, and the SSE client). It is not a bare-minimum measurement: the process includes the in-process Hermex web server and gateway. Fixture RSS rose ~6.6 MiB vs the pre-redesign build (174.2 MiB) from the bundled font and texture assets; the real-profile runs are slightly higher because a brand-new profile is initialised at launch.

## Reproduce

```bash
cd desktop/gpui
cargo build --release
# startup fixture (repeat runs as above)
Xvfb :95 -screen 0 1280x780x24 &
DISPLAY=:95 VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
  HERMEX_GPUI_FIXED_NOW=1767225600 ./target/release/hermex-gpui --fixture --new-chat --mode light &
# time until the window is visible:
DISPLAY=:95 xdotool search --sync --onlyvisible --name '^Hermex$'
# idle memory:
sleep 20; grep -E '^(VmRSS|VmHWM|Threads):' /proc/<pid>/status
```

## Limits of these numbers

- Xvfb + lavapipe is a software renderer; real GPU presentation and hardware-accelerated startup may differ.
- Startup ends at window mapping/visibility, not a GPU frame-time trace. The window was confirmed interactive separately (clicks, typing, `Ctrl+A`, Save/Reload, attachment upload, and Enter-to-send were exercised live under Xvfb).
- Non-fixture memory was measured on a fresh isolated `HERMEX_HOME` with no loaded session history; a profile with large sessions will use more memory.
- macOS and Windows binaries are built by CI, but GUI startup/memory numbers here are Linux-only. Windows custom-titlebar drag, `window_decorations`, and Win32/FFI paths still need a real Windows VM/runner check per `AGENTS.md`.
