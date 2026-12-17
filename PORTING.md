# Hermes Agent Rust Port — Candidate Contract

This repository is a clean-room Rust port candidate for the exact Hermes Agent **v1.0.6** release. Hermes is an Agent by **Zeryn Agents** — a full 1:1+ (same and improved) version of Hermes Agent.
The pinned Python/TypeScript release remains the behavioral oracle; no functionality is considered
complete from source presence or compilation alone.

## Pinned references

- Hermes Agent release tag: `v1.0.6`
- Hermes Agent tag object: `adeacc77faed724d112379f8326e1b2f22915a6b`
- Hermes Agent target commit: `bfc3c81caa2837c53baa6930c3c9a458b1c0acc0`
- Hermes Agent target tree: `e8145dde2980e6d533749f70f68a604360907b76`
- Local Hermes snapshot: `hermes-agent-upstream-v1.0.6/`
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
