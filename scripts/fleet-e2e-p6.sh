# Fleet phase 6, end to end: sourced by scripts/fleet-e2e-p3.sh once both
# Macs follow each other. A docket's pen: given to the studio with its
# worktree (a commit not pushed, a change not committed), written there,
# given back into the same worktree here, asked for from the studio; never
# while an agent here works it unless forced, never to a Mac that's asleep;
# and every record still verifies on both.
# shellcheck shell=bash

gitq() { git -c user.name=t -c user.email=t@t -c commit.gpgsign=false -c init.defaultBranch=main "$@"; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
add_agent() { # hub block cwd
  host_world "$1" --arg b "$2" --arg c "$3" --arg at "$(now)" '.sessions[0].windows[0].blocks += [{block_id: $b, label: "pen", cwd: $c, process: "claude",
    records: [{state: "idle", app: "claude-code", updated_at: $at}]}]'
}
# An agent starting in a folder: its SessionStart hook says where (as Claude
# Code's does), then its pane is in the stand-in Rex.
start_agent() { # hub block cwd
  jq -nc --arg s "s-pen-$1" --arg c "$3" '{session_id: $s, source: "startup", cwd: $c}' |
    as "$1" env REX_BLOCK="$2" WH_HOOK_ANY_AGENT=1 "$wh" hook --agent claude-code SessionStart >/dev/null || fail "$1's agent's SessionStart hook"
  add_agent "$1" "$2" "$3"
}
drop_agent() { host_world "$1" --arg b "$2" '.sessions[0].windows[0].blocks |= map(select(.block_id != $b))'; }
docket_of() { api "$(base "$1")/api/state" | jq -r --arg b "$2" '.agents[] | select(.block == $b) | .docket'; }
took() { db "$1" "SELECT path || ' ' || branch FROM fleet_work WHERE docket = '$2' AND way = 'took' ORDER BY rowid DESC LIMIT 1"; }
writer() { api "$(base "$1")/api/dockets/$2" | jq -r '.docket.writer + " " + (.docket.written_here | tostring)'; }
# Until a hub has taken a docket's work in N times. A take-in under way
# (git, and the fetch from the other Mac) is what it waits on, not the
# clock: its time isn't counted, up to the fetch's own 300 s. One that
# failed fails here, with its why, rather than waiting out a retry.
work_in() { # hub docket n what
  local h=$1 d=$2 n=$3 what=$4 w quiet=0 all=0
  while [ "$quiet" -lt 60 ] && [ "$all" -lt 600 ]; do
    [ "$(db "$h" "SELECT count(*) FROM fleet_work WHERE docket = '$d' AND way = 'took'")" = "$n" ] && return 0
    w=$(api "$(base "$h")/api/dockets/$d/work" 2>/dev/null || echo '{}')
    if jq -e '(.pending.tries // 0) >= 1' <<<"$w" >/dev/null 2>&1; then fail "$what: its take-in failed: $(jq -r '.pending.why' <<<"$w")"; fi
    jq -e '.pending.running == true' <<<"$w" >/dev/null 2>&1 || quiet=$((quiet + 1))
    all=$((all + 1))
    sleep 0.5
  done
  fail "$what: $(api "$(base "$h")/api/dockets/$d/work" 2>/dev/null | jq -c .pending)"
}

