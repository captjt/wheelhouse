#!/usr/bin/env bash
# Build, end to end, on a scratch hub with stand-ins: a made-up Rex
# (scripts/fake-rex) and herdr-core (scripts/fake-hc), a made-up gh
# (scripts/fake-gh), and a local origin.
# On Rex, Build runs on the Fleet v2 dispatcher (writable lineage, isolated
# checker and blind pre-reviewers from verified ReturnBundles, outward writes
# through the publisher with drop-after-write recovery on PR open, and
# Refresh on base updates). On Herdr, Build runs on the legacy path (D8).
# This script plays the builder and the checker (writing their files, as
# the briefs ask) and you (answering each ask through the API). Nothing
# touches your Rex, your Herdr, GitHub, Linear, or ~/.config.
#
#   scripts/build-e2e.sh           # run it; exits non-zero on the first failure
#   scripts/build-e2e.sh herdr     # the same, with the agents' panes in Herdr
#   KEEP=1 scripts/build-e2e.sh    # keep the scratch directory to look at
#
# It goes: plan → approve → build → check → a witnessed check that fails
# and sends it back → a pre-review that sends it back, then passes it →
# open the PR (and `wh check` by hand); then a round on
# review feedback and a failing check (a reply that speaks in the first
# person is refused first), pushed with its replies; then a round on a base
# that moved, merged in and pushed; then the merge, which cleans up. Then
# Linear intake (a stand-in Linear): a labeled issue starts a Build, an
# issue in your cycle is offered one, and a skip label is left alone.
# Last, Verify and Settings: what D-1's done rests on, the rule for done,
# hold, the attention list, and settings and guides changed through the API.
set -euo pipefail

runtime=${1:-rex}
case $runtime in rex | herdr) ;; *) echo "usage: $0 [rex|herdr]" >&2; exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(mktemp -d)
port=${PORT:-7614}
base="http://127.0.0.1:$port"
hub=""
hub_b=""
linear=""
sock_b=""
cleanup() {
  for p in "$hub" "${hub_b:-}" "${linear:-}"; do
    [ -n "$p" ] || continue
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  done
  for s in "${WH_SOCKET:-}" "${sock_b:-}"; do [ -z "$s" ] || pkill -f -- "--socket $s" 2>/dev/null || true; done
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t" 2>/dev/null || { sleep 1; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nthe Build: %s\n' "$(task 2>/dev/null)" >&2
  printf '\nthe effects: %s\n' "$(api "$base/api/v1/effects?docket=D-1" 2>/dev/null)" >&2
  printf '\nthe hub log:\n' >&2
  tail -25 "$t/hub.log" >&2
  exit 1
}

wh="$root/target/release/faults/wh"
if [ -z "${WH_E2E_BUILT:-}" ] || [ ! -x "$wh" ]; then
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "${wh%/wh}"
  cp "$root/target/release/wh" "$wh"
fi

# --- The origin, the checkout, the world -------------------------------------

origin="$t/origin/acme/api.git"
git init --bare --quiet -b main "$origin"
git clone --quiet "$origin" "$t/checkout" 2>/dev/null
(
  cd "$t/checkout"
  git config user.email you@example.com
  git config user.name You
  printf 'export function deliver() {}\n' >deliver.ts
  git add . && git commit --quiet -m "chore: start"
  git push --quiet origin HEAD:main
)
mkdir -p "$t/home" "$t/gh" "$t/state"
echo you >"$t/gh/login"
echo "{\"sessions\": [], \"home\": \"$t/home\", \"host_id\": \"host-a\", \"instance_id\": \"rex-boot-1\"}" >"$t/world.json"
cat >"$t/build.lua" <<EOF
return {
  repos = { ["acme/api"] = {
    checkout = "$t/checkout",
    -- The hub runs these itself, at each checked commit: test must pass,
    -- lint only informs.
    checks = { test = "! grep -q TODO deliver.ts", lint = { run = "echo 'style: one nit' >&2; exit 1", required = false } },
  } },
  sources = { linear = { teams = { ENG = "acme/api" }, label = "agent", cycle = true, skip_label = "no-agent" } },
  prereview = { reviewers = { "codex", "pi" } },
}
EOF
# Linear: a stand-in server, with no issues until the last part.
lport=$((port + 1))
echo '[]' >"$t/linear.json"
python3 "$here/fake-linear.py" "$lport" "$t/linear.json" &
linear=$!

export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$t/wh.sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_KEY=test WH_LINEAR_ENDPOINT="http://127.0.0.1:$lport/graphql" \
  WH_REX="$here/fake-rex" WH_WORLD="$t/world.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP=/usr/bin/true WH_RUNTIME="$runtime" \
  WH_GH="$here/fake-gh" WH_FAKE_GH="$t/gh" WH_GIT_BASE="$t/origin" WH_BUILD_CONFIG="$t/build.lua" \
  WH_REVIEW_CONFIG="$t/none.lua" WH_BUILD_DATA="$t/build" WH_BUILD_POLL_SECONDS=2 \
  WH_LOOP_STEP_MS=250 # Build steps every 250 ms, not every 5 s; the waits here assume it
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_LINEAR_OFF LINEAR_API_KEY
"$wh" serve >"$t/hub.log" 2>&1 &
hub=$!

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
api "$base/api/state" >/dev/null || fail "the hub didn't start"

