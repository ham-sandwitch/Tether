#!/usr/bin/env bash
# Release notes from CHANGELOG.md.
#
#   release-notes.sh section 0.1.5   the notes for one version (fails if none)
#   release-notes.sh body 0.1.5      release page: notes, every commit since
#                                    the previous release, and a compare link
#   release-notes.sh versions        versions that have notes
#
# `body` needs the git history and tags (actions/checkout with fetch-depth 0).
set -euo pipefail
cd "$(dirname "$0")/.."
changelog=CHANGELOG.md

section() {
  awk -v v="$1" '
    /^## / { if (found) exit; found = ($2 == v) ; next }
    found { print }
  ' "$changelog" | sed -e '/./,$!d' | sed -e ':a' -e '/^\n*$/{$d;N;ba' -e '}'
}

case "${1:-}" in
  section)
    notes=$(section "$2")
    if [ -z "$notes" ]; then
      echo "CHANGELOG.md has no notes for $2; add a '## $2' section" >&2
      exit 1
    fi
    printf '%s\n' "$notes"
    ;;
  versions)
    sed -n 's/^## \([0-9][0-9.]*\).*/\1/p' "$changelog"
    ;;
  body)
    ver=$2
    tag="v$ver"
    "$0" section "$ver"
    # The release's commit (its tag if it exists yet, else this checkout).
    end=$(git rev-parse -q --verify "refs/tags/$tag^{commit}" || git rev-parse HEAD)
    # The newest release tag before this one.
    prev=$(git tag --list 'v*' --sort=-v:refname --merged "$end" | grep -vx "$tag" | head -1 || true)
    repo=${GITHUB_REPOSITORY:-ham-sandwitch/Tether}
    if [ -n "$prev" ]; then
      range="$prev..$end"
      compare="https://github.com/$repo/compare/$prev...$tag"
    else
      range="$end"
      compare="https://github.com/$repo/commits/$tag"
    fi
    echo
    echo "<details><summary>Every change in this release</summary>"
    echo
    git log --no-merges --format='- %s' "$range"
    echo
    echo "</details>"
    echo
    echo "**Full comparison:** $compare"
    ;;
  *)
    echo "usage: $0 section|body VERSION | versions" >&2
    exit 2
    ;;
esac