step "a docket's pen: refused while an agent works it here, then given to the studio with its work"
# Where git says a folder is: the scratch folder with its links resolved.
real_t=$(cd "$t" && pwd -P)
gitq init -q --bare "$t/origin.git"
gitq clone -q "$t/origin.git" "$t/mbp/api" 2>/dev/null
printf '1\n' >"$t/mbp/api/x"
gitq -C "$t/mbp/api" add x
gitq -C "$t/mbp/api" commit -q -m one
gitq -C "$t/mbp/api" push -q origin HEAD:main
gitq clone -q "$t/origin.git" "$t/studio/api" 2>/dev/null
# One repo, o/api, cloned on each Mac.
for h in mbp studio; do gitq -C "$t/$h/api" remote set-url origin https://example.invalid/o/api.git; done
start_agent mbp block:agent-pen "$t/mbp/api"
start_agent studio block:agent-pen "$t/studio/api"
until_ "mbp's agent in o/api has no docket" sh -c "curl -fsS $(base mbp)/api/state | jq -e '.agents[] | select(.block == \"block:agent-pen\") | .docket | startswith(\"D-\")'"
until_ "the studio's agent in o/api has no docket" sh -c "curl -fsS $(base studio)/api/state | jq -e '.agents[] | select(.block == \"block:agent-pen\") | .docket | startswith(\"S-\")'"
PD=$(docket_of mbp block:agent-pen)
api "$(base mbp)/api/dockets/$PD" | jq -e --arg c "$t/mbp/api" '.docket.agents | any(.cwd == $c and .on)' >/dev/null || fail "$PD's agent isn't on it in $t/mbp/api: $(api "$(base mbp)/api/dockets/$PD" | jq -c .docket.agents)"
# mbp reads its folders' repos every 30 s: now, so the pen can come back to this clone.
api "$(base mbp)/api/fleet/repos" | jq -e '.repos | tostring | contains("o/api")' >/dev/null || fail "mbp doesn't know its clone of o/api: $(api "$(base mbp)/api/fleet/repos")"
# The studio reads its folders' repos at start: o/api is one it has a clone of.
stop studio
start studio || fail "the studio didn't start again"
until_ "the studio doesn't hold $PD" sh -c "curl -fsS $(base studio)/api/dockets/$PD >/dev/null"
[ "$(writer mbp "$PD")" = "mbp true" ] || fail "$PD isn't written on mbp: $(writer mbp "$PD")"
[ "$(writer studio "$PD")" = "mbp false" ] || fail "$PD on the studio: $(writer studio "$PD")"
gitq -C "$t/mbp/api" checkout -q -b feat/pen
printf 'not pushed\n' >"$t/mbp/api/y"
gitq -C "$t/mbp/api" add y
gitq -C "$t/mbp/api" commit -q -m two
printf '1\nnot committed\n' >"$t/mbp/api/x"
status_before=$(gitq -C "$t/mbp/api" status --porcelain)
# The agent at work on it here: the pen stays, naming it.
if as mbp "$wh" pen give "$PD" >"$t/give" 2>&1; then fail "given while an agent works $PD: $(cat "$t/give")"; fi
grep -q -- "--force" "$t/give" && grep -q "on $PD here" "$t/give" || fail "the refusal doesn't name the agent: $(cat "$t/give")"
api "$(base mbp)/api/dockets/$PD" | jq -e '.docket.hand_to == "studio"' >/dev/null || fail "the page doesn't offer the studio: $(api "$(base mbp)/api/dockets/$PD" | jq -c .docket.hand_to)"
code=$(try -X POST "$(base mbp)/api/dockets/$PD/pen" -d '{"action": "give"}')
[ "$code" = 409 ] && jq -e '.agents | length == 1' "$t/body" >/dev/null || fail "the apps aren't told who's at work: $code $(cat "$t/body")"
code=$(try -X POST "$(base mbp)/api/dockets/$PD/pen" -d '{"action": "give", "block": "block:agent-pen"}')
[ "$code" = 403 ] || fail "an agent gave a pen: $code $(cat "$t/body")"
drop_agent mbp block:agent-pen
until_ "mbp's agent is still on $PD" sh -c "! curl -fsS $(base mbp)/api/dockets/$PD | jq -e '.docket.agents | any(.on)'"
as mbp "$wh" pen give "$PD" >"$t/give" 2>&1 || fail "wh pen give $PD: $(cat "$t/give")"
grep -q "pen went to studio" "$t/give" && grep -q "kept as it was: $t/mbp/api" "$t/give" || fail "wh pen give said: $(cat "$t/give")"
work_in studio "$PD" 1 "the studio didn't take $PD's work in"
read -r spath sbranch <<<"$(took studio "$PD")"
[ "$spath" = "$real_t/studio/api-$PD" ] && [ "$sbranch" = "wh/$PD" ] || fail "taken in at $spath on $sbranch"
[ "$(cat "$spath/x")" = "$(printf '1\nnot committed')" ] && [ "$(cat "$spath/y")" = "not pushed" ] || fail "the work in $spath: $(gitq -C "$spath" status --porcelain)"
[ "$(gitq -C "$t/mbp/api" status --porcelain)" = "$status_before" ] || fail "mbp's worktree changed: $(gitq -C "$t/mbp/api" status --porcelain)"
as studio "$wh" pen work "$PD" | grep -q "Taken in from mbp" || fail "wh pen work on the studio: $(as studio "$wh" pen work "$PD")"
as mbp "$wh" pen work "$PD" | grep -q "Handed off to studio" || fail "wh pen work on mbp: $(as mbp "$wh" pen work "$PD")"
ok "$PD refused while its agent worked it (named; 403 for the agent), then given; its work in $spath on $sbranch, mbp's worktree as it was"

