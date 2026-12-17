#!/usr/bin/env bash
# Every end-to-end suite `just e2e` runs, side by side: each on its own
# ports and scratch hub, with the binary built once first. A suite's output
# goes to its own log; a failed suite's log is shown, and kept.
#
#   scripts/e2e.sh                 # every suite, as many at once as -j says
#   scripts/e2e.sh review team     # only the suites whose names start so
#   scripts/e2e.sh -j 1            # one at a time, in order, as before
#   scripts/e2e.sh -l              # list the suites and their ports
#   E2E_PORT_SHIFT=1000 scripts/e2e.sh   # every port moved up by 1000, to
#                                        # run beside another checkout's run
#   KEEP_LOGS=1 scripts/e2e.sh     # keep every log, passed or not
#
# -j defaults to E2E_JOBS, else every suite at once (the hubs mostly wait).
# Exits non-zero when any suite fails or can't start.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)

# name | first port | ports it takes, as offsets from the first | command.
# Longest first, so the slowest suites start at once and the run ends
# when they do. Each suite reads PORT; the offsets are the other ports it
# opens from it (a stand-in Linear, a second hub, a team's members).
suites=(
  "runtimes-1|7634|0 1|env RUNTIMES_SHARD=1 scripts/runtimes-e2e.sh"
  "runtimes-2|7684|0 1|env RUNTIMES_SHARD=2 scripts/runtimes-e2e.sh"
  "team|7710|0 1 2 10 11|scripts/team-e2e.sh"
  "build-rex|7614|0 1 2|scripts/build-e2e.sh rex"
  # Herdr is on its way out as a runtime; its Build and Review suites are
  # off on this branch. scripts/build-e2e.sh herdr and WH_RUNTIME=herdr
  # scripts/review-e2e.sh still run them by hand.
  # "build-herdr|7624|0 1|scripts/build-e2e.sh herdr"
  "review-rex|7664|0|scripts/review-e2e.sh"
  # "review-herdr|7674|0|env WH_RUNTIME=herdr scripts/review-e2e.sh"
  "settings|7638|0|scripts/settings-e2e.sh"
  "shared|7654|0|scripts/shared-e2e.sh"
  "hosts|7644|0|scripts/hosts-e2e.sh"
  "fleet|7740|0 1 2|scripts/fleet-e2e.sh"
  # T05's kill matrix (M1 + M3): a scratch hub per fault point, a few at a time.
  "t05|7750|0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15|scripts/t05-e2e.sh"
  # Fleet v2's runs through the owner API and the CLI (T04 first).
  "runs|7770|0 1 2|scripts/runs-e2e.sh"
  # Fleet v2's worker transport: a second hub's worker enrolls with the first (M2-A).
  "workers|7790|0 1|scripts/workers-e2e.sh"
  # Fleet v2's placement, pools, wh run why and change feed (M3-Q, §29.3).
  "placement|7800|0 1 2|scripts/placement-e2e.sh"
  # Fleet v2's M4 effects, checkpoints, blind review, Build, T20 and M4 kill points (M4-Q, §29.4).
  "effects|7810|0 1 2 3 4 5|scripts/effects-e2e.sh"
  # Fleet v2's provider path, sandboxes, suspend/wake, and V25 revoke (M5-A, §10.9).
  "providers|7820|0 1 2|scripts/providers-e2e.sh"
  # Port reservations outside the default e2e run:
  # - 7830:       M5-P P04 full benchmark (scripts/p04-e2e.sh)
)

usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; }
jobs=${E2E_JOBS:-${#suites[@]}}
shift_by=${E2E_PORT_SHIFT:-0}
list=""
picked=()
while [ $# -gt 0 ]; do
  case $1 in
    -j) [ $# -ge 2 ] || { usage >&2; exit 2; }; jobs=$2; shift 2 ;;
    -j*) jobs=${1#-j}; shift ;;
    -l | --list) list=1; shift ;;
    -h | --help) usage; exit 0 ;;
    -*) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    *) picked+=("$1"); shift ;;
  esac
done
case $jobs in '' | *[!0-9]* | 0) echo "-j wants a whole number above 0, not \"$jobs\"" >&2; exit 2 ;; esac
case $shift_by in '' | *[!0-9]*) echo "E2E_PORT_SHIFT wants a whole number, not \"$shift_by\"" >&2; exit 2 ;; esac

