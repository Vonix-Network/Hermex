# Memory footprint — measured, not estimated

Measured on the development host (16 logical cores) with the release binary and
the real provider/tools/agent crates. The probe harness is
`crates/hermes-agent/examples/rss_probe.rs`; it runs N concurrent agents using a
scripted in-process provider, so it exercises the loop, tool dispatch, and
transcript handling without network access.

## Results

| Scenario | Baseline RSS | Final RSS | Delta |
|---|---|---|---|
| CLI single run (`hermes version`) | — | **6.5 MB peak** | — |
| 1 agent, 20 turns | 12.6 MB | 12.7 MB | ~0 |
| 10 agents, 50 turns each (500 total) | 6.1 MB | 11.2 MB | **+5.1 MB** |
| 10 agents, 500 turns each (5,000 total) | 6.1 MB | 10.9 MB | **+4.8 MB** |
| 50 agents, 200 turns each (10,000 total) | 6.2 MB | 23.0 MB | **+16.8 MB** |

Release binary on disk: **11.6 MB**.

## Reading these numbers

- **Marginal cost per concurrent agent is well under 1 MB** in this workload.
- **Turn count does not drive growth here** — 5,000 turns cost the same as 500,
  because the probe's transcripts stay short. Resident cost tracks *live
  transcript bytes*, not turn count.
- **50 agents cost ~3× ten agents**, consistent with per-agent transcript
  retention plus task/tokio overhead.

## Comparison on the same host

| Process | RSS |
|---|---|
| Hermes gateway (Python) | 526 MB |
| Python runtime | 513 MB |
| Smaller Hermes workers (Python) | 68–82 MB |

One Python Hermes process is roughly **50×** the footprint of ten Rust agents
under this workload.

## What this measurement does NOT cover

Do not size production capacity from the table above alone.

1. **Long conversations.** The probe reuses short turns. A real 100k-token
   transcript is multiple megabytes of retained text per agent. Resident cost is
   dominated by live transcript size, not the agent machinery.
2. **Streaming.** No SSE is implemented yet; buffered response bodies for large
   completions add per-request memory.
3. **The server session map.** `hermes-server` holds transcripts per session and
   is bounded deliberately (session count cap + per-transcript cap). Those caps,
   not the agent loop, set the worst-case server footprint.
4. **Provider HTTP client pools.** Connection buffers and TLS state per
   concurrent in-flight request.

**Planning figure:** allow **15–40 MB per idle-ish agent** and **50–150 MB per
agent mid-conversation with a large context**. Ten agents then sit comfortably
within 1–2 GB, against roughly 5 GB for ten Python Hermes processes.

## Reproducing

```bash
cargo build --release -p hermes-agent --example rss_probe
./target/release/examples/rss_probe <agents> <turns_each>
```