# Parity harness (recorded oracle behavior)

Everything here is produced from the pinned upstream v1.0.3 oracle, not written by hand.

## What is recorded

`app-cases/` — 18 CLI cases recorded with `rust-anything app record` from
`python -m hermes_cli.main` at upstream commit `0d1146454c1f98757ec420f14ab480c29dc8367e`.
Replaying them against the oracle itself passes **18/18**, which is the sanity check that the
corpus describes the oracle and not a copy of it.

Commands covered: `--version`, `--help`, `tools list`, `tools --help`, `sessions list`,
`profile list`, `config show`, `config --help`, `mcp --help`, `plugins list`, `project list`,
`doctor --help`, `gateway --help`, `cron --help`, `skills --help`, `memory --help`,
`models --help`, `kanban --help`.

Deliberately excluded: anything that starts a daemon (`gateway`, `dashboard`, `webapp`,
`desktop`, `photon`, `update`) or writes to the profile home (bare `hermes`, `setup`). Those need
server-mode recording or a seeded profile fixture, and are tracked as separate checklist items.

## Reproduce

The oracle runs from a scratch copy of the pinned tree (the snapshot itself stays pristine) with
an isolated `HOME`/`HERMES_HOME`, so no case can touch the operator's real profile:

```bash
S=~/.hermes/profiles/murphy/cache/scratch/hermes-oracle-v103
# $S/src is a copy of the pinned v1.0.3 tree; $S/bin/hermes-oracle is the entry wrapper
rust-anything app record "$S/harness" --no-traps --timeout 60 \
  --normalize timestamps --normalize uuids --name hermes \
  -- env HOME="$S/home" HERMES_HOME="$S/home/.hermes" "$S/bin/hermes-oracle"
rust-anything app replay "$S/harness"
```

`app-cases/rust-anything.json` stores the absolute `run` vector used for the recording, so a
fresh host must re-record (or rewrite that vector) before replaying.

## Recorded inventory referenced by the checklist

| File | Content |
|---|---|
| `OBLIGATIONS.summary.json` | `rust-anything obligations` summary over the pinned tree |
| `inventory/{command,flag,route,env}.json` | merged obligation families (540 / 2,418 / 461 / 562) |
| `inventory/index.json` | counts, completeness, source run id |
| `CLI-COVERAGE.md` | 11 of 64 upstream subcommand families have a Rust front-door command |

Regenerate with `scripts/parity/fetch-obligations.py --summary parity/OBLIGATIONS.summary.json`
and `scripts/parity/cli-coverage.py --write`.
