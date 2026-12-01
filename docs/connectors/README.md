# Connectors

Korestra reads each source through its own read-only API calls, with a login
you give it: a token, or "Sign in with …" on the Connectors page (without
sign-in) or the project's Settings → Connectors (with sign-in). Logins are
sealed in the database; they are never read from the environment.

Give each login the least it needs — the pages below say what that is. What a
login can read is all Korestra can read with it; within that, a project reads
only the places it links, unless it is set to search widely. A link may be as
narrow as the project: a folder of a repository others share
(`github.com/<owner>/<repo>/tree/<branch>/<folder>`), a Jira filter, search
or board, a Confluence folder or page and what is under it, a Google Drive
folder, a Slack or Google Chat thread. When a project searches widely, its
agent watches places it finds the same way — the narrowest one that holds
what matters.

- [GitHub](github.md)
- [Jira and Confluence](atlassian.md)
- [Slack](slack.md)
- [Google Drive and Google Chat](google.md)

The "Sign in with …" buttons need an OAuth app of your own on each platform,
registered with the read-only scopes listed on its page and the callback
`<address>/api/v1/connectors/<platform>/oauth/callback` (`github`, `atlassian`,
`slack`, `google`). Configure each app's client id and secret in the app UI
(Connectors → Your OAuth apps without sign-in, or Organization → Sign-in apps
with sign-in).
