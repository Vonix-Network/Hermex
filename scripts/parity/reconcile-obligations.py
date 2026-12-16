#!/usr/bin/env python3
"""Reconcile the upstream obligation inventory against the Rust candidate (L15-03).

`parity/inventory/{command,flag,route,env}.json` is the measured upstream surface. This script
accounts for every item exactly once and gives it a status:

- `covered` — the whole group is accounted for by Rust code / a front-door command / a literal
  presence in the counterpart sources;
- `partial` — some items are present, the rest are an explicit reasoned gap;
- `gap` — none are present; the reason names the owning lane and its open item ids.

Coverage is a surface measure, not behavioral proof: a command is covered when its
`hermes_cli/subcommands/<module>.py` family is marked `yes` in `parity/CLI-COVERAGE.md`; a flag is
present when the Rust parser declares it (`--flag`, `pub flag:`, or `long = "flag"`); a route when
its path appears in a Rust server module; an env var when the name appears in the counterpart
sources. The header states this so a reader does not mistake it for a passing diff.

Usage:
  scripts/parity/reconcile-obligations.py [--write]

Exit: 0 written, 1 reconciliation mismatch, 2 unreadable input.
"""
from __future__ import annotations

import argparse
import collections
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib

FAMILIES = ("command", "flag", "route", "env")

# The front-door commands have an explicit lane; keyword scoring alone picks the wrong lane for
# common words (`tools` is mentioned by the media lane, `update` by cron/skills). Absent families
# keep the keyword scorer, which is why every row prints its lane.
CLI_LANES = {
    "chat": "L11", "config": "L2", "cron": "L8", "doctor": "L11", "gateway": "L9",
    "kanban": "L6", "logs": "L11", "mcp": "L6", "memory": "L10", "model": "L4",
    "models": "L4", "plugins": "L10", "pm": "L11", "profile": "L2", "project": "L11",
    "sessions": "L3", "setup": "L11", "skills": "L10", "status": "L11", "tools": "L6",
    "update": "L14",
}

SPECIAL_RATIONALE = {
    "optional-skills/": "optional-skill script content; the skills hub installs it, it is not a compiled front-door command",
    "skills/": "bundled skill script content; not a compiled front-door command",
    "evals/": "upstream evaluation harness; not shipped",
    "scripts/": "upstream installer/update scripts; the candidate evidence is scripts/install.sh, not these command surfaces",
    "pm/": "upstream package-manager scripts; the Rust `pm` command implements the front-door subset (L11-08)",
    "apps/": "desktop/mobile launcher assets; no Rust counterpart (L12-04)",
    "gateway/": "gateway ingress routes; a Rust gateway exists but route parity is L9-01",
    "plugins/": "plugin-provided dashboard routes; plugin host parity is L10-02",
    "hermes_cli/": "non-subcommand CLI modules; see the per-family rows",
    "acp_adapter/": "ACP adapter scripts; Rust `src/acp.rs` covers the editor protocol (L9-10), not these command surfaces",
    "agent/": "agent-internal command surfaces; the Rust agent loop exists, but these are not front-door commands",
    "evals/browser_use/": "evaluation harness; not shipped",
    "tests/": "upstream test suite; not shipped",
    "docker/": "container build assets; the candidate Dockerfile is the counterpart (L14-05)",
}


class Sources:
    """Read-once cache of candidate text, with query helpers."""

    TEXT_SUFFIXES = {".rs", ".json", ".yaml", ".yml", ".sh", ".toml", ".md"}

    def __init__(self, repo: Path):
        self.repo = repo
        self._files: dict[str, str] = {}

    def text(self, paths) -> str:
        chunks = []
        for path in paths:
            path = Path(path)
            if not path.is_absolute():
                path = self.repo / path
            if path.is_dir():
                for child in sorted(path.rglob("*")):
                    if child.is_file() and child.suffix in self.TEXT_SUFFIXES:
                        chunks.append(self.file(child))
            elif path.is_file() and path.suffix in self.TEXT_SUFFIXES:
                chunks.append(self.file(path))
        return "\n".join(chunks)

    def file(self, path: Path) -> str:
        key = str(path)
        if key not in self._files:
            self._files[key] = path.read_text(encoding="utf-8", errors="ignore")
        return self._files[key]


