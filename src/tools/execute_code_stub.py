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
output are scrubbed. The read-only workspace/runtime mount and the parent's
descriptor-relative, quota-accounted write RPC, not the key, are the
confinement boundary.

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
_MAX_RPC_REQUEST_BYTES = 2 * 1024 * 1024 + 8 * 1024
_MAX_RPC_QUEUE_ENTRIES = 32
_MAX_RPC_QUEUE_BYTES = _MAX_RPC_REQUEST_BYTES * _MAX_RPC_QUEUE_ENTRIES
_RPC_DIR = ""
_RPC_RESPONSE_DIR = ""
_RPC_KEY = ""
_RPC_CALL = ""
_RPC_TIMEOUT = 300.0
_RPC_SENTINEL = ""
_RPC_ERROR = None
_RPC_LOCK = threading.Lock()
_seq = 0


def _load_config():
    global _RPC_DIR, _RPC_RESPONSE_DIR, _RPC_KEY, _RPC_CALL, _RPC_TIMEOUT, _RPC_SENTINEL, _RPC_ERROR
    if _RPC_ERROR is not None or _RPC_KEY:
        return
    try:
        raw = os.environ.get("HERMES_EXECUTE_CODE_RPC_CONFIG")
        if raw:
            config = json.loads(raw)
        else:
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
        sentinel = config.get("sentinel", "")
        if (
            not isinstance(key, str)
            or len(key) != 64
            or any(character not in "0123456789abcdef" for character in key)
            or not isinstance(call, str)
            or len(call) != 32
            or not isinstance(requests, str)
            or not isinstance(responses, str)
            or not isinstance(timeout, (int, float))
            or not isinstance(sentinel, str)
            or (sentinel and not sentinel.startswith("@@HERMES-KERNEL-"))
        ):
            raise ValueError("RPC capability is malformed")
        _RPC_DIR = requests
        _RPC_RESPONSE_DIR = responses
        _RPC_KEY = key
        _RPC_CALL = call
        _RPC_TIMEOUT = float(timeout)
        _RPC_SENTINEL = sentinel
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

def _rpc_queue_usage():
    entries = 0
    total_bytes = 0
    try:
        iterator = os.scandir(_RPC_DIR)
        with iterator:
            for entry in iterator:
                try:
                    metadata = entry.stat(follow_symlinks=False)
                except FileNotFoundError:
                    continue
                entries += 1
                total_bytes += max(0, metadata.st_size)
    except OSError as error:
        raise RuntimeError("cannot inspect the RPC request queue: %s" % error)
    return entries, total_bytes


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
        if len(payload) > _MAX_RPC_REQUEST_BYTES:
            raise RuntimeError("RPC request exceeds its size cap")
        entries, queue_bytes = _rpc_queue_usage()
        if entries >= _MAX_RPC_QUEUE_ENTRIES:
            raise RuntimeError("RPC request queue exceeds its entry cap")
        if queue_bytes + len(payload) > _MAX_RPC_QUEUE_BYTES:
            raise RuntimeError("RPC request queue exceeds its byte cap")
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
# Local tools
#
# read_file/search_files run entirely in the sandbox against the read-only
# workspace mount. patch reads locally and sends the full new content through
# write_file, the only host-mutating RPC; the parent accounts every byte and
# new entry at write time and walks the target with openat from the pinned
# workspace descriptor. write_file/terminal are the only allow-listed RPCs.
# ---------------------------------------------------------------------------

_MAX_READ_FILE_BYTES = 16 * 1024 * 1024
_MAX_WRITE_BYTES = 1024 * 1024
_MAX_SEARCH_FILE_BYTES = 1024 * 1024
_MAX_SEARCH_SCAN_BYTES = 64 * 1024 * 1024
_MAX_SEARCH_FILES = 10000
_MAX_SEARCH_MATCHES = 10000
_MAX_LINE_CHARS = 2000
_IGNORED_DIRS = {
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "build",
    "dist",
    "vendor",
    "target",
}
_CREDENTIAL_DIRS = {".ssh", ".aws", ".gnupg", ".kube", ".docker", ".azure", ".config"}
_CREDENTIAL_NAMES = {
    "auth.json",
    "auth.lock",
    ".env",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".envrc",
    "credentials",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
}


def _error(message, code):
    return {"error": message, "code": code}


def _workspace_root():
    return os.path.realpath(os.getcwd())


