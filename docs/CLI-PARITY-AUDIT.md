> **Status note (24 Dec 2026):** this audit is the backlog for `docs/CLI-PARITY-BACKLOG.md`. Wave 1 (bare → chat, top-level/chat flags accepted, line-editor TUI with clear/banner/history/completion/exit summary, Windows VT enable, brand prompt, tests + Windows smoke) is implemented on branch `feat/cli-1to1-parity`; the "no code was changed" line at the bottom is historical from the investigation only.

# Hermex vs Hermes CLI parity audit (Windows focus)

Repo: `Vonix-Network/Hermex` · audited commit: `feat/gpui-native-gui` @ `07327dd` (CLI sources identical to
`origin/main` @ `8e8375b` and to the released tag `v1.1.0-p1-rs` @ `a841b2f` except the Windows
`--version` rebrand added on `main` after the release).
Oracle: Hermes Agent v1.1.0 (`/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`,
commit `064c0c9df2d1`). Method: mechanical registry/flag diff + real Linux binary probes (debug build of
`07327dd`, isolated `HERMEX_HOME`) + PTY capture; Windows-specific conclusions come from source/packaging
(crate has zero Win32 console calls and no `windows-*` dependency).

## TL;DR

1. **Bare `hermex` does NOT open chat.** It prints one line — `Use \`hermes --help\` for help. Commands: …`
   (stale, incomplete list, wrong product name) — and exits 0. Hermes bare runs `_default_to_chat(args)`
   → interactive prompt_toolkit TUI. Root cause: `Command` is `Option<Command>` and
   `execute()` maps `None => Ok(help_text())` (`src/cli.rs:866, 2529-2532`).
2. **`hermex chat` is a line-oriented REPL, not a TUI.** `stdin.lock().lines()` loop with a `hermes> `
   prompt: no startup console clear, no banner, no raw-mode line editor, no arrow-key history/completion,
   no Ctrl-L redraw, no markdown/spinner/status bar, no exit summary. Verified in a PTY: startup bytes were
   exactly `b'hermes> '`; pressing Up-arrow sent literal `^[[A` to the model (`mock: \x1b[A`).
   `/clear` emits `\x1b[2J\x1b[H` only when stdout is a TTY; no `\x1b[3J` scrollback clear; no Windows
   console mode setup at all, so on legacy conhost (plain PowerShell) ANSI sequences can render literally.
3. **Top-level flags advertised by `hermex --help` mostly fail.** `hermex --resume latest`, `--tui`, `-c`,
   `-m X`, `--provider X`, `--reasoning high`, `-t`, `-s`, `--in`, `--yolo`, `--checkpoints`, `--safe-mode`,
   `--ignore-rules`, `--accept-hooks` all exit 2 with clap's `error: unexpected argument`. Only
   `-z/-q/--query-file/--json` one-shot paths are normalised; `-m/--provider/--base-url/--resume` work only
   alongside `-z`/piped query. `chat --tui` / `chat --reasoning` likewise exit 2 despite `chat --help`
   listing them (the help text is the captured oracle text, served verbatim by
   `src/cli/frontdoor.rs`, so it advertises flags clap rejects).
4. **Command surface: 32/73 top-level commands wired, 41 refused** with an argparse-shaped exit-2 refusal
   (`src/cli/families.rs`). Refused includes `auth`, `login`, `logout`, `moa`, `fallback`, `portal`, `proxy`,
   `console`, `backup`, `import`, `bundles`, `webapp`, `serve`, `send`, `security`, `migrate`, `pairing`,
   `lsp`, `codex-runtime`, `uninstall`. Many wired ones are partial (`dashboard --status/--stop` errors,
   `setup` non-interactive only, `update` check/plan only, `skills` hub refuses, `tools list`/`plugins list`
   replay oracle failure transcripts).
5. **Chat flags: 17 accepted vs 33 in oracle chat help.** Missing: `--image`, `-t/--toolsets`,
   `--reasoning`, `-s/--skills`, `--api-key`, `-v`, `--no-restore-cwd`, `--in`, `-c/--continue`,
   `--create-if-missing`, `--accept-hooks`, `--checkpoints`, `--max-turns`, `--run-budget`, `--yolo`,
   `--pass-session-id`, `--ignore-rules`, `--safe-mode`, `--source`, `--tui`, `--native`, `--cli`, `--dev`.
   Port-only extras: `--tools`, `--json`, `--repl`, `--max-tool-*`, `--tool-scope`.
