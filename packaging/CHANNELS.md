# Release channels

`packaging/VERSION` is the version stamp for a package build. It is a single
`MAJOR.MINOR.PATCH` line; `scripts/install.sh` copies it to
`$PREFIX/lib/hermes/VERSION`, `packaging/bundle.sh` puts it in the tarball name,
and the installer's downgrade guard compares it with the installed stamp.

`hermes update --channel <name>` accepts exactly three names:

| Channel  | Resolution rule | Version guarantee |
| -------- | --------------- | ----------------- |
| `stable` | The final release tag `v<X.Y.Z>` whose `X.Y.Z` equals `packaging/VERSION`. | Final releases only; pre-release tags are ignored. This is the default. |
| `beta`   | The highest `v<X.Y.Z>-beta.<N>` tag whose base `X.Y.Z` equals `packaging/VERSION`. If no beta exists for that base, it resolves to the `stable` tag. | A beta may change without a version-stamp change; the stamp still names the base release. |
| `dev`    | The tip of `main` at resolution time. | No release guarantee. The stamp remains the base release the build descends from. |

Resolution precedence is: an explicit `--channel` on this invocation, then
`stable`. This candidate does not persist a channel selection; `hermes update
--check` and `--plan` report the selected channel and never fetch artifacts or
mutate the checkout.

Unknown names are refused before any work:

```
$ hermes update --check --channel nightly
error: invalid value 'nightly' for '--channel <CHANNEL>': invalid choice: 'nightly' (choose from 'stable', 'beta', 'dev')
```

## Downgrade guard

Before replacing a binary, `scripts/install.sh` compares the candidate version
with `$PREFIX/lib/hermes/VERSION`. A lower version is refused unless `--force`
is passed. Moving from `beta` back to the matching `stable` base is not a
downgrade: both carry the same stamp. A `dev` build carries its base stamp, so
crossing between `dev` and a release with a different stamp follows the same
rule.

## Choosing a channel

- `stable` — production installs; reproducible bundles named by an exact stamp.
- `beta` — early access on a known base release; expect the tag to move.
- `dev` — source checkout tracking `main`; verify `hermes --version` after
  every update and use `scripts/install.sh --rollback` if it regresses.
