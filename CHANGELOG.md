# Changelog

All notable changes to this project are written here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html): a breaking change to
the public surface of the `korestra` crate raises the version.

## Unreleased

### Fixed

- A write card (a Jira issue, a Google Doc, a Slack message) applied the draft
  as last saved: edits not saved with Save draft were left out. Apply now saves
  them first.

### Removed

- Frequent questions: the project agent's separate runs that prepared answers
  to questions asked repeatedly in chat, the Frequent questions and Asked often
  cards, `korestra agent faq`, `korestra agent run --faq`, the
  `/api/v1/projects/{id}/faq` routes and the settings `KORESTRA_FAQ_EVERY_HOURS`
  and `KORESTRA_FAQ_MIN_ASKS`. The scheduled agent is still told what people
  ask in chat. Schema version 2 drops the questions' table. Breaking for
  programs built on the crate: `api::faq`, `RunOptions::faq` and
  `project_agent::FAQ_INSTRUCTION` are gone; `api::asked` holds what remains.
- The playbook: marking the memory section "How the work is done" as steps,
  the Memory card that did it, the chat's "Walk the playbook" box for a custom
  agent's run, the `/api/v1/projects/{id}/playbook` routes and the run
  request's `walk_playbook` field. A custom agent reads memory as before, and
  its own instructions say how its work is done. The custom-agent prompt is
  version 11. Schema version 2 drops the steps' table. Breaking for programs
  built on the crate: `api::playbook` is gone.

## 0.1.0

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
