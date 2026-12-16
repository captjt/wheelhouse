#!/usr/bin/env bash
# T05, the kill matrix (docs/fleet-v2.md §14.2), end to end. For each fault
# point (src/fault.rs), a scratch hub on stand-ins (scripts/runs-lib.sh)
# starts an agent as `wh start` does, dies at the point (a build with the
# faults feature, WH_FAULT=<name>: the process aborts there, as a crash or
# a kill -9 would), and starts again (the plain build). It must then be in
# the state the table's right-hand column says: the rows, the record (no
# second claim, release or "run ended"), and how many panes fake-rex made.
# First it checks the plain release build has no fault point in it.
#
#   scripts/t05-e2e.sh                    # every point
#   scripts/t05-e2e.sh exec.admitting     # only the points named
#   T05_JOBS=2 scripts/t05-e2e.sh         # how many hubs at once (default 4)
#   KEEP=1 scripts/t05-e2e.sh             # keep the scratch folders
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
port0=${PORT:-7750}
jobs=${T05_JOBS:-4}
t=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/wh-t05.XXXXXX")" && pwd -P)
# shellcheck source=scripts/runs-lib.sh
. "$here/runs-lib.sh"

cleanup() {
  for d in "$t"/*/; do [ -f "$d/pid" ] && hub_cleanup "${d%/}"; done
  # fake-rex's monitors may still be writing as they end: a second go.
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else sleep 1; rm -rf "$t" 2>/dev/null || { sleep 2; rm -rf "$t"; }; fi
}
trap cleanup EXIT

plain=$root/target/release/wh
# Named wh too, in a folder of its own: the worker knows its wrapper by the
# name its process runs as.
faults=$root/target/release/faults/wh
if [ -z "${WH_E2E_BUILT:-}" ]; then # scripts/e2e.sh builds both once
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "${faults%/wh}"
  cp "$plain" "$faults"
  cargo build --release --quiet --manifest-path "$root/Cargo.toml"
fi

# Each point dies the first time it's reached (NAME@N: the N-th time).
# admit.commit's first batch is the worker's Reserved; @3 is a later one
# (Bound, Registered), WH-FLEET §6's lost acknowledgment proper.
points=(accept.commit dispatch.planned dispatch.commit dispatch.committed reserve.journal launch.intent launch.created wrapper.registered
  activate.issued activate.consumed exec.admitting exec.admitted tracker.release tracker.released admit.commit admit.commit@3)
[ $# -eq 0 ] || points=("$@")

# The release build has none; the faults build has each.
for p in "${points[@]%@*}" "a fault point aborts the hub here" "WH_TEST_PUBLISHER_GH"; do
  if grep -q -a -F -- "$p" "$plain"; then echo "FAIL: the release build carries the fault point $p" >&2; exit 1; fi
  grep -q -a -F -- "$p" "$faults" || { echo "FAIL: the faults build has no $p" >&2; exit 1; }
done
echo "ok: the release build has no fault point; the faults build has all ${#points[@]}"

# ---- one row ---------------------------------------------------------------------

# Each check says what it found when it fails.
check() { # what command...
  local what=$1
  shift
  "$@" || { echo "FAIL: $what" >&2; return 1; }
}
eq() { [ "$1" = "$2" ] || { echo "  found $1, wanted $2" >&2; return 1; }; }

# The run, as the owner API shows it: its status and its attempt's phase.
run_is() { # dir status [phase]
  runs "$1" | jq -e --arg s "$2" --arg p "${3:-}" 'length == 1 and .[0].status == $s and ($p == "" or (.[0].attempts[-1].phase == $p))' >/dev/null
}

# What the table's right-hand column says of every row once the agent runs
# again: one run, running, on one pane fake-rex made once, with one claim and
# one activation, nothing ended, its stand-in agent running in its pane; and
# its request ID replays to the same run, making nothing. `attempts` is 2
# for M1's reading of the `reserve.journal` and `admit.commit` rows (M1-F,
# lead): the new boot declines the reservation (A3 `new_boot`), and the run
# is placed again on attempt 2, with nothing on the record.
recovered_running() { # dir request-id cwd [attempts]
  local d=$1 attempts=${4:-1} run docket expect_creates=1 expect_acts=1
  until_s "running" 90 run_is "$d" running running || { echo "FAIL: the run is running again after the restart: $(runs "$d")" >&2; return 1; }
  run=$(runs "$d" | jq -r '.[0].run')
  docket=$(runs "$d" | jq -r '.[0].docket')
  if [ "$attempts" = 1_or_2 ]; then
    # r5-S-C: launch.created may recover on attempt 1 (1 pane, 1 activation),
    # or if Activate was journaled before the kill and unconsumed, boot
    # recovery fences attempt 1 ActivationExpired (closing pane 1 with proof)
    # and R4 places attempt 2 (2 creates, 1 live pane, 2 activations issued,
    # 1 activation consumed).
    local summary
    summary=$(db "$d" "SELECT group_concat(n || ':' || phase || ':' || COALESCE(outcome, '') || ':' || COALESCE(end_reason, ''), ' ') FROM (SELECT * FROM exec_attempts ORDER BY n)")
    case "$summary" in
      "1:running::") ;;
      "1:ended:not_started:activation_expired 2:running::")
        expect_creates=2
        expect_acts=2
        check "requeues is 1 after activation_expired" eq "$(db "$d" "SELECT requeues FROM exec_runs WHERE run_id = '$run'")" 1 || return 1
        ;;
      *)
        echo "FAIL: launch.created expected attempt 1 running or activation_expired -> attempt 2 running; found $summary" >&2
        return 1
        ;;
    esac
  elif [ "$attempts" = 2 ]; then
    check "attempt 1 ended not_started (new_boot); attempt 2 runs" eq "$(db "$d" "SELECT group_concat(n || ':' || phase || ':' || COALESCE(outcome, '') || ':' || COALESCE(end_reason, ''), ' ') FROM (SELECT * FROM exec_attempts ORDER BY n)")" "1:ended:not_started:new_boot 2:running::" || return 1
  else
    check "one attempt" eq "$(db "$d" "SELECT count(*) FROM exec_attempts WHERE run_id = '$run'")" 1 || return 1
  fi
  check "expected pane creates ($expect_creates)" eq "$(creates "$d")" "$expect_creates" || return 1
  check "one claim on $docket" eq "$(count_kind "$d" "$docket" claim)" 1 || return 1
  check "no release on $docket" eq "$(count_kind "$d" "$docket" release)" 0 || return 1
  check "one run requested on $docket" eq "$(count_run "$d" "$docket" requested)" 1 || return 1
  check "no run ended on $docket" eq "$(count_run "$d" "$docket" ended)" 0 || return 1
  check "expected activations issued ($expect_acts)" eq "$(db "$d" "SELECT count(*) FROM exec_activations WHERE run_id = '$run'")" "$expect_acts" || return 1
  check "one activation consumed in the worker's journal" eq "$(jdb "$d" "SELECT count(*) FROM wj_activations WHERE consumed_at IS NOT NULL")" 1 || return 1
  check "the stand-in agent runs in its pane: $(panes "$d")" until_s "claude" 30 sh -c "jq -e '[.sessions[].windows[].blocks[] | select(.process == \"claude\")] | length == 1' '$d/rex.json'" || return 1
  check "one pane total in Rex (no stray pane): $(panes "$d")" eq "$(jq '[.sessions[].windows[].blocks[]] | length' "$d/rex.json")" 1 || return 1
  local replay
  replay=$(start_req "$d" "$2" "$3" "T05")
  check "the request replays to the same run ($(cat "$d/status") $replay)" eq "$(cat "$d/status") $(jq -r .run <<<"$replay")" "200 $run" || return 1
  check "the binding has its pane" eq "$(db "$d" "SELECT count(*) FROM exec_bindings WHERE run_id = '$run' AND state = 'live' AND session IS NOT NULL AND block IS NOT NULL")" 1 || return 1
  check "the replay made nothing" eq "$(creates "$d")" "$expect_creates" || return 1
  echo "  recovered: $(runs "$d" | jq -c '.[0] | {alias, status, attempt: .current, phase: .attempts[-1].phase}'), $expect_creates pane(s) made (1 live), 1 claim, $expect_acts activation(s) issued, no run ended; the replay names $run"
}

# M1's reading (one process, M1-F, lead) of the rows whose reservation the
# new boot declines, plus launch.created (r5-S-C: attempt 1 running, or
# activation_expired then attempt 2 running).
attempts_of() {
  case ${1%@*} in
    reserve.journal | admit.commit) [ "$1" = admit.commit@3 ] && echo 1 || echo 2 ;;
    launch.created) echo 1_or_2 ;;
    *) echo 1 ;;
  esac
}

# Kill the hub at `point` during a start, then start it again.
row() { # point index
  local p=${1%@*} d=$t/$1 nth=1
  [ "$1" = "$p" ] || nth=${1#*@}
  hub_setup "$d" $((port0 + $2))
  local cwd=$d/home/code/api rid at_kill
  rid=$(new_rid)
  check "the faults build started" hub_serve "$d" "$faults" WH_FAULT="$1" || return 1
  check "the worker's link registered" hub_linked "$d" || return 1
  case $p in
    tracker.*)
      # The agent starts; then its program exits, its pane closes, and the
      # tracker releases it after its grace: there the hub dies.
      start_req "$d" "$rid" "$cwd" "T05" >/dev/null
      check "the start answered 200: $(cat "$d/status") $(cat "$d/start.body")" eq "$(cat "$d/status")" 200 || return 1
      check "the run is running" until_s "running" 30 run_is "$d" running running || return 1
      check "the stand-in runs" until_s "claude" 30 sh -c "jq -e '[.sessions[].windows[].blocks[] | select(.process == \"claude\")] | length == 1' '$d/rex.json'" || return 1
      local apid ps_line comm args
      apid=$(jq '[.sessions[].windows[].blocks[].pid] | first' "$d/rex.json")
      ps_line=$(ps -ww -o ucomm=,args= -p "$apid" 2>/dev/null || true)
      read -r comm args <<<"$ps_line"
      case "${comm##*/}:$args" in
        claude:*"$d/"* | sleep:*"$d/"*) kill -9 "$apid" 2>/dev/null || true ;;
      esac
      ;;
    *) (start_req "$d" "$rid" "$cwd" "T05" >/dev/null) & ;;
  esac
  check "the hub died at $p: $(tail -5 "$d/hub.log")" hub_ended "$d" 60 || return 1
  check "it aborted (134)" eq "$(cat "$d/exit")" 134 || return 1
  check "it says where" grep -q "fault: $p (time $nth)" "$d/hub.log" || return 1
  at_kill=$(creates "$d")
  wait 2>/dev/null || true
  local run docket
  run=$(db "$d" "SELECT run_id FROM exec_runs" | head -1)
  docket=$(db "$d" "SELECT docket FROM exec_runs" | head -1)
  # What the point left, before the restart.
  case $p in
    accept.commit)
      check "the run is kept" sh -c "[ -n '$run' ]" || return 1
      check "nothing placed" eq "$(db "$d" "SELECT count(*) FROM exec_attempts")" 0 || return 1
      check "no runtime call yet" eq "$at_kill" 0 || return 1
      ;;
    dispatch.planned)
      check "nothing placed yet" eq "$(db "$d" "SELECT count(*) FROM exec_attempts")" 0 || return 1
      check "nothing in outbox yet" eq "$(db "$d" "SELECT count(*) FROM exec_outbox")" 0 || return 1
      check "nothing reserved" eq "$(jdb "$d" "SELECT count(*) FROM wj_reservations")" 0 || return 1
      check "no runtime call yet" eq "$at_kill" 0 || return 1
      ;;
    dispatch.commit | dispatch.committed)
      check "the Offer waits in the outbox" eq "$(db "$d" "SELECT count(*) FROM exec_outbox WHERE state = 'pending' AND json_extract(body, '$.body.type') = 'offer'")" 1 || return 1
      check "nothing reserved" eq "$(jdb "$d" "SELECT count(*) FROM wj_reservations")" 0 || return 1
      check "no runtime call yet" eq "$at_kill" 0 || return 1
      ;;
    reserve.journal)
      check "the reservation is held" eq "$(jdb "$d" "SELECT count(*) FROM wj_reservations WHERE state = 'held'")" 1 || return 1
      check "Reserved not admitted yet" eq "$(db "$d" "SELECT count(*) FROM exec_events WHERE bytes LIKE '%\"type\":\"reserved\"%'")" 0 || return 1
      ;;
    launch.intent)
      check "the launch's intent is journaled" eq "$(jdb "$d" "SELECT count(*) FROM wj_launches WHERE create_state = 'pending'")" 1 || return 1
      check "Rex wasn't asked" eq "$at_kill" 0 || return 1
      ;;
    launch.created)
      # Its wrapper may have registered before Rex's reply came: then the
      # registration is what proved the pane.
      check "Rex made the pane" eq "$at_kill" 1 || return 1
      ;;
    wrapper.registered)
      check "the registration is journaled" eq "$(jdb "$d" "SELECT count(*) FROM wj_launches WHERE registered_pid IS NOT NULL")" 1 || return 1
      ;;
    activate.issued)
      check "the Activate is committed" eq "$(db "$d" "SELECT count(*) FROM exec_activations")" 1 || return 1
      check "the worker wasn't told" eq "$(jdb "$d" "SELECT count(*) FROM wj_activations")" 0 || return 1
      ;;
    activate.consumed)
      check "the activation is consumed" eq "$(jdb "$d" "SELECT count(*) FROM wj_activations WHERE consumed_at IS NOT NULL")" 1 || return 1
      check "nothing ran yet" eq "$(jdb "$d" "SELECT count(*) FROM wj_activations WHERE exec IS NOT NULL")" 0 || return 1
      ;;
    exec.admitting)
      check "the journal says admitting" eq "$(jdb "$d" "SELECT exec FROM wj_activations")" admitting || return 1
      check "A11 not committed" eq "$(db "$d" "SELECT phase FROM exec_attempts")" starting || return 1
      ;;
    exec.admitted)
      check "A11 committed" eq "$(db "$d" "SELECT phase FROM exec_attempts")" running || return 1
      check "the journal still says admitting" eq "$(jdb "$d" "SELECT exec FROM wj_activations")" admitting || return 1
      ;;
    tracker.release)
      check "nothing was written" eq "$(db "$d" "SELECT phase FROM exec_attempts")" running || return 1
      ;;
    tracker.released)
      check "the release committed" eq "$(db "$d" "SELECT phase FROM exec_attempts")" ended || return 1
      check "its Settle waits in the outbox" eq "$(db "$d" "SELECT count(*) FROM exec_outbox WHERE state = 'pending' AND json_extract(body, '$.body.type') = 'settle'")" 1 || return 1
      ;;
    admit.commit)
      check "the worker's events are admitted" sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' 'SELECT count(*) FROM exec_events')\" -ge 1 ]" || return 1
      check "the worker hasn't heard the ack" sh -c "[ \"\$(sqlite3 '$d/state/worker/journal.db' 'SELECT count(*) FROM wj_events WHERE acked = 0')\" -ge 1 ]" || return 1
      ;;
  esac
  echo "  at the kill: $(db "$d" "SELECT 'attempt ' || COALESCE(MAX(phase), 'none') FROM exec_attempts"), $at_kill pane(s) made"
  # Started again: the plain build, unarmed.
  check "the hub started again" hub_serve "$d" "$plain" || return 1
  case $p in
    tracker.*)
      check "the run ended once: $(runs "$d")" until_s "ended" 60 run_is "$d" ended ended || return 1
      check "one release on $docket" eq "$(count_kind "$d" "$docket" release)" 1 || return 1
      check "one run ended on $docket" eq "$(count_run "$d" "$docket" ended)" 1 || return 1
      check "one claim on $docket" eq "$(count_kind "$d" "$docket" claim)" 1 || return 1
      check "ended exited: $(runs "$d" | jq -c '.[0].attempts[-1]')" sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' 'SELECT outcome FROM exec_attempts')\" = exited ]" || return 1
      check "its Settle went to the worker: $(db "$d" "SELECT state, body FROM exec_outbox WHERE body LIKE '%settle%'")" until_s "settle" 30 sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' \"SELECT count(*) FROM exec_outbox WHERE state = 'acked' AND json_extract(body, '\$.body.type') = 'settle'\")\" = 1 ]" || return 1
      check "one pane made" eq "$(creates "$d")" 1 || return 1
      echo "  recovered: ended exited once: 1 release, 1 run ended, 1 claim, its Settle acked"
      ;;
    *)
      recovered_running "$d" "$rid" "$cwd" "$(attempts_of "$1")" || return 1
      ;;
  esac
  case $p in
    launch.intent)
      # §8.6 row 2: spawn 1 never made, then a new spawn, made once.
      check "spawn 1 not created, spawn 2 created" eq "$(jdb "$d" "SELECT group_concat(spawn || ':' || create_state, ' ') FROM (SELECT * FROM wj_launches ORDER BY spawn)")" "1:not_created 2:created" || return 1
      ;;
    launch.created)
      check "launch count matches attempts" eq "$(jdb "$d" "SELECT count(*) FROM wj_launches")" "$(db "$d" "SELECT count(*) FROM exec_attempts")" || return 1
      ;;
  esac
}

