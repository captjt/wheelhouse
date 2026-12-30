#!/usr/bin/env bash
# The release workflow's first step: whether a pushed tag is a release to
# build. Prints `version=X.Y.Z` and `build=true|false` for $GITHUB_OUTPUT.
# Fails on a tag that isn't a release: not vX.Y.Z, not annotated, not on
# main, or not matching the tree's version and CHANGELOG. Doesn't build
# (build=false) a tag `just release-local` made, or a release that's
# published already: those are done.
#
#   scripts/release/preflight.sh vX.Y.Z
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

tag=${1:-}
[[ $tag == v* ]] || die "$tag isn't a release tag (vX.Y.Z)"
version=${tag#v}
check_version "$version"
[[ $(git cat-file -t "refs/tags/$tag") == tag ]] || die "$tag is a lightweight tag: releases are annotated (just release makes them)"
[[ $(git rev-parse "$tag^{commit}") == $(git rev-parse HEAD) ]] || die "the checkout isn't at $tag"
git merge-base --is-ancestor HEAD origin/main || die "$tag isn't on main"
check_sources "$version"
# Never behind the latest: it'd become the latest release and image, and
# the installer would take users back to it.
latest=$(gh release view --repo "$REPO" --json tagName --jq .tagName 2>/dev/null || true)
if [[ $latest =~ ^v[0-9] ]] && older "$version" "${latest#v}"; then
  die "$tag is older than the latest release, $latest"
fi

build=true
if grep -qxF "$LOCAL_TRAILER" < <(git for-each-ref "refs/tags/$tag" --format='%(contents)'); then
  say "$tag was built and published from a Mac (just release-local): nothing to build"
  build=false
elif [[ $(gh release view "$tag" --repo "$REPO" --json isDraft --jq .isDraft 2>/dev/null) == false ]]; then
  say "$tag is published already: nothing to build"
  build=false
fi
echo "version=$version"
echo "build=$build"