6. **Slash commands: 17 in Hermex REPL vs 84 CLI-available in Hermes** (`hermes_cli/commands.py`, 91 total,
   7 gateway-only). Hermex has `/help /exit /quit /clear /history /model /models /sessions /resume /new
   /status /doctor /update /config /version /memory /skills`. No `/reasoning /toolsets /compress /rollback
   /save /usage /title /branch /undo /redraw /steer /stop /bg /queue /yolo /skin /worktree …`.
7. **Brand/Windows release defects.** Released `v1.1.0-p1-rs` has no `brand.rs`: on Windows
   `hermex.exe --version` prints `Hermes Agent v1.1.0 … Install directory:
   /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0`, `Install method: git`,
   `Python: 3.14.9`, `OpenAI SDK: 2.54.0`. `main` fixed only the Windows `--version` line (D30, merged
   after release). Prompt is `hermes> `, `/version` prints `hermes 1.1.0`, bare output says `hermes --help`.
   Windows packaging also gives no chat launcher: `Hermex` shortcut → `hermex-desktop.exe`; `Hermex CLI`
   shortcut → `start-hermex.cmd` → `hermex.exe dashboard --port 9120` hidden + browser. Nothing opens chat;
   double-clicking `hermex.exe` flashes a console with the one-line help and closes.

## Evidence log (commands actually run)

```
$ hermex                     → Use `hermes --help` for help. Commands: chat, config, …        exit 0
$ hermex --resume latest     → error: unexpected argument '--resume' found                    exit 2
$ hermex --tui               → error: unexpected argument '--tui' found                       exit 2
$ hermex -c                  → error: unexpected argument '-c' found                          exit 2
$ hermex chat --tui          → error: unexpected argument '--tui' found                       exit 2
$ hermex chat --reasoning h  → error: unexpected argument '--reasoning' found                 exit 2
$ hermex chat  (no provider) → error: provider: no provider is configured; pass --provider mock  exit 1
$ hermex -z "hi" --provider mock → mock: hi                                                   exit 0
$ hermex acp                 → usage block + "'acp' is not available in this port: …"         exit 2
$ hermex dashboard --status  → error: dashboard --stop/--status is not available …            exit 1
$ hermex --version           → Hermes Agent v1.1.0 … /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.0 … Python: 3.14.9
PTY `hermex chat --provider mock`:
  startup bytes = b'hermes> '          (no ESC[2J, no ESC[3J, no banner)
  Up-arrow then Enter → agent received literal ESC[A ("mock: ^[[A")
  /clear → b'\x1b[2J\x1b[H' then prompt on same line (no banner/newline)
```

Upstream references: `hermes_cli/main.py:3013 _default_to_chat`, `:3128-3130`; `hermes_cli/cli_info_mixin.py:167
show_banner() → self.console.clear()`; `cli.py:1841 cli.show_banner()`, `cli.py:1457 run()` builds a
prompt_toolkit `Application` (layout, key bindings, spinner thread, patch_stdout); `hermes_cli/cli_tui_mixin.py:2136
TextArea(multiline, FileHistory(~/.hermes_history), ThreadedCompleter, AutoSuggestFromHistory, CompletionsMenu)`;
`hermes_cli/cli_session_mixin.py:1189 _print_exit_summary(clear_screen=True)`; `hermes_cli/stdio.py:47
configure_windows_stdio()` (UTF-8 console code page + stream reconfigure); `hermes_cli/main_tui_launch.py:589`
default interface = classic CLI (TUI only with `--tui`/config).

## Part 1 — Bare `hermex` (root cause + fix)

**What Hermes does:** `main()` → `if args.command is None: _default_to_chat(args)` → `cmd_chat` →
classic prompt_toolkit REPL (or Ink TUI when `display.interface: tui` / `--tui`). Startup clears the screen
and draws the banner; on fresh profiles it shows the first-run setup prompt instead of erroring; exiting
clears the screen and prints session id/resume hint/duration/message counts.

