#!/usr/bin/env python3
"""Clippy warning ratchet for `cargo clippy --all-targets --message-format=json`.

TEAM.md §2: pin the root toolchain, record the warning count, fail if it rises.
`parity/clippy-baseline.json` is the recorded count (protected path).

The count is the number of compiler warning diagnostics emitted, excluding
cargo's per-crate "generated N warnings" summary lines and duplicate rendered
spans. Warnings are listed so the ratchet can be lowered deliberately.

Exit codes: 0 ratchet satisfied, 1 regression or compile error, 2 usage.
"""
import argparse
import collections
import json
import sys


def summarize(path):
    warnings = []
    errors = 0
    seen = set()
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if obj.get("reason") != "compiler-message":
                continue
            msg = obj.get("message") or {}
            level = msg.get("level")
            text = msg.get("message") or ""
            if level == "error":
                errors += 1
                continue
            if level != "warning":
                continue
            if not msg.get("spans") and "generated" in text and "warning" in text:
                continue
            spans = msg.get("spans") or []
            primary = next((span for span in spans if span.get("is_primary")), None)
            key = (
                msg.get("code", {}).get("code") if isinstance(msg.get("code"), dict) else None,
                text,
                primary.get("file_name") if primary else None,
                primary.get("line_start") if primary else None,
            )
            if key in seen:
                continue
            seen.add(key)
            warnings.append(key)
    return warnings, errors


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("json_log", help="cargo clippy --message-format=json output")
    parser.add_argument("--baseline", help="recorded baseline JSON")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args(argv)

    warnings, errors = summarize(args.json_log)
    by_code = collections.Counter(code or "uncoded" for code, *_ in warnings)
    print(f"clippy-ratchet: warnings={len(warnings)} errors={errors}")
    for code, count in by_code.most_common():
        print(f"  {code}: {count}")

    if args.write:
        if not args.baseline:
            parser.error("--write requires --baseline")
        with open(args.baseline, "w", encoding="utf-8") as handle:
            json.dump(
                {"schema": "hermex/clippy-baseline@1", "warnings": len(warnings)},
                handle,
                indent=1,
            )
            handle.write("\n")
        print(f"wrote baseline {args.baseline}")
        return 0

    if not args.check:
        return 0
    if errors:
        print(f"::error::clippy-ratchet: {errors} clippy error diagnostics", file=sys.stderr)
        return 1
    if not args.baseline:
        parser.error("--check requires --baseline")
    with open(args.baseline, encoding="utf-8") as handle:
        baseline = json.load(handle)
    allowed = baseline["warnings"]
    if len(warnings) > allowed:
        print(
            f"::error::clippy-ratchet: warnings rose {allowed} -> {len(warnings)}",
            file=sys.stderr,
        )
        return 1
    print(f"clippy-ratchet: OK warnings={len(warnings)} <= baseline {allowed}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
