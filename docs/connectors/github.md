# GitHub

Reads repositories: files at the default branch, commits and their changes,
issues and pull requests with their comments and reviews, and Actions runs.

**Token** (entered on the Connectors page, kept as `GITHUB_TOKEN`): a fine-grained personal access token limited to the
repositories the project reads, with **read** access to:

- Contents
- Issues
- Pull requests
- Actions
- Metadata (always included)

A classic token needs `repo` (or `public_repo` for public repositories only)
and `read:org`.

**Sign in with GitHub** asks for `public_repo` and `read:org` by default;
`KORESTRA_GITHUB_OAUTH_SCOPES` replaces them (for example `repo read:org` for
private repositories).

A self-hosted GitHub: set `KORESTRA_GITHUB_API` to its API address.
