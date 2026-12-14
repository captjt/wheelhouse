#!/usr/bin/env bash
# Review, end to end, when the author pushes mid-round: a scratch hub with a
# made-up Rex (scripts/fake-rex), a made-up gh (written below) and a local
# origin. This script plays the author (pushing to the PR), the reviewers
# and the checker (writing their files, as the briefs ask). Nothing touches
# your Rex, GitHub, Linear, or ~/.config.
#
#   scripts/review-e2e.sh                  # run it on Rex; exits non-zero on first failure
#   WH_RUNTIME=herdr scripts/review-e2e.sh # the same, with the agents' panes in Herdr
#   scripts/review-e2e.sh herdr            # same as WH_RUNTIME=herdr
#   KEEP=1 scripts/review-e2e.sh           # keep the scratch directory to look at
#
# It goes: a round starts with two reviewers → a push to a risky path while
# one works and the other asks a question: the first is told at its next
# step, the second once it's free (the hub moves its worktree then), and no
# worktree is moved under an agent → a READY_TO_POST written before the
# message doesn't count → they finish on the new head (one left its
# worktree behind: the hub moves it before the checker starts) → the checked review waits for you → two
# small pushes a second apart: followed once, by the checker alone, which
# starts from the checked review it replaces → the base merged in: the
# checker checks again, and the reviewers aren't asked → a push to a risky
# path while the checker checks and a reviewer's pane is gone: the checker
# stops, and each reviewer gets what's new since its own draft.
set -euo pipefail

runtime=${1:-${WH_RUNTIME:-rex}}
case $runtime in rex | herdr) ;; *) echo "usage: $0 [rex|herdr]" >&2; exit 2 ;; esac

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(mktemp -d)
port=${PORT:-7634}
base="http://127.0.0.1:$port"
hub=""
cleanup() {
  if [ -n "$hub" ]; then
    kill "$hub" 2>/dev/null || true
    wait "$hub" 2>/dev/null || true
  fi
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  # `pr` is defined below; failing before it, this mustn't run /usr/bin/pr.
  if declare -F pr >/dev/null; then printf '\nthe PR: %s\n' "$(pr 2>/dev/null)" >&2; fi
  printf '\nReview: %s\n' "$(api "$base/api/review" 2>/dev/null | jq -c 'del(.prs)')" >&2
  printf '\nthe record:\n%s\n' "$(record 2>/dev/null | tail -15)" >&2
  printf '\nthe hub log:\n' >&2
  tail -25 "$t/hub.log" >&2
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"
command -v luajit >/dev/null || [ -x /opt/homebrew/bin/luajit ] || { echo "review-e2e: needs LuaJIT (brew install luajit)" >&2; exit 1; }

# --- The origin, the PR, a stand-in gh ----------------------------------------

origin="$t/origin/acme/api.git"
git init --bare --quiet -b main "$origin"
author="$t/author"
git clone --quiet "$origin" "$author" 2>/dev/null
g() { git -C "$author" "$@"; }
g config user.email dana@example.com
g config user.name Dana
mkdir -p "$author/src" "$author/auth" "$author/docs"
printf 'pub fn retry() {}\n' >"$author/src/app.rs"
printf 'pub fn login() {}\n' >"$author/auth/login.rs"
printf '# API\n' >"$author/docs/README.md"
g add . && g commit --quiet -m "chore: start" && g push --quiet origin HEAD:main
g checkout --quiet -b retries
for i in $(seq 30); do printf 'pub fn backoff_%s() {}\n' "$i" >>"$author/src/app.rs"; done
g commit --quiet -am "feat: backoff"
mkdir -p "$t/gh"
# The author pushes: the PR's head on "GitHub" moves.
push() {
  g push --quiet --force origin HEAD:refs/pull/45/head
  g rev-parse HEAD >"$t/gh/head"
  g rev-parse HEAD
}
c1=$(push)

cat >"$t/gh/gh" <<'EOF'
#!/bin/bash
# The calls Review makes, answered for acme/api#45 from $GH_DIR.
set -euo pipefail
d=$GH_DIR
h=$(cat "$d/head")
case "$*" in
  'auth git-credential'*) cat >/dev/null || true ;;
  'api user'*) echo you ;;
  'api graphql'*viewer*)
    jq -nc --arg h "$h" '{data: {viewer: {login: "you"}, search: {nodes: []},
      r1: {p45: {number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN", isDraft: false, headRefOid: $h, author: {login: "dana"}}}}}' ;;
  'api graphql'*) echo '{"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": []}}}}}' ;;
  'api --paginate'*) echo '[]' ;;
  'pr view 45 -R acme/api --json headRefOid --jq .headRefOid') echo "$h" ;;
  'pr view'*)
    jq -nc --arg h "$h" '{number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN",
      body: "", author: {login: "dana"}, baseRefName: "main", headRefName: "retries", headRefOid: $h, isDraft: false,
      labels: [], files: [{path: "src/app.rs"}], commits: [], additions: 30, deletions: 0, changedFiles: 1}' ;;
  'pr diff'*) git --git-dir="$ORIGIN" diff "main...$h" ;;
  'pr checks'*) echo '[]' ;;
  *) echo "gh: not in the stand-in: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$t/gh/gh"

