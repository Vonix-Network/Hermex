# Hermex v1.1.1 app functional sweep

Date: 2026-12-27 (Windows 11, Hermex `v1.1.1`, upstream Hermes Agent `v1.1.1` parity).
Method: one desktop instance kept alive (`HERMEX_HOME=%TEMP%\hermex-desktop-home`, CDP 9441) for all
UI checks; CLI sweep used an isolated `HERMEX_HOME=%TEMP%\hermex-sweep-home` fixture; gateway sweep
used the fixture gateway suites; remote checks used the saved Homelab SSH connection (`conn-2`,
`vibegonex@192.168.0.78`, profile `murphy`). No check was marked PASS from source inspection alone.

## Result summary

| Area | Result | Evidence |
| --- | --- | --- |
| CLI command/flag inventory | PASS | 73/73 real top-level commands answered `--help` with exit 0 (the only non-command token in help output is the `hermes`/`hermex` alias); key commands exercised below |
| CLI REPL slash commands | PASS | 32/32 slash commands in `/help` exercised in a mock-provider REPL fixture; `/skills` bare-command bug found and fixed (`src/cli/repl.rs`), rerun passes |
| Desktop screens | PASS | Chats, Agents, Connections, Hermex Market, Library, Routines, Inbox, Settings rendered live; no alerts except the intentional disabled public-catalog notice on Hermex Market |
| Settings | PASS | All 14 settings rows opened live; local Providers shows Hermex Router COMING SOON and no Nous; remote agent Providers preserves remote Nous; SSH Target installation is a 3-button toggle group |
| Providers / auth | PASS (local removal) | OAuth catalog: `hermex-router` first (`coming_soon`, `available:false`), then openai-codex, qwen-oauth, minimax-oauth, xai-oauth, anthropic, claude-code; no `nous`; `auth add nous`, `logout --provider nous`, `portal`, `setup --portal`, `cloud`, `debug share --nous` fail/return the migration/coming-soon message without contacting official endpoints |
| Model selection / refresh | PASS | `/api/model/options?explicit_only=1` → openai-codex `[gpt-6-luna, gpt-5.6-luna]`; picker selects GPT-5.6-Luna, sends a turn, Refresh repopulates; bad-auth home returns `models_error` + Retry in 11 ms |
| Gateway / JSON-RPC | PASS | `gateway` 1/1, `gateway_core` 16/16, `gateway_desktop` 8/8 (after updating the `config.set model` error-code assertion to the new 4002 domain), `gateway_methods` 6/6, `gateway_provider_turn` 20/20, `gateway_remaining` 5/5, `gateway_surfaces` 5/5, `gateway_surfaces2` 7/7, `gateway_vault` 3/3 |
| Remote execution (SSH) | PASS | Live remote agent (`murphy`, `conn-2`) ran `echo HERMEX_REMOTE_DEVICE_OK` with `device="user"`; desktop showed `Ran 1 command · 3.8s · Your computer · HERMEX_REMOTE_DEVICE_OK`; UI stayed responsive 24s+; heartbeat `healthy:true, reloads:0, stalls:0` |
| No repeated reloads | PASS | Tauri watchdog diagnostics-only; heartbeat file shows `reloads:0, stalls:0` across idle + remote-use checks |
| Official-fetch audit | PASS | `docs/HERMEX-OFFICIAL-FETCH-AUDIT.md`; live `/api/hermex/backend/status` reports `official_hermes_pulls:"disabled"`, notices disabled; remote `/api/hermes/update/check` returns neutral disabled response |

## CLI inventory and fixture execution

`hermex --version` → `Hermex v1.1.1 (2026.9.24) · stable · upstream Hermes Agent 064c0c9df2d1`
(source build reports `1.1.1`; earlier front-door hardcode `1.1.0` was fixed in
`src/cli/frontdoor.rs`).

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
- Gateway suites: `gateway` 1/1, `gateway_core` 16/16, `gateway_desktop` 8/8, `gateway_methods`
  6/6, `gateway_provider_turn` 20/20, `gateway_remaining` 5/5, `gateway_surfaces` 5/5,
  `gateway_surfaces2` 7/7, `gateway_vault` 3/3 — 71/71, all pass.
- `node --test desktop/bridge/desktop-bridge.test.mjs` — pass, 0 fail.
- Tauri release builds (`cargo build --release --manifest-path desktop/tauri/Cargo.toml --features
  custom-protocol`) — exit 0 after user-device/remote fixes and after bridge version embed.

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

## Untested (Pargon account / decision only)

- Live third-party OAuth sign-in/authorization for Qwen, MiniMax, xAI, Anthropic, Claude Code and
  changing the OpenAI Codex account: requires Pargon's accounts/credentials and interactive
  consent. OpenAI Codex is already connected and exercised live; all other providers are visible
  in the catalog and their local Nous removal paths are tested.
- Live billing/plan/credits purchase actions in Account & Plan and live Hermex Cloud provisioning:
  require Pargon's Hermex account/payment and the not-yet-configured Hermex backend; the screens
  render and the local placeholders/disabled states were verified.
