#!/usr/bin/env bash
# Agents on other hosts, end to end, on a scratch hub with stand-ins
# (scripts/fake-rex with a Rex host, scripts/fake-hc with a Herdr machine):
# the hosts are listed, their folders browsed, an agent started on each, the
# hub follows them like this Mac's (a message reaches the one on the Rex
# host, its status reaches its docket), a hub that restarts before the host
# answers keeps its agent, and so does one whose reads of the host fail in
# part or for longer than the grace. Nothing touches your Rex, your Herdr,
# your hosts, GitHub, Linear, or ~/.config.
#
#   scripts/hosts-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/hosts-e2e.sh    # keep the scratch directory to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(cd "$(mktemp -d)" && pwd -P)
port=${PORT:-7644}
base="http://127.0.0.1:$port"
hub=""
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
stop_hub() {
  if [ -n "$hub" ]; then
    kill "$hub" 2>/dev/null || true
    wait "$hub" 2>/dev/null || true
    hub=""
    sock_quiet "${sock:-}"
  fi
}
cleanup() {
  stop_hub
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nthe hub log:\n' >&2
  tail -25 "$t/hub.log" >&2
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

# --- The worlds ----------------------------------------------------------------
# This Mac: Rex's wheelhouse/planner. The Rex host "studio": a shell in its
# "dev" session, and its own home with ~/git/app (a checkout) and ~/git/notes.
# The Herdr machine "dgx": no terminals yet, a home with the same folders.
mkdir -p "$t/home/code/api" "$t/studio/git/app/.git" "$t/studio/git/notes" "$t/studio/.hidden" "$t/dgx/git/app/.git" "$t/dgx/git/notes"
at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
jq -n --arg home "$t/home" --arg api "$t/home/code/api" --arg sh "$t/studio" --arg at "$at" '{home: $home, pasted: [], keys: [], focused: [],
  sessions: [{session_id: "session:wh", label: "wheelhouse", windows: [{window_id: "window:1", label: "planner",
    blocks: [{block_id: "block:planner-1", label: "planner", cwd: $api, process: "claude", records: [{state: "idle", app: "claude-code", updated_at: $at}]}]}]}],
  hosts: {mac: {this_machine: true, sessions: []}, studio: {home: $sh, pasted: [], keys: [], focused: [], sessions: [{session_id: "session:studio-dev", label: "dev", windows: [{window_id: "window:s1", label: "shell",
    blocks: [{block_id: "block:studio-shell", label: "shell", cwd: $sh, process: "zsh", records: []}]}]}]}}}' >"$t/rex.json"
jq -n --arg dgx "$t/dgx" '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: [{name: "dgx", home: $dgx}]}' >"$t/hc.json"

