#!/usr/bin/env bash
# Rex and Herdr together, end to end, on a scratch hub with stand-ins for
# both (scripts/fake-rex, scripts/fake-hc, scripts/fake-herdr-app). Every
# runtime scenario runs as a matrix across both Rex and Herdr (with Herdr on
# its live incremental event stream): following, identity, messaging, naming,
# hooks, approvals, denies, question pickers (digit and typed), queued
# prompts, steering, Antigravity, open/screen, starting new agents, closing
# panes, restarts, missed events, subagent prompts, failure paths, missing
# runtimes, and focus without the Herdr app. Nothing touches your Rex, your
# Herdr, GitHub, Linear, or ~/.config.
#
#   scripts/runtimes-e2e.sh               # exits non-zero on the first failure
#   KEEP_GOING=1 scripts/runtimes-e2e.sh  # run every step and report all failures
#   KEEP=1 scripts/runtimes-e2e.sh        # keep the scratch directory to look at
#   RUNTIMES_SHARD=1 scripts/runtimes-e2e.sh  # half the steps (or 2: the other
#                                         # half), as scripts/e2e.sh runs them
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(mktemp -d)
port=${PORT:-7634}
base="http://127.0.0.1:$port"
hub=""
extra_hub=""
cleanup() {
  for p in "$extra_hub" "$hub"; do
    [ -n "$p" ] || continue
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  done
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t"; fi
}
trap cleanup EXIT

shard=${RUNTIMES_SHARD:-}
case $shard in "" | 1 | 2) ;; *) echo "RUNTIMES_SHARD is 1 or 2, not \"$shard\"" >&2; exit 2 ;; esac
failures=0
failed_steps=()
current_step=""

step() { current_step="$*"; printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nthe hub log:\n' >&2
  tail -25 "$t/hub.log" >&2 || true
  if [ -n "${KEEP_GOING:-}" ]; then
    failures=$((failures + 1))
    failed_steps+=("$current_step — $*")
    return 1
  fi
  exit 1
}
run_step() {
  local title=$1 fn=$2
  step "$title"
  if [ -n "${KEEP_GOING:-}" ]; then
    "$fn" || true
  else
    "$fn"
  fi
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

# --- Two worlds ---------------------------------------------------------------
# Rex: wheelhouse/planner and api/builder. Herdr: wheelhouse/planner too (the
# same name, in the other runtime) and web/reviewer, on its live event stream.
mkdir -p "$t/home" "$t/code/api" "$t/code/web"
now_iso() { python3 -I -c 'import datetime as d; print(d.datetime.now(d.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z")'; }
now_ms() { python3 -I -c 'import time; print(int(time.time() * 1000))'; }

at=$(now_iso)
idle() { jq -nc --arg at "$1" '[{state: "idle", app: "claude-code", updated_at: $at}]'; }
jq -n --arg home "$t/home" --arg api "$t/code/api" --argjson r "$(idle "$at")" '{home: $home, pasted: [], keys: [], focused: [], restarts: 0, sessions: [
  {session_id: "session:wh", label: "wheelhouse", windows: [{window_id: "window:1", label: "planner",
    blocks: [{block_id: "block:planner-1", label: "planner", cwd: $api, process: "claude", screen: "the planner'\''s screen", records: $r}]}]},
  {session_id: "session:api", label: "api", windows: [{window_id: "window:2", label: "builder",
    blocks: [{block_id: "block:builder-2", label: "builder", cwd: $api, process: "claude", screen: "the builder'\''s screen", records: $r}]}]}]}' >"$t/rex.json"
