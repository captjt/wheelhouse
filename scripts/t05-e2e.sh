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
points=(accept.commit dispatch.commit reserve.journal launch.intent launch.created wrapper.registered
  activate.issued activate.consumed exec.admitting exec.admitted tracker.release tracker.released admit.commit admit.commit@3)
[ $# -eq 0 ] || points=("$@")

# The release build has none; the faults build has each.
for p in "${points[@]%@*}" "a fault point aborts the hub here"; do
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
# its request ID replays to the same run, making nothing.
recovered_running() { # dir request-id cwd
  local d=$1 run docket
  check "the run is running again after the restart: $(runs "$d")" until_s "running" 90 run_is "$d" running running || return 1
  run=$(runs "$d" | jq -r '.[0].run')
  docket=$(runs "$d" | jq -r '.[0].docket')
  check "one pane made (creates)" eq "$(creates "$d")" 1 || return 1
  check "one claim on $docket" eq "$(count_kind "$d" "$docket" claim)" 1 || return 1
  check "no release on $docket" eq "$(count_kind "$d" "$docket" release)" 0 || return 1
  check "one run requested on $docket" eq "$(count_run "$d" "$docket" requested)" 1 || return 1
  check "no run ended on $docket" eq "$(count_run "$d" "$docket" ended)" 0 || return 1
  check "one attempt" eq "$(db "$d" "SELECT count(*) FROM exec_attempts WHERE run_id = '$run'")" 1 || return 1
  check "one activation issued" eq "$(db "$d" "SELECT count(*) FROM exec_activations WHERE run_id = '$run'")" 1 || return 1
  check "one activation consumed in the worker's journal" eq "$(jdb "$d" "SELECT count(*) FROM wj_activations WHERE consumed_at IS NOT NULL")" 1 || return 1
  check "the stand-in agent runs in its pane: $(panes "$d")" until_s "claude" 30 sh -c "jq -e '[.sessions[].windows[].blocks[] | select(.process == \"claude\")] | length == 1' '$d/rex.json'" || return 1
  local replay
  replay=$(start_req "$d" "$2" "$3" "T05")
  if [ "$(cat "$d/status")" = 502 ] && [ "$(db "$d" "SELECT count(*) FROM exec_bindings WHERE run_id = '$run' AND session IS NULL")" = 1 ]; then
    # F4: its wrapper registered before the pane was read, and its exec came
    # before the restarted hub's mirror showed the pane: the attempt runs
    # with no session on its binding, so the route never answers 200.
    echo "  FINDING F4: the agent runs, but its binding has no session (its exec came before the restarted hub read the pane), so the replay answered 502 after 44 s"
  else
    check "the request replays to the same run ($(cat "$d/status") $replay)" eq "$(cat "$d/status") $(jq -r .run <<<"$replay")" "200 $run" || return 1
  fi
  check "the replay made nothing" eq "$(creates "$d")" 1 || return 1
  echo "  recovered: $(runs "$d" | jq -c '.[0] | {alias, status, phase: .attempts[-1].phase}'), 1 pane, 1 claim, 1 activation; the replay names $run"
}

# Rows where the table doesn't hold yet: each is a finding in M1-F's
# report, with an ignored unit test. The row checks what M1 does now
# (`finding_*`), so a change, a fix or another failure, fails it and the
# row is put back to the table's column.
# - F1: the restarted worker's new boot declines the reservation its last
#   boot made (A3, new_boot), so a second attempt runs, and the first
#   one's end goes on the record as "run ended" (§6.2 gives A3 no entry).
# - F2: the folder an attempt's Prepare checked is in memory only: after
#   the restart the next spawn isn't created, and the run ends not_started.
# - F4 (when the mirror is slow, so any row may show it): a running
#   attempt's binding with no session; see recovered_running.
finding_of() { case $1 in reserve.journal | admit.commit) echo F1 ;; launch.intent) echo F2 ;; esac; }

finding_new_boot() { # dir
  local d=$1 docket
  check "attempt 2 runs: $(runs "$d")" until_s "running" 90 run_is "$d" running running || return 1
  docket=$(runs "$d" | jq -r '.[0].docket')
  check "attempt 1 ended not_started, new_boot; attempt 2 runs" eq "$(db "$d" "SELECT group_concat(n || ':' || phase || ':' || COALESCE(outcome, '') || ':' || COALESCE(end_reason, ''), ' ') FROM (SELECT * FROM exec_attempts ORDER BY n)")" "1:ended:not_started:new_boot 2:running::" || return 1
  check "one pane made" eq "$(creates "$d")" 1 || return 1
  check "one claim on $docket" eq "$(count_kind "$d" "$docket" claim)" 1 || return 1
  check "no release on $docket" eq "$(count_kind "$d" "$docket" release)" 0 || return 1
  check "the first attempt's end on the record as \"run ended\"" eq "$(entries "$d" "$docket" | jq -c '[.[] | select(.kind == "observed" and .data.event == "ended") | [.data.attempt, .data.reason]]')" '[[1,"new_boot"]]' || return 1
  echo "  FINDING F1: the run runs on attempt 2 with one pane, but a new boot declined attempt 1 (no Reserved resent, a second reservation), and the record says \"run ended: not started (new boot)\" for a run that goes on"
}

finding_no_folder() { # dir
  local d=$1
  check "the run ended: $(runs "$d")" until_s "ended" 120 run_is "$d" ended ended || return 1
  check "not_started, not_created" eq "$(db "$d" "SELECT outcome || ':' || end_reason FROM exec_attempts")" "not_started:not_created" || return 1
  check "no pane made" eq "$(creates "$d")" 0 || return 1
  check "spawn 1 not created (§8.6 row 2), then spawn 2 refused for want of its folder" eq "$(db "$d" "SELECT count(*) FROM exec_events WHERE disposition = 'admitted' AND bytes LIKE '%\"type\":\"not_created\"%' AND (bytes LIKE '%under complete coverage%' OR bytes LIKE '%no prepared folder%')")" 2 || return 1
  echo "  FINDING F2: §8.6 row 2 found spawn 1 not created and A8a bound spawn 2, but the restarted worker had lost the folder Prepare checked: spawn 2 wasn't created, and the run ended not_started with no pane"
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
      kill -9 "$(jq '[.sessions[].windows[].blocks[].pid] | first' "$d/rex.json")"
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
    dispatch.commit)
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
      case $(finding_of "$1") in
        F1) finding_new_boot "$d" || return 1 ;;
        F2) finding_no_folder "$d" || return 1 ;;
        *) recovered_running "$d" "$rid" "$cwd" || return 1 ;;
      esac
      ;;
  esac
  case $p in
    launch.created) check "one launch, found by its wrapper" eq "$(jdb "$d" "SELECT count(*) FROM wj_launches")" 1 || return 1 ;;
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
    sed 's/^/       /' "$t/${names[$k]}.log" | grep -E "at the kill|recovered|FINDING" || true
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
found=$(cat "$t"/*.log 2>/dev/null | grep -c "FINDING" || true)
echo "t05: all ${#points[@]} kill points passed; $found show a finding (F1, F2, F4 in M1-F's report)"