task() { api "$base/api/build" | jq -c '.tasks[] | select(.docket == "D-1")'; }
until_() { # what jq-filter-on-the-Build
  for _ in $(seq 120); do
    task | jq -e "$2" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$1"
}
ask_id() { # option: the open ask that offers it
  api "$base/api/state" | jq -r --arg o "$1" '[.messages[] | select(.docket == "D-1" and (.options | index($o)))][0].id // empty'
}
answer() { # option
  local id=""
  for _ in $(seq 60); do
    id=$(ask_id "$1")
    [ -n "$id" ] && break
    sleep 0.5
  done
  [ -n "$id" ] || fail "no ask offers \"$1\""
  api -X POST "$base/api/messages/$id/reply" -d "$(jq -nc --arg c "$1" '{body: "", choice: $c}')" >/dev/null
}
wt="$t/build/worktrees/D-1"
is_v2() { [ "$runtime" = rex ]; }
# On v2, find the running attempt's workspace cwd via GET /api/v1/runs + world.json (or rex-b.json).
wait_role_cwd() { # role-kind label-substr [input-file] [world-file]
  local bid cwd="" wfile="${4:-}"
  for _ in $(seq 120); do
    bid=$(api "$base/api/v1/runs?docket=D-1" | jq -r --arg k "$1" --arg l "$2" \
      '[.runs[] | select(.role.kind == $k and (.role.label // "" | contains($l)) and .status == "running")][0].attempts[-1].binding.block // empty' 2>/dev/null || true)
    if [ -n "$bid" ]; then
      if [ -n "$wfile" ]; then
        cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$wfile" 2>/dev/null || true)
      else
        cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$t/world.json" 2>/dev/null || true)
        if [ -z "$cwd" ] && [ -f "$t/rex-b.json" ]; then
          cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$t/rex-b.json" 2>/dev/null || true)
        fi
      fi
      if [ -n "$cwd" ] && [ -d "$cwd" ] && { [ -z "${3:-}" ] || [ -f "$cwd/$3" ]; }; then
        printf '%s\n' "$cwd"
        return 0
      fi
    fi
    sleep 0.5
  done
  fail "no running $1 ($2) pane with workspace${3:+ and $3}; runs: $(api "$base/api/v1/runs?docket=D-1" 2>/dev/null | jq -c '[.runs[] | {role, status, queue, block: (.attempts[-1].binding.block // null)}]' 2>/dev/null)"
}
wait_delivery() { # text-substring
  for _ in $(seq 80); do
    if [ -f "$wt/.tmp/inputs/context/feedback.md" ] && grep -q "$1" "$wt/.tmp/inputs/context/feedback.md"; then
      return 0
    fi
    python3 - "$t/state/wheelhouse.db" "$1" <<'PY' 2>/dev/null && return 0
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute("SELECT b.bytes FROM exec_deliveries d JOIN blobs b ON b.digest = replace(d.text_digest, 'sha256:', '')").fetchall()
found = any(sys.argv[2].encode() in (r[0] if isinstance(r[0], bytes) else str(r[0]).encode()) for r in rows)
sys.exit(0 if found else 1)
PY
    sleep 0.5
  done
  fail "no delivery or feedback containing \"$1\""
}
say_in() { mkdir -p "$1/.tmp"; printf '%s\n' "$2" >"$1/.tmp/$3"; } # dir text file
say() { say_in "$wt" "$1" "$2"; } # text file: the builder's status line
commit() { git -C "$wt" add -A -- . ':!.tmp' && git -C "$wt" commit --quiet -m "$1" && git -C "$wt" rev-parse --short HEAD; }
checked() { # summary: the checker passes the check it's on
  local n cwt
  n=$(task | jq -r .check_n)
  if is_v2; then
    cwt=$(wait_role_cwd checker "checker" ".tmp/inputs/brief/check.md")
    [ "$cwt" != "$wt" ] || fail "v2 checker ran in the builder's worktree ($cwt)"
  else
    cwt="$wt"
  fi
  mkdir -p "$cwt/.tmp/check"
  jq -nc --arg s "$1" '{verdict: "pass", summary: $s, findings: []}' >"$cwt/.tmp/check/check-$n.json"
  say_in "$cwt" CHECKED checker-status.txt
}

# --- Plan, build, check, open ------------------------------------------------

step "a docket with an intent, and its Build"
api -X POST "$base/api/dockets" -d '{"title": "Retry failed webhook deliveries"}' >/dev/null
api -X POST "$base/api/dockets/D-1/intent" -d '{"body": "Failed deliveries retry with backoff.\n\n## Acceptance\n- [ ] A 5xx is retried up to 3 times"}' >/dev/null
api -X POST "$base/api/build/start" -d '{"from": "D-1", "repo": "acme/api"}' >/dev/null
until_ "the builder starts planning" '.state == "active" and .phase == "planning"'
if is_v2; then
  task | jq -e '.engine == "v2"' >/dev/null || fail "Rex Build did not start on engine v2"
  wt=$(wait_role_cwd builder "builder" ".tmp/inputs/brief/plan.md")
  ok "v2 builder is planning in its writable lineage ($wt)"
else
  task | jq -e '.engine == "legacy"' >/dev/null || fail "Herdr Build did not stay on legacy engine"
  ok "the builder is planning in its own pane"
fi
if [ "$runtime" = herdr ]; then
  jq -e '[.terminals[] | select(.labels["wh.session"] == "wheelhouse-builds" and .labels["wh.pane"] == "d-1")] | length == 1' "$t/hc.json" >/dev/null ||
    fail "the builder isn't a Herdr terminal in wheelhouse-builds: $(jq -c .terminals "$t/hc.json")"
  jq -e '[.sent[] | select(.text | contains("plan"))] | length >= 1' "$t/hc.json" >/dev/null || fail "the builder's prompt wasn't sent with hc"
  api "$base/api/state" | jq -e '[.runtimes[] | select(.name == "herdr" and .connected and .spawn)] | length == 1' >/dev/null || fail "the hub doesn't follow Herdr"
  [ "$(jq '.sessions | length' "$t/world.json")" = 0 ] || fail "a pane opened in Rex too"
  ok "in Herdr: its own terminal, labelled, its prompt sent with hc, and nothing in Rex"
fi

step "the plan, and your approval"
cat >"$wt/.tmp/plan.md" <<'EOF'
## Intent
Failed deliveries retry with backoff.

## Acceptance
- [ ] A 5xx is retried up to 3 times

## Approach
Wrap the POST in a retry loop.

## Out of scope
- A dead-letter queue
EOF
say PLAN_READY status.txt
until_ "the plan reaches its gate" '.phase == "plan_gate"'
answer Approve
until_ "the builder builds" '.phase == "building"'
if is_v2; then
  wt=$(wait_role_cwd builder "builder" ".tmp/inputs/brief/build.md")
fi
ok "approved; building"

step "the build, and the check"
printf 'export function deliver() { /* retries 5xx up to 3 times */ } // TODO: tests\n' >"$wt/deliver.ts"
commit "fix(webhooks): retry failed deliveries" >/dev/null
echo '{"title": "fix(webhooks): retry failed deliveries", "body": "A 5xx or a timeout is retried up to 3 times, with backoff."}' >"$wt/.tmp/pr.json"
echo "Built the retry loop." >"$wt/.tmp/report.md"
say BUILT status.txt
until_ "the checker checks" '.phase == "checking"'
checked "The retry loop matches the plan."
ok "checked"

