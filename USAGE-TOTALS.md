# Usage totals — all-time (generated 2026-12-31 UTC)

Read-only copies of the two owner-named databases (originals untouched; queried with mode=ro).

## OMP (OpenCode/Cursor) — C:/Users/Richard/.omp/stats.db (messages table, 9,276 rows, errored rows: 134)

- Range: **2026-11-29 → 2026-12-30** (timestamps stored in ms)
- **Total tokens all-time: 2,674,962,438**
- Input: 41,092,208 (1.5%) | Output: 6,418,327 (0.2%) | Cache-read: 2,627,451,903 | Cache-write: 0
- **Cache hit %: 98.5** (cache_read / (input + cache_read); cache-write excluded from the denominator)
- **Cost all-time: $0.53** (input $0.34 + output $0.14 + cache-read $0.05 + cache-write $0.00; unpriced rows: 0)

### By model (OMP)
| Model | Requests | Input | Output | Cache read | Cache write | Total | Cost $ |
|---|---:|---:|---:|---:|---:|---:|---:|
| deepseek-ai/deepseek-v4.1-flash-1214 | 9,192 | 40,728,760 | 6,401,028 | 2,625,681,408 | 0 | 2,672,811,196 | 0.00 |
| gpt-5.6-luna | 12 | 205,489 | 2,061 | 1,567,256 | 0 | 1,774,806 | 0.07 |
| gpt-6.2-sol | 45 | 147,664 | 13,594 | 198,119 | 0 | 359,377 | 0.45 |
| zai-org/glm-5.3-flash | 4 | 10,295 | 1,644 | 5,120 | 0 | 17,059 | 0.00 |
| deepseek-ai/deepseek-v4.1-flash-1017 | 2 | 0 | 0 | 0 | 0 | 0 | 0.00 |
| gpt-5.2-sol | 7 | 0 | 0 | 0 | 0 | 0 | 0.00 |
| lfm2.5-350m | 14 | 0 | 0 | 0 | 0 | 0 | 0.00 |

## Hermes desktop backend — C:/Users/Richard/AppData/Local/hermes/state.db (session_model_usage, 46 rows)

- **Total tokens: 287,916,887** across 1,629 API calls (session-level rollup; per-day attribution below is by last_seen and approximate)
- Input: 12,262,080 (4.3%) | Output: 1,533,684 (0.5%) | Cache-read: 274,121,123 | Cache-write: 0 | Reasoning: 984,235
- **Cache hit %: 95.7** (same definition)
- Cost: estimated $0.0000 | actual $0.0000

### By model (Hermes)
| Model | Provider | Calls | Input | Output | Cache read | Cache write | Reasoning | Est cost $ | Actual cost $ | First seen | Last seen |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|
| deepseek-ai/deepseek-v4.1-flash-1214 | custom | 1,063 | 10,119,064 | 1,366,775 | 221,760,000 | 0 | 907,635 | 0.0000 | 0.0000 | 2026-12-18 04:59 | 2026-12-24 05:09 |
| openai/gpt-5.6-luna | custom | 359 | 1,355,185 | 105,764 | 32,460,032 | 0 | 44,034 | 0.0000 | 0.0000 | 2026-12-11 20:40 | 2026-12-12 11:38 |
| gpt-5.6-luna | openai-codex | 207 | 787,831 | 61,145 | 19,901,091 | 0 | 32,566 | 0.0000 | 0.0000 | 2026-12-10 10:09 | 2026-12-25 06:45 |
  - cost_status=None source=None: 33 rows, est $0.0000
  - cost_status=included source=none: 4 rows, est $0.0000
  - cost_status=unknown source=none: 9 rows, est $0.0000
### OMP tokens by day - last 14 calendar days (2026-12-17 -> 2026-12-30, zero-filled)

| Day | Tokens | Cost $ |
|---|---:|---:|
| 2026-12-30 | 605,715,934 | 0.07 |
| 2026-12-29 | 115,566,626 | 0.00 |
| 2026-12-28 | 695,070,163 | 0.00 |
| 2026-12-27 | 910,846,891 | 0.00 |
| 2026-12-26 | 347,403,447 | 0.00 |
| 2026-12-25 | 0 | 0.00 |
| 2026-12-24 | 0 | 0.00 |
| 2026-12-23 | 0 | 0.00 |
| 2026-12-22 | 0 | 0.00 |
| 2026-12-21 | 0 | 0.00 |
| 2026-12-20 | 0 | 0.00 |
| 2026-12-19 | 0 | 0.00 |
| 2026-12-18 | 0 | 0.00 |
| 2026-12-17 | 0 | 0.00 |
### Hermes tokens by last_seen day - last 14 calendar days (2026-12-17 -> 2026-12-30, zero-filled; approximate)

| Day | Tokens | Cost $ |
|---|---:|---:|
| 2026-12-30 | 0 | 0.00 |
| 2026-12-29 | 0 | 0.00 |
| 2026-12-28 | 0 | 0.00 |
| 2026-12-27 | 0 | 0.00 |
| 2026-12-26 | 0 | 0.00 |
| 2026-12-25 | 145,867 | 0.00 |
| 2026-12-24 | 220,239,359 | 0.00 |
| 2026-12-23 | 0 | 0.00 |
| 2026-12-22 | 0 | 0.00 |
| 2026-12-21 | 0 | 0.00 |
| 2026-12-20 | 2,012,705 | 0.00 |
| 2026-12-19 | 645,389 | 0.00 |
| 2026-12-18 | 10,348,386 | 0.00 |
| 2026-12-17 | 0 | 0.00 |
### OMP tokens by day - all days with records (UTC dates)

| Day | Tokens | Cost $ |
|---|---:|---:|
| 2026-12-30 | 605,715,934 | 0.07 |
| 2026-12-29 | 115,566,626 | 0.00 |
| 2026-12-28 | 695,070,163 | 0.00 |
| 2026-12-27 | 910,846,891 | 0.00 |
| 2026-12-26 | 347,403,447 | 0.00 |
| 2026-12-10 | 0 | 0.00 |
| 2026-12-09 | 0 | 0.00 |
| 2026-11-29 | 359,377 | 0.45 |
### Hermes tokens by last_seen day - all days with records (approximate attribution)

| Day | Tokens | Cost $ |
|---|---:|---:|
| 2026-12-25 | 145,867 | 0.00 |
| 2026-12-24 | 220,239,359 | 0.00 |
| 2026-12-20 | 2,012,705 | 0.00 |
| 2026-12-19 | 645,389 | 0.00 |
| 2026-12-18 | 10,348,386 | 0.00 |
| 2026-12-13 | 20,284,317 | 0.00 |
| 2026-12-12 | 29,277,666 | 0.00 |
| 2026-12-11 | 4,822,299 | 0.00 |
| 2026-12-10 | 140,899 | 0.00 |
### Peaks
- OMP peak day: **2026-12-27** (910,846,891 tokens, $0.00)
- OMP peak rolling 7 days: **2026-12-24 → 2026-12-30** (2,674,603,061 tokens)
- upstream `hermes-agent` state.db (approx by last_seen) peak day: **2026-12-24** (220,239,359 tokens, $0.00)
- upstream `hermes-agent` state.db (approx by last_seen) peak rolling 7 days: **2026-12-18 → 2026-12-24** (233,245,839 tokens)
