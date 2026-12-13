#!/usr/bin/env bash
# Prints the commit the benchmark guard measures this checkout against
# (bench/guard.py, `--base-binary`), and on a second line what that
# commit is, in a few words. Prints nothing when there is none to
# measure against: the night's run on a day nothing was merged, before
# any release, or on the release itself.
#
#   bench/base_commit.sh <event> [commit asked for]
#
# - Asked for one by name: that one.
# - The pull request of a release: the release before it, tagged
#   `rust-v<version>`, so that what is released is measured against
#   what was, whatever the nights between let through.
# - Any other pull request, checked out as its merge: the tip of the
#   branch it is for, its merge's first parent.
# - The night's run on `main`, or one asked for there: `main` as it was
#   a day before, so that each night measures what the day merged; and
#   on a day nothing was merged, the last release (`rust-v<version>`,
#   the newest such tag `main` holds), so that a quiet night measures
#   what has come in since it, and has a base to tell the runner by.
# - One asked for on another branch: where it left `main`.
set -euo pipefail
event=$1
asked=${2:-}
here=$(dirname "$0")

say() {
  local commit
  # A branch asked for by name may be the remote's alone: a checkout
  # makes a branch of its own of the one it checks out, and no other.
  commit=$(git rev-parse --verify --quiet "$1^{commit}" || git rev-parse --verify --quiet "refs/remotes/origin/$1^{commit}") || { echo "no commit $1" >&2; exit 1; }
  if [ "$commit" != "$(git rev-parse HEAD)" ]; then
    echo "$commit"
    echo "$2"
  fi
  exit 0
}

if [ -n "$asked" ]; then
  say "$asked" "$asked, as asked"
fi
if [ "$event" = pull_request ]; then
  before=$("$here/workspace_version.sh" HEAD^1)
  after=$("$here/workspace_version.sh" HEAD)
  if [ "$before" != "$after" ] && git rev-parse --verify --quiet "refs/tags/rust-v$before" >/dev/null; then
    say "rust-v$before" "the release rust-v$before"
  fi
  say HEAD^1 "the branch it is for"
fi
if [ "$(git rev-parse --abbrev-ref HEAD)" = main ] || [ "$event" = schedule ]; then
  day=$(git rev-list -1 --first-parent --before="24 hours ago" HEAD)
  if [ -n "$day" ] && [ "$day" != "$(git rev-parse HEAD)" ]; then
    say "$day" "main a day before"
  fi
  release=$(git describe --tags --abbrev=0 --match 'rust-v*' HEAD 2>/dev/null) || exit 0
  say "$release" "the last release $release"
fi
say "$(git merge-base HEAD origin/main)" "where it left main"
