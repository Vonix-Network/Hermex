#!/usr/bin/env python3
"""Brand audit ratchet for the Hermex rebrand (TEAM.md v1 task RB-06).

Counts leftover "Hermes"/"hermes" brand occurrences in product surfaces (tracked files
outside the allowlist) and fails when the count rises above the recorded baseline. As
rebrand tasks land, lower the baseline with `--write` (parity/** is owner-reviewed).

Allowlisted (upstream/attribution/parity/test/history references stay accurate):
  LICENSE, parity/**, candidate-pins/**, PORT-*.md, PORTING.md, CHANGELOG.md, TEAM.md,
  AGENTS.md, docs/**, skills/**, tests/**, plugins/**, src/cli/help/oracle-*

Usage:
  scripts/parity/brand-audit.py --write --baseline parity/brand-baseline.json
  scripts/parity/brand-audit.py --check --baseline parity/brand-baseline.json
  scripts/parity/brand-audit.py --self-test
"""
from __future__ import annotations

import argparse
import fnmatch
import json
import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]

# Product-visible brand words only: code identifiers such as `HermesConnection`,
# package aliases (`@hermes/shared`) and compatibility keys (`hermes-desktop-...`)
# are not user-facing brand copy.
CAP = re.compile(r"(?<![A-Za-z0-9_])Hermes(?![A-Za-z0-9_])")
LOWER = re.compile(r"(?<![A-Za-z0-9_@/.-])hermes(?![A-Za-z0-9_@/.-])")

ALLOW_PREFIXES = (
    "parity/",
    "candidate-pins/",
    "docs/",
    "skills/",
    "tests/",
    "plugins/",
    # Captured upstream/oracle help text: served with `frontdoor::brand_text` at runtime.
    "src/cli/help/",
    # Test/install harnesses and CSS/theme fixtures deliberately compare upstream names.
    "scripts/harness/",
    "src/skins_builtin.json",
)
ALLOW_EXACT = {
    "LICENSE",
    "PORTING.md",
    "CHANGELOG.md",
    "TEAM.md",
    "AGENTS.md",
    "MIGRATION_LEDGER.json",
    "README.md",
    "PRIVACY.md",
    "MINIMAX-TASKLIST.md",
    "PORT-CHECKLIST.md",
    "PORT-DECISIONS.md",
    "PORT_STATUS.md",
    "desktop/ACCEPTANCE.md",
    # The audit tool itself and recorded baseline necessarily name the brand.
    "scripts/parity/brand-audit.py",
}
ALLOW_GLOBS = (
    "PORT-*.md",
    "src/cli/help/oracle-*",
    # Renderer brand/flavor patch tooling/tests must name both brands by design; not product surfaces.
    "desktop/scripts/patch-renderer-*",
    "desktop/bridge/*.test.mjs",
)


def is_allowed(relative: str) -> bool:
    if relative in ALLOW_EXACT:
        return True
    if any(relative.startswith(prefix) for prefix in ALLOW_PREFIXES):
        return True
    return any(fnmatch.fnmatch(relative, pattern) for pattern in ALLOW_GLOBS)


# Compatibility identifiers/aliases that are intentionally kept (RB-01/02/06 classification):
# Tauri/bridge channels, legacy env/home/path names, crate/asset identifiers, deep links.
COMPAT_TOKENS = (
    "hermes_agent_rs",
    "hermes-agent-rs",
    "hermes_bridge",
    "hermesDesktop",
    "hermesIpc",
    "sshRemoteHermesPath",
    "remoteHermesPath",
    "HermesDesktop",
    "hermes:",
    "hermes://",
    "hermes.",
    "hermes_transfer_gzip",
    "bin/hermes",
    "lib/hermes",
    "hermes-agent.service",
    "hermes-acp",
    "hermes-agent",
    "~/.hermes",
    ".hermes",
    "/etc/hermes",
    "HERMES_",
)
COMMENT_PREFIXES = ("//", "#", "/*", "*", "<!--", "--")


def visible_text(relative: str, text: str) -> str:
    """Drop comment-only lines and intentional compatibility identifiers before counting."""
    lines = []
    for line in text.splitlines():
        stripped = line.lstrip()
        if stripped.startswith(COMMENT_PREFIXES):
            continue
        lines.append(line)
    cleaned = "\n".join(lines)
    for token in COMPAT_TOKENS:
        cleaned = cleaned.replace(token, "COMPAT")
    return cleaned


