# Hermex v1.1.1 app functional sweep

Date: 2026-12-27 (Windows 11, Hermex `v1.1.1` + final local patch build, upstream Hermes Agent
`v1.1.1` parity).
Method: one desktop instance kept alive per build (`HERMEX_HOME=%TEMP%\hermex-desktop-home`, CDP
9441/9443/9444) for all UI checks; CLI sweep used an isolated `HERMEX_HOME=%TEMP%\hermex-sweep-home` fixture; gateway sweep
used the fixture gateway suites; remote checks used the saved Homelab SSH connection (`conn-2`,
`vibegonex@192.168.0.78`, profile `murphy`). No check was marked PASS from source inspection alone.

## Result summary

| Area | Result | Evidence |
| --- | --- | --- |
| CLI command/flag inventory | PASS | 73/73 real top-level commands answered `--help` with exit 0 (the only non-command token in help output is the `hermes`/`hermex` alias); key commands exercised below |
| CLI REPL slash commands | PASS | 32/32 slash commands in `/help` exercised in a mock-provider REPL fixture; `/skills` bare-command bug found and fixed (`src/cli/repl.rs`), rerun passes |
| Desktop screens | PASS | Chats, Agents, Connections, Hermex Market, Library, Routines, Inbox, Settings rendered live; no alerts except the intentional disabled public-catalog notice on Hermex Market |
| Settings | PASS | All 14 settings rows opened live; local Providers shows Hermex Router COMING SOON and no Nous; remote agent Providers preserves remote Nous; SSH Target installation is a 3-button toggle group |
| Providers / auth | PASS (local removal) | OAuth catalog: `hermex-router` first (`coming_soon`, `available:false`), then openai-codex, qwen-oauth, minimax-oauth, xai-oauth, anthropic, claude-code; no `nous`; `auth add nous`, `logout --provider nous`, `portal`, `setup --portal`, `cloud` (list/transfer/undo), `debug share --nous` fail/return the migration/coming-soon message without contacting official endpoints |
| Billing / credits / Hermex Cloud (local) | PASS (placeholder) | `billing.state`/`subscription.state`/all mutations and `/api/cloud/machines|agents` return Hermex Router coming-soon payloads; Account & Plan live shows Hermex Router notice, no Sign in button, no payment/credit controls, no official portal URL; Add machine → Hermex Cloud and Machines cloud section show Hermex Router coming soon with no Nous sign-in/URLs; remote Hermes Account & Plan still renders its own Nous account |
| Variables / secrets | PASS (owner values excepted) | CLI `secrets --help` matches v1.1.1 (no `secrets list`); `secrets list` fails closed; `/api/env` GET/PUT/reveal/DELETE with custom key works and `NOUS_*` writes are rejected HTTP 400 with migration message; local Providers shows Hermex Router and no Nous keys; desktop signing variables/secrets wiring tested (`windows_packaging`) with all six repo entries currently unset |
| Model selection / refresh | PASS | `/api/model/options?explicit_only=1` → openai-codex `[gpt-6-luna, gpt-5.6-luna]`; picker selects GPT-5.6-Luna, sends a turn, Refresh repopulates; bad-auth home returns `models_error` + Retry in 11 ms |
| Custom providers / persistence | PASS | Settings → Custom Endpoints **Test** + **Save** wrote `providers.mockcustom`, `model.provider: mockcustom`, and `.env` `CUSTOM_ENDPOINT_MOCKCUSTOM_API_KEY`; after desktop restart `mockcustom` remained current/selectable and a prompt to a loopback provider returned `MOCK_OK_FROM_CUSTOM_PROVIDER` with `Authorization: Bearer sk-live-mock-key` + `stream:true`. Copy of real Pargon profile (legacy `Deploy` sidecar, config openai-codex) showed `Deploy` with 3 models; UI picker selected GLM 5.3 → canonical `session.mutate` persisted `model.provider: deploy`/`base_url`/`providers.deploy`, migrated the sidecar, no `unsupported_host`; restart kept `deploy` current (`has_api_key:true`, `source:"providers"`, model `zai-org/glm-5.3-flash`). `web_api_routes` 7/7, `gateway_desktop` 10/10, `provider_custom_route` 2/2 |
| Gateway / JSON-RPC | PASS | `gateway` 1/1, `gateway_core` 16/16, `gateway_desktop` 10/10 (after updating the `config.set model` error-code assertion to the new 4002 domain and adding canonical `session.mutate` model/reasoning coverage), `gateway_methods` 6/6, `gateway_provider_turn` 20/20, `gateway_remaining` 5/5, `gateway_surfaces` 5/5, `gateway_surfaces2` 7/7, `gateway_vault` 3/3 |
| Remote execution (SSH) | PASS | Live remote agent (`murphy`, `conn-2`) ran `echo HERMEX_REMOTE_DEVICE_OK` with `device="user"`; desktop showed `Ran 1 command · 3.8s · Your computer · HERMEX_REMOTE_DEVICE_OK`; UI stayed responsive 24s+; heartbeat `healthy:true, reloads:0, stalls:0` |
| No repeated reloads | PASS | Tauri watchdog diagnostics-only; heartbeat file shows `reloads:0, stalls:0` across idle + remote-use checks |
| Official-fetch audit | PASS | `docs/HERMEX-OFFICIAL-FETCH-AUDIT.md`; live `/api/hermex/backend/status` reports `official_hermes_pulls:"disabled"`, notices disabled; remote `/api/hermes/update/check` returns neutral disabled response |

