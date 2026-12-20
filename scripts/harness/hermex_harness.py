#!/usr/bin/env python3
"""Hermex full runtime test harness (mirrors the Zeryn harness approach).

Starts an installed or built Hermex binary in an isolated temporary profile, then exercises:
- CLI surfaces (version/help/tools/config) and profile isolation
- dashboard auth + HTML
- REST API contract shapes used by the upstream Hermes v1.0.7 desktop renderer
  (config, env, model, providers/oauth, custom endpoints, sessions, cron, profiles, skills, tools,
  logs, analytics)
- profile write/read round trips and clean shutdown / port release

Run:
    scripts/harness/run.sh --binary /path/to/hermex
    scripts/harness/run.sh --binary target/debug/hermes-agent-rs --keep-temp
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

PASS = 0
FAIL = 0
SKIP = 0
FAILURES: list[str] = []


def color(code: str, text: str) -> str:
    if os.environ.get("NO_COLOR") or not sys.stdout.isatty():
        return text
    return f"\033[{code}m{text}\033[0m"


def ok(name: str, detail: str = "") -> None:
    global PASS
    PASS += 1
    print(color("32", f"  PASS") + f": {name}" + (f" — {detail}" if detail else ""))


def bad(name: str, detail: str = "") -> None:
    global FAIL
    FAIL += 1
    FAILURES.append(f"{name}: {detail}" if detail else name)
    print(color("31", f"  FAIL") + f": {name}" + (f" — {detail}" if detail else ""))


def skip(name: str, detail: str = "") -> None:
    global SKIP
    SKIP += 1
    print(color("33", f"  SKIP") + f": {name}" + (f" — {detail}" if detail else ""))


def check(name: str, condition: bool, detail: str = "") -> bool:
    if condition:
        ok(name, detail)
    else:
        bad(name, detail)
    return condition


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


class Api:
    def __init__(self, base: str, token: str) -> None:
        self.base = base.rstrip("/")
        self.token = token

    def request(
        self,
        method: str,
        path: str,
        body: Any = None,
        *,
        auth: bool = True,
        timeout: float = 10.0,
    ) -> tuple[int, Any, str]:
        url = self.base + path
        data = None
        headers = {"Accept": "application/json"}
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if auth:
            headers["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as response:
                raw = response.read().decode("utf-8", errors="replace")
                try:
                    payload = json.loads(raw) if raw.strip() else None
                except json.JSONDecodeError:
                    payload = raw
                return response.status, payload, raw
        except urllib.error.HTTPError as error:
            raw = error.read().decode("utf-8", errors="replace")
            try:
                payload = json.loads(raw) if raw.strip() else None
            except json.JSONDecodeError:
                payload = raw
            return error.code, payload, raw


def run_cli(binary: str, env: dict[str, str], args: list[str], timeout: float = 45.0) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [binary, *args],
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def parse_dashboard_url(text: str, port: int) -> str | None:
    match = re.search(rf"http://127\.0\.0\.1:{port}/dashboard\?token=([A-Za-z0-9_\-]+)", text)
    if match:
        return match.group(1)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default=shutil.which("hermex") or "hermex", help="Hermex CLI binary")
    parser.add_argument("--keep-temp", action="store_true", help="Keep the temporary profile root on exit")
    parser.add_argument("--desktop-binary", default="", help="Optional hermex-desktop binary for a headless smoke")
    args = parser.parse_args()
    binary = str(Path(args.binary).expanduser())
    if not Path(binary).exists() and shutil.which(binary) is None:
        print(f"FAIL: Hermex binary not found: {binary}", file=sys.stderr)
        return 2
    binary = shutil.which(binary) or binary

    temp_root = Path(tempfile.mkdtemp(prefix="hermex-harness-"))
    home = temp_root / "home"
    hermex_home = temp_root / "hermex-profile"
    decoy_hermes_home = temp_root / "decoy-hermes-home"
    home.mkdir(parents=True)
    hermex_home.mkdir(mode=0o700)
    decoy_hermes_home.mkdir(mode=0o700)
    marker = decoy_hermes_home / "do-not-touch.txt"
    marker.write_text("decoy\n")

    env = os.environ.copy()
    env.update(
        {
            "HOME": str(home),
            "HERMEX_HOME": str(hermex_home),
            "HERMES_HOME": str(decoy_hermes_home),
            "NO_COLOR": "1",
        }
    )
    # When invoking the Linux `hermex` launcher wrapper, point it at its install lib explicitly
    # because HOME is redirected to a clean temp dir for the test.
    wrapper_lib = Path(binary).resolve().parent.parent / "lib" / "hermex"
    if wrapper_lib.is_dir():
        env["HERMEX_INSTALL_DIR"] = str(wrapper_lib)
    env.pop("OPENROUTER_API_KEY", None)
    env.pop("OPENAI_API_KEY", None)
    env.pop("HERMES_MOCK_RESPONSE", None)

    print(f"=== Hermex harness: binary={binary} temp={temp_root} ===")
    server: subprocess.Popen[str] | None = None
    log_path = temp_root / "dashboard.log"
    exit_code = 0
    try:
        # ------------------------------------------------------------------ CLI
        print("\n=== CLI / profile ===")
        result = run_cli(binary, env, ["--version"])
        check("--version succeeds", result.returncode == 0, result.stderr.strip()[:180])
        check("--version mentions Hermes v1.0.7", "Hermes Agent v1.0.7" in result.stdout, result.stdout.splitlines()[0] if result.stdout else "")

        result = run_cli(binary, env, ["--help"])
        check("--help succeeds", result.returncode == 0 and len(result.stdout) > 2000, f"{len(result.stdout)} chars")

        result = run_cli(binary, env, ["tools", "list", "--json"])
        tools_count = 0
        try:
            tools_payload = json.loads(result.stdout)
            tools_count = int(tools_payload.get("count", 0))
            check("tools list --json parses with count=names=definitions", result.returncode == 0 and tools_count > 0 and tools_count == len(tools_payload.get("names", [])) == len(tools_payload.get("definitions", [])), f"count={tools_count}")
        except Exception as error:  # noqa: BLE001
            bad("tools list --json parses", str(error))

        result = run_cli(binary, env, ["config", "show"])
        check("config show succeeds", result.returncode == 0, result.stderr.strip()[:180])

        check("SOUL.md seeded in HERMEX_HOME", (hermex_home / "SOUL.md").is_file(), str(hermex_home / "SOUL.md"))
        skill_files = list((hermex_home / "skills").rglob("SKILL.md")) if (hermex_home / "skills").exists() else []
        check("bundled skills seeded", len(skill_files) >= 40, f"{len(skill_files)} SKILL.md")
        check("decoy HERMES_HOME untouched (marker only)", sorted(p.name for p in decoy_hermes_home.iterdir()) == ["do-not-touch.txt"], str(list(decoy_hermes_home.iterdir())))

        # ------------------------------------------------------------------ Dashboard
        print("\n=== Dashboard / REST API ===")
        port = free_port()
        log_file = log_path.open("w", encoding="utf-8")
        server = subprocess.Popen(
            [binary, "dashboard", "--port", str(port), "--no-open"],
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        token = None
        deadline = time.time() + 20
        while time.time() < deadline:
            if server.poll() is not None:
                break
            log_file.flush()
            token = parse_dashboard_url(log_path.read_text(encoding="utf-8", errors="replace"), port)
            if token:
                break
            time.sleep(0.2)
        check("dashboard starts and prints token URL", token is not None, log_path.read_text(encoding="utf-8", errors="replace")[-300:])
        if not token:
            raise RuntimeError("dashboard did not start")
        api = Api(f"http://127.0.0.1:{port}", token)

        # auth
        status, _, _ = api.request("GET", "/api/health", auth=False)
        check("unauth /api/health rejected (401)", status == 401, f"status={status}")
        status, health, _ = api.request("GET", "/api/health")
        check("Bearer /api/health 200 ok", status == 200 and isinstance(health, dict) and health.get("status") == "ok", str(health)[:160])

        req = urllib.request.Request(f"http://127.0.0.1:{port}/dashboard", method="GET")
        try:
            with urllib.request.urlopen(req, timeout=5) as response:
                html_status = response.status
        except urllib.error.HTTPError as error:
            html_status = error.code
        check("/dashboard without token rejected (401)", html_status == 401, f"status={html_status}")
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/dashboard?token={token}", timeout=5) as response:
            page = response.read().decode("utf-8", errors="replace")
            check("/dashboard with token 200 HTML", response.status == 200 and "Hermes" in page, f"{len(page)} bytes")

        status, body, _ = api.request("GET", "/api/status")
        check("/api/status shape", status == 200 and isinstance(body, dict) and isinstance(body.get("provider_configured"), bool) and body.get("status") == "ok", str(body)[:160])

        # config
        status, config, _ = api.request("GET", "/api/config")
        check("/api/config GET object", status == 200 and isinstance(config, dict), f"status={status}")
        status, body, _ = api.request("PUT", "/api/config", {"config": {"model": {"provider": "openrouter", "default": "openrouter/auto"}}})
        check("/api/config PUT ok", status == 200 and isinstance(body, dict) and body.get("ok") is True, str(body)[:160])
        status, config_after, _ = api.request("GET", "/api/config")
        model_cfg = config_after.get("model") if isinstance(config_after, dict) else None
        check("/api/config round-trip model.provider/default", isinstance(model_cfg, dict) and model_cfg.get("provider") == "openrouter" and model_cfg.get("default") == "openrouter/auto", str(model_cfg)[:160])
        status, body, _ = api.request("GET", "/api/config/defaults")
        check("/api/config/defaults object", status == 200 and isinstance(body, dict), f"status={status}")
        status, body, _ = api.request("GET", "/api/config/issues")
        check("/api/config/issues has issues array", status == 200 and isinstance(body, dict) and isinstance(body.get("issues"), list), str(body)[:160])

        # env
        status, body, _ = api.request("PUT", "/api/env", {"key": "OPENROUTER_API_KEY", "value": "sk-harness-test"})
        check("/api/env PUT ok", status == 200 and isinstance(body, dict) and body.get("ok") is True, str(body)[:160])
        env_file = hermex_home / ".env"
        check(".env contains key", env_file.is_file() and "OPENROUTER_API_KEY=sk-harness-test" in env_file.read_text(), str(env_file))
        status, body, _ = api.request("GET", "/api/env")
        check("/api/env GET returns metadata map", status == 200 and isinstance(body, dict) and "OPENROUTER_API_KEY" in body and "value" not in body["OPENROUTER_API_KEY"], str(body.get("OPENROUTER_API_KEY"))[:180])
        status, body, _ = api.request("POST", "/api/env/reveal", {"key": "OPENROUTER_API_KEY"})
        check("/api/env/reveal returns value", status == 200 and isinstance(body, dict) and body.get("value") == "sk-harness-test", str(body)[:120])

        # model
        status, body, _ = api.request("GET", "/api/model/options")
        providers = body.get("providers") if isinstance(body, dict) else None
        slugs = [p.get("slug") for p in providers] if isinstance(providers, list) else []
        check("/api/model/options providers array incl openrouter", status == 200 and isinstance(providers, list) and "openrouter" in slugs, str(body)[:180])
        if isinstance(providers, list):
            check("/api/model/options provider models arrays", all(isinstance(p.get("models"), list) for p in providers), str(providers)[:180])
        status, body, _ = api.request("POST", "/api/model/set", {"scope": "main", "provider": "openrouter", "model": "openrouter/auto"})
        check("/api/model/set ok", status == 200 and isinstance(body, dict) and body.get("ok") is True, str(body)[:160])
        status, body, _ = api.request("GET", "/api/model/info")
        check("/api/model/info object", status == 200 and isinstance(body, dict), str(body)[:160])
        status, body, _ = api.request("GET", "/api/model/recommended-default?provider=openrouter")
        check("/api/model/recommended-default returns model", status == 200 and isinstance(body, dict) and body.get("model") == "openrouter/auto", str(body)[:160])

        # providers/oauth
        status, body, _ = api.request("GET", "/api/providers/oauth")
        cards = body.get("providers") if isinstance(body, dict) else None
        check("/api/providers/oauth providers array", status == 200 and isinstance(cards, list) and len(cards) >= 7, str(body)[:180])
        if isinstance(cards, list) and cards:
            check("oauth cards carry id/name/status", all("id" in c and "status" in c for c in cards), str(cards[0])[:180])
        status, body, _ = api.request("POST", "/api/providers/oauth/minimax-oauth/start", {})
        check("oauth unsupported provider structured 400 detail", status == 400 and isinstance(body, dict) and isinstance(body.get("detail"), str), str(body)[:160])

        # custom endpoints (bridge expected shapes; backend should answer 200 structured)
        status, body, _ = api.request("GET", "/api/providers/custom-endpoints")
        endpoints = body.get("endpoints") if isinstance(body, dict) else None
        check("/api/providers/custom-endpoints 200 endpoints array", status == 200 and isinstance(endpoints, list), f"status={status} body={str(body)[:140]}")
        if isinstance(endpoints, list):
            check("custom endpoints entries carry models/model_details arrays", all(isinstance(e.get("models"), list) and isinstance(e.get("model_details", []), list) for e in endpoints), str(endpoints)[:160])
        status, body, _ = api.request("POST", "/api/providers/custom-endpoints/validate", {"base_url": "http://127.0.0.1:1/v1", "model": "test"})
        check("/api/providers/custom-endpoints/validate models array", isinstance(body, dict) and isinstance(body.get("models"), list), f"status={status} body={str(body)[:160]}")

        # sessions/cron/profiles/skills/tools/settings surface (shape checks)
        status, body, _ = api.request("GET", "/api/sessions?limit=5&offset=0&min_messages=0&archived=exclude&order=recent")
        check("/api/sessions returns sessions array", status == 200 and isinstance(body, dict) and isinstance(body.get("sessions"), list), f"status={status} body={str(body)[:140]}")
        if isinstance(body, dict) and isinstance(body.get("sessions"), list):
            check("session rows have string id", all(isinstance(s.get("id"), str) and s.get("id") for s in body["sessions"]), str(body["sessions"])[:140])

        for label, path, kind in [
            ("cron jobs array", "/api/cron/jobs", list),
            ("profiles array", "/api/profiles", None),
            ("skills array", "/api/skills", None),
            ("toolsets array", "/api/tools/toolsets", None),
            ("logs shape", "/api/logs", dict),
            ("analytics shape", "/api/analytics/usage?days=7", dict),
        ]:
            status, body, _ = api.request("GET", path)
            if status == 200:
                if kind is list:
                    check(f"{label} 200 list", isinstance(body, list) or (isinstance(body, dict) and any(isinstance(v, list) for v in body.values())), str(body)[:140])
                elif kind is dict:
                    check(f"{label} 200 object", isinstance(body, dict), str(body)[:140])
                else:
                    check(f"{label} 200", body is not None, str(body)[:140])
            else:
                bad(f"{label} 200", f"status={status} body={str(body)[:140]}")

        # logout delete env
        status, body, _ = api.request("DELETE", "/api/env", {"key": "OPENROUTER_API_KEY"})
        check("/api/env DELETE ok", status == 200 and isinstance(body, dict) and body.get("ok") is True, str(body)[:120])

        # clean shutdown
        os.killpg(os.getpgid(server.pid), signal.SIGTERM)
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(os.getpgid(server.pid), signal.SIGKILL)
            server.wait(timeout=5)
        server = None
        log_file.close()
        time.sleep(0.3)
        with socket.socket() as probe:
            probe.settimeout(0.5)
            port_free = probe.connect_ex(("127.0.0.1", port)) != 0
        check("dashboard exits cleanly and frees port", port_free, f"port={port}")
    except Exception as error:  # noqa: BLE001
        bad("harness fatal", repr(error))
        exit_code = 1
        if server is not None:
            try:
                os.killpg(os.getpgid(server.pid), signal.SIGKILL)
            except Exception:  # noqa: BLE001
                pass
    finally:
        if args.keep_temp:
            print(f"\nTemp kept at {temp_root}")
        else:
            shutil.rmtree(temp_root, ignore_errors=True)

    print(f"\n=== Summary: PASS={PASS} FAIL={FAIL} SKIP={SKIP} ===")
    if FAILURES:
        print("Failures:")
        for failure in FAILURES:
            print(f"  - {failure}")
    if FAIL:
        exit_code = 1
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
