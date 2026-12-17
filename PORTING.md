# Hermes Agent Rust Port — Candidate Contract

This repository is a clean-room Rust port candidate for the exact Hermes Agent **v1.0.5** release. Hermes is an Agent by **Zeryn Agents** — a full 1:1+ (same and improved) version of Hermes Agent.
The pinned Python/TypeScript release remains the behavioral oracle; no functionality is considered
complete from source presence or compilation alone.

## Pinned references

- Hermes Agent release tag: `v1.0.5`
- Hermes Agent tag object: `3e1b7cdd6070f1f74bc3d054edee666d1527e9cb`
- Hermes Agent target commit: `e84079c39520fd83a678a41cbeaab2c01dc4c114`
- Hermes Agent target tree: `274e3f1e92fbe0fe0ab11886eb4cbe7d7143e156`
- Local Hermes snapshot: `hermes-agent-upstream-v1.0.5/`
- Full-port scope pin: `candidate-pins/hermes-rust-full-v1.0.3-scope-20261212.json`
- Full-port scope pin digest: `sha256:c39fab8a32d273dab1ff821c529b8ff8eaf5889b747344d40ce1b8f4c13ff94c`
- Historical v1.0.0 and v1.0.2 snapshots remain read-only references only.

## Parity contract

The target is full user-visible behavior of the pinned Hermes release across its supported CLI,
agent core, tools, profiles, persistence, gateway, MCP, TUI, desktop/web integration points,
plugins, skills, scheduling, supported platform adapters, packaging, and release workflows. Rust is
an implementation change, not a product redesign. Any intentionally deferred or platform-limited
surface must be recorded with an exact reason and must not be reported as full parity.

Behavioral evidence must come from the real pinned upstream: command help and errors, recorded
CLI/gateway protocol fixtures, persistence/config round trips, and supported runtime probes.
Source catalogs and worker reports are inventory evidence only. A bounded slice, compatibility
bridge, schema, or compiling handler is not full-port evidence until the real user path executes
natively in Rust.

## Effects boundary

No deployment, publication, messaging, credentials, live production mutation, destructive cleanup,
or external repository push is authorized by this file. Candidate work stays local until separately
reviewed and explicitly authorized.
