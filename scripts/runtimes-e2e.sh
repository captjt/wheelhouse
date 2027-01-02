#!/usr/bin/env bash
# Rex runtime end to end, on a scratch hub with a stand-in (scripts/fake-rex):
# following, identity, messaging, naming, hooks, approvals, denies, question
# pickers (digit and typed), queued prompts, steering, Antigravity, open/screen,
# starting new agents, closing panes, restarts, subagent prompts, dropped paste
# reply, Traffic read-only checks, missing Rex, and lost runtime stale/409
# handling. Nothing touches your Rex, GitHub, Linear, or ~/.config.
#
#   scripts/runtimes-e2e.sh               # exits non-zero on the first failure
#   KEEP_GOING=1 scripts/runtimes-e2e.sh  # run every step and report all failures
#   KEEP=1 scripts/runtimes-e2e.sh        # keep the scratch directory to look at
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

# --- The world ----------------------------------------------------------------
# Rex: wheelhouse/planner, api/builder, and web/reviewer.
mkdir -p "$t/home" "$t/code/api" "$t/code/web"
now_iso() { python3 -I -c 'import datetime as d; print(d.datetime.now(d.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z")'; }

at=$(now_iso)
idle() { jq -nc --arg at "$1" '[{state: "idle", app: "claude-code", updated_at: $at}]'; }
jq -n --arg home "$t/home" --arg api "$t/code/api" --arg web "$t/code/web" --argjson r "$(idle "$at")" '{home: $home, pasted: [], keys: [], focused: [], restarts: 0, sessions: [
  {session_id: "session:wh", label: "wheelhouse", windows: [{window_id: "window:1", label: "planner",
    blocks: [{block_id: "block:planner-1", label: "planner", cwd: $api, process: "claude", screen: "the planner'\''s screen", records: $r}]}]},
  {session_id: "session:api", label: "api", windows: [{window_id: "window:2", label: "builder",
    blocks: [{block_id: "block:builder-2", label: "builder", cwd: $api, process: "claude", screen: "the builder'\''s screen", records: $r}]}]},
  {session_id: "session:web", label: "web", windows: [{window_id: "window:3", label: "reviewer",
    blocks: [{block_id: "block:reviewer-3", label: "reviewer", cwd: $web, process: "claude", screen: "the reviewer'\''s screen", records: $r}]}]}]}' >"$t/rex.json"

sock=$(mktemp -u /tmp/wh-rt.XXXX).sock
export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" WH_WORLD="$t/rex.json" \
  WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" WH_REVIEW_DATA="$t/review"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT WH_SETTINGS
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
rex_got() { jq -e --arg b "$1" --arg x "$2" '[.pasted[] | select(.block == $b and (.text | contains($x)))] | length >= 1' "$t/rex.json"; }
msg_delivered() { # send-output
  local mid
  mid=$(sed -n 's/.*#\([0-9][0-9]*\).*/\1/p' <<<"$1" | head -1)
  [ -n "$mid" ] && api "$base/api/messages/$mid" | jq -e '.status == "delivered"'
}
edit_rex() { # jq-filter [args...]
  local f=$1; shift
  until mkdir "$t/rex.json.lock" 2>/dev/null; do sleep 0.05; done
  jq "$@" "$f" "$t/rex.json" >"$t/rex.tmp" && mv "$t/rex.tmp" "$t/rex.json"
  rmdir "$t/rex.json.lock"
}
set_rex() { # block jq-update-of-its-records
  edit_rex "(.sessions[].windows[].blocks[] | select(.block_id == \$b) | .records) |= $2" --arg b "$1"
}
reset_agents() {
  local iso
  iso=$(now_iso)
  edit_rex '.drop_paste_reply = false | (.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = "the builder'\''s screen" | .records = [{state: "idle", app: "claude-code", updated_at: $at}])' --arg at "$iso"
}
pick_body() { jq -nc --arg q "$1" --argjson n "$2" --arg l "$3" --arg since "$4" '{question: $q, action: "pick", n: $n, label: $l, since: $since}'; }

boxed=$(cat "$here/../tests/fixtures/picker/rex-boxed.txt")
one=$(cat "$here/../tests/fixtures/picker/tabs.txt")

# --- Following Rex ------------------------------------------------------------

step "the hub follows Rex"
until_ "Rex isn't followed" has '[.runtimes[] | select(.name == "rex" and .connected)] | length == 1'
until_ "not every agent has a docket" has '[.agents[] | select(.docket)] | length == 3'
state | jq -e '[.agents[] | {block, runtime}] | sort_by(.block) == [
  {block: "block:builder-2", runtime: "rex"}, {block: "block:planner-1", runtime: "rex"},
  {block: "block:reviewer-3", runtime: "rex"}]' >/dev/null || fail "the agents' runtimes: $(state | jq -c '[.agents[] | {block, runtime}]')"
