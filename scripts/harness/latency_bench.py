#!/usr/bin/env python3
"""Hermex latency benchmark and regression ratchet.

Measures three user-visible surfaces against a built `hermes-agent-rs` binary in an isolated
profile:
  * startup_version_ms      median wall time of `hermes-agent-rs --version`
  * tools_list_ms           median wall time of `hermes-agent-rs tools list --json` (tool surface)
  * web_config_rtt_ms       median authenticated GET /api/config round-trip on the loopback web API
  * gateway_control_rtt_ms  median JSON-line round-trip on the gateway control socket (Unix)

`parity/latency-baseline.json` records the measured baseline and a regression budget
(`budget_ms`). The check fails when any metric exceeds its budget.

Usage:
  scripts/harness/latency_bench.py --binary target/debug/hermes-agent-rs --baseline parity/latency-baseline.json --write
  scripts/harness/latency_bench.py --binary target/debug/hermes-agent-rs --baseline parity/latency-baseline.json --check
"""
from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TOKEN_RE = re.compile(r"http://127\.0\.0\.1:(\d+)/dashboard\?token=([A-Za-z0-9_\-]+)")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def timed_ms(fn, times: int) -> float:
    samples = []
    for _ in range(times):
        start = time.perf_counter()
        fn()
        samples.append((time.perf_counter() - start) * 1000.0)
    return statistics.median(samples)


def make_env(root: Path) -> dict[str, str]:
    env = dict(os.environ)
    env.update(
        {
            "HOME": str(root),
            "USERPROFILE": str(root),
            "HERMEX_HOME": str(root / "hermex"),
            "HERMES_HOME": str(root / "hermes-decoy"),
            "NO_COLOR": "1",
            "PYTHONUNBUFFERED": "1",
        }
    )
    for key in ("OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "HERMES_MOCK_RESPONSE"):
        env.pop(key, None)
    return env


def run_checked(cmd: list[str], env: dict[str, str]) -> str:
    result = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
    if result.returncode != 0:
        raise RuntimeError(f"command failed ({result.returncode}): {' '.join(cmd)}: {result.stderr[-300:]}")
    return result.stdout


def stop_process(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=8)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=8)


def measure_startup(binary: str, env: dict[str, str]) -> float:
    run_checked([binary, "--version"], env)  # warm
    return timed_ms(lambda: run_checked([binary, "--version"], env), 9)


def measure_tools_list(binary: str, env: dict[str, str]) -> float:
    out = run_checked([binary, "tools", "list", "--json"], env)
    payload = json.loads(out)
    if not isinstance(payload, dict) or int(payload.get("count", 0)) <= 0:
        raise RuntimeError("tools list --json did not return a positive count")
    return timed_ms(lambda: run_checked([binary, "tools", "list", "--json"], env), 7)