field() { printf '%s' "$1" | cut -d'|' -f"$2"; }
chosen=()
for s in "${suites[@]}"; do
  name=$(field "$s" 1)
  if [ ${#picked[@]} -eq 0 ]; then
    chosen+=("$s")
    continue
  fi
  for p in "${picked[@]}"; do
    case $name in "$p"*) chosen+=("$s"); break ;; esac
  done
done
if [ ${#picked[@]} -gt 0 ]; then
  for p in "${picked[@]}"; do
    hit=""
    for s in "${suites[@]}"; do case $(field "$s" 1) in "$p"*) hit=1 ;; esac; done
    [ -n "$hit" ] || { echo "no suite is called \"$p\" (scripts/e2e.sh -l lists them)" >&2; exit 2; }
  done
fi

ports_of() { # suite: every port it takes, shifted
  local first=$(($(field "$1" 2) + shift_by)) o out=""
  for o in $(field "$1" 3); do out="$out $((first + o))"; done
  printf '%s' "${out# }"
}

if [ -n "$list" ]; then
  for s in "${chosen[@]}"; do printf '%-13s ports %-26s %s\n' "$(field "$s" 1)" "$(ports_of "$s")" "$(field "$s" 4)"; done
  exit 0
fi

# Two suites sharing a port would fail in ways that look like bugs: the
# table is checked here, and every port is checked free before any starts.
seen=" "
for s in "${chosen[@]}"; do
  for p in $(ports_of "$s"); do
    case $seen in *" $p "*) echo "scripts/e2e.sh: port $p is in two suites' ranges" >&2; exit 2 ;; esac
    seen="$seen$p "
  done
done
busy=""
for p in $seen; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then busy="$busy $p"; fi
done
if [ -n "$busy" ]; then
  echo "scripts/e2e.sh: something is already listening on port(s)$busy." >&2
  echo "Is another e2e run going? E2E_PORT_SHIFT=1000 moves this one's ports." >&2
  exit 2
fi

logs=$(mktemp -d "${TMPDIR:-/tmp}"/wh-e2e.XXXXXX)
logs=${logs//\/\//\/}
# Built once, here; the suites skip their own build when WH_E2E_BUILT is set.
# Suites that use fault points (t05) or the publisher stand-in gh seam
# (build-rex, review-rex, fleet) run target/release/faults/wh; then the plain
# build is put back (cargo keeps both, so that's only a copy).
need_faults=""
for s in "${chosen[@]}"; do
  case $(field "$s" 1) in t05 | build-rex | review-rex | fleet | effects) need_faults=1 ;; esac
done
if [ -n "$need_faults" ]; then
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "$root/target/release/faults"
  cp "$root/target/release/wh" "$root/target/release/faults/wh"
fi
cargo build --release --quiet --manifest-path "$root/Cargo.toml"
export WH_E2E_BUILT=1

now() { python3 -c 'import time; print(f"{time.time():.3f}")'; }
pids=()
names=()
starts=()
results=()
running() { # how many suites haven't finished
  local i n=0
  [ ${#pids[@]} -gt 0 ] || { echo 0; return; }
  for i in "${!pids[@]}"; do [ -n "${pids[$i]}" ] && n=$((n + 1)); done
  echo "$n"
}
# The suites still running, ended: each runs as its own process group, so
# its hub and stand-ins go too.
end_running() {
  local i
  [ ${#pids[@]} -gt 0 ] || return 0
  for i in "${!pids[@]}"; do
    [ -n "${pids[$i]}" ] || continue
    kill -TERM -- "-${pids[$i]}" 2>/dev/null || kill -TERM "${pids[$i]}" 2>/dev/null || true
  done
  for i in "${!pids[@]}"; do [ -n "${pids[$i]}" ] && wait "${pids[$i]}" 2>/dev/null || true; done
}
stop_all() {
  trap - INT TERM HUP
  end_running
  echo "stopped; the logs are in $logs" >&2
  exit 130
}
trap stop_all INT TERM HUP
# However this ends (an error, a closed terminal), no suite outlives it.
trap end_running EXIT

start() { # suite
  local s=$1 name port
  name=$(field "$s" 1)
  port=$(($(field "$s" 2) + shift_by))
  # set -m gives the suite its own process group, so stop_all can end all of it.
  set -m
  # shellcheck disable=SC2046 # the table's command, split into its words
  # No suite reads the terminal: a stray read stops its whole process group
  # (SIGTTIN) and the run never ends.
  (cd "$root" && exec env PORT="$port" $(field "$s" 4)) <"/dev/null" >"$logs/$name.log" 2>&1 &
  set +m
  pids+=("$!")
  names+=("$name")
  starts+=("$(now)")
  results+=("")
}

reap() { # wait for one suite to finish, and report it
  local i rc took
  while :; do
    for i in "${!pids[@]}"; do
      [ -n "${pids[$i]}" ] || continue
      kill -0 "${pids[$i]}" 2>/dev/null && continue
      rc=0
      wait "${pids[$i]}" 2>/dev/null || rc=$?
      took=$(python3 -c "print(f'{$(now) - ${starts[$i]}:.0f}')")
      pids[$i]=""
      if [ "$rc" = 0 ]; then
        results[$i]="ok   ${took}s"
        printf '  ok   %-13s %4ss\n' "${names[$i]}" "$took"
      else
        results[$i]="FAIL ${took}s (exit $rc)"
        printf '  FAIL %-13s %4ss (exit %s)\n' "${names[$i]}" "$took" "$rc"
      fi
      return 0
    done
    sleep 0.2
  done
}

began=$(now)
[ "$jobs" -le ${#chosen[@]} ] || jobs=${#chosen[@]}
echo "e2e: ${#chosen[@]} suite(s), $jobs at a time; logs in $logs"
for s in "${chosen[@]}"; do
  while [ "$(running)" -ge "$jobs" ]; do reap; done
  start "$s"
done
while [ "$(running)" -gt 0 ]; do reap; done

failed=0
for i in "${!names[@]}"; do
  case ${results[$i]} in
    ok*) [ -n "${KEEP_LOGS:-}" ] || rm -f "$logs/${names[$i]}.log" ;;
    *)
      failed=$((failed + 1))
      printf '\n==== %s: the end of its log (all of it: %s)\n' "${names[$i]}" "$logs/${names[$i]}.log" >&2
      tail -40 "$logs/${names[$i]}.log" >&2
      ;;
  esac
done
total=$(python3 -c "print(f'{$(now) - $began:.0f}')")
if [ "$failed" -gt 0 ]; then
  printf '\ne2e: %s of %s suite(s) failed, in %ss\n' "$failed" "${#names[@]}" "$total" >&2
  exit 1
fi
[ -n "${KEEP_LOGS:-}" ] || rmdir "$logs" 2>/dev/null || true
printf 'e2e: all %s suite(s) passed in %ss\n' "${#names[@]}" "$total"