D_REX=$(docket_of block:builder-2)
st=$("$wh" status)
grep -q "Rex      following · 3 agents · new agents open here" <<<"$st" || fail "wh status: $st"
ok "3 agents in Rex, each on a docket ($D_REX for builder); wh status reports Rex"

step "each agent knows where it is"
grep -q "api/builder" <<<"$(in_rex block:builder-2 whoami)" || fail "builder: $(in_rex block:builder-2 whoami)"
grep -q "web/reviewer" <<<"$(in_rex block:reviewer-3 whoami)" || fail "reviewer: $(in_rex block:reviewer-3 whoami)"
grep -q "wheelhouse/planner" <<<"$(in_rex block:planner-1 whoami)" || fail "planner: $(in_rex block:planner-1 whoami)"
grep -q "$D_REX" <<<"$(in_rex block:builder-2 brief)" || fail "wh brief isn't $D_REX's"
ok "api/builder, web/reviewer, wheelhouse/planner; wh brief finds its docket"

# --- Messages -----------------------------------------------------------------

step "messaging between agents by name and reply"
sent_out=$(in_rex block:builder-2 send --to reviewer "Can you look at PR #12?") || fail "builder couldn't send to reviewer"
until_ "the message didn't reach reviewer" rex_got block:reviewer-3 "Can you look at PR #12?"
until_ "first message didn't finish delivery" msg_delivered "$sent_out"
rex_got block:reviewer-3 "[wheelhouse] Message" >/dev/null || fail "no header"
rex_got block:reviewer-3 "api/builder" >/dev/null || fail "the message doesn't say who it's from"
n=$(jq -r '[.pasted[] | select(.block == "block:reviewer-3" and (.text | contains("PR #12")))][0].text | capture("Message #(?<n>[0-9]+)").n' "$t/rex.json")
[ -n "$n" ] && [ "$n" != null ] || fail "the message has no number"
reply_out=$(in_rex block:reviewer-3 reply "$n" "On it: two nits.") || fail "reviewer couldn't reply"
until_ "the reply didn't reach builder" rex_got block:builder-2 "On it: two nits."
until_ "reply didn't finish delivery" msg_delivered "$reply_out"
until_ "no Enter after the paste" jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["enter"])] | length >= 1' "$t/rex.json"
ok "message delivered and replied across sessions, pasted then Enter"

# --- Naming and hooks ---------------------------------------------------------

step "naming a pane (wh name) and hooks"
in_rex block:builder-2 name smith >/dev/null || fail "wh name in Rex"
jq -e '.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2") | .label == "smith"' "$t/rex.json" >/dev/null || fail "the Rex block label wasn't set"
until_ "the new Rex name isn't followed" has '.agents[] | select(.block == "block:builder-2") | .pane == "smith"'
sent_out=$(in_rex block:reviewer-3 send --to api/smith "Renamed in Rex?") || fail "reviewer couldn't reach api/smith"
until_ "the renamed pane didn't get it" rex_got block:builder-2 "Renamed in Rex?"
until_ "renamed message didn't finish delivery" msg_delivered "$sent_out"

printf '%s' '{"session_id": "s-rex", "prompt": "Build the retry change"}' | in_rex block:builder-2 hook --agent claude-code UserPromptSubmit
until_ "the prompt didn't reach $D_REX" sh -c "curl -fsS -H 'x-wheelhouse: 1' $base/api/dockets/$D_REX | jq -e '.docket.title == \"Build the retry change\"'"
ok "api/smith renamed, messaged, and named $D_REX via hook"

# --- Approvals and denies -----------------------------------------------------

step "approving and denying prompts"
set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"Run cargo test?\", updated_at: \"$(now_iso)\"}]"
until_ "prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable"
seen=$(state | jq -c --arg d "$D_REX" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
answered "$D_REX" approve "$seen" '.answer == "approve" and .cleared' || fail "approval didn't clear: $(said)"
jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["1"])] | length == 1' "$t/rex.json" >/dev/null || fail "no 1 in Rex"
set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"rm -rf target?\", updated_at: \"$(now_iso)\"}]"
until_ "stale prompt isn't seen" has ".dockets[] | select(.id == \"$D_REX\") | .live.msg == \"rm -rf target?\""
[ "$(code -X POST "$base/api/dockets/$D_REX/approve" -d '{"record": "", "updated_at": "2020-01-01T00:00:00.000Z", "msg": "Run cargo test?"}')" = 409 ] || fail "a stale approval went through"
reset_agents

