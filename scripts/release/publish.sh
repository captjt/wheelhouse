#!/usr/bin/env bash
# Publish DIST (assemble.sh) as the GitHub Release for vVERSION: made as a
# draft, every file uploaded, then published as the latest. A draft left
# by a run that failed is filled in again; a published release is never
# touched (and that's not a failure: a re-run goes on to the formula). Needs gh, signed in (GH_TOKEN in the workflow) with write
# access to the repo, and the tag pushed already.
#
#   scripts/release/publish.sh VERSION [DIST]
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
dist=${2:-dist}
check_version "$version"
tag="v$version"
for f in SHA256SUMS notes.md install.sh; do
  [[ -s $dist/$f ]] || die "$dist/$f is missing: run assemble.sh first"
done
(cd "$dist" && sha256 -c SHA256SUMS >/dev/null) || die "$dist doesn't match its SHA256SUMS"
git ls-remote --exit-code --tags origin "refs/tags/$tag" >/dev/null || die "$tag isn't on origin: push it first"

files=()
while read -r _ f; do files+=("$dist/${f#\*}"); done < "$dist/SHA256SUMS"
files+=("$dist/SHA256SUMS")

state=$(gh release view "$tag" --repo "$REPO" --json isDraft --jq 'if .isDraft then "draft" else "published" end' 2>/dev/null || echo none)
case $state in
  published)
    # A re-run after a later step failed: leave it exactly as it is.
    say "$tag is published already: left as it is"
    exit 0
    ;;
  draft)
    say "filling in the draft for $tag"
    gh release edit "$tag" --repo "$REPO" --title "Wheelhouse $version" --notes-file "$dist/notes.md"
    gh release upload "$tag" --repo "$REPO" --clobber "${files[@]}"
    ;;
  none)
    gh release create "$tag" --repo "$REPO" --verify-tag --draft --title "Wheelhouse $version" --notes-file "$dist/notes.md" "${files[@]}"
    ;;
esac
gh release edit "$tag" --repo "$REPO" --draft=false --latest
say "published https://github.com/$REPO/releases/tag/$tag"
