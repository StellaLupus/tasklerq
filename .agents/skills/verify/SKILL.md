---
name: verify
description: End-to-end runtime verification of Tasklerq from a fresh clone using an ephemeral PostgreSQL 18 container and dummy env (never real .env).
---

# Verify Tasklerq End-to-End

Run this procedure to prove the compiled `tasklerq` binary boots, migrates, serves HTTP + admin console, rejects unauthorized input, and shuts down cleanly — using only ephemeral dummy credentials (never `.env` or real tokens).

## Prerequisites

- Docker daemon running locally (for ephemeral `postgres:18-alpine`).
- Rust toolchain matching `rust-toolchain.toml`.

## Steps

### 1. Build the binary

```bash
cargo build --locked
```

### 2. Start an isolated ephemeral PostgreSQL 18 container

Pick unused local ports (example below uses `15499` for Postgres, `18090` for app HTTP, `18091` for admin console):

```bash
PG_CID=$(docker run -d --rm \
  -e POSTGRES_USER=tasklerq \
  -e POSTGRES_PASSWORD=tasklerq \
  -e POSTGRES_DB=tasklerq \
  -p 127.0.0.1:15499:5432 \
  postgres:18-alpine)

until docker exec "$PG_CID" pg_isready -h 127.0.0.1 -p 5432 -U tasklerq -d tasklerq >/dev/null 2>&1; do
  sleep 0.5
done
```

### 3. Migrate and seed (verify idempotency)

```bash
export DATABASE_URL="postgres://tasklerq:tasklerq@127.0.0.1:15499/tasklerq?sslmode=disable"
export ENV=development
export BIND_ADDR=127.0.0.1:18090
export ADMIN_BIND_ADDR=127.0.0.1:18091
export PUBLIC_BASE_URL=http://127.0.0.1:18090
export TASKLERQ_SECRET_KEY="$(openssl rand -base64 32)"

./target/debug/tasklerq migrate
./target/debug/tasklerq migrate   # must be idempotent
./target/debug/tasklerq seed
./target/debug/tasklerq seed      # must be idempotent
```

### 4. Boot `serve` and verify positive paths

```bash
./target/debug/tasklerq serve >/tmp/tasklerq-verify.log 2>&1 &
APP_PID=$!

for _ in $(seq 1 30); do
  if ./target/debug/tasklerq healthcheck --url http://127.0.0.1:18090/health/ready >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
done

# 4a. Built-in healthcheck + HTTP readiness/liveness
./target/debug/tasklerq healthcheck --url http://127.0.0.1:18090/health/ready
curl -sf http://127.0.0.1:18090/health/live
curl -sf http://127.0.0.1:18090/health/ready

# 4b. Admin console responds (setup wizard / login redirect on fresh DB)
ADMIN_CODE=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18091/admin)
test "$ADMIN_CODE" = "200" -o "$ADMIN_CODE" = "302" -o "$ADMIN_CODE" = "303"
```

If the change touches `src/admin_console/` HTML/CSS/HTMX templates, also inspect `http://127.0.0.1:18091/admin` in `/browser` before shutting down.

### 5. Verify intentional error paths

```bash
# 5a. Protected API and /metrics reject missing/invalid bearer token with 401
UNAUTH_API=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18090/api/v1/lists)
test "$UNAUTH_API" = "401"
UNAUTH_METRICS=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18090/metrics)
test "$UNAUTH_METRICS" = "401"

# 5b. CLI capture-render fails cleanly on malformed JSONL (non-zero exit)
if printf '{"id":"bad","unknown":true}\n' | ./target/debug/tasklerq capture-render >/dev/null 2>&1; then
  echo "Expected capture-render to reject invalid input" >&2
  exit 1
fi
```

### 6. Verify graceful shutdown and clean up

```bash
kill -TERM "$APP_PID"
wait "$APP_PID"
docker stop "$PG_CID" >/dev/null
rm -f /tmp/tasklerq-verify.log
```

## Success Criteria

- `migrate` and `seed` succeed twice with exit code `0`.
- `healthcheck`, `/health/live`, `/health/ready`, and admin console listener all succeed.
- Unauthenticated `/api/v1/lists` and `/metrics` return `401`, and invalid `capture-render` JSONL exits non-zero.
- `SIGTERM` stops `tasklerq serve` cleanly (`exit 0`) and no stray Docker container remains.
