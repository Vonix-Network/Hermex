#!/usr/bin/env python3
"""Recount PORT-CHECKLIST.md checkboxes per lane and print/refresh the progress table.

Usage:
  scripts/parity/checklist-count.sh [path-to-PORT-CHECKLIST.md] [--write]

Without --write it prints the table. With --write it replaces the table between the
"## Progress" heading and the next "---" line, so the document can never drift from
its own checkboxes.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

LANE_RE = re.compile(r"^## (L\d+) [—-] (.*)$")
DONE_RE = re.compile(r"^- \[x\]")
TODO_RE = re.compile(r"^- \[ \]")


def count(path: Path) -> tuple[list[tuple[str, str, int, int]], int, int]:
    rows: list[tuple[str, str, int, int]] = []
    lane = None
    scope = ""
    total = done = 0
    for line in path.read_text(encoding="utf-8").splitlines():
        m = LANE_RE.match(line)
        if m:
            if lane:
                rows.append((lane, scope, total, done))
            lane, scope, total, done = m.group(1), m.group(2).strip(), 0, 0
            continue
        if lane is None:
            continue
        if DONE_RE.match(line):
            total += 1
            done += 1
        elif TODO_RE.match(line):
            total += 1
    if lane:
        rows.append((lane, scope, total, done))
    grand_t = sum(r[2] for r in rows)
    grand_d = sum(r[3] for r in rows)
    return rows, grand_t, grand_d


def render(rows, grand_t, grand_d) -> str:
    out = ["| Lane | Scope | Items | Done |", "|---|---|---|---|"]
    for lane, scope, total, done in rows:
        out.append(f"| {lane} | {scope} | {total} | {done} |")
    out.append(f"| **Total** | | **{grand_t}** | **{grand_d}** |")
    return "\n".join(out)


def main() -> int:
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    write = "--write" in sys.argv
    path = Path(args[0] if args else "PORT-CHECKLIST.md")
    if not path.is_file():
        print(f"cannot read {path}", file=sys.stderr)
        return 1
    rows, grand_t, grand_d = count(path)
    table = render(rows, grand_t, grand_d)
    if not write:
        print(table)
        return 0

    text = path.read_text(encoding="utf-8")
    start = text.index("## Progress")
    body_start = text.index("\n", start) + 1
    end = text.index("\n---", body_start)
    new = text[:body_start] + "\n" + table + "\n" + text[end:]
    path.write_text(new, encoding="utf-8")
    print(table)
    print(f"\nwrote {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