set_rex block:builder-2 "[{state: \"blocked\", kind: \"permission\", app: \"claude-code\", msg: \"Drop table orders?\", updated_at: \"$(now_iso)\"}]"
until_ "deny prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable and .live.msg == \"Drop table orders?\""
seen=$(state | jq -c --arg d "$D_REX" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
answered "$D_REX" deny "$seen" '.answer == "deny" and .cleared' || fail "deny didn't clear: $(said)"
api "$base/api/dockets/$D_REX" | jq -e '[.entries[] | select(.kind == "approval" and .data.decision == "deny")] | length == 1' >/dev/null || fail "deny isn't on the record"
jq -e '[.keys[] | select(.block == "block:builder-2" and .keys == ["escape"])] | length == 1' "$t/rex.json" >/dev/null || fail "no escape in Rex"
reset_agents
ok "approved with 1, stale refused (409), denied with escape and recorded"

# --- Question pickers: digit AND typed words ----------------------------------

step "question picker by digit and by typed words"
edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s
  | .records = [{state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …", updated_at: $at}])' \
  --arg s "$boxed" --arg at "$(now_iso)"
until_ "question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable"
api "$base/api/dockets/$D_REX/picker" | jq -e '.picker.question | startswith("For annotated images")' >/dev/null || fail "picker wasn't read"
api "$base/api/dockets/$D_REX/picker" | jq -e '[.picker.options[] | .kind] == ["choice", "choice", "other", "chat"] and .typed' >/dev/null || fail "picker options"
keys_before=$(jq '.keys | length' "$t/rex.json")
seen=$(api "$base/api/dockets/$D_REX/picker")
question=$(jq -r .picker.question <<<"$seen") since=$(jq -r .since <<<"$seen")
[ "$since" != null ] || fail "picker came without since"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "Deploy now?" 1 "Built-in markup (Recommended)" "$since")")" = 409 ] || fail "another question was answered"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "$question" 1 "Bring your own" "$since")")" = 409 ] || fail "a moved option was picked"
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(pick_body "$question" 1 "Built-in markup (Recommended)" "2020-01-01T00:00:00Z")")" = 409 ] || fail "a stale question was answered"
[ "$(jq '.keys | length' "$t/rex.json")" = "$keys_before" ] || fail "a refused answer pressed a key"
q=$(pick_body "$question" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$since")
answered "$D_REX" pick "$q" '.cleared' || fail "digit pick didn't clear: $(said)"
api "$base/api/dockets/$D_REX" | jq -e '[.entries[] | select(.kind == "approval" and .data.decision == "answer" and (.body | endswith("→ Built-in markup (Recommended)")))] | length == 1' >/dev/null || fail "digit answer isn't on the record"

edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s
  | .records = [{state: "blocked", kind: "question", app: "claude-code", msg: "answer: Which OS?", updated_at: $at}])' \
  --arg s "$one" --arg at "$(now_iso)"
until_ "typed question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable"
since=$(api "$base/api/dockets/$D_REX/picker" | jq -r .since)
[ "$(code -X POST "$base/api/dockets/$D_REX/pick" -d "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "a\nb", since: $s}')")" = 409 ] || fail "two lines went into Rex"
answered "$D_REX" pick "$(jq -nc --arg s "$since" '{question: "Which OS?", action: "pick", n: 3, text: "OpenBSD, please", since: $s}')" '.' || fail "typed answer: $(said)"
jq -e '[.keys[] | select(.block == "block:builder-2")] | .[-3:] | map(.keys) == [["3"], ["ctrl+e"], ["enter"]]' "$t/rex.json" >/dev/null || fail "not 3, ctrl+e, enter in Rex"
rex_got block:builder-2 "OpenBSD, please" >/dev/null || fail "typed words didn't paste into Rex"
reset_agents
ok "digit and typed picks passed with guards"

# --- Queued prompts and steering ----------------------------------------------

step "steering a working agent and queued prompts going in together"
set_rex block:builder-2 "[{state: \"working\", app: \"claude-code\", updated_at: \"$(now_iso)\"}]"
until_ "builder isn't working" has ".dockets[] | select(.id == \"$D_REX\") | .live.state == \"working\""
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Use the v2 endpoint instead", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer"
rex_got block:builder-2 "Use the v2 endpoint instead" >/dev/null || fail "steer wasn't typed while working"
api "$base/api/dockets/$D_REX" | jq -e '[.entries[] | select(.data.steer == true)] | length == 1' >/dev/null || fail "steer isn't on the record"
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Also add a test", "queue": true}' | jq -e '.queued' >/dev/null || fail "first queue"
api -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Then update the changelog", "queue": true}' | jq -e '.queued' >/dev/null || fail "second queue"
rex_got block:builder-2 "Also add a test" >/dev/null && fail "queued prompt went in while working"
set_rex block:builder-2 "[{state: \"idle\", app: \"claude-code\", updated_at: \"$(now_iso)\"}]"
until_ "queued prompts didn't go in" rex_got block:builder-2 "Also add a test"
jq -e '[.pasted[] | select(.block == "block:builder-2" and (.text | contains("Also add a test\n\nThen update the changelog")))] | length == 1' "$t/rex.json" >/dev/null || fail "two queued prompts didn't go in together"
reset_agents
ok "Send now steered mid-turn; two queued prompts went in together when idle"

