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

# 2. Back up the binaries and the database.
pk bash -c 'cp -a ~/podkit/podkit ~/podkit/podkit.prev
  rm -rf ~/podkit/agents.prev; cp -a ~/podkit/agents ~/podkit/agents.prev
  cp -a ~/.podkit/bin/podkit-agent ~/.podkit/bin/podkit-agent.prev
  mkdir -p ~/backups/nightly'
# The exact name from docs/install.md: the databases podkit makes are named podkit-db-<id>.
db=podkit-db
pk podman container exists "$db" || { echo "no $db container" >&2; exit 1; }
dump=/home/podkit/backups/nightly/$(date -u +%Y-%m-%dT%H%M%SZ).dump
pk sh -c "podman exec $db pg_dump -U postgres -Fc podkit > $dump"
test -s "$dump"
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
pk sh -c "podman exec -i $db pg_restore -U postgres --clean --if-exists -d podkit < $dump" || restored=no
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
