# Fleet phase 8, end to end: sourced by scripts/fleet-e2e-p3.sh once both
# Macs follow each other. One app on the phone (docs/fleet.md): the app at
# the studio's address reads mbp's hub at mbp's own address. An ask on a
# docket in a repo mbp doesn't serve the studio shows in the studio's app,
# is approved there straight to mbp, and its push reaches the stand-in phone
# sealed: the studio's store, log and push sink hold no word of it. A third
# address is refused, preflight and all. With mbp stopped, the app names it
# and still shows what it serves the studio, from the studio's copy.
# Headless Chrome only, with a mock keychain; no push service is contacted.
# shellcheck shell=bash

p8=$t/p8
mkdir -p "$p8"
app() { uv run -q --with playwright python -I "$here/fleet-app.py" "$@"; }
phone() { uv run -q --with cryptography python -I "$here/fake-phone.py" "$@"; }
third="http://127.0.0.1:$((port + 2))"
# What a browser at `origin` is answered with, asking to write to mbp.
preflight() { # hub origin → "status allow-origin"
  curl -sS -o /dev/null -D "$p8/headers" -w '%{http_code}' -X OPTIONS -H "Origin: $2" -H 'Access-Control-Request-Method: POST' \
    -H 'Access-Control-Request-Headers: content-type,x-wheelhouse' "$(base "$1")/api/dockets/$WD/approve"
  printf ' %s' "$(grep -i '^access-control-allow-origin:' "$p8/headers" | cut -d' ' -f2 | tr -d '\r')"
}
block_on() { # hub block state [msg]
  local at_ms
  at_ms=$(perl -MTime::HiRes=gettimeofday -MPOSIX=strftime -e 'my ($s,$u)=gettimeofday; printf "%s.%03dZ\n", strftime("%Y-%m-%dT%H:%M:%S", gmtime($s)), int($u/1000)' 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%S.000Z)
  host_world "$1" --arg b "$2" --arg s "$3" --arg m "${4:-}" --arg at "$at_ms" \
    '(.sessions[].windows[].blocks[] | select(.block_id == $b) | .records) = [{state: $s, kind: (if $s == "blocked" then "permission" else null end), app: "claude-code", msg: (if $m == "" then null else $m end), updated_at: $at}]'
}
docket_of() { api "$(base "$1")/api/state" | jq -r --arg b "$2" '.agents[] | select(.block == $b) | .docket // empty'; }

step "phase 8: each hub names its app's address, and answers a browser only from a member's"
for h in mbp studio; do
  other=studio
  [ "$h" = studio ] && other=mbp
  until_ "$h doesn't know $other's app address" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base "$h")/api/fleet | jq -e --arg w '$(base "$other")' '.fleet.peers[] | select(.node == \"$other\") | .hello.web == \$w and .hello.relay == 1'"
done
# Narrowed first: a docket the studio has followed stays with it.
api -X POST "$(base mbp)/api/settings" -d '{"fleet": {"serve": ["you/side", "memory:*"], "phone_origin": "studio"}}' >/dev/null || fail "fleet settings on mbp"
# Two folders on mbp: a side project it serves the studio, and a client's repo it doesn't.
for f in side:https://github.com/you/side.git work:git@github.com:acme/quartzwing-portal.git; do
  dir=$t/mbp/${f%%:*}
  mkdir -p "$dir" && git -C "$dir" init -q && git -C "$dir" remote add origin "${f#*:}"
