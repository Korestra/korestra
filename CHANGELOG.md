# Changelog

All notable changes to this project are written here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html): a breaking change to
the public surface of the `korestra` crate raises the version.

## 0.1.0 — 2026-12-10

The first public release.

- One project, used by one person on this machine without sign-in, or by a team
  with accounts, invitations and roles.
- Everything that can be set in the app is set there and kept in the database:
  connector logins, the model, the agent and chat settings, the sign-in apps.
  The environment holds only the machine's own settings (`.env.example`).
  `korestra project settings` and `korestra connector set` set the same values
  from a terminal, secrets on standard input.
- A team server makes its first administrator on a setup screen, with a
  one-use setup code printed at the first start; the first project is then set
  up in the app.
- Sources: GitHub, Jira, Confluence, Slack, Google Drive and Google Chat, read
  through read-only API calls; uploaded files; web pages on request. A link may
  be as narrow as the project: a folder of a repository, a Jira filter, search
  or board, a Confluence folder or page tree, a Drive folder.
- Project memory: statements with exact quotes, checked against the evidence
  before anything is kept; conflicts wait for a person.
- References: everything collected, with who changed what and when, searchable
  from chat.
- The project agent, chat, custom agents with schedules, and commands on this
  machine behind an approval card. The agent watches places it finds tightly
  bound to the project, as narrow as they need to be. GitHub search stays
  within the project's repositories and owners, and pages.
- Backup and restore of the ledger and the evidence bytes.
- The `korestra` crate: the whole program as a library, with an application
  builder and extension points for programs that embed it.
