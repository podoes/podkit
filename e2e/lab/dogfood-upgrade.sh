#!/usr/bin/env bash
# Upgrades the dogfood podkit to the build in bin/, the way docs/install.md §2 upgrades, and rolls
# the binaries and the database back when the new build does not become healthy. Then makes a
# throwaway team for the scenarios (podkit-e2e bootstrap --dogfood). Setup of lab "dogfood".
#
# Dogfood writes made between the dump and a rollback (minutes) are lost; a scenario failing after a
# healthy upgrade does not roll back.
set -euo pipefail

root() { $PROVA_SSH_SERVER "$@"; }

# shellcheck disable=SC2086
scp $PROVA_SSH_OPTS -P "$PROVA_NODE_SERVER_SSH_PORT" bin/podkit bin/podkit-agent-* bin/podkit-firewall-* \
	"root@$PROVA_NODE_SERVER_HOST:/tmp/"

if ! root bash -s <<'SH'
set -euo pipefail
cd /home/podkit
uid=$(id -u podkit)
pk() { runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus HOME=/home/podkit "$@"; }

# 1. Staging.
install -d -o podkit -g podkit /home/podkit/podkit/staging
mv /tmp/podkit /tmp/podkit-agent-* /tmp/podkit-firewall-* /home/podkit/podkit/staging/
chown -R podkit:podkit /home/podkit/podkit/staging

# 2. Back up the binaries and the database, and restore the dump into a throwaway container: a
# dump that does not give back every row stops here, before anything is upgraded.
pk bash -c 'cp -a ~/podkit/podkit ~/podkit/podkit.prev
  rm -rf ~/podkit/agents.prev; cp -a ~/podkit/agents ~/podkit/agents.prev
  cp -a ~/.podkit/bin/podkit-agent ~/.podkit/bin/podkit-agent.prev
  mkdir -p ~/backups/nightly'
# The exact name from docs/install.md: the databases podkit makes are named podkit-db-<id>.
db=podkit-db
pk podman container exists "$db" || { echo "no $db container" >&2; exit 1; }
dump=/home/podkit/backups/nightly/$(date -u +%Y-%m-%dT%H%M%SZ).dump
check=podkit-restore-check
work=$(mktemp -d)
clean_up() {
  pk podman rm -fv "$check" </dev/null >/dev/null 2>&1 || true
  pk podman exec "$db" rm -f /tmp/nightly.dump </dev/null || true
  rm -rf "$work"
}
trap clean_up EXIT
query() { pk podman exec -i "$1" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d "$2"; }
# The row count and a checksum of every table.
cat > "$work/sums.sql" <<'SQL'
SELECT format('SELECT %L, count(*), coalesce(sum(hashtextextended(t::text, 0)), 0) FROM %I.%I t;',
  schemaname || '.' || tablename, schemaname, tablename)
FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1 \gexec
SQL
# One snapshot for the dump and the checksums: podkit keeps writing meanwhile.
{
  cat <<'SQL'
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SELECT pg_export_snapshot() AS snapshot \gset
\setenv SNAPSHOT :snapshot
\! pg_dump -U postgres -Fc --snapshot="$SNAPSHOT" -f /tmp/nightly.dump podkit
SQL
  cat "$work/sums.sql"
} > "$work/live.sql"
query "$db" podkit < "$work/live.sql" > "$work/live"
pk sh -c "podman exec $db cat /tmp/nightly.dump > $dump" </dev/null
image=$(pk podman inspect "$db" --format '{{.ImageName}}' </dev/null)
pk podman rm -fv "$check" </dev/null >/dev/null 2>&1 || true
pk podman run -d --name "$check" --network none --memory 1g -e POSTGRES_HOST_AUTH_METHOD=trust "$image" </dev/null >/dev/null
for _ in $(seq 60); do
  pk podman exec "$check" pg_isready -q -h 127.0.0.1 -U postgres </dev/null && break
  sleep 1
done
echo 'CREATE DATABASE podkit' | query "$check" postgres
pk podman exec -i "$check" pg_restore -U postgres --exit-on-error -d podkit < "$dump"
query "$check" podkit < "$work/sums.sql" > "$work/copy"
[[ -s "$work/live" ]] && cmp "$work/live" "$work/copy" || {
  echo "the restored backup differs from the database, not upgrading: $dump" >&2
  exit 1
}
echo "restored the backup into a throwaway database: all $(wc -l < "$work/live") tables match"
pk sh -c 'ls -1t ~/backups/nightly | tail -n +8 | sed "s|^|$HOME/backups/nightly/|" | xargs -r rm --'
echo "$dump" > /tmp/dogfood-dump-path

# 3. Install as §2 does: new names first, then rename into place.
pk bash -c 'cp ~/podkit/staging/podkit ~/podkit/podkit.new
  cp ~/podkit/staging/podkit-agent-* ~/podkit/staging/podkit-firewall-* ~/podkit/agents/
  cp ~/podkit/agents/podkit-agent-x86_64 ~/.podkit/bin/podkit-agent.new
  mv ~/podkit/podkit.new ~/podkit/podkit
  mv ~/.podkit/bin/podkit-agent.new ~/.podkit/bin/podkit-agent'
pk systemctl --user restart podkit-agent.service podkit-server.service

# 4. Healthy within 180 s, or roll back.
for _ in $(seq 60); do
  [[ "$(curl -fsS 127.0.0.1:8080/health 2>/dev/null || true)" == ok ]] && exit 0
  sleep 3
done
pk systemctl --user stop podkit-server.service
pk bash -c 'cp -a ~/podkit/podkit.prev ~/podkit/podkit.new && mv ~/podkit/podkit.new ~/podkit/podkit
  rm -rf ~/podkit/agents; cp -a ~/podkit/agents.prev ~/podkit/agents
  cp -a ~/.podkit/bin/podkit-agent.prev ~/.podkit/bin/podkit-agent.new && mv ~/.podkit/bin/podkit-agent.new ~/.podkit/bin/podkit-agent'
restored=yes
# Into a new database: --clean cannot drop a table that one of the new build's migrations points at.
# The failed one stays as podkit_failed until the next rollback.
{
  query "$db" postgres <<'SQL' &&
DROP DATABASE IF EXISTS podkit_failed WITH (FORCE);
DROP DATABASE IF EXISTS podkit_restored WITH (FORCE);
CREATE DATABASE podkit_restored;
SQL
    pk podman exec -i "$db" pg_restore -U postgres --exit-on-error -d podkit_restored < "$dump" &&
    query "$db" postgres <<'SQL'
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'podkit' \g /dev/null
BEGIN;
ALTER DATABASE podkit RENAME TO podkit_failed;
ALTER DATABASE podkit_restored RENAME TO podkit;
COMMIT;
SQL
} || restored=no
pk systemctl --user restart podkit-agent.service podkit-server.service
echo "rolled back: new build did not become healthy"
[[ $restored == yes ]] || echo "the database restore reported errors: $dump" >&2
for _ in $(seq 60); do
  [[ "$(curl -fsS 127.0.0.1:8080/health 2>/dev/null || true)" == ok ]] && exit 1
  sleep 3
done
echo "DOGFOOD IS DOWN: the old build did not come back healthy after the rollback" >&2
exit 1
SH
then
	exit 1
fi

exec bin/podkit-e2e bootstrap --dogfood
