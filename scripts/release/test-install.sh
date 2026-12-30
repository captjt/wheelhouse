#!/usr/bin/env bash
# scripts/install.sh against made-up releases in a scratch HOME: a first
# install, an upgrade, `wh setup` (and `--worker`) run after, every refusal
# (a changed download, a missing checksum, a wrong layout, a wh that's
# another version, a bad version, a file where the link goes), each leaving
# what was installed as it was, plus an isolated thin-worker upgrade
# round-trip exercising real `wh setup`, `paths::stable_exe`, all 4 harness
# hooks, skill, and atomic Wheelhouse.app swap without touching any live
# Mac state. Nothing is downloaded. Run by `just check-release`; macOS only,
# like the installer.
# The checks are eval'd strings, quoted so they expand when run.
# shellcheck disable=SC2016
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

scratch=$(mktemp -d)
tw_pidfile="$scratch/fake-launchctl.pid"
cleanup() {
  if [[ -f $tw_pidfile ]]; then
    kill "$(cat "$tw_pidfile")" 2>/dev/null || true
  fi
  rm -rf "$scratch"
}
trap cleanup EXIT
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

: > "$home/wh-calls"
expect_pass "thin-worker install passes --worker to wh setup" "$r2" --version 1.0.1 --worker --no-attestation
check "  wh setup --worker ran" '[[ $(cat "$home/wh-calls") == "setup --worker" ]]'
check "  no hub-only gh/luajit nag on --worker" '! grep -q "Wheelhouse also wants" "$scratch/out"'

expect_pass "--worker --no-setup suggests wh setup --worker" "$r2" --version 1.0.1 --worker --no-setup --no-attestation
check "  next step names --worker" 'grep -qF "Next: wh setup --worker" "$scratch/out"'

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
check "  and it does" 'grep -q -- --no-attestation "$scratch/out" && grep -q -- --worker "$scratch/out"'
expect_refusal "a local folder without --version" "needs --version" "$r2" --no-setup

rm "$home/.local/bin/wh"
ln -s /somewhere/else/wh "$home/.local/bin/wh"
expect_refusal "a link of the user's where the link goes" "not the installer's wh" "$r2" --version 1.0.1 --no-setup --no-attestation
check "  that link is untouched" '[[ $(readlink "$home/.local/bin/wh") == /somewhere/else/wh ]]'
rm "$home/.local/bin/wh"
echo "mine" > "$home/.local/bin/wh"
expect_refusal "a file of the user's where the link goes" "is a file of its own" "$r2" --version 1.0.1 --no-setup --no-attestation
check "  that file is untouched" '[[ $(cat "$home/.local/bin/wh") == mine ]]'

# Isolated thin-worker upgrade round-trip with the real compiled `wh` binary
# (never touches live ~/Applications, live LaunchAgents, or live ~/.local/state).
wh_bin=${WH_TEST_BIN:-}
if [[ -z $wh_bin ]]; then
  for candidate in "$PWD/target/release/wh" "$PWD/target/debug/wh"; do
    if [[ -x $candidate ]]; then
      wh_bin=$candidate
      break
    fi
  done
fi

if [[ -n $wh_bin ]]; then
  ver=$(cargo_version)
  tw_home="$scratch/tw-home"
  tw_state="$scratch/tw-state"
  tw_cfg="$scratch/tw-cfg"
  fake_bin="$scratch/fake-bin"
  brew_prefix="$scratch/brew"
  cellar="$brew_prefix/Cellar/wheelhouse/$ver"
  mkdir -p "$tw_home/Library/LaunchAgents" "$tw_home/Applications/Wheelhouse Dev.app/Contents" \
    "$tw_home/Applications/Wheelhouse.app/Contents" "$tw_home/.pi/agent" \
    "$tw_state" "$tw_cfg" "$fake_bin" "$cellar/bin" "$brew_prefix/opt"

  # Existing thin-worker plist, Wheelhouse Dev sentinel, and older Wheelhouse.app.
  echo '<plist/>' > "$tw_home/Library/LaunchAgents/dev.wheelhouse.worker.plist"
  echo 'dev-untouched' > "$tw_home/Applications/Wheelhouse Dev.app/Contents/sentinel"
  cat > "$tw_home/Applications/Wheelhouse.app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.wheelhouse.app</string>
<key>CFBundleShortVersionString</key><string>0.0.1</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>
PLIST

  # Simulated Homebrew Cellar + opt/wheelhouse symlink + real ad-hoc signed Wheelhouse.app.
  cp "$wh_bin" "$cellar/bin/wh"
  chmod +x "$cellar/bin/wh"
  ln -s "../Cellar/wheelhouse/$ver" "$brew_prefix/opt/wheelhouse"
  if [[ -f "$PWD/mac/build/Wheelhouse.app/Contents/Info.plist" ]]; then
    ditto "$PWD/mac/build/Wheelhouse.app" "$cellar/Wheelhouse.app"
  else
    mkdir -p "$cellar/Wheelhouse.app/Contents/MacOS"
    cp /usr/bin/true "$cellar/Wheelhouse.app/Contents/MacOS/Wheelhouse"
    cat > "$cellar/Wheelhouse.app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.wheelhouse.app</string>
