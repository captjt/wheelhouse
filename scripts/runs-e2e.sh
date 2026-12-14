#!/usr/bin/env bash
# Fleet v2's runs, end to end (docs/fleet-v2.md §14.2, M1-F): a scratch hub
# on stand-ins (scripts/runs-lib.sh), driven through its owner API and the
# `wh` CLI. Each step names what it proves.
#
# - `wh start` through the dispatcher and the real wrapper to one claim;
#   `wh run ls` and `show`; the timeline's run lines.
# - `wh run cancel`, keeping the pane and closing it (T12 in Rex).
# - A create whose reply was lost, settled by the wrapper's registration.
# - A stall (a second hub, its create's outcome never learned): quarantined
#   by the sweep and shown in `wh attention`; `wh run mark-lost`, then
#   `wh run retry`, which runs.
# - T04 (last, on a hub of its own): 100 identical submits at once make one
#   run; 100 different submits on 100 dockets make one run each, with no row
#   lost or doubled.
# The pen refused while a run starts is the fleet suite's (p6, two Macs),
# and a share ending its runs is the team suite's.
#
#   scripts/runs-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/runs-e2e.sh    # keep the scratch folder to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
port=${PORT:-7770}
t=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/wh-runs.XXXXXX")" && pwd -P)
# shellcheck source=scripts/runs-lib.sh
. "$here/runs-lib.sh"
d=$t/hub

cleanup() {
  [ -f "$d/pid" ] && hub_cleanup "$d"
  # fake-rex's monitors may still be writing as they end: a second go.
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else sleep 1; rm -rf "$t" 2>/dev/null || { sleep 2; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  [ -f "$d/hub.log" ] && { printf '\nhub log:\n' >&2; tail -30 "$d/hub.log" >&2; }
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

hub_setup "$d" "$port"
hub_serve "$d" "$wh" || fail "the hub didn't start: $(tail -5 "$d/hub.log")"
hub_linked "$d" || fail "the worker's link didn't register"

# ---- the stall, on a hub of its own: it takes a few minutes --------------------------

# Its create's reply is lost, nothing runs in its pane, and Rex is read
# only in part, so nothing can settle it: Unknown, then, past the shortest
# stall Settings allow (60 s), one reconciliation that finds only doubt,
# then quarantine at the next sweep (they're a minute apart).
b=$t/stall
hub_setup "$b" $((port + 1))
echo '{"execution": {"unknown_stall": 60}}' >"$b/settings.json"
world "$b" '.exec_argv = false | .play_wrapper = false | .open_reply = "lost" | .fail_view = true'
hub_serve "$b" "$wh" || fail "the stall's hub didn't start: $(tail -5 "$b/hub.log")"
hub_linked "$b" || fail "the stall's worker didn't register"
as_hub "$b" "$wh" run start -C "$b/home/code/api" "Stall me" >"$t/stall-start" 2>&1 || fail "wh run start: $(cat "$t/stall-start")"
STALL=$(awk '{print $1; exit}' "$t/stall-start")
stall_cleanup() { [ -f "$b/pid" ] && hub_cleanup "$b"; }
trap 'stall_cleanup; [ -f "$t/t04/pid" ] && hub_cleanup "$t/t04"; cleanup' EXIT

# A run request (§3.2) for a folder on this Mac, on a docket or a new one.
run_request() { # request-id [docket]
  jq -nc --arg r "$1" --arg dk "${2:-}" --arg path "$d/home/code/api" '{v: 1, request_id: $r, spec: {v: 1,
    target: (if $dk == "" then {kind: "new_docket"} else {kind: "docket", docket: $dk} end),
    role: {kind: "agent"}, agent: {app: "claude-code"}, prompt: {text: "T04"},
    workspace: {kind: "folder", path: $path}, placement: {mode: "auto"}}}'
}
# Submit it, keeping the status, the headers and the body under $2.
submit() { # body out
  curl -sS -m 60 -o "$2.body" -D "$2.headers" -w '%{http_code}\n' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -X POST -d "$1" "$(hub_base "$d")/api/v1/runs" >"$2.status" 2>"$2.err" || true
}

