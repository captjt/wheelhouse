#!/usr/bin/env bash
# Fleet v2's worker transport, end to end, on two scratch hubs with
# stand-ins (docs/fleet-v2.md §10, M2-A): hub A ("the Studio") is the
# control plane; hub B ("mbp") enrolls its worker with A over loopback
# HTTP. Each hub has its own WH_STATE, WH_SOCKET, WH_HTTP and fake-rex
# world, with WH_TAILNET=off and WH_NOTIFY=off. Nothing touches your Rex,
# your hub, GitHub, Linear or ~/.config.
#
#   B enrolls; a run pinned to B goes Running and ends; a cancel follows
#   the same path; A restarts mid-run, then B does: no second create, and
#   the Welcome says continue, and B never makes a docket for A's panes
#   (B6). The laptop (M2-B, §11): B's start on its own docket stays B's; a
#   new docket started on B is A's S- docket and runs on B; B's wh run ls
#   shows it, and wh run show and cancel reach A. B is drained, then
#   revoked, and its starts are its own again.
#
#   scripts/workers-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/workers-e2e.sh    # keep the scratch directory to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(cd "$(mktemp -d)" && pwd -P)
port=${PORT:-7790}
port_b=$((port + 1))
a_url="http://127.0.0.1:$port"
b_url="http://127.0.0.1:$port_b"
pid_a=""
pid_b=""
# Wait until nothing answers on a hub socket after its hub is stopped, so the
# next `wh serve` doesn't refuse to start beside it ("a hub is already
# running"). If something still answers after 10 s, say who holds it.
sock_quiet() { # socket
  local s=$1
  for _ in $(seq 100); do
    [ -S "$s" ] && nc -U -z "$s" 2>/dev/null || return 0
    sleep 0.1
  done
  echo "e2e: $s still answers 10 s after its hub stopped; held by:" >&2
  lsof -nP -U 2>/dev/null | grep -F -- "$s" >&2 || true
}
stop() { # pid variable name
  local p=${!1}
  if [ -n "$p" ]; then
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
    case $1 in pid_a) sock_quiet "${sock_a:-}" ;; pid_b) sock_quiet "${sock_b:-}" ;; esac
  fi
  eval "$1=''"
}
cleanup() {
  stop pid_a
  stop pid_b
  # fake-rex's played wrappers poll a hub's socket in the background, and
  # may still write into the world as it's removed: stopped first, by the
  # socket only this run's hubs use.
  for s in "${sock_a:-}" "${sock_b:-}"; do [ -z "$s" ] || pkill -f -- "--socket $s" 2>/dev/null || true; done
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t" 2>/dev/null || { sleep 1; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nA (the control plane):\n' >&2
  tail -30 "$t/a.log" >&2 || true
  printf '\nB (the worker):\n' >&2
  tail -30 "$t/b.log" >&2 || true
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

# --- Two Macs' worlds: each Rex its own (another host_id), no panes yet --------
mkdir -p "$t/home" "$t/work" "$t/a" "$t/b"
for h in a b; do
  jq -n --arg home "$t/home" --arg id "host-$h" '{home: $home, host_id: $id, instance_id: "rex-boot-1", sessions: [], pasted: [], keys: [], focused: []}' >"$t/rex-$h.json"
done
sock_a=$(mktemp -u /tmp/wh-wa.XXXX).sock
sock_b=$(mktemp -u /tmp/wh-wb.XXXX).sock
export HOME="$t/home" USER=you WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP=/usr/bin/true \
  WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_CONFIG="$t/none.lua"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_RUNTIME
jq -n '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: []}' >"$t/hc.json"

# Each hub its own settings: A is the Studio (node studio, dockets S-),
# B the laptop (D-), as on the two Macs.
echo '{"fleet": {"node": "studio", "prefix": "S"}}' >"$t/a/settings.json"
echo '{}' >"$t/b/settings.json"

# A hub's environment: its state, socket, port, settings and Rex world.
on() { # a|b command...
  local h=$1
  shift
  if [ "$h" = a ]; then
    WH_STATE="$t/a/state" WH_SOCKET="$sock_a" WH_HTTP="127.0.0.1:$port" WH_SETTINGS="$t/a/settings.json" WH_WORLD="$t/rex-a.json" WH_BUILD_DATA="$t/a/build" WH_REVIEW_DATA="$t/a/review" "$@"
  else
    WH_STATE="$t/b/state" WH_SOCKET="$sock_b" WH_HTTP="127.0.0.1:$port_b" WH_SETTINGS="$t/b/settings.json" WH_WORLD="$t/rex-b.json" WH_BUILD_DATA="$t/b/build" WH_REVIEW_DATA="$t/b/review" "$@"
  fi
}
start() { # a|b
  local h=$1 url
  # exec: the hub itself is the background job, so stopping it stops it.
  on "$h" exec "$wh" serve >>"$t/$h.log" 2>&1 &
  eval "pid_$h=$!"
  url=$([ "$h" = a ] && echo "$a_url" || echo "$b_url")
  for _ in $(seq 80); do curl -fsS -H 'x-wheelhouse: 1' "$url/api/state" >/dev/null 2>&1 && return 0; sleep 0.25; done
  fail "hub $h didn't start"
}
api() { # a|b curl-args...
  local h=$1 url
  shift
  url=$([ "$h" = a ] && echo "$a_url" || echo "$b_url")
  local path=$1
  shift
  curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$url$path" "$@"
}
until_() { # what seconds command...
  local what=$1 secs=$2
  shift 2
  for _ in $(seq $((secs * 4))); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  fail "$what"
}
run_is() { # run status
  [ "$(on a "$wh" run show "$1" --json | jq -r .status)" = "$2" ]
}
obs_current() { # run: its current attempt is observed current
  [ "$(on a "$wh" run show "$1" --json | jq -r '.attempts[-1].observation.quality')" = current ]
}
phase_of() { # run: its current attempt's phase
  on a "$wh" run show "$1" --json | jq -r '.attempts[-1].phase'
}
b_panes() { jq '[.sessions[]?.windows[]?.blocks[]?] | length' "$t/rex-b.json"; }
a_panes() { jq '[.sessions[]?.windows[]?.blocks[]?] | length' "$t/rex-a.json"; }
# Rex closes a pane, as when its agent is quit: the worker sees it go.
quit() { # block
  until mkdir "$t/rex-b.json.lock" 2>/dev/null; do sleep 0.05; done
  jq --arg b "$1" '(.sessions[]?.windows) |= [.[] | .blocks |= [.[] | select(.block_id != $b)] | select(.blocks | length > 0)]' "$t/rex-b.json" >"$t/rex-b.tmp" && mv "$t/rex-b.tmp" "$t/rex-b.json"
  rmdir "$t/rex-b.json.lock"
}
block_of() { # run
  on a "$wh" run show "$1" --json | jq -r '.attempts[-1].binding.block'
}
mbp_current() { on a "$wh" workers show mbp --json | jq -e '.observation.quality == "current" and .state == "active"'; }
# How many times A's log says mbp registered.
registers() { grep -c 'mbp ([0-9a-f]*) registered' "$t/a.log" || true; }
registered_past() { [ "$(registers)" -gt "$1" ]; }
said_continue() { on b "$wh" worker status --json | jq -e --arg r "$1" '.controls[0].link.resume | any(.attempt.run == $r and .verdict == "continue")'; }
link_stopped() { on b "$wh" worker status --json | jq -e '.controls[0].link.state == "stopped"'; }

start a
start b

# --- Enrollment ------------------------------------------------------------------

# B's own docket, made before B's worker enrolls: once it has, a new docket
# made on B is A's (the lead, M2-B r1).
DB=$(on b "$wh" new "Laptop work" | grep -oE 'D-[0-9]+' | head -1)
[ -n "$DB" ] || fail "B's own docket"

step "B enrolls its worker with A"
inv=$(on a "$wh" workers invite mbp --json) || fail "the invite: $inv"
code=$(jq -r .code <<<"$inv")
[[ $code == whinv1_*.* ]] || fail "the code: $code"
grep -q "${code%%.*}" "$t/a.log" && fail "the code is in A's log"
on b "$wh" worker enroll --server "$a_url" --code "$code" --name mbp >/dev/null 2>&1 && fail "a code in argv was taken (V14b)"
out=$(printf '%s\n' "$code" | on b "$wh" worker enroll --server "$a_url" --code - --name mbp) || fail "enroll: $out"
grep -q "Enrolled with $a_url as mbp" <<<"$out" || fail "enroll said: $out"
until_ "B registers with A" 20 mbp_current
printf '%s\n' "$code" | on b "$wh" worker enroll --server "$a_url" --code - --name mbp >/dev/null 2>&1 && fail "the code enrolled twice"
st=$(on b "$wh" worker status --json)
jq -e '.controls[0].link.state == "linked" and .controls[0].label == "mbp"' <<<"$st" >/dev/null || fail "B's status: $st"
on a "$wh" workers invite mbp >/dev/null 2>&1 && fail "an invite for a live label isn't refused"
ok "the code shown once and never logged; B enrolled and linked; the code used once"

# --- A run pinned to B ----------------------------------------------------------

step "a run pinned to B goes Running there, and ends when its agent quits"
r=$(on a "$wh" run start --on mbp -C "$t/work" --json "Fix the flaky retry test") || fail "run start: $r"
RUN=$(jq -r .run.run <<<"$r")
until_ "the run runs" 30 run_is "$RUN" running
# Seen on B's Rex, so current: not "unknown (unreconciled)" until B registers again.
until_ "A sees the run current on B" 20 obs_current "$RUN"
[ "$(b_panes)" = 1 ] || fail "B's panes: $(jq -c . "$t/rex-b.json")"
[ "$(a_panes)" = 0 ] || fail "A opened a pane of its own: $(jq -c . "$t/rex-a.json")"
jq -e '[.sessions[].windows[].blocks[]][0] | .process == "claude" and (.argv | index("Fix the flaky retry test"))' "$t/rex-b.json" >/dev/null || fail "B's pane: $(jq -c . "$t/rex-b.json")"
D=$(on a "$wh" run show "$RUN" --json | jq -r .docket)
api a "/api/dockets/$D/record" | jq -e '[.entries[] | select(.kind == "claim")] | length == 1' >/dev/null || fail "$D's claims: $(api a "/api/dockets/$D/record" | jq -c '[.entries[] | .kind]')"
quit "$(block_of "$RUN")"
until_ "the run ends" 40 run_is "$RUN" ended
[ "$(on a "$wh" run show "$RUN" --json | jq -r '.attempts[-1].end.outcome')" = exited ] || fail "its end: $(on a "$wh" run show "$RUN" --json | jq -c '.attempts[-1].end')"
ok "$D: Running on B's Rex (one pane, none on A), one claim on A's record, ended exited by B's receipt"

step "a cancel follows the same path"
r=$(on a "$wh" run start --on mbp -C "$t/work" --json "Cancel me") || fail "run start: $r"
RUN=$(jq -r .run.run <<<"$r")
until_ "the run runs" 30 run_is "$RUN" running
on a "$wh" run cancel "$RUN" --json </dev/null >/dev/null || fail "the cancel"
until_ "the canceled run ends" 30 run_is "$RUN" ended
[ "$(on a "$wh" run show "$RUN" --json | jq -r '.attempts[-1].end.outcome')" = canceled ] || fail "its end: $(on a "$wh" run show "$RUN" --json | jq -c '.attempts[-1]')"
[ "$(b_panes)" = 0 ] || fail "its pane stayed: $(jq -c . "$t/rex-b.json")"
ok "canceled on A, its pane closed on B, ended canceled with B's stop proof"

# --- Restarts --------------------------------------------------------------------

step "A restarts mid-run, then B does: no second create, and the Welcome says continue"
r=$(on a "$wh" run start --on mbp -C "$t/work" --json "Keep going") || fail "run start: $r"
RUN=$(jq -r .run.run <<<"$r")
until_ "the run runs" 30 run_is "$RUN" running
n=$(registers)
stop pid_a
start a
until_ "B registers again with A" 30 registered_past "$n"
until_ "B's Welcome says continue after A's restart" 20 said_continue "$RUN"
run_is "$RUN" running || fail "after A's restart: $(on a "$wh" run show "$RUN" --json | jq -c '{status, attempts: [.attempts[] | {phase, reason}]}')"
n=$(registers)
stop pid_b
start b
until_ "B's new boot registers" 40 registered_past "$n"
until_ "B's Welcome says continue after its restart" 20 said_continue "$RUN"
sleep 2
run_is "$RUN" running || fail "after B's restart: $(on a "$wh" run show "$RUN" --json | jq -c '{status, attempts: [.attempts[] | {phase, reason}]}')"
[ "$(b_panes)" = 1 ] || fail "a second pane: $(jq -c . "$t/rex-b.json")"
[ "$(on a "$wh" run show "$RUN" --json | jq '.attempts | length')" = 1 ] || fail "a second attempt"
D=$(on a "$wh" run show "$RUN" --json | jq -r .docket)
api a "/api/dockets/$D/record" | jq -e '[.entries[] | select(.kind == "release")] | length == 0' >/dev/null || fail "$D was released on A: $(api a "/api/dockets/$D/record" | jq -c '[.entries[] | {kind, data}]')"
# B6 (M2-B): B's own hub never adopts A's panes, through both restarts.
api b "/api/state" | jq -e --arg d "$DB" '[.dockets[]? | .id] == [$d]' >/dev/null || fail "B's own hub adopted A's panes: $(api b /api/state | jq -c '[.dockets[]? | .id]')"
ok "the run kept Running through both restarts, with one pane, one attempt, no release on A, and no docket of B's for it"

# --- The laptop: B's own control plane beside A's (M2-B, §11, S9) ---------------------

step "the laptop: B's starts go where their docket is; B shows and cancels A's runs"
jq -e --arg u "$a_url" '.execution.control == $u' "$t/b/settings.json" >/dev/null || fail "B's execution.control: $(cat "$t/b/settings.json")"
out=$(on b "$wh" start --docket "$DB" -C "$t/work" "On the laptop's own docket") || fail "B's own start: $out"
grep -q "started in $DB:" <<<"$out" || fail "B's own start said: $out"
on b "$wh" run ls --json | jq -e --arg d "$DB" '[.runs[] | select(.docket == $d)] | length == 1' >/dev/null || fail "B's run: $(on b "$wh" run ls --json)"
out=$(on b "$wh" start -C "$t/work" "From the laptop") || fail "B's start for A: $out"
SD=$(grep -oE 'S-[0-9]+' <<<"$out" | head -1)
[ -n "$SD" ] && grep -q "(on studio)" <<<"$out" || fail "a new docket started on B isn't A's: $out"
SRUN=$(on a "$wh" run show "$SD/r1" --json | jq -r .run)
run_is "$SRUN" running || fail "A's $SD: $(on a "$wh" run show "$SRUN" --json | jq -c '{status, attempts}')"
on a "$wh" run show "$SRUN" --json | jq -e '.attempts[-1].worker_label == "mbp"' >/dev/null || fail "not placed on B: $(on a "$wh" run show "$SRUN" --json | jq -c '.attempts[-1]')"
api b "/api/state" | jq -e --arg d "$DB" '[.dockets[]? | .id] == [$d]' >/dev/null || fail "B's dockets: $(api b /api/state | jq -c '[.dockets[]? | .id]')"
out=$(on b "$wh" new "Release notes") || fail "wh new on B: $out"
SN=$(grep -oE 'S-[0-9]+' <<<"$out" | head -1)
[ -n "$SN" ] && grep -q "(on studio)" <<<"$out" || fail "a new docket made on B isn't A's: $out"
api a "/api/dockets/$SN" >/dev/null || fail "A doesn't have $SN"
api b "/api/state" | jq -e --arg d "$DB" '[.dockets[]? | .id] == [$d]' >/dev/null || fail "wh new made a docket on B: $(api b /api/state | jq -c '[.dockets[]? | .id]')"
on b "$wh" run ls | grep -q "Placed on this Mac by another control plane" || fail "B's wh run ls: $(on b "$wh" run ls)"
on b "$wh" run ls --json | jq -e --arg r "$SRUN" '[.elsewhere[]? | select(.run == $r and .state == "running")] | length == 1' >/dev/null || fail "B's runs placed here: $(on b "$wh" run ls --json)"
on b "$wh" run show "$SD/r1" --json | jq -e --arg r "$SRUN" '.run == $r and .status == "running"' >/dev/null || fail "B's wh run show of A's run"
on b "$wh" run cancel "$SD/r1" --json </dev/null >/dev/null || fail "B's wh run cancel of A's run"
until_ "A's run, canceled from B, ends" 30 run_is "$SRUN" ended
[ "$(on a "$wh" run show "$SRUN" --json | jq -r '.attempts[-1].end.outcome')" = canceled ] || fail "its end: $(on a "$wh" run show "$SRUN" --json | jq -c '.attempts[-1].end')"
ok "$DB's run is B's own; $SD, started on B, is A's and ran on B; B listed it, showed it and canceled it at A; wh new on B made A's $SN"

step "the laptop pins a run to the Studio by its name"
r=$(on b "$wh" run start --on studio -C "$t/work" --json "Pinned to the Studio from the laptop") || fail "B's run start --on studio: $r"
PRUN=$(jq -r .run.run <<<"$r")
until_ "the pinned run runs" 30 run_is "$PRUN" running
on a "$wh" run show "$PRUN" --json | jq -e '.attempts[-1].worker_label == "studio"' >/dev/null || fail "not placed on A: $(on a "$wh" run show "$PRUN" --json | jq -c '.attempts[-1]')"
on b "$wh" workers show studio --json | jq -e '.label == "studio"' >/dev/null || fail "B's wh workers show studio: $(on b "$wh" workers show studio --json 2>&1)"
on a "$wh" run cancel "$PRUN" --json </dev/null >/dev/null || fail "the cancel"
until_ "the pinned run ends" 30 run_is "$PRUN" ended
ok "wh run start --on studio on B ran on A's own worker; B showed A's worker by name"

# --- Remote permission prompt -> attention -> owner answer (M2-finish) -------------

step "a remote pane's permission prompt reaches A's attention and is answered from A's owner API"
set_b_records() { # block records_json
  until mkdir "$t/rex-b.json.lock" 2>/dev/null; do sleep 0.05; done
  jq --arg b "$1" --argjson recs "$2" '(.sessions[]?.windows[]?.blocks[]? | select(.block_id == $b) | .records) = $recs' "$t/rex-b.json" >"$t/rex-b.tmp" && mv "$t/rex-b.tmp" "$t/rex-b.json"
  rmdir "$t/rex-b.json.lock"
}
has_prompt() { # run record
  api a "/api/state" | jq -e --arg r "$1" --arg rec "$2" '.attention | any(.kind == "prompt" and .run == $r and .worker == "mbp" and .prompt.record == $rec and .prompt.words == "Bash: rm -rf build" and (.prompt.digest | startswith("sha256:")))'
}
no_prompt() { # run
  api a "/api/state" | jq -e --arg r "$1" '.attention | all(.kind != "prompt" or .run != $r)'
}
run_live_idle() { # run
  on a "$wh" run show "$1" --json | jq -e '.live.state == "idle" and .live.prompt == null'
}
PBLK=$(block_of "$RUN")
set_b_records "$PBLK" '[{"id":"perm-e2e-1","state":"blocked","kind":"permission","app":"claude-code","msg":"Bash: rm -rf build","updated_at":"2026-01-01T12:00:00Z"}]'
until_ "remote prompt reaches A's attention" 20 has_prompt "$RUN" "perm-e2e-1"
ITEM=$(api a "/api/state" | jq -c --arg r "$RUN" '.attention[] | select(.kind == "prompt" and .run == $r)' | head -1)
BINDING=$(jq -r .binding <<<"$ITEM")
GEN=$(jq -r .generation <<<"$ITEM")
DIGEST=$(jq -r .prompt.digest <<<"$ITEM")
on a "$wh" run show "$RUN" --json | jq -e --arg d "$DIGEST" '.live.state == "blocked" and .live.prompt.digest == $d' >/dev/null || fail "run show live prompt: $(on a "$wh" run show "$RUN" --json | jq -c .live)"
NONCE=$(printf '%032x' 1024)
ANS=$(api a "/api/v1/bindings/$BINDING/answer" -X POST -d "$(jq -n --arg n "$NONCE" --argjson g "$GEN" --arg p "$DIGEST" '{nonce: $n, generation: $g, prompt: $p, choice: "approve"}')") || fail "owner answer failed: $ANS"
jq -e '.result == "confirmed" and .cleared == true' <<<"$ANS" >/dev/null || fail "answer body: $ANS"
jq -e --arg b "$PBLK" '[.keys[] | select(.block == $b and .keys == ["1"])] | length == 1' "$t/rex-b.json" >/dev/null || fail "B's keys: $(jq -c .keys "$t/rex-b.json")"
until_ "prompt clears from A's attention" 20 no_prompt "$RUN"
until_ "run show live state clears to idle" 20 run_live_idle "$RUN"
ok "remote prompt reached A's attention, confirmed over A's owner API, pressed [\"1\"] in B's pane, and cleared to idle"

# --- Drain, revoke -----------------------------------------------------------------

step "B drained: its running attempt goes on, a new run waits; undrained, it runs"
on a "$wh" workers drain mbp --reason maintenance >/dev/null || fail "drain"
r=$(on a "$wh" run start --on mbp -C "$t/work" --json "Later") || fail "run start: $r"
WAIT=$(jq -r .run.run <<<"$r")
sleep 2
on a "$wh" run show "$WAIT" --json | jq -e '.status == "queued" and .queue.code == "pinned_worker_draining"' >/dev/null || fail "the drained wait: $(on a "$wh" run show "$WAIT" --json | jq -c '{status, queue}')"
run_is "$RUN" running || fail "the running one stopped"
on a "$wh" workers undrain mbp >/dev/null || fail "undrain"
until_ "the waiting run runs" 30 run_is "$WAIT" running
ok "drained: running goes on, new waits pinned_worker_draining; undrained: it runs"

step "B revoked: its live runs go uncertain, its link stops, its next request is 401"
on a "$wh" workers revoke mbp --reason "e2e" >/dev/null || fail "revoke"
until_ "the run is uncertain" 10 run_is "$RUN" uncertain
on a "$wh" run show "$RUN" --json | jq -e '.attempts[-1].phase == "unknown" and .attempts[-1].reason == "worker_revoked"' >/dev/null || fail "after revoke: $(on a "$wh" run show "$RUN" --json | jq -c '.attempts[-1]')"
until_ "B's link stops" 20 link_stopped
on a "$wh" workers show mbp --json | jq -e '.state == "revoked"' >/dev/null || fail "A's view: $(on a "$wh" workers show mbp --json | jq -c '{state}')"
c=$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' -d '{}' "$a_url/worker/v1/exchange")
[ "$c" = 401 ] || fail "an unsigned exchange: $c"
ok "uncertain (worker_revoked) on A; B's link stopped; A answers 401"

step "B revoked: its starts are its own again"
out=$(on b "$wh" start -C "$t/work" "After the revoke") || fail "B's start after the revoke: $out"
grep -qE 'started in D-[0-9]+:' <<<"$out" || fail "it isn't B's own: $out"
out=$(on b "$wh" new "After the revoke") || fail "wh new on B after the revoke: $out"
grep -qE '^D-[0-9]+$' <<<"$out" || fail "wh new after the revoke isn't B's own: $out"
ok "a new docket started or made on B is B's while A has revoked it"

echo
echo "workers-e2e: all steps passed"
