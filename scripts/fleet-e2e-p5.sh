# Fleet phase 5, end to end: sourced by scripts/fleet-e2e-p3.sh once mbp (D-)
# answers the studio's (S-) agents. One Inbox: an approval from the other Mac
# is good once, for 30 seconds, and only for the prompt you saw.
# shellcheck shell=bash

blocked_on_studio() { # msg at
  host_world studio --arg m "$1" --arg at "$2" '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) = [{state: "blocked", kind: "permission", app: "claude-code", msg: $m, updated_at: $at}]'
}
approve_from_mbp() { # seen nonce
  try -X POST "$(base mbp)/api/dockets/$SD/approve" -d "$(jq -c --arg n "$2" '.nonce = $n' <<<"$1")"
}
nonce() { openssl rand -hex 16; }
# Idle since a few seconds ago, a new turn's end each time: ready for a message.
idle_on() { # hub
  host_world "$1" --arg at "$(date -u -v-5S +%Y-%m-%dT%H:%M:%S.000Z 2>/dev/null || date -u -d '-5 seconds' +%Y-%m-%dT%H:%M:%S.000Z)" '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) = [{state: "idle", app: "claude-code", updated_at: $at}]'
}
blocked_on_studio_clear() { idle_on studio; }

step "approving across Macs: a changed prompt, a reused nonce and an expired call are each refused"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": ["mbp"]}}' >/dev/null || fail "fleet.answer on the studio"
at=$(date -u +%Y-%m-%dT%H:%M:%S.000Z)
blocked_on_studio "Run the migration?" "$at"
until_ "mbp doesn't show the studio's new prompt: $(live_on_mbp)" shows '.state == "blocked" and .msg == "Run the migration?" and .answerable'
seen=$(live_on_mbp | jq -c '{record, updated_at: .since, msg, block}')
before=$(pressed)
# The words changed on the studio, at the same generation: the hash no longer matches.
blocked_on_studio "Drop the users table?" "$at"
n1=$(nonce)
code=$(approve_from_mbp "$seen" "$n1")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: The prompt changed since you saw it")' "$t/body" >/dev/null || fail "a changed prompt: $code $(cat "$t/body")"
# Asked again since (another generation): refused too.
blocked_on_studio "Run the migration?" "$(date -u -v+1S +%Y-%m-%dT%H:%M:%S.000Z 2>/dev/null || date -u -d '+1 second' +%Y-%m-%dT%H:%M:%S.000Z)"
code=$(approve_from_mbp "$seen" "$(nonce)")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: The prompt changed since you saw it")' "$t/body" >/dev/null || fail "a prompt asked again: $code $(cat "$t/body")"
# The prompt you saw is back, but that press was spent: its nonce is refused.
blocked_on_studio "Run the migration?" "$at"
code=$(approve_from_mbp "$seen" "$n1")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: This answer was sent already")' "$t/body" >/dev/null || fail "a reused nonce: $code $(cat "$t/body")"
# A nonce out of shape never leaves mbp.
code=$(approve_from_mbp "$seen" "not-hex")
[ "$code" = 400 ] || fail "a nonce out of shape: $code $(cat "$t/body")"
# mbp's clock 45 s behind: everything it sends has expired by the studio's.
stop mbp
(exec_as=1 as mbp env WH_FLEET_CLOCK_MS=-45000 "$wh" serve) >>"$t/mbp/hub.log" 2>&1 &
pids+=("$!")
printf '%s' "$!" >"$t/mbp/pid"
until_ "the late mbp didn't start" api "$(base mbp)/api/state"
until_ "the late mbp doesn't show the studio's prompt: $(live_on_mbp)" shows '.state == "blocked" and .answerable'
code=$(approve_from_mbp "$seen" "$(nonce)")
[ "$code" = 409 ] && jq -e '.error | test("^studio: The answer expired 1[45] s before studio got it")' "$t/body" >/dev/null || fail "an expired approve: $code $(cat "$t/body")"
[ "$(pressed)" = "$before" ] || fail "a key went in for a refused approve: $(pressed), was $before"
stop mbp
start mbp || fail "mbp didn't start with its clock back"
until_ "mbp doesn't show the studio's prompt again: $(live_on_mbp)" shows '.state == "blocked" and .answerable'
# The prompt you saw, a fresh press: pressed once, on the studio's record by its hub.
n2=$(nonce)
code=$(approve_from_mbp "$seen" "$n2")
[ "$code" = 200 ] && jq -e '.answer == "approve"' "$t/body" >/dev/null || fail "the approve from mbp: $code $(cat "$t/body")"
[ "$(pressed)" = "$(jq -c '. + [{block: "block:agent-1", keys: ["1"]}]' <<<"$before")" ] || fail "not one 1 on the studio: $(pressed), was $before"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select(.kind == "approval" and .body == "Run the migration?")] | length == 1 and (.[0].data | .from == "fleet" and .node == "mbp")' >/dev/null ||
  fail "the approval on the studio's record: $(api "$(base studio)/api/dockets/$SD" | jq -c '[.entries[] | select(.kind == "approval")]')"
