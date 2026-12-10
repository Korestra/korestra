# Getting Started

This guide takes you from a fresh checkout to a running Korestra instance with your first project, model, connected source, and cited answer.

![Korestra onboarding flow](/onboarding-flow.svg)

## Prerequisites

For a **local build from source**:

- **PostgreSQL 18** — with the [`pgvector`](https://github.com/pgvector/pgvector) extension recommended for Hybrid RAG vector indexing (Hybrid RAG still works with exact scans if `pgvector` is not installed).
- **Rust `1.98.1`** — pinned in `rust-toolchain.toml` (`rustup` installs it automatically).
- **Node 26** — to build the web app once (`apps/web`).
- **A model endpoint** — any OpenAI-compatible endpoint (OpenAI, Ollama, LiteLLM, etc.) or Amazon Bedrock.

For a **Docker Compose** deployment (team mode):

- **Docker** with the **Compose** plugin (PostgreSQL 18 + `pgvector`, Rust, and Node are handled inside the containers).

---

## Option A: Run locally for one person

Local mode binds to `127.0.0.1:8787` with no sign-in screen because only your machine can reach it.

### 1. Build the server and web UI

```bash
cargo build --release -p korestra
(cd apps/web && npm ci && npm run build)
```

### 2. Start Korestra

**Using an existing PostgreSQL 18 server:**

```bash
createdb korestra
./target/release/korestra serve --database-url postgres://you@127.0.0.1:5432/korestra
```

**Or using a self-contained throwaway PostgreSQL (`examples/run-local.sh`):**

```bash
examples/run-local.sh
```

`examples/run-local.sh` initializes a local PostgreSQL cluster inside `./.korestra-local/pg` on port **`55432`** (override with `KORESTRA_PG_PORT`), creates the `korestra` database, stores evidence in `./.korestra-local/data`, and automatically picks `./target/release/korestra` if `korestra` is not in `PATH`. Press `Ctrl-C` to stop cleanly; run it again to resume with your data intact.

---

## Option B: Run with Docker Compose (team mode)

`deploy/docker-compose.yml` starts PostgreSQL 18 (`pgvector/pgvector:pg18-trixie` with `CREATE EXTENSION IF NOT EXISTS vector`) and Korestra in shared (team) mode on port `8787`:

```bash
cd deploy
cp .env.example .env
```

Edit `deploy/.env` and fill in the three required values (never commit this file):

- `KORESTRA_DB_PASSWORD` — password for the `korestra_owner` database role.
- `KORESTRA_SECRETS_KEY` — generate with `openssl rand -hex 32` (seals stored credentials).
- `KORESTRA_OBJECT_MASTER_KEY` — generate with `openssl rand -hex 32` (seals stored files).

Start the stack and read the one-use setup code:

```bash
docker compose up -d --build
docker compose logs korestra | grep "setup code"
```

Open `http://127.0.0.1:8787` (or your HTTPS reverse proxy URL), enter the setup code, and create the administrator account and organization. See [Team Setup](/team-setup) for reverse proxy configuration, roles, and backups.

---

## First-run UI walkthrough

Once Korestra is running, open `http://127.0.0.1:8787` in your browser:

1. **Create your project**
   - Give the project a name and a short description of what it covers.
   - Add links to where the project's knowledge lives (for example, a GitHub repository or folder, a Jira board or filter, a Confluence space/folder, Slack channels, or a Google Drive folder). Narrow links keep collection focused and fast.

2. **Configure a model (`Settings → Model`)**
   - Choose **OpenAI-compatible** (enter your Base URL, API key, and model ID), **Amazon Bedrock** (enter your Bedrock API key, AWS region, and inference-profile model ID), or a **Local model** (for example, Ollama at `http://127.0.0.1:11434/v1`).
   - Optionally pick a faster **Chat model** separate from the background project agent model.
   - All model keys are sealed in PostgreSQL — you do not need to put them in `.env`.

3. **Connect your sources (`Connectors`)**
   - Open **Connectors** (in team mode: **Project settings → Connectors**) and add read-only credentials for [GitHub](/connectors/github), [Jira & Confluence](/connectors/atlassian), [Slack](/connectors/slack), or [Google Drive & Chat](/connectors/google).
   - You can also set credentials from the terminal with `korestra connector set` (secrets are read from stdin).

4. **Run your first query & review memory**
   - Open **Chat** and ask a question about your project. Korestra searches project memory, indexed references, and live connected sources, returning an answer with clickable citations.
   - Trigger the project agent (or let its daily schedule run) to build project memory from your sources. Every proposed statement is checked word-for-word against stored evidence bytes; any statement that conflicts with existing memory waits in the **Inbox** for your decision.

5. **Connect a coding agent (optional)**
   - Point your MCP-compatible coding agent at `http://127.0.0.1:8787/mcp` or build `korestra-mcp` for stdio. See [MCP Server](/mcp) for copy-pasteable configs.

## Next steps

- [Architecture](/architecture) — how the ledger, evidence store, and verified quotes fit together
- [Configuration](/configuration) — every project setting stored in the database
- [Environment Variables](/environment-variables) — server-level environment variables
- [Troubleshooting & FAQ](/troubleshooting) — fixes for common setup issues
