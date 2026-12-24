# Hermex Latency Ratchet

`scripts/harness/latency_bench.py` measures user-visible latency against a built binary in an
isolated profile and enforces `parity/latency-baseline.json` in CI (job `Latency benchmarks
(ratchet)`, part of `All required checks pass`).

Metrics:

- `startup_version_ms` — median wall time of `hermes-agent-rs --version` (process startup + CLI
  dispatch). Ratchet catches startup regressions.
- `tools_list_ms` — median wall time of `hermes-agent-rs tools list --json` (tool registry load and
  serialization; proxy for tool-dispatch surface overhead until an in-turn fixture turn benchmark
  lands).
- `web_config_rtt_ms` — median authenticated `GET /api/config` round-trip on the loopback web API
  (renderer/desktop API path).
- `gateway_control_rtt_ms` — median JSON-line request round-trip on the gateway control socket
  (Unix CI; skipped elsewhere).

Each baseline entry stores the recorded `measured_ms` and a `budget_ms` of
`max(2 × measured, measured + 50ms)`. `--check` fails when any median exceeds its budget. Update
the baseline only with owner approval (protected `parity/**` path) via:

```bash
python3 scripts/harness/latency_bench.py \
  --binary target/debug/hermes-agent-rs \
  --baseline parity/latency-baseline.json --write
```