# The same press again, the prompt asked once more meanwhile: refused, nothing pressed.
blocked_on_studio "Run the migration?" "$at"
code=$(approve_from_mbp "$seen" "$n2")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: This answer was sent already")' "$t/body" >/dev/null || fail "a press sent twice: $code $(cat "$t/body")"
[ "$(pressed)" = "$(jq -c '. + [{block: "block:agent-1", keys: ["1"]}]' <<<"$before")" ] || fail "a second key went in: $(pressed)"
blocked_on_studio_clear
ok "a changed prompt, one asked again, a reused nonce and an expired call refused, nothing pressed; the fresh one pressed once and recorded"

step "a prompt with no words across Macs: approved once by its record and generation; with no record id, answered on its Mac"
wordless_on_studio() { # id at [msg]
  host_world studio --arg id "$1" --arg at "$2" --arg m "${3-}" '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) =
    [{state: "blocked", kind: "permission", app: "claude-code", updated_at: $at} + (if $id == "" then {} else {id: $id} end) + (if $m == "" then {} else {msg: $m} end)]'
}
later() { date -u -v+"$1"S +%Y-%m-%dT%H:%M:%S.000Z 2>/dev/null || date -u -d "+$1 second" +%Y-%m-%dT%H:%M:%S.000Z; }
at=$(later 3)
wordless_on_studio "" "$at"
until_ "mbp doesn't say to answer the studio's wordless prompt there: $(live_on_mbp)" shows '.state == "blocked" and .msg == null and (.answerable | not) and .answer_on == "studio"'
wordless_on_studio perm-7 "$at"
until_ "mbp doesn't offer the studio's wordless prompt: $(live_on_mbp)" shows '.state == "blocked" and .msg == null and .record == "perm-7" and .answerable and .answer_on == null'
seen=$(live_on_mbp | jq -c '{record, updated_at: .since, msg, block}')
before=$(pressed)
# Asked again since: another generation, refused.
wordless_on_studio perm-7 "$(later 4)"
code=$(approve_from_mbp "$seen" "$(nonce)")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: The prompt changed since you saw it")' "$t/body" >/dev/null || fail "a wordless prompt asked again: $code $(cat "$t/body")"
# Words now, at the same record and generation: not the prompt you saw.
wordless_on_studio perm-7 "$at" "Bash: rm -rf ~"
code=$(approve_from_mbp "$seen" "$(nonce)")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: The prompt changed since you saw it")' "$t/body" >/dev/null || fail "a prompt with words now: $code $(cat "$t/body")"
[ "$(pressed)" = "$before" ] || fail "a key went in for a refused wordless approve: $(pressed), was $before"
# The prompt you saw: pressed once, recorded as approved without words.
wordless_on_studio perm-7 "$at"
n3=$(nonce)
code=$(approve_from_mbp "$seen" "$n3")
[ "$code" = 200 ] && jq -e '.answer == "approve"' "$t/body" >/dev/null || fail "the wordless approve from mbp: $code $(cat "$t/body")"
[ "$(pressed)" = "$(jq -c '. + [{block: "block:agent-1", keys: ["1"]}]' <<<"$before")" ] || fail "not one 1 on the studio: $(pressed), was $before"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select(.kind == "approval" and .data.record == "perm-7")] | length == 1 and (.[0] | .body == null and .data.wordless == true and .data.node == "mbp")' >/dev/null ||
  fail "the wordless approval on the studio's record: $(api "$(base studio)/api/dockets/$SD" | jq -c '[.entries[] | select(.kind == "approval")]')"
