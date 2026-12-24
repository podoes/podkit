#!/usr/bin/env bash
# Runs a command against a temporary Postgres with durability off, then deletes it. The devenv
# database is not touched. Needs initdb and pg_ctl on PATH (the devenv shell has them).
#   scripts/test-db.sh [command...]     default: cargo test --workspace
set -euo pipefail
(($#)) || set -- cargo test --workspace
dir=$(mktemp -d /tmp/podkit-test-db.XXXXXX)
trap 'pg_ctl -D "$dir/data" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT
initdb -D "$dir/data" -U postgres --auth=trust >/dev/null
# A Unix socket in $dir only: no port to collide with.
pg_ctl -D "$dir/data" -l "$dir/log" -w start \
	-o "-c listen_addresses='' -k $dir -c fsync=off -c full_page_writes=off -c synchronous_commit=off" \
	>/dev/null || { cat "$dir/log" >&2; exit 1; }
DATABASE_URL="postgres://postgres@localhost/postgres?host=$dir" SQLX_OFFLINE=true "$@"
