#!/usr/bin/env bash
# Runs a dev podkit on this machine: postgres, the agent and the server, in one terminal.
#
#   dev                  (inside the devenv shell; same as scripts/dev.sh)
#
# State lives in .devenv/state/podkit-dev; `dev --reset` deletes it first.
# Environment (all optional; .env is loaded by devenv):
#   PORT          server port, default 8080
#   SETUP_TOKEN   first sign-up token, default a fixed dev value (32+ characters)
#   PODMAN_SOCKET Podman API socket, default the rootless user socket
# DATABASE_URL and AGE_SECRET_KEY must be set (see .env.example).

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

state="${DEVENV_STATE:-$PWD/.devenv/state}/podkit-dev"
if [[ "${1:-}" == "--reset" ]]; then
	rm -rf "$state"
fi
mkdir -p "$state/agent" "$state/data"

: "${DATABASE_URL:?set DATABASE_URL (see .env.example)}"
: "${AGE_SECRET_KEY:?set AGE_SECRET_KEY (see .env.example)}"

podman_socket="${PODMAN_SOCKET:-${XDG_RUNTIME_DIR:-/run/user/$UID}/podman/podman.sock}"
[[ -S "$podman_socket" ]] || {
	echo "no Podman socket at $podman_socket; run: systemctl --user enable --now podman.socket" >&2
	exit 1
}

# devenv moves postgres to the next free port when 5432 is taken, so .env can name a port
# the running instance is not on: trust the live postmaster.pid (line 1 pid, line 4 port).
pidfile="${DEVENV_STATE:-$PWD/.devenv/state}/postgres/postmaster.pid"
if [[ -f "$pidfile" ]] && kill -0 "$(sed -n 1p "$pidfile")" 2>/dev/null; then
	live_port="$(sed -n 4p "$pidfile")"
	DATABASE_URL="$(sed -E "s#(@[^/:]+):[0-9]+/#\\1:$live_port/#" <<<"$DATABASE_URL")"
	export DATABASE_URL
fi

if ! pg_isready -q -d "$DATABASE_URL"; then
	echo "postgres is not reachable at $DATABASE_URL; starting it with devenv" >&2
	devenv up -d --strict-ports postgres
	for _ in $(seq 60); do
		pg_isready -q -d "$DATABASE_URL" && break
		sleep 1
	done
	pg_isready -q -d "$DATABASE_URL" || {
		echo "postgres did not come up at $DATABASE_URL" >&2
		exit 1
	}
fi

# CI builds offline against the committed .sqlx cache; the live database may not be migrated yet.
export SQLX_OFFLINE=true
cargo build -p agent -p server

export DATA_DIR="$state/data"
export LOCAL_AGENT_SOCKET="$state/agent/agent.sock"
export PORT="${PORT:-8080}"
export SETUP_TOKEN="${SETUP_TOKEN:-podkit-dev-setup-token-0123456789abcdef}"
export REGISTRATION="${REGISTRATION:-first-user}"

target="${CARGO_TARGET_DIR:-$PWD/target}/debug"

"$target/podkit-agent" --data-dir "$state/agent" --podman-socket "$podman_socket" &
agent=$!
trap 'kill "$agent" 2>/dev/null || true; wait "$agent" 2>/dev/null || true' EXIT

for _ in $(seq 50); do
	[[ -S "$LOCAL_AGENT_SOCKET" ]] && break
	kill -0 "$agent" 2>/dev/null || { echo "podkit-agent exited" >&2; exit 1; }
	sleep 0.2
done

echo
echo "podkit: http://localhost:$PORT/   setup token: $SETUP_TOKEN"
echo
"$target/server"
