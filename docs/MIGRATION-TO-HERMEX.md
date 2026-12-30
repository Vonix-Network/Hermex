# Migrating from Hermes v1.1.0 to Hermex

Hermex is not an in-place upgrade of Hermes. The supported path is a **side-by-side Hermex
deployment on a distinct home**, with configuration recreated explicitly, credentials
re-established through official flows, and only disposable/copy-only test data used during the
pilot. Back up Hermes first and keep the original Hermes home intact for rollback.

## 1. What is supported (read first)

Hermex now implements the upstream command surface; CLI help, version and errors are branded
`hermex`/`Hermex`. Legacy `HERMES_*` environment variables and `~/.hermes` are accepted as
deprecated fallbacks with one-time notices, while the canonical spellings are `HERMEX_*` and
`~/.hermex`.

| Capability | Status | Notes |
|---|---|---|
| Fresh Hermex home/profile | Supported | `HERMEX_HOME` + `hermex profile create`. |
| Hermes home backup/restore | **Supported** | `hermex backup` writes a zip (`--routines-paused` pauses scheduled jobs) and `hermex import <zip>` restores it (`--keep-host` keeps Nous sign-in/model/gateway; `--messaging-off`/`--routines-paused` for safe moves). `hermex home migrate` copies config/skills/sessions from a legacy `~/.hermes` without credentials. |
| `hermex migrate` | **Supported** | `xai` rewrites retired xAI model ids (dry-run by default); `relay` converts legacy NeMo Relay variables; `openclaw`, `claude-code`, `codex`, `cursor`, `grok-bot`, `openbot` import settings/MCP/skills with `--dry-run`/`--overwrite`. |
| Import a real Hermes v1.1.0/v1.1.1 profile `.tar.gz` | **Supported; live-verified on Windows** | `hermex profile import <archive> [--name NAME]` and Dashboard/Desktop `POST /api/profiles/import` decode standard gzip/tar archives (compressed deflate, including concatenated members) with bounded streaming through the pure-Rust `flate2` backend: 128 MiB compressed and 512 MiB decoded limits, library-validated checksums and lengths, and archive path/extraction filters. The harness creates a real standard upstream-layout profile tar.gz (single top-level directory, config/SOUL/skills) and verifies import in `config.migration` (`profile.import.upstream-hermes-tar`); a real prior production backup was not available for replay, so use a disposable archive test before any production cutover. |
| Import Hermes sessions | **Unverified** | No foreign-session CLI import ported. Dashboard `POST /api/sessions/import` accepts a JSON session payload; compatibility with a real Hermes v1.1.0 export has not been verified end-to-end. Pilot-only. |
| Foreign-agent migration (Claude Code, Codex, etc.) | **Supported** | `hermex migrate <agent>` imports setup; `hermex migrate` with no argument lists detected sources. |
| Credentials, `.env`, `auth.json`, OAuth caches | **Never import** | Re-authenticate through official flows; see section 4. |
| Hermex profile export/import | **Supported and live-verified** | CLI `hermex profile export <name> [-o output]` / `hermex profile import <archive> [--name NAME]` plus Dashboard/Desktop `POST /api/profiles/{name}/export`, `.../export/download`, `POST /api/profiles/import`. Export scrubs secrets and omits credential stores; import rejects the name `default`, restores non-secret profile files, and writes the placeholder `.env`. Harness checks `profile.export.cli`, `profile.import.cli`, and `profile.import.upstream-hermes-tar` passed live on Windows; the Desktop flow reuses the same API. |
| `config migrate` | Supported, Hermex-only | Migrates Hermex `config.yaml` schema and writes a `config.yaml.bak` backup first. It does not read Hermes data. |
| Hermex `status`, `doctor` | Supported | `doctor` is bounded/local; `--live` is refused. `--fix` creates local directories. |
| Hermex `profile list|use|create|show|delete|export|import|rename|describe|alias|install|update|info|migrate-identity|purge-identity` | Supported | Live-verified in harness: export/import (incl. upstream tar.gz), delete `--yes`, rename (rekeys session identity + `previous_names`), describe get/set, wrapper alias create/remove (`~/.local/bin` `.bat` on Windows, executable wrapper on Unix), distribution install/update/info (local/git sources, owned-payload merge, user-data/config preservation, env example, cron paused), identity migrate/purge retries (idempotent), and foreign `sessions import --from claude|codex`. |
| Hermex `sessions list|path|browse|export|repair` | Supported | `export --format jsonl|md|html`; `qmd`/`trace` are refused. `repair` always restores a verified backup; `--no-backup` is refused. |
| Hermex `tools list --json`, `skills list` | Supported | `tools list` requires `--json`. `skills install|update` are refused. `secrets` setup subcommands are refused; `secrets list` was removed upstream in v1.1.1 and fails closed in Hermex (use `hermex vault` for local autofill secrets). |
| Hermex dashboard | Supported | Loopback `127.0.0.1:9120` by default. `--port`, `--host`, `--no-open`; `--stop`/`--status` are refused. `--insecure` does not disable loopback token auth. |