def pascal(name: str) -> str:
    return "".join(part.capitalize() for part in re.split(r"[-_]", name))


def extract_blocks(text: str, prefix: str) -> str:
    """Balanced `struct`/`enum` bodies whose type name starts with `prefix`."""
    chunks = []
    for match in re.finditer(r"(?:pub\s+)?(?:struct|enum)\s+([A-Z][A-Za-z0-9_]*)", text):
        if not match.group(1).startswith(prefix):
            continue
        brace = text.find("{", match.end())
        if brace < 0:
            continue
        depth = 0
        for index in range(brace, len(text)):
            if text[index] == "{":
                depth += 1
            elif text[index] == "}":
                depth -= 1
                if depth == 0:
                    chunks.append(text[brace : index + 1])
                    break
    return "\n".join(chunks)


def cli_scope(repo: Path, sources: Sources, family: str) -> str:
    """The Rust parser text that owns a CLI family."""
    chunks = []
    pascal_name = pascal(family)
    cli_rs = repo / "src" / "cli.rs"
    if cli_rs.is_file():
        chunks.append(extract_blocks(sources.file(cli_rs), pascal_name))
    for candidate in (repo / "src" / "cli" / f"{family}.rs",):
        if candidate.is_file():
            chunks.append(sources.file(candidate))
    chunks.append(sources.text([repo / "src" / "cli" / "frontdoor.rs"]))
    return "\n".join(chunks)


def site_top(site: str) -> str:
    clean = site.split(":")[0]
    first = clean.split("/")[0]
    return first + "/" if "/" in clean else first


def site_module(site: str) -> str | None:
    clean = site.split(":")[0]
    if clean.startswith("hermes_cli/subcommands/"):
        name = clean.split("/")[2]
        if name.endswith(".py"):
            return name[:-3]
    return None


def scope_for_site(repo: Path, sources: Sources, site: str, family: str, coverage_by_module):
    """(text, description) for the candidate code that owns a non-CLI item site."""
    module = site_module(site)
    if module:
        alias = lib.UPSTREAM_ALIASES.get(module, module)
        row = coverage_by_module.get(module)
        covered = row["covered"] if row else False
        if not covered:
            return "", f"no Rust `{alias}` command", False
        return cli_scope(repo, sources, alias), f"Rust CLI `{alias}`", covered
    top = site_top(site)
    stem = Path(site.split(":")[0]).stem
    candidates = [
        repo / "src" / f"{stem}.rs",
        repo / "src" / "cli" / f"{stem}.rs",
        repo / "src" / stem,
    ]
    if top == "hermes_cli":
        candidates += [
            repo / "src" / "cli.rs",
            repo / "src" / "cli",
            repo / "src" / "config.rs",
            repo / "src" / "home.rs",
            repo / "src" / "operations.rs",
            repo / "src" / "web_server.rs",
            repo / "src" / "dashboard.rs",
            repo / "src" / "plugins.rs",
            repo / "src" / "skills_hub.rs",
            repo / "src" / "provider",
            repo / "src" / "tools",
        ]
    elif top == "tools":
        candidates += [repo / "src" / "tools" / f"{stem}.rs", repo / "src" / "tools.rs"]
    else:
        candidates += [repo / path for path in lib.resolve_counterparts(top, repo)]
    existing = [path for path in candidates if path.exists()]
    return sources.text(existing), ", ".join(lib.repo_relative(path, repo) for path in existing) or "", False


def flag_present(flag: str, text: str, detail: str | None = None) -> bool:
    if not text:
        return False
    if flag in ("--help", "-h"):
        return "clap" in text
    if not flag.startswith("--"):
        return flag in text
    name = flag[2:]
    snake = name.replace("-", "_")
    patterns = [
        re.escape(flag),
        r"(?:pub\s+)?" + re.escape(snake) + r"\s*:",
        r'long\s*=\s*"' + re.escape(name) + r'"',
        r'long\s*=\s*"' + re.escape(snake) + r'"',
    ]
    if detail and detail.startswith("--"):
        patterns.append(re.escape(detail))
    return any(re.search(pattern, text) for pattern in patterns)


