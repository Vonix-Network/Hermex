#!/usr/bin/env python3
"""Measure CLI command coverage: upstream `hermes_cli/subcommands` vs the Rust front door.

Reads the upstream module list and parses the Rust `Command` enum from src/cli.rs, then
writes parity/CLI-COVERAGE.md with one row per upstream command family.

Usage: scripts/parity/cli-coverage.py [--upstream DIR] [--rust DIR] [--write|--check]
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib

UPSTREAM_ALIASES = lib.UPSTREAM_ALIASES


def rust_commands(cli_rs: Path) -> list[str]:
    return lib.rust_commands(cli_rs)


def rust_subcommands(cli_rs: Path) -> dict[str, list[str]]:
    return lib.rust_subcommands(cli_rs)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--upstream", default=__import__("os").environ.get("HERMES_UPSTREAM", str(__import__("pathlib").Path.home() / "DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.7")))
    ap.add_argument("--rust", default=".")
    ap.add_argument("--write", action="store_true")
    ap.add_argument("--check", action="store_true")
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
        lib.generated_notice("cli-coverage.py"),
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
    upstream_names = {UPSTREAM_ALIASES.get(mod, mod) for mod in modules}
    rust_only = sorted(have - upstream_names)
    lines += [
        "",
        f"Rust-only front-door commands: {', '.join(f'`{c}`' for c in rust_only)}",
        "",
    ]
    md = "\n".join(lines)
    if args.check:
        out = Path(args.rust) / "parity" / "CLI-COVERAGE.md"
        current = out.read_text(encoding="utf-8") if out.is_file() else ""
        if current != md:
            print(f"CLI_COVERAGE_DRIFT {out} is not generated; run scripts/parity/cli-coverage.py --write", file=sys.stderr)
            return 1
        print(f"CLI_COVERAGE_OK {implemented}/{total}")
        return 0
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
