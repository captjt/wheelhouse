#!/usr/bin/env bash
# Review, end to end: a scratch hub with a made-up Rex (scripts/fake-rex),
# a made-up gh (wrapping scripts/fake-gh) and a local origin. On Rex (default),
# runs the Fleet v2 path through the dispatcher, blind/isolated worker
# workspaces, Command::Refresh + Deliver, exec_results, dispatch::finish, and
# the single publisher. On Herdr, keeps M1's legacy worktree path. Nothing
# touches your Rex, GitHub, Linear, or ~/.config.
#
#   scripts/review-e2e.sh                  # run v2 path on Rex; exits non-zero on first failure
#   WH_RUNTIME=herdr scripts/review-e2e.sh # run legacy path on Herdr
#   scripts/review-e2e.sh herdr            # same as WH_RUNTIME=herdr
#   KEEP=1 scripts/review-e2e.sh           # keep the scratch directory to look at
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
  printf '\nRuns: %s\n' "$(api "$base/api/v1/runs" 2>/dev/null)" >&2
  printf '\nEffects: %s\n' "$(api "$base/api/v1/effects" 2>/dev/null)" >&2
  printf '\nWorkers: %s\n' "$(api "$base/api/v1/workers" 2>/dev/null)" >&2
  printf '\nReview: %s\n' "$(api "$base/api/review" 2>/dev/null | jq -c 'del(.prs)')" >&2
  printf '\nthe record:\n%s\n' "$(record 2>/dev/null | tail -15)" >&2
  printf '\nthe hub log:\n' >&2
  tail -35 "$t/hub.log" >&2
  exit 1
}

wh="$root/target/release/faults/wh"
if [ -z "${WH_E2E_BUILT:-}" ]; then # scripts/e2e.sh builds once
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "${wh%/wh}"
  cp "$root/target/release/wh" "$wh"
fi
command -v luajit >/dev/null || [ -x /opt/homebrew/bin/luajit ] || { echo "review-e2e: needs LuaJIT (brew install luajit)" >&2; exit 1; }

# --- The origin, the PR, a stand-in gh wrapping scripts/fake-gh ---------------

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
mkdir -p "$t/gh" "$t/fake-gh"
printf 'you\n' >"$t/fake-gh/login"
printf '[]' >"$t/fake-gh/reviews.json"
printf '[{"id":9001,"repo":"acme/api","pr":45,"number":45,"user":{"login":"dana"},"body":"Does backoff cap?"}]' >"$t/fake-gh/comments.json"
printf '[]' >"$t/fake-gh/issue_comments.json"

# The author pushes: the PR's head on "GitHub" moves.
push() {
  local sha
  g push --quiet --force origin HEAD:refs/pull/45/head
  sha=$(g rev-parse HEAD)
  printf '%s\n' "$sha" >"$t/gh/head"
  jq -nc --arg h "$sha" '[{
    number: 45, repo: "acme/api",
    url: "https://github.com/acme/api/pull/45",
    html_url: "https://github.com/acme/api/pull/45",
    state: "open", title: "Retry with backoff", body: "", draft: false,
    head: {ref: "retries", sha: $h}, head_sha: $h,
    base: {ref: "main"}, user: {login: "dana"}
  }]' >"$t/fake-gh/prs.json"
  printf '%s\n' "$sha"
}
c1=$(push)

cat >"$t/gh/gh" <<EOF
#!/bin/bash
# Answers Review's read calls for acme/api#45 from \$WH_GH_DIR/\$WH_FAKE_GH and
# delegates all REST API calls (including publisher writes and lookups) to
# scripts/fake-gh.
set -euo pipefail
d=\$WH_GH_DIR
h=\$(cat "\$d/head")
case "\$*" in
  'auth git-credential'*) cat >/dev/null || true ;;
  'api graphql'*viewer*)
    jq -nc --arg h "\$h" '{data: {viewer: {login: "you"}, search: {nodes: []},
      r1: {p45: {number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN", isDraft: false, headRefOid: \$h, author: {login: "dana"}}}}}' ;;
  'api graphql'*) echo '{"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": []}}}}}' ;;
  'pr view 45 -R acme/api --json headRefOid --jq .headRefOid') echo "\$h" ;;
  'pr view'*)
    jq -nc --arg h "\$h" '{number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN",
      body: "", author: {login: "dana"}, baseRefName: "main", headRefName: "retries", headRefOid: \$h, isDraft: false,
      labels: [], files: [{path: "src/app.rs"}], commits: [], additions: 30, deletions: 0, changedFiles: 1}' ;;
  'pr diff'*) git --git-dir="\$ORIGIN" diff "main...\$h" ;;
  'pr checks'*) echo '[]' ;;
  *) exec "$here/fake-gh" "\$@" ;;
