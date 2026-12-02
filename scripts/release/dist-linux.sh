#!/usr/bin/env bash
# The Linux release, for workspace hubs (docs/teams.md): the workspace
# image from examples/workspace/Dockerfile, and the static wh it holds as
# OUT/wheelhouse-VERSION-linux-x86_64.tar.gz (wheelhouse-VERSION/bin/wh,
# LICENSE, README.md). One build makes both, so they're the same binary.
#
#   scripts/release/dist-linux.sh VERSION [OUT] [IMAGE_TAR]
#
# IMAGE_TAR, if given: the image too, as `docker save` writes it, for the
# release workflow to push once everything else is published. Needs
# Docker with BuildKit; on an Apple silicon Mac it builds under emulation.
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
out=${2:-dist}
image_tar=${3:-}
check_version "$version"
check_sources "$version"
command -v docker >/dev/null || die "dist-linux.sh needs Docker"

tag="wheelhouse-workspace:$version"
say "workspace image (linux/amd64)"
docker build --platform linux/amd64 -f examples/workspace/Dockerfile \
  --build-arg REVISION="$(git rev-parse HEAD)" -t "$tag" .

[[ $(docker run --rm --platform linux/amd64 --entrypoint /usr/local/bin/wh "$tag" --version) == "wh $version" ]] \
  || die "the image's wh isn't $version"

stage=$(mktemp -d)
cid=""
cleanup() { rm -rf "$stage"; [[ -z $cid ]] || docker rm -f "$cid" >/dev/null 2>&1 || true; }
trap cleanup EXIT
name="wheelhouse-$version"
mkdir -p "$stage/$name/bin"
cid=$(docker create --platform linux/amd64 "$tag")
docker cp "$cid:/usr/local/bin/wh" "$stage/$name/bin/wh"
chmod 0755 "$stage/$name/bin/wh"
cp LICENSE README.md "$stage/$name/"
# The Dockerfile already refuses a dynamic wh; check the copy is that one.
[[ $(od -An -tx1 -N4 "$stage/$name/bin/wh" | tr -d ' \n') == 7f454c46 ]] || die "bin/wh isn't an ELF binary"

mkdir -p "$out"
tarball="$out/$name-linux-x86_64.tar.gz"
make_tarball "$tarball" "$stage" "$name"
say "built $tarball ($(du -h "$tarball" | cut -f1))"

if [[ -n $image_tar ]]; then
  mkdir -p "$(dirname "$image_tar")"
  docker save "$tag" | gzip > "$image_tar"
  say "saved the image to $image_tar"
fi
