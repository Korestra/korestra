# Environment Variables

Korestra separates **server-level environment variables** (documented on this page) from **project-level settings** (model credentials, connector logins, agent schedules, and chat options), which are configured in the web UI or CLI and stored sealed in PostgreSQL. See [Configuration](/configuration) for the full database settings catalog.

Template files in the repository:

- Root template: [`.env.example`](https://github.com/Korestra/korestra/blob/main/.env.example) — complete annotated reference (Section 1 is read from the environment; Sections 2–4 are database setting keys listed for reference).
- Docker Compose template: [`deploy/.env.example`](https://github.com/Korestra/korestra/blob/main/deploy/.env.example) — minimal set for `deploy/docker-compose.yml`.

## Database and storage

| Variable | Default | Mode | What it does |
|---|---|---|---|
| `KORESTRA_DATABASE_URL` | — (required) | Local, Shared | PostgreSQL connection URL of the ledger (`--database-url` overrides it). In shared mode this is the database owner's URL; Korestra applies migrations and serves as the non-owner `korestra_app` role. |
| `KORESTRA_APP_DATABASE_URL` | — | Shared | Optional non-owner role URL (`NOSUPERUSER NOBYPASSRLS`) for managed databases whose owner cannot `ALTER ROLE`. When set, `KORESTRA_DATABASE_URL` is used only for migrations. |
| `KORESTRA_DATA` | `.korestra-data` | Local, Shared | Private data directory for install identity, evidence store, model price list, logs, backups, and `secrets.key` (`--data-dir` overrides it). |
| `KORESTRA_WEB_DIST` | `apps/web/dist` | Local, Shared | Directory of the built web UI bundle when not running from the repository root. |
| `KORESTRA_MIGRATIONS` | — | Local, Shared | Path to SQL migrations when not beside the binary or source tree. |
| `KORESTRA_SECRETS_KEY` | Auto-generated in local mode; **required** in shared mode | Local, Shared | 32+ character key (`openssl rand -hex 32`) sealing connector tokens and settings in PostgreSQL (ChaCha20-Poly1305). Every shared-mode process must use the same key. |
| `KORESTRA_OBJECT_MASTER_KEY` | **Required** in shared mode | Shared | 32+ character key (`openssl rand -hex 32`) sealing stored evidence objects and signing object grants. Losing it loses stored objects. |

## Server, network, and authentication

| Variable | Default | Mode | What it does |
|---|---|---|---|
| `KORESTRA_MODE` | `local` | Local, Shared | `local` (loopback only, no sign-in) or `shared` (team mode with accounts and roles). `--mode` overrides it. |
| `KORESTRA_PORT` | `8787` | Local, Shared | HTTP listening port. |
| `KORESTRA_BIND` | `127.0.0.1` | Shared | Bind address in shared mode (local mode always binds `127.0.0.1`). Keep `127.0.0.1` behind a reverse proxy; use `0.0.0.0` only when exposed directly. |
| `KORESTRA_PUBLIC_URL` | — | Shared | Optional pinned public origin (e.g. `https://memory.example.com`). Set when connector OAuth apps require a fixed callback URL. |
| `KORESTRA_ALLOW_HTTP` | `off` | Shared | Allow a non-loopback `http://` `KORESTRA_PUBLIC_URL`. Off by default so passwords and sessions are not sent in clear text. |
| `KORESTRA_SELF_SIGNUP` | `off` | Shared | When `on`, anyone who reaches the server can create an account (with no project role until an administrator grants one). |
| `KORESTRA_SESSION_TTL_HOURS` | `12` | Shared | Sign-in session lifetime in hours. |
| `KORESTRA_ALLOW_COMMAND_MCP` | `off` | Shared | Allow projects to configure MCP servers that execute a local command on the server. When `off`, only URL-based MCP servers are allowed. |
| `KORESTRA_ALLOW_PRIVATE_FETCH` | `off` | Shared | Allow web reads, model endpoints, and MCP servers to reach private/loopback network addresses on the server's network. |

## Workers, readers, and pricing

| Variable | Default | Mode | What it does |
|---|---|---|---|
| `KORESTRA_WORKER` | `inline` | Local, Shared | Set to `off` on the web server to run scheduled agent runs in a separate `korestra worker --mode shared` process. |
| `KORESTRA_WORKER_INTERVAL_SECS` | `30` | Local, Shared | Seconds between worker polls for due agent runs or collection slots. |
| `KORESTRA_OCR_COMMAND` | — | Local, Shared | Command to OCR scanned PDFs/images (`{file}` is replaced with the quoted file path; stdout is read as text). |
| `KORESTRA_TRANSCRIBE_COMMAND` | — | Local, Shared | Command to transcribe audio/video files (`{file}` placeholder). |
| `KORESTRA_CONVERT_COMMAND` | — | Local, Shared | Command to extract text from legacy `.doc`, `.ppt`, or `.rtf` files (e.g. `pandoc -t plain {file}`). |
| `KORESTRA_READER_TIMEOUT_SECS` | `600` | Local, Shared | Maximum seconds a file reader command may run (max `3600`). |
| `KORESTRA_PRICE_LIST` | LiteLLM GitHub URL | Local, Shared | URL or local file path for model pricing JSON (cached in `<data dir>/model-prices.json`); set to `off` to disable downloads. |
| `TZ` | System UTC offset | Local, Shared | Time zone label recorded with a project's daily collection schedule (e.g. `UTC`, `Europe/London`). |
| `KORESTRA_CHAT_HEARTBEAT_SECS` | `60` | Local, Shared | Seconds between chat turn heartbeats (advanced/testing). |
| `KORESTRA_CHAT_QUESTION_WAIT_SECS` | `1800` | Local, Shared | Seconds a chat waits for a user to answer an interactive question before continuing. |

## OAuth scopes and API endpoint overrides

Use these only when integrating with self-hosted instances, proxies, or custom OAuth scopes:

| Variable | Default | What it does |
|---|---|---|
| `KORESTRA_GITHUB_OAUTH_SCOPES` | `repo read:org` | Space- or comma-separated scopes requested by Sign in with GitHub. |
| `KORESTRA_ATLASSIAN_OAUTH_SCOPES` | Built-in read-only | Override OAuth scopes for Atlassian. |
| `KORESTRA_SLACK_OAUTH_SCOPES` | Built-in read-only | Override OAuth scopes for Slack. |
| `KORESTRA_GOOGLE_OAUTH_SCOPES` | Built-in read-only | Override OAuth scopes for Google. |
| `KORESTRA_GITHUB_API` | `https://api.github.com` | GitHub API base URL override. |
| `KORESTRA_GITHUB_TOKEN_URL` | GitHub default | GitHub OAuth token endpoint override. |
| `KORESTRA_ATLASSIAN_API` | `https://api.atlassian.com` | Atlassian API base URL override. |
| `KORESTRA_ATLASSIAN_GATEWAY` | `https://api.atlassian.com/ex` | Atlassian REST gateway override. |
| `KORESTRA_ATLASSIAN_TOKEN_URL` | Atlassian default | Atlassian OAuth token endpoint override. |
| `KORESTRA_SLACK_TOKEN_URL` | Slack default | Slack OAuth token endpoint override. |
| `SLACK_URL` | `https://slack.com` | Slack API base URL override. |
| `KORESTRA_GOOGLE_API` | Google default | Google API base URL override. |
| `KORESTRA_GOOGLE_USERINFO` | `https://openidconnect.googleapis.com` | Google OpenID Connect userinfo base URL override. |
| `KORESTRA_GOOGLE_TOKEN_URL` | Google default | Google OAuth token endpoint override. |

## MCP CLI (`korestra-mcp`)

| Variable | Default | What it does |
|---|---|---|
| `KORESTRA_URL` | `http://127.0.0.1:8787` | Base URL of the Korestra server (`--url` overrides it). |
| `KORESTRA_TOKEN` | — | Explicit Bearer access token (`--token` overrides it). |
| `KORESTRA_MCP_TOKEN_FILE` | `~/.config/korestra/mcp-auth.json` | Path to the `0600` OAuth token cache (`--token-file` overrides it). |
| `KORESTRA_MCP_CONNECTOR_TOOLS` | `off` | When `on`, exposes Korestra's own GitHub/Jira/Confluence read tools via `korestra-mcp`. |
