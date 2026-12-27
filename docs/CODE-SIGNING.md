# Windows code signing (Smart App Control)

Windows 11 **Smart App Control (SAC)** blocks `hermex.exe` on stock machines while
the binary is unsigned. The failure is not the installer and not the script — the
download, SHA-256 check, file copies, skills and shortcuts all succeed — but running
`hermex --version` (or `hermex.exe` from Explorer) fails with:

```
ResourceUnavailable: Program 'hermex.exe' failed to run: An Application Control policy has blocked this file.
```

## Diagnosis

| Signal | Value |
| --- | --- |
| Error text | `An Application Control policy has blocked this file` (PowerShell `ResourceUnavailable` / `NativeCommandFailed`) |
| CodeIntegrity event | **3077** (enforcement; 3076 = evaluation/audit), often with **3033** ("did not meet the Enterprise signing level requirements") |
| Policy friendly name | `VerifiedAndReputableDesktop` (enforcement) / `VerifiedAndReputableDesktopEvaluation` |
| Policy ID | `{0283AC0F-FFF1-49AE-ADA1-8A933130CAD6}` — Smart App Control |
| `Get-AuthenticodeSignature hermex.exe` | `Status: NotSigned` |

Confirm on the affected machine (no admin required unless noted):

```powershell
# Signature state of the installed binary
Get-AuthenticodeSignature "$env:LOCALAPPDATA\Programs\Hermex\hermex.exe" |
    Format-List Status, StatusMessage, SignerCertificate
# Mark-of-the-Web present? (irrelevant for SAC, but rules out SmartScreen)
Get-Item "$env:LOCALAPPDATA\Programs\Hermex\hermex.exe" -Stream Zone.Identifier -ErrorAction SilentlyContinue
# Which App Control policy is active (SAC shows VerifiedAndReputableDesktop*)
citool.exe -lp
# Block events (admin for the event log)
Get-WinEvent -LogName 'Microsoft-Windows-CodeIntegrity/Operational' -MaxEvents 50 |
    Where-Object { $_.Id -in 3033, 3076, 3077 } |
    Select-Object TimeCreated, Id, Message | Format-List
```

### Why it is Smart App Control, not the alternatives

- **Smart App Control** (consumer WDAC, `VerifiedAndReputableDesktop`) — **this case**.
  Microsoft's SAC FAQ: if the cloud cannot confidently predict the app is safe, SAC
  then checks for a **valid signature**; unsigned or invalidly signed apps are
  "untrusted" and blocked. There is **no per-app allowlist** and no supported way to
  exempt one file.
- **SmartScreen** ("Windows protected your PC") — browser/download reputation
  prompt, different UI, bypassable by the user, not a hard block.
- **AppLocker** — domain/enterprise policy, not present on a stock home PC.
- **Mark-of-the-Web** — an ADS `Zone.Identifier`; `Unblock-File` clears it, but it has
  no bearing on SAC (`Unblock-File` does nothing for this block, and the official
  one-liner never sets MOTW on `Install.ps1` payloads anyway). The installer clears
  MOTW best-effort as hygiene, not as the fix.
- **Installer choices** (install directory, ACLs, `Unblock-File`, per-user PATH)
  cannot change a SAC decision. Only the signature can.

Microsoft developer guidance: *"Smart App Control allows applications signed with
trusted digital certificates to run… sign all application code … exe, dll, temp
installer files, scripts, and uninstallers"* — certificates must be issued by a CA in
the **Microsoft Trusted Root Program**. Artifact Signing is Microsoft's preferred
route.

## Fix

Authenticode-sign `hermex.exe` in the release pipeline with a certificate from a
publicly trusted CA (Microsoft Trusted Root Program), with an **RFC 3161 timestamp**
so signatures stay valid after the short-lived certificate expires.

- Release artifacts today: `hermex.exe` is the only PE in `hermex-windows-x64.zip`
  (the PowerShell helpers are scripts and are not policy-gated when run in memory by
  the one-liner). If any future kit adds `.exe`/`.dll` payloads, sign those too
  (`files-folder-filter: exe,dll`).
