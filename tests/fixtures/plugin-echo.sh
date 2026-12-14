#!/bin/sh
# Hermetic plugin-host fixture: newline-delimited JSON-RPC 2.0 on stdin/stdout.
#
# Controls (all optional, supplied through the host environment allowlist):
#   FIXTURE_PLUGIN_NAME   reported name (default plugin-echo)
#   FIXTURE_PLUGIN_VERSION reported version (default 0.1.0)
#   FIXTURE_PROTOCOL      reported protocol (default 1)
#   FIXTURE_CRASH_ON      method that exits 7 with a stderr line
#   FIXTURE_LOG           file that receives one method name per request
#   FIXTURE_PID_FILE      file that receives the child PID
#   FIXTURE_ENV_FILE      file that receives the child environment
#   FIXTURE_CWD_FILE      file that receives the child working directory
#
# No network access. Every write goes to a path supplied by the caller.
set -u

name=${FIXTURE_PLUGIN_NAME:-plugin-echo}
version=${FIXTURE_PLUGIN_VERSION:-0.1.0}
protocol=${FIXTURE_PROTOCOL:-1}
crash_on=${FIXTURE_CRASH_ON:-}

if [ -n "${FIXTURE_ENV_FILE:-}" ]; then
  env >"$FIXTURE_ENV_FILE" 2>/dev/null || true
fi
if [ -n "${FIXTURE_PID_FILE:-}" ]; then
  printf '%s\n' "$$" >"$FIXTURE_PID_FILE" 2>/dev/null || true
fi
if [ -n "${FIXTURE_CWD_FILE:-}" ]; then
  pwd >"$FIXTURE_CWD_FILE" 2>/dev/null || true
fi

while IFS= read -r line; do
  [ -n "$line" ] || continue
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  [ -n "$method" ] || continue
  if [ -n "${FIXTURE_LOG:-}" ]; then
    printf '%s\n' "$method" >>"$FIXTURE_LOG" 2>/dev/null || true
  fi
  if [ -n "$crash_on" ] && [ "$method" = "$crash_on" ]; then
    printf '%s\n' "fixture: intentional crash on $method" >&2
    exit 7
  fi

  case "$method" in
    initialize)
      caps=$(printf '%s' "$line" | sed -n 's/.*"capabilities":\[\([^]]*\)\].*/\1/p')
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocol\":$protocol,\"name\":\"$name\",\"version\":\"$version\",\"capabilities\":[$caps]}}"
      ;;
    tools/list)
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\",\"description\":\"Echo the provided text.\",\"input_schema\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}]}}"
      ;;
    tools/call)
      text=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$text\"}],\"is_error\":false}}"
      ;;
    shutdown)
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}"
      exit 0
      ;;
    hang)
      # Block on stdin instead of spawning `sleep`: dropping the host closes the
      # pipe, which wakes this read, and no grandchild survives the kill.
      IFS= read -r _ || exit 0
      ;;
    *)
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"unknown method: $method\"}}"
      ;;
  esac
done