sock=$(mktemp -u /tmp/wh-hosts.XXXX).sock
export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" WH_WORLD="$t/rex.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP=/usr/bin/true \
  WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" WH_REVIEW_DATA="$t/review"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_RUNTIME

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
code() { curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
start_hub() {
  "$wh" serve >>"$t/hub.log" 2>&1 &
  hub=$!
  for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && return 0; sleep 0.25; done
  fail "the hub didn't start"
}
until_() { # what command...
  local what=$1
  shift
  for _ in $(seq 60); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what"
}
state() { api "$base/api/state"; }
has() { state | jq -e "$@"; }
hosts() { api "$base/api/hosts"; }
browse() { api "$base/api/hosts/browse?host=$1&path=$(jq -rn --arg p "$2" '$p | @uri')"; }
set_studio() { # block jq-update-of-its-records
  local at_ms
  at_ms=$(perl -MTime::HiRes=gettimeofday -MPOSIX=strftime -e 'my ($s,$u)=gettimeofday; printf "%s.%03dZ\n", strftime("%Y-%m-%dT%H:%M:%S", gmtime($s)), int($u/1000)' 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%SZ)
  until mkdir "$t/rex.json.lock" 2>/dev/null; do sleep 0.05; done
  jq --arg b "$1" --arg at "$at_ms" "(.hosts.studio.sessions[].windows[].blocks[] | select(.block_id == \$b) | .records) |= $2" "$t/rex.json" >"$t/rex.tmp" && mv "$t/rex.tmp" "$t/rex.json"
  rmdir "$t/rex.json.lock"
}

start_hub

# --- Hosts and their folders ---------------------------------------------------

step "the hosts: this Mac, the Rex host and the Herdr machine"
# Its note says why when it isn't: "connecting" while no follower has it
# (the hub's own `rex hosts` listing hasn't named it yet), else the follower's error.
for _ in $(seq 60); do hosts | jq -e '.[] | select(.id == "rex:studio") | .ready' >/dev/null 2>&1 && break; sleep 0.5; done
hosts | jq -e '.[] | select(.id == "rex:studio") | .ready' >/dev/null 2>&1 || fail "the Rex host isn't followed: $(hosts | jq -c '[.[] | {id, ready, note}]')"
hosts | jq -e '[.[] | {id, kind, ready}] == [{id: "local", kind: "local", ready: true}, {id: "rex:studio", kind: "rex", ready: true}, {id: "herdr:dgx", kind: "herdr", ready: true}]' >/dev/null ||
  fail "the hosts: $(hosts | jq -c '[.[] | {id, kind, ready, note}]')"
grep -q "following Rex on mac" "$t/hub.log" && fail "the hub follows this Mac as a host of its own"
ok "local, rex:studio and herdr:dgx, each ready; this Mac, listed as a host in your home, isn't one"

step "each host's folders, by browsing"
browse local "~" | jq -e '.path == "~" and ([.dirs[].name] == ["code"])' >/dev/null || fail "this Mac's home: $(browse local '~')"
v=$(browse herdr:dgx "~/git")
jq -e '.path == "~/git" and .parent == "~" and .dirs == [{name: "app", path: "~/git/app", repo: true}, {name: "notes", path: "~/git/notes", repo: false}]' <<<"$v" >/dev/null || fail "dgx's ~/git: $v"
v=$(browse rex:studio "~")
jq -e '[.dirs[].name] == ["git"]' <<<"$v" >/dev/null || fail "studio's home (no hidden folders): $v"
v=$(browse rex:studio "~/git")
jq -e '[.dirs[].name] == ["app", "notes"] and .path == "~/git"' <<<"$v" >/dev/null || fail "studio's ~/git: $v"
[ "$(code "$base/api/hosts/browse?host=herdr:dgx&path=~/nope")" = 400 ] || fail "a missing folder isn't refused"
[ "$(code "$base/api/hosts/browse?host=herdr:-rf&path=~")" = 400 ] || fail "a host that's a flag isn't refused"
[ "$(code "$base/api/hosts/browse?host=local&path=code")" = 400 ] || fail "a relative folder isn't refused"
[ "$(code "$base/api/hosts/browse?host=herdr:nope&path=~")" = 400 ] || fail "an unknown machine isn't refused"
ok "~ and ~/git on each, checkouts marked where the host can tell; a missing folder, a flag, a relative path and an unknown machine refused"

# --- Starting agents there ------------------------------------------------------

step "an agent on the Herdr machine"
r=$(api -X POST "$base/api/agents/start" -d '{"app": "claude-code", "host": "herdr:dgx", "cwd": "~/git/app", "prompt": "Fix the flaky test"}') || fail "starting on dgx"
D_DGX=$(jq -r .docket <<<"$r")
jq -e --arg c "$t/dgx/git/app" '.terminals[] | select(.address == "dgx/t1") | .cwd == $c and .labels["wh.pane"] != null' "$t/hc.json" >/dev/null ||
  fail "no terminal dgx/t1 in ~/git/app there: $(jq -c .terminals "$t/hc.json")"
until_ "the agent on dgx isn't followed" has --arg d "$D_DGX" '.agents[] | select(.block == "herdr:dgx/t1" and .docket == $d and .host == "dgx")'
api "$base/api/dockets/$D_DGX" | jq -e '.docket.agent.host == "herdr:dgx"' >/dev/null || fail "$D_DGX's record doesn't say dgx: $(api "$base/api/dockets/$D_DGX" | jq -c '.docket.agent')"
ok "$D_DGX: herdr:dgx/t1 in dgx's ~/git/app, followed, its record on herdr:dgx"
p=$(jq -r '.terminals[] | select(.address == "dgx/t1") | .argv[-1]' "$t/hc.json")
grep -q '^Fix the flaky test' <<<"$p" && grep -q "docket $D_DGX, on dgx" <<<"$p" && grep -q '^## Writing back' <<<"$p" || fail "dgx's agent wasn't given its brief: $p"
grep -Eq 'wh (brief|reply|send|read|note|intent|images)' <<<"$p" && fail "dgx's agent was told to run wh: $p"
ok "its first prompt: the task, then $D_DGX's brief, with no wh to run"

step "an agent on the Rex host"
r=$(curl -sS -H "x-wheelhouse: 1" -H "content-type: application/json" -X POST "$base/api/agents/start" -d '{"app": "claude-code", "host": "rex:studio", "cwd": "~/git/app", "prompt": "Ship it"}'); jq -e .docket <<<"$r" >/dev/null || fail "starting on studio: $r"
D_STUDIO=$(jq -r .docket <<<"$r") B_STUDIO=$(jq -r .block <<<"$r")
jq -e --arg b "$B_STUDIO" --arg c "$t/studio/git/app" '[.hosts.studio.sessions[] | select(.label == "wheelhouse") | .windows[].blocks[] | select(.block_id == $b and .cwd == $c)] | length == 1' "$t/rex.json" >/dev/null ||
  fail "no pane $B_STUDIO in studio's wheelhouse session: $(jq -c .hosts.studio.sessions "$t/rex.json")"
jq -e --arg b "$B_STUDIO" '[.sessions[].windows[].blocks[] | select(.block_id == $b)] | length == 0' "$t/rex.json" >/dev/null || fail "it opened on this Mac's Rex too"
until_ "the agent on studio isn't followed" has --arg b "$B_STUDIO" --arg d "$D_STUDIO" '.agents[] | select(.block == $b and .docket == $d and .host == "studio")'
has '.agents[] | select(.block == "block:planner-1" and .docket != null)' >/dev/null || fail "this Mac's planner lost its docket"
ok "$D_STUDIO: $B_STUDIO in studio's own wheelhouse session, followed beside this Mac's planner"

step "the hub reaches it on its host"
"$wh" send --to "$B_STUDIO" "Also bump the version" >/dev/null || fail "sending to the agent on studio"
until_ "the message didn't reach studio" jq -e --arg b "$B_STUDIO" '[.hosts.studio.pasted[] | select(.block == $b and (.text | contains("bump the version")))] | length == 1' "$t/rex.json"
jq -e '[.pasted[]? | select(.text | contains("bump the version"))] | length == 0' "$t/rex.json" >/dev/null || fail "it was typed into this Mac's Rex"
set_studio "$B_STUDIO" '[{state: "blocked", kind: "permission", app: "claude-code", msg: "Bash: cargo publish", updated_at: $at}]'
until_ "its prompt didn't reach its docket" has --arg b "$B_STUDIO" '.agents[] | select(.block == $b and .state == "blocked")'
until_ "its prompt isn't in asks" has --arg d "$D_STUDIO" '.asks[] | select(.docket == $d)'
ok "a message typed in on studio, and its prompt on $D_STUDIO's asks"
pasted=$(jq -r --arg b "$B_STUDIO" '[.hosts.studio.pasted[] | select(.block == $b and (.text | contains("bump the version")))][0].text' "$t/rex.json")
grep -q 'Answer here, in this pane' <<<"$pasted" && ! grep -q 'wh reply' <<<"$pasted" || fail "studio's message tells it to run wh: $pasted"
"$wh" send --to block:planner-1 "Also check the docs" >/dev/null || fail "sending to this Mac's planner"
until_ "the message didn't reach the planner" jq -e '[.pasted[] | select(.text | contains("check the docs") and contains("wh reply"))] | length == 1' "$t/rex.json"
ok "studio's agent answers in its pane; this Mac's planner still replies with wh reply"

step "an agent on studio for a docket you have, as the apps start one"
D_HAVE=$(api -X POST "$base/api/dockets" -d '{"title": "Port the parser"}' | jq -r .docket)
printf 'Port the parser to the new grammar.\n' | "$wh" intent "$D_HAVE" - >/dev/null || fail "the intent for $D_HAVE"
r=$(api -X POST "$base/api/agents/start" -d "{\"app\": \"claude-code\", \"host\": \"rex:studio\", \"cwd\": \"~/git/notes\", \"docket\": \"$D_HAVE\", \"prompt\": \"Read wh brief $D_HAVE, then work on its intent.\"}") || fail "starting on $D_HAVE"
B_HAVE=$(jq -r .block <<<"$r")
p=$(jq -r --arg b "$B_HAVE" '.hosts.studio.sessions[].windows[].blocks[] | select(.block_id == $b) | .argv[-1]' "$t/rex.json")
grep -q "^Work on the docket's intent" <<<"$p" && grep -q 'Port the parser to the new grammar.' <<<"$p" && grep -q 'This machine has no `wh`' <<<"$p" || fail "its prompt: $p"
grep -Eq 'wh (brief|reply|send|read|note|intent|images)' <<<"$p" && fail "it was told to run wh: $p"
argv=$(jq -c --arg b "$B_HAVE" '.hosts.studio.sessions[].windows[].blocks[] | select(.block_id == $b) | .argv[:-1]' "$t/rex.json")
[ "$argv" = '["/bin/sh","-c","exec \"${SHELL:-/bin/sh}\" -i -l -c '"'"'exec \"$@\"'"'"' sh \"$@\"","sh","claude","--"]' ] || fail "its command: $argv"
api "$base/api/dockets/$D_HAVE" | jq -e '[.entries[] | select(.kind == "note" and .data.via == "prompt")][-1].body | startswith("Read wh brief")' >/dev/null ||
  fail "the record doesn't keep what you asked as you asked it"
ok "$D_HAVE: its intent in the prompt, the app's 'Read wh brief' turned into the task, through studio's login shell"
r=$(api -X POST "$base/api/agents/start" -d "{\"app\": \"claude-code\", \"host\": \"herdr:dgx\", \"cwd\": \"~/git/notes\", \"docket\": \"$D_HAVE\"}") || fail "starting idle on dgx"
p=$(jq -r '.terminals[-1].argv[-1]' "$t/hc.json")
grep -q "^There's no task yet" <<<"$p" && grep -q 'Port the parser to the new grammar.' <<<"$p" && grep -q "You asked: Work on the docket's intent" <<<"$p" || fail "the idle agent's prompt: $p"
grep -Eq 'wh (brief|reply|send|read|note|intent|images)' <<<"$p" && fail "the idle agent was told to run wh: $p"
ok "one more on $D_HAVE, on dgx with no task: the brief and to wait, and what was asked before without its wh"

step "a host that's away, and one that goes away as the agent starts"
n0=$(state | jq '.dockets | length')
set_studio_world() { until mkdir "$t/rex.json.lock" 2>/dev/null; do sleep 0.05; done; jq "$1" "$t/rex.json" >"$t/rex.tmp" && mv "$t/rex.tmp" "$t/rex.json"; rmdir "$t/rex.json.lock"; }
set_studio_world '.hosts.studio.fail_open = true'
r=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -w '\n%{http_code}' -X POST "$base/api/agents/start" -d '{"app": "claude-code", "host": "rex:studio", "cwd": "~/git/app", "prompt": "Never starts"}')
[ "$(tail -1 <<<"$r")" = 400 ] && grep -q 'no Rex server is running' <<<"$r" || fail "a failed start wasn't refused: $r"
D_GONE=$(state | jq -r '[.dockets[] | select(.title == "Never starts")][0].id')
[ -n "$D_GONE" ] && [ "$D_GONE" != null ] || fail "no docket for the failed start"
api "$base/api/dockets/$D_GONE" | jq -e '.docket.status == "dropped" and ([.entries[] | select(.kind == "note") | .body] | any(startswith("Its agent didn'"'"'t start")))' >/dev/null ||
  fail "$D_GONE isn't dropped with the reason: $(api "$base/api/dockets/$D_GONE" | jq -c '{s: .docket.status, n: [.entries[] | select(.kind == "note") | .body]}')"