- Tauri desktop builds from `.github/workflows/desktop.yml` are not published in the
  p9 release asset; when they are, they need the same signing step.
- Tauri desktop builds from `.github/workflows/desktop.yml` are the shipped unified
  `hermex.exe`; that job now runs the same signing and verification step before uploading
  the release artifact.
- No user action, no admin rights, no execution-policy change: a signed `hermex.exe`
  runs under SAC, and the one-liner is unchanged.

### Pipeline support (already wired, credential-gated)

`.github/workflows/release.yml` (Windows matrix job) now:
`.github/workflows/release.yml` (Windows matrix job) **and** `.github/workflows/desktop.yml`
(`desktop-windows`, the job whose unified `hermex.exe` replaces the release zip in
`attach-release`) now:

1. stages `dist/hermex-windows-x64/` (build + copy `hermex.exe`, packaging, skills),
2. logs in to Azure with **OIDC** (`azure/login@v3`) and signs the staged `.exe` with
   `azure/artifact-signing-action@v2` (RFC 3161 `http://timestamp.acs.microsoft.com`,
   SHA-256) **when signing is configured**,
3. verifies `Get-AuthenticodeSignature` is `Valid` **and timestamped** (fails the
   build if signing is enabled and the signature is not valid),
4. only then zips + writes the `.sha256` (so the hash covers the signed binary).

Signing activates when all of these exist in the `Vonix-Network/Hermex` repo
settings (nothing else is needed):
`desktop.yml` signs `dist/hermex.exe` after the unified binary is copied out of the Tauri build
and before the `hermex-desktop-release` artifact is uploaded; `attach-release` puts that signed
exe into `hermex-windows-x64.zip`. Both Windows jobs print a preflight listing the exact missing
repo variables/secrets (and stay green with an `::warning` while signing is unconfigured).

Signing activates when all six of these exist in the `Vonix-Network/Hermex` repo settings
(nothing else is needed; the workflow requires the complete set so a partial config cannot
produce a half-signed build):

| Kind | Name | Value |
| --- | --- | --- |
| Variable | `ARTIFACT_SIGNING_ENDPOINT` | account endpoint, e.g. `https://eus.codesigning.azure.net/` |
| Variable | `ARTIFACT_SIGNING_ACCOUNT` | Artifact Signing account name |
| Variable | `ARTIFACT_SIGNING_PROFILE` | certificate profile name (Public Trust) |
| Secret | `AZURE_CLIENT_ID` | app registration / managed identity client id |
| Secret | `AZURE_TENANT_ID` | Entra tenant id |
| Secret | `AZURE_SUBSCRIPTION_ID` | Azure subscription id |

The app registration needs a **federated credential** for this repo (GitHub OIDC) and
the `Artifact Signing Certificate Profile Signer` role on the signing account. The
workflow grants `id-token: write` and uses OIDC — no client secret is stored.

Until the variables/secrets exist, the release job stays green and prints an
`::warning` "Unsigned Windows build"; `official-installer-e2e` prints the installed
binary's signature status and (once signing is configured) fails if it is not
`Valid`.
Current repository state (checked 2026-12-27 via `gh variable list` / `gh secret list`):
**none of the six are set** (`ARTIFACT_SIGNING_ENDPOINT`, `ARTIFACT_SIGNING_ACCOUNT`,
`ARTIFACT_SIGNING_PROFILE`, `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`).
The wiring and fixtures are complete and tested (`tests/windows_packaging.rs`); only the
owner-provided Azure values remain. Until they are set, both Windows jobs stay green and print
an `::warning` naming the missing entries; the installed release is unsigned and subject to
Smart App Control on stock Windows 11.

## Signing options (verified Dec 2026) — what Pargon must choose

