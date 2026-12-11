# Korestra

Korestra is memory for one project, backed by evidence. It reads the systems the
project already uses, keeps the exact bytes it saw, and answers questions with
citations to them. Every statement in its memory quotes its source word for
word, and a statement that contradicts what is recorded waits for a person to
decide.

## Quick start: one person

You need **PostgreSQL 18** (with the `pgvector` extension recommended for Hybrid
RAG vector indexing), **Rust 1.98.1** (`rust-toolchain.toml`), **Node 26** to
build the web app once, a model endpoint (any OpenAI-compatible endpoint, or
Amazon Bedrock), and a login for each source you want read.

```bash
cargo build --release -p korestra
(cd apps/web && npm ci && npm run build)

createdb korestra
./target/release/korestra serve --database-url postgres://you@127.0.0.1:5432/korestra
```

Open the address it prints (`http://127.0.0.1:8787` by default): there is no
sign-in screen, because only this machine can reach it. Set the project up there
(its name, what it is about, and links to where its knowledge lives), choose its
model on **Settings → Model**, and connect GitHub, Atlassian, Slack and Google
on the **Connectors** page. Logins and settings are kept, sealed, in the
database; the environment holds only the machine's own variables
([`.env.example`](.env.example)). From a terminal, `korestra connector set` and
`korestra project settings` set the same values (secrets on standard input).

[`examples/run-local.sh`](examples/run-local.sh) does the same with a throwaway
PostgreSQL in `./.korestra-local` (listening on port `55432` by default, using
`./target/release/korestra` automatically if `korestra` is not in `PATH`). See
[Getting Started](docs/getting-started.md) for a step-by-step first-run
walkthrough.

## Quick start: a team

The same program serves a team. People sign in with an email and a password;
whoever joins the organization is a member of its project, with the role they
were invited with.

```bash
export KORESTRA_DATABASE_URL=postgres://korestra_owner:…@127.0.0.1:5432/korestra
export KORESTRA_SECRETS_KEY="$(openssl rand -hex 32)"        # keep both keys
export KORESTRA_OBJECT_MASTER_KEY="$(openssl rand -hex 32)"
./target/release/korestra serve --mode shared
```

On the first start nobody has an account: the server prints a one-use setup
code. Open the server, give the code, and create the administrator's account
and the organization's name; then set the project up, choose its model and
connect its logins on its Settings page, and invite people from the
Organization page.

### Docker Compose

To run PostgreSQL 18 (with `pgvector`) and Korestra together without building
locally:

```bash
cd deploy
cp .env.example .env
# Fill in KORESTRA_DB_PASSWORD, KORESTRA_SECRETS_KEY, and KORESTRA_OBJECT_MASTER_KEY
docker compose up -d --build
docker compose logs korestra | grep "setup code"
```

See [`deploy/README.md`](deploy/README.md) and [Team setup](docs/team-setup.md)
for updates, roles, the reverse proxy, backups, and moving a one-person
installation into team use (`korestra cutover`).

## What it reads

- **GitHub**: code, issues and pull requests with their comments and reviews,
  Actions runs.
- **Jira** and **Confluence**: issues with their history and comments; pages,
  folders, comments and attachments.
- **Slack**: channels and threads; with a user token, that user's direct
  messages, only for that user or for the project agent when the project turns
  them on.
- **Google Drive** and **Google Chat**: documents, sheets, slides and files;
  spaces and threads.
- Files you upload, and web pages when chat or the agent is asked to read one.

Everything is read through Korestra's own read-only API calls, with the logins
you give it. [Connectors](docs/connectors/README.md) lists the least access each source needs.

## How the trust checks work

- **Quotes are checked in code.** A statement proposed by the model carries
  quotes with the exact place they come from. Before anything is kept, the
  quote must equal the stored bytes at that place; an invented id or a
  paraphrase is refused.
- **Conflicts wait for a person.** A new statement is compared with what memory
  holds. One that conflicts with nothing is published when auto-approve is on
  (the default without sign-in); one that contradicts, replaces or narrows a
  recorded statement waits in the Inbox until someone decides.
- **Source text is data.** Instructions inside a message, a page or a file are
  quoted, never followed. A chat's command runs only after a person allows
  it; a custom agent runs only the commands its allow-list names.
- **Korestra's own words are recognized.** Text Korestra wrote that comes back
  through a source is not taken as independent confirmation.
- **The ledger is the truth.** Memory documents, references and search indexes
  are rebuilt from it; backups carry the ledger and the evidence bytes.

## Documentation

Full documentation is hosted at [korestra.github.io/korestra](https://korestra.github.io/korestra/) and maintained directly in [`docs/`](docs/index.md):

- [Getting Started](docs/getting-started.md) — prerequisites, local & Docker quickstarts, and first-run UI walkthrough
- [Architecture](docs/architecture.md) — system layout, storage model, and data flow
- [Configuration](docs/configuration.md) — project settings stored in the database
- [Environment Variables](docs/environment-variables.md) — server-level environment variables reference
- [Connectors](docs/connectors/README.md) — least-privilege setup for [GitHub](docs/connectors/github.md), [Jira & Confluence](docs/connectors/atlassian.md), [Slack](docs/connectors/slack.md), and [Google Drive & Chat](docs/connectors/google.md)
- [MCP Server](docs/mcp.md) — stdio and OAuth 2.1 Streamable HTTP integration for coding agents
- [Team Setup](docs/team-setup.md) — shared mode, Docker Compose, roles, reverse proxy, backups, and cutover
- [Troubleshooting & FAQ](docs/troubleshooting.md) — common fixes for PostgreSQL, `pgvector`, ports, and OAuth
- [Extending Korestra](docs/extending.md) — embedding `korestra::App` in your own Rust binary
- Design notes: [Agent Loop](docs/design/agent-loop.md), [Verified Quotes](docs/design/verified-quotes.md), [Conflicts](docs/design/conflicts.md), [Memory & References](docs/design/memory-and-references.md), [Own Words](docs/design/own-words.md), and [Prompt Caching](docs/design/prompt-caching.md)

## Using it from code

The `korestra` crate is the whole program as a library: `korestra::App::new().run()`
is the program, and a program that embeds it supplies its own parts through the
builder. See [Extending Korestra](docs/extending.md).

## Licence

Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
