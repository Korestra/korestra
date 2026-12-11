# Configuration

<!-- Generated from the settings catalog by `cargo test -p korestra --test configuration_doc_test -- --ignored`. Do not edit by hand. -->

Every project-level setting Korestra supports. These keys are **stored in PostgreSQL** (sealed where they are secret) and configured in the web UI or via `korestra project settings` / `korestra connector set`: connector logins on the **Connectors** page (or, where people sign in, **Project settings → Connectors**), the rest on the project's **Settings** page, and where people sign in the organization's model on **Organization → Model**.

**Not read from the environment:** Setting these keys in `.env` or your shell has no effect. Server-level environment variables (database URL, port, bind address, master keys, and reader commands) are documented in [Environment Variables](/environment-variables) and section 1 of [`.env.example`](https://github.com/Korestra/korestra/blob/main/.env.example) (or [`deploy/.env.example`](https://github.com/Korestra/korestra/blob/main/deploy/.env.example) for Docker Compose).

## Connectors

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `KORESTRA_CONNECTOR_GITHUB` | GitHub | `on`, `off` | This project reads GitHub. |
| `KORESTRA_CONNECTOR_ATLASSIAN` | Atlassian (Jira and Confluence) | `on`, `off` | This project reads Jira and Confluence. |
| `KORESTRA_CONNECTOR_SLACK` | Slack | `on`, `off` | This project reads Slack. |
| `KORESTRA_CONNECTOR_GOOGLE_DRIVE` | Google Drive | `on`, `off` | This project reads Google Drive. |
| `KORESTRA_CONNECTOR_GOOGLE_CHAT` | Google Chat | `on`, `off` | This project reads Google Chat. |

## Connector logins

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `GITHUB_TOKEN` | GitHub token | text; secret | A read-only GitHub token (fine-grained: Contents, Issues, Pull requests, Actions, Metadata — read; classic: repo or public_repo, read:org). |
| `GITHUB_OAUTH` | GitHub sign-in | text; secret | Set by Sign in with GitHub. |
| `ATLASSIAN_SITE` | Atlassian site | text | Your Jira/Confluence site without https://, e.g. acme.atlassian.net. |
| `ATLASSIAN_EMAIL` | Atlassian email | text | The email of the Atlassian account whose API token is below. |
| `ATLASSIAN_TOKEN` | Atlassian API token | text; secret | An API token from id.atlassian.com → Security → API tokens. Its account's read permissions apply. |
| `ATLASSIAN_OAUTH` | Atlassian sign-in | text; secret | Set by Sign in with Atlassian. |
| `SLACK_BOT_TOKEN` | Slack bot token | text; secret | A bot token (xoxb-…) of a Slack app invited to the channels this project reads. |
| `SLACK_TEAM_ID` | Slack team id | text | The workspace id (T0123456789). |
| `SLACK_PROJECT_USER_TOKEN` | Project admin's Slack user token | text; secret | Your own Slack user token (xoxp-…): the project reads Slack as you — every channel you are in, private ones included — beside the bot. Your DMs and group DMs only when the project turns them on (Sources → Where Korestra looks). |
| `SLACK_PROJECT_OAUTH` | Project admin's Slack sign-in | text; secret | Set by Sign in with Slack. |
| `GOOGLE_DRIVE_OAUTH` | Google Drive sign-in | text; secret | Set by Sign in with Google. |
| `GOOGLE_DRIVE_SERVICE_ACCOUNT` | Google Drive service account key | text; secret | A service account's JSON key: the project's own Google identity. |
| `GOOGLE_DRIVE_SUBJECT` | Google Drive: act as | text | Optional: the Workspace user the service account acts as (domain-wide delegation). |
| `GOOGLE_CHAT_OAUTH` | Google Chat sign-in | text; secret | Set by Sign in with Google. |
| `GOOGLE_CHAT_SERVICE_ACCOUNT` | Google Chat service account key | text; secret | A service account's JSON key: the project's own Google identity. |
| `GOOGLE_CHAT_SUBJECT` | Google Chat: act as | text | The Workspace user the service account acts as (domain-wide delegation). |

## Your model

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `MY_LLM_CACHE_TTL` | Your prompt cache lifetime | `1h`, `5m` | How long your chats and custom-agent runs stay cached between your messages, where the model offers a choice (Claude 4.5 onward) — whichever model answers you. Default 1h; 5m writes cost less but expire sooner. The project agent uses the project's. |

## Model

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `LLM_PROVIDER` | Provider | `openai`, `bedrock` | openai = any OpenAI-compatible endpoint (base URL + API key); bedrock = Amazon Bedrock (API key + region). Unset: openai when a base URL is set. |
| `LLM_CHAT_PROVIDER` | Chat provider | `openai`, `bedrock` | The provider chat uses; unset = the provider above. |
| `LLM_BASE_URL` | Base URL | web address | The OpenAI-compatible endpoint, e.g. https://api.openai.com/v1. |
| `KORESTRA_LOCAL_MODEL_NAME` | Local model name | text | A name for a local OpenAI-compatible endpoint, such as Ollama. Shown in the model picker. |
| `KORESTRA_LOCAL_MODEL_URL` | Local model address | web address | Without sign-in: When set, this project — chat and background runs — sends prompts only here, never to a cloud endpoint. Example: http://127.0.0.1:11434/v1. With sign-in: When set, this project — chat and background runs — sends prompts only here, never to a cloud endpoint. Example: https://models.example.com/v1. An address on the server's own network (localhost, 10.…, 192.168.…) is reached only when the server's operator allows it (KORESTRA_ALLOW_PRIVATE_FETCH=on). |
| `KORESTRA_LOCAL_MODEL_ID` | Local model id | text | The model id on that local endpoint. When the address is set, this is the model that is called. |
| `KORESTRA_LOCAL_MODEL_KEY` | Local model key | text; secret | Optional. Many local endpoints ignore it; empty sends the word local. |
| `LLM_API_KEY` | API key | text; secret | The endpoint's API key (on Bedrock, used when no Bedrock API key is set). |
| `AWS_BEARER_TOKEN_BEDROCK` | Bedrock API key | text; secret | An Amazon Bedrock API key. |
| `AWS_REGION` | AWS region | text | The Bedrock region, e.g. us-east-1. |
| `BEDROCK_REGION` | Bedrock region | text | Overrides AWS region for Bedrock alone. |
| `AWS_DEFAULT_REGION` | AWS default region | text | Used when neither region above is set. |
| `BEDROCK_ENDPOINT` | Bedrock runtime endpoint | web address | Host override (a VPC endpoint). |
| `BEDROCK_CONTROL_ENDPOINT` | Bedrock control endpoint | web address | Host override for the model list. |
| `BEDROCK_MANTLE_ENDPOINT` | Bedrock mantle endpoint | web address | Host override where GPT models on Bedrock search the web. |
| `LLM_MODEL` | Model | text | The model for the project agent, Review and memory rewrites (an id the provider lists). |
| `LLM_CHAT_MODEL` | Chat model | text | The model chat starts with; unset = the model above. |
| `LLM_CHAT_MODELS` | Chat models offered | text | Comma-separated: the only models the chat screen may offer. Unset: every listed model. |
| `LLM_REASONING_EFFORT` | Reasoning effort | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | For the agent and memory rewrites. |
| `LLM_CHAT_REASONING_EFFORT` | Chat reasoning effort | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | Chat's default; the chat screen can change it per message. |
| `LLM_CONTEXT_TOKENS` | Context window | number, 1000–10000000 | In tokens, when the provider's model list does not say. Default 256 000; Amazon Bedrock 1 000 000. |
| `LLM_CHAT_CONTEXT_TOKENS` | Chat context window | number, 1000–10000000 | Chat's, when it differs. |
| `LLM_CACHE_TTL` | Agent's prompt cache lifetime | `1h`, `5m` | Without sign-in: How long the project agent's runs and other work for the project stay cached, where the model offers a choice (Claude 4.5 onward). Default 1h; 5m writes cost less but expire sooner. Your chats and custom-agent runs stay cached for an hour. With sign-in: How long the project agent's runs (scheduled or started) and other work for the project stay cached, where the model offers a choice (Claude 4.5 onward). Default 1h; 5m writes cost less but expire sooner. Other models keep their provider's own lifetime. |
| `LLM_MAX_OUTPUT_TOKENS` | Longest answer | number, 256–1000000 | Tokens reserved for one answer. Default 8 192. |
| `LLM_TIMEOUT_SECS` | Call timeout | number, 10–7200 | Seconds a call may wait (for a streamed reply: how long it may go quiet). Default 300. |
| `LLM_STREAM_TIMEOUT_SECS` | Longest streamed reply | number, 10–86400 | Seconds a streamed reply may take in all. Default 1 800. |
| `LLM_TOKEN_BUDGET` | Token cap per agent run | text | A run that reaches it stops cleanly. Unset, 0 or off = no limit. |
| `LLM_CHAT_TOKEN_BUDGET` | Token cap per chat turn | text | Unset, 0 or off = no limit. |
| `KORESTRA_WEB_SEARCH` | Model web search | text | Without sign-in: on \| off \| a search tool type the endpoint offers (on unless set off). Sends the model's query to the provider's search engine. With sign-in: on \| off \| a search tool type the endpoint offers (off unless set on). Sends the model's query to the provider's search engine. |
| `BEDROCK_WEB_SEARCH_EXTERNAL` | Bedrock search reaches the open web | `on`, `off` | Off by default. |

## Agent and chat

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `KORESTRA_REMOTE_EGRESS` | What may be sent to the model | `internal`, `confidential` | Without sign-in: confidential (the default here): Slack direct messages, group DMs, private channels and Google Chat direct messages and group chats may be sent to the model. internal: they are withheld. With sign-in: internal (the default): Slack direct messages, group DMs, private channels and Google Chat direct messages and group chats are withheld. confidential: they are sent. |
| `KORESTRA_AUTO_APPROVE` | Publish statements that conflict with nothing | `on`, `off` | Without sign-in: On unless set off. Off: every statement waits for approval in the Inbox. With sign-in: Off unless set on. Off: every statement waits for approval in the Inbox. |
| `KORESTRA_WIDE_SEARCH` | Read beyond the links | `on`, `off` | When the project searches everywhere, the agent may read everything this project's credentials reach. Off keeps it inside the links. |
| `KORESTRA_AGENT_SCHEDULE` | Scheduled agent runs | `on`, `off` | Off: the agent runs only when started. |
| `KORESTRA_AUTO_DISTILL` | Scheduled agent runs (older name) | `on`, `off` | Older name of the switch above. |
| `KORESTRA_AGENT_MAX_STEPS` | Agent steps per run | number, 1–1000 | Default 150. |
| `KORESTRA_AGENT_COMPACT_AT_PERCENT` | Compact the agent's context at | number, 10–100 | Percent of the model's context window; default 80. |
| `KORESTRA_AGENT_CLEAR_AT_PERCENT` | Clear old tool results at | number, 0–100 | Percent of the model's context window; default 30. 0 = never (only compaction removes them). |
| `KORESTRA_AGENT_CONTINUE_RUNS` | Runs in a row on a backlog | number, 0–100 | Default 10; 0 = off. |
| `KORESTRA_REFERENCE_EVERY_MINUTES` | Reference search interval | number, 1–100000 | Minutes before a source is searched again. Default 60. |
| `KORESTRA_NOTIFY` | Desktop notifications | `on`, `off` | Local mode: notify-send / D-Bus on the machine running Korestra. |
| `KORESTRA_WEB_FETCH` | Read web pages | `on`, `off`, `private` | Without sign-in: Chat and the agent read public web pages and API answers (on unless set off). private also reaches private addresses: this machine's. With sign-in: Chat and the agent read public web pages and API answers (off unless set on). private also reaches private addresses: the server's, when its operator allows it. |
| `KORESTRA_CHAT_COMMAND_ALLOW` | Commands a chat may run | text | Prefixes, one per line (or comma separated): a chat's command runs only when every part of it begins with one (e.g. git status, kubectl get), and the person still allows each. Empty: any command, once allowed. A custom agent has its own list. |
| `KORESTRA_CHAT_MESSAGE_CHARS` | Longest chat message | number, 1000–400000 | Characters; default 100 000. |
| `KORESTRA_CHAT_MAX_CALLS` | Model calls per chat question | number, 1–150 | Each call may use tools; the last one must answer. Default 20. |
| `KORESTRA_CHAT_BRIEF_TOKENS` | Project brief per chat call | number, 500–1000000 | Tokens; default 15 000. |
| `KORESTRA_CHAT_UPLOAD_MAX_MB` | Largest chat file | number, 1–1024 | MB; default 100. |
| `KORESTRA_MEDIA_INLINE_MAX_MB` | Media per model request | number, 1–1024 | MB of images, audio, video sent in one request; default 20. |
| `KORESTRA_SOURCE_IMAGES` | Images from sources | `on`, `off` | On unless set off. Images in what is read (Slack, Jira, Confluence, GitHub, Google Chat, Google Drive, web pages) go to a model that reads images: at most 4 a read, 16 a turn. They are not screened. |
| `KORESTRA_SOURCE_FILES` | Files attached in sources | `on`, `off` | On unless set off. Files attached to what is read (Slack messages, Jira issues, Confluence pages, GitHub issues and pull requests, Google Chat messages) are listed, and chat and the agents read them: PDF, Word, PowerPoint, spreadsheets, text, zip; up to 20 MiB a file. Text that looks like a credential is withheld. |

## Model prices

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `LLM_PRICE_INPUT_PER_MTOK` | Input price | text | US $ per million input tokens of the model. Unset: the provider's list, then LiteLLM's. |
| `LLM_PRICE_OUTPUT_PER_MTOK` | Output price | text | US $ per million output tokens. |
| `LLM_PRICE_CACHE_READ_PER_MTOK` | Cache read price | text | US $ per million cached input tokens read. |
| `LLM_PRICE_CACHE_WRITE_PER_MTOK` | Cache write price | text | US $ per million input tokens written to the cache (the 5-minute cache). |
| `LLM_PRICE_CACHE_WRITE_1H_PER_MTOK` | One-hour cache write price | text | US $ per million input tokens written to Claude's one-hour cache. Unset: LiteLLM's list, else twice the input price. |
| `LLM_CHAT_PRICE_INPUT_PER_MTOK` | Chat input price | text | The same for the chat model. |
| `LLM_CHAT_PRICE_OUTPUT_PER_MTOK` | Chat output price | text |  |
| `LLM_CHAT_PRICE_CACHE_READ_PER_MTOK` | Chat cache read price | text |  |
| `LLM_CHAT_PRICE_CACHE_WRITE_PER_MTOK` | Chat cache write price | text |  |
| `LLM_CHAT_PRICE_CACHE_WRITE_1H_PER_MTOK` | Chat one-hour cache write price | text |  |

## Search and RAG

| Setting | Name on the screen | Value | What it does |
|---|---|---|---|
| `RAG_EMBEDDING_CREDENTIAL_SOURCE` | Embedding credentials | `existing`, `openai`, `bedrock`, `local` | existing (default): reuse this project's existing model credentials and only pick an embedding model; openai / bedrock / local: use separate credentials for embeddings. |
| `RAG_EMBEDDING_MODEL` | Embedding model | text | The embedding model used when Hybrid RAG is enabled (only embedding models from the provider are offered). |
| `RAG_EMBEDDING_BASE_URL` | Embedding base URL | web address | OpenAI-compatible or local endpoint for embeddings, e.g. https://api.openai.com/v1 or http://127.0.0.1:11434/v1. |
| `RAG_EMBEDDING_API_KEY` | Embedding API key | text; secret | API key for the separate OpenAI-compatible (or optional local) embedding endpoint. |
| `RAG_EMBEDDING_BEDROCK_API_KEY` | Embedding Bedrock API key | text; secret | Amazon Bedrock API key for separate Bedrock embedding credentials. |
| `RAG_EMBEDDING_AWS_REGION` | Embedding AWS region | text | The AWS region for separate Bedrock embedding credentials, e.g. us-east-1. |
| `RAG_EMBEDDING_BEDROCK_ENDPOINT` | Embedding Bedrock runtime endpoint | web address | Optional host override (VPC endpoint) for Bedrock embedding calls. |
| `RAG_EMBEDDING_BEDROCK_CONTROL_ENDPOINT` | Embedding Bedrock control endpoint | web address | Optional host override for listing Bedrock embedding models. |
| `RAG_EMBEDDING_DIMENSIONS` | Embedding dimensions | number, 64–4096 | Optional output vector dimension for models that support configurable dimensions (e.g. text-embedding-3-*, amazon.titan-embed-text-v2:0). Leave empty for the model default. |
| `RAG_EMBEDDING_PRICE_INPUT_PER_MTOK` | Embedding input price | text | US $ per million input tokens for the embedding model. Unset: the provider's list, then LiteLLM's price list. |

## The machine's own

Read from the environment only, never set on a page (see [Environment Variables](/environment-variables) and [`.env.example`](https://github.com/Korestra/korestra/blob/main/.env.example)): `KORESTRA_DATABASE_URL`, `KORESTRA_APP_DATABASE_URL`, `KORESTRA_DATA`, `KORESTRA_WEB_DIST`, `KORESTRA_SECRETS_KEY`, `KORESTRA_PORT`, `KORESTRA_BIND`, `KORESTRA_PUBLIC_URL`, `KORESTRA_OBJECT_MASTER_KEY`, `KORESTRA_MODE`, `KORESTRA_SELF_SIGNUP`, `KORESTRA_ALLOW_HTTP`, `KORESTRA_ALLOW_COMMAND_MCP`, `KORESTRA_OCR_COMMAND`, `KORESTRA_TRANSCRIBE_COMMAND`, `KORESTRA_CONVERT_COMMAND`, `KORESTRA_READER_TIMEOUT_SECS`, `KORESTRA_ALLOW_PRIVATE_FETCH`, `KORESTRA_WORKER`, `KORESTRA_SESSION_TTL_HOURS`, `KORESTRA_PRICE_LIST`, `KORESTRA_WORKER_INTERVAL_SECS`, `KORESTRA_GITHUB_API`, `KORESTRA_ATLASSIAN_API`, `KORESTRA_ATLASSIAN_GATEWAY`, `KORESTRA_GOOGLE_USERINFO`, `KORESTRA_GOOGLE_API`, `KORESTRA_GOOGLE_TOKEN_URL`, `KORESTRA_GITHUB_TOKEN_URL`, `KORESTRA_ATLASSIAN_TOKEN_URL`, `KORESTRA_SLACK_TOKEN_URL`, `KORESTRA_GITHUB_OAUTH_SCOPES`, `KORESTRA_ATLASSIAN_OAUTH_SCOPES`, `KORESTRA_SLACK_OAUTH_SCOPES`, `KORESTRA_GOOGLE_OAUTH_SCOPES`, `KORESTRA_CHAT_HEARTBEAT_SECS`, `KORESTRA_MCP_CONNECTOR_TOOLS`, `KORESTRA_URL`, `KORESTRA_TOKEN`, `KORESTRA_MCP_TOKEN_FILE`, `SLACK_URL`, `TZ`.
