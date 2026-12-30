#!/usr/bin/env python3
"""Hermex full runtime test harness (mirrors the Zeryn harness approach).

Starts an installed or built Hermex binary in an isolated temporary profile, then exercises:
- CLI surfaces (version/help/tools/config) and profile isolation
- dashboard auth + HTML
- REST API contract shapes used by the upstream Hermes v1.1.1 desktop renderer
  (config, env, model, providers/oauth, custom endpoints, sessions, cron, profiles, skills, tools,
  logs, analytics)
- profile write/read round trips and clean shutdown / port release

Run:
    scripts/harness/run.sh --binary /path/to/hermex
    scripts/harness/run.sh --binary target/debug/hermes-agent-rs --keep-temp
"""
from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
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


DESKTOP_PROVIDER_MODEL = "harness-desktop-model"
DESKTOP_PROVIDER_PROMPT = "hello desktop"
DESKTOP_PROVIDER_REPLY = "harness-desktop-reply"


class LoopbackProviderFixture:
    """Deterministic loopback OpenAI-compatible provider fixture."""

    def __init__(self, content: str) -> None:
        self.content = content
        self.requests: list[dict[str, Any]] = []
        self.headers: list[str] = []
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                fixture.headers.append(str(self.headers))
                if self.path == "/v1/chat/completions":
                    try:
                        request = json.loads(raw.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        request = {"_invalid_json": True}
                    fixture.requests.append(request)
                    self.send_response(200)
                    if isinstance(request, dict) and request.get("stream") is True:
                        midpoint = max(1, len(fixture.content) // 2)
                        chunks = [
                            chunk
                            for chunk in (fixture.content[:midpoint], fixture.content[midpoint:])
                            if chunk
                        ]
                        events = [
                            {
                                "choices": [{
                                    "delta": {"content": chunk},
                                    "finish_reason": None,
                                }]
                            }
                            for chunk in chunks
                        ]
                        events.append({
                            "choices": [{"delta": {}, "finish_reason": "stop"}]
                        })
                        body = "".join(
                            f"data: {json.dumps(event)}\n\n" for event in events
                        ) + "data: [DONE]\n\n"
                        payload = body.encode("utf-8")
                        content_type = "text/event-stream"
                    else:
                        payload = json.dumps({
                            "choices": [{
                                "message": {"content": fixture.content},
                                "finish_reason": "stop",
                            }]
                        }).encode("utf-8")
                        content_type = "application/json"
                else:
                    payload = json.dumps({"error": "not found"}).encode("utf-8")
                    content_type = "application/json"
                    self.send_response(404)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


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
    provider_fixture: LoopbackProviderFixture | None = None
    log_path = temp_root / "dashboard.log"
    exit_code = 0
    try:
        # ------------------------------------------------------------------ CLI
        print("\n=== CLI / profile ===")
        result = run_cli(binary, env, ["--version"])
        check("--version succeeds", result.returncode == 0, result.stderr.strip()[:180])
        check("--version mentions Hermex v1.1.2", "Hermex v1.1.2" in result.stdout and "4f19896848cf" in result.stdout, result.stdout.splitlines()[0] if result.stdout else "")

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
        status, body, _ = api.request("GET", "/api/config/schema")
        fields = body.get("fields") if isinstance(body, dict) else None
        check("/api/config/schema exposes editable configuration fields",
              status == 200 and isinstance(fields, dict) and bool(fields)
              and isinstance(body.get("category_order"), list)
              and all(isinstance(field, dict) and isinstance(field.get("type"), str)
                      and isinstance(field.get("description"), str)
                      and field.get("category") in body["category_order"] for field in fields.values()))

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
        # live validation against an in-process mock OpenAI-compatible /v1/models server
        import http.server, threading
        class MockModels(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                payload = json.dumps({"data": [{"id": "mock-model-a"}, {"id": "mock-model-b"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            def log_message(self, *args):
                pass
        mock = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockModels)
        mock_port = mock.server_address[1]
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        try:
            status, body, _ = api.request("POST", "/api/providers/custom-endpoints/validate", {"base_url": f"http://127.0.0.1:{mock_port}/v1", "api_key": "sk-test"})
            check("custom-endpoints/validate live probe finds models", status == 200 and isinstance(body, dict) and body.get("ok") is True and body.get("reachable") is True and body.get("models") == ["mock-model-a", "mock-model-b"] and isinstance(body.get("model_details"), list), f"status={status} body={str(body)[:200]}")
            status, body, _ = api.request("POST", "/api/providers/custom-endpoints/validate", {"base_url": "http://127.0.0.1:1/v1"})
            check("custom-endpoints/validate unreachable structured error", status == 200 and isinstance(body, dict) and body.get("ok") is False and body.get("reachable") is False and body.get("models") == [] and body.get("model_details") == [], f"status={status} body={str(body)[:200]}")
        finally:
            mock.shutdown()

        status, saved, _ = api.request("POST", "/api/providers/custom-endpoints", {
            "id": "harness-endpoint", "name": "Harness endpoint", "model": "harness-model",
            "base_url": "http://127.0.0.1:1/v1", "models": ["harness-model"],
        })
        check("custom endpoint save returns typed endpoint",
              status == 200 and isinstance(saved, dict) and isinstance(saved.get("endpoints"), list)
              and any(isinstance(row, dict) and row.get("id") == "harness-endpoint"
                      and row.get("models") == ["harness-model"] for row in saved["endpoints"]))
        status, active, _ = api.request("POST", "/api/providers/custom-endpoints/harness-endpoint/activate")
        check("custom endpoint activation returns selected model",
              status == 200 and isinstance(active, dict) and active.get("ok") is True
              and active.get("provider") == "harness-endpoint" and active.get("model") == "harness-model",
              f"status={status} body={str(active)[:200]}")
        status, deleted, _ = api.request("DELETE", "/api/providers/custom-endpoints/harness-endpoint")
        check("custom endpoint delete removes saved row",
              status == 200 and isinstance(deleted, dict) and deleted.get("endpoints") == [])
        status, _, _ = api.request("POST", "/api/providers/custom-endpoints/harness-endpoint/activate")
        check("deleted custom endpoint cannot be activated", status == 404)
        status, restored, _ = api.request("PUT", "/api/config", {"config": config_after})
        check("restore config after custom endpoint lifecycle",
              status == 200 and isinstance(restored, dict) and restored.get("ok") is True)

        # sessions/cron/profiles/skills/tools/settings surface (shape checks)
        status, body, _ = api.request("GET", "/api/sessions?limit=5&offset=0&min_messages=0&archived=exclude&order=recent")
        check("/api/sessions returns sessions array", status == 200 and isinstance(body, dict) and isinstance(body.get("sessions"), list), f"status={status} body={str(body)[:140]}")
        if isinstance(body, dict) and isinstance(body.get("sessions"), list):
            check("session rows have string id", all(isinstance(s.get("id"), str) and s.get("id") for s in body["sessions"]), str(body["sessions"])[:140])
        status, body, _ = api.request("GET", "/api/sessions/search?q=harness")
        check("desktop session search returns results array", status == 200 and isinstance(body, dict) and isinstance(body.get("results"), list))
        status, _, _ = api.request("GET", "/api/sessions/search")
        check("desktop session search requires query", status == 400)
        status, _, _ = api.request("GET", "/api/sessions/missing-harness-session/messages")
        check("missing transcript returns 404", status == 404)

        status, skills_body, _ = api.request("GET", "/api/skills")
        check("skills 200 array", status == 200 and isinstance(skills_body, list) and len(skills_body) >= 40, f"status={status} count={len(skills_body) if isinstance(skills_body, list) else None}")
        status, toolsets_body, _ = api.request("GET", "/api/tools/toolsets")
        check("toolsets 200 array", status == 200 and isinstance(toolsets_body, list), f"status={status} body={str(toolsets_body)[:140]}")
        status, logs_body, _ = api.request("GET", "/api/logs")
        check("logs 200 {file,lines[]}", status == 200 and isinstance(logs_body, dict) and isinstance(logs_body.get("file"), str) and isinstance(logs_body.get("lines"), list), f"status={status} body={str(logs_body)[:140]}")
        status, analytics_body, _ = api.request("GET", "/api/analytics/usage?days=7")
        check("analytics 200 typed arrays", status == 200 and isinstance(analytics_body, dict) and isinstance(analytics_body.get("by_model"), list) and isinstance(analytics_body.get("daily"), list) and isinstance((analytics_body.get("skills") or {}).get("top_skills"), list) and isinstance(analytics_body.get("totals"), dict), f"status={status} body={str(analytics_body)[:140]}")
        status, profiles_body, _ = api.request("GET", "/api/profiles")
        prof0 = (profiles_body.get("profiles") or [{}])[0] if isinstance(profiles_body, dict) else {}
        check("profiles 200 typed profile", status == 200 and isinstance(profiles_body, dict) and isinstance(profiles_body.get("profiles"), list) and isinstance(prof0.get("has_env"), bool) and isinstance(prof0.get("skill_count"), int), str(profiles_body)[:140])
        status, side_body, _ = api.request("GET", "/api/profiles/sessions/sidebar")
        recents = (side_body.get("recents") or {}) if isinstance(side_body, dict) else {}
        check("profiles/sessions/sidebar shape", status == 200 and isinstance(side_body, dict) and isinstance(recents.get("sessions"), list) and isinstance((side_body.get("cron") or {}).get("sessions"), list) and isinstance((side_body.get("messaging") or {}).get("sessions"), list), f"status={status} body={str(side_body)[:140]}")
        status, ps_body, _ = api.request("GET", "/api/profiles/sessions")
        check("profiles/sessions list shape", status == 200 and isinstance(ps_body, dict) and isinstance(ps_body.get("sessions"), list), f"status={status} body={str(ps_body)[:140]}")
        status, pr_body, _ = api.request("POST", "/api/profiles/sessions/pull-requests", {"ids": []})
        check("profiles/sessions/pull-requests shape", status == 200 and isinstance(pr_body, dict) and isinstance(pr_body.get("pull_requests"), dict) and isinstance(pr_body.get("scanned"), list), f"status={status} body={str(pr_body)[:140]}")
        status, cron_body, _ = api.request("GET", "/api/cron/jobs")
        check("cron jobs array 200 list", status == 200 and isinstance(cron_body, list), f"status={status} body={str(cron_body)[:140]}")

        # logout delete env
        status, body, _ = api.request("DELETE", "/api/env", {"key": "OPENROUTER_API_KEY"})
        check("/api/env DELETE ok", status == 200 and isinstance(body, dict) and body.get("ok") is True, str(body)[:120])

        # ----------------------------------------------------------- Gateway RPC surface
        print("\n=== Gateway WebSocket JSON-RPC ===")
        gw_port = free_port()
        gw_sock = hermex_home / "gateway.sock"
        gw_ready = hermex_home / "gateway.ready.json"
        gw_log = temp_root / "gateway.log"
        gw_file = gw_log.open("w", encoding="utf-8")
        provider_fixture = LoopbackProviderFixture(DESKTOP_PROVIDER_REPLY)
        gw = subprocess.Popen(
            [
                binary, "gateway", "--bind", f"127.0.0.1:{gw_port}",
                "--control-socket", str(gw_sock), "--readiness", str(gw_ready),
                "--provider-base-url", provider_fixture.base_url,
                "--provider-model", DESKTOP_PROVIDER_MODEL,
            ],
            env=env,
            stdout=gw_file,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        ready = None
        deadline = time.time() + 15
        while time.time() < deadline:
            if gw.poll() is not None:
                break
            if gw_ready.is_file():
                try:
                    ready = json.loads(gw_ready.read_text(encoding="utf-8"))
                    if isinstance(ready, dict) and ready.get("state") == "ready":
                        break
                except Exception:  # noqa: BLE001
                    pass
            time.sleep(0.2)
        check("gateway starts state=ready", isinstance(ready, dict) and ready.get("state") == "ready", gw_log.read_text(encoding="utf-8", errors="replace")[-240:])
        if isinstance(ready, dict) and ready.get("state") == "ready":
            ticket = None
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as unix:
                    unix.settimeout(5)
                    unix.connect(str(gw_sock))
                    unix.sendall(json.dumps({
                        "protocol": 1, "id": 1, "verb": "session-ticket",
                        "params": {"profile_id": "default", "instance_id": ready.get("instance_id", "gateway-foundation"), "purpose": "interactive"},
                    }).encode("utf-8") + b"\n")
                    reply = b""
                    while b"\n" not in reply:
                        chunk = unix.recv(4096)
                        if not chunk:
                            break
                        reply += chunk
                ticket_reply = json.loads(reply.split(b"\n", 1)[0].decode("utf-8"))
                ticket = (ticket_reply.get("result") or {}).get("ticket") if isinstance(ticket_reply, dict) else None
                check("gateway control socket mints session ticket", isinstance(ticket, str) and bool(ticket))
            except Exception as error:  # noqa: BLE001
                bad("gateway control socket mints session ticket", repr(error))
            if ticket:
                probe_script = Path(__file__).with_name("gateway_probe.mjs")
                methods = [
                    "onboarding.state", "onboarding.set_run",
                    "shared_metrics.status", "shared_metrics.set",
                    "free_tier.status", "free_tier.ack_notice",
                    "billing.state", "subscription.state",
                    "vault.list", "vault.sources", "i18n.languages", "i18n.catalog", "__chat_smoke",
                ]
                probe = subprocess.run(
                    ["node", str(probe_script), f"ws://127.0.0.1:{gw_port}/api/ws", ticket, *methods],
                    env={**env, "HERMEX_PROBE_PROMPT": DESKTOP_PROVIDER_PROMPT},
                    capture_output=True, text=True, timeout=35,
                )
                probe_payload = None
                try:
                    probe_payload = json.loads(probe.stdout.strip().splitlines()[-1])
                except Exception as error:  # noqa: BLE001
                    bad("gateway websocket probe output parses", f"{error} stdout={probe.stdout[-200:]} stderr={probe.stderr[-200:]}")
                if isinstance(probe_payload, dict):
                    check("gateway websocket JSON-RPC probe connected", probe_payload.get("ok") is True, str(probe_payload.get("error", ""))[:180])
                    results = probe_payload.get("results") or {}
                    for method in methods:
                        entry = results.get(method) or {}
                        if entry.get("ok"):
                            result = entry.get("result")
                            if method in ("onboarding.state", "onboarding.set_run"):
                                check(f"RPC {method} typed state", isinstance(result, dict) and isinstance(result.get("run"), bool) and isinstance(result.get("eligible"), bool), str(result)[:180])
                            elif method in ("shared_metrics.status", "shared_metrics.set"):
                                check(f"RPC {method} typed state", isinstance(result, dict) and all(isinstance(result.get(key), bool) for key in ("enabled", "send", "decided", "reask")), str(result)[:180])
                            elif method == "free_tier.status":
                                check(f"RPC {method} typed state", isinstance(result, dict) and isinstance(result.get("has_guest"), bool), str(result)[:180])
                            elif method == "billing.state":
                                check(f"RPC {method} typed state", isinstance(result, dict) and type(result.get("logged_in")) is bool and isinstance(result.get("charge_presets"), list) and isinstance(result.get("charge_presets_display"), list), str(result)[:180])
                            elif method == "subscription.state":
                                check(f"RPC {method} typed state", isinstance(result, dict) and isinstance(result.get("ok"), bool) and isinstance(result.get("tiers"), list), str(result)[:180])
                            elif method == "__chat_smoke":
                                result = result if isinstance(result, dict) else {}
                                admission = result.get("admission")
                                session_id = result.get("session_id")
                                check("RPC desktop create and submit return started admission", isinstance(session_id, str) and bool(session_id) and isinstance(admission, dict) and isinstance(admission.get("admission_id"), str) and admission.get("ref") == {"profile_id": "default", "session_id": session_id} and admission.get("status") == "started" and admission.get("outcome") is None and admission.get("execution_generation") == 1, str(result)[:300])
                                events = result.get("events") if isinstance(result.get("events"), list) else []
                                event_types = [frame.get("type") for frame in events if isinstance(frame, dict)]
                                delta_events = [frame for frame in events if isinstance(frame, dict) and frame.get("type") == "message.delta"]
                                delta_payloads = [frame.get("payload") if isinstance(frame.get("payload"), dict) else {} for frame in delta_events]
                                delta_text = "".join(payload.get("text") if isinstance(payload.get("text"), str) else "" for payload in delta_payloads)
                                expected_event_types = ["message.start", *(["message.delta"] * len(delta_events)), "message.complete"]
                                start = events[0] if events and isinstance(events[0], dict) else {}
                                start_payload = start.get("payload") if isinstance(start.get("payload"), dict) else {}
                                terminal = result.get("terminal") if isinstance(result.get("terminal"), dict) else {}
                                terminal_payload = terminal.get("payload") if isinstance(terminal.get("payload"), dict) else {}
                                admission_id = admission.get("admission_id") if isinstance(admission, dict) else None
                                check("RPC desktop provider turn emits streamed complete lifecycle", len(delta_events) >= 2 and event_types == expected_event_types and len(events) == len(delta_events) + 2 and [frame.get("seq") for frame in events] == list(range(1, len(events) + 1)) and all(isinstance(frame, dict) and frame.get("admission_id") == admission_id and frame.get("execution_generation") == 1 for frame in events) and all(isinstance(payload.get("text"), str) and bool(payload.get("text")) for payload in delta_payloads) and delta_text == DESKTOP_PROVIDER_REPLY and start.get("seq") == 1 and start_payload.get("turn_id") == admission_id and terminal.get("seq") == len(events) and terminal.get("execution_generation") == 1 and terminal.get("admission_id") == admission_id and terminal_payload.get("status") == "complete" and terminal_payload.get("text") == DESKTOP_PROVIDER_REPLY and terminal_payload.get("failure_reason") is None, str(result.get("events", result.get("terminal")))[:300])
                                replay = result.get("replay") if isinstance(result.get("replay"), dict) else {}
                                check("RPC submit replay returns terminal complete admission", isinstance(admission, dict) and replay.get("admission_id") == admission.get("admission_id") and replay.get("ref") == admission.get("ref") and replay.get("status") == "terminal" and replay.get("outcome") == "complete" and replay.get("execution_generation") == admission.get("execution_generation"), str(replay)[:240])
                                resumed = result.get("resumed") if isinstance(result.get("resumed"), dict) else {}
                                resumed_messages = resumed.get("messages") if isinstance(resumed.get("messages"), list) else []
                                resumed_info = resumed.get("info") if isinstance(resumed.get("info"), dict) else {}
                                check("RPC session.resume returns persisted desktop transcript", resumed_info.get("source") == "desktop" and resumed.get("running") is False and resumed.get("execution_generation") == 1 and resumed.get("message_count") == 2 and len(resumed_messages) == 2 and resumed_messages[0].get("role") == "user" and resumed_messages[0].get("text") == DESKTOP_PROVIDER_PROMPT and resumed_messages[1].get("role") == "assistant" and resumed_messages[1].get("text") == DESKTOP_PROVIDER_REPLY, str(resumed)[:300])
                                since = result.get("since") if isinstance(result.get("since"), dict) else {}
                                since_events = since.get("events") if isinstance(since.get("events"), list) else []
                                expected_seqs = list(range(1, len(events) + 1))
                                check("RPC session.events.since replays streamed lifecycle", since.get("count") == len(events) and len(since_events) == len(events) and [frame.get("type") for frame in since_events if isinstance(frame, dict)] == expected_event_types and [frame.get("seq") for frame in since_events if isinstance(frame, dict)] == expected_seqs and all(isinstance(frame, dict) and frame.get("admission_id") == admission_id for frame in since_events), str(since)[:240])
                                fixture_requests = provider_fixture.requests if provider_fixture is not None else []
                                fixture_headers = "\n".join(provider_fixture.headers) if provider_fixture is not None else ""
                                fixture_request = fixture_requests[0] if fixture_requests and isinstance(fixture_requests[0], dict) else {}
                                fixture_messages = fixture_request.get("messages") if isinstance(fixture_request.get("messages"), list) else []
                                fixture_system = fixture_messages[0] if fixture_messages and isinstance(fixture_messages[0], dict) else {}
                                fixture_system_content = fixture_system.get("content") if isinstance(fixture_system.get("content"), str) else ""
                                fixture_user_messages = [message for message in fixture_messages if isinstance(message, dict) and message.get("role") == "user"]
                                check("loopback provider receives exactly one streamed desktop turn request", len(fixture_requests) == 1 and fixture_request.get("model") == DESKTOP_PROVIDER_MODEL and fixture_request.get("stream") is True and len(fixture_messages) >= 2 and fixture_system.get("role") == "system" and bool(fixture_system_content.strip()) and "Hermex" in fixture_system_content and len(fixture_user_messages) == 1 and isinstance(fixture_messages[1], dict) and fixture_messages[1].get("role") == "user" and fixture_messages[1].get("content") == DESKTOP_PROVIDER_PROMPT, str(fixture_requests)[:300])
                                check("loopback provider request carries no credential headers", bool(fixture_headers) and "authorization:" not in fixture_headers.lower() and "cookie:" not in fixture_headers.lower(), fixture_headers[:200])
                                persisted_status, sessions_body, _ = api.request("GET", "/api/sessions?limit=5&offset=0&min_messages=0&order=recent")
                                session_rows = sessions_body.get("sessions") if isinstance(sessions_body, dict) and isinstance(sessions_body.get("sessions"), list) else []
                                durable = next((row for row in session_rows if isinstance(row, dict) and row.get("message_count") == 2), None)
                                check("desktop turn persists a durable session row", persisted_status == 200 and durable is not None, str(sessions_body)[:240])
                                if durable is not None:
                                    transcript_status, transcript_body, _ = api.request("GET", f"/api/sessions/{durable.get('id')}/messages")
                                    transcript_messages = transcript_body.get("messages") if isinstance(transcript_body, dict) and isinstance(transcript_body.get("messages"), list) else []
                                    check("durable transcript contains assistant reply", transcript_status == 200 and [msg.get("role") for msg in transcript_messages if isinstance(msg, dict)] == ["user", "assistant"] and transcript_messages[0].get("content") == DESKTOP_PROVIDER_PROMPT and transcript_messages[1].get("content") == DESKTOP_PROVIDER_REPLY, str(transcript_body)[:300])
                                rejected = result.get("rejected")
                                data = rejected.get("data") if isinstance(rejected, dict) else None
                                check("RPC empty submit returns invalid params", isinstance(rejected, dict) and rejected.get("code") == 4001 and isinstance(data, dict) and data.get("reason") == "invalid_params", str(rejected)[:180])
                            elif method in ("vault.list", "vault.sources"):
                                field = "items" if method == "vault.list" else "sources"
                                check(f"RPC {method} typed state", isinstance(result, dict) and isinstance(result.get(field), list), str(result)[:180])
                            elif method == "i18n.languages":
                                languages = result.get("languages") if isinstance(result, dict) else None
                                check("RPC i18n.languages typed rows", isinstance(languages, list) and bool(languages) and all(isinstance(row, dict) and isinstance(row.get("id"), str) and isinstance(row.get("rtl"), bool) for row in languages))
                            elif method == "i18n.catalog":
                                check("RPC i18n.catalog typed result", isinstance(result, dict) and result.get("lang") == "en" and result.get("surface") == "desktop" and isinstance(result.get("messages"), dict))
                            else:
                                check(f"RPC {method} ok", result is not None, str(result)[:120])
                        else:
                            bad(f"RPC {method} available", str(entry.get("error"))[:200])
            # stop gateway
            try:
                os.killpg(os.getpgid(gw.pid), signal.SIGTERM)
                gw.wait(timeout=10)
            except Exception:  # noqa: BLE001
                try:
                    os.killpg(os.getpgid(gw.pid), signal.SIGKILL)
                except Exception:  # noqa: BLE001
                    pass
            gw_file.close()
            with socket.socket() as probe:
                probe.settimeout(0.5)
                gw_port_free = probe.connect_ex(("127.0.0.1", gw_port)) != 0
            check("gateway stops cleanly and frees port", gw_port_free, f"port={gw_port}")
        else:
            try:
                os.killpg(os.getpgid(gw.pid), signal.SIGTERM)
            except Exception:  # noqa: BLE001
                pass
            gw_file.close()

        # ------------------------------------------------------- Desktop bridge static contracts
        print("\n=== Desktop bridge / packaging static checks ===")
        repo_root = Path(__file__).resolve().parents[2]
        for script in ("contract_inventory.mjs", "bridge_probe.mjs"):
            probe = subprocess.run(["node", str(Path(__file__).with_name(script))], cwd=repo_root, capture_output=True, text=True, timeout=60)
            check(script, probe.returncode == 0, (probe.stdout.strip() if probe.returncode == 0 else probe.stderr.strip()))
        bridge_path = repo_root / "desktop" / "bridge" / "desktop-bridge.js"
        if bridge_path.is_file():
            node_check = subprocess.run(["node", "--check", str(bridge_path)], capture_output=True, text=True)
            check("desktop-bridge.js syntax ok", node_check.returncode == 0, node_check.stderr.strip()[:180])
            audit_script = repo_root / "scripts" / "desktop" / "audit-bridge-contract.mjs"
            if audit_script.is_file():
                audit = subprocess.run(["node", str(audit_script)], cwd=repo_root, capture_output=True, text=True, timeout=120)
                check("bridge contract audit script passes", audit.returncode == 0, (audit.stdout + audit.stderr)[-300:])
            else:
                skip("bridge contract audit script", "scripts/desktop/audit-bridge-contract.mjs not present yet")
        else:
            skip("desktop bridge static checks", "desktop bridge not present in this checkout")
        install_ps1 = repo_root / "packaging" / "windows" / "install.ps1"
        if install_ps1.is_file():
            ps1_text = install_ps1.read_text(encoding="utf-8", errors="replace")
            check("install.ps1 has no bare $ProfileDir: interpolation", "$ProfileDir:" not in ps1_text.replace("${ProfileDir}:", ""))
        tauri_conf = repo_root / "desktop" / "tauri" / "tauri.conf.json"
        if tauri_conf.is_file():
            try:
                conf = json.loads(tauri_conf.read_text(encoding="utf-8"))
                window0 = (conf.get("app", {}).get("windows") or [{}])[0]
                check("tauri.conf window frameless (decorations=false)", window0.get("decorations") is False, str(window0)[:160])
            except Exception as error:  # noqa: BLE001
                bad("tauri.conf.json parses", repr(error))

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
        if provider_fixture is not None:
            try:
                provider_fixture.close()
            except Exception:  # noqa: BLE001
                pass
        if args.keep_temp:
            print(f"\nTemp kept at {temp_root}")
        else:
            shutil.rmtree(temp_root, ignore_errors=True)

    print(f"\n=== Summary: PASS={PASS} FAIL={FAIL} SKIP={SKIP} ===")
    if FAILURES:
        print("Failures:")
        for failure in FAILURES:
            print(f"  - {failure}")
    if FAIL or SKIP:
        exit_code = 1
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
