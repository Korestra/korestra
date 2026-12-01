# Jira and Confluence

One Atlassian login reads both: Jira issues with their history, comments and
boards; Confluence spaces, pages, folders, comments and attachments.

**API token**: `ATLASSIAN_SITE` (the site without `https://`, e.g.
`example.atlassian.net`), `ATLASSIAN_EMAIL` (the account's email) and
`ATLASSIAN_TOKEN` (from id.atlassian.com → Security → API tokens). The token has
the account's own permissions, so use an account that can read the projects
and spaces the project needs and nothing more.

**Sign in with Atlassian** (an OAuth 2.0 integration on
developer.atlassian.com) asks for these read scopes by default:

- Jira: `read:jira-work`, `read:jira-user`, `read:project:jira`,
  `read:board-scope:jira-software`, `read:board-scope.admin:jira-software`
- Confluence: `read:confluence-content.all`, `read:confluence-content.summary`,
  `read:confluence-space.summary`, `search:confluence`, `read:confluence-user`,
  `readonly:content.attachment:confluence`, `read:page:confluence`,
  `read:folder:confluence`, `read:space:confluence`, `read:comment:confluence`,
  `read:attachment:confluence`, `read:whiteboard:confluence`,
  `read:database:confluence`, `read:embed:confluence`,
  `read:hierarchical-content:confluence`
- `offline_access`, so the sign-in lasts

`KORESTRA_ATLASSIAN_OAUTH_SCOPES` replaces the list.
