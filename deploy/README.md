# Running a team installation

Korestra serves a team from one VM: PostgreSQL, the `korestra` program, and a
reverse proxy that holds the HTTPS certificate.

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
