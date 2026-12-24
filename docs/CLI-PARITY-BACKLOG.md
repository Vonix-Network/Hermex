# CLI 1:1 parity program (owner order: Pargon, 24 Dec 2026)

"1:1 commands and usage of the products, apart from a name change, there is 0 difference."
Backlog source: `docs/CLI-PARITY-AUDIT.md` (Hermes v1.1.0 oracle vs Hermex `v1.1.0-p1-rs` / `main`).
Lands through PRs + CI gates + CHANGELOG; no direct pushes to `main`.

## Wave 1 — landed on `feat/cli-1to1-parity` (this PR)

- [x] **CP-01 bare `hermex` defaults to chat** (`src/cli.rs`): `Command::None` builds a default
  `ChatArgs` from top-level flags and calls `chat()` (mirrors upstream `_default_to_chat`); the
  stale one-line `Use \`hermes --help\` …` `help_text()` dump is removed. Piped non-empty stdin
  keeps the one-shot normalisation (`src/cli/oneshot.rs`); `hermex -z/--oneshot` unchanged.
- [x] **CP-02 top-level upstream flags accepted** (`src/cli.rs`, `src/cli/frontdoor.rs`,
  `src/cli/families.rs`): `-m/--model`, `--provider`, `--base-url`, `--reasoning`,
  `-t/--toolsets`, `-s/--skills`, `-r/--resume`, `-c/--continue [NAME]`, `--worktree/-w`,
  `--no-restore-cwd`, `--in`, `--accept-hooks`, `--pass-session-id`, `--checkpoints`, `--yolo`,
  `--ignore-rules`, `--safe-mode`, `--source`, `--tui`, `--native/--tui-native`, `--cli`, `--dev`,
  `--usage-file`, `--cpu-profile` (+ port `-q/--query-file/--json` one-shot paths).
  `-c/--continue` resolves most-recent / id / title / unique prefix to a resume id.
- [x] **CP-03 `chat` upstream flags accepted** (`ChatArgs`): `--image`, `-t/--toolsets`,
  `--reasoning` (validated against none/minimal/low/medium/high/xhigh/max/ultra/persistent),
  `-s/--skills` (repeat or comma), `--api-key`, `-v/--verbose`, `--no-restore-cwd`, `--in`,
  `-c/--continue`, `--create-if-missing`, `--accept-hooks`, `--checkpoints`, `--max-turns`,
  `--run-budget`, `--yolo`, `--pass-session-id`, `--ignore-rules`, `--safe-mode`, `--source`,
  `--tui`, `--native/--tui-native`, `--cli`, `--dev`. `--max-turns` maps to the tool-round cap and
  `--run-budget` to the per-turn deadline when the tool loop runs; `--in` changes directory;
  `--safe-mode` implies `--ignore-user-config`.