# ---- every row, a few at a time --------------------------------------------------

echo "t05: ${#points[@]} kill point(s), $jobs at a time; scratch in $t"
pids=()
names=()
i=0
for p in "${points[@]}"; do
  while [ "$(jobs -rp | wc -l | tr -d ' ')" -ge "$jobs" ]; do sleep 0.2; done
  (row "$p" "$i" >"$t/$p.log" 2>&1; rc=$?; hub_cleanup "$t/$p"; exit $rc) &
  pids+=("$!")
  names+=("$p")
  i=$((i + 1))
done
failed=0
for k in "${!pids[@]}"; do
  if wait "${pids[$k]}"; then
    printf '  ok   %s\n' "${names[$k]}"
    sed 's/^/       /' "$t/${names[$k]}.log" | grep -E "at the kill|recovered" || true
  else
    failed=$((failed + 1))
    printf '  FAIL %s\n' "${names[$k]}"
    sed 's/^/       /' "$t/${names[$k]}.log" >&2
    printf '       its hub log, the end:\n' >&2
    tail -25 "$t/${names[$k]}/hub.log" 2>/dev/null | sed 's/^/       /' >&2 || true
  fi
done
if [ "$failed" -gt 0 ]; then
  echo "t05: $failed of ${#points[@]} kill point(s) failed" >&2
  exit 1
fi
echo "t05: all ${#points[@]} kill points passed"
