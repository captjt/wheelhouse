# Fleet phase 7, end to end: sourced by scripts/fleet-e2e-p3.sh once both
# stand-in hubs follow each other. Review and Build's intake run on one Mac
# (docs/fleet.md, "Controllers on either Mac"): Review runs a round on mbp,
# moves to the studio between rounds with its working state, runs the next
# round there with mbp stopped, and comes back for a third; one stand-in
# GitHub takes every post, and no round posts twice. Turning a controller
# on that the other Mac runs is refused, saying how; one the other Mac
# would drop repos for is refused until --drop-repos; --peer-away turns it
# on with the other Mac gone, and the later turn-on runs when it's back.
# Then D-729: a hub started before Tailscale answers learns its owner by
# itself.
# shellcheck shell=bash

# --- One stand-in GitHub for both Macs: acme/api#45, its posts in a sink -----

gh7=$t/gh7
origin7="$t/origin7/acme/api.git"
mkdir -p "$gh7"
git init --bare --quiet -b main "$origin7"
author7=$t/author7
git clone --quiet "$origin7" "$author7" 2>/dev/null
g7() { git -C "$author7" "$@"; }
g7 config user.email dana@example.com
g7 config user.name Dana
mkdir -p "$author7/src"
printf 'pub fn retry() {}\n' >"$author7/src/app.rs"
g7 add . && g7 commit --quiet -m "chore: start" && g7 push --quiet origin HEAD:main
g7 checkout --quiet -b retries
push7() { # what: a commit on the PR, pushed; its sha
  printf '// %s\n' "$1" >>"$author7/src/app.rs"
  g7 commit --quiet -am "$1"
  g7 push --quiet --force origin HEAD:refs/pull/45/head
  g7 rev-parse HEAD >"$gh7/head"
  g7 rev-parse HEAD
}
# The author asks for your review (again): GitHub shows the request until a
# review is posted.
request7() { sleep 1; date -u +%Y-%m-%dT%H:%M:%SZ >"$gh7/requested"; }
: >"$gh7/posts.jsonl"
cat >"$gh7/gh" <<'EOF'
#!/bin/bash
# The calls Review and the publisher make, answered for acme/api#45 from
# $WH_GH_DIR; a review posted is kept in posts.jsonl with the Mac that posted it.
set -euo pipefail
d=$WH_GH_DIR
h=$(cat "$d/head")
node=$(basename "$(dirname "$HOME")")
emit() {
  local include=$1 status=$2 body=$3
  if [ "$include" = 1 ]; then
    printf 'HTTP/2 %s\r\ncontent-type: application/json\r\n\r\n%s\n' "$status" "$body"
  else
    printf '%s\n' "$body"
  fi
}
case "$*" in
  'auth git-credential'*) cat >/dev/null || true ;;
  'config get'*) ;;
  'api --include -X GET user'* | 'api --include user'*)
    emit 1 200 '{"login":"you"}' ;;
  'api user'*) echo you ;;
  'api graphql'*viewer*)
    at=$(cat "$d/requested" 2>/dev/null || true)
    jq -nc --arg h "$h" --arg at "$at" '{number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN", isDraft: false,
      headRefOid: $h, author: {login: "dana"}, repository: {nameWithOwner: "acme/api"},
      timelineItems: {nodes: (if $at == "" then [] else [{createdAt: $at, requestedReviewer: {login: "you"}}] end)}} as $p
      | {data: {viewer: {login: "you"}, search: {nodes: (if $at == "" then [] else [$p] end)}, r1: {p45: ($p | del(.repository, .timelineItems))}}}' ;;
  'api graphql'*) echo '{"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": []}}}}}' ;;
  'api --include -X GET repos/acme/api/pulls/45/reviews'*)
    body=$(jq -sc '.' "$d/posts.jsonl")
    emit 1 200 "$body" ;;
  'api --include -X GET repos/acme/api/pulls/45'*)
    body=$(jq -nc --arg h "$h" '{number: 45, state: "open", head: {sha: $h}}')
    emit 1 200 "$body" ;;
  'api --paginate repos/acme/api/pulls/45/reviews'*) cat "$d/posts.jsonl" ;;
  'api --paginate'*) echo '[]' ;;
  'api --include -X POST repos/acme/api/pulls/45/reviews --input -')
    n=$(($(wc -l <"$d/posts.jsonl") + 1))
    jq -c --argjson id "$n" --arg node "$node" '{id: $id, state: (if .event == "APPROVE" then "APPROVED" elif .event == "REQUEST_CHANGES" then "CHANGES_REQUESTED" else "COMMENTED" end),
      html_url: "https://github.com/acme/api/pull/45#pullrequestreview-\($id)", body: .body, user: {login: "you"}, node: $node}' >>"$d/posts.jsonl"
    rm -f "$d/requested"
    body=$(tail -1 "$d/posts.jsonl" | jq -c '{id, state, html_url}')
    emit 1 200 "$body" ;;
  'api -X POST repos/acme/api/pulls/45/reviews --input -')
    n=$(($(wc -l <"$d/posts.jsonl") + 1))
    jq -c --argjson id "$n" --arg node "$node" '{id: $id, state: (if .event == "APPROVE" then "APPROVED" elif .event == "REQUEST_CHANGES" then "CHANGES_REQUESTED" else "COMMENTED" end),
      html_url: "https://github.com/acme/api/pull/45#pullrequestreview-\($id)", body: .body, user: {login: "you"}, node: $node}' >>"$d/posts.jsonl"
    rm -f "$d/requested"
    tail -1 "$d/posts.jsonl" | jq -c '{id, state, html_url}' ;;
  'pr view 45 -R acme/api --json headRefOid --jq .headRefOid') echo "$h" ;;
  'pr view'*)
    jq -nc --arg h "$h" '{number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN",
      body: "", author: {login: "dana"}, baseRefName: "main", headRefName: "retries", headRefOid: $h, isDraft: false,
      labels: [], files: [{path: "src/app.rs"}], commits: [], additions: 3, deletions: 0, changedFiles: 1}' ;;
  'pr diff'*) git --git-dir="$ORIGIN" diff "main...$h" ;;
  'pr checks'*) echo '[]' ;;
  'issue list'*) echo '[]' ;;
  *) echo "gh: not in the stand-in: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$gh7/gh"
