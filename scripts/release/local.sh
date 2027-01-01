#!/usr/bin/env bash
# `just release-local VERSION`: the whole release from this Mac, for when
# GitHub Actions can't: every check, both builds (Linux under Docker), the
# tag, the GitHub Release and the formula. The tag says it was built here,
# so the release workflow leaves it alone. Releases made this way have no
# build attestation: the installer needs --no-attestation for them. The
# workspace image is pushed only with WH_RELEASE_PUSH_IMAGE=1, after
# `docker login ghcr.io`.
#
#   scripts/release/local.sh VERSION
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
check_version "$version"
if ! command -v gh >/dev/null || ! gh auth status >/dev/null 2>&1; then die "gh isn't signed in"; fi
command -v docker >/dev/null || die "the Linux build needs Docker"
ready_to_tag "$version"
run_checks

dist=$(mktemp -d)
image=$(mktemp -d)
trap 'rm -rf "$dist" "$image"' EXIT
scripts/release/dist-macos.sh "$version" "$dist"
scripts/release/dist-linux.sh --arch amd64 "$version" "$dist" "$image/workspace-amd64.tar.gz"
scripts/release/assemble.sh "$version" "$dist"

ready_to_tag "$version"
git tag -a "v$version" -m "Wheelhouse $version" -m "$LOCAL_TRAILER"
git push origin "refs/tags/v$version"
scripts/release/publish.sh "$version" "$dist"

if [[ ${WH_RELEASE_PUSH_IMAGE:-} == 1 ]]; then
  gunzip -c "$image/workspace-amd64.tar.gz" | docker load
  for t in "$version" latest; do
    docker tag "wheelhouse-workspace:${version}-amd64" "$IMAGE:$t"
    docker push "$IMAGE:$t"
  done
else
  say "the workspace image isn't pushed (WH_RELEASE_PUSH_IMAGE=1 pushes it)"
fi
scripts/release/tap.sh "$version"