## v1.1.1-p6 parity closure (2026-12-28, Windows live)

- **Full harness on rebuilt hidden desktop binary**: `agent_e2e.py` 13/13 surfaces PASS, **228
  checks passed, 0 failed**, 3 owner-only EXTERNAL checks (WhatsApp/Meta live accounts, Azure
  Artifact Signing repo secrets, third-party OAuth accounts):
  `cli.families 87/0`, `chat.providers 3/0`, `providers.custom 29/0`, `tools 7/0 (+1 external)`,
  `sessions 5/0`, `gateway 8/0`, `messaging 4/0`, `config.migration 12/0`, `nous.router 10/0`,
  `update.install 6/0 (+1 external)`, `desktop.ui 51/0 (+1 external)`,
  `providers.deploy_tls 3/0`, `isolation 3/0`.
- **OpenAI Codex + all provider picker**: signed-in `openai-codex` stays listed with
  `["gpt-6-luna","gpt-5.6-luna"]` even while `deploy` is current; `/api/providers/oauth` lists
  all 7 cards; `/api/model/options` lists all 37 credentialed catalog/OAuth providers when seeded;
  live operator-profile copy `chat --provider openai-codex` returned `CODEX_LIVE_OK`.
- **CLI profile lifecycle live**: `profile create/export/import/rename/describe/delete` passed,
  export scrubbed `sk-live-PLANTED*`/tokens and omitted `auth.json`, import restored config/skill,
  and a standard upstream Hermes-layout `tar.gz` profile import succeeded
  (`profile.import.upstream-hermes-tar`).
- **v1.1.1 renderer/backend contract inventory**: against
  `C:/Users/Richard/tools/hermes-v111/apps/desktop/src` → bridge 328 contracts across 194 roots,
  HTTP 227 contracts, RPC 145 contracts, **0 known gaps**; bridge audit 26 critical contracts
  (including `remoteOnlyBackend`, `getConnectionTarget`, `onAgentRosterChanged`,
  `onRemoteLogout`, preview select-all bridge).
- **New live API/RPC checks**: `/api/tools/browser/real-profile` (read-only browser/profile
  discovery shape) and gateway `provider.auth.status` / `provider.auth.refresh` (OAuth health
  snapshots/refresh) passed in the harness.
