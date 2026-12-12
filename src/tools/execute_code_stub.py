"""Auto-generated Hermes tools RPC stubs for the bounded execute_code sandbox.

The parent writes this module into a private per-call directory and passes a
per-call HMAC key to the child on stdin: a single JSON line containing the
key, call id, request/response directories, and timeout. The key is not placed
in the environment, the command line, or request files. Each request file
carries only `{seq, auth, body}` where `auth = HMAC-SHA256(key,
call_id || "\\n" || seq || "\\n" || body)` and `body` is the exact request JSON
string. The parent answers after HMAC, call-id, sequence, allow-list, and
call-budget checks. Responses are published by atomic rename, so this module
never observes a partial JSON response.

Threat model: the sandboxed script necessarily holds the key in its own
process memory (it must compute tags), so the key is not a secret from the
script. Same-uid ptrace or memory access can also recover it. The split/encoded
forms of the key are not fully redactable; only exact occurrences in captured
output are scrubbed. The Rust file handlers, not the key, are the confinement
boundary.

Only the bounded local set is implemented. Web stubs return a structured
not_implemented result and never touch the network.
"""

import errno
import hashlib
import hmac
import json
import os
import stat
import sys
import shlex
import threading
import time

_MAX_CONFIG_BYTES = 8192

_RPC_DIR = ""
_RPC_RESPONSE_DIR = ""
_RPC_KEY = ""
_RPC_CALL = ""
_RPC_TIMEOUT = 300.0
_RPC_ERROR = None
_RPC_LOCK = threading.Lock()
_seq = 0


def _load_config():
    global _RPC_DIR, _RPC_RESPONSE_DIR, _RPC_KEY, _RPC_CALL, _RPC_TIMEOUT, _RPC_ERROR
    if _RPC_ERROR is not None or _RPC_KEY:
        return
    try:
        raw = sys.stdin.buffer.readline(_MAX_CONFIG_BYTES + 1)
        if len(raw) > _MAX_CONFIG_BYTES:
            raise ValueError("RPC capability line exceeds its size cap")
        if not raw:
            raise ValueError("RPC capability was not delivered on stdin")
        config = json.loads(raw.decode("utf-8"))
        key = config.get("key")
        call = config.get("call")
        requests = config.get("requests")
        responses = config.get("responses")
        timeout = config.get("timeout", 300)
        if (
            not isinstance(key, str)
            or len(key) != 64
            or any(character not in "0123456789abcdef" for character in key)
            or not isinstance(call, str)
            or len(call) != 32
            or not isinstance(requests, str)
            or not isinstance(responses, str)
            or not isinstance(timeout, (int, float))
        ):
            raise ValueError("RPC capability is malformed")
        _RPC_DIR = requests
        _RPC_RESPONSE_DIR = responses
        _RPC_KEY = key
        _RPC_CALL = call
        _RPC_TIMEOUT = float(timeout)
    except Exception as error:  # noqa: BLE001 - retained for _call to fail closed
        _RPC_ERROR = str(error)


_load_config()


def _build_request(seq, tool_name, args):
    """Build one authenticated request file payload without a reusable secret."""
    body = json.dumps(
        {"tool": tool_name, "args": args, "seq": seq},
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
    )
    message = f"{_RPC_CALL}\n{seq}\n{body}".encode("utf-8")
    tag = hmac.new(bytes.fromhex(_RPC_KEY), message, hashlib.sha256).hexdigest()
    return json.dumps(
        {"seq": seq, "auth": tag, "body": body},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")


def _call(tool_name, args):
    """Send one tool request to the parent and return its parsed result."""
    if _RPC_ERROR is not None:
        raise RuntimeError(f"hermes_tools RPC is not configured: {_RPC_ERROR}")
    if not _RPC_DIR or not _RPC_RESPONSE_DIR or not _RPC_KEY or not _RPC_CALL:
        raise RuntimeError("hermes_tools RPC is not configured in this process")
    global _seq
    with _RPC_LOCK:
        _seq += 1
        seq = _seq
        stem = f"{seq:06d}"
        req_file = os.path.join(_RPC_DIR, f"req_{stem}.json")
        res_file = os.path.join(_RPC_RESPONSE_DIR, f"res_{stem}.json")
        tmp = req_file + f".{os.getpid()}.tmp"
        payload = _build_request(seq, tool_name, args)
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
        raw = None
        while True:
            try:
                # O_NOFOLLOW prevents a replaced response path from being read
                # through a symlink. The parent publishes with an atomic
                # rename, so a successful open always sees complete JSON.
                nofollow = getattr(os, "O_NOFOLLOW", None)
                if nofollow is None:
                    raise RuntimeError(
                        "platform cannot protect the execute_code RPC capability (O_NOFOLLOW unavailable)"
                    )
                fd = os.open(
                    res_file,
                    os.O_RDONLY | os.O_CLOEXEC | nofollow,
                )
                try:
                    metadata = os.fstat(fd)
                    if not stat.S_ISREG(metadata.st_mode):
                        raise RuntimeError("RPC response is not a regular file")
                    with os.fdopen(fd, "rb") as handle:
                        fd = -1
                        raw = handle.read()
                finally:
                    if fd >= 0:
                        os.close(fd)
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
            except OSError as error:
                # A symlink at the final response path is replaced by the
                # parent's atomic rename. Retry rather than reading through it
                # (O_NOFOLLOW reports ELOOP until the rename lands).
                if error.errno == errno.ELOOP:
                    if time.monotonic() > deadline:
                        raise RuntimeError(
                            f"RPC timeout: response path for {tool_name} was never published"
                        )
                    time.sleep(delay)
                    delay = min(delay * 1.5, 0.1)
                    continue
                raise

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