set_studio_world '.hosts.studio.fail_open = false'
code_unknown=$(code -X POST "$base/api/agents/start" -d '{"app": "claude-code", "host": "rex:nowhere", "cwd": "/tmp", "prompt": "x"}')
[ "$code_unknown" = 400 ] || fail "a host Wheelhouse doesn't follow wasn't refused: $code_unknown"
[ "$(state | jq '.dockets | length')" = $((n0 + 1)) ] || fail "a refused start left a docket"
ok "the start that failed on studio dropped its docket ($D_GONE), saying why; an unknown host refused before any docket"

step "a start on a docket that's closed or on hold opens nothing, here or on studio"
# Every pane in each Rex server's world, and the words each runs: a refused
# start adds none, and its task goes nowhere.
panes() { jq '[.. | objects | select(has("block_id"))] | length' "$t/rex.json"; }
told() { grep -c "$1" "$t/rex.json" || true; }
D_SHUT=$(api -X POST "$base/api/dockets" -d '{"title": "Shut already"}' | jq -r .docket)
api -X POST "$base/api/dockets/$D_SHUT/set" -d '{"status": "done", "anyway": true}' >/dev/null || fail "closing $D_SHUT"
D_HELD=$(api -X POST "$base/api/dockets" -d '{"title": "Held for now"}' | jq -r .docket)
api -X POST "$base/api/dockets/$D_HELD/hold" -d '{"reason": "waiting on review"}' >/dev/null || fail "holding $D_HELD"
p0=$(panes)
for d in "$D_SHUT" "$D_HELD"; do
  # A folder each host has: refused for the docket alone.
  for hc in local:~/code/api rex:studio:~/git/app; do
    h=${hc%:*} c=${hc##*:}
    r=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -w '\n%{http_code}' -X POST "$base/api/agents/start" -d "{\"app\": \"claude-code\", \"host\": \"$h\", \"cwd\": \"$c\", \"docket\": \"$d\", \"prompt\": \"Refused task $d\"}")
    [ "$(tail -1 <<<"$r")" = 400 ] || fail "a start on $d on $h wasn't refused: $r"
    case $d in
      "$D_SHUT") grep -q "$d is done: reopen it first" <<<"$r" || fail "the refusal on $h doesn't say $d is done: $r" ;;
      *) grep -q "$d is on hold (waiting on review): resume it first" <<<"$r" || fail "the refusal on $h doesn't say $d is on hold: $r" ;;
    esac
  done