- **CI fixes verified**: `packaging/windows/install.ps1` parses under Windows PowerShell 5.1
  (em dash replaced), `hermex-tray.ps1` `#Requires` order fixed, `windows-install-e2e` green,
  brand audit green, clippy ratchet green, Linux runtime harness green after aligning legacy
  version/custom-endpoint/bridge-audit checks, and rebranded error-copy test expectations
  updated.
- **Still owner/external-blocked**: live third-party OAuth accounts (Qwen/MiniMax/xAI/Anthropic/
  Claude Code), Azure Artifact Signing values/secrets, real production Hermes backup replay,
  live WhatsApp/Meta accounts, container runtime verification on this host, and visual
  Electron-oracle pixel diff. Non-owner profile distribution (`install`/`update`/`info`), wrapper
  `alias`, identity purge/migrate retries, and foreign-session import remain listed as remaining
  parity work in `docs/MIGRATION-TO-HERMEX.md`.

### Provider error classification / logging live proof (Windows, rebuilt desktop binary)

- Isolated dead local endpoint profile: chat surfaced `local provider "deadlocal"
  (http://127.0.0.1:1/v1) connection failed: ...`; `desktop-bridge.log` recorded `kind:
  "provider-error"`, `provider_scope:"local"`, `provider:"deadlocal"`, `base_url:
  "http://127.0.0.1:1/v1"`, `model:"dead-model"`, `reason:"provider_error"`, session/profile ids.
- Read-only copy of Pargon's real profile (legacy `Deploy` sidecar, config `openai-codex`):
  `/api/providers/custom-endpoints` and `/api/model/options` reported `Deploy` with
  `is_remote:true`, `endpoint_scope:"remote"`, `has_api_key:true`; Settings → Providers →
  Advanced → Custom Endpoints rendered **Deploy / Remote**; model picker listed Deploy +
  DeepSeek V4.1 Flash 1017/1214 and GLM 5.3. Selecting GLM 5.3 and sending a chat turn used
  Deploy and surfaced `remote provider "deploy" (https://api.deploy.com/api/v1) returned HTTP
  status 400`; log line: `provider_scope:"remote"`, `provider:"deploy"`, `status:400`,
  `base_url:"https://api.deploy.com/api/v1"`, `model:"zai-org/glm-5.3-flash"`.
- Clicking **Use** wrote canonical `providers.deploy`, `model.provider: deploy`, `base_url` and
  `key_env` into `config.yaml`, removed `custom-endpoints.json`, and reported `is_current:true`,
  `source:"providers"`. After desktop restart on the same profile, options/UI still showed
  `deploy` current/authenticated/remote/selectable; a new chat again used Deploy with the same
  remote-labelled error; `unsupported_host` count in `desktop-bridge.log` was 0.

## CLI inventory and fixture execution

`hermex --version` → `Hermex v1.1.1 (2026.9.24) · stable · upstream Hermes Agent 4f19896848cf`
(source build reports `1.1.1`; upstream commit/path aligned to the v1.1.1 pin; CLI front door
version/install-path no longer reference `1.1.0`; `Cargo.toml` description says v1.1.1).

`hermex secrets --help` now matches the v1.1.1 parser (`{bitwarden,bw,onepassword,op,1password}`,
no `list`); `hermex secrets list` exits 1 with the fail-closed message; completion no longer
offers `secrets list`. `hermex cloud`, `hermex cloud transfer --new test`, and `hermex cloud undo`
all exit 1 with the Hermex Router / remote-instance migration message.

73 real top-level commands from `hermex --help`, all with `--help` exit 0:
`chat model moa fallback worktree browser secrets egress migrate codex-runtime gateway proxy lsp
setup whatsapp whatsapp-cloud slack send logout auth status pause resume cron webhook peer portal
kanban project hooks doctor verify security approvals dump debug backup checkpoints import cloud
config skin console pairing skills bundles machines plugins curator pets clipboard journey memory
tools computer-use mcp connectors connector-transfer sessions insights usage monitoring vault
update uninstall acp profile completion dashboard serve webapp desktop logs prompt-size`.

