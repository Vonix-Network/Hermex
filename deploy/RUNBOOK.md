# Production runbook — Hermes Agent (Rust)

Everything here is a real command with a read-back check. Nothing is assumed.

## 1. Build the release artifact

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /opt/hermes-rs/src
cargo build --release --locked
```

Read back:

```bash
ls -lh target/release/hermes
target/release/hermes version
```

## 2. Install

```bash
sudo install -d -o hermes -g hermes -m 0750 /opt/hermes-rs/bin
sudo install -d -o hermes -g hermes -m 0750 /opt/hermes-rs/workspace
sudo install -d -o hermes -g hermes -m 0750 /etc/hermes-rs

sudo install -o root -g root -m 0755 \
  target/release/hermes /opt/hermes-rs/bin/hermes

sudo install -o root -g root -m 0644 \
  deploy/hermes-rs.service /etc/systemd/system/hermes-rs.service

sudo install -o hermes -g hermes -m 0600 \
  deploy/hermes.env.example /etc/hermes-rs/hermes.env
```

Then edit `/etc/hermes-rs/hermes.env` on the host and fill in the two secrets.
Generate the inbound token with:

```bash
openssl rand -hex 32
```

Do not paste secrets into chat, a shell history file, or a git remote.

## 3. Start and verify

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now hermes-rs
systemctl is-active hermes-rs          # expect: active
```

Read back liveness (unauthenticated by design):

```bash
curl -fsS http://127.0.0.1:8080/health
# {"status":"ok"}
```

Read back that auth is actually enforced — this MUST be 401:

```bash
curl -s -o /dev/null -w '%{http_code}\n' \
  -X POST http://127.0.0.1:8080/v1/chat \
  -H 'content-type: application/json' \
  -d '{"message":"hello"}'
# 401
```

Then with the token (read from the file, never echoed):

```bash
set -a; . /etc/hermes-rs/hermes.env; set +a
curl -fsS -X POST http://127.0.0.1:8080/v1/chat \
  -H "authorization: Bearer $HERMES_SERVER_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"message":"reply with the single word ok"}'
```

## 4. Verify graceful shutdown

A deploy must not kill in-flight work or leave sockets half-open.

```bash
sudo systemctl stop hermes-rs
journalctl -u hermes-rs -n 20 --no-pager | grep -i 'shutdown signal received'
# expect the drain line
systemctl is-active hermes-rs          # expect: inactive
```

## 5. Verify the rate limiter

```bash
set -a; . /etc/hermes-rs/hermes.env; set +a
for i in $(seq 1 35); do
  curl -s -o /dev/null -w '%{http_code} ' \
    -X POST http://127.0.0.1:8080/v1/chat \
    -H "authorization: Bearer $HERMES_SERVER_TOKEN" \
    -H 'content-type: application/json' \
    -d '{"message":"ping"}'
done; echo
# Expect 200s then a run of 429s once HERMES_RATE_LIMIT is reached.
```

## 6. Verify the bind guard

A non-loopback bind without `HERMES_AUTH_MODE=required` must refuse to start:

```bash
# in config.yaml set bind: 0.0.0.0:8080 and HERMES_AUTH_MODE=loopback
sudo systemctl restart hermes-rs
journalctl -u hermes-rs -n 20 --no-pager | grep -i 'refusing to bind'
# expect the refusal; the service must not be listening
```

## 7. Upgrade

```bash
sudo systemctl stop hermes-rs
sudo install -o root -g root -m 0755 target/release/hermes /opt/hermes-rs/bin/hermes
sudo systemctl start hermes-rs
systemctl is-active hermes-rs
curl -fsS http://127.0.0.1:8080/health
```

Roll back by re-installing the previous binary; the workspace and config are
untouched by an upgrade.

## 8. Discord bot

The bot is a second unit beside the HTTP server. It needs its own env file so a
token rotation never touches provider credentials.

```bash
sudo install -d -o hermes -g hermes -m 0750 /etc/hermes-rs
sudo install -d -o hermes -g hermes -m 0750 /var/lib/hermes-rs
sudo install -o hermes -g hermes -m 0600 \
  deploy/discord.env.example /etc/hermes-rs/discord.env
sudo install -o root -g root -m 0644 \
  deploy/hermes-discord.service /etc/systemd/system/hermes-discord.service
```

Fill `DISCORD_BOT_TOKEN=` in `/etc/hermes-rs/discord.env` on the host. Never paste
it into chat or a shell history file.

**Set the channel allowlist in the unit.** The bot refuses to start with an empty
list, so edit `ExecStart` and add one `--channel <id>` per channel before enabling.

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now hermes-discord
systemctl is-active hermes-discord       # expect: active
```

Read back that it actually reached Discord — a bot that starts but never
identifies is the common failure:

```bash
journalctl -u hermes-discord -n 30 --no-pager | grep -iE 'ready|identified|error'
```

### Refusal checks (run these before trusting the unit)

```bash
# 1. No allowlist: must exit 1, must not connect.
sudo -u hermes /opt/hermes-rs/bin/hermes discord --token-env DISCORD_BOT_TOKEN
# stderr: no --channel given: refusing to start...
echo $?    # 1

# 2. Token unset: must exit 1 and must NOT echo the token or its value.
sudo -u hermes env -u DISCORD_BOT_TOKEN /opt/hermes-rs/bin/hermes discord --channel 1
# stderr: environment variable DISCORD_BOT_TOKEN is unset
echo $?    # 1
```

### Answering behaviour

- Only channels in the allowlist are answered. Everything else is ignored.
- Messages from bots (including the bot itself) are ignored via `author.bot`.
- A leading `<@bot_id>` mention is stripped before the text reaches the agent.
- Replies over `--max-reply-chars` (default 1900) are chunked.
- The token is read from the env var **named** by `--token-env`. It is never a
  struct field, never in `Debug`, never in an error message, never logged.

## 9. Benchmark sweeps (Harness²)

```bash
# The surface a harness tree is validated against
/opt/hermes-rs/bin/hermes harness surface

# Read a real tree off disk and validate it
/opt/hermes-rs/bin/hermes harness validate --dir /path/to/harness

# A real end-to-end run: proposer -> candidates -> judge -> composed harness
/opt/hermes-rs/bin/hermes harness demo --task smoke --k 1
# task: smoke / R: 4 / P: 3 / identity: PASS (R=4k, P=3k)

# A benchmark sweep. Needs a JobBench checkout (dataset is NOT vendored).
/opt/hermes-rs/bin/hermes harness sweep \
  --dataset /var/lib/hermes-rs/job-bench/dataset/main \
  --split all \
  --run-root /var/lib/hermes-rs/sweeps
```

The sweep prints a summary and CSV rows. **Read the `failed` count, not just
`merged`** — a sweep that looks clean because tasks were dropped is the failure
mode the report exists to prevent.

JobBench is public on Hugging Face (`JobBench/job-bench`, `dataset/**`). It is not
vendored into this repo; materialise it before running a sweep.

## 10. What is NOT covered yet

State these plainly when reporting status:

- **No streaming (SSE).** One JSON document per request.
- **No cron or credential store.** `config.yaml` carries the flags; the
  subsystems are not implemented.
- **Sessions are in memory.** A restart drops them.
- **The benchmark datasets are not vendored.** JobBench/LAB/WorkBuddy must be
  materialised separately; the Codex substrate is implemented but no live model
  sweep has been run against a real dataset.
- **The demo proposer and judge are deterministic stubs.** `CliProposer` and
  `CliJudge` exist and shell out to a coding CLI, but the end-to-end proof above
  uses stubs — it proves the wiring and the budget identity, not model quality.