done
# An agent in each, as phase 6 starts one (start_agent): its folder from its SessionStart.
start_agent mbp block:side "$t/mbp/side"
start_agent mbp block:work "$t/mbp/work"
until_ "the side and work agents have no dockets on mbp" sh -c "curl -fsS $(base mbp)/api/state | jq -e '[.agents[] | select(.block == \"block:side\" or .block == \"block:work\") | .docket // empty] | length == 2'"
SDk=$(docket_of mbp block:side)
WD=$(docket_of mbp block:work)
api -X POST "$(base mbp)/api/dockets/$SDk/set" -d '{"title": "Side project notes"}' >/dev/null || fail "titling $SDk"
api -X POST "$(base mbp)/api/dockets/$WD/set" -d '{"title": "Quartzwing payroll rollout"}' >/dev/null || fail "titling $WD"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["*"], "phone_origin": "studio"}}' >/dev/null || fail "fleet settings on the studio"
api "$(base mbp)/api/fleet/repos" >/dev/null || fail "mbp's repos"
until_ "the studio doesn't hold mbp's side docket $SDk" sh -c "curl -fsS $(base studio)/api/dockets/$SDk >/dev/null"
code=$(try "$(base studio)/api/dockets/$WD")
[ "$code" = 404 ] || fail "the studio holds $WD, which mbp doesn't serve it: $code"
until_ "the studio hasn't heard mbp pushes through it" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/fleet | jq -e '.fleet.peers[] | select(.node == \"mbp\") | .phone_origin == \"studio\"'"
# The studio's app, at its address, to mbp: answered for that origin alone.
[ "$(preflight mbp "$(base studio)")" = "204 $(base studio)" ] || fail "mbp's preflight for the studio's app: $(cat "$p8/headers")"
! grep -qi '^access-control-allow-credentials' "$p8/headers" || fail "credentials allowed: $(cat "$p8/headers")"
curl -sS -D "$p8/headers" -o /dev/null -H "Origin: $(base studio)" "$(base mbp)/api/state"
grep -qi "^access-control-allow-origin: $(base studio)" "$p8/headers" || fail "mbp's state for the studio's app: $(cat "$p8/headers")"
# A third address, null, the studio's port under another name, and Settings from the studio's app: as before.
for o in "$third" null "http://localhost:$studio_port" "$(base studio).evil.example"; do
  [ "$(preflight mbp "$o")" = "403 " ] || fail "mbp's preflight for $o: $(cat "$p8/headers")"
  code=$(try -X POST -H "Origin: $o" "$(base mbp)/api/dockets/$WD/note" -d '{"body": "x"}')
  [ "$code" = 403 ] || fail "a write from $o: $code $(cat "$t/body")"
done
code=$(try -X POST -H "Origin: $(base studio)" "$(base mbp)/api/settings" -d '{"fleet": {"serve": ["*"]}}')
[ "$code" = 403 ] || fail "Settings from the studio's app: $code $(cat "$t/body")"
ok "web and relay in each hello; the studio's app answered, a third address, null and a lookalike refused, Settings off the table"

step "phase 8: an ask in a repo mbp doesn't serve, answered in the studio's app, its push sealed through the studio"
phone keys "$p8/phone" >"$p8/sub.json" || fail "the stand-in phone's keys"
api -X POST "$(base studio)/api/push/subscribe" -d "$(jq -c '{subscription: .}' "$p8/sub.json")" >/dev/null || fail "the phone subscribing on the studio"
# The phone's old subscription on mbp, from its own app: never pushed to again.
phone keys "$p8/old-phone" >"$p8/old-sub.json" || fail "the old phone's keys"
api -X POST "$(base mbp)/api/push/subscribe" -d "$(jq -c '{subscription: .}' "$p8/old-sub.json")" >/dev/null || fail "the old subscription on mbp"
: >"$t/studio/pushes.jsonl"
: >"$t/mbp/pushes.jsonl"
block_on mbp block:work blocked "Deploy quartzwing to production?"
until_ "mbp doesn't show its work agent's ask" sh -c "curl -fsS $(base mbp)/api/state | jq -e --arg d $WD '.asks[] | select(.docket == \$d)'"
until_ "the studio didn't pass mbp's sealed push on: $(cat "$t/studio/pushes.jsonl")" sh -c "jq -e 'select(.sealed)' $t/studio/pushes.jsonl"
body=$(jq -rs '[.[] | select(.sealed)][0].sealed[0].body' "$t/studio/pushes.jsonl")
phone open "$p8/phone" "$body" >"$p8/opened" || fail "the phone can't open its push"
jq -e --arg u "/#/d/$WD" '.url == $u and (.body | test("Quartzwing payroll rollout")) and (.body | test("Deploy quartzwing"))' "$p8/opened" >/dev/null || fail "the push the phone opened: $(cat "$p8/opened")"
! phone open "$p8/old-phone" "$body" >/dev/null 2>&1 || fail "another key opened the push"
jq -e 'select(.note)' "$t/studio/pushes.jsonl" >/dev/null && fail "the studio pushed words of its own about it: $(cat "$t/studio/pushes.jsonl")"
[ ! -s "$t/mbp/pushes.jsonl" ] || fail "mbp pushed to its own subscriptions: $(cat "$t/mbp/pushes.jsonl")"
# Then answered in the studio's app, straight to mbp.
app answer "$(base studio)" "$WD" "Deploy quartzwing to production?" >"$p8/answer" 2>&1 || fail "the studio's app: $(cat "$p8/answer")"
jq -e --arg u "$(base mbp)/api/dockets/$WD/approve" '.url == $u' "$p8/answer" >/dev/null || fail "the approve didn't go to mbp: $(cat "$p8/answer")"
jq -e '[.keys[]? | select(.block == "block:work") | .keys[]] | index("1") != null' "$t/mbp/rex.json" >/dev/null || fail "mbp's work agent wasn't answered: $(jq -c '.keys' "$t/mbp/rex.json")"
# Nothing of it on the studio: not its title, its ask's words, its repo.
# Binary files too (the store and its log, -a); case aside (-i).
rc=0
grep -rlai -e quartzwing "$t/studio/state" "$t/studio/hub.log" "$t/studio/pushes.jsonl" >"$p8/trace" 2>&1 || rc=$?
[ "$rc" = 1 ] || fail "the studio holds a trace of $WD (grep $rc): $(cat "$p8/trace")"
block_on mbp block:work idle
ok "$WD's ask in the studio's app, approved straight to mbp; the phone opened its push, the studio kept only ciphertext, mbp's own subscription unused, no trace of it on the studio"