ms=$(( $(now_ms) - 10000 ))
term() { # address space pane cwd
  jq -nc --arg a "$1" --arg s "$2" --arg p "$3" --arg c "$4" --argjson ms "$ms" '{address: $a, state: "live", cwd: $c, name: null,
    labels: {"herdr.space": $s, "herdr.tab": ($s + "." + $p), "wh.session": $s, "wh.pane": $p},
    status: {state: "idle", app: "claude-code"}, status_ms: $ms, foreground: {name: "claude", cwd: $c}, screen: ("the " + $p + "'"'"'s screen")}'
}
jq -n --argjson a "$(term t1 wheelhouse planner "$t/code/web")" --argjson b "$(term t2 web reviewer "$t/code/web")" \
  '{stream: "events", terminals: [$a, $b], sent: [], keys: [], focused: [], renamed: [], restarts: 0, n: 2}' >"$t/hc.json"

sock=$(mktemp -u /tmp/wh-rt.XXXX).sock
export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" WH_WORLD="$t/rex.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP="$here/fake-herdr-app" \
  WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" WH_REVIEW_DATA="$t/review"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_RUNTIME
"$wh" serve >"$t/hub.log" 2>&1 &
hub=$!

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
code() { curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
api "$base/api/state" >/dev/null || fail "the hub didn't start"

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
# POST an answer: answered DOCKET approve|deny|pick BODY JQ. True when the hub
# answers 200 with what JQ wants; else `said` tells what it did answer.
answered() {
  local out
  out=$(curl -sS -w '\n%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/dockets/$1/$2" -d "$3" 2>&1) || true
  answered_status=${out##*$'\n'}
  answered_body=${out%$'\n'*}
  answered_sent=$3
  [ "$answered_status" = 200 ] && jq -e "$4" >/dev/null <<<"$answered_body"
}
said() { printf 'HTTP %s: %s (sent %s)' "$answered_status" "$answered_body" "$answered_sent"; }
has() { state | jq -e "$1"; }
docket_of() { state | jq -r --arg b "$1" '.agents[] | select(.block == $b) | .docket'; }
in_rex() { env REX_BLOCK="$1" "$wh" "${@:2}"; }
# A script plays the agent here, so its hooks skip the pane's-own-agent check.
in_herdr() { env HC_TERMINAL_ID="$1" WH_HOOK_ANY_AGENT=1 "$wh" "${@:2}"; }
rex_got() { jq -e --arg b "$1" --arg x "$2" '[.pasted[] | select(.block == $b and (.text | contains($x)))] | length >= 1' "$t/rex.json"; }
# Wait for a message sent via `wh send` to finish delivery (paste + Enter on
# Rex) so a delayed `send-key enter` cannot race the next step's prompts.
msg_delivered() { # send-output
  local mid
  mid=$(sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' <<<"$1" | head -1)
  [ -n "$mid" ] && api "$base/api/messages/$mid" | jq -e '.status == "delivered"'
}
herdr_got() { jq -e --arg t "$1" --arg x "$2" '[.sent[] | select(.terminal == $t and (.text | contains($x)))] | length >= 1' "$t/hc.json"; }
edit_rex() { # jq-filter [args...]
  local f=$1; shift
  until mkdir "$t/rex.json.lock" 2>/dev/null; do sleep 0.05; done
  jq "$@" "$f" "$t/rex.json" >"$t/rex.tmp" && mv "$t/rex.tmp" "$t/rex.json"
  rmdir "$t/rex.json.lock"
}
edit_hc() { # jq-filter [args...]
  local f=$1; shift
  until mkdir "$t/hc.json.lock" 2>/dev/null; do sleep 0.05; done
  jq "$@" "$f" "$t/hc.json" >"$t/hc.tmp" && mv "$t/hc.tmp" "$t/hc.json"
  rmdir "$t/hc.json.lock"
}
set_rex() { # block jq-update-of-its-records
  edit_rex "(.sessions[].windows[].blocks[] | select(.block_id == \$b) | .records) |= $2" --arg b "$1"
}
set_herdr() { # address jq-update-of-the-terminal
  edit_hc "(.terminals[] | select(.address == \$a)) |= ($2)" --arg a "$1" --argjson ms "$(now_ms)"
}
reset_agents() {
  local iso ms_old
  iso=$(now_iso)
  ms_old=$(( $(now_ms) - 5000 ))
  edit_rex '.drop_paste_reply = false | (.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = "the builder'\''s screen" | .records = [{state: "idle", app: "claude-code", updated_at: $at}])' --arg at "$iso"
  edit_hc '.fail_get = 0 | .send_fails_after_typing = false | .send_timeout = false | .send_unreachable = 0 | (.terminals[] | select(.address == "t2")) |= (del(.records) | .screen = "the reviewer'\''s screen" | .status = {state: "idle", app: "claude-code"} | .status_ms = $ms)' --argjson ms "$ms_old"
}
pick_body() { jq -nc --arg q "$1" --argjson n "$2" --arg l "$3" --arg since "$4" '{question: $q, action: "pick", n: $n, label: $l, since: $since}'; }

# The pickers' screens, as Claude Code draws them.
boxed=$(cat "$here/../tests/fixtures/picker/rex-boxed.txt")
one=$(cat "$here/../tests/fixtures/picker/tabs.txt")
multi=$(cat "$here/../tests/fixtures/picker/multi.txt")

# --- Both runtimes ------------------------------------------------------------

step "the hub follows Rex and Herdr at once (Herdr on live event stream)"
until_ "both runtimes aren't followed" has '[.runtimes[] | select(.connected)] | length == 2'
until_ "not every agent has a docket" has '[.agents[] | select(.docket)] | length == 4'
state | jq -e '[.agents[] | {block, runtime}] | sort_by(.block) == [
  {block: "block:builder-2", runtime: "rex"}, {block: "block:planner-1", runtime: "rex"},
  {block: "herdr:t1", runtime: "herdr"}, {block: "herdr:t2", runtime: "herdr"}]' >/dev/null || fail "the agents' runtimes: $(state | jq -c '[.agents[] | {block, runtime}]')"
D_REX=$(docket_of block:builder-2) D_HERDR=$(docket_of herdr:t2)
st=$("$wh" status)
grep -q "Rex      following · 2 agents · new agents open here" <<<"$st" || fail "wh status: $st"
grep -q "Herdr    following · 2 agents" <<<"$st" || fail "wh status: $st"
ok "4 agents, 2 in each, each on a docket ($D_REX in Rex, $D_HERDR in Herdr); wh status lists both"

step "each agent knows where it is"
[ "$(in_rex block:builder-2 whoami 2>&1 | head -1)" != "" ] || fail "wh whoami in Rex says nothing"
grep -q "api/builder" <<<"$(in_rex block:builder-2 whoami)" || fail "Rex's builder: $(in_rex block:builder-2 whoami)"
grep -q "web/reviewer" <<<"$(in_herdr t2 whoami)" || fail "Herdr's reviewer: $(in_herdr t2 whoami)"
grep -q "herdr:wheelhouse/planner" <<<"$(in_herdr t1 whoami)" || fail "Herdr's planner: $(in_herdr t1 whoami)"
grep -q "rex:wheelhouse/planner" <<<"$(in_rex block:planner-1 whoami)" || fail "Rex's planner: $(in_rex block:planner-1 whoami)"
grep -q "$D_HERDR" <<<"$(in_herdr t2 brief)" || fail "wh brief in Herdr isn't $D_HERDR's"
grep -q "$D_REX" <<<"$(in_rex block:builder-2 brief)" || fail "wh brief in Rex isn't $D_REX's"
ok "api/builder, web/reviewer, and rex:/herdr:wheelhouse/planner where both have a wheelhouse; wh brief finds its docket in both"

# --- Messages across runtimes -------------------------------------------------

step "Rex to Herdr, by name"
in_rex block:builder-2 send --to reviewer "Can you look at PR #12?" >/dev/null || fail "Rex's builder couldn't send to reviewer"
until_ "the message didn't reach Herdr's reviewer" herdr_got t2 "Can you look at PR #12?"
herdr_got t2 "[wheelhouse] Message" >/dev/null || fail "no header"
herdr_got t2 "api/builder" >/dev/null || fail "the message doesn't say who it's from"
ok "typed into herdr:t2 with hc send, from api/builder"

step "Herdr to Rex, as a reply"
n=$(jq -r '[.sent[] | select(.terminal == "t2" and (.text | contains("PR #12")))][0].text | capture("Message #(?<n>[0-9]+)").n' "$t/hc.json")
[ -n "$n" ] && [ "$n" != null ] || fail "the message has no number"
in_herdr t2 reply "$n" "On it: two nits." >/dev/null || fail "Herdr's reviewer couldn't reply"
until_ "the reply didn't reach Rex's builder" rex_got block:builder-2 "On it: two nits."
until_ "no Enter after the paste" jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["enter"])] | length >= 1' "$t/rex.json"
ok "pasted into block:builder-2, then Enter"

step "the same name in both runtimes"
out=$(in_herdr t2 send --to wheelhouse/planner "which?" 2>&1) && fail "an ambiguous address was taken: $out"
echo "$out" | grep -q "rex:wheelhouse/planner" && echo "$out" | grep -q "herdr:wheelhouse/planner" || fail "the refusal doesn't name both: $out"
in_herdr t2 send --to herdr:wheelhouse/planner "To Herdr's planner" >/dev/null || fail "herdr:wheelhouse/planner wasn't taken"
in_rex block:builder-2 send --to rex:wheelhouse/planner "To Rex's planner" >/dev/null || fail "rex:wheelhouse/planner wasn't taken"
in_rex block:builder-2 send --to herdr:t2 "By its id" >/dev/null || fail "a Herdr pane id wasn't taken"
until_ "Herdr's planner didn't get its message" herdr_got t1 "To Herdr's planner"
until_ "Rex's planner didn't get its message" rex_got block:planner-1 "To Rex's planner"
until_ "the reviewer didn't get the one by id" herdr_got t2 "By its id"
rex_got block:planner-1 "To Herdr's planner" >/dev/null && fail "Herdr's message went to Rex's planner"
in_herdr t1 send --to builder "From the Herdr planner" >/dev/null || fail "a bare name across runtimes"
until_ "the bare name didn't reach Rex's builder" rex_got block:builder-2 "From the Herdr planner"
ok "refused, naming rex:wheelhouse/planner and herdr:wheelhouse/planner; each qualified one, an id, and a bare name reach the right pane"

# --- Naming and hooks, in both runtimes ---------------------------------------

step "naming a pane, in each runtime (wh name)"
in_herdr t2 name critic >/dev/null || fail "wh name in Herdr"
jq -e '.terminals[] | select(.address == "t2") | .labels["wh.pane"] == "critic"' "$t/hc.json" >/dev/null || fail "the Herdr label wasn't set"
until_ "the new Herdr name isn't followed" has '.agents[] | select(.block == "herdr:t2") | .pane == "critic"'
in_rex block:builder-2 send --to web/critic "Renamed in Herdr?" >/dev/null || fail "Rex couldn't reach Herdr's new name"
until_ "the renamed Herdr pane didn't get it" herdr_got t2 "Renamed in Herdr?"
in_rex block:builder-2 name smith >/dev/null || fail "wh name in Rex"
jq -e '.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2") | .label == "smith"' "$t/rex.json" >/dev/null || fail "the Rex block label wasn't set"
until_ "the new Rex name isn't followed" has '.agents[] | select(.block == "block:builder-2") | .pane == "smith"'
sent_out=$(in_herdr t2 send --to api/smith "Renamed in Rex?") || fail "Herdr couldn't reach Rex's new name"
until_ "the renamed Rex pane didn't get it" rex_got block:builder-2 "Renamed in Rex?"
until_ "the renamed Rex message didn't finish delivery" msg_delivered "$sent_out"
ok "web/critic in Herdr (label event), api/smith in Rex (block rename), each reached from the other"

step "a hook from a pane, in each runtime"
printf '%s' '{"session_id": "s-herdr", "prompt": "Review the retry change"}' | in_herdr t2 hook --agent claude-code UserPromptSubmit
until_ "the prompt didn't reach $D_HERDR" sh -c "curl -fsS -H 'x-wheelhouse: 1' $base/api/dockets/$D_HERDR | jq -e '.docket.title == \"Review the retry change\"'"
printf '%s' '{"session_id": "s-rex", "prompt": "Build the retry change"}' | in_rex block:builder-2 hook --agent claude-code UserPromptSubmit
until_ "the prompt didn't reach $D_REX" sh -c "curl -fsS -H 'x-wheelhouse: 1' $base/api/dockets/$D_REX | jq -e '.docket.title == \"Build the retry change\"'"
ok "$D_HERDR and $D_REX named by the prompts their hooks sent"

# --- Approvals and denies, in both runtimes -----------------------------------

step "approving a prompt, in each runtime"
# Give status_ms a distinct timestamp so we verify hc get refreshed it.
set_herdr t2 '.status = {state: "blocked", kind: "permission", app: "claude-code", msg: "Run npm test?"} | .status_ms = ($ms - 2000)'
set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"Run cargo test?\", updated_at: \"$(now_iso)\"}]"
until_ "Herdr's prompt isn't answerable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.answerable"
until_ "Rex's prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable"
# Wait for Herdr's 300ms hc get refresh to land before approving.
sleep 1
for d in "$D_HERDR" "$D_REX"; do
  seen=$(state | jq -c --arg d "$d" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  answered "$d" approve "$seen" '.answer == "approve" and .cleared' || fail "$d's approval didn't clear: $(said)"
done
jq -e '[.keys[] | select(.terminal == "t2" and .keys == ["1"])] | length == 1' "$t/hc.json" >/dev/null || fail "no 1 in Herdr"
jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["1"])] | length == 1' "$t/rex.json" >/dev/null || fail "no 1 in Rex"
# Stale prompt refused in both runtimes.
set_herdr t2 '.status = {state: "blocked", kind: "permission", app: "claude-code", msg: "rm -rf build?"} | .status_ms = $ms'
set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"rm -rf target?\", updated_at: \"$(now_iso)\"}]"
until_ "Herdr's stale prompt isn't seen" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.msg == \"rm -rf build?\""
until_ "Rex's stale prompt isn't seen" has ".dockets[] | select(.id == \"$D_REX\") | .live.msg == \"rm -rf target?\""
[ "$(code -X POST "$base/api/dockets/$D_HERDR/approve" -d '{"record": "", "updated_at": "2020-01-01T00:00:00.000Z", "msg": "Run npm test?"}')" = 409 ] || fail "a stale Herdr approval went through"
[ "$(code -X POST "$base/api/dockets/$D_REX/approve" -d '{"record": "", "updated_at": "2020-01-01T00:00:00.000Z", "msg": "Run cargo test?"}')" = 409 ] || fail "a stale Rex approval went through"
reset_agents
ok "approved with 1 in both, each read again from its runtime first; stale ones refused in both"

step "denying a prompt, in each runtime"
set_herdr t2 '.status = {state: "blocked", kind: "permission", app: "claude-code", msg: "Drop table users?"} | .status_ms = ($ms - 2000)'
set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"Drop table orders?\", updated_at: \"$(now_iso)\"}]"
until_ "Herdr's deny prompt isn't answerable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.answerable and .live.msg == \"Drop table users?\""
until_ "Rex's deny prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable and .live.msg == \"Drop table orders?\""
sleep 1
for d in "$D_HERDR" "$D_REX"; do
  seen=$(state | jq -c --arg d "$d" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  answered "$d" deny "$seen" '.answer == "deny" and .cleared' || fail "$d's deny didn't clear: $(said)"
  api "$base/api/dockets/$d" | jq -e '[.entries[] | select(.kind == "approval" and .data.decision == "deny")] | length == 1' >/dev/null || fail "$d's deny isn't on the record"
done
jq -e '[.keys[] | select(.terminal == "t2" and .keys == ["esc"])] | length == 1' "$t/hc.json" >/dev/null || fail "no esc in Herdr: $(jq -c .keys "$t/hc.json")"
jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["escape"])] | length == 1' "$t/rex.json" >/dev/null || fail "no escape in Rex: $(jq -c .keys "$t/rex.json")"
reset_agents
ok "denied with esc in Herdr and escape in Rex, both cleared and recorded"

