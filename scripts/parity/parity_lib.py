#!/usr/bin/env python3
"""Shared readers for the generated parity records.

Everything under `parity/` that is generated (PORT-MAP.md, RULES.md,
OBLIGATIONS-RECONCILED.md, UPSTREAM-PIN.json, AUDIT.md, NON-FUNCTIONAL.json) reads the same three
sources: `PORT-CHECKLIST.md`, the pinned upstream tree and the candidate sources. Keeping the
parsing here means the documents cannot disagree about what the checklist or the tree says.

No third-party imports; this runs under the system python3.
"""
from __future__ import annotations

import fnmatch
import glob
import json
import os
import re
import subprocess
from dataclasses import dataclass, field
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEFAULT_UPSTREAM = Path(
    os.environ.get(
        "HERMES_UPSTREAM",
        str(Path.home() / "DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.8"),
    )
)
PIN_PATH = REPO / "parity" / "UPSTREAM-PIN.json"
UPSTREAM_TAG = "v1.0.8"

LANE_RE = re.compile(r"^## (L\d+) [—\-]+ (.*)$")
ITEM_RE = re.compile(
    r"^- \[( |x)\] \*\*(L\d+-\d+)[^*]*\*\*(.*?)(?=^- \[|\Z)", re.M | re.S
)
TOKEN_RE = re.compile(r"`([^`]+)`")


# --------------------------------------------------------------------------- checklist


@dataclass
class ChecklistItem:
    id: str
    checked: bool
    title: str
    body: str
    ev: str

    @property
    def text(self) -> str:
        return f"{self.title} {self.body}"


@dataclass
class Lane:
    id: str
    scope: str
    oracle: str = ""
    items: list[ChecklistItem] = field(default_factory=list)

    @property
    def done(self) -> int:
        return sum(1 for item in self.items if item.checked)

    @property
    def total(self) -> int:
        return len(self.items)

    @property
    def fully_closed(self) -> bool:
        return bool(self.items) and all(item.checked for item in self.items)

    def open_items(self) -> list[ChecklistItem]:
        return [item for item in self.items if not item.checked]

    def items_matching(self, *keywords: str) -> list[ChecklistItem]:
        words = [word.lower() for word in keywords if word]
        return [item for item in self.items if any(word in item.text.lower() for word in words)]


@dataclass
class Checklist:
    lanes: list[Lane]
    items: list[ChecklistItem]

    def lane(self, lane_id: str) -> Lane | None:
        for lane in self.lanes:
            if lane.id == lane_id:
                return lane
        return None

    def lanes_matching(self, *keywords: str) -> list[Lane]:
        words = [word.lower() for word in keywords if word]
        out = []
        for lane in self.lanes:
            if any(word in lane.oracle.lower() or any(word in i.text.lower() for i in lane.items) for word in words):
                out.append(lane)
        return out


def parse_checklist(path: Path = REPO / "PORT-CHECKLIST.md") -> Checklist:
    text = path.read_text(encoding="utf-8")
    parts = re.split(r"^## (L\d+) [—\-]+ (.*)$", text, flags=re.M)
    lanes: list[Lane] = []
    items: list[ChecklistItem] = []
    for index in range(1, len(parts), 3):
        lane_id, scope, body = parts[index], parts[index + 1].strip(), parts[index + 2]
        oracle = ""
        match = re.search(r"^Oracle:(.*?)(?=\n\n)", body, re.M | re.S)
        if match:
            oracle = match.group(1).strip()
        lane = Lane(id=lane_id, scope=scope, oracle=oracle)
        for match in ITEM_RE.finditer(body):
            rest = match.group(3)
            first_line = rest.strip().split("\n", 1)[0]
            title = re.sub(r"^[—\-]+\s*", "", first_line).strip()
            ev_match = re.search(r"\*\*ev:\*\*(.*)$", rest, re.S)
            ev = ev_match.group(1).strip() if ev_match else ""
            item = ChecklistItem(
                id=match.group(2),
                checked=match.group(1) == "x",
                title=title,
                body=rest.strip(),
                ev=ev,
            )
            lane.items.append(item)
            items.append(item)
        lanes.append(lane)
    return Checklist(lanes=lanes, items=items)


def oracle_tokens(lane: Lane) -> list[str]:
    """Backticked path-ish tokens in a lane's Oracle line.

    The line also names Rust seams and state names (`clarify`, `run`, `not_implemented`); those
    resolve to nothing on disk and are dropped by the caller.
    """
    out: list[str] = []
    for token in TOKEN_RE.findall(lane.oracle):
        token = token.strip()
        if not token or " " in token:
            continue
        if (
            "/" in token
            or token == "Dockerfile"
            or re.search(r"\.(py|sh|yml|yaml|md|json|txt)$", token)
            or (token.endswith("*") and "_" in token)
        ):
            out.append(token)
    return out