# --- Antigravity --------------------------------------------------------------

step "Antigravity: prompts, picker and Send now (alt+m)"
fx="$here/../tests/fixtures/agy"
agy_rex() {
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.records = $r | .screen = $s)' --argjson r "$1" --arg s "$(cat "$2")"
}
rec_agy() { jq -nc --arg s "$1" --arg k "$2" --arg m "$3" --arg at "${4:-$(now_iso)}" '[{state: $s, app: "antigravity", updated_at: $at} + (if $k == "" then {} else {kind: $k, msg: $m} end)]'; }
rex_keys() { jq -c '[.keys[] | select(.block == "block:builder-2") | .keys]' "$t/rex.json"; }
live_of() { state | jq -c --arg d "$1" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}'; }

agy_rex "$(rec_agy blocked permission 'Approve Bash: echo three > f.txt')" "$fx/command.txt"
until_ "Antigravity prompt isn't answerable with 4 options" has ".dockets[] | select(.live.block == \"block:builder-2\") | .live.answerable and .live.app == \"agy\" and (.live.options | length == 4)"
D_AGY=$(docket_of block:builder-2)
# Drifted option label fails closed without pressing a key.
n=$(rex_keys | jq length)
bad_opt=$(live_of "$D_AGY" | jq -c '. + {option: 2, option_label: "Yes, and always allow rm -rf /"}')
[ "$(code -X POST "$base/api/dockets/$D_AGY/approve" -d "$bad_opt")" = 409 ] || fail "drifted agy option was approved"
[ "$(rex_keys | jq length)" = "$n" ] || fail "a key went in for drifted agy option"
# Selecting option 2 ("Yes, and always allow in this conversation...") sends ["2"].
opt2=$(live_of "$D_AGY" | jq -c '. + {option: 2, option_label: "Yes, and always allow in this conversation for commands that start with '\''echo three > f.txt'\''"}')
answered "$D_AGY" approve "$opt2" '.answer == "approve" and .cleared and .option == 2' || fail "Antigravity option 2 wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["2"]' >/dev/null || fail "not 2 for Antigravity option 2"
# Plain approve sends ["1"].
at_cmd2=$(now_iso)
agy_rex "$(rec_agy blocked permission 'Approve Bash: echo three > f.txt' "$at_cmd2")" "$fx/command.txt"
until_ "Antigravity command prompt isn't back" has ".dockets[] | select(.id == \"$D_AGY\") | .live.answerable and .live.since == \"$at_cmd2\" and .live.msg == \"Approve Bash: echo three > f.txt\""
answered "$D_AGY" approve "$(live_of "$D_AGY")" '.answer == "approve" and .cleared' || fail "Antigravity command wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["1"]' >/dev/null || fail "not 1 for Antigravity command"
# Plain deny on 4-option outside-workspace file edit (`Esc disabled during file edits`) sends ["4"].
agy_rex "$(rec_agy blocked permission 'Approve Edit: /Users/you/other/notes.md')" "$fx/edit-outside.txt"
until_ "Antigravity outside-workspace edit prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Approve Edit: /Users/you/other/notes.md\" and (.live.options | length == 4)"
answered "$D_AGY" deny "$(live_of "$D_AGY")" '.answer == "deny" and .cleared and .option == 4' || fail "Antigravity edit-outside wasn't denied: $(said)"
rex_keys | jq -e '.[-1] == ["4"]' >/dev/null || fail "not 4 for Antigravity edit-outside deny"
# Narrow 58-column wrapped command prompt (column-0 wrapped options 2 & 3) exposes options on live + asks and approves option 3.
agy_rex "$(rec_agy blocked permission "Approve Bash: ssh dev-box 'touch /tmp/agy-probe && rm -f /tmp/agy-probe'")" "$fx/command-narrow.txt"
until_ "Antigravity narrow wrapped prompt doesn't show 4 options" has "(.dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Approve Bash: ssh dev-box 'touch /tmp/agy-probe && rm -f /tmp/agy-probe'\" and (.live.options | length == 4)) and (.asks[] | select(.docket == \"$D_AGY\") | .options | length == 4)"
opt3=$(live_of "$D_AGY" | jq -c --arg lbl "Yes, and always allow for commands that start with 'ssh dev-box 'touch /tmp/agy-probe && rm -f /tmp/agy-probe'' (Persist to settings.json)" '. + {option: 3, option_label: $lbl}')
answered "$D_AGY" approve "$opt3" '.answer == "approve" and .cleared and .option == 3' || fail "Antigravity narrow option 3 wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["3"]' >/dev/null || fail "not 3 for Antigravity narrow option 3"
agy_rex "$(rec_agy blocked permission 'Trust this folder?')" "$fx/trust.txt"
until_ "Antigravity trust prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Trust this folder?\""
answered "$D_AGY" approve "$(live_of "$D_AGY")" '.answer == "approve"' || fail "folder wasn't trusted: $(said)"
rex_keys | jq -e '.[-1] == ["enter"]' >/dev/null || fail "not Enter for folder"
# Live agy 1.6.7 trust dialog with lowercase `↑/↓ navigate · enter confirm` approves with Enter and denies with Escape.
at_trust1=$(now_iso)
agy_rex "$(rec_agy blocked permission 'Do you trust the contents of this project?' "$at_trust1")" "$fx/trust-167.txt"
until_ "Antigravity 1.6.7 trust prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.since == \"$at_trust1\" and .live.msg == \"Do you trust the contents of this project?\""
answered "$D_AGY" approve "$(live_of "$D_AGY")" '.answer == "approve"' || fail "agy 1.6.7 folder wasn't trusted: $(said)"
rex_keys | jq -e '.[-1] == ["enter"]' >/dev/null || fail "not Enter for agy 1.6.7 folder"
at_trust2=$(now_iso)
agy_rex "$(rec_agy blocked permission 'Do you trust the contents of this project?' "$at_trust2")" "$fx/trust-167.txt"
until_ "Antigravity 1.6.7 trust prompt isn't back" has ".dockets[] | select(.id == \"$D_AGY\") | .live.since == \"$at_trust2\" and .live.msg == \"Do you trust the contents of this project?\""
answered "$D_AGY" deny "$(live_of "$D_AGY")" '.answer == "deny"' || fail "agy 1.6.7 folder wasn't denied: $(said)"
rex_keys | jq -e '.[-1] == ["escape"]' >/dev/null || fail "not Escape for agy 1.6.7 folder deny"
n=$(rex_keys | jq length)
agy_rex "$(rec_agy blocked permission 'Approve Bash: ls')" "$fx/multi.txt"
until_ "unknown prompt isn't seen" has ".dockets[] | select(.id == \"$D_AGY\") | .live.msg == \"Approve Bash: ls\""
[ "$(code -X POST "$base/api/dockets/$D_AGY/approve" -d "$(live_of "$D_AGY")")" = 409 ] || fail "unknown prompt was approved"
[ "$(rex_keys | jq length)" = "$n" ] || fail "a key went in for unknown prompt"
agy_rex "$(rec_agy blocked question 'Which pets do you like?')" "$fx/last.txt"
until_ "Antigravity question isn't pickable" has ".dockets[] | select(.id == \"$D_AGY\") | .live.pickable"
seen=$(api "$base/api/dockets/$D_AGY/picker")
jq -e '.picker.question == "Which size?" and ([.picker.options[] | .kind] == ["choice", "choice", "other"]) and .typed' <<<"$seen" >/dev/null || fail "Antigravity picker"
answered "$D_AGY" pick "$(pick_body "Which size?" 2 Large "$(jq -r .since <<<"$seen")")" '.did == "Which size? → Large"' || fail "Antigravity pick: $(said)"
rex_keys | jq -e '.[-1] == ["2"]' >/dev/null || fail "not 2 for Large"
agy_rex "$(rec_agy working '' '')" "$fx/queued.txt"
until_ "Antigravity isn't working" has ".dockets[] | select(.id == \"$D_AGY\") | .live.state == \"working\" and .live.steer"
api -X POST "$base/api/dockets/$D_AGY/send" -d '{"text": "Also include the word BANANA", "queue": true, "steer": true}' | jq -e '.steered' >/dev/null || fail "Send now didn't steer Antigravity"
rex_got block:builder-2 "Also include the word BANANA" >/dev/null || fail "Antigravity steer wasn't typed"
rex_keys | jq -e '.[-2:] == [["enter"], ["alt+m"]]' >/dev/null || fail "not Enter then Alt+M"
reset_agents
until_ "didn't return to claude-code" has '.agents[] | select(.block == "block:builder-2" and .app == "claude-code" and .docket)'
D_REX=$(docket_of block:builder-2)
ok "Antigravity command (1), trust (enter), picker (2) and Send now (alt+m) passed"

# --- Codex --------------------------------------------------------------------

step "Codex: screen-derived prompts, command (1), edit deny (esc), trust (enter) and fail-closed overlays"
cfx="$here/../tests/fixtures/codex"
codex_rex() {
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.records = $r | .screen = $s | .foreground.name = "codex")' --argjson r "$1" --arg s "$(cat "$2")"
}
rec_codex() { jq -nc --arg id "$1" --arg s "$2" --arg k "$3" --arg at "$(now_iso)" '[{id: $id, state: $s, app: "codex", updated_at: $at} + (if $k == "" then {} else {kind: $k} end)]'; }