wordless_on_studio perm-7 "$at"
code=$(approve_from_mbp "$seen" "$n3")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: This answer was sent already")' "$t/body" >/dev/null || fail "a wordless press sent twice: $code $(cat "$t/body")"
[ "$(pressed)" = "$(jq -c '. + [{block: "block:agent-1", keys: ["1"]}]' <<<"$before")" ] || fail "a second key went in: $(pressed)"
blocked_on_studio_clear
ok "no record id: answer it on studio; asked again or with words now: refused, nothing pressed; the one you saw pressed once, recorded without words; twice: refused"

step "presence: a peer unheard for 30 s shows asleep, with when it was last heard; awake again when it answers; display only"
presence_of() { api "$(base "$1")/api/state" | jq -c --arg n "$2" '.presence[] | select(.node == $n)'; }
until_ "mbp doesn't show the studio awake: $(presence_of mbp studio)" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '.presence[] | select(.node == \"studio\") | .awake and .last_heard > 0'"
presence_of studio mbp | jq -e '.awake' >/dev/null || fail "the studio doesn't show mbp awake: $(presence_of studio mbp)"
# Its asks, as a count: one waits.
blocked_on_studio "Run the linter?" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)"
until_ "mbp doesn't hear one ask waits on the studio: $(presence_of mbp studio)" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '.presence[] | select(.node == \"studio\") | .asks == 1'"
until_ "mbp doesn't show the studio's prompt: $(live_on_mbp)" shows '.state == "blocked" and .msg == "Run the linter?"'
stop studio
t0=$(date +%s)
for _ in $(seq 100); do
  presence_of mbp studio | jq -e '.awake | not' >/dev/null && break
  sleep 0.5
done
quiet=$(($(date +%s) - t0))
presence_of mbp studio | jq -e '(.awake | not) and .last_heard > 0' >/dev/null || fail "the studio still shows awake after ${quiet}s: $(presence_of mbp studio)"
[ "$quiet" -ge 20 ] || fail "the studio showed asleep after only ${quiet}s"
said=$(as mbp "$wh" fleet)
grep -qE "peer studio .* is asleep, or off the network \(last heard [0-9]+ s ago\)" <<<"$said" || fail "wh fleet on mbp: $said"
# Display only: its prompt is still shown, greyed, waiting on it; an answer
# is still tried (and fails at once, saying when it was last heard).
shows '.away and .msg == "Run the linter?" and (.answerable | not)' || fail "the studio's prompt while it's asleep: $(live_on_mbp)"
api "$(base mbp)/api/state" | jq -e --arg d "$SD" '.asks | any(.docket == $d and .node == "studio" and .away)' >/dev/null || fail "not in mbp's asks as away: $(api "$(base mbp)/api/state" | jq -c .asks)"
asleep_before=$(db mbp "SELECT COUNT(*) FROM fleet_writes WHERE outcome = 'asleep'")
t0=$(date +%s)
code=$(try -X POST "$(base mbp)/api/dockets/$SD/send" -d '{"text": "are you there?"}')
[ "$code" = 503 ] && jq -e '.error | test("^[^:]+ is asleep, or off the network \\(last heard [0-9]+ s ago\\)")' "$t/body" >/dev/null || fail "a message while the studio is down: $code $(cat "$t/body")"
[ $(($(date +%s) - t0)) -le 4 ] || fail "the message to a sleeping studio took $(($(date +%s) - t0))s to fail"
[ "$(db mbp "SELECT COUNT(*) FROM fleet_writes WHERE outcome = 'asleep'")" -gt "$asleep_before" ] || fail "the try wasn't counted as asleep"
start studio || fail "the studio didn't start again"
until_ "mbp doesn't show the studio awake again: $(presence_of mbp studio)" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '.presence[] | select(.node == \"studio\") | .awake'"
until_ "mbp doesn't show the studio's prompt live again: $(live_on_mbp)" shows '(.away | not) and .state == "blocked"'
blocked_on_studio_clear
ok "asleep after ${quiet}s unheard, last heard shown; asks kept greyed; a message tried and failed at once; awake again on its first answer"