# RUNTIMES_SHARD=1 runs the steps to here, then the pickers, steering and
# Antigravity; RUNTIMES_SHARD=2 the steps to here, then the rest. Each on a
# hub of its own, so scripts/e2e.sh runs the halves side by side; the steps
# to here rename panes the later steps address. Unset: every step, in order.
if [ "$shard" != 2 ]; then # shard 1

# --- Question pickers: digit AND typed words, in both runtimes ----------------

step "a question picker by digit and by typed words, in each runtime"

# Digit pick in Rex (plus wrong-question/moved-option/stale refusals).
edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s
  | .records = [{state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …", updated_at: $at}])' \
  --arg s "$boxed" --arg at "$(now_iso)"
until_ "Rex's question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable"
api "$base/api/dockets/$D_REX/picker" | jq -e '.picker.question | startswith("For annotated images")' >/dev/null || fail "Rex's picker wasn't read"
api "$base/api/dockets/$D_REX/picker" | jq -e '[.picker.options[] | .kind] == ["choice", "choice", "other", "chat"] and .typed' >/dev/null || fail "Rex's picker options"
keys_before=$(jq '.keys | length' "$t/rex.json")
seen=$(api "$base/api/dockets/$D_REX/picker")
question=$(jq -r .picker.question <<<"$seen") since=$(jq -r .since <<<"$seen")
[ "$since" != null ] || fail "Rex's picker came without since"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "Deploy now?" 1 "Built-in markup (Recommended)" "$since")")" = 409 ] || fail "another question was answered"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "$question" 1 "Bring your own" "$since")")" = 409 ] || fail "a moved option was picked"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "$question" 1 "Built-in markup (Recommended)" "2020-01-01T00:00:00Z")")" = 409 ] || fail "a stale question was answered"
[ "$(jq '.keys | length' "$t/rex.json")" = "$keys_before" ] || fail "a refused answer pressed a key"
q=$(pick_body "$question" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$since")
answered "$D_REX" pick "$q" '.cleared' || fail "Rex's digit pick didn't clear: $(said)"
api "$base/api/dockets/$D_REX" | jq -e '[.entries[] | select(.kind == "approval" and .data.decision == "answer" and (.body | endswith("→ Built-in markup (Recommended)")))] | length == 1' >/dev/null || fail "Rex's digit answer isn't on the record"

# Digit pick in Herdr.
edit_hc '(.terminals[] | select(.address == "t2")) |= (.screen = $s
  | .status = {state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …"} | .status_ms = ($ms - 2000))' \
  --arg s "$boxed" --argjson ms "$(now_ms)"
until_ "Herdr's digit question isn't pickable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.pickable"
sleep 1
seen=$(api "$base/api/dockets/$D_HERDR/picker")
question=$(jq -r .picker.question <<<"$seen") since=$(jq -r .since <<<"$seen")
[ "$since" != null ] || fail "Herdr's picker came without since: $seen"
q=$(pick_body "$question" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$since")
answered "$D_HERDR" pick "$q" '.cleared' || fail "Herdr's digit pick didn't clear: $(said)"
jq -e '[.keys[] | select(.terminal == "t2")] | .[-1].keys == ["1"]' "$t/hc.json" >/dev/null || fail "no 1 for the digit pick in Herdr"
api "$base/api/dockets/$D_HERDR" | jq -e '[.entries[] | select(.kind == "approval" and .data.decision == "answer" and (.body | endswith("→ Built-in markup (Recommended)")))] | length == 1' >/dev/null || fail "Herdr's digit answer isn't on the record"

# Typed words in Herdr.
edit_hc '(.terminals[] | select(.address == "t2")) |= (.screen = $s
  | .status = {state: "blocked", kind: "question", app: "claude-code", msg: "answer: Which OS?"} | .status_ms = ($ms - 2000))' \
  --arg s "$one" --argjson ms "$(now_ms)"
until_ "Herdr's typed question isn't pickable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.pickable"
sleep 1
since=$(api "$base/api/dockets/$D_HERDR/picker" | jq -r .since)
[ "$(code -X POST "$base/api/dockets/$D_HERDR/pick" -d "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "a\nb", since: $s}')")" = 409 ] || fail "two lines went into Herdr"
answered "$D_HERDR" pick "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "FreeBSD, please", since: $s}')" '.' || fail "Herdr's typed answer: $(said)"
jq -e '[.keys[] | select(.terminal == "t2")] | .[-2:] | map(.keys) == [["3"], ["ctrl+e"]]' "$t/hc.json" >/dev/null || fail "not 3 then ctrl+e in Herdr"
herdr_got t2 "FreeBSD, please" >/dev/null || fail "the words didn't go into Herdr (hc send --force)"

# Multi-question navigation keys (right/left) in Herdr.
edit_hc '(.terminals[] | select(.address == "t2")) |= (.screen = $s
  | .status = {state: "blocked", kind: "question", app: "claude-code", msg: "answer: Which tools?"} | .status_ms = ($ms - 2000))' \
  --arg s "$multi" --argjson ms "$(now_ms)"
until_ "Herdr's multi question isn't pickable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.pickable and .live.msg == \"answer: Which tools?\""
sleep 1
since=$(api "$base/api/dockets/$D_HERDR/picker" | jq -r .since)
answered "$D_HERDR" pick "$(jq -nc --arg s "$since" '{question: "Which tools?", action: "next", since: $s}')" '.' || fail "Herdr picker next: $(said)"
answered "$D_HERDR" pick "$(jq -nc --arg s "$since" '{question: "Which tools?", action: "back", since: $s}')" '.' || fail "Herdr picker back: $(said)"
jq -e '[.keys[] | select(.terminal == "t2")] | .[-2:] | map(.keys) == [["right"], ["left"]]' "$t/hc.json" >/dev/null || fail "not right then left in Herdr"

# Typed words in Rex.
edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s
  | .records = [{state: "blocked", kind: "question", app: "claude-code", msg: "answer: Which OS?", updated_at: $at}])' \
  --arg s "$one" --arg at "$(now_iso)"
until_ "Rex's typed question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable"
since=$(api "$base/api/dockets/$D_REX/picker" | jq -r .since)
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "a\nb", since: $s}')")" = 409 ] || fail "two lines went into Rex"
answered "$D_REX" pick "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "OpenBSD, please", since: $s}')" '.' || fail "Rex's typed answer: $(said)"
jq -e '[.keys[] | select(.block == "block:builder-2")] | .[-3:] | map(.keys) == [["3"], ["ctrl+e"], ["enter"]]' "$t/rex.json" >/dev/null || fail "not 3, ctrl+e, enter in Rex: $(jq -c '[.keys[] | select(.block == "block:builder-2")] | .[-3:]' "$t/rex.json")"
rex_got block:builder-2 "OpenBSD, please" >/dev/null || fail "the typed words didn't paste into Rex"
reset_agents
ok "digit and typed picks passed in both runtimes, plus right/left navigation in Herdr"

# --- Queued prompts and steering, in both runtimes ----------------------------

step "steering a working agent and queued prompts going in together, in each runtime"
# Rex
set_rex block:builder-2 "[{state: \"working\", app: \"claude-code\", updated_at: \"$(now_iso)\"}]"
until_ "Rex's builder isn't working" has ".dockets[] | select(.id == \"$D_REX\") | .live.state == \"working\""
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Use the v2 endpoint instead", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer Rex"
rex_got block:builder-2 "Use the v2 endpoint instead" >/dev/null || fail "the steer wasn't typed into Rex while it worked"
api "$base/api/dockets/$D_REX" | jq -e '[.entries[] | select(.data.steer == true)] | length == 1' >/dev/null || fail "Rex's steer isn't on the record"
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Also add a test", "queue": true}' | jq -e '.queued' >/dev/null || fail "Rex's first queue"
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Then update the changelog", "queue": true}' | jq -e '.queued' >/dev/null || fail "Rex's second queue"
rex_got block:builder-2 "Also add a test" >/dev/null && fail "a queued prompt went into Rex while it worked"
set_rex block:builder-2 "[{state: \"idle\", app: \"claude-code\", updated_at: \"$(now_iso)\"}]"
until_ "Rex's queued prompts didn't go in" rex_got block:builder-2 "Also add a test"
jq -e '[.pasted[] | select(.block == "block:builder-2" and (.text | contains("Also add a test\n\nThen update the changelog")))] | length == 1' "$t/rex.json" >/dev/null || fail "Rex's two queued prompts didn't go in together"

# Herdr
set_herdr t2 '.status = {state: "working", app: "claude-code"} | .status_ms = $ms'
until_ "Herdr's reviewer isn't working" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"working\""
api -X POST "$base/api/dockets/$D_HERDR/send" -d '{"text": "Use the v2 endpoint in Herdr", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer Herdr"
herdr_got t2 "Use the v2 endpoint in Herdr" >/dev/null || fail "the steer wasn't typed into Herdr while it worked"
api "$base/api/dockets/$D_HERDR" | jq -e '[.entries[] | select(.data.steer == true)] | length == 1' >/dev/null || fail "Herdr's steer isn't on the record"
api -X POST "$base/api/dockets/$D_HERDR/send" -d '{"text": "Then run lint", "queue": true}' | jq -e '.queued' >/dev/null || fail "Herdr's first queue"
api -X POST "$base/api/dockets/$D_HERDR/send" -d '{"text": "Then push it", "queue": true}' | jq -e '.queued' >/dev/null || fail "Herdr's second queue"
herdr_got t2 "Then run lint" >/dev/null && fail "a queued prompt went into Herdr while it worked"
set_herdr t2 '.status = {state: "idle", app: "claude-code"} | .status_ms = ($ms - 5000)'
until_ "Herdr's queued prompts didn't go in" herdr_got t2 "Then run lint"
jq -e '[.sent[] | select(.terminal == "t2" and (.text | contains("Then run lint\n\nThen push it")))] | length == 1' "$t/hc.json" >/dev/null || fail "Herdr's two queued prompts didn't go in together"
reset_agents
ok "Send now steered both runtimes mid-turn; two queued prompts went in together as one when idle"

