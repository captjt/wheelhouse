#!/usr/bin/env bash
# Build the three Kubernetes / Yard Linux images from deploy/k8s/Dockerfile.wh
# (connector, sandbox-worker, sandbox-rex) for a single architecture, verify
# `wh --version` on each image, save each as a gzipped docker-save archive under
# OUT_DIR, and prune each loaded image immediately after saving to conserve
# runner disk space.
#
#   scripts/release/dist-k8s.sh VERSION ARCH OUT_DIR
#
# ARCH must be `amd64` or `arm64`.
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
arch=${2:-}
out_dir=${3:-images}

check_version "$version"
case "$arch" in
  amd64|arm64) platform="linux/$arch" ;;
  *) die "ARCH must be amd64 or arm64 (got '${arch:-(none)}')" ;;
esac
check_sources "$version"
command -v docker >/dev/null || die "dist-k8s.sh needs Docker"

rev=$(git rev-parse --short=10 HEAD)
mkdir -p "$out_dir"

build_and_save() {
  local target=$1 name=$2
  local tag="${name}:${version}-${arch}"
  local out_file="${out_dir}/${name}-${arch}.tar.gz"

  say "${name} (${platform}, target=${target})"
  docker build --platform "$platform" -f deploy/k8s/Dockerfile.wh \
    --target "$target" \
    --build-arg VERSION="$version" \
    --build-arg REVISION="$rev" \
    --build-arg BRANCH="main" \
    -t "$tag" .

  [[ $(docker run --rm --platform "$platform" --entrypoint /usr/local/bin/wh "$tag" --version) == "wh $version" ]] \
    || die "${name} (${platform}): embedded wh isn't $version"

  docker save "$tag" | gzip > "$out_file"
  say "saved $out_file ($(du -h "$out_file" | cut -f1))"
  docker rmi -f "$tag" >/dev/null 2>&1 || true
}

build_and_save connector wh-yard-connector
build_and_save sandbox-worker wh-sandbox-worker
build_and_save sandbox-rex wh-sandbox-rex
