#!/usr/bin/env bash
# Builds the binaries the end-to-end labs install into target/e2e-bin: podkit, the agent and
# firewall helper for this architecture, podkit-e2e (the scenarios) and game-panel
# (the example of podkit-fleet).
set -euo pipefail
cd "$(dirname "$0")/.."
rm -rf target/e2e-bin
mkdir -p target/e2e-bin
podman build --target e2e-bins --output type=local,dest=target/e2e-bin .
ls -l target/e2e-bin