step "written on the studio, read on mbp; given back into the worktree it left"
until_ "the studio doesn't write $PD: $(writer studio "$PD")" sh -c "[ \"\$(curl -fsS $(base studio)/api/dockets/$PD | jq -r '.docket.written_here')\" = true ]"
api -X POST "$(base studio)/api/dockets/$PD/note" -d '{"body": "written on the studio"}' >/dev/null || fail "a note on the studio"
until_ "mbp doesn't read the studio's note" sh -c "curl -fsS $(base mbp)/api/dockets/$PD | jq -e '.entries | any(.body == \"written on the studio\")'"
[ "$(writer mbp "$PD")" = "studio false" ] || fail "$PD on mbp: $(writer mbp "$PD")"
code=$(try -X POST "$(base mbp)/api/dockets/$PD/set" -d '{"title": "renamed on mbp"}')
[ "$code" != 200 ] || fail "mbp renamed a docket the studio writes"
printf '1\nchanged on the studio\n' >"$spath/x"
as studio "$wh" pen give "$PD" >"$t/give" 2>&1 || fail "wh pen give $PD on the studio: $(cat "$t/give")"
work_in mbp "$PD" 1 "mbp didn't take $PD's work back"
[ "$(took mbp "$PD")" = "$t/mbp/api feat/pen" ] || fail "taken back at $(took mbp "$PD")"
[ "$(cat "$t/mbp/api/x")" = "$(printf '1\nchanged on the studio')" ] || fail "mbp's worktree: $(cat "$t/mbp/api/x")"
[ ! -e "$t/mbp/api-$PD" ] || fail "a second worktree on mbp"
until_ "mbp doesn't say where it is" sh -c "curl -fsS $(base mbp)/api/dockets/$PD | jq -e '.entries | any(.kind == \"note\" and (.body | contains(\"is back in\")))'"
ok "written on the studio and read on mbp, mbp's rename refused; back in $t/mbp/api on feat/pen, brought up to the studio's"

step "asked for from the studio; never passed to a Mac that's asleep; every record verifies"
as studio "$wh" pen ask "$PD" >"$t/ask" 2>&1 || fail "wh pen ask $PD: $(cat "$t/ask")"
until_ "the studio doesn't write $PD after asking" sh -c "[ \"\$(curl -fsS $(base studio)/api/dockets/$PD | jq -r '.docket.written_here')\" = true ]"
work_in studio "$PD" 2 "the studio didn't take $PD's work in again"
[ "$(took studio "$PD")" = "$spath wh/$PD" ] || fail "asked for, taken in at $(took studio "$PD")"
as studio "$wh" pen give "$PD" >/dev/null 2>&1 || fail "given back from the studio"
until_ "mbp doesn't write $PD again" sh -c "[ \"\$(curl -fsS $(base mbp)/api/dockets/$PD | jq -r '.docket.written_here')\" = true ]"
# Its pen goes nowhere from mbp until the work it brought is in.
work_in mbp "$PD" 2 "mbp didn't take $PD's work back again"
as mbp "$wh" pen work "$PD" >"$t/work" 2>&1 || fail "wh pen work $PD: $(cat "$t/work")"
grep -q "^Taken in from studio .*: $t/mbp/api on feat/pen" "$t/work" && ! grep -q "Still to come" "$t/work" || fail "wh pen work $PD on mbp said: $(cat "$t/work")"
stop studio
if as mbp "$wh" pen give "$PD" >"$t/give" 2>&1; then fail "given to a Mac that's asleep"; fi
grep -q "didn't move" "$t/give" || fail "asleep, wh pen give said: $(cat "$t/give")"
[ "$(writer mbp "$PD")" = "mbp true" ] || fail "the pen moved to a Mac asleep: $(writer mbp "$PD")"
start studio || fail "the studio didn't start again"
until_ "heads after the pen moved: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify on mbp: $(cat "$t/verify")"
as studio "$wh" verify >"$t/verify" 2>&1 || fail "verify on the studio: $(cat "$t/verify")"
drop_agent studio block:agent-pen
ok "asked for and taken back into its worktree on the studio; given back; refused while the studio slept; same heads, both verify"

