#!/usr/bin/env python3
"""Differential CLI parity: replay the recorded oracle cases against the Rust binary.

The recorded corpus in `parity/app-cases/` is trycmd-shaped: one `.toml` per case with the
argument vector and the expectation files next to it. `rust-anything app replay` can only
drive a build it scaffolded itself (a front door under `rust/app`), so this script does the
same comparison directly: run the oracle and the Rust binary on the same argv in isolated
profile homes and diff exit code, stdout and stderr.

Usage:
  scripts/parity/diff-cli.py [--cases parity/app-cases] [--rust target/debug/hermes-agent-rs]
                             [--oracle <wrapper>] [--json OUT] [--update]

Exit code 1 when any case differs, so it can gate.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

DEFAULT_ORACLE = os.path.expanduser(
    "~/.hermes/profiles/murphy/cache/scratch/hermes-oracle-v107/bin/hermes-oracle"
)


def parse_case(toml_path: Path) -> list[str]:
    text = toml_path.read_text(encoding="utf-8")
    match = re.search(r"^args\s*=\s*\[(.*?)\]", text, re.S | re.M)
    if not match:
        return []
    body = match.group(1)
    return [m.group(1) or m.group(2) for m in re.finditer(r'"((?:[^"\\]|\\.)*)"|\'([^\']*)\'', body)]


def run(binary: list[str], args: list[str], home: Path) -> tuple[int, str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home),
        "HERMES_HOME": str(home / ".hermes"),
        "TERM": "dumb",
        "NO_COLOR": "1",
        "LANG": "C.UTF-8",
        "PYTHONIOENCODING": "utf-8",
    }
    with tempfile.TemporaryFile() as out_file, tempfile.TemporaryFile() as err_file:
        proc = subprocess.Popen(
            binary + args,
            stdout=out_file,
            stderr=err_file,
            env=env,
            start_new_session=True,
        )
        try:
            rc = proc.wait(timeout=120)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
            rc = 124
        finally:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        out_file.seek(0)
        err_file.seek(0)
        out = out_file.read().decode("utf-8", "replace")
        err = err_file.read().decode("utf-8", "replace")
    return rc, out, err


def kill_sandbox_processes(home: Path) -> None:
    """Kill detached oracle helpers whose cmdline or environment names this sandbox.

    The oracle's default-plugin/pm-runtime helpers double-fork and keep only HOME/HERMES_HOME in
    their environment pointing at the sandbox, so cmdline-only matching misses them and they pile
    up (load 100+, each holding ~600 MB of install files)."""
    needle = str(home).encode()
    me = {os.getpid(), os.getppid()}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid in me:
            continue
        matched = False
        for name in ("cmdline", "environ"):
            try:
                if needle in (entry / name).read_bytes():
                    matched = True
                    break
            except OSError:
                continue
        if matched:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def remove_tree(path: Path, attempts: int = 8) -> None:
    """Remove a sandbox even if oracle helpers still hold files; retries, never leaves 600MB behind."""
    for _ in range(attempts):
        shutil.rmtree(path, ignore_errors=True)
        if not path.exists():
            return
        time.sleep(0.4)


def normalize(text: str) -> str:
    text = re.sub(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<uuid>", text)
    text = re.sub(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?\b", "<ts>", text)
    return text


def strip_update_status(text: str) -> str:
    """Drop the trailing passive update-status line: upstream contacts GitHub, so it varies
    with network state ("Up to date" when unreachable, "Update available ..." when reachable)."""
    return re.sub(r"(?m)^(?:Up to date|Update available\b.*|Newer than stable release\b.*)\n?", "", text)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cases", default="parity/app-cases")
    ap.add_argument("--rust", default="target/debug/hermes-agent-rs")
    ap.add_argument("--oracle", default=DEFAULT_ORACLE)
    ap.add_argument("--json")
    ap.add_argument("--limit", type=int, default=0)
    args = ap.parse_args()

    cases_dir = Path(args.cases)
    tomls = sorted(cases_dir.glob("*.toml"))
    if not tomls:
        print(f"no cases under {cases_dir}", file=sys.stderr)
        return 2
    rust = [str(Path(args.rust).resolve())]
    oracle = [args.oracle]
    if not Path(args.rust).exists():
        print(f"rust binary missing: {args.rust} (cargo build --offline --locked)", file=sys.stderr)
        return 2

    results = []
    for toml_path in tomls[: args.limit or None]:
        name = toml_path.stem
        argv = parse_case(toml_path)
        with tempfile.TemporaryDirectory(prefix="cli-diff-", ignore_cleanup_errors=True) as sandbox:
            # Both binaries must see the same HOME path: `config show` prints
            # absolute profile paths, so two random sandboxes can never match.
            # The directory is emptied between runs so neither sees the other's
            # writes.
            home = Path(sandbox)
            try:
                o_rc, o_out, o_err = run(oracle, argv, home)
                kill_sandbox_processes(home)
                remove_tree(home)
                home.mkdir(mode=0o700)
                r_rc, r_out, r_err = run(rust, argv, home)
                kill_sandbox_processes(home)
                remove_tree(home)
            except subprocess.TimeoutExpired:
                results.append({"case": name, "args": argv, "ok": False, "reason": "timeout"})
                continue
        o_out, r_out = normalize(o_out), normalize(r_out)
        o_err, r_err = normalize(o_err), normalize(r_err)
        if "--version" in argv:
            o_out, r_out = strip_update_status(o_out), strip_update_status(r_out)
        problems = []
        if o_rc != r_rc:
            problems.append(f"exit {o_rc} != {r_rc}")
        if o_out != r_out:
            problems.append("stdout differs")
        if o_err != r_err:
            problems.append("stderr differs")
        results.append(
            {
                "case": name,
                "args": argv,
                "ok": not problems,
                "problems": problems,
                "oracle_exit": o_rc,
                "rust_exit": r_rc,
                "oracle_stdout_head": o_out.splitlines()[:3],
                "rust_stdout_head": r_out.splitlines()[:3],
            }
        )

    passed = sum(1 for r in results if r["ok"])
    total = len(results)
    for r in results:
        mark = "PASS" if r["ok"] else "FAIL"
        detail = "" if r["ok"] else " — " + "; ".join(str(p) for p in r.get("problems", []))
        print(f"{mark} {r['case']} {' '.join(str(a) for a in r.get('args') or [])}{detail}")
        if not r["ok"]:
            print(f"     oracle: {r.get('oracle_stdout_head')}")
            print(f"     rust:   {r.get('rust_stdout_head')}")
    print(f"\nCLI_PARITY {passed}/{total}")

    if args.json:
        Path(args.json).write_text(json.dumps(results, indent=1), encoding="utf-8")
    return 0 if passed == total else 1


if __name__ == "__main__":
    raise SystemExit(main())