done
[ "$(panes)" = "$p0" ] || fail "a refused start opened a pane: $p0 -> $(panes) panes"
[ "$(told "Refused task")" = 0 ] || fail "a refused start's task reached a pane"
api "$base/api/dockets/$D_SHUT" | jq -e '.docket.status == "done" and (.docket.agents | length) == 0' >/dev/null || fail "$D_SHUT changed: $(api "$base/api/dockets/$D_SHUT" | jq -c '.docket | {status, agents}')"
ok "$D_SHUT (done) and $D_HELD (on hold) refused on this Mac and studio: no pane, no task"

step "a pane made but its reply lost, or unreadable: its docket stays open, marked unknown, and the pane joins it"
# However the hub comes to see the pane, it joins the start's docket and
# no other: whenever it does (bad, lost); followed and named before the
# start settles, Rex answering only after (late); or named only after the
# start settled, its session's view failing until then, so it's followed
# first from its events alone (unread). The panes stay open: see KEPT.
wh_sid=$(jq -r '.hosts.studio.sessions[] | select(.label == "wheelhouse") | .session_id' "$t/rex.json")
pane_of() { jq -r --arg p "$1" '[.hosts.studio.sessions[].windows[].blocks[] | select((.argv[-1] // "") | startswith($p)) | .block_id][0] // empty' "$t/rex.json"; }
docket_of() { state | jq -r --arg b "$1" '.agents[] | select(.block == $b) | .docket // empty'; }
made() { [ -n "$(pane_of "$1")" ]; }
followed() { [ -n "$(docket_of "$1")" ]; }
claimed_on() { # docket block: claimed on it once, as its start would have claimed it, and followed there
  api "$base/api/dockets/$1" | jq -e --arg d "$1" --arg b "$2" '[.entries[] | select(.kind == "claim" and .data.agent.block == $b)] as $c
    | ($c | length) == 1 and $c[0].data.agent.pane == $d and $c[0].data.agent.host == "rex:studio" and $c[0].data.source == "wheelhouse"' >/dev/null &&
    [ "$(docket_of "$2")" = "$1" ]
}
start_unknown() { # how
  curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -w '\n%{http_code}' -X POST "$base/api/agents/start" -d "{\"app\": \"claude-code\", \"host\": \"rex:studio\", \"cwd\": \"~/git/app\", \"prompt\": \"Reply $1\"}"
}
KEPT=()
for how in bad lost late unread; do
  p0=$(panes)
  O=""
  case $how in
    late)
      set_studio_world '.hosts.studio.open_reply = "lost" | .hosts.studio.hold_reply = true'
      start_unknown "$how" >"$t/start-$how" &
      caller=$!
      until_ "the late start's pane wasn't made" made "Reply $how"
      b=$(pane_of "Reply $how")
      d=$(state | jq -r --arg t "Reply $how" '[.dockets[] | select(.title == $t)][0].id')
      until_ "the hub didn't follow $b by its name ($d) before its start settled" has --arg b "$b" --arg d "$d" '.agents[] | select(.block == $b and .pane == $d and .docket != null)'
      O=$(docket_of "$b")
      [ "$O" != "$d" ] || fail "$b was put on $d before its start settled"
      set_studio_world 'del(.hosts.studio.hold_reply)'
      wait "$caller" || true
      r=$(cat "$t/start-$how")
      ;;
    unread)
      set_studio_world ".hosts.studio.open_reply = \"lost\" | .hosts.studio.fail_view = [\"$wh_sid\"]"
      r=$(start_unknown "$how")
      b=$(pane_of "Reply $how")
      until_ "the hub didn't follow $b from its events" followed "$b"
      O=$(docket_of "$b")
      ;;
    *)
      set_studio_world ".hosts.studio.open_reply = \"$how\""
      r=$(start_unknown "$how")
      b=$(pane_of "Reply $how")
      ;;
  esac
  set_studio_world 'del(.hosts.studio.open_reply)'
  [ "$(tail -1 <<<"$r")" = 502 ] && grep -q 'stays open: its agent may have started' <<<"$r" && grep -q '"code":"outcome_unknown"' <<<"$r" || fail "an unknown start ($how) wasn't said: $r"
  [ "$(panes)" = $((p0 + 1)) ] && [ "$(told "Reply $how")" = 1 ] && [ -n "$b" ] || fail "the stand-in didn't make the pane ($how): $p0 -> $(panes)"
  D_UNK=$(state | jq -r --arg t "Reply $how" '[.dockets[] | select(.title == $t)][0].id')
  unknown_note='[.entries[] | select(.kind == "note" and .data.start == "unknown")]'
  api "$base/api/dockets/$D_UNK" | jq -e ".docket.status != \"dropped\" and ($unknown_note | length) == 1" >/dev/null ||
    fail "$D_UNK ($how) was dropped or not marked unknown: $(api "$base/api/dockets/$D_UNK" | jq -c '{s: .docket.status, n: [.entries[] | select(.kind == "note") | .body]}')"
  api "$base/api/dockets/$D_UNK" | jq -e "$unknown_note[0].body | test(\"Look for the pane wheelhouse/.* on rex:studio before starting another\")" >/dev/null || fail "$D_UNK's note doesn't say where to look"
  case $how in
    unread)
      [ "$O" != "$D_UNK" ] || fail "$b was put on $D_UNK before its name could be read"
      set_studio_world '.hosts.studio.fail_view = false'
      ;;
  esac
  until_ "$b, the pane of $D_UNK's unknown start ($how), didn't join it" claimed_on "$D_UNK" "$b"
  api "$base/api/dockets/$D_UNK" | jq -e --arg b "$b" '[.entries[] | select(.kind == "note" and .data.start == "found" and .data.block == $b)] | length == 1' >/dev/null || fail "$D_UNK doesn't say its pane turned up"
  api "$base/api/dockets/$D_UNK" | jq -e --arg b "$b" --arg p "Reply $how" '[.entries[] | select(.kind == "note" and .data.via == "prompt" and .data.block == $b) | .body] == [$p]' >/dev/null ||
    fail "$D_UNK doesn't keep its agent's first prompt: $(api "$base/api/dockets/$D_UNK" | jq -c '[.entries[] | select(.kind == "note") | {body, data}]')"
  # No other docket has it: one the hub opened for it as it turned up is dropped.
  others=$(state | jq -c --arg b "$b" --arg d "$D_UNK" '[.dockets[] | select(.id != $d and .status != "dropped" and ((.agents // []) | any(.block == $b and .left == null)))] | map(.id)')
  [ "$others" = "[]" ] || fail "$b is on $others besides $D_UNK"
  if [ -n "$O" ] && [ "$O" != "$D_UNK" ]; then
    api "$base/api/dockets/$O" | jq -e '.docket.status == "dropped"' >/dev/null || fail "$O, opened for $b as it turned up, isn't dropped"
  fi
  KEPT+=("$D_UNK $b")
  ok "reply $how: the pane was made once, $D_UNK stays open saying where to look, and $b joined it with its prompt${O:+ (from $O, opened for it first)}"