| Option | Cost | Eligibility / what is needed | Pros | Cons |
| --- | --- | --- | --- | --- |
| **Azure Artifact Signing (ex-Trusted Signing) — recommended** | **$9.99/mo** Basic (5,000 signatures/mo, 1 profile; $0.005 after), $99.99/mo Premium; billed from account creation even if validation fails | Public Trust: **organizations** in US, CA, EU, UK, AU, NZ, JP, KR, SG, CH, NO, IL; **individuals only in US/CA** (Azure billing account type *Individual*, government-ID check via portal). Identity validation in Azure portal only, 1–30 business days. No minimum business age is stated in the current quickstart. | Microsoft-managed HSM, 24 h certs auto-renewed, RFC 3161 timestamp, first-party GitHub Action, no token, **Microsoft's preferred route for SAC**, publisher name = validated legal entity | Needs an Azure subscription + tenant; org route needs a legal entity (e.g. "Zeryn Agents" LLC) with business identifier + website email on the owned domain; country restrictions |
| **SignPath Foundation** | **Free** for eligible OSS | OSI-approved license with no commercial dual-licensing, public repo, already released, active; MFA; named author/reviewer/approver roles; manual approval per release through SignPath.io; "code signing policy" section on home/download pages; SignPath decides acceptance | $0, HSM-backed, GitHub Action | Publisher shown is **SignPath Foundation** (not Vonix); review/acceptance lead time; per-release approval; extra policy page requirements |
| **OV certificate** (Certum/My-SSL, SSL.com, Sectigo, DigiCert) | From **$99/yr** (My-SSL/Certum SimplySign cloud) or €209/yr direct; SSL.com $129/yr + eSigner $15/mo (240 signings) or YubiKey $249–379; Sectigo ~$536–715/yr; DigiCert $696–996/yr OV | Legal entity or individual validation by the CA; private key must live in FIPS hardware/cloud HSM (mandatory since 2023); CI signing via CA cloud service (SimplySign/eSigner/KeyLocker) or an attached token | Works with any CI; OV is enough (EV not needed) | Annual cost, renewal/reissue each ≤459 days, cloud-signing quotas or a token-attached Windows build agent; more setup than Artifact Signing |
| **EV certificate** | From ~$349/yr (SSL.com) to $972–1,272/yr (DigiCert) | same as OV, stricter | Historically faster SmartScreen reputation | **Not required by SAC** — SAC accepts any valid publicly trusted signature; not worth the extra cost here |

For Smart App Control, a valid Authenticode signature from *any* CA in the Microsoft
Trusted Root Program is sufficient — EV is not needed, and cloud reputation (ISG) is
only a fallback for unsigned code. SmartScreen's "unknown publisher" prompt is a
separate reputation signal that builds per signing certificate over downloads; a
consistent publisher name + version resources (already present in `hermex.exe`:
`CompanyName`, `ProductName`, `FileDescription`, `FileVersion`/`ProductVersion`) and
the installer printing the verified signer are the reputation helpers.

Recommendation: **Azure Artifact Signing Basic ($9.99/mo)** if Pargon is in the US/CA
as an individual (billing account type Individual) or has a legal entity in a listed
country; otherwise **SignPath Foundation** (free, OSS) or the cheapest OV cloud
(Certum/My-SSL $99/yr). Only Pargon can create the Azure subscription/tenant, pass
identity validation (portal, government ID), or apply to SignPath; after that the
GitHub repo variables/secrets above are all that is left to wire.

## Verifying a signed release

```powershell
Get-AuthenticodeSignature "$env:LOCALAPPDATA\Programs\Hermex\hermex.exe" |
    Format-List Status, SignerCertificate, TimeStamperCertificate
signtool verify /pa /all /v hermex.exe
```

On a Smart App Control machine (Windows 11): the same `hermex --version` that failed
with "An Application Control policy has blocked this file" runs; no 3077 event is
logged for `hermex.exe`; `citool.exe -lp` still shows `VerifiedAndReputableDesktop`
(SAC stays on — never ask a user to disable it). A developer test with SAC audit
without ISG is described in Microsoft's "Test App Signatures with Smart App Control"
(`SmartAppControlAuditNoISG.bin`): only validly signed binaries pass without audit
events.