def count_text(relative: str, text: str) -> tuple[int, int]:
    if is_allowed(relative):
        return (0, 0)
    cleaned = visible_text(relative, text)
    return (len(CAP.findall(cleaned)), len(LOWER.findall(cleaned)))


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "-C", str(REPO), "ls-files", "-z"],
        check=True,
        capture_output=True,
    ).stdout.decode("utf-8", "replace")
    return [name for name in out.split("\0") if name]


def scan() -> tuple[dict[str, int], list[tuple[str, int, int]]]:
    totals = {"hermes_capital": 0, "hermes_lower": 0}
    files: list[tuple[str, int, int]] = []
    for relative in tracked_files():
        if is_allowed(relative):
            continue
        path = REPO / relative
        try:
            raw = path.read_bytes()
        except OSError:
            continue
        if b"\0" in raw[:4096]:
            continue
        text = raw.decode("utf-8", "replace")
        cap, lower = count_text(relative, text)
        if cap or lower:
            totals["hermes_capital"] += cap
            totals["hermes_lower"] += lower
            files.append((relative, cap, lower))
    files.sort(key=lambda row: (-(row[1] + row[2]), row[0]))
    return totals, files


def self_test() -> int:
    cases = [
        ("src/x.rs", "Hermes Agent", (1, 0)),
        ("src/x.rs", "HermesConnection + @hermes/shared + hermes-desktop-key", (0, 0)),
        ("src/x.rs", "HERMES_HOME + hermex + HERMES_X", (0, 0)),
        ("src/x.rs", "run hermes --version; ~/.hermes", (0, 1)),
        ("LICENSE", "Hermes Agent", (0, 0)),
        ("parity/app-cases/a.stdout", "Hermes", (0, 0)),
        ("tests/a.rs", "hermes", (0, 0)),
        ("src/cli/help/oracle-tools-list.stdout", "Hermes", (0, 0)),
        ("docs/README.md", "Hermes", (0, 0)),
        ("desktop/bridge/desktop-bridge.js", "display_name: 'Hermes'", (1, 0)),
        ("desktop/bridge/desktop-bridge.js", "call('hermes:api', {})", (0, 0)),
        ("src/x.rs", "// Hermes upstream comment", (0, 0)),
        ("src/x.rs", "let msg = \"Run hermes now\";", (0, 1)),
        ("src/x.rs", "let id = \"hermes:api\";", (0, 0)),
    ]
    for relative, text, expected in cases:
        actual = count_text(relative, text)
        if actual != expected:
            print(f"brand-audit self-test failed: {relative} {text!r} -> {actual}, expected {expected}", file=sys.stderr)
            return 1
    print(f"brand-audit self-test OK ({len(cases)} cases)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--self-test", action="store_true")
    parser.add_argument("--baseline", type=Path, default=REPO / "parity/brand-baseline.json")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    totals, files = scan()
    print(
        "brand-audit: hermes_capital={hermes_capital} hermes_lower={hermes_lower} files={files}".format(
            files=len(files), **totals
        )
    )
    for relative, cap, lower in files[:15]:
        print(f"  {relative}: Hermes={cap} hermes={lower}")

    if args.write:
        payload = {"schema": "hermex/brand-baseline@1", **totals}
        args.baseline.write_text(json.dumps(payload, indent=1) + "\n", encoding="utf-8")
        print(f"wrote {args.baseline}")
        return 0

    if not args.baseline.is_file():
        print(f"::error::brand-audit: missing baseline {args.baseline}", file=sys.stderr)
        return 1
    baseline = json.loads(args.baseline.read_text(encoding="utf-8"))
    problems = []
    for key in ("hermes_capital", "hermes_lower"):
        current = totals[key]
        allowed = int(baseline[key])
        if current > allowed:
            problems.append(f"{key} rose {allowed} -> {current}")
    if problems:
        print("::error::brand-audit: " + "; ".join(problems), file=sys.stderr)
        return 1
    print(
        "brand-audit: OK hermes_capital={} <= {} hermes_lower={} <= {}".format(
            totals["hermes_capital"],
            baseline["hermes_capital"],
            totals["hermes_lower"],
            baseline["hermes_lower"],
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