step "phase 8: a page at a third address can't read mbp or write to it"
mkdir -p "$p8/third"
printf '<!doctype html><title>elsewhere</title>\n' >"$p8/third/index.html"
python3 -I -m http.server "$((port + 2))" --bind 127.0.0.1 --directory "$p8/third" >/dev/null 2>&1 &
third_pid=$!
pids+=("$third_pid")
until_ "the third address didn't start" curl -fsS "$third/"
app refused "$third/" "$(base mbp)" "$WD" >"$p8/refused" 2>&1 || fail "$(cat "$p8/refused")"
kill "$third_pid" 2>/dev/null || true
api "$(base mbp)/api/dockets/$WD" | jq -e '[.entries[] | select(.body == "from another address")] | length == 0' >/dev/null || fail "a note from the third address went in"
ok "refused in the browser: $(cat "$p8/refused")"

step "phase 8: mbp stopped, the studio's app names it and shows what it serves from its copy"
name=$(api "$(base studio)/api/state" | jq -r '.presence[] | select(.node == "mbp") | .name')
[ "$name" = "Stand-in mbp" ] || fail "the studio names mbp: $name (a stand-in hub's name is WH_MAC_NAME's)"
# Said in mbp's presence, asked every 10 s: how many, never which.
until_ "mbp's unserved count: $(api "$(base studio)/api/state" | jq -c .presence)" sh -c "curl -fsS $(base studio)/api/state | jq -e '.presence[] | select(.node == \"mbp\") | .unserved >= 1'"
stop mbp
# Asleep once unheard for 30 s, as presence says it everywhere.
for _ in $(seq 60); do
  api "$(base studio)/api/state" | jq -e '.presence[] | select(.node == "mbp") | .awake == false' >/dev/null && break
  sleep 1
done
app shows "$(base studio)" "Side project notes" --not "Quartzwing payroll rollout" --away "$name asleep since" >"$p8/shows" 2>&1 || fail "$(cat "$p8/shows")"
jq -e '.away[0] | test("asleep since [0-9]+:[0-9]+[^:]*: [0-9]+ dockets? not shown")' "$p8/shows" >/dev/null || fail "not named as Recap does, nor counted: $(cat "$p8/shows")"
start mbp || fail "mbp didn't start again"
api -X POST "$(base mbp)/api/settings" -d '{"fleet": {"serve": ["*"], "phone_origin": null}}' >/dev/null || fail "mbp's fleet settings back"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"phone_origin": null}}' >/dev/null || fail "the studio's phone origin back"
ok "$(jq -r '.away[0]' "$p8/shows"); $SDk shown from the studio's copy, $WD not"