Exercised with the isolated fixture home (all PASS unless marked expected rejection):

| Command | Result |
| --- | --- |
| `status`, `doctor`, `dump` | PASS — JSON/preflight reports; version `1.1.1`; no network or credential reads |
| `config show`, `model --help`, `providers` | PASS — provider table lists fireworks, openrouter, moa; no `nous` row |
| `tools list`, `plugins list`, `skills list`, `bundles list` | PASS — inventories render; empty fixture lists are explicit |
| `cron list`, `kanban list`, `machines list`, `hooks list`, `checkpoints list`, `sessions list`, `auth list`, `profile list` | PASS — explicit empty/identity output |
| `approvals --help`, `logs --help`, `tools --help`, `completion bash`, `prompt-size` | PASS — help/flags render; completion script generated |
| `pause`, `resume` | PASS — emergency stop state toggled and lifted |
| `auth add nous` | PASS (expected refusal, exit 1) — “Nous Portal is not available in local Hermex…” migration message |
| `logout --provider nous` | PASS (expected refusal, exit 1) — same migration message; `logout --help` now lists only `{openai-codex,xai-oauth}` |
| `portal info`, `portal login`, `setup --portal` | PASS — Hermex Router coming-soon + local Nous removal notice |
| `cloud` | PASS (expected exit 1) — Hermex Router coming soon / local Nous removed; no Nous request |
| `debug share --nous` | PASS (expected exit 1) — local-only report; official upload unavailable |

### Slash commands (mock-provider REPL fixture)

All 32 commands advertised by `/help` were sent in one REPL session:
`/help /version /profile /status /whoami /models /model /sessions /resume /new /context /usage /title
/save /compress /reasoning /tools /toolsets /approvals /yolo /verbose /skin /diff /stop /doctor
/update /config /memory /skills /clear /redraw /history /exit` (plus `/bogus`).

Result: exit 0; unknown `/bogus` prints `Unknown command: /bogus. Type /help for commands.`;
`/help` lists the catalog. Found: bare `/skills` returned `Unknown command: /skills` even though
help advertises it; fixed `/skills` to default to the review/status subcommand like `/memory`
(`skills.write_approval = off` / `No pending skill writes.`), rebuilt and reran `/skills`,
`/skills pending`, `/skills approval` — all pass.

## Desktop screens and controls (single live instance, CDP 9441)