# ---- wh start through the dispatcher, the wrapper and the stand-in ----------------------

# Each run's alias, from `wh run ls --all`, by its docket.
alias_on() { as_hub "$d" "$wh" run ls --all 2>/dev/null | awk -v d="$1" '!f && $1 ~ "^"d"/r" {print $1; f = 1}'; }
run_row() { db "$d" "SELECT r.origin || ' ' || r.status || ' ' || COALESCE(r.outcome, '-') || ' ' || a.kind || ' ' || a.phase FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id AND a.n = r.current_n WHERE r.docket = '$1'"; }
claude_in() { jq -e --arg b "$1" '[.sessions[].windows[].blocks[] | select(.block_id == $b and .process == "claude")] | length == 1' "$d/rex.json" >/dev/null; }
block_of() { db "$d" "SELECT b.block FROM exec_bindings b JOIN exec_runs r ON r.run_id = b.run_id WHERE r.docket = '$1' ORDER BY b.created_at DESC LIMIT 1"; }

step "wh start goes through the dispatcher and the real wrapper to one claim"
# The feed's hint (§21.4) on /api/events, for the check after this start.
curl -sN -H 'accept: text/event-stream' "$(hub_base "$d")/api/events" >"$t/events1" 2>/dev/null &
sse=$!
sleep 0.5
c0=$(creates "$d")
as_hub "$d" "$wh" start -C "$d/home/code/api" "Fix the login bug" >"$t/start1" 2>&1 || fail "wh start: $(cat "$t/start1")"
D1=$(db "$d" "SELECT docket FROM exec_runs ORDER BY created_at DESC LIMIT 1")
until_s "$D1's run runs" 30 sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' \"SELECT a.phase FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id AND a.n = r.current_n WHERE r.docket = '$D1'\")\" = running ]" || fail "$D1: $(run_row "$D1")"
[ "$(run_row "$D1")" = "start running - embedded running" ] || fail "$D1's run: $(run_row "$D1")"
B1=$(block_of "$D1")
until_s "the stand-in runs in $B1" 30 claude_in "$B1" || fail "no stand-in in $B1: $(panes "$d")"
[ "$(creates "$d")" = $((c0 + 1)) ] || fail "panes made: $(($(creates "$d") - c0))"
[ "$(count_kind "$d" "$D1" claim)" = 1 ] || fail "claims on $D1: $(count_kind "$d" "$D1" claim)"
[ "$(jdb "$d" "SELECT count(*) FROM wj_activations a JOIN wj_launches l ON l.binding_id = a.binding_id WHERE l.block = '$B1' AND a.exec = 'started'")" = 1 ] || fail "the wrapper's exec isn't started in the journal"
R1=$(alias_on "$D1")
[ -n "$R1" ] || fail "wh run ls --all doesn't list $D1's run: $(as_hub "$d" "$wh" run ls --all 2>&1)"
# Into a file, then read: grep -q leaving early would fail the pipe (pipefail).
as_hub "$d" "$wh" run ls >"$t/ls1" 2>&1 || fail "wh run ls: $(cat "$t/ls1")"
grep -q "^$R1 .*running" "$t/ls1" || fail "wh run ls: $(cat "$t/ls1")"
as_hub "$d" "$wh" run show "$R1" >"$t/show1" 2>&1 || fail "wh run show: $(cat "$t/show1")"
grep -q "^$R1  running" "$t/show1" && grep -q "$R1.1  running on this-mac" "$t/show1" || fail "wh run show $R1: $(cat "$t/show1")"
ok "$R1 runs on its embedded attempt in $B1, the stand-in exec'd by the real wrapper; one pane, one claim; listed and shown running"