step "messages across Macs: delivered and recorded by the Mac that owns the pane; a reply finds its way back; refused at once while it's asleep"
pasted_on() { jq -r '[.pasted[] | select(.block == "block:agent-1") | .text] | join("\n----\n")' "$t/$1/rex.json"; }
idle_on studio
idle_on mbp
code=$(try -X POST "$(base mbp)/api/messages" -d '{"to": "studio/agent", "subject": "Fixtures", "body": "Where do the fixtures live?", "block": "block:agent-1"}')
[ "$code" = 200 ] && jq -e '.sent and .node == "studio"' "$t/body" >/dev/null || fail "mbp's agent to studio/agent: $code $(cat "$t/body")"
until_ "not delivered on the studio: $(pasted_on studio | tail -5)" sh -c "jq -e '[.pasted[] | select(.block == \"block:agent-1\" and (.text | contains(\"Where do the fixtures live?\")))] | length == 1' $t/studio/rex.json"
pasted_on studio | grep -q "from mbp/" || fail "the studio's agent can't tell it's from mbp: $(pasted_on studio | tail -8)"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select((.body // "") | startswith("Where do the fixtures live?"))] | length == 1 and (.[0] | .actor.type == "hub" and (.body | contains("from an agent (claude-code) on mbp")))' >/dev/null ||
  fail "not on the studio's record: $(api "$(base studio)/api/dockets/$SD" | jq -c '[.entries[-2:][] | {kind, actor: .actor.id, body}]')"
n=$(db studio "SELECT id FROM messages WHERE body LIKE 'Where do the fixtures live?%'")
code=$(try -X POST "$(base studio)/api/messages/$n/reply" -d '{"body": "In tests/fixtures, one folder per service.", "block": "block:agent-1"}')
[ "$code" = 200 ] && jq -e '.node == "mbp" and .status == "delivered"' "$t/body" >/dev/null || fail "the studio's agent replying: $code $(cat "$t/body")"
until_ "the reply didn't reach mbp's agent: $(pasted_on mbp | tail -5)" sh -c "jq -e '[.pasted[] | select(.block == \"block:agent-1\" and (.text | contains(\"In tests/fixtures\")))] | length == 1' $t/mbp/rex.json"
MD=$(db mbp "SELECT docket FROM messages WHERE body LIKE 'In tests/fixtures%'")
case $MD in D-*) ;; *) fail "the reply isn't on one of mbp's dockets: $MD" ;; esac
api "$(base mbp)/api/dockets/$MD" | jq -e '[.entries[] | select((.body // "") | startswith("In tests/fixtures"))] | length == 1 and (.[0] | .actor.type == "hub" and (.body | contains("on studio, replying to your message")))' >/dev/null ||
  fail "the reply isn't on mbp's record: $(api "$(base mbp)/api/dockets/$MD" | jq -c '[.entries[-2:][] | {kind, actor: .actor.id, body}]')"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select(.body == "In tests/fixtures, one folder per service." and .data.replies_to)] | length == 1' >/dev/null || fail "the reply isn't on the studio's record too"
