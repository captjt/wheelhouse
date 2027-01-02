#!/usr/bin/env bash
# Everything a release publishes, in DIST: the macOS and Linux tarballs
# (dist-macos.sh, dist-linux.sh), install.sh, SHA256SUMS over all shipped
# files, and notes.md (the CHANGELOG entry, then how to install and check
# it). Run before the workflow attests DIST, so the attestations cover
# exactly what's uploaded.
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
linux_amd64="wheelhouse-$version-linux-x86_64.tar.gz"
linux_arm64="wheelhouse-$version-linux-aarch64.tar.gz"
for f in "$mac" "$linux_amd64"; do
  [[ -s $dist/$f ]] || die "$dist/$f is missing"
done
# Nothing else: what's in DIST is what gets attested and uploaded.
shopt -s dotglob nullglob
for f in "$dist"/*; do
  case ${f##*/} in
    "$mac" | "$linux_amd64" | "$linux_arm64" | install.sh | SHA256SUMS | notes.md) ;;
    *) die "$dist has more than the release: ${f##*/}" ;;
  esac
done

install -m 0755 scripts/install.sh "$dist/install.sh"
sum_files=("$mac" "$linux_amd64")
linux_tarballs="\`$linux_amd64\` (x86_64)"
if [[ -s $dist/$linux_arm64 ]]; then
  sum_files+=("$linux_arm64")
  linux_tarballs="\`$linux_amd64\` (x86_64) or \`$linux_arm64\` (aarch64)"
fi
sum_files+=(install.sh)
(cd "$dist" && sha256 "${sum_files[@]}" > SHA256SUMS)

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

**Workspace hub** (docs/teams.md): multi-arch (\`amd64\`, \`arm64\`) image \`$IMAGE:$version\`, or $linux_tarballs on Debian/glibc Linux.

**Kubernetes / Yard worker pools** (docs/fleet.md):
- Multi-arch (\`amd64\`, \`arm64\`) images: \`$IMAGE_CONNECTOR:$version\`, \`$IMAGE_SANDBOX_WORKER:$version\`, \`$IMAGE_SANDBOX_REX:$version\`
- OCI Helm chart: \`helm upgrade --install wheelhouse-yard $CHART_OCI/wheelhouse-yard --version $version -n wheelhouse-system --create-namespace\`

## Check it

\`\`\`sh
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify $mac --repo $REPO
gh attestation verify oci://$IMAGE:$version --repo $REPO
gh attestation verify oci://$IMAGE_CONNECTOR:$version --repo $REPO
gh attestation verify oci://$IMAGE_SANDBOX_WORKER:$version --repo $REPO
gh attestation verify oci://$IMAGE_SANDBOX_REX:$version --repo $REPO
gh attestation verify $CHART_OCI/wheelhouse-yard:$version --repo $REPO
\`\`\`
NOTES
} > "$dist/notes.md"
say "assembled $dist: ${sum_files[*]} SHA256SUMS notes.md"
