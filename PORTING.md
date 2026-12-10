# Hermes Agent Rust Port — Candidate Contract

This repository is a clean-room Rust port candidate for the exact Hermes Agent v1.0.0 release.
The Python/TypeScript release remains the behavioral oracle; no functionality is considered complete
from source presence or compilation alone.

## Pinned references

- Hermes Agent release tag: `v1.0.0`
- Hermes Agent tag object: `c53eb4ed1981d8343aa7f64dbdf2444b3628a7a1`
- Hermes Agent target commit: `2e0157dd930767521e3f9ed1a7f61a7b59a0576d`
- Local Hermes snapshot: `hermes-agent-upstream/`
- Rust Anything reference: `43c0a4c4f9398091feb05762e6a51acc02fb65d8`
- Local Rust Anything snapshot: `_reference/rust-anything/`

## Parity contract

The target is full user-visible behavior of the pinned Hermes release across its supported CLI,
agent core, tools, profiles, persistence, gateway, MCP, TUI, desktop/web integration points,
plugins, skills, scheduling, and supported platform adapters. Rust is an implementation change,
not a product redesign. Any intentionally deferred or platform-limited surface must be recorded
with an exact reason and must not be reported as 100% parity.

Behavioral evidence must come from the real pinned upstream: command help and errors, recorded
CLI/gateway protocol fixtures, persistence/config round trips, and supported runtime probes.
Rust Anything is the recording/diff/gate reference, not a substitute for exercising the product.
REA is an optional read-only investigation aid for opaque runtime behavior; it must never be used
to infer behavior when source or a reproducible upstream probe is available.

## Effects boundary

No deployment, publication, messaging, credentials, live production mutation, destructive cleanup,
or external repository push is authorized by this file. Candidate work stays local until separately
reviewed and explicitly authorized.
