#!/usr/bin/env python3
"""Generate `parity/PORT-MAP.md`: upstream module families -> Rust counterparts.

Rows come from the Oracle lines of `PORT-CHECKLIST.md` (path-ish backticked tokens), expanded
against the pinned upstream tree. A family is `closed` when every checklist item that names it is
checked, `partial` when a counterpart exists but the lane still has open items, and `absent` when
no counterpart exists. The front-door half documents which commands are dispatched by Rust, which
are served from captured oracle text (D1/D5), and which are refused by clap (the port has no
Python fallback; see D4/D6).

Usage:
  scripts/parity/port-map.py [--write] [--upstream DIR] [--checklist FILE]

Exit codes: 0 generated, 1 upstream drift / unreadable inputs, 2 usage.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib


def family_rows(checklist, upstream: Path, repo: Path):
    """Build the upstream-family table and the set of files already claimed by a token."""
    by_token: dict[str, dict] = {}
    claimed: set[Path] = set()
    unresolved: list[str] = []
    for lane in checklist.lanes:
        for token in lib.oracle_tokens(lane):
            matches = lib.upstream_matches(upstream, token)
            if not matches:
                unresolved.append(token)
                continue
            entry = by_token.setdefault(token, {"token": token, "lanes": [], "matches": set()})
            if lane.id not in entry["lanes"]:
                entry["lanes"].append(lane.id)
            files: set[Path] = set()
            for match in matches:
                if match.is_dir():
                    files.update(
                        path
                        for path in match.rglob("*")
                        if path.is_file()
                        and not {"__pycache__", "node_modules", ".git"} & set(path.parts)
                    )
                else:
                    files.add(match)
            entry["matches"].update(files)
            claimed.update(files)

    rows = []
    for entry in by_token.values():
        token = entry["token"]
        files = sorted(entry["matches"])
        py = sum(1 for path in files if path.suffix == ".py")
        file_text = f"{py:,} py" if py == len(files) else f"{py:,} py / {len(files):,} files"
        lanes = [checklist.lane(lane_id) for lane_id in entry["lanes"]]
        lanes = [lane for lane in lanes if lane]
        rows.append(family_row(checklist, token, file_text, lanes, repo))

    # Top-level directories that no Oracle token names at all. This keeps the map from hiding a
    # whole surface (approval/, browser/, evals/, skills/, ...) just because its lane forgot it.
    claimed_roots = {
        path.relative_to(upstream).parts[0] for path in claimed if len(path.relative_to(upstream).parts) > 1
    }
    for directory in sorted(upstream.iterdir()):
        if not directory.is_dir() or directory.name.startswith(".") or directory.name in {
            "__pycache__",
            "tests",
            "tests-js",
            "node_modules",
        }:
            continue
        if directory.name in claimed_roots:
            continue
        files = [
            path
            for path in directory.rglob("*.py")
            if "__pycache__" not in path.parts and path not in claimed
        ]
        if not files:
            continue
        lanes = lanes_mentioning(checklist, directory.name + "/")
        file_text = f"{len(files):,} py (unclaimed)"
        rows.append(family_row(checklist, f"{directory.name}/", file_text, lanes, repo, keyword=directory.name))

    # Loose top-level modules not named by a token: group by shared prefix so the row stays a
    # family rather than a file list.
    loose = [
        path
        for path in upstream.glob("*.py")
        if path.is_file() and path not in claimed
    ]
    groups: dict[str, list[Path]] = {}
    for path in loose:
        stem = path.stem
        parts = stem.split("_")
        prefix = "_".join(parts[:2]) + "*" if len(parts) > 1 else stem
        groups.setdefault(prefix, []).append(path)
    for prefix, files in sorted(groups.items()):
        if len(files) == 1:
            label = files[0].name
            keyword = files[0].stem
        else:
            label = prefix
            keyword = prefix.rstrip("_")
        lanes = lanes_mentioning(checklist, keyword)
        rows.append(family_row(checklist, label, f"{len(files):,} py (unclaimed)", lanes, repo, keyword=keyword))

    return rows, unresolved


def lanes_mentioning(checklist, token: str):
    """Lanes whose text literally contains a path-ish token (`approval/`, `hermes_state`)."""
    token = token.lower()
    return [
        lane
        for lane in checklist.lanes
        if token in lane.oracle.lower() or any(token in item.text.lower() for item in lane.items)
    ]


def family_row(checklist, family: str, file_text: str, lanes, repo: Path, keyword: str | None = None):
    counterparts = lib.resolve_counterparts(family, repo)
    keyword = keyword or lib.family_stem(family)
    narrow = not family.endswith("/") and "*" not in family
    named = []
    for lane in lanes:
        named.extend(lane.items_matching(keyword))
    open_named = [item for item in named if not item.checked]
    lane_open = [item for lane in lanes for item in lane.open_items()]
    if not counterparts:
        status = "absent"
    elif not lanes:
        status = "partial"
    elif narrow and named:
        status = "closed" if not open_named else "partial"
    else:
        status = "closed" if not lane_open else "partial"

    lane_text = ", ".join(f"{lane.id} {lane.done}/{lane.total}" for lane in lanes) or "—"
    if status == "absent":
        missing = "no Rust counterpart"
    elif not lanes:
        missing = "no checklist lane names this family"
    elif status == "closed":
        missing = "—"
    elif narrow and open_named:
        missing = lib.item_refs(open_named)
    elif narrow and named:
        missing = "named items closed; lane open: " + lib.item_refs(lane_open)
    elif narrow:
        missing = lib.item_refs(lane_open)
    else:
        missing = lib.item_refs(lane_open)
    return {
        "family": family,
        "files": file_text,
        "lanes": lane_text,
        "rust": ", ".join(f"`{path}`" for path in counterparts) if counterparts else "—",
        "status": status,
        "missing": missing,
        "lanes_obj": lanes,
    }


def route_for_args(args: list[str], known: set[str], help_assets: set[str]) -> str:
    if not args:
        return "Rust (interactive)"
    if args[0] in ("--version", "-V"):
        return "captured version (D1)"
    if args[0] in ("-h", "--help"):
        return "captured top help (D1)"
    command = args[0]
    if command not in known:
        return "captured unknown-command refusal (D1)"
    rest = args[1:]
    help_at = next((i for i, token in enumerate(rest) if token in ("-h", "--help")), None)
    if command == "models" and help_at is not None:
        return "captured unknown-command refusal (D1)"
    if help_at is not None and all(token.startswith("-") for token in rest[:help_at]):
        if command in help_assets:
            return "captured command help (D1)"
        return "clap refusal (unported help)"
    if command == "tools" and rest == ["list"]:
        return "captured abort (D5)"
    if command == "plugins" and rest == ["list"]:
        return "captured abort (D5)"
    return "Rust dispatch"


def frontdoor_section(checklist, repo: Path, upstream: Path) -> list[str]:
    cli_rs = repo / "src" / "cli.rs"
    rust_commands = lib.rust_commands(cli_rs)
    subs = lib.rust_subcommands(cli_rs)
    coverage = lib.parse_cli_coverage(repo / "parity" / "CLI-COVERAGE.md")
    surface = lib.frontdoor_surface(repo)
    modules = lib.upstream_subcommands(upstream)

    lines: list[str] = []
    lines += ["## Front door (L0-07)", ""]
    lines += [
        "The original L0-07 wording assumed `app front-door` would delegate unported commands to the",
        "upstream binary. That is incompatible with the standalone-binary decisions: D4 forbids a",
        "Python runtime dependency and D6 makes the candidate the app, so **nothing falls back to",
        "Python**. The table below is the measured routing instead: Rust dispatch, captured oracle",
        "text (D1), recorded abort (D5), or a clap refusal.",
        "",
        f"- Rust `Command` variants: **{len(rust_commands)}**",
        f"- Upstream command families: **{len(modules)}**; covered by a Rust command: **{sum(1 for r in coverage.values() if r['covered'])}**",
        f"- Captured help assets: **{len(surface['help'])}** (19 family help texts + top + version)",
        f"- Captured command aborts: **{', '.join(sorted(surface['aborts']))}** (D5)",
        f"- Front-door accepted names without a Rust implementation: **{len(surface['commands'] - set(rust_commands))}** (clap refusal, exit 2)",
        "- Recorded corpus: **18/18** (`parity/CLI-PARITY-BASELINE.md`). Fallback rate is not a",
        "  metric here (D4/D6): no command delegates to the Python oracle; unported commands are",
        "  refused, and the front door serves the recorded text where D1/D5 require it.",
        "",
        "`status` in the CLI table means `partial` when a Rust command exists and `absent` when it",
        "does not; per-flag/route/env surface coverage is in `parity/OBLIGATIONS-RECONCILED.md`.",
        "",
    ]

    rows = []
    for module in modules:
        alias = lib.UPSTREAM_ALIASES.get(module, module)
        rust = alias in rust_commands
        if rust:
            served = "Rust"
            status = "partial"  # a command exists; per-flag parity is measured in the reconciliation
        elif alias in surface["commands"]:
            served = "clap refusal"
            status = "absent"
        else:
            served = "captured refusal"
            status = "absent"
        captured = []
        decisions = []
        if alias in surface["help"]:
            captured.append("help")
            decisions.append("D1")
        if alias in surface["aborts"]:
            captured.append("list abort")
            decisions.append("D5")
        detail = subs.get(alias, [])
        rows.append(
            [
                alias,
                f"`{module}.py`",
                "yes" if rust else "no",
                ", ".join(detail[:8]) + ("…" if len(detail) > 8 else "") if detail else "",
                served,
                " + ".join(captured) or "—",
                ", ".join(decisions) or "—",
                status,
            ]
        )
    lines += [lib.md_table(
        ["Upstream family", "Module", "Rust command", "Rust subcommands", "Served by", "Captured text", "Decision", "Status"],
        rows,
    ), ""]

    rust_only = [command for command in rust_commands if command not in coverage]
    rows = []
    for command in rust_only:
        captured = []
        decisions = []
        if command in surface["help"]:
            captured.append("help")
            decisions.append("D1")
        if command in surface["aborts"]:
            captured.append("list abort")
            decisions.append("D5")
        if command == "models":
            captured.append("unknown-command refusal")
            decisions.append("D1")
        detail = subs.get(command, [])
        rows.append(
            [
                command,
                "yes",
                ", ".join(detail) or "—",
                " + ".join(captured) or "—",
                ", ".join(decisions) or "—",
            ]
        )
    lines += ["### Rust-only front-door commands", ""]
    lines += [lib.md_table(["Command", "Rust", "Rust subcommands", "Captured text", "Decision"], rows), ""]

    # Recorded corpus routing: 18 cases, each classified by the same rules as the binary.
    cases = sorted((repo / "parity" / "app-cases").glob("*.toml"))
    rows = []
    for case in cases:
        args = parse_case_args(case)
        rows.append(
            [
                f"`{case.stem}`",
                "`" + " ".join(args) + "`" if args else "(no args)",
                route_for_args(args, surface["commands"], surface["help"]),
            ]
        )
    lines += ["### Recorded corpus routing (18 cases)", ""]
    lines += [lib.md_table(["Case", "argv", "Route"], rows), ""]

    lines += ["### Special routes outside the command table", ""]
    specials = [
        ["`--version`, `-V`", "captured version", "D1"],
        ["top `--help`, `-h`", "captured top help", "D1"],
        ["unknown command", "captured argparse refusal (exit 2, stderr)", "D1"],
        ["family `--help` before a subcommand", "captured help for the 19 assets in `src/cli/help/`", "D1"],
        ["`tools list`", "captured abort (exit 1)", "D5"],
        ["`plugins list`", "captured abort (exit 1)", "D5"],
        ["`tools list --json`", "Rust tool registry", "—"],
        ["known name, no Rust implementation", "clap `unrecognized subcommand` refusal (exit 2)", "D4"],
    ]
    lines += [lib.md_table(["Invocation", "Route", "Decision"], specials), ""]
    return lines


def parse_case_args(path: Path) -> list[str]:
    import re

    text = path.read_text(encoding="utf-8")
    match = re.search(r"^args\s*=\s*\[(.*?)\]", text, re.S | re.M)
    if not match:
        return []
    body = match.group(1)
    return [m.group(1) or m.group(2) for m in re.finditer(r'"((?:[^"\\]|\\.)*)"|\'([^\']*)\'', body)]


def main() -> int:
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--check", action="store_true")
    parser.add_argument("--upstream", type=Path, default=lib.DEFAULT_UPSTREAM)
    parser.add_argument("--checklist", type=Path, default=lib.REPO / "PORT-CHECKLIST.md")
    parser.add_argument("--repo", type=Path, default=lib.REPO)
    args = parser.parse_args()

    repo: Path = args.repo.resolve()
    upstream: Path = args.upstream.resolve()
    if not upstream.is_dir():
        print(f"upstream tree missing: {upstream}", file=sys.stderr)
        return 1
    if not lib.PIN_PATH.is_file():
        print("parity/UPSTREAM-PIN.json missing; run scripts/parity/drift-check.py --write", file=sys.stderr)
        return 1
    pin = lib.json_load(lib.PIN_PATH)
    commit = lib.git_rev(upstream, "HEAD")
    tree = lib.git_rev(upstream, "HEAD^{tree}")
    if commit != pin["commit"] or tree != pin["tree"]:
        print(
            f"UPSTREAM_DRIFT pinned {pin['commit']}/{pin['tree']} but tree is {commit}/{tree}; "
            "run scripts/parity/drift-check.py --check",
            file=sys.stderr,
        )
        return 1

    checklist = lib.parse_checklist(args.checklist)
    rows, unresolved = family_rows(checklist, upstream, repo)

    counts = {"closed": 0, "partial": 0, "absent": 0}
    for row in rows:
        counts[row["status"]] += 1

    lines = [
        lib.generated_notice("port-map.py"),
        f"# Port map — pinned upstream {pin['tag']} → Rust candidate",
        "",
        "One row per upstream module family. Families are the Oracle-line groupings of",
        "`PORT-CHECKLIST.md` expanded against the pinned tree, plus every top-level directory and",
        "loose-module group no lane names. `status` is measured, not declared:",
        "",
        "- **closed** — a Rust counterpart exists; for a single-file family, every checklist item that names it is checked; for a directory/glob family, its lane is fully closed (a sub-family cannot be closed while the lane still owes work).",
        "- **partial** — a counterpart exists but the rule above is not met (the open item ids are in `missing`; `named items closed; lane open:` means the family's own evidence is done but its lane is not).",
        "- **absent** — no Rust counterpart exists (or the family is unclaimed and has none).",
        "",
        f"- Upstream pin: `{pin['tag']}` commit `{pin['commit']}` tree `{pin['tree']}` (`parity/UPSTREAM-PIN.json`)",
        f"- Families: **{len(rows)}** — closed **{counts['closed']}**, partial **{counts['partial']}**, absent **{counts['absent']}**",
        f"- Oracle tokens that resolve to no upstream path (Rust seams/prose in the Oracle line): {len(set(unresolved))}",
        "",
        "Regenerate: `scripts/parity/port-map.py --write`",
        "",
        "## App surface",
        "",
    ]
    table_rows = [
        [
            f"`{row['family']}`",
            row["files"],
            row["lanes"],
            row["rust"],
            row["status"],
            row["missing"],
        ]
        for row in rows
    ]
    lines += [
        lib.md_table(["Upstream family", "Upstream files", "Checklist lane", "Rust counterpart(s)", "Status", "Missing piece"], table_rows),
        "",
    ]
    lines += frontdoor_section(checklist, repo, upstream)

    text = "\n".join(lines).rstrip() + "\n"
    if args.check:
        out = repo / "parity" / "PORT-MAP.md"
        current = out.read_text(encoding="utf-8") if out.is_file() else ""
        if current != text:
            print(f"PORT_MAP_DRIFT {out} is not the generated map; run scripts/parity/port-map.py --write", file=sys.stderr)
            return 1
        print(f"PORT_MAP_OK families={len(rows)} closed={counts['closed']} partial={counts['partial']} absent={counts['absent']}")
        return 0
    if args.write:
        changed = lib.write_if_changed(repo / "parity" / "PORT-MAP.md", text)
        print(f"PORT-MAP {'wrote' if changed else 'unchanged'} ({len(rows)} families: "
              f"{counts['closed']} closed, {counts['partial']} partial, {counts['absent']} absent)")
    else:
        print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
