#!/usr/bin/env bash
# Prints the section of CHANGELOG.md for one version tag, as the text of its GitHub release.
# Headings go up one level, since the release page already shows the version.
# Exits 1 when the tag has no section or an empty one. Usage: release-notes.sh <tag> [changelog]
set -euo pipefail

tag=${1:?tag}
file=${2:-CHANGELOG.md}

notes=$(awk -v tag="$tag" '
  /^## / { on = ($0 == "## " tag); next }
  on { sub(/^###/, "##"); print }
' "$file")
[[ $notes =~ [^[:space:]] ]] || { echo "$file has no section '## $tag'" >&2; exit 1; }
printf '%s\n' "$notes" | sed '/./,$!d'
