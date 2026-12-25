#!/usr/bin/env bash
# Refuses a version tag that is not ready to publish: its version differs from Cargo.toml, it has
# no section in CHANGELOG.md, or no `live` run passed on its commit.
# Needs `gh` with read access to Actions. Usage: release-check.sh <tag> <sha>
set -euo pipefail

tag=${1:?tag}
sha=${2:?sha}
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[[ $tag == "v$version" ]] || { echo "tag $tag, but Cargo.toml says $version" >&2; exit 1; }

scripts/release-notes.sh "$tag" >/dev/null

passed=$(gh run list --workflow live.yml --commit "$sha" --status success --limit 1 --json url --jq '.[].url')
if [[ -z $passed ]]; then
  echo "no live run passed on $sha: run it with 'gh workflow run live.yml --ref main', then re-run this job" >&2
  exit 1
fi
echo "$tag is ready: $passed"
