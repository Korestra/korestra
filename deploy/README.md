# Running a team installation

Korestra serves a team from one VM: PostgreSQL (with `pgvector`), the
`korestra` program, and a reverse proxy that holds the HTTPS certificate.

## Option 1: Docker Compose

Requires Docker with the Compose plugin.

1. Copy the environment template and fill in the required values:

   ```bash
   cd deploy
   cp .env.example .env
   ```

   Set in `deploy/.env` (never commit it):

   - `KORESTRA_DB_PASSWORD` — password for PostgreSQL (`korestra_owner`)
   - `KORESTRA_SECRETS_KEY` — `openssl rand -hex 32` (keep a copy; losing it loses stored credentials)
   - `KORESTRA_OBJECT_MASTER_KEY` — `openssl rand -hex 32` (keep a copy; losing it loses stored files)
   - `KORESTRA_PUBLIC_URL` — optional, e.g. `https://memory.example.com` (needed for fixed OAuth callbacks; set `KORESTRA_ALLOW_HTTP=on` for plain HTTP on a non-loopback address)

2. Build and start PostgreSQL and Korestra:

   ```bash
   docker compose up -d --build
   ```

   Korestra applies database migrations and creates the non-owner `korestra_app`
   role automatically on start. Data is kept in the `korestra-db` and
   `korestra-data` volumes.

3. Read the one-use setup code from the logs:

   ```bash
   docker compose logs korestra | grep "setup code"
   ```

   Open `http://<host>:8787` (or your HTTPS reverse proxy in front of port
   `8787`, e.g. [`Caddyfile`](Caddyfile)), enter the setup code, and create the
   administrator account and organization.

**Updating:**

```bash
git pull
cd deploy && docker compose up -d --build
```

**Backups:**

```bash
docker compose exec korestra korestra backup --out /var/lib/korestra/backup
```

Copy the backup directory and both keys (`KORESTRA_SECRETS_KEY`,
`KORESTRA_OBJECT_MASTER_KEY`) off the VM.

## Option 2: Build from source (systemd)

1. Build the program and the web app:

   ```bash
   cargo build --release -p korestra
   (cd apps/web && npm ci && npm run build)
   sudo install -m 0755 target/release/korestra /usr/local/bin/korestra
   sudo mkdir -p /opt/korestra && sudo cp -r apps/web/dist /opt/korestra/web
   ```

2. Create the service user and its settings file (readable by that user only):

   ```bash
   sudo useradd --system --home /var/lib/korestra korestra
   sudo install -d -m 0700 -o korestra /etc/korestra
   sudo install -m 0600 -o korestra /dev/null /etc/korestra/korestra.env
   ```

   Fill `/etc/korestra/korestra.env`:

   ```bash
   KORESTRA_DATABASE_URL=postgres://korestra_owner:…@127.0.0.1:5432/korestra
   KORESTRA_SECRETS_KEY=…            # openssl rand -hex 32; keep it
   KORESTRA_OBJECT_MASTER_KEY=…      # openssl rand -hex 32; keep it
   KORESTRA_PUBLIC_URL=https://memory.example.com
   KORESTRA_WEB_DIST=/opt/korestra/web
   ```

3. Start it with [`korestra.service`](korestra.service), and put the proxy in front of
   `127.0.0.1:8787`; [`Caddyfile`](Caddyfile) gets and renews the certificate itself.

   ```bash
   sudo cp deploy/korestra.service /etc/systemd/system/
   sudo systemctl enable --now korestra
   ```

On the first start nobody has an account: the server prints a one-use setup
code (`sudo journalctl -u korestra`, or `korestra logs`). Open the public URL,
give the code, and create the administrator's account and the organization's
name. Then set the project up, choose its model and connect its logins on its
Settings page, and invite the team from the organization page. `korestra backup` writes an archive of the database and the
evidence; keep the archives off the VM.