done

step "a start whose caller gives up while Rex opens its pane still settles"
set_studio_world '.hosts.studio.open_delay = 3'
code_gone=$(curl -s -o /dev/null -m 1 -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/agents/start" \
  -d '{"app": "claude-code", "host": "rex:studio", "cwd": "~/git/app", "prompt": "Caller gave up"}' || true)
[ "$code_gone" = 000 ] || fail "the caller didn't give up first: $code_gone"
D_GAVE=$(state | jq -r '[.dockets[] | select(.title == "Caller gave up")][0].id')
until_ "the start the caller gave up on ($D_GAVE) wasn't claimed" sh -c "curl -fsS -H 'x-wheelhouse: 1' $base/api/dockets/$D_GAVE | jq -e '[.entries[] | select(.kind == \"claim\")] | length == 1'"
set_studio_world 'del(.hosts.studio.open_delay)'
api "$base/api/dockets/$D_GAVE" | jq -e '([.entries[] | select(.kind == "claim")] | length) == 1 and .docket.agent.host == "rex:studio"' >/dev/null ||
  fail "$D_GAVE isn't claimed on studio: $(api "$base/api/dockets/$D_GAVE" | jq -c '{s: .docket.status, k: [.entries[].kind]}')"
[ "$(told "Caller gave up")" = 1 ] || fail "the pane wasn't made once"
until_ "$D_GAVE's agent isn't followed" has --arg d "$D_GAVE" '.agents[] | select(.docket == $d and .host == "studio")'
KEPT+=("$D_GAVE $(api "$base/api/dockets/$D_GAVE" | jq -r '.docket.agent.block')")
ok "$D_GAVE: the caller gave up after 1 s, and the start went on: one pane, claimed, followed"

# --- A restart ------------------------------------------------------------------

step "the hub restarts while the host is away"
stop_hub
# The host doesn't answer: the local server comes back first, and must not
# take the host's agent for one of its own that went.
until mkdir "$t/rex.json.lock" 2>/dev/null; do sleep 0.05; done
jq '.hosts_off = .hosts | .hosts = {}' "$t/rex.json" >"$t/rex.tmp" && mv "$t/rex.tmp" "$t/rex.json"
rmdir "$t/rex.json.lock"
start_hub
until_ "this Mac's Rex isn't followed again" has '.runtimes[] | select(.name == "rex" and .connected)'
sleep 9 # past the grace an agent gets before its docket lets it go
api "$base/api/dockets/$D_STUDIO" | jq -e '.docket.status == "in_progress" and (.docket.agents | map(select(.left == null)) | length) == 1' >/dev/null || fail "$D_STUDIO was let go: $(api "$base/api/dockets/$D_STUDIO" | jq -c '.docket | {status, agents}')"
grep -q "release.*$B_STUDIO\|$B_STUDIO.*pane closed" "$t/hub.log" && fail "the hub released $B_STUDIO"
ok "$D_STUDIO keeps its agent while studio is away"
n0=$(state | jq '.dockets | length')
s0=$(date +%s)
r=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -w '\n%{http_code}' -X POST "$base/api/agents/start" -d '{"app": "claude-code", "host": "rex:studio", "cwd": "~/git/app", "prompt": "While away"}')
[ "$(tail -1 <<<"$r")" = 400 ] && grep -q 'studio' <<<"$r" || fail "a start on studio while it's away wasn't refused: $r"
[ $(($(date +%s) - s0)) -lt 5 ] || fail "the refusal waited on the host"
[ "$(state | jq '.dockets | length')" = "$n0" ] || fail "a start refused while studio is away left a docket"
ok "a start on studio while it's away: refused at once, no docket left"