def _local_path(raw):
    """Lexically resolve a read path under the script directory.

    The read-only bind mount is the confinement boundary; this check keeps the
    tool contract (no `..` escapes, no host-looking absolute paths), rejects
    symlink components, and avoids reading the private RPC/script tree through
    a path replacement.
    """
    if not isinstance(raw, str) or not raw:
        return None, _error("path must not be empty", "invalid_arguments")
    if "\x00" in raw:
        return None, _error("path must not contain NUL bytes", "invalid_arguments")
    if raw.startswith("~"):
        return None, _error(
            "path does not expand '~'; use a path under the script directory",
            "path_escape",
        )
    root = _workspace_root()
    candidate = raw if os.path.isabs(raw) else os.path.join(root, raw)
    normalized = os.path.normpath(candidate)
    if normalized != root and not normalized.startswith(root + os.sep):
        return None, _error(
            "path resolves outside the script directory; refusing",
            "path_escape",
        )
    for component in normalized.split(os.sep):
        lower = component.lower()
        if lower in _CREDENTIAL_DIRS or lower in _CREDENTIAL_NAMES:
            return None, _error(
                "access denied: '%s' is a protected credential path" % raw,
                "access_denied",
            )
        if lower.endswith(".sock"):
            return None, _error(
                "access denied: '%s' is a socket path" % raw,
                "access_denied",
            )
    probe = root
    relative = os.path.relpath(normalized, root)
    if relative != ".":
        for component in relative.split(os.sep):
            probe = os.path.join(probe, component)
            try:
                metadata = os.lstat(probe)
            except OSError as error:
                if error.errno in (errno.ENOENT, errno.ENOTDIR):
                    break
                return None, _error(
                    "cannot inspect '%s': %s" % (raw, error),
                    "handler_error",
                )
            if stat.S_ISLNK(metadata.st_mode):
                return None, _error(
                    "access denied: '%s' contains a symlink component" % raw,
                    "access_denied",
                )
    return normalized, None


def _read_text(raw, size_cap=_MAX_READ_FILE_BYTES):
    path, error = _local_path(raw)
    if error is not None:
        return None, error
    fd = -1
    try:
        nofollow = getattr(os, "O_NOFOLLOW", None)
        if nofollow is None:
            raise OSError(errno.ENOTSUP, "O_NOFOLLOW is unavailable")
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | nofollow)
        metadata = os.fstat(fd)
        if not stat.S_ISREG(metadata.st_mode):
            raise OSError(errno.EISDIR, "path is not a regular file")
        with os.fdopen(fd, "rb") as handle:
            fd = -1
            data = handle.read(size_cap + 1)
    except OSError as read_error:
        return None, _error("cannot read '%s': %s" % (raw, read_error), "handler_error")
    finally:
        if fd >= 0:
            os.close(fd)
    if len(data) > size_cap:
        return None, _error(
            "file '%s' exceeds the %d byte read cap" % (raw, size_cap),
            "argument_limit",
        )
    if b"\x00" in data:
        return None, _error(
            "file '%s' appears to be binary (contains NUL bytes)" % raw,
            "handler_error",
        )
    try:
        return data.decode("utf-8"), None
    except UnicodeDecodeError:
        return None, _error(
            "file '%s' is not valid UTF-8 text" % raw, "handler_error"
        )


def read_file(path, offset=1, limit=2000):
    """Read a text file (1-indexed lines) from the sandbox workspace mount."""
    if not isinstance(path, str):
        return _error("read_file requires a string path", "invalid_arguments")
    try:
        offset = int(offset)
        limit = int(limit)
    except (TypeError, ValueError):
        return _error("read_file offset and limit must be integers", "invalid_arguments")
    limit = max(1, min(limit, 2000))
    content, error = _read_text(path)
    if error is not None:
        return error
    lines = content.splitlines()
    total_lines = len(lines)
    if offset < 0:
        served = min(-offset, limit, total_lines)
        start = total_lines - served
        count = served
    elif total_lines == 0:
        start = 0
        count = 0
    else:
        start_one = max(1, offset)
        if start_one > total_lines:
            start = total_lines
            count = 0
        else:
            start = start_one - 1
            count = min(limit, total_lines - start)
    formatted = []
    truncated_lines = False
    for index in range(start, start + count):
        line = lines[index]
        if len(line) > _MAX_LINE_CHARS:
            line = line[:_MAX_LINE_CHARS] + "... [truncated]"
            truncated_lines = True
        formatted.append("%d|%s" % (index + 1, line))
    rendered = "\n".join(formatted)
    end_line = start + count
    truncated = end_line < total_lines
    result = {
        "content": rendered,
        "total_lines": total_lines,
        "file_size": len(content.encode("utf-8")),
        "truncated": truncated,
    }
    if truncated_lines:
        result["truncated_lines"] = True
    if truncated:
        result["next_offset"] = end_line + 1
        result["hint"] = "Use offset=%d to continue reading (showing %d-%d of %d lines)" % (
            end_line + 1,
            start + 1,
            end_line,
            total_lines,
        )
    return result


