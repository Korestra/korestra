# Architecture

```
  sources (GitHub, Jira, Confluence, Slack, Google, files, web)
        │  read-only API calls, with the project's logins
        ▼
  ┌───────────────┐   exact bytes    ┌──────────────────────────────┐
  │  connectors   │ ───────────────▶ │  evidence store (data dir)   │
  └───────────────┘                  └──────────────────────────────┘
        │ revisions, cursors, gaps                ▲ quotes checked
        ▼                                         │ against the bytes
  ┌──────────────────────────────────────────────────────────────────┐
  │  ledger (PostgreSQL): sources, revisions, statements, evidence,  │
  │  conflicts, decisions, references, agents, runs — every row with │
  │  its tenant and principal, under row-level security              │
  └──────────────────────────────────────────────────────────────────┘
        ▲ proposals                 │ authorized reads
        │ (validated in code)       ▼
  ┌───────────────┐  tools   ┌───────────────┐   ┌──────────────────┐
  │ model gateway │ ◀──────▶ │  agent loop   │──▶│ chat, Inbox,     │
  │ (prompts,     │          │ (project      │   │ Memory, Activity │
  │  providers)   │          │  agent, chat, │   │ — web app, CLI,  │
  └───────────────┘          │  custom)      │   │ MCP server       │
                             └───────────────┘   └──────────────────┘
```

## The ledger

PostgreSQL holds everything that is true about a project: its sources and the
revisions read from them, the statements of its memory and the evidence each
rests on, conflicts and the decisions that settled them, references, agents and
their runs, and who did what. It is the source of truth. The memory document,
the reference index and the search indexes are built from it and can be built
again (`korestra memory`, `korestra references index`).

Every row carries a tenant and a principal, also when one person uses Korestra
without sign-in. Requests run as a non-owner database role under row-level
security, and the tenant comes from the stored session, never from a header.
Authorization is asked before anything is retrieved, ranked or shown to a
model, and again before a result is delivered. A statement that was revoked is
gone at once; restoring an older state does not bring it back.

## Evidence

A connector reads a source through its read-only API and hands over revisions:
the exact bytes, where they came from, and when. The bytes go to the evidence
store under their digest; the ledger records the revision. A listing that could
not be completed is recorded as a gap, never as an empty result, and a cursor
the source no longer accepts is a gap too, not a silent re-read.

Collection runs as jobs stored in the ledger: each is claimed with a lease, runs
at least once, and its effects are idempotent, so a repeated job changes
nothing. Nothing claims to run exactly once.

## The agent loop

The project agent, chat, and each custom agent are the same loop: the model is
given the rules of its kind (`crates/korestra-model/prompts/`), the tools it may
use this turn, and what it already read; it answers with tool calls, the code
runs them, and the results go back as data. Tools read sources live, search the
references, read memory, propose statements, keep references, draft writes for
a person to apply, ask the person a question, or run a command.

What a model proposes is checked in code before it counts: a statement's
quotes must equal the evidence at the place they name, a reference must point
at something the turn actually read, and a write is a draft until a person
applies it. Text read from a source never runs a tool and never authorizes a
change; a chat's command runs only when the person allows it on the approval
card, and a custom agent's only within its allow-list.

## The model gateway

`korestra-model` speaks to any OpenAI-compatible endpoint (Chat Completions or
Responses) and to Amazon Bedrock. It registers each prompt by name and version,
records which prompt and model produced every result, bounds each call by time
and tokens, retries a failed call a bounded number of times, and refuses to
send anything that looks like a credential. Tools are sent in the provider's
own format where the model takes it, and as text otherwise. Prompts are written
so their stable part comes first and can be cached (`docs/design/prompt-caching.md`).

## The crates

| Crate | What it is |
|---|---|
| `korestra` | the program and the library that embeds it (`docs/extending.md`) |
| `korestra-api` | HTTP routes, chat, agents, settings, workers |
| `korestra-storage` | the ledger, the evidence store, the schema |
| `korestra-model` | the model gateway and the prompts |
| `korestra-domain` | statements, evidence, quotes, tenants, roles |
| `korestra-connectors`, `korestra-connector-*` | reading each kind of source |
| `korestra-exec` | running a command with a time limit; reading the web with an address guard |
| `korestra-mcp`, `korestra-mcp-client` | Korestra as an authenticated MCP server (`docs/mcp.md`); MCP servers the agents use |
| `korestra-attachments` | turning files into text |

The web app is `apps/web`; the schema files are in `migrations/` (`V1__baseline.sql`, then one file per change).