**What Hermex does:** `parse()` → clap `Cli { command: None }` → `execute()` → `None => Ok(help_text())`
(`src/cli.rs:866`). `help_text()` (2529-2532) is a hand-written one-liner naming `hermes` and listing 29
commands (not the 73 advertised by `--help`). Exit 0. Additional consequences:
- Bare + top-level flags (`--resume/-r`, `--continue/-c`, `--tui`, `-m`, `--provider`, `-t`, `--reasoning`,
  `-s`, `--in`, `--yolo`, `--checkpoints`, `--safe-mode`, `--ignore-rules`, `--accept-hooks`,
  `--pass-session-id`, `--usage-file`, `--cpu-profile`) fail in clap with exit 2 because `Cli` declares only
  `-p/--profile` and `--ignore-user-config`. The front-door only allowlists these names to render `--help`.
- The only accepted bare forms are `--help/-h`, `--version/-V`, `-p`, `--ignore-user-config`, and
  one-shot queries (`-z/--oneshot`, `-q`, `--query-file`, `--json`, optional `-m/--provider/--base-url/--resume`;
  piped stdin with no query is rewritten to `chat --query --quiet` by `src/cli/oneshot.rs`).
- On Windows there is no terminal launcher that starts chat; double-click closes immediately.

**Fix (small, covered by new unit/integration tests):**
1. Add top-level clap fields (or a pre-clap mapping in `oneshot::normalize`) for the upstream top-level
   options; `Command::None` should construct `ChatArgs` and dispatch to `chat()` (equivalent of
   `_default_to_chat`), carrying `-m/--model`, `--provider`, `--base-url`, `-r/--resume`, `-c/--continue`,
   `--tui` (map to REPL/TUI selection or explicit unsupported error), `--reasoning`, `-t`, `-s`, etc.
   Keep piped-stdin → one-shot normalisation; keep `--help/-h` and `--version` unchanged.
2. Replace `help_text()` with a real fallback only for truly unknown/malformed invocations; stop printing
   `hermes --help` and the stale 29-command list. If a bare invocation arrives on non-TTY stdin with no
   data, mirror Hermes' guidance instead of dumping a line (or start the REPL when `--repl`/TTY).
3. Tests: add `tests/cli.rs` cases — bare argv starts chat (assert `--provider mock --repl` prompt path and
   that the bare stdout is not the old help line); `--resume`/`-c`/`--tui` parse instead of clap-error;
   Windows smoke (`scripts/harness/windows-install-smoke.ps1`) pipes `/exit` with `--provider mock` into
   `hermex.exe` and expects the chat prompt + exit 0.
4. Windows installer: change `Hermex CLI` shortcut / `start-hermex.cmd` to open a visible console running
   `hermex.exe` (chat) — or add a separate `Hermex Chat` shortcut — and keep the browser dashboard as its
   own shortcut. This is what makes "typing Hermex" behave as expected for desktop users.

## Part 2 — `hermex chat` vs Hermes chat TUI

| Aspect | Hermes (classic CLI, default) | Hermex (`src/cli/repl.rs`) | Gap |
|---|---|---|---|
| Startup screen | `show_banner()` → `console.clear()` + welcome banner (compact on narrow terminals), first-run setup guard | Prints `hermes> `; no clear, no banner, no setup guard (errors if no provider) | Critical |
| Console clear / Windows | Rich console + prompt_toolkit Win32/VT handling; `configure_windows_stdio()` sets UTF-8 code page/streams | Only `/clear` emits `\x1b[2J\x1b[H` when stdout TTY; no `\x1b[3J`; zero Win32 console calls, no VT enable, no code-page/UTF-8 setup | Critical (legacy conhost prints escapes literally) |
| Input editing | prompt_toolkit `TextArea` (multi-line up to 8 rows, wrap, placeholder, completions menu, auto-suggest) | `stdin.lock().lines()` — cooked-mode line read | Critical |
| History | `FileHistory(~/.hermes_history)`, Up/Down navigation, auto-suggest from history | File saved/loaded (`~/.hermes_history`, 1000 entries) but **no way to recall it interactively**; Up-arrow sends `^[[A` as prompt text (verified) on POSIX-like TTYs | Critical |
| Completion | Slash-command + `@file` fuzzy completer, subcommand hints, `complete_while_typing` | None | High |
| Rendering | Spinner, status bar/bottom toolbar, markdown + streaming renderer, tool previews, diff, syntax, skin theming | Raw text deltas; reasoning wrapped in `\x1b[2m…\x1b[0m` if TTY; `[tool] name` / `[tool result] name: …`; no markdown/spinner/theme | High |
| Keys | Ctrl-C cancel turn / exit, Ctrl-D exit, Ctrl-L redraw, Esc/Esc rewind, Alt+Enter newline, bracketed paste, mouse/focus in TUI, resize recovery | Ctrl-C cancels turn via tokio watcher (prints `^C cancelling turn`); Ctrl-D/Ctrl-Z EOF; no Ctrl-L, no paste handling, no resize, no raw mode | High |
| Exit | Clears screen + scrollback, prints exit summary (session id, title, duration, messages, tokens, resume hint) | Silent exit; `/exit` or EOF only | Medium |
| Slash commands | 84 CLI-available (91 registry, 7 gateway-only): session/context/config/tools/skills/plugins/voice/theme/queue/goal … | 17: `/help /exit /quit /clear /history /model /models /sessions /resume /new /status /doctor /update /config /version /memory /skills` | High |
| Flags | 33 flags (see table) incl. `--tui`/`--cli`/`--native`, `--continue/-c`, `--resume/-r`, `--reasoning`, `-t`, `-s`, `--yolo`, `--max-turns`, `--run-budget`, `--source`, `--image` | 17 accepted; many upstream flags rejected by clap (exit 2) despite `--help` advertising them | High |
| Provider missing | First-run setup guard (prompts `Run setup now?`) | `error: provider: no provider is configured; pass --provider mock …` exit 1 | Medium |
| Prompt/brand | `❯` skin prompt, model/status chrome | Literal `hermes> ` (wrong brand; no model/context indicator) | Medium |

