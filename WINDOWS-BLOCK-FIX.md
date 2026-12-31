# Windows Application Control block fix — DESKTOP-LC1H94G

Date: 2026-12-31 (owner-approved elevated scoped fix)

## Symptom

Locally built Hermex/OMP binaries under `target\debug\deps` and
`desktop\tauri\target\debug\...` intermittently failed to execute with
`An Application Control policy has blocked this file. (os error 4551)`, e.g.
`cargo test --test web_api_routes` and `cargo test --test persistence_schema`
and the Tauri crate `camino` / `tauri-utils` build scripts.

## Diagnosis (evidence before fix)

- **Smart App Control is ON (enforcement):**
  - `HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy`:
    `VerifiedAndReputablePolicyState = 1`, `SAC_PreviousState = 2`,
    `SAC_EnforcementReason = 1`.
  - `Win32_DeviceGuard`: `UsermodeCodeIntegrityPolicyEnforcementStatus = 2`,
    `CodeIntegrityPolicyEnforcementStatus = 2`.
  - Active policy: `C:\Windows\System32\CodeIntegrity\CIPolicies\Active\{0283AC0F-FFF1-49AE-ADA1-8A933130CAD6}.cip`.
- **CodeIntegrity Operational events** (Id 3077 + 3033, policy
  `{0283ac0f-fff1-49ae-ada1-8a933130cad6}`) show the blocked files:
  - `2026-12-31 17:12:54` — `target\debug\deps\persistence_schema-8eab5c0b9fe0b1ec.exe` (from `cargo.exe`)
  - `2026-12-31 16:49:59` — `target\debug\deps\web_api_routes-5f4bd4d28d5b4a27.exe` (from `cargo.exe`)
  - `2026-12-31 13:12:43` — `target\debug\deps\update_skew_run.exe` (from `omp.exe`)
  - `2026-12-31 13:11:18` — `version_skew_test.exe`, `target\debug\deps\version_skew_copy.exe` (from `omp.exe`)
  - `2026-12-31 13:09:11` — `target\debug\deps\version_skew-ef0fed9989ef2662.exe` (from `omp.exe`)
  - `2026-12-31 11:51:22` — `desktop\tauri\target\debug\build\camino-14c6fef5d1a37a7e\build-script-build.exe` (from `cargo.exe`)
  - earlier — `C:\Users\Pargon\AppData\Local\Programs\Hermex\hermex.exe` (from `powershell.exe`)
- **Defender status:** `AMServiceEnabled=True`, `AntivirusEnabled=True`,
  `RealTimeProtectionEnabled=True`, `IsTamperProtected=True`. Defender
  Operational events showed normal intelligence updates; no malware detection.
  Existing exclusion was only `C:\Users\Pargon\AppData\Local\vesktop\vesktop.exe`.
- **Mark-of-the-Web:** no `Zone.Identifier` stream was present on the blocked
  binaries. The block is Smart App Control's reputation/signing policy, not MOTW.
- **AppLocker/WDAC:** `Get-AppLockerPolicy -Effective` returned empty rule
  collections; the blocking policy is the active Smart App Control `.cip`.

## Scoped fix applied

Elevated script: `scripts/fix-windows-blocks.ps1`
(run with `Start-Process powershell.exe -Verb RunAs`; owner approved UAC).
Transcript: `windows-block-fix.log`.

1. Added Defender exclusions (scoped, no security feature disabled):
   - `C:\Users\Pargon\Desktop\Hermex-OMP\target`
   - `C:\Users\Pargon\Desktop\Hermex-OMP\desktop\tauri\target`
   - `C:\Users\Pargon\.omp`
2. Ran `Unblock-File` on blocked Hermex/OMP binaries/scripts found in
   CodeIntegrity events and on binaries/scripts with `Zone.Identifier` under
   the scoped paths (3 blocked binaries unblocked by the script; all Tauri
   target `.exe`/`.dll` also unblocked afterwards).
3. Did **not** disable Defender, Smart App Control, WDAC, or any policy.
   SAC state after fix: `VerifiedAndReputablePolicyState = 1` (unchanged).

### Defender exclusions after fix

`Get-MpPreference` (elevated): `ExclusionPath` =
`C:\Users\Pargon\.omp; C:\Users\Pargon\AppData\Local\vesktop\vesktop.exe;
C:\Users\Pargon\Desktop\Hermex-OMP\desktop\tauri\target;
C:\Users\Pargon\Desktop\Hermex-OMP\target`.

## Verification after fix

| Check | Result |
| --- | --- |
| `cargo check` (root `Hermex-OMP`) | **PASS** (`Finished dev profile`, 33.33s) |
| `cargo test --test persistence_schema` | **PASS** (9 passed) |
| `cargo test --test web_api_routes` | **PASS** (8 passed) |
| Direct execution of previously blocked `web_api_routes-5f4bd4d28d5b4a27.exe` and `persistence_schema-8eab5c0b9fe0b1ec.exe` | **PASS** |
| `cargo check` in `desktop\tauri` | **FAIL — still blocked by Smart App Control** |

### Remaining blocked file (Tauri crate)

`cargo check` in `desktop\tauri` now gets past the original `camino` build
script, but Smart App Control still blocks unsigned proc-macro/build artifacts
under the Tauri target directory. Latest CodeIntegrity event:

- `2026-12-31 17:37:52` (3077 + 3033, policy `{0283ac0f-fff1-49ae-ada1-8a933130cad6}`):
  `desktop\tauri\target\debug\deps\phf_macros-53bd4f27ab6fbab4.dll`
  loaded by `rustc.exe`; `tauri-utils v2.11.1` build script then fails to run.
- Earlier at `17:34:52`: `desktop\tauri\target\debug\build\tauri-utils-b5e8823be57da3d9\build-script-build.exe`
  and the same `phf_macros` DLL.

Smart App Control has no per-path exclusion; Defender exclusions and
`Unblock-File` do not bypass SAC's signing/reputation check for newly built
unsigned DLLs/EXEs. Resolving the remaining Tauri-crate block requires either
SAC cloud reputation to accept the artifacts (retry after a short delay), a
signed Tauri toolchain/artifacts, or an owner decision to change SAC mode
(`VerifiedAndReputablePolicyState`, broad policy change — not done here).
Root crate `cargo check` and all root test binaries verified above are
unblocked.
