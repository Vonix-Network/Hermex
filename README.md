# Hermes Rust Port

This is a clean-room Rust implementation candidate for Hermes Agent. The pinned behavior authority is the official Nous Research source checkout recorded in the parent pin; the public Lumio Rust repository is a reference only.

## Current phase

The first candidate is a minimal server vertical slice:

- typed transport/core contracts;
- YAML/environment configuration;
- deterministic echo provider and agent loop;
- `/health`, `/status`, and `/v1/chat` HTTP routes;
- `hermes serve`, `hermes chat`, `hermes doctor`, and `hermes version`;
- no gateway, cron, credentials, external provider calls, or production effects.

This is not yet a 1:1 parity claim. Full parity is tracked by the research matrix under the parent workspace.

## Build

```bash
. /home/pargon/.cargo/env
cargo fmt --all --check
cargo test --workspace
cargo build -p hermes-cli --release
```
