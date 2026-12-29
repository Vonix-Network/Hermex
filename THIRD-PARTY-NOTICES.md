# Hermex third-party notices

Hermex is an independent Rust port of Hermes Agent by Zeryn Agents. It is not
affiliated with or endorsed by Nous Research.

## Upstream Hermes Agent

The pinned upstream project is [Hermes Agent](https://github.com/NousResearch/hermes-agent)
(MIT License, Copyright (c) 2025 Nous Research). The full MIT license text and
the upstream fork notice are in [`LICENSE`](LICENSE), which is shipped beside
the binaries and in every release archive.

Portions of the bundled `skills/` tree are copied from upstream Hermes Agent
under the same MIT license. Individual skills that carry their own license
files retain those notices:

- `skills/creative/humanizer/LICENSE` — MIT, Copyright (c) 2025 Siqi Chen
- `skills/productivity/microsoft-office/LICENSE` — MIT, Copyright (c) 2026 Nous Research
- `skills/productivity/pdf/LICENSE` — MIT, Copyright (c) 2026 Nous Research

## Rust dependencies

Hermex links third-party Rust crates listed in `Cargo.lock`. Their licenses
are restricted to the permissive set validated by `cargo deny` (`deny.toml`:
MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, BSL-1.0, ISC, Unicode-3.0,
Unlicense, Zlib, 0BSD, and Apache-2.0 WITH LLVM-exception). Each crate retains
its own copyright and license terms; full license texts are available in the
crates.io source distribution for the exact versions in `Cargo.lock`.

Direct dependencies: `base64`, `chrono`, `chrono-tz`, `clap`, `enable-ansi-support`,
`flate2`, `futures-util`, `rand`, `rcgen`, `rusqlite` (bundled SQLite, public
domain), `rustix`, `rustls`, `rustls-native-certs`, `rustls-pemfile`,
`rustyline`, `serde`, `serde_json`, `serde_yaml`, `sha2`, `tokio`,
`tokio-tungstenite`.

## Desktop renderer

The optional Hermex Desktop shell embeds the upstream Hermes React renderer
built in CI from the pinned upstream tag, plus Hermex overlays and bridge code.
Upstream renderer packages retain their respective licenses; Hermex's own
overlay and bridge sources are MIT.

## OAuth client credentials

Hermex does not bundle or reuse Nous Research's Google Cloud OAuth client or
any Nous Portal client credentials. Public third-party CLI OAuth client IDs
for Codex and xAI are not bundled either: subscription OAuth requires a
provider-issued client ID supplied by the operator (`HERMEX_CODEX_OAUTH_CLIENT_ID`
or `HERMEX_XAI_OAUTH_CLIENT_ID`, or the CLI `--client-id` flag where
available). Standard API-key provider access remains available for every
supported provider. See `docs/COMPLIANCE.md`.