# --------------------------------------------------------------------------- upstream


def git_rev(upstream: Path, rev: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(upstream), "rev-parse", rev],
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    if result.returncode != 0:
        raise RuntimeError(
            f"cannot read {rev} from {upstream}: {result.stderr.strip() or result.returncode}"
        )
    return result.stdout.strip()


def git_status(upstream: Path) -> str:
    result = subprocess.run(
        ["git", "-C", str(upstream), "status", "--porcelain", "--untracked-files=no"],
        capture_output=True,
        text=True,
        check=False,
        timeout=180,
    )
    if result.returncode != 0:
        raise RuntimeError(f"cannot read git status from {upstream}: {result.stderr.strip()}")
    return result.stdout.strip()


def read_checklist_pin(path: Path) -> dict[str, str]:
    text = path.read_text(encoding="utf-8")
    commit = re.search(r"commit\s*`([0-9a-f]{40})`", text)
    tree = re.search(r"tree\s*`([0-9a-f]{40})`", text)
    return {
        "commit": commit.group(1) if commit else "",
        "tree": tree.group(1) if tree else "",
    }


def gather_upstream_pin(upstream: Path, checklist_path: Path) -> dict:
    """Measured commit/tree/cleanliness of the local snapshot; no network fetch."""
    commit = git_rev(upstream, "HEAD")
    tree = git_rev(upstream, "HEAD^{tree}")
    tag_commit = git_rev(upstream, f"{UPSTREAM_TAG}^{{commit}}")
    status = git_status(upstream)
    result = subprocess.run(
        ["git", "-C", str(upstream), "ls-files", "*.py"],
        capture_output=True,
        text=True,
        check=False,
        timeout=120,
    )
    python_files = sum(1 for line in result.stdout.splitlines() if line.strip()) if result.returncode == 0 else 0
    return {
        "tag": UPSTREAM_TAG,
        "commit": commit,
        "tree": tree,
        "tag_commit": tag_commit,
        "clean": not status,
        "dirty_entries": status.splitlines()[:20],
        "checklist": read_checklist_pin(checklist_path),
        "tracked_python_files": python_files,
    }


def pin_problems(measured: dict, pin: dict) -> list[str]:
    out = []
    if measured["tag_commit"] != measured["commit"]:
        out.append(f"HEAD {measured['commit']} is not tag {UPSTREAM_TAG} ({measured['tag_commit']})")
    if not measured["clean"]:
        out.append(f"snapshot is dirty ({len(measured['dirty_entries'])} entries)")
    if pin.get("commit") != measured["commit"]:
        out.append(f"pin commit {pin.get('commit')} != snapshot {measured['commit']}")
    if pin.get("tree") != measured["tree"]:
        out.append(f"pin tree {pin.get('tree')} != snapshot {measured['tree']}")
    checklist = measured["checklist"]
    if checklist["commit"] != measured["commit"]:
        out.append(
            f"PORT-CHECKLIST.md commit {checklist['commit'] or '(missing)'} != snapshot {measured['commit']}"
        )
    if checklist["tree"] != measured["tree"]:
        out.append(
            f"PORT-CHECKLIST.md tree {checklist['tree'] or '(missing)'} != snapshot {measured['tree']}"
        )
    return out


def upstream_matches(upstream: Path, token: str) -> list[Path]:
    """Resolve an oracle token to upstream paths.

    Bare names (`profiles*.py`, `managed_scope.py`) are searched anywhere in the tree because the
    checklist abbreviates the `hermes_cli/` prefix; tokens with a slash are resolved from the root,
    like a shell glob.
    """
    if not upstream.is_dir():
        return []
    if token.startswith("~") or token.startswith("/"):
        return []
    if "/" in token:
        raw = glob.glob(str(upstream / token))
        if not raw and token.endswith("/") and token.count("/") == 1:
            name = token.rstrip("/")
            raw = glob.glob(str(upstream / "**" / name), recursive=True)
            raw = [Path(path) for path in raw if Path(path).is_dir()]
    else:
        raw = glob.glob(str(upstream / "**" / token), recursive=True)
    return sorted(Path(path) for path in raw)


