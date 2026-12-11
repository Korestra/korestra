---
layout: home

hero:
  name: Korestra
  text: Evidence-backed project memory
  tagline: Reads the systems your project already uses, keeps the exact bytes it saw, and answers with verified citations.
  actions:
    - theme: brand
      text: Get Started
      link: /getting-started
    - theme: alt
      text: Architecture
      link: /architecture
    - theme: alt
      text: MCP Setup
      link: /mcp
    - theme: alt
      text: GitHub
      link: https://github.com/Korestra/korestra

features:
  - title: Verified quotes in code
    details: Every proposed memory statement quotes exact stored bytes at its source locator; paraphrases and invented IDs are rejected before commit.
    link: /design/verified-quotes
  - title: Conflicts wait for review
    details: Contradictory or narrowing statements pause in the Inbox until a person decides, preserving bitemporal history in PostgreSQL.
    link: /design/conflicts
  - title: Read-only connectors
    details: Built-in read-only API clients for GitHub, Jira, Confluence, Slack, Google Drive, and Google Chat with least-privilege credentials.
    link: /connectors/
  - title: Authenticated MCP server
    details: Expose project memory, indexed references, chat, and custom agents to coding assistants over stdio or OAuth 2.1 Streamable HTTP.
    link: /mcp
---
