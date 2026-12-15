# ADR-L14 (draft) — Packaging scope on the Linux-only candidate host

**Status:** draft — for integration into `PORT-DECISIONS.md` by the integrator.
This file is the lane draft only; it does not edit `PORT-DECISIONS.md`.

## Context

Checklist lane L14 covers install, update, packaging and release channels. Two
items depend on platforms or runtimes that do not exist on this host:

- **L14-04 Windows packaging** — upstream ships `scripts/install.ps1`
  (PowerShell bootstrap, ACL handling for `%LOCALAPPDATA%`, Store/MSIX
  distribution path) and `scripts/install.cmd`. The candidate lane runs on a
  Linux-only host with no Windows toolchain, PowerShell, or MSIX/Store signing
  pipeline. The Rust binary itself is portable, but the Windows installer,
  Store/MSIX packaging and NTFS ACL handling cannot be built or exercised here.
- **L14-05 Container image** — the candidate ships a multi-stage `Dockerfile`
  (Rust builder → `gcr.io/distroless/cc-debian12:nonroot` runtime) with a
  non-root user, `HEALTHCHECK` probing `hermes status`, `ENTRYPOINT` pointing at
  `/usr/local/bin/hermes`, no embedded profile/credentials/config, and a
  `.dockerignore` that keeps `target/`, `.git/`, `.hermes/`, `.env`, tests and
  parity material out of the build context. No container runtime (`docker`,
  `podman`, `buildah`, `nerdctl`) and no `/var/run/docker.sock` exist on this
  host, so `docker build` / `docker run` cannot be executed.

## Decision

### L14-04 — Windows packaging is out of scope on this host

Mark **L14-04 out of scope** for this candidate build. Deferred surface:

- `scripts/install.ps1` / `scripts/install.cmd` parity (bootstrap stages,
  `-Manifest` / `-Stage` protocol, channel/opt-out flags)
- Store / MSIX packaging and update handoff
- Windows ACL handling for the profile home and installed binary

**Why:** the lane environment has no Windows toolchain runner; writing an
unexercised PowerShell installer or MSIX manifest would be unverified work,
not parity.

**Revisit when:** a Windows CI runner or toolchain is available; port the
installer against the pinned upstream `scripts/install.ps1` oracle and validate
ACL and MSIX paths on Windows.

### L14-05 — Container image verified statically; runtime verification partial

Record **L14-05 as partial** with the Dockerfile contract verified statically
by `tests/packaging.rs` (`dockerfile_declares_hardened_runtime_contract`):

- multi-stage build with a distroless `nonroot` runtime stage
- `USER nonroot:nonroot`
- `HEALTHCHECK` invoking `hermes status`
- `ENTRYPOINT` is `/usr/local/bin/hermes`
- no `COPY` of `config.yaml`, `.env`, credentials or profile directories
- `.dockerignore` excludes `target/`, `.git/`, `.hermes/`, `.env`

**Missing piece:** an actual `docker build` + `docker run --rm … --version`
execution. Mark closed only after running those commands on a host with a
container runtime (Docker/Podman/Buildah).

## Consequences

- L14-04 stays open/out-of-scope in the checklist with this rationale; no
  Windows files are added to the Rust candidate.
- L14-05 records its static contract as evidence and names the missing runtime
  build/run as the remaining gap.
- No change to `PORT-DECISIONS.md` from this lane; the integrator copies the
  accepted entries under the repo's D-numbering.
