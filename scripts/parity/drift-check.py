#!/usr/bin/env python3
"""Record and check the pinned upstream snapshot (`parity/UPSTREAM-PIN.json`).

The pin is the local snapshot's git commit and tree hash, read with `git rev-parse` and **no
network fetch**. `--check` fails when the snapshot's HEAD/tree differs from the recorded pin, when
the snapshot is dirty, or when `PORT-CHECKLIST.md` quotes a different commit/tree.

Usage:
  scripts/parity/drift-check.py --write
  scripts/parity/drift-check.py --check

Exit: 0 match, 1 drift, 2 missing input.
"""
from __future__ import annotations

import argparse
import datetime
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib

SCHEMA = "hermes-port/upstream-pin@1"


def measure(measured: dict, pin: dict) -> list[str]:
    out = []
    if measured["tag_commit"] != measured["commit"]:
        out.append(
            f"HEAD {measured['commit']} is not tag {measured['tag']} ({measured['tag_commit']})"
        )
    if not measured["clean"]:
        out.append(f"snapshot is dirty ({len(measured['dirty_entries'])} entries)")
    if pin.get("commit") != measured["commit"]:
        out.append(f"pin commit {pin.get('commit')} != snapshot {measured['commit']}")
    if pin.get("tree") != measured["tree"]:
        out.append(f"pin tree {pin.get('tree')} != snapshot {measured['tree']}")
    checklist = measured["checklist"]
    if checklist["commit"] != measured["commit"]:
        out.append(
            f"PORT-CHECKLIST.md commit {checklist['commit'] or '(missing)'} != snapshot {measured['commit']}"
        )
    if checklist["tree"] != measured["tree"]:
        out.append(
            f"PORT-CHECKLIST.md tree {checklist['tree'] or '(missing)'} != snapshot {measured['tree']}"
        )
    return out


def main() -> int:
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--write", action="store_true")
    group.add_argument("--check", action="store_true")
    parser.add_argument("--upstream", type=Path, default=lib.DEFAULT_UPSTREAM)
    parser.add_argument("--pin", type=Path, default=lib.PIN_PATH)
    parser.add_argument("--checklist", type=Path, default=lib.REPO / "PORT-CHECKLIST.md")
    args = parser.parse_args()
    write = args.write or not args.check
    upstream = args.upstream.resolve()

    if not (upstream / ".git").exists() and not (upstream / "HEAD").exists():
        print(f"DRIFT_FAIL not a git snapshot: {upstream}", file=sys.stderr)
        return 2

    measured = lib.gather_upstream_pin(upstream, args.checklist)
    if write:
        failures = lib.pin_problems(measured, {"commit": measured["commit"], "tree": measured["tree"]})
        # The tag and cleanliness checks still apply when recording; checklist mismatches are
        # written for the audit to report, not silently blessed.
        if failures:
            print("DRIFT_WRITE_REFUSED\n  " + "\n  ".join(failures), file=sys.stderr)
            return 1
        pin = {
            "schema": SCHEMA,
            "tag": measured["tag"],
            "commit": measured["commit"],
            "tree": measured["tree"],
            "source": str(upstream),
            "recorded_at": datetime.datetime.now(datetime.timezone.utc)
            .replace(microsecond=0)
            .isoformat(),
            "offline": True,
            "method": "git rev-parse HEAD / HEAD^{tree} and tracked worktree status on the local snapshot; no fetch",
            "untracked_checked": False,
            "tracked_python_files": measured["tracked_python_files"],
            "checklist": measured["checklist"],
        }
        lib.write_if_changed(args.pin, json.dumps(pin, indent=1) + "\n")
        print(
            f"DRIFT_PIN_WRITTEN {args.pin} commit={pin['commit']} tree={pin['tree']} "
            f"python_files={pin['tracked_python_files']}"
        )
        return 0

    if not args.pin.is_file():
        print(f"DRIFT_FAIL pin missing: {args.pin}; run drift-check.py --write", file=sys.stderr)
        return 2
    pin = json.loads(args.pin.read_text(encoding="utf-8"))
    failures = lib.pin_problems(measured, pin)
    if failures:
        print("DRIFT_FAIL\n  " + "\n  ".join(failures), file=sys.stderr)
        return 1
    print(
        f"DRIFT_OK tag={pin['tag']} commit={pin['commit']} tree={pin['tree']} "
        f"clean=true python_files={pin.get('tracked_python_files')}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
