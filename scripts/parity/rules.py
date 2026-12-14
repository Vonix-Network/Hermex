#!/usr/bin/env python3
"""Generate `parity/RULES.md` from `PORT-DECISIONS.md`, and append decisions safely.

`PORT-DECISIONS.md` is the ADR log; `RULES.md` is the short correction ledger every lane reads
before starting. The only write path is:

  scripts/parity/rules.py --add --title "..." --body "..." [--status accepted] [--affects L0-08]

which appends `D<n>` to the ADR log and regenerates the ledger. `--check` fails when the committed
ledger is not the generated one, so a stale ledger cannot be merged.

Usage:
  scripts/parity/rules.py --check
  scripts/parity/rules.py --add --title "..." --body "..." --affects L0-08
  scripts/parity/rules.py --add ... --dry-run

Exit: 0 ok, 1 drift/validation failure, 2 usage.
"""
from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib

SECTION_RE = re.compile(r"^## (D\d+) [—\-]+ (.+)$", re.M)
LABEL_RE = re.compile(r"^\*\*([^*\n]+):\*\*\s*", re.M)


def parse_decisions(path: Path) -> list[dict]:
    text = path.read_text(encoding="utf-8")
    matches = list(SECTION_RE.finditer(text))
    decisions = []
    for index, match in enumerate(matches):
        start = match.end()
        end = matches[index + 1].start() if index + 1 < len(matches) else len(text)
        body = text[start:end].strip()
        status_match = re.search(r"^\*\*Status:\*\*\s*(.+)$", body, re.M)
        status = status_match.group(1).strip() if status_match else ""
        affects = ""
        affects_match = re.search(r"\(([^)]*\bL\d+-[^)]*)\)", status)
        if affects_match:
            affects = affects_match.group(1)
            status = status[: affects_match.start()].strip()
        content = body[status_match.end() :].strip() if status_match else body
        labels = [
            label
            for label in LABEL_RE.finditer(content)
            if label.group(1).strip().lower() != "status"
        ]
        rule_end = labels[0].start() if labels else len(content)
        rule = content[:rule_end].strip()
        sections = {}
        for label_index, label in enumerate(labels):
            label_end = labels[label_index + 1].start() if label_index + 1 < len(labels) else len(content)
            sections[label.group(1).strip().lower()] = content[label.end() : label_end].strip()
        decisions.append(
            {
                "id": match.group(1),
                "title": match.group(2).strip(),
                "status": status,
                "affects": affects,
                "rule": rule,
                "sections": sections,
            }
        )
    return decisions


def one_line(text: str, limit: int = 180) -> str:
    text = " ".join(text.split())
    return lib.short(text, limit)


def render(decisions: list[dict]) -> str:
    lines = [
        lib.generated_notice("rules.py", "source: PORT-DECISIONS.md"),
        "# Port rules — corrections the port must keep",
        "",
        "Read this before starting a wave. Each rule is a behavior the owner corrected or a",
        "deliberate divergence from the pinned oracle; changing one is an ADR change, not a lane",
        "decision. The source of truth is `PORT-DECISIONS.md`; this file is generated from it.",
        "",
        "Append a rule (the only write path):",
        "",
        "```bash",
        'scripts/parity/rules.py --add --title "Short rule" --body "What the port must do and why." \\',
        '  --status accepted --affects L0-08',
        "```",
        "",
        f"Decisions: **{len(decisions)}** — " + ", ".join(f"`{d['id']}`" for d in decisions),
        "",
        "## Index",
        "",
    ]
    rows = [
        [
            f"`{decision['id']}`",
            one_line(decision["rule"], 140),
            decision["status"],
            decision["affects"] or "—",
        ]
        for decision in decisions
    ]
    lines += [lib.md_table(["ID", "Rule", "Status", "Affects"], rows), ""]

    for decision in decisions:
        lines += [f"## {decision['id']} — {decision['title']}", ""]
        lines.append(f"**Status:** {decision['status'] or 'accepted'}")
        lines.append("")
        if decision["affects"]:
            lines.append(f"**Affects:** {decision['affects']}")
            lines.append("")
        lines.append("**Rule**")
        lines.append("")
        lines.append(decision["rule"] or "(no behavior statement recorded — add one)")
        lines.append("")
        for label in ("why", "cost", "consequences"):
            if label in decision["sections"]:
                lines += [f"**{label.capitalize()}**", "", decision["sections"][label], ""]
        if "revisit when" in decision["sections"]:
            lines += ["**Revisit when**", "", decision["sections"]["revisit when"], ""]
    return "\n".join(lines).rstrip() + "\n"


def next_id(decisions: list[dict]) -> str:
    numbers = [int(decision["id"][1:]) for decision in decisions]
    return f"D{max(numbers, default=0) + 1}"


def append_decision(path: Path, decision_id: str, title: str, body: str, status: str, affects: str) -> None:
    text = path.read_text(encoding="utf-8")
    suffix = f" ({affects})" if affects else ""
    entry = f"## {decision_id} — {title}\n\n**Status:** {status}{suffix}\n\n{body.strip()}\n"
    if not text.endswith("\n"):
        text += "\n"
    path.write_text(text + "\n" + entry, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--add", action="store_true")
    parser.add_argument("--decisions", type=Path, default=lib.REPO / "PORT-DECISIONS.md")
    parser.add_argument("--out", type=Path, default=lib.REPO / "parity" / "RULES.md")
    parser.add_argument("--title")
    parser.add_argument("--body")
    parser.add_argument("--body-file", type=Path)
    parser.add_argument("--status", default="accepted")
    parser.add_argument("--affects", default="")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()

    if not args.decisions.is_file():
        print(f"cannot read {args.decisions}", file=sys.stderr)
        return 2
    decisions = parse_decisions(args.decisions)
    if not decisions:
        print(f"no `## D<n> — title` sections in {args.decisions}", file=sys.stderr)
        return 2

    if args.add:
        if not args.title or not args.title.strip():
            print("--add needs --title", file=sys.stderr)
            return 2
        body = args.body or ""
        if args.body_file:
            body = args.body_file.read_text(encoding="utf-8")
        if not body.strip():
            print("--add needs --body or --body-file", file=sys.stderr)
            return 2
        if "\n" in args.title.strip():
            print("--title must be one line", file=sys.stderr)
            return 2
        decision_id = next_id(decisions)
        if args.dry_run:
            print(f"## {decision_id} — {args.title.strip()}\n\n**Status:** {args.status}"
                  + (f" ({args.affects})" if args.affects else "")
                  + f"\n\n{body.strip()}\n")
            print(f"(dry run: would append {decision_id} and regenerate {args.out})", file=sys.stderr)
            return 0
        append_decision(args.decisions, decision_id, args.title.strip(), body, args.status, args.affects)
        decisions = parse_decisions(args.decisions)
        print(f"added {decision_id} to {args.decisions}")

    text = render(decisions)
    if args.check and not args.add:
        if not args.out.is_file():
            print(f"RULES_MISSING {args.out}; run scripts/parity/rules.py --add ...", file=sys.stderr)
            return 1
        current = args.out.read_text(encoding="utf-8")
        if current != text:
            print(
                f"RULES_DRIFT {args.out} is not the generated ledger; "
                "regenerate with scripts/parity/rules.py",
                file=sys.stderr,
            )
            return 1
        print(f"RULES_OK decisions={len(decisions)}")
        return 0

    changed = lib.write_if_changed(args.out, text)
    print(f"RULES {'wrote' if changed else 'unchanged'} {args.out} decisions={len(decisions)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