c71=$(push7 "feat: backoff")

# Each Mac reviews from its own clone; mbp's config names a repo the
# studio's doesn't.
review_lua() { # hub repos-lua
  git clone --quiet "$origin7" "$t/$1/checkout" 2>/dev/null
  cat >"$t/$1/review.lua" <<LUA
return {
  repos = { ["acme/api"] = { checkout = "$t/$1/checkout" }$2 },
  reviewers = { { name = "claude", agent = "claude" } },
  checker = "claude",
  post = "ask",
  guides = { review = "Review it.", merge_risk = false },
}
LUA
}
review_lua mbp ', ["acme/web"] = { checkout = "/nonexistent/web" }'
review_lua studio ''

# Rounds a few seconds apart: no wait after a post before the next round.
export WH_GH="$gh7/gh" WH_TEST_PUBLISHER_GH="$gh7/gh" WH_GH_DIR="$gh7" ORIGIN="$origin7" WH_GIT_BASE="$t/origin7" WH_LOOP_STEP_MS=250 WH_REVIEW_SETTLE=1 WH_REVIEW_COOLDOWN=0
stop mbp
stop studio
start mbp || fail "mbp didn't start with Review's stand-ins"
start studio || fail "the studio didn't start with Review's stand-ins"
until_ "the two Macs don't hear each other" sh -c "curl -fsS $(base mbp)/api/fleet/controllers -H 'x-wheelhouse: 1' | jq -e '.controllers[0].peers[0].awake == true'"

grant_embedded7() { # hub
  local h=$1 lbl=""
  for _ in $(seq 60); do
    lbl=$(api "$(base "$h")/api/v1/workers" 2>/dev/null | jq -r '.workers[] | select(.kind == "embedded" and .state == "active" and .observation.quality == "current") | .label' | head -1)
    [ -n "$lbl" ] && break
    sleep 0.25
  done
  [ -n "$lbl" ] || fail "$h's embedded worker never became active"
  as "$h" "$wh" workers grant "$lbl" --projects '*' --json >/dev/null || fail "granting projects on $h ($lbl)"
}
grant_embedded7 mbp
grant_embedded7 studio