# --- Reads that fail in part (T02) -----------------------------------------------
# A failed read never finishes live work: studio comes back across a restart
# with its sessions' views failing, then only its agent's status, then the
# whole host down for longer than the grace. Each time $D_STUDIO keeps its
# agent, and once studio is read in full again it's followed on the same
# docket, with no second one. Then its pane closes: done, once.
#
# Earlier steps leave more agents in studio's wheelhouse session, open and
# read along with $B_STUDIO here: KEPT, each claimed on a docket of its own
# (the unknown starts' and $D_GAVE's). A restart follows each on its docket,
# so none opens another and the counts below hold; each check says so.

n_dockets() { state | jq '.dockets | length'; }
docket_is() { api "$base/api/dockets/$D_STUDIO" | jq -e --arg s "$1" '.docket.status == $s'; }
released() { api "$base/api/dockets/$D_STUDIO" | jq --arg b "$B_STUDIO" '[.entries[] | select(.kind == "release" and .data.block == $b)] | length'; }
kept() { # what-would-have-let-it-go
  api "$base/api/dockets/$D_STUDIO" | jq -e --arg b "$B_STUDIO" '.docket.status == "in_progress" and ([.docket.agents[] | select(.block == $b and .left == null)] | length) == 1' >/dev/null ||
    fail "$1 let $D_STUDIO go: $(api "$base/api/dockets/$D_STUDIO" | jq -c '.docket | {status, agents}')"
  [ "$(released)" = 0 ] || fail "$1 released $B_STUDIO"
}
followed_again() { # how-it-was-lost
  until_ "studio's agent isn't followed again after $1" has --arg b "$B_STUDIO" --arg d "$D_STUDIO" '.agents[] | select(.block == $b and .docket == $d and .stale == false)'
  for k in "${KEPT[@]}"; do
    until_ "${k#* } isn't followed on ${k%% *} again after $1" has --arg d "${k%% *}" --arg b "${k#* }" '.agents[] | select(.block == $b and .docket == $d and .stale == false)'
  done
  [ "$(n_dockets)" = "$n0" ] || fail "a second docket after $1: $(state | jq -c '[.dockets[] | {id, title, status}]')"
}
studio_ready() { hosts | jq -e '.[] | select(.id == "rex:studio") | .ready'; }