def write_file(path, content, cross_profile=False):
    """Write a file through the parent's descriptor-relative quota RPC."""
    if cross_profile:
        return _error(
            "cross_profile writes are not implemented in this candidate",
            "not_implemented",
        )
    if not isinstance(path, str) or not isinstance(content, str):
        return _error("write_file requires string path and content", "invalid_arguments")
    if len(content.encode("utf-8")) > _MAX_WRITE_BYTES:
        return _error(
            "content exceeds the %d byte write cap" % _MAX_WRITE_BYTES,
            "argument_limit",
        )
    return _call("write_file", {"path": path, "content": content})


def _glob_matches(pattern, rel, name):
    import fnmatch

    return fnmatch.fnmatchcase(rel, pattern) or fnmatch.fnmatchcase(name, pattern)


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
    """Search file contents or find files by name inside the read-only mount."""
    del output_mode, context, order
    import re

    target = "files" if target in ("find", "files") else "content"
    if target != "files" and (not isinstance(pattern, str) or not pattern):
        return _error(
            "search_files needs a non-empty pattern for a content search",
            "invalid_arguments",
        )
    if isinstance(pattern, str) and len(pattern) > 8192:
        return _error("search pattern exceeds the 8192 byte cap", "argument_limit")
    try:
        limit = max(1, min(int(limit), 500))
        offset = max(0, min(int(offset), 100000))
    except (TypeError, ValueError):
        return _error("search limit/offset must be integers", "invalid_arguments")
    regex = None
    if target != "files":
        try:
            regex = re.compile(pattern)
        except re.error as compile_error:
            return _error(
                "invalid regex '%s': %s" % (pattern, compile_error), "invalid_arguments"
            )
    root, error = _local_path(path if isinstance(path, str) else ".")
    if error is not None:
        return error
    if not os.path.exists(root):
        return _error("search path does not exist: '%s'" % path, "handler_error")

    matches = []
    omitted = 0
    scanned_bytes = 0
    visited = 0
    truncated = False
    seen = 0

    def consider(rel, name, abs_path):
        nonlocal scanned_bytes, visited, truncated, seen, omitted
        visited += 1
        if visited > _MAX_SEARCH_FILES:
            truncated = True
            return
        if file_glob is not None and not _glob_matches(file_glob, rel, name):
            return
        if target == "files":
            if regex is not None:
                return
            if re.search(pattern, rel):
                seen += 1
                if seen > offset and len(matches) < limit:
                    matches.append({"path": rel})
                elif len(matches) >= limit:
                    truncated = True
            return
        try:
            metadata = os.lstat(abs_path)
        except OSError:
            return
        if not stat.S_ISREG(metadata.st_mode):
            return
        size = metadata.st_size
        if size > _MAX_SEARCH_FILE_BYTES:
            omitted += 1
            return
        if scanned_bytes + size > _MAX_SEARCH_SCAN_BYTES:
            truncated = True
            return
        fd = -1
        try:
            nofollow = getattr(os, "O_NOFOLLOW", None)
            if nofollow is None:
                return
            fd = os.open(abs_path, os.O_RDONLY | os.O_CLOEXEC | nofollow)
            opened = os.fstat(fd)
            if not stat.S_ISREG(opened.st_mode):
                return
            with os.fdopen(fd, "rb") as handle:
                fd = -1
                data = handle.read(_MAX_SEARCH_FILE_BYTES + 1)
        except OSError:
            return
        finally:
            if fd >= 0:
                os.close(fd)
        scanned_bytes += len(data)
        if b"\x00" in data:
            omitted += 1
            return
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            omitted += 1
            return
        for lineno, line in enumerate(text.splitlines(), 1):
            if regex.search(line):
                seen += 1
                if seen > offset and len(matches) < limit:
                    matches.append({"path": rel, "line": lineno, "text": line[:8192]})
                if len(matches) >= limit:
                    truncated = True
                    return

    if os.path.isfile(root):
        consider(os.path.basename(root), os.path.basename(root), root)
    else:
        for directory, directory_names, file_names in os.walk(root):
            directory_names[:] = sorted(
                name
                for name in directory_names
                if name not in _IGNORED_DIRS
                and name not in _CREDENTIAL_DIRS
                and not name.startswith(".")
            )
            for name in sorted(file_names):
                if name.startswith(".") or name.lower() in _CREDENTIAL_NAMES:
                    continue
                abs_path = os.path.join(directory, name)
                if os.path.islink(abs_path):
                    continue
                rel = os.path.relpath(abs_path, root)
                consider(rel, name, abs_path)
                if len(matches) >= limit and visited > _MAX_SEARCH_FILES:
                    break
    result = {"matches": matches, "truncated": truncated or len(matches) >= limit}
    if omitted:
        result["omitted_files"] = omitted
    return result