row7() { api "$(base "$1")/api/review" | jq -c '.prs[] | select(.full_key == "acme/api#45")'; }
until_row() { # what hub jq-filter
  local what=$1 hub=$2 f=$3
  for _ in $(seq 120); do
    row7 "$hub" | jq -e "$f" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what: $(row7 "$hub")"
}
until_run7() { # what hub run_id jq-filter
  local what=$1 hub=$2 rid=$3 f=$4
  for _ in $(seq 120); do
    api "$(base "$hub")/api/v1/runs/$rid" 2>/dev/null | jq -e "$f" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what: $(api "$(base "$hub")/api/v1/runs/$rid" 2>/dev/null)"
}
# A round on a hub (v2): its reviewer finishes, its checker checks, you post through the publisher.
round7() { # hub round head
  local hub=$1 rnd=$2 head=$3 rrun crun wt
  as "$hub" "$wh" review check >/dev/null
  until_row "round $rnd doesn't start on $hub" "$hub" ".state == \"reviewing\" and .round == $rnd and .phase == \"reviewer\""
  rrun=$(row7 "$hub" | jq -r '.reviewers[0].run')
  until_run7 "$hub's reviewer didn't reach running for round $rnd" "$hub" "$rrun" '.status == "running"'
  wt="$t/$hub/state/worker/ws/$rrun.1"
  [ "$(git -C "$wt" rev-parse HEAD)" = "$head" ] || fail "$hub's reviewer workspace isn't at $head for round $rnd"
  mkdir -p "$wt/.tmp/rounds/$rnd"
  echo '{"event": "APPROVE", "verdict": "Looks right.", "findings": []}' >"$wt/.tmp/rounds/$rnd/review.json"
  echo '# Report' >"$wt/.tmp/rounds/$rnd/report.md"
  echo "READY_TO_POST ${head:0:7}" >"$wt/.tmp/status.txt"
  until_row "$hub's checker doesn't start round $rnd" "$hub" '.phase == "checking" and (.checker_run != null)'
  crun=$(row7 "$hub" | jq -r '.checker_run')
  until_run7 "$hub's checker didn't reach running for round $rnd" "$hub" "$crun" '.status == "running"'
  wt="$t/$hub/state/worker/ws/$crun.1"
  mkdir -p "$wt/.tmp/rounds/$rnd"
  echo '{"event": "APPROVE", "verdict": "Looks right.", "findings": []}' >"$wt/.tmp/rounds/$rnd/review.verified.json"
  echo AWAITING_APPROVAL >"$wt/.tmp/status.txt"
  until_row "round $rnd doesn't wait for you on $hub" "$hub" '.phase == "awaiting"'
  as "$hub" "$wh" review preview acme/api#45 >"$t/post7" 2>&1 || fail "previewing round $rnd on $hub: $(cat "$t/post7")"
  as "$hub" "$wh" review post acme/api#45 >"$t/post7" 2>&1 || fail "posting round $rnd on $hub: $(cat "$t/post7")"
  until_row "round $rnd isn't posted on $hub" "$hub" ".state == \"posted\" and .round == $rnd"
}
posts7() { jq -sc '[.[] | {node, marker: (.body | capture("<!-- pr-review (?<m>[^>]*) -->").m)}]' "$gh7/posts.jsonl"; }

step "phase 7: Review on at mbp; turning it on at the studio too is refused, saying how"
as mbp "$wh" review on >"$t/on7" 2>&1 || fail "Review on at mbp: $(cat "$t/on7")"
as mbp "$wh" review resume >/dev/null
until_ "the studio doesn't hear that Review is on at mbp" sh -c "curl -fsS $(base studio)/api/fleet/controllers -H 'x-wheelhouse: 1' | jq -e '.controllers[] | select(.controller == \"review\") | .peers[0].on == true'"
if as studio "$wh" review on >"$t/refused7" 2>&1; then fail "Review turned on at the studio while mbp runs it"; fi
grep -q "Review is on at mbp (since [0-9][0-9]:[0-9][0-9] UTC): turn it off there first (wh review off), then turn it on here" "$t/refused7" || fail "the refusal: $(cat "$t/refused7")"
api "$(base studio)/api/review" | jq -e '.enabled == false' >/dev/null || fail "Review is on at the studio after the refusal"
# Settings and the apps go the same way.
code=$(try -X POST "$(base studio)/api/settings" -d '{"review": {"enabled": true}}')
[ "$code" = 409 ] && grep -q "Review is on at mbp" "$t/body" || fail "Settings turned it on at the studio: $code $(cat "$t/body")"
ok "refused at the CLI and in Settings: $(sed 's/^Error: //' "$t/refused7" | head -1)"

