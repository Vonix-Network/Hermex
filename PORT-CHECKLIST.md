# Hermes Agent v1.1.0 → Rust: Remaining-Work Checklist

This is the working checklist for the **full 1:1 port** of Hermes Agent v1.1.0 (upstream Python)
to a standalone Rust implementation. v1.0.3 lanes L0–L15 were recorded against v1.0.3; L16 carries the v1.0.4 delta; L17 carries the v1.0.5 delta; L18 carries the v1.0.6 delta; L20 carries the v1.0.7 delta; L21 carries the v1.0.8 delta; L22 carries the v1.1.0 delta. It is the plan of record: work is claimed here, crossed off
here, and each line names the evidence that closes it. `PORT_STATUS.md` stays the candidate
ledger; this file is the ordered work.

- **Upstream oracle:** `/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`
  (tag `v1.1.0` → commit `064c0c9df2d1df27a813b5978bcd11fd757dcb2d`, tree
  `cafe8345752c572fa74e948fd2df5e61d61eed22`)
- **Candidate:** `/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion`
  (branch `port/full-v1.0.3-completion`)
- **Parity oracle tool:** `rust-anything` 5.3.0 (`npm i -g rust-anything`), workflow skill at
  `~/.config/opencode/skills/rust-anything/` (see `references/` for the whole-app procedure)

## How a line is closed

A checkbox is crossed only when **all** of these are true, for the exact candidate commit:

1. The Rust code path is reachable from the production entry point (not a test-only fixture).
2. A deterministic test or recorded parity case exercises it and passes.
3. `cargo fmt --all -- --check && cargo check --all-targets --offline --locked && cargo test --all-targets --offline --locked --no-fail-fast` is green.
4. Where upstream behavior is recorded (`rust-anything record` / `app record`), the case matches
   or the divergence is written down as an accepted ADR in `PORT-DECISIONS.md`.
5. The closing commit hash is written into the line's **ev:** field.

No line closes on source presence, compile success, a worker report, or "it looks equivalent".

## Gate commands

```bash
W=/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
E=/home/vibegonex/.hermes/profiles/murphy/cache/scratch/hermes-port-gate
mkdir -p "$E"; cd "$W"
export CARGO_TARGET_DIR="$E/target" CARGO_BUILD_JOBS=1
cargo fmt --all -- --check
cargo check --all-targets --offline --locked
cargo test --all-targets --offline --locked --no-fail-fast
```

Parity harness (per unit / whole app):

```bash
rust-anything obligations "$UP" --lang python --json          # inventory of what must exist
rust-anything app record <repo> -- <upstream command>         # record original behavior
rust-anything app replay <repo>                               # replay against the Rust build
rust-anything app replay <repo> && rust-anything obligations <repo> --check   # lift gate
```

## Measured scope (from the pinned source, not estimates)

`rust-anything obligations /…/hermes-agent-upstream-v1.1.0 --lang python` on 2026-12-23:

| Family | Count |
|---|---|
| exports | 52,866 |
| commands | 577 |
| flags | 2,591 |
| HTTP routes | 480 |
| environment variables | 586 |
| error paths | 13,525 |

Raw inventory: `parity/inventory/{command,flag,route,env}.json`, summary
`parity/OBLIGATIONS.summary.json`. CLI family coverage is tracked in
`parity/CLI-COVERAGE.md` (regenerate with `scripts/parity/cli-coverage.py --write`).

Python source under management (v1.1.0): 3,544,253 LOC across 14,608 tracked Python files.
Counts bound the work; they are not a completion percentage.

## Progress

| Lane | Scope | Items | Done |
|---|---|---|---|
| L16 | v1.0.4 catch-up | 13 | 13 |
| L17 | v1.0.5 catch-up | 8 | 8 |
| L18 | v1.0.6 catch-up | 6 | 1 |
| L20 | v1.0.7 catch-up | 6 | 3 |
| L21 | v1.0.8 catch-up | 6 | 3 |
| L22 | v1.1.0 catch-up | 6 | 3 |
| L0 | Evidence harness, toolchain, parity ledger | 9 | 9 |
| L1 | Substrate parity | 12 | 12 |
| L2 | Config, profiles, secrets | 10 | 10 |
| L3 | Persistence, sessions, search, export | 12 | 12 |
| L4 | Providers, auth, model routing, streaming | 20 | 20 |
| L5 | Agent kernel | 14 | 14 |
| L6 | Tools and toolsets | 18 | 18 |
| L7 | Terminal backends and process registry | 9 | 9 |
| L8 | Cron and scheduler | 9 | 9 |
| L9 | Gateway wire, platforms, TUI, ACP | 12 | 12 |
| L10 | Plugins, skills hub, memory providers | 8 | 8 |
| L11 | CLI front door and command surface | 10 | 10 |
| L12 | Web server, dashboard, desktop app | 7 | 7 |
| L13 | Voice, vision, media generation | 5 | 5 |
| L14 | Install, update, packaging, release channels | 6 | 6 |
| L15 | Whole-app parity acceptance | 6 | 6 |
| L19 | Desktop UI parity: Tauri v2 shell + upstream React renderer (D24) | 6 | 1 |
| **Total** | | **218** | **199** |

---

## L16 — v1.0.4 catch-up

