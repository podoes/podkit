#!/usr/bin/env bash
# Reads the changed files of a pull request, one path per line, and prints which costly CI jobs
# they need, as lines for $GITHUB_OUTPUT:
#   build=false  only prose changed, so nothing a binary or the VM lab runs on is different
#   image=false  nothing changed that only the container image build uses
# Whatever this does not know counts as a change that needs everything. Files under docs/ that
# are not Markdown are read by tests, and `rust / test` runs on every pull request.
#   scripts/ci-changes.sh --self-test
set -euo pipefail

classify() {
	local build=false image=false any=false path
	while IFS= read -r path; do
		any=true
		case $path in
		docs/* | design/* | requests/* | LICENSE | NOTICE) ;;
		*/*) build=true ;;
		*.md) ;;
		*) build=true ;;
		esac
		case $path in
		Dockerfile | .dockerignore | scripts/build-ordered.sh | scripts/startup_order.py | server/startup.order) image=true ;;
		esac
	done
	# No list means the diff failed.
	$any || build=true image=true
	printf 'build=%s\nimage=%s\n' "$build" "$image"
}

self_test() {
	local want got
	while IFS='|' read -r want paths; do
		got=$(tr ' ' '\n' <<<"$paths" | sed '/^$/d' | classify | cut -d= -f2 | paste -sd' ')
		[[ $got == "$want" ]] || { echo "[$paths]: want $want, got $got" >&2; exit 1; }
	done <<'CASES'
false false|README.md CHANGELOG.md docs/install.md docs/iac/podkit.schema.json
true false|docs/install.md crates/core/src/lib.rs
true false|crates/ui/README.md
true false|Cargo.lock
true false|.github/workflows/ci.yml
true false|prova.toml
true true|Dockerfile
true true|scripts/build-ordered.sh
true true|
CASES
	echo ok
}

if [[ ${1:-} == --self-test ]]; then self_test; else classify; fi
