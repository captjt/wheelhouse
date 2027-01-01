#!/usr/bin/env bash
# Assemble and push a true multi-arch OCI manifest list (linux/amd64 + linux/arm64)
# from two gzipped `docker save` archives using Buildah, tagging both :VERSION and
# :latest without pushing any stray per-arch tags. Prints the pushed OCI index
# digest (sha256:...) on stdout; all status output goes to stderr.
#
#   scripts/release/push-multiarch.sh IMAGE VERSION AMD64_TAR_GZ ARM64_TAR_GZ
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

image=${1:-}
version=${2:-}
amd64_gz=${3:-}
arm64_gz=${4:-}

[[ -n $image ]] || die "usage: push-multiarch.sh IMAGE VERSION AMD64_TAR_GZ ARM64_TAR_GZ"
check_version "$version"
[[ -s $amd64_gz ]] || die "missing amd64 image archive: ${amd64_gz:-(none)}"
[[ -s $arm64_gz ]] || die "missing arm64 image archive: ${arm64_gz:-(none)}"
command -v buildah >/dev/null || die "push-multiarch.sh needs buildah"

tmp=$(mktemp -d)
manifest="localhost/wh-multiarch-$(basename "$image")-${version}-$$"
cleanup() {
  buildah manifest rm "$manifest" >/dev/null 2>&1 || true
  buildah rmi --prune >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT

buildah manifest create "$manifest" >/dev/null

say "adding linux/amd64 to $image:$version"
gunzip -c "$amd64_gz" > "$tmp/amd64.tar"
buildah manifest add --os linux --arch amd64 "$manifest" "docker-archive:$tmp/amd64.tar" >/dev/null
rm -f "$tmp/amd64.tar"

say "adding linux/arm64 to $image:$version"
gunzip -c "$arm64_gz" > "$tmp/arm64.tar"
buildah manifest add --os linux --arch arm64 "$manifest" "docker-archive:$tmp/arm64.tar" >/dev/null
rm -f "$tmp/arm64.tar"

say "pushing $image:$version and $image:latest"
buildah manifest push --all --format oci --digestfile "$tmp/digest" "$manifest" "docker://${image}:${version}" >&2
buildah manifest push --all --format oci "$manifest" "docker://${image}:latest" >&2

digest=$(tr -d '[:space:]' < "$tmp/digest")
[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || die "unexpected OCI digest for ${image}:${version}: '${digest}'"
say "pushed ${image}:${version}@${digest}"
printf '%s\n' "$digest"
