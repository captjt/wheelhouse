#!/usr/bin/env bash
# Point the Homebrew formula (captjt/homebrew-tap, Formula/wheelhouse.rb)
# at a published release. The checksum comes from that release's own
# SHA256SUMS, never from a local build, so re-running it can't point the
# formula at bytes nobody uploaded. Needs TAP_TOKEN: a token that may
# write the tap's contents (and nothing else). Without one it says so and
# stops, without failing: the release is out either way.
#
#   TAP_TOKEN=… scripts/release/tap.sh VERSION
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
check_version "$version"
tap=${WH_RELEASE_TAP:-captjt/homebrew-tap}
if [[ -z ${TAP_TOKEN:-} ]]; then
  say "no TAP_TOKEN: the formula in $tap is left at its old version (docs/releasing.md)"
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh release download "v$version" --repo "$REPO" --pattern SHA256SUMS --dir "$work"
mac="wheelhouse-$version-macos-arm64.tar.gz"
sum=$(awk -v f="$mac" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")
[[ $sum =~ ^[0-9a-f]{64}$ ]] || die "v$version's SHA256SUMS has no line for $mac"

sed -e "s/@VERSION@/$version/g" -e "s/@SHA256@/$sum/g" -e "s#@REPO@#$REPO#g" scripts/release/wheelhouse.rb.in > "$work/wheelhouse.rb"
! grep -q '@[A-Z0-9]*@' "$work/wheelhouse.rb" || die "the formula has a placeholder left"

path=Formula/wheelhouse.rb
old=$(GH_TOKEN=$TAP_TOKEN gh api "repos/$tap/contents/$path" --jq .sha 2>/dev/null || true)
args=(-X PUT "repos/$tap/contents/$path" -f message="wheelhouse $version" -f content="$(base64 < "$work/wheelhouse.rb" | tr -d '\n')")
[[ -z $old ]] || args+=(-f sha="$old")
GH_TOKEN=$TAP_TOKEN gh api "${args[@]}" --jq .commit.html_url
say "$tap's formula is at $version"