step "witnessed checks: the hub runs them, and a failing one goes back to the builder"
until_ "the failing check sends it back" '.phase == "building" and .fix_used == 1'
if is_v2; then
  wait_role_cwd builder "builder" ".tmp/inputs/context/feedback.md" >/dev/null
  grep -q "This is fix round 1 of" "$wt/.tmp/inputs/context/feedback.md" || fail "builder feedback input didn't name fix round 1"
else
  grep -q "WORKING building" "$wt/.tmp/status.txt" || fail "the builder wasn't told"
fi
rec() { api "$base/api/dockets/D-1"; }
rec | jq -e '[.entries[] | select(.kind == "check" and .data.name == "test")][0] | .data.ok == false and .mark == "witnessed" and (.data.output | startswith("sha256:"))' >/dev/null ||
  fail "no witnessed, failed test check with its output kept"
printf 'export function deliver() { /* retries 5xx up to 3 times */ }\n' >"$wt/deliver.ts"
commit "fix(webhooks): finish the retries" >/dev/null
say BUILT status.txt
until_ "the fix is checked" '.phase == "checking"'
checked "The TODO is gone."
ok "test failed at the first commit (kept, witnessed), went back, and was fixed"

step "pre-review: a blind reviewer sends it back, then passes it"
until_ "pre-review starts" '.phase == "prereview" and .prereview.n == 1'
if is_v2; then
  codex_wt=$(wait_role_cwd reviewer "codex" ".tmp/inputs/brief/prereview.md")
  pi_wt=$(wait_role_cwd reviewer "pi" ".tmp/inputs/brief/prereview.md")
  [ "$codex_wt" != "$wt" ] && [ "$pi_wt" != "$wt" ] && [ "$codex_wt" != "$pi_wt" ] ||
    fail "v2 pre-reviewers did not get independent blind workspaces ($codex_wt, $pi_wt, builder=$wt)"
  mkdir -p "$pi_wt/.tmp/prereview/1" "$codex_wt/.tmp/prereview/1"
  echo '{"event": "APPROVE", "summary": "Reads fine.", "findings": []}' >"$pi_wt/.tmp/prereview/1/pi.json"
  echo REVIEWED >"$pi_wt/.tmp/prereview/1/pi.status"
  cat >"$codex_wt/.tmp/prereview/1/codex.json" <<'EOF'
{"event": "REQUEST_CHANGES", "summary": "Retries never stop on a down endpoint.", "findings": [
  {"id": "B1", "severity": "blocking", "path": "deliver.ts", "line": 1, "what": "Nothing caps the retries.", "evidence": "a probe against a dead endpoint loops", "fix": "Stop after the third."}]}
EOF
  echo REVIEWED >"$codex_wt/.tmp/prereview/1/codex.status"
else
  [ -f "$wt/.tmp/tasks/prereview-codex.md" ] || fail "the pre-reviewer has no brief"
  [ -f "$wt/.tmp/tasks/prereview-pi.md" ] || fail "Pi, the second pre-reviewer, has no brief"
  echo '{"event": "APPROVE", "summary": "Reads fine.", "findings": []}' >"$wt/.tmp/prereview/1/pi.json"
  echo REVIEWED >"$wt/.tmp/prereview/1/pi.status"
  cat >"$wt/.tmp/prereview/1/codex.json" <<'EOF'
{"event": "REQUEST_CHANGES", "summary": "Retries never stop on a down endpoint.", "findings": [
  {"id": "B1", "severity": "blocking", "path": "deliver.ts", "line": 1, "what": "Nothing caps the retries.", "evidence": "a probe against a dead endpoint loops", "fix": "Stop after the third."}]}
EOF
  echo REVIEWED >"$wt/.tmp/prereview/1/codex.status"
fi
until_ "the blocking finding goes back to the builder" '.phase == "building" and .prereview.blocking == 1'
if is_v2; then
  wait_role_cwd builder "builder" ".tmp/inputs/context/feedback.md" >/dev/null
  grep -q "Pre-review 1 sent it back with blocking findings" "$wt/.tmp/inputs/context/feedback.md" || fail "builder feedback input didn't carry pre-review 1 blocking findings"
fi
printf 'export function deliver() { /* retries 5xx up to 3 times, then stops */ }\n' >"$wt/deliver.ts"
commit "fix(webhooks): cap the retries" >/dev/null
say BUILT status.txt
until_ "the fix is checked" '.phase == "checking"'
checked "The cap holds."
until_ "the reviewer looks again" '.phase == "prereview" and .prereview.n == 2'
if is_v2; then
  codex_wt2=$(wait_role_cwd reviewer "codex" ".tmp/inputs/brief/prereview.md")
  pi_wt2=$(wait_role_cwd reviewer "pi" ".tmp/inputs/brief/prereview.md")
  mkdir -p "$codex_wt2/.tmp/prereview/2" "$pi_wt2/.tmp/prereview/2"
  echo '{"event": "APPROVE", "summary": "Capped at three; looks right.", "findings": []}' >"$codex_wt2/.tmp/prereview/2/codex.json"
  echo REVIEWED >"$codex_wt2/.tmp/prereview/2/codex.status"
  echo '{"event": "APPROVE", "summary": "Still fine.", "findings": []}' >"$pi_wt2/.tmp/prereview/2/pi.json"
  echo REVIEWED >"$pi_wt2/.tmp/prereview/2/pi.status"
else
  echo '{"event": "APPROVE", "summary": "Capped at three; looks right.", "findings": []}' >"$wt/.tmp/prereview/2/codex.json"
  echo REVIEWED >"$wt/.tmp/prereview/2/codex.status"
  echo '{"event": "APPROVE", "summary": "Still fine.", "findings": []}' >"$wt/.tmp/prereview/2/pi.json"
  echo REVIEWED >"$wt/.tmp/prereview/2/pi.status"
fi
until_ "the PR reaches its gate" '.phase == "open_gate"'
id=$(ask_id "Open PR")
api "$base/api/messages/$id" | jq -e '.body | contains("Pre-review 2: 0 blocking, 0 non-blocking")' >/dev/null || fail "the open gate doesn't say how pre-review went"
api "$base/api/messages/$id" | jq -e '.body | contains("Witnessed checks: passed at")' >/dev/null || fail "the open gate doesn't say the checks passed"
rec | jq -e '.evidence.checks | map(select(.name == "test"))[0].ok == true' >/dev/null || fail "test isn't passing at the head"
rec | jq -e '.evidence.verdicts | length >= 1 and all(.[]; .independent == true and (.by | startswith("claude-code@")))' >/dev/null ||
  fail "the checker's verdicts aren't its own, from a session other than the builder's"
