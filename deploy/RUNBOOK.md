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

## 8. What is NOT covered yet

State these plainly when reporting status:

- **No streaming (SSE).** One JSON document per request.
- **No gateway/cron/credential store.** `config.yaml` carries the flags; the
  subsystems are not implemented.
- **No multi-platform adapters** beyond the Discord bot crate.
- **Sessions are in memory.** A restart drops them.
- **The Harness² layer is a foundation**, not a runnable benchmarking system —
  see the port README for the exact gap list.
