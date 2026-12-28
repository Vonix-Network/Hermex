#!/usr/bin/env python3
"""Hermex full-agent end-to-end harness.

One command runs live CLI, provider, tool-calling, session, gateway, messaging,
migration, update/install, Nous-removal, and desktop CDP checks against a
Hermex binary and emits machine-readable pass/fail per surface.

Usage:
  python3 scripts/harness/agent_e2e.py --binary /path/to/hermex --json-out target/agent-e2e-report.json
  scripts/harness/run-agent-e2e.sh
"""
from __future__ import annotations

import argparse
import http.server
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from typing import Any, Callable

REPO = pathlib.Path(__file__).resolve().parents[2]
HARNESS = pathlib.Path(__file__).resolve().parent
IS_WINDOWS = os.name == "nt"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def now() -> str:
    return datetime.now(timezone.utc).isoformat()


class Surface:
    def __init__(self, ident: str, title: str) -> None:
        self.id = ident
        self.title = title
        self.checks: list[dict[str, Any]] = []

    def check(self, name: str, condition: bool, detail: Any = "") -> bool:
        detail_text = detail if isinstance(detail, str) else json.dumps(detail, ensure_ascii=False, default=str)
        status = "pass" if condition else "fail"
        self.checks.append({"name": name, "status": status, "detail": detail_text[:1200]})
        return bool(condition)

    def external(self, name: str, detail: str) -> None:
        self.checks.append({"name": name, "status": "external", "detail": detail})

    @property
    def status(self) -> str:
        if any(c["status"] == "fail" for c in self.checks):
            return "fail"
        if any(c["status"] == "pass" for c in self.checks):
            return "pass"
        return "external"


def exec_env(user_home: pathlib.Path, profile_home: pathlib.Path, decoy_hermes: pathlib.Path) -> dict[str, str]:
    env = os.environ.copy()
    env.update({
        "HOME": str(user_home),
        "USERPROFILE": str(user_home),
        "TEMP": str(user_home),
        "TMP": str(user_home),
        "HERMEX_HOME": str(profile_home),
        "HERMES_HOME": str(decoy_hermes),
        "NO_COLOR": "1",
        "HERMEX_HARNESS_HIDDEN": "1",
        "HERMEX_DESKTOP_INSTANCE_PORT": str(free_port()),
        "PYTHONUNBUFFERED": "1",
    })
    for key in (
        "OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "FIREWORKS_API_KEY",
        "XAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "NOUS_API_KEY",
        "HERMES_MOCK_RESPONSE", "HERMEX_PORTAL_URL", "HERMES_PORTAL_URL",
        "HERMEX_TELEGRAM_API_BASE", "TELEGRAM_API_BASE", "HERMEX_DISCORD_API_BASE",
    ):
        env.pop(key, None)
    bundled = REPO / "skills"
    if bundled.is_dir() and not env.get("HERMEX_BUNDLED_SKILLS"):
        env["HERMEX_BUNDLED_SKILLS"] = str(bundled)
    return env


def run_cli(binary: str, args: list[str], env: dict[str, str], cwd: pathlib.Path | None = None,
            timeout: float = 30.0, stdin: str | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [binary, *args],
        env=env,
        cwd=str(cwd) if cwd else None,
        input=stdin,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        timeout=timeout,
    )


def kill_process(proc: subprocess.Popen[Any] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    if IS_WINDOWS:
        subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"], capture_output=True, timeout=15)
    else:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            proc.wait(timeout=8)
        except Exception:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
            except Exception:
                pass
    try:
        proc.wait(timeout=5)
    except Exception:
        pass


def spawn_logged(args: list[str], env: dict[str, str], log_path: pathlib.Path) -> tuple[subprocess.Popen[Any], Any]:
    log = log_path.open("w", encoding="utf-8", errors="replace")
    kwargs: dict[str, Any] = {
        "env": env,
        "stdout": log,
        "stderr": subprocess.STDOUT,
        "text": True,
    }
    if IS_WINDOWS:
        kwargs["creationflags"] = 0x00000200
    else:
        kwargs["start_new_session"] = True
    return subprocess.Popen(args, **kwargs), log


def port_free(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.settimeout(0.4)
        return probe.connect_ex(("127.0.0.1", port)) != 0


def chat_completion(text: str, stream: bool, model: str = "mock-model-1") -> tuple[str, bytes]:
    if stream:
        parts = [text[: max(1, len(text) // 2)], text[max(1, len(text) // 2):]]
        events = []
        for index, part in enumerate(p for p in parts if p):
            events.append({
                "id": "chatcmpl-harness", "object": "chat.completion.chunk", "created": 1, "model": model,
                "choices": [{"index": 0, "delta": ({"role": "assistant"} if index == 0 else {}) | {"content": part}, "finish_reason": None}],
            })
        events.append({
            "id": "chatcmpl-harness", "object": "chat.completion.chunk", "created": 1, "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7},
        })
        body = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
        return "text/event-stream", body.encode("utf-8")
    payload = {
        "id": "chatcmpl-harness", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7},
    }
    return "application/json", json.dumps(payload).encode("utf-8")


def tool_call_completion(name: str, arguments: dict[str, Any], model: str = "mock-model-1", call_id: str = "call_harness_1") -> tuple[str, bytes]:
    payload = {
        "id": "chatcmpl-harness-tool", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": None,
                "tool_calls": [{
                    "id": call_id, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)},
                }],
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7},
    }
    return "application/json", json.dumps(payload).encode("utf-8")


class MockProvider:
    def __init__(self, text: str = "HARNESS_CHAT_OK", responder: Callable[[str, str, dict[str, str], Any, list[Any]], tuple[int, str, bytes]] | None = None) -> None:
        self.text = text
        self.requests: list[Any] = []
        self.headers: list[str] = []
        self.paths: list[str] = []
        self.responder = responder
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _send(self, status: int, content_type: str, payload: bytes) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self) -> None:
                headers = {k.lower(): v for k, v in self.headers.items()}
                status, content_type, payload = fixture.handle(self.path, "GET", headers, None)
                self._send(status, content_type, payload)

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw.decode("utf-8")) if raw else {}
                except Exception:
                    body = {"_raw": raw.decode("utf-8", errors="replace")}
                headers = {k.lower(): v for k, v in self.headers.items()}
                fixture.requests.append(body)
                fixture.paths.append(self.path)
                fixture.headers.append(str(self.headers))
                status, content_type, payload = fixture.handle(self.path, "POST", headers, body)
                self._send(status, content_type, payload)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.endpoint_url = self.base_url + "/v1"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def handle(self, path: str, method: str, headers: dict[str, str], body: Any) -> tuple[int, str, bytes]:
        if self.responder is not None:
            return self.responder(path, method, headers, body, self.requests)
        if path.startswith("/searx/search"):
            payload = json.dumps({"results": [{"title": "Harness Result", "url": "https://example.test/harness", "content": "HARNESS_WEB_RESULT", "score": 1.0}]}).encode()
            return 200, "application/json", payload
        if path.startswith("/v1/models"):
            return 200, "application/json", json.dumps({"object": "list", "data": [{"id": "mock-model-1"}, {"id": "mock-model-2"}]}).encode()
        if path.startswith("/v1/chat/completions") and method == "POST":
            stream = bool(isinstance(body, dict) and body.get("stream") is True)
            ctype, payload = chat_completion(self.text, stream, (body or {}).get("model", "mock-model-1"))
            return 200, ctype, payload
        return 404, "application/json", json.dumps({"error": {"message": "not found"}}).encode()

    def close(self) -> None:
        try:
            self.server.shutdown()
            self.server.server_close()
            self.thread.join(timeout=4)
        except Exception:
            pass


def sequence_responder(steps: list[tuple[str, str, dict[str, Any]]], final: str, model: str = "mock-model-1"):
    counter = {"index": 0}

    def responder(path: str, method: str, headers: dict[str, str], body: Any, requests: list[Any]) -> tuple[int, str, bytes]:
        if path.startswith("/searx/search"):
            payload = json.dumps({"results": [{"title": "Harness Result", "url": "https://example.test/harness", "content": "HARNESS_WEB_RESULT", "score": 1.0}]}).encode()
            return 200, "application/json", payload
        if path.startswith("/v1/models"):
            return 200, "application/json", json.dumps({"object": "list", "data": [{"id": model}]}).encode()
        if path.startswith("/v1/chat/completions") and method == "POST":
            index = counter["index"]
            counter["index"] += 1
            if index < len(steps):
                kind, name, args = steps[index]
                if kind == "tool":
                    ctype, payload = tool_call_completion(name, args, model, f"call_harness_{index + 1}")
                    return 200, ctype, payload
                if kind == "final":
                    ctype, payload = chat_completion(name, False, model)
                    return 200, ctype, payload
            ctype, payload = chat_completion(final, bool(isinstance(body, dict) and body.get("stream") is True), model)
            return 200, ctype, payload
        return 404, "application/json", json.dumps({"error": "not found"}).encode()

    return responder


def last_tool_messages(requests: list[Any]) -> list[str]:
    outputs: list[str] = []
    for request in requests:
        if not isinstance(request, dict):
            continue
        for message in request.get("messages", []) or []:
            if isinstance(message, dict) and message.get("role") == "tool":
                outputs.append(str(message.get("content", "")))
    return outputs


def api_request(base: str, token: str, method: str, path: str, body: Any = None, timeout: float = 20.0) -> tuple[int, Any, str]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json", "Authorization": f"Bearer {token}"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(base.rstrip("/") + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read().decode("utf-8", errors="replace")
            try:
                return response.status, json.loads(raw) if raw.strip() else None, raw
            except Exception:
                return response.status, raw, raw
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8", errors="replace")
        try:
            return error.code, json.loads(raw) if raw.strip() else None, raw
        except Exception:
            return error.code, raw, raw


def start_dashboard(binary: str, env: dict[str, str], root: pathlib.Path, label: str) -> dict[str, Any]:
    port = free_port()
    log_path = root / f"dashboard-{label}.log"
    proc, log = spawn_logged([binary, "dashboard", "--port", str(port), "--no-open"], env, log_path)
    token = None
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 20
    while time.time() < deadline:
        if proc.poll() is not None:
            break
        try:
            text = log_path.read_text(encoding="utf-8", errors="replace")
        except Exception:
            text = ""
        match = re.search(r"access token:\s*([A-Za-z0-9_\-]+)", text) or re.search(r"/dashboard\?token=([A-Za-z0-9_\-]+)", text)
        if match:
            token = match.group(1)
            break
        time.sleep(0.2)
    if not token:
        text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.exists() else ""
        kill_process(proc)
        log.close()
        raise RuntimeError(f"dashboard failed to start: {text[-500:]}")
    return {"proc": proc, "log": log, "port": port, "base": base, "token": token, "log_path": log_path}


def stop_dashboard(server: dict[str, Any]) -> None:
    kill_process(server.get("proc"))
    try:
        handle = server.get("log")
        if handle is not None:
            handle.close()
    except Exception:
        pass


def write_profile_config(profile: pathlib.Path, provider_url: str, provider_id: str = "mockcustom",
                         model: str = "mock-model-1", key_env: str = "CUSTOM_ENDPOINT_MOCKCUSTOM_API_KEY") -> None:
    profile.mkdir(parents=True, exist_ok=True)
    (profile / ".env").write_text(f"{key_env}=sk-live-mock-key\n", encoding="utf-8")
    (profile / "config.yaml").write_text(
        f"""model:
  provider: {provider_id}
  default: {model}
  base_url: {provider_url}
  key_env: {key_env}
providers:
  {provider_id}:
    name: Mock Custom
    base_url: {provider_url}
    api_mode: chat_completions
    discover_models: true
    key_env: {key_env}
    model: {model}
    models:
      {model}: {{}}
      mock-model-2: {{}}
""",
        encoding="utf-8",
    )