# --- Antigravity, in both runtimes --------------------------------------------

step "Antigravity: its prompts, its picker and Send now (alt+m), in each runtime"
fx="$here/../tests/fixtures/agy"
agy_rex() {
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.records = $r | .screen = $s)' --argjson r "$1" --arg s "$(cat "$2")"
}
rec_agy() { jq -nc --arg s "$1" --arg k "$2" --arg m "$3" --arg at "$(now_iso)" '[{state: $s, app: "antigravity", updated_at: $at} + (if $k == "" then {} else {kind: $k, msg: $m} end)]'; }
rex_keys() { jq -c '[.keys[] | select(.block == "block:builder-2") | .keys]' "$t/rex.json"; }
hc_keys() { jq -c '[.keys[] | select(.terminal == "t2") | .keys]' "$t/hc.json"; }

# Rex
agy_rex "$(rec_agy blocked permission 'Approve Bash: echo three > f.txt')" "$fx/command.txt"
until_ "Rex Antigravity's prompt isn't answerable" has ".dockets[] | select(.live.block == \"block:builder-2\") | .live.answerable and .live.app == \"agy\""
D_AGY=$(docket_of block:builder-2)
live_of() { state | jq -c --arg d "$1" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}'; }
answered "$D_AGY" approve "$(live_of "$D_AGY")" '.answer == "approve" and .cleared' || fail "Rex Antigravity's command wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["1"]' >/dev/null || fail "not 1 for Rex Antigravity command"
agy_rex "$(rec_agy blocked permission 'Trust this folder?')" "$fx/trust.txt"
until_ "Rex Antigravity's trust prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Trust this folder?\""
answered "$D_AGY" approve "$(live_of "$D_AGY")" '.answer == "approve"' || fail "Rex folder wasn't trusted: $(said)"
rex_keys | jq -e '.[-1] == ["enter"]' >/dev/null || fail "not Enter for Rex folder"
n=$(rex_keys | jq length)
agy_rex "$(rec_agy blocked permission 'Approve Bash: ls')" "$fx/multi.txt"
until_ "Rex Antigravity's unknown prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Approve Bash: ls\""
[ "$(code -X POST "$base/api/dockets/$D_AGY/approve" -d "$(live_of "$D_AGY")")" = 409 ] || fail "Rex unknown prompt was approved"
[ "$(rex_keys | jq length)" = "$n" ] || fail "a key went into Rex for unknown prompt"
agy_rex "$(rec_agy blocked question 'Which pets do you like?')" "$fx/last.txt"
until_ "Rex Antigravity's question isn't pickable" has ".dockets[] | select(.id == \"$D_AGY\") | .live.pickable"
seen=$(api "$base/api/dockets/$D_AGY/picker")
jq -e '.picker.question == "Which size?" and ([.picker.options[] | .kind] == ["choice", "choice", "other"]) and .typed' <<<"$seen" >/dev/null || fail "Rex Antigravity picker"
answered "$D_AGY" pick "$(pick_body "Which size?" 2 Large "$(jq -r .since <<<"$seen")")" '.did == "Which size? → Large"' || fail "Rex Antigravity pick: $(said)"
rex_keys | jq -e '.[-1] == ["2"]' >/dev/null || fail "not 2 for Large in Rex"
agy_rex "$(rec_agy working '' '')" "$fx/queued.txt"
until_ "Rex Antigravity isn't working" has ".dockets[] | select(.id == \"$D_AGY\") | .live.state == \"working\" and .live.steer"
api -X POST "$base/api/dockets/$D_AGY/send" -d '{"text": "Also include the word BANANA", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer Rex Antigravity"
rex_got block:builder-2 "Also include the word BANANA" >/dev/null || fail "Rex Antigravity steer wasn't typed"
rex_keys | jq -e '.[-2:] == [["enter"], ["alt+m"]]' >/dev/null || fail "not Enter then Alt+M in Rex"

# Herdr
agy_hc() { # state kind msg screen-file
  local st=$1 kind=$2 msg=$3 file=$4
  edit_hc '(.terminals[] | select(.address == "t2")) |= (.screen = $s | .status = ({state: $st, app: "agy"} + (if $k == "" then {} else {kind: $k, msg: $m} end)) | .status_ms = ($ms - 2000))' \
    --arg st "$st" --arg k "$kind" --arg m "$msg" --arg s "$(cat "$file")" --argjson ms "$(now_ms)"
}
agy_hc blocked permission "Approve Bash: echo three > f.txt" "$fx/command.txt"
until_ "Herdr Antigravity's prompt isn't answerable" has ".dockets[] | select(.live.block == \"herdr:t2\") | .live.answerable and .live.app == \"agy\""
D_AGY_HC=$(docket_of herdr:t2)
sleep 1
answered "$D_AGY_HC" approve "$(live_of "$D_AGY_HC")" '.answer == "approve" and .cleared' || fail "Herdr Antigravity's command wasn't approved: $(said)"
hc_keys | jq -e '.[-1] == ["1"]' >/dev/null || fail "not 1 for Herdr Antigravity command"
agy_hc blocked permission "Trust this folder?" "$fx/trust.txt"
until_ "Herdr Antigravity's trust prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY_HC\") | .live.msg == \"Trust this folder?\""
sleep 1
answered "$D_AGY_HC" approve "$(live_of "$D_AGY_HC")" '.answer == "approve"' || fail "Herdr folder wasn't trusted: $(said)"
hc_keys | jq -e '.[-1] == ["enter"]' >/dev/null || fail "not Enter for Herdr folder"
agy_hc working "" "" "$fx/queued.txt"
until_ "Herdr Antigravity isn't working" has ".dockets[] | select(.id == \"$D_AGY_HC\") | .live.state == \"working\" and .live.steer and .live.app == \"agy\""
api -X POST "$base/api/dockets/$D_AGY_HC/send" -d '{"text": "Also include BANANA in Herdr", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer Herdr Antigravity"
herdr_got t2 "Also include BANANA in Herdr" >/dev/null || fail "Herdr Antigravity steer wasn't typed"
hc_keys | jq -e '.[-1] == ["alt+m"]' >/dev/null || fail "not Alt+M in Herdr: $(hc_keys)"
reset_agents
until_ "Rex didn't return to claude-code" has '.agents[] | select(.block == "block:builder-2" and .app == "claude-code" and .docket)'
until_ "Herdr didn't return to claude-code" has '.agents[] | select(.block == "herdr:t2" and .app == "claude-code" and .docket)'
D_REX=$(docket_of block:builder-2)
D_HERDR=$(docket_of herdr:t2)
ok "Antigravity command (1), trust (enter), picker (2) and Send now (alt+m) passed in both runtimes"

fi # shard 1
if [ "$shard" != 1 ]; then # shard 2

# --- Showing and reading a pane, in both runtimes -----------------------------

step "showing (/open) and reading (/screen) a pane, in each runtime"
api -X POST "$base/api/dockets/$D_HERDR/open" >/dev/null || fail "open in Herdr"
jq -e '.focused == ["t2"]' "$t/hc.json" >/dev/null || fail "the Herdr app wasn't asked to show t2"
api -X POST "$base/api/dockets/$D_REX/open" >/dev/null || fail "open in Rex"
jq -e '.focused == ["block:builder-2"]' "$t/rex.json" >/dev/null || fail "Rex wasn't asked to show the builder"
api "$base/api/dockets/$D_HERDR/screen" | jq -e '.text == "the reviewer'"'"'s screen" and .live.runtime == "herdr"' >/dev/null || fail "Herdr's screen"
api "$base/api/dockets/$D_REX/screen" | jq -e '.text == "the builder'"'"'s screen" and .live.runtime == "rex"' >/dev/null || fail "Rex's screen: $(api "$base/api/dockets/$D_REX/screen")"
ok "open and screen verified in both Herdr and Rex"

# --- New agents ---------------------------------------------------------------

step "new agents open in the runtime Settings picks"
api "$base/api/settings" | jq -e '.runtime.value == "rex"' >/dev/null || fail "default runtime wasn't rex with both installed"
api -X POST "$base/api/settings" -d '{"runtime": "herdr"}' | jq -e '.runtime.value == "herdr"' >/dev/null || fail "the runtime didn't change"
[ "$(code -X POST "$base/api/settings" -d '{"runtime": "tmux"}')" = 400 ] || fail "a runtime that isn't one was taken"
in_rex block:builder-2 start -C "$t/code/web" "Write the changelog" >/dev/null || fail "wh start from Rex"
until_ "the new agent isn't a Herdr terminal" jq -e '[.terminals[] | select(.labels["wh.session"] == "wheelhouse" and .labels.wh == "1")] | length == 1' "$t/hc.json"
herdr_new=$(jq -r '[.terminals[] | select(.labels.wh == "1")][0].address' "$t/hc.json")
until_ "it has no docket" has ".agents[] | select(.block == \"herdr:$herdr_new\") | .docket"
api -X POST "$base/api/settings" -d '{"runtime": "rex"}' | jq -e '.runtime.value == "rex"' >/dev/null || fail "the runtime didn't switch to Rex"
in_herdr t2 start -C "$t/code/api" "Bump the version" >/dev/null || fail "wh start from Herdr"
until_ "the next one isn't in Rex's wheelhouse" jq -e '[.sessions[] | select(.label == "wheelhouse") | .windows[].blocks[]] | length == 2' "$t/rex.json"
until_ "Rex's new agent isn't followed" has '[.agents[] | select(.runtime == "rex")] | length == 3'
api -X POST "$base/api/settings" -d '{"runtime": "herdr"}' >/dev/null || fail "the runtime didn't go back to Herdr"
api -X POST "$base/api/settings" -d '{"runtime": null}' | jq -e '.runtime.value == "rex"' >/dev/null || fail "clearing runtime didn't return to default Rex"
ok "started from a Rex pane into Herdr (herdr:$herdr_new via created event), then from a Herdr pane into Rex, and null reverted to Rex, the default"

