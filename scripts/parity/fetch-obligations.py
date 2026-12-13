#!/usr/bin/env python3
"""Export the upstream obligation inventory into parity/inventory/.

The obligations ledger from `rust-anything obligations <upstream>` is large
(schema rust-anything/obligations@1). This script takes the summary JSON from a run
(or the result id printed by one), pages every family through `rust-anything result`,
and writes one merged file per family plus an index with exact counts.

Usage:
  scripts/parity/fetch-obligations.py --summary /path/to/obligations.json
  scripts/parity/fetch-obligations.py --result-id <sha>
"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

FAMILIES = ("command", "flag", "route", "env")
PAGE = 500


def call_result(result_id: str, family: str, offset: int) -> dict:
    cmd = [
        "rust-anything", "result", result_id,
        "--pointer", "/obligations",
        "--match", f"family={family}",
        "--limit", str(PAGE),
        "--offset", str(offset),
    ]
    out = subprocess.run(cmd, capture_output=True, text=True, check=True, timeout=300)
    return json.loads(out.stdout)


def collect(result_id: str, family: str) -> tuple[list[dict], int | None]:
    items: list[dict] = []
    offset = 0
    total = None
    while True:
        page = call_result(result_id, family, offset)
        total = page.get("total", total)
        for entry in page.get("items", []):
            value = entry.get("value") if isinstance(entry, dict) and "value" in entry else entry
            items.append(value)
        nxt = page.get("next_offset")
        if nxt is None:
            break
        offset = nxt
    return items, total


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--summary")
    ap.add_argument("--result-id")
    ap.add_argument("--out", default="parity/inventory")
    args = ap.parse_args()

    result_id = args.result_id
    families_meta: list[dict] = []
    if args.summary:
        summary = json.loads(Path(args.summary).read_text(encoding="utf-8"))
        result_id = summary["delivery"]["result_id"]
        families_meta = [dict(f) for f in summary.get("families", [])]
    if not result_id:
        print("need --summary or --result-id", file=sys.stderr)
        return 2

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    index = {"result_id": result_id, "families": {}, "generated_by": "scripts/parity/fetch-obligations.py"}

    for family in FAMILIES:
        items, total = collect(result_id, family)
        path = out_dir / f"{family}.json"
        path.write_text(json.dumps({"family": family, "total": total, "items": items}, indent=1), encoding="utf-8")
        index["families"][family] = {
            "total": total,
            "exported": len(items),
            "file": str(path),
        }
        print(f"{family:8s} total={total!s:>6s} exported={len(items)}")

    for meta in families_meta:
        fam = meta.get("family")
        if fam in index["families"]:
            index["families"][fam]["completeness"] = meta.get("completeness")
            index["families"][fam]["detectors"] = meta.get("detectors")
        elif fam == "export":
            index["families"][fam] = {
                "total": meta.get("count"),
                "completeness": meta.get("completeness"),
                "detectors": meta.get("detectors"),
                "note": "not exported, too large; re-read with `rust-anything result`",
            }

    (out_dir / "index.json").write_text(json.dumps(index, indent=1), encoding="utf-8")
    print(f"\nwrote {out_dir}/index.json")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
