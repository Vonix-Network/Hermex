#!/usr/bin/env python3
"""Measure CLI command coverage: upstream `hermes_cli/subcommands` vs the Rust front door.

Reads the upstream module list and parses the Rust `Command` enum from src/cli.rs, then
writes parity/CLI-COVERAGE.md with one row per upstream command family.

Usage: scripts/parity/cli-coverage.py [--upstream DIR] [--rust DIR] [--write]
"""
from __future__ import annotations

import argparse
import re
from pathlib import Path

# Rust `Command` variants that are not upstream subcommand modules, and vice versa.
RUST_ONLY = {"chat", "project", "pm"}
UPSTREAM_ALIASES = {"import_cmd": "import", "computer_use_screen": "computer-use"}


def rust_commands(cli_rs: Path) -> list[str]:
    text = cli_rs.read_text(encoding="utf-8")
    m = re.search(r"pub enum Command \{(.*?)\n\}", text, re.S)
    if not m:
        raise SystemExit(f"cannot find `pub enum Command` in {cli_rs}")
    names: list[str] = []
    for line in m.group(1).splitlines():
        line = line.strip()
        v = re.match(r"([A-Z][A-Za-z0-9]*)\s*[(,]", line) or re.match(r"([A-Z][A-Za-z0-9]*)\s*$", line)
        if v:
            names.append(re.sub(r"(?<!^)(?=[A-Z])", "-", v.group(1)).lower())
    return names


def rust_subcommands(cli_rs: Path) -> dict[str, list[str]]:
    text = cli_rs.read_text(encoding="utf-8")
    out: dict[str, list[str]] = {}
    for m in re.finditer(r"pub enum (\w+Command) \{(.*?)\n\}", text, re.S):
        name = re.sub(r"(?<!^)(?=[A-Z])", "-", m.group(1)).lower().replace("-command", "")
        variants = []
        for line in m.group(2).splitlines():
            v = re.match(r"\s*([A-Z][A-Za-z0-9]*)", line)
            if v:
                variants.append(re.sub(r"(?<!^)(?=[A-Z])", "-", v.group(1)).lower())
        out[name] = variants
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--upstream", default="/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.3")
    ap.add_argument("--rust", default=".")
    ap.add_argument("--write", action="store_true")
    args = ap.parse_args()

    up = Path(args.upstream) / "hermes_cli" / "subcommands"
    cli_rs = Path(args.rust) / "src" / "cli.rs"
    modules = sorted(p.stem for p in up.glob("*.py") if not p.stem.startswith("_"))
    have = set(rust_commands(cli_rs))
    subs = rust_subcommands(cli_rs)

    rows = []
    for mod in modules:
        alias = UPSTREAM_ALIASES.get(mod, mod)
        state = "yes" if alias in have else "no"
        detail = ""
        if state == "yes" and subs.get(alias):
            detail = ", ".join(subs[alias][:8]) + ("…" if len(subs[alias]) > 8 else "")
        rows.append((alias, mod, state, detail))

    implemented = sum(1 for r in rows if r[2] == "yes")
    total = len(rows)
    lines = [
        "# CLI coverage: upstream command families vs Rust front door",
        "",
        f"- Upstream modules: `hermes_cli/subcommands/*.py` → **{total}** command families",
        f"- Rust `Command` variants: **{len(have)}** (`{'`, `'.join(sorted(have))}`)",
        f"- Covered families: **{implemented}/{total}**",
        "",
        "A `yes` means the Rust front door has a command of that name; it does not mean the",
        "commands and flags inside it match. Per-command flag parity is the `flag` inventory in",
        "`parity/inventory/flag.json`.",
        "",
        "| Upstream family | Module | Rust command | Rust subcommands |",
        "|---|---|---|---|",
    ]
    for alias, mod, state, detail in rows:
        lines.append(f"| {alias} | `{mod}.py` | {state} | {detail} |")
    lines += [
        "",
        f"Rust-only front-door commands: {', '.join(f'`{c}`' for c in sorted(RUST_ONLY))}",
        "",
    ]
    md = "\n".join(lines)
    if args.write:
        out = Path(args.rust) / "parity" / "CLI-COVERAGE.md"
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(md, encoding="utf-8")
        print(f"wrote {out} ({implemented}/{total} covered)")
    else:
        print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