# 1. Wordless empty-id command approval: summary derived from screen, approved with ["1"].
codex_rex "$(rec_codex "" blocked permission)" "$cfx/command.txt"
until_ "Codex command prompt isn't answerable with screen summary" has '.dockets[] | select(.live.block == "block:builder-2") | .live.answerable and .live.short and .live.app == "codex" and .live.msg == "Run command: touch /tmp/s171-spike/work/touched.txt"'
D_CODEX=$(docket_of block:builder-2)
answered "$D_CODEX" approve "$(live_of "$D_CODEX")" '.answer == "approve" and .cleared' || fail "Codex command wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["1"]' >/dev/null || fail "not 1 for Codex command"

# 2. File edit approval: screen summary derived, denied cleanly with ["escape"].
codex_rex "$(rec_codex "" blocked permission)" "$cfx/edit.txt"
until_ "Codex edit prompt isn't seen" has ".dockets[] | select(.id == \"$D_CODEX\") | .live.answerable and .live.msg == \"Edit files: /private/tmp/s171-spike/work/README.md\""
answered "$D_CODEX" deny "$(live_of "$D_CODEX")" '.answer == "deny" and .cleared' || fail "Codex edit wasn't denied: $(said)"
rex_keys | jq -e '.[-1] == ["escape"]' >/dev/null || fail "not escape for Codex edit deny"

