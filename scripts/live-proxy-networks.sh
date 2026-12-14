#!/usr/bin/env bash
# Runs the live proxy-network tests (#326) against a Podman of your choice and collects one row
# per test: deleting the last app of an environment keeps the connections open through the
# proxy, and the emptied network can be removed, on Traefik and on podgate, in the library
# (agent/tests/traefik.rs, podgate.rs) and through the real agent (agent/tests/proxy_networks.rs).
#
#   scripts/live-proxy-networks.sh [--podman <binary>] [--rootful]
#
# Rootless (default): starts `<binary> system service` on a store and a socket of its own
# under a temp dir (PODKIT_TEST_PODMAN_SOCKET tells the tests), copies the images in, runs the
# tests, and removes the store. It never touches your Podman.
# --rootful: run it as root. It uses root's own store and /run/podman/podman.sock, starting the
# service when none is there. The tests bind ports 18xxx and name their containers `podkit-*`,
# so stop a production proxy of the same names in that store first.
#
# Environment:
#   PODKIT_AGENT_BIN   the agent the route test runs (default: the one built from this tree).
#   PODKIT_TEST_BINS   a directory with prebuilt test executables `traefik`, `podgate` and
#                      `proxy_networks` (run them instead of `cargo test`, for a host without
#                      a Rust toolchain).
#   IMAGES_FROM        the Podman whose store the images are copied from (default: podman).
#                      An image it lacks is pulled.
#   OUT                the file the rows are appended to (default: target/live-proxy-networks.tsv).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
podman_bin=podman
rootful=0
while [ $# -gt 0 ]; do
	case $1 in
	--podman) podman_bin=${2:?--podman needs a binary}; shift 2 ;;
	--rootful) rootful=1; shift ;;
	*) echo "usage: $0 [--podman <binary>] [--rootful]" >&2; exit 2 ;;
	esac
done
out=${OUT:-$root/target/live-proxy-networks.tsv}
images_from=${IMAGES_FROM:-podman}
mkdir -p "$(dirname "$out")"

# Keep these in step with TRAEFIK_IMAGE, PODGATE_IMAGE and the busybox the test apps build from.
images=(
	docker.io/library/traefik:v3.8.0
	ghcr.io/podoes/podgate:0.3.0
	docker.io/library/busybox:1.36
)
tests=(
	"traefik deleting_the_last_app_of_a_network_keeps_open_connections"
	"podgate deleting_the_last_app_of_a_network_keeps_open_connections_on_podgate"
	"proxy_networks through_the_agent_on_traefik"
	"proxy_networks through_the_agent_on_podgate"
)

dir=
service=
cleanup() {
	status=$?
	if [ -n "$dir" ]; then
		left=$(pr ps -a --format '{{.Names}}'; pr network ls --format '{{.Name}}' | grep -vx -e podman -e podkit || true)
		if [ -n "$left" ]; then
			echo "left behind in the private store: $left" >&2
			status=1
		else
			echo "the private store holds no container and no network" >&2
		fi
		pr rm -fa -t 0 >/dev/null 2>&1 || true
		pr network ls --format '{{.Name}}' | grep -vx podman | xargs -r "$podman_bin" --root "$dir/root" --runroot "$dir/run" network rm -f >/dev/null 2>&1 || true
		[ -z "$service" ] || kill "$service" 2>/dev/null || true
		pkill -f "$dir/" 2>/dev/null || true
		"$podman_bin" unshare rm -rf "$dir" 2>/dev/null || rm -rf "$dir"
	fi
	exit $status
}

if [ $rootful = 1 ]; then
	[ "$(id -u)" = 0 ] || { echo "--rootful needs root" >&2; exit 2; }
	export XDG_RUNTIME_DIR=/run PODKIT_TEST_PODMAN_SOCKET=/run/podman/podman.sock
	pr() { "$podman_bin" "$@"; }
	if [ ! -S "$PODKIT_TEST_PODMAN_SOCKET" ]; then
		"$podman_bin" system service --time 0 >/dev/null 2>&1 &
		service=$!
		trap 'kill "$service" 2>/dev/null || true' EXIT
	fi
else
	dir=$(mktemp -d /tmp/pk-pn.XXXXXX)
	mkdir -p "$dir/root" "$dir/run"
	export PODKIT_TEST_PODMAN_SOCKET=$dir/podman.sock
	pr() { "$podman_bin" --root "$dir/root" --runroot "$dir/run" "$@"; }
	trap cleanup EXIT
	"$podman_bin" --root "$dir/root" --runroot "$dir/run" system service --time 0 \
		"unix://$PODKIT_TEST_PODMAN_SOCKET" >"$dir/service.log" 2>&1 &
	service=$!
fi
for _ in $(seq 100); do
	[ -S "$PODKIT_TEST_PODMAN_SOCKET" ] && break
	sleep 0.1
done
[ -S "$PODKIT_TEST_PODMAN_SOCKET" ] || { echo "no podman socket" >&2; exit 1; }

for image in "${images[@]}"; do
	pr image exists "$image" && continue
	if [ "$rootful" = 0 ] && "$images_from" image exists "$image" 2>/dev/null; then
		"$images_from" save "$image" | pr load -q >/dev/null
	else
		pr pull -q "$image" >/dev/null
	fi
done

echo "podman $(pr version --format '{{.Server.Version}}') rootless=$(pr info --format '{{.Host.Security.Rootless}}')" >&2
status=0
for entry in "${tests[@]}"; do
	read -r bin name <<<"$entry"
	log=$(mktemp)
	if [ -n "${PODKIT_TEST_BINS:-}" ]; then
		"$PODKIT_TEST_BINS/$bin" --ignored --test-threads=1 --nocapture --exact "$name" 2>&1 | tee "$log" || status=1
	else
		(cd "$root" && cargo test -p agent --test "$bin" -- --ignored --test-threads=1 --nocapture --exact "$name") 2>&1 | tee "$log" || status=1
	fi
	if grep -q 'LIVE-PROXY-NETWORKS ' "$log"; then
		grep -o 'LIVE-PROXY-NETWORKS .*' "$log" | tr ' ' '\t' >>"$out"
	else
		printf 'FAILED\ttest=%s\n' "$name" >>"$out"
		status=1
	fi
	rm -f "$log"
done
echo "rows in $out" >&2
exit $status