def upstream_file_count(path: Path) -> tuple[int, int]:
    """(python files, all files) under a matched path, ignoring caches."""
    if path.is_file():
        return (1 if path.suffix == ".py" else 0, 1)
    py = total = 0
    for root, dirs, files in os.walk(path):
        dirs[:] = [d for d in dirs if d not in {"__pycache__", ".git", "node_modules"}]
        for name in files:
            total += 1
            if name.endswith(".py"):
                py += 1
    return py, total


# --------------------------------------------------------------------------- candidate map

# Ordered, first match wins. Keys are oracle tokens (or top-level units). Values are
# repository-relative paths; a missing path is reported as absent, never invented.
COUNTERPARTS: list[tuple[str, list[str]]] = [
    # hermes_cli sub-families first (a directory rule below would be too broad)
    ("hermes_cli/config*", ["src/config.rs", "src/config_defaults.yaml"]),
    ("hermes_cli/models*", ["src/provider/catalog.rs", "src/cli/models.rs"]),
    ("hermes_cli/model*", ["src/cli/models.rs", "src/provider/catalog.rs"]),
    ("hermes_cli/plugin*", ["src/plugins.rs", "src/cli.rs"]),
    ("hermes_cli/skills_hub*", ["src/skills_hub.rs"]),
    ("hermes_cli/session_*", ["src/persistence.rs", "src/cli.rs"]),
    ("hermes_cli/web_server*", ["src/web_server.rs"]),
    ("hermes_cli/update_*", ["src/cli.rs", "src/operations.rs"]),
    ("hermes_cli/main.py", ["src/cli.rs", "src/main.rs"]),
    ("hermes_cli/dashboard_*", ["src/dashboard.rs"]),
    ("hermes_cli/container_boot*", ["src/main.rs", "src/util.rs"]),
    # tool sub-families
    ("tools/terminal_*", ["src/terminal.rs", "src/terminal/"]),
    ("tools/process_registry*", ["src/tools/process.rs"]),
    ("tools/tts_*", ["src/speech.rs"]),
    ("tools/vision_tools*", ["src/media.rs"]),
    ("tools/image_generation*", ["src/media.rs"]),
    ("tools/video_generation_tool*", ["src/media.rs"]),
    ("tools/*", ["src/tools.rs", "src/tools/"]),
    ("agent/tool_executor*", ["src/tools.rs", "src/agent.rs"]),
    # top-level families
    ("hermes_constants*", ["src/util.rs"]),
    ("hermes_scope*", ["src/util.rs"]),
    ("hermes_time*", ["src/util.rs"]),
    ("hermes_logging*", ["src/util.rs"]),
    ("hermes_yaml*", ["src/util.rs"]),
    ("hermes_dir_acl*", ["src/util.rs"]),
    ("hermes_state*", ["src/persistence.rs", "src/util.rs"]),
    ("process_identity*", ["src/util.rs"]),
    ("storage_errors*", ["src/persistence.rs", "src/util.rs"]),
    ("storage_limits*", ["src/persistence.rs"]),
    ("storage_user_copy*", ["src/persistence.rs"]),
    ("sqlite_*", ["src/persistence.rs"]),
    ("utils/*", ["src/util.rs"]),
    ("profiles*", ["src/home.rs", "src/profile_lifecycle.rs", "src/config.rs"]),
    ("profile_*", ["src/home.rs", "src/profile_lifecycle.rs", "src/cli.rs"]),
    ("managed_scope*", ["src/config.rs"]),
    ("config_backends*", ["src/config.rs"]),
    ("persistence/*", ["src/persistence.rs"]),
    ("persistence_assembly*", ["src/persistence.rs"]),
    ("lineage_adoption*", ["src/persistence.rs"]),
    ("hermes_bootstrap*", ["src/main.rs", "src/util.rs"]),
    ("hermes_startup_watchdog*", ["src/gateway.rs"]),
    ("registration_lifecycle*", ["src/plugins.rs", "src/provider.rs"]),
    ("session_rules/*", ["src/session_rules.rs"]),
    ("session_*", ["src/persistence.rs"]),
    ("providers/*", ["src/provider.rs", "src/provider/"]),
    ("provider*", ["src/provider.rs", "src/provider/"]),
    ("model_tools*", ["src/provider.rs"]),
    ("auth_*", ["src/provider/auth.rs"]),
    ("runtime_provider*", ["src/provider.rs"]),
    ("run_agent*", ["src/agent.rs"]),
    ("agent/*", ["src/agent.rs"]),
    ("trajectory_compressor*", ["src/compress.rs"]),
    ("toolsets*", ["src/tools/catalogue.rs"]),
    ("toolset_distributions*", ["src/tools/catalogue.rs"]),
    ("terminal_backends/*", ["src/terminal.rs", "src/terminal/"]),
    ("cron/*", ["src/cron.rs", "src/cron/"]),
    ("gateway/*", ["src/gateway.rs"]),
    ("tui_gateway/*", ["src/gateway.rs"]),
    ("acp_adapter/*", ["src/acp.rs"]),
    ("bots/*", ["src/platforms.rs", "src/platforms/"]),
    ("plugins/*", ["src/plugins.rs"]),
    ("plugin-catalog/*", ["src/plugins.rs"]),
    ("skills_hub*", ["src/skills_hub.rs"]),
    ("memory_setup*", ["src/tools/memory.rs"]),
    ("memory_oauth*", ["src/tools/memory.rs"]),
    ("cli.py", ["src/cli.rs"]),
    ("hermes_cli/*", ["src/cli.rs", "src/cli/"]),
    ("dashboard_*", ["src/dashboard.rs"]),
    ("speech/*", ["src/speech.rs"]),
    ("scripts/install.sh", ["scripts/install.sh"]),
    ("setup-hermes.sh", ["scripts/install.sh"]),
    ("pm/*", ["src/operations.rs"]),
    ("Dockerfile", ["Dockerfile"]),
    ("docker-compose*", []),
    ("nix/*", []),
    ("windows_*", []),
    ("apps/*", []),
    ("web/*", []),
    ("ui-tui/*", []),
    ("approval/*", ["src/approval.rs"]),
    ("browser/*", ["src/browser.rs"]),
    ("hermes_platform/*", ["src/platforms.rs", "src/platforms/"]),
    ("skills/*", ["src/skills_hub.rs"]),
    ("optional-skills/*", []),
    ("evals/*", []),
]

