# Security

## Reporting a vulnerability

Please report a vulnerability privately, through this repository's
**Security → Report a vulnerability** (GitHub private vulnerability reporting).
Do not open a public issue for it.

Say what you found, how to reproduce it, and what an attacker gains. We answer
within a week, agree a date for the fix and the disclosure with you, and credit
you in the release notes unless you prefer otherwise.

## Supported versions

Fixes go into the latest release.

## What Korestra guards

Korestra keeps the credentials of the systems it reads, sealed in its database,
and the evidence it collected. These are in scope: reading another tenant's or
another person's data, getting past an approval or a role, a credential
reaching a log, a model, or a page, a model or a source text causing an action
nobody approved, and anything that publishes a statement without its checks.
