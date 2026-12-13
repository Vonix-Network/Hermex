# CLI coverage: upstream command families vs Rust front door

- Upstream modules: `hermes_cli/subcommands/*.py` → **64** command families
- Rust `Command` variants: **20** (`chat`, `config`, `cron`, `doctor`, `gateway`, `logs`, `mcp`, `memory`, `model`, `models`, `plugins`, `pm`, `profile`, `project`, `sessions`, `setup`, `skills`, `status`, `tools`, `update`)
- Covered families: **16/64**

A `yes` means the Rust front door has a command of that name; it does not mean the
commands and flags inside it match. Per-command flag parity is the `flag` inventory in
`parity/inventory/flag.json`.

| Upstream family | Module | Rust command | Rust subcommands |
|---|---|---|---|
| acp | `acp.py` | no |  |
| approvals | `approvals.py` | no |  |
| auth | `auth.py` | no |  |
| backup | `backup.py` | no |  |
| browser | `browser.py` | no |  |
| bundles | `bundles.py` | no |  |
| checkpoints | `checkpoints.py` | no |  |
| clipboard | `clipboard.py` | no |  |
| cloud | `cloud.py` | no |  |
| codex_runtime | `codex_runtime.py` | no |  |
| completion | `completion.py` | no |  |
| computer_use | `computer_use.py` | no |  |
| computer-use | `computer_use_screen.py` | no |  |
| config | `config.py` | yes | show, get, set, unset, path, env-path, check, edit… |
| connectors | `connectors.py` | no |  |
| console | `console.py` | no |  |
| cron | `cron.py` | yes |  |
| curator | `curator.py` | no |  |
| dashboard | `dashboard.py` | no |  |
| debug | `debug.py` | no |  |
| doctor | `doctor.py` | yes |  |
| dump | `dump.py` | no |  |
| egress | `egress.py` | no |  |
| fallback | `fallback.py` | no |  |
| gateway | `gateway.py` | yes |  |
| gui | `gui.py` | no |  |
| hooks | `hooks.py` | no |  |
| import | `import_cmd.py` | no |  |
| insights | `insights.py` | no |  |
| journey | `journey.py` | no |  |
| login | `login.py` | no |  |
| logout | `logout.py` | no |  |
| logs | `logs.py` | yes |  |
| mcp | `mcp.py` | yes | status |
| memory | `memory.py` | yes |  |
| migrate | `migrate.py` | no |  |
| moa | `moa.py` | no |  |
| model | `model.py` | yes |  |
| monitoring | `monitoring.py` | no |  |
| pairing | `pairing.py` | no |  |
| pause | `pause.py` | no |  |
| peer | `peer.py` | no |  |
| pets | `pets.py` | no |  |
| plugins | `plugins.py` | yes | inspect |
| profile | `profile.py` | yes | list, use, create, show |
| prompt_size | `prompt_size.py` | no |  |
| secrets | `secrets.py` | no |  |
| security | `security.py` | no |  |
| sessions | `sessions.py` | yes | list, path |
| setup | `setup.py` | yes |  |
| skills | `skills.py` | yes |  |
| skin | `skin.py` | no |  |
| slack | `slack.py` | no |  |
| status | `status.py` | yes |  |
| tools | `tools.py` | yes | list, call |
| uninstall | `uninstall.py` | no |  |
| update | `update.py` | yes |  |
| usage | `usage.py` | no |  |
| vault | `vault.py` | no |  |
| verify | `verify.py` | no |  |
| webapp | `webapp.py` | no |  |
| webhook | `webhook.py` | no |  |
| whatsapp | `whatsapp.py` | no |  |
| worktree | `worktree.py` | no |  |

Rust-only front-door commands: `chat`, `pm`, `project`