ok "sent back once, fixed, checked, passed; the open gate says so, and the checks passed at its head"

step "opening the PR"
if is_v2; then
  # Fault injection (§29.4 M4-E): drop the connection right after fake-gh creates
  # the PR so push confirms, pr_create enters Unknown with Build attention, and
  # owner resolution (E12) confirms PR #45 without a second push or PR.
  echo once >"$t/gh/drop-after-write"
fi
answer "Open PR"
if is_v2; then
  until_ "pr_create enters Unknown after dropped reply" '.phase == "opening" and .pushed_head != null and .attention.kind == "effect-unknown"'
  [ ! -f "$t/gh/drop-after-write" ] || fail "drop-after-write fault was not exercised"
  pr_eff=$(api "$base/api/v1/effects?docket=D-1" | jq -c '[.effects[] | select(.kind == "pr_create" and .state == "unknown")][0] // empty')
  pr_eid=$(jq -r '.effect // empty' <<<"$pr_eff")
  pr_rev=$(jq -r '.revision // empty' <<<"$pr_eff")
  [ -n "$pr_eid" ] || fail "no unknown pr_create effect found"
  api -X POST "$base/api/v1/effects/$pr_eid/commands" -d "$(jq -nc --argjson rev "$pr_rev" '{command_id:"00000000000000000000000000000045",action:"resolve",expected_revision:$rev,as:"confirmed",reason:"confirmed #45 on GitHub",receipt:{kind:"pr",number:45,url:"https://github.com/acme/api/pull/45",reused:false}}')" >/dev/null
fi
until_ "the PR opens" '.state == "open"'
head1=$(git -C "$wt" rev-parse HEAD)
[ "$(git --git-dir="$origin" rev-parse "$(task | jq -r .branch)")" = "$head1" ] || fail "origin doesn't have the checked head"
jq -se '[.[] | select(.kind == "pr")] | length == 1 and .[0].draft == true and (.[0].body | contains("on behalf of @you"))' "$t/gh/writes.jsonl" >/dev/null || fail "no single draft PR with its footer"
if is_v2; then
  ok "pushed $(git -C "$wt" rev-parse --short HEAD) and recovered #45 after dropped PR reply (one push, one PR)"
else
  ok "pushed $(git -C "$wt" rev-parse --short HEAD) and opened #45 as a draft"
fi

step "wh check, by hand"
out=$("$wh" check D-1 --wait) || fail "wh check failed: $out"
echo "$out" | grep -q "✓ test" || fail "wh check didn't show test passing: $out"
echo "$out" | grep -q "✗ lint.*optional" || fail "wh check didn't show lint failing as optional: $out"
ok "test passed, lint (optional) failed, and wh check exits 0"

# --- Round 1: review feedback and a failing check -----------------------------

step "review feedback and a failing check come in"
branch=$(task | jq -r .branch)
pr_json() { # state threads reviews comments contexts merge-state base-oid
  jq -n --arg state "$1" --argjson threads "$2" --argjson reviews "$3" --argjson comments "$4" --argjson ctx "$5" \
    --arg merge "$6" --arg boid "$7" --arg head "$(git --git-dir="$origin" rev-parse "$branch")" '{data: {
      viewer: {login: "you"},
      repository: {pullRequest: {
        number: 45, title: "fix(webhooks): retry failed deliveries", state: $state, url: "https://github.com/acme/api/pull/45",
        headRefOid: $head, baseRefName: "main", baseRefOid: $boid, mergeable: "MERGEABLE", mergeStateStatus: $merge,
        author: {login: "you"}, reviewRequests: {nodes: []},
        reviews: {nodes: $reviews}, comments: {nodes: $comments}, reviewThreads: {nodes: $threads},
        commits: {nodes: [{commit: {oid: $head, statusCheckRollup: {state: "FAILURE", contexts: {nodes: $ctx}}}}]}
      }}}}' >"$t/gh/pr-45.json"
}
thread='[{"isResolved": false, "isOutdated": false, "path": "deliver.ts", "line": 1, "comments": {"nodes": [
  {"databaseId": 100, "url": "https://github.com/acme/api/pull/45#discussion_r100", "body": "What stops a retry storm when the endpoint is down?", "createdAt": "2026-11-17T10:00:00Z", "author": {"login": "dana", "__typename": "User"}}]}}]'
echo '[{"repo":"acme/api","pr":45,"id":100,"html_url":"https://github.com/acme/api/pull/45#discussion_r100","body":"What stops a retry storm when the endpoint is down?","user":{"login":"dana"}}]' >"$t/gh/comments.json"
review='[{"databaseId": 7, "url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "state": "CHANGES_REQUESTED", "body": "The cap needs a test.", "submittedAt": "2026-11-17T10:01:00Z", "author": {"login": "dana", "__typename": "User"}}]'
failing='[{"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": "https://github.com/acme/api/actions/runs/5/job/6"}]'
echo "FAIL deliver.test.ts > gives up after 3 tries: expected 3, got 4" >"$t/gh/job-6.log"
main1=$(git --git-dir="$origin" rev-parse main)
pr_json OPEN "$thread" "$review" '[]' "$failing" CLEAN "$main1"
until_ "the feedback is an ask" '.asks | index("address")'
id=$(ask_id "Address it")
api "$base/api/messages/$id" | jq -e '.subject | contains("a review thread, a review, a failing check")' >/dev/null || fail "the ask doesn't say what's open"
api "$base/api/dockets/D-1" | jq -e '[.entries[] | select(.data.what == "github-feedback")] | length == 2 and all(.[]; .mark == "checkable") and any(.[]; .data.summary == "dana requested changes on #45")' >/dev/null ||
  fail "dana's review and thread comment didn't come home as checkable entries"
ok "asked: $(api "$base/api/messages/$id" | jq -r .subject); dana's review and comment are on the docket"