step "an agent starting on a docket keeps its pen here until it's on the record; a pane Rex won't name at first is still started"
SX=$(api -X POST "$(base mbp)/api/dockets" -d '{"title": "Started slowly"}' | jq -r .docket)
until_ "the studio doesn't hold $SX" sh -c "curl -fsS $(base studio)/api/dockets/$SX >/dev/null"
# mbp's Rex opens it slowly, names a new session's first pane after its
# program (as Rex does), and fails the first rename.
host_world mbp '.open_delay = 3 | .fail_rename = 1 | .opening = 0'
curl -sS -o "$t/slow-body" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$(base mbp)/api/agents/start" \
  -d "$(jq -nc --arg dir "$t/mbp/code" --arg d "$SX" '{cwd: $dir, docket: $d, prompt: "Start slowly"}')" >"$t/slow-code" &
slow=$!
until_ "mbp's Rex isn't opening $SX's pane" sh -c "jq -e '.opening >= 1' '$t/mbp/rex.json'"
if as mbp "$wh" pen give "$SX" >"$t/give" 2>&1; then fail "given while an agent starts on $SX: $(cat "$t/give")"; fi
grep -q "An agent is starting on $SX here" "$t/give" || fail "the give doesn't say an agent is starting: $(cat "$t/give")"
if as studio "$wh" pen ask "$SX" >"$t/ask" 2>&1; then fail "handed to the studio while an agent starts on $SX: $(cat "$t/ask")"; fi
grep -q "An agent is starting on $SX on mbp" "$t/ask" || fail "the studio's ask doesn't say an agent is starting: $(cat "$t/ask")"
wait "$slow" || true
host_world mbp 'del(.open_delay)'
[ "$(cat "$t/slow-code")" = 200 ] || fail "the slow start: $(cat "$t/slow-code") $(cat "$t/slow-body")"
SB=$(jq -r .block "$t/slow-body")
# It was a run, through the dispatcher and the embedded worker (M1-F).
[ "$(sqlite3 "$t/mbp/state/wheelhouse.db" "SELECT r.origin || ' ' || a.kind || ' ' || a.phase FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id AND a.n = r.current_n WHERE r.docket = '$SX'")" = "start embedded running" ] ||
  fail "$SX's start wasn't a run that runs: $(sqlite3 "$t/mbp/state/wheelhouse.db" "SELECT origin, status FROM exec_runs WHERE docket = '$SX'")"
[ "$(writer mbp "$SX")" = "mbp true" ] || fail "$SX's pen moved while its agent started: $(writer mbp "$SX")"
api "$(base mbp)/api/dockets/$SX" | jq -e '.docket.status == "in_progress" and ([.entries[] | select(.kind == "claim")] | length) == 1' >/dev/null ||
  fail "$SX isn't claimed and in progress: $(api "$(base mbp)/api/dockets/$SX" | jq -c '{s: .docket.status, k: [.entries[].kind]}')"
until_ "mbp doesn't follow $SB on $SX" sh -c "curl -fsS $(base mbp)/api/state | jq -e --arg b '$SB' --arg d '$SX' '.agents[] | select(.block == \$b and .docket == \$d)'"
grep -q "the new pane $SB isn't named $SX yet" "$t/mbp/hub.log" || fail "the failed rename isn't in mbp's log"
until_ "$SB isn't named $SX a moment later" sh -c "jq -e --arg b '$SB' --arg l '$SX' '[.. | objects | select(.block_id? == \$b)][0].label == \$l' '$t/mbp/rex.json'"
host_world mbp --arg b "$SB" '(.sessions[].windows[].blocks) |= map(select(.block_id != $b))'
until_ "$SB is still on $SX" sh -c "! curl -fsS $(base mbp)/api/state | jq -e --arg b '$SB' '.agents[] | select(.block == \$b)'"
ok "$SX: give and ask refused while its agent started; then claimed and in progress on mbp, its pane followed and named $SX a moment after the rename failed"