# --- Losing a pane, missed events, restarts -----------------------------------

step "a pane closes in each runtime; the other runtime's agents carry on"
edit_hc '.terminals |= [.[] | select(.address != "t1")]'
until_ "Herdr's planner wasn't released" has '[.agents[] | select(.block == "herdr:t1")] | length == 0'
has '[.agents[] | select(.runtime == "rex")] | length == 3' >/dev/null || fail "Rex's agents changed"
edit_rex '(.sessions[].windows[]).blocks |= [.[] | select(.block_id != "block:planner-1")]'
until_ "Rex's planner wasn't released" has '[.agents[] | select(.block == "block:planner-1")] | length == 0'
has '[.agents[] | select(.runtime == "herdr")] | length == 2' >/dev/null || fail "Herdr's agents changed"
ok "herdr:t1 went (removed event) and block:planner-1 went; the other runtime stayed untouched each time"

step "Herdr missed event triggers a snapshot resync"
before=$(grep -c "following Herdr" "$t/hub.log")
edit_hc '.missed = true'
until_ "hub didn't log hc missed events" grep -q "hc missed events" "$t/hub.log"
until_ "hub didn't follow Herdr again after missed" sh -c "[ \$(grep -c 'following Herdr' '$t/hub.log') -gt $before ]"
until_ "Herdr isn't connected after missed" has '.runtimes[] | select(.name == "herdr") | .connected'
jq -e '.missed == false' "$t/hc.json" >/dev/null || fail "missed wasn't reset after sending once"
ok "missed event resynced Herdr from a fresh snapshot and cleared itself"

step "each runtime restarts; the hub follows it again"
before=$(grep -c "following Herdr" "$t/hub.log")
edit_hc '.restarts += 1'
until_ "it didn't say it lost Herdr" grep -q "lost Herdr" "$t/hub.log"
until_ "it didn't follow Herdr again" sh -c "[ \$(grep -c 'following Herdr' '$t/hub.log') -gt $before ]"
until_ "Herdr isn't connected again" has '.runtimes[] | select(.name == "herdr") | .connected'
in_rex block:builder-2 send --to web/critic "Still there in Herdr?" >/dev/null || fail "Herdr's pane after restart"
until_ "Herdr message after restart didn't arrive" herdr_got t2 "Still there in Herdr?"
has '[.agents[] | select(.runtime == "rex")] | length == 2' >/dev/null || fail "Rex's agents changed while Herdr restarted"

before=$(grep -c "following Rex" "$t/hub.log")
edit_rex '.restarts += 1'
until_ "it didn't say it lost Rex" grep -q "lost Rex" "$t/hub.log"
until_ "it didn't follow Rex again" sh -c "[ \$(grep -c 'following Rex' '$t/hub.log') -gt $before ]"
until_ "Rex isn't connected again" has '.runtimes[] | select(.name == "rex") | .connected'
sent_out=$(in_herdr t2 send --to api/smith "Still there in Rex?") || fail "Rex's pane after restart"
until_ "Rex message after restart didn't arrive" rex_got block:builder-2 "Still there in Rex?"
until_ "Rex message after restart didn't finish delivery" msg_delivered "$sent_out"
has '[.agents[] | select(.runtime == "herdr")] | length == 2' >/dev/null || fail "Herdr's agents changed while Rex restarted"
ok "both Herdr and Rex lost, followed again, and reachable; the other runtime untouched"

step "fake-hc validates key names (PB-9 stand-in)"
keys_before=$(jq '.keys | length' "$t/hc.json")
for bad in escape return meta+m bogus; do
  out=$(WH_HC_WORLD="$t/hc.json" "$here/fake-hc" keys t2 "$bad" --json 2>&1) && fail "fake-hc accepted invalid key: $bad"
  grep -q "invalid_key" <<<"$out" || fail "fake-hc didn't report invalid_key for $bad: $out"
done
[ "$(jq '.keys | length' "$t/hc.json")" = "$keys_before" ] || fail "rejected keys were still recorded"
ok "fake-hc rejected escape, return, meta+m and bogus without recording them"

# --- Subagent prompts: Rex baseline (passes) ----------------------------------

step_subagent_rex() {
  local iso
  iso=$(now_iso)
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.records = [
    {state: "working", app: "claude-code", updated_at: $at},
    {id: "sub1", state: "blocked", kind: "permission", app: "claude-code", msg: "Run subagent ls?", updated_at: $at}
  ])' --arg at "$iso"
  until_ "Rex subagent prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable and .live.record == \"sub1\"" || { reset_agents; return 1; }
  local pasted_before
  pasted_before=$(jq '.pasted | length' "$t/rex.json")
  [ "$(code -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Steer over Rex subagent", "queue": true, "steer": true}')" = 409 ] || { reset_agents; fail "Send now didn't refuse while Rex subagent waited"; return 1; }
  [ "$(jq '.pasted | length' "$t/rex.json")" = "$pasted_before" ] || { reset_agents; fail "Send now pasted while Rex subagent waited"; return 1; }
  local seen
  seen=$(state | jq -c --arg d "$D_REX" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  answered "$D_REX" approve "$seen" '.answer == "approve" and .cleared' || { local why; why=$(said); reset_agents; fail "Rex subagent permission prompt wasn't approved: $why"; return 1; }

  iso=$(now_iso)
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s | .records = [
    {state: "working", app: "claude-code", updated_at: $at},
    {id: "sub2", state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …", updated_at: $at}
  ])' --arg s "$boxed" --arg at "$iso"
  until_ "Rex subagent question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable and .live.record == \"sub2\"" || { reset_agents; return 1; }
  seen=$(api "$base/api/dockets/$D_REX/picker")
  jq -e '.picker != null and .since != null' <<<"$seen" >/dev/null || { reset_agents; fail "Rex subagent picker wasn't read: $seen"; return 1; }
  local q
  q=$(pick_body "$(jq -r .picker.question <<<"$seen")" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$(jq -r .since <<<"$seen")")
  answered "$D_REX" pick "$q" '.cleared' || { local why; why=$(said); reset_agents; fail "Rex subagent picker wasn't answered: $why"; return 1; }
  reset_agents
  ok "Rex subagent prompt: Send now refused, permission approved, and question picked"
}
run_step "a subagent's prompt in Rex (Send now refused, approve, picker)" step_subagent_rex

# --- Not-installed helper (runs a dedicated scratch hub) ----------------------

with_extra_hub() { # subdir env-args... -- fn
  local name=$1; shift
  local sub="$t/$name"
  local eport=$((port + 1))
  local ebase="http://127.0.0.1:$eport"
  local esock
  esock=$(mktemp -u /tmp/wh-rt-ex.XXXX).sock
  mkdir -p "$sub/home" "$sub/state"
  cp "$t/rex.json" "$sub/rex.json"
  cp "$t/hc.json" "$sub/hc.json"
  local env_args=()
  while [ $# -gt 0 ] && [ "$1" != -- ]; do
    env_args+=("$1")
    shift
  done
  shift
  local fn=$1
  env HOME="$sub/home" USER=you WH_STATE="$sub/state" WH_SOCKET="$esock" WH_HTTP="127.0.0.1:$eport" \
    WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
    WH_REX="$here/fake-rex" WH_WORLD="$sub/rex.json" \
    WH_HC="$here/fake-hc" WH_HC_WORLD="$sub/hc.json" WH_HERDR_APP="$here/fake-herdr-app" \
    WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$sub/build" WH_REVIEW_DATA="$sub/review" \
    "${env_args[@]}" "$wh" serve >"$sub/hub.log" 2>&1 &
  extra_hub=$!
  for _ in $(seq 60); do api "$ebase/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
  local rc=0
  "$fn" "$ebase" "$sub/hub.log" || rc=$?
  kill "$extra_hub" 2>/dev/null || true
  wait "$extra_hub" 2>/dev/null || true
  extra_hub=""
  rm -f "$esock"
  return "$rc"
}

step_herdr_not_installed() {
  check_hc_missing() {
    local ebase=$1 elog=$2
    for _ in $(seq 40); do
      api "$ebase/api/state" | jq -e '.runtimes[] | select(.name == "rex") | .connected' >/dev/null 2>&1 && break
      sleep 0.25
    done
    sleep 3
    api "$ebase/api/state" | jq -e '.runtimes[] | select(.name == "herdr") | (.installed == false and .connected == false and .error == null and .agents == 0)' >/dev/null || { fail "Herdr not-installed state: $(api "$ebase/api/state" | jq -c '.runtimes')"; return 1; }
    api "$ebase/api/state" | jq -e '[.agents[] | select(.runtime == "rex") | .stale] | length > 0 and all(. == false)' >/dev/null || { fail "Rex panes didn't stay live when Herdr wasn't installed"; return 1; }
    api "$ebase/api/settings" | jq -e '.runtime.value == "rex"' >/dev/null || { fail "default runtime didn't fall back to rex when Herdr wasn't installed: $(api "$ebase/api/settings" | jq -c '.runtime')"; return 1; }
    api "$ebase/api/settings/schema" | jq -e '.settings[] | select(.key == "runtime") | (.default == "rex" and .value == "rex" and .source == "default")' >/dev/null || { fail "schema runtime fallback wrong when Herdr missing"; return 1; }
    [ "$(grep -c "lost Herdr" "$elog" || true)" = 0 ] || { fail "missing Herdr logged lost Herdr: $(grep 'lost Herdr' "$elog")"; return 1; }
    ok "missing Herdr shows installed:false, error:null, 0 agents, falls back default runtime to rex, stays quiet, and Rex panes stay live"
  }
  with_extra_hub no-herdr WH_HC="$t/no-such-hc" -- check_hc_missing
}
run_step "Herdr not installed: quiet, installed:false" step_herdr_not_installed

# --- Parity-bug scenarios (prove PB-7, PB-8, PB-2, PB-6, PB-1, PB-10, PB-12) --

step_subagent_herdr_steer() {
  local iso ms_now
  iso=$(now_iso) ms_now=$(now_ms)
  edit_hc '(.terminals[] | select(.address == "t2")) |= (.records = [
    {id: "", state: "working", app: "claude-code", status_ms: $ms},
    {id: "sub1", state: "blocked", kind: "permission", app: "claude-code", msg: "Run Herdr subagent ls?", updated_at: $at}
  ])' --arg at "$iso" --argjson ms "$ms_now"
  until_ "Herdr subagent prompt isn't answerable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.answerable and .live.record == \"sub1\"" || { reset_agents; return 1; }
  local sent_before
  sent_before=$(jq '.sent | length' "$t/hc.json")
  local sc
  sc=$(code -X POST "$base/api/dockets/$D_HERDR/send" -d '{"text": "Steer over Herdr subagent", "queue": true, "steer": true}')
  if [ "$sc" != 409 ] || [ "$(jq '.sent | length' "$t/hc.json")" != "$sent_before" ]; then
    reset_agents
    fail "PB-7: Send now did not refuse while Herdr subagent waited (HTTP $sc, sent before=$sent_before after=$(jq '.sent | length' "$t/hc.json"))"
    return 1
  fi
  reset_agents
  until_ "t2 didn't settle to idle after Herdr subagent steer" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"idle\"" || return 1
  ok "Send now refused while Herdr subagent waited (PB-7)"
}
run_step "Herdr subagent prompt: Send now must refuse (PB-7)" step_subagent_herdr_steer

