# Brand normalization for oracle parity (RB-02)

Status: **accepted** (owner-approved rebrand, Pargon 26 Dec 2026)

Hermex is the product brand; upstream `parity/app-cases/*` fixtures stay oracle-exact from the
pinned Hermes Agent tree. `scripts/parity/diff-cli.py` therefore canonicalizes both sides before
comparison with deliberately narrow rules implemented in `normalize_brand` and `normalize_version`:

1. **Brand tokens** — `Hermex` → `Hermes`, `hermex` → `hermes`, `HERMEX_` → `HERMES_`,
   `~/.hermex` → `~/.hermes`, `/etc/hermex` → `/etc/hermes`, `.hermex` → `.hermes`.
   Nothing else is rewritten: option names, flags, subcommand lists, counts, wording, paths and
   exit codes remain byte-for-byte comparisons.
2. **Line endings** — CRLF is folded to LF so Windows-host and Linux CI checkouts compare the same
   recorded text.
3. **`--version` header only** — upstream reports Python/SDK/install-method lines; Hermex reports
   its Rust install identity. Only the stable release header
   `v<version> (<date>) · <channel>` is compared; the rest of the version block is intentionally
   implementation-specific (D1/D12 + RB-02).

`HERMEX_HOME` and `HERMES_HOME` are both set to the same sandbox path by the harness so Hermex reads
its canonical env var (no legacy deprecation notice on stderr) and the Python oracle sees its own
home.

This is the "explicit brand normalization" required by `docs/TEAM-TASKS.md` RB-02; no oracle fixture
is edited. Any other difference is a real parity failure.