All upstream top-level commands are now wired (`cloud`, `connectors`, `connector-transfer`,
`curator`, `computer-use`, `egress`, `lsp`, `migrate`, `peer`, `pets`, `proxy`, `security`, `send`,
`uninstall`, `webapp`, `whatsapp`, `whatsapp-cloud`, `auth`/`login`/`logout`, `backup`/`import`,
`serve`, `pause`/`resume`, `usage`, `vault`, `portal`, `moa`, `fallback`, `approvals`,
`monitoring`, `insights`, `bundles`, `clipboard`, `console`, `acp`, `browser`, `pairing`,
`webhook`, `journey`/`learning`/`memory-graph`, `slack`, `debug`, `codex-runtime`, `home`). Use
`hermex --help` for the current surface.

## 2. Distinct homes and isolation

Hermes and Hermex must not share a home.

- Hermes: `~/.hermes` (or `HERMES_HOME`).
- Hermex: `HERMEX_HOME` wins. On Windows, `HERMES_HOME` is ignored and the default is
  `%USERPROFILE%\.hermex`. The Linux installer exports `HERMEX_HOME=$HOME/.hermex`.
- Canonical home is `~/.hermex` on every platform. On Unix, when `~/.hermex` does not exist yet
  and `~/.hermes` does, Hermex starts on the legacy home with a stderr notice and suggests
  `hermex home migrate` (explicit, credential-free copy). `HERMES_HOME` remains a deprecated
  fallback on Unix only. Never point `HERMEX_HOME` at the live Hermes home.
- Compatibility aliases: `HERMEX_*` is the canonical prefix. At process start the CLI and desktop
  bridge each `HERMEX_<NAME>` variable into the legacy `HERMES_<NAME>` spelling when the legacy
  name is unset or empty; an explicit `HERMES_*` value is never overwritten. This keeps every
  existing `HERMES_*` setting working while new scripts can use `HERMEX_*`. The Unix default home
  switch is complete: `~/.hermex` is canonical, legacy `~/.hermes` is detected with a notice, and
  `hermex home migrate` performs the explicit credential-free copy.

```bash
# Unix
export HERMEX_HOME="$HOME/.hermex"       # or ~/.hermex-pilot during the pilot
hermex profile show
hermex status
```

```powershell
# Windows PowerShell
$env:HERMEX_HOME = Join-Path $env:USERPROFILE ".hermex"
hermex profile show
hermex status
```

Confirm `profile show`, `hermex config path`, `hermex config env-path`, `hermex sessions path`, and
`hermex status` all resolve under the intended `HERMEX_HOME`. If any path resolves under the Hermes
home, stop and fix the environment before continuing.

Named profiles live under `<HERMEX_HOME>/profiles/<name>` and are selected with `-p <name>`.
The dashboard writes its tokenized loopback URL to `<profile home>/dashboard.url` (mode `0600` on
Unix); treat that file as a secret. Do not expose the dashboard port beyond loopback.

## 3. Freeze and back up before any change

1. Record the Hermes version, home path, profiles, custom skills, cron/webhooks, MCP servers, and
   the providers/models in use.
