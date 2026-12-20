# Hermes Agent Rust — Linux binary package README

This tarball contains a single native `hermes` binary and its systemd user
unit. It does not contain a profile, credentials, or `config.yaml`.
For a `hermex` command pointed at the isolated `~/.hermex` profile, use
`packaging/linux/install.sh` from the source tree (it never touches `~/.hermes`).

## Install

```bash
tar -xzf hermes-agent-<version>-<target>.tar.gz
cd hermes-agent-<version>-<target>
sha256sum -c SHA256SUMS
install -m 755 bin/hermes "$HOME/.local/bin/hermes"
install -d -m 700 "${HERMES_HOME:-$HOME/.hermes}"
install -m 644 hermes-agent.service "$HOME/.config/systemd/user/hermes-agent.service"
systemctl --user daemon-reload
systemctl --user enable --now hermes-agent.service
```

The packaged unit uses `%h/.local/bin/hermes`. If the binary lives elsewhere,
edit `ExecStart` before enabling the unit, or use `scripts/install.sh
--prefix <dir>` from the source tree, which rewrites it.

## Verify

```bash
hermes --version         # hermes <version>
hermes status            # local profile status, no network
systemctl --user status hermes-agent.service
journalctl --user -u hermes-agent.service -f
```

## Upgrade and roll back

Upgrades replace the binary only; profile data and `config.yaml` are preserved.
`scripts/install.sh` keeps the previous binary at
`$PREFIX/lib/hermes/previous` and supports `--rollback`. See
`packaging/UPDATE.md` in the source tree for the full pause/custody/rollback
contract and `packaging/CHANNELS.md` for channel resolution.