# --- The hub -------------------------------------------------------------------

mkdir -p "$t/home" "$t/state"
echo "{\"sessions\": [], \"home\": \"$t/home\"}" >"$t/world.json"
echo '{"stream": "events", "terminals": [], "sent": [], "keys": [], "focused": [], "restarts": 0, "n": 0}' >"$t/hc.json"
cat >"$t/review.lua" <<EOF
return {
  repos = { ["acme/api"] = { checkout = "$t/checkout" } },
  reviewers = { { name = "claude", agent = "claude" }, { name = "claude-2", agent = "claude" } },
  checker = "claude",
  post = "ask",
  guides = { review = "Review it.", merge_risk = false },
  -- A push to auth/ goes back to the reviewers; a small one elsewhere, to the checker.
  on_push = function(pr)
    if pr.push_touches("auth/") then return "reviewers" end
    return pr.push_lines < 20 and "checker" or "reviewers"
  end,
}
EOF
git clone --quiet "$origin" "$t/checkout" 2>/dev/null

export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$t/wh.sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME="$runtime" \
  WH_REX="$here/fake-rex" WH_WORLD="$t/world.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP=/usr/bin/true \
  WH_GH="$t/gh/gh" GH_DIR="$t/gh" ORIGIN="$origin" WH_GIT_BASE="$t/origin" \
  WH_REVIEW_CONFIG="$t/review.lua" WH_REVIEW_DATA="$t/review" WH_REVIEW_SETTLE=3 \
  WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" \
  WH_LOOP_STEP_MS=250 # Review steps every 250 ms, not every 5 s; the waits here assume it
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS LINEAR_API_KEY
"$wh" serve >"$t/hub.log" 2>&1 &
hub=$!

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
api "$base/api/state" >/dev/null || fail "the hub didn't start"