2. Stop Hermes Desktop, dashboard, gateway, cron jobs, and any process writing the Hermes home.
3. Back up the stopped Hermes home with Hermes' supported backup/UI command if available, or a
   filesystem snapshot/copy of the entire stopped home. Keep the backup private and offline.
   **Never copy a live SQLite database (`state.db`, `-wal`, `-shm`) without stopping Hermes or taking
   a storage snapshot; a loose DB copy can be corrupt or inconsistent.**
4. Verify the backup is restorable into a disposable location before relying on it. Hermex cannot
   restore this backup; Hermes must. Record the backup path and checksum.
5. Optionally make a **separate disposable copy** of stopped data for pilot experiments. Never
   point pilot or production Hermex at the live Hermes home.

## 4. Credentials: re-authenticate, never copy

Never copy or import Hermes `.env`, `auth.json`, OAuth token/account caches, cookies, proxy tokens,
or secrets embedded in `config.yaml` or `state.db`. Never print, commit, or paste secrets into
tickets, screenshots, or logs. If a secret is accidentally exposed, rotate it with the provider.

Re-establish credentials through official flows inside the new Hermex profile:

- Provider sign-in/OAuth and API-key entry through `hermex auth add <provider>`, `hermex auth
  status`, `hermex auth list`, `hermex logout`, the dashboard, or Desktop provider setup; verify
  each required provider with a real test turn in the pilot.
- **Codex, xAI, and MiniMax OAuth require your own client:** Hermex does not bundle the upstream
  public Codex, xAI, or MiniMax CLI OAuth client IDs. Set `HERMEX_CODEX_OAUTH_CLIENT_ID`,
  `HERMEX_XAI_OAUTH_CLIENT_ID`, or `HERMEX_MINIMAX_OAUTH_CLIENT_ID` in `~/.hermex/.env` (or the
  process environment) to a client ID your provider issued you (CLI `--client-id` is also accepted
  where available), or use `OPENAI_API_KEY` / `XAI_API_KEY` / `MINIMAX_API_KEY` instead. Qwen OAuth
  only imports an existing external Qwen CLI login and sends no OAuth client credentials. Do not
  copy OAuth token files from Hermes.
- **Google OAuth requires your own client:** Hermex does not ship or reuse Nous Research's
  Google Cloud OAuth client. Gemini works with your own `GOOGLE_API_KEY` / `GEMINI_API_KEY` or
  Vertex service-account/ADC credentials (`GOOGLE_APPLICATION_CREDENTIALS` /
  `VERTEX_CREDENTIALS_PATH`). If you enable a Google OAuth integration (such as Google
  Workspace, Gmail, or Calendar), create your own Google Cloud OAuth client in the Google Cloud
  Console and configure it in the Hermex profile; never copy Hermes `google_client_secret.json`,
  `google_token.json`, `google_oauth.json`, or `google_oauth_pending.json`.
- For external secret managers, configure the source reference in Hermex, verify with
  `hermex secrets list`, and use `hermex vault` for the local encrypted autofill store.
- Recreate only non-secret routing settings (`model`, provider URL, feature flags) with supported
  config commands or the dashboard. Do not copy Hermes `.env` or credential files.
- Provider onboarding/OAuth and end-to-end chat remain tracked open/partial in
  `docs/RELEASE-READINESS.md`; the pilot must prove every provider and tool you require before
  cutover.

## 5. Side-by-side pilot (disposable/copy-only data)

Run Hermes as the live system and Hermex as an isolated pilot. Use a fresh pilot home and, if
testing copied files, only a stopped-snapshot copy.

```bash
export HERMEX_HOME="$HOME/.hermex-pilot"
hermex profile create pilot
hermex -p pilot profile show
hermex -p pilot status
hermex -p pilot doctor
hermex -p pilot setup --non-interactive        # preflight only; interactive setup needs a TTY
```

1. **Configure** the pilot profile using `hermex -p pilot config show|set|unset|check`, the dashboard
   config UI, or the supported setup sections. Keep the route/model non-secret; use official
   provider auth for credentials. Run `hermex -p pilot config migrate` once to exercise the config
   ladder and confirm `config.yaml.bak` is written. Never edit live Hermes config.
