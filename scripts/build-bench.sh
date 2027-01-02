#!/usr/bin/env bash
# Counts what podkit's own crates cost to compile at one or more commits: dependencies are built
# first and not counted, and no compiler cache is used. Compare the instructions: unlike seconds,
# they hardly change when the machine is busy.
#   scripts/build-bench.sh [commit...]     default: origin/main HEAD
# Cases: rest and ui (the two halves of `rust / test`), lab (the server of the VM lab), edit
# (one changed file in core, incremental, its tests rebuilt).
set -euo pipefail
cd "$(dirname "$0")/.."
(($#)) || set -- origin/main HEAD
repo=$PWD
work=$(mktemp -d "${TMPDIR:-/tmp}/pk-bench.XXXXXX")
trap 'rm -rf "$work"' EXIT
# A cargo home without the machine's config.toml, so profiles are the repository's own.
mkdir "$work/home"
for d in registry git; do
	mkdir -p "${CARGO_HOME:-$HOME/.cargo}/$d"
	ln -s "$(realpath "${CARGO_HOME:-$HOME/.cargo}/$d")" "$work/home/$d"
done
export CARGO_HOME=$work/home CARGO_BUILD_RUSTC_WRAPPER= RUSTC_WRAPPER= CARGO_BUILD_JOBS=4 SQLX_OFFLINE=true
unset DATABASE_URL
own=(-p podkit-core -p podkit-ui -p server -p agent)
clean() {
	local c=("${own[@]}")
	if grep -q '^name = "podkit-fleet"' Cargo.lock; then c+=(-p podkit-fleet); fi
	cargo clean "$@" "${c[@]}" 2>/dev/null
}
counted() {
	local label=$1
	shift
	perf stat -x, -o "$work/stat" -e instructions:u taskset -c 0-3 "$@" >"$work/log" 2>&1 ||
		{ cat "$work/log" >&2; exit 1; }
	awk -F, -v rev="$rev" -v label="$label" '$3 ~ /^instructions/ { printf "%-12s %-5s %9.2f billion instructions\n", rev, label, $1 / 1e9 }' "$work/stat"
}
for rev in "$@"; do
	mkdir "$work/src"
	git -C "$repo" archive "$rev" | tar -x -C "$work/src"
	cd "$work/src"
	export CARGO_TARGET_DIR=$work/target CARGO_INCREMENTAL=0
	rest=(cargo test --workspace --exclude podkit-ui --exclude server --all-features --locked --no-run)
	ui=(cargo test -p podkit-ui -p server --all-features --locked --no-run)
	lab=(cargo build --locked --profile lab --bin server)
	edit=(cargo test -p podkit-core --all-features --locked --lib --no-run)
	"${rest[@]}" 2>/dev/null; "${ui[@]}" 2>/dev/null; "${lab[@]}" 2>/dev/null
	clean; counted rest "${rest[@]}"
	clean; counted ui "${ui[@]}"
	clean --profile lab; counted lab "${lab[@]}"
	export CARGO_INCREMENTAL=1
	"${edit[@]}" 2>/dev/null
	# The first edit after a full build costs more.
	for n in 0 1 2; do
		sed -i "1i // bench $n" crates/core/src/iac/service.rs
		if ((n)); then counted edit "${edit[@]}"; else "${edit[@]}" 2>/dev/null; fi
	done
	cd "$repo"
	rm -rf "$work/src" "$work/target"
done
