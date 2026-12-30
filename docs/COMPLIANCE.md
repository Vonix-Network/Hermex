# Compliance notes

This page records the license and provider-credential policy Hermex ships
with. It is operational guidance, not legal advice; review provider terms and
the license with counsel before public or commercial redistribution.

## License and attribution

- Hermex is an independent Rust port of Hermes Agent and is distributed under
  the MIT License with the upstream fork notice in [`../LICENSE`](../LICENSE).
- `LICENSE` and [`../THIRD-PARTY-NOTICES.md`](../THIRD-PARTY-NOTICES.md) are
  staged into the Windows zip, Linux tarball, desktop package, MSIX, and
  installed directories. `hermex --version` prints the license/fork notice.
- Do not use Nous Research branding, logos, or registered OAuth credentials.

## OAuth client credentials

Hermex does not bundle public third-party CLI OAuth client IDs.

| Provider | Hermex OAuth behavior | Supported alternative |
|---|---|---|
| Google OAuth / Google Workspace / Gemini | No Google OAuth flow or Google OAuth client is bundled. Any future integration must use the operator's own Google Cloud OAuth client (never Hermes' `google_client_secret.json`). Google AI Ultra `Connect with Gemini` also requires Google approval of the client. | `GOOGLE_API_KEY` / `GEMINI_API_KEY`, or Vertex service-account/ADC credentials. |
| OpenAI Codex subscription OAuth | Requires `HERMEX_CODEX_OAUTH_CLIENT_ID` (profile `.env` or process environment) or `--client-id`. The upstream public Codex CLI client ID is not bundled. | `OPENAI_API_KEY`; or a provider-issued OAuth client with tokens already obtained through an approved flow. |
| xAI OAuth | Requires `HERMEX_XAI_OAUTH_CLIENT_ID` (profile `.env` or process environment) or `--client-id`. The upstream public Grok CLI client ID is not bundled. Runtime resolves and refreshes stored tokens with that client ID. | `XAI_API_KEY`. |
| MiniMax OAuth | User-code/PKCE flow requires `HERMEX_MINIMAX_OAUTH_CLIENT_ID` (profile `.env`, process environment, or `--client-id`). The upstream public MiniMax CLI client ID is not bundled. | `MINIMAX_API_KEY`; or a provider-issued OAuth client. |
| Qwen OAuth | Legacy external Qwen CLI login only: imports the existing `~/.qwen/oauth_creds.json` through `hermex auth add qwen-oauth --type oauth` (discontinued upstream). No Qwen OAuth client ID is bundled or exchanged. | `DASHSCOPE_API_KEY` / Qwen API key. |
| Anthropic / Claude Code | No Anthropic OAuth client ID is bundled. `claude-code` uses an externally supplied token. | `ANTHROPIC_API_KEY`; confirm Anthropic terms before using `CLAUDE_CODE_OAUTH_TOKEN` in a third-party client. |
| OpenRouter | PKCE flow only; no registered client ID. | User authorizes/exchanges their own key. |
| Nous Portal | Fixed `hermes-cli` / `hermes-desktop` client IDs are not used; webapp registration provisions a per-user client. | User's own Nous account token. |

Missing client-ID errors return HTTP 400 from `/api/providers/oauth/{provider}/start`
and print actionable setup text in the CLI. Configure values in the profile
`.env` (`~/.hermex/.env`) or the process environment, then restart Hermex.

## Provider terms and user data

- Use each provider through its supported API-key path unless the provider has
  issued or approved an OAuth client for Hermex.
- Do not copy `.env`, `auth.json`, OAuth token caches, cookies, or Google
  client JSON between Hermes and Hermex profiles; see
  [`MIGRATION-TO-HERMEX.md`](MIGRATION-TO-HERMEX.md).
- Telemetry is disabled by default. If enabled, never include provider
  credentials or Google user data.
- Resolve the remaining operational prerequisites outside the repository:
  Windows Authenticode signing credentials (`docs/CODE-SIGNING.md`), owner
  Meta/WhatsApp accounts for live messaging lanes, and any provider OAuth
  client approval.
