#!/usr/bin/env bash
# Review, end to end: a scratch hub with a made-up Rex (scripts/fake-rex),
# a made-up gh (wrapping scripts/fake-gh) and a local origin. Runs the Fleet v2
# path through the dispatcher, blind/isolated worker workspaces,
# Command::Refresh + Deliver, exec_results, dispatch::finish, and the single
# publisher. Nothing touches your Rex, GitHub, Linear, or ~/.config.
#
#   scripts/review-e2e.sh                  # exits non-zero on first failure
#   KEEP=1 scripts/review-e2e.sh           # keep the scratch directory to look at
set -euo pipefail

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

# shellcheck source=scripts/m4-e2e-lib.sh
. "$here/m4-e2e-lib.sh"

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

m4_write_review_gh "$t/gh/gh" "$here/fake-gh"

# --- The hub ------------------------------------------------------------------

mkdir -p "$t/home" "$t/state"
echo "{\"sessions\": [], \"home\": \"$t/home\"}" >"$t/world.json"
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
git clone --quiet "$origin" "$t/checkout" 2>/dev/null

export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$t/wh.sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 \
  WH_REX="$here/fake-rex" WH_WORLD="$t/world.json" \
  WH_GH="$t/gh/gh" WH_FAKE_GH="$t/fake-gh" WH_GH_DIR="$t/gh" ORIGIN="$origin" WH_GIT_BASE="$t/origin" \
  WH_REVIEW_CONFIG="$t/review.lua" WH_REVIEW_DATA="$t/review" WH_REVIEW_SETTLE=3 \
  WH_BUILD_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" \
  WH_LOOP_STEP_MS=250 # Review and publisher step every 250 ms, not every 5 s
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK WH_SETTINGS LINEAR_API_KEY
"$wh" serve >"$t/hub.log" 2>&1 &
hub=$!

m4_wait_hub "$base" 60 || fail "the hub didn't start"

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
  jq -r --arg l "$1" '[.sessions[].windows[].blocks[] | select(.label == $l) | .block_id][0] // empty' "$t/world.json"
}
pasted() { # label: what was typed into that pane, one text a line
  jq -r --arg b "$(block_of "$1")" '.pasted[]? | select(.block == $b) | .text' "$t/world.json"
}

# ==============================================================================
# Fleet v2 path on Rex (dispatcher + worker workspaces + single publisher)
# ==============================================================================
  until_run() { m4_wait_run "$base" "$1" "$2" "$3"; }
ws_of() { printf '%s/worker/ws/%s.1' "$t/state" "$1"; }

step "embedded worker registers and receives project grant for acme/api"
emb_label=$(m4_wait_embedded_worker "$base" 60) || fail "embedded worker never became active"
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
