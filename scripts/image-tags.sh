#!/usr/bin/env bash
# Prints the image tags CI publishes for one ref, one per line.
#   main                      -> :main and :<sha>
#   tag v1.2.3                -> :1.2.3, :latest and :<sha>
#   tag v1.2.3-rc1            -> :1.2.3-rc1 and :<sha> (a pre-release is never :latest)
# Anything else exits 1. Usage: image-tags.sh <ref_type> <ref_name> <sha>
set -euo pipefail

ref_type=${1:?ref_type}
ref_name=${2:?ref_name}
sha=${3:?sha}
image=ghcr.io/podoes/podkit

case "$ref_type" in
  branch)
    [[ $ref_name == main ]] || { echo "only main is published, not branch '$ref_name'" >&2; exit 1; }
    echo "$image:main"
    ;;
  tag)
    re='^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'
    [[ $ref_name =~ $re ]] || { echo "tag '$ref_name' is not vMAJOR.MINOR.PATCH[-prerelease]" >&2; exit 1; }
    version=${ref_name#v}
    echo "$image:$version"
    [[ $version == *-* ]] || echo "$image:latest"
    ;;
  *)
    echo "nothing is published for ref type '$ref_type'" >&2
    exit 1
    ;;
esac
echo "$image:$sha"
