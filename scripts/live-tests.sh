#!/usr/bin/env bash
# Runs the #[ignore] tests that need a real Podman (see docs/live-tests.md), one test binary at a
# time, each on a Podman that has no containers left over from the one before.
#
# Rootless netavark keeps one network namespace and one aardvark-dns for all networks. When a
# test removes the last container of it, the next test's containers get no names ("aardvark-dns
# runs in a different netns") or a failing cleanup ("setns: Invalid argument"). Podman's own
# advice for that is to stop every container, kill aardvark-dns and remove its directory, which
# is what reset_podman does before each binary, and live-anchor keeps the namespace alive while
# a binary runs.
#
# Needs the rootless Podman API socket of $XDG_RUNTIME_DIR (the tests of podkit-core take it as
# PODKIT_LIVE_PODMAN_SOCKET, and a Podman service of its own: run this on a machine, or in a
# runner, where nothing else uses it) and DATABASE_URL for the tests that use a database. Prints
# one line per binary, lists the tests that skipped themselves, and exits 1 if any failed.
set -uo pipefail

: "${XDG_RUNTIME_DIR:?set XDG_RUNTIME_DIR to the one of the rootless Podman}"
export PODKIT_LIVE_PODMAN_SOCKET="${PODKIT_LIVE_PODMAN_SOCKET:-$XDG_RUNTIME_DIR/podman/podman.sock}"

skips=(
	# an NVIDIA GPU and a CDI spec
	deploy_route_passes_the_gpu_through
	which_host_config_exposes_the_gpu
	# the nixpacks CLI
	nixpacks_output_builds_and_runs_via_podman
	# a tailnet auth key
	tailscale_live_key_is_well_formed
	# a checkout of Dokploy/templates
	every_fully_supported_template_translates
	# a running podkit and its token
	mcp_live_stdio_lists_projects
	# a 2.5 GB model
	live_llama_cpu_serves_v1_models_on_the_podkit_network
	# runs the helper in alpine from /nix/store of the host, so it needs a NixOS host
	unconfirmed_rules_are_reverted_and_confirmed_ones_stay
	# #450: the templates mount postgres 19 data at /var/lib/postgresql/data and the db exits
	template_live_three_templates_answer_through_ingress
	# #461: one request fails while migrate moves a container off the podkit network
	networks_live_environments_are_isolated_and_user_networks_connect
	# #476: the downloader container still holds the volume when the job reports done
	live_download_of_a_small_gguf
)
skip_args=()
for s in "${skips[@]}"; do skip_args+=(--skip "$s"); done

reset_podman() {
	podman rm -af -t 0 >/dev/null 2>&1 || true
	pkill aardvark-dns 2>/dev/null || true
	rm -rf "$XDG_RUNTIME_DIR/containers/networks/aardvark-dns"
	podman run -d --name live-anchor docker.io/library/alpine:3.21 sleep infinity >/dev/null
}

# Each line: the test binary, a tab, the directory of its package (cargo runs it from there).
select_tests='select(.reason == "compiler-artifact" and .profile.test == true and .executable != null)
	| .executable + "\t" + (.manifest_path | rtrimstr("/Cargo.toml"))'
# The live tests of podkit-core start the agent that sits next to their test binary. A health
# check runs it inside the application's image, so PODKIT_LIVE_STATIC_AGENT may name a static one.
cargo build -p agent || exit 1
# LIVE_PACKAGES, LIVE_FILTER (test name substrings) and LIVE_REPEAT narrow a run to a few tests.
read -ra packages <<<"${LIVE_PACKAGES:--p agent -p podkit-firewall -p podkit-core -p podkit-ui}"
read -ra filters <<<"${LIVE_FILTER:-}"
built="$(cargo test "${packages[@]}" --all-features --tests --no-run --message-format=json)" || exit 1
mapfile -t binaries < <(jq -r "$select_tests" <<<"$built" | sort -u)
[ "${#binaries[@]}" -gt 0 ] || { echo "no test binaries built" >&2; exit 1; }

failed=0
for entry in "${binaries[@]}"; do
	exe="${entry%%$'\t'*}"
	dir="${entry#*$'\t'}"
	name="$(basename "$exe")"
	log="live-$name.log"
	: >"$log"
	for _ in $(seq 1 "${LIVE_REPEAT:-1}"); do
		reset_podman
		echo "=== $name"
		if [[ "$name" == healthcheck_timer-* ]]; then
			# Podman runs a container's health check from a systemd timer, which needs the user's
			# systemd; the test refuses to run outside one.
			( cd "$dir" && systemd-run --user --wait --pipe --collect \
				--working-directory="$dir" --setenv=DATABASE_URL="${DATABASE_URL:-}" \
				"$exe" --ignored --test-threads=1 "${skip_args[@]}" "${filters[@]}" ) 2>&1 | tee -a "$log"
		else
			( cd "$dir" && "$exe" --ignored --test-threads=1 "${skip_args[@]}" "${filters[@]}" ) 2>&1 | tee -a "$log"
		fi
		[ "${PIPESTATUS[0]}" -eq 0 ] || { echo "FAILED binary: $name"; failed=1; }
	done
done
echo "=== tests that skipped themselves (no pass is claimed for them)"
grep -h "^skipping " live-*.log 2>/dev/null | sort -u
exit "$failed"
