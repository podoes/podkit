#!/usr/bin/env bash
# Runs a command against a temporary Postgres with durability off, then deletes it. The devenv
# database is not touched. Needs initdb, pg_ctl and sqlx on PATH (the devenv shell has them).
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
# Every test makes a database, which Postgres copies from template1: migrated here once, a test
# has nothing left to migrate.
sqlx migrate run --source "$(dirname "$0")/../crates/core/migrations" \
	--database-url "postgres://postgres@localhost/template1?host=$dir" >/dev/null
DATABASE_URL="postgres://postgres@localhost/postgres?host=$dir" SQLX_OFFLINE=true "$@"
