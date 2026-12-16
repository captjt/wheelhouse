#!/usr/bin/env bash
# The fleet, end to end (docs/fleet.md): two scratch hubs on this Mac,
# side by side, as the MacBook Pro's and the Studio's would be. The first
# starts as every hub before the fleet (@local, D-), then takes its node id
# (mbp, prefix D) and goes on numbering D- under hub@mbp with the same keys
# and an unchanged record. The second starts fresh as studio, prefix S, and
# numbers S- under hub@studio and claude-code@studio. Neither writes the
# other's dockets, Settings refuses a change a hub couldn't start under, and
# a store that already numbers D- won't start as S. Then phase 3: mbp makes a
# fleet, its root key is sealed and opened again, the Studio joins with six
# words and a code, and each follows the other, read only: heads match, a
# note for the other's docket goes to it live (and fails while it's down),
# every write not made is counted; a duplicate, a gap, a lost cursor, a
# journal started again, a fork and a skewed clock each do what docs/fleet.md
# says; a docket's pen goes to the studio with its worktree and comes back
# into it (phase 6); and after leaving, each store verifies alone. Stand-ins for Rex;
# nothing touches your Rex, Herdr, GitHub, Linear, or ~/.config.
#
#   scripts/fleet-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/fleet-e2e.sh    # keep the scratch directory to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(mktemp -d "${TMPDIR:-/tmp}/tmp.XXXXXX")
port=${PORT:-7740}
mbp_port=$port
studio_port=$((port + 1))
pids=()
cleanup() {
  for p in "${pids[@]}"; do
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  done
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  for h in mbp studio stray; do
    [ -f "$t/$h/hub.log" ] && { printf '\n%s hub log:\n' "$h" >&2; tail -20 "$t/$h/hub.log" >&2; }
  done
  exit 1
}

wh="$root/target/release/faults/wh"
if [ -z "${WH_E2E_BUILT:-}" ]; then # scripts/e2e.sh builds once
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "${wh%/wh}"
  cp "$root/target/release/wh" "$wh"
fi

unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS
export USER=you WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TEST_PUBLISHER_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_HC=/usr/bin/false WH_HERDR_APP=/usr/bin/false WH_RUNTIME=rex

