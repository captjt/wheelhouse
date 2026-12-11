# Recap across Macs, end to end: sourced by scripts/fleet-e2e-p3.sh once both
# Macs follow each other. mbp serves everything; the studio, for this step,
# only memory.
# Each Mac's recap counts its own dockets and gets the other's part over the
# fleet: both Macs' recaps agree on every total; each names only what the
# other serves it; and with the studio asleep, mbp's says so and that its
# totals are its own only.
# shellcheck shell=bash

# One window for every recap here, so the two Macs' agree across midnight.
recap_q=$(jq -rn --arg s "$(date -u -v-6d +%Y-%m-%dT00:00:00Z)" --arg u "$(date -u -v+1d +%Y-%m-%dT00:00:00Z)" '"since=" + ($s | @uri) + "&until=" + ($u | @uri)')
recap() { api "$(base "$1")/api/recap?$recap_q"; } # hub
# Every total the recap shows, Macs aside.
totals='{posted: .reviews.posted, approved: .reviews.approved, merged: .reviews.merged, started: .agents.started, turns: .agents.turns,
  finished: .agents.finished, prompts: .agents.prompts, turns_per_day: .agents.per_day, decided: .you.decided, approved_you: .you.approved,
  intents: .you.intents, tokens: (.usage.tokens // 0), cost: (.usage.cost // 0)}'

step "recap across Macs: each counts its own, both agree on every total, and each names only what's served it"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["memory:*"]}}' >/dev/null || fail "fleet.serve narrowed on the studio"
# Work on each Mac, this week: a docket done.
done_on() { # hub: a docket opened and done there, by its id
  local d
  d=$(api -X POST "$(base "$1")/api/dockets" -d "{\"title\": \"Recap work on $1\"}" | jq -r .docket)
  as "$1" "$wh" set "$d" --status "done" >/dev/null || fail "done on $1"
  echo "$d"
}
R_mbp=$(done_on mbp)
R_studio=$(done_on studio)
case "$R_mbp $R_studio" in "D-"*" S-"*) ;; *) fail "the recap's work wasn't made: $R_mbp $R_studio" ;; esac
# The studio holds a copy of mbp's, and counts it only in mbp's part.
until_ "mbp's recap work isn't on the studio" sh -c "curl -fsS $(base studio)/api/dockets/$R_mbp >/dev/null"
recap mbp >"$t/recap-mbp" || fail "mbp's recap"
recap studio >"$t/recap-studio" || fail "the studio's recap"
for h in mbp studio; do
  jq -e '.fleet.missing == [] and (.fleet.macs | map(.node) | sort) == ["mbp", "studio"] and .fleet.only == null' "$t/recap-$h" >/dev/null ||
    fail "$h's recap isn't both Macs': $(jq -c .fleet "$t/recap-$h")"
done
[ "$(jq -c "$totals" "$t/recap-mbp")" = "$(jq -c "$totals" "$t/recap-studio")" ] ||
  fail "the totals differ: mbp $(jq -c "$totals" "$t/recap-mbp") studio $(jq -c "$totals" "$t/recap-studio")"
jq -e '.agents.finished >= 2' "$t/recap-mbp" >/dev/null || fail "both Macs' done dockets aren't counted: $(jq -c "$totals" "$t/recap-mbp")"
# Each Mac's own part, by Mac: the sum is the total, nothing counted twice.
for h in mbp studio; do
  jq -e '(.fleet.macs | map(.finished) | add) == .agents.finished and (.fleet.macs | map(.turns) | add) == .agents.turns' "$t/recap-$h" >/dev/null ||
    fail "$h's per-Mac parts don't add up: $(jq -c '{macs: .fleet.macs, finished: .agents.finished, turns: .agents.turns}' "$t/recap-$h")"
done
# mbp serves the studio everything: named there. The studio serves mbp only
# memory: its docket is counted on mbp, never named.
jq -e --arg d "$R_mbp" '[.agents.done[].id] | index($d) != null' "$t/recap-studio" >/dev/null || fail "mbp's $R_mbp isn't named on the studio: $(jq -c '[.agents.done[].id]' "$t/recap-studio")"
jq -e --arg d "$R_studio" '[.agents.done[].id] | index($d) == null' "$t/recap-mbp" >/dev/null || fail "the studio's $R_studio, not served, is named on mbp"
! grep -q "Recap work on studio" "$t/recap-mbp" || fail "the title of a docket the studio doesn't serve reached mbp"
jq -e '.fleet.unnamed | map(select(.node == "studio")) | .[0].done >= 1' "$t/recap-mbp" >/dev/null || fail "the studio's unnamed work isn't counted: $(jq -c .fleet.unnamed "$t/recap-mbp")"
jq -r .markdown "$t/recap-mbp" | grep -qE "^- … and [0-9]+ more on .+, not shared$" || fail "the Markdown doesn't say what's not shared: $(jq -r .markdown "$t/recap-mbp")"
jq -r .markdown "$t/recap-mbp" | grep -q "^\*\*Macs:\*\* " || fail "the Markdown has no per-Mac line"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["*"]}}' >/dev/null || fail "fleet.serve widened on the studio again"
ok "the same totals on both ($(jq -c '{finished: .agents.finished, turns: .agents.turns}' "$t/recap-mbp")); mbp's named on the studio, the studio's counted on mbp unnamed"

step "recap across Macs: with the studio asleep, mbp's says so and counts its own only"
stop studio
recap mbp >"$t/recap-alone" || fail "mbp's recap with the studio asleep"
jq -e '.fleet.missing[0].node == "studio" and .fleet.missing[0].why == "asleep" and (.fleet.missing[0].words | test("part isn.t included: asleep"))' "$t/recap-alone" >/dev/null ||
  fail "the studio isn't named as missing: $(jq -c .fleet "$t/recap-alone")"
jq -e '.fleet.only | test("These totals are .+.s only[.]")' "$t/recap-alone" >/dev/null || fail "the totals don't say whose: $(jq -c .fleet.only "$t/recap-alone")"
mine=$(jq -c '.fleet.macs[] | select(.node == "mbp") | {finished, turns}' "$t/recap-mbp")
[ "$(jq -c '{finished: .agents.finished, turns: .agents.turns}' "$t/recap-alone")" = "$mine" ] || fail "alone, mbp's totals aren't its own part: $(jq -c "$totals" "$t/recap-alone") vs $mine"
jq -r .markdown "$t/recap-alone" | grep -q "^\*\*Not included:\*\* .*part isn't included: asleep" || fail "the Markdown doesn't name the studio as missing"
start studio || fail "the studio didn't start again"
until_ "the studio isn't back in mbp's recap" sh -c "[ \"\$(curl -fsS -H 'x-wheelhouse: 1' '$(base mbp)/api/recap?period=week' | jq -c '.fleet.missing')\" = '[]' ]"
ok "named as missing, totals its own only; back once it's awake"
