# Hermes Agent Rust Port — Candidate Contract

This repository is a clean-room Rust port candidate for the exact Hermes Agent **v1.0.8** release. Hermes is an Agent by **Zeryn Agents** — a full 1:1+ (same and improved) version of Hermes Agent.
The pinned Python/TypeScript release remains the behavioral oracle; no functionality is considered
complete from source presence or compilation alone.

## Pinned references

- Hermes Agent release tag: `v1.0.8`
- Hermes Agent tag object: `23d9d59566e36e5ac6c611ec73328ed4af73762c`
- Hermes Agent target commit: `a6a705983d77be85fa50121eb5f7768f4f6c321d`
- Hermes Agent target tree: `0226d3eb1179b675d4cc54ea522c58d9244c3b04`
- Local Hermes snapshot: `hermes-agent-upstream-v1.0.8/`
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