- [x] **CP-04 chat TUI (classic REPL 1:1 start)** (`src/cli/repl.rs`, `Cargo.toml`):
  - Rustyline line editor on TTYs: persistent `~/.hermes_history`, Up/Down recall, slash-command
    and `@file` tab completion, Ctrl-C prompt interrupt, Ctrl-D exit, Ctrl-L redraw, bracketed
    paste. Non-TTY scripted `--repl` keeps the line loop.
  - Startup clear-screen (`ESC[2J` + scrollback `ESC[3J` + home) + compact banner (model,
    provider, profile, home, cwd, tips). `/clear` and `/redraw` repaint the banner.
  - Exit summary (clear screen, resume hint `hermex --resume <id>`, session id, message count,
    duration), matching upstream `_print_exit_summary(clear_screen=True)`.
  - Windows console: `crossterm::ansi_support::supports_ansi()` enables
    `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on the Windows console (safe wrapper; crate keeps
    `unsafe_code = "forbid"`), so ANSI clear/colors work on legacy conhost too.
- [x] **CP-05 REPL slash additions (real)**: `/redraw`, `/usage` (session token/cost totals),
  `/title <name>` (session title in state.db), `/skin [name]` (skin switch), updated `/help`,
  brand prompt `hermex> ` and `/version` → `hermex 1.1.0`.
- [x] **CP-06 tests + Windows smoke**: new `tests/cli_parity.rs` (bare → chat, 23 top-level flag
  cases, chat flags, invalid reasoning, missing `--continue` session); `cli_families2` brand
  prompt/version expectations updated; `scripts/harness/windows-install-smoke.ps1` gains a
  scripted `chat --repl --provider mock` smoke + bare non-TTY routing check (input-redirect
  support added to `Invoke-CapturedProcess`).
- [x] **CP-07 brand audit**: prompt/version/update text say Hermex; no new `Hermes`/`hermes`
  product-surface literals; oracle-captured `src/cli/help/*.txt` untouched so recorded CLI
  replay stays 18/18.

## Wave 2 — next PR(s)

- [ ] **CP-10 chat flags with real semantics**: wire `--reasoning` to provider wire payload
  (`reasoning_effort`), `--toolsets` to tool filtering, `--skills` preload,
  `--api-key` launch-only key, `--image` attachment, `--pass-session-id` system prompt,
  `--ignore-rules` context/memory/skill injection skip, `--checkpoints` snapshot hook,
  `--yolo` CLI approval gate, `--verbose` stream diagnostics, `--max-turns` without `--tools`.
- [ ] **CP-11 tools-on-by-default chat**: upstream `chat` is an agent with tools by default;
  Hermex currently requires `--tools`. Flip default, keep approvals/confirm flow, keep clarify
  refusal path and existing `--tools` tests green.
- [ ] **CP-12 first-run setup guard**: no provider configured → upstream-style setup prompt /
  non-TTY guidance instead of `provider: no provider is configured`.
- [ ] **CP-13 full prompt_toolkit-class TUI**: status line/bottom toolbar, spinner while
  waiting, markdown + syntax rendering, tool-call cards/diffs, multi-line composer with
  Shift/Alt+Enter, mouse/focus + resize recovery, `/stop` mid-turn, theme from active skin.
- [ ] **CP-14 slash command surface (84 upstream CLI-available)**: add `/reasoning`,
  `/toolsets`, `/compress`, `/rollback`, `/save`, `/undo`, `/rewind`, `/branch`, `/steer`,
  `/queue`, `/bg`, `/btw`, `/stop`, `/plan`, `/goal`, `/loop`, `/voice`, `/diff`, `/fast`,
  `/verbose`, `/yolo`, `/worktree`, `/handoff`, `/prompt`, `/export`, `/whoami`, `/context`,
  `/footer`, `/timestamps`, `/statusbar`, `/expand`, etc. with argument hints and completion.
- [ ] **CP-15 help/brand front door (RB-02)**: `hermex --help` / usage say Hermex via explicit
  brand normalization + ADR, recorded corpus re-baselined for the brand layer.

## Wave 3 — command families (41/73 refused, 33 wired partial)

Refused (exit 2 today): `acp approvals auth backup browser bundles clipboard cloud codex-runtime
computer-use connector-transfer connectors console curator debug egress fallback import insights
journey learning login logout lsp memory-graph migrate moa monitoring pairing pause peer pets
portal proxy resume security send serve slack uninstall usage vault webapp whatsapp
whatsapp-cloud`.

Priority order by user impact:
1. `auth` / `login` / `logout` — pooled credentials, OAuth device flow, provider login.
2. `moa` / `fallback` — provider slots/fallback chain (`src/moa.rs` model already present).
3. `backup` / `import` — profile archive writer/restore.
4. `portal` / `proxy` / `webapp` / `serve` — Portal login, local OpenAI proxy, web surfaces.
5. `console` / `pause` / `resume` / `send` / `pairing` / `security` / `bundles`.
6. `lsp` / `codex-runtime` / `migrate` / `uninstall` / `connectors` / `whatsapp` / `slack`.
7. Niche: `acp`, `approvals`, `browser`, `clipboard`, `computer-use`, `cloud`, `curator`,
   `debug`, `egress`, `insights`, `journey`, `monitoring`, `peer`, `pets`, `usage`, `vault`.

Partial wired commands to finish: `dashboard --status/--stop`, `plugins list` real output,
`tools list` real output (not oracle-failure replay), `setup` interactive wizard/`--reset`,
`update` live apply, `skills` hub install/update, `sessions` remaining verbs/flags, `profile`
delete/rename/describe/transfer, `kanban` remaining board verbs, `webhook` store, `mcp`
add/remove/install lifecycle, `model` interactive picker, `gateway` full messaging surface.

## Windows packaging follow-up (TW-03/scoped)

- Shortcut/launcher: `Hermex CLI` currently runs `hermex.exe dashboard --port 9120` hidden and
  opens the browser. Add a `Hermex Chat` shortcut (visible console, `hermex.exe`) or retarget
  the CLI shortcut to `hermex.exe` so "typing Hermex" / clicking opens chat, matching upstream
  desktop behavior. Keep browser dashboard as its own shortcut.

## Rules for every wave

- One PR per wave (at most two open), CHANGELOG entry, GitHub CI gates (fmt, clippy ratchet,
  test-count ratchet, brand audit, Windows build + install smoke, recorded CLI replay 18/18).
- New product strings say Hermex; `parity/**` and oracle help assets stay owner-reviewed.
- No new `unsafe`; Windows console through safe crate wrappers (`unsafe_code = "forbid"`).
- Never run full test suites locally; push and let CI gate.