pr() { api "$base/api/review" | jq -c '.prs[] | select(.full_key == "acme/api#45")'; }
docket() { pr | jq -r '.docket // empty'; }
# What the docket's record says, an entry's text a line.
record() { api "$base/api/dockets/$(docket)" | jq -r '.entries[] | .body // empty'; }
until_() { # what jq-filter-on-the-PR
  for _ in $(seq 120); do
    pr | jq -e "$2" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$1"
}
until_said() { # text the record should come to hold
  for _ in $(seq 120); do
    record 2>/dev/null | grep -qF -- "$1" && return 0
    sleep 0.5
  done
  fail "the record never said: $1"
}
wt1="$t/review/worktrees/acme/api/pr-45"
wt2="$t/review/worktrees/acme/api/pr-45-claude-2"
block_of() {
  if [ "$runtime" = herdr ]; then
    jq -r --arg l "$1" '[.terminals[] | select(.labels["wh.pane"] == $l) | .address][0] // empty' "$t/hc.json"
  else
    jq -r --arg l "$1" '[.sessions[].windows[].blocks[] | select(.label == $l) | .block_id][0] // empty' "$t/world.json"
  fi
}
set_pane() { # label state: the agent in that pane goes working, blocked or idle
  local b
  b=$(block_of "$1")
  if [ "$runtime" = herdr ]; then
    local ms
    ms=$(python3 -I -c 'import time; print(int(time.time() * 1000))')
    until mkdir "$t/hc.json.lock" 2>/dev/null; do sleep 0.05; done
    jq --arg a "$b" --arg s "$2" --argjson ms "$ms" \
      '(.terminals[] | select(.address == $a)) |= (.status = {state: $s, app: "claude-code"} | .status_ms = $ms)' \
      "$t/hc.json" >"$t/hc.tmp" && mv "$t/hc.tmp" "$t/hc.json"
    rmdir "$t/hc.json.lock"
  else
    local at
    at=$(perl -MTime::HiRes=gettimeofday -MPOSIX=strftime -e 'my ($s,$u)=gettimeofday; printf "%s.%03dZ\n", strftime("%Y-%m-%dT%H:%M:%S", gmtime($s)), int($u/1000)' 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%SZ)
    until mkdir "$t/world.json.lock" 2>/dev/null; do sleep 0.05; done
    jq --arg b "$b" --arg s "$2" --arg at "$at" \
      '(.sessions[].windows[].blocks[] | select(.block_id == $b) | .records) |= [{state: $s, app: "claude-code", updated_at: $at}]' \
      "$t/world.json" >"$t/world.tmp" && mv "$t/world.tmp" "$t/world.json"
    rmdir "$t/world.json.lock"
  fi
}
pasted() { # label: what was typed into that pane, one text a line
  if [ "$runtime" = herdr ]; then
    jq -r --arg t "$(block_of "$1")" '.sent[]? | select(.terminal == $t) | .text' "$t/hc.json"
  else
    jq -r --arg b "$(block_of "$1")" '.pasted[]? | select(.block == $b) | .text' "$t/world.json"
  fi
}
remove_pane() { # label
  local gone
  gone=$(block_of "$1")
  if [ "$runtime" = herdr ]; then
    until mkdir "$t/hc.json.lock" 2>/dev/null; do sleep 0.05; done
    jq --arg a "$gone" '.terminals |= [.[] | select(.address != $a)]' "$t/hc.json" >"$t/hc.tmp" && mv "$t/hc.tmp" "$t/hc.json"
    rmdir "$t/hc.json.lock"
  else
    until mkdir "$t/world.json.lock" 2>/dev/null; do sleep 0.05; done
    jq --arg b "$gone" '(.sessions[].windows[]).blocks |= [.[] | select(.block_id != $b)]' "$t/world.json" >"$t/world.tmp" && mv "$t/world.tmp" "$t/world.json"
    rmdir "$t/world.json.lock"
  fi
}
at() { git -C "$1" rev-parse HEAD; }
s7() { printf '%s' "${1:0:7}"; }

# --- A round starts --------------------------------------------------------------

step "a round starts with two reviewers"
"$wh" review on >/dev/null
"$wh" review resume >/dev/null
"$wh" review pickup acme/api 45 >/dev/null
until_ "round 1 doesn't start" '.state == "reviewing" and .phase == "reviewer" and .round == 1 and (.reviewers | length) == 2'
[ -f "$wt1/.tmp/rounds/1/task.md" ] && [ -f "$wt2/.tmp/rounds/1/task.md" ] || fail "a reviewer has no task"
for _ in $(seq 20); do [ -n "$(pasted api-45-claude-2)" ] && break; sleep 0.5; done
pasted api-45 | grep -q "rounds/1/task.md" || fail "claude wasn't handed its task"
pasted api-45-claude-2 | grep -q "rounds/1/task.md" || fail "claude-2 wasn't handed its task"
[ "$(at "$wt1")" = "$c1" ] || fail "claude's worktree isn't at the PR's head"
ok "both reviewers have their task, at $(s7 "$c1")"