step "phase 7: with no Build intake (no label or teams in build.lua), moving Build here isn't safe, saying why"
as studio "$wh" fleet controllers >"$t/ctl7" 2>&1 || fail "wh fleet controllers: $(cat "$t/ctl7")"
grep -q "not safe to move here now: this Mac's Build has no intake: give its build.lua a GitHub label" "$t/ctl7" || fail "wh fleet controllers at the studio: $(cat "$t/ctl7")"
ok "$(grep -o "not safe to move here now: this Mac's Build has no intake" "$t/ctl7" | head -1)"

step "phase 7: round 1 on mbp, posted once"
request7
round7 mbp 1 "$c71"
[ "$(posts7)" = "[{\"node\":\"mbp\",\"marker\":\"round=1 head=$c71 v=1\"}]" ] || fail "the posts after round 1: $(posts7)"
D7=$(row7 mbp | jq -r .docket)
ok "posted from mbp on $D7"

step "phase 7: moving Review to the studio is refused while mbp has it on, and names what the studio wouldn't review"
as studio "$wh" fleet controllers >"$t/ctl7" || fail "wh fleet controllers"
grep -q "^Review: on mbp" "$t/ctl7" && grep -q "not safe to move here now: Review is on at mbp" "$t/ctl7" && grep -q "not reviewed at studio: acme/web" "$t/ctl7" ||
  fail "wh fleet controllers on the studio: $(cat "$t/ctl7")"
as mbp "$wh" review off >/dev/null || fail "Review off at mbp"
if as studio "$wh" review on >"$t/refused7" 2>&1; then fail "Review moved, dropping acme/web unsaid"; fi
grep -q "not reviewed at studio: acme/web. Add them to studio's review config, or those PRs stop being reviewed: turn it on with --drop-repos" "$t/refused7" ||
  fail "the refusal: $(cat "$t/refused7")"
api "$(base studio)/api/review" | jq -e '.enabled == false' >/dev/null || fail "Review is on at the studio after the refusal"
ok "named: $(grep -o 'not reviewed at studio: [^.]*' "$t/refused7")"

step "phase 7: with --drop-repos it moves, and the studio has the PR's working state, not its history"
as studio "$wh" review on --drop-repos >"$t/on7" 2>&1 || fail "Review on at the studio: $(cat "$t/on7")"
grep -q "Took mbp's working state: 1 PR." "$t/on7" && grep -q "Let go (--drop-repos): acme/web" "$t/on7" || fail "what it took: $(cat "$t/on7")"
as studio "$wh" review resume >/dev/null
row7 studio | jq -e '.state == "posted" and .round == 1 and .history == [] and (.docket == null or (.docket | startswith("S-")))' >/dev/null || fail "the studio's row: $(row7 studio)"
until_ "mbp's docket doesn't say where Review went" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/dockets/$D7 | jq -e '[.entries[].body] | index(\"Review moved to studio: its next round is there.\") != null'"
as studio "$wh" fleet controllers >"$t/ctl7" || fail "wh fleet controllers"
grep -q "^Review: on here (studio) since" "$t/ctl7" || fail "wh fleet controllers after the move: $(cat "$t/ctl7")"
ok "round 1, posted, on the studio; $D7 says where its next round is"