<key>CFBundleExecutable</key><string>Wheelhouse</string>
<key>CFBundleShortVersionString</key><string>$ver</string>
<key>CFBundleVersion</key><string>999</string>
</dict></plist>
PLIST
    codesign --force --sign - --timestamp=none "$cellar/Wheelhouse.app" >/dev/null
  fi

  # Stand-in launchctl that starts the plist's ProgramArguments inside our scratch dirs.
  cat > "$fake_bin/launchctl" <<'SH'
#!/bin/bash
set -euo pipefail
log="${WH_FAKE_LAUNCHCTL_LOG:?}"
pidfile="${WH_FAKE_LAUNCHCTL_PID:?}"
echo "$*" >> "$log"
cmd=${1:-}
case "$cmd" in
  print)
    [[ -f "$pidfile" ]] && kill -0 "$(cat "$pidfile")" 2>/dev/null
    ;;
  bootout)
    if [[ -f "$pidfile" ]]; then
      kill "$(cat "$pidfile")" 2>/dev/null || true
      rm -f "$pidfile"
    fi
    exit 0
    ;;
  bootstrap)
    plist=${3:?}
    args=()
    i=0
    while arg=$(/usr/bin/plutil -extract "ProgramArguments.$i" raw -o - "$plist" 2>/dev/null); do
      args+=("$arg")
      i=$((i + 1))
    done
    "${args[@]}" >> "${WH_FAKE_LAUNCHCTL_DAEMON_LOG:?}" 2>&1 &
    echo $! > "$pidfile"
    ;;
esac
SH
  chmod +x "$fake_bin/launchctl"

  # Run `wh setup` (no --worker flag!) via the Homebrew opt/wheelhouse symlink.
  if env -i \
    HOME="$tw_home" \
    USER="${USER:-test}" \
    SHELL="/bin/zsh" \
    PATH="$fake_bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    TMPDIR="$scratch" \
    WH_STATE="$tw_state" \
    WH_CONFIG="$tw_cfg" \
    WH_REX="/usr/bin/true" \
    WH_FAKE_LAUNCHCTL_LOG="$scratch/launchctl.log" \
    WH_FAKE_LAUNCHCTL_PID="$tw_pidfile" \
    WH_FAKE_LAUNCHCTL_DAEMON_LOG="$scratch/worker-daemon.log" \
    "$brew_prefix/opt/wheelhouse/bin/wh" setup > "$scratch/out" 2>&1
  then
    ok "thin-worker upgrade round-trip (real wh setup auto-detect)"
  else
    bad "thin-worker upgrade round-trip (real wh setup auto-detect)"
  fi

  # Referenced inside eval'd check strings below.
  # shellcheck disable=SC2034
  wplist="$tw_home/Library/LaunchAgents/dev.wheelhouse.worker.plist"
  # shellcheck disable=SC2034
  hplist="$tw_home/Library/LaunchAgents/dev.wheelhouse.hub.plist"
  check "  dev.wheelhouse.worker.plist preserved, no hub plist created" '[[ -f $wplist && ! -e $hplist ]]'
  check "  worker plist uses opt/wheelhouse/bin/wh (no Cellar path)" 'grep -Fq "opt/wheelhouse/bin/wh" "$wplist" && ! grep -Fq "Cellar" "$wplist"'
  check "  worker plist runs wh worker serve" 'grep -Fq "<string>worker</string>" "$wplist" && grep -Fq "<string>serve</string>" "$wplist"'
  check "  Claude Code hooks use opt/wheelhouse/bin/wh" 'grep -Fq "opt/wheelhouse/bin/wh" "$tw_home/.claude/settings.json" && ! grep -Fq "Cellar" "$tw_home/.claude/settings.json"'
  check "  Codex hooks use opt/wheelhouse/bin/wh" 'grep -Fq "opt/wheelhouse/bin/wh" "$tw_home/.codex/hooks.json" && ! grep -Fq "Cellar" "$tw_home/.codex/hooks.json"'
  check "  Antigravity hooks use opt/wheelhouse/bin/wh" 'grep -Fq "opt/wheelhouse/bin/wh" "$tw_home/.gemini/config/hooks.json" && ! grep -Fq "Cellar" "$tw_home/.gemini/config/hooks.json"'
  check "  Pi extension uses opt/wheelhouse/bin/wh" 'grep -Fq "opt/wheelhouse/bin/wh" "$tw_home/.pi/agent/extensions/wheelhouse.ts" && ! grep -Fq "Cellar" "$tw_home/.pi/agent/extensions/wheelhouse.ts"'
  check "  wheelhouse skill installed" '[[ -f "$tw_home/.claude/skills/wheelhouse/SKILL.md" ]]'
  check "  Wheelhouse.app atomically upgraded and signed" '[[ $(/usr/bin/plutil -extract CFBundleShortVersionString raw -o - "$tw_home/Applications/Wheelhouse.app/Contents/Info.plist") == "$ver" ]] && /usr/bin/codesign --verify --strict "$tw_home/Applications/Wheelhouse.app"'
  check "  Wheelhouse Dev.app left untouched" '[[ $(cat "$tw_home/Applications/Wheelhouse Dev.app/Contents/sentinel") == dev-untouched ]]'

  # Stop the scratch thin-worker daemon immediately once checks finish.
  if [[ -f $tw_pidfile ]]; then
    kill "$(cat "$tw_pidfile")" 2>/dev/null || true
    rm -f "$tw_pidfile"
  fi
fi

if ((fails)); then
  die "$fails installer check(s) failed"
fi
say "the installer passed every check"