# 3. Directory trust (`startup/trust`): summary derived, approved with ["enter"].
codex_rex "$(rec_codex "startup/trust" blocked permission)" "$cfx/trust.txt"
until_ "Codex trust prompt isn't seen" has ".dockets[] | select(.id == \"$D_CODEX\") | .live.answerable and .live.msg == \"Trust this folder? /private/tmp/s171-spike/work\""
answered "$D_CODEX" approve "$(live_of "$D_CODEX")" '.answer == "approve"' || fail "Codex trust wasn't approved: $(said)"
rex_keys | jq -e '.[-1] == ["enter"]' >/dev/null || fail "not enter for Codex directory trust"

# 4. Non-approval overlays ("Hooks need review", "Enable full access?") fail closed.
n=$(rex_keys | jq length)
codex_rex "$(rec_codex "startup/hooks" blocked permission)" "$cfx/hooks-review.txt"
until_ "Codex hooks review isn't blocked" has ".dockets[] | select(.id == \"$D_CODEX\") | .live.state == \"blocked\" and (.live.answerable | not)"
[ "$(code -X POST "$base/api/dockets/$D_CODEX/approve" -d "$(live_of "$D_CODEX")")" = 409 ] || fail "Hooks need review was approved"
[ "$(rex_keys | jq length)" = "$n" ] || fail "a key went in for Hooks need review"

codex_rex "$(rec_codex "" blocked permission)" "$cfx/full-access.txt"
until_ "Codex full-access isn't unanswerable" has ".dockets[] | select(.id == \"$D_CODEX\") | .live.state == \"blocked\" and (.live.answerable | not)"
[ "$(code -X POST "$base/api/dockets/$D_CODEX/approve" -d "$(live_of "$D_CODEX")")" = 409 ] || fail "Enable full access was approved"
[ "$(rex_keys | jq length)" = "$n" ] || fail "a key went in for Enable full access"

edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")).foreground.name = "claude"'
reset_agents
until_ "didn't return to claude-code after Codex" has '.agents[] | select(.block == "block:builder-2" and .app == "claude-code" and .docket)'
D_REX=$(docket_of block:builder-2)
ok "Codex command (1), edit deny (esc), trust (enter) and fail-closed overlays passed"

# --- Showing, reading, starting, closing, restart -----------------------------

step "showing (/open), reading (/screen), starting and closing a pane"
api -X POST "$base/api/dockets/$D_REX/open" >/dev/null || fail "open in Rex"
jq -e '.focused == ["block:builder-2"]' "$t/rex.json" >/dev/null || fail "Rex wasn't asked to show the builder"
api "$base/api/dockets/$D_REX/screen" | jq -e '.text == "the builder'\''s screen" and .live.runtime == "rex"' >/dev/null || fail "Rex's screen"
in_rex block:reviewer-3 start -C "$t/code/api" "Bump the version" >/dev/null || fail "wh start"
until_ "new agent isn't in wheelhouse" jq -e '[.sessions[] | select(.label == "wheelhouse") | .windows[].blocks[]] | length == 2' "$t/rex.json"
until_ "new agent isn't followed" has '[.agents[] | select(.runtime == "rex")] | length == 4'
edit_rex '(.sessions[].windows[]).blocks |= [.[] | select(.block_id != "block:planner-1")]'
until_ "planner wasn't released" has '[.agents[] | select(.block == "block:planner-1")] | length == 0'
ok "open, screen, wh start and close passed"