def env_present(name: str, text: str) -> bool:
    return bool(name) and re.search(r"\b" + re.escape(name) + r"\b", text) is not None


def route_present(route: str, text: str) -> bool:
    path = route.split(" ", 1)[1] if " " in route else route
    if path in text:
        return True
    # `{param}` routes never match a Rust literal; a static prefix of at least two segments is
    # the strongest safe check without parsing the router.
    static = []
    for segment in path.split("/"):
        if not segment or segment.startswith("{") or ":" in segment:
            break
        static.append(segment)
    return len(static) >= 2 and "/" + "/".join(static) in text


def lane_text(checklist, key: str, forced: str | None = None) -> tuple[str, list]:
    """The lane(s) that name a family in their oracle line or item title.

    Word boundaries treat `_` and `-` as separators, so `config` matches
    `config_route_guard` but not `configuration`; the plural stem is also tried so `sessions`
    matches `session_*.py`. Only the highest-scoring lane(s) are returned, to keep reasons readable.
    """
    key = key.rstrip("/")
    if forced:
        lane = checklist.lane(forced)
        if lane:
            return f"{lane.id} {lane.done}/{lane.total}", lane.open_items()
    stems = [key]
    if key.endswith("s"):
        stems.append(key[:-1])
    scored = []
    for lane in checklist.lanes:
        score = 0
        for stem in stems:
            pattern = re.compile(r"(?<![A-Za-z0-9])" + re.escape(stem) + r"(?![A-Za-z0-9])", re.I)
            score += len(pattern.findall(lane.oracle))
            score += sum(1 for item in lane.items if pattern.search(item.title))
        if score:
            scored.append((score, lane))
    if not scored:
        return "—", []
    best = max(score for score, _ in scored)
    lanes = [lane for score, lane in scored if score == best][:2]
    return ", ".join(f"{lane.id} {lane.done}/{lane.total}" for lane in lanes), [
        item for lane in lanes for item in lane.open_items()
    ]


def reason_for(status: str, covered: int, total: int, detail: str, lanes: str, open_items, fallback: str) -> str:
    if status == "covered":
        return f"all {total}/{total} present in {detail or 'the Rust counterpart'}"
    if fallback:
        base = fallback
    elif detail:
        base = f"{covered}/{total} present in {detail}"
    else:
        base = f"{covered}/{total} present; no Rust counterpart"
    if lanes != "—" and open_items:
        base += f"; lane {lanes} open: {lib.item_refs(open_items)}"
    elif lanes != "—":
        base += f"; lane {lanes} has no open item"
    else:
        base += "; no checklist lane names this unit"
    return base


def status_for(covered: int, total: int) -> str:
    if total and covered == total:
        return "covered"
    if covered == 0:
        return "gap"
    return "partial"


