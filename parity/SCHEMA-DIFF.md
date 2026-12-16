# Persistence schema diff — upstream v1.0.4 vs Rust candidate

Status: **recorded divergence**, not a parity claim. Baseline DDL was dumped from the pinned v1.0.3 oracle at commit `0d1146454c1f98757ec420f14ab480c29dc8367e`; the active oracle is v1.0.4 (`3158e0779add50282a6fa69e16e4eb2a26a9a623`). Re-dump before citing this diff as current v1.0.4 parity. Produced for L3-01 by lane
`W1-persist-schema`. The candidate schema is intentionally *not* rewritten to match: the
candidate is a bounded session store, while the oracle is the full state database for gateway,
cron, workers, compression and desktop sessions. This file records exactly what a schema dump
would differ on so later reconciliation is a deliberate decision rather than discovery.

## Provenance and method

- Oracle baseline: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.3`, tag `v1.0.3`, commit `0d1146454c1f98757ec420f14ab480c29dc8367e`.
- Active pin: `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.4`, tag `v1.0.4`, commit `3158e0779add50282a6fa69e16e4eb2a26a9a623`.
- Oracle DDL source: `persistence/sqlite/_schema_ddl.py` (`SCHEMA_SQL`,
  `DEFERRED_INDEX_SQL`, `FTS_SQL`, `FTS_TRIGRAM_SQL`), read together with
  `persistence/sqlite/_schema.py` (`SCHEMA_VERSION`, `_init_schema`,
  `_reconcile_columns`) and `sqlite_support.py` (WAL/pragma policy).
- Candidate source: `src/persistence.rs` (`SCHEMA_VERSION`, `create_current_schema`,
  `migrate_*`, `validate_*`), pinned by `tests/persistence_schema.rs`.
- Method: the DDL text was parsed from the oracle's own source and materialized in an
  in-memory SQLite database to read `PRAGMA table_info`; **no live oracle `state.db` was
  opened**, and the candidate's file was not modified by the dump. Oracle version: `35`.
  Candidate version: `6` (v5 plus `sessions.archived`, ported from the v1.0.4 L16-06 delta).
- Scope of the dump: canonical `SCHEMA_SQL` tables/columns, the explicit
  `SCHEMA_SQL`/`DEFERRED_INDEX_SQL` indexes, FTS tables/views/triggers, and the pragmas the
  candidate actually sets. Legacy FTS shapes and data-only migration states are out of scope.

## Bottom line

| Dimension | Oracle v1.0.3 baseline | Candidate v6 |
|---|---|---|
| Base tables | 18 | 4 (`schema_version`, `sessions`, `messages`, `usage`) |
| FTS tables | 2 (`messages_fts`, `messages_fts_trigram`) | 1 (`message_fts`) |
| Explicit indexes | 34 | 2 |
| Triggers / views | 17 / 2 | 0 / 0 |
| `sessions` columns | 67 | 8 |
| `messages` columns | 30 | 8 |
| Version semantics | data-migration stamp; DDL is reconciled declaratively; a newer stamp is not refused | structural gate; every version is validated; newer/unknown stamps are refused |

The candidate can refuse an oracle database at the first check (`database version 35 is newer
than supported version 6`). The reverse is also unsafe: the oracle's `_reconcile_columns` adds
missing columns but does not remove the candidate's `messages.content NOT NULL` /
`created_at NOT NULL` shape, so an oracle open of a candidate file would not produce the oracle
schema. This is a one-way, bounded store, not an interchange format.

## Tables

### Present in both, different shape

#### `schema_version`

Both have one `INTEGER` version column. The oracle column is `NOT NULL` with no `CHECK`; the
candidate adds `CHECK (version > 0)`. The candidate also mirrors its stamp in
`PRAGMA user_version = 6`; the oracle does not use SQLite `user_version` (it appears only in
read-only header diagnostics).

#### `sessions` — 67 oracle columns vs 8 candidate columns

Shared: `id`, `model`, `title`, `started_at`, `ended_at`, `end_reason`, `archived` (added in
candidate v6; `INTEGER NOT NULL DEFAULT 0` on top of the v5 shape).

Candidate-only: `profile` (the oracle stores `profile_name` and permits NULL).

Oracle-only (60): `runtime_revision`, `runtime_generation`, `source`, `created_source`,
`user_id`, `session_key`, `chat_id`, `chat_type`, `thread_id`, `display_name`, `origin_json`,
`expiry_finalized`, `model_config`, `system_prompt`, `system_prompt_hash`, `parent_session_id`,
`message_count`, `tool_call_count`, `input_tokens`, `output_tokens`, `cache_read_tokens`,
`cache_write_tokens`, `reasoning_tokens`, `cwd`, `git_branch`, `git_repo_root`,
`git_metadata_generation`, `billing_provider`, `billing_base_url`, `billing_mode`,
`estimated_cost_usd`, `actual_cost_usd`, `cost_status`, `cost_source`, `pricing_version`,
`title_source`, `last_activity_at`, `last_activity_description`, `last_activity_provenance`,
`api_call_count`, `handoff_state`, `handoff_platform`, `handoff_error`,
`compression_failure_cooldown_until`, `compression_failure_error`,
`compression_fallback_streak`, `compression_ineffective_count`,
`compression_recovery_deadline`, `compression_overload_streak`, `profile_name`,
`transport_profile`, `rewind_count`, `auto_archived`, `pinned`, `hidden`,
`last_read_at`, `tool_names`, `transcript_revision`, `prompt_cache_clock`, `project_id`.

Type/nullability divergence beyond the column set:

- `started_at` / `ended_at`: oracle `REAL`; candidate `INTEGER` (whole seconds).
- `model`: oracle nullable; candidate `NOT NULL`.
- `message_count`: oracle denormalized column; candidate computes it with `COUNT(m.id)`.
- `title`: both nullable text; the candidate enforces cross-session title exclusivity in
  application code, not as a schema constraint.

#### `messages` — 30 oracle columns vs 8 candidate columns

Shared: `id`, `session_id`, `role`, `content`, `tool_call_id`, `tool_calls`, `tool_name`.

Candidate-only: `created_at` (the oracle calls this `timestamp` and types it `REAL`).

Oracle-only (23): `effect_disposition`, `token_count`, `finish_reason`, `reasoning`,
`reasoning_content`, `reasoning_details`, `codex_reasoning_items`, `codex_message_items`,
`platform_message_id`, `observed`, `_compressed_summary`, `active`, `compacted`, `api_content`,
`display_kind`, `display_metadata`, `display_identity`, `display_order`, `message_uid`,
`absorbed_message_uids`, `tool_call_uids`, `tool_call_uid`, plus `timestamp` in place of
`created_at`.

Other divergence:

- `content`: oracle nullable; candidate `NOT NULL`.
- `role`: oracle unconstrained `TEXT`; candidate `CHECK (role IN ('user','assistant','tool'))`.
  Oracle stores system/developer/compaction rows in the same table; the candidate does not model
  them.
- `session_id` foreign key: both reference `sessions(id)`, but only the candidate adds
  `ON DELETE CASCADE`; the oracle's delete paths retire dependent runtime rows explicitly.
- `id`: both `INTEGER PRIMARY KEY AUTOINCREMENT`.

#### `message_fts` vs `messages_fts` + `messages_fts_trigram`

Candidate:

- One contentful FTS5 table, columns `content`, `tool_name`, `tool_calls`, tokenizer
  `unicode61 remove_diacritics 2`.
- Rows are inserted/deleted manually inside the same transaction as the message row.
- Five FTS shadow tables are part of the required table set.

Oracle:

- `messages_fts` is external-content (`content='messages_fts_src'`,
  `content_rowid='id'`) over a view that truncates tool rows to 8192 characters.
- `messages_fts_trigram` is a second external-content trigram index for CJK/substring search and
  excludes tool rows plus cron/subagent sessions.
- Six FTS triggers keep both indexes in sync; the candidate has none.
- Oracle triggers are gated by `state_meta` rebuild high-water keys; the candidate has no
  `state_meta`.

Search behavior beyond schema also differs: the candidate returns one bounded `bm25`-ordered hit
set with profile/session scope; the oracle's search surface is larger. That behavior is tracked
separately (L3-06), not here.

### Candidate-only table

`usage` — one row per session (`session_id` primary key) with `prompt_tokens`,
`completion_tokens`, `cached_tokens`, `cache_creation_tokens`, `reasoning_tokens`, `calls`,
`priced_calls`, `unpriced_calls`, `cost_usd`.

The oracle has no table with this shape. Its nearest table is `session_model_usage`, which is a
different ledger: one row per `(session_id, model, billing_provider, billing_base_url,
billing_mode, task)` with separate estimated/actual cost and first/last-seen timestamps. The
candidate's `usage` is an aggregate written with the transcript rows of each provider call; it
is not a renamed subset of `session_model_usage`.

### Oracle-only tables (18 total inventory)

| Table | What the candidate loses |
|---|---|
| `system_prompts` | content-addressed system-prompt text (`hash` PK, `prompt`) |
| `session_model_usage` | per-model/billing/task token and cost ledger |
| `runtime_epoch` | singleton gateway runtime epoch and instance id |
| `session_admissions` | durable prompt queue/steer/redirect admissions with lineage and payload digests |
| `worker_executions` | cron/child/compute/kanban worker execution registry and sequence watermark |
| `worker_receipts` | per-execution payload digests and result JSON |
| `state_meta` | gateway generation stamps, FTS rebuild high-water marks, local-policy receipts and list revisions |
| `gateway_routing` | routing-scope to session-key mapping |
| `gateway_hygiene_state` | per-session-key failure streaks |
| `conversation_generations` | monotonic per-peer conversation generation (ABA guard) |
| `gateway_heartbeats` | backend liveness rows for multi-process state.db |
| `compression_locks` | cross-process compression lease |
| `session_turn_leases` | per-conversation turn lease |
| `async_delegations` | durable async delegation state, delivery claim and result |
| `resumable_subagents` | durable subagent records for `delegate_task(action='continue')` |

`sqlite_sequence` exists in both when `AUTOINCREMENT` is used and is not counted above.

## Indexes

Candidate, exactly two:

- `idx_messages_session(session_id, id)`
- `idx_sessions_started(started_at DESC)`

Oracle, 34 named indexes across `SCHEMA_SQL`, `DEFERRED_INDEX_SQL`, the state-meta builder and
`_init_schema`:

- `SCHEMA_SQL` (15): `session_admissions_pending`, `idx_session_admissions_cron_request`,
  `idx_worker_executions_session_status`, `idx_sessions_source`, `idx_sessions_source_id`,
  `idx_sessions_parent`, `idx_sessions_started`, `idx_messages_session`,
  `idx_messages_session_id`, `idx_messages_assistant_calls_by_session`,
  `idx_compression_locks_expires`, `idx_session_turn_leases_expires`,
  `idx_session_model_usage_session`, `idx_session_model_usage_model`,
  `idx_async_delegations_delivery`.
- state-meta value indexes (3): `idx_state_meta_local_lineage`,
  `idx_state_meta_local_policy_target`, `idx_state_meta_local_target`.
- `DEFERRED_INDEX_SQL` (15): `idx_messages_session_active`, `idx_messages_display_page`,
  `idx_messages_display_backfill`, `idx_messages_display_identity`, `idx_messages_active_null`,
  `idx_messages_session_uid`, `idx_sessions_session_key`, `idx_sessions_gateway_peer`,
  `idx_sessions_handoff_state`, `idx_sessions_system_prompt_hash`, `idx_sessions_tool_names`,
  `idx_sessions_effective_activity`, `idx_sessions_local_created_started`,
  `idx_sessions_project_id`, `idx_sessions_model_config_key_live`.
- created directly by `_init_schema` (1): `idx_messages_platform_msg_id`.

**Name collision:** both schemas contain `idx_messages_session`, but it is not the same index.
The oracle's is `(session_id, timestamp)`; the candidate's is `(session_id, id)`. The oracle's
`(session_id, id)` index is named `idx_messages_session_id`. Any dump diff keyed only by index
name would therefore report a false match.

## Triggers and views

Oracle:

- Views: `messages_fts_src`, `messages_fts_trigram_src`.
- FTS triggers: `messages_fts_insert`, `messages_fts_delete`, `messages_fts_update`,
  `messages_fts_trigram_insert`, `messages_fts_trigram_delete`,
  `messages_fts_trigram_update`.
- Session/list and transcript triggers: `sessions_list_revision_insert`,
  `sessions_list_revision_delete`, `sessions_list_revision_update`,
  `sessions_runtime_ledger_delete_guard`, `messages_transcript_revision_update`,
  `messages_display_revision_update`.
- Display/identity triggers: `messages_message_uid_insert`, `messages_display_order_insert`,
  `messages_display_visibility_update`, `messages_display_identity_update`,
  `messages_display_identity_delete`.

Candidate: none. `reject_unexpected_objects` refuses any trigger or view in an existing database,
and `validate_current_schema` requires an exact table set. This is deliberate: a foreign state.db
must be imported through the transcript exporter/importer, not opened in place.

## PRAGMA and durability policy

| Setting | Oracle | Candidate v6 |
|---|---|---|
| `journal_mode` | `wal` by default (`database.journal_mode`), through `apply_wal_with_fallback`: WAL-reset-bug version gate, cross-VM/network-FS refusal, never live-downgrade an existing WAL DB | `wal` when the linked SQLite is not WAL-reset vulnerable (bundled 3.54.1 here); falls back to the existing journal on `locking protocol` / `not authorized` / `disk i/o error`; no config lookup or filesystem-type probe |
| `journal_size_limit` | 64 MiB (`_WAL_SIZE_LIMIT_BYTES`) | 64 MiB |
| `busy_timeout` | writer connect timeout 1.0 s plus jittered application retry; read pool 5 s; `open_db` default 5000 ms | 30000 ms SQLite busy handler |
| `foreign_keys` | ON for the writer | ON |
| `synchronous` | configurable; macOS forced `FULL` on WAL activation | not set; SQLite default |
| `max_page_count` | not the candidate's storage-cap mechanism | set from `storage.max_total_bytes` when configured |
| `application_id` | minted once per file as a generation stamp | not set |
| `user_version` | not used (read only by header diagnostics) | mirrors `schema_version` (6) and is validated |

The WAL decision needs one explicit note: the oracle's code *defaults* to WAL but its bundled
SQLite 3.50.4 sits inside the WAL-reset-bug range, so that runtime deliberately keeps new
non-WAL files in DELETE mode. The candidate bundles SQLite 3.54.1 (past the 3.51.3 fix), so the
same gate enables WAL. This is the oracle's own policy applied to a fixed runtime, not an
independent choice to prefer WAL.

Sidecar permissions: SQLite creates `state.db-wal` and `state.db-shm` with the process umask.
The candidate tightens both to 0600 before the first committing write; the oracle's
`_secure_state_db_files` does the equivalent with lock-preserving chmod. The main file is 0600 in
both.

## Why the schema was not churned

- The candidate's four tables are the minimum needed for the user-visible session surface
  (create/list/resume/title/search/export/import/usage/prune). The 14 oracle-only tables serve
  gateway admission, cron/worker, compression and delegation subsystems that are separate lanes.
- Adding the oracle columns without their writers would produce a schema that *looks* wider but
  silently drops the invariants those columns carry (message revision triggers, archive/hidden
  visibility, compression lineage, token ledgers). A fake column set is worse than an honest
  reduced store.
- A future merge that needs oracle interop should add an explicit exporter/importer version (or
  a new schema version with a real data migration), not an ALTER ladder that pretends the
  missing subsystems exist.

## Evidence

- Ladder/stamp/idempotency: `tests/persistence_schema.rs`
  (`migration_ladder_stamps_every_boundary_and_reopens_idempotently`,
  `ladder_refuses_zero_and_future_stamps_without_partial_migration`).
- WAL, sidecar privacy, 8-writer stress and busy-timeout: same file
  (`wal_mode_is_active_and_sidecars_are_private`, `eight_writers_commit_without_corruption`,
  `writer_waits_for_a_held_write_lock_instead_of_failing_immediately`).
- Lifecycle/tool-call interleaving and restart replay: same file
  (`interleaved_sessions_keep_lifecycle_order_and_tool_pairs_isolated`,
  `restart_mid_turn_replays_the_same_transcript`).
- Existing candidate behavior pinned by `tests/persistence.rs` and
  `tests/persistence_hardening.rs`.