step "the change feed's hint reaches /api/events"
until_s "a changes hint" 10 grep -q '"changes"' "$t/events1" || fail "no changes hint on /api/events: $(head -c 600 "$t/events1")"
kill "$sse" 2>/dev/null || true
seq=$(python3 -c 'import json, sys
seqs = [json.loads(l[5:]).get("seq", 0) for l in open(sys.argv[1]) if l.startswith("data:") and "\"changes\"" in l]
print(max(seqs, default=0))' "$t/events1")
[ "${seq:-0}" -gt 0 ] || fail "the hint carries no seq: $(grep changes "$t/events1" | head -2)"
ok "a {type: changes, seq: $seq} hint followed the start's commits"

# A close, until the run ends: its pane gone from Rex, the run ended
# canceled once, with one claim and one release.
close_cancel() { # run docket block
  as_hub "$d" "$wh" run cancel "$1" >"$t/cancel-$2" 2>&1 || fail "wh run cancel: $(cat "$t/cancel-$2")"
  until_s "$3 closes" 30 sh -c "! jq -e --arg b '$3' '[.sessions[].windows[].blocks[] | select(.block_id == \$b)] | length > 0' '$d/rex.json'" || fail "$3 is still open: $(panes "$d")"
  until_s "$1 ends" 30 sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' \"SELECT status FROM exec_runs WHERE docket = '$2'\")\" = ended ]" || fail "$1: $(run_row "$2")"
  [ "$(run_row "$2")" = "start ended canceled embedded ended" ] || fail "$1: $(run_row "$2")"
  [ "$(count_run "$d" "$2" ended)" = 1 ] && [ "$(count_kind "$d" "$2" claim)" = 1 ] && [ "$(count_kind "$d" "$2" release)" = 1 ] ||
    fail "$2: run ended $(count_run "$d" "$2" ended), claims $(count_kind "$d" "$2" claim), releases $(count_kind "$d" "$2" release)"
}

step "wh run cancel: the pane closes, and the run ends canceled once"
close_cancel "$R1" "$D1" "$B1"
ok "$R1 stopped, its pane closed by the worker, and the tracker ended it canceled: one claim, one release, one run ended"

step "wh run cancel --keep-pane: the run ends canceled at once, and its agent keeps its pane"
as_hub "$d" "$wh" start -C "$d/home/code/web" "Tidy the styles" >"$t/start2" 2>&1 || fail "wh start: $(cat "$t/start2")"
D2=$(db "$d" "SELECT docket FROM exec_runs ORDER BY created_at DESC LIMIT 1")
B2=$(block_of "$D2")
until_s "the stand-in runs in $B2" 30 claude_in "$B2" || fail "no stand-in in $B2: $(panes "$d")"
R2=$(alias_on "$D2")
as_hub "$d" "$wh" run cancel "$R2" --keep-pane >"$t/cancel2" 2>&1 || fail "wh run cancel --keep-pane: $(cat "$t/cancel2")"
[ "$(run_row "$D2")" = "start ended canceled embedded ended" ] || fail "$R2: $(run_row "$D2")"
sleep 1
claude_in "$B2" || fail "$B2 closed, or its agent gone, though the pane was kept: $(panes "$d")"
[ "$(count_kind "$d" "$D2" release)" = 1 ] && [ "$(count_run "$d" "$D2" ended)" = 1 ] || fail "$D2: releases $(count_kind "$d" "$D2" release), run ended $(count_run "$d" "$D2" ended)"
ok "$R2 ended canceled in its own commit; $B2 still runs its agent; one release, one run ended"

# R3-4: a close-cancel right after a keep-pane cancel (before the mirror has
# seen the new pane) still ends its run once its absence passes the grace.
step "a close-cancel right after a keep-pane cancel ends its run (R3-4)"
as_hub "$d" "$wh" start -C "$d/home/code/api" "After the keep" >"$t/start-r34" 2>&1 || fail "wh start: $(cat "$t/start-r34")"
D4=$(db "$d" "SELECT docket FROM exec_runs ORDER BY created_at DESC LIMIT 1")
B4=$(block_of "$D4")
until_s "the stand-in runs in $B4" 30 claude_in "$B4" || fail "no stand-in in $B4: $(panes "$d")"
close_cancel "$(alias_on "$D4")" "$D4" "$B4"
ok "close-cancel right after keep-pane cancel ended its run once"

step "the timeline says each run's milestones"
as_hub "$d" "$wh" show "$D2" >"$t/show-d2" 2>&1 || fail "wh show $D2: $(cat "$t/show-d2")"
for line in "Run $R2 requested" "Run $R2 cancel requested, by you" "Run $R2 ended: canceled"; do
  grep -qF "$line" "$t/show-d2" || fail "wh show $D2 doesn't say \"$line\": $(cat "$t/show-d2")"
done
ok "$D2's record shows: Run $R2 requested; cancel requested, by you; ended: canceled"

step "a create whose reply was lost is settled by the wrapper's registration"
world "$d" '.drop_create_reply = true'
c0=$(creates "$d")
as_hub "$d" "$wh" start -C "$d/home/code/api" "Lost reply" >"$t/start3" 2>&1 || true
world "$d" 'del(.drop_create_reply)'
D3=$(db "$d" "SELECT docket FROM exec_runs ORDER BY created_at DESC LIMIT 1")
until_s "$D3's run runs" 30 sh -c "[ \"\$(sqlite3 '$d/state/wheelhouse.db' \"SELECT a.phase FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id AND a.n = r.current_n WHERE r.docket = '$D3'\")\" = running ]" || fail "$D3: $(run_row "$D3") ($(cat "$t/start3"))"
B3=$(block_of "$D3")
until_s "the stand-in runs in $B3" 30 claude_in "$B3" || fail "no stand-in in $B3: $(panes "$d")"
[ "$(creates "$d")" = $((c0 + 1)) ] || fail "panes made: $(($(creates "$d") - c0)), not one"
[ "$(count_kind "$d" "$D3" claim)" = 1 ] || fail "claims on $D3: $(count_kind "$d" "$D3" claim)"
[ "$(jdb "$d" "SELECT count(*) FROM wj_launches l JOIN wj_activations a ON a.binding_id = l.binding_id WHERE l.block = '$B3'")" = 1 ] || fail "$B3's launch isn't the registered one"
ok "Rex made $B3 and lost its reply; its wrapper's registration identified it: running, one pane, one claim"

# ---- the stall, on its own hub ----------------------------------------------------------

step "a stall is quarantined by the sweep and shown in wh attention"
sdb() { sqlite3 "$b/state/wheelhouse.db" "$1"; }
until_s "$STALL is quarantined" 240 sh -c "[ \"\$(sqlite3 '$b/state/wheelhouse.db' 'SELECT phase FROM exec_attempts WHERE n = 1')\" = quarantined ]" ||
  fail "$STALL: $(sdb "SELECT phase, reason FROM exec_attempts")"
[ "$(sdb "SELECT reason FROM exec_attempts WHERE n = 1")" = stalled ] || fail "$STALL's reason: $(sdb "SELECT reason FROM exec_attempts")"
as_hub "$b" "$wh" attention >"$t/attention" 2>&1 || true
grep -q "quarantined $STALL.1 stalled" "$t/attention" && grep -qF "wh run mark-lost $STALL" "$t/attention" || fail "wh attention: $(cat "$t/attention")"
ok "$STALL.1 quarantined (stalled); wh attention shows it with what to do"

step "wh run mark-lost ends it lost; wh run retry runs it again"
as_hub "$b" "$wh" run mark-lost "$STALL" --reason "the suite: its pane never ran" >"$t/lost" 2>&1 || fail "wh run mark-lost: $(cat "$t/lost")"
grep -q "$STALL ended: lost" "$t/lost" || fail "wh run mark-lost said: $(cat "$t/lost")"
as_hub "$b" "$wh" attention >"$t/attention2" 2>&1 || true
grep -q "Nothing needs your attention" "$t/attention2" || fail "wh attention after the mark-lost: $(cat "$t/attention2")"
# Rex answers again, and its new panes run the played wrapper.
world "$b" 'del(.open_reply) | del(.fail_view) | del(.play_wrapper)'
as_hub "$b" "$wh" run retry "$STALL" >"$t/retry" 2>&1 || fail "wh run retry: $(cat "$t/retry")"
until_s "attempt 2 runs" 60 sh -c "[ \"\$(sqlite3 '$b/state/wheelhouse.db' 'SELECT phase FROM exec_attempts WHERE n = 2')\" = running ]" ||
  fail "$STALL after the retry: $(sdb "SELECT n, phase, outcome FROM exec_attempts")"
SD=$(sdb "SELECT docket FROM exec_runs")
[ "$(sdb "SELECT group_concat(n || ':' || phase || ':' || COALESCE(outcome, '-'), ' ') FROM (SELECT * FROM exec_attempts ORDER BY n)")" = "1:ended:lost 2:running:-" ] || fail "attempts: $(sdb "SELECT n, phase, outcome FROM exec_attempts")"
[ "$(count_run "$b" "$SD" retried)" = 1 ] && [ "$(count_kind "$b" "$SD" claim)" = 1 ] || fail "$SD: retried $(count_run "$b" "$SD" retried), claims $(count_kind "$b" "$SD" claim)"
as_hub "$b" "$wh" run show "$STALL" >"$t/show-stall" 2>&1 || true
grep -q "$STALL.2  running" "$t/show-stall" || fail "wh run show: $(cat "$t/show-stall")"
ok "$STALL ended lost on your word; retried, attempt 2 runs, with one claim"

# ---- T04 ------------------------------------------------------------------------------

# T04 last, on a fresh hub of its own: its 101 runs never start, and their
# panes all close together at the register deadline (120 s), which would
# crowd the other steps' hub.
hub_cleanup "$d"
d=$t/t04
hub_setup "$d" $((port + 2))
hub_serve "$d" "$wh" || fail "T04's hub didn't start: $(tail -5 "$d/hub.log")"
hub_linked "$d" || fail "T04's worker didn't register"

step "T04: 100 identical submits at once make one run"
# The panes these runs open stay empty: nothing runs in them, and nothing
# is left running after the suite.
world "$d" '.exec_argv = false | .play_wrapper = false'
mkdir -p "$t/same" "$t/each"
rid=$(new_rid)
body=$(run_request "$rid")
# Only the submits are waited for, never the hub (a child of this shell too).
calls=()
for i in $(seq 100); do
  submit "$body" "$t/same/$i" &
  calls+=("$!")
done
wait "${calls[@]}"
statuses=$(cat "$t"/same/*.status | sort | uniq -c | tr -s ' ')
[ "$(cat "$t"/same/*.status | sort -u)" = 202 ] || fail "not every identical submit was accepted: $statuses $(cat "$t"/same/1.body)"
runs_named=$(cat "$t"/same/*.body | jq -r '.run.run' | sort -u)
[ "$(wc -l <<<"$runs_named" | tr -d ' ')" = 1 ] || fail "identical submits named more than one run: $runs_named"
first=$(grep -Lis '^x-wh-replayed' "$t"/same/*.headers | wc -l | tr -d ' ')
[ "$first" = 1 ] || fail "$first first answers, not one (the rest replays)"
[ "$(db "$d" "SELECT count(*) FROM exec_runs")" = 1 ] || fail "exec_runs: $(db "$d" "SELECT count(*) FROM exec_runs")"
[ "$(db "$d" "SELECT count(*) FROM exec_requests")" = 1 ] || fail "exec_requests: $(db "$d" "SELECT count(*) FROM exec_requests")"
[ "$(db "$d" "SELECT count(*) FROM exec_attempts")" = 1 ] || fail "exec_attempts: $(db "$d" "SELECT count(*) FROM exec_attempts")"
D0=$(db "$d" "SELECT docket FROM exec_runs")
[ "$(count_run "$d" "$D0" requested)" = 1 ] || fail "run requested on $D0: $(count_run "$d" "$D0" requested)"
[ "$(db "$d" "SELECT count(*) FROM dockets")" = 1 ] || fail "dockets made: $(db "$d" "SELECT count(*) FROM dockets")"
ok "100 accepted (202), one run ($runs_named on $D0), one first answer and 99 replays, one request, attempt and docket, one run requested"

step "T04: 100 different submits on 100 dockets make one run each, with no row lost or doubled"
for i in $(seq 100); do
  hapi "$d" /api/dockets -X POST -d "{\"title\": \"T04 $i\"}" | jq -r .docket >>"$t/dockets"
done
[ "$(sort -u "$t/dockets" | wc -l | tr -d ' ')" = 100 ] || fail "100 dockets: $(sort -u "$t/dockets" | wc -l)"
i=0
calls=()
while read -r dk; do
  i=$((i + 1))
  submit "$(run_request "$(new_rid)" "$dk")" "$t/each/$i" &
  calls+=("$!")
done <"$t/dockets"
wait "${calls[@]}"
[ "$(cat "$t"/each/*.status | sort -u)" = 202 ] || fail "not every submit was accepted: $(cat "$t"/each/*.status | sort | uniq -c | tr -s ' ') $(grep -l -v 202 "$t"/each/*.status | head -1 | sed 's/status$/body/' | xargs cat)"
[ "$(cat "$t"/each/*.body | jq -r '.run.run' | sort -u | wc -l | tr -d ' ')" = 100 ] || fail "100 runs named"
[ "$(cat "$t"/each/*.body | jq -r '.run.docket' | sort -u)" = "$(sort -u "$t/dockets")" ] || fail "the runs' dockets aren't the 100 asked for"
[ -z "$(grep -lis '^x-wh-replayed' "$t"/each/*.headers)" ] || fail "a different submit was answered as a replay"
in_list=$(sed "s/.*/'&'/" "$t/dockets" | paste -sd, -)
[ "$(db "$d" "SELECT count(*) FROM exec_runs WHERE docket IN ($in_list)")" = 100 ] || fail "exec_runs on the 100: $(db "$d" "SELECT count(*) FROM exec_runs WHERE docket IN ($in_list)")"
[ -z "$(db "$d" "SELECT docket FROM exec_runs GROUP BY docket HAVING count(*) <> 1")" ] || fail "a docket with other than one run: $(db "$d" "SELECT docket, count(*) FROM exec_runs GROUP BY docket HAVING count(*) <> 1")"
[ "$(db "$d" "SELECT count(*) FROM exec_requests")" = 101 ] || fail "exec_requests: $(db "$d" "SELECT count(*) FROM exec_requests")"
[ -z "$(db "$d" "SELECT run_id FROM exec_runs r WHERE (SELECT count(*) FROM exec_attempts a WHERE a.run_id = r.run_id) <> 1")" ] || fail "a run with other than one attempt"
offers=$(db "$d" "SELECT count(*) || ' ' || count(DISTINCT run_id) FROM exec_outbox WHERE json_extract(body, '$.body.type') = 'offer'")
[ "$offers" = "101 101" ] || fail "Offers (all, runs): $offers"
bad=""
while read -r dk; do
  n=$(count_run "$d" "$dk" requested)
  [ "$n" = 1 ] || bad="$bad $dk:$n"
done <"$t/dockets"
[ -z "$bad" ] || fail "run requested, not once each:$bad"
ok "100 accepted (202), 100 runs on the 100 dockets, one each; 101 requests, one attempt and one Offer per run, one run requested per docket"

printf '\nruns: all passed\n'