| Screen / control | Result |
| --- | --- |
| Chats | PASS — remote murphy chat with local execution result; composer, model pill, send, scroll, tab strip render; local model route GPT-6-Luna / GPT-5.6-Luna selectable |
| Agents | PASS — `Your agents 3` (Homelab murphy, Homelab default, local Hermex); `Open agent` selects local Hermex (`#/settings?agentProfile=default&connection=local`) |
| Connections | PASS — grouped catalog (Google, Suggested, Engineering, Work & productivity, Design & content, Money, Customers & growth, Data & analytics) each with Connect buttons |
| Hermex Market | PASS — Plugins/Skills/All tabs, Installed 18, search/filter, developer panel; public catalog shows the intentional alert `Could not load the catalog — The public catalog is disabled in Hermex until a Hermex catalog backend is configured.` with Try again |
| Library | PASS — Images 13 / Files 22 / Links 107 lists render |
| Routines | PASS — routine list + New routine; scheduled item `Hermex morning migration readiness` rendered |
| Inbox | PASS — empty-state copy + link to Routines |
| Settings | PASS — all 14 rows opened: Account & Plan, Usage, Chats & History, Backup & Transfer, Models & fallbacks, Providers & Keys, Appearance, Notifications, Keyboard Shortcuts, Machines, System, About & Updates, Plugins, Advanced |
| Settings → Providers & Keys (local Hermex) | PASS — `Hermex Router` / `COMING SOON` / “Coming soon — not available yet. Use a remote Hermes instance for Nous Portal.”, `Connected ChatGPT or Codex Subscription`; no local Nous |
| Settings → Providers & Keys (remote murphy) | PASS — remote Hermes retains its own `Connected Nous Portal` account; Hermex does not remove remote capabilities |
| Settings → Machines | PASS — This computer `v1.1.1` Connected, Homelab `vibegonex@192.168.0.78` Connected; Add machine offers Hermex Cloud / Remote machine / Connect via SSH / Local machine |
| Machines → Connect via SSH → Target installation | PASS — `role="group"` DIV containing `Auto` / `Hermex` / `Upstream` buttons, no `<select>`; clicking `Auto` updates `aria-pressed` to `Auto:true, Hermex:false, Upstream:false`; earlier toggle check passed Hermex/Upstream as well |
| Settings → System | PASS — machine status, connection, inference ready, messaging platforms (`Api_server`, `Murphy:A2a`, `Murphy:Discord` connected), version 1.1.1 |
| Settings → About & Updates | PASS — This computer `v1.1.1 · Up to date · Connected`; update channel Stable / Canary info; no official Hermes update check |
| Settings → Notifications / Appearance / Keyboard Shortcuts / Advanced / Plugins / Backup & Transfer / Chats & History / Usage / Account & Plan | PASS — pages render with expected controls; no alerts |

## Remote execution proof (after fix)

Fixes verified on the rebuilt desktop binary:

- `desktop/tauri/src/user_device.rs`: Git Bash and `taskkill` now use
  `crate::util::hidden_command` (Windows `CREATE_NO_WINDOW`), preventing the console-window/focus
  and Bitdefender window-hook deadlock that froze Hermex exactly when a remote agent requested
  user-device authorize/exec.
- `desktop/tauri/src/remote.rs`: `ensure_tunnel` fast path reuses a live tunnel by process
  liveness without acquiring `TUNNELS_INIT` or probing HTTP on every remote API call (slow remote
  API calls were serializing on the initializer lock).

Live sequence on the fixed exe (same single desktop instance):

1. Clicked `New chat with this agent: murphy` (remote profile on Homelab over SSH `conn-2`).
2. Sent: `Use the terminal tool with device="user" to run: echo HERMEX_REMOTE_DEVICE_OK. Reply with
   the exact output.`
3. `t=4s`: chat showed `Running echo HERMEX_REMOTE_DEVICE_OK | Your computer | 0s`.
4. `t=8s`: chat showed `Ran 1 command · 3.8s | Your computer | HERMEX_REMOTE_DEVICE_OK`.
5. `t=24s`: UI still responsive; heartbeat file:
   `{"healthy":true,"heartbeatAgeMs":185,"heartbeatSeq":32,"phase":"visible","reloads":0,"stalls":0}`.

Diagnostic note: substituting fake `userDevice.authorize/exec` JS functions proved the renderer,
server-request relay, and remote Hermes round trip all worked while the real Tauri user-device
call hung; fixing the hidden-window spawn and tunnel lock removed the hang. Direct bridge-level
`userDevice.exec` also previously proved `WINDEV_BRIDGE_OK` with Git Bash `uname -a`.

### Extended remote-execution suite (final local build, then installed p1 build)

Remote Homelab `murphy` (`conn-2`) was switched in the Hermex model picker/storage to its own
working provider (`deploy_openai`, `deepseek-ai/deepseek-v4.1-flash-1214`) after Nous free/credit
models returned 404; Hermex passed the remote model options through unchanged.