step "phase 7: round 2 on the studio, with mbp stopped"
stop mbp
c72=$(push7 "fix: cap the retries")
request7
round7 studio 2 "$c72"
[ "$(posts7 | jq -c 'map(.marker)')" = "[\"round=1 head=$c71 v=1\",\"round=2 head=$c72 v=1\"]" ] && [ "$(posts7 | jq -r '.[1].node')" = studio ] || fail "the posts after round 2: $(posts7)"
S7=$(row7 studio | jq -r .docket)
case $S7 in S-*) ;; *) fail "round 2 isn't on a studio docket: $S7" ;; esac
api "$(base studio)/api/dockets/$S7" | jq -e --arg d "$D7" '[.entries[].body] | index("Continues the review on \($d) (mbp): round 1 there.") != null' >/dev/null ||
  fail "$S7 doesn't say where the review was: $(api "$(base studio)/api/dockets/$S7" | jq -c '[.entries[].body]')"
ok "posted from the studio on $S7, which continues $D7; still one post a round"

step "phase 7: Review moves back to mbp, and round 3 is mbp's"
start mbp || fail "mbp didn't start again"
until_ "the studio doesn't hear mbp" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/fleet/controllers | jq -e '.controllers[0].peers[0].awake == true'"
as studio "$wh" review off >/dev/null || fail "Review off at the studio"
as mbp "$wh" review on >"$t/on7" 2>&1 || fail "Review on at mbp: $(cat "$t/on7")"
grep -q "Took studio's working state: 1 PR." "$t/on7" || fail "what mbp took: $(cat "$t/on7")"
as mbp "$wh" review resume >/dev/null
row7 mbp | jq -e --arg d "$D7" '.state == "posted" and .round == 2 and .docket == $d' >/dev/null || fail "mbp's row: $(row7 mbp)"
api "$(base mbp)/api/dockets/$D7" | jq -e --arg s "$S7" '[.entries[].body] | index("Continues the review on \($s) (studio): rounds 1 to 2 there.") != null' >/dev/null ||
  fail "$D7 doesn't say where round 2 was: $(api "$(base mbp)/api/dockets/$D7" | jq -c '[.entries[].body]')"
c73=$(push7 "docs: note the cap")
request7
round7 mbp 3 "$c73"
posts7 | jq -e --arg a "$c71" --arg b "$c72" --arg c "$c73" 'map(.marker) == ["round=1 head=\($a) v=1", "round=2 head=\($b) v=1", "round=3 head=\($c) v=1"] and map(.node) == ["mbp", "studio", "mbp"]' >/dev/null ||
  fail "the posts: $(posts7)"
ok "three rounds, three posts, one each: $(posts7 | jq -r 'map(.node) | join(", ")')"

# A deploy, one Mac at a time: with WH_E2E_OLD_WH naming a build from before
# phase 7 (whose presence says nothing of controllers), the studio runs it
# beside this build's mbp, then the other way round. Off unless named.
if [ -n "${WH_E2E_OLD_WH:-}" ]; then
  step "phase 7, a deploy: beside a Mac on the build before, Review runs where it's on, and a move is refused, saying why"
  [ -x "$WH_E2E_OLD_WH" ] || fail "WH_E2E_OLD_WH isn't a program: $WH_E2E_OLD_WH"
  new_wh=$wh
  stop studio
  wh=$WH_E2E_OLD_WH
  start studio || fail "the studio didn't start on the build before"
  wh=$new_wh
  until_ "mbp doesn't hear the studio on the build before" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/fleet/controllers | jq -e '.controllers[0].peers[0].awake == true'"
  sleep 12 # past a presence poll (10 s) of the older studio
  api "$(base mbp)/api/review" | jq -e '.enabled == true and .held == null' >/dev/null || fail "mbp's Review beside the older studio: $(api "$(base mbp)/api/review" | jq -c '{enabled, held}')"
  grep -q "fleet: Review waits\|fleet: Review is on here and on studio" "$t/mbp/hub.log" && fail "mbp's Review held or yielded: $(grep 'fleet: Review' "$t/mbp/hub.log" | tail -2)"
  api "$(base mbp)/api/fleet/controllers" | jq -e '.controllers[0].peers[0].on == false' >/dev/null || fail "mbp reads the older studio as: $(api "$(base mbp)/api/fleet/controllers" | jq -c '.controllers[0].peers')"
  # The other way: this build's studio, the older mbp with Review on.
  stop mbp
  stop studio
  wh=$WH_E2E_OLD_WH
  start mbp || fail "mbp didn't start on the build before"
  wh=$new_wh
  start studio || fail "the studio didn't start again"
  until_ "the studio doesn't hear the older mbp" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/fleet/controllers | jq -e '.controllers[0].peers[0].awake == true'"
  if as studio "$wh" review on >"$t/refused7" 2>&1; then fail "Review moved from a Mac on the build before"; fi
  grep -q "mbp answered with no hand-over: it runs an older Wheelhouse. Update both Macs to the same build first" "$t/refused7" || fail "the refusal: $(cat "$t/refused7")"
  stop mbp
  start mbp || fail "mbp didn't start on this build again"
  until_ "the studio doesn't hear mbp" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/fleet/controllers | jq -e '.controllers[0].peers[0].awake == true'"
  ok "mbp's Review ran beside the older studio, neither held nor yielded; a move from the older mbp: $(sed 's/^Error: //' "$t/refused7" | head -1)"
