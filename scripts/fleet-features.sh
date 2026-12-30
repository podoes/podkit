#!/usr/bin/env bash
# podkit-fleet on its own, with no feature and with each one: the workspace build only ever
# compiles it with all of them.
set -euo pipefail
cd "$(dirname "$0")/.."

lint() {
	cargo clippy -p podkit-fleet --all-targets --no-default-features --locked "$@" -- -D warnings
}

lint
for feature in ssh containers install logs stats volumes networks terminal full; do
	lint --features "$feature"
done