- **Consent card Allow → real execution on this Windows PC**: prompt asked `murphy` to use
  terminal `device="user"` for `printf 'LINE1\nLINE2\n'; echo ERR_REMOTE >&2; exit 3`.
  Card showed `Let murphy on Homelab Laptop - Hermes use this computer?` + `Don’t allow`/`Allow`.
  Allow saved `["conn-2","murphy"]:"on"`; chat showed `Ran 1 command · 3.9s · Your computer`,
  `Output: LINE1 / LINE2 / ERR_REMOTE`, `Exit code: 3`.
- **Persisted On + native Windows command**: next chat (no card) ran
  `cmd.exe //c ver && echo WINDOWS_REMOTE_OK && printf 'PATH_OK\n'` on this PC; output:
  `Microsoft Windows [Version 10.0.26300.10251]`, `WINDOWS_REMOTE_OK`, `PATH_OK`.
- **Second command in same chat**: `echo SECOND_COMMAND_OK` returned `Ran echo SECOND_COMMAND_OK
  · 817ms · Your computer`.
- **Consent card Don’t allow**: reset agent to unset, prompt asked to write
  `/c/Users/Richard/AppData/Local/Temp/hermex-denied-marker.txt`; card appeared, clicked
  `Don’t allow`; state persisted `["conn-2","murphy"]:"off"`, marker file absent
  (`marker exists false`), assistant reported execution is disabled and nothing was written.
- **Direct Tauri bridge (same running instance)**: descriptor `os: windows`,
  `shell: …git-2.56.1+1-win32-x64\bin\bash.exe`, device id
  `hermex-367100b45d0a7967`; `setMode off` → authorize denied `off`; unset/no-consent denied
  `not allowed yet`; grant minted (`scope session`, 43200s); `exec` stdout+stderr+exit 7 →
  `OUT_LINE\nERR_LINE\n`, exit 7; `cmd.exe //c ver` + `uname -s` → Windows 10.0.26300 +
  `MINGW64_NT-10.0-26300`; stdin `cat` → `STDIN_OK`; timeout 1s on `sleep 5` → exit 124, no
  output; cancel during `sleep 10` → `cancelled:true`, exec non-zero; release → grant refused
  (`Unknown grant: the user has not allowed this action.`); cleanup forget removes the agent.

## Environment variables / secrets / code-signing configuration

- CLI: `hermex secrets --help` matches v1.1.1 (`{bitwarden,bw,onepassword,op,1password}`, no
  `list`, Hermex repo link); `hermex secrets list` exits 1 with the fail-closed message.
- Local backend `/api/env`: `GET` hides `NOUS_*`; `PUT` custom `HERMEX_SWEEP_VAR` saved, `GET`
  listed it as a password field, `POST /api/env/reveal` returned the stored value, `PUT`
  `NOUS_API_KEY` rejected HTTP 400 with the Hermex Router / migration message, `DELETE` removed it
  and `GET` confirmed absent; `.env` contained no key afterward.
- CLI `cloud`, `cloud transfer --new test`, `cloud undo` all exit 1 with the Hermex Router
  migration message.
- Renderer built bundle contains zero `portal.nousresearch.com` URLs in product code/chunks except
  the bundled `DESIGN.md` documentation text; billing/cloud/boot/diagnostics/terms/docs/error
  links are Hermex-owned.
- Repository signing config: `gh variable list` and `gh secret list` for
  `Vonix-Network/Hermex` are both empty; `ARTIFACT_SIGNING_ENDPOINT/ACCOUNT/PROFILE` and
  `AZURE_CLIENT_ID/TENANT_ID/SUBSCRIPTION_ID` are all unset. Both `.github/workflows/desktop.yml`
  (unified shipped exe) and `.github/workflows/release.yml` (headless Windows zip) now require
  the full six-entry set, sign via `azure/artifact-signing-action@v2` with OIDC + RFC 3161
  timestamp, verify Valid+timestamped, and otherwise stay green with a warning naming the missing
  entries. Covered by `tests/windows_packaging.rs` assertions.

## Provider / login / official-endpoint checks (live API on the desktop backend)

