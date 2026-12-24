#!/usr/bin/env python3
"""Passed-test ratchet for `cargo test --all-targets --no-fail-fast` output.

TEAM.md §2: a passed-test count that cannot drop without owner approval.
`parity/test-counts.json` is a protected path, so the owner records a new
baseline when tests are intentionally consolidated.

Exit codes: 0 baseline satisfied, 1 regression/undocumented suppression, 2 usage.
"""
import argparse
import json
import re
import sys

RESULT = re.compile(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; "
    r"(\d+) measured; (\d+) filtered out"
)
# cargo-nextest final summary, e.g. `Summary [ 0.021s] 14 tests run: 14 passed, 1 skipped`
NEXTEST_SUMMARY = re.compile(r"^Summary \[[^\]]*\]\s+(\d+) tests run:\s*(.+)$")
COUNT = re.compile(r"(\d+) (passed|failed|skipped)")
ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


def summarize(text):
    passed = failed = ignored = suites = 0
    for line in text.splitlines():
        line = ANSI.sub("", line).strip()
        match = RESULT.match(line)
        if match:
            suites += 1
            passed += int(match.group(2))
            failed += int(match.group(3))
            ignored += int(match.group(4))
            continue
        summary = NEXTEST_SUMMARY.match(line)
        if summary:
            suites += 1
            counts = {kind: int(value) for value, kind in COUNT.findall(summary.group(2))}
            passed += counts.get("passed", 0)
            failed += counts.get("failed", 0)
            ignored += counts.get("skipped", 0)
    return {"suites": suites, "passed": passed, "failed": failed, "ignored": ignored}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", required=True, help="captured cargo test output")
    parser.add_argument("--baseline", help="recorded baseline JSON")
    parser.add_argument("--check", action="store_true", help="fail on regression")
    parser.add_argument("--write", action="store_true", help="write baseline JSON")
    args = parser.parse_args(argv)

    with open(args.log, encoding="utf-8", errors="replace") as handle:
        counts = summarize(handle.read())

    print(
        "test-count: suites={suites} passed={passed} failed={failed} ignored={ignored}".format(
            **counts
        )
    )

    if args.write:
        if not args.baseline:
            parser.error("--write requires --baseline")
        with open(args.baseline, "w", encoding="utf-8") as handle:
            json.dump({"schema": "hermex/test-count@1", **counts}, handle, indent=1)
            handle.write("\n")
        print(f"wrote baseline {args.baseline}")
        return 0

    if not args.check:
        return 0

    if counts["failed"] != 0:
        print(f"::error::test-count: {counts['failed']} failed tests", file=sys.stderr)
        return 1
    if counts["suites"] == 0:
        print("::error::test-count: no test result lines found in log", file=sys.stderr)
        return 1
    if not args.baseline:
        parser.error("--check requires --baseline")
    with open(args.baseline, encoding="utf-8") as handle:
        baseline = json.load(handle)
    problems = []
    if counts["passed"] < baseline["passed"]:
        problems.append(f"passed {counts['passed']} < baseline {baseline['passed']}")
    if counts["ignored"] > baseline["ignored"]:
        problems.append(f"ignored {counts['ignored']} > baseline {baseline['ignored']}")
    if problems:
        print("::error::test-count: " + "; ".join(problems), file=sys.stderr)
        return 1
    print(
        f"test-count: OK passed={counts['passed']} (baseline {baseline['passed']}), "
        f"ignored={counts['ignored']} (baseline {baseline['ignored']})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