# Rolling back (WH_E2E_OLD: an older build's wh): what it makes of dockets
# whose pen moved, and of this build's runs. Two kinds of older build:
# - one that knows pens (it has `wh pen`, as 3cea05b, the last before Fleet
#   v2, does): it refuses writes on a docket whose pen is away, writes one
#   whose pen it holds, and its verify passes on both Macs;
# - one from before the pen: its verify fails naming the docket. With
#   WH_E2E_OLD_BRIDGE=1 it's the bridge build (the first whose own dockets
#   are those it opened) or later, and must start on both Macs.
# Either way it leaves this build's runs (the exec_ tables) as they were.
# Run by hand; `just e2e` has one build.
if [ -n "${WH_E2E_OLD:-}" ]; then
  old_pen=""
  "$WH_E2E_OLD" pen --help >/dev/null 2>&1 && old_pen=1
  # This build's runs, as rows: an older build knows none of these tables.
  runs_of() { db "$1" "SELECT 'run ' || run_id || ' ' || status || ' ' || revision FROM exec_runs UNION ALL SELECT 'attempt ' || run_id || '.' || n || ' ' || phase || ' ' || revision FROM exec_attempts UNION ALL SELECT 'binding ' || binding_id || ' ' || state FROM exec_bindings ORDER BY 1" 2>/dev/null; }
  if [ -n "$old_pen" ]; then
    step "rolled back to an older build that knows pens, with a pen away: it starts on both Macs, refuses $PD where its pen is away and writes it where it's held, both verify, and this build's runs are left as they were; upgraded again, nothing lost"
  else
    step "rolled back to an older build with a pen away: where the docket is only read, it starts, refuses writes on it, and verify fails naming it; where it was written under the pen, the bridge build or later starts the same way (one before it refuses to start); upgraded again, nothing lost"
  fi
  as mbp "$wh" pen give "$PD" >/dev/null 2>&1 || fail "the pen to the studio again"
  until_ "the studio doesn't write $PD again" sh -c "[ \"\$(curl -fsS $(base studio)/api/dockets/$PD | jq -r '.docket.written_here')\" = true ]"
  api -X POST "$(base studio)/api/dockets/$PD/note" -d '{"body": "before the rollback"}' >/dev/null || fail "a note on the studio"
  until_ "heads before the rollback" same_heads
  held_before=$(db mbp "SELECT count(*) FROM entries WHERE docket = '$PD'")
  stop mbp
  stop studio
  runs_mbp=$(runs_of mbp)
  runs_studio=$(runs_of studio)
  [ -n "$runs_mbp" ] || fail "mbp has no runs to keep across the rollback"
  new=$wh
  wh=$WH_E2E_OLD
  start mbp || fail "the older build didn't start on mbp: $(tail -3 "$t/mbp/hub.log")"
  moved=$(try -X POST "$(base mbp)/api/dockets/$PD/note" -d '{"body": "from the older build"}')
  [ "$moved" != 200 ] || fail "the older build wrote $PD, whose pen is the studio's"
  [ "$(db mbp "SELECT count(*) FROM entries WHERE docket = '$PD'")" = "$held_before" ] || fail "the older build changed $PD"
  own=$(try -X POST "$(base mbp)/api/dockets/D-1/note" -d '{"body": "from the older build"}')
  [ "$own" = 200 ] || fail "the older build couldn't write its own D-1: $own $(cat "$t/body")"
  if [ -n "$old_pen" ]; then
    as mbp "$wh" verify >"$t/verify" 2>&1 || fail "the older build's verify failed on mbp, though it knows pens: $(cat "$t/verify")"
    old_mbp="its verify passed"
  else
    if as mbp "$wh" verify >"$t/verify" 2>&1; then fail "the older build's verify passed with $PD's pen away: $(cat "$t/verify")"; fi
    grep -q "$PD" "$t/verify" || fail "the older build's verify doesn't name $PD: $(cat "$t/verify")"
    old_mbp="its verify failed naming $PD ($(grep -c "$PD" "$t/verify") lines)"
  fi
  cp "$t/verify" "$t/verify-older"
  # The studio wrote mbp's docket under its pen. A build that knows pens
  # holds it there and writes it; the bridge starts, holding it read only;
  # a build before the bridge reads it as a docket of its own numbered
  # under D-, and won't start, plainly.
  studio_before=$(db studio "SELECT count(*) || ' ' || COALESCE(MAX(journal), 0) FROM entries")
  studio_pd=$(db studio "SELECT count(*) FROM entries WHERE docket = '$PD'")
  studio_up=
  if start studio; then
    studio_up=1
    smoved=$(try -X POST "$(base studio)/api/dockets/$PD/note" -d '{"body": "from the older build"}')
    if [ -n "$old_pen" ]; then
      [ "$smoved" = 200 ] || fail "the older build on the studio couldn't write $PD, whose pen it holds: $smoved $(cat "$t/body")"
      [ "$(db studio "SELECT count(*) FROM entries WHERE docket = '$PD'")" -gt "$studio_pd" ] || fail "the older build's note on $PD isn't on its record"
      as studio "$wh" verify >"$t/verify" 2>&1 || fail "the older build's verify failed on the studio, though it knows pens: $(cat "$t/verify")"
      old_studio="started, wrote $PD under its pen, its verify passed"
    else
      [ "$smoved" != 200 ] || fail "the older build on the studio wrote $PD"
      [ "$(db studio "SELECT count(*) FROM entries WHERE docket = '$PD'")" = "$studio_pd" ] || fail "the older build changed $PD on the studio"
      if as studio "$wh" verify >"$t/verify" 2>&1; then fail "the older build's verify on the studio passed with $PD's pen moved: $(cat "$t/verify")"; fi
      grep -q "$PD" "$t/verify" || fail "the older build's verify on the studio doesn't name $PD: $(cat "$t/verify")"
      old_studio="started, refused $PD ($smoved), its verify failed naming $PD"
    fi
  else
    [ -z "${WH_E2E_OLD_BRIDGE:-}$old_pen" ] || fail "the older build didn't start on the studio: $(tail -3 "$t/studio/hub.log")"
    grep -q "fleet.prefix is S, but this store's dockets are numbered under D- (1 docket)" "$t/studio/hub.log" || fail "the older build on the studio failed otherwise: $(tail -3 "$t/studio/hub.log")"
    [ "$(db studio "SELECT count(*) || ' ' || COALESCE(MAX(journal), 0) FROM entries")" = "$studio_before" ] || fail "the older build's refused start wrote on the studio"
    old_studio="refused to start, saying its dockets are numbered under D-, nothing written"
  fi
  stop mbp
  [ -z "$studio_up" ] || stop studio
  [ "$(runs_of mbp)" = "$runs_mbp" ] || fail "the older build changed mbp's runs: $(diff <(echo "$runs_mbp") <(runs_of mbp) | head -5)"
  [ "$(runs_of studio)" = "$runs_studio" ] || fail "the older build changed the studio's runs: $(diff <(echo "$runs_studio") <(runs_of studio) | head -5)"
  wh=$new
  start mbp || fail "mbp didn't start upgraded again"
  start studio || fail "the studio didn't start upgraded again"
  until_ "heads after upgrading again: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
  [ "$(writer studio "$PD")" = "studio true" ] || fail "$PD after upgrading: $(writer studio "$PD")"
  as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify on mbp, upgraded again: $(cat "$t/verify")"
  as studio "$wh" verify >"$t/verify" 2>&1 || fail "verify on the studio, upgraded again: $(cat "$t/verify")"
  as mbp "$wh" run ls --all >"$t/runs" 2>&1 || fail "wh run ls on mbp, upgraded again: $(cat "$t/runs")"
  as studio "$wh" pen give "$PD" >/dev/null 2>&1 || fail "the pen back to mbp"
  until_ "mbp doesn't write $PD after the rollback" sh -c "[ \"\$(curl -fsS $(base mbp)/api/dockets/$PD | jq -r '.docket.written_here')\" = true ]"
  ok "older build ($([ -n "$old_pen" ] && echo "knows pens" || echo "before the pen")) on mbp: started, refused $PD ($moved; $own on its own D-1), $old_mbp; on the studio: $old_studio; this build's runs as they were; upgraded again, same heads, both verify"
fi
