# Rust Anything `size` gate — waiver request (owner decision pending)

Status: `rust-anything gate` = `passed: false`, failing **only** the `size` criterion.
The builder does **not** self-waive; this document is the formal request for the owner's decision.

## What the gate says (evidence)

- Gate record: `parity/rust-anything/24-gate-final.json`
  (`2026-12-30T08:27:17Z`, replay `efd4babb7d954c607a795cac70e7070cc04a080375fef8d256119f791bca28d7`,
  port `0716fcd0175f21c3`, verifier `9355cb87972789505e9166678af44ebfc3cfd449be1d11d791744cb26bfcb145`).
- `passed: false`, `failed: ["size"]` — every behavioral criterion passes:
  - recorded behavior: **299/299 calls, 0 changed**;
  - canary replay: **8/8 changed-answer cases, 0 mismatch**;
  - fresh inputs: **59 explored, 0 mismatch**;
  - held-out: **29 fresh + 30 boundary, 0 fail**; fuzz/exhaustive corpora 0 mismatches;
  - clippy/fmt/tests/unsafe/lockfile/ported/panics/runtime/side-effects/literals/coverage/api/canary/build all pass.
- Rests on (gate-disclosed limitations): **133 error messages not compared**; **3 functions kept in the original**.
- Unit: `parity/rust-anything/safe-load-rs/src/port.rs` (ports upstream `hermes_yaml.py` behavior).
  The frozen `Cargo.toml` has **no YAML crate**.

## Why the port exceeds the envelope

Upstream implements the behavior on top of a YAML library; Hermex ships this unit with zero new
dependencies (the frozen manifest carries no YAML crate), so the parsing/normalization logic is
hand-implemented in Rust. The ~2,433 lines (vs the 536-line envelope) reflect that
dependency-free choice, not missing work — all behavioral criteria pass.

## Options for the owner

1. **Approve the `[[size]]` waiver** — the gate then passes with the recorded exception; the
   behavioral evidence above stands unchanged.
2. **Keep it as a documented exception** — the gate stays `passed: false` on `size` only and the
   lane is recorded as "closed except size (waiver declined)".
3. **Shrink the unit** — add a YAML crate or refactor toward the 536-line envelope; this re-opens
   verification churn and adds a dependency for no behavioral gain.

## Ask

Reply with option 1, 2, or 3. Until the decision, the lane record stays:
verification complete except `size`; gate NOT passed; waiver NOT self-granted.