def patch(
    path=None,
    old_string=None,
    new_string=None,
    replace_all=False,
    mode=None,
    patch=None,
    cross_profile=False,
):
    """Exact find-and-replace: read locally, write through the quota RPC."""
    if mode is not None or patch is not None:
        return _error(
            "V4A/mode patches are not implemented in this candidate; use path + old_string + new_string",
            "not_implemented",
        )
    if cross_profile:
        return _error(
            "cross_profile patches are not implemented in this candidate",
            "not_implemented",
        )
    if not isinstance(path, str) or not isinstance(old_string, str) or not isinstance(
        new_string, str
    ):
        return _error(
            "patch requires string path, old_string, and new_string",
            "invalid_arguments",
        )
    if not old_string:
        return _error("old_string must not be empty", "invalid_arguments")
    content, error = _read_text(path)
    if error is not None:
        return error
    replacements = content.count(old_string)
    if replacements == 0:
        return _error("old_string was not found in '%s'" % path, "not_found")
    if replace_all:
        updated = content.replace(old_string, new_string)
    else:
        updated = content.replace(old_string, new_string, 1)
        replacements = 1
    result = write_file(path, updated)
    if isinstance(result, dict) and "error" in result:
        return result
    return {
        "success": True,
        "path": path,
        "replacements": replacements,
        "bytes_written": len(updated.encode("utf-8")),
    }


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


_MODULE_RECORDS = {}
_STDLIB_PREFIX = os.path.dirname(os.__file__) + os.sep
_INSTALLED_MARKERS = (os.sep + "site-packages" + os.sep, os.sep + "dist-packages" + os.sep)


def _edited_modules(report):
    edited = []
    for name, module in list(sys.modules.items()):
        try:
            fields = object.__getattribute__(module, "__dict__")
            path, spec = fields.get("__file__"), fields.get("__spec__")
            if (
                not isinstance(name, str)
                or not isinstance(path, str)
                or not path.endswith(".py")
                or path.startswith(_STDLIB_PREFIX)
                or any(marker in path for marker in _INSTALLED_MARKERS)
            ):
                continue
            mtime = os.stat(path).st_mtime_ns
        except Exception:
            continue
        seen = _MODULE_RECORDS.get(name)
        if report and seen is not None and seen[0] != mtime and seen[1] is spec:
            edited.append(name)
        if report or seen is None or seen[1] is not spec:
            _MODULE_RECORDS[name] = (mtime, spec)
    return sorted(edited)


def _scan_edited_modules(report):
    try:
        return _edited_modules(report)
    except Exception:
        return []


def _hermes_session_loop():
    """Serve persistent session cells over stdin; each reply is length-framed on the original stdout."""
    import builtins
    import io
    import traceback

    real_stdout = sys.stdout
    sentinel = _RPC_SENTINEL or "@@HERMES-KERNEL-NO-SENTINEL@@"
    header = ("\n" + sentinel + " ").encode("utf-8")
    globals_dict = {"__name__": "__main__", "__builtins__": builtins, "__doc__": None}
    execution_count = 0

    def stream_text(stream):
        try:
            return stream.getvalue()
        except Exception:
            return ""

    def reply(payload):
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        real_stdout.buffer.write(header + str(len(body)).encode("ascii") + b"\n")
        real_stdout.buffer.write(body)
        real_stdout.buffer.flush()

    for raw_line in sys.stdin.buffer:
        line = raw_line.decode("utf-8", "replace").strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        if not isinstance(request, dict):
            continue
        code = request.get("code", "")
        if not isinstance(code, str):
            code = ""
        execution_count += 1
        out = io.StringIO()
        err = io.StringIO()
        old_out, old_err = sys.stdout, sys.stderr
        old_argv = sys.argv
        status = "ok"
        traceback_text = ""
        stale_modules = _scan_edited_modules(True)
        sys.stdout = out
        sys.stderr = err
        sys.argv = ["<cell>"]
        try:
            try:
                compiled = compile(code, "<cell>", "exec")
                exec(compiled, globals_dict)
            except SystemExit:
                status = "exit"
            except BaseException:
                status = "error"
                traceback_text = traceback.format_exc()
        finally:
            sys.stdout = old_out
            sys.stderr = old_err
            sys.argv = old_argv
        _scan_edited_modules(False)
        reply({
            "id": str(request.get("id", "")),
            "status": status,
            "execution_count": execution_count,
            "stale_modules": stale_modules,
            "stdout": stream_text(out),
            "stderr": stream_text(err),
            "traceback": traceback_text,
        })
        if status == "exit":
            break
