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
blocked_on_studio_clear() { host_world studio '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) = [{state: "idle", app: "claude-code"}]'; }
blocked_on_studio_clear
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": []}}' >/dev/null || fail "fleet.answer emptied on the studio"
ok "a changed prompt, one asked again, a reused nonce and an expired call refused, nothing pressed; the fresh one pressed once and recorded"
