#!/usr/bin/env bash
# Model-checks verification/tla/<Model>.tla with TLC.
#
#   scripts/tlc.sh JobClaim              # verification/tla/JobClaim.cfg
#   scripts/tlc.sh JobClaim JobClaimFaults
#
# Uses `tlc` from PATH (devenv provides it), else a pinned nixpkgs shell.
set -euo pipefail
cd "$(dirname "$0")/.."
model=${1:?usage: scripts/tlc.sh <Model> [cfg-name]}
cfg=${2:-$model}
if ! command -v tlc >/dev/null; then
	exec nix shell github:NixOS/nixpkgs/1c872b8c508bbbfebc1b0b74777ff391ce0a574c#tlaplus18 -c "$0" "$@"
fi
mkdir -p "target/tlc/$model"
# JobClaim may stop (every job done), so a stop is no finding there: -deadlock. TenancyLocks
# stutters when every transaction ended, so a stop that is not that is a deadlock, which is the
# finding, and TLC reports it without the flag.
case "$model" in
TenancyLocks) deadlock=() ;;
*) deadlock=(-deadlock) ;;
esac
exec tlc -workers auto "${deadlock[@]}" -metadir "target/tlc/$model" \
	-config "verification/tla/$cfg.cfg" "verification/tla/$model.tla"
