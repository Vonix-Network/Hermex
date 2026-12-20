# Hermex full testing harness

Zeryn-style runtime harness for the Hermex CLI/backend and the desktop-facing API contract.

## Quick start

```bash
# uses `hermex` from PATH (~/.local/bin) or pass a built binary
scripts/harness/run.sh --binary /home/vibegonex/.local/bin/hermex

# repo debug/release build
scripts/harness/run.sh --binary target/debug/hermes-agent-rs --keep-temp

# convenience path mirroring Zeryn
dev/test-harness.sh --binary "$HOME/.local/bin/hermex"
```

The harness creates an isolated temp profile (`HERMEX_HOME`), sets a decoy `HERMES_HOME` to prove
isolation, starts `hermex dashboard --port <ephemeral> --no-open`, parses the Bearer token from the
dashboard URL, and runs PASS/FAIL assertions.

## Coverage

1. **CLI/profile**: `--version`, `--help`, `tools list --json` shape, `config show`, `SOUL.md` seed,
   47 bundled skills seeded, decoy `HERMES_HOME` untouched.
2. **Dashboard auth**: unauthenticated `/api/health` and `/dashboard` rejected (401), Bearer health 200,
   `/dashboard?token=` 200 HTML.
3. **Config/env/model**:
   - `/api/status` typed shape
   - `/api/config` GET/PUT round-trip, defaults, issues array
   - `/api/env` PUT/GET/reveal/DELETE, `.env` write, no raw secret in GET metadata
   - `/api/model/options` providers/models arrays, `/api/model/set`, `/api/model/info`,
     `/api/model/recommended-default`
4. **Providers**: `/api/providers/oauth` catalog cards, structured error for unavailable OAuth flow,
   `/api/providers/custom-endpoints` GET + `/validate` array shapes (`models`, `model_details`).
5. **Shell data surfaces**: `/api/sessions` array + string ids; `/api/cron/jobs`, `/api/profiles`,
   `/api/skills`, `/api/tools/toolsets`, `/api/logs`, `/api/analytics/usage` contract checks.
6. **Lifecycle**: clean shutdown and ephemeral port release.

## Desktop bridge contract check

The bridge audit lane adds `scripts/desktop/audit-bridge-contract.mjs`; run it alongside:

```bash
node scripts/desktop/audit-bridge-contract.mjs
node --check desktop/bridge/desktop-bridge.js
```

Windows packaging and workflow contract checks (no Windows host or Wine needed):

```bash
CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target \
CARGO_BUILD_JOBS=1 cargo test --offline --locked --test windows_packaging
```

## Adding tests

Add assertions in `scripts/harness/hermex_harness.py` next to the relevant section; every check should
assert both HTTP status and JSON shape/types (arrays never undefined) to catch renderer contract breaks
before they reach Windows.