# --- A push while both are at work ----------------------------------------------

step "a push to auth/ while claude works and claude-2 asks a question: claude is told at its next step"
set_pane api-45 working
set_pane api-45-claude-2 blocked
sleep 1
printf 'pub fn login() { check_lockout(); }\n' >"$author/auth/login.rs"
g commit --quiet -am "fix: lock out after five tries"
c2=$(push)
"$wh" review check >/dev/null
until_said "the reviewers review the new commits, because \`on_push\` in review.lua returned reviewers"
until_said "Sent the commits up to $(s7 "$c2") to claude (at its next step)."
told="The PR's head moved to $(s7 "$c2"). Finish the step you're on, then read .tmp/rounds/1/delta-$(s7 "$c2").md"
pasted api-45 | grep -qF "$told" || fail "claude wasn't told"
pasted api-45-claude-2 | grep -qF "$told" && fail "claude-2 was typed into while it asked a question"
[ "$(at "$wt1")" = "$c1" ] && [ "$(at "$wt2")" = "$c1" ] || fail "a worktree was moved under a reviewer at work"
grep -q "auth/login.rs" "$wt1/.tmp/context/round-1/push-$(s7 "$c1").diff" || fail "claude has no diff of what's new"
grep -qF "git checkout --detach $c2" "$wt1/.tmp/rounds/1/delta-$(s7 "$c2").md" || fail "the brief doesn't say how to move to the new head"
ok "claude told mid-work, with the diff and the brief; claude-2 left alone; no worktree moved"

step "claude-2's question is answered: the hub moves its worktree and hands it the commits"
set_pane api-45-claude-2 idle
until_said "Sent the commits up to $(s7 "$c2") to claude-2."
for _ in $(seq 20); do pasted api-45-claude-2 | grep -qF "$told" && break; sleep 0.5; done
pasted api-45-claude-2 | grep -qF "$told" || fail "claude-2 wasn't handed the commits"
[ "$(at "$wt2")" = "$c2" ] || fail "claude-2's worktree is still at $(s7 "$(at "$wt2")")"
ok "claude-2 at $(s7 "$c2"), with its task"

step "a READY_TO_POST written before the message doesn't count"
echo READY_TO_POST >"$wt1/.tmp/status.txt"
echo READY_TO_POST >"$wt2/.tmp/status.txt"
set_pane api-45 idle
sleep 3 # a dozen of Review's steps
pr | jq -e '.phase == "reviewer"' >/dev/null || fail "the checker started on drafts of the old head"
ok "still with the reviewers"

step "they finish on the new head; the hub moves the worktree claude left behind"
echo "READY_TO_POST $(s7 "$c2")" >"$wt1/.tmp/status.txt"
echo "READY_TO_POST $(s7 "$c2")" >"$wt2/.tmp/status.txt"
until_ "the checker doesn't start" '.phase == "checking"'
[ "$(at "$wt1")" = "$c2" ] || fail "claude's worktree is still at $(s7 "$(at "$wt1")")"
grep -q "came to you rather than back" "$wt1/.tmp/rounds/1/check.md" && fail "the checker was told of a push the reviewers covered"
ok "the checker checks $(s7 "$c2"), in worktrees at $(s7 "$c2")"

step "the checked review waits for you"
echo '{"event": "APPROVE", "verdict": "Looks right.", "findings": []}' >"$wt1/.tmp/rounds/1/review.verified.json"
echo AWAITING_APPROVAL >"$wt1/.tmp/status.txt"
until_ "the round doesn't wait for you" '.phase == "awaiting"'
ok "awaiting your word"

# --- Two small pushes, a second apart ------------------------------------------

