#!/usr/bin/env bash
# `just release VERSION`: tag a release, for the release workflow to build
# and publish (.github/workflows/release.yml). On main, in step with
# origin, after `just bump VERSION` merged; every check runs first, here,
# since nothing runs them on GitHub.
#
#   scripts/release/tag.sh VERSION
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
check_version "$version"
ready_to_tag "$version"
run_checks
ready_to_tag "$version"
git tag -a "v$version" -m "Wheelhouse $version"
git push origin "refs/tags/v$version"
say "pushed v$version: https://github.com/$REPO/actions/workflows/release.yml builds and publishes it"