step "Rex restarts; the hub follows it again"
before=$(grep -c "following Rex" "$t/hub.log")
edit_rex '.restarts += 1'
until_ "it didn't say it lost Rex" grep -q "lost Rex" "$t/hub.log"
until_ "it didn't follow Rex again" sh -c "[ \$(grep -c 'following Rex' '$t/hub.log') -gt $before ]"
until_ "Rex isn't connected again" has '.runtimes[] | select(.name == "rex") | .connected'
sent_out=$(in_rex block:reviewer-3 send --to api/smith "Still there in Rex?") || fail "pane after restart"
until_ "message after restart didn't arrive" rex_got block:builder-2 "Still there in Rex?"
until_ "message after restart didn't finish delivery" msg_delivered "$sent_out"
ok "Rex lost, followed again, and reachable"

# --- Subagent prompts ---------------------------------------------------------

step_subagent_rex() {
  local iso
  iso=$(now_iso)
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.records = [
    {state: "working", app: "claude-code", updated_at: $at},
    {id: "sub1", state: "blocked", kind: "permission", app: "claude-code", msg: "Run subagent ls?", updated_at: $at}
  ])' --arg at "$iso"
  until_ "subagent prompt isn't answerable" has ".dockets[] | select(.id == \"$D_REX\") | .live.answerable and .live.record == \"sub1\"" || { reset_agents; return 1; }
  local pasted_before
  pasted_before=$(jq '.pasted | length' "$t/rex.json")
  [ "$(code -X POST "$base/api/dockets/$D_REX/send" -d '{"text": "Steer over subagent", "queue": true, "steer": true}')" = 409 ] || { reset_agents; fail "Send now didn't refuse while subagent waited"; return 1; }
  [ "$(jq '.pasted | length' "$t/rex.json")" = "$pasted_before" ] || { reset_agents; fail "Send now pasted while subagent waited"; return 1; }
  local seen
  seen=$(state | jq -c --arg d "$D_REX" '.dockets[] | select(.id == $d) | .live | {record, updated_at: .since, msg}')
  answered "$D_REX" approve "$seen" '.answer == "approve" and .cleared' || { local why; why=$(said); reset_agents; fail "subagent permission prompt wasn't approved: $why"; return 1; }

  iso=$(now_iso)
  edit_rex '(.sessions[].windows[].blocks[] | select(.block_id == "block:builder-2")) |= (.screen = $s | .records = [
    {state: "working", app: "claude-code", updated_at: $at},
    {id: "sub2", state: "blocked", kind: "question", app: "claude-code", msg: "answer: For annotated images: …", updated_at: $at}
  ])' --arg s "$boxed" --arg at "$iso"
  until_ "subagent question isn't pickable" has ".dockets[] | select(.id == \"$D_REX\") | .live.pickable and .live.record == \"sub2\"" || { reset_agents; return 1; }
  seen=$(api "$base/api/dockets/$D_REX/picker")
  jq -e '.picker != null and .since != null' <<<"$seen" >/dev/null || { reset_agents; fail "subagent picker wasn't read: $seen"; return 1; }
  local q
  q=$(pick_body "$(jq -r .picker.question <<<"$seen")" 1 "$(jq -r '.picker.options[0].label' <<<"$seen")" "$(jq -r .since <<<"$seen")")
  answered "$D_REX" pick "$q" '.cleared' || { local why; why=$(said); reset_agents; fail "subagent picker wasn't answered: $why"; return 1; }
  reset_agents
  ok "subagent prompt: Send now refused, permission approved, and question picked"
}
run_step "a subagent's prompt in Rex (Send now refused, approve, picker)" step_subagent_rex

# --- Dropped paste reply ------------------------------------------------------