step "two small pushes a second apart: followed once, by the checker alone"
n_claude=$(pasted api-45 | wc -l)
n_claude2=$(pasted api-45-claude-2 | wc -l)
printf '// retries are capped\n' >>"$author/src/app.rs"
g commit --quiet -am "docs: note the cap"
c3=$(push)
"$wh" review check >/dev/null
sleep 1
printf '// and jittered\n' >>"$author/src/app.rs"
g commit --quiet -am "docs: note the jitter"
c4=$(push)
"$wh" review check >/dev/null
until_said "The head moved from $(s7 "$c2") to $(s7 "$c4"): the checker reviews the new commits itself, because \`on_push\` in review.lua returned checker."
record | grep -qF "to $(s7 "$c3"):" && fail "the first of the two pushes was followed on its own"
until_ "the checker doesn't start again" '.phase == "checking" and .round_head == "'"$c4"'"'
check="$wt1/.tmp/rounds/1/check.md"
grep -qF "push-$(s7 "$c2").diff" "$check" || fail "the checker isn't told what's new since the drafts"
grep -qF "review.verified-$(s7 "$c2").json" "$check" || fail "the checker isn't told of the check it replaces"
[ -f "$wt1/.tmp/rounds/1/review.verified-$(s7 "$c2").json" ] || fail "the checked review it replaces is gone"
[ "$(pasted api-45 | wc -l)" = "$n_claude" ] && [ "$(pasted api-45-claude-2 | wc -l)" = "$n_claude2" ] || fail "a reviewer was asked again"
ok "one follow, to $(s7 "$c4"); the checker starts from the check of $(s7 "$c2"); the reviewers weren't asked"

# --- The base merged in -----------------------------------------------------------

step "the base merged in: the checker checks again, and the reviewers aren't asked"
g checkout --quiet main
printf '# API\n\nRetries back off.\n' >"$author/docs/README.md"
g commit --quiet -am "docs: retries" && g push --quiet origin HEAD:main
g checkout --quiet retries
g merge --quiet --no-edit main
c5=$(push)
"$wh" review check >/dev/null
until_said "The head moved from $(s7 "$c4") to $(s7 "$c5"), but the PR's own diff didn't change: the checker checks again."
until_ "the checker doesn't start on the merge" '.phase == "checking" and .round_head == "'"$c5"'"'
[ "$(pasted api-45 | wc -l)" = "$n_claude" ] && [ "$(pasted api-45-claude-2 | wc -l)" = "$n_claude2" ] || fail "a reviewer was asked again"
"$wh" verify "$(docket)" >/dev/null || fail "the docket's record doesn't verify"
ok "checked again at $(s7 "$c5"); the record verifies"

# --- A push to auth/ with a reviewer's pane gone ----------------------------------

step "a push to auth/ while the checker checks, and claude's pane is gone: its pane opens again"
remove_pane api-45
printf 'pub fn login() { check_lockout(); audit(); }\n' >"$author/auth/login.rs"
g commit --quiet -am "fix: audit lockouts"
c6=$(push)
"$wh" review check >/dev/null
until_said "Sent the commits up to $(s7 "$c6") to claude (in a pane opened again), claude-2."
for _ in $(seq 20); do pasted api-45 | grep -qF "delta-$(s7 "$c6").md" && break; sleep 0.5; done
pasted api-45 | grep -qF "delta-$(s7 "$c6").md" || fail "claude's new pane wasn't handed the commits"
[ "$(at "$wt1")" = "$c6" ] && [ "$(at "$wt2")" = "$c6" ] || fail "a worktree isn't at $(s7 "$c6")"
grep -qF "push-$(s7 "$c2").diff" "$wt2/.tmp/rounds/1/delta-$(s7 "$c6").md" || fail "claude-2 isn't sent what's new since its own draft"
pr | jq -e '.phase == "reviewer"' >/dev/null || fail "the checker kept checking a head that's gone"
ok "the checker stopped; both reviewers have what's new since their drafts, one in a pane opened again"

printf '\nReview end to end (%s), a push mid-round: every step passed.\n' "$runtime"
