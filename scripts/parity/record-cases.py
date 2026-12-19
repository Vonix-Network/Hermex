#!/usr/bin/env python3
"""Re-record parity/app-cases from a pinned oracle wrapper (isolated HOME per case).

Rewrites <case>.stdout, <case>.stderr and status.code in <case>.toml, normalising UUIDs and
timestamps exactly as diff-cli.py does.

Usage: scripts/parity/record-cases.py --oracle <wrapper> [--cases parity/app-cases]
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def parse_case(path: Path) -> list[str]:
    text = path.read_text(encoding="utf-8")
    m = re.search(r"^args\s*=\s*\[(.*?)\]", text, re.S | re.M)
    if not m:
        return []
    return [g.group(1) or g.group(2)
            for g in re.finditer(r'"((?:[^"\\]|\\.)*)"|\'([^\']*)\'', m.group(1))]


def normalize(text: str) -> str:
    text = re.sub(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<uuid>", text)
    return re.sub(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?\b", "<ts>", text)


def run(oracle: str, args: list[str], home: Path, timeout: int = 120) -> tuple[int, str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home),
        "HERMES_HOME": str(home / ".hermes"), "TERM": "dumb", "NO_COLOR": "1",
        "LANG": "C.UTF-8", "PYTHONIOENCODING": "utf-8",
    }
    p = subprocess.run([oracle, *args], capture_output=True, text=True, env=env, timeout=timeout)
    return p.returncode, p.stdout, p.stderr


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default="parity/app-cases")
    ap.add_argument("--oracle", required=True)
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--only", action="append", default=[],
                    help="record only these case stems (repeatable)")
    a = ap.parse_args()
    tomls = sorted(Path(a.cases).glob("*.toml"))
    if a.only:
        tomls = [p for p in tomls if p.stem in set(a.only)]
    if not tomls:
        print(f"no cases under {a.cases}", file=sys.stderr)
        return 2
    for p in tomls:
        with tempfile.TemporaryDirectory(prefix="cli-record-", ignore_cleanup_errors=True) as sb:
            rc, out, err = run(a.oracle, parse_case(p), Path(sb), a.timeout)
        out, err = normalize(out), normalize(err)
        p.with_suffix(".stdout").write_text(out, encoding="utf-8")
        p.with_suffix(".stderr").write_text(err, encoding="utf-8")
        text = p.read_text(encoding="utf-8")
        text = re.sub(r"^status\.code\s*=\s*\d+", f"status.code = {rc}", text, flags=re.M)
        p.write_text(text, encoding="utf-8")
        print(f"RECORDED {p.stem} exit={rc} stdout={len(out)}B stderr={len(err)}B")
    print(f"RECORDED {len(tomls)}/{len(tomls)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
