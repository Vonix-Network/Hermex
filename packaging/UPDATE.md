# Update safety contract

This contract covers `scripts/install.sh` and the read-only update surface.
`hermes update --check` / `--plan` never fetch, replace, or restart anything;
the updater remains read-only until a live update channel is enabled.

## 1. Pause gate

A binary must not be replaced while its gateway is running.

```bash
systemctl --user stop hermes-agent.service
systemctl --user is-active hermes-agent.service   # must print "inactive"
scripts/install.sh --prefix "$HOME/.local"
systemctl --user enable --now hermes-agent.service
```

The installer never stops, starts, enables, or disables a service. It does not
own the running-process lifecycle; the operator (or a future live updater)
performs the pause and restart around it. Dry runs skip the gate because they
change nothing.

## 2. Custody

- The profile home (`$HERMES_HOME`, default `~/.hermes`) is never moved,
  replaced, or rewritten by an install or rollback. Only `config.yaml.example`
  may be created there, and only when absent.
- `config.yaml` is never created or overwritten. A user-edited config survives
  every upgrade.
- The binary swap is atomic: the new file is copied into `$PREFIX/bin` under a
  temporary name and renamed over `hermes`. A crash never leaves a partial
  executable at the installed path.
- The previous binary is retained at `$PREFIX/lib/hermes/previous` before an
  upgrade, and the version stamp at `$PREFIX/lib/hermes/VERSION` names the
  installed build.
- Uninstall removes only the binary, `$PREFIX/lib/hermes`, and the user unit.
  Profile data is kept unless `--purge` is explicitly passed.

## 3. Rollback

```bash
scripts/install.sh --rollback --prefix "$HOME/.local"
```

Rollback restores `$PREFIX/lib/hermes/previous` over `$PREFIX/bin/hermes`,
runs the restored binary's `--version`, and rewrites the version stamp to the
reported version. It leaves `previous` in place, so a failed verification does
not destroy the only rollback source.

## 4. Failure behavior

| Failure point | State after failure |
| ------------- | ------------------- |
| Before the binary swap (build, version check, downgrade guard) | Nothing changed. |
| During copy to the temporary path | Installed binary and previous binary unchanged. |
| After swap, installed `--version` check fails | Non-zero exit; `previous` is intact and `--rollback` restores it. |
| During uninstall | Already-removed paths stay removed; profile data is untouched unless `--purge` ran. |

The installer exits non-zero on every failure; it never prints a success line
for a binary whose `--version` did not match `hermes <MAJOR.MINOR.PATCH>`.

## 5. Receipts

The on-disk receipt is `$PREFIX/lib/hermes/VERSION`; the installer also prints
every action it performed. Nothing is sent off-host, and no profile data is
included in receipts.
