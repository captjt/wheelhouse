#!/usr/bin/env bash
# Build the web app into web/dist, touching only the files whose bytes
# changed. The hub embeds web/dist, and cargo rebuilds it when any file
# there is newer than the last build: a plain `vite build` rewrites every
# file, so the next `cargo build --release` relinks the hub even when the
# app is the same. Built assets have content-hashed names, so an unchanged
# app leaves web/dist as it was.
#
#   scripts/web-build.sh    # types checked, then built (npm run build's steps)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
web="$here/../web"
out=$(mktemp -d "${TMPDIR:-/tmp}"/wh-web.XXXXXX)
trap 'rm -rf "$out"' EXIT

cd "$web"
npx --no-install tsc --noEmit
npx --no-install vite build --outDir "$out" --emptyOutDir --logLevel warn
mkdir -p dist
# No -t: a file that's the same keeps its time; one that isn't is written
# now. --delete takes away what the build no longer makes.
rsync -r --checksum --delete "$out"/ dist/
