#!/usr/bin/env bash
# scripts/install.sh against made-up releases in a scratch HOME: a first
# install, an upgrade, `wh setup` run after, and every refusal (a changed
# download, a missing checksum, a wrong layout, a wh that's another
# version, a bad version, a file where the link goes), each leaving what
# was installed as it was. Nothing is downloaded. Run by `just
# check-release`; macOS only, like the installer.
# The checks are eval'd strings, quoted so they expand when run.
# shellcheck disable=SC2016
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
home="$scratch/home"
mkdir -p "$home"
installer="$PWD/scripts/install.sh"
fails=0

# A release folder for VERSION whose wh says SAYS (default: VERSION).
release() {
  local v=$1 says=${2:-$1} dir="$scratch/rel-$1-${2:-same}" root
  root="$dir/build/wheelhouse-$v"
  mkdir -p "$root/bin" "$root/Wheelhouse.app/Contents"
  cat > "$root/bin/wh" <<SH
#!/bin/sh
if [ "\${1:-}" = --version ]; then echo "wh $says"; exit 0; fi
echo "\$*" >> "\$HOME/wh-calls"
SH
  chmod +x "$root/bin/wh"
  echo '<plist/>' > "$root/Wheelhouse.app/Contents/Info.plist"
  make_tarball "$dir/wheelhouse-$v-macos-arm64.tar.gz" "$dir/build" "wheelhouse-$v"
  (cd "$dir" && sha256 "wheelhouse-$v-macos-arm64.tar.gz" > SHA256SUMS)
  echo "$dir"
}

run() { # FROM ARGS…: the installer, as a user in the scratch HOME
  local from=$1
  shift
  env -i HOME="$home" PATH=/usr/bin:/bin:/usr/sbin:/sbin TMPDIR="$scratch" WH_INSTALL_FROM="$from" sh "$installer" "$@" > "$scratch/out" 2>&1
}

ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; sed 's/^/      /' "$scratch/out"; fails=$((fails + 1)); }
expect_pass() { local what=$1; shift; if run "$@"; then ok "$what"; else bad "$what"; fi; }
expect_refusal() { # WHAT TEXT FROM ARGS…: refused, saying TEXT
  local what=$1 text=$2
  shift 2
  if run "$@"; then bad "$what (it installed)"; elif grep -qF -- "$text" "$scratch/out"; then ok "$what"; else bad "$what (said something else)"; fi
}
installed() { "$home/.local/bin/wh" --version 2>/dev/null || echo none; }
check() { if eval "$2"; then ok "$1"; else echo "FAIL  $1"; fails=$((fails + 1)); fi; }
no_leftovers() { [[ -z $(find "$home/.local/share" -maxdepth 1 -name '.wheelhouse.*' 2>/dev/null) ]]; }

r1=$(release 1.0.0)
expect_pass "a first install" "$r1" --version 1.0.0 --no-setup --no-attestation
check "  wh is linked from ~/.local/bin" '[[ $(installed) == "wh 1.0.0" && -L $home/.local/bin/wh ]]'
check "  the app is beside it" '[[ -f $home/.local/share/wheelhouse/Wheelhouse.app/Contents/Info.plist ]]'
check "  nothing left over" no_leftovers

r2=$(release 1.0.1)
expect_pass "an upgrade, with wh setup after" "$r2" --version=1.0.1 --no-attestation
check "  the new version is in place" '[[ $(installed) == "wh 1.0.1" ]]'
check "  wh setup ran, from the new copy" '[[ $(cat "$home/wh-calls") == setup ]]'
check "  nothing left over" no_leftovers

r3=$(release 1.0.2)
echo "0000000000000000000000000000000000000000000000000000000000000000  wheelhouse-1.0.2-macos-arm64.tar.gz" > "$r3/SHA256SUMS"
expect_refusal "a download that doesn't match SHA256SUMS" "doesn't match SHA256SUMS" "$r3" --version 1.0.2 --no-setup --no-attestation
echo "" > "$r3/SHA256SUMS"
expect_refusal "a SHA256SUMS with no line for it" "has no line for" "$r3" --version 1.0.2 --no-setup --no-attestation

r4=$(release 1.0.3 9.9.9)
expect_refusal "a wh that says it's another version" "doesn't say it's 1.0.3" "$r4" --version 1.0.3 --no-setup --no-attestation

r5="$scratch/rel-1.0.4"
mkdir -p "$r5/build/elsewhere"
echo hi > "$r5/build/elsewhere/file"
make_tarball "$r5/wheelhouse-1.0.4-macos-arm64.tar.gz" "$r5/build" elsewhere
(cd "$r5" && sha256 wheelhouse-1.0.4-macos-arm64.tar.gz > SHA256SUMS)
expect_refusal "a tarball not laid out as a release" "isn't laid out as a release is" "$r5" --version 1.0.4 --no-setup --no-attestation
check "  every refusal left 1.0.1 installed" '[[ $(installed) == "wh 1.0.1" ]] && no_leftovers'

expect_refusal "a version that isn't X.Y.Z" "isn't a release version" "$r2" --version 1.0 --no-setup
expect_refusal "a version with more in it" "isn't a release version" "$r2" --version '1.0.1;touch x' --no-setup
expect_refusal "--version with nothing after it" "--version needs" "$r2" --version
expect_refusal "an option it doesn't take" "unknown option" "$r2" --force
expect_pass "--help says what it takes" "$r2" --help
check "  and it does" 'grep -q -- --no-attestation "$scratch/out"'
expect_refusal "a local folder without --version" "needs --version" "$r2" --no-setup

rm "$home/.local/bin/wh"
ln -s /somewhere/else/wh "$home/.local/bin/wh"
expect_refusal "a link of the user's where the link goes" "not the installer's wh" "$r2" --version 1.0.1 --no-setup --no-attestation
check "  that link is untouched" '[[ $(readlink "$home/.local/bin/wh") == /somewhere/else/wh ]]'
rm "$home/.local/bin/wh"
echo "mine" > "$home/.local/bin/wh"
expect_refusal "a file of the user's where the link goes" "is a file of its own" "$r2" --version 1.0.1 --no-setup --no-attestation
check "  that file is untouched" '[[ $(cat "$home/.local/bin/wh") == mine ]]'

if ((fails)); then
  die "$fails installer check(s) failed"
fi
say "the installer passed every check"
