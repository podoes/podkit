#!/usr/bin/env bash
# Verifies the Verus proofs of crates/verified.
#
#   scripts/verus.sh [cargo verus args]
#
# Downloads the pinned Verus release and the Rust toolchain it is built with into .cache/, so
# nothing is installed system-wide. See verification/README.md for what is proven.
set -euo pipefail
cd "$(dirname "$0")/.."

VERUS_VERSION=0.2026.12.13.c2ee748
RUST_TOOLCHAIN=1.100.1

# A proof that assumes, admits or trusts a body proves nothing.
if grep -rnE 'assume|admit|external' crates/verified/src; then
	echo "crates/verified/src must not use assume, admit or external_body" >&2
	exit 1
fi

if ! command -v rustup >/dev/null; then
	exec nix shell nixpkgs#rustup -c "$0" "$@"
fi

dir=.cache/verus/$VERUS_VERSION
if [[ ! -x $dir/verus-x86-linux/cargo-verus ]]; then
	mkdir -p "$dir"
	curl -fsSL -o "$dir/verus.zip" \
		"https://github.com/verus-lang/verus/releases/download/release%2F$VERUS_VERSION/verus-$VERUS_VERSION-x86-linux.zip"
	unzip -q -o "$dir/verus.zip" -d "$dir"
fi

export RUSTUP_HOME=$PWD/.cache/rustup
rustup toolchain install "$RUST_TOOLCHAIN" --profile minimal --no-self-update \
	--component rustc-dev,llvm-tools,rust-src >/dev/null 2>&1
export RUSTUP_TOOLCHAIN=$RUST_TOOLCHAIN
export PATH=$PWD/$dir/verus-x86-linux:$PATH

exec cargo verus verify -p verified "$@"
