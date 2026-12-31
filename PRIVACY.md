# Hermex Privacy Policy

Last updated: December 31, 2026

Hermex is an open-source, locally installed AI agent application. It is a Rust
port built for compatibility with the upstream Hermes Agent. Hermex does not
operate a hosted service that collects your chats, files, or credentials.

## Data stored locally

Hermex stores its profile on your own computer, by default in `~/.hermex`
(`%USERPROFILE%\.hermex` on Windows, or the directory set by `HERMEX_HOME`).
That profile can contain configuration, sessions and transcripts, memory files,
skills, scheduled tasks, logs, and provider credentials or OAuth tokens you
choose to configure. This data stays on your machine unless you, a tool you
enable, or a provider you configure sends it elsewhere. Deleting the profile
directory deletes this local data; uninstalling Hermex keeps the profile unless
you explicitly purge it.

## Data sent to providers you configure

Hermex only works with model and service providers that you configure. When you
run a session, the prompts, conversation context, and any file or tool content
included in that session are sent to the provider you selected (for example an
AI model API, a subscription sign-in provider, a search or messaging service, or
a remote gateway you connect to) so it can produce a response. Each provider's
own privacy policy and terms govern how it handles that data. Review the policy
of every provider before sending sensitive content to it, and use local or
self-hosted providers if you do not want content to leave your machine.

## Credentials

API keys and OAuth tokens you configure are stored in your local Hermex profile
and are sent only to the provider they belong to, for authentication. Hermex
does not bundle shared third-party OAuth client credentials. Never commit
credentials to a repository or share your profile directory.

## Dashboard and network access

The Hermex dashboard and API bind to loopback (`127.0.0.1`) by default and
require a startup token. Hermex makes outbound network connections only for
features you use, such as provider calls, update checks, downloads you request,
messaging gateways you configure, and tools or skills you run. Tools, skills,
and plugins you install or enable can access files and networks according to
your operating-system permissions; only run code you trust.

## Telemetry

Hermex does not include advertising or analytics telemetry and does not sell
personal data. Diagnostic logs are written locally in your profile; sharing a
log with maintainers is your choice, so review it first for sensitive content.

## Contact

Questions about this policy: open an issue in the
[Hermex repository](https://github.com/Vonix-Network/Hermex) or contact the
maintainer at hermex@vonix.network.
