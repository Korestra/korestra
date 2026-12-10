# Running Korestra for a team

A team installation is the same program with sign-in: one organization, its
project, and the people invited to it. `deploy/` holds working examples for
Docker Compose and for a systemd unit with a Caddy reverse proxy. This page says
what each step means.

## What it needs

- PostgreSQL 18 (with `pgvector` recommended for Hybrid RAG), with a database
  for Korestra and an owner role for it, passed as `KORESTRA_DATABASE_URL` (or
  `--database-url`). On start Korestra creates its schema and derives the
  non-owner `korestra_app` login role so row-level security applies to every
  query. Only on a managed database whose owner cannot create roles do you make
  that non-owner login role yourself and pass its URL separately as
  `KORESTRA_APP_DATABASE_URL` (see [Environment Variables](/environment-variables)).
- Two keys, each `openssl rand -hex 32`, kept outside the database:
  `KORESTRA_SECRETS_KEY` seals the logins and settings stored in the database;
  `KORESTRA_OBJECT_MASTER_KEY` seals stored files. Every process of the
  installation needs the same keys; losing one loses what it sealed.
- A data directory for the evidence bytes (`--data-dir`, or `KORESTRA_DATA`).
- A reverse proxy for HTTPS. Korestra itself listens on `127.0.0.1` unless told
  otherwise (`KORESTRA_BIND`).

`.env.example` lists every setting the server reads from its environment: the
machine's own (the database, keys, addresses, the readers it runs). Nothing
that can be set in the app is read from it: the project's logins, model and
switches are set on its Settings page, the sign-in apps on Organization →
Sign-in apps, all sealed in the database.

## Docker Compose

The fastest way to run a team installation on one VM is `deploy/docker-compose.yml`,
which starts PostgreSQL 18 (with `pgvector`) and Korestra together:

```bash
cd deploy
cp .env.example .env
# Fill in KORESTRA_DB_PASSWORD, KORESTRA_SECRETS_KEY, and KORESTRA_OBJECT_MASTER_KEY
# (generate keys with `openssl rand -hex 32` and keep copies off the VM).
docker compose up -d --build
docker compose logs korestra | grep "setup code"
```

Korestra listens on port `8787` (configurable with `KORESTRA_PORT`), runs
migrations automatically, and persists state in the `korestra-db` and
`korestra-data` Docker volumes. Put an HTTPS reverse proxy (such as
`deploy/Caddyfile`) in front of port `8787` for production use. See
`deploy/README.md` for updates and backups.

## The first administrator

On the first start nobody has an account, and the server prints a one-use
setup code where it was started and in its log (`korestra logs`). Open the
server in a browser: it shows the setup screen. Give the code, the
organization's name, and the administrator's name, email and password. The
account administers the server and owns the organization; the code stops
working at once (a restart before then prints a new one). The administrator
then sets the project up (its name, what it is about, its links), chooses its
model, connects the project's logins, and invites people.

## Invitations and roles

An invitation is a link: the Organization page makes it, and you pass it on
however you like. Whoever accepts it is a member of the organization and of
its project, with the role the invitation named. `KORESTRA_SELF_SIGNUP=on` lets
anyone who reaches the page make an account, with no role on the project until
an administrator gives one.

On the organization: **owner** and **admin** manage members and the
organization's model; **member** uses the project with their project role.

On the project:

| Role | May |
|---|---|
| administrator | everything on the project: its settings, logins, agents and members, and approving what is published |
| reviewer | decide what is proposed for review, and read |
| contributor | read and propose statements |
| reader | read |

`korestra members list`, `grant` and `deprovision` do the same from the command
line; `deprovision` ends every session the person holds.

## The reverse proxy

`deploy/Caddyfile` gets and renews a certificate by itself; `deploy/korestra.service`
runs the server as its own system user with the settings file readable by that
user only. Set `KORESTRA_PUBLIC_URL` when a connector's sign-in app needs one
fixed callback address; the apps themselves are set on Organization → Sign-in
apps. A plain `http://` address other than loopback is
refused unless `KORESTRA_ALLOW_HTTP=on`: passwords would cross the network in
clear text.

The scheduled work (the project agent's runs, custom agents' schedules) runs in
the server by default; `KORESTRA_WORKER=off` and a separate `korestra worker
--mode shared` process move it out.

## Backups

```bash
korestra backup --out /var/backups/korestra                  # the ledger and every evidence byte
korestra restore --archive <dir> --verify-only              # checks the archive, changes nothing
korestra restore --archive <dir> --overwrite                # with the service stopped
```

A backup is the database's ledger and the exact evidence bytes, with a manifest
that is checked on restore. Keep the two keys with it, apart from it: an
archive without its keys restores nothing sealed. Memory documents, references
and indexes are rebuilt from the ledger.

## From one person to a team

An installation that one person used without sign-in moves into team use with
its data: `korestra cutover plan` says what would happen and changes nothing;
`korestra cutover run --owner-email … --password-stdin --org-name …` makes the
owner the administrator with a built-in account, moves the files into the
organization's folder, and turns the installation's logins and settings into
the organization's and the project's. A source read with the owner's user token stays readable by the
owner only. `korestra cutover rollback` returns it to one-person use.
