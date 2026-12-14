#!/usr/bin/env python3
"""Parity audit (L15-04, L15-05, L15-06) with a committed, regenerable report.

Three checks plus the gate log:

1. **Evidence** — every closed item in `PORT-CHECKLIST.md` must name a file that exists. Candidate
   paths are the repo-relative prefixes below, root files, and bare `.rs` names; a token that
   exists in the pinned upstream tree but not in the candidate is treated as an oracle reference,
   not as port evidence. External `~`/absolute paths are checked on disk.
2. **Drift** — `UPSTREAM-PIN.json` must match the snapshot's commit/tree, the snapshot's tracked
   worktree must be clean, and the checklist header must quote the same pin (`drift-check.py`).
3. **Non-functional** — binary size, startup time and RSS for `--version` and `tools list --json`
   against `parity/ENVELOPE.json`. Requires a built binary.
4. **Unsafe** — `#![forbid(unsafe_code)]` in the crate root and no `unsafe {}`/`unsafe fn` in
   `src/`.

Usage:
  scripts/parity/audit.py --binary target/release/hermes-agent-rs --gate-log <log> --write

Exit: 0 all executed checks pass, 1 a check failed, 2 unreadable input. A missing `--binary`
marks the non-functional section `skip`; it is not a failure.
"""
from __future__ import annotations

import argparse
import datetime
import glob
import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import parity_lib as lib

CANDIDATE_PREFIXES = (
    "src/",
    "tests/",
    "parity/",
    "scripts/",
    "packaging/",
    "assets/",
    "candidate-pins/",
)
ROOT_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "Dockerfile",
    ".dockerignore",
    "MIGRATION_LEDGER.json",
    "PORT-CHECKLIST.md",
    "PORT-DECISIONS.md",
    "PORT_STATUS.md",
    "PORTING.md",
    "CHANGELOG.md",
    "README.md",
    "AUTONOMOUS-PORT-PLAN.md",
}


def candidate_token(token: str) -> bool:
    token = token.strip()
    if not token or " " in token:
        return False
    if token.startswith("$"):
        return False
    if token.startswith("~"):
        return True
    if token.startswith("/"):
        # Routes and pseudo-files (`/api/*`, `/proc/<pid>/stat`) are not evidence paths.
        if any(char in token for char in "<>{}|*"):
            return False
        return token.startswith(("/home/", "/tmp/", "/usr/", "/opt/", "/var/", "/etc/"))
    if token in ROOT_FILES or token.startswith(CANDIDATE_PREFIXES):
        return True
    return bool(re.fullmatch(r"[A-Za-z0-9_./-]+\.rs", token)) and "/" not in token


def expand_repo(repo: Path, token: str) -> list[Path]:
    if token.startswith(("/", "~")):
        path = Path(token).expanduser()
        return [path] if path.exists() else []
    if "/" not in token and token.endswith(".rs"):
        return sorted((repo / "src").rglob(token))
    if any(char in token for char in "*?["):
        return sorted(Path(path) for path in glob.glob(str(repo / token), recursive=True))
    path = repo / token
    return [path] if path.exists() else []


def upstream_reference(upstream: Path, token: str) -> bool:
    if token.startswith(("/", "~")):
        return False
    if "/" in token:
        return (upstream / token).exists()
    return any(upstream.glob("**/" + token))


def evidence_findings(repo: Path, upstream: Path, checklist) -> tuple[list[dict], int]:
    findings = []
    closed = [item for item in checklist.items if item.checked]
    for item in closed:
        tokens = re.findall(r"`([^`]+)`", item.body)
        valid: list[str] = []
        missing: list[str] = []
        ignored: list[str] = []
        for token in tokens:
            token = token.strip()
            if not candidate_token(token):
                continue
            hits = expand_repo(repo, token)
            if hits:
                valid.append(token)
            elif upstream_reference(upstream, token):
                ignored.append(token)
            else:
                missing.append(token)
        if not valid:
            problem = "MISSING_FILE" if missing else "NO_FILE"
            findings.append(
                {
                    "id": item.id,
                    "problem": problem,
                    "missing": ", ".join(f"`{token}`" for token in missing[:4]),
                    "ev": lib.short(" ".join(item.ev.split()), 160),
                }
            )
        elif missing:
            findings.append(
                {
                    "id": item.id,
                    "problem": "PARTIAL_FILE",
                    "missing": ", ".join(f"`{token}`" for token in missing[:4]),
                    "ev": lib.short(" ".join(item.ev.split()), 160),
                }
            )
    return findings, len(closed)