def measure_web_rtt(binary: str, env: dict[str, str], root: Path) -> float:
    port = free_port()
    log_path = root / "dashboard.log"
    log = log_path.open("w", encoding="utf-8")
    server = None
    try:
        server = subprocess.Popen(
            [binary, "dashboard", "--port", str(port), "--no-open"],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        token = None
        deadline = time.time() + 25
        while time.time() < deadline:
            if server.poll() is not None:
                break
            log.flush()
            match = TOKEN_RE.search(log_path.read_text(encoding="utf-8", errors="replace"))
            if match and int(match.group(1)) == port:
                token = match.group(2)
                break
            time.sleep(0.1)
        if not token:
            raise RuntimeError(f"dashboard did not start: {log_path.read_text(errors='replace')[-300:]}")
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        headers = {"Authorization": f"Bearer {token}", "Accept": "application/json"}

        def one() -> None:
            conn.request("GET", "/api/config", headers=headers)
            response = conn.getresponse()
            body = response.read()
            if response.status != 200:
                raise RuntimeError(f"/api/config returned {response.status}: {body[:120]!r}")
            json.loads(body)

        one()  # warm
        value = timed_ms(one, 25)
        conn.close()
        return value
    finally:
        stop_process(server)
        log.close()


def measure_gateway_rtt(binary: str, env: dict[str, str], root: Path) -> float | None:
    if os.name != "posix":
        return None
    port = free_port()
    profile = root / "hermex"
    profile.mkdir(parents=True, exist_ok=True)
    os.chmod(profile, 0o700)
    sock_path = profile / "gateway.sock"
    ready_path = profile / "gateway.ready.json"
    log_path = root / "gateway.log"
    log = log_path.open("w", encoding="utf-8")
    gateway = None
    try:
        gateway = subprocess.Popen(
            [
                binary,
                "gateway",
                "--bind",
                f"127.0.0.1:{port}",
                "--control-socket",
                str(sock_path),
                "--readiness",
                str(ready_path),
                "--provider-base-url",
                "http://127.0.0.1:1/v1",
                "--provider-model",
                "latency-model",
            ],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        ready = None
        deadline = time.time() + 20
        while time.time() < deadline:
            if gateway.poll() is not None:
                break
            if ready_path.is_file():
                try:
                    candidate = json.loads(ready_path.read_text(encoding="utf-8"))
                except (OSError, json.JSONDecodeError):
                    candidate = None
                if isinstance(candidate, dict) and candidate.get("state") == "ready":
                    ready = candidate
                    break
            time.sleep(0.1)
        if not ready:
            raise RuntimeError(f"gateway did not become ready: {log_path.read_text(errors='replace')[-300:]}")

        request = (
            json.dumps(
                {
                    "protocol": 1,
                    "id": 1,
                    "verb": "session-ticket",
                    "params": {
                        "profile_id": "default",
                        "instance_id": ready.get("instance_id", "gateway-foundation"),
                        "purpose": "interactive",
                    },
                }
            ).encode("utf-8")
            + b"\n"
        )
        sock_path_str = str(sock_path)

        def one() -> None:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(5)
            try:
                sock.connect(sock_path_str)
                sock.sendall(request)
                reply = b""
                while b"\n" not in reply:
                    chunk = sock.recv(4096)
                    if not chunk:
                        raise RuntimeError("gateway control socket closed")
                    reply += chunk
                payload = json.loads(reply.split(b"\n", 1)[0].decode("utf-8"))
                if not isinstance(payload, dict):
                    raise RuntimeError("gateway control reply not an object")
            finally:
                sock.close()

        one()  # warm
        return timed_ms(one, 25)
    finally:
        stop_process(gateway)
        log.close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--baseline", required=True)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    binary = os.path.realpath(args.binary)
    root = Path(tempfile.mkdtemp(prefix="hermex-latency-"))
    env = make_env(root)
    try:
        metrics: dict[str, float] = {}
        metrics["startup_version_ms"] = measure_startup(binary, env)
        metrics["tools_list_ms"] = measure_tools_list(binary, env)
        metrics["web_config_rtt_ms"] = measure_web_rtt(binary, env, root)
        gateway = measure_gateway_rtt(binary, env, root)
        if gateway is not None:
            metrics["gateway_control_rtt_ms"] = gateway

        if args.write:
            baseline = {"schema": "hermex/latency-baseline@1", "metrics": {}}
            for name, measured in metrics.items():
                budget = max(measured * 2.0, measured + 50.0)
                baseline["metrics"][name] = {
                    "measured_ms": round(measured, 2),
                    "budget_ms": round(budget, 1),
                }
            Path(args.baseline).write_text(json.dumps(baseline, indent=1) + "\n", encoding="utf-8")
            print(json.dumps(baseline, indent=1))
            print(f"wrote {args.baseline}")
            return 0

        baseline = json.loads(Path(args.baseline).read_text(encoding="utf-8"))
        problems = []
        for name, measured in sorted(metrics.items()):
            entry = baseline.get("metrics", {}).get(name)
            if not isinstance(entry, dict):
                problems.append(f"{name}: missing from baseline")
                continue
            budget = float(entry["budget_ms"])
            status = "OK" if measured <= budget else "FAIL"
            print(f"latency: {name}={measured:.2f}ms budget={budget:.1f}ms {status}")
            if measured > budget:
                problems.append(f"{name} {measured:.2f}ms > budget {budget:.1f}ms")
        if problems:
            print("::error::latency ratchet failed: " + "; ".join(problems), file=sys.stderr)
            return 1
        print("latency: OK")
        return 0
    except Exception as error:  # noqa: BLE001
        print(f"::error::latency benchmark error: {error}", file=sys.stderr)
        return 2
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
