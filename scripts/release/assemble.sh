#!/usr/bin/env bash
# Everything a release publishes, in DIST: the two tarballs (dist-macos.sh,
# dist-linux.sh), install.sh, SHA256SUMS over all three, and notes.md (the
# CHANGELOG entry, then how to install and check it). Run before the
# workflow attests DIST, so the attestations cover exactly what's uploaded.
#
#   scripts/release/assemble.sh VERSION [DIST]
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
dist=${2:-dist}
check_version "$version"
check_sources "$version"

mac="wheelhouse-$version-macos-arm64.tar.gz"
linux="wheelhouse-$version-linux-x86_64.tar.gz"
for f in "$mac" "$linux"; do
  [[ -s $dist/$f ]] || die "$dist/$f is missing"
done
# Nothing else: what's in DIST is what gets attested and uploaded.
shopt -s dotglob nullglob
for f in "$dist"/*; do
  case ${f##*/} in
    "$mac" | "$linux" | install.sh | SHA256SUMS | notes.md) ;;
    *) die "$dist has more than the release: ${f##*/}" ;;
  esac
done

install -m 0755 scripts/install.sh "$dist/install.sh"
(cd "$dist" && sha256 "$mac" "$linux" install.sh > SHA256SUMS)

{
  changelog_section "$version"
  cat <<NOTES

## Install

On an Apple silicon Mac with macOS 14 or later:

\`\`\`sh
brew install captjt/tap/wheelhouse
wh setup             # control-plane hub (or: wh setup --worker on a thin worker Mac)
\`\`\`

or, without Homebrew:

\`\`\`sh
curl -fsSL https://github.com/$REPO/releases/download/v$version/install.sh | sh
# Thin worker Mac:
curl -fsSL https://github.com/$REPO/releases/download/v$version/install.sh | sh -s -- --worker
\`\`\`

Upgrading (preserves hub vs. thin-worker role automatically): \`brew upgrade wheelhouse && wh setup\`, or run the installer again.

A workspace hub (docs/teams.md): \`$IMAGE:$version\`, or \`$linux\` on any x86_64 Linux.

## Check it

\`\`\`sh
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify $mac --repo $REPO
\`\`\`
NOTES
} > "$dist/notes.md"
say "assembled $dist: $mac $linux install.sh SHA256SUMS notes.md"