- `GET /api/providers/oauth`: order `hermex-router` (Hermex Router, `flow:"coming_soon"`,
  `available:false`, `coming_soon:true`), `openai-codex`, `qwen-oauth`, `minimax-oauth`,
  `xai-oauth`, `anthropic`, `claude-code`; **no `nous` entry**.
- `GET /api/model/options?explicit_only=1`: `providers:[{slug:"openai-codex", models:["gpt-6-luna","gpt-5.6-luna"]}]`,
  `model:"gpt-6-luna"`, `provider:"openai-codex"`, `models_error:null`.
- `GET /api/portal`: `coming_soon:true`, `provider:"hermex-router"`, `portal_url:null`,
  `inference_url:null`, `logged_in:false`, explanatory `note`.
- `GET /api/hermex/backend/status`: `configured:false`, `base_url:""`,
  `official_hermes_pulls:"disabled"`, `updates_source:"hermex_releases"`,
  `notices_source:"disabled"`, `announcements_source:"disabled"`.
- `GET /api/hermex/notices`: `{enabled:false, notices:[], source:"disabled", reason:"Hermex backend
  not configured; official Hermes/Nous notice feeds are disabled."}`.
- Version footer live: `client v1.1.1 / backend v1.1.1`.

Local Nous media providers were also removed (`src/media.rs`: `nous-fal`, `nous-portal`,
`nous-fal-video` no longer in `image_providers()` / `video_providers()`); `tests/media.rs` updated
and passing. Remote Hermes keeps its Nous account/models through the bridge unchanged.

## Test runs after the last edits

- `cargo test --test media --test cli_frontdoor --test cli_families2 --test windows_packaging
  --test version_v110 --test tools_media_remaining --test nous_removed` — all pass
  (`media` 13/13, `cli_families2` 13/13, `cli_frontdoor` 7/7, `tools_media_remaining` 7/7,
  `windows_packaging` 10/10, `version_v110` 3/3, `nous_removed` 5/5).
- Earlier targeted run after Nous removal: `agent_v105` 20/20, `cli` 21/21,
  `provider_auth_flows` 16/16, `new_commands` 9/9, `version_v110` 3/3, `web_api_routes` 6/6,
  `desktop_remaining` 7/7, `tools_media_remaining` 7/7, `media` 13/13, `nous_removed` 5/5
  (10 test binaries, 0 failed).
- Gateway suites: `gateway` 1/1, `gateway_core` 16/16, `gateway_desktop` 9/9 (new
  `local_billing_is_a_hermex_router_coming_soon_placeholder`), `gateway_methods` 6/6,
  `gateway_provider_turn` 20/20, `gateway_remaining` 5/5, `gateway_surfaces` 5/5,
  `gateway_surfaces2` 7/7, `gateway_vault` 3/3 — 72/72, all pass.
- Sweep-closure rerun: `gateway_desktop` 9/9, `web_api_routes` 7/7 (new cloud agents coming-soon
  assertion), `windows_packaging` 10/10 (new unified-desktop signing assertions), `cli_frontdoor`
  5/5, `cli` 21/21, `nous_removed` 5/5, `version_v110` 3/3 — all pass with `--no-fail-fast`.
  `tests/cli_families.rs::verify_detects_saves_and_runs_a_recipe` remains a pre-existing
  Windows-only fixture failure (`true` is not a cmd.exe command; Linux CI runs it).
- `node --test desktop/bridge/desktop-bridge.test.mjs` — pass, 0 fail.
- Renderer build (`apply-renderer-patches.mjs` 28 files → `patch-renderer-ssh-flavor.mjs` →
  `vite build` → `patch-renderer-brand.mjs` → `embed-bridge.mjs`) — exit 0; `portal.nousresearch.com`
  absent from product chunks except `DESIGN.md`.
- Tauri release builds (`cargo build --release --manifest-path desktop/tauri/Cargo.toml --features
  custom-protocol`) — exit 0 after user-device/remote fixes, renderer overlay additions, and
  cancel-exit-code fix.