esac
EOF
chmod +x "$t/gh/gh"

# --- The hub ------------------------------------------------------------------

mkdir -p "$t/home" "$t/state"
echo "{\"sessions\": [], \"home\": \"$t/home\"}" >"$t/world.json"
echo '{"stream": "events", "terminals": [], "sent": [], "keys": [], "focused": [], "restarts": 0, "n": 0}' >"$t/hc.json"
if [ "$runtime" = rex ]; then
  cat >"$t/review.lua" <<EOF
return {
  repos = { ["acme/api"] = { checkout = "$t/checkout" } },
  reviewers = { { name = "codex", agent = "codex" }, { name = "codex-2", agent = "codex" } },
  checker = "codex",
  post = "ask",
  guides = { review = "Review it.", merge_risk = false },
  -- A push to auth/ goes back to the reviewers; a small one elsewhere, to the checker.
  on_push = function(pr)
    if pr.push_touches("auth/") then return "reviewers" end
    return pr.push_lines < 20 and "checker" or "reviewers"
  end,
}
EOF
else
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
fi
git clone --quiet "$origin" "$t/checkout" 2>/dev/null

export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$t/wh.sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME="$runtime" \
  WH_REX="$here/fake-rex" WH_WORLD="$t/world.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP=/usr/bin/true \
  WH_GH="$t/gh/gh" WH_FAKE_GH="$t/fake-gh" WH_GH_DIR="$t/gh" ORIGIN="$origin" WH_GIT_BASE="$t/origin" \
  WH_REVIEW_CONFIG="$t/review.lua" WH_REVIEW_DATA="$t/review" WH_REVIEW_SETTLE=3 \
  WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" \
  WH_LOOP_STEP_MS=250 # Review and publisher step every 250 ms, not every 5 s
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS LINEAR_API_KEY
"$wh" serve >"$t/hub.log" 2>&1 &
hub=$!

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
api "$base/api/state" >/dev/null || fail "the hub didn't start"

pr() { api "$base/api/review" | jq -c '.prs[] | select(.full_key == "acme/api#45")'; }
docket() { pr | jq -r '.docket // empty'; }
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
block_of() {
  if [ "$runtime" = herdr ]; then
    jq -r --arg l "$1" '[.terminals[] | select(.labels["wh.pane"] == $l) | .address][0] // empty' "$t/hc.json"
  else
    jq -r --arg l "$1" '[.sessions[].windows[].blocks[] | select(.label == $l) | .block_id][0] // empty' "$t/world.json"
  fi
}
pasted() { # label: what was typed into that pane, one text a line
  if [ "$runtime" = herdr ]; then
    jq -r --arg t "$(block_of "$1")" '.sent[]? | select(.terminal == $t) | .text' "$t/hc.json"
  else
    jq -r --arg b "$(block_of "$1")" '.pasted[]? | select(.block == $b) | .text' "$t/world.json"
  fi
}
at() { git -C "$1" rev-parse HEAD; }
s7() { printf '%s' "${1:0:7}"; }