**Root causes:**
1. `src/cli/repl.rs:24-237` is a plain line loop; `Cargo.toml` has no terminal UI dependencies (`crossterm`,
   `ratatui`, `rustyline`, `reedline`, `prompt_toolkit` equivalent) and no Windows console crate. There is
   no raw-mode/ANSI/key-event layer to build clear/redraw/history/completion on.
2. `execute()` has no default-chat path (Part 1) so the only entry to chat is `hermex chat` / `--repl`.
3. `src/cli/frontdoor.rs` serves captured oracle help text verbatim for `--help`, while `clap` only knows
   the smaller Hermex `ChatArgs`; the help surface therefore over-promises flags and command options.
4. Windows has no console bootstrap: no `ENABLE_VIRTUAL_TERMINAL_PROCESSING`, no UTF-8 code page, no
   Win32 output path. `std::io::stdout` writes escapes literally on legacy conhost; Windows Terminal /
   ConPTY copes, plain PowerShell/cmd does not.

**Fix plan for chat (ordered by impact):**
1. **Startup/exit chrome (small, no new deps):** when stdout+stdin are TTYs, emit clear screen
   (`\x1b[2J\x1b[3J\x1b[H`) and a compact banner (model, provider, profile home, cwd, tools count/tip) at
   start; clear + print exit summary (session id, title, message count, duration, `Resume: hermex --resume
   <id>`) at exit. Add `/clear` scrollback clear + banner repaint. Gate on TTY so `--repl` scripted tests and
   piped `-q` stay byte-stable.
2. **Line editor + history + completion (new dependency):** replace the `lines()` loop with `rustyline`
   (Windows console + POSIX TTY support, history in `~/.hermes_history`, completion callbacks for slash
   commands and `@file` paths; Ctrl-C at prompt = cancel message, inside turn = cancel token; Ctrl-D exit;
   Ctrl-L redraw). Keep a non-TTY fallback loop for `--repl` and scripted tests. Cover with PTY/integration
   tests where possible; Rustyline's `Config::builder()` and history file path must stay compatible with the
   existing history format.