2. **Start the pilot dashboard** on a port distinct from Hermes (Hermes commonly uses 9120):

   ```bash
   hermex -p pilot dashboard --host 127.0.0.1 --port 9121 --no-open
   ```

   Open the tokenized URL from `<pilot profile>/dashboard.url` via loopback. Confirm unauthenticated
   `/api/*` and `/dashboard` requests are rejected and the tokenized flow works.
3. **Recreate or test specific assets** only in the pilot:
   - Skills: inspect with `hermex -p pilot skills list`. Copying only non-secret custom skill files
     from a stopped snapshot is a manual pilot experiment, not a supported import; verify each
     skill loads and behaves.
   - Sessions: `hermex -p pilot sessions list` and `sessions path` must point at the pilot home.
     `sessions export` can produce jsonl/md/html from Hermex data. Testing dashboard
     `POST /api/sessions/import` with a Hermes export is **unverified**; record the result rather
     than assuming compatibility. Never copy a live `state.db`.
   - MCP/cron/hooks/plugins: recreate via supported surfaces and verify individually; do not copy
     live runtime databases.
4. **Execute a real test turn** through the dashboard/Desktop using each required provider and tool
   family; confirm session persistence across a Hermex restart.
5. **Run the health checks**:

   ```bash
   hermex -p pilot config check
   hermex -p pilot doctor
   hermex -p pilot status
   hermex -p pilot tools list --json
   hermex -p pilot skills list
   hermex -p pilot sessions repair --check-only
   hermex -p pilot sessions export pilot-sessions.jsonl --redact
   ```

6. Record command output (redacted), version/commit, known unsupported imports, and any manual
   copies. Confirm Hermes remained running/unchanged and the Hermes home was not written.

## 6. Production cutover gates

No production change until all gates pass:

- [ ] Hermes backup/snapshot taken while stopped, checksummed, and **restore-tested** into a
      disposable location; original Hermes home remains intact.
- [ ] Pilot completed on a distinct `HERMEX_HOME` and distinct loopback port; every required
      workflow passed, and no refused command is in the critical path.
- [ ] The exact Hermex build/commit intended for production has passed the project's test/CI gates
      without skipping, weakening, or faking tests.
- [ ] Owner explicitly accepts what is not migrated (credentials, live state, Hermes sessions unless
      separately verified, foreign-agent data).
- [ ] Official re-authentication succeeds for every required provider and external secret source;
      no Hermes token/credential file was copied.
- [ ] `config check`, `doctor`, `status`, `tools list --json`, `skills list`,
      `sessions repair --check-only`, and dashboard loopback/token auth pass on the production
      Hermex profile.
- [ ] Rollback owner, maintenance window, and go/no-go timebox are agreed; Hermes remains installed
      and stopped (not deleted) for rollback.
- [ ] Final pre-cutover Hermes backup is taken with Hermes stopped. Never point `HERMEX_HOME` at the
      Hermes home; use a fresh Hermex home or profile.

## 7. Rollback

1. Stop Hermex dashboard/Desktop, any Hermex gateway/services, and scheduled Hermex jobs. Do not
   delete the Hermex home; preserve redacted logs and state for diagnosis.
2. If the Hermes home was never modified (expected), restart Hermes on its original home and port,
   then verify `hermes status`/doctor, sessions, dashboard, and a test turn.
3. If the Hermes home was modified, keep Hermes stopped; move the current Hermes home aside, restore
   the verified stopped home backup/snapshot into place, and only then restart Hermes. Restore the
   whole consistent snapshot; do not replace only `state.db` while leaving mismatched `-wal`/`-shm`
   files. Do not restore into a running process.
4. Restore the original service/launcher/port configuration and confirm provider sign-in and session
   access. Rotate any credential that may have been exposed during cutover.
5. Archive the pilot/production Hermex home and delete test copies only after owner sign-off and the
   agreed retention period.

Authority for this runbook: `src/cli/families.rs` (wired/refused CLI surface), `src/home.rs`
(`HERMEX_HOME` resolution), `src/profile_lifecycle.rs` (profile archive format and bounded gzip
limits), `docs/RELEASE-READINESS.md` (open Desktop/provider items).