# Counterparts that are not named after the upstream unit but are the only Rust home for it.
UNIT_ALIASES = {
    "hermes_cli": ["src/cli.rs", "src/cli/"],
    "agent": ["src/agent.rs"],
    "approval": ["src/approval.rs"],
    "apps": [],
    "browser": ["src/browser.rs"],
    "cron": ["src/cron.rs", "src/cron/"],
    "evals": [],
    "gateway": ["src/gateway.rs"],
    "hermes_platform": ["src/platforms.rs", "src/platforms/"],
    "optional-skills": [],
    "persistence": ["src/persistence.rs"],
    "plugins": ["src/plugins.rs"],
    "pm": ["src/operations.rs"],
    "providers": ["src/provider.rs", "src/provider/"],
    "session_rules": ["src/session_rules.rs"],
    "skills": ["src/skills_hub.rs"],
    "speech": ["src/speech.rs"],
    "terminal_backends": ["src/terminal.rs", "src/terminal/"],
    "tools": ["src/tools.rs", "src/tools/"],
    "tui_gateway": ["src/gateway.rs"],
    "utils": ["src/util.rs"],
    "acp_adapter": ["src/acp.rs"],
    "bots": ["src/platforms.rs", "src/platforms/"],
}


def _matches_family(family: str, pattern: str) -> bool:
    if fnmatch.fnmatchcase(family, pattern):
        return True
    if pattern.endswith("/*") and family.startswith(pattern[:-1]):
        return True
    if pattern.endswith("/*") and family + "/" == pattern[:-1]:
        return True
    return False


def family_stem(family: str) -> str:
    token = family.rstrip("/")
    token = token.rsplit("/", 1)[-1]
    token = token.replace("*", "")
    token = re.sub(r"\.(py|sh|yml|yaml|md|json|txt)$", "", token)
    token = token.strip("_")
    return token


def resolve_counterparts(family: str, repo: Path = REPO) -> list[str]:
    """Existing candidate paths that implement an upstream family, in table order."""
    candidates: list[str] = []
    for pattern, paths in COUNTERPARTS:
        if _matches_family(family, pattern):
            candidates = paths
            break
    if not candidates:
        unit = family.rstrip("/").split("/", 1)[0]
        candidates = list(UNIT_ALIASES.get(unit, []))
    if not candidates:
        stem = family_stem(family)
        if stem:
            for candidate in (
                f"src/{stem}.rs",
                f"src/{stem}/",
                f"src/{stem.rstrip('s')}.rs",
                f"src/{stem.rstrip('s')}/",
            ):
                if (repo / candidate).exists():
                    candidates.append(candidate)
    out: list[str] = []
    for candidate in candidates:
        if (repo / candidate).exists() and candidate not in out:
            out.append(candidate)
    return out


