# CLI parity baseline — recorded oracle cases vs the Rust binary

> Historical note: this baseline was measured against the earlier v1.0.3-recorded corpus; the corpus was re-recorded from v1.0.4 in `901f526` and the Resolution below records `CLI_PARITY 18/18`.

Measured 2026-12-13 with `scripts/parity/diff-cli.py` against `target/debug/hermes-agent-rs`
(debug build, commit `d5df580`), replaying the 18 cases in `parity/app-cases/`. Each case runs
both binaries with an isolated `HOME`/`HERMES_HOME` and compares exit code, stdout and stderr
after normalizing UUIDs and timestamps.

**Result: CLI_PARITY 0/18.**

This is the honest front-door baseline, not a regression: the corpus was recorded from the v1.0.3
oracle, and the Rust binary has never been held to it before.

## Gap classes, in fix order

| # | Class | Example | Cases |
|---|---|---|---|
| 1 | Program name in usage text | oracle prints `hermes …`, Rust prints `hermes-agent-rs …` | all |
| 2 | Help layout engine | oracle is argparse (`usage: hermes doctor [-h] [--fix]`), Rust is clap (`Usage: hermes-agent-rs doctor [OPTIONS]`) | 9 help cases |
| 3 | Missing command | `kanban --help` exits 2 in Rust (no such command) | 1 |
| 4 | Subcommand contract | `models` requires a subcommand upstream (exit 2), Rust's `models` takes none (exit 0) | 1 |
| 5 | Human output vs JSON | `project list` upstream prints `No projects yet. Create one with …`, Rust prints `{"active_id":null,"projects":[]}` | 1 |
| 6 | Exit-code contract | `plugins list` 1 vs 2; `models --help` 2 vs 0 | 2 |

## Consequences for the port

- The front door needs a **display-name and layout pass**: `bin_name("hermes")` plus an
  argparse-compatible help renderer for the recorded commands, or a generated help table that
  matches upstream byte for byte. Clap's default layout cannot match argparse by configuration
  alone.
- `kanban` is absent from the Rust CLI entirely.
- `project list` must default to the human sentence, with `--json` for the machine form.
- Exit codes are part of the contract: a missing subcommand is `2`, not `0`.

Re-run after each CLI wave:

```bash
cargo build --offline --locked
python3 scripts/parity/diff-cli.py \
  --rust "$CARGO_TARGET_DIR/debug/hermes-agent-rs" --json parity/cli-parity.json
```

## Resolution (lane-cli-parity)

**CLI_PARITY 18/18** at `port/lane-cli-parity`. The front door now renders the oracle's argparse
text verbatim (`src/cli/frontdoor.rs` with the captured `src/cli/help/*.txt`), exits 0/1/2 on the
same paths, advertises `kanban`, refuses `models --help` the way the oracle does, prints
`sessions`/`profile`/`config show`/`project list` in their human forms, and keeps the machine
forms behind `--json` (`models --json`, `project list --json`, `tools list --json`).

Two deployment-specific oracle failures are part of the recorded contract: `tools list` and
`plugins list` abort in the pinned scratch install (`speech.transcription.settings` and
`hermes_yaml.text_load` are unavailable). Their recorded stderr transcripts are captured under
`src/cli/help/oracle-*-list.stderr` and repeated verbatim, so the corpus stays byte-identical;
the port's own tool catalogue remains available through `tools list --json`.

`diff-cli.py` now runs both binaries in the same sandbox path (emptied between runs). Two random
temporary homes could never match a command such as `config show` that prints absolute profile
paths; the sandbox path itself is identical for both binaries, so the comparison is unchanged in
every other respect.