def unsafe_findings(repo: Path) -> tuple[list[str], bool]:
    lib_rs = repo / "src" / "lib.rs"
    forbid = lib_rs.is_file() and "#![forbid(unsafe_code)]" in lib_rs.read_text(encoding="utf-8")
    hits = []
    pattern = re.compile(r"\bunsafe\s*(\{|fn\b|impl\b|trait\b|extern\b)")
    for path in sorted((repo / "src").rglob("*.rs")):
        for number, line in enumerate(path.read_text(encoding="utf-8", errors="ignore").splitlines(), 1):
            code = line.split("//", 1)[0]
            code = re.sub(r'"(?:\\.|[^"\\])*"', '""', code)
            if pattern.search(code) and "forbid(unsafe_code)" not in line:
                hits.append(f"{lib.repo_relative(path, repo)}:{number}: {line.strip()}")
    return hits, forbid


def isolated_env(home: Path) -> dict:
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home),
        "HERMES_HOME": str(home / ".hermes"),
        "TERM": "dumb",
        "NO_COLOR": "1",
        "LANG": "C.UTF-8",
    }


def run_once(binary: Path, args: list[str], env: dict) -> tuple[int, float, str, str]:
    started = time.perf_counter()
    proc = subprocess.run([str(binary)] + args, capture_output=True, text=True, env=env, timeout=120)
    return proc.returncode, (time.perf_counter() - started) * 1000.0, proc.stdout, proc.stderr


def max_rss_kib(binary: Path, args: list[str], env: dict, workdir: Path) -> int | None:
    time_cmd = shutil.which("/usr/bin/time") or shutil.which("time")
    if not time_cmd:
        return None
    out = workdir / "time.txt"
    proc = subprocess.run(
        [time_cmd, "-f", "%M", "-o", str(out), "--", str(binary)] + args,
        capture_output=True,
        text=True,
        env=env,
        timeout=120,
    )
    if proc.returncode != 0 or not out.is_file():
        return None
    try:
        return int(out.read_text(encoding="utf-8").strip().splitlines()[-1])
    except ValueError:
        return None


