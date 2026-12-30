# rust-anything parity lane (`safe-load-rs`)

This directory preserves the recorded `rust-anything` lane for porting the hot
`hermes_yaml.py` `safe_load` function to Rust (`safe-load-rs/`), together with the final
evidence JSON. It is **not** a full-application acceptance proof: `rust-anything app
record/replay` and `obligations --check` remain the whole-app gates (see
`parity/README.md` and `PORT-CHECKLIST.md`).

- **Tool:** `rust-anything 6.0.0` workspace install (`00-version.log`; historical L0
  verification in `PORT-CHECKLIST.md` recorded 5.3.0).
- **Unit:** `hermes_yaml.py:safe_load` (162 Python lines) → `safe-load-rs/src/port.rs`
  (2,433 Rust lines), PyO3 bridge generated under `safe-load-rs/python/`.
- **Commands:** `rust-anything setup` / `doctor`; `rust-anything go -- <slow command>`
  (profiled `hermes tools list`); `rust-anything record/build/diff/shadow/gate` in
  `safe-load-rs`; `rust-anything gate ... --held-out-cases 50 --json`.

## Final results (2026-12-30, port `0716fcd0175f21c3`)

| Check | Result | Evidence |
| --- | --- | --- |
| Recorded diff | 299/299 passed, 0 failed, 0 missing | `22-diff-final.json` |
| Behavior replay | 299 recorded calls + canary replay (8 changed answers) passed | `24-gate-final.json` |
| Held-out / fuzz draw | 59 inputs (29 fresh + 30 boundary, seed `850686914`), 0 failed; seed run `24-gate-seed.json` 67 inputs (25 fresh + 42 boundary), 0 failed | `24-gate-final.json` |
| Gate checks | `fmt`, `clippy`, `cargo test`, `unsafe`, `lockfile`, `ported`, `literals`, `runtime`, API and behavior passed | `24-gate-final.json` |
| Gate verdict | **`passed: false`, only `failed: ["size"]`** (2,433 Rust lines vs 162 Python lines, 15.0x > 3x) | `24-gate-final.json` |

**Do not claim `rust-anything gate` passed.** The sole remaining failure is the `[size]`
check; a waiver is pending owner approval. Known limits recorded by the gate: 133 error
messages were not compared and 3 functions remain in Python. Earlier revisions
(`23-gate-final.json`, `24-gate-seed.json`, `15..21-*.json`) failed `held-out`/`clippy` on top
of `size`; those were fixed before the final `24-gate-final.json` run.

## Contents

- `15..24-*.json` — gate/diff evidence, including the final `22-diff-final.json`,
  `23-gate-final.json`, `24-gate-final.json` and `24-gate-seed.json`.
- `safe-load-rs/` — crate source (`Cargo.toml`, `Cargo.lock`, `src/`, `python/safe_load_rs/__init__.py`,
  `cases.jsonl`, `test-inputs.jsonl`, `recorded-from.json`, `rust-anything.json`, `TASK.md`,
  `build.rs`, `README.md`). Build outputs (`target/`, `*.pyd`), `.rust-anything/` state and
  `__pycache__/` are ignored by the crate `.gitignore`.
- Run logs (`00..14-*.log`) and `.meta` timing markers stay untracked (the repository
  `.gitignore` excludes `*.log`); rerun the commands above to reproduce them.
