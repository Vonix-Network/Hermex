"""Auto-generated Hermes tools RPC stubs for the bounded execute_code sandbox.

The parent writes this module into a private per-call directory and sets
HERMES_RPC_DIR, HERMES_RPC_RESPONSE_DIR, and HERMES_RPC_TOKEN. Requests are
newline-free JSON files with owner-only permissions; the parent answers each
one after its token, allow-list, and call-budget checks.

Only the bounded local set is implemented. Web stubs return a structured
not_implemented result and never touch the network.
"""

import json
import os
import shlex
import threading
import time

_RPC_DIR = os.environ.get("HERMES_RPC_DIR", "")
_RPC_RESPONSE_DIR = os.environ.get("HERMES_RPC_RESPONSE_DIR", "")
_RPC_TOKEN = os.environ.get("HERMES_RPC_TOKEN", "")
try:
    _RPC_TIMEOUT = float(os.environ.get("HERMES_RPC_TIMEOUT", "300") or "300")
except ValueError:
    _RPC_TIMEOUT = 300.0

_seq = 0
_seq_lock = threading.Lock()


def _call(tool_name, args):
    """Send one tool request to the parent and return its parsed result."""
    if not _RPC_DIR or not _RPC_RESPONSE_DIR or not _RPC_TOKEN:
        raise RuntimeError("hermes_tools RPC is not configured in this process")
    global _seq
    with _seq_lock:
        _seq += 1
        seq = _seq
    stem = f"{seq:06d}"
    req_file = os.path.join(_RPC_DIR, f"req_{stem}.json")
    res_file = os.path.join(_RPC_RESPONSE_DIR, f"res_{stem}.json")
    tmp = req_file + f".{os.getpid()}.tmp"
    payload = json.dumps(
        {"tool": tool_name, "args": args, "seq": seq, "token": _RPC_TOKEN},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(payload)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    os.replace(tmp, req_file)

    deadline = time.monotonic() + _RPC_TIMEOUT
    delay = 0.01
    while True:
        try:
            with open(res_file, "rb") as handle:
                raw = handle.read()
            try:
                os.unlink(res_file)
            except OSError:
                pass
            break
        except FileNotFoundError:
            if time.monotonic() > deadline:
                raise RuntimeError(f"RPC timeout: no response for {tool_name}")
            time.sleep(delay)
            delay = min(delay * 1.5, 0.1)

    envelope = json.loads(raw.decode("utf-8"))
    if isinstance(envelope, dict) and "result" in envelope:
        result = envelope["result"]
    elif isinstance(envelope, dict) and "error" in envelope:
        result = envelope
    else:
        result = envelope
    if isinstance(result, str):
        try:
            return json.loads(result)
        except (json.JSONDecodeError, TypeError):
            return result
    return result


# ---------------------------------------------------------------------------
# Local tools (allow-listed by the parent RPC service)
# ---------------------------------------------------------------------------

def read_file(path, offset=1, limit=2000):
    """Read a text file (1-indexed lines). Returns a dict with content/total_lines."""
    return _call("read_file", {"path": path, "offset": offset, "limit": limit})


def write_file(path, content, cross_profile=False):
    """Write a file (always overwrites). Returns a dict with the write status."""
    if cross_profile:
        return {
            "error": "cross_profile writes are not implemented in this candidate",
            "code": "not_implemented",
        }
    return _call("write_file", {"path": path, "content": content})


def search_files(
    pattern,
    target="content",
    path=".",
    file_glob=None,
    limit=50,
    offset=0,
    output_mode="content",
    context=0,
    order="discovery",
):
    """Search file contents or find files by name inside the script directory."""
    payload = {
        "pattern": pattern,
        "target": target,
        "path": path,
        "limit": limit,
        "offset": offset,
        "output_mode": output_mode,
        "context": context,
        "order": order,
    }
    if file_glob is not None:
        payload["file_glob"] = file_glob
    return _call("search_files", payload)


def patch(
    path=None,
    old_string=None,
    new_string=None,
    replace_all=False,
    mode=None,
    patch=None,
    cross_profile=False,
):
    """Exact find-and-replace patch, or an explicit not_implemented refusal for V4A mode."""
    if mode is not None or patch is not None:
        return {
            "error": "V4A/mode patches are not implemented in this candidate; use path + old_string + new_string",
            "code": "not_implemented",
        }
    if cross_profile:
        return {
            "error": "cross_profile patches are not implemented in this candidate",
            "code": "not_implemented",
        }
    return _call(
        "patch",
        {
            "path": path,
            "old_string": old_string,
            "new_string": new_string,
            "replace_all": replace_all,
        },
    )


def terminal(command, timeout=None, workdir=None):
    """Run a foreground shell command confined to the script directory."""
    return _call("terminal", {"command": command, "timeout": timeout, "workdir": workdir})


# ---------------------------------------------------------------------------
# Explicitly unsupported sandbox tools
# ---------------------------------------------------------------------------

def web_search(query, limit=5):
    """No network in this candidate: return a structured not_implemented result."""
    return {
        "error": "web_search is not available inside execute_code in this candidate: no web provider or external network credential is loaded",
        "code": "not_implemented",
    }


def web_extract(urls, char_limit=None):
    """No network in this candidate: return a structured not_implemented result."""
    return {
        "error": "web_extract is not available inside execute_code in this candidate: no web provider or external network credential is loaded",
        "code": "not_implemented",
    }


# ---------------------------------------------------------------------------
# Convenience helpers
# ---------------------------------------------------------------------------

def json_parse(text):
    """Parse JSON tolerantly (control characters and a UTF-8 BOM)."""
    if isinstance(text, str) and text.startswith("\ufeff"):
        text = text[1:]
    return json.loads(text, strict=False)


def shell_quote(value):
    """Shell-escape a value with shlex.quote."""
    return shlex.quote(str(value))


def retry(fn, max_attempts=3, delay=2):
    """Retry a callable with exponential backoff."""
    last_error = None
    for attempt in range(max_attempts):
        try:
            return fn()
        except Exception as error:  # noqa: BLE001 - the helper re-raises the last failure
            last_error = error
            if attempt < max_attempts - 1:
                time.sleep(delay * (2**attempt))
    raise last_error