step_subagent_herdr_approve() {
  local iso ms_now
  iso=$(now_iso) ms_now=$(now_ms)
  edit_hc '(.terminals[] | select(.address == "t2")) |= (.records = [
    {id: "", state: "working", app: "claude-code", status_ms: $ms},
    {id: "sub1", state: "blocked", kind: "permission", app: "claude-code", msg: "Approve Herdr subagent?", updated_at: $at}
  ])' --arg at "$iso" --argjson ms "$ms_now"
  until_ "Herdr subagent permission isn't answerable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.answerable and .live.record == \"sub1\" and .live.msg == \"Approve Herdr subagent?\"" || { reset_agents; return 1; }
  sleep 1
  local seen out
  seen=$(state | jq -c --arg d "$D_HERDR" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  out=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/dockets/$D_HERDR/approve" -d "$seen")
  if ! jq -e '.answer == "approve" and .cleared' <<<"$out" >/dev/null 2>&1; then
    reset_agents
    fail "PB-8: Herdr subagent permission approval failed: $out"
    return 1
  fi
  reset_agents
  until_ "t2 didn't settle to idle after Herdr subagent approve" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"idle\"" || return 1
  ok "Herdr subagent permission prompt approved and cleared (PB-8)"
}
run_step "Herdr subagent prompt: approve permission (PB-8)" step_subagent_herdr_approve

step_subagent_herdr_picker() {
  local iso ms_now
  iso=$(now_iso) ms_now=$(now_ms)
  edit_hc '(.terminals[] | select(.address == "t2")) |= (.screen = $s | .records = [
    {id: "", state: "working", app: "claude-code", status_ms: $ms},
    {id: "sub2", state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …", updated_at: $at}
  ])' --arg s "$boxed" --arg at "$iso" --argjson ms "$ms_now"
  until_ "Herdr subagent question isn't pickable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.pickable and .live.record == \"sub2\"" || { reset_agents; return 1; }
  sleep 1
  local seen q out
  seen=$(api "$base/api/dockets/$D_HERDR/picker")
  if ! jq -e '.picker != null and .since != null' <<<"$seen" >/dev/null 2>&1; then
    reset_agents
    fail "PB-8: Herdr subagent picker wasn't read: $seen"
    return 1
  fi
  q=$(pick_body "$(jq -r .picker.question <<<"$seen")" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$(jq -r .since <<<"$seen")")
  out=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/dockets/$D_HERDR/pick" -d "$q")
  if ! jq -e '.cleared' <<<"$out" >/dev/null 2>&1; then
    reset_agents
    fail "PB-8: Herdr subagent picker didn't clear: $out"
    return 1
  fi
  reset_agents
  ok "Herdr subagent question picker read and answered (PB-8)"
}
run_step "Herdr subagent prompt: answer question picker (PB-8)" step_subagent_herdr_picker