# Each hub: its own home, state, settings, socket, port, and a Rex with one
# Claude Code pane in it.
setup() { # name port
  local h=$t/$1
  mkdir -p "$h/home" "$h/code"
  local at
  at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  jq -n --arg home "$h/home" --arg c "$h/code" --arg at "$at" '{home: $home, pasted: [], keys: [], focused: [], sessions: [
    {session_id: "session:fleet", label: "fleet", windows: [{window_id: "window:1", label: "work",
      blocks: [{block_id: "block:agent-1", label: "agent", cwd: $c, process: "claude",
        records: [{state: "idle", app: "claude-code", updated_at: $at}]}]}]}]}' >"$h/rex.json"
  printf '%s' "$(mktemp -u /tmp/wh-fl.XXXX).sock" >"$h/sock"
  printf '%s' "$2" >"$h/port"
}
# A hub's review.lua or build.lua when a step gave it one; none otherwise.
conf() { if [ -f "$1/$2.lua" ]; then echo "$1/$2.lua"; else echo "$1/none.lua"; fi; } # hub-dir review|build
# Run a command as one hub's (its env), e.g. `as mbp "$wh" verify`.
as() { # name command...
  local h=$t/$1
  shift
  ${exec_as:+exec} env HOME="$h/home" WH_STATE="$h/state" WH_SOCKET="$(cat "$h/sock")" WH_HTTP="127.0.0.1:$(cat "$h/port")" \
    WH_SETTINGS="$h/settings.json" WH_REX="$here/fake-rex" WH_WORLD="$h/rex.json" \
    WH_REVIEW_CONFIG="$(conf "$h" review)" WH_BUILD_CONFIG="$(conf "$h" build)" WH_BUILD_DATA="$h/build" WH_REVIEW_DATA="$h/review" \
    WH_PUSH_SINK="$h/pushes.jsonl" WH_FLEET_WEB="http://127.0.0.1:$(cat "$h/port")" WH_MAC_NAME="Stand-in ${h##*/}" "$@"
}
base() { printf 'http://127.0.0.1:%s' "$(cat "$t/$1/port")"; }
api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
# The status and body of a call that may be refused.
try() { curl -sS -o "$t/body" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
start() { # name
  # exec: the pid kept is the hub's own, not a subshell's around it.
  (exec_as=1 as "$1" "$wh" serve) >>"$t/$1/hub.log" 2>&1 &
  local pid=$!
  pids+=("$pid")
  printf '%s' "$pid" >"$t/$1/pid"
  for _ in $(seq 60); do api "$(base "$1")/api/state" >/dev/null 2>&1 && return 0; kill -0 "$pid" 2>/dev/null || return 1; sleep 0.25; done
  return 1
}
stop() { # name
  local pid
  pid=$(cat "$t/$1/pid")
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  # Gone for sure (and its socket with it) before the next start looks.
  for _ in $(seq 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
  local sock
  sock=$(cat "$t/$1/sock")
  for _ in $(seq 40); do answers "$sock" || return 0; sleep 0.25; done
  echo "$1's socket still answers after its hub stopped: $(lsof -n "$sock" 2>/dev/null | tail -n +2 | awk '{print $1, $2}' | tr '\n' ' ')" >&2
}
answers() { # socket: whether something accepts on it
  python3 -I -c 'import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(0.5)
try:
    s.connect(sys.argv[1])
except OSError:
    sys.exit(1)' "$1"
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
actors() { api "$(base "$1")/api/dockets/$2" | jq -c '[.entries[].actor.id]'; }
agent_docket() { api "$(base "$1")/api/state" | jq -r '.agents[] | select(.block == "block:agent-1") | .docket // empty'; }
seeds() { (cd "$t/$1/state/keys" && ls | sort | tr '\n' ' '); }

setup mbp "$mbp_port"
setup studio "$studio_port"

step "a hub with no fleet settings is as every hub before the fleet"
start mbp || fail "the mbp hub didn't start"
api "$(base mbp)/api/fleet" | jq -e 'del(.fleet) == {node: null, prefix: "D", suffix: "local"}' >/dev/null || fail "fleet: $(api "$(base mbp)/api/fleet")"
until_ "the agent has no docket on mbp" sh -c "[ -n \"\$(curl -fsS $(base mbp)/api/state | jq -r '.agents[] | select(.block == \"block:agent-1\") | .docket // empty')\" ]"
A=$(agent_docket mbp)
as mbp env REX_BLOCK=block:agent-1 "$wh" note "$A" "before the fleet" >/dev/null || fail "the agent's note"
D2=$(api -X POST "$(base mbp)/api/dockets" -d '{"title": "Before"}' | jq -r .docket)
[ "$A" = "D-1" ] && [ "$D2" = "D-2" ] || fail "numbered $A, $D2"
actors mbp "$A" | jq -e 'index("hub@local") != null and index("claude-code@local") != null' >/dev/null || fail "actors on $A: $(actors mbp "$A")"
as mbp "$wh" show 2 | grep "D-2" >/dev/null || fail "wh show 2"
before=$(as mbp "$wh" export "$A")
keys_before=$(seeds mbp)
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify: $(cat "$t/verify")"
ok "$A and $D2, @local, $(echo "$keys_before" | wc -w | tr -d ' ') key files"

step "Settings refuses what the hub couldn't start under"
for bad in '{"fleet": {"prefix": "D"}}' '{"fleet": {"node": "Mbp", "prefix": "D"}}' '{"fleet": {"node": "local", "prefix": "D"}}' \
  '{"fleet": {"node": "mbp", "prefix": "DD"}}' '{"fleet": {"node": "mbp", "prefix": "S"}}' '{"fleet": {"peers": []}}'; do
  code=$(try -X POST "$(base mbp)/api/settings" -d "$bad")
  [ "$code" -ge 400 ] && [ "$code" -lt 500 ] || fail "$bad: $code $(cat "$t/body")"
done
[ ! -f "$t/mbp/settings.json" ] || ! jq -e '.fleet' "$t/mbp/settings.json" >/dev/null || fail "a refused change was saved: $(cat "$t/mbp/settings.json")"
ok "a prefix without a node id, a bad node id or prefix, another prefix than its dockets', fleet.peers: refused"

step "it takes its node id: mbp, its prefix unset (D)"
as mbp "$wh" settings set fleet.node mbp >/dev/null || fail "wh settings set fleet.node mbp"
jq -e '.fleet == {node: "mbp"}' "$t/mbp/settings.json" >/dev/null || fail "settings: $(cat "$t/mbp/settings.json")"
api "$(base mbp)/api/settings/schema" | jq -e '[.settings[] | select(.key | startswith("fleet.")) | .access] == ["edit", "edit", "edit", "edit", "edit"]' >/dev/null || fail "fleet settings aren't editable before the hub has a node id"
api "$(base mbp)/api/fleet" | jq -e '.node == null' >/dev/null || fail "the running hub changed identity before a restart"
stop mbp
# A store from before the fleet, as the Studio's stray hub left one.
cp -R "$t/mbp/state" "$t/pre-fleet-state"
start mbp || fail "the mbp hub didn't start as mbp"
grep -q "fleet: node mbp, dockets D-" "$t/mbp/hub.log" || fail "the log doesn't say who it is"
api "$(base mbp)/api/fleet" | jq -e 'del(.fleet) == {node: "mbp", prefix: "D", suffix: "mbp"}' >/dev/null || fail "fleet: $(api "$(base mbp)/api/fleet")"
D3=$(api -X POST "$(base mbp)/api/dockets" -d '{"title": "After"}' | jq -r .docket)
[ "$D3" = "D-3" ] || fail "numbered $D3 after D-2"
until_ "the agent isn't back on $A after the restart" sh -c "[ \"\$(curl -fsS $(base mbp)/api/state | jq -r '.agents[] | select(.block == \"block:agent-1\") | .docket // empty')\" = $A ]"
as mbp env REX_BLOCK=block:agent-1 "$wh" note "$A" "after" >/dev/null || fail "the agent's note after"
actors mbp "$A" | jq -e '.[-1] == "claude-code@mbp" and (map(select(. == "hub@local")) | length) >= 1' >/dev/null || fail "actors on $A: $(actors mbp "$A")"
actors mbp "$D3" | jq -e '. == ["you"]' >/dev/null || fail "actors on $D3: $(actors mbp "$D3")"
# wh show says who wrote each entry by its actor, never its key's name:
# the same key signs claude-code@local before and claude-code@mbp after.
as mbp "$wh" show "$A" >"$t/show" || fail "wh show $A"
grep -E '^ +#[0-9]+ +[0-9:]+ +note +said +claude-code@local +before the fleet$' "$t/show" >/dev/null || fail "wh show: the note before isn't claude-code@local: $(cat "$t/show")"
grep -E '^ +#[0-9]+ +[0-9:]+ +note +said +claude-code@mbp +after$' "$t/show" >/dev/null || fail "wh show: the note after isn't claude-code@mbp: $(cat "$t/show")"
grep -E '^ +#1 +[0-9:]+ +open +[a-z]+ +hub@local ' "$t/show" >/dev/null || fail "wh show: #1 isn't hub@local's: $(cat "$t/show")"
# A new agent's pane: the hub opens its docket, as hub@mbp.
jq --arg c "$t/mbp/code" --arg at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '.sessions[0].windows[0].blocks += [{block_id: "block:agent-2", label: "second", cwd: $c, process: "claude",
  records: [{state: "idle", app: "claude-code", updated_at: $at}]}]' "$t/mbp/rex.json" >"$t/mbp/rex.tmp" && mv "$t/mbp/rex.tmp" "$t/mbp/rex.json"
until_ "the second agent has no docket" sh -c "curl -fsS $(base mbp)/api/state | jq -e '.agents[] | select(.block == \"block:agent-2\") | .docket == \"D-4\"'"
actors mbp D-4 | jq -e '.[0] == "hub@mbp"' >/dev/null || fail "actors on D-4: $(actors mbp D-4)"
after=$(as mbp "$wh" export "$A")
n=$(printf '%s\n' "$before" | wc -l)
[ "$(printf '%s\n' "$before" | tail -n +2)" = "$(printf '%s\n' "$after" | tail -n +2 | head -n $((n - 1)))" ] || fail "the entries before changed"
[ "$(seeds mbp)" = "$keys_before" ] || fail "key files: $keys_before → $(seeds mbp)"
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify after: $(cat "$t/verify")"
api "$(base mbp)/api/dockets/$A" | jq -e '[.docket.agents[] | select(.on)] | length == 1 and .[0].member == null' >/dev/null || fail "the agent isn't this hub's own: $(api "$(base mbp)/api/dockets/$A" | jq -c .docket.agents)"
code=$(try -X POST "$(base mbp)/api/settings" -d '{"fleet": {"node": "studio", "prefix": "D"}}')
[ "$code" -ge 400 ] && jq -e '.error | test("fleet.node is studio, but this store was written as node mbp")' "$t/body" >/dev/null || fail "renaming mbp: $code $(cat "$t/body")"
api "$(base mbp)/api/settings/schema" | jq -e '[.settings[] | select(.key | startswith("fleet.")) | select(.access == "read_only" and (.readonly_reason | test("signed as node mbp")))] | length == 2' >/dev/null ||
  fail "fleet settings aren't read-only once written: $(api "$(base mbp)/api/settings/schema" | jq -c '[.settings[] | select(.key | startswith("fleet."))]')"
ok "D-3 and D-4 next, hub@mbp and claude-code@mbp from now; the old entries, keys and verify unchanged; mbp is for life"

step "the Studio's hub starts fresh as studio, prefix S, beside it"
# A new hub names its prefix: left out, it would be D.
printf '{"fleet": {"node": "studio"}}\n' >"$t/studio/settings.json"
if start studio; then fail "a new hub started with no prefix"; fi
grep -q "fleet.prefix is unset and this store has no dockets yet" "$t/studio/hub.log" || fail "the studio's refusal: $(tail -3 "$t/studio/hub.log")"
# Nor from a settings.json half edited: its first docket would fix D for life.
printf '{"fleet": {"node": "studio", "prefix": "S"}\n' >"$t/studio/settings.json"
if start studio; then fail "a new hub started from a broken settings.json"; fi
grep -q "this hub has no dockets yet, so it can't tell its prefix" "$t/studio/hub.log" || fail "the studio's refusal: $(tail -3 "$t/studio/hub.log")"
printf '{"fleet": {"node": "studio", "prefix": "S"}}\n' >"$t/studio/settings.json"
start studio || fail "the studio hub didn't start"
api "$(base studio)/api/fleet" | jq -e 'del(.fleet) == {node: "studio", prefix: "S", suffix: "studio"}' >/dev/null || fail "fleet: $(api "$(base studio)/api/fleet")"
until_ "the agent has no docket on studio" sh -c "[ -n \"\$(curl -fsS $(base studio)/api/state | jq -r '.agents[] | select(.block == \"block:agent-1\") | .docket // empty')\" ]"
SA=$(agent_docket studio)
S2=$(api -X POST "$(base studio)/api/dockets" -d '{"title": "On the Studio"}' | jq -r .docket)
[ "$SA" = "S-1" ] && [ "$S2" = "S-2" ] || fail "numbered $SA, $S2"
as studio env REX_BLOCK=block:agent-1 "$wh" note "$SA" "on the studio" >/dev/null || fail "the studio agent's note"
actors studio "$SA" | jq -e '. == ["hub@studio", "claude-code@studio"]' >/dev/null || fail "actors on $SA: $(actors studio "$SA")"
as studio "$wh" show 2 | grep "S-2" >/dev/null || fail "wh show 2 on the studio"
as studio "$wh" show s-2 | grep "S-2" >/dev/null || fail "wh show s-2"
as studio "$wh" note 2 "a bare number is S-2" | grep "S-2" >/dev/null || fail "wh note 2"
api "$(base studio)/api/state" | jq -e '.fleet.prefix == "S" and ([.dockets[].id] | all(startswith("S-")))' >/dev/null || fail "the studio's dockets: $(api "$(base studio)/api/state" | jq -c '[.dockets[].id]')"
api "$(base studio)/api/dockets/$SA" | jq -e '[.docket.agents[] | select(.on)] | length == 1 and .[0].member == null' >/dev/null || fail "the studio agent isn't its own"
as studio "$wh" verify >"$t/verify" 2>&1 || fail "verify on the studio: $(cat "$t/verify")"
[ "$(seeds studio)" = "agent-claude-code@local.seed hub.seed owner.seed " ] || fail "studio key files: $(seeds studio)"
ok "$SA and $S2 under hub@studio and claude-code@studio; wh show 2 is S-2"

step "neither writes the other's dockets"
code=$(try -X POST "$(base studio)/api/dockets/D-1/note" -d '{"body": "x"}')
[ "$code" -ge 400 ] || fail "the studio wrote D-1: $code"
code=$(try -X POST "$(base mbp)/api/dockets/S-1/note" -d '{"body": "x"}')
[ "$code" -ge 400 ] || fail "mbp wrote S-1: $code"
for h in mbp studio; do
  for d in ACME-1 S-01 s-1 D-0; do
    code=$(try -X POST "$(base $h)/api/dockets/$d/note" -d '{"body": "x"}')
    [ "$code" -ge 400 ] || fail "$h wrote $d: $code"
  done
done
api "$(base mbp)/api/state" | jq -e '[.dockets[].id] | all(startswith("D-"))' >/dev/null || fail "mbp holds another's docket"
api "$(base studio)/api/state" | jq -e '[.dockets[].id] | all(startswith("S-"))' >/dev/null || fail "the studio holds another's docket"
ok "D- on one, S- on the other, both running at once"

step "a store that numbers D- won't start as S"
stop mbp
mkdir -p "$t/stray"
cp -R "$t/mbp/home" "$t/mbp/rex.json" "$t/stray/"
cp -R "$t/pre-fleet-state" "$t/stray/state"
printf '%s' "$(mktemp -u /tmp/wh-fl.XXXX).sock" >"$t/stray/sock"
printf '%s' "$((port + 2))" >"$t/stray/port"
printf '{"fleet": {"node": "studio", "prefix": "S"}}\n' >"$t/stray/settings.json"
if start stray; then fail "the stray store started as S"; fi
grep -q "fleet.prefix is S, but this store.s dockets are numbered under D- (2 dockets)" "$t/stray/hub.log" || fail "the stray hub's refusal: $(tail -3 "$t/stray/hub.log")"
# And one written as mbp can't go back to @local.
rm -rf "$t/stray/state"
cp -R "$t/mbp/state" "$t/stray/state"
printf '{}\n' >"$t/stray/settings.json"
if start stray; then fail "a store written as mbp started as @local"; fi
grep -q "written as node mbp" "$t/stray/hub.log" || fail "the @local refusal: $(tail -3 "$t/stray/hub.log")"
start mbp || fail "mbp didn't start again"
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify at the end: $(cat "$t/verify")"
sqlite3 "$t/pre-fleet-state/wheelhouse.db" "SELECT count(*) FROM meta WHERE k = 'fleet_node'" | grep -qx 0 || fail "a refused start kept a node id"
ok "refused, with why, and nothing written; mbp starts again and verifies"

. "$here/fleet-e2e-p3.sh"

step "nothing a stand-in hub said carries this Mac's own name"
real=$(scutil --get ComputerName 2>/dev/null || true)
if [ -n "$real" ] && grep -rlF -- "$real" "$t"/*/hub.log >/dev/null 2>&1; then
  fail "a hub log names this Mac: $(grep -rlF -- "$real" "$t"/*/hub.log | tr '\n' ' ')"
fi
ok "each hub named Stand-in <node>; no hub log carries this Mac's name"

printf '\nfleet: all passed\n'
