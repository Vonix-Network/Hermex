# Hermex GPUI Desktop — Performance Report

Measured on 2026-12-23 with the release binary `desktop/gpui/target/release/hermex-gpui`
(66 MB, built with `cargo build --release`, nightly `rustc 1.102.0-nightly (e25a27c33 2026-12-10)`).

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
| 1 | 579.5 ms | 518.9 ms |
| 2 | 526.0 ms | 522.2 ms |
| 3 | 529.0 ms | 524.4 ms |
| 4 | 515.7 ms | — |
| 5 | 527.3 ms | — |
| **Median** | **527.3 ms** | **522.2 ms** |
| **Min / Max** | 515.7 / 579.5 ms | 518.9 / 524.4 ms |

Backend-ready log lines from the same runs:

- Fixture: 81.9–102.1 ms (median ~87.5 ms) for seeding the fixture profile, binding the loopback web server, and starting the gateway.
- Real profile: 17.5–19.0 ms for binding the loopback web server and starting the gateway; window creation/render dominates the remaining ~500 ms.

**Budget:** `< 1 s` to interactive — met in every measured run (worst case 579.5 ms).

## Idle memory (20 s after launch, 1280x780)

| Profile | VmRSS | VmHWM | Threads | `ps` RSS |
| --- | ---: | ---: | ---: | ---: |
| Fixture (`--fixture --new-chat`) | 178,400 kB (~174.2 MiB) | 178,400 kB | 41 | 177,968 kB |
| Real profile (`--new-chat`, isolated `HERMEX_HOME`) | 175,472 kB (~171.4 MiB) | 175,472 kB | 41 | 174,788 kB |

Most of this footprint is the GPU/UI stack (Vulkan lavapipe software rasterizer + fonts + in-process Tokio runtimes for web, gateway, and the SSE client). It is not a bare-minimum measurement: the process includes the in-process Hermex web server and gateway.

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
