#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Run Korestra for one person, with its own PostgreSQL in a folder.
#
#   examples/run-local.sh [serve flags…]
#
# Keeps everything under ./.korestra-local: the database cluster, and the data
# directory with the evidence. Open the address it prints, set the project up,
# choose its model on Settings → Model and connect your sources on the
# Connectors page: all of it is kept in the database. Stop it with Ctrl-C; run
# it again to continue where it was.
set -euo pipefail

here="$(pwd)/.korestra-local"
pgbin="${PGBIN:-$(pg_config --bindir 2>/dev/null || echo /usr/lib/postgresql/18/bin)}"
port="${KORESTRA_PG_PORT:-55432}"
korestra="${KORESTRA_BIN:-korestra}"

mkdir -p "$here"
if [ ! -d "$here/pg" ]; then
  "$pgbin/initdb" -D "$here/pg" -U korestra --auth=trust >/dev/null
fi
"$pgbin/pg_ctl" -D "$here/pg" -o "-p $port -k $here -h 127.0.0.1" -l "$here/pg.log" -w start >/dev/null
trap '"$pgbin/pg_ctl" -D "$here/pg" -m fast stop >/dev/null' EXIT
"$pgbin/psql" -h 127.0.0.1 -p "$port" -U korestra -d postgres -tAc \
  "SELECT 1 FROM pg_database WHERE datname = 'korestra'" | grep -q 1 \
  || "$pgbin/createdb" -h 127.0.0.1 -p "$port" -U korestra korestra

"$korestra" serve --data-dir "$here/data" \
  --database-url "postgres://korestra@127.0.0.1:$port/korestra" "$@"