fi

step "phase 7: with mbp gone, the studio turns Review on only with --peer-away; mbp, back, stays off"
stop mbp
if as studio "$wh" review on >"$t/refused7" 2>&1; then fail "Review turned on with mbp away, unasked"; fi
grep -q "mbp is asleep or away" "$t/refused7" && grep -q -- "--peer-away: Review will run here without the hand-over, and if mbp comes back with it on, it stays off there, as this turn-on is later" "$t/refused7" ||
  fail "the refusal with mbp away: $(cat "$t/refused7")"
as studio "$wh" review on --peer-away >"$t/on7" 2>&1 || fail "Review on with --peer-away: $(cat "$t/on7")"
start mbp || fail "mbp didn't start again"
until_ "mbp doesn't hold Review" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/review | jq -e '.held | test(\"on here and on studio, turned on there later .*: studio runs it, and it stays off here until you turn it on here again [(]wh review on[)]\")'"
api "$(base mbp)/api/state" | jq -e '.attention | any(.kind == "fleet-controller" and .controller == "review")' >/dev/null || fail "mbp's Attention doesn't say it holds"
as mbp "$wh" review >"$t/st7" && grep -q "^held     Review is on here and on studio" "$t/st7" || fail "wh review: $(cat "$t/st7")"
api "$(base studio)/api/review" | jq -e '.held == null' >/dev/null || fail "the studio holds too: $(api "$(base studio)/api/review" | jq -c .held)"
as mbp "$wh" review off >/dev/null
as studio "$wh" review off >/dev/null
ok "refused, then on with --peer-away; mbp, back with Review on, stays off and says so"

step "phase 7: Build's intake: a build.lua with a label starts it at neither Mac; resumed at mbp it runs there; the studio's stays off until it's moved"
for h in mbp studio; do printf 'return { sources = { github = { label = "wh" } } }\n' >"$t/$h/build.lua"; done
stop mbp
stop studio
start mbp || fail "mbp didn't start with a Build intake"
start studio || fail "the studio didn't start with a Build intake"
for h in mbp studio; do
  api "$(base $h)/api/build" | jq -e '.paused == false and (.held | test("isn.t on here yet: in a fleet it.s turned on with wh build resume"))' >/dev/null ||
    fail "$h's Build intake started from build.lua alone: $(api "$(base $h)/api/build" | jq -c '{paused, held}')"