## Published release and installed-binary verification

- Tag `v1.1.1-rs` on commit `7fba9d2` (PR #33 + CI fixture fixes #34/#35); workflows
  `build-release` (`52089245925`, gate + Linux + Windows) and `desktop` (`52089245861`, renderer +
  Tauri + release attach) green.
- Published release: `https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.1-rs`
  (`2026-12-27T09:48:14Z`); assets `hermex-windows-x64.zip` 34,423,060 bytes SHA-256
  `d0bd88e8254930361167e83ab14374a17386e0e435e376724d930b312b317264`,
  `hermex-linux-x64.tar.gz` 24,467,675 bytes, `hermes-agent-rs-linux-x64.tar.gz`,
  checksums + `SHA256SUMS`.
- Installed via `%LOCALAPPDATA%\Programs\Hermex\hermex.exe update --yes`: SHA verified, atomic
  replace 60,441,088 → 60,750,848 bytes (`hermex.exe.prev` kept). `hermex --version` →
  `Hermex v1.1.1 (2026.9.24) · stable · upstream Hermes Agent 064c0c9df2d1`.
- Installed binary live desktop (`HERMEX_HOME=%TEMP%\hermex-desktop-home`, CDP 9442): footer
  `client v1.1.1-rs / backend v1.1.1`; `/api/model/options?explicit_only=1&refresh=1` returned
  `openai-codex` `[gpt-6-luna, gpt-5.6-luna]`, `models_error:null`; OAuth ids
  `["hermex-router","openai-codex","qwen-oauth","minimax-oauth","xai-oauth","anthropic","claude-code"]`;
  `/api/portal` `coming_soon:true, provider:"hermex-router", portal_url:null`. Remote Homelab
  `murphy` via `device="user"` ran `echo HERMEX_INSTALLED_V111_OK` → chat showed
  `Ran 1 command · 5.4s · Your computer · HERMEX_INSTALLED_V111_OK`, UI responsive, heartbeat
  `healthy:true, reloads:0, stalls:0`.
- CI gate fixes folded in before the successful tag: `cargo fmt --all`, recorded parity version
  header `v1.1.1`, private 0700 temp dirs for the new Linux tests, 1.1.1 packaging/catalog
  expectations, `supports_video` fixture for v1.1.1 native video, updated release-workflow
  checksum assertion. Local reruns: `agent_media_v104` 15/15, `bundle_state_compat` 6/6,
  `nous_removed` 5/5, `provider_catalog` 6/6, `windows_packaging` 10/10, `packaging` 6/6
  (Linux CI), plus successful gate `cargo test --all-targets --locked --no-fail-fast --jobs 1`.

## Untested (Pargon-owned accounts / credentials only)

- Live third-party OAuth sign-in/authorization for Qwen, MiniMax, xAI, Anthropic, Claude Code and
  changing the OpenAI Codex account: requires Pargon's accounts/credentials and interactive
  consent. OpenAI Codex is already connected and exercised live; all other providers are visible
  in the catalog and their local Nous removal paths are tested.
- Azure Artifact Signing owner values (`ARTIFACT_SIGNING_ENDPOINT/ACCOUNT/PROFILE`,
  `AZURE_CLIENT_ID/TENANT_ID/SUBSCRIPTION_ID`): the repository-side signing wiring, unified
  desktop signing step, signature checks, and missing-config warnings are implemented and tested,
  but creating the Azure subscription/tenant, identity validation, and the six GitHub repo
  entries requires Pargon's Azure account (verified empty via `gh variable list`/`gh secret list`).
- Live purchase transactions in remote Hermes Account & Plan: the remote account screen renders
  its plan/card balances and local Account & Plan/Hermex Cloud actions are verified Hermex Router
  coming-soon placeholders with no official portal handoff; no real-money charge was executed.
