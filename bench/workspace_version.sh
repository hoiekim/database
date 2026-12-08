#!/usr/bin/env bash
# Prints the workspace's version as Cargo.toml has it at a commit: the
# version every package is released on (docs/RELEASING.md). A pull
# request that changes it is a release, which is what
# .github/workflows/bench.yml asks this for.
#
#   bench/workspace_version.sh [commit]     (HEAD unless given)
set -euo pipefail
version=$(git show "${1:-HEAD}:Cargo.toml" | awk '
  /^\[/ { inside = ($0 == "[workspace.package]") }
  inside && /^version[ \t]*=/ { gsub(/[" \t]/, ""); sub(/^version=/, ""); print; exit }')
if [ -z "$version" ]; then
  echo "no [workspace.package] version in Cargo.toml at ${1:-HEAD}" >&2
  exit 1
fi
echo "$version"