# ==============================================================================
# Fleet v2 path on Rex (dispatcher + worker workspaces + single publisher)
# ==============================================================================
if [ "$runtime" = rex ]; then
  until_run() { # what run_id jq-filter
    for _ in $(seq 120); do
      api "$base/api/v1/runs/$2" 2>/dev/null | jq -e "$3" >/dev/null 2>&1 && return 0
      sleep 0.5
    done
    fail "$1"
  }
  ws_of() { printf '%s/worker/ws/%s.1' "$t/state" "$1"; }

  step "embedded worker registers and receives project grant for acme/api"
  emb_label=""
  for _ in $(seq 60); do
    emb_label=$(api "$base/api/v1/workers" 2>/dev/null | jq -r '.workers[] | select(.kind == "embedded" and .state == "active" and .observation.quality == "current") | .label' | head -1)
    [ -n "$emb_label" ] && break
    sleep 0.25
  done
  [ -n "$emb_label" ] || fail "embedded worker never became active"
  "$wh" workers grant "$emb_label" --projects '*' --json >/dev/null || fail "granting projects to $emb_label"
  ok "embedded worker $emb_label active and granted projects=*"

  step "v2 round starts with two blind dispatched reviewers and no hub worktree"
  "$wh" review on >/dev/null
  "$wh" review resume >/dev/null
  "$wh" review pickup acme/api 45 >/dev/null
  until_ "round 1 doesn't start on v2" '.state == "reviewing" and .phase == "reviewer" and .round == 1 and .engine == "v2" and (.reviewers | length) == 2'
  run1=$(pr | jq -r '.reviewers[] | select(.name == "codex") | .run')
  run2=$(pr | jq -r '.reviewers[] | select(.name == "codex-2") | .run')
  [ -n "$run1" ] && [ -n "$run2" ] || fail "reviewers have no run IDs"
  until_run "codex reviewer didn't reach running" "$run1" '.status == "running"'
  until_run "codex-2 reviewer didn't reach running" "$run2" '.status == "running"'
  ws1=$(ws_of "$run1")
  ws2=$(ws_of "$run2")
  [ ! -d "$t/review/worktrees/acme/api/pr-45" ] || fail "v2 created a legacy hub worktree"
  [ -f "$ws1/.tmp/inputs/brief/ground-rules.md" ] && [ -f "$ws1/.tmp/inputs/brief/codex.md" ] && [ -f "$ws1/.tmp/inputs/context/pr.json" ] || fail "codex inputs missing in $ws1"
  [ -f "$ws2/.tmp/inputs/brief/ground-rules.md" ] && [ -f "$ws2/.tmp/inputs/brief/codex-2.md" ] && [ -f "$ws2/.tmp/inputs/context/pr.json" ] || fail "codex-2 inputs missing in $ws2"
  [ "$(at "$ws1")" = "$c1" ] && [ "$(at "$ws2")" = "$c1" ] || fail "blind reviewer workspaces aren't at $(s7 "$c1")"
  for _ in $(seq 30); do
    pasted api-45 | grep -q "ground-rules.md" && pasted api-45-codex-2 | grep -q "ground-rules.md" && break
    sleep 0.5
  done
  pasted api-45 | grep -q "ground-rules.md" || fail "codex wasn't delivered initial prompt"
  pasted api-45-codex-2 | grep -q "ground-rules.md" || fail "codex-2 wasn't delivered initial prompt"
  [ ! -f "$t/fake-gh/writes.jsonl" ] || fail "unexpected GitHub writes before posting"
  ok "both blind reviewers running ($run1, $run2) with .tmp/inputs/ at $(s7 "$c1"), zero hub worktrees"

  step "mid-round push to auth/: Command::Refresh fetches refs/wh/round-head and delivers delta"
  printf 'pub fn login() { check_lockout(); }\n' >"$author/auth/login.rs"
  g commit --quiet -am "fix: lock out after five tries"
  c2=$(push)
  "$wh" review check >/dev/null
  until_said "the reviewers review the new commits, because \`on_push\` in review.lua returned reviewers"
  until_said "Sent the commits up to $(s7 "$c2") to"
  for ws in "$ws1" "$ws2"; do
    for _ in $(seq 30); do
      [ "$(git -C "$ws" rev-parse --verify --quiet refs/wh/round-head 2>/dev/null || true)" = "$c2" ] && break
      sleep 0.5
    done
    [ "$(git -C "$ws" rev-parse refs/wh/round-head)" = "$c2" ] || fail "refs/wh/round-head wasn't refreshed to $(s7 "$c2") in $ws"
    [ "$(at "$ws")" = "$c1" ] || fail "Command::Refresh moved HEAD under a running reviewer"
  done
  for lbl in api-45 api-45-codex-2; do
    for _ in $(seq 30); do
      pasted "$lbl" | grep -qF "refs/wh/round-head" && break
      sleep 0.5
    done
    pasted "$lbl" | grep -qF "refs/wh/round-head" || fail "$lbl didn't receive delta Deliver"
  done
  ok "both reviewers refreshed refs/wh/round-head to $(s7 "$c2") without moving HEAD, and received delta"

  step "stale READY_TO_POST ignored; v2 drafts at $(s7 "$c2") admitted -> dispatch::finish -> isolated checker"
  for ws in "$ws1" "$ws2"; do
    mkdir -p "$ws/.tmp/rounds/1"
    printf '{"event":"APPROVE","verdict":"Draft.","findings":[]}\n' >"$ws/.tmp/rounds/1/review.json"
    printf '# Draft report\n' >"$ws/.tmp/rounds/1/report.md"
    printf 'READY_TO_POST\n' >"$ws/.tmp/status.txt"
  done
  sleep 2
  pr | jq -e '.phase == "reviewer"' >/dev/null || fail "checker started on stale READY_TO_POST"
  for ws in "$ws1" "$ws2"; do
    printf 'READY_TO_POST %s\n' "$(s7 "$c2")" >"$ws/.tmp/status.txt"
  done
  until_ "checker didn't start on admitted v2 drafts" '.phase == "checking" and (.checker_run != null)'
  chk1=$(pr | jq -r '.checker_run')
  until_run "checker $chk1 didn't reach running" "$chk1" '.status == "running"'
  until_run "codex reviewer didn't end completed" "$run1" '.status == "ended"'
  until_run "codex-2 reviewer didn't end completed" "$run2" '.status == "ended"'
  ws_chk1=$(ws_of "$chk1")
  [ "$(at "$ws_chk1")" = "$c2" ] || fail "checker workspace isn't at $(s7 "$c2")"
  [ -f "$ws_chk1/.tmp/inputs/brief/check.md" ] || fail "checker missing check.md input"
  [ -f "$ws_chk1/.tmp/inputs/draft/codex-review.json" ] && [ -f "$ws_chk1/.tmp/inputs/draft/codex-2-review.json" ] || fail "checker missing admitted drafts in .tmp/inputs/draft/"
  ok "reviewers finished; isolated checker ($chk1) running at $(s7 "$c2") with both drafts"

  step "checker admits verified result -> awaiting"
  mkdir -p "$ws_chk1/.tmp/rounds/1"
  cat >"$ws_chk1/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"Looks right.","implementation":"Adds backoff helpers.","findings":[],"replies":[{"comment_id":9001,"body":"Confirmed backoff caps cleanly."}]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk1/.tmp/status.txt"
  until_ "round didn't enter awaiting" '.phase == "awaiting"'
  [ ! -f "$t/fake-gh/writes.jsonl" ] || fail "GitHub was written to before owner authorization"
  ok "awaiting your word; zero GitHub writes"

  step "two small pushes a second apart: followed once by a fresh checker alone"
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
  until_ "checker didn't supersede on small push" '.phase == "checking" and .round_head == "'"$c4"'" and .checker_run != "'"$chk1"'"'
  chk2=$(pr | jq -r '.checker_run')
  until_run "checker $chk2 didn't reach running" "$chk2" '.status == "running"'
  ws_chk2=$(ws_of "$chk2")
  [ -f "$ws_chk2/.tmp/inputs/context/push-$(s7 "$c2").diff" ] || fail "checker $chk2 missing push diff input"
  [ -f "$ws_chk2/.tmp/inputs/draft/review.verified-$(s7 "$c2").json" ] || fail "checker $chk2 missing prior checked review input"
  [ "$(pr | jq -r '.reviewers[] | select(.name == "codex") | .run')" = "$run1" ] || fail "codex reviewer was restarted on small push"
  ok "checker-only refresh ($chk2) at $(s7 "$c4") with prior check and push diff; reviewers untouched"

  step "base merged in: repointed checker-only refresh"
  g checkout --quiet main
  printf '# API\n\nRetries back off.\n' >"$author/docs/README.md"
  g commit --quiet -am "docs: retries" && g push --quiet origin HEAD:main
  g checkout --quiet retries
  g merge --quiet --no-edit main
  c5=$(push)
  "$wh" review check >/dev/null
  until_said "The head moved from $(s7 "$c4") to $(s7 "$c5"), but the PR's own diff didn't change: the checker checks again."
  until_ "checker didn't start on repoint" '.phase == "checking" and .round_head == "'"$c5"'" and .checker_run != "'"$chk2"'"'
  chk3=$(pr | jq -r '.checker_run')
  until_run "checker $chk3 didn't reach running" "$chk3" '.status == "running"'
  ws_chk3=$(ws_of "$chk3")
  [ "$(pr | jq -r '.reviewers[] | select(.name == "codex") | .run')" = "$run1" ] || fail "codex reviewer was restarted on base merge"
  ok "repointed checker ($chk3) running at $(s7 "$c5"); reviewers untouched"

  step "checker finishes at $(s7 "$c5") -> preview proposes effects -> post authorizes -> publisher posts via fake-gh"
  mkdir -p "$ws_chk3/.tmp/rounds/1"
  cat >"$ws_chk3/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"Looks right after rebase.","implementation":"Adds backoff helpers.","findings":[],"replies":[{"comment_id":9001,"body":"Confirmed backoff caps cleanly."}]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk3/.tmp/status.txt"
  until_ "round didn't enter awaiting at c5" '.phase == "awaiting" and .round_head == "'"$c5"'"'

  preview_json=$("$wh" review preview acme/api 45 --json)
  printf '%s' "$preview_json" | jq -e '.dry_run == true and (.effect | length) > 0 and (.replies | length) == 1' >/dev/null || fail "bad preview response: $preview_json"
  [ ! -f "$t/fake-gh/writes.jsonl" ] || fail "preview wrote to GitHub"

  post_json=$("$wh" review post acme/api 45 --json)
  printf '%s' "$post_json" | jq -e '.state == "authorized"' >/dev/null || fail "post didn't authorize effect: $post_json"

  until_ "publisher and review::on_effect didn't mark round posted" '.state == "posted"'
  for _ in $(seq 40); do
    [ -f "$t/fake-gh/writes.jsonl" ] && [ "$(wc -l <"$t/fake-gh/writes.jsonl" | tr -d ' ')" -ge 2 ] && break
    sleep 0.25
  done
  [ -f "$t/fake-gh/writes.jsonl" ] || fail "publisher wrote nothing to fake-gh"
  n_reviews=$(jq -s '[.[] | select(.kind == "review")] | length' "$t/fake-gh/writes.jsonl")
  n_replies=$(jq -s '[.[] | select(.kind == "reply")] | length' "$t/fake-gh/writes.jsonl")
  [ "$n_reviews" = "1" ] && [ "$n_replies" = "1" ] || fail "expected 1 review + 1 reply, got reviews=$n_reviews replies=$n_replies"
  jq -se --arg m "<!-- pr-review round=1 head=$c5 v=1 -->" 'any(.[]; .kind == "review" and (.body | contains($m)))' "$t/fake-gh/writes.jsonl" >/dev/null || fail "posted review missing v1 marker"
  jq -se 'any(.[]; .kind == "reply" and (.body | contains("<!-- wh-effect ")))' "$t/fake-gh/writes.jsonl" >/dev/null || fail "posted reply missing effect marker"
  "$wh" verify "$(docket)" >/dev/null || fail "the docket's record doesn't verify"
  ok "publisher posted 1 review + 1 reply through fake-gh, review::on_effect marked round posted, record verified"

  step "plain release binary smoke pass (Review off)"
  kill "$hub" 2>/dev/null || true
  wait "$hub" 2>/dev/null || true
  hub=""
  plain_wh="$root/target/release/wh"
  if [ -z "${WH_E2E_BUILT:-}" ]; then
    cargo build --release --quiet --manifest-path "$root/Cargo.toml"
  fi
  mkdir -p "$t/plain-home" "$t/plain-state"
  HOME="$t/plain-home" WH_STATE="$t/plain-state" WH_SOCKET="$t/plain-wh.sock" \
    WH_REVIEW_CONFIG="$t/none-review.lua" "$plain_wh" serve >"$t/plain-hub.log" 2>&1 &
  hub=$!
  for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
  api "$base/api/state" >/dev/null || fail "plain release hub didn't start"
  api "$base/api/review" | jq -e '.enabled == false' >/dev/null || fail "plain release hub reported review enabled unexpectedly"
  kill "$hub" 2>/dev/null || true
  wait "$hub" 2>/dev/null || true
  hub=""
  ok "plain release binary served /api/state and /api/review cleanly"

  printf '\nReview end to end (rex v2), dispatcher + publisher: every step passed.\n'
  exit 0