3. **Windows console bootstrap:** on Windows enable `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on stdout/stderr
   (through `crossterm`/`rustyline`'s safe wrappers — `unsafe_code = "forbid"` means no raw Win32 calls),
   set console output code page to UTF-8 and keep `WriteConsoleW`-safe output; handle Ctrl-C via console
   signals cleanly (tokio handler already exists). Add a CI Windows smoke that runs a real console or at
   least asserts the binary's VT-enable path compiles/links and a piped session works.
4. **Slash command parity (phase 2):** bring the high-frequency upstream commands into `handle_slash`:
   `/reasoning [level]`, `/toolsets`, `/compress`, `/rollback`, `/save`, `/usage`, `/title`, `/branch`,
   `/undo`, `/redraw`, `/stop`, `/model` picker, `/skin`, `/worktree`, `/yolo`, `/verbose`; delegate
   unimplemented ones to a consistent `Unknown/not available` message rather than silently accepting.
5. **Chat flag parity:** either plumb upstream flags into `ChatArgs` (model/provider/base-url already exist
   internally; add `--reasoning`, `--toolsets`, `--skills`, `--api-key`, `--verbose`, `--continue/-c`,
   `--max-turns`, `--run-budget`, `--yolo`, `--image`, `--in`, `--no-restore-cwd`, `--ignore-rules`,
   `--safe-mode`, `--source`, `--tui`/`--cli`/`--native` as explicit "not available in this candidate" or
   mapped behaviors) or stop advertising them in `chat --help` (the captured help is oracle text; better to
   implement/map, or add a clear refusal instead of clap's generic error). In all cases no advertised flag
   should die with `unexpected argument`.
6. **First-run guard + branding:** when no provider is configured, print Hermes-style setup guidance and
   offer `setup` instead of a terse provider error; rename the prompt/help/`/version` strings for Hermex on
   Windows (or everywhere once the CLI parity corpus is re-baselined for the Hermex brand). Ship as a patch
   release so Windows users get the D30 rebrand already on `main` (or `--version` continues leaking the
   Linux oracle path and `Python: 3.14.9`).

## Part 3 — Top-level command parity (73 oracle commands)

Wired = clap command or wired family; refused = `src/cli/families.rs` refusal (exit 2, argparse-shaped
usage block + `'x' is not available in this port: …`). Severity: Critical = primary chat surface;
High = core setup/auth/workflow command missing; Medium = partially wired or secondary ops; Low = niche or
near-full. (Port-owned extras not in upstream help: `models`, `pm`, `providers`.)

| Command | Hermes v1.1.0 | Hermex (v1.1.0-p1-rs / main) | Severity | Notes |
|---|---|---|---|---|
| `chat` | Interactive chat with the agent | wired (partial) | Critical | line-oriented REPL: no clear/banner/line-editor; see Part 2 |
| `model` | Select default model and provider | wired (partial) | Low | show/set route only (no interactive picker) |
| `moa` | Configure Mixture of Agents provider/model slots | refused (exit 2) | High | Mixture-of-Agents provider configuration |
| `fallback` | Manage fallback providers (tried when the primary model fails) | refused (exit 2) | High | fallback provider chain store and live check |
| `worktree` | Audit and reclaim accumulated git worktrees and merged bran... | wired (partial) | Low | list/audit/prune/restore/archive/space wired |
| `browser` | Real-profile browsing helpers (close a browser locking its ... | refused (exit 2) | Low | real-profile browser control and sign-in export |
| `secrets` | Manage external secret sources (Bitwarden, 1Password) | wired (partial) | Medium | list configured sources; Bitwarden/1Password setup refuses |
| `egress` | Manage the iron-proxy egress credential-injection firewall | refused (exit 2) | Medium | iron-proxy egress firewall manager |
| `migrate` | Move over from another agent, or migrate retired models and... | refused (exit 2) | High | foreign-agent import/migration |
| `codex-runtime` | Manage the optional codex app-server runtime (migrate MCP c... | refused (exit 2) | High | codex app-server runtime management |
| `gateway` | Messaging gateway management | wired (partial) | Medium | explicit local gateway + provider turns; not the full messaging gateway |
| `proxy` | Local OpenAI-compatible proxy to OAuth providers | refused (exit 2) | High | local OpenAI-compatible OAuth proxy |
| `lsp` | Language Server Protocol management | refused (exit 2) | High | LSP server management |
| `setup` | Interactive setup wizard | wired (partial) | Medium | non-interactive preflight; interactive wizard and `--reset` refuse |
| `whatsapp` | Set up WhatsApp integration | refused (exit 2) | Medium | WhatsApp integration setup |
| `whatsapp-cloud` | Set up WhatsApp Business Cloud API integration | refused (exit 2) | Medium | WhatsApp Business Cloud API setup |
| `slack` | Slack integration helpers (manifest generation, etc.) | refused (exit 2) | Medium | Slack app manifest generation |
| `send` | Send a message to a configured platform (scripts, cron jobs... | refused (exit 2) | High | outbound platform message delivery |
| `logout` | Clear authentication for an inference provider | refused (exit 2) | High | provider logout/credential clearing |
| `auth` | Manage pooled provider credentials | refused (exit 2) | High | pooled provider credential store (OAuth, device flow, priority, cooldowns) |
| `status` | Show status of all components | wired (partial) | Low | profile/config/state summary wired |
| `pause` | Emergency stop: pause cron/kanban dispatch and new gateway ... | refused (exit 2) | Medium | emergency stop across cron/kanban/gateway |
| `resume` | Lift the emergency stop set by `hermes pause` | refused (exit 2) | Medium | emergency-stop resume (requires the pause store) |
| `cron` | Cron job management | wired (partial) | Low | local cron job store (cronjob_manage); scheduler flags partial |
| `webhook` | Manage dynamic webhook subscriptions | wired (partial) | Medium | only `pending`/`flush` are wired; other webhook subcommands refuse |
| `peer` | Bot-to-bot DMs across machines (peer Hermes gateways) | refused (exit 2) | Medium | peer bot-to-bot DM registry |
| `portal` | Set up Nous Portal (login, model pick, Tool Gateway); see a... | refused (exit 2) | High | Nous Portal login/model picker/tool gateway |
| `kanban` | Multi-profile collaboration board (tasks, links, comments) | wired (partial) | Medium | init/list only; other board verbs refuse |
| `project` | Manage projects (named, multi-folder workspaces) | wired (partial) | Low | list/create/show/switch; desktop project store subset |
| `hooks` | Inspect and manage shell-script hooks | wired (partial) | Medium | list parses hooks + consent allowlist; test/revoke/doctor refuse |
| `doctor` | Check configuration and dependencies | wired (partial) | Medium | bounded local preflight; `--fix`/`--live` refuse |
| `verify` | Detect a project's run recipe and smoke-test it | wired (partial) | Medium | recipe detect/manifest/run/start; compose recipes + evidence ledger not ported |
| `security` | Supply-chain audit (OSV.dev) for venv, plugins, and MCP ser... | refused (exit 2) | High | OSV supply-chain audit |
| `approvals` | Approval-prompt tools (mine history into allowlist proposals) | refused (exit 2) | Low | approval-history mining and allowlist proposals |
| `dump` | Dump setup summary for support/debugging | wired (partial) | Low | profile/config/env/cron/skills summary wired |
| `debug` | Debug tools — upload logs and system info for support | refused (exit 2) | Medium | debug report upload/delete service |
| `backup` | Back up Hermes home directory to a zip file | refused (exit 2) | High | Hermes home backup archive writer |
| `checkpoints` | Inspect / prune / clear ~/.hermes/checkpoints/ | wired (partial) | Low | list/status over checkpoint dir; prune/clear refuse |
| `import` | Restore a Hermes backup from a zip file | refused (exit 2) | High | backup restore (zip import) |
| `cloud` | Copy this computer's agents into a Hermes Cloud machine | refused (exit 2) | Medium | Hermes Cloud agent transfer API |
| `config` | View and edit configuration | wired (partial) | Low | show/get/set/unset/path/env-path/check/edit/migrate wired |
| `skin` | List, switch, and tweak skins | wired (partial) | Low | list/use/set wired |
| `console` | Open the safe Hermes command console | refused (exit 2) | High | safe interactive command console |
| `pairing` | Manage DM pairing codes for user authorization | refused (exit 2) | High | DM pairing-code store |
| `skills` | Search, install, configure, and manage skills | wired (partial) | Medium | local list/show; hub install/update/other verbs refuse |
| `bundles` | Create, list, and manage skill bundles (aliases for multipl... | refused (exit 2) | High | skill-bundle store |
| `machines` | Add, list, and test saved machines (shared with Desktop and... | wired (partial) | Medium | list/add/test subset |
| `plugins` | Manage and validate plugins | wired (partial) | Medium | manifest/validate/plan; `plugins list` replays the oracle failure transcript |
| `curator` | Background skill maintenance (curator) — status, run, pause... | refused (exit 2) | Medium | background skill curator store and ledger |
| `pets` | Browse, install, and select petdex animated pets | refused (exit 2) | Low | petdex animated pets |
| `clipboard` | Read this machine's clipboard (device-local) | refused (exit 2) | Low | device clipboard image access |
| `memory` | Configure external memory provider | wired (partial) | Low | list/show/add/remove/search subset |
| `tools` | Configure which tools are enabled per platform | wired (partial) | Medium | `tools list` replays the oracle failure transcript; port catalogue via `--json`; one bounded call |
| `computer-use` | Manage the Computer Use (cua-driver) backend (macOS/Windows... | refused (exit 2) | Low | screen capture/input automation (computer-use) |
| `mcp` | Manage MCP server connections | wired (partial) | Medium | declarative status/activation plan; no add/install/remove lifecycle |
| `connectors` | Manage hosted app connectors and their accounts | refused (exit 2) | Medium | connector account registry and OAuth connect flows |
| `connector-transfer` | Process a Desktop file transfer from standard input | refused (exit 2) | Medium | connector transfer between installs |
| `sessions` | Manage session history (list, rename, export, prune, delete) | wired (partial) | Low | list/path/browse/export/repair (subset of upstream verbs/flags) |
| `insights` | Show usage insights and analytics | refused (exit 2) | Medium | usage insights aggregation |
| `usage` | Show account rate-limit windows (the /usage block) without ... | refused (exit 2) | Medium | metered usage aggregation |
| `monitoring` | Inspect gateway monitoring (health & diagnostics export) | refused (exit 2) | Medium | monitoring status backend |
| `vault` | Manage the local encrypted autofill vault (add/list/rm cred... | refused (exit 2) | Medium | local secret vault store |
| `update` | Update Hermes Agent to the latest version | wired (partial) | Medium | check/plan preflight; live apply refuses |
| `uninstall` | Uninstall Hermes Agent | refused (exit 2) | High | uninstall/data-removal workflow |
| `acp` | Run Hermes Agent as an ACP (Agent Client Protocol) server | refused (exit 2) | Low | Agent Client Protocol server integration |
| `profile` | Manage profiles — multiple isolated Hermes instances | wired (partial) | Medium | list/use/create/show only (no delete/rename/describe/transfer) |
| `completion` | Print shell completion script (bash, zsh, or fish) | wired (partial) | Low | static bash/zsh/fish scripts; no nested-flag completion |
| `dashboard` | Start the web UI dashboard (deprecated) | wired (partial) | Medium | foreground server only; `--status`/`--stop` error out (exit 1) |
| `serve` | Start the Hermes backend server (headless; powers the deskt... | refused (exit 2) | High | headless web server |
| `webapp` | Open the Hermes Desktop workspace in a browser | refused (exit 2) | High | web app build/registration server |
| `desktop` | Build and launch the native desktop app | wired (partial) | Low | builds/launches native desktop app (Tauri/GPUI); Windows kit ships hermex-desktop.exe |
| `logs` | View and filter Hermes log files | wired (partial) | Medium | profile log surface; `--follow` refuses |
| `prompt-size` | Show a byte breakdown of the system prompt + tool schemas | wired (partial) | Low | system-prompt + tool-schema byte breakdown wired |

Counts: 32 wired / 41 refused; severity Critical 1, High 19, Medium 33, Low 20.

### Top-level flags

| Flag (Hermes v1.1.0) | Hermex |
|---|---|
| `-h/--help`, `--version/-V` | supported (oracle-captured text; Windows `--version` brand fix only on `main`, not in released tag) |
| `-p/--profile`, `--ignore-user-config` | supported (clap globals) |
| `-z/--oneshot PROMPT` | supported (normalised to `chat -q --quiet`); `-q`/`--query-file` are port forms |
| `--usage-file`, `--cpu-profile` | **rejected by clap** (exit 2) |
| `-m/--model`, `--provider`, `--base-url` (port), `-r/--resume` | only with `-z`/piped query; bare or after `chat` rejected at top level |
| `--reasoning`, `-t/--toolsets`, `-s/--skills` | **rejected** at top level and on `chat` |
| `--no-restore-cwd`, `--in`, `--continue/-c` | **rejected** |
| `--worktree/-w` | top-level rejected; `chat -w` parses but returns "worktree chat sessions unsupported" |
| `--accept-hooks`, `--pass-session-id`, `--checkpoints`, `--ignore-rules`, `--safe-mode` | **rejected** |
| `--yolo` | **rejected** |
| `--tui`, `--native/--tui-native`, `--cli`, `--dev` | **rejected** (no TUI surface exists) |
| `--json` (port-only) | supported on one-shot |

### `chat` flags (33 oracle vs 17 Hermex)

Accepted by Hermex: `-q/--query`, `--query-file`, `--oneshot`, `-Q/--quiet`, `--json`*, `-m/--model`,
`--provider`, `--base-url`, `--format {text,stream-json}`, `--resume/-r`, `--tools`*, `--max-tool-rounds`*,
`--max-tool-calls`*, `--tool-scope`*, `--tool-timeout-ms`*, `--repl`*, `-w/--worktree` (parses, refuses).
Missing / rejected: `--image`, `-t/--toolsets`, `--reasoning`, `-s/--skills`, `--api-key`, `-v/--verbose`,
`--no-restore-cwd`, `--in`, `-c/--continue`, `--create-if-missing`, `--accept-hooks`, `--checkpoints`,
`--max-turns`, `--run-budget`, `--yolo`, `--pass-session-id`, `--ignore-rules`, `--safe-mode`, `--source`,
`--tui`, `--native`, `--cli`, `--dev`. (*port-only.)

### Slash commands

Hermes registry: 91 `CommandDef`s (84 CLI-available, 7 gateway-only: `approve deny mute restart sethome
start topic`). Hermex REPL: 17 (`/help /exit /quit /clear /history /model /models /sessions /resume /new
/status /doctor /update /config /version /memory /skills`), plus `/version` not in `/help` text.
No tab completion and no `/redraw`/`/stop`/`/compress`/`/rollback`/`/usage`/`/title`/`/branch`/`/save`/
`/undo`/`/steer`/`/queue`/`/bg`/`/skin`/`/reasoning`/`/toolsets`/`/voice`/`/diff`/`/plan`/`/goal`/`/loop`.

## Part 4 — Fix plan ordered by user impact

**P0 — immediate UX (Windows user typing `hermex`)**
1. Bare `hermex` defaults to chat (mirror `_default_to_chat`), accepting upstream top-level flags instead of
   clap "unexpected argument"; stop printing the stale `help_text()` line (`src/cli.rs:866,2529`).
2. Chat startup clear + compact banner + exit summary; `/clear` clears scrollback + repaints banner.
3. Windows console bootstrap: VT processing enable + UTF-8 code page (safe crate wrappers; no `unsafe`),
   so ANSI clear/colors work in classic PowerShell/cmd, not only Windows Terminal.
4. Real line editor: arrow-key history, slash/file completion, Ctrl-C/Ctrl-L/Ctrl-D, bracketed paste,
   multi-line — replace `stdin.lock().lines()` in `src/cli/repl.rs`. Keep non-TTY `--repl` scripted path.
5. Branding on Windows: prompt/help/`/version` Hermex; release the `main` Windows `--version` fix (current
   tag leaks `/home/vibegonex/…` and `Python: 3.14.9`); add a `Hermex Chat` / retarget `Hermex CLI`
   Start-menu shortcut to `hermex.exe` chat.
6. Tests: bare-invocation tests in `tests/cli.rs` (no longer pinned anywhere today — no test asserts the
   old help line, so this is low-risk); PTY/scripted REPL tests; extend
   `scripts/harness/windows-install-smoke.ps1` with a chat smoke (`--provider mock`, piped `/exit`, expect
   prompt + exit 0) and branded `--version`; `scripts/parity/diff-cli.py` re-check 18/18 (do not change
   oracle-captured help bytes on Linux without re-recording).

**P1 — chat surface parity**
7. Wire or explicitly refuse the 23 unsupported chat flags so `chat --help` never advertises a flag that
   clap rejects; add first-run setup guard when no provider is configured.
8. Grow the slash-command set (high-frequency list above) and add completion for them.
9. Chat rendering parity: markdown/streaming formatting, spinner, tool preview truncation already present;
   add ANSI theme from skins (`src/skin.rs`) and model/context status line.

**P2 — remaining command surface**
10. Highest-value refused commands for Windows users: `auth`/`login`/`logout` (provider credential pool),
    `moa`/`fallback` (fallback providers), `backup`/`import`, `portal`/`proxy`, `webapp`/`serve`, `console`,
    `send`, `pause`/`resume`, `security`, `bundles`, `pairing`, `lsp`/`codex-runtime`, `uninstall`.
11. Fill partial wired commands: `dashboard --status/--stop`, `setup` interactive wizard, `update` apply,
    `skills` hub install/update, `tools list` (currently replays oracle failure), `plugins list`,
    `sessions` remaining verbs, `profile` lifecycle verbs, `kanban` remaining verbs, `webhook` store.

## Changelog

No code was changed by this audit (investigation only), so no CHANGELOG entry. When the P0 items land,
add a CHANGELOG entry under `## Unreleased` (CLI parity → default chat / Windows TUI / branding) and bump
the patch release tag (`v1.1.0-p2-rs`).