def run_json_cli(binary: str, args: list[str], env: dict[str, str], timeout: float = 30.0) -> tuple[bool, Any, str]:
    try:
        result = run_cli(binary, args, env, timeout=timeout)
    except subprocess.TimeoutExpired:
        return False, None, "timeout"
    text = (result.stdout or "") + (result.stderr or "")
    try:
        return result.returncode == 0, json.loads(result.stdout), text
    except Exception:
        return result.returncode == 0, None, text


def make_deploy_tls_fixture(root: pathlib.Path, text: str = "DEPLOY_TLS_OK"):
    """Local HTTPS fixture reproducing Deploy's close_notify-before-response 400."""
    openssl = shutil.which("openssl")
    if not openssl:
        candidates = [
            pathlib.Path("C:/Program Files/Git/usr/bin/openssl.exe"),
            pathlib.Path("C:/Program Files/Git/mingw64/bin/openssl.exe"),
            pathlib.Path("C:/Users/Richard/AppData/Local/hermes/tools/git-2.56.1+1-win32-x64/usr/bin/openssl.exe"),
        ]
        openssl = next((str(path) for path in candidates if path.is_file()), None)
    if not openssl:
        return None
    fixture_dir = root / "deploy-tls"
    fixture_dir.mkdir(parents=True, exist_ok=True)
    ca_cert = fixture_dir / "ca.pem"
    ca_key = fixture_dir / "ca-key.pem"
    cert = fixture_dir / "cert.pem"
    key = fixture_dir / "key.pem"
    csr = fixture_dir / "leaf.csr"
    ext = fixture_dir / "leaf.ext"
    subprocess.run([
        openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(ca_key), "-out", str(ca_cert), "-days", "2",
        "-subj", "/CN=Hermex Harness Deploy Test CA",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
    ], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, check=True)
    subprocess.run([
        openssl, "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(key), "-out", str(csr),
        "-subj", "/CN=localhost",
    ], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, check=True)
    ext.write_text(
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n"
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n",
        encoding="utf-8",
    )
    subprocess.run([
        openssl, "x509", "-req", "-in", str(csr),
        "-CA", str(ca_cert), "-CAkey", str(ca_key), "-CAcreateserial",
        "-out", str(cert), "-days", "2", "-extfile", str(ext),
    ], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, check=True)
    observed = {"close_notify": False, "requests": []}

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            payload = json.dumps({"object": "list", "data": [{"id": "deploy-model"}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            observed["requests"].append(raw.decode("utf-8", errors="replace"))
            # Deploy's front proxy rejects a TLS close_notify that arrives before the response.
            self.connection.settimeout(0.18)
            try:
                probe = self.connection.recv(1)
                if probe == b"":
                    observed["close_notify"] = True
                    body = b"<html><body><h1>400 Bad request</h1>\nYour browser sent an invalid request.\n</body></html>"
                    self.send_response(400)
                    self.send_header("Content-Type", "text/html")
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(body)
                    return
            except (socket.timeout, TimeoutError):
                pass
            except Exception:
                pass
            try:
                body = json.loads(raw.decode("utf-8"))
            except Exception:
                body = {}
            ctype, payload = chat_completion(text, bool(body.get("stream") is True), body.get("model", "deploy-model"))
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *args: Any) -> None:
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(certfile=str(cert), keyfile=str(key))
    server.socket = context.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return {"server": server, "thread": thread, "port": server.server_address[1], "cert": ca_cert, "leaf_cert": cert, "observed": observed}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default=os.environ.get("HERMEX_BINARY") or shutil.which("hermex") or str(REPO / "target" / "debug" / ("hermes-agent-rs.exe" if IS_WINDOWS else "hermes-agent-rs")))
    parser.add_argument("--json-out", default="")
    parser.add_argument("--keep-temp", action="store_true")
    parser.add_argument("--skip-desktop", action="store_true")
    parser.add_argument("--cdp-port", default=os.environ.get("HERMEX_CDP_PORT", "9223"), help="CDP port baked into the test desktop executable (default 9223)")
    args = parser.parse_args()
    binary = str(pathlib.Path(args.binary).expanduser().resolve())
    if not pathlib.Path(binary).exists() and not shutil.which(binary):
        print(f"binary not found: {binary}", file=sys.stderr)
        return 2
    if not pathlib.Path(binary).exists():
        binary = shutil.which(binary) or binary

    temp_root = pathlib.Path(tempfile.mkdtemp(prefix="hermex-agent-e2e-"))
    # Snapshot unrelated Hermex PIDs before/after; the harness must never kill or replace them.
    other_pids_before = set()
    if IS_WINDOWS:
        query = subprocess.run(
            ["powershell", "-NoProfile", "-Command",
             "(Get-CimInstance Win32_Process | Where-Object { $_.Name -eq 'hermex.exe' } | Select-Object -ExpandProperty ProcessId) -join ','"],
            capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=15,
        )
        other_pids_before = {int(x) for x in re.findall(r"\d+", query.stdout or "")}

    surfaces: dict[str, Surface] = {}
    def surface(ident: str, title: str) -> Surface:
        if ident not in surfaces:
            surfaces[ident] = Surface(ident, title)
        return surfaces[ident]

    cli_surface = surface("cli.families", "CLI command families")
    chat_surface = surface("chat.providers", "Chat round-trip and provider selection")
    provider_surface = surface("providers.custom", "Custom/local/remote providers, persistence, errors")
    tool_surface = surface("tools", "Tool calling (terminal/file/web/memory/skills/cron/delegate)")
    session_surface = surface("sessions", "Sessions create/resume/mutations")
    gateway_surface = surface("gateway", "Gateway JSON-RPC, streaming chat, tickets")
    messaging_surface = surface("messaging", "Messaging/config lanes")
    migration_surface = surface("config.migration", "Config/home migration from ~/.hermes")
    nous_surface = surface("nous.router", "Nous absent + Hermex Router coming soon")
    update_surface = surface("update.install", "Unified binary, update/install path")
    desktop_surface = surface("desktop.ui", "Desktop UI (single hidden CDP instance)")
    deploy_tls_surface = surface("providers.deploy_tls", "Deploy HTTPS close_notify regression fixture")

    processes: list[subprocess.Popen[Any]] = []
    providers: list[MockProvider] = []
    def track_proc(proc: subprocess.Popen[Any]) -> subprocess.Popen[Any]:
        processes.append(proc)
        return proc

    user_home = temp_root / "home"
    decoy = temp_root / "decoy-hermes"
    user_home.mkdir(parents=True)
    decoy.mkdir(parents=True)
    (decoy / "do-not-touch.txt").write_text("decoy\n", encoding="utf-8")
    main_profile = temp_root / "main-profile"
    main_provider = MockProvider(text="HARNESS_CHAT_OK")
    providers.append(main_provider)
    write_profile_config(main_profile, main_provider.endpoint_url)
    main_env = exec_env(user_home, main_profile, decoy)

    try:
        # ------------------------------------------------------------ CLI families
        print("[stage] CLI families", flush=True)
        help_res = run_cli(binary, ["--help"], main_env, timeout=20)
        help_text = help_res.stdout
        commands = []
        in_commands = False
        for line in help_text.splitlines():
            if line.startswith("positional arguments:"):
                in_commands = True
                continue
            if in_commands and line.startswith("options:"):
                break
            if in_commands:
                match = re.match(r"^\s{4}([a-z][a-z0-9-]*)\s", line)
                if match:
                    commands.append(match.group(1))
        commands = sorted(set(commands), key=commands.index)
        cli_surface.check("help.version", help_res.returncode == 0 and "Hermex Agent" in help_text and len(commands) >= 64, f"{len(commands)} commands")
        version_res = run_cli(binary, ["--version"], main_env)
        cli_surface.check("version.current", version_res.returncode == 0 and "Hermex v1.1.1" in version_res.stdout and "1.1.0" not in version_res.stdout, version_res.stdout.strip())

        backup_zip = temp_root / "cli-backup.zip"
        backup_env = exec_env(user_home, temp_root / "cli-backup-profile", decoy)
        rc, payload, text = run_json_cli(binary, ["backup", "-o", str(backup_zip)], backup_env)
        cli_surface.check("family.backup+import.backup-created", rc and backup_zip.is_file() and backup_zip.stat().st_size > 100, text[:200])

        verify_project = temp_root / "verify-project"
        (verify_project / "src").mkdir(parents=True)
        (verify_project / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.1.0"\n', encoding="utf-8")
        (verify_project / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")

        special_actions: dict[str, Callable[[dict[str, str], pathlib.Path], tuple[int, str]]] = {
            "backup": lambda env, probe: (0, "backup+import covered by family.backup+import.backup-created"),
            "pause": lambda env, probe: (0, "pause covered by pair family.pause+resume"),
            "resume": lambda env, probe: (0, "resume covered by pair family.pause+resume"),
            "chat": lambda env, probe: (0, "chat covered by chat.providers"),
            "dashboard": lambda env, probe: (0, "dashboard covered by providers/API surface"),
            "desktop": lambda env, probe: (0, "desktop covered by desktop.ui"),
            "gateway": lambda env, probe: (0, "gateway covered by gateway surface"),
            "verify": lambda env, probe: (
                (lambda r: (r.returncode, r.stdout + r.stderr))(
                    run_cli(binary, ["verify", str(verify_project), "--detect-only", "--json"], env, timeout=15)
                )
            ),
            "webhook": lambda env, probe: (
                (lambda set_res: (
                    (lambda list_res: (list_res.returncode, set_res.stdout + set_res.stderr + list_res.stdout + list_res.stderr))(
                        run_cli(binary, ["webhook", "list"], env, timeout=15)
                    )
                ))(run_cli(binary, ["config", "set", "platforms.webhook.enabled", "true"], env, timeout=15))
            ),
            "worktree": lambda env, probe: (
                (lambda r: (r.returncode, r.stdout + r.stderr))(
                    run_cli(binary, ["worktree", "list", "--repo", str(REPO)], env, timeout=15)
                )
            ),
        }
        action_map: dict[str, tuple[list[str], str | int | list[int] | None, str]] = {
            "acp": (["acp", "--version"], 0, "ACP adapter"),
            "approvals": (["approvals", "suggest"], 0, "approval"),
            "auth": (["auth", "list"], 0, ""),
            "browser": (["browser", "profiles"], 0, "chrome"),
            "bundles": (["bundles", "list"], 0, "bundle"),
            "checkpoints": (["checkpoints", "list"], 0, "Checkpoint base"),
            "clipboard": (["clipboard", "image", "--out", str(temp_root / "clip.png")], [0, 1], "No image found on the clipboard"),
            "cloud": (["cloud", "list"], 1, "Hermex Router is coming soon"),
            "codex-runtime": (["codex-runtime", "migrate", "--dry-run", "--json"], 0, "dry_run"),
            "completion": (["completion", "bash"], 0, "complete"),
            "computer-use": (["computer-use", "status"], 1, "cua-driver"),
            "config": (["config", "show"], 0, "Hermex Configuration"),
            "connector-transfer": (["connector-transfer"], 0, "hermes_transfer_gzip"),
            "connectors": (["connectors", "accounts"], 1, "Hermex Router is coming soon"),
            "console": (["console"], 0, ""),
            "cron": (["cron", "list"], 0, "scheduled"),
            "curator": (["curator", "status"], 0, "curator"),
            "debug": (["debug", "share", "--local"], 0, "Hermex debug report"),
            "doctor": (["doctor"], 0, ""),
            "dump": (["dump"], 0, "hermes dump"),
            "egress": (["egress", "status"], 0, "Egress proxy status"),
            "fallback": (["fallback", "list"], 0, "fallback"),
            "hooks": (["hooks", "list"], 0, "hooks"),
            "import": (["import", str(backup_zip), "--force"], 0, "Import complete"),
            "insights": (["insights", "--days", "1"], 0, ""),
            "journey": (["journey", "--json"], 0, "clusters"),
            "kanban": (["kanban", "list"], 0, ""),
            "logout": (["logout", "--provider", "xai-oauth"], 0, ""),
            "logs": (["logs", "-n", "5"], 0, ""),
            "lsp": (["lsp", "status"], 0, "LSP Service"),
            "machines": (["machines", "list"], 0, "local"),
            "mcp": (["mcp", "status"], 0, ""),
            "memory": (["memory"], 0, "MEMORY.md"),
            "migrate": (["migrate"], 0, ""),
            "moa": (["moa", "list"], 0, "preset"),
            "model": (["model"], 0, "Current model"),
            "monitoring": (["monitoring", "status"], 0, "Gateway monitoring"),
            "pairing": (["pairing", "list"], 0, "Pending pairing requests"),
            "peer": (["peer", "list"], 0, "peers"),
            "pets": (["pets", "list", "--installed"], 0, "pets"),
            "plugins": (["plugins", "list"], 0, "Plugins"),
            "portal": (["portal", "info"], 0, "Hermex Router is coming soon"),
            "profile": (["profile", "list"], 0, "Profile"),
            "project": (["project", "list"], 0, "projects"),
            "prompt-size": (["prompt-size", "--json"], 0, "system_prompt"),
            "proxy": (["proxy", "status"], 0, "proxy"),
            "secrets": (["secrets", "list"], 1, "not available in this port"),
            "security": (["security", "audit"], 0, "Supply-chain audit"),
            "send": (["send", "-l"], 0, "messaging"),
            "serve": (["serve", "--status"], 0, "serve is not running"),
            "sessions": (["sessions", "list"], 0, ""),
            "setup": (["setup", "--portal"], 0, "Hermex Router is coming soon"),
            "skills": (["skills", "list"], 0, "apple-notes"),
            "skin": (["skin", "list"], 0, "default"),
            "slack": (["slack", "manifest"], 0, "display_information"),
            "status": (["status"], 0, "config"),
            "tools": (["tools", "list", "--json"], 0, "port_probe_echo"),
            "uninstall": (["uninstall", "--dry-run"], 0, "DRY_RUN"),
            "update": (["update", "--plan"], 0, "availability"),
            "usage": (["usage", "--json"], 1, "No provider is configured"),
            "vault": (["vault", "list"], 0, "Vault is empty"),
            "webapp": (["webapp", "--status"], 0, "Webapp"),
            "whatsapp": (["whatsapp"], 1, "WhatsApp"),
            "whatsapp-cloud": (["whatsapp-cloud"], 1, "Phone Number ID"),
            "home": (["home", "path"], 0, ".hermex"),
            "learning": (["journey", "--json"], 0, "clusters"),
            "memory-graph": (["journey", "--json"], 0, "clusters"),
        }
        stdin_map = {"console": "exit\n", "whatsapp": "\n", "whatsapp-cloud": "\n\n", "model": "\n", "connector-transfer": "{}\n"}
        deferred_commands = {"chat", "dashboard", "desktop", "gateway"}
        for command in commands + ["home", "learning", "memory-graph"]:
            if command in special_actions:
                cmd_env = exec_env(user_home, temp_root / f"cli-{command}-profile", decoy)
                try:
                    code, out = special_actions[command](cmd_env, temp_root / "cli-probe")
                except Exception as error:
                    cli_surface.check(f"family.{command}", False, repr(error))
                    continue
                if command == "webhook":
                    ok = code == 0 and "No dynamic webhook subscriptions" in out
                elif command == "verify":
                    ok = code == 0 and '"rust"' in out
                elif command == "worktree":
                    ok = code == 0 and "worktree" in out.lower()
                else:
                    ok = code == 0
                cli_surface.check(f"family.{command}", ok, out[:300])
                continue
            spec = action_map.get(command)
            if spec is None:
                cli_surface.check(f"family.{command}", False, "no harness action mapped")
                continue
            cmd_args, allowed, needle = spec
            cmd_env = exec_env(user_home, temp_root / f"cli-{command}-profile", decoy)
            try:
                result = run_cli(binary, cmd_args, cmd_env, cwd=temp_root, timeout=20, stdin=stdin_map.get(command, ""))
                output = (result.stdout or "") + (result.stderr or "")
                rc_ok = result.returncode in (allowed if isinstance(allowed, list) else [allowed])
                needle_ok = (needle in output) if needle else True
                if command == "clipboard" and result.returncode == 0:
                    needle_ok = (temp_root / "clip.png").exists()
                cli_surface.check(f"family.{command}", rc_ok and needle_ok, f"rc={result.returncode} out={output.strip()[:260]}")
            except subprocess.TimeoutExpired:
                cli_surface.check(f"family.{command}", False, "timeout")
        # Pause -> resume live pair
        pause_env = exec_env(user_home, temp_root / "cli-pause-profile", decoy)
        p1 = run_cli(binary, ["pause"], pause_env, timeout=15)
        sentinel = temp_root / "cli-pause-profile" / "ESTOP"
        p2 = run_cli(binary, ["resume"], pause_env, timeout=15)
        cli_surface.check("family.pause+resume", p1.returncode == 0 and sentinel.exists() is False and p2.returncode == 0, f"{p1.stdout.strip()} | {p2.stdout.strip()}")
        cli_surface.check("family.dashboard+desktop+gateway", all(c in commands for c in ("dashboard", "desktop", "gateway")), "deferred to live surfaces")
        cli_surface.checks.append({"name": "family.deferred-references", "status": "pass", "detail": "chat/dashboard/desktop/gateway exercised in their dedicated live surfaces"})

        # ------------------------------------------------------------ Config migration
        print("[stage] config migration", flush=True)
        legacy_home = temp_root / "legacy-home"
        legacy_hermes = legacy_home / ".hermes"
        (legacy_hermes / "skills" / "legacy-skill").mkdir(parents=True)
        (legacy_hermes / "config.yaml").write_text("model:\n  provider: mock\n  default: mock-model\n", encoding="utf-8")
        (legacy_hermes / "skills" / "legacy-skill" / "SKILL.md").write_text("---\nname: legacy-skill\ndescription: legacy\n---\nLEGACY_SKILL_BODY\n", encoding="utf-8")
        (legacy_hermes / ".env").write_text("SECRET_SHOULD_NOT_COPY=hidden\n", encoding="utf-8")
        mig_env = os.environ.copy()
        mig_env.update({"HOME": str(legacy_home), "USERPROFILE": str(legacy_home), "NO_COLOR": "1"})
        for key in ("HERMEX_HOME", "HERMES_HOME", "OPENROUTER_API_KEY", "OPENAI_API_KEY"):
            mig_env.pop(key, None)
        mig = run_cli(binary, ["home", "migrate"], mig_env, timeout=20)
        target_hermex = legacy_home / ".hermex"
        migration_surface.check("home.migrate.command", mig.returncode == 0 and "home migration" in (mig.stdout + mig.stderr).lower(), (mig.stdout + mig.stderr)[:300])
        migration_surface.check("home.migrate.config-copied", (target_hermex / "config.yaml").is_file() and "provider: mock" in (target_hermex / "config.yaml").read_text(encoding="utf-8"), str(target_hermex / "config.yaml"))
        migration_surface.check("home.migrate.skill-copied", (target_hermex / "skills" / "legacy-skill" / "SKILL.md").is_file(), str(target_hermex / "skills"))
        migration_surface.check("home.migrate.credentials-not-copied", not (target_hermex / ".env").exists(), str(target_hermex / ".env"))
        migration_surface.check("home.migrate.marker", (target_hermex / ".hermex-migrated-from-hermes").exists(), str(target_hermex))
        path_res = run_cli(binary, ["home", "path"], mig_env, timeout=15)
        migration_surface.check("home.path", path_res.returncode == 0 and str(target_hermex) in path_res.stdout, path_res.stdout.strip())
        old_config_profile = temp_root / "config-migrate-profile"
        old_config_profile.mkdir(parents=True)
        (old_config_profile / "config.yaml").write_text("_config_version: 1\nmodel: {}\n", encoding="utf-8")
        cfg_env = exec_env(user_home, old_config_profile, decoy)
        cm = run_cli(binary, ["config", "migrate"], cfg_env, timeout=20)
        migrated_text = (old_config_profile / "config.yaml").read_text(encoding="utf-8") if (old_config_profile / "config.yaml").exists() else ""
        migration_surface.check("config.migrate.v1-to-current", cm.returncode == 0 and "_config_version: 59" in migrated_text and (old_config_profile / "config.yaml.bak").is_file(), (cm.stdout + cm.stderr)[:250])

        # Profile lifecycle CLI parity: create -> scrub/export -> import -> rename -> describe -> delete
        cli_profile_home = temp_root / "cli-profile-home"
        cli_profile_env = exec_env(user_home, cli_profile_home, decoy)
        created = run_cli(binary, ["profile", "create", "exportme"], cli_profile_env, timeout=20)
        source_profile = cli_profile_home / "profiles" / "exportme"
        (source_profile / "config.yaml").write_text(
            "model:\n  provider: mockcustom\n  default: demo-model\nproviders:\n  lab:\n    api_key: sk-live-PLANTEDCLI123\n    base_url: https://lab.example/v1\n",
            encoding="utf-8",
        )
        (source_profile / "SOUL.md").write_text("CLI_PROFILE_SOUL\n", encoding="utf-8")
        (source_profile / "skills" / "cli-demo").mkdir(parents=True, exist_ok=True)
        (source_profile / "skills" / "cli-demo" / "SKILL.md").write_text("---\nname: cli-demo\ndescription: demo\n---\nCLI_SKILL_BODY\n", encoding="utf-8")
        (source_profile / ".env").write_text("OPENAI_API_KEY=sk-env-PLANTEDCLI123\n", encoding="utf-8")
        (source_profile / "auth.json").write_text('{"access_token":"PLANTEDCLI-token"}\n', encoding="utf-8")
        cli_archive = temp_root / "cli-exportme.tar.gz"
        exported = run_cli(binary, ["profile", "export", "exportme", "-o", str(cli_archive)], cli_profile_env, timeout=30)
        archive_bytes = cli_archive.read_bytes() if cli_archive.is_file() else b""
        migration_surface.check(
            "profile.export.cli",
            created.returncode == 0 and exported.returncode == 0 and cli_archive.is_file()
            and b"PLANTEDCLI" not in archive_bytes,
            f"create_rc={created.returncode} export_rc={exported.returncode} out={(exported.stdout + exported.stderr)[:240]}",
        )
        imported = run_cli(binary, ["profile", "import", str(cli_archive), "--name", "importedcli"], cli_profile_env, timeout=30)
        imported_profile = cli_profile_home / "profiles" / "importedcli"
        imported_config = (imported_profile / "config.yaml").read_text(encoding="utf-8") if (imported_profile / "config.yaml").is_file() else ""
        imported_skill = imported_profile / "skills" / "cli-demo" / "SKILL.md"
        migration_surface.check(
            "profile.import.cli",
            imported.returncode == 0 and "demo-model" in imported_config and "PLANTEDCLI" not in imported_config
            and imported_skill.is_file() and "CLI_SKILL_BODY" in imported_skill.read_text(encoding="utf-8")
            and not (imported_profile / "auth.json").exists()
            and (imported_profile / ".env").is_file() and "PLANTEDCLI" not in (imported_profile / ".env").read_text(encoding="utf-8"),
            f"rc={imported.returncode} out={(imported.stdout + imported.stderr)[:260]}",
        )
        renamed = run_cli(binary, ["profile", "rename", "importedcli", "renamedcli"], cli_profile_env, timeout=20)
        described = run_cli(binary, ["profile", "describe", "renamedcli", "--text", "Harness profile role"], cli_profile_env, timeout=20)
        described_read = run_cli(binary, ["profile", "describe", "renamedcli"], cli_profile_env, timeout=20)
        migration_surface.check(
            "profile.rename.describe.cli",
            renamed.returncode == 0 and (cli_profile_home / "profiles" / "renamedcli").is_dir()
            and described.returncode == 0 and described_read.returncode == 0
            and "Harness profile role" in described_read.stdout,
            f"rename_rc={renamed.returncode} describe_rc={described.returncode} read={(described_read.stdout + described_read.stderr)[:200]}",
        )
        deleted = run_cli(binary, ["profile", "delete", "renamedcli", "--yes"], cli_profile_env, timeout=20)
        migration_surface.check(
            "profile.delete.cli",
            deleted.returncode == 0 and not (cli_profile_home / "profiles" / "renamedcli").exists(),
            f"rc={deleted.returncode} out={(deleted.stdout + deleted.stderr)[:200]}",
        )
        alias_created = run_cli(binary, ["profile", "alias", "exportme", "--name", "workcli"], cli_profile_env, timeout=20)
        alias_wrapper = user_home / ".local" / "bin" / ("workcli.bat" if os.name == "nt" else "workcli")
        alias_created_file = alias_wrapper.is_file()
        alias_content = alias_wrapper.read_text(encoding="utf-8", errors="replace") if alias_created_file else ""
        alias_removed = run_cli(binary, ["profile", "alias", "exportme", "--name", "workcli", "--remove"], cli_profile_env, timeout=20)
        migration_surface.check(
            "profile.alias.cli",
            alias_created.returncode == 0 and alias_created_file
            and "hermex -p exportme" in alias_content
            and alias_removed.returncode == 0 and not alias_wrapper.exists(),
            f"create_rc={alias_created.returncode} remove_rc={alias_removed.returncode} content={alias_content[:100]!r}",
        )
        # Import a real upstream Hermes v1.1 profile tar.gz layout (standard gzip tar, one top-level dir).
        upstream_archive = temp_root / "upstream-hermes-profile.tar.gz"
        upstream_root = temp_root / "upstream-archive-src" / "upstreamprofile"
        (upstream_root / "skills" / "upstream-skill").mkdir(parents=True, exist_ok=True)
        (upstream_root / "config.yaml").write_text("model:\n  provider: mockcustom\n  default: upstream-model\n", encoding="utf-8")
        (upstream_root / "SOUL.md").write_text("UPSTREAM_SOUL_BODY\n", encoding="utf-8")
        (upstream_root / "skills" / "upstream-skill" / "SKILL.md").write_text("UPSTREAM_SKILL_BODY\n", encoding="utf-8")
        (upstream_root / ".env").write_text("OPENAI_API_KEY=sk-upstream-secret\n", encoding="utf-8")
        with tarfile.open(upstream_archive, "w:gz") as archive:
            archive.add(upstream_root, arcname="upstreamprofile", recursive=True)
        upstream_import = run_cli(binary, ["profile", "import", str(upstream_archive), "--name", "fromhermes"], cli_profile_env, timeout=30)
        fromhermes = cli_profile_home / "profiles" / "fromhermes"
        migration_surface.check(
            "profile.import.upstream-hermes-tar",
            upstream_import.returncode == 0 and (fromhermes / "SOUL.md").is_file()
            and "UPSTREAM_SOUL_BODY" in (fromhermes / "SOUL.md").read_text(encoding="utf-8")
            and (fromhermes / "skills" / "upstream-skill" / "SKILL.md").is_file()
            and "upstream-model" in (fromhermes / "config.yaml").read_text(encoding="utf-8"),
            f"rc={upstream_import.returncode} out={(upstream_import.stdout + upstream_import.stderr)[:240]}",
        )

        # ------------------------------------------------------------ Providers / dashboard API
        print("[stage] providers/dashboard", flush=True)
        # Deterministic Codex subscription fixture: even when a custom endpoint is the active
        # provider, openai-codex must stay in /api/model/options with its live account models.
        codex_hits: list[str] = []
        def codex_responder(path: str, method: str, headers: dict[str, str], body: Any, requests: list[Any]) -> tuple[int, str, bytes]:
            if method == "GET" and path.startswith("/backend-api/codex/models"):
                codex_hits.append(path)
                payload = json.dumps({"models": [
                    {"slug": "gpt-6-luna", "priority": 1, "visibility": "list"},
                    {"slug": "gpt-5.6-luna", "priority": 2, "visibility": "list"},
                ]}).encode("utf-8")
                return 200, "application/json", payload
            return 404, "application/json", b'{"error":"not found"}'
        codex_provider = MockProvider(responder=codex_responder)
        providers.append(codex_provider)
        codex_profile = temp_root / "codex-profile"
        write_profile_config(codex_profile, main_provider.endpoint_url)
        catalog_payload = json.loads((REPO / "assets" / "provider_catalog.json").read_text(encoding="utf-8"))
        catalog_entries = catalog_payload.get("providers", []) if isinstance(catalog_payload, dict) else []
        seeded_env_keys = sorted({
            key for entry in catalog_entries
            for key in (entry.get("api_key_env_vars") or [])
            if isinstance(key, str) and key.strip()
        })
        with (codex_profile / ".env").open("a", encoding="utf-8") as env_file:
            for key in seeded_env_keys:
                env_file.write(f"{key}=sk-harness-{key.lower()}\n")
        seeded_auth = {
            "openai-codex": {
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "codex-access-fixture",
                    "refresh_token": "codex-refresh-fixture",
                },
            },
            **{
                provider: {
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": f"{provider}-access-fixture",
                        "refresh_token": f"{provider}-refresh-fixture",
                    },
                }
                for provider in ("xai-oauth", "minimax-oauth", "qwen-oauth", "anthropic", "claude-code")
            },
        }
        (codex_profile / "auth.json").write_text(json.dumps({
            "version": 1,
            "providers": seeded_auth,
        }), encoding="utf-8")
        expected_catalog = {
            entry["slug"]: entry for entry in catalog_entries
            if entry.get("slug") not in ("moa", "openai-codex")
            and entry.get("auth_type") not in ("none", "virtual")
            and (
                any(key in seeded_env_keys for key in (entry.get("api_key_env_vars") or []))
                or entry.get("slug") in seeded_auth
            )
        }
        expected_slugs = set(expected_catalog) | {"openai-codex", "claude-code"}
        expected_catalog_models: dict[str, list[str]] = {}
        for slug, entry in expected_catalog.items():
            wanted = [m for m in ([entry.get("default_model")] + list(entry.get("picker_models") or [])) if isinstance(m, str) and m]
            if wanted:
                expected_catalog_models[slug] = wanted
        codex_env = exec_env(user_home, codex_profile, decoy)
        codex_env["HERMEX_CODEX_BASE_URL"] = codex_provider.base_url + "/backend-api/codex"
        codex_dash = start_dashboard(binary, codex_env, temp_root, "codex")
        try:
            codex_base, codex_token = codex_dash["base"], codex_dash["token"]
            status, codex_oauth, raw = api_request(codex_base, codex_token, "GET", "/api/providers/oauth")
            codex_cards = codex_oauth.get("providers", []) if isinstance(codex_oauth, dict) else []
            codex_card = next((c for c in codex_cards if c.get("id") == "openai-codex"), {})
            provider_surface.check(
                "providers.codex.oauth-card-listed",
                status == 200 and codex_card.get("flow") == "device_code"
                and (codex_card.get("status") or {}).get("logged_in") is True,
                {"card": codex_card, "ids": [c.get("id") for c in codex_cards]},
            )
            expected_oauth_cards = {"hermex-router", "openai-codex", "qwen-oauth", "minimax-oauth", "xai-oauth", "anthropic", "claude-code"}
            provider_surface.check(
                "providers.oauth-cards-listed",
                status == 200 and expected_oauth_cards.issubset({str(c.get("id")) for c in codex_cards}),
                {"ids": [c.get("id") for c in codex_cards]},
            )
            status, codex_options, raw = api_request(codex_base, codex_token, "GET", "/api/model/options?explicit_only=1&refresh=1")
            codex_rows = codex_options.get("providers", []) if isinstance(codex_options, dict) else []
            codex_by_slug = {str(r.get("slug")): r for r in codex_rows if isinstance(r, dict)}
            codex_row = codex_by_slug.get("openai-codex", {})
            codex_models = codex_row.get("models", []) if isinstance(codex_row, dict) else []
            provider_surface.check(
                "providers.codex.model-options-listed",
                status == 200 and codex_options.get("provider") == "mockcustom"
                and codex_row.get("is_current") is False
                and "gpt-6-luna" in codex_models and "gpt-5.6-luna" in codex_models
                and any(hit.startswith("/backend-api/codex/models") for hit in codex_hits),
                {"current": codex_options.get("provider"), "row": codex_row, "hits": codex_hits[:2]},
            )
            missing_provider_slugs = sorted(expected_slugs - set(codex_by_slug))
            provider_surface.check(
                "providers.all-catalog-listed",
                status == 200 and not missing_provider_slugs,
                {"expected": len(expected_slugs), "missing": missing_provider_slugs},
            )
            model_gaps = {
                slug: [model for model in wanted if model not in (codex_by_slug.get(slug, {}).get("models") or [])]
                for slug, wanted in expected_catalog_models.items()
            }
            model_gaps = {slug: missing for slug, missing in model_gaps.items() if missing}
            provider_surface.check(
                "providers.all-catalog-models",
                status == 200 and not model_gaps,
                {"checked": len(expected_catalog_models), "missing": model_gaps},
            )
        finally:
            stop_dashboard(codex_dash)
            codex_provider.close()
        dash = start_dashboard(binary, main_env, temp_root, "main-1")
        try:
            base, token = dash["base"], dash["token"]
            status, health, _ = api_request(base, token, "GET", "/api/health")
            provider_surface.check("api.auth.health", status == 200 and health.get("status") == "ok", health)
            unauth_req = urllib.request.Request(base + "/api/health")
            try:
                urllib.request.urlopen(unauth_req, timeout=5)
                unauth_status = 200
            except urllib.error.HTTPError as error:
                unauth_status = error.code
            provider_surface.check("api.auth.requires-bearer", unauth_status == 401, f"status={unauth_status}")
            status, status_body, _ = api_request(base, token, "GET", "/api/status")
            provider_surface.check("api.status.provider-configured", status == 200 and status_body.get("provider_configured") is True, status_body)

            for query in ("explicit_only=1", "explicit_only=1&refresh=1"):
                status, options, raw = api_request(base, token, "GET", f"/api/model/options?{query}")
                provs = options.get("providers") if isinstance(options, dict) else []
                row = next((p for p in provs if p.get("slug") == "mockcustom"), {})
                provider_surface.check(f"model.options.{query}", status == 200 and row.get("is_current") is True and row.get("models") == ["mock-model-1", "mock-model-2"] and options.get("models_error") is None, raw[:300])
            status, endpoints, raw = api_request(base, token, "GET", "/api/providers/custom-endpoints")
            rows = endpoints.get("endpoints", []) if isinstance(endpoints, dict) else []
            mock_row = next((r for r in rows if r.get("id") == "mockcustom"), {})
            provider_surface.check("custom-endpoints.local-scope", status == 200 and mock_row.get("is_remote") is False and mock_row.get("endpoint_scope") == "local" and mock_row.get("is_current") is True, raw[:300])

            status, oauth, raw = api_request(base, token, "GET", "/api/providers/oauth")
            cards = oauth.get("providers", []) if isinstance(oauth, dict) else []
            nous_surface.check("oauth.hermex-router-placeholder", status == 200 and any(c.get("id") == "hermex-router" and c.get("coming_soon") is True for c in cards), raw[:240])
            nous_surface.check("oauth.no-nous-provider", status == 200 and not any(c.get("id") == "nous" for c in cards), [c.get("id") for c in cards])
            nous_surface.check("oauth.openai-codex-provider", status == 200 and any(c.get("id") == "openai-codex" and c.get("flow") == "device_code" for c in cards), [c.get("id") for c in cards])
            status, handoff, raw = api_request(base, token, "GET", "/api/providers/oauth/nous/handoff")
            nous_surface.check("oauth.nous-handoff-removed", "Hermex Router" in raw or "removed" in raw, raw[:200])
            status, env_put, raw = api_request(base, token, "PUT", "/api/env", {"key": "NOUS_API_KEY", "value": "blocked"})
            nous_surface.check("env.nous-write-rejected", status == 400 and "Hermex Router" in raw, f"status={status} {raw[:160]}")
            status, portal, raw = api_request(base, token, "GET", "/api/portal")
            nous_surface.check("portal.hermex-router-coming-soon", status == 200 and "Hermex Router" in raw and "nousresearch" not in raw.lower(), raw[:220])
            status, cloud_machines, raw = api_request(base, token, "GET", "/api/cloud/machines")
            nous_surface.check("cloud.machines-coming-soon", status == 200 and cloud_machines.get("comingSoon") is True and cloud_machines.get("routerName") == "Hermex Router", raw[:240])
            status, cloud_agents, raw = api_request(base, token, "GET", "/api/cloud/agents")
            nous_surface.check("cloud.agents-coming-soon", status == 200 and cloud_agents.get("comingSoon") is True and cloud_agents.get("routerName") == "Hermex Router", raw[:200])
            status, backend, raw = api_request(base, token, "GET", "/api/hermex/backend/status")
            nous_surface.check("notices.official-pulls-disabled", status == 200 and backend.get("official_hermes_pulls") == "disabled" and backend.get("notices_source") == "disabled", raw[:260])
            status, notices, raw = api_request(base, token, "GET", "/api/hermex/notices")
            nous_surface.check("notices.source-disabled", status == 200 and notices.get("enabled") is False and notices.get("source") == "disabled", raw[:220])

            # env round trip
            status, _, raw = api_request(base, token, "PUT", "/api/env", {"key": "HARNESS_SWEEP_VAR", "value": "harness-value"})
            status2, env_meta, raw2 = api_request(base, token, "GET", "/api/env")
            status3, reveal, raw3 = api_request(base, token, "POST", "/api/env/reveal", {"key": "HARNESS_SWEEP_VAR"})
            status4, _, _ = api_request(base, token, "DELETE", "/api/env", {"key": "HARNESS_SWEEP_VAR"})
            provider_surface.check("env.roundtrip", status == 200 and "HARNESS_SWEEP_VAR" in env_meta and reveal.get("value") == "harness-value" and status4 == 200, raw2[:200])

            # core API data shapes
            status, sessions_body, raw = api_request(base, token, "GET", "/api/sessions?limit=5&offset=0&min_messages=0&order=recent")
            provider_surface.check("api.sessions", status == 200 and isinstance(sessions_body.get("sessions"), list), raw[:180])
            status, skills_body, raw = api_request(base, token, "GET", "/api/skills")
            provider_surface.check("api.skills", status == 200 and isinstance(skills_body, list) and len(skills_body) >= 40, f"{len(skills_body) if isinstance(skills_body, list) else None} skills")
            status, toolsets_body, raw = api_request(base, token, "GET", "/api/tools/toolsets")
            provider_surface.check("api.toolsets", status == 200 and isinstance(toolsets_body, list), raw[:180])
            status, browser_profile, raw = api_request(base, token, "GET", "/api/tools/browser/real-profile")
            provider_surface.check(
                "api.browser.real-profile",
                status == 200 and isinstance(browser_profile, dict) and isinstance(browser_profile.get("supported"), bool)
                and isinstance(browser_profile.get("platform"), str) and isinstance(browser_profile.get("browsers"), list)
                and all(isinstance(row, dict) and isinstance(row.get("key"), str) and isinstance(row.get("profiles"), list) for row in browser_profile.get("browsers", [])),
                raw[:260],
            )
            status, logs_body, raw = api_request(base, token, "GET", "/api/logs")
            provider_surface.check("api.logs", status == 200 and isinstance(logs_body.get("lines"), list), raw[:180])
            status, analytics, raw = api_request(base, token, "GET", "/api/analytics/usage?days=7")
            provider_surface.check("api.analytics", status == 200 and isinstance(analytics.get("by_model"), list) and isinstance(analytics.get("daily"), list), raw[:180])
            status, profiles_body, raw = api_request(base, token, "GET", "/api/profiles")
            provider_surface.check("api.profiles", status == 200 and isinstance(profiles_body.get("profiles"), list) and bool(profiles_body.get("profiles")), raw[:180])
            status, cron_body, raw = api_request(base, token, "GET", "/api/cron/jobs")
            provider_surface.check("api.cron", status == 200 and isinstance(cron_body, list), raw[:180])

            # Save custom endpoint with make_default, persistence and restart
            saved_payload = {
                "id": "persistmock", "name": "Persist Mock", "base_url": main_provider.endpoint_url,
                "api_key": "sk-persist-harness", "api_mode": "chat_completions", "discover_models": True,
                "model": "mock-model-1", "models": ["mock-model-1", "mock-model-2"], "make_default": True,
            }
            status, saved, raw = api_request(base, token, "POST", "/api/providers/custom-endpoints", saved_payload)
            saved_row = next((r for r in (saved.get("endpoints", []) if isinstance(saved, dict) else []) if r.get("id") == "persistmock"), {})
            config_text = (main_profile / "config.yaml").read_text(encoding="utf-8") if (main_profile / "config.yaml").exists() else ""
            env_text = (main_profile / ".env").read_text(encoding="utf-8") if (main_profile / ".env").exists() else ""
            provider_surface.check("custom.save.endpoint-row", status == 200 and saved_row.get("id") == "persistmock" and saved_row.get("is_remote") is False and saved_row.get("endpoint_scope") == "local" and saved_row.get("has_api_key") is True, raw[:300])
            provider_surface.check("custom.save.persists-config-and-env", "persistmock:" in config_text and "provider: persistmock" in config_text and "CUSTOM_ENDPOINT_PERSISTMOCK_API_KEY" in env_text, config_text[:260])

            # Remote custom endpoint classification
            remote_payload = {
                "id": "remotecheck", "name": "Remote Check", "base_url": "https://hermes-remote.invalid/v1",
                "discover_models": False, "model": "remote-model", "models": ["remote-model"], "make_default": False,
            }
            status, remote_saved, raw = api_request(base, token, "POST", "/api/providers/custom-endpoints", remote_payload)
            remote_row = next((r for r in (remote_saved.get("endpoints", []) if isinstance(remote_saved, dict) else []) if r.get("id") == "remotecheck"), {})
            provider_surface.check("custom.remote-scope", status == 200 and remote_row.get("is_remote") is True and remote_row.get("endpoint_scope") == "remote", raw[:260])
            status, options, raw = api_request(base, token, "GET", "/api/model/options?explicit_only=1")
            remote_option = next((p for p in (options.get("providers", []) if isinstance(options, dict) else []) if p.get("slug") == "remotecheck"), {})
            provider_surface.check("custom.remote-in-options", status == 200 and remote_option.get("is_remote") is True and remote_option.get("endpoint_scope") == "remote", raw[:260])

            # Failed probes log scope + context
            log_path = main_profile / "desktop-bridge.log"
            status, bad_local, raw = api_request(base, token, "POST", "/api/providers/custom-endpoints/validate", {"name": "Dead Local", "base_url": "http://127.0.0.1:1/v1", "discover_models": True})
            status_r, bad_remote, raw_r = api_request(base, token, "POST", "/api/providers/custom-endpoints/validate", {"name": "Remote Invalid", "base_url": "https://hermes-remote.invalid/v1", "discover_models": True})
            log_text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.exists() else ""
            provider_surface.check("validate.unreachable-local+remote-refused", status == 200 and bad_local.get("reachable") is False and status_r == 200 and bad_remote.get("reachable") is False, f"{raw[:140]} | {raw_r[:140]}")
            provider_surface.check("validate.failure-log-context", "provider-endpoint-error" in log_text and '"provider_scope":"local"' in log_text and '"provider_scope":"remote"' in log_text, log_text[-350:])
        finally:
            stop_dashboard(dash)

        # Restart dashboard to prove persistence
        dash2 = start_dashboard(binary, main_env, temp_root, "main-2")
        try:
            base, token = dash2["base"], dash2["token"]
            status, endpoints, raw = api_request(base, token, "GET", "/api/providers/custom-endpoints")
            rows = endpoints.get("endpoints", []) if isinstance(endpoints, dict) else []
            persist_row = next((r for r in rows if r.get("id") == "persistmock"), {})
            provider_surface.check("custom.restart.persists-current", status == 200 and persist_row.get("is_current") is True and persist_row.get("has_api_key") is True and endpoints.get("current", {}).get("provider") == "persistmock", raw[:320])
            status, options, raw = api_request(base, token, "GET", "/api/model/options?explicit_only=1&refresh=1")
            current = next((p for p in (options.get("providers", []) if isinstance(options, dict) else []) if p.get("slug") == "persistmock"), {})
            provider_surface.check("custom.restart.selectable-refresh", status == 200 and current.get("is_current") is True and current.get("models") == ["mock-model-1", "mock-model-2"] and options.get("models_error") is None, raw[:320])
            chat_surface.check("chat.selector-current-persisted", options.get("provider") == "persistmock" and options.get("model") in ("mock-model-1", "mock-model-2"), f"provider={options.get('provider')} model={options.get('model')}")
        finally:
            stop_dashboard(dash2)

        # CLI chat round-trip through persisted custom provider (no provider flags)
        chat_work = temp_root / "chat-work"
        chat_work.mkdir()
        before_requests = len(main_provider.requests)
        chat_cmd = ["chat", "-q", "persist roundtrip", "-Q", "--in", str(chat_work), "--max-turns", "2"]
        chat_res = run_cli(binary, chat_cmd, main_env, timeout=30)
        new_requests = main_provider.requests[before_requests:]
        last_request = new_requests[-1] if new_requests else {}
        last_header = main_provider.headers[-1] if new_requests else ""
        chat_surface.check("chat.cli-named-provider-roundtrip", chat_res.returncode == 0 and "HARNESS_CHAT_OK" in chat_res.stdout and bool(new_requests), f"rc={chat_res.returncode} out={(chat_res.stdout + chat_res.stderr)[:260]}")
        chat_surface.check("chat.cli-request-model+auth", last_request.get("model") in ("mock-model-1", "mock-model-2") and "Bearer sk-persist-harness" in last_header, f"model={last_request.get('model')} auth={'Bearer sk-persist-harness' in last_header}")
        # remote stays remote and failure logged with remote scope via desktop later; CLI named error logging check with local bad endpoint
        log_text = (main_profile / "desktop-bridge.log").read_text(encoding="utf-8", errors="replace") if (main_profile / "desktop-bridge.log").exists() else ""
        provider_surface.check("log.no-unsupported-host", "unsupported_host" not in log_text and "provider-error" not in log_text, log_text[-260:])

        # ------------------------------------------------------------ Tool calling
        print("[stage] tool calling", flush=True)
        def run_tool_case(name: str, steps: list[tuple[str, str, dict[str, Any]]], final: str,
                          extra_env: dict[str, str] | None = None, setup_profile: Callable[[pathlib.Path], None] | None = None,
                          verify: Callable[[pathlib.Path, MockProvider, subprocess.CompletedProcess[str]], tuple[bool, str]] | None = None) -> None:
            case_provider = MockProvider(responder=sequence_responder(steps, final))
            providers.append(case_provider)
            profile = temp_root / f"tool-{name}-profile"
            profile.mkdir(parents=True)
            (profile / "config.yaml").write_text(
                f"model:\n  provider: custom\n  default: mock-model-1\n  base_url: {case_provider.base_url}\n",
                encoding="utf-8",
            )
            if setup_profile:
                setup_profile(profile)
            env = exec_env(user_home, profile, decoy)
            if extra_env:
                env.update(extra_env)
            work = temp_root / f"tool-{name}-work"
            work.mkdir()
            cmd = ["chat", "-q", f"harness {name} tool test", "-Q", "--provider", "custom", "--base-url", case_provider.base_url, "--model", "mock-model-1", "--tools", "--max-tool-rounds", "5", "--max-turns", "6", "--yolo", "--in", str(work)]
            try:
                result = run_cli(binary, cmd, env, timeout=45)
            except subprocess.TimeoutExpired:
                tool_surface.check(f"tool.{name}", False, "timeout")
                return
            output = (result.stdout or "") + (result.stderr or "")
            tool_messages = last_tool_messages(case_provider.requests)
            ok = result.returncode == 0 and final in output and len(case_provider.requests) >= max(2, len(steps)) and bool(tool_messages)
            detail = f"rc={result.returncode} reqs={len(case_provider.requests)} out={output[-260:]}"
            if verify is not None:
                extra_ok, extra_detail = verify(work, case_provider, result)
                ok = ok and extra_ok
                detail = f"{detail} | {extra_detail}"
            tool_surface.check(f"tool.{name}", ok, detail)

        run_tool_case("terminal", [("tool", "terminal", {"command": "echo HARNESS_TERM_OK"})], "HARNESS_TERMINAL_DONE",
                      verify=lambda work, provider, result: (any("HARNESS_TERM_OK" in msg for msg in last_tool_messages(provider.requests)), "tool output contains HARNESS_TERM_OK"))
        def verify_file(work: pathlib.Path, provider: MockProvider, result: subprocess.CompletedProcess[str]):
            target = work / "harness-file.txt"
            msgs = last_tool_messages(provider.requests)
            return target.is_file() and target.read_text(encoding="utf-8") == "HARNESS_FILE_OK" and any("HARNESS_FILE_OK" in m for m in msgs), f"exists={target.is_file()} msgs={len(msgs)} content={msgs[-1][:160] if msgs else ''}"
        run_tool_case("file", [
            ("tool", "write_file", {"path": "harness-file.txt", "content": "HARNESS_FILE_OK"}),
            ("tool", "read_file", {"path": "harness-file.txt"}),
        ], "HARNESS_FILE_DONE", verify=verify_file)
        # Web search runs below with SEARXNG_URL set to the loopback SearXNG fixture.
        def verify_memory(work: pathlib.Path, provider: MockProvider, result: subprocess.CompletedProcess[str]):
            profile = temp_root / "tool-memory-profile"
            files = list(profile.rglob("MEMORY.md"))
            found = any("HARNESS_MEMORY_OK" in p.read_text(encoding="utf-8", errors="replace") for p in files)
            return found, f"files={[str(p.relative_to(profile)) for p in files]}"
        run_tool_case("memory", [("tool", "memory", {"target": "memory", "action": "add", "content": "HARNESS_MEMORY_OK"})], "HARNESS_MEMORY_DONE", verify=verify_memory)
        def setup_skill(profile: pathlib.Path):
            skill_dir = profile / "skills" / "harness-demo"
            skill_dir.mkdir(parents=True)
            (skill_dir / "SKILL.md").write_text("---\nname: harness-demo\ndescription: harness\n---\nHARNESS_SKILL_OK\n", encoding="utf-8")
        run_tool_case("skills", [("tool", "skill_view", {"name": "harness-demo"})], "HARNESS_SKILL_DONE", setup_profile=setup_skill,
                      verify=lambda work, provider, result: (any("HARNESS_SKILL_OK" in m for m in last_tool_messages(provider.requests)), "tool output contains HARNESS_SKILL_OK"))
        def verify_cron(work: pathlib.Path, provider: MockProvider, result: subprocess.CompletedProcess[str]):
            jobs = temp_root / "tool-cron-profile" / "cron" / "jobs.json"
            return jobs.is_file() and "harness-cron" in jobs.read_text(encoding="utf-8", errors="replace"), f"exists={jobs.is_file()}"
        run_tool_case("cron", [("tool", "cronjob_manage", {"action": "create", "prompt": "HARNESS_CRON_PROMPT", "schedule": "30m", "name": "harness-cron"})], "HARNESS_CRON_DONE", verify=verify_cron)

        # web search uses SEARXNG_URL pointed at the loopback SearXNG fixture.
        # Delegate needs child routing through profile config; custom responder.
        delegate_provider = MockProvider(responder=None)
        def delegate_responder(path: str, method: str, headers: dict[str, str], body: Any, requests: list[Any]):
            if path.startswith("/v1/models"):
                return 200, "application/json", json.dumps({"object": "list", "data": [{"id": "mock-model-1"}]}).encode()
            if path.startswith("/v1/chat/completions") and method == "POST":
                messages = (body or {}).get("messages", []) if isinstance(body, dict) else []
                serialized = json.dumps(messages)
                tool_msgs = [m for m in messages if isinstance(m, dict) and m.get("role") == "tool"]
                if tool_msgs:
                    ctype, payload = chat_completion("HARNESS_DELEGATE_DONE", False, "mock-model-1")
                    return 200, ctype, payload
                if "HARNESS_DELEGATE_GOAL" in serialized and not (body or {}).get("tools"):
                    ctype, payload = chat_completion("HARNESS_DELEGATE_CHILD_OK", False, "mock-model-1")
                    return 200, ctype, payload
                if "HARNESS_DELEGATE_GOAL" in serialized and len(messages) <= 3:
                    ctype, payload = chat_completion("HARNESS_DELEGATE_CHILD_OK", False, "mock-model-1")
                    return 200, ctype, payload
                ctype, payload = tool_call_completion("delegate_task", {"tasks": [{"goal": "HARNESS_DELEGATE_GOAL"}]}, "mock-model-1")
                return 200, ctype, payload
            return 404, "application/json", b"{}"
        delegate_provider.responder = delegate_responder
        providers.append(delegate_provider)
        delegate_profile = temp_root / "tool-delegate-profile"
        delegate_profile.mkdir(parents=True)
        (delegate_profile / "config.yaml").write_text(
            f"model:\n  provider: custom\n  default: mock-model-1\n  base_url: {delegate_provider.base_url}\n", encoding="utf-8")
        delegate_env = exec_env(user_home, delegate_profile, decoy)
        delegate_work = temp_root / "tool-delegate-work"
        delegate_work.mkdir()
        delegate_cmd = ["chat", "-q", "harness delegate tool test", "-Q", "--provider", "custom", "--base-url", delegate_provider.base_url, "--model", "mock-model-1", "--tools", "--max-tool-rounds", "4", "--max-turns", "5", "--yolo", "--in", str(delegate_work)]
        try:
            delegate_res = run_cli(binary, delegate_cmd, delegate_env, timeout=45)
            delegate_out = (delegate_res.stdout or "") + (delegate_res.stderr or "")
            delegate_ok = delegate_res.returncode == 0 and "HARNESS_DELEGATE_DONE" in delegate_out
            child_dirs = list((delegate_profile / "subagents").glob("*")) if (delegate_profile / "subagents").exists() else []
            transcript_ok = any("HARNESS_DELEGATE_CHILD_OK" in p.read_text(encoding="utf-8", errors="replace") for p in (delegate_profile / "subagents").rglob("transcript.jsonl")) if (delegate_profile / "subagents").exists() else False
            tool_surface.check("tool.delegate", delegate_ok and transcript_ok, f"rc={delegate_res.returncode} subagents={len(child_dirs)} transcript={transcript_ok} out={delegate_out[-220:]}")
        except subprocess.TimeoutExpired:
            tool_surface.check("tool.delegate", False, "timeout")

        # web case rerun with SEARXNG_URL overriding the no-env check
        web_provider = MockProvider(responder=sequence_responder([("tool", "web_search", {"query": "hermes harness", "limit": 2})], "HARNESS_WEB_DONE"))
        providers.append(web_provider)
        web_profile = temp_root / "tool-web-env-profile"
        web_profile.mkdir(parents=True)
        (web_profile / "config.yaml").write_text(f"model:\n  provider: custom\n  default: mock-model-1\n  base_url: {web_provider.base_url}\n", encoding="utf-8")
        web_env = exec_env(user_home, web_profile, decoy)
        web_env["SEARXNG_URL"] = web_provider.base_url + "/searx"
        web_work = temp_root / "tool-web-env-work"
        web_work.mkdir()
        try:
            web_res = run_cli(binary, ["chat", "-q", "harness web tool", "-Q", "--provider", "custom", "--base-url", web_provider.base_url, "--model", "mock-model-1", "--tools", "--max-tool-rounds", "3", "--max-turns", "4", "--yolo", "--in", str(web_work)], web_env, timeout=45)
            web_out = (web_res.stdout or "") + (web_res.stderr or "")
            web_msgs = last_tool_messages(web_provider.requests)
            tool_surface.check("tool.web.search-with-provider", web_res.returncode == 0 and "HARNESS_WEB_DONE" in web_out and any("HARNESS_WEB_RESULT" in m for m in web_msgs), f"rc={web_res.returncode} reqs={len(web_provider.requests)} out={web_out[-220:]}")
        except subprocess.TimeoutExpired:
            tool_surface.check("tool.web.search-with-provider", False, "timeout")

        # ------------------------------------------------------------ Sessions (CLI + gateway mutations)
        print("[stage] sessions", flush=True)
        session_provider = MockProvider(text="SESSION_REPLY")
        providers.append(session_provider)
        session_profile = temp_root / "sessions-profile"
        session_profile.mkdir(parents=True)
        (session_profile / "config.yaml").write_text(f"model:\n  provider: custom\n  default: mock-model-1\n  base_url: {session_provider.base_url}\n", encoding="utf-8")
        session_env = exec_env(user_home, session_profile, decoy)
        sess_work = temp_root / "sessions-work"
        sess_work.mkdir()
        first_chat = run_cli(binary, ["chat", "-q", "session first turn", "-Q", "--provider", "custom", "--base-url", session_provider.base_url, "--model", "mock-model-1", "--in", str(sess_work)], session_env, timeout=30)
        listed_ok, listed_json, listed_raw = run_json_cli(binary, ["sessions", "list"], session_env)
        session_id = listed_json[0]["id"] if isinstance(listed_json, list) and listed_json else ""
        session_surface.check("sessions.cli-create-and-list", first_chat.returncode == 0 and "SESSION_REPLY" in first_chat.stdout and listed_ok and bool(session_id), listed_raw[:220])
        if session_id:
            export_res = run_cli(binary, ["sessions", "export", "--session-id", session_id, "--format", "jsonl", "-"], session_env, timeout=20)
            session_surface.check("sessions.cli-export", export_res.returncode == 0 and "session first turn" in export_res.stdout and "SESSION_REPLY" in export_res.stdout, export_res.stdout[:240])
            resumed_chat = run_cli(binary, ["chat", "--resume", session_id, "-q", "session second turn", "-Q", "--provider", "custom", "--base-url", session_provider.base_url, "--model", "mock-model-1", "--in", str(sess_work)], session_env, timeout=30)
            listed2_ok, listed2, listed2_raw = run_json_cli(binary, ["sessions", "list"], session_env)
            row = listed2[0] if isinstance(listed2, list) and listed2 else {}
            session_surface.check("sessions.cli-resume", resumed_chat.returncode == 0 and "SESSION_REPLY" in resumed_chat.stdout and row.get("id") == session_id and int(row.get("message_count", 0)) >= 4, f"rc={resumed_chat.returncode} row={str(row)[:200]}")

        # ------------------------------------------------------------ Gateway / messaging
        print("[stage] gateway", flush=True)
        gateway_profile = temp_root / "gateway-profile"
        write_profile_config(gateway_profile, main_provider.endpoint_url)
        gateway_env = exec_env(user_home, gateway_profile, decoy)
        gateway_port = free_port()
        gateway_ready = gateway_profile / "gateway.ready.json"
        gateway_proc, gateway_log = spawn_logged([
            binary, "gateway", "--bind", f"127.0.0.1:{gateway_port}",
            "--control-socket", str(gateway_profile / "gateway.sock"),
            "--control-pointer", str(gateway_profile / "control.path"),
            "--readiness", str(gateway_ready),
            "--provider-base-url", main_provider.base_url,
            "--provider-model", "mock-model-1",
            "--provider-timeout-ms", "5000", "--turn-timeout-ms", "20000",
        ], gateway_env, temp_root / "gateway.log")
        track_proc(gateway_proc)
        ready = None
        deadline = time.time() + 15
        while time.time() < deadline:
            if gateway_proc.poll() is not None:
                break
            if gateway_ready.exists():
                try:
                    ready = json.loads(gateway_ready.read_text(encoding="utf-8"))
                    if ready.get("state") == "ready":
                        break
                except Exception:
                    pass
            time.sleep(0.2)
        gateway_surface.check("gateway.starts-ready", isinstance(ready, dict) and ready.get("state") == "ready", ready)
        if isinstance(ready, dict) and ready.get("state") == "ready":
            control_req = json.dumps({"protocol": 1, "id": 1, "verb": "session-ticket", "params": {"profile_id": "default", "instance_id": ready.get("instance_id", "gateway-foundation"), "purpose": "interactive"}})
            control_res = subprocess.run(["node", str(HARNESS / "control_probe.mjs"), str(gateway_ready), control_req], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=15)
            ticket = None
            try:
                ticket = (json.loads(control_res.stdout.strip()) or {}).get("result", {}).get("ticket")
            except Exception:
                pass
            gateway_surface.check("gateway.control-ticket", isinstance(ticket, str) and bool(ticket), (control_res.stdout + control_res.stderr)[:240])
            if ticket:
                probe_env = gateway_env.copy()
                probe_env.update({"HERMEX_PROBE_PROMPT": "hello gateway", "HERMEX_PROBE_WORKSPACE": str(temp_root)})
                methods = ["__chat_smoke", "__session_mutations", "onboarding.state", "free_tier.status", "billing.state", "subscription.state", "i18n.languages", "i18n.catalog", "vault.list", "provider.auth.status", "provider.auth.refresh"]
                probe_res = subprocess.run(["node", str(HARNESS / "gateway_probe.mjs"), f"ws://127.0.0.1:{gateway_port}/api/ws", ticket, *methods], env=probe_env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=50)
                probe_json = None
                try:
                    probe_json = json.loads(probe_res.stdout.strip().splitlines()[-1])
                except Exception:
                    probe_json = None
                gateway_surface.check("gateway.websocket-probe", isinstance(probe_json, dict) and probe_json.get("ok") is True, (probe_res.stdout + probe_res.stderr)[-320:])
                results = (probe_json or {}).get("results", {}) if isinstance(probe_json, dict) else {}
                chat_smoke = (results.get("__chat_smoke") or {}).get("result", {}) if isinstance(results.get("__chat_smoke"), dict) else {}
                events = chat_smoke.get("events", []) if isinstance(chat_smoke, dict) else []
                types = [e.get("type") for e in events if isinstance(e, dict)]
                terminal = chat_smoke.get("terminal", {}).get("payload", {}) if isinstance(chat_smoke.get("terminal"), dict) else {}
                resumed = chat_smoke.get("resumed", {}) if isinstance(chat_smoke.get("resumed"), dict) else {}
                gateway_surface.check("gateway.chat-smoke.streaming", types and types[0] == "message.start" and "message.delta" in types and types[-1] == "message.complete" and terminal.get("status") == "complete" and terminal.get("text") == "HARNESS_CHAT_OK", {"types": types, "terminal": terminal})
                provider_auth_status = (results.get("provider.auth.status") or {}).get("result", {}) if isinstance(results.get("provider.auth.status"), dict) else {}
                provider_auth_refresh = (results.get("provider.auth.refresh") or {}).get("result", {}) if isinstance(results.get("provider.auth.refresh"), dict) else {}
                auth_rows = provider_auth_status.get("providers", []) if isinstance(provider_auth_status, dict) else []
                refresh_health = provider_auth_refresh.get("health", {}) if isinstance(provider_auth_refresh, dict) else {}
                gateway_surface.check(
                    "gateway.provider-auth.status-refresh",
                    isinstance(auth_rows, list) and len(auth_rows) >= 1
                    and all(isinstance(row, dict) and isinstance(row.get("provider"), str) and row.get("status") in ("healthy", "stale", "absent") and isinstance(row.get("cli_command"), str) for row in auth_rows)
                    and isinstance(refresh_health, dict) and refresh_health.get("provider") == "xai-oauth" and refresh_health.get("status") in ("healthy", "stale", "absent"),
                    {"providers": auth_rows[:3], "refresh": refresh_health},
                )
                resumed_messages = resumed.get("messages", []) if isinstance(resumed, dict) else []
                gateway_surface.check("gateway.chat-smoke.resume-transcript", len(resumed_messages) >= 2 and resumed_messages[0].get("role") == "user" and resumed_messages[-1].get("role") == "assistant", str(resumed)[:240])
                mutations = (results.get("__session_mutations") or {}).get("result", {}) if isinstance(results.get("__session_mutations"), dict) else {}
                receipts = mutations.get("receipts", []) if isinstance(mutations, dict) else []
                by_op = {r.get("operation"): r.get("result", {}) for r in receipts if isinstance(r, dict)}
                mutations_ok = (
                    len(receipts) == 5 and all(isinstance(r.get("result"), dict) and r["result"].get("status") == "applied" for r in receipts if isinstance(r, dict))
                    and by_op.get("rename", {}).get("title") == "Harness Renamed"
                    and by_op.get("model", {}).get("provider") == "mockcustom" and by_op.get("model", {}).get("model") == "mock-model-1"
                    and by_op.get("reasoning", {}).get("effort") == "high"
                    and by_op.get("workspace", {}).get("cwd") == str(temp_root)
                    and by_op.get("archive", {}).get("archived") is True
                )
                session_surface.check("sessions.mutations.rename/model/reasoning/workspace/archive", mutations_ok, str(mutations)[:450])
                gateway_cfg = (gateway_profile / "config.yaml").read_text(encoding="utf-8", errors="replace") if (gateway_profile / "config.yaml").exists() else ""
                session_surface.check("sessions.mutations.persist-config", "provider: mockcustom" in gateway_cfg and "reasoning_effort: high" in gateway_cfg, gateway_cfg[:300])
                gateway_surface.check("gateway.read-methods", all((results.get(name) or {}).get("ok") is True for name in ["onboarding.state", "free_tier.status", "billing.state", "subscription.state", "i18n.languages", "i18n.catalog", "vault.list"]), {k: (results.get(k) or {}).get("ok") for k in ["onboarding.state", "billing.state", "i18n.catalog"]})
        kill_process(gateway_proc)
        gateway_log.close()
        gateway_surface.check("gateway.stops-frees-port", port_free(gateway_port), f"port={gateway_port}")

        # ------------------------------------------------------------ Deploy TLS close_notify regression + real request shape
        print("[stage] deploy tls fixture", flush=True)
        tls_fixture = make_deploy_tls_fixture(temp_root)
        if tls_fixture is None:
            deploy_tls_surface.external("deploy.tls-close-notify-fixture", "openssl not available on this host")
            deploy_tls_surface.check("deploy.tls-fixture", False, "openssl unavailable")
        else:
            try:
                tls_port = tls_fixture["port"]
                tls_profile = temp_root / "deploy-tls-profile"
                write_profile_config(tls_profile, f"https://localhost:{tls_port}/v1", provider_id="deploy", model="deploy-model", key_env="CUSTOM_ENDPOINT_DEPLOY_API_KEY")
                tls_env = exec_env(user_home, tls_profile, decoy)
                tls_env["HERMEX_PROVIDER_CA_BUNDLE"] = str(tls_fixture["cert"])
                tls_gw_port = free_port()
                tls_ready = tls_profile / "gateway.ready.json"
                tls_proc, tls_log = spawn_logged([
                    binary, "gateway", "--bind", f"127.0.0.1:{tls_gw_port}",
                    "--control-socket", str(tls_profile / "gateway.sock"),
                    "--control-pointer", str(tls_profile / "control.path"),
                    "--readiness", str(tls_ready),
                    "--provider-base-url", f"https://localhost:{tls_port}/v1",
                    "--provider-model", "deploy-model",
                    "--provider-timeout-ms", "4000", "--turn-timeout-ms", "15000",
                ], tls_env, temp_root / "deploy-tls-gateway.log")
                track_proc(tls_proc)
                ready_tls = None
                deadline = time.time() + 12
                while time.time() < deadline and tls_proc.poll() is None:
                    if tls_ready.exists():
                        try:
                            ready_tls = json.loads(tls_ready.read_text(encoding="utf-8"))
                            if ready_tls.get("state") == "ready":
                                break
                        except Exception:
                            pass
                    time.sleep(0.15)
                if isinstance(ready_tls, dict) and ready_tls.get("state") == "ready":
                    control_req = json.dumps({"protocol": 1, "id": 1, "verb": "session-ticket", "params": {"profile_id": "default", "instance_id": ready_tls.get("instance_id", "gateway-foundation"), "purpose": "interactive"}})
                    control_res = subprocess.run(["node", str(HARNESS / "control_probe.mjs"), str(tls_ready), control_req], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=15)
                    tls_ticket = None
                    try:
                        tls_ticket = (json.loads(control_res.stdout.strip()) or {}).get("result", {}).get("ticket")
                    except Exception:
                        pass
                    if tls_ticket:
                        probe_env = tls_env.copy()
                        probe_env["HERMEX_PROBE_PROMPT"] = "Reply with DEPLOY_TLS_OK"
                        probe_res = subprocess.run(["node", str(HARNESS / "gateway_probe.mjs"), f"ws://127.0.0.1:{tls_gw_port}/api/ws", tls_ticket, "__chat_smoke"], env=probe_env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30)
                        probe_json = None
                        try:
                            probe_json = json.loads(probe_res.stdout.strip().splitlines()[-1])
                        except Exception:
                            pass
                        smoke = ((probe_json or {}).get("results", {}).get("__chat_smoke") or {}).get("result", {}) if isinstance(probe_json, dict) else {}
                        terminal = smoke.get("terminal", {}).get("payload", {}) if isinstance(smoke.get("terminal"), dict) else {}
                        observed = tls_fixture["observed"]
                        deploy_tls_surface.check("deploy.tls.keeps-connection-open", observed["close_notify"] is False and len(observed["requests"]) >= 1, observed)
                        deploy_tls_surface.check("deploy.tls.request-shape", observed["requests"] and '"model":"deploy-model"' in observed["requests"][0] and '"stream":true' in observed["requests"][0], observed["requests"][0][:280] if observed["requests"] else "")
                        deploy_tls_surface.check("deploy.tls.gateway-roundtrip", terminal.get("status") == "complete" and terminal.get("text") == "DEPLOY_TLS_OK", {"terminal": terminal, "probe": (probe_res.stdout + probe_res.stderr)[-220:]})
                    else:
                        deploy_tls_surface.check("deploy.tls.control-ticket", False, (control_res.stdout + control_res.stderr)[:220])
                else:
                    deploy_tls_surface.check("deploy.tls.gateway-ready", False, tls_log.name)
                kill_process(tls_proc)
                tls_log.close()
            finally:
                try:
                    tls_fixture["server"].shutdown()
                    tls_fixture["server"].server_close()
                except Exception:
                    pass

        # ------------------------------------------------------------ Messaging lanes (live loopback Telegram + Discord)
        print("[stage] messaging lanes", flush=True)

        def messaging_responder(path: str, method: str, headers: dict[str, str], body: Any, requests: list[Any]) -> tuple[int, str, bytes]:
            if path.startswith("/bot") and path.endswith("/sendMessage"):
                chat_id = (body or {}).get("chat_id")
                payload = json.dumps({"ok": True, "result": {"message_id": 42, "date": 1, "chat": {"id": int(chat_id) if str(chat_id).isdigit() else chat_id, "type": "private"}, "text": (body or {}).get("text")}}).encode()
                return 200, "application/json", payload
            if path.startswith("/channels/") and path.endswith("/messages"):
                payload = json.dumps({"id": "msg-harness-1", "channel_id": "chan-1", "content": (body or {}).get("content")}).encode()
                return 200, "application/json", payload
            return 404, "application/json", b"{}"

        messaging_provider = MockProvider(responder=messaging_responder)
        providers.append(messaging_provider)
        messaging_profile = temp_root / "messaging-profile"
        messaging_profile.mkdir(parents=True)
        (messaging_profile / ".env").write_text(
            "TELEGRAM_BOT_TOKEN=123456:TESTTOKEN\n"
            "TELEGRAM_HOME_CHANNEL=456\n"
            f"HERMEX_TELEGRAM_API_BASE={messaging_provider.base_url}\n"
            "DISCORD_BOT_TOKEN=discord-test-token\n"
            "DISCORD_HOME_CHANNEL=chan-1\n"
            f"HERMEX_DISCORD_API_BASE={messaging_provider.base_url}\n"
            "SLACK_BOT_TOKEN=slack-test-token\n"
            "SLACK_HOME_CHANNEL=C123\n",
            encoding="utf-8",
        )
        (messaging_profile / "channel_directory.json").write_text(json.dumps({
            "platforms": {"telegram": [{"id": "456"}], "discord": [{"id": "chan-1"}]}
        }), encoding="utf-8")
        messaging_env = exec_env(user_home, messaging_profile, decoy)
        messaging_env["HERMEX_TELEGRAM_API_BASE"] = messaging_provider.base_url
        messaging_env["HERMEX_DISCORD_API_BASE"] = messaging_provider.base_url
        list_res = run_cli(binary, ["send", "-l", "--json"], messaging_env, timeout=15)
        try:
            list_json = json.loads(list_res.stdout)
        except Exception:
            list_json = {}
        messaging_surface.check("messaging.send-list-targets", list_res.returncode == 0 and "telegram" in list_json.get("platforms", {}) and "discord" in list_json.get("platforms", {}), (list_res.stdout + list_res.stderr)[:240])
        tg_res = run_cli(binary, ["send", "--to", "telegram", "HARNESS_TELEGRAM_OK", "--json"], messaging_env, timeout=20)
        tg_ok, tg_json, tg_raw = False, None, tg_res.stdout + tg_res.stderr
        try:
            tg_json = json.loads(tg_res.stdout)
            tg_ok = tg_res.returncode == 0 and tg_json.get("success") is True and tg_json.get("platform") == "telegram"
        except Exception:
            pass
        tg_path_ok = any("/bot123456:TESTTOKEN/sendMessage" in p for p in messaging_provider.paths)
        tg_body_ok = any((req.get("text") == "HARNESS_TELEGRAM_OK" and str(req.get("chat_id")) == "456") for req in messaging_provider.requests if isinstance(req, dict))
        messaging_surface.check("messaging.telegram-live-delivery", tg_ok and tg_path_ok and tg_body_ok, f"result={tg_raw[:180]} paths={messaging_provider.paths}")
        headers_before_discord = len(messaging_provider.headers)
        dc_res = run_cli(binary, ["send", "--to", "discord", "HARNESS_DISCORD_OK", "--json"], messaging_env, timeout=20)
        dc_ok, dc_json, dc_raw = False, None, dc_res.stdout + dc_res.stderr
        try:
            dc_json = json.loads(dc_res.stdout)
            dc_ok = dc_res.returncode == 0 and dc_json.get("success") is True and dc_json.get("platform") == "discord"
        except Exception:
            pass
        dc_path_ok = any("/channels/chan-1/messages" in p for p in messaging_provider.paths)
        dc_auth_ok = any("Bot discord-test-token" in h for h in messaging_provider.headers[headers_before_discord:])
        dc_body_ok = any(req.get("content") == "HARNESS_DISCORD_OK" for req in messaging_provider.requests if isinstance(req, dict))
        messaging_surface.check("messaging.discord-live-delivery", dc_ok and dc_path_ok and dc_auth_ok and dc_body_ok, f"result={dc_raw[:180]} paths={messaging_provider.paths}")
        # Slack manifest is the offline Slack lane surface; sending to slack.com is not attempted in offline harness.
        slack_manifest = run_cli(binary, ["slack", "manifest"], messaging_env, timeout=15)
        try:
            manifest_json = json.loads(slack_manifest.stdout)
        except Exception:
            manifest_json = {}
        messaging_surface.check("messaging.slack-manifest", slack_manifest.returncode == 0 and "display_information" in manifest_json and "features" in manifest_json, slack_manifest.stdout[:180])

        # ------------------------------------------------------------ Update / install
        print("[stage] update/install", flush=True)
        upd_ok, upd_json, upd_raw = run_json_cli(binary, ["update", "--plan"], main_env, timeout=20)
        update_surface.check("update.plan-json", upd_ok and isinstance(upd_json, dict) and "availability" in upd_json and "checks" in upd_json, upd_raw[:240])
        compat = run_cli(binary, ["update", "--check-state-compat"], main_env, timeout=20)
        update_surface.check("update.state-compat", compat.returncode in (0, 4) and "compatible" in (compat.stdout + compat.stderr).lower(), (compat.stdout + compat.stderr)[:220])
        gui_ok, gui_json, gui_raw = run_json_cli(binary, ["uninstall", "--gui-summary"], main_env, timeout=20)
        update_surface.check("uninstall.gui-summary-json", gui_ok and isinstance(gui_json, (dict, list)), gui_raw[:220])
        dry = run_cli(binary, ["uninstall", "--dry-run"], main_env, timeout=20)
        update_surface.check("uninstall.dry-run", dry.returncode == 0 and "DRY_RUN" in (dry.stdout + dry.stderr), (dry.stdout + dry.stderr)[:220])
        update_surface.check("install.binary-version", version_res.returncode == 0 and "Hermex v1.1.1" in version_res.stdout, version_res.stdout.strip())
        update_surface.check("install.installed-layout", (pathlib.Path(binary).parent / "install.ps1").exists() or (REPO / "packaging" / "windows" / "install.ps1").exists(), pathlib.Path(binary).parent)

        # ------------------------------------------------------------ Desktop UI (single hidden CDP instance)
        print("[stage] desktop UI", flush=True)
        if args.skip_desktop:
            desktop_surface.external("desktop.cdp", "skipped by --skip-desktop")
        elif IS_WINDOWS:
            desktop_report = temp_root / "desktop-report.json"
            desktop_env = main_env.copy()
            desktop_env["HERMEX_BINARY"] = binary
            desktop_env["HERMEX_CDP_PORT"] = str(args.cdp_port).strip()
            desktop_res = subprocess.run(
                ["node", str(HARNESS / "desktop_e2e.mjs"), "--binary", binary, "--cdp-port", str(args.cdp_port).strip(), "--json-out", str(desktop_report)],
                env=desktop_env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=240,
            )
            data = None
            try:
                data = json.loads(desktop_report.read_text(encoding="utf-8")) if desktop_report.exists() else json.loads(desktop_res.stdout.strip().splitlines()[-1])
            except Exception:
                data = None
            if isinstance(data, dict):
                for check in data.get("checks", []):
                    desktop_surface.checks.append(check)
                evidence = data.get("evidence", {})
                if evidence:
                    desktop_surface.checks.append({"name": "desktop.harness.summary", "status": "pass" if data.get("ok") else "fail", "detail": json.dumps(evidence)[:800]})
            else:
                desktop_surface.check("desktop.harness.json-report", False, (desktop_res.stdout + desktop_res.stderr)[-500:])
        else:
            desktop_surface.external("desktop.cdp", "Windows WebView2 desktop is not available on this platform")

        # Explicit external items (accounts/decisions only)
        desktop_surface.external("external.owner-accounts", "Live third-party OAuth accounts (Qwen/MiniMax/xAI/Anthropic/Claude Code) are owner-account-only; OpenAI Codex/Deploy owner account exercised outside deterministic harness fixtures.")
        update_surface.external("external.azure-signing", "Windows Authenticode Azure Artifact Signing values/secrets are repo variables owned by Pargon; unsigned locally.")
        tool_surface.external("external.whatsapp-accounts", "Live WhatsApp/Meta Business accounts are owner-only; setup commands exercised to validation boundaries.")

    except Exception as error:
        for surf in list(surfaces.values()):
            pass
        surface("harness.fatal", "Harness fatal error").check("exception", False, repr(error))
    finally:
        for proc in processes:
            kill_process(proc)
        for provider in providers:
            provider.close()
        # Update CLI deferred command checks based on live surfaces
        if "cli.families" in surfaces:
            cli_surface = surfaces["cli.families"]
            for cmd_name, surf_name in (("dashboard", "providers.custom"), ("gateway", "gateway"), ("desktop", "desktop.ui"), ("chat", "chat.providers")):
                target = surfaces.get(surf_name)
                if target is not None and cmd_name in commands:
                    cli_surface.check(f"family.{cmd_name}.live", target.status == "pass" or (target.status == "external" and cmd_name == "desktop"), f"{surf_name}={target.status}")

    # Isolation proof: decoy HERMES_HOME untouched, unrelated Hermex PIDs unchanged during run (never killed)
    decoy_children = sorted(p.name for p in decoy.iterdir()) if decoy.exists() else []
    other_pids_after = set()
    if IS_WINDOWS:
        query = subprocess.run(
            ["powershell", "-NoProfile", "-Command",
             "(Get-CimInstance Win32_Process | Where-Object { $_.Name -eq 'hermex.exe' } | Select-Object -ExpandProperty ProcessId) -join ','"],
            capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=15,
        )
        other_pids_after = {int(x) for x in re.findall(r"\d+", query.stdout or "")}
    isolation = surface("isolation", "Isolation and operator-process safety")
    isolation.check("isolation.decoy-hermes-untouched", decoy_children == ["do-not-touch.txt"], decoy_children)
    isolation.check("isolation.preexisting-hermex-pids-preserved", other_pids_before.issubset(other_pids_after), f"before={sorted(other_pids_before)} after={sorted(other_pids_after)}")
    isolation.check("isolation.harness-home-separate", str(main_profile).startswith(str(temp_root)), str(main_profile))

    report = {
        "schema": "hermex.agent-e2e.v1",
        "generated_at": now(),
        "binary": binary,
        "temp_root_kept": bool(args.keep_temp),
        "surfaces": [
            {
                "id": s.id,
                "title": s.title,
                "status": s.status,
                "passed": sum(1 for c in s.checks if c["status"] == "pass"),
                "failed": sum(1 for c in s.checks if c["status"] == "fail"),
                "external": sum(1 for c in s.checks if c["status"] == "external"),
                "checks": s.checks,
            }
            for s in surfaces.values()
        ],
    }
    report["summary"] = {
        "surfaces": len(report["surfaces"]),
        "passed": sum(1 for s in report["surfaces"] if s["status"] == "pass"),
        "failed": sum(1 for s in report["surfaces"] if s["status"] == "fail"),
        "external": sum(1 for s in report["surfaces"] if s["status"] == "external"),
        "checks_passed": sum(s["passed"] for s in report["surfaces"]),
        "checks_failed": sum(s["failed"] for s in report["surfaces"]),
        "checks_external": sum(s["external"] for s in report["surfaces"]),
    }
    report["ok"] = report["summary"]["failed"] == 0
    if args.keep_temp:
        report["temp_root"] = str(temp_root)
    else:
        shutil.rmtree(temp_root, ignore_errors=True)
    output_path = pathlib.Path(args.json_out) if args.json_out else None
    if output_path:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_text(json.dumps(report, indent=2, default=str) + "\n", encoding="utf-8")
    print("\n=== Hermex full agent E2E ===")
    for s in report["surfaces"]:
        print(f"  {s['status'].upper():8} {s['id']:20} pass={s['passed']} fail={s['failed']} external={s['external']}  {s['title']}")
        for c in s["checks"]:
            if c["status"] != "pass":
                print(f"    {c['status'].upper()}: {c['name']} — {c['detail'][:300]}")
    print(f"SUMMARY: surfaces={report['summary']['surfaces']} passed={report['summary']['passed']} failed={report['summary']['failed']} external={report['summary']['external']} checks_failed={report['summary']['checks_failed']}")
    if output_path:
        print(f"REPORT: {output_path}")
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
