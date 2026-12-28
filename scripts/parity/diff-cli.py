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
  scripts/parity/diff-cli.py --recorded [--cases parity/app-cases]
                             [--rust target/debug/hermes-agent-rs] [--json OUT]

  --recorded compares the Rust binary against the committed `<case>.stdout`,
  `<case>.stderr` and `status.code` fixtures in `--cases` instead of invoking the
  oracle, so CI can run without a Python upstream install.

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
    "~/.hermes/profiles/murphy/cache/scratch/hermes-oracle-v110/bin/hermes-oracle"
)


def parse_case(toml_path: Path) -> list[str]:
    text = toml_path.read_text(encoding="utf-8")
    match = re.search(r"^args\s*=\s*\[(.*?)\]", text, re.S | re.M)
    if not match:
        return []
    body = match.group(1)
    return [m.group(1) or m.group(2) for m in re.finditer(r'"((?:[^"\\]|\\.)*)"|\'([^\']*)\'', body)]


def parse_status_code(toml_path: Path) -> int:
    text = toml_path.read_text(encoding="utf-8")
    match = re.search(r"^status\.code\s*=\s*(\d+)\s*$", text, re.M)
    if not match:
        raise ValueError(f"{toml_path}: missing status.code")
    return int(match.group(1))


def checked_path(cases_dir: Path, candidate: Path, kind: str) -> Path:
    root = cases_dir.resolve()
    try:
        resolved = candidate.resolve(strict=True)
    except OSError as exc:
        raise ValueError(f"missing {kind} {candidate}: {exc}") from exc
    if not resolved.is_relative_to(root):
        raise ValueError(f"{kind} escapes cases dir: {candidate}")
    if not resolved.is_file():
        raise ValueError(f"{kind} is not a file: {candidate}")
    return resolved


