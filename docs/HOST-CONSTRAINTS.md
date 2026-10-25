# Environment constraints on the current Windows host

Recorded because they cost real debugging time and they are host-specific, not
port defects. This file moves with the repository.

## 1. Smart App Control blocks execution of freshly built binaries

- **Symptom:** `An Application Control policy has blocked this file. (os error 4551)`
  when cargo tries to run a test binary.
- **Also appears as:** Windows Security "Threat blocked / Severe" toast, or a
  CodeIntegrity event.
- **Evidence of record:** CodeIntegrity operational log, event IDs `3077` / `3033`
  (Policy ID `{0283ac0f-fff1-49ae-ada1-8a933130cad6}`), with
  `VerifiedAndReputablePolicyState = 1`.
- **Scope observed:** reputation-based, not blanket. Some crates' test binaries ran
  fine (transport, core, server, cli); `hermes-config` and `hermes-agent` stayed
  blocked across two attempts. Blocking process in every event was
  `powershell.exe` loading the newly built `.exe`.
- **What still works:** `cargo build`, `cargo check --all-targets`,
  `cargo test --no-run` (compiles test binaries without executing them), and
  `cargo clippy`. Only *execution* is refused.
- **Do not** chase this with Defender exclusions, registry edits, or unsigning
  workarounds — it is a machine security policy owned by the operator.

## 2. No MSVC toolchain on this host

There is no Visual Studio / Build Tools install and no Windows SDK `link.exe`.
The MSYS `/usr/bin/link` is the GNU `link` utility, not the MSVC linker, so the
default `x86_64-pc-windows-msvc` target fails with
`link: extra operand ...` / `could not compile <crate> (build script)`.

**Fix in place:** the workspace pins `x86_64-pc-windows-gnu` in
`rust-toolchain.toml`, and MinGW comes from WinLibs:

```bash
MINGW=/c/Users/Pargon/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin
export PATH="$MINGW:$HOME/.cargo/bin:$PATH"
cargo build --workspace
```

## 3. No WSL distribution is installed

`wsl.exe --list --verbose` reports no distributions. The Linux escape hatch for
the gate-execution problem is therefore not available on this host as-is.

## Consequence for verification

On this host, gates that require **executing** test binaries cannot be trusted as
evidence. Build-level gates (compile, typecheck, lint, test-binary linkage) remain
sound. Full test execution must happen on a host without Smart App Control — the
incoming CachyOS machine, or a Linux server.