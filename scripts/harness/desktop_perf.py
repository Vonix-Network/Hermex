#!/usr/bin/env python3
"""Measure a staged Hermex backend on an isolated profile. Linux RSS comes from procfs."""
import argparse
import http.client
import json
import os
from pathlib import Path
import signal
import statistics
import subprocess
import tempfile
import time

from hermex_harness import free_port, parse_dashboard_url


def measure(connection, token, route, iterations):
    samples = []
    for _ in range(iterations):
        started = time.monotonic_ns()
        connection.request("GET", route, headers={"Authorization": f"Bearer {token}"})
        response = connection.getresponse()
        payload = json.loads(response.read())
        if response.status != 200 or not isinstance(payload, (dict, list)):
            raise RuntimeError(f"{route}: expected successful JSON, got {response.status}")
        samples.append((time.monotonic_ns() - started) / 1_000_000)
    samples.sort()
    return {"median_ms": statistics.median(samples), "p95_ms": samples[(95 * len(samples) + 99) // 100 - 1]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--iterations", type=int, default=75)
    args = parser.parse_args()
    if not 1 <= args.iterations <= 95:
        parser.error("--iterations must be between 1 and 95 for baseline compatibility")
    binary = args.binary.resolve()
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(prefix="hermex-perf-") as temp:
        root = Path(temp)
        env = os.environ | {
            "HOME": temp, "HERMEX_HOME": str(root / "profile"),
            "HERMES_HOME": str(root / "decoy"),
            "HERMEX_BUNDLED_SKILLS": str(repo / "skills"),
        }
        port = free_port()
        log = root / "dashboard.log"
        with log.open("wb") as output:
            started = time.monotonic()
            process = subprocess.Popen([binary, "dashboard", "--port", str(port), "--no-open"],
                                       env=env, stdout=output, stderr=subprocess.STDOUT)
            try:
                token = None
                while process.poll() is None and time.monotonic() - started < 15:
                    token = parse_dashboard_url(log.read_text(), port)
                    if token:
                        break
                    time.sleep(0.005)
                if not token:
                    raise RuntimeError("dashboard readiness timed out")
                readiness_ms = (time.monotonic() - started) * 1000
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                try:
                    routes = {}
                    for route in ("/api/health", "/api/status", "/api/config", "/api/skills", "/api/sessions"):
                        connection.close()
                        measure(connection, token, route, 5)
                        routes[route] = measure(connection, token, route, args.iterations)
                finally:
                    connection.close()
                proc = Path(f"/proc/{process.pid}/status")
                rss = next((int(line.split()[1]) for line in proc.read_text().splitlines()
                            if line.startswith("VmRSS:")), None) if proc.exists() else None
                print(json.dumps({"iterations": args.iterations, "readiness_ms": readiness_ms,
                                  "rss_kib": rss, "binary_bytes": binary.stat().st_size,
                                  "routes": routes}, indent=2))
            finally:
                if process.poll() is None:
                    process.send_signal(signal.SIGTERM)
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()


if __name__ == "__main__":
    main()
