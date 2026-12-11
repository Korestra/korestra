#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Run Korestra for one person, with its own PostgreSQL in a folder.
#
#   examples/run-local.sh [serve flags…]
#
# Keeps everything under ./.korestra-local: the database cluster (listening on
# 127.0.0.1:55432 by default, override with KORESTRA_PG_PORT), and the data
# directory with the evidence. Open the address it prints, set the project up,
# choose its model on Settings → Model and connect your sources on the
# Connectors page: all of it is kept in the database. Stop it with Ctrl-C; run
# it again to continue where it was.
set -euo pipefail

here="$(pwd)/.korestra-local"
pgbin="${PGBIN:-$(pg_config --bindir 2>/dev/null || echo /usr/lib/postgresql/18/bin)}"
port="${KORESTRA_PG_PORT:-55432}"

if [ -n "${KORESTRA_BIN:-}" ]; then
  korestra="$KORESTRA_BIN"
elif command -v korestra >/dev/null 2>&1; then
  korestra="korestra"
elif [ -x "./target/release/korestra" ]; then
  korestra="./target/release/korestra"
elif [ -x "./target/debug/korestra" ]; then
  korestra="./target/debug/korestra"
else
  echo "korestra binary not found in PATH or ./target/release/korestra." >&2
  echo "Build it first with: cargo build --release -p korestra" >&2
  exit 1
fi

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