# And back again: mbp's agent answers the reply, at the studio's agent's next turn's end.
sleep 1
idle_on studio
n2=$(db mbp "SELECT id FROM messages WHERE body LIKE 'In tests/fixtures%'")
code=$(try -X POST "$(base mbp)/api/messages/$n2/reply" -d '{"body": "Thanks: found them.", "block": "block:agent-1"}')
[ "$code" = 200 ] || fail "mbp's agent replying back: $code $(cat "$t/body")"
until_ "the second reply didn't reach the studio's agent" sh -c "jq -e '[.pasted[] | select(.block == \"block:agent-1\" and (.text | contains(\"Thanks: found them.\")))] | length == 1' $t/studio/rex.json"
# Asleep: refused at once, nothing written on either Mac.
stop studio
before_mbp=$(db mbp "SELECT COUNT(*) FROM messages")
t0=$(date +%s)
code=$(try -X POST "$(base mbp)/api/messages" -d '{"to": "studio/agent", "body": "still there?", "block": "block:agent-1"}')
[ "$code" = 503 ] && jq -e '.error | test("^[^:]+ is asleep, or off the network.*: the message wasn.t sent")' "$t/body" >/dev/null || fail "a message while the studio is down: $code $(cat "$t/body")"
code=$(try -X POST "$(base mbp)/api/messages/$n2/reply" -d '{"body": "one more thing", "block": "block:agent-1"}')
[ "$code" = 503 ] && jq -e '.error | test("the reply wasn.t sent")' "$t/body" >/dev/null || fail "a reply while the studio is down: $code $(cat "$t/body")"
[ $(($(date +%s) - t0)) -le 8 ] || fail "two sends to a sleeping studio took $(($(date +%s) - t0))s"
[ "$(db mbp "SELECT COUNT(*) FROM messages")" = "$before_mbp" ] || fail "mbp wrote a message the studio never took"
start studio || fail "the studio didn't start again"
db studio "SELECT COUNT(*) FROM messages WHERE body LIKE 'still there?%' OR body LIKE 'one more thing%'" | grep -qx 0 || fail "the studio has a message it was asleep for"
ok "delivered and recorded on the studio; the reply delivered and recorded on mbp, and back again; refused at once while asleep, nothing written"

step "one Inbox: the studio's agent's question to you shows on mbp, with its node; answered from mbp, it reaches the agent"
fleet_msgs() { api "$(base mbp)/api/state" | jq -c '.fleet_items.messages'; }
# Just started again: its agent's pane is its once it follows Rex again.
until_ "the studio doesn't follow its agent again" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/state | jq -e '.agents | any(.block == \"block:agent-1\")'"
code=$(try -X POST "$(base studio)/api/messages" -d '{"to": "me", "subject": "Release", "body": "Cut the release now?", "options": ["Yes", "Wait"], "block": "block:agent-1"}')
[ "$code" = 200 ] || fail "the studio's agent asking you: $code $(cat "$t/body")"
until_ "mbp doesn't show the studio's question: $(fleet_msgs)" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '.fleet_items.messages | any(.node == \"studio\" and .body == \"Cut the release now?\" and .options == [\"Yes\", \"Wait\"] and (.away | not))'"
entry=$(fleet_msgs | jq -r '.[] | select(.body == "Cut the release now?") | .entry')
QD=$(fleet_msgs | jq -r '.[] | select(.body == "Cut the release now?") | .docket')
idle_on studio
code=$(try -X POST "$(base mbp)/api/fleet/reply" -d "$(jq -nc --arg d "$QD" --arg e "$entry" --arg n "$(nonce)" '{docket: $d, entry: $e, choice: "Wait", body: "", nonce: $n}')")
[ "$code" = 200 ] && jq -e '.ok and .choice == "Wait"' "$t/body" >/dev/null || fail "answering the studio's question from mbp: $code $(cat "$t/body")"
fleet_msgs | jq -e 'all(.body != "Cut the release now?")' >/dev/null || fail "mbp still shows the answered question: $(fleet_msgs)"
pasted_once() { # hub regex: pasted into agent-1 once
  jq -e --arg re "$2" '[.pasted[] | select(.block == "block:agent-1" and (.text | test($re)))] | length == 1' "$t/$1/rex.json"
}
until_ "the answer didn't reach the studio's agent: $(pasted_on studio | tail -6)" pasted_once studio 'from the user \(through Wheelhouse\), replying to #[0-9]+[^\n]*\n(.*\n)*\nWait'
[ "$(db studio "SELECT status FROM messages WHERE body = 'Cut the release now?'")" = answered ] || fail "the question isn't answered on the studio"
api "$(base studio)/api/dockets/$QD" | jq -e '[.entries[] | select(.kind == "decision" and .data.choice == "Wait")] | length == 1 and (.[0] | .actor.type == "hub" and .data.node == "mbp")' >/dev/null || fail "the answer isn't on the studio's record as from mbp"
# The first answer wins, there.
code=$(try -X POST "$(base mbp)/api/fleet/reply" -d "$(jq -nc --arg d "$QD" --arg e "$entry" --arg n "$(nonce)" '{docket: $d, entry: $e, choice: "Yes", body: "", nonce: $n}')")
[ "$code" = 409 ] && jq -e '.error | test("answered already")' "$t/body" >/dev/null || fail "a second answer: $code $(cat "$t/body")"
ok "shown on mbp with its node and options; answered from mbp, delivered on the studio, recorded there as from mbp; a second answer refused"

