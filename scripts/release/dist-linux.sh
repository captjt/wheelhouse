#!/usr/bin/env bash
# The Linux release, for workspace hubs (docs/teams.md): the Debian Trixie
# workspace image from examples/workspace/Dockerfile, and the wh binary it
# holds as OUT/wheelhouse-VERSION-linux-<x86_64|aarch64>.tar.gz
# (wheelhouse-VERSION/bin/wh, LICENSE, README.md). One build makes both,
# so they're the exact same binary.
#
#   scripts/release/dist-linux.sh [--arch amd64|arm64] VERSION [OUT] [IMAGE_TAR]
#
# IMAGE_TAR, if given: the image too, as `docker save` writes it (gzipped),
# for the release workflow to assemble into a multi-arch OCI manifest list.
# Needs Docker with BuildKit.
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

arch="amd64"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch)
      [[ $# -ge 2 ]] || die "missing value for --arch"
      arch=$2
      shift 2
      ;;
    --arch=*)
      arch=${1#--arch=}
      shift
      ;;
    --)
      shift
      break
      ;;
    -*)
      die "unknown option: $1"
      ;;
    *)
      break
      ;;
  esac
done

case "$arch" in
  amd64) platform="linux/amd64"; tar_arch="x86_64" ;;
  arm64) platform="linux/arm64"; tar_arch="aarch64" ;;
  *) die "--arch must be amd64 or arm64 (got '$arch')" ;;
esac

version=${1:-}
out=${2:-dist}
image_tar=${3:-}
check_version "$version"
check_sources "$version"
command -v docker >/dev/null || die "dist-linux.sh needs Docker"

rev=$(git rev-parse --short=10 HEAD)
tag="wheelhouse-workspace:${version}-${arch}"
say "workspace image ($platform)"
docker build --platform "$platform" -f examples/workspace/Dockerfile \
  --build-arg VERSION="$version" \
  --build-arg REVISION="$rev" \
  --build-arg BRANCH="main" \
  -t "$tag" .

[[ $(docker run --rm --platform "$platform" --entrypoint /usr/local/bin/wh "$tag" --version) == "wh $version" ]] \
  || die "the image's wh isn't $version"

stage=$(mktemp -d)
cid=""
cleanup() { rm -rf "$stage"; [[ -z $cid ]] || docker rm -f "$cid" >/dev/null 2>&1 || true; }
trap cleanup EXIT
name="wheelhouse-$version"
mkdir -p "$stage/$name/bin"
cid=$(docker create --platform "$platform" "$tag")
docker cp "$cid:/usr/local/bin/wh" "$stage/$name/bin/wh"
chmod 0755 "$stage/$name/bin/wh"
cp LICENSE README.md "$stage/$name/"
# The Dockerfile enforces distroless/cc-debian13's shared-library allowlist; verify ELF magic here.
[[ $(od -An -tx1 -N4 "$stage/$name/bin/wh" | tr -d ' \n') == 7f454c46 ]] || die "bin/wh isn't an ELF binary"

mkdir -p "$out"
tarball="$out/$name-linux-$tar_arch.tar.gz"
make_tarball "$tarball" "$stage" "$name"
say "built $tarball ($(du -h "$tarball" | cut -f1))"

if [[ -n $image_tar ]]; then
  mkdir -p "$(dirname "$image_tar")"
  docker save "$tag" | gzip > "$image_tar"
  say "saved the image to $image_tar"
fi
