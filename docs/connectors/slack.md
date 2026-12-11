# Slack

Reads channels and their threads, and Slack's own search. Two kinds of login,
for two purposes:

**Bot token** (`SLACK_BOT_TOKEN`, `xoxb-…`): a Slack app of your own, invited to
the channels the project reads. Bot token scopes:

- `channels:history`, `channels:read` — public channels it is invited to
- `groups:history`, `groups:read` — private channels it is invited to
- `users:read` — names instead of ids

A bot reads only the channels it was invited to, and never a direct message.
`SLACK_TEAM_ID` (`T0123456789`) is optional.

**User token** (`SLACK_USER_TOKEN`, `xoxp-…`, or Sign in with Slack): reads as
that user, everything they can see, their direct messages and group DMs
included. User token scopes:

- `channels:history`, `groups:history`, `mpim:history`, `im:history`
- `channels:read`, `groups:read`, `mpim:read`, `im:read`
- `users:read`
- `search:read.public`, `search:read.private`, `search:read.mpim`,
  `search:read.im`

Direct messages are private. A chat reads them only for the person whose
account it is. The project agent reads them only when the project turns
**Slack DMs** on (Sources → Where Korestra looks, or `korestra source slack-dms`),
and keeps only what is about the project. With sign-in, a person's direct
messages are not shown to other members.