done
as mbp "$wh" build resume >"$t/on7" 2>&1 || fail "Build resumed at mbp: $(cat "$t/on7")"
api "$(base mbp)/api/build" | jq -e '.held == null' >/dev/null || fail "mbp's Build: $(api "$(base mbp)/api/build" | jq -c '{paused, held}')"
if as studio "$wh" build resume >"$t/refused7" 2>&1; then fail "Build resumed at the studio while mbp runs its intake"; fi
grep -q "Build intake is on at mbp (since [0-9:]* UTC): turn it off there first (wh build pause), then turn it on here" "$t/refused7" || fail "the refusal: $(cat "$t/refused7")"
# mbp turns it off: the studio never starts by itself (it would have no
# hand-over): it stays off until it's turned on there.
ran=$(grep -c "Build intake runs here" "$t/studio/hub.log" || true)
as mbp "$wh" build pause >/dev/null
sleep 3
api "$(base studio)/api/build" | jq -e '.paused == false and (.held | test("isn.t on here yet"))' >/dev/null || fail "the studio started Build's intake by itself: $(api "$(base studio)/api/build" | jq -c '{paused, held}')"
[ "$(grep -c "Build intake runs here" "$t/studio/hub.log" || true)" = "$ran" ] || fail "the studio's log says its intake runs"
# mbp's intake takes in acme/web (Build's repos are Review's), the studio's doesn't.
if as studio "$wh" build resume >"$t/refused7" 2>&1; then fail "Build's intake moved, dropping acme/web unsaid"; fi
grep -q "not taken in at studio: acme/web. Add them to studio's build.lua" "$t/refused7" || fail "the refusal: $(cat "$t/refused7")"
as studio "$wh" build resume --drop-repos >"$t/on7" 2>&1 || fail "Build resumed at the studio: $(cat "$t/on7")"
grep -q "Let go (--drop-repos): acme/web" "$t/on7" || fail "what was let go: $(cat "$t/on7")"
api "$(base studio)/api/build" | jq -e '.paused == false and .held == null' >/dev/null || fail "the studio's Build: $(api "$(base studio)/api/build" | jq -c '{paused, held}')"
ok "neither from build.lua alone; mbp's once resumed; the studio's stays off after mbp pauses, refused for acme/web, then moved with --drop-repos"

# Back as the steps after this one expect: no Review, no Build, no stand-in gh.
rm -f "$t/mbp/review.lua" "$t/studio/review.lua" "$t/mbp/build.lua" "$t/studio/build.lua"
export WH_GH=/usr/bin/false WH_TEST_PUBLISHER_GH=/usr/bin/false
unset GH_DIR ORIGIN WH_GIT_BASE WH_LOOP_STEP_MS WH_REVIEW_SETTLE WH_REVIEW_COOLDOWN
stop mbp
stop studio
start mbp || fail "mbp didn't start after phase 7"
start studio || fail "the studio didn't start after phase 7"

step "D-729: a hub started before Tailscale answers learns its owner by itself"
setup tn $((port + 3))
mkdir -p "$t/tn/ts"
cat >"$t/tn/ts/tailscale" <<'EOF'
#!/bin/bash
# Tailscale starting up: the first call hangs, then it answers as signed in.
d=$(dirname "$0")
n=$(($(cat "$d/calls" 2>/dev/null || echo 0) + 1))
echo "$n" >"$d/calls"
if [ "$n" -le 1 ]; then exec sleep 600; fi
echo '{"Self":{"UserID":7,"DNSName":"standin.tail1.ts.net."},"User":{"7":{"LoginName":"you@example.com"}},"CertDomains":["standin.tail1.ts.net"]}'
EOF
chmod +x "$t/tn/ts/tailscale"
tn_at=127.0.0.1:$((port + 4))
(exec_as=1 as tn env WH_TAILNET="$tn_at" WH_TAILSCALE="$t/tn/ts/tailscale" "$wh" serve) >>"$t/tn/hub.log" 2>&1 &
pids+=("$!")
printf '%s' "$!" >"$t/tn/pid"
until_ "the tailnet hub didn't start" api "$(base tn)/api/state"
code=$(try "http://$tn_at/api/state")
[ "$code" = 503 ] && grep -q "doesn't know its owner yet" "$t/body" || fail "before Tailscale answers: $code $(cat "$t/body")"
for _ in $(seq 90); do
  code=$(try "http://$tn_at/api/state")
  [ "$code" != 503 ] && break
  sleep 0.5
done
[ "$code" != 503 ] || fail "the tailnet listener still doesn't know its owner after 45 s: $(cat "$t/body"); tailscale asked $(cat "$t/tn/ts/calls") times"
grep -q "tailnet owner: you@example.com" "$t/tn/hub.log" || fail "the log doesn't say who: $(tail -5 "$t/tn/hub.log")"
stop tn
pkill -f "$t/tn/ts/tailscale" 2>/dev/null || true
ok "503 while Tailscale hung, then $code with no restart; tailscale asked $(cat "$t/tn/ts/calls") times"