api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": []}}' >/dev/null || fail "fleet.answer emptied on the studio"

step "pushes through the studio, the phone's origin: mbp's ask pushed there and not on mbp, nor while the studio's down; unset, from mbp again"
# A made-up phone on each: pushes go to a file (WH_PUSH_SINK), never to a push service.
b64u() { openssl rand "$1" | base64 | tr '+/' '-_' | tr -d '=\n'; }
phone() { jq -nc --arg e "https://push.invalid/$1" --arg p "$(b64u 65)" --arg a "$(b64u 16)" '{subscription: {endpoint: $e, keys: {p256dh: $p, auth: $a}}, agent: "a test phone"}'; }
for h in mbp studio; do
  api -X POST "$(base "$h")/api/push/subscribe" -d "$(phone "$h")" >/dev/null || fail "a test phone on $h"
  api -X POST "$(base "$h")/api/settings" -d '{"fleet": {"phone_origin": "studio", "serve": ["*"]}}' >/dev/null || fail "fleet.phone_origin on $h"
  : >"$t/$h/pushes.jsonl"
done
# Each hears the other's: until then each pushes the other's asks itself, as before.
says_origin() { # hub peer origin-json
  curl -fsS -H 'x-wheelhouse: 1' "$(base "$1")/api/fleet" | jq -e --arg p "$2" --argjson o "$3" '.fleet.peers[] | select(.node == $p) | .phone_origin == $o' >/dev/null
}
until_ "the studio didn't hear mbp pushes through it" says_origin studio mbp '"studio"'
until_ "mbp didn't hear the studio is the origin" says_origin mbp studio '"studio"'
MD=$(agent_docket mbp)
[ -n "$MD" ] || fail "mbp's agent has no docket"
pushed() { # hub tag: how many pushes with that tag
  jq -s --arg g "$2" '[.[] | select(.note.tag == $g)] | length' "$t/$1/pushes.jsonl"
}
asks_on_mbp() { # msg
  host_world mbp --arg m "$1" --arg at "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) = [{state: "blocked", kind: "permission", app: "claude-code", msg: $m, updated_at: $at}]'
}
asks_on_mbp "Deploy to staging?"
until_ "the studio didn't push mbp's ask: $(cat "$t/studio/pushes.jsonl")" sh -c "[ \"\$(jq -s --arg g 'mbp:$MD' '[.[] | select(.note.tag == \$g)] | length' $t/studio/pushes.jsonl)\" = 1 ]"
jq -s -e --arg g "mbp:$MD" --arg u "/#/d/$MD" '[.[] | select(.note.tag == $g)][0].note | .url == $u and (.body | contains("Deploy to staging?"))' "$t/studio/pushes.jsonl" >/dev/null ||
  fail "the push on the studio: $(cat "$t/studio/pushes.jsonl")"
