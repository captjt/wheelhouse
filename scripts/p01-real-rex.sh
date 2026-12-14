#!/usr/bin/env bash
# P01 on real Rex (docs/fleet-v2.md §14.2, M1-F): src/bench.rs's
# bench_start_p95 with each build's scratch hub on a Rex server of its own.
# Each server has its own socket and state folder under /tmp, an empty
# config, its own HOME, no tailnet, and no saved sessions. Nothing here
# talks to your Rex server, its socket or the Rex app: every Rex call a hub
# makes goes through a command that names its scratch server's socket, and
# each server is checked to be the scratch one before anything starts. The
# agents are stand-ins (/bin/sleep run as claude). Both servers, their panes
# and their folders are gone at the end. Run by hand; never in `just e2e`.
#
#   WH_OLD=<3cea05b's wh> scripts/p01-real-rex.sh [N]        # N starts per build (10)
#   WH_NEW=<a wh> ...                                         # default target/release/wh
#   scripts/p01-real-rex.sh --api-vs-cli [N]                  # Api vs Cli at same head (50)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
mode="builds"
if [ "${1:-}" = "--api-vs-cli" ]; then
  mode="api-vs-cli"
  shift
fi
new=${WH_NEW:-$root/target/release/wh}
if [ "$mode" = "api-vs-cli" ]; then
  old=$new
  n=${1:-50}
else
  old=${WH_OLD:?set WH_OLD to the wh to compare with, such as the 3cea05b build}
  n=${1:-10}
fi
rexbin=$(command -v rex) || { echo "no rex on PATH: nothing measured" >&2; exit 1; }
base=$(mktemp -d /tmp/wh-p01-rex.XXXXXX)
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  for p in "${pids[@]}"; do wait "$p" 2>/dev/null || true; done
  rm -rf "$base"
}
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# Your own server, as launchd runs it: the same before and after.
live_before=$(launchctl list 2>/dev/null | awk '/superlogical\.rex\.server/ {print $1}')

for x in a b; do
  r=$base/$x
  mkdir -p "$r/home" "$r/state"
  : >"$r/init.lua"
  sock="unix://$r/rex.sock"
  # Its panes inherit REX_SERVER: a Rex call from inside one comes here too.
  (cd "$r" && exec env -i HOME="$r/home" USER=you TMPDIR="$r" PATH=/usr/bin:/bin:/usr/sbin:/sbin REX_SERVER="$sock" \
    "$rexbin" server run --listen "$sock" --state-dir "$r/state" --restore=false --config "$r/init.lua") >"$r/server.log" 2>&1 &
  pids+=("$!")
  for _ in $(seq 40); do [ -S "$r/rex.sock" ] && break; sleep 0.25; done
  [ -S "$r/rex.sock" ] || fail "scratch Rex server $x didn't start: $(tail -5 "$r/server.log")"
  # The Rex command its hub calls: this server only.
  cat >"$r/rex" <<EOF
#!/bin/sh
exec "$rexbin" -S "$sock" "\$@"
EOF
  chmod +x "$r/rex"
  # The scratch server and nothing else: its only listener is its own
  # socket, it has no session, and no tailnet.
  st=$("$r/rex" --autostart=false api call server.status)
  jq -e --arg a "$r/rex.sock" '[.listeners[].addresses[]] == [$a] and .session_count == 0 and .tailscale.state == "disabled"' <<<"$st" >/dev/null ||
    fail "server $x isn't the scratch one: $st"
done
echo "p01: scratch Rex servers at $base/a and $base/b; your server (pid ${live_before:-none}) isn't used"

extra_env=()
if [ "$mode" = "api-vs-cli" ]; then
  extra_env=(
    WHEELHOUSE_BENCH_REX_MODE_A=cli
    WHEELHOUSE_BENCH_REX_MODE_B=api
    WHEELHOUSE_BENCH_REX_SERVER_A="unix://$base/a/rex.sock"
    WHEELHOUSE_BENCH_REX_SERVER_B="unix://$base/b/rex.sock"
  )
fi
env WHEELHOUSE_BENCH_WH_A="$old" WHEELHOUSE_BENCH_WH_B="$new" WHEELHOUSE_BENCH_REX_A="$base/a/rex" WHEELHOUSE_BENCH_REX_B="$base/b/rex" \
  WHEELHOUSE_BENCH_N="$n" WHEELHOUSE_BENCH_PORT="${WHEELHOUSE_BENCH_PORT:-17960}" \
  "${extra_env[@]}" \
  cargo test --release --quiet --manifest-path "$root/Cargo.toml" --bin wh bench_start_p95 -- --ignored --nocapture

live_after=$(launchctl list 2>/dev/null | awk '/superlogical\.rex\.server/ {print $1}')
[ "$live_before" = "$live_after" ] || echo "note: your Rex server's pid changed during the run ($live_before -> $live_after)" >&2
for x in a b; do
  echo "p01: scratch server $x held $("$base/$x/rex" --autostart=false ls --json | jq '.sessions | length') session(s) at the end"
done