def measure_binary(repo: Path, binary: Path, envelope: dict) -> dict:
    runs = int(envelope.get("runs", 15))
    with tempfile.TemporaryDirectory(prefix="hermes-audit-") as sandbox:
        home = Path(sandbox)
        env = isolated_env(home)
        (home / ".hermes").mkdir(mode=0o700)
        # Warm the page cache and fail early on a broken binary.
        for args in (["--version"], ["tools", "list", "--json"]):
            rc, _, _, err = run_once(binary, args, env)
            if rc != 0:
                raise RuntimeError(f"`{' '.join(args)}` exited {rc}: {err.strip()[:200]}")
        version = {"runs": [], "exit": 0, "rss_kib": None}
        tools = {"runs": [], "exit": 0, "rss_kib": None}
        for _ in range(runs):
            rc, ms, _, _ = run_once(binary, ["--version"], env)
            version["exit"] = max(version["exit"], rc)
            version["runs"].append(ms)
        for _ in range(max(3, runs // 2)):
            rc, ms, _, _ = run_once(binary, ["tools", "list", "--json"], env)
            tools["exit"] = max(tools["exit"], rc)
            tools["runs"].append(ms)
        version["rss_kib"] = max_rss_kib(binary, ["--version"], env, home)
        tools["rss_kib"] = max_rss_kib(binary, ["tools", "list", "--json"], env, home)
    for measurement in (version, tools):
        measurement["median_ms"] = round(statistics.median(measurement["runs"]), 2)
        measurement["max_ms"] = round(max(measurement["runs"]), 2)
        measurement["rss_mib"] = (
            round(measurement["rss_kib"] / 1024.0, 2) if measurement["rss_kib"] is not None else None
        )
        del measurement["runs"]
        del measurement["rss_kib"]
    digest = hashlib.sha256()
    with binary.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return {
        "schema": "hermes-port/nonfunctional@1",
        "recorded_at": datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat(),
        "binary": binary.name,
        "binary_sha256": digest.hexdigest(),
        "binary_size_mib": round(binary.stat().st_size / (1024.0 * 1024.0), 2),
        "version": version,
        "tools_list_json": tools,
        "envelope": envelope,
    }


def envelope_checks(measured: dict, envelope: dict) -> list[tuple[str, float, float, str, bool]]:
    checks = []

    def add(name: str, value, limit, unit: str):
        if value is None:
            checks.append((name, float("nan"), float(limit), unit, False))
        else:
            checks.append((name, float(value), float(limit), unit, float(value) <= float(limit)))

    add("binary size", measured["binary_size_mib"], envelope["binary_size_mib_max"], "MiB")
    add("--version median", measured["version"]["median_ms"], envelope["version_median_ms_max"], "ms")
    add("--version RSS", measured["version"]["rss_mib"], envelope["version_rss_mib_max"], "MiB")
    add(
        "tools list --json median",
        measured["tools_list_json"]["median_ms"],
        envelope["tools_list_json_median_ms_max"],
        "ms",
    )
    add(
        "tools list --json RSS",
        measured["tools_list_json"]["rss_mib"],
        envelope["tools_list_json_rss_mib_max"],
        "MiB",
    )
    return checks


def parse_gate_log(path: Path) -> tuple[str, bool | None]:
    if not path or not path.is_file():
        return "missing", None
    lines = [line for line in path.read_text(encoding="utf-8", errors="ignore").splitlines() if line.startswith("GATE_")]
    if not lines:
        return "no GATE_ line", False
    last = lines[-1]
    return lib.short(last, 160), last.startswith("GATE_OK")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", type=Path, default=lib.REPO)
    parser.add_argument("--upstream", type=Path, default=lib.DEFAULT_UPSTREAM)
    parser.add_argument("--checklist", type=Path, default=lib.REPO / "PORT-CHECKLIST.md")
    parser.add_argument("--pin", type=Path, default=lib.PIN_PATH)
    parser.add_argument("--envelope", type=Path, default=lib.REPO / "parity" / "ENVELOPE.json")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--gate-log", type=Path)
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()

    repo = args.repo.resolve()
    failures: list[str] = []
    if not (repo / "PORT-CHECKLIST.md").is_file():
        print(f"cannot read {repo / 'PORT-CHECKLIST.md'}", file=sys.stderr)
        return 2
    checklist = lib.parse_checklist(args.checklist)

    # ---------------------------------------------------------------- drift
    pin = lib.json_load(args.pin) if args.pin.is_file() else {}
    drift_messages = []
    measured_pin = None
    if not pin:
        drift_messages.append(f"pin missing: {args.pin}; run scripts/parity/drift-check.py --write")
    elif not args.upstream.is_dir():
        drift_messages.append(f"upstream snapshot missing: {args.upstream}")
    else:
        measured_pin = lib.gather_upstream_pin(args.upstream, args.checklist)
        drift_messages = lib.pin_problems(measured_pin, pin)
    drift_ok = not drift_messages
    if not drift_ok:
        failures.append("drift")

    # ---------------------------------------------------------------- evidence
    findings, closed_count = evidence_findings(repo, args.upstream, checklist)
    evidence_ok = not findings
    if not evidence_ok:
        failures.append("evidence")

    # ---------------------------------------------------------------- unsafe
    unsafe_hits, forbid = unsafe_findings(repo)
    unsafe_ok = forbid and not unsafe_hits
    if not unsafe_ok:
        failures.append("unsafe")

    # ---------------------------------------------------------------- non-functional
    envelope = lib.json_load(args.envelope) if args.envelope.is_file() else {}
    measured = None
    nonfunctional_status = "skip"
    checks: list[tuple[str, float, float, str, bool]] = []
    if args.binary:
        if not envelope:
            print(f"cannot read {args.envelope}", file=sys.stderr)
            return 2
        binary = args.binary.resolve()
        if not binary.is_file():
            print(f"binary missing: {binary}", file=sys.stderr)
            return 2
        measured = measure_binary(repo, binary, envelope)
        checks = envelope_checks(measured, envelope)
        nonfunctional_ok = all(passed for *_, passed in checks)
        nonfunctional_status = "pass" if nonfunctional_ok else "fail"
        if not nonfunctional_ok:
            failures.append("non-functional")

    # ---------------------------------------------------------------- gate log
    gate_text, gate_ok = parse_gate_log(args.gate_log) if args.gate_log else ("not checked", None)
    if args.gate_log and gate_ok is not True:
        failures.append("gate")

    status = "PASS" if not failures else "FAIL"
    lines = [
        lib.generated_notice("audit.py"),
        "# Parity audit — evidence, drift, non-functional (L15-04/05/06)",
        "",
        f"- Candidate commit: `{git_head(repo)}`",
        f"- Recorded: {datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat()}",
        f"- Result: **{status}**" + (f" ({', '.join(failures)})" if failures else ""),
        "",
        "Regenerate:",
        "",
        "```bash",
        "scripts/parity/audit.py --binary target/release/hermes-agent-rs \\",
        "  --gate-log <gate log> --write",
        "```",
        "",
        "## 1. Upstream pin (L15-05)",
        "",
    ]
    if measured_pin:
        lines += [
            lib.md_table(
                ["Field", "Snapshot", "Pin"],
                [
                    ["commit", measured_pin["commit"], pin.get("commit", "")],
                    ["tree", measured_pin["tree"], pin.get("tree", "")],
                    ["tag", measured_pin["tag"], pin.get("tag", "")],
                    ["tracked worktree clean", "yes" if measured_pin["clean"] else "no", "—"],
                    ["tracked python files", measured_pin["tracked_python_files"], pin.get("tracked_python_files", "")],
                ],
            ),
            "",
        ]
    if drift_messages:
        lines += ["**FAIL**", ""] + [f"- {message}" for message in drift_messages] + [""]
    else:
        lines += [f"**PASS** — `DRIFT_OK {pin.get('tag')} {pin.get('commit')} {pin.get('tree')}` (offline; no fetch)", ""]

    lines += ["## 2. Per-item evidence (L15-04)", ""]
    lines += [
        f"Closed items: **{closed_count}**. Items with a resolvable file: **{closed_count - len(findings)}**.",
        "A finding means the checklist line closes on prose, a symbol, a commit hash or a path that does",
        "not exist; the integrator owns the checklist, so this report names them instead of editing it.",
        "",
    ]
    if findings:
        lines += [
            "**FAIL**",
            "",
            lib.md_table(
                ["Item", "Problem", "Missing / named path", "ev"],
                [[f"`{f['id']}`", f["problem"], f["missing"] or "—", f["ev"]] for f in findings],
            ),
            "",
        ]
    else:
        lines += ["**PASS** — every closed item names at least one existing file.", ""]

    lines += ["## 3. Unsafe code (L15-06)", ""]
    if unsafe_ok:
        lines += ["**PASS** — `#![forbid(unsafe_code)]` in `src/lib.rs`; no `unsafe {}`/`unsafe fn` in `src/`.", ""]
    else:
        lines += [
            "**FAIL** — " + ("crate root lacks `#![forbid(unsafe_code)]`; " if not forbid else "")
            + f"{len(unsafe_hits)} unsafe construct(s).",
            "",
        ]
        lines += [f"- `{hit}`" for hit in unsafe_hits] + [""]

    lines += ["## 4. Non-functional envelope (L15-06)", ""]
    if measured:
        lines += [
            f"Binary: `{measured['binary']}` sha256 `{measured['binary_sha256'][:16]}…`; sizes/RSS are MiB, times ms.",
            "",
            lib.md_table(
                ["Check", "Measured", "Envelope", "Unit", "Result"],
                [
                    [name, f"{value:.2f}" if value == value else "n/a", f"{limit:.2f}", unit, "PASS" if passed else "FAIL"]
                    for name, value, limit, unit, passed in checks
                ],
            ),
            "",
            "```json",
            json.dumps(measured, indent=1),
            "```",
            "",
        ]
    else:
        lines += [
            f"**{nonfunctional_status.upper()}** — pass `--binary` with a release build to measure.",
            "",
        ]

    lines += ["## 5. Gate log", ""]
    lines += [f"`{gate_text}`" + ("" if gate_ok is None else (" — **PASS**" if gate_ok else " — **FAIL**")), ""]

    text = "\n".join(lines).rstrip() + "\n"
    if args.write:
        lib.write_if_changed(repo / "parity" / "AUDIT.md", text)
        print(f"AUDIT {status} findings={len(findings)} drift={'ok' if drift_ok else 'fail'} "
              f"unsafe={'ok' if unsafe_ok else 'fail'} nonfunctional={nonfunctional_status} "
              f"gate={gate_text.split()[0] if gate_text else 'not checked'}")
        if measured:
            lib.write_if_changed(repo / "parity" / "NON-FUNCTIONAL.json", json.dumps(measured, indent=1) + "\n")
    else:
        print(text)
    return 0 if status == "PASS" else 1


def git_head(repo: Path) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=False, timeout=30
    )
    return result.stdout.strip() if result.returncode == 0 else "unknown"


if __name__ == "__main__":
    raise SystemExit(main())
