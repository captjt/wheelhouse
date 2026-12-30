#!/usr/bin/env bash
# The macOS release: wh and Wheelhouse.app, both signed ad hoc, as
# OUT/wheelhouse-VERSION-macos-arm64.tar.gz:
#
#   wheelhouse-VERSION/bin/wh
#   wheelhouse-VERSION/Wheelhouse.app
#   wheelhouse-VERSION/{LICENSE,README.md,CHANGELOG.md}
#
# The Homebrew formula and scripts/install.sh install that folder as it
# is; `wh setup` finds the app beside bin/. Every check a user's Mac will
# make is made here first: Ghostty web assets, the architecture, the
# version and build commit both report, the signatures (again after a
# round trip through the tarball), and that nothing links outside the OS.
#
#   scripts/release/dist-macos.sh VERSION [OUT]     (OUT: dist)
#
# Needs an Apple silicon Mac with Xcode 26, Rust and Node 22.18+. Run by
# the release workflow, and by `just release-local` / `just dist`.
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
out=${2:-dist}
check_version "$version"
check_sources "$version"
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || die "dist-macos.sh builds on an Apple silicon Mac"

expected_commit=$(git rev-parse --short=10 HEAD 2>/dev/null || true)
expected_short=$(git rev-parse --short HEAD 2>/dev/null || true)
[[ -n $expected_commit && $expected_commit != unknown ]] || die "dist-macos.sh needs a git checkout with HEAD commit"

say "web app"
# As the Dockerfile does: no package's install script runs in a build
# that gets attested.
(cd web && npm ci --no-audit --no-fund --ignore-scripts && npm run build)
[[ -s web/dist/index.html ]] || die "web/dist/index.html wasn't built"
! grep -Fq "The web app isn't built" web/dist/index.html || die "web/dist/index.html is still the placeholder page"
[[ -n $(find web/dist/assets -maxdepth 1 -name 'ghostty-vt*.wasm' -size +0c 2>/dev/null) ]] \
  || die "web/dist/assets is missing the ghostty-web WASM asset"

say "wh"
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked
say "Wheelhouse.app"
mac/build.sh

stage=$(mktemp -d)
back=""
cleanup() { rm -rf "$stage" ${back:+"$back"}; }
trap cleanup EXIT
name="wheelhouse-$version"
root="$stage/$name"
mkdir -p "$root/bin"
install -m 0755 target/release/wh "$root/bin/wh"
# A stable identifier rather than the linker's hash-named one.
codesign --force --sign - --identifier dev.wheelhouse.wh --timestamp=none "$root/bin/wh"
ditto mac/build/Wheelhouse.app "$root/Wheelhouse.app"
cp LICENSE README.md CHANGELOG.md "$root/"

# Only the OS's own libraries: nothing a Mac without Xcode or Homebrew
# lacks, and nothing Homebrew would rewrite (and so unsign).
system_only() {
  local stray
  stray=$(otool -L "$1" | tail -n +2 | awk '{print $1}' | grep -Ev '^(/usr/lib/|/System/Library/)' || true)
  [[ -z $stray ]] || die "$1 links outside the OS: $stray"
}

check_tree() {
  local r=$1 app_exe wh_build
  [[ $(lipo -archs "$r/bin/wh") == arm64 ]] || die "bin/wh isn't arm64: $(lipo -archs "$r/bin/wh")"
  [[ $("$r/bin/wh" --version) == "wh $version" ]] || die "bin/wh says $("$r/bin/wh" --version), not wh $version"
  grep -Fq "$expected_commit" < <(strings "$r/bin/wh") || die "bin/wh is missing WH_COMMIT ($expected_commit)"
  codesign --verify --strict "$r/bin/wh" || die "bin/wh's signature doesn't verify"
  codesign --verify --strict --deep "$r/Wheelhouse.app" || die "Wheelhouse.app's signature doesn't verify"
  local plist="$r/Wheelhouse.app/Contents/Info.plist"
  [[ $(plutil -extract CFBundleIdentifier raw -o - "$plist") == dev.wheelhouse.app ]] || die "the app isn't dev.wheelhouse.app"
  [[ $(plutil -extract CFBundleShortVersionString raw -o - "$plist") == "$version" ]] || die "the app isn't $version"
  wh_build=$(plutil -extract WHBuild raw -o - "$plist" 2>/dev/null || true)
  [[ $wh_build == *"$expected_short"* ]] || die "the app's WHBuild ($wh_build) doesn't include $expected_short"
  app_exe="$r/Wheelhouse.app/Contents/MacOS/$(plutil -extract CFBundleExecutable raw -o - "$plist")"
  [[ $(lipo -archs "$app_exe") == arm64 ]] || die "the app isn't arm64"
  system_only "$r/bin/wh"
  system_only "$app_exe"
}

check_tree "$root"
mkdir -p "$out"
tarball="$out/$name-macos-arm64.tar.gz"
make_tarball "$tarball" "$stage" "$name"

# As a user gets it: unpacked somewhere else, checked again.
back=$(mktemp -d)
tar -xzf "$tarball" -C "$back"
[[ $(ls "$back") == "$name" ]] || die "the tarball has more than $name at its top"
check_tree "$back/$name"
say "built $tarball ($(du -h "$tarball" | cut -f1))"
