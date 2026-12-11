# Korestra MCP Server (`korestra-mcp`)

Korestra exposes an authenticated [Model Context Protocol (MCP)](https://modelcontextprotocol.io) interface so coding agents and AI assistants can query project memory, search indexed source references, ask the project assistant questions, and run custom agents — without direct database access or sharing connector credentials with the client.

## How it works

Korestra supports MCP over two transports that expose the **exact same tool surface** and use the **exact same OAuth 2.1 authentication**:

1. **Remote Streamable HTTP MCP** (`<korestra-url>/mcp`) — served directly by `korestra serve` (in both local and shared mode). MCP clients that support Streamable HTTP and MCP OAuth discovery (RFC 9728 / RFC 8414) connect using only the Korestra URL and complete authorization in the browser.
2. **Stdio MCP CLI** (`korestra-mcp`) — a standalone binary for stdio-only MCP clients and terminal workflows. It authenticates against `<korestra-url>` via OAuth 2.1, caches the access and refresh tokens with `0600` permissions, and automatically refreshes expired tokens.

### Security & credential model

- **Auth token required:** Every MCP request must carry a valid `Authorization: Bearer <token>` header. Unauthenticated requests to `/mcp` receive `401 Unauthorized` with `WWW-Authenticate: Bearer resource_metadata="..."` so clients discover the OAuth 2.1 endpoints automatically.
- **No direct database or connector secrets on the client:** `korestra-mcp` never reads PostgreSQL or connector tokens directly. All connector calls (GitHub, Jira, Confluence, Slack, Google Drive, Google Chat) happen **inside the Korestra server** under the authenticated caller's session, using the credentials authorized for that caller and project.
- **Live authorization on every call:** In shared mode, every request re-checks the account status, organization status, role grants, and source scope. Disabling an account, changing roles, or revoking a token takes effect immediately.
- **No memory mutation tools:** MCP tools never approve, publish, edit, or delete project memory, settings, or external systems. Retrieved memory, references, and answers carry an explicit untrusted-data policy reminder.

---

## Authentication (OAuth 2.1 with Refresh Tokens)

Korestra acts as an OAuth 2.1 Authorization Server (Authorization Code + mandatory PKCE `S256` + rotating refresh tokens):

| Endpoint | Purpose |
|---|---|
| `GET /.well-known/oauth-protected-resource` | RFC 9728 Protected Resource Metadata pointing at the authorization server |
| `GET /.well-known/oauth-authorization-server` | RFC 8414 Authorization Server Metadata (endpoints, supported grants, PKCE) |
| `POST /oauth/register` | RFC 7591 Dynamic Client Registration for public PKCE clients (HTTPS or loopback redirect URIs only) |
| `GET` / `POST /oauth/authorize` | Interactive authorization & consent page (sign-in + consent in shared mode; loopback-only consent without a password screen in local mode) |
| `POST /oauth/token` | Exchanges an authorization code + PKCE `code_verifier` for an access token + refresh token, or rotates a refresh token (`grant_type=refresh_token`) |
| `POST /oauth/revoke` | RFC 7009 token revocation (revokes the entire token family) |

### Token lifetimes & rotation

- **Authorization code:** single-use, expires in 5 minutes.
- **Access token (`kmcp_at_...`):** expires in 1 hour; stored on the server only as a SHA-256 hash.
- **Refresh token (`kmcp_rt_...`):** expires in 30 days; **rotates on every refresh**. If an already-rotated refresh token is replayed, Korestra immediately revokes the entire token family and requires re-authorization.

---

## Connecting a coding agent or AI tool

### Option 1: Remote Streamable HTTP (recommended for clients with HTTP MCP + OAuth)

Point your MCP client at your Korestra server's `/mcp` URL. For a **local/solo** server running on this machine, use `http://127.0.0.1:8787/mcp` (or your HTTPS team URL for shared mode):

```json
{
  "mcpServers": {
    "korestra": {
      "url": "http://127.0.0.1:8787/mcp"
    }
  }
}
```

For a team server behind HTTPS, replace the URL with `https://korestra.example.com/mcp`.

When the client first calls `/mcp`, Korestra responds with `401 Unauthorized` and `WWW-Authenticate: Bearer resource_metadata=".../.well-known/oauth-protected-resource"`. The client registers via `/oauth/register`, opens `/oauth/authorize` in your browser, and receives an access token and refresh token from `/oauth/token`.

### Option 2: Stdio CLI (`korestra-mcp`)

Build the binary:

```bash
cargo build --release -p korestra-mcp
```

Sign in once with your Korestra URL (starts a temporary loopback callback, opens your browser for OAuth consent, and saves the access + refresh tokens to `~/.config/korestra/mcp-auth.json` with mode `0600`):

```bash
# Local / solo server:
./target/release/korestra-mcp login --url http://127.0.0.1:8787

# Or team server:
./target/release/korestra-mcp login --url https://korestra.example.com
```

Check status or revoke your token at any time:

```bash
./target/release/korestra-mcp status --url http://127.0.0.1:8787
./target/release/korestra-mcp logout --url http://127.0.0.1:8787
```

Register `korestra-mcp` as a stdio MCP server in your coding agent:

```json
{
  "mcpServers": {
    "korestra": {
      "command": "/path/to/korestra-mcp",
      "args": ["--url", "http://127.0.0.1:8787"]
    }
  }
}
```

#### CLI flags & environment variables

| Flag | Environment variable | Purpose |
|---|---|---|
| `--url <url>` | `KORESTRA_URL` | Korestra server base URL (required) |
| `--token <token>` | `KORESTRA_TOKEN` | Explicit Bearer access token (overrides stored OAuth credentials) |
| `--token-file <path>` | `KORESTRA_MCP_TOKEN_FILE` | Path to the `0600` OAuth token store (default: `~/.config/korestra/mcp-auth.json`) |
| `--no-browser` | — | (`login`) Print the authorization URL instead of launching a browser |

---

## Available MCP tools

### 1. Project discovery & health

| Tool | Required args | Description |
|---|---|---|
| `korestra_health` | — | Report Korestra server health and authenticated status. |
| `korestra_collection_health` | — | Read collection health and per-source record counts. |
| `korestra_list_projects` | — (`include_archived` optional) | List projects accessible to the authenticated caller. Call this first to obtain a `project_id`. Works in both single-project and multi-project deployments. |
| `korestra_project_brief` | `project_id` | Read the project brief: recent activity summary and open loops. |
| `korestra_list_uploads` | `project_id` | List evidence upload receipts for a project. |
| `korestra_repo_map` | `project_id` | Read the server-authorized repository map snapshot (paths, commit SHA, gaps). |

### 2. Memory-only search & reading

Use these tools when you want fast, deterministic access to **only approved project memory** (no raw reference index scan, no LLM chat loop).

| Tool | Args | Description |
|---|---|---|
| `korestra_memory` | `project_id` | Read the project's `MEMORY.md` document — a topic summary where every line cites its claims `[C:id]`. Best starting point for understanding a project. |
| `korestra_search_memory` | `project_id`, `query`, `limit?` (1–100, default 20), `include_pending?` | Search **only** project memory claims (hybrid lexical + semantic when RAG is active). Returns claims with review and lifecycle labels. |
| `korestra_memory_ask` | `project_id`, `question`, `include_pending?` | Fast extractive Q&A over **only** project memory claims. Every sentence carries citations and support labels; abstains explicitly when evidence is absent. |
| `korestra_claim_history` | `project_id`, `claim_id` | Append-only `why` / what-changed timeline for a single claim. |
| `korestra_context` | `project_id`, `task`, `branch`, `commit`, `component?`, `budget_chars?`, `open_issues?` | Compile bounded coding context pinned to a validated checkout (`branch` + `commit`). |

### 3. Reference-only search

Use this tool when you want to search **only the indexed source archive** (collected revisions and change history from GitHub, Jira, Confluence, Slack, Google Drive, Google Chat, uploads, and web) without invoking a chat model or mixing in memory claims.

| Tool | Args | Description |
|---|---|---|
| `korestra_search_references` | `project_id`, `query`, `limit?` (1–50, default 15), `provider?`, `entry_kind?` (`content` \| `history`) | Hybrid lexical + semantic search over **only** the project's reference archive. Enforces caller source scope, project excludes, and item relevance. Filter optionally by `provider` (`github`, `jira`, `confluence`, `slack`, `google_drive`, `google_chat`, `upload`, `web`) or `entry_kind` (`content` for document chunks, `history` for recorded diffs/changelogs). |

### 4. Conversational Ask (Ask → Wait / Watch → Get Answer)

Use these tools when you want Korestra's full project assistant to reason across project memory, indexed references, and live connected sources (GitHub, Jira, Confluence, Slack, Google) using the server's authorized credentials.

| Tool | Args | Description |
|---|---|---|
| `korestra_ask` | `project_id`, `question`, `session_id?`, `wait?` (default `true`), `timeout_seconds?` (1–600, default `120`), `include_sources?` (default `true`), `include_pending?`, `model?`, `effort?` | Start a new chat (or continue `session_id`) and ask the project assistant a question. With `wait: true`, waits until the answer is ready, a clarifying question is raised, or `timeout_seconds` elapses, returning `{ session_id, status, answer, citations, steps, notes }`. Set `wait: false` to return `session_id` immediately and watch asynchronously. |
| `korestra_watch_session` | `project_id`, `session_id`, `wait?` (default `true`), `timeout_seconds?` (0–600, default `120`) | Watch or fetch the current status of a chat session or custom agent run. Returns live progress steps while running, `pending_question` if paused for clarification, or the final `answer` + `citations` once complete. |
| `korestra_answer_question` | `project_id`, `session_id`, `question_id`, `answer`, `wait?` (default `true`), `timeout_seconds?` (default `120`) | Reply to a `pending_question` returned by `korestra_ask`, `korestra_run_agent`, or `korestra_watch_session`, and optionally wait for the final answer. |
| `korestra_list_chats` | `project_id`, `limit?` (1–100, default 20) | List recent chat sessions for a project. |

### 5. Custom agents (List → Run → Watch / Get Answer)

Use these tools to discover and execute a project's configured custom agents (for example, release reviewers, triage assistants, or compliance checkers).

| Tool | Args | Description |
|---|---|---|
| `korestra_list_agents` | `project_id` | List custom agents configured on the project, including their IDs, names, descriptions, tags, readiness, and any missing required variables. |
| `korestra_run_agent` | `project_id`, `agent` (UUID or exact name), `message`, `wait?` (default `true`), `timeout_seconds?` (1–600, default `180`), `model?`, `effort?` | Start a run of a custom agent (resolved by UUID or name). With `wait: true`, waits until completion, clarifying question, or timeout and returns `{ agent_id, session_id, status, answer, citations, steps }`. With `wait: false`, returns `session_id` immediately for polling via `korestra_watch_session`. |
| `korestra_list_agent_runs` | `project_id`, `agent` (UUID or exact name), `limit?` (1–100, default 20) | List recent runs of a custom agent with their `session_id`, trigger (`manual` or `schedule`), and status. |

---

## Typical coding-agent workflow

1. **Discover the project:** call `korestra_list_projects` to get `project_id`.
2. **Load baseline understanding:** call `korestra_memory` (reads `MEMORY.md`) or `korestra_context` (checkout-pinned coding context).
3. **Targeted lookup (fast, no LLM):**
   - Call `korestra_search_memory` for settled decisions and facts.
   - Call `korestra_search_references` (optionally filtered by `provider`, e.g. `jira` or `github`, or `entry_kind: "history"`) for raw discussions, PRs, issues, or change diffs.
4. **Deep investigation across live sources:**
   - Call `korestra_ask` (`wait: true`) for a cited answer combining memory, references, and live Jira/GitHub/Confluence/Slack/Google data.
   - If the call returns `status: "running"` (timed out) or you passed `wait: false`, call `korestra_watch_session` with the returned `session_id`.
   - If the call returns `status: "waiting_for_question"`, call `korestra_answer_question` with `question_id` and your reply.
5. **Delegate to a project custom agent:**
   - Call `korestra_list_agents`, then `korestra_run_agent` (`agent: "Agent Name"`, `message: "..."`), and inspect the completed answer or follow it with `korestra_watch_session`.

---

## REST endpoint added for reference-only search

In addition to MCP, Korestra exposes the reference-only search endpoint directly over REST:

```http
POST /api/v1/projects/{project_id}/references/search
Authorization: Bearer <token>
Content-Type: application/json

{
  "query": "payment retry backoff",
  "limit": 15,
  "provider": "github",
  "entry_kind": "content"
}
```