sleep 3
[ "$(pushed mbp "wh-$MD")" = 0 ] || fail "mbp pushed its ask itself too: $(cat "$t/mbp/pushes.jsonl")"
[ "$(pushed studio "mbp:$MD")" = 1 ] && [ "$(pushed studio "wh-$MD")" = 0 ] || fail "pushed more than once: $(cat "$t/studio/pushes.jsonl")"
# The studio down: it relays (phase 8), so the phone has only its app and
# nothing comes from mbp's own phone list; counted asleep.
idle_on mbp
stop studio
asks_on_mbp "Run the migration?"
until_ "mbp didn't count its push asleep" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT COUNT(*) FROM fleet_writes WHERE via = 'push' AND outcome = 'asleep'\")\" -ge 1 ]"
sleep 2
[ "$(pushed mbp "wh-$MD")" = 0 ] || fail "mbp pushed its ask itself with the studio down: $(cat "$t/mbp/pushes.jsonl")"
start studio || fail "the studio didn't start again"
[ "$(db mbp "SELECT COUNT(*) FROM fleet_writes WHERE via = 'push' AND outcome = 'sent'")" -ge 1 ] && [ "$(db mbp "SELECT COUNT(*) FROM fleet_writes WHERE via = 'push' AND outcome = 'asleep'")" -ge 1 ] ||
  fail "the pushes aren't counted: $(db mbp "SELECT kind, via, outcome FROM fleet_writes WHERE via = 'push'")"
# Undone: each Mac pushes its own again.
idle_on mbp
for h in mbp studio; do api -X POST "$(base "$h")/api/settings" -d '{"fleet": {"phone_origin": null}}' >/dev/null || fail "fleet.phone_origin unset on $h"; done
until_ "mbp still says pushes go through the studio" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/fleet | jq -e '.fleet.in_fleet and .fleet.phone_origin == null'"
until_ "the studio didn't hear mbp pushes its own again" says_origin studio mbp null
asks_on_mbp "Tag the release?"
until_ "mbp didn't push its ask itself once unset: $(cat "$t/mbp/pushes.jsonl")" sh -c "[ \"\$(jq -s --arg g 'wh-$MD' '[.[] | select(.note.tag == \$g)] | length' $t/mbp/pushes.jsonl)\" = 1 ]"
[ "$(pushed studio "mbp:$MD")" = 1 ] || fail "the studio pushed mbp's ask once unset: $(cat "$t/studio/pushes.jsonl")"
idle_on mbp
# As it's run today: unset on both, the phone on mbp's app only, the studio
# taking mbp's answers. mbp pushes the studio's asks, as before.
api -X POST "$(base studio)/api/setup/push/unsubscribe" -d '{"all": true}' >/dev/null || fail "the studio's test phone taken off"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": ["mbp"]}}' >/dev/null || fail "fleet.answer on the studio"
: >"$t/studio/pushes.jsonl"
blocked_on_studio "Publish the docs?" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)"
until_ "mbp didn't push the studio's ask with the origin unset: $(cat "$t/mbp/pushes.jsonl")" sh -c "[ \"\$(jq -s --arg g 'wh-$SD' '[.[] | select(.note.tag == \$g)] | length' $t/mbp/pushes.jsonl)\" = 1 ]"
jq -s -e --arg g "wh-$SD" '[.[] | select(.note.tag == $g)][0].note.body | contains("Publish the docs?")' "$t/mbp/pushes.jsonl" >/dev/null || fail "mbp's push of the studio's ask: $(cat "$t/mbp/pushes.jsonl")"
[ ! -s "$t/studio/pushes.jsonl" ] || fail "the studio pushed with no phone on it: $(cat "$t/studio/pushes.jsonl")"
blocked_on_studio_clear
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": []}}' >/dev/null || fail "fleet.answer emptied on the studio"
ok "mbp's ask pushed once, through the studio, tagged and opening its docket there; nothing from mbp with the studio down; unset, each its own again, and mbp pushes the studio's asks as before"
