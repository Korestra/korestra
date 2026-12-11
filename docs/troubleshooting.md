# Troubleshooting & FAQ

Common setup issues and how to fix them.

## `examples/run-local.sh` fails with `korestra: command not found`

Build the release binary from the repository root first:

```bash
cargo build --release -p korestra
(cd apps/web && npm ci && npm run build)
```

`examples/run-local.sh` checks `KORESTRA_BIN`, then `PATH`, then `./target/release/korestra`, and finally `./target/debug/korestra`. If your binary lives elsewhere, pass it explicitly:

```bash
KORESTRA_BIN=/path/to/korestra examples/run-local.sh
```

## PostgreSQL & `pgvector` issues

### Which PostgreSQL version is required?

Korestra is developed and tested against **PostgreSQL 18**. `deploy/docker-compose.yml` uses `pgvector/pgvector:pg18-trixie`.

### Do I need `pgvector` installed?

`pgvector` is **recommended** for Hybrid RAG approximate nearest-neighbor (ANN) vector indexing, and is enabled automatically by `deploy/docker-compose.yml` (`deploy/initdb/10-vector.sql`). Without `pgvector`, Hybrid RAG falls back to exact vector scans (still accurate, just unindexed).

To install `pgvector` on Ubuntu/Debian for PostgreSQL 18:

```bash
sudo apt install postgresql-18-pgvector
psql -d korestra -c "CREATE EXTENSION IF NOT EXISTS vector;"
```

### Port conflicts with `examples/run-local.sh`

`examples/run-local.sh` intentionally starts its local PostgreSQL cluster on port **`55432`** (not `5432`) so it does not collide with an existing system PostgreSQL server. If port `55432` is already in use, override it:

```bash
KORESTRA_PG_PORT=55433 examples/run-local.sh
```

If `initdb` or `pg_ctl` cannot be found, point `PGBIN` at your PostgreSQL 18 `bin` directory:

```bash
PGBIN=/usr/lib/postgresql/18/bin examples/run-local.sh
```

## Database URL variables (`KORESTRA_DATABASE_URL` vs. `KORESTRA_APP_DATABASE_URL`)

- **`KORESTRA_DATABASE_URL`** (or `--database-url`) is the main PostgreSQL connection URL. In shared (team) mode, this is the **database owner** URL: Korestra runs migrations and automatically creates/manages the non-owner `korestra_app` login role for row-level security.
- **`KORESTRA_APP_DATABASE_URL`** is **only** needed on managed databases (such as RDS or Cloud SQL) where the owner role cannot execute `ALTER ROLE`. In that case, create the non-owner `NOSUPERUSER NOBYPASSRLS` role yourself and pass its URL in `KORESTRA_APP_DATABASE_URL`; `KORESTRA_DATABASE_URL` is then used only for migrations.

See [Environment Variables](/environment-variables#database-and-storage) for full details.

## Web UI not loading / missing `apps/web/dist`

`korestra serve` serves the compiled web frontend from `apps/web/dist` by default. If the server starts but the browser shows a missing frontend error, build the web app:

```bash
(cd apps/web && npm ci && npm run build)
```

If you run the `korestra` binary from a directory outside the repository root, set `KORESTRA_WEB_DIST` to the built `dist` folder:

```bash
export KORESTRA_WEB_DIST=/opt/korestra/web
```

## Shared mode refuses to start

### Missing `KORESTRA_SECRETS_KEY` or `KORESTRA_OBJECT_MASTER_KEY`

In shared mode (`--mode shared` or `KORESTRA_MODE=shared`), both 32-byte keys are required and must be identical across all server and worker processes:

```bash
export KORESTRA_SECRETS_KEY="$(openssl rand -hex 32)"
export KORESTRA_OBJECT_MASTER_KEY="$(openssl rand -hex 32)"
```

Keep copies of both keys outside the database. Losing `KORESTRA_SECRETS_KEY` means stored connector tokens and settings cannot be decrypted; losing `KORESTRA_OBJECT_MASTER_KEY` makes stored evidence objects unreadable.

### Refused plain `http://` public URL

In shared mode, Korestra refuses a non-loopback `http://` address in `KORESTRA_PUBLIC_URL` so passwords and sessions are not sent in clear text. Either put an HTTPS reverse proxy (such as `deploy/Caddyfile`) in front of Korestra and set `KORESTRA_PUBLIC_URL=https://...`, or—for a temporary non-production test only—set `KORESTRA_ALLOW_HTTP=on`.

## OAuth callback URL mismatch

When configuring "Sign in with GitHub / Atlassian / Slack / Google" OAuth apps, the callback URL must match:

```text
<address>/api/v1/connectors/<platform>/oauth/callback
```

where `<platform>` is `github`, `atlassian`, `slack`, or `google`:

- **Local mode:** Use `http://127.0.0.1:8787/api/v1/connectors/<platform>/oauth/callback` (note: Slack requires `http://localhost:8787/...` instead of `127.0.0.1`).
- **Team mode behind a reverse proxy:** Set `KORESTRA_PUBLIC_URL=https://your-domain.example.com` so Korestra always advertises that exact origin in OAuth redirects.

## Why are my `.env` model or connector settings ignored?

Korestra **only** reads machine-level server settings (database URL, bind address, port, master keys, reader commands, API base overrides) from the environment. Project settings—model credentials, connector logins, agent schedules, and chat options—are stored sealed in PostgreSQL and configured through the web UI (**Settings** / **Connectors**) or CLI (`korestra project settings`, `korestra connector set`).

See [Environment Variables](/environment-variables) vs. [Configuration](/configuration) for the exact boundary.
