#!/usr/bin/env bash
# Times what podkit's own crates cost to compile at one or more commits: dependencies are built
# first and not counted, and no compiler cache is used. Compare CPU seconds; wall time varies.
#   scripts/build-bench.sh [commit...]     default: origin/main HEAD
# Cases: rest and ui (the two halves of `rust / test`), lab (the server of the VM lab), edit
# (one changed file in core, incremental, its tests rebuilt). edit is short, so the drift of the
# machine shows in it: its runs alternate between the commits, and the mean is what counts.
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
TIMEFORMAT='%R %U'
clean() {
	local c=("${own[@]}")
	if grep -q '^name = "podkit-fleet"' Cargo.lock; then c+=(-p podkit-fleet); fi
	cargo clean "$@" "${c[@]}" 2>/dev/null
}
timed() {
	local label=$1 out
	shift
	out=$({ time taskset -c 0-3 "$@" >"$work/log" 2>&1; } 2>&1) || { cat "$work/log" >&2; exit 1; }
	# shellcheck disable=SC2086 # two numbers, two arguments
	printf '%-12s %-5s wall %6.1f s  cpu %6.1f s\n' "$rev" "$label" $out
	cpu=${out#* }
}
edit=(cargo test -p podkit-core --all-features --locked --lib --no-run)
revs=("$@")
for i in "${!revs[@]}"; do
	rev=${revs[i]}
	mkdir "$work/src"
	git -C "$repo" archive "$rev" | tar -x -C "$work/src"
	cd "$work/src"
	export CARGO_TARGET_DIR=$work/target CARGO_INCREMENTAL=0
	rest=(cargo test --workspace --exclude podkit-ui --exclude server --all-features --locked --no-run)
	ui=(cargo test -p podkit-ui -p server --all-features --locked --no-run)
	lab=(cargo build --locked --profile lab --bin server)
	"${rest[@]}" 2>/dev/null; "${ui[@]}" 2>/dev/null; "${lab[@]}" 2>/dev/null
	for _ in 1 2; do
		clean; timed rest "${rest[@]}"
		clean; timed ui "${ui[@]}"
		clean --profile lab; timed lab "${lab[@]}"
	done
	cd "$repo"
	rm -rf "$work/target"
	mv "$work/src" "$work/src-$i"
	(cd "$work/src-$i" && CARGO_TARGET_DIR=$work/edit-$i CARGO_INCREMENTAL=1 "${edit[@]}" 2>/dev/null)
done
export CARGO_INCREMENTAL=1
# Round 0 warms up and is not counted.
for n in {0..6}; do
	order=("${!revs[@]}")
	if ((n % 2)); then mapfile -t order < <(printf '%s\n' "${order[@]}" | tac); fi
	for i in "${order[@]}"; do
		rev=${revs[i]}
		cd "$work/src-$i"
		export CARGO_TARGET_DIR=$work/edit-$i
		sed -i "1i // bench $n" crates/core/src/iac/service.rs
		timed edit "${edit[@]}"
		if ((n)); then echo "$i $cpu" >>"$work/edits"; fi
	done
done
for i in "${!revs[@]}"; do
	awk -v i="$i" -v rev="${revs[i]}" '$1 == i { sum += $2; n++ }
		END { printf "%-12s edit  mean of %d       cpu %6.2f s\n", rev, n, sum / n }' "$work/edits"
done