step "address it: the builder reopens on the round"
answer "Address it"
until_ "the round starts" '.state == "active" and .phase == "addressing" and .round.n == 1'
r1="$wt/.tmp/address/round-1"
mkdir -p "$r1"
if is_v2; then
  wt=$(wait_role_cwd builder "builder" ".tmp/inputs/brief/address.md")
  r1="$wt/.tmp/address/round-1"
  mkdir -p "$r1"
  jq -e '.threads | length == 1' "$wt/.tmp/inputs/snapshot/open.json" >/dev/null || fail "the round's open.json input has no thread"
  grep -q "expected 3, got 4" "$wt/.tmp/inputs/context/ci-1.log" || fail "the failing job's log input isn't with the round"
  grep -q "Merge it in" "$wt/.tmp/inputs/brief/address.md" && fail "the brief asks for a merge, but main hasn't moved"
else
  jq -e '.threads | length == 1' "$r1/open.json" >/dev/null || fail "the round's open.json has no thread"
  grep -q "expected 3, got 4" "$r1/ci-1.log" || fail "the failing job's log isn't with the round"
  grep -q "Merge it in" "$wt/.tmp/tasks/address.md" && fail "the brief asks for a merge, but main hasn't moved"
fi
ok "open.json, the failing log, and the brief are in place"