fi

# ==============================================================================
# Legacy path on Herdr (preserved unchanged for D8)
# ==============================================================================
wt1="$t/review/worktrees/acme/api/pr-45"
wt2="$t/review/worktrees/acme/api/pr-45-claude-2"
set_pane() { # label state: the agent in that pane goes working, blocked or idle
  local b ms
  b=$(block_of "$1")
  ms=$(python3 -I -c 'import time; print(int(time.time() * 1000))')
  until mkdir "$t/hc.json.lock" 2>/dev/null; do sleep 0.05; done
  jq --arg a "$b" --arg s "$2" --argjson ms "$ms" \
    '(.terminals[] | select(.address == $a)) |= (.status = {state: $s, app: "claude-code"} | .status_ms = $ms)' \
    "$t/hc.json" >"$t/hc.tmp" && mv "$t/hc.tmp" "$t/hc.json"
  rmdir "$t/hc.json.lock"
}
remove_pane() { # label
  local gone
  gone=$(block_of "$1")
  until mkdir "$t/hc.json.lock" 2>/dev/null; do sleep 0.05; done
  jq --arg a "$gone" '.terminals |= [.[] | select(.address != $a)]' "$t/hc.json" >"$t/hc.tmp" && mv "$t/hc.tmp" "$t/hc.json"
  rmdir "$t/hc.json.lock"
}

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
sleep 3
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