# --------------------------------------------------------------------------- CLI surface


def rust_commands(cli_rs: Path) -> list[str]:
    text = cli_rs.read_text(encoding="utf-8")
    match = re.search(r"pub enum Command \{(.*?)\n\}", text, re.S)
    if not match:
        raise SystemExit(f"cannot find `pub enum Command` in {cli_rs}")
    names: list[str] = []
    for line in match.group(1).splitlines():
        line = line.strip()
        variant = re.match(r"([A-Z][A-Za-z0-9]*)\s*[(,]", line) or re.match(
            r"([A-Z][A-Za-z0-9]*)\s*$", line
        )
        if variant:
            names.append(kebab(variant.group(1)))
    return names


def rust_subcommands(cli_rs: Path) -> dict[str, list[str]]:
    text = cli_rs.read_text(encoding="utf-8")
    out: dict[str, list[str]] = {}
    for match in re.finditer(r"pub enum (\w+Command) \{(.*?)\n\}", text, re.S):
        name = kebab(match.group(1)).replace("-command", "")
        variants = []
        for line in match.group(2).splitlines():
            variant = re.match(r"\s*([A-Z][A-Za-z0-9]*)", line)
            if variant:
                variants.append(kebab(variant.group(1)))
        out[name] = variants
    return out


def kebab(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower()


UPSTREAM_ALIASES = {"import_cmd": "import", "computer_use_screen": "computer-use"}


def upstream_subcommands(upstream: Path) -> list[str]:
    directory = upstream / "hermes_cli" / "subcommands"
    return sorted(
        path.stem for path in directory.glob("*.py") if not path.stem.startswith("_")
    )


def parse_cli_coverage(path: Path = REPO / "parity" / "CLI-COVERAGE.md") -> dict[str, dict]:
    """Parse the committed coverage table: family -> {module, rust, covered}."""
    rows: dict[str, dict] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        match = re.match(
            r"^\|\s*([^|]+?)\s*\|\s*`([^`]+)`\s*\|\s*(yes|no)\s*\|\s*(.*?)\s*\|$", line
        )
        if match:
            rows[match.group(1)] = {
                "module": match.group(2),
                "covered": match.group(3) == "yes",
                "subcommands": match.group(4).strip(),
            }
    return rows


def frontdoor_surface(repo: Path = REPO) -> dict[str, set[str]]:
    """Commands whose presentation the front door serves from captured text (D1/D5)."""
    source = (repo / "src" / "cli" / "frontdoor.rs").read_text(encoding="utf-8")
    help_assets = set(re.findall(r'include_str!\("help/([a-z0-9-]+)\.txt"\)', source))
    commands_block = re.search(r"const COMMANDS: &\[&str\] = &\[(.*?)\];", source, re.S)
    commands = set(re.findall(r'"([^"]+)"', commands_block.group(1))) if commands_block else set()
    aborts = set()
    if "tools_list_failure" in source:
        aborts.add("tools")
    if "plugins_list_failure" in source:
        aborts.add("plugins")
    return {"help": help_assets, "commands": commands, "aborts": aborts}


# --------------------------------------------------------------------------- docs


def md_cell(value: object) -> str:
    text = str(value).replace("\n", " ").replace("|", "\\|")
    return text.strip()


def md_table(headers: list[str], rows: list[list[object]]) -> str:
    lines = ["| " + " | ".join(headers) + " |", "|" + "|".join("---" for _ in headers) + "|"]
    for row in rows:
        lines.append("| " + " | ".join(md_cell(value) for value in row) + " |")
    return "\n".join(lines)


def short(text: str, limit: int = 72) -> str:
    return text if len(text) <= limit else text[: limit - 1].rstrip() + "…"


def item_refs(items: list[ChecklistItem], limit: int = 3) -> str:
    if not items:
        return ""
    refs = [f"{item.id} {short(item.title, 54)}" for item in items[:limit]]
    if len(items) > limit:
        refs.append(f"+{len(items) - limit} more")
    return "; ".join(refs)


def write_if_changed(path: Path, text: str) -> bool:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and path.read_text(encoding="utf-8") == text:
        return False
    path.write_text(text, encoding="utf-8")
    return True


def generated_notice(script: str, extra: str = "") -> str:
    line = f"<!-- generated by scripts/parity/{script}; do not edit by hand"
    if extra:
        line += f" — {extra}"
    return line + " -->"


def repo_relative(path: Path, repo: Path = REPO) -> str:
    try:
        return str(path.resolve().relative_to(repo.resolve()))
    except ValueError:
        return str(path)


def json_load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))