step "a reply in the first person is refused"
printf 'export function deliver() { /* retries 5xx up to 3 times, then stops; logs each attempt */ }\n' >"$wt/deliver.ts"
sha=$(commit "fix(webhooks): log each retry")
cat >"$r1/replies.json" <<EOF
{"replies": [{"comment_id": 100, "body": "I capped it at three in $sha."}],
 "answers": [{"url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "label": "dana's review", "body": "Covered in $sha."}],
 "rerequest": ["dana"]}
EOF
say BUILT status.txt
if is_v2; then
  wait_delivery "first person"
else
  for _ in $(seq 40); do grep -q "WORKING addressing" "$wt/.tmp/status.txt" && break; sleep 0.5; done
  grep -q "WORKING addressing" "$wt/.tmp/status.txt" || fail "the first-person reply wasn't sent back"
fi
[ "$(task | jq -r .phase)" = addressing ] || fail "the round moved on with a first-person reply"
ok "sent back to the builder"

step "the fixed round is checked, and you see every reply"
cat >"$r1/replies.json" <<EOF
{"replies": [{"comment_id": 100, "body": "Fixed in $sha. \`deliver\` now stops after the third retry, so a down endpoint gets at most four calls. \`gives up after 3 tries\` covers it."}],
 "answers": [{"url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "label": "dana's review", "body": "The cap's test is \`gives up after 3 tries\`, in $sha."}],
 "rerequest": ["dana"]}
EOF
say BUILT status.txt
until_ "the round is checked" '.phase == "checking"'
checked "The cap holds, and both replies are true."
until_ "the round reaches its push gate" '.phase == "push_gate"'
id=$(ask_id "Push and reply")
api "$base/api/messages/$id" | jq -e --arg s "$sha" '.body | contains("Fixed in " + $s) and contains("on behalf of @you") and contains("requested again from dana")' >/dev/null ||
  fail "the push gate doesn't show the replies as they'll post"
ok "the gate shows each reply with its footer"

step "push and reply"
answer "Push and reply"
until_ "the round is pushed, and the PR followed again" '.state == "open" and .round == null'
if is_v2; then
  # reviewers_request is non-blocking (§25.9), so wait for it to settle before reading writes.jsonl.
  for _ in $(seq 40); do
    api "$base/api/v1/effects?docket=D-1" | jq -e '[.effects[] | select(.kind == "reviewers_request" and .state == "confirmed")] | length >= 1' >/dev/null 2>&1 && break
    sleep 0.25
  done
fi
[ "$(git --git-dir="$origin" rev-parse "$branch")" = "$(git -C "$wt" rev-parse HEAD)" ] || fail "origin doesn't have the round"
jq -se --arg s "$sha" '[.[] | select(.kind == "reply")] | length == 1 and .[0].comment_id == "100" and (.[0].body | startswith("Fixed in " + $s)) and (.[0].body | contains("on behalf of @you"))' "$t/gh/writes.jsonl" >/dev/null ||
  fail "the thread's reply didn't post as approved"
jq -se '[.[] | select(.kind == "comment")] | length == 1 and (.[0].body | contains("> **[dana'"'"'s review](https://github.com/acme/api/pull/45#pullrequestreview-7)**"))' "$t/gh/writes.jsonl" >/dev/null ||
  fail "the answer to the review didn't post under its link"
jq -se '[.[] | select(.kind == "rerequest")] | .[0].reviewers == ["dana"]' "$t/gh/writes.jsonl" >/dev/null || fail "dana wasn't asked again"
ok "pushed, one thread reply, one comment, dana asked again"

# --- Round 2: the base moved --------------------------------------------------

step "main moves on, and the PR falls behind"
(
  cd "$t/checkout"
  git pull --quiet origin main 2>/dev/null || true
  printf '# acme/api\n' >README.md
  git add README.md && git commit --quiet -m "docs: a README"
  git push --quiet origin HEAD:main
)
main2=$(git --git-dir="$origin" rev-parse main)
# GitHub now shows the replies as answered: the thread's last word is yours,
# and the review is linked from your comment.
answered_thread=$(jq -c '.[0].comments.nodes += [{"databaseId": 101, "url": "u101", "body": "Fixed in …", "createdAt": "2026-11-17T11:00:00Z", "author": {"login": "you", "__typename": "User"}}]' <<<"$thread")
mine='[{"databaseId": 95, "url": "u95", "body": "> **[dana'"'"'s review](https://github.com/acme/api/pull/45#pullrequestreview-7)**", "createdAt": "2026-11-17T11:00:01Z", "author": {"login": "you", "__typename": "User"}}]'
passing='[{"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "x"}]'
pr_json OPEN "[$(jq -c '.[0]' <<<"$answered_thread")]" "$review" "$mine" "$passing" BEHIND "$main2"
until_ "falling behind is an ask" '.asks | index("address")'
answer "Address it"
until_ "round 2 starts" '.phase == "addressing" and .round.n == 2'
if is_v2; then
  wt=$(wait_role_cwd builder "builder" ".tmp/inputs/brief/address.md")
  grep -q "Merge it in" "$wt/.tmp/inputs/brief/address.md" || fail "the brief doesn't ask for main to be merged in"
  for _ in $(seq 40); do [ "$(git -C "$wt" rev-parse refs/wh/base/main 2>/dev/null || true)" = "$main2" ] && break; sleep 0.25; done
  [ "$(git -C "$wt" rev-parse refs/wh/base/main 2>/dev/null || true)" = "$main2" ] || fail "dispatch::refresh did not update refs/wh/base/main to $main2"
  git -C "$wt" merge --quiet --no-edit refs/wh/base/main
else
  grep -q "Merge it in" "$wt/.tmp/tasks/address.md" || fail "the brief doesn't ask for main to be merged in"
  git -C "$wt" merge --quiet --no-edit origin/main
fi
mkdir -p "$wt/.tmp/address/round-2"
echo '{"replies": [], "answers": [], "rerequest": []}' >"$wt/.tmp/address/round-2/replies.json"
say BUILT status.txt
until_ "round 2 is checked" '.phase == "checking"'
checked "main merges in cleanly."
until_ "round 2 reaches its gate" '.phase == "push_gate"'
answer "Push and reply"
until_ "round 2 is pushed" '.state == "open" and .round == null and .rounds == 2'
git --git-dir="$origin" merge-base --is-ancestor "$main2" "$branch" || fail "the pushed branch doesn't have main in it"
git --git-dir="$origin" merge-base --is-ancestor "$head1" "$branch" || fail "the push rewrote the branch"
ok "main merged in and pushed, fast-forward"

# --- Round 3 (v2): two-worker lineage handoff (T13) + rebase lease push -------

if is_v2; then
  step "two-worker lineage handoff (T13) and rebase round with force-with-lease"
  head2=$(git --git-dir="$origin" rev-parse "$branch")
  port_b=$((port + 2))
  b_url="http://127.0.0.1:$port_b"
  sock_b=$(mktemp -u /tmp/wh-be2e-b.XXXX).sock
  mkdir -p "$t/b/state"
  echo '{"fleet": {"node": "mbp", "prefix": "M"}}' >"$t/b/settings.json"
  echo "{\"sessions\": [], \"home\": \"$t/home\", \"host_id\": \"host-b\", \"instance_id\": \"rex-boot-1\"}" >"$t/rex-b.json"
  WH_STATE="$t/b/state" WH_SOCKET="$sock_b" WH_HTTP="127.0.0.1:$port_b" WH_SETTINGS="$t/b/settings.json" \
    WH_WORLD="$t/rex-b.json" WH_BUILD_CONFIG="$t/none.lua" WH_REVIEW_CONFIG="$t/none.lua" WH_LINEAR_OFF=1 \
    "$wh" serve >"$t/hub-b.log" 2>&1 &
  hub_b=$!
  for _ in $(seq 60); do api "$b_url/api/state" >/dev/null 2>&1 && break; sleep 0.25; done
  api "$b_url/api/state" >/dev/null || fail "worker hub B didn't start"

  inv=$("$wh" workers invite mbp --projects '*' --roles builder,checker,reviewer,agent --json) || fail "workers invite mbp: $inv"
  code=$(jq -r .code <<<"$inv")
  printf '%s\n' "$code" | WH_STATE="$t/b/state" WH_SOCKET="$sock_b" WH_HTTP="127.0.0.1:$port_b" \
    WH_SETTINGS="$t/b/settings.json" WH_WORLD="$t/rex-b.json" WH_BUILD_CONFIG="$t/none.lua" WH_REVIEW_CONFIG="$t/none.lua" \
    "$wh" worker enroll --server "$base" --code - --name mbp >/dev/null || fail "worker enroll mbp failed"
  for _ in $(seq 80); do
    "$wh" workers show mbp --json 2>/dev/null | jq -e '.observation.quality == "current" and .state == "active"' >/dev/null 2>&1 && break
    sleep 0.25
  done
  mbp_id=$("$wh" workers show mbp --json | jq -r .worker)
  [ -n "$mbp_id" ] && [ "$mbp_id" != "null" ] || fail "worker mbp did not register"

  # Wait until Round 2's builder run has ended and lineage build:D-1 has a verified checkpoint.
  for _ in $(seq 80); do
    api "$base/api/v1/runs?docket=D-1" | jq -e '[.runs[] | select(.role.kind == "builder" and .status != "ended")] | length == 0' >/dev/null 2>&1 \
      && api "$base/api/v1/lineages/build:D-1" | jq -e '.checkpoint != null' >/dev/null 2>&1 && break
    sleep 0.25
  done
  prev=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/v1/lineages/build:D-1/commands" \
    -d '{"command_id":"00000000000000000000000000000098","action":"preview_move"}')
  cp_digest=$(jq -r '.checkpoint // empty' <<<"$prev")
  [ -n "$cp_digest" ] || fail "preview_move returned no checkpoint digest: $prev (lineage: $(api "$base/api/v1/lineages/build:D-1"))"
  mv_out=$(curl -sS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/v1/lineages/build:D-1/commands" \
    -d "$(jq -nc --arg cp "$cp_digest" '{command_id:"00000000000000000000000000000099",action:"move",expected_checkpoint:$cp,reason:"e2e two-worker handoff"}')")
  api "$base/api/v1/lineages/build:D-1" | jq -e '.state == "moving" and .generation == 2' >/dev/null ||
    fail "lineage build:D-1 did not transition to moving at generation 2 (move resp: $mv_out; lineage: $(api "$base/api/v1/lineages/build:D-1"))"
  ok "prepared writable lineage build:D-1 for handoff to worker mbp (generation 2, checkpoint ${cp_digest:0:19})"

  # Switch Build update mode to rebase and pin acme/api to worker mbp, then start Round 3.
  api -X POST "$base/api/settings" -d '{"build": {"update": "rebase", "repos": {"acme/api": {"placement": "pin:mbp"}}}}' >/dev/null
  (
    cd "$t/checkout"
    git pull --quiet origin main 2>/dev/null || true
    printf 'v1\n' >CHANGELOG.md
    git add CHANGELOG.md && git commit --quiet -m "docs: add changelog"
    git push --quiet origin HEAD:main
  )
  main3=$(git --git-dir="$origin" rev-parse main)
  pr_json OPEN "[$(jq -c '.[0]' <<<"$answered_thread")]" "$review" "$mine" "$passing" BEHIND "$main3"
  until_ "falling behind triggers rebase round ask" '.asks | index("address")'
  answer "Address it"
  until_ "round 3 (rebase) starts" '.phase == "addressing" and .round.n == 3 and .round.update == "rebase"'

  wt_b=$(wait_role_cwd builder "builder" ".tmp/inputs/brief/address.md" "$t/rex-b.json")
  api "$base/api/v1/lineages/build:D-1" | jq -e --arg to "$mbp_id" '.state == "live" and .worker == $to and .generation == 2' >/dev/null ||
    fail "lineage build:D-1 did not become live on mbp at generation 2: $(api "$base/api/v1/lineages/build:D-1")"
  [ -f "$wt_b/deliver.ts" ] && [ -f "$wt_b/README.md" ] || fail "worker B did not restore prior commits from checkpoint ($wt_b)"
  for _ in $(seq 60); do [ "$(git -C "$wt_b" rev-parse refs/wh/base/main 2>/dev/null || true)" = "$main3" ] && break; sleep 0.25; done
  [ "$(git -C "$wt_b" rev-parse refs/wh/base/main 2>/dev/null || true)" = "$main3" ] || fail "dispatch::refresh did not update refs/wh/base/main on worker B to $main3"
  git -C "$wt_b" rebase --quiet refs/wh/base/main
  mkdir -p "$wt_b/.tmp/address/round-3"
  echo '{"replies": [], "answers": [], "rerequest": []}' >"$wt_b/.tmp/address/round-3/replies.json"
  say_in "$wt_b" BUILT status.txt
  until_ "round 3 is checked" '.phase == "checking"'
  checked "Rebase onto main is clean."
  until_ "round 3 reaches its push gate (after remote report + control-plane repeat)" '.phase == "push_gate"'
  answer "Push and reply"
  until_ "round 3 rebased branch is pushed" '.state == "open" and .round == null and .rounds == 3'

  # Verify the rebased branch landed on origin via force-with-lease (rewrite: true, lease: head2).
  rebased_head=$(git -C "$wt_b" rev-parse HEAD)
  [ "$(git --git-dir="$origin" rev-parse "$branch")" = "$rebased_head" ] || fail "origin doesn't have the rebased head"
  git --git-dir="$origin" merge-base --is-ancestor "$main3" "$branch" || fail "rebased branch doesn't contain main3"
  if git --git-dir="$origin" merge-base --is-ancestor "$head2" "$branch"; then
    fail "rebased branch still has old pre-rebase head2 as ancestor"
  fi
  python3 - "$t/state/wheelhouse.db" "$head2" "$rebased_head" <<'PY' || fail "round 3 push payload did not carry rewrite=true and lease=head2"
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
head2, new_head = sys.argv[2], sys.argv[3]
rows = c.execute(
    "SELECT b.bytes FROM exec_effects e JOIN blobs b ON b.digest = replace(e.payload, 'sha256:', '') "
    "WHERE e.docket = 'D-1' AND e.kind = 'push' AND e.state = 'confirmed'"
).fetchall()
ok = False
for (raw,) in rows:
    p = json.loads(raw.decode() if isinstance(raw, bytes) else raw)
    if p.get("new") == new_head and p.get("rewrite") is True and p.get("lease") == head2:
        ok = True
sys.exit(0 if ok else 1)
PY
  ok "worker B restored checkpoint, rebased onto main3, passed remote+repeated checks, and force-with-lease pushed (lease=${head2:0:7}, rewrite=true)"
  api -X POST "$base/api/settings" -d '{"build": {"update": "merge", "repos": {"acme/api": {"placement": "auto"}}}}' >/dev/null
  main2="$main3"
fi

# --- The merge ----------------------------------------------------------------

step "the PR merges"
pr_json MERGED '[]' '[]' '[]' "$passing" CLEAN "$main2"
until_ "the Build ends" '.state == "merged"'
if is_v2; then
  api "$base/api/v1/lineages/build:D-1" | jq -e '.state == "ended"' >/dev/null || fail "v2 lineage build:D-1 did not transition to ended"
  ok "merged; lineage build:D-1 ended"
else
  [ ! -d "$wt" ] || fail "the worktree is still there"
  ok "merged; the worktree is gone"
fi
if [ "$runtime" = herdr ]; then
  for _ in $(seq 20); do [ "$(jq '[.terminals[] | select(.labels["wh.session"] == "wheelhouse-builds")] | length' "$t/hc.json")" = 0 ] && break; sleep 0.5; done
  [ "$(jq '[.terminals[] | select(.labels["wh.session"] == "wheelhouse-builds")] | length' "$t/hc.json")" = 0 ] || fail "Build's Herdr terminals are still open: $(jq -c '[.terminals[].labels["wh.pane"]]' "$t/hc.json")"
  ok "its Herdr terminals are closed"
fi

# --- Linear intake -------------------------------------------------------------

step "Linear: a labeled issue starts a Build; a cycle's issue is offered one"
by_key() { api "$base/api/build" | jq -c --arg k "$1" '.tasks[] | select(.key == $k)'; }
cat >"$t/linear.json" <<'ISSUES'
[
  {"key": "ENG-7", "title": "Retry the outbox", "team": "ENG", "labels": ["agent"], "description": "The outbox retries failed sends.\n\n## Acceptance\n- [ ] A failed send is retried", "branch": "you/eng-7-retry-the-outbox"},
  {"key": "ENG-8", "title": "Paginate the audit log", "team": "ENG", "labels": [], "cycle_active": true, "description": "Page the audit log by 50."},
  {"key": "ENG-9", "title": "Leave this one", "team": "ENG", "labels": ["agent", "no-agent"], "cycle_active": true}
]
ISSUES
for _ in $(seq 60); do [ -n "$(by_key ENG-7)" ] && break; sleep 0.5; done
by_key ENG-7 | jq -e '.source == "linear" and .branch == "you/eng-7-retry-the-outbox"' >/dev/null || fail "ENG-7 didn't start a Build on its Linear branch"
ok "ENG-7 (labeled) started a Build on Linear's branch"
oid=""
for _ in $(seq 60); do
  oid=$(api "$base/api/state" | jq -r '[.messages[] | select(.subject | startswith("ENG-8"))][0].id // empty')
  [ -n "$oid" ] && break
  sleep 0.5
done
[ -n "$oid" ] || fail "ENG-8 (in the cycle) wasn't offered"
api -X POST "$base/api/messages/$oid/reply" -d '{"body": "", "choice": "Build it"}' >/dev/null
for _ in $(seq 60); do [ -n "$(by_key ENG-8)" ] && break; sleep 0.5; done
by_key ENG-8 | jq -e '.source == "linear"' >/dev/null || fail "Build it didn't start ENG-8's Build"
ok "ENG-8 (in the cycle) was offered, and Build it started it"
sleep 5
[ -z "$(by_key ENG-9)" ] || fail "ENG-9 has the skip label, but it was built"
[ "$(api "$base/api/state" | jq '[.messages[] | select(.subject | startswith("ENG-"))] | length')" = 0 ] || fail "an issue was offered twice"
ok "ENG-9 (skip label) left alone; nothing offered twice"

# --- Verify and Settings --------------------------------------------------------

step "what D-1's done rests on"
api "$base/api/dockets/D-1" | jq -e '.evidence.evidence | map(.what) | (any(startswith("`test` passed at")) and any(. == "Its PR #45 merged"))' >/dev/null ||
  fail "D-1's evidence doesn't name its passing check and its merge: $(api "$base/api/dockets/D-1" | jq -c .evidence.evidence)"
ok "witnessed: test passed at its head, and its PR merged"

step "the rule for done: acceptance needs evidence, or your word"
code() { curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
d=$(api -X POST "$base/api/dockets" -d '{"title": "Document the retry policy"}' | jq -r .docket)
api -X POST "$base/api/dockets/$d/intent" -d '{"body": "Write it down.\n\n## Acceptance\n- [ ] The policy is in the README"}' >/dev/null
[ "$(code -X POST "$base/api/dockets/$d/set" -d '{"status": "done"}')" = 409 ] || fail "$d closed on nothing"
api -X POST "$base/api/dockets/$d/set" -d '{"status": "done", "anyway": true, "reason": "It is in the wiki"}' >/dev/null
api "$base/api/dockets/$d" | jq -e '.docket.closed_on == "It is in the wiki" or .closed_on == "It is in the wiki"' >/dev/null || fail "$d doesn't say it closed on your word"
api "$base/api/state" | jq -e --arg d "$d" '.attention | any(.docket == $d and .kind == "word")' >/dev/null || fail "closed on your word isn't on the attention list"
ok "$d was refused, then closed on your word, which the record and the attention list show"

step "hold and resume"
h=$(api -X POST "$base/api/dockets" -d '{"title": "Wait for design"}' | jq -r .docket)
"$wh" hold "$h" "waiting on design" >/dev/null
api "$base/api/state" | jq -e --arg d "$h" '.attention | any(.docket == $d and .kind == "held" and (.text | contains("waiting on design")))' >/dev/null || fail "$h isn't held"
"$wh" hold "$h" --off >/dev/null
api "$base/api/state" | jq -e --arg d "$h" '.attention | any(.docket == $d) | not' >/dev/null || fail "$h is still held"
ok "held with a reason, then resumed"

step "Settings: a gate, a refusal, and a guide"
api -X POST "$base/api/settings" -d '{"build": {"gates": {"push": "auto"}, "repos": {"acme/api": {"notes": "Run the tests first."}}}}' |
  jq -e '(.build.config.gates[] | select(.key == "push") | .value == "auto") and .build.config.repos["acme/api"].notes == "Run the tests first."' >/dev/null ||
  fail "the gate or the notes didn't change"
jq -e '.build.gates.push == "auto"' "$HOME/.config/wheelhouse/settings.json" >/dev/null || fail "settings.json doesn't have it"
[ "$(code -X POST "$base/api/settings" -d '{"build": {"agents": {"claude": {"program": "/bin/sh"}}}}')" = 400 ] || fail "Settings changed an agent's program"
[ "$(code -X POST "$base/api/settings" -d '{"build": {"builder": {"program": "/bin/sh"}}}')" = 400 ] || fail "Settings set program on builder role"
[ "$(code -X POST "$base/api/settings" -d '{"build": {"builder": {"agent": "claude", "extra_args": ["--dangerously-skip-permissions"]}}}')" = 400 ] || fail "Settings accepted wall-bypass extra_args on builder"
[ "$(code -X POST "$base/api/settings" -d '{"review": {"path": ["/tmp"]}}')" = 400 ] || fail "Settings changed PATH"
[ "$(code -X POST "$base/api/settings" -d '{"review": {"caches": ["~"]}}')" = 400 ] || fail "Settings changed caches"
[ "$(code -X POST "$base/api/settings" -d '{"review": {"extra_caches": ["~"]}}')" = 400 ] || fail "Settings changed extra_caches"
[ "$(code -X POST "$base/api/settings" -d '{"build": {"wall": {"mcp": true}}}')" = 400 ] || fail "Settings changed wall.mcp"
[ "$(code -X POST "$base/api/settings/lua" -d '{"file": "review.lua", "text": "return {}"}')" = 405 ] || fail "Settings allowed POST /api/settings/lua"
mkdir -p "$HOME/.config/wheelhouse/.history"
printf 'return {}\n' >"$HOME/.config/wheelhouse/.history/review.lua.2026-01-01T00-00-00Z"
[ "$(code -X POST "$base/api/settings/history/restore" -d '{"id": "review.lua.2026-01-01T00-00-00Z", "base": ""}')" = 403 ] || fail "Settings allowed restoring review.lua over the API"
[ "$(code -X POST "$base/api/settings" -d '{"build": {"gates": {"open": "sometimes"}}}')" = 400 ] || fail "Settings took a gate that isn't ask or auto"
doc_hash=$(api -X POST "$base/api/settings/doc" -d '{"id": "guide/pr-style.md", "text": "# PR style\n\nOne line, then why."}' | jq -r 'select(.overridden == true) | .hash')
[ -n "$doc_hash" ] || fail "the guide wasn't saved"
api -X POST "$base/api/settings/doc/reset" -d "$(jq -nc --arg b "$doc_hash" '{id: "guide/pr-style.md", base: $b}')" | jq -e '.overridden == false' >/dev/null || fail "the guide wasn't reset"
ls "$HOME/.config/wheelhouse/.history/guides/" | grep -q "pr-style.md" || fail "the replaced guide wasn't kept"
ok "push is auto, notes set, outward settings/Lua writes/Lua restore and bad gate refused, a guide saved, reset and kept"

printf '\nBuild end to end, on %s: every step passed.\n' "$runtime"