step_fail_get_then_approve() {
  # Drain any pending 300ms hc get refresh from the previous step so fail_get=1
  # is deterministically consumed by this blocked status event alone.
  reset_agents
  until_ "t2 didn't settle to idle before fail_get" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"idle\"" || return 1
  sleep 1
  local ms_old
  ms_old=$(( $(now_ms) - 10000 ))
  edit_hc '.fail_get = 1 | (.terminals[] | select(.address == "t2")) |= (del(.records) | .status = {state: "blocked", kind: "permission", app: "claude-code", msg: "Approve after fail_get?"} | .status_ms = $ms)' --argjson ms "$ms_old"
  until_ "Herdr fail_get prompt isn't answerable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.answerable and .live.msg == \"Approve after fail_get?\"" || { reset_agents; return 1; }
  until_ "first hc get didn't fail" jq -e '(.fail_get // 0) == 0' "$t/hc.json" || { reset_agents; return 1; }
  # Give a retrying follower time to refresh status_ms from hc get.
  sleep 2
  local seen out
  seen=$(state | jq -c --arg d "$D_HERDR" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  out=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/dockets/$D_HERDR/approve" -d "$seen")
  if ! jq -e '.answer == "approve" and .cleared' <<<"$out" >/dev/null 2>&1; then
    reset_agents
    fail "PB-2: approve after transient hc get failure failed: $out"
    return 1
  fi
  reset_agents
  ok "hc get refresh retried after failure and approval succeeded (PB-2)"
}
run_step "Herdr fail_get, then approve (PB-2)" step_fail_get_then_approve

step_send_fails_after_typing() {
  reset_agents
  until_ "t2 isn't idle" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"idle\"" || return 1
  sleep 2.5
  edit_hc '.send_fails_after_typing = true'
  local res mid status copies
  res=$(in_rex block:builder-2 send --to web/critic "Deliver once only" 2>&1) || { reset_agents; fail "couldn't queue message: $res"; return 1; }
  mid=$(sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' <<<"$res" | head -1)
  [ -n "$mid" ] || { reset_agents; fail "couldn't parse message id from: $res"; return 1; }
  # Wait for delivery attempt(s): either marked failed or duplicated.
  for _ in $(seq 30); do
    status=$(api "$base/api/messages/$mid" | jq -r .status)
    copies=$(jq '[.sent[] | select(.terminal == "t2" and (.text | contains("Deliver once only")))] | length' "$t/hc.json")
    if [ "$status" = failed ] || [ "$copies" -gt 1 ]; then
      break
    fi
    sleep 0.5
  done
  # Wait past SETTLE to make sure a failed-after-typing message is never retried.
  sleep 3.5
  local msg_json err_text
  msg_json=$(api "$base/api/messages/$mid")
  status=$(jq -r .status <<<"$msg_json")
  err_text=$(sqlite3 "$t/state/wheelhouse.db" "SELECT COALESCE(why, '') FROM messages WHERE id = $mid")
  copies=$(jq '[.sent[] | select(.terminal == "t2" and (.text | contains("Deliver once only")))] | length' "$t/hc.json")
  reset_agents
  if [ "$status" != failed ] || [ "$copies" != 1 ]; then
    fail "PB-6: send_fails_after_typing left $copies copies and status=$status (expected 1 copy and status=failed)"
    return 1
  fi
  if ! grep -q "may have been typed" <<<"$err_text"; then
    fail "PB-6: failed message error should honestly say it may have been typed, got: $err_text"
    return 1
  fi
  ok "failed-after-typing send left exactly 1 copy and marked message #$mid failed with honest error (PB-6)"
}
run_step "Herdr send fails after typing: one copy, marked failed (PB-6)" step_send_fails_after_typing

step_rex_paste_drops_reply() {
  reset_agents
  until_ "builder-2 isn't idle" has ".dockets[] | select(.id == \"$D_REX\") | .live.state == \"idle\"" || return 1
  sleep 2.5
  edit_rex '.drop_paste_reply = true'
  local res mid status copies
  res=$(in_herdr t2 send --to api/smith "Rex deliver once only" 2>&1) || { reset_agents; fail "couldn't queue message to Rex: $res"; return 1; }
  mid=$(sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' <<<"$res" | head -1)
  [ -n "$mid" ] || { reset_agents; fail "couldn't parse message id from: $res"; return 1; }
  for _ in $(seq 30); do
    status=$(api "$base/api/messages/$mid" | jq -r .status)
    copies=$(jq '[.pasted[] | select(.block == "block:builder-2" and (.text | contains("Rex deliver once only")))] | length' "$t/rex.json")
    if [ "$status" = failed ] || [ "$copies" -gt 1 ]; then
      break
    fi
    sleep 0.5
  done
  sleep 3.5
  local msg_json err_text
  msg_json=$(api "$base/api/messages/$mid")
  status=$(jq -r .status <<<"$msg_json")
  err_text=$(sqlite3 "$t/state/wheelhouse.db" "SELECT COALESCE(why, '') FROM messages WHERE id = $mid")
  copies=$(jq '[.pasted[] | select(.block == "block:builder-2" and (.text | contains("Rex deliver once only")))] | length' "$t/rex.json")
  reset_agents
  if [ "$status" != failed ] || [ "$copies" != 1 ]; then
    fail "Rex drop_paste_reply left $copies copies and status=$status (expected 1 copy and status=failed)"
    return 1
  fi
  if ! grep -q "may have been typed" <<<"$err_text"; then
    fail "Rex dropped paste reply should say it may have been typed, got: $err_text"
    return 1
  fi
  ok "Rex dropped paste reply left exactly 1 copy and marked message #$mid failed with honest error"
}
run_step "Rex paste drops reply: one copy, marked failed" step_rex_paste_drops_reply

step_send_unreachable_retries() {
  reset_agents
  until_ "t2 isn't idle before send_unreachable" has ".dockets[] | select(.id == \"$D_HERDR\") | .live.state == \"idle\"" || return 1
  sleep 2.5
  edit_hc '.send_unreachable = 2'
  local res mid status copies
  res=$(in_rex block:builder-2 send --to web/critic "Deliver after core returns" 2>&1) || { reset_agents; fail "couldn't queue message: $res"; return 1; }
  mid=$(sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' <<<"$res" | head -1)
  [ -n "$mid" ] || { reset_agents; fail "couldn't parse message id from: $res"; return 1; }
  for _ in $(seq 30); do
    status=$(api "$base/api/messages/$mid" | jq -r .status)
    if [ "$status" = delivered ] || [ "$status" = failed ]; then
      break
    fi
    sleep 0.5
  done
  status=$(api "$base/api/messages/$mid" | jq -r .status)
  copies=$(jq '[.sent[] | select(.terminal == "t2" and (.text | contains("Deliver after core returns")))] | length' "$t/hc.json")
  local rem
  rem=$(jq '.send_unreachable // 0' "$t/hc.json")
  reset_agents
  if [ "$status" != delivered ] || [ "$copies" != 1 ] || [ "$rem" != 0 ]; then
    fail "PB-6: send_unreachable expected status=delivered, copies=1, rem=0; got status=$status, copies=$copies, rem=$rem"
    return 1
  fi
  ok "unreachable hc send retried twice and delivered message #$mid exactly once when core returned (PB-6)"
}
run_step "Herdr send unreachable retries and delivers once (PB-6)" step_send_unreachable_retries

# Traffic (GET /api/traffic) shows the messages just delivered across
# runtimes, Rex to Herdr, and reading it, or one message whole, changes nothing.
step_traffic_reads_only() {
  local tr mid row before after one cur again
  tr=$(api "$base/api/traffic?window=3600") || { fail "GET /api/traffic failed"; return 1; }
  mid=$(jq -r '[.messages[] | select(.from_block == "block:builder-2" and .to_block == "herdr:t2" and .status == "delivered")][0].id // empty' <<<"$tr")
  [ -n "$mid" ] || { fail "Traffic doesn't show a delivered message from block:builder-2 to herdr:t2: $(jq -c '[.messages[] | {id, from_block, to_block, status}]' <<<"$tr")"; return 1; }
  row=$(jq -c --argjson m "$mid" '.messages[] | select(.id == $m) | {from_app, to_app, size, has_body: has("body")}' <<<"$tr")
  if ! jq -e '.size > 0 and (.has_body | not) and .to_app != null' <<<"$row" >/dev/null; then
    fail "Traffic's row for #$mid should carry an excerpt and size, an app, and no body; got $row"
    return 1
  fi
  before=$(sqlite3 "$t/state/wheelhouse.db" "SELECT status || '|' || updated_at FROM messages WHERE id = $mid")
  one=$(api "$base/api/traffic/messages/$mid") || { fail "GET /api/traffic/messages/$mid failed"; return 1; }
  jq -e '.body | length > 0' <<<"$one" >/dev/null || { fail "one message from Traffic has no body: $one"; return 1; }
  # Asked as the receiver's own pane (?block=), which is what marks a message read in /api/messages/N.
  api "$base/api/traffic/messages/$mid?block=herdr:t2" >/dev/null || { fail "GET /api/traffic/messages/$mid?block=herdr:t2 failed"; return 1; }
  after=$(sqlite3 "$t/state/wheelhouse.db" "SELECT status || '|' || updated_at FROM messages WHERE id = $mid")
  [ "$before" = "$after" ] || { fail "reading #$mid in Traffic changed it: $before -> $after"; return 1; }
  # From its cursor on (inclusive: rows at the cursor's own millisecond come
  # back, so none is missed), nothing has changed since the first read.
  cur=$(jq -r .cursor <<<"$tr")
  again=$(api "$base/api/traffic?window=3600&after=$(jq -rn --arg c "$cur" '$c | @uri')") || { fail "GET /api/traffic?after= failed"; return 1; }
  local moved
  moved=$(jq -c --argjson was "$tr" '[.messages[] | . as $m | select(($was.messages[] | select(.id == $m.id) | [.status, .updated_at]) != [$m.status, $m.updated_at])] | map(.id)' <<<"$again")
  [ "$moved" = "[]" ] || { fail "messages changed while only Traffic read them: $moved"; return 1; }
  [ "$(jq '[.messages[] | select(.updated_at < $c)] | length' --arg c "$cur" <<<"$again")" = 0 ] || { fail "an after-read returned rows from before its cursor"; return 1; }
  [ "$(code "$base/api/traffic?after=1%27%20OR%201=1")" = 400 ] || { fail "a bad Traffic cursor wasn't refused with 400"; return 1; }
  [ "$(code "$base/api/traffic/bodies/$mid")" = 404 ] || { fail "an unknown Traffic kind wasn't 404"; return 1; }
  ok "Traffic shows #$mid, Rex to Herdr, delivered; reading it whole left it as it was"
}
run_step "Traffic shows delivered messages and changes nothing" step_traffic_reads_only

step_rex_not_installed() {
  check_rex_missing() {
    local ebase=$1 elog=$2
    for _ in $(seq 40); do
      api "$ebase/api/state" | jq -e '.runtimes[] | select(.name == "herdr") | .connected' >/dev/null 2>&1 && break
      sleep 0.25
    done
    sleep 4
    local rt_json lost_n
    rt_json=$(api "$ebase/api/state" | jq -c '.runtimes[] | select(.name == "rex")')
    lost_n=$(grep -c "lost Rex" "$elog" || true)
    if ! jq -e '.installed == false and .connected == false and .error == null and .agents == 0' <<<"$rt_json" >/dev/null 2>&1 || [ "$lost_n" != 0 ]; then
      fail "PB-1: missing Rex wasn't quiet (state=$rt_json, lost_lines=$lost_n)"
      return 1
    fi
    ok "missing Rex shows installed:false, error:null, 0 agents, and stays quiet (PB-1)"
  }
  with_extra_hub no-rex WH_REX="$t/no-such-rex" -- check_rex_missing
}
run_step "Rex not installed: quiet, installed:false (PB-1)" step_rex_not_installed

step_focus_without_herdr_app() {
  check_no_app() {
    local ebase=$1 _elog=$2
    for _ in $(seq 40); do
      api "$ebase/api/state" | jq -e '[.agents[] | select(.runtime == "herdr" and .docket)] | length >= 1' >/dev/null 2>&1 && break
      sleep 0.25
    done
    local d resp sc body
    d=$(api "$ebase/api/state" | jq -r '[.agents[] | select(.runtime == "herdr" and .docket)][0].docket')
    resp=$(curl -sS -w '\n%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$ebase/api/dockets/$d/open")
    sc=$(tail -1 <<<"$resp")
    body=$(sed '$d' <<<"$resp")
    if [ "$sc" = 200 ] || { [ "$sc" = 409 ] && grep -q "hc attach" <<<"$body"; }; then
      ok "focus without Herdr app answered HTTP $sc cleanly (PB-10)"
      return 0
    fi
    fail "PB-10: focus without Herdr app returned HTTP $sc ($body); expected 200 or 409 with hc attach"
    return 1
  }
  with_extra_hub no-app WH_HERDR_APP="$t/no-such-herdr-app" -- check_no_app
}
run_step "Herdr focus without the Herdr app (PB-10)" step_focus_without_herdr_app

step_herdr_rename_app() {
  edit_hc '.renamed = []'
  in_herdr t2 name critic2 >/dev/null || { fail "PB-11: wh name failed"; return 1; }
  sleep 0.5
  if ! jq -e '[.renamed[]? | select(.kind == "tab" and .id == "web.reviewer" and .name == "critic2")] | length >= 1' "$t/hc.json" >/dev/null 2>&1; then
    in_herdr t2 name critic >/dev/null 2>&1 || true
    fail "PB-11: wh name did not rename tab web.reviewer in Herdr app (renamed=$(jq -c '.renamed' "$t/hc.json"))"
    return 1
  fi
  # Add a second pane sharing the same herdr.tab (Beside): renaming one pane
  # must update only its wh.pane label and leave the shared tab's title alone.
  local ms_now
  ms_now=$(now_ms)
  edit_hc '.terminals += [{address: "t_shared", state: "live", cwd: $c, name: null,
    labels: {"herdr.space": "web", "herdr.tab": "web.reviewer", "wh.session": "web", "wh.pane": "helper"},
    status: {state: "idle", app: "claude-code"}, status_ms: $ms, foreground: {name: "claude", cwd: $c}, screen: "helper"}]' \
    --arg c "$t/code/web" --argjson ms "$ms_now"
  until_ "shared-tab pane wasn't followed" has '.agents[] | select(.block == "herdr:t_shared")' || {
    edit_hc '.terminals |= [.[] | select(.address != "t_shared")]'
    in_herdr t2 name critic >/dev/null 2>&1 || true
    return 1
  }
  edit_hc '.renamed = []'
  in_herdr t2 name critic3 >/dev/null || {
    edit_hc '.terminals |= [.[] | select(.address != "t_shared")]'
    fail "PB-11: wh name failed on shared tab"
    return 1
  }
  sleep 0.5
  local shared_renames label_now
  shared_renames=$(jq '[.renamed[]? | select(.kind == "tab")] | length' "$t/hc.json")
  label_now=$(jq -r '.terminals[] | select(.address == "t2") | .labels["wh.pane"]' "$t/hc.json")
  edit_hc '.terminals |= [.[] | select(.address != "t_shared")]'
  until_ "shared-tab pane didn't go away" has '[.agents[] | select(.block == "herdr:t_shared")] | length == 0' || true
  in_herdr t2 name critic >/dev/null 2>&1 || true
  if [ "$label_now" != "critic3" ] || [ "$shared_renames" != 0 ]; then
    fail "PB-11: shared tab should not be renamed (label=$label_now, tab_renames=$shared_renames)"
    return 1
  fi
  ok "wh name renamed a solo tab in Herdr app and left a shared tab's title alone (PB-11)"
}
run_step "Herdr wh name updates tab title in Herdr app (PB-11)" step_herdr_rename_app

step_herdr_tab_name_prompt() {
  edit_hc '.renamed = []'
  api -X POST "$base/api/settings" -d '{"runtime": "herdr"}' >/dev/null || { fail "PB-5: couldn't switch runtime"; return 1; }
  in_rex block:builder-2 start -C "$t/code/web" "Check prompt tab rename" >/dev/null || { api -X POST "$base/api/settings" -d '{"runtime": null}' >/dev/null; fail "PB-5: wh start failed"; return 1; }
  api -X POST "$base/api/settings" -d '{"runtime": null}' >/dev/null || true
  local got=0
  for _ in $(seq 15); do
    if jq -e '([.renamed[]? | select(.kind == "space" and .id == "wheelhouse" and .name == "wheelhouse")] | length >= 1) and ([.renamed[]? | select(.kind == "tab")] | length >= 1)' "$t/hc.json" >/dev/null 2>&1; then
      got=1
      break
    fi
    sleep 0.1
  done
  if [ "$got" != 1 ]; then
    fail "PB-5: space.rename and tab.rename did not arrive within 1.5s (renamed=$(jq -c '.renamed' "$t/hc.json"))"
    return 1
  fi
  ok "space.rename and tab.rename arrived within 1.5s (PB-5)"
}
run_step "Herdr new-tab space/tab rename arrives promptly (PB-5)" step_herdr_tab_name_prompt

step_hc_env_wins() {
  local out
  out=$(env HC_TERMINAL_ID=t2 REX_BLOCK=block:builder-2 "$wh" whoami 2>&1 || true)
  if ! grep -q "web/critic" <<<"$out"; then
    fail "PB-12: HC_TERMINAL_ID did not win over leaked REX_BLOCK (whoami said: $out)"
    return 1
  fi
  ok "HC_TERMINAL_ID won over leaked REX_BLOCK (PB-12)"
}
run_step "HC_TERMINAL_ID beats leaked REX_BLOCK (PB-12)" step_hc_env_wins

step_pb3_never_starts_herdr_core() {
  local spy="$t/spy-hc"
  cat >"$spy" <<EOF
#!/bin/bash
echo "invoked \$*" >>"$t/spy-hc.called"
exit 1
EOF
  chmod +x "$spy"
  rm -f "$t/spy-hc.called"
  check_no_autostart() {
    local ebase=$1 _elog=$2
    for _ in $(seq 40); do
      api "$ebase/api/state" | jq -e '.runtimes[] | select(.name == "rex") | .connected' >/dev/null 2>&1 && break
      sleep 0.25
    done
    sleep 3
    if [ -s "$t/spy-hc.called" ]; then
      fail "PB-3: hub invoked hc even though no herdr-core socket was listening: $(cat "$t/spy-hc.called")"
      return 1
    fi
    local rt_json
    rt_json=$(api "$ebase/api/state" | jq -c '.runtimes[] | select(.name == "herdr")')
    if ! jq -e '.installed == true and .connected == false and .error == "Herdr isn'\''t running"' <<<"$rt_json" >/dev/null 2>&1; then
      fail "PB-3: unexpected Herdr state when core isn't running: $rt_json"
      return 1
    fi
    ok "hub never spawned hc when no socket was listening and reported 'Herdr isn't running' (PB-3)"
  }
  with_extra_hub pb3-no-autostart WH_HC="$spy" HC_SOCKET="$t/no-herdr-core.sock" -- check_no_autostart
}
run_step "hub never starts herdr-core itself (PB-3)" step_pb3_never_starts_herdr_core

step_lost_runtime_stale_and_409() {
  # Herdr goes down: panes stay with stale:true, error is plain, stderr logged,
  # open and screen return 409 (never 500), then reconnect clears stale.
  edit_hc '.down = true'
  until_ "Herdr didn't show disconnected" has '.runtimes[] | select(.name == "herdr") | (.connected == false and .installed == true and .agents >= 1)' || { edit_hc '.down = false'; return 1; }
  local h_rt h_open_sc h_screen_sc
  h_rt=$(state | jq -c '.runtimes[] | select(.name == "herdr")')
  if ! jq -e '(.error | type == "string") and (.error | length > 0) and (.error | contains("fake-hc") | not)' <<<"$h_rt" >/dev/null 2>&1; then
    edit_hc '.down = false'
    fail "lost Herdr runtime error isn't a plain sentence: $h_rt"
    return 1
  fi
  has '[.agents[] | select(.runtime == "herdr") | .stale] | length > 0 and all(. == true)' >/dev/null || { edit_hc '.down = false'; fail "lost Herdr agents aren't all marked stale"; return 1; }
  has '[.agents[] | select(.runtime == "rex") | .stale] | length > 0 and all(. == false)' >/dev/null || { edit_hc '.down = false'; fail "Rex agents didn't stay live while Herdr was lost"; return 1; }
  has ".dockets[] | select(.id == \"$D_HERDR\") | .live.stale == true" >/dev/null || { edit_hc '.down = false'; fail "lost Herdr docket live isn't marked stale"; return 1; }
  has ".dockets[] | select(.id == \"$D_REX\") | .live.stale == false" >/dev/null || { edit_hc '.down = false'; fail "Rex docket didn't stay live while Herdr was lost"; return 1; }
  h_open_sc=$(code -X POST "$base/api/dockets/$D_HERDR/open")
  h_screen_sc=$(code "$base/api/dockets/$D_HERDR/screen")
  if [ "$h_open_sc" != 409 ] || [ "$h_screen_sc" != 409 ]; then
    edit_hc '.down = false'
    fail "lost Herdr /open ($h_open_sc) or /screen ($h_screen_sc) wasn't 409"
    return 1
  fi
  grep -q "simulated herdr-core down" "$t/hub.log" || { edit_hc '.down = false'; fail "Herdr stderr wasn't kept in hub.log"; return 1; }
  edit_hc '.down = false'
  until_ "Herdr didn't reconnect after down" has '.runtimes[] | select(.name == "herdr") | .connected' || return 1
  has ".dockets[] | select(.id == \"$D_HERDR\") | .live.stale == false" >/dev/null || { fail "reconnected Herdr docket still stale"; return 1; }

  # Rex goes down: same parity guarantees.
  edit_rex '.down = true'
  until_ "Rex didn't show disconnected" has '.runtimes[] | select(.name == "rex") | (.connected == false and .installed == true and .agents >= 1)' || { edit_rex '.down = false'; return 1; }
  local r_rt r_open_sc r_screen_sc
  r_rt=$(state | jq -c '.runtimes[] | select(.name == "rex")')
  if ! jq -e '(.error | type == "string") and (.error | length > 0) and (.error | contains("session.list") | not) and (.error | contains("fake-rex") | not)' <<<"$r_rt" >/dev/null 2>&1; then
    edit_rex '.down = false'
    fail "lost Rex runtime error isn't a plain sentence: $r_rt"
    return 1
  fi
  has '[.agents[] | select(.runtime == "rex") | .stale] | length > 0 and all(. == true)' >/dev/null || { edit_rex '.down = false'; fail "lost Rex agents aren't all marked stale"; return 1; }
  has '[.agents[] | select(.runtime == "herdr") | .stale] | length > 0 and all(. == false)' >/dev/null || { edit_rex '.down = false'; fail "Herdr agents didn't stay live while Rex was lost"; return 1; }
  has ".dockets[] | select(.id == \"$D_REX\") | .live.stale == true" >/dev/null || { edit_rex '.down = false'; fail "lost Rex docket live isn't marked stale"; return 1; }
  has ".dockets[] | select(.id == \"$D_HERDR\") | .live.stale == false" >/dev/null || { edit_rex '.down = false'; fail "Herdr docket didn't stay live while Rex was lost"; return 1; }
  r_open_sc=$(code -X POST "$base/api/dockets/$D_REX/open")
  r_screen_sc=$(code "$base/api/dockets/$D_REX/screen")
  if [ "$r_open_sc" != 409 ] || [ "$r_screen_sc" != 409 ]; then
    edit_rex '.down = false'
    fail "lost Rex /open ($r_open_sc) or /screen ($r_screen_sc) wasn't 409"
    return 1
  fi
  grep -q "simulated rex server down" "$t/hub.log" || { edit_rex '.down = false'; fail "Rex stderr wasn't kept in hub.log"; return 1; }
  edit_rex '.down = false'
  until_ "Rex didn't reconnect after down" has '.runtimes[] | select(.name == "rex") | .connected' || return 1
  has ".dockets[] | select(.id == \"$D_REX\") | .live.stale == false" >/dev/null || { fail "reconnected Rex docket still stale"; return 1; }
  ok "lost Herdr and Rex: stale:true on agents/dockets, plain error in runtimes[], stderr logged, /open & /screen 409, stale cleared on reconnect"
}
run_step "lost runtime: stale flag, plain error, stderr logged, 409 on open/screen" step_lost_runtime_stale_and_409
fi # shard 2

if [ "$failures" -gt 0 ]; then
  printf '\n%d step(s) failed:\n' "$failures" >&2
  printf '  - %s\n' "${failed_steps[@]}" >&2
  exit 1
fi

printf '\nRex and Herdr matrix: every step%s passed.\n' "${shard:+ of shard $shard}"