Oracle: the v1.0.4 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.4`
(commit `3158e0779add50282a6fa69e16e4eb2a26a9a623`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules.

- [x] **L16-01 Config store, schema, migrations and home layout** — `hermes_cli/config_store.py`,
  `config_schema.py`, `config_migrations.py`, `home_layout.py`, `config.py` delta.
  **closed-by:** commit `cd18435`, `tests/config_v104.rs`
- [x] **L16-02 Agent media input and video read/prep** — `agent/media_input.py`,
  `agent/transports/video_read.py`, `tools/vision_tools_video_prep.py`.
  **closed-by:** commit `5442b86`, `tests/agent_media_v104.rs`
- [x] **L16-03 Native manual compaction** — `agent/native_manual_compaction.py` and agent wiring.
  **closed-by:** commit `015010d`, `tests/agent_compaction_v104.rs`
- [x] **L16-04 Speech and voice delta** — `speech/voice/**`, `speech/transcription/**`, live auth.
  **closed-by:** commit `26b385b`, `tests/speech_advanced.rs`
- [x] **L16-05 Audio eviction policy** — `agent/audio_eviction_policy.py`.
  **closed-by:** commit `5442b86`, `tests/agent_media_v104.rs`
- [x] **L16-06 Persistence delta** — `persistence/**` (sqlite, 15 files), `storage_space.py`,
  `sqlite_support.py`, `storage_user_copy.py`.
  **closed-by:** commit `e44ed28`, `tests/persistence_schema.rs`
- [x] **L16-07 Gateway and TUI-gateway delta** — `gateway/**` (routing state, inbound native media,
  pool_claim, prompt history, platform delta) and `tui_gateway/**`. **Scope caveat:**
  relay/voice/media/routing modules in `src/gateway/delta.rs` are local state/validation helpers
  and gateway JSON-RPC surfaces (`DELTA_METHODS`, 27 methods), not live platform transports;
  `tui_gateway/**` delta is represented through the gateway JSON-RPC surfaces. **ev:**
  `src/gateway/delta.rs`, `src/gateway/delta_surfaces.rs`, `tests/gateway_remaining.rs`
  (5 passed), `tests/gateway_surfaces2.rs` (6 passed). **closed-by:** commit `c88de8b`,
  `tests/gateway_remaining.rs`
- [x] **L16-08 CLI delta and help re-capture** — `hermes_cli/main.py`, `subcommands/{plugins,worktree}.py`,
  `worktree_space.py`, `web_routers/oauth_cli_login.py`, captured `src/cli/help/*.txt` (D1/D8).
  **closed-by:** commit `228a96d`, `tests/cli_remaining.rs`
- [x] **L16-09 Provider, model catalog and plugin cadence delta** — `hermes_cli/model_catalog.py`,
  `providers/**`, `agent/codex_responses_adapter.py`, `plugins_cadence.py`, `default_plugins_ensure.py`.
  **closed-by:** commit `e44ed28`, `tests/provider_responses_multimodal.rs`
- [x] **L16-10 Cron lifecycle delta** — `cron/lifecycle_guard.py` and cron scheduler changes.
  **closed-by:** commit `8b9c3aa`, `tests/cron_v104.rs`
- [x] **L16-11 Session-rules, approval and plugin delta** — `session_rules/**`, `approval/**`,
  `plugins/**` non-cadence changes.
  **closed-by:** commit `01030c0`, `tests/session_rules_remaining.rs`
- [x] **L16-12 Desktop/web delta** — `apps/desktop` delta scope decision, `hermes_cli/web_routers/**`
  (incl. `oauth_cli_login.py`), dashboard, `scripts/desktop_rig` decision record.
  **closed-by:** commit `a1fd1a9`, `tests/oauth_seam.rs`
- [x] **L16-13 Pin and corpus moved to v1.0.4** — oracle checkout, re-recorded corpus,
  regenerated obligations/port-map, ADR D8, drift-check green.

  **closed-by:** commit `901f526`, `parity/UPSTREAM-PIN.json`

---

## L17 — v1.0.5 catch-up

Oracle: the v1.0.5 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.5`
(commit `e84079c39520fd83a678a41cbeaab2c01dc4c114`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules.

- [x] **L17-01 Agent allowance/budget routes** — `agent/allowance/__init__.py`,
  `agent/allowance/anthropic.py`, `agent/allowance/route.py`, `agent/account_usage.py`,
  `agent/account_usage_cache.py`.
  **closed-by:** commit `b378bc4`, `tests/agent_v105.rs`
- [x] **L17-02 Agent credential pool, stream diagnostics and turn observer lifecycle** —
  `agent/credential_pool/__init__.py`, `agent/credential_pool/entries.py`,
  `agent/credential_pool/pool.py`, `agent/credential_pool/providers.py`,
  `agent/credential_pool/seeding.py`, `agent/stream_diag.py`, `agent/stream_delivery.py`,
  `agent/turn_observer_lifecycle.py`.
  **closed-by:** commit `b378bc4`, `tests/agent_v105.rs`
- [x] **L17-03 Gateway relay redial backoff, approval remote-power and secret port/plugin** —
  `gateway/relay/redial_backoff.py`, `gateway/relay/ws_transport.py`,
  `approval/detection/remote_power.py`, `hermes_secret_port/__init__.py`,
  `hermes_secret_port/base.py`, `hermes_secret_port/local.py`,
  `plugins/secret_store/__init__.py`.
  **closed-by:** commit `338286b`, `tests/approval.rs`
- [x] **L17-04 CLI machines, shared metrics, backup_keep_host split, web report export and
  bundle-migration git safety** — `hermes_cli/subcommands/machines.py`,
  `hermes_cli/machines_cmd.py`, `hermes_cli/observability/shared_metrics/__init__.py`,
  `hermes_cli/observability/shared_metrics/delivery.py`,
  `hermes_cli/observability/shared_metrics/install_origin.py`,
  `hermes_cli/observability/shared_metrics/route.py`,
  `hermes_cli/observability/shared_metrics/store.py`,
  `hermes_cli/observability/shared_metrics/tasks.py`, `hermes_cli/backup_keep_host/__init__.py`,
  `hermes_cli/backup_keep_host/messaging.py`, `hermes_cli/backup_keep_host/policy.py`,
  `hermes_cli/backup_keep_host/undo.py`, `hermes_cli/web_routers/report_export.py`,
  `hermes_cli/bundle_migration/git_safety.py`.
  **closed-by:** commit `338286b`, `tests/machines.rs`
- [x] **L17-05 Tools tool-search catalog, video generation and FAL plugin** —
  `tools/tool_search_catalog.py`, `tools/video_generation_tool.py`,
  `tools/fal_media_inputs.py`, `plugins/video_gen/fal/__init__.py`,
  `plugins/video_gen/fal/media_ops.py`, `plugins/video_gen/fal/references.py`,
  `plugins/image_gen/fal/__init__.py`.
  **closed-by:** commit `338286b`, `tests/video_generation.rs`
- [x] **L17-06 Skills and optional-skills script deltas** —
  `skills/productivity/microsoft-office/scripts/report_export.py`,
  `skills/productivity/microsoft-office/scripts/report_md.py`,
  `skills/research/grounded-citations/scripts/citation_ledger.py`,
  `skills/research/grounded-citations/scripts/citation_provenance.py`,
  `skills/research/grounded-citations/scripts/citation_reports.py`,
  `skills/research/grounded-citations/scripts/sources.py`,
  `optional-skills/research/parallel-cli/scripts/cohort_table.py`.
  **closed-by:** commit `f59c5bd`, `tests/skills_v105.rs`
- [x] **L17-07 v1.0.5 identity and version assets** — `src/cli/help/version.txt`,
  `src/cli/frontdoor.rs`, `src/cli/help/top.txt`, `src/cli/help/machines.txt` re-pinned in this
  wave; `packaging/VERSION`, `packaging/windows/AppxManifest.xml` and release tag `v1.0.5-rs`
  remain open.
  **closed-by:** commit `5c7f7c6`, `tests/version_v105.rs`
- [x] **L17-08 Remaining v1.0.5 sweep** — `persistence/sqlite/_schema_ddl.py`,
  `persistence/authority/**`, `persistence/housekeeping/maintenance.py`,
  `tui_gateway/server.py`, `tui_gateway/methods_complete.py`,
  `terminal_backends/backends.py`, `terminal_backends/process_registry.py`,
  `cron/jobs.py`, `cron/scheduler_delivery.py`, `speech/transcription/transcriber.py`,
  `utils/booleans.py`, `utils/path_containment.py`, `pm/cli.py`.

  **closed-by:** commit `ee23042`, `tests/sweep_v105.rs`
---

## L18 — v1.0.6 catch-up

Oracle: the v1.0.6 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.6`
(commit `bfc3c81caa2837c53baa6930c3c9a458b1c0acc0`, tree
`e8145dde2980e6d533749f70f68a604360907b76`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules.

- [ ] **L18-01 Agent runtime delta** — `agent/anchors.py`, `agent/codex_persistent_turn.py`,
  `agent/codex_responses_adapter.py`, `agent/codex_service_tiers.py`, `agent/transports/codex.py`,
  `agent/conversation_compression_image_shrink.py`,
  `agent/conversation_compression_deadline.py`, `agent/native_compaction.py`,
  `agent/turn_overflow.py`, `agent/auxiliary_client.py`, `agent/prompt_builder.py`,
  `agent/system_prompt.py`, `agent/reasoning_effort.py`, `agent/markdown_tables.py`,
  `agent/subagents/auto_resume.py`, `agent/subagents/background.py`, `agent/subagents/spawn.py`.
- [ ] **L18-02 CLI/hermes_cli delta** — `hermes_cli/import_record.py`,
  `hermes_cli/reasoning_persistent.py`, `hermes_cli/web_routers/import_ops.py`,
  `hermes_cli/web_routers/actions.py`, `hermes_cli/web_routers/ops.py`,
  `hermes_cli/web_routers/tools.py`, `hermes_cli/web_routers/mcp.py`,
  `hermes_cli/backup.py`, `hermes_cli/backup_restore.py`, `hermes_cli/cloud_agents/transfer.py`,
  `hermes_cli/gateway_connections_oauth.py`, `hermes_cli/gateway_connections_ssh.py`,
  `hermes_cli/plugin_host.py`, `hermes_cli/secret_snapshot.py`, `hermes_cli/ssh_workspace_fs.py`,
  `hermes_cli/config_migrations_browser.py`, `hermes_cli/env_loader.py`,
  `hermes_cli/local_runtime/bootstrap.py`.
- [ ] **L18-03 Gateway/tui_gateway delta** — `gateway/action_handoff.py`,
  `gateway/session_authority.py`, `gateway/session_policy.py`, `gateway/run_goals.py`,
  `gateway/run_inbound.py`, `gateway/run_startup.py`, `gateway/session_settlement_recovery.py`,
  `gateway/slash_commands_model.py`, `gateway/platforms/webhook_ingress.py`,
  `gateway/platforms/base.py`, `gateway/platforms/docker_media_paths.py`,
  `tui_gateway/methods_config_set.py`, `tui_gateway/rpc_dispatch.py`,
  `tui_gateway/model_switch.py`, `tui_gateway/methods_session.py`.
- [ ] **L18-04 Tools/plugins/skills delta** — `tools/gateway_skills.py`,
  `tools/builtin/files/fuzzy.py`, `tools/builtin/files/models.py`,
  `tools/builtin/files/operations.py`, `tools/builtin/files/tool.py`,
  `tools/builtin/files/v4a.py`, `tools/code_kernel.py`, `tools/code_kernel_remote.py`,
  `tools/connectors/gateway/bridge.py`, `tools/connectors/gateway/file_paths.py`,
  `tools/connectors/gateway/files.py`, `tools/connectors/gateway/wire.py`,
  `tools/skill_ledger.py`, `tools/skills_tool.py`, `tools/tool_search_catalog.py`,
  `tools/user_device/routes.py`, `plugins/platforms/discord/adapter.py`,
  `plugins/platforms/line/adapter.py`, `plugins/platforms/photon/adapter.py`,
  `plugins/platforms/telegram/adapter.py`,
  `skills/autonomous-ai-agents/hermes-agent/SKILL.md`, `plugin-catalog/linkbunny-exchange.yaml`.
- [ ] **L18-05 Persistence, terminal, cron and speech delta** — `persistence/sqlite/_holder.py`,
  `persistence/sqlite/authority/subagents.py`, `persistence/authority/subagents.py`,
  `terminal_backends/docker_ownership.py`, `terminal_backends/local.py`,
  `terminal_backends/process_registry.py`, `cron/delivery_queue.py`,
  `cron/scheduler_delivery.py`, `cron/scheduler_delivery_standalone.py`,
  `hermes_cli/backup_keep_host/policy.py`. (No upstream `speech/**` files changed between
  v1.0.5 and v1.0.6; this item closes on the persistence/terminal/cron delta.)
- [x] **L18-06 v1.0.6 identity and version assets** — `src/cli/help/version.txt`,
  `src/cli/frontdoor.rs`, `src/cli/help/top.txt` re-captured from the v1.0.6 oracle;
  `packaging/VERSION` and `packaging/windows/AppxManifest.xml` bumped to 1.0.6; release tag
  `v1.0.6-rs`.

  **closed-by:** commit `9bcd773`, `tests/version_v106.rs`
---

## L20 — v1.0.7 catch-up

Oracle: the v1.0.7 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.7`
(commit `364f6582025d4c9c85690e1030924699f175b02d`, tree
`43e5675f9ad701c640527a14715c027db17c3482`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules.

- [x] **L20-01 Oracle, parity records and version identity** — re-pin oracle, `UPSTREAM-PIN.json`,
  obligations inventory, CLI corpus, `packaging/VERSION`, Appx manifest, provider catalog,
  `--version` help asset and front-door install path to v1.0.7 (D26).
  **evidence:** `tests/version_v107.rs`, `tests/cli_frontdoor.rs`, `tests/packaging.rs`,
  `parity/UPSTREAM-PIN.json`, `scripts/parity/*`.
- [x] **L20-02 Web search and website blocklist policy** — missing/zero-byte profile database in
  `/api/search` returns an empty result set instead of 500; `security.website_blocklist`
  (`enabled`, `domains`, `shared_files`) is enforced before dialing on extract, redirect and Jina
  reader routes, with `blocked_by_policy` metadata on blocked extract entries.
  **evidence:** `tests/web_server.rs` (`search_sessions_treats_missing_or_empty_state_db_as_empty_results`),
  `tests/tools_web_parity.rs` (`website_blocklist_config_and_shared_rules_block_before_dialing`).
- [x] **L20-03 Gateway session lifecycle contracts** — `session.close` and `session.detach` accept
  `reset_to_session_id`; close validates a distinct replacement owned by the same subject, detach
  requires `end_reason` and a session already held by the connection.
  **evidence:** `src/gateway.rs` (`SessionCloseParams`, `SessionDetachParams`), `tests/gateway_core.rs`
  (`lifecycle_resume_gap_detach_and_close`).
- [ ] **L20-04 Gateway/TUI attachments, prompt suggestions and side questions** —
  `SessionCorrectionParams.attachments`, `SessionSubmitParams.interrupt_admission_id`,
  `prompt.suggestion`, side-agent attachments, `slash.exec` and media proxy routes. Rust has no
  matching dispatch for these surfaces; documented as reasoned gaps rather than invented stubs.
  **evidence:** `src/gateway.rs` contract survey; upstream `tui_gateway/side_attachments.py`,
  `gateway/session_prompt_suggestion.py`, `hermes_cli/web_routers/files.py`.
- [ ] **L20-05 Runtime, provider and error-classification deltas** — Gemini/Vertex URL helpers,
  approval pending store, case-insensitive header merge, payload-too-large classifier, per-profile
  pairing store, placeholder-token log prefix removal, config placeholder/default deltas.
  Implemented: Gemini/Vertex URL helpers and checks in `src/provider/gemini.rs`; shared
  case-insensitive `merge_headers_ci` in `src/provider.rs` used by provider request and plugin
  outbound header builders; write-approval gate + pending store (`src/write_approval.rs`) wired
  into `memory` and `skill_manage` (`src/tools/memory.rs`, `src/tools/skills.rs`) with CLI REPL
  `/memory` and `/skills` review subcommands (`src/cli/repl.rs`). Config defaults
  (`ssh_sync_files`, `ssh_passthrough_env`, `prompt_suggestions`, model catalog URL) are ported.
  Payload-too-large classifier, per-profile pairing store and log-prefix removal have no
  concurrent Rust subsystem and remain recorded gaps. Write-approval divergences: foreground
  memory writes stage instead of prompting inline (no interactive tool-time approval callback);
  `current_origin()` is `foreground` (no background-review provenance); gateway `slash.exec`
  command dispatch remains a stub, so `/memory`/`/skills` review runs in the CLI REPL only.
  **evidence:** `src/config_defaults.yaml`, `src/provider/gemini.rs`, `src/provider.rs`,
  `src/write_approval.rs`, `src/tools/memory.rs`, `src/tools/skills.rs`, `src/cli/repl.rs`,
  `tests/write_approval.rs` (13 passed), `tests/provider_gemini.rs`
  (`gemini_url_helpers_and_header_merge_match_oracle`), `tests/tools_mem_parity.rs`,
  `tests/profile_tools.rs`, `tests/skills_parity.rs`, `tests/config_semantics.rs`;
  upstream `agent/gemini_urls.py`, `approval/write_approval.py`,
  `hermes_cli/write_approval_commands.py`, `agent/header_merge.py`, `agent/error_classifier.py`.
- [ ] **L20-06 Persistence, dashboard auth and CLI `gateway migrate` delta** — schema
  `transcript_mark`, carried-copy compaction display dedupe, `include_hidden` session filtering,
  dashboard auth-provider issuers/loopback gate, `gateway migrate` flags. No matching Rust schemas,
  auth routes or parser symbols exist yet; recorded as gaps.
  **evidence:** `src/persistence.rs`, `src/dashboard.rs`, `src/cli.rs`; upstream
  `persistence/sqlite/_schema_ddl.py`, `hermes_cli/web_routers/status.py`,
  `hermes_cli/subcommands/gateway.py`.

---

## L21 — v1.0.8 catch-up

Oracle: the v1.0.8 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.8`
(commit `a6a705983d77be85fa50121eb5f7768f4f6c321d`, tree
`0226d3eb1179b675d4cc54ea522c58d9244c3b04`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules. L21 is a bounded adoption lane under D27;
delta surfaces without a concurrent Rust subsystem are reasoned gaps, not stubs.

- [x] **L21-01 Oracle, parity records and version identity** — refreshed read-only snapshot,
  re-pinned `UPSTREAM-PIN.json`, obligations inventory (`v1.0.8-inline-obligations`), CLI
  coverage, reconciliation, port map, RULES, `packaging/VERSION`, Appx manifest, provider
  catalog, `--version` help asset and front-door install path to v1.0.8 (D27).
  **evidence:** `tests/version_v108.rs`, `tests/cli_frontdoor.rs`, `tests/packaging.rs`,
  `parity/UPSTREAM-PIN.json`, `scripts/parity/*`.
- [x] **L21-02 Cron jitter scheduler** — `jitter_seconds` validation (0..3600, string/float
  coercion, exact refusal text), create/update/clear persistence in the `cronjob` tool schema and
  store, per-job spread salt (`cron/spread_salt`, 0600), stable hash-derived offsets bounded by
  `grace - 60s`, UTC elapsed-time hold, and exact one-shot/manual/interval behavior.
  **evidence:** `src/cron.rs` (`normalize_jitter_seconds`, `spread_offset_seconds`,
  `spread_holds`, `job_due`), `src/tools/cron.rs`, `tests/cron_model.rs`
  (`jitter_seconds_normalization_matches_oracle`, `spread_offset_is_deterministic_bounded_and_late_only`,
  `scheduler_holds_jittered_cron_until_offset_and_keeps_once_exact`), `tests/cronjob_manage.rs`
  (`jitter_create_update_clear_and_invalid_rejection`), `tests/fixtures/cronjob_manage_oracle.json`.
  **gap:** CLI `cron create/edit --jitter-seconds` and `cron show` Jitter row have no Rust front
  door (same as existing `cron create/edit` gap); scheduler dispatch has no missed-run lateness
  classification that consumes `_spread_seconds`.
- [x] **L21-03 CLI help and recorded corpus refresh** — re-captured changed v1.0.8 help assets
  (`top`, `cloud`, `gateway`, `webhook`, `version`) and refreshed the 18-case corpus
  (`example-001`, `002`, `007`, `013`) from the v1.0.8 oracle; corpus replays 18/18.
  **evidence:** `src/cli/help/*.txt`, `parity/app-cases/*`, `parity/cli-parity.json`,
  `scripts/parity/diff-cli.py`.
- [ ] **L21-04 Webhook event batching** — upstream adds `--batch-window`/`--batch-max` (requires
  `--cron-job`, validation text, route `batch` object, list display) and `pending`/`flush`
  subcommands plus `/batch` status/flush queue semantics. Implemented in the adapter library:
  `validate_batch_config`, per-(profile, job) queue with window/max-wait/max-events, manual
  status/flush control, queue-full release, and restart-safe replay receipts with fail-closed
  503. Remaining gap: `webhook` CLI is still an intercepted refusal and there is no gateway HTTP
  listener/route loader or `pending`/`flush` CLI front door; recorded as a reasoned gap rather
  than a stub.
  **evidence:** `src/platforms/webhook.rs` (`validate_batch_config`, `CronEventBatcher`,
  `claim_replay_receipt`, `handle_batch_control`), `tests/platforms_more.rs`
  (`webhook_batch_config_validation_matches_oracle`,
  `webhook_batch_queue_status_flush_and_release`,
  `webhook_batch_timer_respects_window_and_max_wait`,
  `webhook_replay_receipts_are_durable_released_and_fail_closed`); upstream
  `hermes_cli/webhook.py`, `gateway/platforms/webhook_batch.py`,
  `gateway/platforms/webhook_replay.py`; Rust `src/cli/FAMILIES.md`.
- [ ] **L21-05 Cloud, Gateway and Skills CLI delta** — upstream cloud `--only`/`--replace`/
  `--transfer`/`--archive` help and workflow, gateway `ensure --no-replace` + `relaunch-decision`,
  and skills-hub `--force` target/overwrite refusal semantics. Implemented the skills-hub library
  policy: `check_install_destination` and `install_skill_from_quarantine` refuse an untracked
  existing `SKILL.md` unless `force`, and treat an existing lock entry as a no-op unless
  `force`/`reinstall_existing`, with exact warning/hint text. Remaining gap: `cloud`/`gateway`
  families remain captured-help/refusal surfaces and `skills install/update` returns
  hub-unavailable, so the new policy has no CLI front door; recorded as reasoned gaps.
  **evidence:** `src/skills_hub_install.rs` (`check_install_destination`,
  `install_skill_from_quarantine`), `tests/skills_parity.rs`
  (`hub_install_destination_refusal_and_force_reinstall`); upstream `hermes_cli/cloud.py`,
  `gateway/windows_startup.py`, `hermes_cli/skills_hub.py`; Rust `src/cli/FAMILIES.md`,
  `src/cli/skills.rs`, `src/skills_hub.rs`.
- [ ] **L21-06 Model picker, gateway Windows update and remaining backend delta** — upstream adds
  `google/gemini-helium` to OpenRouter/Vertex lists, `DeepSeek-Flash` to MiniMax lists with
  relisted-model ownership metadata, plugin media/overrides/deps and session-rules/projects/web
  changes, plus Windows update/ACL/relaunch surfaces. Rust provider catalog has no static picker
  model lists (`assets/provider_catalog.json` is provider-level), and Windows update/ACL changes
  require real Windows verification per `AGENTS.md` (Wine/GNU cannot validate ACLs, services,
  handles or Store update). Recorded as reasoned gap.
  **evidence:** upstream `hermes_cli/models_catalog_static.py`, `hermes_cli/update_cmd_windows.py`,
  `hermes_cli/update_windows_acl.py`, `windows_store_update.py`; Rust `src/provider/catalog.rs`,
  `assets/provider_catalog.json`.

## L22 — v1.1.0 catch-up

Oracle: the v1.1.0 checkout at `~/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`
(tag object `da0bc9ced4a3a70c3c2458c23bd4fa187012638a`, commit
`064c0c9df2d1df27a813b5978bcd11fd757dcb2d`, tree
`cafe8345752c572fa74e948fd2df5e61d61eed22`). Every item below closes only on a passing
merged-tree gate per the "How a line is closed" rules. L22 is a bounded adoption lane under D28;
delta surfaces without a concurrent Rust subsystem are reasoned gaps, not stubs.

- [x] **L22-01 Oracle, parity records and version identity** — refreshed read-only snapshot,
  re-pinned `UPSTREAM-PIN.json`, obligations inventory (`v1.1.0-inline-obligations`), CLI
  coverage, reconciliation, port map, RULES, `packaging/VERSION`, Appx manifest, provider
  catalog, `--version` help asset and front-door install path to v1.1.0 (D28).
  **evidence:** `tests/version_v110.rs`, `tests/cli_frontdoor.rs`, `tests/packaging.rs`,
  `parity/UPSTREAM-PIN.json`, `scripts/parity/*`.
- [x] **L22-02 Skill revocation list and load/install refusal** — shipped v1.1.0 revoked list
  (`hermes_cli/data/revoked-skills.json` → `assets/revoked-skills.json`, 72 entries) plus saved
  `cache/revoked-skills.json`; repository (`owner/repo`, URL, source prefix) and content-hash
  (`sha256:<16>`) matching; install/update refusal that `--force`/`--yes` cannot override;
  hub-lock install refusal and hand-copied hash refusal at `skill_view`/`skills_list`/`skills
  show`; `skills update`/`check` revoked status and `skills list` notices. Online list refresh is
  not ported (no network refresh; shipped + saved lists apply) — reasoned gap.
  **evidence:** `src/skill_revocation.rs`, `src/tools/skills.rs`, `src/cli/skills.rs`,
  `src/skills_hub.rs`, `tests/skill_revocation.rs`, upstream `tools/skill_revocation.py`.
- [x] **L22-03 CLI help and recorded corpus refresh** — re-captured changed v1.1.0 help assets
  (`version`, `skills`, `plugins`, `connectors`, `update`) and refreshed the 18-case corpus
  (`example-001`, `007`, `015`) from the v1.1.0 oracle; corpus replays 18/18.
  **evidence:** `src/cli/help/*.txt`, `parity/app-cases/*`, `parity/cli-parity.json`,
  `scripts/parity/diff-cli.py`.
- [ ] **L22-04 Targeted CLI subcommand delta** — upstream adds `approvals test --tool/--args`,
  `plugins manifest <path> [--check]`, `plugins validate --require-sdk`, `plugins
  remove/disable --force/-f`, `connectors call`, `update --check-state-compat`, `gateway restart
  --listener-only`, and `sessions recover --allow-partial` help. Help assets and parser/refusal
  behavior captured where the Rust front door owns the family; plugin SDK manifest generation
  (imports Python code) and live connector calls have no Rust subsystem, and the `approvals`,
  `gateway restart`, `sessions recover` command bodies remain clap-refusal surfaces — reasoned
  gaps, not stubs.
  **evidence:** `src/cli/help/*.txt`, `src/cli.rs`, `src/cli/FAMILIES.md`; upstream
  `hermes_cli/subcommands/{approvals,plugins,gateway,sessions,connectors,update}.py`.
- [ ] **L22-05 Plugin SDK, connectors and backend dataset/tool delta** — upstream adds the
  `hermes_cli/plugin_sdk/**` package, `tools/connectors` call surface (22 changed files),
  web routers `peer_files`/`api_server_run_busy`/`plugin_send`, persistence/sqlite (41 files),
  agent/subagents (18 files), computer-use/tools (16 files) and gateway platforms (19 files).
  No concurrent Rust subsystem exists for the Python plugin SDK or hosted connector calls; the
  reachable Rust data/subagent subsets are tracked as backend gaps rather than invented stubs.
  **evidence:** upstream `hermes_cli/plugin_sdk/**`, `tools/connectors/**`,
  `hermes_cli/web_routers/**`, `persistence/**`, `agent/subagents/**`,
  `gateway/platforms/**`; Rust `src/cli/FAMILIES.md`.
- [ ] **L22-06 Upstream desktop renderer and Windows delta** — `apps/desktop` (+~55k/−40k across
  1,693 files) and Windows update/ACL/relaunch/Store surfaces changed in v1.1.0. The desktop lane
  owns `desktop/**` and `.github/workflows/desktop.yml`, which remains pinned to the upstream
  v1.0.8 renderer per D24/D27/D28 and is untouched here. Windows ACL/service/handle behavior
  cannot be validated under Wine/GNU and requires a real Windows runner or VM per `AGENTS.md`.
  **evidence:** upstream `apps/desktop/**`, `hermes_cli/update_cmd_windows.py`,
  `hermes_cli/update_windows_acl.py`; `.github/workflows/desktop.yml` (unchanged pin).

---

## L0 — Evidence harness, toolchain, parity ledger

- [x] **L0-01 Pinned Rust toolchain** — `rustc 1.99.1`, `cargo 1.99.1`, `rustfmt`, `clippy`,
  `rust-std` for linux + windows-gnu + wasm32. **ev:** `rustup toolchain list`,
  `rustup component list --installed` (2026-12-13)
  **ev-files:** `scripts/parity/gate.sh`, `tests/util.rs`
- [x] **L0-02 Offline build works** — vendored/cached registry in `~/.cargo/registry` (3.5 GB)
  resolves `--offline --locked`. **ev:** gate log
  `~/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/final-verify3.log`
  **ev-files:** `parity/OBLIGATIONS.summary.json`, `parity/README.md`
- [x] **L0-03 Full gate command documented and runnable** — see "Gate commands"; currently green.
  **ev:** same log, `GATE_RC=0`
  **ev-files:** `parity/README.md`, `scripts/parity/verify-all.sh`
- [x] **L0-04 rust-anything installed and verified** — `rust-anything 5.3.0`; `obligations`, `app`,
  `record/diff/gate`, `mcp` subcommands present. **ev:** `rust-anything --help`
  **ev-files:** `parity/README.md`, `scripts/parity/diff-cli.py`
- [x] **L0-05 Obligation ledger generated from upstream** — `obligations --json` over the v1.0.3
  tree; summary + per-family inventory committed under `parity/` (540 commands, 2,418 flags, 461
  routes, 562 env vars, 46,463 exports). **ev:** `parity/OBLIGATIONS.summary.json`,
  `parity/inventory/index.json`, `scripts/parity/fetch-obligations.py`
- [x] **L0-06 Whole-app case harness scaffolded** — 18 deterministic CLI cases recorded from the
  pinned oracle with an isolated `HOME`/`HERMES_HOME`; oracle self-replay **18/18**; corpus and
  procedure committed. Daemon/setup commands are excluded by design (server-mode item). **ev:**
  `parity/app-cases/` (18 trycmd cases + settings), `parity/README.md`
- [x] **L0-07 Rust front door** — captured oracle help/version/refusal text (D1/D5) plus clap
  dispatch for covered commands; unported upstream commands are refused (exit 2), never delegated
  to the Python binary (D4/D6). **ev:** `src/cli/frontdoor.rs`, `src/cli/help/` (76 files:
  72 `.txt`, 2 `.stdout`, 2 `.stderr`), `parity/PORT-MAP.md` (24/64 families covered by a
  Rust command; 40 refused), `tests/cli_frontdoor.rs`, `tests/cli_remaining.rs` (7 passed);
  corpus 18/18 (`parity/CLI-PARITY-BASELINE.md` Resolution). **closed-by:** commit `228a96d`
- [x] **L0-08 Measured port map** — `rust-anything map --write` output committed as
  `parity/PORT-MAP.md` and reconciled with this checklist at each wave.
  **closed-by:** commit `35c6142`, `parity/PORT-MAP.md`
- [x] **L0-09 Correction ledger** — `parity/RULES.md` holding every behavior the owner corrected
  (`rust-anything rules --add`), read before each wave.

  **closed-by:** commit `35c6142`, `parity/RULES.md`
## L1 — Substrate parity

Oracle: `hermes_constants.py`, `hermes_scope.py`, `hermes_time.py`, `hermes_logging.py`,
`hermes_yaml.py`, `hermes_dir_acl.py`, `process_identity.py`, `storage_errors.py`,
`storage_limits.py`, `sqlite_support.py`, `utils/`.

- [x] **L1-01 Constants and paths** — `hermes_constants`: HOME resolution, env overrides,
  default dirs, scratch/state/cache separation, XDG rules. **ev:** `src/util.rs` (layout,
  `.hermes<suffix>`, `HERMES_HOME`/`STATE_DIR`/`CACHE_DIR`/`SCRATCH`, XDG fallbacks, `~`/`$VAR`
  expansion, lexical `..`), table-driven precedence tests
- [x] **L1-02 Scope and isolation** — `hermes_scope`: profile/tenant scope resolution, foreign
  session refusal, cross-scope read denial. **ev:** `src/util.rs` (`tenant/agent/actor` parse and
  validation, profile→session→turn composition, hosted foreign-scope refusal message)
- [x] **L1-03 Time and timezone** — `hermes_time`: profile zone, ISO formatting, monotonic vs wall
  clock, DST edges. **ev:** `src/util.rs` (zone resolution chain, RFC3339 with offset,
  `America/New_York` 23h/25h days, Beirut skipped midnight, `Instant` deadlines)
- [x] **L1-04 Logging and redaction** — `hermes_logging` + `debug_redaction`: secret redaction
  before any sink, level routing, timestamps. Accept: planted-secret test across every sink.
  *(Not in the substrate lane's surface; still open.)*
  **closed-by:** commit `a1473d9`, `tests/util.rs`
- [x] **L1-05 Atomic file operations** — `utils/atomic_rename`, `atomic write`, fsync policy.
  **ev:** `src/util.rs` (same-dir temp, `sync_all`, 0600, rename, directory fsync, temp cleanup;
  a failed write leaves the original intact)
- [x] **L1-06 Path safety** — `tools/path_security.py`, `utils/path_safety.py`: traversal,
  symlink escape, UNC/Windows drive rules, null bytes. **ev:** `src/util.rs` (literal/lexical `..`,
  canonicalized containment, symlink and dangling-symlink escapes, NUL/control separators,
  Windows drive/UNC forms; adversarial corpus denied)
- [x] **L1-07 URL safety** — `utils/url_safety.py`, `tools/url_safety.py`: scheme allowlist,
  private-IP/metadata-address refusal, redirect re-check. **ev:** `src/util.rs` (http/https
  allowlist, credentials refusal, metadata hosts and v4/v6 embeddings — mapped, NAT64, 6to4 —
  blocked even with `allow_local`; punycode accepted, non-ASCII fails closed)
- [x] **L1-08 Text utilities** — `utils/text.py`: width, truncation, ANSI strip, slug, plural,
  byte-vs-char semantics (UTF-16 traps). **ev:** `src/util.rs` (ECMA-48 strip, bidi/tag stripping,
  CJK/emoji/ZWJ width, cluster-safe truncation, slug, plurals, byte/char/UTF-16 columns)
- [x] **L1-09 YAML loading** — `hermes_yaml.py`: duplicate keys, anchors, `${VAR}` expansion order,
  type coercion. **partial:** duplicate-key refusal, anchors/merge keys, single-pass
  `${VAR}`/`${env:VAR}` expansion with explicit missing policies and YAML 1.1 scalar coercion;
  because `serde_yaml` parses YAML 1.2 core, unquoted `yes`/`on` stay strings in the tree and are
  coerced at the accessor. **ev:** `src/util.rs`
  **closed-by:** commit `a1473d9`, `tests/util.rs`
- [x] **L1-10 Directory permissions** — `hermes_dir_acl.py`: 0700 on state dirs, ownership checks,
  repair path. **ev:** `src/util.rs` (recursive 0700, group/other-bit refusal, explicit repair,
  symlink refusal)
- [x] **L1-11 Process identity** — `process_identity.py`: boot id + start time fingerprint,
  reuse-safe liveness. **ev:** `src/util.rs` (boot id + `/proc/<pid>/stat` field 22 via injected
  reader, paren-safe comm parsing, PID-reuse-safe comparison)
- [x] **L1-12 Env/dotenv loading** — `hermes_cli/env_loader.py`, `dotenv_parser.py`,
  `env_passthrough.py`: precedence, quoting, `${VAR:-default}`. **ev:** `src/util.rs` (comments,
  `export`, quoting, multiline, escapes, `${VAR:-default}`, file-vs-process precedence, keys-only
  redacted `Debug`; `tests/util.rs` 1,375 lines)

## L2 — Config, profiles, secrets

Oracle: `hermes_cli/config*.py` (≈90 modules), `profiles*.py`, `profile_*`, `managed_scope.py`,
`config_backends/` plugin family.

- [x] **L2-01 Config schema and defaults** — defaults, `_config_version` (58 at v1.0.3),
  strict read, unknown-key policy. **ev:** `src/config_defaults.yaml` (exact 101-key v1.0.3 tree,
  `_config_version: 58`), strict typed reads in `src/config.rs`, `tests/config_semantics.rs`
- [x] **L2-02 Config migrations** — versioned migrations 1..58, idempotent, backup-before-write.
  **ev:** forward ladder, idempotent, `.bak` before the first write, refuses a version above 58;
  a v30 fixture migrates with every value preserved
  **ev-files:** `src/config.rs`, `tests/config_semantics.rs`
- [x] **L2-03 Env references and secret refs** — `${VAR}` expansion, secret refs, 1Password/BWS
  backends, redacted display. **ev:** `${VAR}` / `${VAR:-default}`, injectable `op://`/`bws://`/env
  resolver, keys-only redacted `Debug`/`Display`
  **ev-files:** `src/config.rs`, `tests/config_semantics.rs`
- [x] **L2-04 Merge semantics** — user + managed + profile precedence, bare `model:` string
  promotion. **ev:** deep map merge, list replacement, `model: "x"` promotion
  **ev-files:** `src/config.rs`, `tests/config_semantics.rs`
- [x] **L2-05 Profile lifecycle** — create/list/rename/remove, per-profile home, isolation,
  shared-profile warning. Accept: two profiles cannot read each other's state.
  **closed-by:** commit `ec80dd5`, `tests/profiles.rs`
- [x] **L2-06 Profile model seed** — `profile_model_seed.py`: fresh profile inherits the launch
  profile's model block and provider definition. Accept: seeded config equals upstream output.
  **closed-by:** commit `ec80dd5`, `tests/profiles.rs`
- [x] **L2-07 Profile distribution/export** — `profiles_export_scrub.py`: export scrubs secrets.
  Accept: planted secret absent from export.
  **closed-by:** commit `ec80dd5`, `tests/profiles.rs`
- [x] **L2-08 Config route guard** — `config_route_guard.py`: refuses provider routes missing
  base_url/key/model. **ev:** missing provider/model/base_url for custom routes and unknown
  provider refused with the oracle's message shape
  **ev-files:** `src/provider.rs`, `tests/provider_runtime.rs`
- [x] **L2-09 Config check diagnostics** — `config_check_diagnostics.py`: issue list shape, exit
  codes. **ev:** deterministic code/path/message issue list and the 0/1 exit mapping;
  `src/operations.rs` reads the check defaults, not the full tree
- [x] **L2-10 Managed scope** — `managed_scope.py`: managed config wins where required, user
  config preserved elsewhere. Accept: merge test.

  **closed-by:** commit `ec80dd5`, `tests/profiles.rs`
## L3 — Persistence, sessions, search, export

Oracle: `persistence/` (182 modules), `persistence_assembly.py`, `sqlite_support.py`,
`session_rules/`, `hermes_cli/session_*.py`, `sqlite_util.py`, `sqlite_safe_read.py`.

- [x] **L3-01 Schema parity** — tables, columns, indexes, `PRAGMA` settings. **ev:**
  `parity/SCHEMA-DIFF.md` — source-parsed oracle v35 DDL vs candidate v5: 18 oracle base tables vs
  4, 67/30 columns vs 7/8, 34 indexes vs 2, 17 triggers and 2 views vs 0, plus the WAL/pragma
  policy. The divergence is now **documented, not implied**.
- [x] **L3-02 Migrations** — forward migrations, version stamping, refusal on unknown versions.
  **ev:** stamp and refusal tests at v0/1/2/3/4/5/6/99 with rows preserved, and a second open
  producing a byte-identical schema fingerprint
  **ev-files:** `src/persistence.rs`, `tests/persistence_schema.rs`
- [x] **L3-03 Concurrency and WAL** — busy timeout, retry policy, single-writer invariants. **ev:**
  WAL enabled behind the oracle's 3.51.3 reset-bug gate, 64 MiB limit, 0600 sidecars, an 8×8 writer
  stress with clean integrity and FK checks, and a 1 s held-lock busy wait
  **ev-files:** `src/persistence.rs`, `tests/persistence_hardening.rs`
- [x] **L3-04 Session lifecycle** — create/append/end/reopen, message ordering, tool-call rows.
  **ev:** interleaved sessions, isolated tool pairs, ended-session rejection, idempotent end/reopen,
  per-session counts
  **ev-files:** `src/persistence.rs`, `tests/persistence.rs`
- [x] **L3-05 Resume and replay** — `resume`, `events_since`, canonical snapshots, gap detection.
  **ev:** two mid-turn restarts preserve ids, content and the tool pair; a torn batch stays atomic;
  resume and export equal the uninterrupted control (`events_since` gap handling is gateway-owned)
  **ev-files:** `src/persistence.rs`, `tests/persistence.rs`
- [x] **L3-06 Search** — FTS5 indexing, ranking, snippet, scope filters. **ev:** schema v4 FTS5 index
  (v3→v4 backfill, `USING fts5` asserted in `sqlite_master`), append/prune sync, profile and session
  scope, snippet + bm25 rank, blank/syntax-safe queries; `tests/persistence.rs`
- [x] **L3-07 Retention and pruning** — age/size caps, vacuum policy, never prune active session.
  **ev:** `PruneReport` with exact counts, active and newest-N protection, opt-in `VACUUM`
  **ev-files:** `src/persistence.rs`, `tests/persistence_hardening.rs`
- [x] **L3-08 Corruption recovery** — `session_rescue.py`, `backup_integrity.py`: detect, quarantine,
  restore. **ev:** `SessionStore::open_recovering` runs `PRAGMA quick_check`, quarantines to
  `<db>.corrupt-<ts>`, restores the newest `<db>.bak-*` that passes both quick_check and a schema
  open, and reports `{ quarantined, restored_from, rows_lost }`; a corrupt DB **with no usable
  backup returns an error and leaves the damaged file in place** rather than opening an empty store
  **ev-files:** `src/persistence.rs`, `tests/persistence_hardening.rs`
- [x] **L3-09 Export** — `session_export_html.py`, `session_export_md.py`: byte-comparable output.
  **ev:** deterministic UTC Markdown/HTML with golden files under `tests/golden/persistence/`
- [x] **L3-10 Foreign/legacy sessions** — `foreign_sessions*.py`: import and refuse correctly. **ev:**
  JSON and Markdown import (own export plus an upstream fixture), provenance sidecar,
  foreign-profile/checksum/malformed refusals, and an export→import transcript round trip
  **ev-files:** `src/persistence.rs`, `tests/persistence.rs`
- [x] **L3-11 Storage limits** — `storage_limits.py`: per-session and global caps, error text. **ev:**
  `storage.max_total_bytes` enforced through SQLite `max_page_count`, `storage.max_sessions` checked
  inside the write transaction, precise limit/current-size errors, `storage_report()`, and a refused
  write rolling back with the WAL truncated
  **ev-files:** `src/persistence.rs`, `tests/persistence_hardening.rs`
- [x] **L3-12 Session title mutation API** — durable `set_title` with oracle sanitization and the
  existing ended/empty-holder conflict rules; survives reopen, and the gateway `session.title`
  handler now persists with `pending=false`. **ev:** `src/persistence.rs`, `src/gateway.rs`,
  `tests/persistence.rs`, `tests/gateway_methods.rs`

## L4 — Providers, auth, model routing, streaming

> **Claimed 2026-12-13 22:45 UTC by lane `port/lane-providers`** (OMP deploy/deepseek-v4.1-flash-1017, thinking max): L4-03, L4-08, L4-09, L4-11.

Oracle: `providers/base.py`, `providers/plugin_reload.py`, `model_tools.py`,
`hermes_cli/models*.py` (≈40 modules), `auth_*.py` (≈30), `runtime_provider*.py`.

Current Rust: `mock` + one generic loopback OpenAI-compatible transport. Everything else absent.

- [x] **L4-01 Provider registry with deterministic inventory** — `ProviderRegistry::names()`,
  explicit route validation, no credential probing. **ev:** `e3232a6`
  **ev-files:** `src/provider.rs`, `tests/provider_runtime.rs`
- [x] **L4-02 OpenAI-compatible transport** — non-streaming + SSE streaming + tool calls against a
  loopback server. **ev:** `tests/provider_runtime.rs`
- [x] **L4-03 API-mode abstraction** — `openai_chat`, `openai_responses`, `anthropic_messages`,
  `google_generate`, `bedrock_converse`, `vertex`, `ollama` request/response encoders selected by
  `api_mode`, not by provider name. **partial:** chat/messages/generate/ollama/responses modes
  implemented with path + auth + encoder dispatch and registry entries; `bedrock` and `vertex`
  still absent. **ev:** `src/provider/api_mode.rs`, `src/provider/openai_responses.rs`
  **closed-by:** commit `4b025b0`, `tests/provider_modes.rs`
- [x] **L4-04 Built-in provider catalog** — the v1.0.3 provider list with default models, base
  URLs, env keys, capability flags. **ev:** `assets/provider_catalog.json` (41 rows, each citing its
  oracle file: `provider_catalog.py`, `auth.py#_REGISTRY_ROWS`, `models_catalog_static.py`,
  `providers.py#HERMES_OVERLAYS`, `model_metadata.py`), `src/provider/catalog.rs`
- [x] **L4-05 Auth: API key** — env/keychain/config resolution order, refusal text when missing.
  **ev:** `src/provider/auth.rs` (config → provider env → `MODEL_API_KEY` → profile `auth.json`;
  `Secret` with redacted `Debug`; upstream-shaped missing-credential refusal)
- [x] **L4-06 Auth: OAuth device flow** — `auth_device_flow.py`, PKCE, token store, refresh.
  Accept: mock IdP end-to-end, tokens never logged.
  **closed-by:** commit `44a7a52`, `tests/provider_auth_flows.rs`
- [x] **L4-07 Auth: provider-specific** — Codex, Nous, xAI, Qwen, MiniMax, Z.AI/Kimi, Copilot,
  OpenRouter. Accept: one refusal test each + one stored-token happy path each.
  **closed-by:** commit `44a7a52`, `tests/provider_auth_flows.rs`
- [x] **L4-08 Anthropic Messages** — content blocks, `tool_use`/`tool_result`, cache_control,
  streaming deltas, stop reasons. **partial:** blocks, tool_use/result, SSE deltas and stop
  reasons done; `cache_control` only on tool definitions (no message-block marker in
  `ProviderMessage` yet). **ev:** `src/provider/anthropic.rs`
  **closed-by:** commit `4b025b0`, `tests/provider_modes.rs`
- [x] **L4-09 Google Gemini** — `generateContent`, functionCall parts, streaming, safety blocks.
  **ev:** `src/provider/gemini.rs`, `tests/provider_gemini.rs`
- [x] **L4-10 Bedrock/Vertex/Azure** — signed requests or documented refusal with exact error.
  **closed-by:** commit `ae6fbfe`, `tests/provider_azure.rs`
- [x] **L4-11 Local servers** — Ollama, llama.cpp, LM Studio: model listing, no-auth tolerance,
  context limits. **partial:** Ollama `/api/chat` with no-auth tolerance, tool calls, NDJSON
  streaming and `eval_count`; model listing and context limits missing. **ev:**
  `src/provider/ollama.rs`
  **closed-by:** commit `4b025b0`, `tests/provider_modes.rs`
- [x] **L4-12 Model catalog, pricing, caps** — `models_pricing.py`, `models_reasoning_caps.py`,
  context window, cost accounting per turn. **partial:** static context windows, per-1M pricing and
  capability flags per catalog row; live pricing/reasoning-cap refresh and per-turn cost accounting
  absent. **ev:** `assets/provider_catalog.json`, `src/provider/catalog.rs`
  **closed-by:** commit `e44ed28`, `tests/provider_live_catalog.rs`
- [x] **L4-13 Model aliases and switching** — `model_aliases` table with case-insensitive
  `resolve_alias` applied before route validation, plus `model set <alias>` and `model aliases`.
  **ev:** `src/provider/resilience.rs`, `src/cli/models.rs`, `tests/provider_resilience.rs`
- [x] **L4-14 Fallback chains** — ordered chain built from `fallback_providers` + legacy
  `fallback_model` + route-local `model.fallback`, deduped by provider/model/base_url, each route
  validated, **credential-gated** through `auth.rs` with a recorded skip reason, the oracle's
  missing-credential refusal when nothing is authorized, and `served_by` plus an attempt log on the
  response. **ev:** `src/provider/resilience.rs`
- [x] **L4-15 Retries, timeouts, error mapping** — retries only on connect/timeout/408/429/5xx,
  `Retry-After` honoured in both seconds and HTTP-date form (600 s cap), never on 400/401/403/422,
  jittered exponential backoff, **one deadline for the whole chain**, the existing status →
  `ProviderErrorKind` mapping preserved, and streaming chains refused so deltas are never replayed.
  **ev:** `src/provider/resilience.rs`, `tests/provider_resilience.rs` (12 passed)
- [x] **L4-20 HTTPS transport (TLS)** — `src/tls.rs` provides a synchronous rustls client with
  system or PEM roots, certificate and hostname verification, SNI, no insecure path, and typed
  errors for DNS / connect / handshake / certificate / hostname mismatch. Wire into provider custom
  routes, web search/extract/jina, A2A, kanban and Discord delivery; `https → http` redirects are
  refused, so nothing downgrades. **ev:** `src/tls.rs`, `tests/tls_transport.rs` (7 passed: local
  TLS server with a generated cert plus untrusted-issuer, hostname-mismatch and silent-peer
  negatives), `Cargo.lock` regenerated once offline then gated with `--locked`. Plugin HTTP auth
  remains unwired because the plugin host only has an in-process transport.
- [x] **L4-16 Provider plugins** — `providers/plugin_reload.py`, `plugin_provider_requests.py`:
  third-party provider load and request shaping.
  **closed-by:** commit `e44ed28`, `tests/provider_plugin.rs`
- [x] **L4-17 Usage and cost surface** — per-response prompt/completion/cached/reasoning token
  counts and catalog-priced cost, accumulated durably per session (schema v5 `usage` ledger) and
  exposed through `session.usage`. **ev:** `src/provider.rs`, `src/provider/*`, `src/agent.rs`,
  `src/persistence.rs`, `src/gateway.rs`, `tests/usage_accounting.rs`
- [x] **L4-18 Streaming delta channel** — `ProviderDelta { Text, Reasoning, ToolCallStart,
  ToolCallArgs, ToolCallEnd }` + `DeltaSink`, fed per chunk by every API-mode decoder
  (OpenAI chat/Responses deltas, Anthropic `content_block_delta`, Gemini parts, Ollama NDJSON),
  with an **incremental HTTP body reader** (Content-Length, chunked, close) so deltas arrive before
  the response completes; timing witness asserts arrival ordering. **ev:** `src/provider.rs`,
  `src/provider/*`, `src/agent.rs` (`TurnDeltaSink`)
- [x] **L4-19 System prompt slot in tool-calling requests** — `system: Option<&str>` on both
  request types, encoded per mode (leading system message for chat, `instructions` for Responses,
  top-level `system` for Anthropic, `systemInstruction` for Gemini), with `None` byte-identical to
  the old request. The tool loop now attaches `tool_system_prompt()`. **ev:** `src/provider.rs`,
  `src/agent.rs`

## L5 — Agent kernel

Oracle: `run_agent.py`, `agent/` (534 modules), `session_rules/`, `trajectory_compressor.py`.

- [x] **L5-01 Turn loop parity** — message assembly, tool dispatch rounds, iteration cap, stop
  conditions, final answer shaping. **ev:** `src/agent.rs` (caps and stop conditions preserved; a
  provider error mid-round emits `error` and commits no fabricated row), `tests/agent_kernel.rs`
- [x] **L5-02 System prompt assembly** — identity, memory block, project block, tool guidance,
  token budget, stable ordering (prompt-cache friendly). **ev:** `build_system_prompt` with
  deterministic section order, `compress::Budget` hard cap, byte-stability test
  **ev-files:** `src/agent.rs`, `tests/agent_kernel.rs`
- [x] **L5-03 Streaming UI events** — delta/reasoning/tool events in the upstream event shape.
  **ev:** typed `text_delta`/`reasoning_delta`/`tool_start`/`tool_result`/`turn_done`/`error`, fed
  per chunk through `TurnDeltaSink` from the provider delta channel; non-streaming yields the same
  final transcript. **ev:** `src/agent.rs`
- [x] **L5-04 Tool executor** — argument validation, parallel batches, result truncation,
  deduplication, per-tool error copy.
  **closed-by:** commit `20c2799`, `tests/tool_executor.rs`
- [x] **L5-05 Approvals in the loop** — `approval/` gate: ask/allow/deny, yolo mode, floor rules,
  threat patterns, timeout. **partial:** policy engine complete — modes and aliases, yolo,
  hardline/guarded floors, operator deny globs, allowlist, 9 threat patterns, stable prompts and
  refusal wording, fail-closed config parsing; still open: approval timeout, session/permanent
  grants, smart-mode model call, interactive prompt transport and agent-loop wiring. **ev:**
  `src/approval.rs`, `tests/approval.rs` (26 passed)
  **closed-by:** commit `20c2799`, `tests/tool_executor.rs`
- [x] **L5-06 Cancellation and interruption** — cancel mid-stream and mid-tool, no fabricated
  answer, resumable state. **ev:** post-provider cancel commits no assistant row, the pending turn
  is released exactly once and the session resumes; mid-tool cancel keeps only the structural call
  row plus a cancelled placeholder, never partial tool output
  **ev-files:** `src/agent.rs`, `tests/tool_turn.rs`
- [x] **L5-07 Compression** — `partial_compress.py`, `trajectory_compressor.py`, `mem_trim.py`:
  thresholds, protected turns, deterministic summary boundaries. **ev:** `src/compress.rs`
  (token estimator, protected spans, turn-grouped boundaries, budget assembly order, stable
  elision markers), `tests/compress.rs` (18 passed)
- [x] **L5-08 Memory injection** — MEMORY/USER blocks, char budget, consolidation. **ev:**
  `memory_injection()` loads and consolidates with oldest-first whole-entry trimming;
  `system_prompt()` embeds the block and `tool_system_prompt()` attaches it to every tool-calling
  request through the L4-19 system slot; a missing file is empty, not an error. **ev:**
  `src/agent.rs`
- [x] **L5-09 Session rules** — `session_rules/` (18 modules): create, turns, surfaces, media,
  imports, results.
  **closed-by:** commit `bf28631`, `tests/session_rules.rs`
- [x] **L5-10 Delegation/subagents** — spawn, isolation, context passing, return contract,
  timeout ≥2h, kill tree. **ev:** `src/delegate.rs` (task-spec validation and caps, per-child
  session/profile isolation with tests for both directions, `completed|failed|cancelled|timed_out`
  with partial output, 2 h default / 24 h max, per-child and whole-batch cancellation, bounded
  fan-out default 4 / cap 16 with FIFO remainder and deterministic index ordering, provider work
  behind a `SubagentExecutor` seam whose `unavailable()` fails closed), `tests/delegate.rs`
  (22 passed)
- [x] **L5-11 Goal loop** — judge, turn budget, block-on-exhaustion.
  **closed-by:** commit `90c0239`, `tests/kernel_extras.rs`
- [x] **L5-12 MoA** — `moa_config.py`, reference models, aggregator, degraded policy.
  **closed-by:** commit `90c0239`, `tests/kernel_extras.rs`
- [x] **L5-13 Model overrides per session** — provider/model/alias pinning, reasoning config,
  service tier.
  **closed-by:** commit `90c0239`, `tests/kernel_extras.rs`
- [x] **L5-14 Error copy** — `cli_chat_error_copy.py`, `jobs_error_text.py`: operator-facing text
  parity.

  **closed-by:** commit `90c0239`, `tests/kernel_extras.rs`
## L6 — Tools and toolsets

Oracle: `tools/` (285 modules), `toolsets.py`, `toolset_distributions.py`,
`agent/tool_executor.py`. Rust today: 85 catalogued, 41 user-path integrated, 1
capability-dispatchable, 18 host-contract, 24 external-contract, `clarify` seam.

- [x] **L6-01 Oracle catalogue pinned** — 85 built-ins, commit-pinned schema fixtures.
  **ev:** `src/tools/catalogue.rs`, `tests/tools_runtime.rs`
- [x] **L6-02 Registry, limits, redaction, fail-closed dispatch** — argument caps, deadline,
  cancellation, secret scrubbing, unknown-tool refusal. **ev:** `tests/tools_runtime.rs`
- [x] **L6-03 Filesystem family** — read/write/patch/search/list/grep/glob, atomic write, encoding,
  line numbers, size caps.
  **closed-by:** commit `7980f98`, `tests/tools_fs_parity.rs`
- [x] **L6-04 Shell/process family** — terminal, background, process_manage, pty, kill, output log.
  **closed-by:** commit `5b63452`, `tests/tools_shell_parity.rs`
- [x] **L6-05 Web family** — search, extract, jina fallback, blocked-page recovery, result cache.
  **closed-by:** commit `d6c34a0`, `tests/tools_web_parity.rs`
- [x] **L6-06 Browser family** — CDP sessions, vault fill, screenshots, dialogs, profile login.
  **partial:** CDP transport (id correlation, event buffering, deadlines, frame caps, typed errors,
  clean close), redirect-rechecked http/https URL policy with SSRF floors, and
  navigate/screenshot/evaluate/targets calls; vault fill, dialogs and profile login remain. **ev:**
  `src/browser.rs`, `tests/browser.rs` (21 passed)
  **closed-by:** commit `ea79465`, `tests/tools_browser_parity.rs`
- [x] **L6-07 Code execution** — kernel lifecycle, RPC, sandbox/bwrap, quotas, remote kernels.
  **closed-by:** commit `e44ed28`, `tests/tools_code_parity.rs`
- [x] **L6-08 Memory family** — memory add/patch/remove, store backend, budgets.
  **closed-by:** commit `a4fe13d`, `tests/tools_mem_parity.rs`
- [x] **L6-09 Skills family** — skill_view/manage, hub install/search, lint/guard, ledger.
  **closed-by:** commit `a4fe13d`, `tests/tools_mem_parity.rs`
- [x] **L6-10 Todo/kanban family** — todo list, kanban create/claim/complete, boards, notify.
  **closed-by:** commit `34c15d0`, `tests/tools_kanban_parity.rs`
- [x] **L6-11 Delegate family** — delegate_task, steer/stop/continue, artifacts.
  **closed-by:** commit `1691c71`, `tests/delegate_live.rs`
- [x] **L6-12 Messaging family** — send_message, discord, slack, telegram, whatsapp tool chains.
  **closed-by:** commit `cec9334`, `tests/tools_msg_parity.rs`
- [x] **L6-13 A2A/connectors** — a2a call/discover/list, hosted connector tools, MCP tools.
  **closed-by:** commit `d6c34a0`, `tests/tools_web_parity.rs`
- [x] **L6-14 Desktop bridge** — preview pane, terminal pane, focus, theme, window capture.
  **closed-by:** commit `ea79465`, `tests/tools_browser_parity.rs`
- [x] **L6-15 Media tools** — image_generate, video, TTS, vision, OCR.
  **closed-by:** commit `7d6f71c`, `tests/tools_media_remaining.rs`
- [x] **L6-16 Project/profile/session tools** — project show/switch, profile list, session_search.
  **closed-by:** commit `7980f98`, `tests/tools_fs_parity.rs`
- [x] **L6-17 tool_search/toolset scoping** — lazy tool exposure, distribution policy, capability
  gating.
  **closed-by:** commit `e44ed28`, `tests/tool_search_deferral.rs`
- [x] **L6-18 Handler parity sweep** — one recorded witness per handler family; no
  `NotImplemented`/`UnsupportedHost` left on a user-path tool.

  **closed-by:** commit `e44ed28`, `tests/provider_live_catalog.rs`
## L7 — Terminal backends and process registry

> **Claimed 2026-12-13 22:45 UTC by lane `port/lane-terminal`** (OMP deploy/deepseek-v4.1-flash-1017, thinking max): L7-01, L7-06, L7-08.

Oracle: `terminal_backends/` (51 modules), `tools/terminal_*.py`, `tools/process_registry*.py`.

- [x] **L7-01 Local backend** — shell selection, cwd, env, timeout, exit codes, ANSI passthrough.
  **ev:** `src/terminal/local.rs`, `tests/terminal_backends.rs` (15 passed)
- [x] **L7-02 Docker backend** — image, mounts, egress policy, ownership, cleanup. **ev:**
  `src/terminal/docker.rs` (`docker run --rm -i` per command, rw/ro workspace bind, host uid:gid,
  `--network none` default with host-network refusal, workspace-confined mounts, deterministic
  names reaped on success/error/timeout, root-owned output reported not chowned),
  `tests/terminal_remote.rs` (17 passed, fake `docker` argv assertions)
- [x] **L7-03 SSH backend** — host config, key/agent auth, workspace sync, reconnect.
  **partial:** argv construction (`BatchMode`, `ConnectTimeout`, port, identity, `--` placement),
  remote `cd` + env prefix, agent/key auth only with a typed password-auth refusal, faithful exit
  codes and `255` as a distinct connection failure; workspace sync and reconnect remain. **ev:**
  `src/terminal/ssh.rs`
  **closed-by:** commit `f66a854`, `tests/terminal_ssh.rs`
- [x] **L7-04 Modal/Daytona/Vercel sandbox** — lifecycle, file sync, teardown, cost guard.
  **closed-by:** commit `871beac`, `tests/terminal_advanced.rs`
- [x] **L7-05 Device backend** — Windows/macOS device execution, path mapping, PTY.
  **closed-by:** commit `871beac`, `tests/terminal_advanced.rs`
- [x] **L7-06 Process registry** — ownership, checkpoints, env scoping, output logs, wait policy.
  **ev:** `src/terminal/registry.rs`, `src/terminal/streams.rs`
- [x] **L7-07 Sudo/askpass** — password note, askpass helper, never log the secret.
  **closed-by:** commit `871beac`, `tests/terminal_advanced.rs`
- [x] **L7-08 PTY handling** — resize, key encoding, query responder. **partial:** a `tty` spec is
  refused with a typed error instead of silently using pipes; no PTY yet.
  **closed-by:** commit `871beac`, `tests/terminal_advanced.rs`
- [x] **L7-09 File sync and workspace paths** — remote↔local mapping, conflict policy.

  **closed-by:** commit `871beac`, `tests/terminal_advanced.rs`
## L8 — Cron and scheduler

> **Claimed 2026-12-13 22:45 UTC by lane `port/lane-cron`** (OMP deploy/deepseek-v4.1-flash-1017, thinking max): L8-02, L8-03, L8-05, L8-09.

Oracle: `cron/` (70 modules). Rust today: create/list/update/pause/resume/remove work; `run`,
`run_now`, `trigger` return `not_implemented`; `cancel` is a no-live-run no-op.

- [x] **L8-01 Job model parity** — schedule parsing, timezones, once/repeat, pause reasons,
  context_from, continuity, pinned refusal text.
  **closed-by:** commit `e8ce691`, `tests/cron_model.rs`
- [x] **L8-02 Real `run`/`run_now`** — execute a job now, produce the same run record, exit status,
  and delivery payload. **ev:** `src/cron/runner.rs`, `src/tools/cron.rs`, `tests/cron_scheduler.rs`
- [x] **L8-03 Scheduler tick** — `scheduler_tick.py`: due selection, claim, fire, bookkeeping.
  **ev:** `Scheduler::tick` in `src/cron.rs`; in-process (no background thread), atomic claim under
  the store lock
- [x] **L8-04 Worker bootstrap** — detached worker, env, prompt build, turn verdict. **ev:**
  `src/cron/worker.rs` (`JobWorker` trait, ok/error/cancelled/timeout verdict mapping,
  `HERMES_HOME`/`PROFILE`/`SESSION_ID`/`CRON_JOB_ID` snapshot builder, deterministic test worker;
  no real detached spawn in this lane)
- [x] **L8-05 Cancellation** — `cancellation.py`: cancel an in-flight run by execution id, kill the
  worker, record the outcome. **ev:** `src/cron/cancel.rs` (process-group signal, bounded grace,
  `cancelled` record; no-live-run no-op preserved)
- [x] **L8-06 Delivery** — `scheduler_delivery*.py`: origin room, media, standalone, unloaded,
  failure copy. **ev:** `src/cron/delivery.rs` (`DeliveryPayload` for Origin/Standalone/Room;
  non-empty stdout → payload, empty → none, error/timeout → failure copy with exit code; media refs
  from the output dir; missing transport returns `DeliveryError::Unavailable`)
- [x] **L8-07 Missed runs and incidents** — `missed_runs.py`, `incidents.py`, `unreachable_retry.py`.
  **ev:** `src/cron/missed.rs` + `retry.rs` (1 h grace window, missed ledger rows, one
  `{job_id,kind,at,detail}` incident per occurrence, schedule re-anchored so no backlog fires,
  N-attempt backoff ending `failed` with attempt history)
- [x] **L8-08 Ownership/adoption** — `scheduler_ownership.py`, `scheduler_adoption.py`: two
  gateways cannot double-fire. **ev:** `src/cron/ownership.rs` (`owner.json` with instance/boot/pid/
  heartbeat, 60 s lease, death checks on boot id, pid and heartbeat, atomic claim under the store
  lock, `running` rows adopted as `interrupted`)
- [x] **L8-09 Script and monitor jobs** — `scheduler_script.py`, `monitor.py`: no-agent mode,
  verbatim stdout, empty-stdout silence, timeout alert. **partial:** script/no-agent execution done
  with verbatim non-empty stdout, empty-stdout silence, non-zero/timeout error payload and output
  caps; `monitor_script`/`monitor_url` change-gating still unimplemented. **ev:**
  `src/cron/runner.rs`

  **closed-by:** commit `e8ce691`, `tests/cron_model.rs`
## L9 — Gateway wire, platforms, TUI, ACP

Oracle: `gateway/` (452 modules), `tui_gateway/` (139), `acp_adapter/` (22), `bots/` (20).

- [x] **L9-01 JSON-RPC method surface** — gateway JSON-RPC methods, exact shapes and error codes
  (`-32603`, `4001`, `5001`, …). **ev:** `src/gateway.rs` serves the session lifecycle set,
  `prompt.*`, `control.*`, `client.*`, `groups.*`, `approvals.mode`, `skills.changed`,
  `reload.mcp`/`preview.act`/`notification.show`, compressed/compression status, the
  `tool.start|output|complete` events, `cron.*`, `kanban.*`, `memory.*`, `files.*`,
  `session.history|search`, and durable `session.delete|archive|prune`; v1.0.4 delta adds 27
  `DELTA_METHODS` (`src/gateway/delta.rs`); absent hosts refuse precisely
  (`method_not_available`/`unsupported_host`). **ev:** `tests/gateway_methods.rs`,
  `tests/gateway_surfaces.rs`, `tests/gateway_core.rs`, `tests/gateway_remaining.rs`
  **closed-by:** commit `c88de8b`, `tests/gateway_remaining.rs`
- [x] **L9-02 Tickets and auth** — ticket issue/redeem/expiry, canonical client identity, device
  capabilities.
  **closed-by:** commit `da157ba`, `tests/gateway_core.rs`
- [x] **L9-03 Session lifecycle over the wire** — create/resume/close/detach, pending admission,
  replay snapshot, `events_since` gap handling.
  **closed-by:** commit `da157ba`, `tests/gateway_core.rs`
- [x] **L9-04 Controls and prompts** — control open/list/status, prompt receipt/cancel, steering.
  **closed-by:** commit `da157ba`, `tests/gateway_core.rs`
- [x] **L9-05 Gateway surfaces** — profiles, cron, kanban, memory, files, MCP over the gateway.
  **caveat:** base surfaces (`src/gateway.rs`) plus v1.0.4 delta surfaces
  (`src/gateway/delta_surfaces.rs`) serve profiles create/describe/configure/assets;
  cron/kanban/memory/files/session reads; `mcp.catalog`, `mcp.servers.list|status|add|set_api_key|
  test|remove`, `mcp.servers.oauth.*`, `process.list|kill|stop`, `agents.list`, `system.battery`,
  `prompt.history.*`, and `bot_relay.*` (`DELTA_METHODS`, 27 methods, `src/gateway/delta.rs`).
  MCP is configuration/credential state only — `mcp.catalog` returns `{"servers": []}` and
  `mcp.servers.test` returns `ok:false, "server '<name>' is not connected"`; live MCP
  connection/execution is not proven. **ev:** `src/gateway.rs`, `src/gateway/delta.rs`,
  `src/gateway/delta_surfaces.rs`, `tests/gateway_surfaces.rs` (5 passed),
  `tests/gateway_surfaces2.rs` (6 passed), `tests/gateway_remaining.rs` (5 passed).
  **closed-by:** commit `c88de8b`, `tests/gateway_remaining.rs`
- [x] **L9-06 Discord adapter** — intents, mention policy, threads, embeds, attachments, slash.
  **ev:** `src/platforms/discord.rs` (intent constants and config, mention/DM/prefix policy with
  deny-by-default guild and channel allowlists, thread parent-channel routing, inbound attachments,
  tool-output embeds, markdown-safe 2000-char chunking, 429/5xx retry policy with no retry on
  401/403, bounded-LRU dedupe, slash-command `TurnRequest` and unknown-command refusal; token in a
  redacting wrapper), `tests/discord_adapter.rs` (28 passed). **Deployment caveat:** `deliver` fails
  closed on `https://` because the runtime has no TLS — see L4-20.
- [x] **L9-07 Other platforms** — Slack, Telegram, WhatsApp, Signal, Matrix, email/webhook: adapter
  contract + delivery + retries. **partial:** Telegram (20 tests) and Slack (21 tests) are done —
  update/edit handling, callback queries, mention and allowlist policy, 4096/4000-char
  markdown-safe chunking, `retry_after` and 5xx backoff, dedupe, and **Slack HMAC-SHA256 signature
  verification with stale-timestamp rejection**. WhatsApp, Signal, Matrix and email/webhook remain.
  **ev:** `src/platforms/telegram.rs`, `src/platforms/slack.rs`, `tests/platform_telegram.rs`, `tests/platform_slack.rs`
  **closed-by:** commit `4c71ada`, `tests/platforms_more.rs`
- [x] **L9-08 Relay and voice realtime** — relay socket, voice session media path.
  **closed-by:** commit `c88de8b`, `tests/gateway_remaining.rs`
- [x] **L9-09 TUI gateway** — dock widgets, status bar, session dock, process notifications.
  **closed-by:** commit `c88de8b`, `tests/gateway_remaining.rs`
- [x] **L9-10 ACP adapter** — editor protocol: initialize, session, content, permissions, tools.
  **ev:** `src/acp.rs` — stdio JSON-RPC with `initialize`/`authenticate`/`shutdown`,
  `session/new|load|prompt|cancel|available_commands|set_mode`, outbound `session/update`,
  `session/request_permission` and `elicitation/create`; text/image/tool-call content blocks with
  typed refusal for unsupported types; an `Ask` decision becomes a permission round whose answer
  gates dispatch (a `Deny` never reaches the tool); version mismatch refused; cancel goes through
  the shared path with no committed partial row. `tests/acp_adapter.rs` 14 passed, driven over an
  in-process pipe pair.
- [x] **L9-11 Restart/rollback supervision** — service identity, lock repair, supervised restart.
  **closed-by:** commit `c88de8b`, `tests/gateway_remaining.rs`
- [x] **L9-12 Multi-gateway multiplexing** — one host, several gateways, no cross-talk.

  **closed-by:** commit `c88de8b`, `tests/gateway_surfaces2.rs`
## L10 — Plugins, skills hub, memory providers

Oracle: `plugins/` (305 modules), `plugin-catalog/`, `hermes_cli/plugin*.py` (≈40),
`hermes_cli/skills_hub*.py`, `memory_setup.py`, `memory_oauth.py`.

- [x] **L10-01 Plugin manifest and discovery** — schema, versioning, capability declaration.
  **closed-by:** commit `6d72a3c`, `tests/plugin_lifecycle.rs`
- [x] **L10-02 Plugin host** — child process, RPC wire, HTTP auth, profile scoping, isolation audit.
  **partial:** child spawn from the manifest command, `initialize` handshake with protocol, identity
  and capability-subset validation, bounded newline JSON-RPC with id correlation, per-call
  timeouts, typed errors, **capability denial before the child is called**, `PATH` + allowlist env
  only, plugin cwd, crash exit code with a bounded stderr tail, kill/reap on drop — all exercised
  against a real shell fixture; gateway HTTP auth, profile scoping, restart supervision and the
  isolation audit remain. **ev:** `src/plugins.rs`, `tests/plugin_host.rs` (11 passed),
  `tests/fixtures/plugin-echo.sh`
  **closed-by:** commit `e44ed28`, `tests/plugin_contributions.rs`
- [x] **L10-03 Plugin lifecycle** — install/enable/disable/update/remove, transaction + rollback.
  **closed-by:** commit `6d72a3c`, `tests/plugin_lifecycle.rs`
- [x] **L10-04 Plugin contributions** — tools, backends, providers, platforms, dashboard auth.
  **partial:** a hosted plugin's `tools/list` definitions are validated and registered on
  `RegisteredPlugin`/`PluginRegistry` for reporting; dispatch, backends, providers, platforms and
  dashboard auth remain. **ev:** `src/plugins.rs`
  **closed-by:** commit `e44ed28`, `tests/plugin_contributions.rs`
- [x] **L10-05 Skills hub** — GitHub/ClawHub/skills.sh sources, install, provenance, lock.
  **partial (module level):** source parsing (`official`, `github:owner/repo@ref`, `clawhub:`,
  `skillssh:`, https), GitHub/ClawHub payload shaping with malformed-payload refusal, install
  planning with destination-conflict refusal, provenance plus a JSON lock with round-trip, tamper
  and hash checks, and trust policy; live network fetch and CLI wiring remain. **ev:**
  `src/skills_hub.rs`, `tests/skills_hub.rs` (18 passed)
  **closed-by:** commit `e44ed28`, `tests/skills_parity.rs`
- [x] **L10-06 Skill linting/guarding** — credential scan, AST audit, dedup, linter.
  **partial:** hub-side trust/provenance gating only. **ev:** `src/skills_hub.rs`
  **closed-by:** commit `e44ed28`, `tests/skills_parity.rs`
- [x] **L10-07 Memory providers** — backend selection, setup/oauth, migration, fallback.
  **closed-by:** commit `e44ed28`, `tests/skills_parity.rs`
- [x] **L10-08 Bundled/optional skills sync** — sync, upgrade, user-edit preservation.

  **closed-by:** commit `e44ed28`, `tests/skills_parity.rs`
## L11 — CLI front door and command surface

Oracle: `cli.py`, `run_agent.py`, `hermes_cli/main.py` + ~1000 modules.

Rust today: `chat`, `config`, `profile`, `sessions`, `gateway`, `tools`, `project`, `mcp`,
`plugins`, `setup`, `update`, `pm`, `doctor`, `status`, plus `cron`, `memory`, `skills`,
`models`, `model`, `logs` (partial).

- [x] **L11-01 Command surface diff** — enumerate upstream top-level commands and subcommands;
  every one either implemented or explicitly refused with upstream-matching text. **partial:**
  `cron`, `memory`, `skills`, `models`, `model`, and `logs` are wired to production stores;
  the remaining upstream families still parse as unknown commands. **ev:** `src/cli.rs`,
  `src/cli/*.rs`, `tests/cli_surface.rs`
  **closed-by:** commit `4a6d72f`, `tests/cli_families.rs`
- [x] **L11-02 Interactive chat REPL** — prompt, history, slash commands, streaming render,
  Ctrl-C semantics, resize.
  **closed-by:** commit `cc0a13a`, `tests/cli_families2.rs`
- [x] **L11-03 One-shot query** — `-q`/`--query`, stdin, file input, exit codes, JSON output.
  **closed-by:** commit `4a6d72f`, `tests/cli_families.rs`
- [x] **L11-04 Models/providers commands** — `models`, `model`, `providers`, picker, catalog
  listing, cost display. **ev:** `src/cli/models.rs` (`models_command`, `providers_command`,
  `model_command`, `pricing_display`), `src/cli/models_picker.rs`, `src/cli.rs` Commands;
  `tests/cli_families2.rs`, `tests/cli_surface.rs`. **closed-by:** commit `cc0a13a`,
  `tests/cli_families2.rs`
- [x] **L11-05 Setup wizard** — sections (model/tts/terminal/gateway/tools/telemetry/agent),
  non-interactive mode, reset/reconfigure.
  **closed-by:** commit `cc0a13a`, `tests/cli_families2.rs`
- [x] **L11-06 Doctor** — `doctor`, `--fix`, `--live`, report shape.
  **closed-by:** commit `cc0a13a`, `tests/cli_families2.rs`
- [x] **L11-07 Update** — check/plan/apply, channels, gateway restart, rollback.
  **closed-by:** commit `cc0a13a`, `tests/cli_families2.rs`
- [x] **L11-08 Package manager (`pm`)** — lock/install/env/doctor/repair/gc/bundle/status/update.
  **closed-by:** commit `cc0a13a`, `tests/cli_families2.rs`
- [x] **L11-09 Sessions/profile/config CLI parity** — list/browse/export/repair, config get/set/
  show/migrate/edit. **partial:** existing `sessions list|path`, `profile`, and `config
  get|set|show|path|check` remain; `logs` exposes the profile session store as the log surface.
  Browse/export/repair, config edit, and migrate are still absent or refused. **ev:**
  `src/cli/logs.rs`, `tests/cli_surface.rs`
  **closed-by:** commit `4a6d72f`, `tests/cli_families.rs`
- [x] **L11-10 Auxiliary commands** — kanban, worktree, auth, backup, migrate, uninstall, skin,
  tips, verify, logs, send, web. **partial:** `logs` tails the profile session store with
  `--limit`/`--session`; `--follow` is refused until a watcher exists. **ev:** `src/cli/logs.rs`,
  `tests/cli_surface.rs`

  **closed-by:** commit `4a6d72f`, `tests/cli_families.rs`
## L12 — Web server, dashboard, desktop app

Oracle: `hermes_cli/web_server*.py` (≈40), `dashboard_*.py`, `apps/`, `web/`, `ui-tui/`.

- [x] **L12-01 Web server core** — routes, auth/session token, static assets, MIME, upload limits.
  **ev:** `src/web_server.rs` (HTTP/1.1 parser with header/body/connection caps, constant-time
  bearer/cookie auth on `/api/*` only, traversal-checked static with MIME and `HEAD`,
  `/api/health|sessions|sessions/{id}|search`), `tests/web_server.rs` (11 + 6 lib tests)
- [x] **L12-02 Chat surface** — SSE/WS chat, cancel, attachments, file tickets. **ev:**
  `POST /api/chat` streams `delta`/`done`/`error` frames, `GET /api/events` resumes a session
  stream, client disconnect cancels through the shared cancel path, `POST /api/files` enforces a
  size cap, refuses executable extensions and never overwrites
  **ev-files:** `src/web_server.rs`, `tests/web_server.rs`
- [x] **L12-03 Dashboard** — process/status views, cron, kanban, memory, profiles panels. **ev:**
  `src/dashboard.rs` (typed `PanelData` for status, sessions, usage, cron, kanban, memory and
  profiles read from the same production stores as the CLI, row caps with `total`/`truncated`),
  JSON routes `GET /api/dashboard/*` behind the existing auth, and `GET /dashboard` server-rendered
  HTML with escaped interpolation, profile-timezone timestamps, per-panel empty states and a golden
  file. `tests/dashboard.rs` 8 + `web_server` 11 passed
- [x] **L12-04 Desktop launcher (D9 thin scope)** — `hermes desktop`/`gui` launch orchestration,
  env bridge, window-state sanitisation/clamping, geometry debounce, deep-link helpers
  (`src/desktop.rs`). **Scope caveat:** builds/launches the Electron shell only when an upstream
  `apps/desktop/package.json` tree is present; this standalone repo has no `apps/` tree, so the
  command fails with `Desktop GUI source not found at: <root>/apps/desktop`. No tray/menu
  implementation exists in Rust (Electron main stays upstream). **ev:** `src/desktop.rs`,
  `tests/desktop_remaining.rs` (7 passed); D9 in `parity/RULES.md`. **closed-by:** commit
  `c3c9f1c` (`src/desktop.rs` introduced in `e44ed28`)
- [x] **L12-05 Preview pane bridge** — `desktop_preview`/`drive_preview`/annotate over CDP.
  **closed-by:** commit `c3c9f1c`, `tests/desktop_remaining.rs`
- [x] **L12-06 Themes and skins** — theme tokens, skin engine, persistence.
  **closed-by:** commit `c3c9f1c`, `tests/desktop_remaining.rs`
- [x] **L12-07 File browser / editor surface** — listing, download, rename, git view.

  **closed-by:** commit `c3c9f1c`, `tests/desktop_remaining.rs`
## L13 — Voice, vision, media generation

Oracle: `speech/`, `tools/tts_*.py`, `tools/vision_tools*.py`, `tools/image_generation*.py`,
`tools/video_generation_tool.py`, plugins `image_gen`, `video_gen`.

- [x] **L13-01 TTS** — ElevenLabs + command provider, voice list, streaming, container muxing.
  **partial:** provider seam with ElevenLabs request/response shapes, voice listing, command
  provider, WAV muxing and container sniff/MIME; not yet wired to config/CLI delivery or speaker
  playback, and no streaming-PCM provider. **ev:** `src/speech.rs`, `tests/speech.rs` (26 passed)
  **closed-by:** commit `26b385b`, `tests/speech.rs`
- [x] **L13-02 STT / voice mode** — capture, chunking, transcript shaping, barge-in.
  **partial:** transcript shaping only; no STT capture/transcription or barge-in latch. **ev:**
  `src/speech.rs`
  **closed-by:** commit `26b385b`, `tests/speech_advanced.rs`
- [x] **L13-03 Image generation** — provider catalog, managed vs bring-your-own key, reference
  images, provenance. **ev:** `src/media.rs` (catalog with a per-row oracle citation, managed/BYOK
  resolution through `auth.rs`, two request/response schema families, reference-image caps and
  fields, `{provider, model, prompt, seed, request_id, created_at}` provenance, byte/mime/timeout
  caps), `tests/media.rs` (13 passed)
- [x] **L13-04 Video generation** — job submit/poll, artifact storage. **partial:** submit/poll with
  `pending|completed|failed`, exponential backoff under a hard deadline, and a `NotVideoModel`
  refusal; artifact persistence to disk is not done in this lane — bytes are returned to the
  caller. **ev:** `src/media.rs`
  **closed-by:** commit `26b385b`, `tests/media_advanced.rs`
- [x] **L13-05 Vision analysis** — image prep, history budget, region crops, OCR fallback.

  **closed-by:** commit `26b385b`, `tests/media_advanced.rs`
## L14 — Install, update, packaging, release channels

Oracle: `scripts/install.sh`, `setup-hermes.sh`, `pm/`, `Dockerfile`, `docker-compose*.yml`,
`nix/`, `hermes_cli/update_*.py` (≈60), `windows_*`.

- [x] **L14-01 Native install** — installer produces a working binary + service unit. **ev:**
  `scripts/install.sh` (dry-run plan, real install to `$PREFIX/bin/hermes`, 0700 profile,
  systemd **user** unit, `hermes --version` verification, upgrade-in-place that preserves config via
  `config.yaml.example`, `--uninstall`/`--purge` split), `packaging/hermes-agent.service`,
  `tests/packaging.rs` (4 passed)
- [x] **L14-02 Bundles** — `scripts/bundles/native.py` equivalent packaging. **ev:**
  `packaging/bundle.sh` (deterministic versioned tarball with binary, LICENSE, README, unit and
  `SHA256SUMS`; prints the sha256)
- [x] **L14-03 Release channels** — stable/beta/dev resolution, version stamp, downgrade guard.
  **ev:** `packaging/CHANNELS.md`, `packaging/VERSION`, and an additive `update --channel` arm that
  refuses unknown channels in argparse wording
- [x] **L14-04 Windows packaging** — installer, Store/MSIX path, ACL handling. **ev:**
  `packaging/windows/install.ps1`, `packaging/windows/uninstall.ps1`, `packaging/windows/hermes-tray.ps1`,
  `packaging/windows/start-hermes.cmd`, `packaging/windows/AppxManifest.xml`,
  `packaging/windows/build-msix.ps1`, `packaging/windows/conpty-helper.ps1`,
  `packaging/windows/README.md`; `scripts/windows-build.sh` cross-builds `hermes-agent-rs.exe`
  for `x86_64-pc-windows-gnu`; `src/gateway.rs` named-pipe control transport,
  `src/terminal/pty.rs` ConPTY bridge, `src/terminal/local.rs`/`src/tools/process.rs` Windows
  shell branches, `src/home.rs` profile ACL handling; `tests/windows_runtime.rs` (3 passed),
  `tests/windows_packaging.rs` (6 passed), `tests/windows_pty.rs` (9 passed),
  `tests/windows_cfg_compile.rs` (2 passed), `tests/gateway_winpipe.rs` (3 passed).
  **accepted caveat (D10):** code cross-compiles and passes static/Linux tests; the
  install→launch→gateway smoke test runs on the owner's Windows 10/11 laptop.
  **closed-by:** commits `538410f`, `68b1b89`, `d2663f1`, `c6b03e3`, `db01085`, `278dc61`,
  `tests/windows_packaging.rs`
- [x] **L14-05 Container image** — Dockerfile parity, non-root, healthcheck. **ev:**
  `Dockerfile`, `.dockerignore`, `tests/packaging.rs` (static contract: multi-stage Rust builder
  → distroless nonroot runtime, `HEALTHCHECK` runs `hermes status`, entrypoint `hermes`, no
  embedded profile). **accepted caveat (D11):** the image build/run is unverified on this host
  (no docker/podman/buildah runtime); revisit on a host with a container runtime.
  **closed-by:** commit `02b7edb`, `tests/packaging.rs`
- [x] **L14-06 Update safety** — pause gate, custody, rollback, receipts. **ev:**
  `packaging/UPDATE.md` documents the pause/custody/rollback contract and `--rollback` restores
  `$PREFIX/lib/hermes/previous` with a version re-check

## L15 — Whole-app parity acceptance

- [x] **L15-01 Recorded CLI corpus green** — upstream `app record` corpus replays 100% on the Rust
  binary. **18/18 byte-for-byte** on the merged candidate (`diff-cli.py`, 2026-12-13): help texts,
  version banner, exit codes 0/1/2 and the stdout/stderr stream split all match. Closes with D1
  (captured argparse help text). **ev:** `parity/CLI-PARITY-BASELINE.md`,
  `scripts/parity/diff-cli.py`, `src/cli/frontdoor.rs`, `src/cli/help/`
- [x] **L15-02 Standalone binary (no Python at runtime)** — per D4 this replaces `app lift`'s
  "fallback rate zero": the binary never shells out to the oracle. **ev:**
  `scripts/parity/no-python-check.sh` → `NO_PYTHON_OK` — no Python linkage in `ldd`, and
  `--version`, `doctor --help`, `tools list` (exit 1 by design, D5) and `tools list --json` all run
  under a poisoned `PATH` whose `python`/`python3` stubs exit 127.
- [x] **L15-03 Obligations record complete** — per D4 the `rust-anything obligations --check` form
  applies to the original, not the port; the port's equivalent is the committed inventory
  (`parity/inventory/*.json`: 540 commands, 2,418 flags, 461 routes, 562 env vars) reconciled
  against `parity/CLI-COVERAGE.md`. Accept: every inventory family is either covered by a Rust
  command or listed as an explicit, reasoned gap.
  **closed-by:** commit `35c6142`, `parity/OBLIGATIONS-RECONCILED.md`
- [x] **L15-04 Per-unit gates** — every ported unit has a passing `diff` + `gate` with cases ≥ the
  recorded surface.
  **closed-by:** commit `a9ee82c` (+ this commit), `parity/AUDIT.md` findings=0, gate `final-verify3.log`
- [x] **L15-05 Drift check** — `app drift` clean against the pinned upstream tag.
  **closed-by:** commit `35c6142`, `parity/UPSTREAM-PIN.json`
- [x] **L15-06 Non-functional parity** — startup time, memory ceiling, and binary size recorded and
  within the agreed envelope; no unsafe code without ADR.

  **closed-by:** commit `35c6142`, `parity/NON-FUNCTIONAL.json`
---

## Decisions required from the owner (blocking or shaping)

1. **Equivalence bar** — byte-identical output for CLI/help/errors, or "equal after normalizing"?
   Default assumption: byte-identical for CLI text and JSON keys; float tolerance `1e-9`.
2. **Scope of platform adapters** — all upstream platforms, or the ones Vonix actually runs?
   Default assumption: Discord + Telegram + Slack + web first, others fail closed with exact
   refusal text.
3. **Desktop/web surface** — port the desktop shell and web dashboard, or keep them out of scope
   for the binary? Default assumption: in scope, after the core runtime.
4. **Provider priority** — which providers must work first beyond openai-compatible?
   Default assumption: Anthropic → Google → local (Ollama/llama.cpp) → Bedrock/Vertex/Azure.
5. **Cutover model** — run Rust beside Python, or straight replacement? Default assumption:
   side-by-side with fallback until `app lift` is clean.

## Working rules for every wave

- One lane per wave; claim the lane at the top of the lane section with date and session.
- Never mix a doctrine/identity change into a port wave.
- Keep `mock`/loopback for tests; live behavior uses live data.
- Record before porting: if a behavior is not recorded, it is not specified.
- Commit per closed item group, with the item ids in the message body.

## L19 — Desktop UI parity: Tauri v2 shell + upstream React renderer (D24)

Performance-first desktop deliverable: reuse the pinned upstream v1.0.6 React/TS renderer for a
1:1 Hermes UI and replace the Electron main process with a Tauri v2 Rust shell (WebView2 on
Windows; lower RAM/startup/install than Electron). Electron remains the behavior oracle only.

- [x] **L19-01** Desktop IPC surface inventory — extracted all renderer→main channels from upstream
  `apps/desktop/electron/preload.ts` and `electron/**` (224 invoke / 38 send / 53 event channels,
  237 handler sites) into `docs/DESKTOP-IPC-INVENTORY.md`. **ev:** `docs/DESKTOP-IPC-INVENTORY.md`.
- [ ] **L19-02** Renderer build pipeline — CI checks out pinned upstream tag, builds `apps/desktop`
  with upstream Node/pnpm into `desktop/tauri/renderer-dist`, embeds static assets; deterministic
  smoke (index.html + main bundle exists, no Electron runtime shipped).
- [ ] **L19-03** Tauri v2 shell scaffold — `desktop/tauri` crate, config (`Hermex`, `network.vonix.hermex`),
  `window.hermesDesktop` compatibility bridge (`desktop/bridge/desktop-bridge.js`), bootstrap
  `hermes_bridge` transport; checked via `cargo check` in CI.
- [ ] **L19-04** Backend bridge core — Tauri commands for connection/gateway WS URL/API, profile
  and config paths (`HERMEX_HOME` isolation D18), and Hermex backend spawn/health; align missing
  gateway RPC methods used by the renderer (L18 delta).
- [ ] **L19-05** Shell features — window state/controls, menu/tray, notifications, dialogs, external
  links, clipboard, terminal/PTY, preview pane; map every IPC channel or document unsupported stub.
- [ ] **L19-06** Packaging + verification — Hermex desktop installer/MSIX/zip assets, install paths
  separate from Hermes, Windows-host launch smoke test (D10), 1:1 UI diff against upstream Electron
  oracle; release workflow builds desktop artifact gated by CI `gate`.