step "the hub restarts with studio back, but its sessions' views fail"
stop_hub
set_studio_world '.hosts = .hosts_off | del(.hosts_off) | .hosts.studio.fail_view = true'
start_hub
n0=$(n_dockets)
until_ "studio isn't followed" studio_ready
sleep 9 # past the grace
kept "a failed session view"
has --arg b "$B_STUDIO" '[.agents[] | select(.block == $b)] | length == 0' >/dev/null || fail "an agent shown from a session that wasn't read"
ok "studio ready but read in part: $D_STUDIO keeps its agent past the grace"
set_studio_world '.hosts.studio.fail_view = false'
followed_again "a failed session view"
ok "studio's views read again: $B_STUDIO followed on $D_STUDIO, no second docket"

step "the hub restarts, and only the agent's status fails"
stop_hub
set_studio_world ".hosts.studio.fail_status = [\"$B_STUDIO\"]"
start_hub
until_ "studio's agent isn't shown, stale" has --arg b "$B_STUDIO" --arg d "$D_STUDIO" '.agents[] | select(.block == $b and .docket == $d and .stale == true)'
sleep 9
kept "a failed status"
has --arg d "$D_STUDIO" '.dockets[] | select(.id == $d) | .live.stale == true' >/dev/null || fail "$D_STUDIO's live state isn't marked stale"
ok "its status unknown, not absent: kept, and shown stale"
set_studio_world '.hosts.studio.fail_status = false'
followed_again "a failed status"
ok "its status read again: current, on the same docket"

step "studio can't be read at all, for longer than the grace"
set_studio_world '.hosts.studio.down = true'
until_ "studio's agent isn't shown stale" has --arg b "$B_STUDIO" '.agents[] | select(.block == $b and .stale == true)'
sleep 9
kept "studio being down"
set_studio_world '.hosts.studio.down = false'
followed_again "studio being down"
ok "lost isn't gone: kept while studio was down, followed again after"

step "studio's agent's pane closes: its docket is done, once"
set_studio_world "(.hosts.studio.sessions[].windows[]).blocks |= [.[] | select(.block_id != \"$B_STUDIO\")]"
until_ "$D_STUDIO isn't done" docket_is done
sleep 3
[ "$(released)" = 1 ] || fail "$B_STUDIO was released $(released) times"
docket_is done >/dev/null || fail "$D_STUDIO didn't stay done"
ok "a true close: released once, $D_STUDIO done"

echo
echo "Hosts: every step passed."