def main() -> int:
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--check", action="store_true")
    parser.add_argument("--repo", type=Path, default=lib.REPO)
    parser.add_argument("--upstream", type=Path, default=lib.DEFAULT_UPSTREAM)
    parser.add_argument("--checklist", type=Path, default=lib.REPO / "PORT-CHECKLIST.md")
    parser.add_argument("--coverage", type=Path, default=lib.REPO / "parity" / "CLI-COVERAGE.md")
    args = parser.parse_args()

    repo = args.repo.resolve()
    checklist = lib.parse_checklist(args.checklist)
    coverage = lib.parse_cli_coverage(args.coverage)
    coverage_by_module = {
        module: coverage.get(lib.UPSTREAM_ALIASES.get(module, module), {})
        for module in lib.upstream_subcommands(args.upstream)
    }
    sources = Sources(repo)
    inventory = {
        family: json.loads((repo / "parity" / "inventory" / f"{family}.json").read_text(encoding="utf-8"))
        for family in FAMILIES
    }
    problems: list[str] = []
    expected_rows = len(coverage_by_module)
    if len(coverage) != expected_rows:
        problems.append(
            f"CLI-COVERAGE.md has {len(coverage)} rows, expected {expected_rows}"
        )
    rust_commands = set(lib.rust_commands(repo / "src" / "cli.rs"))
    for module, row in coverage_by_module.items():
        alias = lib.UPSTREAM_ALIASES.get(module, module)
        actual = alias in rust_commands
        if actual != bool(row.get("covered")):
            problems.append(
                f"CLI-COVERAGE says {alias}={'yes' if row.get('covered') else 'no'} "
                f"but src/cli.rs {'has' if actual else 'lacks'} that command"
            )

    # ---------------------------------------------------------------- CLI families
    cli_rows = []
    for module in sorted(coverage_by_module):
        alias = lib.UPSTREAM_ALIASES.get(module, module)
        row = coverage_by_module[module]
        scope = cli_scope(repo, sources, alias) if row.get("covered") else ""
        command_items = [
            item
            for item in inventory["command"]["items"]
            if site_module(item["site"]) == module
        ]
        flag_items = [
            item for item in inventory["flag"]["items"] if site_module(item["site"]) == module
        ]
        command_covered = len(command_items) if row.get("covered") else 0
        flag_covered = sum(1 for item in flag_items if flag_present(item["name"], scope, item.get("detail")))
        command_status = status_for(command_covered, len(command_items)) if command_items else ("covered" if row.get("covered") else "gap")
        flag_status = status_for(flag_covered, len(flag_items)) if flag_items else ("covered" if row.get("covered") else "gap")
        statuses = {command_status, flag_status}
        status = "covered" if statuses == {"covered"} else "gap" if statuses == {"gap"} else "partial"
        lanes, open_items = lane_text(checklist, alias, CLI_LANES.get(alias))
        bits = [f"front door: {'yes' if row.get('covered') else 'no'}"]
        if flag_items:
            bits.append(f"flags {flag_covered}/{len(flag_items)}")
        if command_items:
            bits.append(f"commands {command_covered}/{len(command_items)}")
        if not row.get("covered"):
            bits.append("CLI-COVERAGE records the family as absent")
        reason = "; ".join(bits)
        if lanes != "—" and open_items:
            reason += f"; lane {lanes} open: {lib.item_refs(open_items, 2)}"
        cli_rows.append(
            {
                "family": alias,
                "module": module,
                "command_items": len(command_items),
                "command_covered": command_covered,
                "flag_items": len(flag_items),
                "flag_covered": flag_covered,
                "status": status,
                "lanes": lanes,
                "reason": reason,
            }
        )

    # ---------------------------------------------------------------- non-CLI groups
    def grouped(family: str, site_filter) -> dict[str, list[dict]]:
        groups: dict[str, list[dict]] = collections.defaultdict(list)
        for item in inventory[family]["items"]:
            module = site_module(item["site"])
            if family in ("command", "flag") and module in coverage_by_module:
                continue
            key = site_top(item["site"])
            if item.get("unit") and key == "None/":
                key = "(unattributed)/"
            if site_filter and not site_filter(item):
                continue
            groups[key].append(item)
        return groups

    other_command = grouped("command", None)
    other_flag = grouped("flag", None)
    routes = grouped("route", None)
    envs = grouped("env", None)

    def unit_rows(family: str, groups: dict[str, list[dict]]) -> list[dict]:
        rows = []
        for unit, items in sorted(groups.items(), key=lambda pair: (-len(pair[1]), pair[0])):
            if family == "command":
                covered = 0
                detail = ""
                check = ""
                fallback = SPECIAL_RATIONALE.get(unit, "not a front-door command site")
                if not fallback:
                    fallback = "internal/script command surface; not a front-door command"
            elif family == "flag":
                scopes = [
                    (scope_for_site(repo, sources, item["site"], family, coverage_by_module), item)
                    for item in items
                ]
                covered = sum(
                    1
                    for (scope_text, _, _), item in scopes
                    if flag_present(item["name"], scope_text, item.get("detail"))
                )
                detail = scopes[0][0][1] if scopes else ""
                fallback = "" if detail else "no Rust counterpart for this unit"
                fallback = SPECIAL_RATIONALE.get(unit, fallback)
                check = ""
            elif family == "route":
                server = sources.text(
                    [
                        repo / "src" / "web_server.rs",
                        repo / "src" / "gateway.rs",
                        repo / "src" / "dashboard.rs",
                        repo / "src" / "acp.rs",
                        repo / "src" / "mcp.rs",
                        repo / "src" / "plugins.rs",
                        repo / "src" / "platforms",
                    ]
                )
                covered = sum(1 for item in items if route_present(item["name"], server))
                detail = "src/web_server.rs, src/gateway.rs, src/dashboard.rs, src/acp.rs, src/mcp.rs, src/plugins.rs, src/platforms/"
                fallback = "" if covered else SPECIAL_RATIONALE.get(unit, "route not served by a Rust server module")
                check = ""
            else:
                scope_text, detail, _ = scope_for_site(repo, sources, items[0]["site"], family, coverage_by_module)
                covered = sum(1 for item in items if env_present(item["name"], scope_text))
                fallback = "" if detail else "no Rust counterpart for this unit"
                fallback = SPECIAL_RATIONALE.get(unit, fallback)
                check = ""
            status = status_for(covered, len(items))
            lanes, open_items = lane_text(checklist, unit)
            reason = reason_for(status, covered, len(items), detail, lanes, open_items, fallback)
            if unit in SPECIAL_RATIONALE:
                reason = SPECIAL_RATIONALE[unit] + (f"; {covered}/{len(items)} present" if detail else "") + (
                    f"; lane {lanes} open: {lib.item_refs(open_items, 2)}" if lanes != "—" and open_items else ""
                )
            rows.append(
                {
                    "unit": unit,
                    "total": len(items),
                    "covered": covered,
                    "status": status,
                    "lanes": lanes,
                    "reason": reason,
                }
            )
        return rows

    command_rows = unit_rows("command", other_command)
    flag_rows = unit_rows("flag", other_flag)
    route_rows = unit_rows("route", routes)
    env_rows = unit_rows("env", envs)

    # ---------------------------------------------------------------- account for every item
    def family_totals(cli_covered: int, cli_total: int, rows: list[dict], total: int) -> tuple[int, int]:
        return cli_covered + sum(row["covered"] for row in rows), cli_total + sum(row["total"] for row in rows)

    accounted = {
        "command": len(inventory["command"]["items"])
        == sum(row["command_items"] for row in cli_rows) + sum(row["total"] for row in command_rows),
        "flag": len(inventory["flag"]["items"])
        == sum(row["flag_items"] for row in cli_rows) + sum(row["total"] for row in flag_rows),
        "route": len(inventory["route"]["items"]) == sum(row["total"] for row in route_rows),
        "env": len(inventory["env"]["items"]) == sum(row["total"] for row in env_rows),
    }
    for family, ok in accounted.items():
        if not ok:
            problems.append(f"{family}: grouped item counts do not equal inventory total")

    totals = {}
    totals["command"] = family_totals(
        sum(row["command_covered"] for row in cli_rows),
        sum(row["command_items"] for row in cli_rows),
        command_rows,
        inventory["command"]["total"],
    )
    totals["flag"] = family_totals(
        sum(row["flag_covered"] for row in cli_rows),
        sum(row["flag_items"] for row in cli_rows),
        flag_rows,
        inventory["flag"]["total"],
    )
    totals["route"] = (sum(row["covered"] for row in route_rows), sum(row["total"] for row in route_rows))
    totals["env"] = (sum(row["covered"] for row in env_rows), sum(row["total"] for row in env_rows))

    lines = [
        lib.generated_notice("reconcile-obligations.py"),
        "# Obligations reconciled — upstream inventory vs the Rust candidate (L15-03)",
        "",
        "Every item in `parity/inventory/{command,flag,route,env}.json` is counted exactly once below.",
        "Coverage is a **surface** measure, not behavioral proof:",
        "",
        "- **command** — covered when its `hermes_cli/subcommands/<module>.py` family is `yes` in `parity/CLI-COVERAGE.md`; every other site is a reasoned gap (internal/script command, not a front door).",
        "- **flag** — present when the owning Rust parser declares it (`--flag`, `pub flag:`, or `long = \"flag\"`, including the inventory's alias spelling).",
        "- **route** — present when the path (or a static two-segment prefix) appears in a Rust server module.",
        "- **env** — present when the variable name appears in the counterpart sources for its site.",
        "",
        f"- Upstream pin: `{lib.json_load(lib.PIN_PATH)['tag']}` `{lib.json_load(lib.PIN_PATH)['commit']}` (`parity/UPSTREAM-PIN.json`)",
        f"- CLI families: **{len(cli_rows)}**; Rust front door present: **{sum(1 for row in cli_rows if coverage_by_module[row['module']].get('covered'))}**; families with at least one flag present: **{sum(1 for row in cli_rows if row['flag_covered'])}**",
        f"- Totals: command **{totals['command'][0]}/{totals['command'][1]}**, flag **{totals['flag'][0]}/{totals['flag'][1]}**, route **{totals['route'][0]}/{totals['route'][1]}**, env **{totals['env'][0]}/{totals['env'][1]}**",
        "",
        "Regenerate: `scripts/parity/reconcile-obligations.py --write`",
        "",
        "## Totals",
        "",
    ]
    rows = [
        [
            family,
            f"{inventory[family]['total']:,}",
            f"{sum(row['command_items' if family == 'command' else 'flag_items'] for row in cli_rows):,}"
            if family in ("command", "flag")
            else "—",
            f"{sum(row['total'] for row in {'command': command_rows, 'flag': flag_rows, 'route': route_rows, 'env': env_rows}[family]):,}",
            f"{totals[family][0]:,}/{totals[family][1]:,}",
            "yes" if accounted[family] else "NO",
        ]
        for family in FAMILIES
    ]
    lines += [
        lib.md_table(["Family", "Inventory", "CLI-family items", "Other-site items", "Present", "Balanced"], rows),
        "",
    ]
    if not all(accounted.values()):
        lines += ["**Every item is not accounted for; see `RECONCILE_FAIL` below.**", ""]

    lines += ["## CLI families (command + flag inventory)", ""]
    rows = [
        [
            f"`{row['family']}`",
            f"`{row['module']}.py`",
            "yes" if coverage_by_module[row["module"]].get("covered") else "no",
            f"{row['command_covered']}/{row['command_items']}" if row["command_items"] else "—",
            f"{row['flag_covered']}/{row['flag_items']}" if row["flag_items"] else "—",
            row["status"],
            row["lanes"],
            row["reason"],
        ]
        for row in cli_rows
    ]
    lines += [
        lib.md_table(
            ["Family", "Module", "Front door", "Commands present", "Flags present", "Status", "Lane", "Reason"],
            rows,
        ),
        "",
    ]

    def section(title: str, rows: list[dict], key: str) -> None:
        lines.extend([f"## {title}", ""])
        lines.append(
            lib.md_table(
                [key, "Items", "Present", "Status", "Lane", "Reason"],
                [
                    [f"`{row['unit']}`", row["total"], row["covered"], row["status"], row["lanes"], row["reason"]]
                    for row in rows
                ],
            )
        )
        lines.append("")

    section("Command sites outside the front door", command_rows, "Site")
    section("Flag sites outside the front door", flag_rows, "Site")
    section("HTTP routes", route_rows, "Site")
    section("Environment variables", env_rows, "Site")

    text = "\n".join(lines).rstrip() + "\n"
    if args.check:
        out = repo / "parity" / "OBLIGATIONS-RECONCILED.md"
        current = out.read_text(encoding="utf-8") if out.is_file() else ""
        if current != text:
            print(
                f"RECONCILE_DRIFT {out} is not the generated reconciliation; "
                "run scripts/parity/reconcile-obligations.py --write",
                file=sys.stderr,
            )
            return 1
        print(
            "RECONCILE_OK "
            f"command={totals['command'][0]}/{totals['command'][1]} "
            f"flag={totals['flag'][0]}/{totals['flag'][1]} "
            f"route={totals['route'][0]}/{totals['route'][1]} "
            f"env={totals['env'][0]}/{totals['env'][1]}"
        )
        return 0
    if args.write:
        changed = lib.write_if_changed(repo / "parity" / "OBLIGATIONS-RECONCILED.md", text)
        print(
            f"RECONCILE {'wrote' if changed else 'unchanged'} "
            f"command={totals['command'][0]}/{totals['command'][1]} "
            f"flag={totals['flag'][0]}/{totals['flag'][1]} "
            f"route={totals['route'][0]}/{totals['route'][1]} "
            f"env={totals['env'][0]}/{totals['env'][1]}"
        )
    else:
        print(text)
    if problems or not all(accounted.values()):
        for problem in problems:
            print(f"RECONCILE_FAIL {problem}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