def run(binary: list[str], args: list[str], home: Path) -> tuple[int, str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home),
        "HERMES_HOME": str(home / ".hermes"),
        # Hermex reads HERMEX_HOME first; setting both keeps the sandbox path identical for the
        # oracle and the port and avoids the one-time legacy HERMES_HOME deprecation notice.
        "HERMEX_HOME": str(home / ".hermes"),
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
    text = text.replace("\r\n", "\n")
    text = re.sub(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<uuid>", text)
    text = re.sub(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?\b", "<ts>", text)
    return text


_BRAND_REPLACEMENTS = (
    ("HERMEX_", "HERMES_"),
    ("Hermex", "Hermes"),
    ("hermex", "hermes"),
    ("~/.hermex", "~/.hermes"),
    ("/etc/hermex", "/etc/hermes"),
    (".hermex", ".hermes"),
)


def normalize_brand(text: str) -> str:
    """Canonicalize the product brand before oracle comparison (RB-02 ADR).

    This is intentionally narrow: only Hermex/Hermes product tokens, env prefix,
    home path, and `*.service`/`.hermex` path spelling are folded to the upstream
    spelling for comparison. Option names, flags, counts and wording are never
    rewritten.
    """
    for product, upstream in _BRAND_REPLACEMENTS:
        text = text.replace(product, upstream)
    return text


_VERSION_HEADER_RE = re.compile(
    r"^(?:Hermes|Hermex)(?: Agent)? v\d+\.\d+\.\d+(?:-[A-Za-z0-9.-]+)? (\([^)]*\) · \S+)",
    re.M,
)


def normalize_version(text: str) -> str:
    """Compare only the stable release date/channel header of `--version`.

    Upstream prints Python/SDK/install-method lines that describe the Python
    packaging; Hermex reports its own Rust install identity. Local patch releases
    carry their own version (e.g. `v1.1.2-rs` on the pinned v1.1.1 upstream), so
    the brand-neutral date/channel header (`(2026.9.24) · stable`) is the parity
    contract; see parity/BRAND-NORMALIZATION.md.
    """
    match = _VERSION_HEADER_RE.search(text)
    if match:
        return match.group(1).rstrip(" ·")
    return strip_update_status(text)


_SANDBOX_PATH_RE = re.compile(
    r"(?:/[A-Za-z0-9._-]+)+/(?:cli-record|cli-diff)-[A-Za-z0-9._-]+"
)


def normalize_recorded(text: str, home: Path) -> str:
    """Same normalizations as live mode plus the temporary sandbox root.

    Recorded fixtures were captured with a `cli-record-*` sandbox and runs use
    `cli-diff-*`; only that path root is rewritten. Everything else, including
    install paths and arbitrary temporary filenames, must match byte for byte.
    """
    text = text.replace(str(home), "<sandbox>")
    text = _SANDBOX_PATH_RE.sub("<sandbox>", text)
    return normalize(text)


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
    ap.add_argument(
        "--recorded",
        action="store_true",
        help="compare against committed stdout/stderr/status.code fixtures; do not run the oracle",
    )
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
        argv: list[str] = []
        recorded_fixture: tuple[int, str, str] | None = None
        if args.recorded:
            try:
                checked_toml = checked_path(cases_dir, toml_path, "case")
                stdout_path = checked_path(
                    cases_dir, toml_path.with_suffix(".stdout"), "stdout fixture"
                )
                stderr_path = checked_path(
                    cases_dir, toml_path.with_suffix(".stderr"), "stderr fixture"
                )
                argv = parse_case(checked_toml)
                recorded_fixture = (
                    parse_status_code(checked_toml),
                    stdout_path.read_text(encoding="utf-8"),
                    stderr_path.read_text(encoding="utf-8"),
                )
            except (OSError, ValueError) as exc:
                results.append(
                    {"case": name, "args": argv, "ok": False, "problems": [str(exc)]}
                )
                continue
        else:
            argv = parse_case(toml_path)
        with tempfile.TemporaryDirectory(prefix="cli-diff-", ignore_cleanup_errors=True) as sandbox:
            # Both binaries must see the same HOME path: `config show` prints
            # absolute profile paths, so two random sandboxes can never match.
            # The directory is emptied between runs so neither sees the other's
            # writes.
            home = Path(sandbox)
            try:
                if args.recorded:
                    r_rc, r_out, r_err = run(rust, argv, home)
                else:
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
        if args.recorded:
            assert recorded_fixture is not None
            o_rc, o_out, o_err = recorded_fixture
            o_out = normalize_recorded(o_out, home)
            o_err = normalize_recorded(o_err, home)
            r_out = normalize_recorded(r_out, home)
            r_err = normalize_recorded(r_err, home)
        else:
            o_out, r_out = normalize(o_out), normalize(r_out)
            o_err, r_err = normalize(o_err), normalize(r_err)
        o_out, r_out = normalize_brand(o_out), normalize_brand(r_out)
        o_err, r_err = normalize_brand(o_err), normalize_brand(r_err)
        if "--version" in argv:
            o_out, r_out = normalize_version(o_out), normalize_version(r_out)
        problems = []
        if o_rc != r_rc:
            problems.append(f"exit {o_rc} != {r_rc}")
        if o_out != r_out:
            problems.append("stdout differs")
        if o_err != r_err:
            problems.append("stderr differs")
        result = {
            "case": name,
            "args": argv,
            "ok": not problems,
            "problems": problems,
            "rust_exit": r_rc,
            "rust_stdout_head": r_out.splitlines()[:3],
        }
        if args.recorded:
            result.update(
                {
                    "recorded_exit": o_rc,
                    "recorded_stdout_head": o_out.splitlines()[:3],
                }
            )
        else:
            result.update(
                {
                    "oracle_exit": o_rc,
                    "oracle_stdout_head": o_out.splitlines()[:3],
                }
            )
        results.append(result)

    passed = sum(1 for r in results if r["ok"])
    total = len(results)
    expected_label = "recorded" if args.recorded else "oracle"
    for r in results:
        mark = "PASS" if r["ok"] else "FAIL"
        detail = "" if r["ok"] else " — " + "; ".join(str(p) for p in r.get("problems", []))
        print(f"{mark} {r['case']} {' '.join(str(a) for a in r.get('args') or [])}{detail}")
        if not r["ok"]:
            print(f"     {expected_label}: {r.get(f'{expected_label}_stdout_head')}")
            print(f"     rust:   {r.get('rust_stdout_head')}")
    print(f"\nCLI_PARITY {passed}/{total}")

    if args.json:
        Path(args.json).write_text(json.dumps(results, indent=1), encoding="utf-8")
    return 0 if passed == total else 1


if __name__ == "__main__":
    raise SystemExit(main())