step_rex_paste_drops_reply() {
  reset_agents
  until_ "builder-2 isn't idle" has ".dockets[] | select(.id == \"$D_REX\") | .live.state == \"idle\"" || return 1
  sleep 2.5
  edit_rex '.drop_paste_reply = true'
  local res mid status copies
  res=$(in_rex block:reviewer-3 send --to api/smith "Rex deliver once only" 2>&1) || { reset_agents; fail "couldn't queue message to Rex: $res"; return 1; }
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

# --- Traffic read-only --------------------------------------------------------

step_traffic_reads_only() {
  local tr mid row before after one cur again
  tr=$(api "$base/api/traffic?window=3600") || { fail "GET /api/traffic failed"; return 1; }
  mid=$(jq -r '[.messages[] | select(.from_block == "block:builder-2" and .to_block == "block:reviewer-3" and .status == "delivered")][0].id // empty' <<<"$tr")
  [ -n "$mid" ] || { fail "Traffic doesn't show a delivered message from block:builder-2 to block:reviewer-3: $(jq -c '[.messages[] | {id, from_block, to_block, status}]' <<<"$tr")"; return 1; }
  row=$(jq -c --argjson m "$mid" '.messages[] | select(.id == $m) | {from_app, to_app, size, has_body: has("body")}' <<<"$tr")
  if ! jq -e '.size > 0 and (.has_body | not) and .to_app != null' <<<"$row" >/dev/null; then
    fail "Traffic's row for #$mid should carry an excerpt and size, an app, and no body; got $row"
    return 1
  fi
  before=$(sqlite3 "$t/state/wheelhouse.db" "SELECT status || '|' || updated_at FROM messages WHERE id = $mid")
  one=$(api "$base/api/traffic/messages/$mid") || { fail "GET /api/traffic/messages/$mid failed"; return 1; }
  jq -e '.body | length > 0' <<<"$one" >/dev/null || { fail "one message from Traffic has no body: $one"; return 1; }
  api "$base/api/traffic/messages/$mid?block=block:reviewer-3" >/dev/null || { fail "GET /api/traffic/messages/$mid?block=block:reviewer-3 failed"; return 1; }
  after=$(sqlite3 "$t/state/wheelhouse.db" "SELECT status || '|' || updated_at FROM messages WHERE id = $mid")
  [ "$before" = "$after" ] || { fail "reading #$mid in Traffic changed it: $before -> $after"; return 1; }
  cur=$(jq -r .cursor <<<"$tr")
  again=$(api "$base/api/traffic?window=3600&after=$(jq -rn --arg c "$cur" '$c | @uri')") || { fail "GET /api/traffic?after= failed"; return 1; }
  local moved
  moved=$(jq -c --argjson was "$tr" '[.messages[] | . as $m | select(($was.messages[] | select(.id == $m.id) | [.status, .updated_at]) != [$m.status, $m.updated_at])] | map(.id)' <<<"$again")
  [ "$moved" = "[]" ] || { fail "messages changed while only Traffic read them: $moved"; return 1; }
  [ "$(jq '[.messages[] | select(.updated_at < $c)] | length' --arg c "$cur" <<<"$again")" = 0 ] || { fail "an after-read returned rows from before its cursor"; return 1; }
  [ "$(code "$base/api/traffic?after=1%27%20OR%201=1")" = 400 ] || { fail "a bad Traffic cursor wasn't refused with 400"; return 1; }
  [ "$(code "$base/api/traffic/bodies/$mid")" = 404 ] || { fail "an unknown Traffic kind wasn't 404"; return 1; }
  ok "Traffic shows #$mid delivered; reading it whole left it as it was"
}
run_step "Traffic shows delivered messages and changes nothing" step_traffic_reads_only

# --- Missing Rex & lost runtime -----------------------------------------------

with_extra_hub() { # subdir env-args... -- fn
  local name=$1; shift
  local sub="$t/$name"
  local eport=$((port + 1))
  local ebase="http://127.0.0.1:$eport"
  local esock
  esock=$(mktemp -u /tmp/wh-rt-ex.XXXX).sock
  mkdir -p "$sub/home" "$sub/state"
  cp "$t/rex.json" "$sub/rex.json"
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

step_rex_not_installed() {
  check_rex_missing() {
    local ebase=$1 elog=$2
    sleep 3
    local rt_json lost_n
    rt_json=$(api "$ebase/api/state" | jq -c '.runtimes[] | select(.name == "rex")')
    lost_n=$(grep -c "lost Rex" "$elog" || true)
    if ! jq -e '.installed == false and .connected == false and .error == null and .agents == 0' <<<"$rt_json" >/dev/null 2>&1 || [ "$lost_n" != 0 ]; then
      fail "missing Rex wasn't quiet (state=$rt_json, lost_lines=$lost_n)"
      return 1
    fi
    ok "missing Rex shows installed:false, error:null, 0 agents, and stays quiet"
  }
  with_extra_hub no-rex WH_REX="$t/no-such-rex" -- check_rex_missing
}
run_step "Rex not installed: quiet, installed:false" step_rex_not_installed

step_lost_runtime_stale_and_409() {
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
  has ".dockets[] | select(.id == \"$D_REX\") | .live.stale == true" >/dev/null || { edit_rex '.down = false'; fail "lost Rex docket live isn't marked stale"; return 1; }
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
  ok "lost Rex: stale:true on agents/dockets, plain error in runtimes[], stderr logged, /open & /screen 409, stale cleared on reconnect"
}
run_step "lost runtime: stale flag, plain error, stderr logged, 409 on open/screen" step_lost_runtime_stale_and_409

if [ "$failures" -gt 0 ]; then
  printf '\n%d step(s) failed:\n' "$failures" >&2
  printf '  - %s\n' "${failed_steps[@]}" >&2
  exit 1
fi

printf '\nRex runtime suite: every step passed.\n'
